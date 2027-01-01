use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::APP_VERSION;
use crate::net_utils::format_hms;
use crate::subtitles::PreparedSubtitle;
use crate::upscale::{
    GpuCapabilities, TvUpscaleBackend, TvUpscaleQuality, TvUpscaleSettings,
    compute_tv_upscale_dims, stage_tv_libplacebo_shader,
};

/// Fast slice-threaded HDR10/HLG -> Rec.709 SDR tone-mapping chain used during Smart TV
/// Subtitle Burn-in so 4K HDR movies keep rich contrast & colors instead of washing out to grey.
pub const HDR_TO_SDR_TONEMAP_VF: &str =
    "zscale=t=linear:npl=100,format=gbrpf32le,tonemap=tonemap=hable:desat=0,zscale=p=bt709:t=bt709:m=bt709:r=tv,format=yuv420p";

/// Maximum audio sample rate (Hz) universally supported by Smart TV DLNA decoders
/// (Samsung Tizen, LG webOS, TCL, Sony, Hisense). Hi-res 88.2 / 96 / 192 kHz tracks must be
/// transcoded & resampled to 48 kHz or TVs fail to decode audio / play silently.
pub const MAX_TV_AUDIO_SAMPLE_RATE: u32 = 48_000;

const INCOMPATIBLE_AUDIO: &[&str] = &[
    "dts", "dca", "truehd", "mlp", "vorbis", "opus", "flac", "alac", "ape", "wavpack", "tta",
    "tak", "wmalossless", "wmapro", "wmav1", "wmav2", "wmavoice", "amr_nb", "amr_wb", "cook",
    "ra_144", "ra_288", "sipr", "nellymoser", "speex", "musepack7", "musepack8", "atrac1",
    "atrac3", "atrac3p", "ac4",
];

/// Returns `true` when an audio codec or sample rate is unsupported by Smart TV DLNA decoders
/// (e.g. DTS, TrueHD, any raw PCM like `pcm_s24le`/`pcm_s16le`/`pcm_bluray`, FLAC, Opus,
/// or hi-res > 48 kHz tracks such as 88.2 / 96 / 192 kHz).
pub fn is_audio_incompatible_for_tv(codec_name: &str, sample_rate: u32) -> bool {
    if sample_rate > MAX_TV_AUDIO_SAMPLE_RATE {
        return true;
    }
    let lower = codec_name.to_ascii_lowercase();
    lower.starts_with("pcm_")
        || lower.starts_with("adpcm_")
        || lower.starts_with("dsd_")
        || INCOMPATIBLE_AUDIO.contains(&lower.as_str())
}
/// Legacy video codecs unsupported by modern Smart TVs (Samsung Tizen, TCL, LG webOS dropped
/// DivX/XviD/MPEG-4 ASP & WMV) — transcoded on the fly to universal H.264.
const INCOMPATIBLE_VIDEO: &[&str] = &[
    "mpeg4", "msmpeg4v1", "msmpeg4v2", "msmpeg4v3", "msmpeg4", "wmv1", "wmv2", "wmv3", "vc1",
    "flv1", "vp6", "vp6f", "theora", "mpeg1video", "h263", "rv10", "rv20", "rv30", "rv40",
    "mjpeg", "indeo3", "cinepak",
];
/// Containers that frequently lack per-packet PTS (e.g. XviD/DivX packed-B-frame AVIs) and
/// require `-fflags +genpts` so the Matroska muxer never aborts with "unknown timestamp".
const LEGACY_GENPTS_EXTS: &[&str] = &["avi", "mpg", "mpeg", "vob", "wmv", "asf", "flv", "divx"];
const DIRECT_PLAY_EXTS: &[&str] = &["mp4", "mkv", "m4v", "ts", "m2ts"];

const TEXT_SUBTITLE_CODECS: &[&str] = &[
    "subrip", "srt", "ass", "ssa", "webvtt", "mov_text", "text", "utf8",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedSubtitle {
    /// Subtitle-relative stream index (`0` for `0:s:0`, `1` for `0:s:1`, etc.)
    pub sub_index: usize,
    pub codec_name: String,
    pub language: String,
    pub title: String,
    pub is_default: bool,
    pub is_forced: bool,
    pub is_sdh: bool,
    pub is_text: bool,
}

impl EmbeddedSubtitle {
    pub fn display_label(&self) -> String {
        let mut parts = vec![format!("[MKV #{}]", self.sub_index + 1)];
        if !self.language.is_empty() && self.language != "und" {
            parts.push(self.language.to_uppercase());
        }
        if !self.title.is_empty() {
            parts.push(format!("· {}", self.title));
        }
        let codec_tag = match self.codec_name.as_str() {
            "subrip" | "srt" => "SRT",
            "ass" | "ssa" => "ASS",
            "mov_text" => "TX3G",
            "webvtt" => "VTT",
            "hdmv_pgs_subtitle" => "PGS",
            "dvd_subtitle" => "DVD",
            "dvb_subtitle" => "DVB",
            other => other,
        };
        if self.is_text {
            parts.push(format!("({codec_tag})"));
        } else {
            parts.push(format!("({codec_tag} · Burn-in)"));
        }
        if self.is_sdh && !self.title.to_lowercase().contains("sdh") {
            parts.push("[SDH]".to_string());
        }
        if self.is_forced && !self.title.to_lowercase().contains("forced") {
            parts.push("[Forced]".to_string());
        }
        if self.is_default {
            parts.push("[Default]".to_string());
        }
        parts.join(" ")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubtitleBgStyle {
    OutlineShadow,
    OpaqueBox,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtitleStyle {
    pub font_name: String,
    pub custom_font_path: Option<PathBuf>,
    pub font_size: u16,
    pub color_rgb: [u8; 3],
    pub bold: bool,
    pub bg_style: SubtitleBgStyle,
    pub outline: u8,
    pub margin_v: u16,
}

impl Default for SubtitleStyle {
    fn default() -> Self {
        Self {
            font_name: "Arial".to_string(),
            custom_font_path: None,
            font_size: 22,
            color_rgb: [255, 255, 255],
            bold: false,
            bg_style: SubtitleBgStyle::OutlineShadow,
            outline: 2,
            margin_v: 28,
        }
    }
}

impl SubtitleStyle {
    pub const PRESET_FONTS: &'static [&'static str] = &[
        "Arial",
        "Segoe UI",
        "Verdana",
        "Tahoma",
        "Trebuchet MS",
        "Calibri",
        "Roboto",
        "Noto Sans",
        "Helvetica",
        "Georgia",
        "Consolas",
    ];

    pub const COLOR_PRESETS: &'static [(&'static str, [u8; 3])] = &[
        ("White", [255, 255, 255]),
        ("Yellow", [255, 230, 77]),
        ("Cream", [255, 245, 214]),
        ("Cyan", [140, 232, 255]),
        ("Silver", [214, 220, 229]),
    ];

    pub fn sanitized_font_name(&self) -> String {
        let cleaned: String = self
            .font_name
            .chars()
            .filter(|c| {
                !c.is_control()
                    && !matches!(c, '\'' | ',' | ':' | '\\' | ';' | '[' | ']' | '=')
            })
            .collect();
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            "Arial".to_string()
        } else {
            trimmed.to_string()
        }
    }

    pub fn ass_primary_colour(&self) -> String {
        let [r, g, b] = self.color_rgb;
        format!("&H00{b:02X}{g:02X}{r:02X}")
    }

    /// Builds an ASS `force_style` value for FFmpeg's `subtitles` (`libass`) filter.
    pub fn to_ass_force_style(&self) -> String {
        let font = self.sanitized_font_name();
        let size = self.font_size.clamp(12, 48);
        let primary = self.ass_primary_colour();
        let bold = if self.bold { -1 } else { 0 };
        let margin_v = self.margin_v.clamp(8, 90);

        match self.bg_style {
            SubtitleBgStyle::OutlineShadow => {
                let outline = self.outline.min(4);
                format!(
                    "FontName={font},FontSize={size},PrimaryColour={primary},OutlineColour=&H00000000,BackColour=&H80000000,BorderStyle=1,Outline={outline},Shadow=1,Bold={bold},MarginV={margin_v}"
                )
            }
            SubtitleBgStyle::OpaqueBox => {
                let pad = self.outline.clamp(1, 4) + 1;
                format!(
                    "FontName={font},FontSize={size},PrimaryColour={primary},OutlineColour=&H66000000,BackColour=&H66000000,BorderStyle=3,Outline={pad},Shadow=0,Bold={bold},MarginV={margin_v}"
                )
            }
        }
    }

    pub fn summary_badge(&self) -> String {
        let name = self.sanitized_font_name();
        let short_name = if name.chars().count() > 14 {
            let prefix: String = name.chars().take(13).collect();
            format!("{prefix}…")
        } else {
            name
        };
        format!("{short_name} {}pt", self.font_size.clamp(12, 48))
    }

    /// If a custom `.ttf`/`.otf` file is configured and readable, stages it into a content-hashed
    /// subdirectory under `temp_dir/fonts/` without deleting in-use font directories (preventing
    /// Windows file-lock races during rapid stream restarts), returning the relative `fonts/...` dir.
    pub fn stage_custom_font_dir(&self, temp_dir: &Path) -> Option<String> {
        let src = self.custom_font_path.as_ref()?;
        if !src.is_file() {
            return None;
        }
        let meta = fs::metadata(src).ok()?;
        let ext = src
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| matches!(e.to_ascii_lowercase().as_str(), "ttf" | "otf" | "ttc"))
            .unwrap_or("ttf")
            .to_ascii_lowercase();
        // Deterministic lightweight hash of path + size so unchanged fonts reuse the exact dir
        // and changing fonts stages into a fresh sibling dir without removing locked files.
        let mut h: u64 = 0xcbf29ce484222325 ^ meta.len();
        for b in src.to_string_lossy().as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        let sub_dir_name = format!("f_{h:016x}");
        let rel_dir = format!("fonts/{sub_dir_name}");
        let fonts_dir = temp_dir.join("fonts").join(&sub_dir_name);
        if fs::create_dir_all(&fonts_dir).is_err() {
            return None;
        }
        let dst = fonts_dir.join(format!("custom_font.{ext}"));
        if let Ok(dst_meta) = fs::metadata(&dst)
            && dst_meta.is_file()
            && dst_meta.len() == meta.len()
        {
            return Some(rel_dir);
        }
        let tmp = fonts_dir.join(format!(".font_{}.tmp", &Uuid::new_v4().simple().to_string()[..8]));
        if fs::copy(src, &tmp).is_err() {
            let _ = fs::remove_file(&tmp);
            return None;
        }
        if fs::rename(&tmp, &dst).is_err() {
            let _ = fs::remove_file(&tmp);
            if !dst.is_file() {
                return None;
            }
        }
        Some(rel_dir)
    }

    #[allow(dead_code)]
    pub fn stage_custom_font(&self, temp_dir: &Path) -> bool {
        self.stage_custom_font_dir(temp_dir).is_some()
    }
}

/// Escapes a value for FFmpeg two-level filtergraph + option syntax:
/// normalizes Windows `\` separators to `/` and applies two-level escaping for `:`, `'`, `=`,
/// plus filtergraph-level escaping for `,`, `[`, `]`, `;` so arbitrary paths never break
/// `subtitles=` / `ass=` / `fontsdir=` filter parsing.
fn escape_ffmpeg_filter_value(val: &str) -> String {
    let mut out = String::with_capacity(val.len() + 16);
    for ch in val.chars() {
        if ch.is_control() {
            continue;
        }
        match ch {
            '\\' => out.push('/'),
            ':' => out.push_str(r"\\:"),
            '\'' => out.push_str(r"\\\'"),
            '=' => out.push_str(r"\\="),
            ',' | '[' | ']' | ';' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Reads the OpenType / TrueType `name` table (NameID 1: Font Family) from a `.ttf`/`.otf`/`.ttc` file.
pub fn read_ttf_family_name(path: &Path) -> Option<String> {
    const MAX_FONT_FILE_BYTES: u64 = 64 * 1024 * 1024;
    let meta = fs::metadata(path).ok()?;
    if meta.len() > MAX_FONT_FILE_BYTES {
        return None;
    }
    let data = fs::read(path).ok()?;
    parse_sfnt_family_name(&data)
}

fn parse_sfnt_family_name(data: &[u8]) -> Option<String> {
    let read_u16 = |off: usize| -> Option<u16> {
        let end = off.checked_add(2)?;
        let b = data.get(off..end)?;
        Some(u16::from_be_bytes([b[0], b[1]]))
    };
    let read_u32 = |off: usize| -> Option<u32> {
        let end = off.checked_add(4)?;
        let b = data.get(off..end)?;
        Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };

    let tag = data.get(0..4)?;
    let font_off = if tag == b"ttcf" {
        read_u32(12)? as usize
    } else {
        0usize
    };

    let num_tables = read_u16(font_off.checked_add(4)?)? as usize;
    let mut name_table_off = None;
    for i in 0..num_tables {
        let rec = font_off.checked_add(12)?.checked_add(i.checked_mul(16)?)?;
        let rec_end = rec.checked_add(4)?;
        if data.get(rec..rec_end)? == b"name" {
            name_table_off = Some(read_u32(rec.checked_add(8)?)? as usize);
            break;
        }
    }
    let name_off = name_table_off?;
    let count = read_u16(name_off.checked_add(2)?)? as usize;
    let storage_off = name_off.checked_add(read_u16(name_off.checked_add(4)?)? as usize)?;

    let mut unicode_fallback: Option<String> = None;
    let mut mac_fallback: Option<String> = None;
    for i in 0..count {
        let Some(rec) = name_off
            .checked_add(6)
            .and_then(|b| b.checked_add(i.checked_mul(12)?))
        else {
            break;
        };
        let (Some(platform_id), Some(encoding_id), Some(lang_id), Some(name_id), Some(length), Some(rel_off)) = (
            read_u16(rec),
            rec.checked_add(2).and_then(read_u16),
            rec.checked_add(4).and_then(read_u16),
            rec.checked_add(6).and_then(read_u16),
            rec.checked_add(8).and_then(read_u16).map(|v| v as usize),
            rec.checked_add(10).and_then(read_u16).map(|v| v as usize),
        ) else {
            break;
        };

        if name_id != 1 || length == 0 {
            continue;
        }
        let Some(str_off) = storage_off.checked_add(rel_off) else {
            continue;
        };
        let Some(str_end) = str_off.checked_add(length) else {
            continue;
        };
        let Some(raw) = data.get(str_off..str_end) else {
            continue;
        };

        // Prefer Windows Unicode BMP en-US (platform 3, lang 0x0409), then any Windows/Unicode BMP
        if (platform_id == 3 && (encoding_id == 1 || encoding_id == 10)) || platform_id == 0 {
            let units: Vec<u16> = raw
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            let decoded = String::from_utf16_lossy(&units).trim().to_string();
            if !decoded.is_empty() {
                if platform_id == 3 && lang_id == 0x0409 {
                    return Some(decoded);
                }
                if unicode_fallback.is_none() {
                    unicode_fallback = Some(decoded);
                }
            }
        } else if platform_id == 1 && encoding_id == 0 && mac_fallback.is_none() {
            let decoded: String = raw.iter().map(|&b| b as char).collect();
            let trimmed = decoded.trim().to_string();
            if !trimmed.is_empty() {
                mac_fallback = Some(trimmed);
            }
        }
    }

    unicode_fallback.or(mac_fallback)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTrack {
    /// Audio-relative stream index (`0` for `0:a:0`, `1` for `0:a:1`, etc.)
    pub audio_index: usize,
    pub codec_name: String,
    pub channels: u32,
    pub sample_rate: u32,
    pub bitrate_bps: u64,
    pub language: String,
    pub title: String,
    pub is_default: bool,
}

impl AudioTrack {
    pub fn needs_transcode(&self) -> bool {
        is_audio_incompatible_for_tv(&self.codec_name, self.sample_rate)
    }

    pub fn display_label(&self) -> String {
        let mut parts = vec![format!("[#{}]", self.audio_index + 1)];
        if !self.language.is_empty() && self.language != "und" {
            parts.push(self.language.to_uppercase());
        }
        parts.push(format!("{} {}ch", self.codec_name.to_uppercase(), self.channels));
        if self.sample_rate > MAX_TV_AUDIO_SAMPLE_RATE {
            parts.push(format!("{}kHz", self.sample_rate / 1000));
        }
        if self.bitrate_bps >= 1_000 {
            parts.push(format!("{}k", (self.bitrate_bps as f64 / 1000.0).round() as u64));
        }
        if !self.title.is_empty() {
            let short_title = if self.title.chars().count() > 32 {
                let prefix: String = self.title.chars().take(31).collect();
                format!("{prefix}…")
            } else {
                self.title.clone()
            };
            parts.push(format!("· {short_title}"));
        }
        if self.needs_transcode() {
            parts.push("[Transcode]".to_string());
        }
        if self.is_default {
            parts.push("[Default]".to_string());
        }
        parts.join(" ")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoChapter {
    pub title: String,
    pub start_sec: f64,
    pub end_sec: f64,
}

#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub path: PathBuf,
    pub duration: f64,
    pub start_time: f64,
    pub video_codec: String,
    pub video_codec_tag: String,
    pub mp4_moov_at_end: bool,
    pub is_hdr: bool,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub video_bitrate_bps: u64,
    pub audio_codec: String,
    pub audio_channels: u32,
    pub audio_sample_rate: u32,
    pub audio_bitrate_bps: u64,
    pub file_size: u64,
    pub audio_tracks: Vec<AudioTrack>,
    pub embedded_subtitles: Vec<EmbeddedSubtitle>,
    pub chapters: Vec<VideoChapter>,
}

impl MediaInfo {
    /// Detects MP4/MOV/M4V files that trigger A/V drift or Range-probe stalls on Samsung Tizen /
    /// Smart TV native HTTP MP4 demuxers:
    /// - `hev1`-tagged HEVC-in-MP4 (instead of standard `hvc1`)
    /// - Non-faststart MP4 where the `moov` atom sits after `mdat` (at EOF)
    ///
    /// Losslessly remuxing these via FFmpeg (`-c:v copy -c:a copy` into Matroska) keeps 100%
    /// video/audio quality while eliminating TV A/V sync drift.
    pub fn mp4_needs_safe_remux(&self) -> Option<&'static str> {
        let ext = self
            .path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if !matches!(ext.as_str(), "mp4" | "m4v" | "mov") {
            return None;
        }
        let is_hev1 = self.video_codec.eq_ignore_ascii_case("hevc")
            && self.video_codec_tag.eq_ignore_ascii_case("hev1");
        match (is_hev1, self.mp4_moov_at_end) {
            (true, true) => Some("HEV1 + non-faststart MP4"),
            (true, false) => Some("HEV1 MP4"),
            (false, true) => Some("non-faststart MP4 (moov at end)"),
            (false, false) => None,
        }
    }

    pub fn audio_track(&self, idx: usize) -> Option<&AudioTrack> {
        self.audio_tracks.get(idx).or_else(|| self.audio_tracks.first())
    }

    pub fn audio_needs_transcode_for(&self, idx: usize) -> bool {
        if let Some(tr) = self.audio_track(idx) {
            tr.needs_transcode()
        } else {
            self.audio_needs_transcode()
        }
    }

    pub fn audio_needs_transcode(&self) -> bool {
        is_audio_incompatible_for_tv(&self.audio_codec, self.audio_sample_rate)
    }

    pub fn video_needs_transcode(&self) -> bool {
        let lower = self.video_codec.to_lowercase();
        INCOMPATIBLE_VIDEO.contains(&lower.as_str())
    }

    pub fn needs_genpts(&self) -> bool {
        let ext = self
            .path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        LEGACY_GENPTS_EXTS.contains(&ext.as_str()) || self.video_needs_transcode()
    }

    pub fn chapter_at(&self, pos_sec: f64) -> Option<&VideoChapter> {
        self.chapters
            .iter()
            .rev()
            .find(|c| pos_sec + 0.25 >= c.start_sec)
    }

    pub fn next_chapter_after(&self, pos_sec: f64) -> Option<&VideoChapter> {
        self.chapters
            .iter()
            .find(|c| c.start_sec > pos_sec + 1.5)
    }

    pub fn summary(&self) -> String {
        let res = if self.width > 0 && self.height > 0 {
            format!("{}x{}", self.width, self.height)
        } else {
            "?".to_string()
        };
        let dur = if self.duration > 0.0 {
            format_hms(self.duration)
        } else {
            "unknown".to_string()
        };
        let sr = if self.audio_sample_rate > MAX_TV_AUDIO_SAMPLE_RATE {
            format!(" {}kHz", self.audio_sample_rate / 1000)
        } else {
            String::new()
        };
        let warn = if self.audio_needs_transcode() {
            " [transcode audio]"
        } else {
            ""
        };
        format!(
            "Video: {} ({res}) | Audio: {} ({}ch{sr}){warn} | Duration: {dur}",
            self.video_codec.to_uppercase(),
            self.audio_codec.to_uppercase(),
            self.audio_channels
        )
    }
}

/// Audiophile 5.1/7.1 -> 2.0 stereo downmix filter:
/// - `clev=1.414` (+3 dB Center channel boost so dialogue stays crystal clear)
/// - `slev=0.5` (-6 dB surrounds for clean spatial ambience without drowning voices)
/// - `lfe_mix_level=0.35` (preserves .1 subwoofer punch instead of discarding LFE)
/// - `rematrix_maxval=1.0` (automatic peak normalization to prevent clipping)
///
/// Safe no-op on 2.0 stereo sources.
pub const DIALOGUE_DOWNMIX_AF: &str =
    "aresample=ochl=stereo:clev=1.414:slev=0.5:lfe_mix_level=0.35:rematrix_maxval=1.0";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioTarget {
    Ac3,
    Aac,
    Stereo20,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContainerFormat {
    Matroska,
    MpegTs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum HwAccel {
    NvencCuda,
    Qsv,
    Amf,
    Vaapi,
    VideoToolbox,
    Cpu,
}

impl HwAccel {
    pub fn label(self) -> &'static str {
        match self {
            HwAccel::NvencCuda => "NVENC GPU",
            HwAccel::Qsv => "Intel QSV",
            HwAccel::Amf => "AMD AMF",
            HwAccel::Vaapi => "VAAPI GPU",
            HwAccel::VideoToolbox => "Apple GPU",
            HwAccel::Cpu => "CPU",
        }
    }

    pub fn is_gpu(self) -> bool {
        !matches!(self, HwAccel::Cpu)
    }
}

/// Runs a subprocess while draining stdout/stderr concurrently on helper threads (preventing
/// pipe buffer deadlocks), enforcing both a hard watchdog `timeout` and optional cooperative
/// `cancel` flag, and killing + reaping the child on timeout or cancellation.
pub(crate) fn run_cmd_output_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<std::process::Output, String> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("Operation cancelled by user.".to_string());
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn subprocess: {e}"))?;

    let stdout_handle = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut err| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err.read_to_end(&mut buf);
            buf
        })
    });

    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = stdout_handle {
                let _ = h.join();
            }
            if let Some(h) = stderr_handle {
                let _ = h.join();
            }
            return Err("Operation cancelled by user.".to_string());
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stdout_handle {
                        let _ = h.join();
                    }
                    if let Some(h) = stderr_handle {
                        let _ = h.join();
                    }
                    return Err(format!("Subprocess timed out after {}s.", timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stdout_handle {
                    let _ = h.join();
                }
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                return Err(format!("Failed waiting for subprocess: {e}"));
            }
        }
    };

    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// Runs a short probe command with a hard watchdog timeout so a hung GPU driver or stalled NAS
