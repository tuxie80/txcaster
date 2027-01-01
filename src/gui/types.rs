use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use crate::dlna::{DLNAController, TVDevice};
use crate::ffmpeg::{MediaInfo, StreamSession};
use crate::http_server::DLNAHTTPServer;
use crate::i18n::Lang;
use crate::subtitles::PreparedSubtitle;
use crate::theme::ThemeId;
use crate::upscale::GpuCapabilities;

pub(super) const VIDEO_EXTS: &[&str] = &[
    "mkv", "mp4", "m4v", "avi", "mov", "ts", "m2ts", "webm", "wmv", "mpg", "mpeg",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FilePickPurpose {
    Video,
    Subtitle,
    Font,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScreenshotState {
    WaitingFrames(u32),
    CapturedFramesAfter(u32),
    Done,
}

pub(super) enum TvWorkerJob {
    Cast {
        my_gen: u64,
        controller: DLNAController,
        device: Box<TVDevice>,
        server: Arc<DLNAHTTPServer>,
        session: Box<StreamSession>,
        video_url: String,
        didl: String,
        was_active_before: bool,
    },
    StopGraceful {
        my_gen: u64,
        label: &'static str,
        controller: DLNAController,
        server: Option<Arc<DLNAHTTPServer>>,
    },
    SimpleCmd {
        my_gen: u64,
        name: &'static str,
        controller: DLNAController,
        cmd: Box<dyn FnOnce(DLNAController) -> Result<(), String> + Send + 'static>,
    },
    SeekNative {
        my_gen: u64,
        controller: DLNAController,
        target_sec: f64,
    },
    SetVolume {
        seq: u64,
        controller: DLNAController,
        volume: u8,
    },
    SetMute {
        controller: DLNAController,
        muted: bool,
    },
    Outro {
        my_gen: u64,
        controller: DLNAController,
        outro_url: String,
        didl: String,
    },
}

pub(super) enum AppEvent {
    Log(String),
    TvsDiscovered {
        devices: Vec<TVDevice>,
        replace_all: bool,
    },
    ManualTvProbed(String, Option<TVDevice>),
    VideoAnalyzed {
        load_gen: u64,
        info: MediaInfo,
        subtitle: Option<PreparedSubtitle>,
        sub_error: Option<String>,
        adjacent_eps: (Option<PathBuf>, Option<PathBuf>),
    },
    EmbeddedSubExtracted {
        extract_gen: u64,
        sub_index: usize,
        result: Result<PreparedSubtitle, String>,
    },
    CastStarted(u64),
    CastFailed(u64, String),
    TvReachability {
        url: String,
        probe_gen: u64,
        online: bool,
    },
    TvProbeFinished {
        probe_gen: u64,
    },
    TvPollAborted,
    TvOffline {
        cast_gen: u64,
        tv_name: String,
        host: String,
    },
    PlaybackStatus {
        cast_gen: u64,
        state: String,
        rel_time: f64,
        tv_duration: f64,
        poll_failed: bool,
    },
    TvVolumeState {
        url: String,
        volume: Option<u8>,
        muted: Option<bool>,
    },
    RequestSeekRestart(u64, f64),
    FfmpegProgress {
        stage: String,
        downloaded: u64,
        total: u64,
    },
    FfmpegDownloadDone(Result<(PathBuf, PathBuf), String>),
    MpvProgress {
        stage: String,
        downloaded: u64,
        total: u64,
    },
    MpvDownloadDone(Result<PathBuf, String>),
    GpuCapabilitiesDetected(GpuCapabilities),
    FilePicked {
        purpose: FilePickPurpose,
        path: PathBuf,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AppMode {
    SmartTv,
    LocalPlayer,
}

pub(super) enum MpvModal {
    None,
    Confirm {
        os_human: String,
        install_dir: PathBuf,
        can_auto: bool,
    },
    Downloading {
        stage: String,
        downloaded: u64,
        total: u64,
        install_dir: PathBuf,
        cancel: Arc<AtomicBool>,
    },
    Notice {
        title: String,
        body: String,
    },
}

pub(super) enum MpvModalAction {
    StartDownload(PathBuf),
    Recheck,
    Dismiss,
}

pub(super) enum FfmpegModal {
    None,
    Confirm {
        os_human: String,
        missing: Vec<String>,
        install_dir: PathBuf,
    },
    Downloading {
        stage: String,
        downloaded: u64,
        total: u64,
        install_dir: PathBuf,
        cancel: Arc<AtomicBool>,
    },
    Notice {
        title: String,
        body: String,
    },
}

pub(super) enum ModalAction {
    StartDownload(PathBuf),
    Dismiss,
}

pub struct LaunchConfig {
    pub initial_file: Option<PathBuf>,
    pub autoplay: bool,
    pub start_local: bool,
    pub start_shaded: bool,
    pub theme_override: Option<ThemeId>,
    pub lang_override: Option<Lang>,
    pub screenshot_out: Option<PathBuf>,
}


#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SubSelection {
    None,
    External,
    Embedded(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SubTelemetryMode {
    Off,
    ExternalSrt,
    BurnInText,
    BurnInBitmap,
}

pub(super) struct StreamTelemetry {
    pub(super) last_sample_at: Instant,
    pub(super) prev_media_bytes: u64,
    pub(super) window_bps: VecDeque<f64>,
    pub(super) live_total_bps: u64,
    pub(super) live_video_bps: u64,
    pub(super) live_audio_bps: u64,
    pub(super) sub_bps: u64,
    pub(super) sub_bytes: u64,
    pub(super) sub_served: bool,
    pub(super) sub_mode: SubTelemetryMode,
    pub(super) buf_bytes: u64,
    pub(super) buf_cap_bytes: u64,
}

impl StreamTelemetry {
    pub(super) fn new() -> Self {
        Self {
            last_sample_at: Instant::now(),
            prev_media_bytes: 0,
            window_bps: VecDeque::with_capacity(4),
            live_total_bps: 0,
            live_video_bps: 0,
            live_audio_bps: 0,
            sub_bps: 0,
            sub_bytes: 0,
            sub_served: false,
            sub_mode: SubTelemetryMode::Off,
            buf_bytes: 0,
            buf_cap_bytes: 0,
        }
    }

    pub(super) fn reset(&mut self) {
        self.last_sample_at = Instant::now();
        self.prev_media_bytes = 0;
        self.window_bps.clear();
        self.live_total_bps = 0;
        self.live_video_bps = 0;
        self.live_audio_bps = 0;
        self.sub_bps = 0;
        self.sub_bytes = 0;
        self.sub_served = false;
        self.sub_mode = SubTelemetryMode::Off;
        self.buf_bytes = 0;
        self.buf_cap_bytes = 0;
    }

    pub(super) fn buffer_pct(&self) -> Option<u8> {
        if self.buf_cap_bytes == 0 {
            return None;
        }
        let pct = ((self.buf_bytes as f64 / self.buf_cap_bytes as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8;
        Some(pct)
    }
}

pub(super) fn format_bitrate(bps: u64) -> String {
    if bps >= 1_000_000 {
        format!("{:.1} Mb/s", bps as f64 / 1_000_000.0)
    } else if bps >= 1_000 {
        format!("{} kb/s", (bps as f64 / 1_000.0).round() as u64)
    } else if bps > 0 {
        format!("{bps} b/s")
    } else {
        "0 b/s".to_string()
    }
}


pub(super) fn format_ch_layout(ch: i64) -> String {
    match ch {
        1 => "1.0".to_string(),
        2 => "2.0".to_string(),
        6 => "5.1".to_string(),
        8 => "7.1".to_string(),
        other => format!("{other}ch"),
    }
}

