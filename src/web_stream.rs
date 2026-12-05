use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::APP_VERSION;
use crate::ffmpeg::{AudioTrack, MediaInfo, apply_no_window};

/// Metadata & HTTP context for a network/web video stream (HLS `.m3u8`, DASH `.mpd`,
/// progressive `.mp4`, RTMP/RTSP, or a stream captured from the TxCaster Browser Extension).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetworkStreamInfo {
    /// Direct playable media or manifest URL.
    pub url: String,
    /// Human-readable title (e.g. browser tab title or match name).
    pub title: String,
    /// Original webpage URL where the stream was found (optional).
    pub page_url: Option<String>,
    /// HTTP headers required by the origin/CDN (`Referer`, `Origin`, `Cookie`, `User-Agent`, `Authorization`).
    pub headers: Vec<(String, String)>,
    /// True for live broadcasts (no fixed VOD duration).
    pub is_live: bool,
    /// Selected 0-based video stream index from `ffprobe` (picks highest resolution/bitrate in HLS master playlists).
    pub best_video_index: usize,
    /// Optional 0-based audio stream index matching the chosen HLS program.
    pub best_audio_index: Option<usize>,
}

impl NetworkStreamInfo {
    /// Strips CR/LF/NUL characters so untrusted header strings can never inject extra HTTP headers.
    pub fn sanitize_header_part(s: &str) -> String {
        s.chars()
            .filter(|&c| c != '\r' && c != '\n' && c != '\0')
            .collect::<String>()
            .trim()
            .to_string()
    }

    pub fn is_http_url(&self) -> bool {
        let lower = self.url.to_ascii_lowercase();
        lower.starts_with("http://") || lower.starts_with("https://")
    }

    pub fn is_hls_url(&self) -> bool {
        let lower = self.url.to_ascii_lowercase();
        lower.contains(".m3u8") || lower.contains("format=m3u8") || lower.contains("type=m3u8")
    }

    pub fn is_dash_url(&self) -> bool {
        let lower = self.url.to_ascii_lowercase();
        lower.contains(".mpd") || lower.contains(".ism/manifest")
    }

    pub fn is_hls_or_dash(&self) -> bool {
        self.is_hls_url() || self.is_dash_url()
    }

    /// Returns the `User-Agent` header value if explicitly provided.
    pub fn user_agent(&self) -> Option<String> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
            .map(|(_, v)| Self::sanitize_header_part(v))
            .filter(|v| !v.is_empty())
    }

    /// Formats non-`User-Agent` headers into FFmpeg's `-headers` CRLF-delimited string.
    pub fn ffmpeg_headers_arg(&self) -> Option<String> {
        let mut out = String::new();
        for (k, v) in &self.headers {
            if k.eq_ignore_ascii_case("user-agent")
                || k.eq_ignore_ascii_case("host")
                || k.eq_ignore_ascii_case("accept-encoding")
                || k.eq_ignore_ascii_case("content-length")
                || k.eq_ignore_ascii_case("connection")
            {
                continue;
            }
            let ck = Self::sanitize_header_part(k);
            let cv = Self::sanitize_header_part(v);
            if !ck.is_empty() && !cv.is_empty() {
                out.push_str(&ck);
                out.push_str(": ");
                out.push_str(&cv);
                out.push_str("\r\n");
            }
        }
        if out.is_empty() { None } else { Some(out) }
    }

    /// Formats non-`User-Agent` headers as individual `"Name: Value"` entries for libmpv `http-header-fields`.
    pub fn mpv_header_list(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (k, v) in &self.headers {
            if k.eq_ignore_ascii_case("user-agent")
                || k.eq_ignore_ascii_case("host")
                || k.eq_ignore_ascii_case("accept-encoding")
                || k.eq_ignore_ascii_case("content-length")
                || k.eq_ignore_ascii_case("connection")
            {
                continue;
            }
            let ck = Self::sanitize_header_part(k);
            let cv = Self::sanitize_header_part(v);
            if !ck.is_empty() && !cv.is_empty() {
                out.push(format!("{ck}: {cv}"));
            }
        }
        out
    }

    pub fn display_host(&self) -> String {
        if let Some(page) = &self.page_url
            && let Ok(u) = Url::parse(page)
            && let Some(h) = u.host_str()
        {
            return h.trim_start_matches("www.").to_string();
        }
        Url::parse(&self.url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.trim_start_matches("www.").to_string()))
            .unwrap_or_else(|| "web".to_string())
    }

    pub fn display_title(&self) -> String {
        let t = self.title.trim();
        if !t.is_empty() {
            return t.to_string();
        }
        derive_title_from_url(&self.url, self.page_url.as_deref())
    }
}

/// Incoming JSON payload sent to `POST http://127.0.0.1:<port>/api/cast`
/// by the TxCaster Companion Browser Extension or external scripts.
#[derive(Debug, Clone, Deserialize)]
pub struct ExternalCastRequest {
    pub url: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub page_url: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// `"tv"` (default) or `"local"`
    #[serde(default)]
    pub target: Option<String>,
    /// Whether to start casting / playing immediately after probing (default `true`).
    #[serde(default)]
    pub autoplay: Option<bool>,
}

/// Result of resolving an arbitrary user-entered URL into a playable stream.
#[derive(Debug, Clone)]
pub enum ResolvedWebStream {
    Ready(NetworkStreamInfo),
    NeedsBrowserExtension {
        title: String,
        reason: String,
    },
}

pub fn is_supported_stream_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Ok(parsed) = Url::parse(trimmed) else {
        return false;
    };
    matches!(
        parsed.scheme(),
        "http" | "https" | "rtmp" | "rtmps" | "rtsp"
    )
}

pub fn looks_like_direct_stream_url(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return false;
    };
    if matches!(parsed.scheme(), "rtmp" | "rtmps" | "rtsp") {
        return true;
    }
    let path_lower = parsed.path().to_ascii_lowercase();
    let full_lower = raw.to_ascii_lowercase();
    for ext in [
        ".m3u8", ".m3u", ".mpd", ".mp4", ".m4v", ".mkv", ".ts", ".m2ts", ".webm", ".flv", ".mov",
        ".ism/manifest",
    ] {
        if path_lower.ends_with(ext) || path_lower.contains(&format!("{ext}/")) || full_lower.contains(&format!("{ext}?")) {
            return true;
        }
    }
    false
}