/// mount can never block background capability probing indefinitely.
pub fn run_cmd_status_with_timeout(cmd: &mut Command, timeout: Duration) -> bool {
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn list_vaapi_devices() -> Vec<String> {
    if let Ok(entries) = fs::read_dir("/dev/dri") {
        let mut nodes: Vec<String> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.starts_with("renderD").then(|| format!("/dev/dri/{name}"))
            })
            .collect();
        nodes.sort();
        if !nodes.is_empty() {
            return nodes;
        }
    }
    vec!["/dev/dri/renderD128".to_string()]
}

static WORKING_VAAPI_DEVICE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Returns the best working Linux DRM render node (`/dev/dri/renderD128`, `renderD129`, etc.) for VAAPI.
pub fn find_vaapi_device() -> String {
    if let Some(dev) = WORKING_VAAPI_DEVICE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        && Path::new(&dev).exists()
    {
        return dev;
    }
    list_vaapi_devices()
        .into_iter()
        .next()
        .unwrap_or_else(|| "/dev/dri/renderD128".to_string())
}

fn test_vaapi_encoder_on_device(ffmpeg_bin: &Path, encoder: &str, dev: &str) -> bool {
    if !Path::new(dev).exists() {
        return false;
    }
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-init_hw_device",
        &format!("vaapi=va:{dev}"),
        "-filter_hw_device",
        "va",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=320x180:d=0.1",
        "-vf",
        "format=nv12,hwupload",
        "-c:v",
        encoder,
        "-f",
        "null",
        "-",
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    apply_no_window(&mut cmd);
    run_cmd_status_with_timeout(&mut cmd, Duration::from_secs(6))
}

/// Probes whether a Linux VAAPI encoder (`h264_vaapi` / `hevc_vaapi`) can initialize on ANY
/// available `/dev/dri/renderD*` node (handles dual-GPU machines where `renderD128` is NVIDIA
/// and `renderD129` is Intel/AMD), caching the working device path for streaming.
pub fn test_vaapi_encoder(ffmpeg_bin: &Path, encoder: &str) -> bool {
    for dev in list_vaapi_devices() {
        if test_vaapi_encoder_on_device(ffmpeg_bin, encoder, &dev) {
            *WORKING_VAAPI_DEVICE.lock().unwrap_or_else(|e| e.into_inner()) = Some(dev);
            return true;
        }
    }
    false
}

