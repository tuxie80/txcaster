use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::APP_VERSION;
use crate::net_utils::format_hms;
use crate::subtitles::PreparedSubtitle;

const INCOMPATIBLE_AUDIO: &[&str] = &[
    "dts", "dca", "truehd", "mlp", "pcm_bluray", "pcm_dvd", "vorbis", "opus", "flac", "alac",
];
const DIRECT_PLAY_EXTS: &[&str] = &["mp4", "mkv", "m4v", "ts", "m2ts"];

#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub path: PathBuf,
    pub duration: f64,
    pub video_codec: String,
    pub width: u32,
    pub height: u32,
    pub audio_codec: String,
    pub audio_channels: u32,
    pub file_size: u64,
}

impl MediaInfo {
    pub fn audio_needs_transcode(&self) -> bool {
        let lower = self.audio_codec.to_lowercase();
        INCOMPATIBLE_AUDIO.contains(&lower.as_str())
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
        let warn = if self.audio_needs_transcode() {
            " [transcode audio]"
        } else {
            ""
        };
        format!(
            "Video: {} ({res}) | Audio: {} ({}ch){warn} | Duration: {dur}",
            self.video_codec.to_uppercase(),
            self.audio_codec.to_uppercase(),
            self.audio_channels
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioTarget {
    Ac3,
    Aac,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContainerFormat {
    Matroska,
    MpegTs,
}

#[derive(Debug, Clone)]
pub struct StreamSession {
    pub token: String,
    pub media: MediaInfo,
    pub subtitle: Option<PreparedSubtitle>,
    pub burn_in: bool,
    pub force_ffmpeg: bool,
    pub audio_target: AudioTarget,
    pub container_format: ContainerFormat,
    pub ffmpeg_bin: Option<PathBuf>,
    pub temp_dir: PathBuf,
}

impl StreamSession {
    pub fn use_ffmpeg(&self) -> bool {
        if self.burn_in && self.subtitle.is_some() {
            return true;
        }
        if self.force_ffmpeg || self.media.audio_needs_transcode() {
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
        self.subtitle.is_some() && !self.burn_in
    }

    pub fn build_ffmpeg_args(&self, start_seconds: f64) -> Vec<String> {
        let mut args = vec![
            "-hide_banner".to_string(),
            "-loglevel".to_string(),
            "error".to_string(),
        ];
        if start_seconds > 0.5 {
            args.push("-ss".to_string());
            args.push(format!("{start_seconds:.2}"));
        }
        args.push("-i".to_string());
        args.push(self.media.path.to_string_lossy().into_owned());
        args.extend(["-map", "0:v:0", "-map", "0:a:0?"].map(String::from));

        if self.burn_in {
            if let Some(sub) = &self.subtitle {
                let sub_name = sub
                    .utf8_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "subs.srt".to_string());
                // When input seeking with `-ss` before `-i`, video PTS resets to 0.
                // Shift PTS by +start_seconds for the subtitles filter so burned-in cues stay in sync,
                // then normalize back to 0 for clean muxing.
                let vf = if start_seconds > 0.5 {
                    format!(
                        "setpts=PTS+{start_seconds:.2}/TB,subtitles={sub_name}:charenc=UTF-8,setpts=PTS-STARTPTS"
                    )
                } else {
                    format!("subtitles={sub_name}:charenc=UTF-8")
                };
                args.extend([
                    "-vf".to_string(),
                    vf,
                    "-c:v".to_string(),
                    "libx264".to_string(),
                    "-preset".to_string(),
                    "veryfast".to_string(),
                    "-crf".to_string(),
                    "20".to_string(),
                    "-pix_fmt".to_string(),
                    "yuv420p".to_string(),
                ]);
            } else {
                args.extend(["-c:v".to_string(), "copy".to_string()]);
            }
        } else {
            // 4K video untouched
            args.extend(["-c:v".to_string(), "copy".to_string()]);
        }

        if self.media.audio_needs_transcode() || self.media.audio_codec == "unknown" || self.force_ffmpeg {
            let channels = self.media.audio_channels.clamp(2, 6);
            match self.audio_target {
                AudioTarget::Ac3 => {
                    let br = if channels >= 6 { "640k" } else { "384k" };
                    args.extend([
                        "-c:a".to_string(),
                        "ac3".to_string(),
                        "-ac".to_string(),
                        channels.to_string(),
                        "-b:a".to_string(),
                        br.to_string(),
                    ]);
                }
                AudioTarget::Aac => {
                    let br = if channels >= 6 { "384k" } else { "192k" };
                    args.extend([
                        "-c:a".to_string(),
                        "aac".to_string(),
                        "-ac".to_string(),
                        channels.to_string(),
                        "-b:a".to_string(),
                        br.to_string(),
                    ]);
                }
            }
        } else {
            args.extend(["-c:a".to_string(), "copy".to_string()]);
        }

        args.push("-sn".to_string());
        match self.container_format {
            ContainerFormat::MpegTs => args.extend(["-f".to_string(), "mpegts".to_string(), "pipe:1".to_string()]),
            ContainerFormat::Matroska => args.extend(["-f".to_string(), "matroska".to_string(), "pipe:1".to_string()]),
        }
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

pub fn get_ffmpeg_install_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let probe = dir.join(format!(".write_test_{}", std::process::id()));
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
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn find_ffmpeg_binaries() -> (Option<PathBuf>, Option<PathBuf>) {
    let ff_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    let fp_name = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };

    let mut search_dirs: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(p) = exe.parent()
    {
        search_dirs.push(p.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir()
        && !search_dirs.contains(&cwd)
    {
        search_dirs.push(cwd);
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
            if c.is_file() {
                ffmpeg = Some(clean_abs_path(c));
            }
        }
        if ffprobe.is_none() {
            let c = dir.join(fp_name);
            if c.is_file() {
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
            if sibling.is_file() {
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
            vec!["https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip"],
            vec!["https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip"],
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

fn write_binary_atomic(reader: &mut dyn Read, install_dir: &Path, target_name: &str) -> Result<PathBuf, String> {
    let target = install_dir.join(target_name);
    let part = install_dir.join(format!(".{target_name}.{}.part", std::process::id()));
    let res = (|| -> Result<(), String> {
        let mut out = File::create(&part).map_err(|e| format!("Cannot create {}: {e}", part.display()))?;
        io::copy(reader, &mut out).map_err(|e| format!("Write error for {target_name}: {e}"))?;
        out.flush().map_err(|e| format!("Flush error: {e}"))?;
        drop(out);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&part, fs::Permissions::from_mode(0o755));
        }

        fs::rename(&part, &target).map_err(|e| format!("Cannot install {target_name}: {e}"))?;

        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("xattr")
                .args(["-d", "com.apple.quarantine"])
                .arg(&target)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_file(&part);
    }
    res?;
    Ok(target)
}

pub fn extract_ffmpeg_from_archive(
    archive_path: &Path,
    install_dir: &Path,
    wanted: &HashSet<String>,
) -> Result<Vec<PathBuf>, String> {
    let lower = archive_path
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();

    let mut extracted = Vec::new();

    if lower.ends_with(".zip") {
        let file = File::open(archive_path).map_err(|e| format!("Cannot open ZIP: {e}"))?;
        let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("Invalid ZIP: {e}"))?;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| format!("ZIP entry error: {e}"))?;
            if entry.is_dir() {
                continue;
            }
            let fname = Path::new(entry.name())
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if wanted.contains(&fname) {
                extracted.push(write_binary_atomic(&mut entry, install_dir, &fname)?);
            }
        }
    } else if lower.ends_with(".tar.xz") {
        let file = File::open(archive_path).map_err(|e| format!("Cannot open TAR.XZ: {e}"))?;
        let mut buf_reader = BufReader::new(file);
        let tar_path = archive_path.with_extension("tar");
        {
            let mut tar_out = File::create(&tar_path).map_err(|e| format!("Cannot unpack XZ: {e}"))?;
            lzma_rs::xz_decompress(&mut buf_reader, &mut tar_out)
                .map_err(|e| format!("XZ decompression error: {e}"))?;
        }
        let tar_file = File::open(&tar_path).map_err(|e| format!("Cannot open TAR: {e}"))?;
        let mut archive = tar::Archive::new(tar_file);
        for entry_res in archive.entries().map_err(|e| format!("TAR error: {e}"))? {
            let mut entry = entry_res.map_err(|e| format!("TAR entry error: {e}"))?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let fname = entry
                .path()
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
                .unwrap_or_default();
            if wanted.contains(&fname) {
                extracted.push(write_binary_atomic(&mut entry, install_dir, &fname)?);
            }
        }
        let _ = fs::remove_file(&tar_path);
    } else {
        return Err(format!("Unsupported archive format: {lower}"));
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

    let client = Client::builder()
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
        let tmp_dir = std::env::temp_dir().join(format!("txcaster_dl_{}_{}", std::process::id(), plan_idx));
        let _ = fs::create_dir_all(&tmp_dir);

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

                let mut resp = client
                    .get(*url)
                    .send()
                    .map_err(|e| format!("Download failed: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("Server returned HTTP {}", resp.status()));
                }

                let total = resp.content_length().unwrap_or(0);
                let final_name = Url::parse(resp.url().as_str())
                    .ok()
                    .and_then(|u| {
                        u.path_segments()
                            .and_then(|mut s| s.next_back().map(|x| x.to_string()))
                    })
                    .filter(|n| n.ends_with(".zip") || n.ends_with(".tar.xz"))
                    .unwrap_or_else(|| format!("ffmpeg_{idx}.zip"));
                let archive_path = tmp_dir.join(final_name);

                let mut out = File::create(&archive_path).map_err(|e| format!("Cannot save archive: {e}"))?;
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
                    out.write_all(&buf[..n]).map_err(|e| format!("Disk write error: {e}"))?;
                    downloaded += n as u64;
                    progress_cb(format!("Downloading FFmpeg{part_lbl}..."), downloaded, total);
                }
                out.flush().map_err(|e| format!("Flush error: {e}"))?;
                drop(out);

                progress_cb(format!("Extracting FFmpeg{part_lbl}..."), 100, 100);
                extract_ffmpeg_from_archive(&archive_path, install_dir, &wanted)?;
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
                let status = cmd
                    .status()
                    .map_err(|e| format!("Cannot execute {}: {e}", bin.display()))?;
                if !status.success() {
                    return Err(format!("Binary {} exited with {status}.", bin.display()));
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
}

#[derive(Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
}

#[derive(Deserialize)]
struct FfprobeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    channels: Option<u32>,
}

pub fn probe_media(video_path: &Path, ffprobe_bin: Option<&Path>) -> MediaInfo {
    let file_size = fs::metadata(video_path).map(|m| m.len()).unwrap_or(0);
    let mut info = MediaInfo {
        path: video_path.to_path_buf(),
        duration: 0.0,
        video_codec: "unknown".to_string(),
        width: 0,
        height: 0,
        audio_codec: "unknown".to_string(),
        audio_channels: 2,
        file_size,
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
    ])
    .arg(video_path)
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    apply_no_window(&mut cmd);

    let Ok(output) = cmd.output() else {
        return info;
    };
    if !output.status.success() {
        return info;
    }

    let json_str = String::from_utf8_lossy(&output.stdout);
    let Ok(parsed) = serde_json::from_str::<FfprobeOutput>(&json_str) else {
        return info;
    };

    if let Some(dur) = parsed
        .format
        .and_then(|f| f.duration)
        .and_then(|d| d.parse::<f64>().ok())
    {
        info.duration = dur;
    }

    if let Some(streams) = parsed.streams {
        for s in streams {
            match s.codec_type.as_deref() {
                Some("video") if info.video_codec == "unknown" => {
                    info.video_codec = s.codec_name.unwrap_or_else(|| "unknown".into()).to_lowercase();
                    info.width = s.width.unwrap_or(0);
                    info.height = s.height.unwrap_or(0);
                }
                Some("audio") if info.audio_codec == "unknown" => {
                    info.audio_codec = s.codec_name.unwrap_or_else(|| "unknown".into()).to_lowercase();
                    info.audio_channels = s.channels.unwrap_or(2);
                }
                _ => {}
            }
        }
    }

    info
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
                video_codec: "hevc".into(),
                width: 3840,
                height: 2160,
                audio_codec: "dts".into(),
                audio_channels: 6,
                file_size: 1000,
            },
            subtitle: Some(PreparedSubtitle {
                original_path: PathBuf::from("movie.srt"),
                utf8_path: PathBuf::from("subs_1234.srt"),
                detected_encoding: "windows-1250".into(),
            }),
            burn_in,
            force_ffmpeg: false,
            audio_target: AudioTarget::Ac3,
            container_format: ContainerFormat::Matroska,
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
        let s = sample_session(true);
        assert!(!s.send_external_subtitles());

        let args_zero = s.build_ffmpeg_args(0.0);
        let vf0 = args_zero.windows(2).find(|w| w[0] == "-vf").unwrap()[1].clone();
        assert_eq!(vf0, "subtitles=subs_1234.srt:charenc=UTF-8");

        let args_seek = s.build_ffmpeg_args(2400.0);
        let vf_seek = args_seek.windows(2).find(|w| w[0] == "-vf").unwrap()[1].clone();
        assert_eq!(
            vf_seek,
            "setpts=PTS+2400.00/TB,subtitles=subs_1234.srt:charenc=UTF-8,setpts=PTS-STARTPTS"
        );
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
}