pub fn derive_title_from_url(stream_url: &str, page_url: Option<&str>) -> String {
    if let Some(p) = page_url
        && let Ok(u) = Url::parse(p)
        && let Some(host) = u.host_str()
    {
        let clean_host = host.trim_start_matches("www.");
        let last_seg = u
            .path_segments()
            .and_then(|segs| segs.filter(|s| !s.is_empty()).next_back())
            .unwrap_or("");
        if !last_seg.is_empty() {
            return format!("{clean_host} · {last_seg}");
        }
        return clean_host.to_string();
    }
    if let Ok(u) = Url::parse(stream_url) {
        let host = u.host_str().unwrap_or("stream").trim_start_matches("www.");
        if let Some(last) = u
            .path_segments()
            .and_then(|segs| segs.filter(|s| !s.is_empty()).next_back())
            && !matches!(
                last.to_ascii_lowercase().as_str(),
                "playlist.m3u8" | "master.m3u8" | "index.m3u8" | "manifest.mpd"
            )
        {
            return format!("{last} ({host})");
        }
        return format!("Stream ({host})");
    }
    "Web Stream".to_string()
}

/// Extracts numeric match ID from a `volej.tv` match URL such as:
/// - `https://volej.tv/match/4695406`
/// - `https://volej.tv/en/match/4695406?foo=bar`
pub fn parse_volej_tv_match_id(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host != "volej.tv" && !host.ends_with(".volej.tv") {
        return None;
    }
    let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    for win in segs.windows(2) {
        if win[0].eq_ignore_ascii_case("match")
            && !win[1].is_empty()
            && win[1].chars().all(|c| c.is_ascii_digit())
        {
            return Some(win[1].to_string());
        }
    }
    None
}

#[derive(Debug, Deserialize)]
struct VolejMatchResp {
    competition_name: Option<String>,
    title: Option<String>,
    home_team_id: Option<u64>,
    guest_team_id: Option<u64>,
    #[serde(default)]
    teams: Vec<VolejTeam>,
    #[serde(default)]
    videos: Vec<VolejVideo>,
    livematch: Option<VolejLiveMatch>,
}

#[derive(Debug, Deserialize)]
struct VolejTeam {
    id: Option<u64>,
    title: Option<String>,
    short_title: Option<String>,
}

#[derive(Debug, Deserialize)]
struct VolejLiveMatch {
    video_url: Option<String>,
    is_finished: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct VolejVideo {
    #[serde(default)]
    qualities: Vec<VolejQuality>,
}

#[derive(Debug, Deserialize)]
struct VolejQuality {
    quality: Option<serde_json::Value>,
    cloud_front_path: Option<String>,
}

fn parse_volej_match_json(json: &str, page_url: &str) -> Result<ResolvedWebStream, String> {
    let m: VolejMatchResp =
        serde_json::from_str(json).map_err(|e| format!("Failed to parse volej.tv match API: {e}"))?;

    let team_name = |tid: Option<u64>| -> Option<String> {
        let id = tid?;
        m.teams
            .iter()
            .find(|t| t.id == Some(id))
            .and_then(|t| t.short_title.as_deref().or(t.title.as_deref()))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };

    let match_title = match (team_name(m.home_team_id), team_name(m.guest_team_id)) {
        (Some(h), Some(g)) => {
            if let Some(comp) = m.competition_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                format!("{h} vs {g} · {comp} (VOLEJ.TV)")
            } else {
                format!("{h} vs {g} (VOLEJ.TV)")
            }
        }
        _ => m
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|t| format!("{t} (VOLEJ.TV)"))
            .unwrap_or_else(|| "VOLEJ.TV Match".to_string()),
    };

    let base_headers = vec![
        ("Referer".to_string(), "https://volej.tv/".to_string()),
        ("Origin".to_string(), "https://volej.tv".to_string()),
        (
            "User-Agent".to_string(),
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string(),
        ),
    ];

    // 1) Active live HLS stream
    if let Some(live) = &m.livematch
        && !live.is_finished.unwrap_or(false)
        && let Some(url) = live.video_url.as_deref().map(str::trim).filter(|u| !u.is_empty())
    {
        return Ok(ResolvedWebStream::Ready(NetworkStreamInfo {
            url: url.to_string(),
            title: match_title,
            page_url: Some(page_url.to_string()),
            headers: base_headers,
            is_live: true,
            best_video_index: 0,
            best_audio_index: None,
        }));
    }

    // 2) Public VOD replay qualities (pick highest numeric quality with .m3u8)
    let mut best_vod: Option<(u64, String)> = None;
    for v in &m.videos {
        for q in &v.qualities {
            let Some(url) = q
                .cloud_front_path
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty() && u.starts_with("http"))
            else {
                continue;
            };
            let score = match &q.quality {
                Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0),
                Some(serde_json::Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
                _ => 0,
            };
            if best_vod.as_ref().is_none_or(|(best_s, _)| score >= *best_s) {
                best_vod = Some((score, url.to_string()));
            }
        }
    }
    if let Some((_, url)) = best_vod {
        return Ok(ResolvedWebStream::Ready(NetworkStreamInfo {
            url,
            title: match_title,
            page_url: Some(page_url.to_string()),
            headers: base_headers,
            is_live: false,
            best_video_index: 0,
            best_audio_index: None,
        }));
    }

    Ok(ResolvedWebStream::NeedsBrowserExtension {
        title: match_title,
        reason: "VOLEJ.TV requires your logged-in browser session to unlock the stream URL. Open this match in Chrome/Edge/Firefox, press Play, and click \"Cast to TV\" in the TxCaster Bridge extension.".to_string(),
    })
}