/// Probes available GPU H.264 hardware encoders in ~150 ms so 4K Burn-in and PGS overlay
/// run at 8–11× real-time instead of stalling on CPU software encoding.
pub fn detect_hw_accel(ffmpeg_bin: &Path) -> HwAccel {
    #[cfg(target_os = "macos")]
    let candidates: &[(&str, &[&str], HwAccel)] =
        &[("h264_videotoolbox", &[], HwAccel::VideoToolbox)];

    #[cfg(not(target_os = "macos"))]
    let candidates: &[(&str, &[&str], HwAccel)] = &[
        // Verify `-preset p2` works so legacy FFmpeg/drivers lacking p1-p7 presets don't fail mid-stream
        ("h264_nvenc", &["-preset", "p2"], HwAccel::NvencCuda),
        ("h264_qsv", &[], HwAccel::Qsv),
        ("h264_amf", &[], HwAccel::Amf),
    ];

    for &(encoder, extra, accel) in candidates {
        let mut cmd = Command::new(ffmpeg_bin);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=320x180:d=0.1",
            "-c:v",
            encoder,
        ]);
        cmd.args(extra);
        cmd.args(["-f", "null", "-"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        apply_no_window(&mut cmd);

        if run_cmd_status_with_timeout(&mut cmd, Duration::from_secs(6)) {
            return accel;
        }
    }

    #[cfg(target_os = "linux")]
    if test_vaapi_encoder(ffmpeg_bin, "h264_vaapi") {
        return HwAccel::Vaapi;
    }

    HwAccel::Cpu
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoEncodeProfile {
    Standard,
    UpscaleHevc,
    UpscaleH264,
}

#[derive(Debug, Clone)]
pub struct StreamSession {
    pub token: String,
    pub media: MediaInfo,
    pub subtitle: Option<PreparedSubtitle>,
    /// Embedded bitmap subtitle stream index (`0:s:{idx}`) for overlay burn-in (e.g. Blu-ray PGS / DVD).
    pub embedded_bitmap_sub: Option<usize>,
    pub burn_in: bool,
    /// When burning subtitles into an HDR10/HLG video for Smart TV (8-bit SDR H.264 output),
    /// automatically applies fast HDR -> Rec.709 SDR tone-mapping (`zscale` + `tonemap=hable`)
    /// so colors stay vivid instead of washed-out grey.
    pub hdr_tonemap_burn_in: bool,
    pub subtitle_style: SubtitleStyle,
    pub hw_accel: HwAccel,
    pub gpu_caps: GpuCapabilities,
    pub tv_upscale: TvUpscaleSettings,
    pub selected_audio_index: usize,
    /// Manual A/V sync offset in milliseconds (`+` delays audio, `-` advances audio; clamped ±10s).
    pub audio_delay_ms: i32,
    pub force_ffmpeg: bool,
    /// Set when resuming a Direct Play file from `start_sec > 0.5` via server-side FFmpeg `-ss`:
    /// ensures MIME type, container extension, and DLNA flags match the remuxed stream without
    /// forcing unnecessary audio transcoding.
    pub server_side_seek: bool,
    /// Server-side FFmpeg seek offset (seconds). Stored in the session rather than a `?start=` URL
    /// query parameter so Smart TVs (TCL, Samsung, LG) always see a clean `.mkv`/`.ts` URI.
    pub start_sec: f64,
    pub audio_target: AudioTarget,
    pub container_format: ContainerFormat,
    pub stream_cache_mb: u32,
    pub ffmpeg_bin: Option<PathBuf>,
    pub temp_dir: PathBuf,
}

impl StreamSession {
    /// Returns the validated audio stream index that matches `media.audio_track()`, ensuring
    /// codec inspection and `-map 0:a:{idx}?` never disagree when `selected_audio_index` is OOB.
    fn effective_audio_index(&self) -> usize {
        if self.selected_audio_index < self.media.audio_tracks.len() {
            self.selected_audio_index
        } else {
            0
        }
    }

    fn can_tonemap_hdr(&self) -> bool {
        !self.gpu_caps.probed || self.gpu_caps.has_zscale
    }

    fn deband_filter(&self, gradfun_strength: &str) -> Option<String> {
        if self.gpu_caps.has_gradfun {
            Some(format!("gradfun=strength={gradfun_strength}:radius=16"))
        } else if self.gpu_caps.has_deband {
            Some("deband".to_string())
        } else {
            None
        }
    }

    fn is_maybe_interlaced(&self) -> bool {
        matches!(
            self.media.video_codec.as_str(),
            "mpeg2video" | "mpeg1video" | "vc1" | "wmv3"
        ) || matches!(
            self.media
                .path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .as_deref(),
            Some("vob" | "mpg" | "mpeg" | "ts" | "m2ts")
        )
    }

    /// True if the video stream must be transcoded (either legacy codec, or VP8/VP9/AV1 in MPEG-TS
    /// where `-c:v copy -f mpegts` is unsupported by FFmpeg).
    fn video_requires_transcode(&self) -> bool {
        if self.media.video_needs_transcode() {
            return true;
        }
        self.container_format == ContainerFormat::MpegTs
            && matches!(self.media.video_codec.as_str(), "vp8" | "vp9" | "av1")
    }

    pub fn selected_audio_needs_transcode(&self) -> bool {
        self.media.audio_needs_transcode_for(self.effective_audio_index())
    }

    pub fn needs_stereo_downmix(&self) -> bool {
        self.audio_target == AudioTarget::Stereo20 && self.selected_audio_channels() > 2
    }

    fn selected_audio_codec(&self) -> &str {
        self.media
            .audio_track(self.effective_audio_index())
            .map(|t| t.codec_name.as_str())
            .unwrap_or(self.media.audio_codec.as_str())
    }

    fn selected_audio_channels(&self) -> u32 {
        self.media
            .audio_track(self.effective_audio_index())
            .map(|t| t.channels)
            .unwrap_or(self.media.audio_channels)
    }

    fn selected_audio_bitrate_bps(&self) -> u64 {
        self.media
            .audio_track(self.effective_audio_index())
            .map(|t| t.bitrate_bps)
            .unwrap_or(self.media.audio_bitrate_bps)
    }

    pub fn active_tv_upscale_dims(&self) -> Option<(u32, u32)> {
        compute_tv_upscale_dims(self.media.width, self.media.height, self.tv_upscale.target)
    }

    pub fn use_hevc_for_upscale(&self) -> bool {
        self.active_tv_upscale_dims().is_some()
            && self.tv_upscale.prefer_hevc
            && self.gpu_caps.hevc_encoder().is_some()
    }

    /// True when Windows native Direct3D 11 Hardware VSR (NVIDIA RTX VSR / Intel VSR) should
    /// run as the real-time 3-stage streaming pipeline (Decoder -> D3D11 Tensor VSR -> Encoder).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn use_hw_vsr_pipeline(&self) -> bool {
        cfg!(windows)
            && self.active_tv_upscale_dims().is_some()
            && self.embedded_bitmap_sub.is_none()
            && self.media.width >= 320
            && self.media.height >= 240
            && self.gpu_caps.best_tv_backend(self.tv_upscale.quality) == TvUpscaleBackend::HardwareVsr
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn effective_fps(&self) -> f64 {
        if self.media.fps >= 10.0 && self.media.fps <= 120.0 {
            self.media.fps
        } else {
            25.0
        }
    }

    pub fn use_ffmpeg(&self) -> bool {
        if self.embedded_bitmap_sub.is_some() {
            return true;
        }
        if self.burn_in && self.subtitle.is_some() {
            return true;
        }
        if self.ffmpeg_bin.is_some() && self.active_tv_upscale_dims().is_some() {
            return true;
        }
        if self.force_ffmpeg
            || self.server_side_seek
            || self.audio_delay_ms != 0
            || self.video_requires_transcode()
            || self.selected_audio_needs_transcode()
            || (self.ffmpeg_bin.is_some() && self.needs_stereo_downmix())
        {
            return true;
        }
        // Selecting a non-first audio track requires lossless remux (-map 0:a:{idx}?) so the TV
        // plays the exact chosen language track instead of defaulting to track #1.
        if self.ffmpeg_bin.is_some() && self.effective_audio_index() > 0 {
            return true;
        }
        // Smart TVs auto-enable embedded subtitle tracks when Direct Playing raw MKV/MP4 files,
        // even when Subtitles are Off or a different track is chosen. Losslessly remuxing
        // (-c:v copy -c:a copy -sn) strips embedded tracks cleanly without re-encoding.
        if self.ffmpeg_bin.is_some() && !self.media.embedded_subtitles.is_empty() {
            return true;
        }
        // HEV1-tagged or non-faststart (moov at EOF) MP4s cause A/V drift & slow Range probes on
        // Samsung Tizen and other Smart TV HTTP MP4 demuxers; lossless remux fixes sync cleanly.
        if self.ffmpeg_bin.is_some() && self.media.mp4_needs_safe_remux().is_some() {
            return true;
        }
        let ext = self
            .media
            .path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_lowercase())
            .unwrap_or_default();
        !DIRECT_PLAY_EXTS.contains(&ext.as_str())
    }

    pub fn mime_type(&self) -> &'static str {
        if !self.use_ffmpeg() {
            let ext = self
                .media
                .path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_lowercase())
                .unwrap_or_default();
            return match ext.as_str() {
                "mp4" | "m4v" => "video/mp4",
                "mkv" => "video/x-matroska",
                "ts" | "m2ts" => "video/mp2t",
                "avi" => "video/x-msvideo",
                "mov" => "video/quicktime",
                "webm" => "video/webm",
                "wmv" => "video/x-ms-wmv",
                "mpg" | "mpeg" => "video/mpeg",
                _ => "video/x-matroska",
            };
        }
        match self.container_format {
            ContainerFormat::MpegTs => "video/mp2t",
            ContainerFormat::Matroska => "video/x-matroska",
        }
    }

    pub fn url_extension(&self) -> String {
        if !self.use_ffmpeg() {
            if let Some(ext) = self.media.path.extension().and_then(|e| e.to_str()) {
                return format!(".{}", ext.to_lowercase());
            }
            return ".mkv".to_string();
        }
        match self.container_format {
            ContainerFormat::MpegTs => ".ts".to_string(),
            ContainerFormat::Matroska => ".mkv".to_string(),
        }
    }

    pub fn send_external_subtitles(&self) -> bool {
        self.embedded_bitmap_sub.is_none() && self.subtitle.is_some() && !self.burn_in
    }

    /// Expected output audio bitrate in bits/sec (exact CBR when FFmpeg transcodes audio,
    /// otherwise probed track bitrate from `ffprobe`).
    pub fn effective_audio_bitrate_bps(&self) -> u64 {
        let transcode_audio = self.use_ffmpeg()
            && (self.selected_audio_needs_transcode()
                || self.selected_audio_codec() == "unknown"
                || self.force_ffmpeg
                || self.needs_stereo_downmix());
        if transcode_audio {
            let channels = self.selected_audio_channels().clamp(2, 6);
            match self.audio_target {
                AudioTarget::Ac3 => {
                    if channels >= 6 {
                        640_000
                    } else {
                        384_000
                    }
                }
                AudioTarget::Aac => {
                    if channels >= 6 {
                        384_000
                    } else {
                        192_000
                    }
                }
                AudioTarget::Stereo20 => {
                    if self.selected_audio_channels() > 2 {
                        256_000
                    } else {
                        192_000
                    }
                }
            }
        } else {
            self.selected_audio_bitrate_bps()
        }
    }

    /// Average subtitle stream bitrate (bps) and file size (bytes) when a text `.srt` subtitle is active.
    pub fn subtitle_size_and_bps(&self) -> Option<(u64, u64)> {
        let sub = self.subtitle.as_ref()?;
        let bytes = fs::metadata(&sub.utf8_path).ok()?.len();
        let bps = if self.media.duration > 1.0 {
            ((bytes as f64 * 8.0) / self.media.duration).round() as u64
        } else {
            0
        };
        Some((bytes, bps))
    }

    fn push_video_encode_args(args: &mut Vec<String>, hw_accel: HwAccel) {
        Self::push_video_encode_args_with_profile(args, hw_accel, VideoEncodeProfile::Standard);
    }

    /// High-quality GPU encoder settings for upscaled 1080p/4K Smart TV streams:
    /// prefers hardware HEVC (`hevc_nvenc` / `hevc_qsv` / `hevc_amf` / `hevc_videotoolbox`) when
    /// enabled and supported so reconstructed neural detail is not crushed by low-bitrate H.264.
    fn push_upscale_video_encode_args(&self, args: &mut Vec<String>) {
        let profile = if self.use_hevc_for_upscale() {
            VideoEncodeProfile::UpscaleHevc
        } else {
            VideoEncodeProfile::UpscaleH264
        };
        Self::push_video_encode_args_with_profile(args, self.hw_accel, profile);
    }

    fn push_video_encode_args_with_profile(
        args: &mut Vec<String>,
        hw_accel: HwAccel,
        profile: VideoEncodeProfile,
    ) {
        let extend_strs = |dst: &mut Vec<String>, items: &[&str]| {
            dst.extend(items.iter().map(|s| (*s).to_string()));
        };

        // CPU fallback never emits hardware HEVC; reuse standard libx264 profile.
        let effective_profile = if hw_accel == HwAccel::Cpu {
            VideoEncodeProfile::Standard
        } else {
            profile
        };

        match (hw_accel, effective_profile) {
            (HwAccel::NvencCuda, VideoEncodeProfile::UpscaleHevc) => {
                extend_strs(
                    args,
                    &[
                        "-c:v", "hevc_nvenc", "-profile:v", "main", "-tier", "high", "-g", "48",
                        "-bf", "0", "-preset", "p4", "-rc", "vbr", "-cq", "19", "-maxrate", "35M",
                        "-bufsize", "70M", "-pix_fmt", "nv12",
                    ],
                );
            }
            (HwAccel::NvencCuda, VideoEncodeProfile::UpscaleH264) => {
                extend_strs(
                    args,
                    &[
                        "-c:v", "h264_nvenc", "-profile:v", "high", "-g", "48", "-bf", "0",
                        "-preset", "p4", "-rc", "vbr", "-cq", "19", "-maxrate", "32M", "-bufsize",
                        "64M", "-pix_fmt", "nv12",
                    ],
                );
            }
            (HwAccel::NvencCuda, VideoEncodeProfile::Standard) => {
                // Omit hardcoded `-level:v 5.1` so NVENC auto-selects 4.1/4.2 for 1080p (compatible
                // with pre-2016 TVs) and 5.2 for 4K@60fps without init failures.
                extend_strs(
                    args,
                    &[
                        "-c:v", "h264_nvenc", "-profile:v", "high", "-g", "48", "-bf", "0",
                        "-preset", "p2", "-rc", "vbr", "-cq", "22", "-maxrate", "22M", "-bufsize",
                        "44M", "-pix_fmt", "nv12",
                    ],
                );
            }
            (HwAccel::Qsv, VideoEncodeProfile::UpscaleHevc) => {
                extend_strs(
                    args,
                    &[
                        "-c:v", "hevc_qsv", "-profile:v", "main", "-g", "48", "-bf", "0",
                        "-preset", "faster", "-global_quality", "20", "-maxrate", "35M",
                        "-bufsize", "70M", "-pix_fmt", "nv12",
                    ],
                );
            }
            (HwAccel::Qsv, VideoEncodeProfile::Standard | VideoEncodeProfile::UpscaleH264) => {
                extend_strs(
                    args,
                    &[
                        "-c:v", "h264_qsv", "-profile:v", "high", "-g", "48", "-bf", "0",
                        "-preset", "veryfast", "-global_quality", "22", "-maxrate", "22M",
                        "-bufsize", "44M", "-pix_fmt", "nv12",
                    ],
                );
            }
            (HwAccel::Amf, VideoEncodeProfile::UpscaleHevc) => {
                extend_strs(
                    args,
                    &[
                        "-c:v", "hevc_amf", "-profile:v", "main", "-g", "48", "-bf", "0",
                        "-quality", "balanced", "-rc", "vbr_peak", "-b:v", "24M", "-maxrate",
                        "35M", "-bufsize", "70M", "-pix_fmt", "nv12",
                    ],
                );
            }
            (HwAccel::Amf, VideoEncodeProfile::Standard | VideoEncodeProfile::UpscaleH264) => {
                // Use `vbr_peak` instead of `cqp` so `-maxrate`/`-bufsize` actually cap LAN spikes.
                extend_strs(
                    args,
                    &[
                        "-c:v", "h264_amf", "-profile:v", "high", "-g", "48", "-bf", "0",
                        "-quality", "speed", "-rc", "vbr_peak", "-b:v", "16M", "-maxrate", "22M",
                        "-bufsize", "44M", "-pix_fmt", "nv12",
                    ],
                );
            }
            (HwAccel::Vaapi, VideoEncodeProfile::UpscaleHevc) => {
                extend_strs(
                    args,
                    &[
                        "-c:v", "hevc_vaapi", "-profile:v", "main", "-g", "48", "-bf", "0", "-qp",
                        "20",
                    ],
                );
            }
            (HwAccel::Vaapi, VideoEncodeProfile::Standard | VideoEncodeProfile::UpscaleH264) => {
                extend_strs(
                    args,
                    &[
                        "-c:v", "h264_vaapi", "-profile:v", "high", "-g", "48", "-bf", "0", "-qp",
                        "22",
                    ],
                );
            }
            (HwAccel::VideoToolbox, VideoEncodeProfile::UpscaleHevc) => {
                extend_strs(
                    args,
                    &[
                        "-c:v", "hevc_videotoolbox", "-tag:v", "hvc1", "-g", "48", "-b:v", "24M",
                        "-maxrate", "35M", "-bufsize", "70M", "-pix_fmt", "yuv420p",
                    ],
                );
            }
            (
                HwAccel::VideoToolbox,
                VideoEncodeProfile::Standard | VideoEncodeProfile::UpscaleH264,
            ) => {
                extend_strs(
                    args,
                    &[
                        "-c:v", "h264_videotoolbox", "-profile:v", "high", "-g", "48", "-b:v",
                        "16M", "-maxrate", "22M", "-bufsize", "44M", "-pix_fmt", "yuv420p",
                    ],
                );
            }
            (HwAccel::Cpu, _) => {
                extend_strs(
                    args,
                    &[
                        "-c:v", "libx264", "-profile:v", "high", "-g", "48", "-bf", "0",
                        "-preset", "superfast", "-crf", "21", "-maxrate", "16M", "-bufsize", "32M",
                        "-pix_fmt", "yuv420p",
                    ],
                );
            }
        }
    }

    fn build_text_subtitle_vf(&self, sub: &PreparedSubtitle) -> String {
        let sub_target = if sub.utf8_path.parent() == Some(self.temp_dir.as_path()) {
            sub.utf8_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "subs.srt".to_string())
        } else {
            sub.utf8_path.to_string_lossy().into_owned()
        };
        let escaped_sub = escape_ffmpeg_filter_value(&sub_target);
        let fonts_opt = self
            .subtitle_style
            .stage_custom_font_dir(&self.temp_dir)
            .map(|dir| format!(":fontsdir={}", escape_ffmpeg_filter_value(&dir)))
            .unwrap_or_default();
        let force_style = self.subtitle_style.to_ass_force_style();
        format!("subtitles={escaped_sub}:charenc=UTF-8{fonts_opt}:force_style='{force_style}'")
    }

    /// Builds `(extra_init_hw_args, filter_chain, handles_hdr_tonemap)` for real-time Smart TV upscaling.
    fn build_tv_upscale_filter(&self, dst_w: u32, dst_h: u32) -> (Vec<String>, String, bool) {
        let mut init_args = Vec::new();
        let mut steps = Vec::new();
        let mut handles_hdr_tonemap = false;

        // Automatically deinterlace interlaced DVD/MPEG-2 frames while leaving progressive untouched
        if self.is_maybe_interlaced() && self.gpu_caps.has_bwdif {
            steps.push("bwdif=mode=send_frame:parity=auto:deint=interlaced".to_string());
        }

        let backend = self.gpu_caps.best_tv_backend(self.tv_upscale.quality);
        match backend {
            TvUpscaleBackend::HardwareVsr | TvUpscaleBackend::VulkanLibplacebo
                if self.gpu_caps.vulkan_libplacebo_ok =>
            {
                let shader_opt = stage_tv_libplacebo_shader(
                    &self.temp_dir,
                    self.tv_upscale.quality,
                    &self.gpu_caps,
                )
                .map(|p| format!(":custom_shader_path={p}"))
                .unwrap_or_default();
                let hdr_opt = if self.media.is_hdr {
                    handles_hdr_tonemap = true;
                    ":color_primaries=bt709:color_trc=bt709:colorspace=bt709:tonemapping=bt.2390:format=yuv420p"
                } else {
                    ""
                };
                // Preserve 10-bit input into libplacebo when source is HDR so tone-mapping never
                // truncates PQ/HLG to 8-bit before mapping down to SDR Rec.709.
                let in_fmt = if self.media.is_hdr { "p010le" } else { "yuv420p" };
                if self.hw_accel == HwAccel::Vaapi {
                    steps.push(format!(
                        "format={in_fmt},libplacebo=w={dst_w}:h={dst_h}:upscaler=ewa_lanczossharp:deband=true{hdr_opt}{shader_opt}"
                    ));
                } else {
                    init_args.extend([
                        "-init_hw_device".to_string(),
                        "vulkan=vk:0".to_string(),
                        "-filter_hw_device".to_string(),
                        "vk".to_string(),
                    ]);
                    steps.push(format!(
                        "format={in_fmt},hwupload,libplacebo=w={dst_w}:h={dst_h}:upscaler=ewa_lanczossharp:deband=true{hdr_opt}{shader_opt},hwdownload,format=yuv420p"
                    ));
                }
            }
            TvUpscaleBackend::HardwareVsr | TvUpscaleBackend::VulkanLibplacebo => {
                // Single-process fallback (e.g. PGS bitmap burn-in) when Vulkan libplacebo is absent
                if self.media.is_hdr && self.can_tonemap_hdr() {
                    steps.push(HDR_TO_SDR_TONEMAP_VF.to_string());
                    handles_hdr_tonemap = true;
                }
                if self.tv_upscale.quality == TvUpscaleQuality::OldRipRescue && self.gpu_caps.has_hqdn3d {
                    steps.push("hqdn3d=1.2:1.2:2.5:2.5".to_string());
                }
                if self.gpu_caps.has_zscale {
                    steps.push(format!("zscale=w={dst_w}:h={dst_h}:f=lanczos"));
                } else {
                    steps.push(format!("scale={dst_w}:{dst_h}:flags=lanczos"));
                }
                if self.gpu_caps.has_cas {
                    steps.push("cas=strength=0.45".to_string());
                }
                if let Some(db) = self.deband_filter("1.1") {
                    steps.push(db);
                }
            }
            TvUpscaleBackend::AmdSrAmf => {
                init_args.extend(
                    crate::upscale::amd_amf_hw_device_args()
                        .iter()
                        .map(|s| (*s).to_string()),
                );
                if self.media.is_hdr && self.can_tonemap_hdr() {
                    steps.push(HDR_TO_SDR_TONEMAP_VF.to_string());
                    handles_hdr_tonemap = true;
                }
                if self.tv_upscale.quality == TvUpscaleQuality::OldRipRescue && self.gpu_caps.has_hqdn3d {
                    steps.push("hqdn3d=1.2:1.2:2.5:2.5".to_string());
                }
                let sharp = match self.tv_upscale.quality {
                    TvUpscaleQuality::OldRipRescue => "0.35",
                    TvUpscaleQuality::CinemaNeural => "0.20",
                    TvUpscaleQuality::FastClean => "0.10",
                };
                steps.push(format!(
                    "format=nv12,hwupload,sr_amf=w={dst_w}:h={dst_h}:algorithm=sr1-1:sharpness={sharp},hwdownload,format=nv12,format=yuv420p"
                ));
                if let Some(db) = self.deband_filter("1.0") {
                    steps.push(db);
                }
            }
            TvUpscaleBackend::IntelQsvVpp => {
                init_args.extend([
                    "-init_hw_device".to_string(),
                    "qsv=qsv:hw".to_string(),
                    "-filter_hw_device".to_string(),
                    "qsv".to_string(),
                ]);
                if self.media.is_hdr && self.can_tonemap_hdr() {
                    steps.push(HDR_TO_SDR_TONEMAP_VF.to_string());
                    handles_hdr_tonemap = true;
                }
                let denoise = if self.tv_upscale.quality == TvUpscaleQuality::OldRipRescue {
                    ":denoise=20"
                } else {
                    ""
                };
                steps.push(format!(
                    "format=nv12,hwupload=extra_hw_frames=64,vpp_qsv=w={dst_w}:h={dst_h}:scale_mode=hq:detail=20{denoise},hwdownload,format=nv12,format=yuv420p"
                ));
            }
            TvUpscaleBackend::CudaLanczos => {
                init_args.extend([
                    "-init_hw_device".to_string(),
                    "cuda=cu:0".to_string(),
                    "-filter_hw_device".to_string(),
                    "cu".to_string(),
                ]);
                if self.media.is_hdr && self.can_tonemap_hdr() {
                    steps.push(HDR_TO_SDR_TONEMAP_VF.to_string());
                    handles_hdr_tonemap = true;
                }
                if self.tv_upscale.quality == TvUpscaleQuality::OldRipRescue && self.gpu_caps.has_hqdn3d {
                    steps.push("hqdn3d=1.2:1.2:2.5:2.5".to_string());
                }
                steps.push(format!(
                    "format=nv12,hwupload_cuda,scale_cuda=w={dst_w}:h={dst_h}:interp_algo=lanczos,hwdownload,format=nv12,format=yuv420p"
                ));
                if self.gpu_caps.has_cas {
                    steps.push("cas=strength=0.30".to_string());
                }
            }
            TvUpscaleBackend::ZscaleLanczos => {
                if self.media.is_hdr && self.can_tonemap_hdr() {
                    steps.push(HDR_TO_SDR_TONEMAP_VF.to_string());
                    handles_hdr_tonemap = true;
                }
                if self.tv_upscale.quality == TvUpscaleQuality::OldRipRescue && self.gpu_caps.has_hqdn3d {
                    steps.push("hqdn3d=1.2:1.2:2.5:2.5".to_string());
                }
                steps.push(format!("zscale=w={dst_w}:h={dst_h}:f=lanczos"));
                if self.gpu_caps.has_cas {
                    let cas_str = match self.tv_upscale.quality {
                        TvUpscaleQuality::OldRipRescue => "0.55",
                        TvUpscaleQuality::CinemaNeural => "0.42",
                        TvUpscaleQuality::FastClean => "0.30",
                    };
                    steps.push(format!("cas=strength={cas_str}"));
                }
                if let Some(db) = self.deband_filter("1.1") {
                    steps.push(db);
                }
            }
            TvUpscaleBackend::SwscaleLanczos => {
                if self.media.is_hdr && self.can_tonemap_hdr() {
                    steps.push(HDR_TO_SDR_TONEMAP_VF.to_string());
                    handles_hdr_tonemap = true;
                }
                if self.tv_upscale.quality == TvUpscaleQuality::OldRipRescue && self.gpu_caps.has_hqdn3d {
                    steps.push("hqdn3d=1.2:1.2:2.5:2.5".to_string());
                }
                steps.push(format!("scale={dst_w}:{dst_h}:flags=lanczos"));
            }
        }

        (init_args, steps.join(","), handles_hdr_tonemap)
    }

    /// Stage 1 FFmpeg arguments for the Native Windows Direct3D 11 RTX VSR / Intel VSR pipeline:
    /// decodes source video at exact CFR frame rate into packed `nv12` rawvideo frames on stdout.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn build_vsr_decoder_args(
        &self,
        start_seconds: f64,
        src_w: u32,
        src_h: u32,
        fps: f64,
    ) -> Vec<String> {
        let mut args = vec![
            "-hide_banner".to_string(),
            "-loglevel".to_string(),
            "error".to_string(),
        ];
        if self.media.needs_genpts() {
            args.extend(["-fflags".to_string(), "+genpts".to_string()]);
        }
        // NOTE: Do NOT apply `-itsoffset` on Stage 1 video decoding — Stage 1 emits rawvideo
        // frames (which drop PTS), and Stage 3 already applies `-itsoffset` to the audio input!
        if start_seconds > 0.5 {
            args.extend(["-ss".to_string(), format!("{start_seconds:.2}")]);
        }
        if !self.media.video_needs_transcode() && self.hw_accel.is_gpu() {
            #[cfg(windows)]
            args.extend(["-hwaccel".to_string(), "d3d11va".to_string()]);
        }
        args.extend([
            "-i".to_string(),
            self.media.path.to_string_lossy().into_owned(),
            "-map".to_string(),
            "0:V:0".to_string(),
            "-an".to_string(),
            "-sn".to_string(),
        ]);

        let mut vf_steps = Vec::new();
        if self.is_maybe_interlaced() && self.gpu_caps.has_bwdif {
            vf_steps.push("bwdif=mode=send_frame:parity=auto:deint=interlaced".to_string());
        }
        // Tone-map HDR10/HLG before 8-bit NV12 upload into D3D11 VSR so HDR colors stay vivid
        if self.media.is_hdr && self.can_tonemap_hdr() {
            vf_steps.push(HDR_TO_SDR_TONEMAP_VF.to_string());
        }
        if self.media.width != src_w || self.media.height != src_h {
            vf_steps.push(format!("scale={src_w}:{src_h}:flags=lanczos"));
        }
        vf_steps.push("format=nv12".to_string());
        args.extend(["-vf".to_string(), vf_steps.join(",")]);

        args.extend([
            "-fps_mode".to_string(),
            "cfr".to_string(),
            "-r".to_string(),
            format!("{fps:.6}"),
            "-f".to_string(),
            "rawvideo".to_string(),
            "-pix_fmt".to_string(),
            "nv12".to_string(),
            "pipe:1".to_string(),
        ]);
        args
    }

    /// Stage 3 FFmpeg arguments for the Native Windows Direct3D 11 RTX VSR / Intel VSR pipeline:
    /// reads Tensor-Core upscaled frames from `pipe:0`, optionally applies crisp CAS + 4K text
    /// subtitle burn-in, encodes with GPU HEVC/H.264, and muxes original audio from Input 1.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn build_vsr_encoder_args(
        &self,
        start_seconds: f64,
        dst_w: u32,
        dst_h: u32,
        fps: f64,
        in_pix_fmt: &str,
    ) -> Vec<String> {
        let mut args = vec![
            "-hide_banner".to_string(),
            "-loglevel".to_string(),
            "error".to_string(),
            "-f".to_string(),
            "rawvideo".to_string(),
            "-pix_fmt".to_string(),
            in_pix_fmt.to_string(),
            "-s".to_string(),
            format!("{dst_w}x{dst_h}"),
            "-framerate".to_string(),
            format!("{fps:.6}"),
            "-i".to_string(),
            "pipe:0".to_string(),
        ];

        if self.media.needs_genpts() {
            args.extend(["-fflags".to_string(), "+genpts".to_string()]);
        }
        if self.audio_delay_ms != 0 {
            let delay_sec = self.audio_delay_ms.clamp(-10_000, 10_000) as f64 / 1000.0;
            args.extend(["-itsoffset".to_string(), format!("{delay_sec:.3}")]);
        }
        if start_seconds > 0.5 {
            args.extend(["-ss".to_string(), format!("{start_seconds:.2}")]);
        }
        args.extend([
            "-i".to_string(),
            self.media.path.to_string_lossy().into_owned(),
            "-map".to_string(),
            "0:v:0".to_string(),
            "-map".to_string(),
            format!("1:a:{}?", self.effective_audio_index()),
        ]);

        let mut vf_steps = Vec::new();
        // When D3D11 VSR outputs full-range BT.709 BGRA, explicitly convert to limited-range
        // BT.709 NV12 before CAS/subtitles so FFmpeg swscale does not default to BT.601!
        if in_pix_fmt == "bgra" {
            vf_steps.push("scale=out_color_matrix=bt709:out_range=tv,format=nv12".to_string());
        }
        // Subtle post-VSR Contrast Adaptive Sharpening adds crisp micro-contrast on soft 90s TV / DVDs
        if self.gpu_caps.has_cas {
            let cas = match self.tv_upscale.quality {
                TvUpscaleQuality::OldRipRescue => "0.35",
                TvUpscaleQuality::CinemaNeural => "0.22",
                TvUpscaleQuality::FastClean => "0.15",
            };
            vf_steps.push(format!("cas=strength={cas}"));
        }
        if self.burn_in
            && let Some(sub) = &self.subtitle
        {
            let sub_filter = self.build_text_subtitle_vf(sub);
            if start_seconds > 0.5 {
                vf_steps.push(format!("setpts=PTS+{start_seconds:.2}/TB"));
                vf_steps.push(sub_filter);
                vf_steps.push("setpts=PTS-STARTPTS".to_string());
            } else {
                vf_steps.push(sub_filter);
            }
        }
        if !vf_steps.is_empty() || in_pix_fmt != "nv12" {
            vf_steps.push("format=nv12".to_string());
            args.extend(["-vf".to_string(), vf_steps.join(",")]);
        }

        self.push_upscale_video_encode_args(&mut args);
        // Tag output explicitly as BT.709 SDR so Smart TVs display exact VSR colors
        args.extend([
            "-color_primaries".to_string(),
            "bt709".to_string(),
            "-color_trc".to_string(),
            "bt709".to_string(),
            "-colorspace".to_string(),
            "bt709".to_string(),
        ]);
        // When seeking mid-file in 3-stage VSR, transcode audio so accurate `-ss` trimming keeps
        // audio sample-aligned with Stage 1's accurately-seeked rawvideo pipe (no keyframe A/V drift).
        self.push_audio_and_mux_args(&mut args, start_seconds, true, start_seconds > 0.5);
        args
    }

    fn push_audio_and_mux_args(
        &self,
        args: &mut Vec<String>,
        start_seconds: f64,
        add_shortest: bool,
        force_audio_transcode: bool,
    ) {
        // When starting from the beginning on a 0-origin file (with no manual sync offset),
        // pad leading silence for delayed audio tracks (e.g. a +10s dubbing offset) so Smart TVs
        // receive audio frames right away during initial live-stream probing while keeping exact lip-sync.
        let pad_initial_silence =
            start_seconds <= 0.5 && self.media.start_time.abs() <= 0.5 && self.audio_delay_ms == 0;

        if force_audio_transcode
            || self.selected_audio_needs_transcode()
            || self.selected_audio_codec() == "unknown"
            || self.force_ffmpeg
            || self.needs_stereo_downmix()
        {
            let channels = self.selected_audio_channels().clamp(2, 6);
            match self.audio_target {
                AudioTarget::Ac3 => {
                    let br = if channels >= 6 { "640k" } else { "384k" };
                    if pad_initial_silence {
                        args.extend(["-af".to_string(), "aresample=first_pts=0".to_string()]);
                    }
                    args.extend([
                        "-c:a".to_string(),
                        "ac3".to_string(),
                        "-ac".to_string(),
                        channels.to_string(),
                        "-ar".to_string(),
                        MAX_TV_AUDIO_SAMPLE_RATE.to_string(),
                        "-b:a".to_string(),
                        br.to_string(),
                    ]);
                }
                AudioTarget::Aac => {
                    let br = if channels >= 6 { "384k" } else { "192k" };
                    if pad_initial_silence {
                        args.extend(["-af".to_string(), "aresample=first_pts=0".to_string()]);
                    }
                    args.extend([
                        "-c:a".to_string(),
                        "aac".to_string(),
                        "-ac".to_string(),
                        channels.to_string(),
                        "-ar".to_string(),
                        MAX_TV_AUDIO_SAMPLE_RATE.to_string(),
                        "-b:a".to_string(),
                        br.to_string(),
                    ]);
                }
                AudioTarget::Stereo20 => {
                    if self.selected_audio_channels() > 2 {
                        let af = if pad_initial_silence {
                            format!("{DIALOGUE_DOWNMIX_AF}:first_pts=0")
                        } else {
                            DIALOGUE_DOWNMIX_AF.to_string()
                        };
                        args.extend([
                            "-af".to_string(),
                            af,
                            "-c:a".to_string(),
                            "aac".to_string(),
                            "-ac".to_string(),
                            "2".to_string(),
                            "-ar".to_string(),
                            MAX_TV_AUDIO_SAMPLE_RATE.to_string(),
                            "-b:a".to_string(),
                            "256k".to_string(),
                        ]);
                    } else {
                        if pad_initial_silence {
                            args.extend(["-af".to_string(), "aresample=first_pts=0".to_string()]);
                        }
                        args.extend([
                            "-c:a".to_string(),
                            "aac".to_string(),
                            "-ac".to_string(),
                            "2".to_string(),
                            "-ar".to_string(),
                            MAX_TV_AUDIO_SAMPLE_RATE.to_string(),
                            "-b:a".to_string(),
                            "192k".to_string(),
                        ]);
                    }
                }
            }
        } else {
            args.extend(["-c:a".to_string(), "copy".to_string()]);
        }

        args.extend([
            "-disposition:a:0".to_string(),
            "default".to_string(),
            "-avoid_negative_ts".to_string(),
            "make_zero".to_string(),
            "-max_muxing_queue_size".to_string(),
            "1024".to_string(),
            "-sn".to_string(),
        ]);
        if add_shortest {
            args.push("-shortest".to_string());
        }
        match self.container_format {
            ContainerFormat::MpegTs => args.extend(["-f".to_string(), "mpegts".to_string(), "pipe:1".to_string()]),
            ContainerFormat::Matroska => args.extend([
                "-live".to_string(),
                "1".to_string(),
                "-f".to_string(),
                "matroska".to_string(),
                "pipe:1".to_string(),
            ]),
        }
    }

    pub fn build_ffmpeg_args(&self, start_seconds: f64) -> Vec<String> {
        let mut args = vec![
            "-hide_banner".to_string(),
            "-loglevel".to_string(),
            "error".to_string(),
        ];
        let media_str = self.media.path.to_string_lossy().into_owned();
        let upscale_dims = self.active_tv_upscale_dims();
        let upscale_plan = upscale_dims.map(|(uw, uh)| {
            let (init_hw, vf, handles_hdr) = self.build_tv_upscale_filter(uw, uh);
            (uw, uh, init_hw, vf, handles_hdr)
        });
        let transcode_video = self.video_requires_transcode();
        let encoding_video = self.embedded_bitmap_sub.is_some()
            || (self.burn_in && self.subtitle.is_some())
            || upscale_plan.is_some()
            || transcode_video;
        if self.hw_accel == HwAccel::Vaapi && encoding_video {
            let va_dev = find_vaapi_device();
            args.extend([
                "-init_hw_device".to_string(),
                format!("vaapi=va:{va_dev}"),
                "-filter_hw_device".to_string(),
                "va".to_string(),
            ]);
        }
        if let Some((_, _, ref init_hw, _, _)) = upscale_plan {
            args.extend(init_hw.iter().cloned());
        }

        let audio_idx = self.effective_audio_index();
        let has_audio_delay = self.audio_delay_ms != 0;
        let audio_delay_sec = self.audio_delay_ms.clamp(-10_000, 10_000) as f64 / 1000.0;
        let want_hdr_tonemap = self.media.is_hdr && self.hdr_tonemap_burn_in && self.can_tonemap_hdr();

        if let Some(sub_idx) = self.embedded_bitmap_sub {
            // Bitmap subtitles (Blu-ray PGS / DVD / DVB) use TWO-INPUT ISOLATION:
            // Input 0 (-sn) decodes video + audio without triggering sub2video heartbeats on every
            // TrueHD/Atmos audio packet (131+ fps CPU stall). Input 1 (-vn -an) decodes ONLY the
            // sparse bitmap subtitle packets.
            if self.media.needs_genpts() {
                args.extend(["-fflags".to_string(), "+genpts".to_string()]);
            }
            args.extend([
                "-probesize".to_string(),
                "5M".to_string(),
                "-analyzeduration".to_string(),
                "3M".to_string(),
            ]);
            if start_seconds > 0.5 {
                args.push("-ss".to_string());
                args.push(format!("{start_seconds:.2}"));
            }
            if !transcode_video && self.hw_accel.is_gpu() {
                #[cfg(windows)]
                args.extend(["-hwaccel".to_string(), "d3d11va".to_string()]);
                #[cfg(not(windows))]
                args.extend(["-hwaccel".to_string(), "auto".to_string()]);
            }
            if has_audio_delay {
                args.push("-an".to_string());
            }
            args.extend(["-sn".to_string(), "-i".to_string(), media_str.clone()]);

            args.extend([
                "-probesize".to_string(),
                "5M".to_string(),
                "-analyzeduration".to_string(),
                "3M".to_string(),
            ]);
            if start_seconds > 0.5 {
                args.push("-ss".to_string());
                args.push(format!("{start_seconds:.2}"));
            }
            args.extend(["-vn".to_string(), "-an".to_string()]);
            let is_dvd_sub = self
                .media
                .embedded_subtitles
                .iter()
                .find(|s| s.sub_index == sub_idx)
                .is_some_and(|s| s.codec_name == "dvd_subtitle");
            if is_dvd_sub && self.media.width >= 320 && self.media.height >= 240 {
                args.extend([
                    "-canvas_size".to_string(),
                    format!("{}x{}", self.media.width, self.media.height),
                ]);
            }
            args.extend(["-i".to_string(), media_str.clone()]);

            let audio_map = if has_audio_delay {
                if self.media.needs_genpts() {
                    args.extend(["-fflags".to_string(), "+genpts".to_string()]);
                }
                args.extend(["-itsoffset".to_string(), format!("{audio_delay_sec:.3}")]);
                if start_seconds > 0.5 {
                    args.push("-ss".to_string());
                    args.push(format!("{start_seconds:.2}"));
                }
                args.extend(["-vn".to_string(), "-sn".to_string(), "-i".to_string(), media_str]);
                format!("2:a:{audio_idx}?")
            } else {
                format!("0:a:{audio_idx}?")
            };

            let src_w = if self.media.width >= 320 { self.media.width & !1 } else { 1920 };
            let src_h = if self.media.height >= 240 { self.media.height & !1 } else { 1080 };
            let odd_dim_fix = if !self.media.width.is_multiple_of(2) || !self.media.height.is_multiple_of(2) {
                "scale=trunc(iw/2)*2:trunc(ih/2)*2,"
            } else {
                ""
            };

            let tonemap_step = if want_hdr_tonemap {
                format!(",{HDR_TO_SDR_TONEMAP_VF}")
            } else {
                ",format=yuv420p".to_string()
            };
            let mut emitted_bt709 = false;
            let (dst_w, dst_h, vid_chain) = if let Some((uw, uh, _, ref up_vf, up_handles_hdr)) = upscale_plan {
                let extra_tm = if want_hdr_tonemap && !up_handles_hdr {
                    emitted_bt709 = true;
                    format!("{HDR_TO_SDR_TONEMAP_VF},")
                } else {
                    if up_handles_hdr {
                        emitted_bt709 = true;
                    }
                    String::new()
                };
                (uw, uh, format!("[0:V:0]{extra_tm}{up_vf},format=yuv420p[vid]"))
            } else if self.hw_accel == HwAccel::Cpu && src_w > 1920 {
                // CPU-only fallback: downscale 4K burn-in to 1080p BEFORE tonemapping so encoding stays > 1.0x real-time
                let dw = 1920u32;
                let dh = (((src_h as f64 * 1920.0 / src_w as f64).round() as u32) & !1).max(240);
                emitted_bt709 = want_hdr_tonemap;
                (
                    dw,
                    dh,
                    format!("[0:V:0]scale={dw}:{dh}:flags=fast_bilinear{tonemap_step}[vid]"),
                )
            } else if want_hdr_tonemap {
                emitted_bt709 = true;
                (src_w, src_h, format!("[0:V:0]{odd_dim_fix}{HDR_TO_SDR_TONEMAP_VF}[vid]"))
            } else {
                (src_w, src_h, format!("[0:V:0]{odd_dim_fix}format=yuv420p[vid]"))
            };

            // Scale PGS/DVD bitmap proportionally using the user's Size setting (default 22pt -> 72% cinema size)
            // and clamp <= 1.0 so subtitles never overflow the frame horizontally/vertically.
            let scale_factor = (0.72 * (self.subtitle_style.font_size.clamp(12, 48) as f64 / 22.0))
                .clamp(0.45, 1.0);
            let sub_w = (((dst_w as f64 * scale_factor).round() as u32) & !1).max(320).min(dst_w);
            let sub_h_est = sub_w as f64 * (9.0 / 16.0);

            let vid_ratio = dst_h as f64 / dst_w as f64;
            let bar_frac = if vid_ratio < 0.55 {
                ((1.0 - vid_ratio / (9.0 / 16.0)) * 0.5).clamp(0.0, 0.22)
            } else {
                0.0
            };
            let bar_px = (sub_h_est * bar_frac).round() as i32;
            let margin_px = ((self.subtitle_style.margin_v.clamp(8, 90) as f64 / 1080.0)
                * dst_h as f64
                * 1.4)
                .round() as i32;
            let y_offset = bar_px - margin_px;
            let y_expr = if y_offset >= 0 {
                format!("H-h+{y_offset}")
            } else {
                format!("H-h{y_offset}")
            };

            let tail_fmt = match self.hw_accel {
                HwAccel::NvencCuda | HwAccel::Qsv | HwAccel::Amf => ",format=nv12",
                HwAccel::Vaapi => ",format=nv12,hwupload",
                HwAccel::VideoToolbox | HwAccel::Cpu => "",
            };
            let fc = format!(
                "{vid_chain};\
                 [1:s:{sub_idx}]scale={sub_w}:-2:flags=lanczos[sub];\
                 [vid][sub]overlay=x=(W-w)/2:y={y_expr}:eof_action=pass:format=yuv420{tail_fmt}[v]"
            );

            args.extend([
                "-filter_complex".to_string(),
                fc,
                "-map".to_string(),
                "[v]".to_string(),
                "-map".to_string(),
                audio_map,
            ]);
            if upscale_plan.is_some() {
                self.push_upscale_video_encode_args(&mut args);
            } else {
                Self::push_video_encode_args(&mut args, self.hw_accel);
            }
            if emitted_bt709 {
                args.extend([
                    "-color_primaries".to_string(),
                    "bt709".to_string(),
                    "-color_trc".to_string(),
                    "bt709".to_string(),
                    "-colorspace".to_string(),
                    "bt709".to_string(),
                ]);
            }
        } else {
            let doing_text_burn_in = self.burn_in && self.subtitle.is_some();
            let doing_upscale = upscale_plan.is_some();

            if self.media.needs_genpts() {
                args.extend(["-fflags".to_string(), "+genpts".to_string()]);
            }

            let use_noaccurate_seek =
                start_seconds > 0.5 && !doing_text_burn_in && !transcode_video && !doing_upscale;
            if start_seconds > 0.5 {
                if use_noaccurate_seek {
                    // For -c:v copy seeks, snap video & audio together to the exact same keyframe
                    // so audio never lags behind video across GOP boundaries.
                    args.push("-noaccurate_seek".to_string());
                }
                args.push("-ss".to_string());
                args.push(format!("{start_seconds:.2}"));
            }
            if (doing_text_burn_in || doing_upscale) && !transcode_video && self.hw_accel.is_gpu() {
                #[cfg(windows)]
                args.extend(["-hwaccel".to_string(), "d3d11va".to_string()]);
                #[cfg(not(windows))]
                args.extend(["-hwaccel".to_string(), "auto".to_string()]);
            }
            args.push("-i".to_string());
            args.push(media_str.clone());

            let audio_map = if has_audio_delay {
                if self.media.needs_genpts() {
                    args.extend(["-fflags".to_string(), "+genpts".to_string()]);
                }
                args.extend(["-itsoffset".to_string(), format!("{audio_delay_sec:.3}")]);
                if start_seconds > 0.5 {
                    if use_noaccurate_seek {
                        args.push("-noaccurate_seek".to_string());
                    }
                    args.push("-ss".to_string());
                    args.push(format!("{start_seconds:.2}"));
                }
                args.extend(["-vn".to_string(), "-sn".to_string(), "-i".to_string(), media_str]);
                format!("1:a:{audio_idx}?")
            } else {
                format!("0:a:{audio_idx}?")
            };
            args.extend(["-map".to_string(), "0:V:0".to_string(), "-map".to_string(), audio_map]);

            if doing_text_burn_in {
                if let Some(sub) = &self.subtitle {
                    let sub_filter = self.build_text_subtitle_vf(sub);
                    let mut emitted_bt709 = false;
                    let pre_sub_chain = if let Some((_, _, _, ref up_vf, up_handles_hdr)) = upscale_plan {
                        if up_handles_hdr {
                            emitted_bt709 = true;
                            format!("{up_vf},")
                        } else if want_hdr_tonemap {
                            emitted_bt709 = true;
                            format!("{HDR_TO_SDR_TONEMAP_VF},{up_vf},")
                        } else {
                            format!("{up_vf},")
                        }
                    } else {
                        let scale_prefix = if self.hw_accel == HwAccel::Cpu && self.media.width > 1920 {
                            "scale=1920:-2:flags=fast_bilinear,"
                        } else if !self.media.width.is_multiple_of(2) || !self.media.height.is_multiple_of(2) {
                            "scale=trunc(iw/2)*2:trunc(ih/2)*2,"
                        } else {
                            ""
                        };
                        let tonemap_prefix = if want_hdr_tonemap {
                            emitted_bt709 = true;
                            format!("{HDR_TO_SDR_TONEMAP_VF},")
                        } else {
                            String::new()
                        };
                        format!("{scale_prefix}{tonemap_prefix}")
                    };
                    let vaapi_suffix = if self.hw_accel == HwAccel::Vaapi {
                        ",format=nv12,hwupload"
                    } else {
                        ""
                    };
                    let vf = if start_seconds > 0.5 {
                        format!(
                            "{pre_sub_chain}setpts=PTS+{start_seconds:.2}/TB,{sub_filter},setpts=PTS-STARTPTS{vaapi_suffix}"
                        )
                    } else {
                        format!("{pre_sub_chain}{sub_filter}{vaapi_suffix}")
                    };
                    args.extend(["-vf".to_string(), vf]);
                    if doing_upscale {
                        self.push_upscale_video_encode_args(&mut args);
                    } else {
                        Self::push_video_encode_args(&mut args, self.hw_accel);
                    }
                    if emitted_bt709 {
                        args.extend([
                            "-color_primaries".to_string(),
                            "bt709".to_string(),
                            "-color_trc".to_string(),
                            "bt709".to_string(),
                            "-colorspace".to_string(),
                            "bt709".to_string(),
                        ]);
                    }
                }
            } else if let Some((_, _, _, ref up_vf, up_handles_hdr)) = upscale_plan {
                let vf = if self.hw_accel == HwAccel::Vaapi {
                    format!("{up_vf},format=nv12,hwupload")
                } else {
                    up_vf.clone()
                };
                args.extend(["-vf".to_string(), vf]);
                self.push_upscale_video_encode_args(&mut args);
                if up_handles_hdr {
                    args.extend([
                        "-color_primaries".to_string(),
                        "bt709".to_string(),
                        "-color_trc".to_string(),
                        "bt709".to_string(),
                        "-colorspace".to_string(),
                        "bt709".to_string(),
                    ]);
                }
            } else if transcode_video {
                let mut vf_steps = Vec::new();
                if !self.media.width.is_multiple_of(2) || !self.media.height.is_multiple_of(2) {
                    vf_steps.push("scale=trunc(iw/2)*2:trunc(ih/2)*2");
                }
                if self.hw_accel == HwAccel::Vaapi {
                    vf_steps.push("format=nv12,hwupload");
                }
                if !vf_steps.is_empty() {
                    args.extend(["-vf".to_string(), vf_steps.join(",")]);
                }
                Self::push_video_encode_args(&mut args, self.hw_accel);
            } else {
                // 4K video untouched
                args.extend(["-c:v".to_string(), "copy".to_string()]);
            }
        }

        self.push_audio_and_mux_args(&mut args, start_seconds, false, false);
        args
    }
}

pub fn apply_no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

/// Canonicalizes a path and strips the Windows `\\?\` extended-length prefix for normal drive paths.
pub(crate) fn clean_abs_path(path: PathBuf) -> PathBuf {
    let resolved = fs::canonicalize(&path).unwrap_or(path);
    strip_verbatim_prefix(resolved)
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    if let Some(s) = path.to_str()
        && let Some(stripped) = s.strip_prefix(r"\\?\")
        && !stripped.starts_with("UNC\\")
        && stripped.len() < 260
    {
        return PathBuf::from(stripped);
    }
    path
}

// =============================================================================
// OS + Arch detection & FFmpeg binary discovery / auto-download
// =============================================================================

pub fn detect_os_and_arch() -> (&'static str, &'static str, String) {
    let os_key: &'static str = if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "other"
    };

    #[cfg_attr(not(any(windows, target_os = "macos")), allow(unused_mut))]
    let mut arch_key: &'static str = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "arm" => "armhf",
        "x86" => "x86",
        _ => "unknown",
    };

    // Detect 32-bit binary running on 64-bit/ARM64 Windows
    #[cfg(windows)]
    {
        let env_arch = std::env::var("PROCESSOR_ARCHITEW6432")
            .or_else(|_| std::env::var("PROCESSOR_ARCHITECTURE"))
            .unwrap_or_default()
            .to_lowercase();
        if env_arch.contains("arm64") {
            arch_key = "arm64";
        } else if env_arch.contains("amd64") || env_arch.contains("64") {
            arch_key = "amd64";
        }
    }

    // Detect Intel binary running under Rosetta 2 on Apple Silicon macOS
    #[cfg(target_os = "macos")]
    if arch_key == "amd64"
        && let Ok(out) = Command::new("sysctl").args(["-n", "sysctl.proc_translated"]).output()
        && out.status.success()
        && String::from_utf8_lossy(&out.stdout).trim() == "1"
    {
        arch_key = "arm64";
    }

    let human = match (os_key, arch_key) {
        ("windows", "amd64") => "Windows (64-bit x86_64)".to_string(),
        ("windows", "arm64") => "Windows (ARM64)".to_string(),
        ("macos", "arm64") => "macOS (Apple Silicon arm64)".to_string(),
        ("macos", "amd64") => "macOS (Intel x86_64)".to_string(),
        ("linux", "amd64") => "Linux (64-bit x86_64)".to_string(),
        ("linux", "arm64") => "Linux (ARM64 / aarch64)".to_string(),
        ("linux", "armhf") => "Linux (ARMv7 / armhf)".to_string(),
        ("linux", "x86") => "Linux (32-bit x86)".to_string(),
        _ => format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH),
    };

    (os_key, arch_key, human)
}

pub fn get_ffmpeg_user_fallback_dir() -> PathBuf {
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("TxCaster").join("bin")
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        home.join("Library")
            .join("Application Support")
            .join("TxCaster")
            .join("bin")
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            return PathBuf::from(xdg).join("txcaster").join("bin");
        }
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        home.join(".local").join("share").join("txcaster").join("bin")
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

pub fn get_ffmpeg_install_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let probe = dir.join(format!(
            ".write_test_{}_{}",
            std::process::id(),
            &Uuid::new_v4().simple().to_string()[..8]
        ));
        if fs::write(&probe, b"").is_ok() {
            let _ = fs::remove_file(&probe);
            return dir.to_path_buf();
        }
    }
    get_ffmpeg_user_fallback_dir()
}

fn find_in_path(bin_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(bin_name);
        if is_executable_file(&cand) {
            return Some(cand);
        }
    }
    None
}

pub fn find_ffmpeg_binaries() -> (Option<PathBuf>, Option<PathBuf>) {
    let ff_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    let fp_name = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };

    // Do NOT search `current_dir()` (untrusted directory when launched via file association/Downloads).
    let mut search_dirs: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(p) = exe.parent()
    {
        search_dirs.push(p.to_path_buf());
    }
    let fallback = get_ffmpeg_user_fallback_dir();
    if !search_dirs.contains(&fallback) {
        search_dirs.push(fallback);
    }

    let mut ffmpeg: Option<PathBuf> = None;
    let mut ffprobe: Option<PathBuf> = None;

    for dir in &search_dirs {
        if ffmpeg.is_none() {
            let c = dir.join(ff_name);
            if is_executable_file(&c) {
                ffmpeg = Some(clean_abs_path(c));
            }
        }
        if ffprobe.is_none() {
            let c = dir.join(fp_name);
            if is_executable_file(&c) {
                ffprobe = Some(clean_abs_path(c));
            }
        }
    }

    if ffmpeg.is_none() {
        ffmpeg = find_in_path(ff_name).map(clean_abs_path);
    }
    if ffprobe.is_none() {
        if let Some(ff) = &ffmpeg {
            let sibling = ff.with_file_name(fp_name);
            if is_executable_file(&sibling) {
                ffprobe = Some(clean_abs_path(sibling));
            }
        }
        if ffprobe.is_none() {
            ffprobe = find_in_path(fp_name).map(clean_abs_path);
        }
    }

    (ffmpeg, ffprobe)
}

pub fn get_ffmpeg_download_plans(os_key: &str, arch_key: &str) -> Vec<Vec<&'static str>> {
    match (os_key, arch_key) {
        ("windows", "amd64") => vec![
            // Full build includes `libplacebo` + `vulkan` for neural GLSL shader TV upscaling!
            vec!["https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-full.zip"],
            vec!["https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip"],
            vec!["https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip"],
        ],
        ("windows", "arm64") => vec![
            vec!["https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-winarm64-gpl.zip"],
            vec!["https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip"],
        ],
        ("linux", "amd64") => vec![
            vec!["https://johnvansickle.com/ffmpeg/releases/ffmpeg-release-amd64-static.tar.xz"],
            vec!["https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-linux64-gpl.tar.xz"],
        ],
        ("linux", "arm64") => vec![
            vec!["https://johnvansickle.com/ffmpeg/releases/ffmpeg-release-arm64-static.tar.xz"],
            vec!["https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-linuxarm64-gpl.tar.xz"],
        ],
        ("linux", "armhf") => vec![vec![
            "https://johnvansickle.com/ffmpeg/releases/ffmpeg-release-armhf-static.tar.xz",
        ]],
        ("linux", "x86") => vec![vec![
            "https://johnvansickle.com/ffmpeg/releases/ffmpeg-release-i686-static.tar.xz",
        ]],
        ("macos", "arm64") => vec![
            vec![
                "https://ffmpeg.martin-riedl.de/redirect/latest/macos/arm64/release/ffmpeg.zip",
                "https://ffmpeg.martin-riedl.de/redirect/latest/macos/arm64/release/ffprobe.zip",
            ],
            vec![
                "https://ffmpeg.martin-riedl.de/redirect/latest/macos/arm64/snapshot/ffmpeg.zip",
                "https://ffmpeg.martin-riedl.de/redirect/latest/macos/arm64/snapshot/ffprobe.zip",
            ],
        ],
        ("macos", "amd64") => vec![
            vec![
                "https://ffmpeg.martin-riedl.de/redirect/latest/macos/amd64/release/ffmpeg.zip",
                "https://ffmpeg.martin-riedl.de/redirect/latest/macos/amd64/release/ffprobe.zip",
            ],
            vec![
                "https://evermeet.cx/ffmpeg/getrelease/zip",
                "https://evermeet.cx/ffmpeg/getrelease/ffprobe/zip",
            ],
        ],
        _ => Vec::new(),
    }
}

const MAX_FFMPEG_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;
const MAX_EXTRACTED_BINARY_BYTES: u64 = 512 * 1024 * 1024;
const MAX_XZ_DECOMPRESSED_BYTES: u64 = 1024 * 1024 * 1024;

// =============================================================================
// Zero-dependency FIPS 180-4 SHA-256 (streaming + slice helper)
// =============================================================================

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Streaming FIPS 180-4 SHA-256 hasher so large downloaded archives can be hashed without loading
/// hundreds of megabytes into RAM.
pub(crate) struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    pub(crate) fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().enumerate().take(16) {
            let j = i * 4;
            *slot = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    pub(crate) fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.state, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub(crate) fn finalize(mut self) -> [u8; 32] {
        let total_bits = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    pub(crate) fn finalize_hex(self) -> String {
        let digest = self.finalize();
        let mut s = String::with_capacity(64);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for b in digest {
            s.push(HEX[(b >> 4) as usize] as char);
            s.push(HEX[(b & 0x0f) as usize] as char);
        }
        s
    }
}

/// Computes lowercase hex SHA-256 (FIPS 180-4) over `data`.
#[allow(dead_code)]
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize_hex()
}

/// Validates and normalizes a 64-character hexadecimal SHA-256 digest string.
pub(crate) fn parse_sha256_hex(token: &str) -> Option<String> {
    let clean = token.trim().trim_start_matches("sha256:");
    if clean.len() == 64 && clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(clean.to_ascii_lowercase())
    } else {
        None
    }
}

/// Strict redirect host allowlist for official FFmpeg/libmpv binary download mirrors.
pub(crate) fn is_allowed_download_redirect_host(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    matches!(
        h.as_str(),
        "github.com"
            | "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "codeload.github.com"
            | "www.gyan.dev"
            | "gyan.dev"
            | "johnvansickle.com"
            | "www.johnvansickle.com"
            | "ffmpeg.martin-riedl.de"
            | "evermeet.cx"
            | "www.evermeet.cx"
    )
}