fn resolve_volej_tv_match(match_id: &str, page_url: &str) -> Result<ResolvedWebStream, String> {
    let api_url = format!("https://api-volejtv-prod.apps.okd4.devopsie.cloud/api/match/{match_id}");
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .user_agent(format!("TxCaster/{APP_VERSION}"))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let resp = client
        .get(&api_url)
        .header("Origin", "https://volej.tv")
        .header("Referer", "https://volej.tv/")
        .send()
        .map_err(|e| format!("Failed to reach volej.tv API: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("volej.tv API returned HTTP {}", resp.status()));
    }
    let body = resp
        .text()
        .map_err(|e| format!("Failed to read volej.tv API response: {e}"))?;
    parse_volej_match_json(&body, page_url)
}

/// Locates `yt-dlp` next to the executable or on `PATH` (optional helper for resolving webpage URLs).
pub fn find_yt_dlp_binary() -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["yt-dlp.exe", "yt-dlp"]
    } else {
        &["yt-dlp"]
    };
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for name in names {
            let p = dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in names {
                let p = dir.join(name);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

#[derive(Debug, Deserialize)]
struct YtDlpJson {
    url: Option<String>,
    manifest_url: Option<String>,
    title: Option<String>,
    is_live: Option<bool>,
    #[serde(default)]
    http_headers: HashMap<String, String>,
}

fn try_resolve_via_yt_dlp(page_url: &str, yt_dlp: &Path) -> Option<NetworkStreamInfo> {
    let mut cmd = Command::new(yt_dlp);
    cmd.args([
        "--no-playlist",
        "--no-warnings",
        "-f",
        "b[protocol*=m3u8]/b[ext=mp4]/b",
        "-j",
        page_url,
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    apply_no_window(&mut cmd);

    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let first_line = text.lines().find(|l| l.trim_start().starts_with('{'))?;
    let parsed: YtDlpJson = serde_json::from_str(first_line).ok()?;
    let stream_url = parsed
        .url
        .filter(|u| is_supported_stream_url(u))
        .or_else(|| parsed.manifest_url.filter(|u| is_supported_stream_url(u)))?;

    let mut headers: Vec<(String, String)> = parsed
        .http_headers
        .into_iter()
        .map(|(k, v)| (k, v))
        .collect();
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("referer")) {
        headers.push(("Referer".to_string(), page_url.to_string()));
    }

    Some(NetworkStreamInfo {
        url: stream_url.clone(),
        title: parsed
            .title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| derive_title_from_url(&stream_url, Some(page_url))),
        page_url: Some(page_url.to_string()),
        headers,
        is_live: parsed.is_live.unwrap_or(false),
        best_video_index: 0,
        best_audio_index: None,
    })
}

/// Resolves a user-entered or extension-captured URL into a playable `NetworkStreamInfo`.
pub fn resolve_web_url(
    raw_url: &str,
    custom_referer: Option<&str>,
    extra_headers: Vec<(String, String)>,
    custom_title: Option<&str>,
    page_url: Option<&str>,
    from_extension: bool,
) -> Result<ResolvedWebStream, String> {
    let url = raw_url.trim().to_string();
    if !is_supported_stream_url(&url) {
        return Err("Enter a valid http://, https://, rtmp://, or rtsp:// stream URL.".to_string());
    }

    let mut headers = extra_headers;
    if let Some(ref_val) = custom_referer.map(str::trim).filter(|s| !s.is_empty())
        && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("referer"))
    {
        headers.push(("Referer".to_string(), ref_val.to_string()));
    }

    // Direct stream URL (or already sniffed by the TxCaster Browser Extension)
    if from_extension || looks_like_direct_stream_url(&url) {
        let title = custom_title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| derive_title_from_url(&url, page_url));
        let net = NetworkStreamInfo {
            url,
            title: title.clone(),
            page_url: page_url.map(str::to_string),
            headers,
            is_live: false,
            best_video_index: 0,
            best_audio_index: None,
        };
        if let Some(drm) = check_manifest_drm(&net) {
            return Err(format!(
                "DRM-protected stream ({drm}) detected on {} — encrypted broadcasts cannot be relayed via DLNA. Use HDMI, Windows Miracast (Win+K), or a native TV app.",
                net.display_host()
            ));
        }
        return Ok(ResolvedWebStream::Ready(net));
    }

    // Native VOLEJ.TV match URL resolver (handles free matches & VOD replays directly,
    // and clearly explains browser-extension handoff for login-gated broadcasts)
    if let Some(match_id) = parse_volej_tv_match_id(&url) {
        return resolve_volej_tv_match(&match_id, &url);
    }

    // Optional generic yt-dlp resolver (supports YouTube, Twitch, iVysílání, Vimeo, 1000+ sites)
    if let Some(yt_dlp) = find_yt_dlp_binary()
        && let Some(mut info) = try_resolve_via_yt_dlp(&url, &yt_dlp)
    {
        if let Some(t) = custom_title.map(str::trim).filter(|s| !s.is_empty()) {
            info.title = t.to_string();
        }
        return Ok(ResolvedWebStream::Ready(info));
    }

    // Fallback: treat URL directly as a stream (covers extensionless IPTV / redirect endpoints)
    let title = custom_title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| derive_title_from_url(&url, page_url));
    Ok(ResolvedWebStream::Ready(NetworkStreamInfo {
        url,
        title,
        page_url: page_url.map(str::to_string),
        headers,
        is_live: false,
        best_video_index: 0,
        best_audio_index: None,
    }))
}

#[derive(Debug, Deserialize)]
struct NetFfprobeOutput {
    format: Option<NetFfprobeFormat>,
    streams: Option<Vec<NetFfprobeStream>>,
    programs: Option<Vec<NetFfprobeProgram>>,
}