/// Creates a newly-allocated, unpredictable temporary directory (full 128-bit UUID, `0o700` on Unix)
/// so downloads never touch predictable paths in shared temp directories.
pub(crate) fn create_private_temp_dir(prefix: &str) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!("{prefix}_{}", Uuid::new_v4().simple()));
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&dir)
        .map_err(|e| format!("Cannot create temporary directory {}: {e}", dir.display()))?;
    Ok(dir)
}

fn parse_sha256_text(text: &str, expected_filename: Option<&str>) -> Option<String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if lines.is_empty() {
        return None;
    }
    if let Some(want_name) = expected_filename {
        for line in &lines {
            let mut parts = line.split_whitespace();
            let Some(hash_tok) = parts.next() else {
                continue;
            };
            let Some(hash) = parse_sha256_hex(hash_tok) else {
                continue;
            };
            if let Some(fname_tok) = parts.next() {
                let clean_name = fname_tok.trim_start_matches('*');
                let base = Path::new(clean_name)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(clean_name);
                if base.eq_ignore_ascii_case(want_name) {
                    return Some(hash);
                }
            }
        }
    }
    if lines.len() == 1
        && let Some(first_tok) = lines[0].split_whitespace().next()
    {
        return parse_sha256_hex(first_tok);
    }
    None
}

fn fetch_expected_sha256(client: &Client, url: &str) -> Option<String> {
    let asset_name = url.rsplit('/').next().filter(|s| !s.is_empty());

    // 1. Direct companion `<url>.sha256` (published by gyan.dev, evermeet.cx, etc.)
    let sidecar_url = format!("{url}.sha256");
    if let Ok(resp) = client.get(&sidecar_url).timeout(Duration::from_secs(12)).send()
        && resp.status().is_success()
        && let Ok(text) = resp.text()
        && let Some(digest) = parse_sha256_text(&text, asset_name)
    {
        return Some(digest);
    }

    // 2. BtbN GitHub Releases companion `checksums.sha256`
    if let Some((prefix, fname)) = url.rsplit_once('/')
        && prefix.contains("github.com/BtbN/FFmpeg-Builds/releases/download/")
    {
        let sums_url = format!("{prefix}/checksums.sha256");
        if let Ok(resp) = client.get(&sums_url).timeout(Duration::from_secs(12)).send()
            && resp.status().is_success()
            && let Ok(text) = resp.text()
            && let Some(digest) = parse_sha256_text(&text, Some(fname))
        {
            return Some(digest);
        }
    }

    None
}

/// Validates platform executable magic bytes before installing a downloaded binary.
fn verify_binary_magic(head: &[u8], target_name: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        if head.len() < 2 || &head[..2] != b"MZ" {
            return Err(format!(
                "Extracted binary {target_name} failed PE magic verification (missing MZ header)."
            ));
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        if head.len() < 4 || &head[..4] != b"\x7fELF" {
            return Err(format!(
                "Extracted binary {target_name} failed ELF magic verification."
            ));
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let ok = head.len() >= 4
            && matches!(
                &head[..4],
                [0xFE, 0xED, 0xFA, 0xCE]
                    | [0xFE, 0xED, 0xFA, 0xCF]
                    | [0xCE, 0xFA, 0xED, 0xFE]
                    | [0xCF, 0xFA, 0xED, 0xFE]
                    | [0xCA, 0xFE, 0xBA, 0xBE]
                    | [0xBE, 0xBA, 0xFE, 0xCA]
                    | [0xCA, 0xFE, 0xBA, 0xBF]
                    | [0xBF, 0xBA, 0xFE, 0xCA]
            );
        if !ok {
            return Err(format!(
                "Extracted binary {target_name} failed Mach-O magic verification."
            ));
        }
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (head, target_name);
        Ok(())
    }
}

/// Rejects Zip Slip / Tar Slip path traversal entries (`..`, leading `/` or `\`, drive prefixes).
fn is_safe_archive_entry_path(raw_name: &str) -> bool {
    if raw_name.is_empty() || raw_name.starts_with('/') || raw_name.starts_with('\\') {
        return false;
    }
    // Check normalized segments on both `/` and `\` regardless of host OS.
    for seg in raw_name.split(['/', '\\']) {
        if seg == ".." {
            return false;
        }
        if seg.contains(':') {
            return false;
        }
    }
    for comp in Path::new(raw_name).components() {
        if matches!(
            comp,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        ) {
            return false;
        }
    }
    true
}

struct LimitedWriter<W> {
    inner: W,
    written: u64,
    limit: u64,
}

impl<W: Write> Write for LimitedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.written.saturating_add(buf.len() as u64) > self.limit {
            return Err(io::Error::other("Archive extraction exceeded safety size limit"));
        }
        let n = self.inner.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn write_binary_atomic(
    reader: &mut dyn Read,
    install_dir: &Path,
    target_name: &str,
    verify_magic: bool,
    sha256_verified: bool,
) -> Result<PathBuf, String> {
    let target = install_dir.join(target_name);
    let uid = Uuid::new_v4().simple().to_string();
    let part = install_dir.join(format!(".{target_name}.{uid}.part"));
    let backup = install_dir.join(format!(".{target_name}.{uid}.old"));

    let res = (|| -> Result<(), String> {
        let mut out =
            File::create(&part).map_err(|e| format!("Cannot create {}: {e}", part.display()))?;
        let mut limited = reader.take(MAX_EXTRACTED_BINARY_BYTES + 1);
        let mut total_written = 0u64;
        let mut magic_head = [0u8; 4];
        let mut magic_len = 0usize;
        let mut buf = [0u8; 65_536];
        loop {
            let n = limited
                .read(&mut buf)
                .map_err(|e| format!("Read error for {target_name}: {e}"))?;
            if n == 0 {
                break;
            }
            if magic_len < magic_head.len() {
                let take = (magic_head.len() - magic_len).min(n);
                magic_head[magic_len..magic_len + take].copy_from_slice(&buf[..take]);
                magic_len += take;
            }
            out.write_all(&buf[..n])
                .map_err(|e| format!("Write error for {target_name}: {e}"))?;
            total_written = total_written.saturating_add(n as u64);
            if total_written > MAX_EXTRACTED_BINARY_BYTES {
                return Err(format!(
                    "Extracted binary {target_name} exceeds safety size limit."
                ));
            }
        }
        out.flush().map_err(|e| format!("Flush error: {e}"))?;
        drop(out);

        if verify_magic {
            verify_binary_magic(&magic_head[..magic_len], target_name)?;
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&part, fs::Permissions::from_mode(0o755));
        }

        // Safe rename-aside so upgrading an existing binary on Windows never deletes a working
        // binary before the replacement is safely moved into place.
        let moved_old = if target.exists() {
            fs::rename(&target, &backup)
                .map_err(|e| format!("Cannot move existing {target_name} aside: {e}"))?;
            true
        } else {
            false
        };

        if let Err(e) = fs::rename(&part, &target) {
            if moved_old {
                let _ = fs::rename(&backup, &target);
            }
            return Err(format!("Cannot install {target_name}: {e}"));
        }
        if moved_old {
            let _ = fs::remove_file(&backup);
        }

        #[cfg(target_os = "macos")]
        {
            if sha256_verified {
                let _ = Command::new("xattr")
                    .args(["-d", "com.apple.quarantine"])
                    .arg(&target)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = sha256_verified;
        }
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_file(&part);
    }
    res?;
    Ok(target)
}

fn detect_archive_kind(archive_path: &Path) -> Result<&'static str, String> {
    let mut f = File::open(archive_path).map_err(|e| format!("Cannot open archive: {e}"))?;
    let mut magic = [0u8; 6];
    let n = f.read(&mut magic).map_err(|e| format!("Cannot read archive header: {e}"))?;
    if n >= 4 && &magic[..4] == b"PK\x03\x04" {
        return Ok("zip");
    }
    if n >= 6 && magic == [0xFD, b'7', b'z', b'X', b'Z', 0x00] {
        return Ok("tar.xz");
    }
    let lower = archive_path
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if lower.ends_with(".zip") {
        Ok("zip")
    } else if lower.ends_with(".tar.xz") {
        Ok("tar.xz")
    } else {
        Err(format!("Unsupported archive format: {lower}"))
    }
}

#[allow(dead_code)]
pub fn extract_ffmpeg_from_archive(
    archive_path: &Path,
    install_dir: &Path,
    wanted: &HashSet<String>,
) -> Result<Vec<PathBuf>, String> {
    extract_ffmpeg_from_archive_verified(archive_path, install_dir, wanted, false, false)
}

fn extract_ffmpeg_from_archive_verified(
    archive_path: &Path,
    install_dir: &Path,
    wanted: &HashSet<String>,
    verify_magic: bool,
    sha256_verified: bool,
) -> Result<Vec<PathBuf>, String> {
    let kind = detect_archive_kind(archive_path)?;
    let mut extracted = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if kind == "zip" {
        let file = File::open(archive_path).map_err(|e| format!("Cannot open ZIP: {e}"))?;
        let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("Invalid ZIP: {e}"))?;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| format!("ZIP entry error: {e}"))?;
            let raw_name = entry.name().to_string();
            if entry.enclosed_name().is_none() || !is_safe_archive_entry_path(&raw_name) {
                return Err(format!(
                    "Archive rejected: unsafe path traversal entry '{raw_name}'."
                ));
            }
            if entry.is_dir() {
                continue;
            }
            let fname = Path::new(&raw_name)
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if wanted.contains(&fname) {
                if !seen.insert(fname.clone()) {
                    return Err(format!(
                        "Archive rejected: duplicate entry for '{fname}'."
                    ));
                }
                extracted.push(write_binary_atomic(
                    &mut entry,
                    install_dir,
                    &fname,
                    verify_magic,
                    sha256_verified,
                )?);
            }
        }
    } else if kind == "tar.xz" {
        let file = File::open(archive_path).map_err(|e| format!("Cannot open TAR.XZ: {e}"))?;
        let mut buf_reader = BufReader::new(file);
        let tar_path = archive_path.with_extension("tar");
        let unpack_res: Result<(), String> = (|| {
            {
                let tar_file = File::create(&tar_path).map_err(|e| format!("Cannot unpack XZ: {e}"))?;
                let mut limited = LimitedWriter {
                    inner: tar_file,
                    written: 0,
                    limit: MAX_XZ_DECOMPRESSED_BYTES,
                };
                lzma_rs::xz_decompress(&mut buf_reader, &mut limited)
                    .map_err(|e| format!("XZ decompression error: {e}"))?;
            }
            let tar_file = File::open(&tar_path).map_err(|e| format!("Cannot open TAR: {e}"))?;
            let mut archive = tar::Archive::new(tar_file);
            for entry_res in archive.entries().map_err(|e| format!("TAR error: {e}"))? {
                let mut entry = entry_res.map_err(|e| format!("TAR entry error: {e}"))?;
                let entry_path = entry
                    .path()
                    .map_err(|e| format!("Invalid TAR entry path: {e}"))?
                    .into_owned();
                let raw_name = entry_path.to_string_lossy().into_owned();
                if !is_safe_archive_entry_path(&raw_name) {
                    return Err(format!(
                        "Archive rejected: unsafe path traversal entry '{raw_name}'."
                    ));
                }
                if !entry.header().entry_type().is_file() {
                    continue;
                }
                let fname = entry_path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                if wanted.contains(&fname) {
                    if !seen.insert(fname.clone()) {
                        return Err(format!(
                            "Archive rejected: duplicate entry for '{fname}'."
                        ));
                    }
                    extracted.push(write_binary_atomic(
                        &mut entry,
                        install_dir,
                        &fname,
                        verify_magic,
                        sha256_verified,
                    )?);
                }
            }
            Ok(())
        })();
        let _ = fs::remove_file(&tar_path);
        unpack_res?;
    }

    Ok(extracted)
}

pub fn download_and_install_ffmpeg(
    install_dir: &Path,
    progress_cb: impl Fn(String, u64, u64),
    cancel: Arc<AtomicBool>,
    log_cb: impl Fn(String),
) -> Result<(PathBuf, PathBuf), String> {
    let (os_key, arch_key, human) = detect_os_and_arch();
    let plans = get_ffmpeg_download_plans(os_key, arch_key);
    if plans.is_empty() {
        return Err(format!(
            "No automatic FFmpeg download source is defined for {human}. Please install ffmpeg manually."
        ));
    }

    let ff_name = if os_key == "windows" { "ffmpeg.exe" } else { "ffmpeg" };
    let fp_name = if os_key == "windows" { "ffprobe.exe" } else { "ffprobe" };
    let wanted: HashSet<String> = [ff_name.to_string(), fp_name.to_string()].into_iter().collect();

    fs::create_dir_all(install_dir)
        .map_err(|e| format!("Cannot create install folder {}: {e}", install_dir.display()))?;

    let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("Too many HTTP redirects");
        }
        let next = attempt.url();
        if next.scheme() != "https" {
            return attempt.error("Blocked redirect to non-HTTPS URL");
        }
        let Some(host) = next.host_str().map(str::to_string) else {
            return attempt.error("Blocked redirect with missing host");
        };
        if !is_allowed_download_redirect_host(&host) {
            return attempt.error(format!("Blocked redirect to untrusted host: {host}"));
        }
        attempt.follow()
    });

    let client = Client::builder()
        .https_only(true)
        .redirect(redirect_policy)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .user_agent(format!("TxCaster/{APP_VERSION}"))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let mut last_err = String::from("Unknown error");
    for (plan_idx, urls) in plans.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("Download cancelled by user.".to_string());
        }
        let tmp_dir = create_private_temp_dir("txcaster_ffmpeg_dl")?;

        let attempt: Result<(PathBuf, PathBuf), String> = (|| {
            for (idx, url) in urls.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    return Err("Download cancelled by user.".to_string());
                }
                let part_lbl = if urls.len() > 1 {
                    format!(" ({}/{})", idx + 1, urls.len())
                } else {
                    String::new()
                };
                log_cb(format!("Downloading FFmpeg{part_lbl}: {url}"));
                progress_cb(format!("Connecting{part_lbl}..."), 0, 0);

                let expected_sha256 = fetch_expected_sha256(&client, url);
                let mut resp = client
                    .get(*url)
                    .send()
                    .map_err(|e| format!("Download failed: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("Server returned HTTP {}", resp.status()));
                }

                let total = resp.content_length().unwrap_or(0);
                if total > MAX_FFMPEG_DOWNLOAD_BYTES {
                    return Err(format!(
                        "FFmpeg archive size ({total} bytes) exceeds safety limit ({MAX_FFMPEG_DOWNLOAD_BYTES} bytes)."
                    ));
                }
                // Archive format is detected from magic bytes in `extract_ffmpeg_from_archive`,
                // so a clean local filename is immune to redirect URL path quirks.
                let archive_path = tmp_dir.join(format!("ffmpeg_part_{idx}.archive"));

                let mut out = File::create(&archive_path).map_err(|e| format!("Cannot save archive: {e}"))?;
                let mut hasher = Sha256::new();
                let mut downloaded = 0u64;
                let mut buf = vec![0u8; 131_072];
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("Download cancelled by user.".to_string());
                    }
                    let n = resp.read(&mut buf).map_err(|e| format!("Stream read error: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    downloaded = downloaded.saturating_add(n as u64);
                    if downloaded > MAX_FFMPEG_DOWNLOAD_BYTES {
                        return Err(format!(
                            "FFmpeg download exceeded safety limit ({MAX_FFMPEG_DOWNLOAD_BYTES} bytes)."
                        ));
                    }
                    hasher.update(&buf[..n]);
                    out.write_all(&buf[..n]).map_err(|e| format!("Disk write error: {e}"))?;
                    progress_cb(format!("Downloading FFmpeg{part_lbl}..."), downloaded, total);
                }
                out.flush().map_err(|e| format!("Flush error: {e}"))?;
                drop(out);

                let computed_sha256 = hasher.finalize_hex();
                let sha256_verified = if let Some(expected) = expected_sha256 {
                    if computed_sha256 != expected {
                        return Err(format!(
                            "SHA-256 verification failed for {url}: expected {expected}, got {computed_sha256}"
                        ));
                    }
                    log_cb(format!("SHA-256 verified for FFmpeg{part_lbl}: {computed_sha256}"));
                    true
                } else {
                    log_cb(format!(
                        "No companion SHA-256 published for FFmpeg{part_lbl} (computed {computed_sha256})."
                    ));
                    false
                };

                progress_cb(format!("Extracting FFmpeg{part_lbl}..."), 100, 100);
                extract_ffmpeg_from_archive_verified(
                    &archive_path,
                    install_dir,
                    &wanted,
                    true,
                    sha256_verified,
                )?;
            }

            let ff_path = install_dir.join(ff_name);
            let fp_path = install_dir.join(fp_name);
            if !ff_path.is_file() || !fp_path.is_file() {
                return Err(format!("Archive did not contain {ff_name} and {fp_name}."));
            }

            for bin in [&ff_path, &fp_path] {
                let mut cmd = Command::new(bin);
                cmd.arg("-version").stdout(Stdio::null()).stderr(Stdio::null());
                apply_no_window(&mut cmd);
                if !run_cmd_status_with_timeout(&mut cmd, Duration::from_secs(10)) {
                    return Err(format!(
                        "Installed binary {} failed -version verification (or timed out).",
                        bin.display()
                    ));
                }
            }

            Ok((clean_abs_path(ff_path), clean_abs_path(fp_path)))
        })();

        let _ = fs::remove_dir_all(&tmp_dir);
        match attempt {
            Ok(pair) => return Ok(pair),
            Err(e) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(e);
                }
                last_err = e;
                if plan_idx + 1 < plans.len() {
                    log_cb(format!("Primary mirror failed ({last_err}), trying fallback mirror..."));
                }
            }
        }
    }

    Err(format!("Failed to download FFmpeg: {last_err}"))
}

// =============================================================================
// FFprobe JSON analysis
// =============================================================================

#[derive(Deserialize)]
struct FfprobeOutput {
    format: Option<FfprobeFormat>,
    streams: Option<Vec<FfprobeStream>>,
    chapters: Option<Vec<FfprobeChapter>>,
}

#[derive(Deserialize)]
struct FfprobeChapter {
    start_time: Option<String>,
    end_time: Option<String>,
    tags: Option<HashMap<String, String>>,
}

#[derive(Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
    start_time: Option<String>,
    bit_rate: Option<String>,
}

#[derive(Deserialize)]
struct FfprobeDisposition {
    default: Option<u8>,
    forced: Option<u8>,
    hearing_impaired: Option<u8>,
    attached_pic: Option<u8>,
}

#[derive(Deserialize)]
struct FfprobeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    codec_tag_string: Option<String>,
    color_transfer: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
    channels: Option<u32>,
    sample_rate: Option<String>,
    bit_rate: Option<String>,
    tags: Option<HashMap<String, String>>,
    disposition: Option<FfprobeDisposition>,
}

/// Walks top-level ISO BMFF boxes in `< 0.1 ms` (8–16 bytes per box) to detect non-faststart
/// MP4/M4V/MOV files where `moov` appears after `mdat` (at EOF).
pub fn detect_mp4_moov_at_end(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "mp4" | "m4v" | "mov") {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let Ok(file_len) = file.metadata().map(|m| m.len()) else {
        return false;
    };
    let mut pos: u64 = 0;
    let mut saw_mdat = false;
    let mut hdr = [0u8; 8];
    let mut ext_sz = [0u8; 8];

    for _ in 0..64 {
        if file_len.saturating_sub(pos) < 8 {
            break;
        }
        if file.seek(SeekFrom::Start(pos)).is_err() || file.read_exact(&mut hdr).is_err() {
            break;
        }
        let sz32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let box_type = &hdr[4..8];
        let (box_size, min_size) = if sz32 == 1 {
            if file_len.saturating_sub(pos) < 16 || file.read_exact(&mut ext_sz).is_err() {
                break;
            }
            (u64::from_be_bytes(ext_sz), 16u64)
        } else if sz32 == 0 {
            (file_len.saturating_sub(pos), 8u64)
        } else {
            (sz32, 8u64)
        };
        if box_size < min_size {
            break;
        }
        if box_type == b"moov" {
            return saw_mdat;
        }
        if box_type == b"mdat" {
            saw_mdat = true;
        }
        let Some(next) = pos.checked_add(box_size) else {
            break;
        };
        if next > file_len {
            break;
        }
        pos = next;
    }
    false
}

fn parse_ffprobe_fps(rate: Option<&str>) -> Option<f64> {
    let s = rate?.trim();
    if let Some((num_s, den_s)) = s.split_once('/') {
        let num = num_s.parse::<f64>().ok()?;
        let den = den_s.parse::<f64>().ok()?;
        if num > 0.0 && den > 0.0 {
            let v = num / den;
            if (5.0..=240.0).contains(&v) {
                return Some(v);
            }
        }
    } else if let Ok(v) = s.parse::<f64>()
        && (5.0..=240.0).contains(&v)
    {
        return Some(v);
    }
    None
}

fn parse_stream_bitrate(bit_rate: Option<&str>, tags: Option<&HashMap<String, String>>) -> u64 {
    if let Some(br) = bit_rate.and_then(|s| s.trim().parse::<u64>().ok())
        && br > 0
    {
        return br;
    }
    if let Some(map) = tags {
        // MKVToolNix stores exact stream bitrates in `BPS` or `BPS-eng` tags
        for (k, v) in map {
            let kl = k.to_ascii_lowercase();
            if (kl == "bps" || kl.starts_with("bps-"))
                && let Ok(br) = v.trim().parse::<u64>()
                && br > 0
            {
                return br;
            }
        }
    }
    0
}

fn parse_packet_bitrate_compact(output: &str) -> u64 {
    let mut total_bytes = 0u64;
    let mut total_dur = 0.0f64;
    let mut min_pts: Option<f64> = None;
    let mut max_pts: Option<f64> = None;

    for line in output.lines() {
        let mut size = 0u64;
        let mut dur = 0.0f64;
        let mut pts: Option<f64> = None;
        for field in line.trim().split('|') {
            if let Some((k, v)) = field.split_once('=') {
                match k {
                    "size" => size = v.parse::<u64>().unwrap_or(0),
                    "duration_time" => dur = v.parse::<f64>().unwrap_or(0.0),
                    "pts_time" => pts = v.parse::<f64>().ok(),
                    _ => {}
                }
            }
        }
        if size > 0 {
            total_bytes = total_bytes.saturating_add(size);
            if dur > 0.0 {
                total_dur += dur;
            }
            if let Some(p) = pts {
                min_pts = Some(min_pts.map_or(p, |m| m.min(p)));
                max_pts = Some(max_pts.map_or(p, |m| m.max(p)));
            }
        }
    }

    let span = if total_dur > 0.1 {
        total_dur
    } else if let (Some(lo), Some(hi)) = (min_pts, max_pts) {
        (hi - lo).max(0.0)
    } else {
        0.0
    };

    if total_bytes > 0 && span > 0.1 {
        ((total_bytes as f64 * 8.0) / span).round() as u64
    } else {
        0
    }
}

/// Measures actual audio stream bitrate by sampling ~5 seconds of `a:{audio_index}` packets
/// when an MKV/WebM muxer (e.g. Lavf/FFmpeg) omits `bit_rate` and `BPS` stream metadata tags.
fn probe_audio_bitrate_from_packets(video_path: &Path, ffprobe_bin: &Path, audio_index: usize) -> u64 {
    let stream_sel = format!("a:{audio_index}");
    let mut cmd = Command::new(ffprobe_bin);
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        &stream_sel,
        "-read_intervals",
        "%+5",
        "-show_entries",
        "packet=size,duration_time,pts_time",
        "-of",
        "compact=p=0",
    ])
    .arg(video_path)
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    apply_no_window(&mut cmd);

    let Ok(output) = run_cmd_output_with_timeout(&mut cmd, Duration::from_secs(10), None) else {
        return 0;
    };
    if !output.status.success() {
        return 0;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_packet_bitrate_compact(&text)
}

pub fn probe_media(video_path: &Path, ffprobe_bin: Option<&Path>) -> MediaInfo {
    let file_size = fs::metadata(video_path).map(|m| m.len()).unwrap_or(0);
    let mut info = MediaInfo {
        path: video_path.to_path_buf(),
        duration: 0.0,
        start_time: 0.0,
        video_codec: "unknown".to_string(),
        video_codec_tag: String::new(),
        mp4_moov_at_end: detect_mp4_moov_at_end(video_path),
        is_hdr: false,
        width: 0,
        height: 0,
        fps: 0.0,
        video_bitrate_bps: 0,
        audio_codec: "unknown".to_string(),
        audio_channels: 2,
        audio_sample_rate: 0,
        audio_bitrate_bps: 0,
        file_size,
        audio_tracks: Vec::new(),
        embedded_subtitles: Vec::new(),
        chapters: Vec::new(),
    };

    let Some(fp) = ffprobe_bin else {
        return info;
    };

    let mut cmd = Command::new(fp);
    cmd.args([
        "-v",
        "quiet",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        "-show_chapters",
    ])
    .arg(video_path)
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    apply_no_window(&mut cmd);

    let Ok(output) = run_cmd_output_with_timeout(&mut cmd, Duration::from_secs(30), None) else {
        return info;
    };
    if !output.status.success() {
        return info;
    }

    let json_str = String::from_utf8_lossy(&output.stdout);
    let Ok(parsed) = serde_json::from_str::<FfprobeOutput>(&json_str) else {
        return info;
    };

    let mut format_bitrate_bps = 0u64;
    if let Some(fmt) = parsed.format {
        if let Some(dur) = fmt.duration.and_then(|d| d.parse::<f64>().ok()) {
            info.duration = dur;
        }
        if let Some(st) = fmt.start_time.and_then(|s| s.parse::<f64>().ok())
            && st.is_finite()
        {
            info.start_time = st;
        }
        if let Some(br) = fmt.bit_rate.and_then(|b| b.parse::<u64>().ok()) {
            format_bitrate_bps = br;
        }
    }

    if let Some(streams) = parsed.streams {
        let mut audio_index = 0usize;
        let mut sub_index = 0usize;
        for s in streams {
            match s.codec_type.as_deref() {
                Some("video") if info.video_codec == "unknown" => {
                    // Skip embedded cover art / poster images (`attached_pic: 1`) so they never
                    // hijack `video_codec`, resolution, or FPS probing.
                    if s.disposition.as_ref().and_then(|d| d.attached_pic).unwrap_or(0) != 0 {
                        continue;
                    }
                    info.video_codec = s.codec_name.unwrap_or_else(|| "unknown".into()).to_lowercase();
                    info.video_codec_tag = s.codec_tag_string.unwrap_or_default().to_lowercase();
                    let trc = s.color_transfer.unwrap_or_default().to_lowercase();
                    // Detect true HDR via transfer function (PQ / HLG) so SDR Rec.2020 or
                    // untagged streams don't crash zscale with `code 3074: no path`.
                    info.is_hdr = matches!(trc.as_str(), "smpte2084" | "arib-std-b67");
                    info.width = s.width.unwrap_or(0);
                    info.height = s.height.unwrap_or(0);
                    info.fps = parse_ffprobe_fps(s.avg_frame_rate.as_deref())
                        .or_else(|| parse_ffprobe_fps(s.r_frame_rate.as_deref()))
                        .unwrap_or(0.0);
                    info.video_bitrate_bps =
                        parse_stream_bitrate(s.bit_rate.as_deref(), s.tags.as_ref());
                }
                Some("audio") => {
                    let codec = s.codec_name.unwrap_or_else(|| "unknown".into()).to_lowercase();
                    let channels = s.channels.unwrap_or(2);
                    let sample_rate = s
                        .sample_rate
                        .as_deref()
                        .and_then(|sr| sr.trim().parse::<u32>().ok())
                        .unwrap_or(0);
                    let bitrate_bps = parse_stream_bitrate(s.bit_rate.as_deref(), s.tags.as_ref());
                    let tags = s.tags.unwrap_or_default();
                    let get_tag = |k: &str| {
                        tags.iter()
                            .find(|(tk, _)| tk.eq_ignore_ascii_case(k))
                            .map(|(_, v)| v.trim().to_string())
                            .unwrap_or_default()
                    };
                    let language = get_tag("language");
                    let title = get_tag("title");
                    let is_default = s
                        .disposition
                        .and_then(|d| d.default)
                        .unwrap_or(0)
                        != 0;
                    if audio_index == 0 {
                        info.audio_codec = codec.clone();
                        info.audio_channels = channels;
                        info.audio_sample_rate = sample_rate;
                        info.audio_bitrate_bps = bitrate_bps;
                    }
                    info.audio_tracks.push(AudioTrack {
                        audio_index,
                        codec_name: codec,
                        channels,
                        sample_rate,
                        bitrate_bps,
                        language,
                        title,
                        is_default,
                    });
                    audio_index += 1;
                }
                Some("subtitle") => {
                    let codec = s.codec_name.unwrap_or_else(|| "unknown".into()).to_lowercase();
                    let is_text = TEXT_SUBTITLE_CODECS.contains(&codec.as_str());
                    let tags = s.tags.unwrap_or_default();
                    let get_tag = |k: &str| {
                        tags.iter()
                            .find(|(tk, _)| tk.eq_ignore_ascii_case(k))
                            .map(|(_, v)| v.trim().to_string())
                            .unwrap_or_default()
                    };
                    let language = get_tag("language");
                    let title = get_tag("title");
                    let (is_default, is_forced, disp_sdh) = match s.disposition {
                        Some(d) => (
                            d.default.unwrap_or(0) != 0,
                            d.forced.unwrap_or(0) != 0,
                            d.hearing_impaired.unwrap_or(0) != 0,
                        ),
                        None => (false, false, false),
                    };
                    let title_lower = title.to_lowercase();
                    let has_cc_word = title_lower
                        .split(|c: char| !c.is_alphanumeric())
                        .any(|w| w == "cc");
                    let is_sdh = disp_sdh
                        || title_lower.contains("sdh")
                        || title_lower.contains("hearing impaired")
                        || has_cc_word;
                    info.embedded_subtitles.push(EmbeddedSubtitle {
                        sub_index,
                        codec_name: codec,
                        language,
                        title,
                        is_default,
                        is_forced,
                        is_sdh,
                        is_text,
                    });
                    sub_index += 1;
                }
                _ => {}
            }
        }
    }

    if let Some(raw_chapters) = parsed.chapters {
        for (idx, ch) in raw_chapters.into_iter().enumerate() {
            let start_sec = ch
                .start_time
                .as_deref()
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite())
                .unwrap_or(0.0)
                .max(0.0);
            let end_sec = ch
                .end_time
                .as_deref()
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite())
                .unwrap_or(start_sec)
                .max(start_sec);
            let raw_title = ch
                .tags
                .as_ref()
                .and_then(|t| {
                    t.iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("title"))
                        .map(|(_, v)| v.trim().to_string())
                })
                .unwrap_or_default();
            let title = if raw_title.is_empty() {
                format!("Chapter {}", idx + 1)
            } else {
                raw_title
            };
            info.chapters.push(VideoChapter {
                title,
                start_sec,
                end_sec,
            });
        }
        info.chapters
            .sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
    }

    // Measure packet bitrates for up to 4 audio tracks when MKV/Lavf omits stream bitrate metadata
    for tr in info.audio_tracks.iter_mut().take(4) {
        if tr.bitrate_bps == 0 {
            tr.bitrate_bps = probe_audio_bitrate_from_packets(video_path, fp, tr.audio_index);
        }
    }
    if let Some(first) = info.audio_tracks.first() {
        info.audio_bitrate_bps = first.bitrate_bps;
    } else if info.audio_codec != "unknown" && info.audio_bitrate_bps == 0 {
        info.audio_bitrate_bps = probe_audio_bitrate_from_packets(video_path, fp, 0);
    }

    if info.video_bitrate_bps == 0 {
        let total_bps = if format_bitrate_bps > 0 {
            format_bitrate_bps
        } else if info.duration > 1.0 && info.file_size > 0 {
            ((info.file_size as f64 * 8.0) / info.duration).round() as u64
        } else {
            0
        };
        if total_bps > 0 {
            info.video_bitrate_bps = total_bps.saturating_sub(info.audio_bitrate_bps);
        }
    }

    info
}

/// Extracts an embedded text subtitle track (`0:s:{sub_stream_index}`) from an MKV/MP4 container
/// into a clean UTF-8 `.srt` file in `temp_dir`, with cooperative cancellation and a 180s watchdog
/// timeout so slow NAS reads or cancelled UI selections never leave orphan FFmpeg processes behind.
pub fn extract_embedded_subtitle_to_srt_cancellable(
    ffmpeg_bin: &Path,
    video_path: &Path,
    sub_stream_index: usize,
    temp_dir: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<PreparedSubtitle, String> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("Subtitle extraction cancelled by user.".to_string());
    }

    fs::create_dir_all(temp_dir).map_err(|e| format!("Cannot create temp directory: {e}"))?;
    let unique_name = format!(
        "subs_mkv_{}_{}.srt",
        sub_stream_index,
        &Uuid::new_v4().simple().to_string()[..8]
    );
    let out_path = temp_dir.join(unique_name);

    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(video_path)
        .args([
            "-vn",
            "-an",
            "-map",
            &format!("0:s:{sub_stream_index}"),
            "-c:s",
            "srt",
        ])
        .arg(&out_path)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    apply_no_window(&mut cmd);

    let output = match run_cmd_output_with_timeout(&mut cmd, Duration::from_secs(180), cancel) {
        Ok(o) => o,
        Err(e) => {
            let _ = fs::remove_file(&out_path);
            return Err(format!("Subtitle extraction aborted: {e}"));
        }
    };
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = fs::remove_file(&out_path);
        return Err(if err.is_empty() {
            format!("FFmpeg subtitle extraction failed with {}", output.status)
        } else {
            err
        });
    }

    // Decode with full encoding detection (handles CP1250 bytes stored inside S_TEXT/UTF8 MKVs),
    // strip any UTF-8 BOM, normalize line endings (\r\n + trailing blank line), and strip inline tags.
    let raw = fs::read(&out_path).map_err(|e| format!("Cannot read extracted subtitle: {e}"))?;
    let (decoded, _) = crate::subtitles::decode_subtitle_bytes(&raw);
    let text =
        crate::subtitles::strip_inline_font_overrides(decoded.trim_start_matches('\u{FEFF}'));
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        let _ = fs::remove_file(&out_path);
        return Err("Extracted subtitle track is empty.".to_string());
    }
    let final_srt = format!("{}\r\n\r\n", trimmed.replace('\n', "\r\n"));
    fs::write(&out_path, final_srt.as_bytes())
        .map_err(|e| format!("Cannot normalize extracted subtitle: {e}"))?;

    Ok(PreparedSubtitle {
        original_path: video_path.to_path_buf(),
        utf8_path: out_path,
        detected_encoding: format!("MKV #{}", sub_stream_index + 1),
    })
}