#[derive(Debug, Deserialize)]
struct NetFfprobeFormat {
    duration: Option<String>,
    bit_rate: Option<String>,
    format_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NetFfprobeProgram {
    streams: Option<Vec<NetFfprobeStream>>,
}

#[derive(Debug, Deserialize, Clone)]
struct NetFfprobeStream {
    index: Option<usize>,
    codec_type: Option<String>,
    codec_name: Option<String>,
    codec_tag_string: Option<String>,
    color_transfer: Option<String>,
    color_primaries: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    channels: Option<u32>,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
    bit_rate: Option<String>,
    tags: Option<HashMap<String, String>>,
    disposition: Option<NetFfprobeDisposition>,
}

#[derive(Debug, Deserialize, Clone)]
struct NetFfprobeDisposition {
    default: Option<i32>,
}

fn parse_fps_str(rate: Option<&str>) -> Option<f64> {
    let raw = rate?.trim();
    if raw.is_empty() || raw == "0/0" {
        return None;
    }
    if let Some((n, d)) = raw.split_once('/') {
        let num: f64 = n.parse().ok()?;
        let den: f64 = d.parse().ok()?;
        if den > 0.0 {
            let v = num / den;
            if v >= 5.0 && v <= 240.0 {
                return Some(v);
            }
        }
        None
    } else {
        let v: f64 = raw.parse().ok()?;
        if v >= 5.0 && v <= 240.0 {
            Some(v)
        } else {
            None
        }
    }
}

fn parse_u64_bitrate(bit_rate: Option<&str>, tags: Option<&HashMap<String, String>>) -> u64 {
    if let Some(v) = bit_rate.and_then(|s| s.trim().parse::<u64>().ok())
        && v > 0
    {
        return v;
    }
    if let Some(t) = tags {
        for (k, v) in t {
            if k.eq_ignore_ascii_case("variant_bitrate") || k.eq_ignore_ascii_case("bps") {
                if let Ok(n) = v.trim().parse::<u64>()
                    && n > 0
                {
                    return n;
                }
            }
        }
    }
    0
}

/// Picks the best (highest resolution, then highest bitrate) video stream index from an `ffprobe`
/// stream list — crucial for HLS master playlists where stream 0 is frequently the 360p/480p variant!
fn select_best_variant(
    streams: &[NetFfprobeStream],
    programs: Option<&[NetFfprobeProgram]>,
) -> (usize, Option<usize>, Option<NetFfprobeStream>) {
    let mut video_entries: Vec<(usize, &NetFfprobeStream)> = Vec::new();
    let mut audio_entries: Vec<(usize, &NetFfprobeStream)> = Vec::new();

    for s in streams {
        match s.codec_type.as_deref() {
            Some("video") => {
                let v_idx = video_entries.len();
                video_entries.push((v_idx, s));
            }
            Some("audio") => {
                let a_idx = audio_entries.len();
                audio_entries.push((a_idx, s));
            }
            _ => {}
        }
    }

    let best_v = video_entries.iter().copied().max_by_key(|(_, s)| {
        let pixels = (s.width.unwrap_or(0) as u64) * (s.height.unwrap_or(0) as u64);
        let br = parse_u64_bitrate(s.bit_rate.as_deref(), s.tags.as_ref());
        (pixels, br)
    });

    let Some((best_v_rel, best_v_stream)) = best_v else {
        return (0, None, None);
    };

    // Match the audio stream belonging to the same HLS program as the chosen best video stream
    let mut matched_audio_rel: Option<usize> = None;
    if let (Some(best_global_idx), Some(progs)) = (best_v_stream.index, programs) {
        'prog_search: for prog in progs {
            let Some(pstreams) = &prog.streams else {
                continue;
            };
            let has_best_v = pstreams.iter().any(|ps| ps.index == Some(best_global_idx));
            if !has_best_v {
                continue;
            }
            for ps in pstreams {
                if ps.codec_type.as_deref() == Some("audio")
                    && let Some(a_global) = ps.index
                    && let Some((a_rel, _)) = audio_entries
                        .iter()
                        .find(|(_, as_)| as_.index == Some(a_global))
                {
                    matched_audio_rel = Some(*a_rel);
                    break 'prog_search;
                }
            }
        }
    }

    (best_v_rel, matched_audio_rel, Some(best_v_stream.clone()))
}

/// Result of parsing an HLS master playlist (`#EXT-X-STREAM-INF`) into a single best variant URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsMasterSelection {
    pub variant_url: String,
    pub width: u32,
    pub height: u32,
    pub bandwidth: u64,
    pub video_codec: String,
    pub audio_codec: String,
}

fn parse_hls_attr<'a>(attrs: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{key}=");
    let bytes = attrs.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // Only match at start or right after a comma/whitespace
        let at_boundary = i == 0 || bytes[i - 1] == b',' || bytes[i - 1].is_ascii_whitespace();
        if at_boundary && attrs[i..].starts_with(&prefix) {
            let val_start = i + prefix.len();
            if val_start >= bytes.len() {
                return None;
            }
            if bytes[val_start] == b'"' {
                let rest = &attrs[val_start + 1..];
                let end = rest.find('"')?;
                return Some(&rest[..end]);
            } else {
                let rest = &attrs[val_start..];
                let end = rest.find(',').unwrap_or(rest.len());
                return Some(rest[..end].trim());
            }
        }
        if bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
        }
        i += 1;
    }
    None
}

fn infer_codecs_from_hls(codecs_str: Option<&str>) -> (String, String) {
    let mut v = "h264".to_string();
    let mut a = "aac".to_string();
    let Some(raw) = codecs_str else {
        return (v, a);
    };
    for part in raw.split(',').map(|s| s.trim().to_ascii_lowercase()) {
        if part.starts_with("avc1") || part.starts_with("avc3") {
            v = "h264".to_string();
        } else if part.starts_with("hvc1") || part.starts_with("hev1") {
            v = "hevc".to_string();
        } else if part.starts_with("av01") {
            v = "av1".to_string();
        } else if part.starts_with("vp09") || part.starts_with("vp9") {
            v = "vp9".to_string();
        } else if part.starts_with("mp4a") {
            a = "aac".to_string();
        } else if part.starts_with("ec-3") {
            a = "eac3".to_string();
        } else if part.starts_with("ac-3") {
            a = "ac3".to_string();
        } else if part.starts_with("opus") {
            a = "opus".to_string();
        }
    }
    (v, a)
}