/// Extracts an embedded text subtitle track (`0:s:{sub_index}`) from an MKV/MP4 container
/// into a clean UTF-8 `.srt` file in `temp_dir` for DLNA `CaptionInfoEx` / `pv:subtitleFileUri` or Burn-in.
#[allow(dead_code)]
pub fn extract_embedded_subtitle_to_srt(
    video_path: &Path,
    sub: &EmbeddedSubtitle,
    ffmpeg_bin: &Path,
    temp_dir: &Path,
) -> Result<PreparedSubtitle, String> {
    if !sub.is_text {
        return Err(format!(
            "Subtitle codec '{}' is image-based and cannot be extracted to .srt (use Burn-in).",
            sub.codec_name
        ));
    }
    extract_embedded_subtitle_to_srt_cancellable(
        ffmpeg_bin,
        video_path,
        sub.sub_index,
        temp_dir,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_session(burn_in: bool) -> StreamSession {
        StreamSession {
            token: "tok".into(),
            media: MediaInfo {
                path: PathBuf::from("movie.mkv"),
                duration: 5400.0,
                start_time: 0.0,
                video_codec: "hevc".into(),
                video_codec_tag: String::new(),
                mp4_moov_at_end: false,
                is_hdr: false,
                width: 3840,
                height: 2160,
                fps: 24.0,
                video_bitrate_bps: 18_500_000,
                audio_codec: "dts".into(),
                audio_channels: 6,
                audio_sample_rate: 48_000,
                audio_bitrate_bps: 1_536_000,
                file_size: 1000,
                audio_tracks: vec![AudioTrack {
                    audio_index: 0,
                    codec_name: "dts".into(),
                    channels: 6,
                    sample_rate: 48_000,
                    bitrate_bps: 1_536_000,
                    language: "eng".into(),
                    title: String::new(),
                    is_default: true,
                }],
                embedded_subtitles: Vec::new(),
                chapters: Vec::new(),
            },
            subtitle: Some(PreparedSubtitle {
                original_path: PathBuf::from("movie.srt"),
                utf8_path: PathBuf::from("subs_1234.srt"),
                detected_encoding: "windows-1250".into(),
            }),
            embedded_bitmap_sub: None,
            burn_in,
            hdr_tonemap_burn_in: true,
            subtitle_style: SubtitleStyle::default(),
            hw_accel: HwAccel::Cpu,
            gpu_caps: GpuCapabilities::default(),
            tv_upscale: TvUpscaleSettings::default(),
            selected_audio_index: 0,
            audio_delay_ms: 0,
            force_ffmpeg: false,
            server_side_seek: false,
            start_sec: 0.0,
            audio_target: AudioTarget::Ac3,
            container_format: ContainerFormat::Matroska,
            stream_cache_mb: 64,
            ffmpeg_bin: Some(PathBuf::from("ffmpeg")),
            temp_dir: std::env::temp_dir(),
        }
    }

    #[test]
    fn test_ffmpeg_args_copy_dts_to_ac3() {
        let s = sample_session(false);
        assert!(s.use_ffmpeg());
        assert!(s.send_external_subtitles());
        let args = s.build_ffmpeg_args(0.0);
        assert!(args.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(args.windows(2).any(|w| w == ["-c:a", "ac3"]));
        assert!(args.windows(2).any(|w| w == ["-b:a", "640k"]));
    }

    #[test]
    fn test_ffmpeg_args_burn_in_seek_preserves_subtitle_sync() {
        let mut s = sample_session(true);
        s.subtitle_style = SubtitleStyle {
            font_name: "Segoe UI".into(),
            custom_font_path: None,
            font_size: 26,
            color_rgb: [255, 230, 77], // Yellow -> BGR 4DE6FF
            bold: true,
            bg_style: SubtitleBgStyle::OpaqueBox,
            outline: 2,
            margin_v: 36,
        };
        assert!(!s.send_external_subtitles());

        let expected_style = "FontName=Segoe UI,FontSize=26,PrimaryColour=&H004DE6FF,OutlineColour=&H66000000,BackColour=&H66000000,BorderStyle=3,Outline=3,Shadow=0,Bold=-1,MarginV=36";

        let args_zero = s.build_ffmpeg_args(0.0);
        let vf0 = args_zero.windows(2).find(|w| w[0] == "-vf").unwrap()[1].clone();
        assert_eq!(
            vf0,
            format!("scale=1920:-2:flags=fast_bilinear,subtitles=subs_1234.srt:charenc=UTF-8:force_style='{expected_style}'")
        );

        let args_seek = s.build_ffmpeg_args(2400.0);
        let vf_seek = args_seek.windows(2).find(|w| w[0] == "-vf").unwrap()[1].clone();
        assert_eq!(
            vf_seek,
            format!(
                "scale=1920:-2:flags=fast_bilinear,setpts=PTS+2400.00/TB,subtitles=subs_1234.srt:charenc=UTF-8:force_style='{expected_style}',setpts=PTS-STARTPTS"
            )
        );
    }

    #[test]
    fn test_subtitle_style_sanitization_and_ttf_parser() {
        let style = SubtitleStyle {
            font_name: "Bad'Font:Name,Here\\;=".into(),
            ..SubtitleStyle::default()
        };
        assert_eq!(style.sanitized_font_name(), "BadFontNameHere");
        assert_eq!(style.ass_primary_colour(), "&H00FFFFFF");

        #[cfg(windows)]
        {
            let arial = PathBuf::from(r"C:\Windows\Fonts\arial.ttf");
            if arial.is_file() {
                let fam = read_ttf_family_name(&arial);
                assert_eq!(fam.as_deref(), Some("Arial"));
            }
        }
    }

    #[test]
    fn test_live_styled_burn_in_ffmpeg() {
        let (Some(ff), _) = find_ffmpeg_binaries() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("txcaster_burn_style_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let srt = dir.join("subs_styled.srt");
        fs::write(&srt, "1\r\n00:00:00,000 --> 00:00:01,000\r\nPříliš žluťoučký kůň\r\n\r\n").unwrap();
        let src = dir.join("in.mkv");
        let gen_status = Command::new(&ff)
            .args([
                "-y", "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "color=c=black:s=320x180:d=1:r=10",
                "-c:v", "libx264",
            ])
            .arg(&src)
            .status()
            .unwrap();
        assert!(gen_status.success());

        let sess = StreamSession {
            token: "tok".into(),
            media: MediaInfo {
                path: src,
                duration: 1.0,
                start_time: 0.0,
                video_codec: "h264".into(),
                video_codec_tag: String::new(),
                mp4_moov_at_end: false,
                is_hdr: false,
                width: 320,
                height: 180,
                fps: 10.0,
                video_bitrate_bps: 500_000,
                audio_codec: "unknown".into(),
                audio_channels: 2,
                audio_sample_rate: 0,
                audio_bitrate_bps: 0,
                file_size: 1000,
                audio_tracks: Vec::new(),
                embedded_subtitles: Vec::new(),
                chapters: Vec::new(),
            },
            subtitle: Some(PreparedSubtitle {
                original_path: srt.clone(),
                utf8_path: srt,
                detected_encoding: "UTF-8".into(),
            }),
            embedded_bitmap_sub: None,
            burn_in: true,
            hdr_tonemap_burn_in: true,
            subtitle_style: SubtitleStyle {
                font_name: "Arial".into(),
                custom_font_path: None,
                font_size: 24,
                color_rgb: [255, 230, 77],
                bold: true,
                bg_style: SubtitleBgStyle::OpaqueBox,
                outline: 2,
                margin_v: 24,
            },
            hw_accel: HwAccel::Cpu,
            gpu_caps: GpuCapabilities::default(),
            tv_upscale: TvUpscaleSettings::default(),
            selected_audio_index: 0,
            audio_delay_ms: 0,
            force_ffmpeg: false,
            server_side_seek: false,
            start_sec: 0.0,
            audio_target: AudioTarget::Ac3,
            container_format: ContainerFormat::Matroska,
            stream_cache_mb: 64,
            ffmpeg_bin: Some(ff.clone()),
            temp_dir: dir.clone(),
        };

        let mut args = sess.build_ffmpeg_args(0.0);
        // Replace pipe:1 with a real output file
        assert_eq!(args.pop().as_deref(), Some("pipe:1"));
        let out_mkv = dir.join("burned.mkv");
        args.push(out_mkv.to_string_lossy().into_owned());

        let out = Command::new(&ff)
            .args(&args)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "Styled burn-in failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(fs::metadata(&out_mkv).map(|m| m.len() > 100).unwrap_or(false));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_ffmpeg_args_bitmap_pgs_overlay_burn_in() {
        let mut s = sample_session(false);
        s.hw_accel = HwAccel::NvencCuda;
        s.media.width = 3840;
        s.media.height = 1604;
        s.embedded_bitmap_sub = Some(2);
        assert!(s.use_ffmpeg());
        assert!(!s.send_external_subtitles());
        let args = s.build_ffmpeg_args(60.0);
        let fc = args.windows(2).find(|w| w[0] == "-filter_complex").unwrap()[1].clone();
        assert!(fc.contains("[1:s:2]scale=2764:-2:flags=lanczos[sub]"), "Got: {fc}");
        assert!(fc.contains("overlay=x=(W-w)/2:y=H-h+"), "Got: {fc}");
        assert!(fc.contains("eof_action=pass:format=yuv420,format=nv12[v]"), "Got: {fc}");
        assert!(args.windows(2).any(|w| w == ["-c:v", "h264_nvenc"]));
        // Both inputs must receive -ss 60.00 and fast -probesize 1M
        assert_eq!(args.iter().filter(|a| *a == "-ss").count(), 2);
        assert_eq!(args.iter().filter(|a| *a == "-probesize").count(), 2);
    }

    #[test]
    fn test_embedded_subtitles_off_triggers_lossless_sn_remux() {
        let mut s = sample_session(false);
        s.media.audio_codec = "aac".into();
        s.media.audio_channels = 2;
        s.media.audio_tracks = vec![
            AudioTrack {
                audio_index: 0,
                codec_name: "aac".into(),
                channels: 2,
                sample_rate: 48_000,
                bitrate_bps: 128_000,
                language: "ces".into(),
                title: String::new(),
                is_default: true,
            },
            AudioTrack {
                audio_index: 1,
                codec_name: "aac".into(),
                channels: 2,
                sample_rate: 48_000,
                bitrate_bps: 128_000,
                language: "fra".into(),
                title: String::new(),
                is_default: false,
            },
        ];
        s.subtitle = None;
        s.media.embedded_subtitles.push(EmbeddedSubtitle {
            sub_index: 0,
            codec_name: "webvtt".into(),
            language: String::new(),
            title: String::new(),
            is_default: false,
            is_forced: false,
            is_sdh: false,
            is_text: true,
        });

        assert!(s.use_ffmpeg(), "MKV with embedded subtitles must remux with -sn when subs are Off");
        assert!(!s.send_external_subtitles());
        let args = s.build_ffmpeg_args(0.0);
        assert!(args.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(args.windows(2).any(|w| w == ["-c:a", "copy"]));
        assert!(args.windows(2).any(|w| w == ["-map", "0:a:0?"]));
        assert!(args.iter().any(|a| a == "-sn"));

        // Selecting 2nd audio track (FRA) must map 0:a:1? and trigger remux even without subtitles
        s.media.embedded_subtitles.clear();
        s.selected_audio_index = 1;
        assert!(s.use_ffmpeg());
        let args2 = s.build_ffmpeg_args(0.0);
        assert!(args2.windows(2).any(|w| w == ["-map", "0:a:1?"]));
        assert!(args2.windows(2).any(|w| w == ["-c:a", "copy"]));
    }

    #[test]
    fn test_direct_play_mp4_server_side_seek_uses_remux_container() {
        let mut s = sample_session(false);
        s.media.path = PathBuf::from("episode.mp4");
        s.media.video_codec = "hevc".into();
        s.media.audio_codec = "aac".into();
        s.media.audio_channels = 2;
        s.media.audio_tracks = vec![AudioTrack {
            audio_index: 0,
            codec_name: "aac".into(),
            channels: 2,
            sample_rate: 48_000,
            bitrate_bps: 128_000,
            language: "und".into(),
            title: String::new(),
            is_default: true,
        }];
        s.subtitle = None;
        s.media.embedded_subtitles.clear();

        // Starting at 0s -> Direct Play MP4
        assert!(!s.use_ffmpeg());
        assert_eq!(s.mime_type(), "video/mp4");
        assert_eq!(s.url_extension(), ".mp4");

        // Resuming from > 0.5s via server-side seek -> Matroska stream with -c:v copy -c:a copy
        s.server_side_seek = true;
        assert!(s.use_ffmpeg());
        assert_eq!(s.mime_type(), "video/x-matroska");
        assert_eq!(s.url_extension(), ".mkv");
        let args = s.build_ffmpeg_args(120.0);
        assert!(args.iter().any(|a| a == "-noaccurate_seek"));
        assert!(args.windows(2).any(|w| w == ["-ss", "120.00"]));
        assert!(args.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(args.windows(2).any(|w| w == ["-c:a", "copy"]));
        assert!(args.windows(2).any(|w| w == ["-avoid_negative_ts", "make_zero"]));
    }

    #[test]
    fn test_detect_mp4_moov_at_end_and_hev1_auto_remux() {
        let dir = std::env::temp_dir().join(format!("txcaster_mp4_moov_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let make_box = |tag: &[u8; 4], payload_len: usize| -> Vec<u8> {
            let total = (8 + payload_len) as u32;
            let mut v = Vec::with_capacity(8 + payload_len);
            v.extend_from_slice(&total.to_be_bytes());
            v.extend_from_slice(tag);
            v.resize(8 + payload_len, 0);
            v
        };

        // Faststart MP4: ftyp -> moov -> mdat
        let fast = dir.join("faststart.mp4");
        let mut fast_bytes = Vec::new();
        fast_bytes.extend(make_box(b"ftyp", 20));
        fast_bytes.extend(make_box(b"moov", 32));
        fast_bytes.extend(make_box(b"mdat", 64));
        fs::write(&fast, &fast_bytes).unwrap();
        assert!(!detect_mp4_moov_at_end(&fast));

        // Non-faststart MP4: ftyp -> free -> mdat (64-bit largesize) -> moov
        let eof = dir.join("moov_at_end.mp4");
        let mut eof_bytes = Vec::new();
        eof_bytes.extend(make_box(b"ftyp", 20));
        eof_bytes.extend(make_box(b"free", 0));
        // 64-bit extended size box for mdat (header=16, payload=48 -> total=64)
        eof_bytes.extend_from_slice(&1u32.to_be_bytes());
        eof_bytes.extend_from_slice(b"mdat");
        eof_bytes.extend_from_slice(&64u64.to_be_bytes());
        eof_bytes.resize(eof_bytes.len() + 48, 0);
        eof_bytes.extend(make_box(b"moov", 32));
        fs::write(&eof, &eof_bytes).unwrap();
        assert!(detect_mp4_moov_at_end(&eof));

        // Non-MP4 is ignored
        let mkv = dir.join("clip.mkv");
        fs::write(&mkv, &eof_bytes).unwrap();
        assert!(!detect_mp4_moov_at_end(&mkv));

        // Verify HEV1 + moov_at_end triggers lossless auto-remux
        let mut s = sample_session(false);
        s.media.path = eof;
        s.media.video_codec = "hevc".into();
        s.media.video_codec_tag = "hev1".into();
        s.media.mp4_moov_at_end = true;
        s.media.audio_codec = "aac".into();
        s.media.audio_channels = 2;
        s.media.audio_tracks = vec![AudioTrack {
            audio_index: 0,
            codec_name: "aac".into(),
            channels: 2,
            sample_rate: 48_000,
            bitrate_bps: 128_000,
            language: "und".into(),
            title: String::new(),
            is_default: true,
        }];
        s.subtitle = None;
        s.media.embedded_subtitles.clear();

        assert_eq!(s.media.mp4_needs_safe_remux(), Some("HEV1 + non-faststart MP4"));
        assert!(s.use_ffmpeg());
        assert_eq!(s.mime_type(), "video/x-matroska");
        let args = s.build_ffmpeg_args(0.0);
        assert!(args.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(args.windows(2).any(|w| w == ["-c:a", "copy"]));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_parse_packet_bitrate_compact() {
        // 100 packets * 320 bytes over 2.0s = 128,000 bps
        let sample = "pts_time=0.000|duration_time=1.000|size=16000\npts_time=1.000|duration_time=1.000|size=16000\n";
        assert_eq!(parse_packet_bitrate_compact(sample), 128_000);
        // Fallback to pts_time span when duration_time is missing
        let pts_only = "pts_time=0.000|size=16000\npts_time=1.000|size=16000\n";
        assert_eq!(parse_packet_bitrate_compact(pts_only), 256_000);
    }

    #[test]
    fn test_strip_verbatim_prefix() {
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\D:\ai\ffmpeg.exe")),
            PathBuf::from(r"D:\ai\ffmpeg.exe")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\UNC\server\share\ffmpeg.exe")),
            PathBuf::from(r"\\?\UNC\server\share\ffmpeg.exe")
        );
    }

    #[test]
    fn test_download_plans_coverage() {
        for (os, arch) in [
            ("windows", "amd64"),
            ("windows", "arm64"),
            ("linux", "amd64"),
            ("linux", "arm64"),
            ("macos", "arm64"),
            ("macos", "amd64"),
        ] {
            let plans = get_ffmpeg_download_plans(os, arch);
            assert!(!plans.is_empty(), "Missing download plan for {os}/{arch}");
        }
    }

    #[test]
    fn test_extract_zip_archive() {
        let dir = std::env::temp_dir().join(format!("txcaster_zip_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let zpath = dir.join("test.zip");
        {
            let f = File::create(&zpath).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("nested/bin/ffmpeg.exe", opts).unwrap();
            zw.write_all(b"FAKE_FFMPEG").unwrap();
            zw.start_file("nested/bin/ffprobe.exe", opts).unwrap();
            zw.write_all(b"FAKE_FFPROBE").unwrap();
            zw.start_file("nested/README.txt", opts).unwrap();
            zw.write_all(b"IGNORE").unwrap();
            zw.finish().unwrap();
        }

        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        let wanted: HashSet<String> = ["ffmpeg.exe".into(), "ffprobe.exe".into()].into_iter().collect();
        let extracted = extract_ffmpeg_from_archive(&zpath, &out, &wanted).unwrap();
        assert_eq!(extracted.len(), 2);
        assert_eq!(fs::read(out.join("ffmpeg.exe")).unwrap(), b"FAKE_FFMPEG");
        assert!(!out.join("README.txt").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_probe_and_extract_embedded_mkv_subtitles() {
        let (Some(ff), Some(fp)) = find_ffmpeg_binaries() else {
            return; // Skip gracefully on CI without ffmpeg installed
        };
        let dir = std::env::temp_dir().join(format!("txcaster_mkv_sub_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let srt_cs = dir.join("cs.srt");
        let srt_en = dir.join("en.srt");
        fs::write(&srt_cs, "1\r\n00:00:00,000 --> 00:00:01,000\r\nPříliš žluťoučký kůň\r\n\r\n").unwrap();
        fs::write(&srt_en, "1\r\n00:00:00,000 --> 00:00:01,000\r\nHello from MKV\r\n\r\n").unwrap();

        let mkv = dir.join("multi_sub.mkv");
        let status = Command::new(&ff)
            .args([
                "-y", "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc=duration=1:size=160x120:rate=10",
                "-i",
            ])
            .arg(&srt_cs)
            .arg("-i")
            .arg(&srt_en)
            .args([
                "-map", "0:v", "-map", "1:s", "-map", "2:s",
                "-c:v", "libx264", "-c:s:0", "srt", "-c:s:1", "ass",
                "-metadata:s:s:0", "language=cze", "-metadata:s:s:0", "title=České",
                "-metadata:s:s:1", "language=eng", "-metadata:s:s:1", "title=English",
            ])
            .arg(&mkv)
            .status()
            .unwrap();
        assert!(status.success());

        let info = probe_media(&mkv, Some(&fp));
        assert_eq!(info.embedded_subtitles.len(), 2);
        assert_eq!(info.embedded_subtitles[0].language, "cze");
        assert_eq!(info.embedded_subtitles[0].title, "České");
        assert!(info.embedded_subtitles[0].is_text);
        assert_eq!(info.embedded_subtitles[1].language, "eng");
        assert_eq!(info.embedded_subtitles[1].codec_name, "ass");
        assert!(info.embedded_subtitles[1].is_text);

        let out_dir = dir.join("out");
        let prep_cs = extract_embedded_subtitle_to_srt(&mkv, &info.embedded_subtitles[0], &ff, &out_dir).unwrap();
        let text_cs = fs::read_to_string(&prep_cs.utf8_path).unwrap();
        assert!(text_cs.contains("Příliš žluťoučký kůň"), "Got: {text_cs}");

        let prep_en = extract_embedded_subtitle_to_srt(&mkv, &info.embedded_subtitles[1], &ff, &out_dir).unwrap();
        let text_en = fs::read_to_string(&prep_en.utf8_path).unwrap();
        assert!(text_en.contains("Hello from MKV"), "Got: {text_en}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_stereo20_dialogue_downmix_51_vs_20_passthrough() {
        let mut sess = StreamSession {
            token: "st20".to_string(),
            media: MediaInfo {
                path: PathBuf::from("movie.mp4"),
                duration: 3600.0,
                start_time: 0.0,
                video_codec: "h264".to_string(),
                video_codec_tag: "avc1".to_string(),
                mp4_moov_at_end: false,
                is_hdr: false,
                width: 3840,
                height: 2160,
                fps: 24.0,
                video_bitrate_bps: 20_000_000,
                audio_codec: "ac3".to_string(),
                audio_channels: 6,
                audio_sample_rate: 48_000,
                audio_bitrate_bps: 640_000,
                file_size: 8_000_000_000,
                audio_tracks: Vec::new(),
                embedded_subtitles: Vec::new(),
                chapters: Vec::new(),
            },
            subtitle: None,
            embedded_bitmap_sub: None,
            burn_in: false,
            hdr_tonemap_burn_in: true,
            subtitle_style: SubtitleStyle::default(),
            hw_accel: HwAccel::Cpu,
            gpu_caps: GpuCapabilities::default(),
            tv_upscale: TvUpscaleSettings::default(),
            selected_audio_index: 0,
            audio_delay_ms: 0,
            force_ffmpeg: false,
            server_side_seek: false,
            start_sec: 0.0,
            audio_target: AudioTarget::Stereo20,
            container_format: ContainerFormat::Matroska,
            stream_cache_mb: 64,
            ffmpeg_bin: Some(PathBuf::from("ffmpeg")),
            temp_dir: PathBuf::from("."),
        };

        // 5.1 source + Stereo20 target -> engages lossless -c:v copy + dialogue-boosted 2.0 downmix
        assert!(sess.needs_stereo_downmix());
        assert!(sess.use_ffmpeg());
        let args = sess.build_ffmpeg_args(0.0);
        assert!(args.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(args.windows(2).any(|w| w[0] == "-af" && w[1].starts_with(DIALOGUE_DOWNMIX_AF)));
        assert!(args.windows(2).any(|w| w == ["-ac", "2"]));
        assert!(args.windows(2).any(|w| w == ["-ar", "48000"]));
        assert!(args.windows(2).any(|w| w == ["-b:a", "256k"]));
        assert!(args.windows(2).any(|w| w == ["-disposition:a:0", "default"]));

        // Seeking mid-movie must NOT apply first_pts=0 padding (keeps exact seek A/V sync)
        let seek_args = sess.build_ffmpeg_args(600.0);
        assert!(seek_args.windows(2).any(|w| w == ["-af", DIALOGUE_DOWNMIX_AF]));

        // Already 2.0 48kHz AAC MP4 + Stereo20 target -> stays Direct Play (zero re-encoding!)
        sess.media.audio_codec = "aac".to_string();
        sess.media.audio_channels = 2;
        sess.media.audio_sample_rate = 48_000;
        assert!(!sess.needs_stereo_downmix());
        assert!(!sess.use_ffmpeg());
    }

    #[test]
    fn test_pcm_s24le_and_hires_96khz_audio_triggers_48khz_transcode() {
        let mut s = sample_session(false);
        s.subtitle = None;
        s.audio_target = AudioTarget::Stereo20;
        s.media.audio_codec = "pcm_s24le".into();
        s.media.audio_channels = 2;
        s.media.audio_sample_rate = 96_000;
        s.media.audio_tracks = vec![AudioTrack {
            audio_index: 0,
            codec_name: "pcm_s24le".into(),
            channels: 2,
            sample_rate: 96_000,
            bitrate_bps: 4_608_000,
            language: "cze".into(),
            title: String::new(),
            is_default: false,
        }];

        // Raw PCM 24-bit 96 kHz MUST auto-transcode even when force_ffmpeg is false
        assert!(s.selected_audio_needs_transcode());
        assert!(s.use_ffmpeg());
        assert!(s.media.audio_tracks[0].display_label().contains("96kHz"));
        assert!(s.media.audio_tracks[0].display_label().contains("[Transcode]"));

        // At start=0 on a 0-origin MKV: resamples to 48 kHz, pads delayed audio from t=0, marks default
        let args0 = s.build_ffmpeg_args(0.0);
        assert!(args0.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(args0.windows(2).any(|w| w == ["-c:a", "aac"]));
        assert!(args0.windows(2).any(|w| w == ["-ar", "48000"]));
        assert!(args0.windows(2).any(|w| w == ["-af", "aresample=first_pts=0"]));
        assert!(args0.windows(2).any(|w| w == ["-disposition:a:0", "default"]));

        // At seek=637.14s: still resamples to 48 kHz & marks default, but MUST NOT add first_pts=0
        let args_seek = s.build_ffmpeg_args(637.14);
        assert!(args_seek.windows(2).any(|w| w == ["-ar", "48000"]));
        assert!(!args_seek.iter().any(|a| a.contains("first_pts=0")));
        assert!(args_seek.windows(2).any(|w| w == ["-disposition:a:0", "default"]));

        // Non-zero-origin capture (e.g. MPEG-TS PCR starting at 600s) MUST NOT add first_pts=0
        s.media.start_time = 600.0;
        let args_ts = s.build_ffmpeg_args(0.0);
        assert!(!args_ts.iter().any(|a| a.contains("first_pts=0")));

        // Even AAC at 96 kHz must trigger transcoding down to 48 kHz; 48 kHz AAC stays Direct Play
        s.media.start_time = 0.0;
        s.media.audio_codec = "aac".into();
        s.media.audio_tracks[0].codec_name = "aac".into();
        s.media.audio_tracks[0].sample_rate = 96_000;
        assert!(s.selected_audio_needs_transcode());
        assert!(s.use_ffmpeg());

        s.media.audio_sample_rate = 48_000;
        s.media.audio_tracks[0].sample_rate = 48_000;
        assert!(!s.selected_audio_needs_transcode());
        assert!(!s.use_ffmpeg());

        // Any other PCM variant (pcm_s16le, pcm_f32le, adpcm_ima_wav) must also transcode
        assert!(is_audio_incompatible_for_tv("pcm_s16le", 48_000));
        assert!(is_audio_incompatible_for_tv("pcm_f32le", 44_100));
        assert!(is_audio_incompatible_for_tv("adpcm_ima_wav", 44_100));
        assert!(!is_audio_incompatible_for_tv("ac3", 48_000));
        assert!(!is_audio_incompatible_for_tv("eac3", 48_000));

        // Manual TV audio sync offset triggers FFmpeg lossless -itsoffset remux even on Direct Play
        s.audio_delay_ms = 350;
        assert!(s.use_ffmpeg());
        let args_pos = s.build_ffmpeg_args(60.0);
        assert!(args_pos.windows(2).any(|w| w == ["-itsoffset", "0.350"]));
        assert!(args_pos.windows(2).any(|w| w == ["-map", "1:a:0?"]));
        assert!(args_pos.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(args_pos.windows(2).any(|w| w == ["-c:a", "copy"]));

        s.audio_delay_ms = -250;
        let args_neg = s.build_ffmpeg_args(0.0);
        assert!(args_neg.windows(2).any(|w| w == ["-itsoffset", "-0.250"]));
        assert!(!args_neg.iter().any(|a| a.contains("first_pts=0")));
    }

    #[test]
    fn test_hdr_burn_in_tonemap_and_chapter_helpers() {
        let mut sess = sample_session(true);
        sess.media.is_hdr = true;
        sess.hdr_tonemap_burn_in = true;
        sess.hw_accel = HwAccel::NvencCuda;
        sess.media.chapters = vec![
            VideoChapter { title: "Opening".into(), start_sec: 0.0, end_sec: 90.0 },
            VideoChapter { title: "Intro".into(), start_sec: 90.0, end_sec: 175.0 },
            VideoChapter { title: "Episode".into(), start_sec: 175.0, end_sec: 2400.0 },
        ];

        assert_eq!(sess.media.chapter_at(100.0).map(|c| c.title.as_str()), Some("Intro"));
        assert_eq!(sess.media.next_chapter_after(100.0).map(|c| c.title.as_str()), Some("Episode"));

        let args = sess.build_ffmpeg_args(0.0);
        assert!(args.iter().any(|a| a.contains("tonemap=tonemap=hable")));
        assert!(args.windows(2).any(|w| w == ["-color_primaries", "bt709"]));

        sess.hdr_tonemap_burn_in = false;
        let raw_args = sess.build_ffmpeg_args(0.0);
        assert!(!raw_args.iter().any(|a| a.contains("tonemap=tonemap=hable")));
    }

    #[test]
    fn test_avi_xvid_adds_genpts_and_transcodes_to_h264() {
        let mut sess = sample_session(false);
        sess.media.path = PathBuf::from("kungfu_panda_1.avi");
        sess.media.video_codec = "mpeg4".to_string();
        sess.media.width = 640;
        sess.media.height = 272;
        sess.media.audio_codec = "mp3".to_string();
        sess.media.audio_channels = 2;
        sess.hw_accel = HwAccel::NvencCuda;

        assert!(sess.media.video_needs_transcode());
        assert!(sess.media.needs_genpts());
        assert!(sess.use_ffmpeg());

        let args = sess.build_ffmpeg_args(0.0);
        assert!(args.windows(2).any(|w| w == ["-fflags", "+genpts"]));
        assert!(args.windows(2).any(|w| w == ["-c:v", "h264_nvenc"]));
        assert!(!args.windows(2).any(|w| w == ["-hwaccel", "d3d11va"]));
    }

    #[test]
    fn test_smart_tv_upscale_vulkan_zscale_and_4k_guard() {
        use crate::upscale::{GpuTier, TvUpscaleTarget};

        let dir = std::env::temp_dir().join(format!("txcaster_tv_up_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut sess = sample_session(false);
        sess.temp_dir = dir.clone();
        sess.hw_accel = HwAccel::NvencCuda;
        sess.gpu_caps.hw_accel = HwAccel::NvencCuda;
        sess.gpu_caps.has_hevc_nvenc = true;
        sess.gpu_caps.has_libplacebo = true;
        sess.gpu_caps.vulkan_libplacebo_ok = true;
        sess.gpu_caps.has_zscale = true;
        sess.gpu_caps.has_cas = true;
        sess.gpu_caps.has_hqdn3d = true;
        sess.gpu_caps.has_gradfun = true;
        sess.gpu_caps.has_deband = true;
        sess.gpu_caps.tier = GpuTier::Ultra;
        sess.media.audio_codec = "aac".to_string();
        sess.media.audio_channels = 2;
        sess.media.audio_tracks[0].codec_name = "aac".to_string();

        // 1) Native 4K movie with AutoLowRes4K stays -c:v copy (zero unnecessary re-encoding!)
        sess.media.width = 3840;
        sess.media.height = 2160;
        sess.tv_upscale = TvUpscaleSettings {
            target: TvUpscaleTarget::AutoLowRes4K,
            quality: TvUpscaleQuality::CinemaNeural,
            prefer_hevc: true,
        };
        assert_eq!(sess.active_tv_upscale_dims(), None);
        let args_4k = sess.build_ffmpeg_args(0.0);
        assert!(args_4k.windows(2).any(|w| w == ["-c:v", "copy"]));

        // 2) 720p movie with Vulkan libplacebo -> neural GLSL shader + hevc_nvenc at 3840x2160!
        sess.media.width = 1280;
        sess.media.height = 720;
        assert_eq!(sess.active_tv_upscale_dims(), Some((3840, 2160)));
        assert!(sess.use_ffmpeg());
        let args_vk = sess.build_ffmpeg_args(0.0);
        assert!(args_vk.windows(2).any(|w| w == ["-init_hw_device", "vulkan=vk:0"]));
        let vf_vk = args_vk.windows(2).find(|w| w[0] == "-vf").unwrap()[1].clone();
        assert!(vf_vk.contains("libplacebo=w=3840:h=2160"), "Got: {vf_vk}");
        assert!(vf_vk.contains("custom_shader_path=shaders/tv_cinema_neural.glsl"), "Got: {vf_vk}");
        assert!(args_vk.windows(2).any(|w| w == ["-c:v", "hevc_nvenc"]));

        // 3) Without libplacebo (essentials FFmpeg) + OldRipRescue -> hqdn3d + zscale + cas + gradfun
        sess.gpu_caps.vulkan_libplacebo_ok = false;
        sess.tv_upscale.quality = TvUpscaleQuality::OldRipRescue;
        sess.tv_upscale.target = TvUpscaleTarget::AutoLowRes1080p;
        sess.media.width = 640;
        sess.media.height = 360;
        let args_zs = sess.build_ffmpeg_args(0.0);
        let vf_zs = args_zs.windows(2).find(|w| w[0] == "-vf").unwrap()[1].clone();
        assert!(vf_zs.contains("hqdn3d="), "Got: {vf_zs}");
        assert!(vf_zs.contains("zscale=w=1920:h=1080:f=lanczos"), "Got: {vf_zs}");
        assert!(vf_zs.contains("cas=strength=0.55"), "Got: {vf_zs}");
        assert!(vf_zs.contains("gradfun="), "Got: {vf_zs}");
        assert!(args_zs.windows(2).any(|w| w == ["-c:v", "hevc_nvenc"]));

        // 3b) LGPL FFmpeg build with `deband` but WITHOUT `gradfun` must emit `deband`, never `gradfun`!
        sess.gpu_caps.has_gradfun = false;
        let args_lgpl = sess.build_ffmpeg_args(0.0);
        let vf_lgpl = args_lgpl.windows(2).find(|w| w[0] == "-vf").unwrap()[1].clone();
        assert!(!vf_lgpl.contains("gradfun"), "LGPL fallback must not emit gradfun: {vf_lgpl}");
        assert!(vf_lgpl.contains("deband"), "Expected LGPL deband filter: {vf_lgpl}");
        sess.gpu_caps.has_gradfun = true;

        // 4) Intel QSV VPP fallback must download hwframes as nv12 before yuv420p
        sess.hw_accel = HwAccel::Qsv;
        sess.gpu_caps.hw_accel = HwAccel::Qsv;
        sess.gpu_caps.has_vpp_qsv = true;
        sess.gpu_caps.has_hevc_qsv = true;
        let args_qsv = sess.build_ffmpeg_args(0.0);
        let vf_qsv = args_qsv.windows(2).find(|w| w[0] == "-vf").unwrap()[1].clone();
        assert!(
            vf_qsv.contains("vpp_qsv=") && vf_qsv.contains("hwdownload,format=nv12,format=yuv420p"),
            "Got: {vf_qsv}"
        );
        assert!(args_qsv.windows(2).any(|w| w == ["-c:v", "hevc_qsv"]));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_vaapi_args_for_copy_legacy_burnin_pgs_and_upscale() {
        use crate::upscale::{GpuTier, TvUpscaleTarget};

        let dir = std::env::temp_dir().join(format!("txcaster_vaapi_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1) Pure -c:v copy audio transcode does NOT initialize VAAPI hw device
        let mut sess = sample_session(false);
        sess.temp_dir = dir.clone();
        sess.hw_accel = HwAccel::Vaapi;
        sess.gpu_caps.hw_accel = HwAccel::Vaapi;
        sess.gpu_caps.has_hevc_vaapi = true;
        let args_copy = sess.build_ffmpeg_args(0.0);
        assert!(args_copy.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(!args_copy.iter().any(|a| a == "-filter_hw_device"));

        // 2) Text subtitle burn-in initializes VAAPI and appends format=nv12,hwupload + h264_vaapi
        sess.burn_in = true;
        let args_burn = sess.build_ffmpeg_args(30.0);
        assert!(args_burn.windows(2).any(|w| w == ["-filter_hw_device", "va"]));
        assert!(args_burn.windows(2).any(|w| w == ["-c:v", "h264_vaapi"]));
        let vf_burn = args_burn.windows(2).find(|w| w[0] == "-vf").unwrap()[1].clone();
        assert!(vf_burn.ends_with(",format=nv12,hwupload"), "Got: {vf_burn}");

        // 3) Bitmap PGS overlay ends with ,format=nv12,hwupload[v] + h264_vaapi
        sess.burn_in = false;
        sess.embedded_bitmap_sub = Some(0);
        let args_pgs = sess.build_ffmpeg_args(0.0);
        assert!(args_pgs.windows(2).any(|w| w == ["-filter_hw_device", "va"]));
        assert!(args_pgs.windows(2).any(|w| w == ["-c:v", "h264_vaapi"]));
        let fc_pgs = args_pgs.windows(2).find(|w| w[0] == "-filter_complex").unwrap()[1].clone();
        assert!(fc_pgs.contains(",format=nv12,hwupload[v]"), "Got: {fc_pgs}");

        // 4) Vulkan libplacebo upscale + VAAPI uses internal libplacebo Vulkan + trailing VAAPI hwupload + hevc_vaapi
        sess.embedded_bitmap_sub = None;
        sess.subtitle = None;
        sess.media.width = 1280;
        sess.media.height = 720;
        sess.gpu_caps.has_libplacebo = true;
        sess.gpu_caps.vulkan_libplacebo_ok = true;
        sess.gpu_caps.tier = GpuTier::Mid;
        sess.tv_upscale = TvUpscaleSettings {
            target: TvUpscaleTarget::AutoLowRes1080p,
            quality: TvUpscaleQuality::CinemaNeural,
            prefer_hevc: true,
        };
        let args_up = sess.build_ffmpeg_args(0.0);
        assert!(args_up.windows(2).any(|w| w == ["-filter_hw_device", "va"]));
        assert!(!args_up.iter().any(|a| a == "vulkan=vk:0"));
        let vf_up = args_up.windows(2).find(|w| w[0] == "-vf").unwrap()[1].clone();
        assert!(vf_up.contains("libplacebo=w=1920:h=1080"), "Got: {vf_up}");
        assert!(vf_up.ends_with(",format=nv12,hwupload"), "Got: {vf_up}");
        assert!(args_up.windows(2).any(|w| w == ["-c:v", "hevc_vaapi"]));

        // 5) Legacy AVI/XviD transcode with VAAPI
        sess.tv_upscale.target = TvUpscaleTarget::Off;
        sess.media.path = PathBuf::from("old.avi");
        sess.media.video_codec = "mpeg4".to_string();
        sess.media.width = 640;
        sess.media.height = 360;
        let args_avi = sess.build_ffmpeg_args(0.0);
        assert!(args_avi.windows(2).any(|w| w == ["-filter_hw_device", "va"]));
        assert!(args_avi.windows(2).any(|w| w == ["-vf", "format=nv12,hwupload"]));
        assert!(args_avi.windows(2).any(|w| w == ["-c:v", "h264_vaapi"]));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_sha256_nist_vectors() {
        // FIPS 180-4 / NIST official SHA-256 test vectors
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Multi-block streaming in uneven chunk sizes (> 128 bytes)
        let msg = b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu";
        let expected = "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1";
        assert_eq!(sha256_hex(msg), expected);
        let mut h = Sha256::new();
        h.update(&msg[..13]);
        h.update(&msg[13..77]);
        h.update(&msg[77..]);
        assert_eq!(h.finalize_hex(), expected);
    }

    #[test]
    fn test_vsr_decoder_omits_itsoffset_and_encoder_keeps_it() {
        let mut s = sample_session(false);
        s.audio_delay_ms = 350;
        let dec = s.build_vsr_decoder_args(60.0, 1280, 720, 24.0);
        assert!(
            !dec.iter().any(|a| a == "-itsoffset"),
            "Stage 1 VSR decoder must NOT emit -itsoffset: {dec:?}"
        );
        let enc = s.build_vsr_encoder_args(60.0, 3840, 2160, 24.0, "nv12");
        assert!(
            enc.windows(2).any(|w| w == ["-itsoffset", "0.350"]),
            "Stage 3 VSR encoder MUST keep -itsoffset on audio input: {enc:?}"
        );
    }

    #[test]
    fn test_escape_ffmpeg_filter_value_windows_and_special_chars() {
        assert_eq!(escape_ffmpeg_filter_value("subs_1234.srt"), "subs_1234.srt");
        assert_eq!(
            escape_ffmpeg_filter_value(r"C:\Movies\O'Brien [1080p]\sub=1,2;3.srt"),
            r"C\\:/Movies/O\\\'Brien \[1080p\]/sub\\=1\,2\;3.srt"
        );
    }

    #[test]
    fn test_amd_amf_filter_uses_shared_hw_device_args() {
        use crate::upscale::TvUpscaleTarget;

        let mut s = sample_session(false);
        s.hw_accel = HwAccel::Amf;
        s.gpu_caps.hw_accel = HwAccel::Amf;
        s.gpu_caps.has_sr_amf = true;
        s.gpu_caps.has_hevc_amf = true;
        s.media.width = 1280;
        s.media.height = 720;
        s.tv_upscale = TvUpscaleSettings {
            target: TvUpscaleTarget::AutoLowRes4K,
            quality: TvUpscaleQuality::CinemaNeural,
            prefer_hevc: true,
        };
        let args = s.build_ffmpeg_args(0.0);
        let shared = crate::upscale::amd_amf_hw_device_args();
        let expected: Vec<String> = shared.iter().map(|x| (*x).to_string()).collect();
        assert!(
            args.windows(expected.len()).any(|w| w == expected.as_slice()),
            "AMD AMF args must match upscale::amd_amf_hw_device_args(): {args:?}"
        );
        assert!(
            !args.iter().any(|a| a == "amf=amf:0"),
            "Legacy mismatched amf=amf:0 must not be emitted: {args:?}"
        );
    }

    #[test]
    fn test_lgpl_old_rip_rescue_omits_gpl_hqdn3d_and_gradfun_and_hdr_libplacebo_format() {
        use crate::upscale::TvUpscaleTarget;

        let mut s = sample_session(false);
        s.media.width = 640;
        s.media.height = 360;
        s.gpu_caps.has_zscale = true;
        s.gpu_caps.has_cas = true;
        s.gpu_caps.has_hqdn3d = false;
        s.gpu_caps.has_gradfun = false;
        s.gpu_caps.has_deband = true;
        s.tv_upscale = TvUpscaleSettings {
            target: TvUpscaleTarget::AutoLowRes1080p,
            quality: TvUpscaleQuality::OldRipRescue,
            prefer_hevc: false,
        };
        let args = s.build_ffmpeg_args(0.0);
        let vf = args.windows(2).find(|w| w[0] == "-vf").unwrap()[1].clone();
        assert!(!vf.contains("hqdn3d"), "LGPL build must NOT emit hqdn3d: {vf}");
        assert!(!vf.contains("gradfun"), "LGPL build must NOT emit gradfun: {vf}");
        assert!(vf.contains("deband"), "Expected LGPL deband filter: {vf}");

        // Verify HDR libplacebo emits explicit `:format=yuv420p` to avoid 10-bit p010le PCIe readback
        s.media.is_hdr = true;
        s.gpu_caps.has_libplacebo = true;
        s.gpu_caps.vulkan_libplacebo_ok = true;
        let args_hdr = s.build_ffmpeg_args(0.0);
        let vf_hdr = args_hdr.windows(2).find(|w| w[0] == "-vf").unwrap()[1].clone();
        assert!(
            vf_hdr.contains("tonemapping=bt.2390:format=yuv420p"),
            "Expected explicit :format=yuv420p on HDR libplacebo: {vf_hdr}"
        );
    }

    #[test]
    fn test_extract_archive_rejects_zip_slip_and_duplicate_entries() {
        let dir = std::env::temp_dir().join(format!("txcaster_zipslip_test_{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        let wanted: HashSet<String> = ["ffmpeg.exe".into()].into_iter().collect();

        // 1. Zip Slip path traversal (`../../evil.exe`) must be rejected loudly
        let zslip = dir.join("slip.zip");
        {
            let f = File::create(&zslip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("../../evil.exe", opts).unwrap();
            zw.write_all(b"MZ_EVIL").unwrap();
            zw.finish().unwrap();
        }
        let err = extract_ffmpeg_from_archive(&zslip, &out, &wanted).unwrap_err();
        assert!(err.contains("unsafe path traversal"), "Got: {err}");
        assert!(!dir.join("evil.exe").exists());

        // 2. Duplicate matching entries must be rejected
        let zdup = dir.join("dup.zip");
        {
            let f = File::create(&zdup).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("a/ffmpeg.exe", opts).unwrap();
            zw.write_all(b"MZ_ONE").unwrap();
            zw.start_file("b/ffmpeg.exe", opts).unwrap();
            zw.write_all(b"MZ_TWO").unwrap();
            zw.finish().unwrap();
        }
        let err2 = extract_ffmpeg_from_archive(&zdup, &out, &wanted).unwrap_err();
        assert!(err2.contains("duplicate"), "Got: {err2}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_download_redirect_host_allowlist() {
        assert!(is_allowed_download_redirect_host("github.com"));
        assert!(is_allowed_download_redirect_host("OBJECTS.GITHUBUSERCONTENT.COM."));
        assert!(is_allowed_download_redirect_host("release-assets.githubusercontent.com"));
        assert!(is_allowed_download_redirect_host("www.gyan.dev"));
        assert!(is_allowed_download_redirect_host("johnvansickle.com"));
        assert!(is_allowed_download_redirect_host("ffmpeg.martin-riedl.de"));
        assert!(is_allowed_download_redirect_host("evermeet.cx"));
        assert!(!is_allowed_download_redirect_host("github.com.evil.example"));
        assert!(!is_allowed_download_redirect_host("evilgithub.com"));
        assert!(!is_allowed_download_redirect_host("127.0.0.1"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_live_linux_vaapi_and_qsv_vpp_ffmpeg() {
        use crate::upscale::{GpuTier, TvUpscaleTarget};

        let (Some(ff), _) = find_ffmpeg_binaries() else {
            return;
        };
        if !test_vaapi_encoder(&ff, "h264_vaapi") {
            return;
        }
        let dir = std::env::temp_dir().join(format!("txcaster_live_vaapi_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let src = dir.join("in.mkv");
        let gen_status = Command::new(&ff)
            .args([
                "-y", "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc=s=320x180:d=0.4:r=10",
                "-c:v", "libx264",
            ])
            .arg(&src)
            .status()
            .unwrap();
        assert!(gen_status.success());

        let mut sess = sample_session(false);
        sess.media.path = src;
        sess.media.video_codec = "mpeg4".into();
        sess.media.audio_codec = "unknown".into();
        sess.media.audio_tracks.clear();
        sess.media.width = 320;
        sess.media.height = 180;
        sess.subtitle = None;
        sess.hw_accel = HwAccel::Vaapi;
        sess.gpu_caps.hw_accel = HwAccel::Vaapi;
        sess.gpu_caps.has_hevc_vaapi = test_vaapi_encoder(&ff, "hevc_vaapi");
        sess.gpu_caps.tier = GpuTier::Mid;
        sess.ffmpeg_bin = Some(ff.clone());
        sess.temp_dir = dir.clone();

        // Test 1: VAAPI H.264 transcode via build_ffmpeg_args()
        let mut args = sess.build_ffmpeg_args(0.0);
        assert_eq!(args.pop().as_deref(), Some("pipe:1"));
        let out_h264 = dir.join("out_vaapi_h264.mkv");
        args.push(out_h264.to_string_lossy().into_owned());
        let res = Command::new(&ff).args(&args).current_dir(&dir).output().unwrap();
        assert!(
            res.status.success(),
            "Live VAAPI H.264 failed: {}",
            String::from_utf8_lossy(&res.stderr)
        );
        assert!(fs::metadata(&out_h264).map(|m| m.len() > 100).unwrap_or(false));

        // Test 2: VAAPI + Vulkan libplacebo AI upscale via build_ffmpeg_args()
        let probed = crate::upscale::probe_gpu_capabilities(Some(&ff), String::new(), String::new(), String::new(), false);
        if probed.vulkan_libplacebo_ok {
            sess.media.video_codec = "h264".into();
            sess.gpu_caps.has_libplacebo = true;
            sess.gpu_caps.vulkan_libplacebo_ok = true;
            sess.tv_upscale = TvUpscaleSettings {
                target: TvUpscaleTarget::AutoLowRes1080p,
                quality: TvUpscaleQuality::CinemaNeural,
                prefer_hevc: sess.gpu_caps.has_hevc_vaapi,
            };
            let mut up_args = sess.build_ffmpeg_args(0.0);
            assert_eq!(up_args.pop().as_deref(), Some("pipe:1"));
            let out_up = dir.join("out_vaapi_up.mkv");
            up_args.push(out_up.to_string_lossy().into_owned());
            let res2 = Command::new(&ff).args(&up_args).current_dir(&dir).output().unwrap();
            assert!(
                res2.status.success(),
                "Live VAAPI + libplacebo upscale failed: {}",
                String::from_utf8_lossy(&res2.stderr)
            );
            assert!(fs::metadata(&out_up).map(|m| m.len() > 100).unwrap_or(false));
        }

        // Test 3: QSV VPP hwdownload fix via build_ffmpeg_args() (if QSV available)
        if probed.hw_accel == HwAccel::Qsv && probed.has_vpp_qsv {
            sess.hw_accel = HwAccel::Qsv;
            sess.gpu_caps = probed.clone();
            sess.gpu_caps.vulkan_libplacebo_ok = false;
            sess.tv_upscale = TvUpscaleSettings {
                target: TvUpscaleTarget::AutoLowRes1080p,
                quality: TvUpscaleQuality::CinemaNeural,
                prefer_hevc: probed.has_hevc_qsv,
            };
            let mut qsv_args = sess.build_ffmpeg_args(0.0);
            assert_eq!(qsv_args.pop().as_deref(), Some("pipe:1"));
            let out_qsv = dir.join("out_qsv_vpp.mkv");
            qsv_args.push(out_qsv.to_string_lossy().into_owned());
            let res3 = Command::new(&ff).args(&qsv_args).current_dir(&dir).output().unwrap();
            assert!(
                res3.status.success(),
                "Live QSV VPP upscale failed: {}",
                String::from_utf8_lossy(&res3.stderr)
            );
            assert!(fs::metadata(&out_qsv).map(|m| m.len() > 100).unwrap_or(false));
        }

        // Test 4: QSV + Vulkan libplacebo AI upscale with -hwaccel auto (primary Intel Linux path!)
        if probed.hw_accel == HwAccel::Qsv && probed.vulkan_libplacebo_ok {
            sess.hw_accel = HwAccel::Qsv;
            sess.gpu_caps = probed.clone();
            sess.tv_upscale = TvUpscaleSettings {
                target: TvUpscaleTarget::AutoLowRes1080p,
                quality: TvUpscaleQuality::CinemaNeural,
                prefer_hevc: probed.has_hevc_qsv,
            };
            let mut qsv_vk_args = sess.build_ffmpeg_args(0.0);
            assert_eq!(qsv_vk_args.pop().as_deref(), Some("pipe:1"));
            let out_qsv_vk = dir.join("out_qsv_vk.mkv");
            qsv_vk_args.push(out_qsv_vk.to_string_lossy().into_owned());
            let res4 = Command::new(&ff).args(&qsv_vk_args).current_dir(&dir).output().unwrap();
            assert!(
                res4.status.success(),
                "Live QSV + Vulkan libplacebo upscale failed: {}",
                String::from_utf8_lossy(&res4.stderr)
            );
            assert!(fs::metadata(&out_qsv_vk).map(|m| m.len() > 100).unwrap_or(false));
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