/// Parses an HLS master playlist and selects the single highest-resolution / highest-bandwidth
/// muxed variant URL. Returns `None` if the playlist is already a media playlist, or if it uses
/// separate audio-only `#EXT-X-MEDIA:TYPE=AUDIO` renditions with `URI=` (in which case FFmpeg
/// should read the master playlist directly to mux audio + video).
pub fn parse_hls_master_playlist(body: &str, base_url: &str) -> Option<HlsMasterSelection> {
    if !body.contains("#EXT-X-STREAM-INF") {
        return None;
    }
    // If audio is delivered in a separate playlist URI, keep the master playlist so FFmpeg muxes both.
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("#EXT-X-MEDIA:")
            && trimmed.contains("TYPE=AUDIO")
            && trimmed.contains("URI=")
        {
            return None;
        }
    }

    let base = Url::parse(base_url).ok()?;
    let mut best: Option<HlsMasterSelection> = None;
    let mut pending_attrs: Option<&str> = None;

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending_attrs = Some(attrs);
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some(attrs) = pending_attrs.take() {
            let resolved = base.join(line).ok()?.to_string();
            let bandwidth = parse_hls_attr(attrs, "BANDWIDTH")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let (width, height) = parse_hls_attr(attrs, "RESOLUTION")
                .and_then(|s| s.split_once('x').or_else(|| s.split_once('X')))
                .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
                .unwrap_or((0, 0));
            let (video_codec, audio_codec) =
                infer_codecs_from_hls(parse_hls_attr(attrs, "CODECS"));

            let cand = HlsMasterSelection {
                variant_url: resolved,
                width,
                height,
                bandwidth,
                video_codec,
                audio_codec,
            };
            let cand_key = ((cand.width as u64) * (cand.height as u64), cand.bandwidth);
            let is_better = best
                .as_ref()
                .is_none_or(|b| cand_key > ((b.width as u64) * (b.height as u64), b.bandwidth));
            if is_better {
                best = Some(cand);
            }
        }
    }

    best
}

/// Inspects an HLS `.m3u8` or DASH `.mpd` manifest body for EME DRM protection
/// (Widevine, PlayReady, FairPlay, CENC). Plain HLS `AES-128` is NOT flagged because FFmpeg
/// decrypts standard `METHOD=AES-128` natively when cookies/headers are forwarded.
pub fn detect_drm_in_manifest(body: &str) -> Option<&'static str> {
    let lower = body.to_ascii_lowercase();
    // DASH CENC / Widevine / PlayReady
    if lower.contains("<contentprotection")
        && (lower.contains("cenc")
            || lower.contains("edef8ba9-79d6-4ace-a3c8-27dcd51d21ed")
            || lower.contains("9a04f079-9840-4286-ab92-e65be0885f95")
            || lower.contains("widevine")
            || lower.contains("playready"))
    {
        return Some("Widevine / PlayReady (DASH CENC)");
    }
    // HLS EME DRM (FairPlay / Widevine / SAMPLE-AES-CTR)
    if lower.contains("#ext-x-key")
        && (lower.contains("sample-aes-ctr")
            || lower.contains("sample-aes-cenc")
            || lower.contains("com.apple.streamingkeydelivery")
            || lower.contains("edef8ba9-79d6-4ace-a3c8-27dcd51d21ed")
            || lower.contains("widevine"))
    {
        return Some("Widevine / FairPlay (HLS DRM)");
    }
    None
}

/// Fetches a DASH `.mpd` or HLS `.m3u8` manifest to check whether it is DRM-protected before
/// attempting a DLNA relay.
pub fn check_manifest_drm(net: &NetworkStreamInfo) -> Option<&'static str> {
    if !net.is_http_url() || !net.is_hls_or_dash() {
        return None;
    }
    let ua = net.user_agent().unwrap_or_else(|| format!("TxCaster/{APP_VERSION}"));
    let client = Client::builder()
        .timeout(Duration::from_secs(6))
        .connect_timeout(Duration::from_secs(4))
        .user_agent(ua)
        .build()
        .ok()?;
    let mut req = client.get(&net.url);
    for (k, v) in &net.headers {
        if k.eq_ignore_ascii_case("user-agent")
            || k.eq_ignore_ascii_case("host")
            || k.eq_ignore_ascii_case("accept-encoding")
            || k.eq_ignore_ascii_case("content-length")
            || k.eq_ignore_ascii_case("connection")
        {
            continue;
        }
        let ck = NetworkStreamInfo::sanitize_header_part(k);
        let cv = NetworkStreamInfo::sanitize_header_part(v);
        if !ck.is_empty() && !cv.is_empty() {
            req = req.header(ck.as_str(), cv.as_str());
        }
    }
    let resp = req.send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.text().ok()?;
    detect_drm_in_manifest(&body)
}

/// Fetches an HLS `.m3u8` master playlist using the stream's exact captured browser headers
/// and returns the single highest-quality variant URL (eliminating FFmpeg's 4-variant parallel
/// download storm and giving a fresh CDN session hash on every stream start / reconnect).
pub fn resolve_hls_single_variant(net: &NetworkStreamInfo) -> Option<HlsMasterSelection> {
    if !net.is_http_url() || !net.url.to_ascii_lowercase().contains(".m3u8") {
        return None;
    }
    let ua = net.user_agent().unwrap_or_else(|| format!("TxCaster/{APP_VERSION}"));
    let client = Client::builder()
        .timeout(Duration::from_secs(8))
        .connect_timeout(Duration::from_secs(5))
        .user_agent(ua)
        .build()
        .ok()?;

    let mut req = client.get(&net.url);
    for (k, v) in &net.headers {
        if k.eq_ignore_ascii_case("user-agent")
            || k.eq_ignore_ascii_case("host")
            || k.eq_ignore_ascii_case("accept-encoding")
            || k.eq_ignore_ascii_case("content-length")
            || k.eq_ignore_ascii_case("connection")
        {
            continue;
        }
        let ck = NetworkStreamInfo::sanitize_header_part(k);
        let cv = NetworkStreamInfo::sanitize_header_part(v);
        if !ck.is_empty() && !cv.is_empty() {
            req = req.header(ck.as_str(), cv.as_str());
        }
    }

    let resp = req.send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let final_url = resp.url().to_string();
    let body = resp.text().ok()?;
    parse_hls_master_playlist(&body, &final_url)
}

/// Probes a network stream via `ffprobe` using the captured HTTP headers (`Referer`, `Cookie`,
/// `User-Agent`, etc.), selects the highest-quality HLS variant, and detects Live vs VOD.
pub fn probe_network_stream(mut stream: NetworkStreamInfo, ffprobe_bin: Option<&Path>) -> MediaInfo {
    let mut info = MediaInfo {
        path: PathBuf::from(&stream.url),
        duration: 0.0,
        video_codec: "h264".to_string(),
        video_codec_tag: String::new(),
        mp4_moov_at_end: false,
        is_hdr: false,
        width: 0,
        height: 0,
        fps: 0.0,
        video_bitrate_bps: 0,
        audio_codec: "aac".to_string(),
        audio_channels: 2,
        audio_bitrate_bps: 0,
        file_size: 0,
        audio_tracks: Vec::new(),
        embedded_subtitles: Vec::new(),
        chapters: Vec::new(),
        network: Some(stream.clone()),
    };

    // Fast-path for muxed HLS master playlists (e.g. volej.tv / Livebox / BunnyCDN):
    // reads resolution, codecs & bitrate directly from `#EXT-X-STREAM-INF` in ~40 ms without
    // opening a 4-variant `ffprobe` session storm that triggers CDN anti-sharing kicks.
    if let Some(sel) = resolve_hls_single_variant(&stream) {
        info.video_codec = sel.video_codec;
        info.audio_codec = sel.audio_codec;
        info.width = sel.width;
        info.height = sel.height;
        info.video_bitrate_bps = sel.bandwidth;
        info.audio_channels = 2;
        stream.is_live = true;
        stream.best_video_index = 0;
        stream.best_audio_index = Some(0);
        info.network = Some(stream);
        return info;
    }

    let Some(fp) = ffprobe_bin else {
        if stream.is_hls_or_dash() {
            stream.is_live = true;
            info.network = Some(stream);
        }
        return info;
    };

    let mut cmd = Command::new(fp);
    cmd.args(["-v", "quiet", "-print_format", "json"]);
    if stream.is_http_url() {
        cmd.args(["-rw_timeout", "12000000"]);
        if let Some(ua) = stream.user_agent() {
            cmd.args(["-user_agent", &ua]);
        }
        if let Some(hdrs) = stream.ffmpeg_headers_arg() {
            cmd.args(["-headers", &hdrs]);
        }
    }
    cmd.args(["-show_format", "-show_streams", "-show_programs"])
        .arg(&stream.url)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    apply_no_window(&mut cmd);

    let Ok(output) = cmd.output() else {
        stream.is_live = true;
        info.network = Some(stream);
        return info;
    };
    if !output.status.success() {
        // Still allow casting if ffprobe failed on a live/ephemeral stream — FFmpeg often succeeds
        stream.is_live = true;
        info.network = Some(stream);
        return info;
    }

    let json_str = String::from_utf8_lossy(&output.stdout);
    let Ok(parsed) = serde_json::from_str::<NetFfprobeOutput>(&json_str) else {
        stream.is_live = true;
        info.network = Some(stream);
        return info;
    };

    let mut format_bitrate_bps = 0u64;
    let mut format_name = String::new();
    if let Some(fmt) = parsed.format {
        if let Some(dur) = fmt.duration.and_then(|d| d.parse::<f64>().ok())
            && dur.is_finite()
            && dur > 0.0
        {
            info.duration = dur;
        }
        if let Some(br) = fmt.bit_rate.and_then(|b| b.parse::<u64>().ok()) {
            format_bitrate_bps = br;
        }
        if let Some(fnm) = fmt.format_name {
            format_name = fnm.to_ascii_lowercase();
        }
    }

    // Live detection: missing/zero duration, or short sliding-window HLS live playlist
    if info.duration <= 0.0 || (format_name.contains("hls") && info.duration < 90.0 && stream.is_live) {
        stream.is_live = true;
        info.duration = 0.0;
    }

    if let Some(streams) = parsed.streams {
        let (best_v_rel, best_a_rel, best_v_stream) =
            select_best_variant(&streams, parsed.programs.as_deref());
        stream.best_video_index = best_v_rel;
        stream.best_audio_index = best_a_rel;

        if let Some(vs) = best_v_stream {
            info.video_codec = vs
                .codec_name
                .unwrap_or_else(|| "h264".into())
                .to_ascii_lowercase();
            info.video_codec_tag = vs.codec_tag_string.unwrap_or_default().to_ascii_lowercase();
            let trc = vs.color_transfer.unwrap_or_default().to_ascii_lowercase();
            let prim = vs.color_primaries.unwrap_or_default().to_ascii_lowercase();
            info.is_hdr =
                matches!(trc.as_str(), "smpte2084" | "arib-std-b67") || prim.contains("2020");
            info.width = vs.width.unwrap_or(0);
            info.height = vs.height.unwrap_or(0);
            info.fps = parse_fps_str(vs.avg_frame_rate.as_deref())
                .or_else(|| parse_fps_str(vs.r_frame_rate.as_deref()))
                .unwrap_or(0.0);
            info.video_bitrate_bps = parse_u64_bitrate(vs.bit_rate.as_deref(), vs.tags.as_ref());
        }

        let mut audio_idx = 0usize;
        for s in streams {
            if s.codec_type.as_deref() == Some("audio") {
                let codec = s
                    .codec_name
                    .unwrap_or_else(|| "aac".into())
                    .to_ascii_lowercase();
                let channels = s.channels.unwrap_or(2);
                let bitrate_bps = parse_u64_bitrate(s.bit_rate.as_deref(), s.tags.as_ref());
                let tags = s.tags.unwrap_or_default();
                let get_tag = |k: &str| {
                    tags.iter()
                        .find(|(tk, _)| tk.eq_ignore_ascii_case(k))
                        .map(|(_, v)| v.trim().to_string())
                        .unwrap_or_default()
                };
                let is_default = s.disposition.and_then(|d| d.default).unwrap_or(0) != 0;
                let chosen = best_a_rel.unwrap_or(0);
                if audio_idx == chosen || (audio_idx == 0 && info.audio_tracks.is_empty()) {
                    info.audio_codec = codec.clone();
                    info.audio_channels = channels;
                    info.audio_bitrate_bps = bitrate_bps;
                }
                info.audio_tracks.push(AudioTrack {
                    audio_index: audio_idx,
                    codec_name: codec,
                    channels,
                    bitrate_bps,
                    language: get_tag("language"),
                    title: get_tag("title"),
                    is_default,
                });
                audio_idx += 1;
            }
        }
    }

    if info.video_bitrate_bps == 0 && format_bitrate_bps > info.audio_bitrate_bps {
        info.video_bitrate_bps = format_bitrate_bps.saturating_sub(info.audio_bitrate_bps);
    }

    info.network = Some(stream);
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_header_sanitization_and_formatting() {
        let net = NetworkStreamInfo {
            url: "https://vtv-prd-v.b-cdn.net/live/playlist.m3u8".to_string(),
            title: "Karlovarsko vs Kladno".to_string(),
            page_url: Some("https://volej.tv/match/4695406".to_string()),
            headers: vec![
                ("Referer".to_string(), "https://volej.tv/\r\nX-Injected: bad".to_string()),
                ("Origin".to_string(), "https://volej.tv".to_string()),
                ("User-Agent".to_string(), "Mozilla/5.0 Test".to_string()),
                ("Host".to_string(), "evil.example".to_string()),
                ("Cookie".to_string(), "sid=abc123".to_string()),
            ],
            is_live: true,
            best_video_index: 0,
            best_audio_index: None,
        };

        assert_eq!(net.user_agent().as_deref(), Some("Mozilla/5.0 Test"));
        let hdrs = net.ffmpeg_headers_arg().unwrap();
        assert!(hdrs.contains("Referer: https://volej.tv/X-Injected: bad\r\n"));
        assert!(hdrs.contains("Origin: https://volej.tv\r\n"));
        assert!(hdrs.contains("Cookie: sid=abc123\r\n"));
        assert!(!hdrs.contains("User-Agent:"));
        assert!(!hdrs.contains("Host:"));

        let mpv_hdrs = net.mpv_header_list();
        assert_eq!(mpv_hdrs.len(), 3);
        assert_eq!(net.display_host(), "volej.tv");
    }

    #[test]
    fn test_volej_tv_url_and_json_parsing() {
        assert_eq!(
            parse_volej_tv_match_id("https://volej.tv/match/4695406"),
            Some("4695406".to_string())
        );
        assert_eq!(
            parse_volej_tv_match_id("https://www.volej.tv/en/match/4695406?foo=1"),
            Some("4695406".to_string())
        );
        assert_eq!(parse_volej_tv_match_id("https://example.com/match/123"), None);

        // Login-gated live match (video_url: null)
        let gated_json = r#"{
            "competition_name": "ČEZ Extraliga muži",
            "home_team_id": 1,
            "guest_team_id": 2,
            "teams": [
                {"id": 1, "short_title": "ČEZ Karlovarsko"},
                {"id": 2, "short_title": "Kladno volejbal cz"}
            ],
            "videos": [],
            "livematch": {"video_url": null, "is_finished": null}
        }"#;
        let res = parse_volej_match_json(gated_json, "https://volej.tv/match/4695406").unwrap();
        match res {
            ResolvedWebStream::NeedsBrowserExtension { title, reason } => {
                assert!(title.contains("ČEZ Karlovarsko vs Kladno volejbal cz"));
                assert!(reason.contains("TxCaster Bridge"));
            }
            ResolvedWebStream::Ready(_) => panic!("Expected NeedsBrowserExtension for null video_url"),
        }

        // Active live match with video_url
        let live_json = r#"{
            "competition_name": "ČEZ Extraliga muži",
            "home_team_id": 1,
            "guest_team_id": 2,
            "teams": [
                {"id": 1, "short_title": "Karlovarsko"},
                {"id": 2, "short_title": "Kladno"}
            ],
            "videos": [],
            "livematch": {"video_url": "https://vtv-prd-v.b-cdn.net/kar/playlist.m3u8", "is_finished": false}
        }"#;
        let res2 = parse_volej_match_json(live_json, "https://volej.tv/match/4695406").unwrap();
        match res2 {
            ResolvedWebStream::Ready(info) => {
                assert_eq!(info.url, "https://vtv-prd-v.b-cdn.net/kar/playlist.m3u8");
                assert!(info.is_live);
                assert!(info.title.contains("Karlovarsko vs Kladno"));
            }
            _ => panic!("Expected Ready for live video_url"),
        }

        // VOD replay picking highest quality
        let vod_json = r#"{
            "title": "Final Replay",
            "videos": [{
                "qualities": [
                    {"quality": "1500", "cloud_front_path": "https://cdn.example/480p.m3u8"},
                    {"quality": "6000", "cloud_front_path": "https://cdn.example/1080p.m3u8"}
                ]
            }]
        }"#;
        let res3 = parse_volej_match_json(vod_json, "https://volej.tv/match/999").unwrap();
        match res3 {
            ResolvedWebStream::Ready(info) => {
                assert_eq!(info.url, "https://cdn.example/1080p.m3u8");
                assert!(!info.is_live);
            }
            _ => panic!("Expected Ready for VOD replay"),
        }
    }

    #[test]
    fn test_select_best_hls_variant_picks_1080p_over_first_360p() {
        let streams = vec![
            NetFfprobeStream {
                index: Some(0),
                codec_type: Some("video".into()),
                codec_name: Some("h264".into()),
                codec_tag_string: None,
                color_transfer: None,
                color_primaries: None,
                width: Some(640),
                height: Some(360),
                channels: None,
                avg_frame_rate: Some("25/1".into()),
                r_frame_rate: None,
                bit_rate: Some("800000".into()),
                tags: None,
                disposition: None,
            },
            NetFfprobeStream {
                index: Some(1),
                codec_type: Some("audio".into()),
                codec_name: Some("aac".into()),
                codec_tag_string: None,
                color_transfer: None,
                color_primaries: None,
                width: None,
                height: None,
                channels: Some(2),
                avg_frame_rate: None,
                r_frame_rate: None,
                bit_rate: Some("128000".into()),
                tags: None,
                disposition: None,
            },
            NetFfprobeStream {
                index: Some(2),
                codec_type: Some("video".into()),
                codec_name: Some("h264".into()),
                codec_tag_string: None,
                color_transfer: None,
                color_primaries: None,
                width: Some(1920),
                height: Some(1080),
                channels: None,
                avg_frame_rate: Some("50/1".into()),
                r_frame_rate: None,
                bit_rate: Some("6000000".into()),
                tags: None,
                disposition: None,
            },
            NetFfprobeStream {
                index: Some(3),
                codec_type: Some("audio".into()),
                codec_name: Some("aac".into()),
                codec_tag_string: None,
                color_transfer: None,
                color_primaries: None,
                width: None,
                height: None,
                channels: Some(2),
                avg_frame_rate: None,
                r_frame_rate: None,
                bit_rate: Some("192000".into()),
                tags: None,
                disposition: None,
            },
        ];
        let programs = vec![
            NetFfprobeProgram {
                streams: Some(vec![streams[0].clone(), streams[1].clone()]),
            },
            NetFfprobeProgram {
                streams: Some(vec![streams[2].clone(), streams[3].clone()]),
            },
        ];

        let (best_v, best_a, vs) = select_best_variant(&streams, Some(&programs));
        assert_eq!(best_v, 1);
        assert_eq!(best_a, Some(1));
        assert_eq!(vs.unwrap().width, Some(1920));
    }

    #[test]
    fn test_external_cast_request_json_and_direct_resolve() {
        let json = r#"{
            "url": "https://127.0.0.1:1/live/master.m3u8?token=xyz",
            "title": "ČEZ Karlovarsko vs Kladno — VOLEJ.TV",
            "page_url": "https://volej.tv/match/4695406",
            "headers": {
                "Referer": "https://volej.tv/",
                "Origin": "https://volej.tv"
            },
            "target": "tv",
            "autoplay": true
        }"#;
        let req: ExternalCastRequest = serde_json::from_str(json).unwrap();
        assert!(is_supported_stream_url(&req.url));
        assert!(looks_like_direct_stream_url(&req.url));
        assert_eq!(req.target.as_deref(), Some("tv"));
        assert_eq!(req.autoplay, Some(true));

        let resolved = resolve_web_url(
            &req.url,
            None,
            req.headers.into_iter().collect(),
            req.title.as_deref(),
            req.page_url.as_deref(),
            true,
        )
        .unwrap();
        match resolved {
            ResolvedWebStream::Ready(net) => {
                assert_eq!(net.title, "ČEZ Karlovarsko vs Kladno — VOLEJ.TV");
                assert_eq!(net.display_host(), "volej.tv");
                assert!(net.ffmpeg_headers_arg().unwrap().contains("Referer: https://volej.tv/\r\n"));
            }
            _ => panic!("Expected Ready"),
        }

        assert!(resolve_web_url("javascript:alert(1)", None, vec![], None, None, false).is_err());
    }

    #[test]
    fn test_parse_hls_master_playlist_selects_best_variant_and_respects_separate_audio() {
        let livebox = r#"#EXTM3U
#EXT-X-VERSION:3
#EXT-X-STREAM-INF:BANDWIDTH=928000,CODECS="avc1.42001e,mp4a.40.2",RESOLUTION=640x360
https://n7.cho2.livebox.cz/cvfem-delayed/abc/amlst:kar/chunklist_b928000.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=5128000,CODECS="avc1.4d0028,mp4a.40.2",RESOLUTION=1920x1080
https://n7.cho2.livebox.cz/cvfem-delayed/abc/amlst:kar/chunklist_b5128000.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2628000,CODECS="avc1.4d001f,mp4a.40.2",RESOLUTION=1280x720
chunklist_b2628000.m3u8
"#;
        let sel = parse_hls_master_playlist(
            livebox,
            "https://n7.cho2.livebox.cz/cvfem-delayed/amlst:kar/playlist.m3u8",
        )
        .unwrap();
        assert_eq!(sel.width, 1920);
        assert_eq!(sel.height, 1080);
        assert_eq!(sel.bandwidth, 5_128_000);
        assert_eq!(sel.video_codec, "h264");
        assert_eq!(sel.audio_codec, "aac");
        assert!(sel.variant_url.ends_with("chunklist_b5128000.m3u8"));

        // Separate audio playlist -> must return None so FFmpeg reads master and muxes both
        let separate_audio = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="Czech",URI="audio.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,AUDIO="aud"
video_1080p.m3u8
"#;
        assert!(
            parse_hls_master_playlist(separate_audio, "https://cdn.example/master.m3u8").is_none()
        );
    }

    #[test]
    fn test_detect_drm_in_manifest_flags_widevine_but_allows_plain_hls() {
        let vbtv_mpd = r#"<MPD xmlns:cenc="urn:mpeg:cenc:2013"><ContentProtection value="cenc" cenc:default_KID="965E35CB-5655-41BC-D5ED-C4AE983AC625"></ContentProtection></MPD>"#;
        assert!(detect_drm_in_manifest(vbtv_mpd).is_some());

        let clear_mpd = r#"<MPD><Period><AdaptationSet mimeType="video/mp4"></AdaptationSet></Period></MPD>"#;
        assert!(detect_drm_in_manifest(clear_mpd).is_none());

        let aes128_hls = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://cdn.example/key\"\nseg1.ts\n";
        assert!(detect_drm_in_manifest(aes128_hls).is_none());

        let fairplay_hls = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,KEYFORMAT=\"com.apple.streamingkeydelivery\"\n";
        assert!(detect_drm_in_manifest(fairplay_hls).is_some());
    }
}
