use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Layout, Margin, Pos2,
    Rect, ResizeDirection, RichText, ScrollArea, Sense, Stroke, StrokeKind, Vec2, pos2, vec2,
};
use eframe::glow::{self, HasContext as _};
use uuid::Uuid;

use crate::{APP_VERSION, OUTRO_CARD_JPG};
use crate::dlna::{
    DLNAController, TVDevice, build_didl_lite, build_image_didl_lite, check_tv_reachable,
    discover_dlna_tvs, probe_tv_by_ip,
};
use crate::ffmpeg::{
    AudioTarget, AudioTrack, ContainerFormat, EmbeddedSubtitle, HwAccel, MediaInfo, StreamSession,
    SubtitleBgStyle, SubtitleStyle, apply_no_window, detect_os_and_arch, download_and_install_ffmpeg,
    extract_embedded_subtitle_to_srt, find_ffmpeg_binaries, get_ffmpeg_download_plans,
    get_ffmpeg_install_dir, probe_media, read_ttf_family_name,
};
use crate::http_server::{BridgeHooks, DEFAULT_HTTP_PORT, DLNAHTTPServer};
use crate::i18n::{self, Lang};
use crate::icons::{self, Icon};
use crate::mpv_player::{
    AudioMixMode, HdrToneMapping, LocalMpvPlayer, TargetGamut, VideoColorSettings,
    can_auto_download_mpv, download_and_install_mpv, find_mpv_library, get_mpv_install_dir,
    mpv_install_hint_for_os, set_prevent_display_sleep,
};
use crate::net_utils::{format_hms, get_local_lan_ip};
use crate::prefs::Preferences;
use crate::subtitles::{PreparedSubtitle, convert_srt_to_utf8, find_matching_subtitle};
use crate::theme::{self, Palette, ThemeId};
use crate::upscale::{
    GpuCapabilities, LocalUpscaleSettings, TvUpscaleQuality, TvUpscaleTarget, UpscalePreset,
    compute_tv_upscale_dims, probe_gpu_capabilities,
};
use crate::web_stream::{
    ExternalCastRequest, ResolvedWebStream, is_supported_stream_url, probe_network_stream,
    resolve_web_url,
};

const VIDEO_EXTS: &[&str] = &[
    "mkv", "mp4", "m4v", "avi", "mov", "ts", "m2ts", "webm", "wmv", "mpg", "mpeg",
];

enum AppEvent {
    Log(String),
    TvsDiscovered {
        devices: Vec<TVDevice>,
        replace_all: bool,
    },
    ManualTvProbed(String, Option<TVDevice>),
    VideoAnalyzed {
        info: MediaInfo,
        subtitle: Option<PreparedSubtitle>,
        sub_error: Option<String>,
    },
    EmbeddedSubExtracted {
        sub_index: usize,
        result: Result<PreparedSubtitle, String>,
    },
    CastStarted(u64),
    CastFailed(u64, String),
    TvReachability {
        url: String,
        online: bool,
    },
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
    },
    TvVolumeState {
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
    WebStreamResolved {
        result: Result<ResolvedWebStream, String>,
        target_mode: Option<AppMode>,
        auto_play: bool,
    },
    ExternalStreamRequest(ExternalCastRequest),
    ExternalStopRequest,
}

#[derive(Default)]
struct BridgeStatusSnapshot {
    port: u16,
    selected_tv: Option<String>,
    playback_state: String,
    mode: String,
    current_title: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AppMode {
    SmartTv,
    LocalPlayer,
}

enum MpvModal {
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

enum MpvModalAction {
    StartDownload(PathBuf),
    Recheck,
    Dismiss,
}

enum FfmpegModal {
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

enum ModalAction {
    StartDownload(PathBuf),
    Dismiss,
}

pub struct LaunchConfig {
    pub initial_file: Option<PathBuf>,
    pub autoplay: bool,
    pub start_local: bool,
    pub theme_override: Option<ThemeId>,
    pub lang_override: Option<Lang>,
    pub screenshot_out: Option<PathBuf>,
}

pub struct TxCasterApp {
    tx: Sender<AppEvent>,
    rx: Receiver<AppEvent>,
    ctx_ref: egui::Context,

    prefs: Preferences,
    palette: Palette,
    ephemeral: bool,
    mode: AppMode,

    server: Option<Arc<DLNAHTTPServer>>,
    temp_dir: PathBuf,

    ffmpeg_bin: Option<PathBuf>,
    ffprobe_bin: Option<PathBuf>,
    hw_accel: HwAccel,
    gpu_caps: GpuCapabilities,
    ffmpeg_modal: FfmpegModal,
    show_sub_style_modal: bool,
    show_web_stream_modal: bool,
    web_stream_url_input: String,
    web_stream_referer_input: String,
    web_stream_notice: Option<String>,
    pending_web_target_mode: Option<AppMode>,
    bridge_status: Arc<RwLock<BridgeStatusSnapshot>>,

    // Local Desktop Theater Player (libmpv)
    mpv_lib_path: Option<PathBuf>,
    mpv: Option<LocalMpvPlayer>,
    mpv_modal: MpvModal,
    is_fullscreen: bool,
    always_on_top: bool,
    last_pointer_pos: Option<Pos2>,
    last_mouse_move: Instant,
    hud_hovered: bool,
    local_slider_dragging: bool,
    show_sync_popover: bool,
    show_color_popover: bool,
    show_upscale_popover: bool,
    upscale_ab_bypass: bool,
    dismissed_upscale_prompt_path: Option<PathBuf>,
    context_menu_open: bool,
    sleep_inhibited: bool,
    local_eof_handled: bool,
    osd_toast: Option<(String, Instant)>,
    last_mpv_poll: Instant,

    devices: Vec<TVDevice>,
    selected_tv: Option<usize>,
    tv_online_state: Option<bool>,
    tv_offline_banner: Option<String>,
    tv_volume: Option<u8>,
    tv_muted: bool,
    pending_tv_vol: Option<(u8, Instant)>,
    discovering: bool,
    manual_ip: String,
    probing_ip: bool,

    current_media: Option<MediaInfo>,
    cached_adjacent_eps: (Option<PathBuf>, Option<PathBuf>),
    analyzing_media: bool,
    selected_audio: usize,
    external_subtitle: Option<PreparedSubtitle>,
    extracted_mkv_subtitle: Option<(usize, PreparedSubtitle)>,
    sub_selection: SubSelection,
    extracting_mkv_sub: bool,
    sub_error_note: Option<String>,

    controller: Option<DLNAController>,
    cast_gen: Arc<AtomicU64>,
    tv_cmd_lock: Arc<Mutex<()>>,
    pending_seek: Option<(f64, Instant)>,
    active_cast_path: Option<PathBuf>,
    active_cast_uses_ffmpeg: bool,
    was_playing_movie: bool,
    user_stopped_cast: bool,
    outro_cast_sent: bool,
    playback_state: String,
    current_pos_sec: f64,
    total_dur_sec: f64,
    stream_offset_sec: f64,
    slider_dragging: bool,
    last_poll: Instant,
    poll_in_flight: bool,
    pending_stream_apply: bool,
    pending_resume_after_extract: Option<f64>,
    stop_sent_on_exit: bool,
    telemetry: StreamTelemetry,

    autoplay_pending: bool,
    logs: Vec<String>,
    log_copied_at: Option<Instant>,

    screenshot_out: Option<PathBuf>,
    screenshot_frames: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubSelection {
    None,
    External,
    Embedded(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubTelemetryMode {
    Off,
    ExternalSrt,
    BurnInText,
    BurnInBitmap,
}

struct StreamTelemetry {
    last_sample_at: Instant,
    prev_media_bytes: u64,
    window_bps: VecDeque<f64>,
    live_total_bps: u64,
    live_video_bps: u64,
    live_audio_bps: u64,
    sub_bps: u64,
    sub_bytes: u64,
    sub_served: bool,
    sub_mode: SubTelemetryMode,
    buf_bytes: u64,
    buf_cap_bytes: u64,
}

impl StreamTelemetry {
    fn new() -> Self {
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

    fn reset(&mut self) {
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

    fn buffer_pct(&self) -> Option<u8> {
        if self.buf_cap_bytes == 0 {
            return None;
        }
        let pct = ((self.buf_bytes as f64 / self.buf_cap_bytes as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8;
        Some(pct)
    }
}

fn format_bitrate(bps: u64) -> String {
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

impl TxCasterApp {
    pub fn new(cc: &eframe::CreationContext<'_>, cfg: LaunchConfig) -> Self {
        let mut prefs = Preferences::load();
        if let Some(t) = cfg.theme_override {
            prefs.theme = t;
        }
        if let Some(l) = cfg.lang_override {
            prefs.lang = l;
        }
        let palette = theme::apply(&cc.egui_ctx, prefs.theme);
        let ephemeral = cfg.screenshot_out.is_some();

        let (tx, rx) = mpsc::channel::<AppEvent>();
        let ctx_ref = cc.egui_ctx.clone();

        let temp_dir = std::env::temp_dir().join(format!("txcaster_{}", Uuid::new_v4().simple()));
        let _ = fs::create_dir_all(&temp_dir);

        let log_tx = tx.clone();
        let log_ctx = ctx_ref.clone();
        let log_cb: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |msg: String| {
            let _ = log_tx.send(AppEvent::Log(msg));
            log_ctx.request_repaint();
        });

        let (server, server_err) = match DLNAHTTPServer::start(DEFAULT_HTTP_PORT, Arc::clone(&log_cb)) {
            Ok(srv) => (Some(Arc::new(srv)), None),
            Err(e) => (None, Some(e)),
        };

        let (ffmpeg_bin, ffprobe_bin) = find_ffmpeg_binaries();
        let mpv_lib_path = find_mpv_library();
        let (_, _, os_human) = detect_os_and_arch();
        let manual_ip = prefs.last_manual_ip.clone();
        let initial_mode = if cfg.start_local {
            AppMode::LocalPlayer
        } else {
            AppMode::SmartTv
        };

        let saved_devices = if ephemeral {
            Vec::new()
        } else {
            prefs.saved_tvs.clone()
        };
        let initial_selected_tv = if saved_devices.is_empty() {
            None
        } else {
            prefs
                .last_selected_tv_url
                .as_deref()
                .and_then(|url| saved_devices.iter().position(|d| d.av_transport_url == url))
                .or(Some(0))
        };

        let (gl_vendor, gl_renderer, gl_version, gl_has_compute_ext) = cc
            .gl
            .as_ref()
            .map(|gl| unsafe {
                let exts = gl.supported_extensions();
                let has_compute = exts.contains("GL_ARB_compute_shader")
                    || exts.contains("ARB_compute_shader");
                (
                    gl.get_parameter_string(glow::VENDOR),
                    gl.get_parameter_string(glow::RENDERER),
                    gl.get_parameter_string(glow::VERSION),
                    has_compute,
                )
            })
            .unwrap_or_default();
        let initial_gpu_caps = GpuCapabilities::from_gl_strings(
            gl_vendor,
            gl_renderer,
            gl_version,
            gl_has_compute_ext,
        );

        let bridge_status = Arc::new(RwLock::new(BridgeStatusSnapshot {
            port: server.as_ref().map(|s| s.port()).unwrap_or(DEFAULT_HTTP_PORT),
            selected_tv: initial_selected_tv
                .and_then(|i| saved_devices.get(i))
                .map(|d| d.friendly_name.clone()),
            playback_state: "READY".to_string(),
            mode: if initial_mode == AppMode::LocalPlayer {
                "local".to_string()
            } else {
                "tv".to_string()
            },
            current_title: None,
        }));

        if let Some(srv) = &server {
            let st_snap = Arc::clone(&bridge_status);
            let cast_tx = tx.clone();
            let cast_ctx = ctx_ref.clone();
            let stop_tx = tx.clone();
            let stop_ctx = ctx_ref.clone();
            srv.set_bridge_hooks(BridgeHooks {
                status: Arc::new(move || {
                    let guard = st_snap.read().ok();
                    serde_json::json!({
                        "app": "TxCaster",
                        "version": APP_VERSION,
                        "ok": true,
                        "port": guard.as_ref().map(|g| g.port).unwrap_or(DEFAULT_HTTP_PORT),
                        "selected_tv": guard.as_ref().and_then(|g| g.selected_tv.clone()),
                        "playback_state": guard.as_ref().map(|g| g.playback_state.clone()).unwrap_or_else(|| "READY".to_string()),
                        "mode": guard.as_ref().map(|g| g.mode.clone()).unwrap_or_else(|| "tv".to_string()),
                        "current_title": guard.as_ref().and_then(|g| g.current_title.clone()),
                    })
                }),
                cast: Arc::new(move |req| {
                    let _ = cast_tx.send(AppEvent::ExternalStreamRequest(req));
                    cast_ctx.request_repaint();
                }),
                stop: Arc::new(move || {
                    let _ = stop_tx.send(AppEvent::ExternalStopRequest);
                    stop_ctx.request_repaint();
                }),
            });
        }

        let mut app = Self {
            tx,
            rx,
            ctx_ref,
            prefs,
            palette,
            ephemeral,
            mode: initial_mode,
            server,
            temp_dir,
            ffmpeg_bin,
            ffprobe_bin,
            hw_accel: HwAccel::Cpu,
            gpu_caps: initial_gpu_caps,
            ffmpeg_modal: FfmpegModal::None,
            show_sub_style_modal: false,
            show_web_stream_modal: false,
            web_stream_url_input: String::new(),
            web_stream_referer_input: String::new(),
            web_stream_notice: None,
            pending_web_target_mode: None,
            bridge_status,
            mpv_lib_path,
            mpv: None,
            mpv_modal: MpvModal::None,
            is_fullscreen: false,
            always_on_top: false,
            last_pointer_pos: None,
            last_mouse_move: Instant::now(),
            hud_hovered: false,
            local_slider_dragging: false,
            show_sync_popover: false,
            show_color_popover: false,
            show_upscale_popover: false,
            upscale_ab_bypass: false,
            dismissed_upscale_prompt_path: None,
            context_menu_open: false,
            sleep_inhibited: false,
            local_eof_handled: false,
            osd_toast: None,
            last_mpv_poll: Instant::now(),
            devices: saved_devices,
            selected_tv: initial_selected_tv,
            tv_online_state: None,
            tv_offline_banner: None,
            tv_volume: None,
            tv_muted: false,
            pending_tv_vol: None,
            discovering: false,
            manual_ip,
            probing_ip: false,
            current_media: None,
            cached_adjacent_eps: (None, None),
            analyzing_media: false,
            selected_audio: 0,
            external_subtitle: None,
            extracted_mkv_subtitle: None,
            sub_selection: SubSelection::None,
            extracting_mkv_sub: false,
            sub_error_note: None,
            controller: None,
            cast_gen: Arc::new(AtomicU64::new(0)),
            tv_cmd_lock: Arc::new(Mutex::new(())),
            pending_seek: None,
            active_cast_path: None,
            active_cast_uses_ffmpeg: false,
            was_playing_movie: false,
            user_stopped_cast: false,
            outro_cast_sent: false,
            playback_state: "READY".to_string(),
            current_pos_sec: 0.0,
            total_dur_sec: 0.0,
            stream_offset_sec: 0.0,
            slider_dragging: false,
            last_poll: Instant::now(),
            poll_in_flight: false,
            pending_stream_apply: false,
            pending_resume_after_extract: None,
            stop_sent_on_exit: false,
            telemetry: StreamTelemetry::new(),
            autoplay_pending: cfg.autoplay && cfg.initial_file.is_some(),
            logs: Vec::new(),
            log_copied_at: None,
            screenshot_out: cfg.screenshot_out,
            screenshot_frames: 0,
        };

        if app.ephemeral && !(cfg.start_local && cfg.initial_file.is_some()) {
            app.populate_demo_state();
            return app;
        }

        if let Some(err) = server_err {
            app.push_log(format!("HTTP server error: {err}"));
            app.ffmpeg_modal = FfmpegModal::Notice {
                title: "HTTP Server Error".to_string(),
                body: format!("{err}\n\nPlease check your firewall or port permissions."),
            };
        } else if let Some(srv) = &app.server {
            app.push_log(format!(
                "TxCaster v{APP_VERSION} · {os_human} · HTTP {}:{}",
                get_local_lan_ip("8.8.8.8"),
                srv.port()
            ));
        }

        if let (Some(ff), Some(_fp)) = (app.ffmpeg_bin.clone(), &app.ffprobe_bin) {
            app.push_log(format!("FFmpeg: {}", ff.display()));
            app.detect_hw_accel_async(ff);
        } else {
            let mut missing = Vec::new();
            if app.ffmpeg_bin.is_none() {
                missing.push("ffmpeg".to_string());
            }
            if app.ffprobe_bin.is_none() {
                missing.push("ffprobe".to_string());
            }
            app.push_log(format!("Missing tools: {}", missing.join(", ")));
            app.open_ffmpeg_confirm_modal();
        }

        if let Some(lib) = &app.mpv_lib_path {
            app.push_log(format!("Local Player engine ready: {}", lib.display()));
        }

        if let Some(path) = cfg.initial_file {
            let as_str = path.to_string_lossy().into_owned();
            if is_supported_stream_url(&as_str) {
                app.load_web_url(as_str, None, Vec::new(), None, None, false, cfg.autoplay);
            } else {
                app.load_video_file(path);
            }
        }

        if app.devices.is_empty() {
            app.discover_tvs_async(false);
        } else {
            let names: Vec<String> = app.devices.iter().map(|d| d.friendly_name.clone()).collect();
            app.push_log(format!(
                "Loaded {} saved home TV(s): {} (instant start, no scan needed)",
                app.devices.len(),
                names.join(", ")
            ));
            app.probe_selected_tv_online_async();
        }
        app
    }

    fn populate_demo_state(&mut self) {
        self.devices = vec![
            TVDevice {
                friendly_name: "Living Room Q80T 65\"".to_string(),
                manufacturer: "Samsung Electronics".to_string(),
                model_name: "QE65Q80T".to_string(),
                host: "192.168.0.50".to_string(),
                location: "http://192.168.0.50:9197/dmr".to_string(),
                av_transport_url: "http://192.168.0.50:9197/upnp/control/AVTransport1".to_string(),
                rendering_control_url: None,
                udn: "uuid:demo-samsung".to_string(),
                is_samsung: true,
            },
            TVDevice {
                friendly_name: "OLED55C3".to_string(),
                manufacturer: "LG Electronics".to_string(),
                model_name: "OLED55C3".to_string(),
                host: "192.168.0.64".to_string(),
                location: "http://192.168.0.64:1661/".to_string(),
                av_transport_url: "http://192.168.0.64:1661/avt".to_string(),
                rendering_control_url: None,
                udn: "uuid:demo-lg".to_string(),
                is_samsung: false,
            },
        ];
        self.selected_tv = Some(0);
        self.tv_online_state = Some(true);
        self.manual_ip = "192.168.0.50".to_string();
        self.ffmpeg_bin = Some(PathBuf::from("ffmpeg.exe"));
        self.ffprobe_bin = Some(PathBuf::from("ffprobe.exe"));
        self.hw_accel = HwAccel::NvencCuda;
        self.current_media = Some(MediaInfo {
            path: PathBuf::from(r"D:\Videos\19150364-uhd_3840_2160_60fps.mp4"),
            duration: 12.9,
            video_codec: "h264".to_string(),
            video_codec_tag: "avc1".to_string(),
            mp4_moov_at_end: false,
            is_hdr: false,
            width: 3840,
            height: 2160,
            fps: 60.0,
            video_bitrate_bps: 25_096_386,
            audio_codec: "aac".to_string(),
            audio_channels: 2,
            audio_bitrate_bps: 189_375,
            file_size: 40_630_393,
            audio_tracks: vec![AudioTrack {
                audio_index: 0,
                codec_name: "aac".into(),
                channels: 2,
                bitrate_bps: 189_375,
                language: "und".into(),
                title: "Stereo 48kHz".into(),
                is_default: true,
            }],
            embedded_subtitles: Vec::new(),
            chapters: Vec::new(),
            network: None,
        });
        self.external_subtitle = Some(PreparedSubtitle {
            original_path: PathBuf::from(r"D:\Videos\19150364-uhd_3840_2160_60fps.cs.srt"),
            utf8_path: self.temp_dir.join("subs.srt"),
            detected_encoding: "windows-1250".to_string(),
        });
        self.sub_selection = SubSelection::External;
        self.playback_state = "PLAYING".to_string();
        self.current_pos_sec = 4.5;
        self.total_dur_sec = 12.9;
        self.telemetry.live_total_bps = 25_285_761;
        self.telemetry.live_video_bps = 25_096_386;
        self.telemetry.live_audio_bps = 189_375;
        self.telemetry.sub_bps = 82;
        self.telemetry.sub_bytes = 2_048;
        self.telemetry.sub_served = true;
        self.telemetry.sub_mode = SubTelemetryMode::ExternalSrt;
        self.telemetry.buf_bytes = 62 * 1024 * 1024;
        self.telemetry.buf_cap_bytes = 64 * 1024 * 1024;
        self.prefs.show_log = true;
        self.logs = vec![
            format!("[20:14:02] TxCaster v{APP_VERSION} · Windows (64-bit x86_64) · HTTP 192.168.0.231:8200"),
            "[20:14:03] SSDP discovered 2 DLNA renderers: Living Room Q80T 65\", OLED55C3".into(),
            "[20:14:08] Subtitles detected: 19150364-uhd_3840_2160_60fps.cs.srt (windows-1250 -> UTF-8)".into(),
            "[20:14:09] Casting -> Living Room Q80T 65\" | 4K H264 (3840x2160) + AAC 2ch (189k) + CaptionInfoEx".into(),
        ];
    }

    fn save_prefs(&self) {
        if !self.ephemeral {
            self.prefs.save();
        }
    }

    fn detect_hw_accel_async(&self, ffmpeg_bin: PathBuf) {
        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        let gl_vendor = self.gpu_caps.gl_vendor.clone();
        let gl_renderer = self.gpu_caps.gl_renderer.clone();
        let gl_version = self.gpu_caps.gl_version.clone();
        let gl_has_compute = self.gpu_caps.gl_supports_compute;
        thread::spawn(move || {
            let caps = probe_gpu_capabilities(
                Some(&ffmpeg_bin),
                gl_vendor,
                gl_renderer,
                gl_version,
                gl_has_compute,
            );
            Self::send_event_bg(&tx, &ctx, AppEvent::GpuCapabilitiesDetected(caps));
        });
    }

    fn apply_local_upscale(&mut self) {
        let (src_w, src_h) = self
            .current_media
            .as_ref()
            .map(|m| (m.width, m.height))
            .unwrap_or((0, 0));
        if let Some(mpv) = &mut self.mpv {
            mpv.apply_upscale_settings(
                &self.prefs.local_upscale,
                &self.prefs.local_color,
                &self.gpu_caps,
                &self.temp_dir,
                self.upscale_ab_bypass,
                src_w,
                src_h,
            );
        }
    }

    fn push_log(&mut self, msg: String) {
        let ts = Local::now().format("%H:%M:%S");
        self.logs.push(format!("[{ts}] {msg}"));
        if self.logs.len() > 300 {
            let drain = self.logs.len() - 300;
            self.logs.drain(0..drain);
        }
    }

    fn send_event_bg(tx: &Sender<AppEvent>, ctx: &egui::Context, ev: AppEvent) {
        let _ = tx.send(ev);
        ctx.request_repaint();
    }

    // -------------------------------------------------------------------------
    // FFmpeg download modal
    // -------------------------------------------------------------------------

    fn open_ffmpeg_confirm_modal(&mut self) {
        let (os_key, arch_key, os_human) = detect_os_and_arch();
        let mut missing = Vec::new();
        if self.ffmpeg_bin.is_none() {
            missing.push("ffmpeg".to_string());
        }
        if self.ffprobe_bin.is_none() {
            missing.push("ffprobe".to_string());
        }
        if missing.is_empty() {
            return;
        }
        if get_ffmpeg_download_plans(os_key, arch_key).is_empty() {
            self.ffmpeg_modal = FfmpegModal::Notice {
                title: "FFmpeg".to_string(),
                body: format!(
                    "Missing {} on {os_human}. Please install ffmpeg via your package manager.",
                    missing.join(", ")
                ),
            };
            return;
        }
        let install_dir = get_ffmpeg_install_dir();
        self.ffmpeg_modal = FfmpegModal::Confirm {
            os_human,
            missing,
            install_dir,
        };
    }

    fn open_ffmpeg_upgrade_modal(&mut self) {
        let (os_key, arch_key, os_human) = detect_os_and_arch();
        if get_ffmpeg_download_plans(os_key, arch_key).is_empty() {
            return;
        }
        let install_dir = self
            .ffmpeg_bin
            .as_ref()
            .and_then(|p| p.parent().map(PathBuf::from))
            .unwrap_or_else(get_ffmpeg_install_dir);
        self.ffmpeg_modal = FfmpegModal::Confirm {
            os_human,
            missing: vec!["FFmpeg Full (Vulkan + libplacebo AI shaders)".to_string()],
            install_dir,
        };
    }

    fn start_ffmpeg_download(&mut self, install_dir: PathBuf) {
        let cancel = Arc::new(AtomicBool::new(false));
        self.ffmpeg_modal = FfmpegModal::Downloading {
            stage: "Connecting...".to_string(),
            downloaded: 0,
            total: 0,
            install_dir: install_dir.clone(),
            cancel: Arc::clone(&cancel),
        };

        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            let tx_prog = tx.clone();
            let ctx_prog = ctx.clone();
            let tx_log = tx.clone();
            let ctx_log = ctx.clone();

            let res = download_and_install_ffmpeg(
                &install_dir,
                move |stage, downloaded, total| {
                    Self::send_event_bg(
                        &tx_prog,
                        &ctx_prog,
                        AppEvent::FfmpegProgress {
                            stage,
                            downloaded,
                            total,
                        },
                    );
                },
                cancel,
                move |msg| Self::send_event_bg(&tx_log, &ctx_log, AppEvent::Log(msg)),
            );
            Self::send_event_bg(&tx, &ctx, AppEvent::FfmpegDownloadDone(res));
        });
    }

    // -------------------------------------------------------------------------
    // Local Desktop Theater Player (libmpv), Fullscreen & Bidirectional Handoff
    // -------------------------------------------------------------------------

    fn show_osd_toast(&mut self, msg: impl Into<String>) {
        self.osd_toast = Some((msg.into(), Instant::now()));
        self.ctx_ref.request_repaint();
    }

    fn open_mpv_confirm_modal(&mut self) {
        let (_, _, os_human) = detect_os_and_arch();
        let install_dir = get_mpv_install_dir();
        self.mpv_modal = MpvModal::Confirm {
            os_human,
            install_dir,
            can_auto: can_auto_download_mpv(),
        };
    }

    fn start_mpv_download(&mut self, install_dir: PathBuf) {
        let cancel = Arc::new(AtomicBool::new(false));
        self.mpv_modal = MpvModal::Downloading {
            stage: "Connecting...".to_string(),
            downloaded: 0,
            total: 0,
            install_dir: install_dir.clone(),
            cancel: Arc::clone(&cancel),
        };

        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            let tx_prog = tx.clone();
            let ctx_prog = ctx.clone();
            let tx_log = tx.clone();
            let ctx_log = ctx.clone();

            let res = download_and_install_mpv(
                &install_dir,
                &cancel,
                move |stage, downloaded, total| {
                    Self::send_event_bg(
                        &tx_prog,
                        &ctx_prog,
                        AppEvent::MpvProgress {
                            stage,
                            downloaded,
                            total,
                        },
                    );
                },
                move |msg| Self::send_event_bg(&tx_log, &ctx_log, AppEvent::Log(msg)),
            );
            Self::send_event_bg(&tx, &ctx, AppEvent::MpvDownloadDone(res));
        });
    }

    fn ensure_mpv_ready(&mut self) -> bool {
        if self.mpv.is_some() {
            return true;
        }
        if self.mpv_lib_path.is_none() {
            self.mpv_lib_path = find_mpv_library();
        }
        let Some(lib_path) = self.mpv_lib_path.clone() else {
            self.open_mpv_confirm_modal();
            return false;
        };
        match LocalMpvPlayer::new(lib_path.clone(), self.ctx_ref.clone()) {
            Ok(mut player) => {
                player.set_volume(self.prefs.local_volume);
                player.set_audio_mix(self.prefs.local_audio_mix);
                player.set_night_mode(self.prefs.local_night_mode);
                player.apply_color_settings(&self.prefs.local_color);
                player.apply_subtitle_style(&self.prefs.subtitle_style);
                let (src_w, src_h) = self
                    .current_media
                    .as_ref()
                    .map(|m| (m.width, m.height))
                    .unwrap_or((0, 0));
                player.apply_upscale_settings(
                    &self.prefs.local_upscale,
                    &self.prefs.local_color,
                    &self.gpu_caps,
                    &self.temp_dir,
                    self.upscale_ab_bypass,
                    src_w,
                    src_h,
                );
                self.push_log(format!("Local Theater Player initialized ({})", lib_path.display()));
                self.mpv = Some(player);
                true
            }
            Err(e) => {
                self.push_log(format!("Failed to start libmpv: {e}"));
                self.mpv_modal = MpvModal::Notice {
                    title: "Local Player Error".to_string(),
                    body: e,
                };
                false
            }
        }
    }

    fn save_local_resume_position(&mut self) {
        if let Some(mpv) = &self.mpv
            && let Some(path) = mpv.loaded_path.clone()
        {
            let pos = mpv.snapshot.time_pos;
            let dur = mpv.snapshot.duration.max(self.total_dur_sec);
            self.prefs.record_resume_position(&path, pos, dur);
            self.save_prefs();
        }
    }

    fn save_tv_resume_position(&mut self) {
        if self.ephemeral {
            return;
        }
        if self.current_media.as_ref().is_some_and(|m| m.is_network_stream()) {
            return;
        }
        let path = self
            .active_cast_path
            .clone()
            .or_else(|| self.current_media.as_ref().map(|m| m.path.clone()));
        if let Some(p) = path {
            let dur = self
                .current_media
                .as_ref()
                .map(|m| m.duration)
                .unwrap_or(0.0)
                .max(self.total_dur_sec);
            if dur > 30.0 && self.current_pos_sec > 10.0 {
                self.prefs.record_resume_position(&p, self.current_pos_sec, dur);
                self.save_prefs();
            }
        }
    }

    fn skip_intro_or_next_chapter(&mut self) {
        let pos = if self.mode == AppMode::LocalPlayer {
            self.mpv
                .as_ref()
                .filter(|m| m.loaded_path.is_some())
                .map(|m| m.snapshot.time_pos)
                .unwrap_or(self.current_pos_sec)
        } else {
            self.current_pos_sec
        };

        let (target, label) = if let Some(ch) = self
            .current_media
            .as_ref()
            .and_then(|m| m.next_chapter_after(pos))
            .filter(|c| c.start_sec - pos >= 12.0 && c.start_sec - pos <= 210.0)
        {
            (ch.start_sec, format!("⏭ {} ({})", ch.title, format_hms(ch.start_sec)))
        } else {
            let next = (pos + 85.0).min((self.total_dur_sec - 1.0).max(0.0));
            (next, format!("⏭ +85s ({})", format_hms(next)))
        };

        if self.mode == AppMode::LocalPlayer {
            if let Some(mpv) = &self.mpv {
                mpv.seek_absolute(target);
                self.current_pos_sec = target;
                self.show_osd_toast(label);
            }
        } else if self.controller.is_some() {
            self.push_log(label);
            self.cmd_seek_absolute(target);
        } else {
            self.current_pos_sec = target;
        }
    }

    fn load_adjacent_episode_smart_tv(&mut self, step: isize) {
        let Some(cur) = self.current_media.as_ref().map(|m| m.path.clone()) else {
            return;
        };
        if let Some(next_path) = find_adjacent_video(&cur, step) {
            let was_casting = self.is_playback_active() || self.playback_state == "CONNECTING";
            if was_casting {
                self.autoplay_pending = true;
            }
            self.load_video_file(next_path);
        }
    }

    fn play_current_media_locally(&mut self, explicit_start_sec: Option<f64>) {
        let Some(media) = self.current_media.clone() else {
            return;
        };
        if !self.ensure_mpv_ready() {
            return;
        }
        self.save_local_resume_position();
        let start_sec = explicit_start_sec.unwrap_or_else(|| {
            if media.is_network_stream() {
                0.0
            } else {
                self.prefs.get_resume_position(&media.path).unwrap_or(0.0)
            }
        });
        let ext_sub = match self.sub_selection {
            SubSelection::External => self.external_subtitle.as_ref().map(|p| p.utf8_path.clone()),
            _ => None,
        };
        let emb_sub = match self.sub_selection {
            SubSelection::Embedded(idx) => media.embedded_subtitles.get(idx).map(|sub| sub.sub_index),
            _ => None,
        };
        let audio_idx = self.selected_audio;
        let style = self.prefs.subtitle_style.clone();

        if let Some(mpv) = &mut self.mpv {
            mpv.load_file(
                &media.path,
                media.network.as_ref(),
                start_sec,
                audio_idx,
                ext_sub.as_deref(),
                emb_sub,
                &style,
            );
            mpv.snapshot.time_pos = start_sec;
            if media.duration > 0.0 {
                mpv.snapshot.duration = media.duration;
            }
            mpv.snapshot.paused = false;
        }
        self.apply_local_upscale();
        self.current_pos_sec = start_sec;
        self.local_eof_handled = false;
        self.last_mouse_move = Instant::now();
        let fname = media.display_name();
        if start_sec > 1.0 {
            self.push_log(format!("Local playback: {fname} (resuming at {})", format_hms(start_sec)));
            self.show_osd_toast(format!("Resuming at {}", format_hms(start_sec)));
        } else {
            self.push_log(format!("Local playback: {fname}"));
        }
    }

    fn sync_local_subtitle_selection(&mut self) {
        let Some(mpv) = &self.mpv else {
            return;
        };
        if mpv.loaded_path.is_none() {
            return;
        }
        match self.sub_selection {
            SubSelection::None => mpv.set_subtitle_off(),
            SubSelection::External => {
                if let Some(prep) = &self.external_subtitle {
                    mpv.set_subtitle_external(&prep.utf8_path);
                }
            }
            SubSelection::Embedded(idx) => {
                if let Some(sub) = self
                    .current_media
                    .as_ref()
                    .and_then(|m| m.embedded_subtitles.get(idx))
                {
                    mpv.set_subtitle_embedded(sub.sub_index);
                }
            }
        }
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, fs_on: bool) {
        if self.is_fullscreen == fs_on {
            return;
        }
        self.is_fullscreen = fs_on;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(fs_on));
        self.last_mouse_move = Instant::now();
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        let next = !self.is_fullscreen;
        self.set_fullscreen(ctx, next);
    }

    fn toggle_always_on_top(&mut self, ctx: &egui::Context) {
        self.always_on_top = !self.always_on_top;
        let lvl = if self.always_on_top {
            egui::WindowLevel::AlwaysOnTop
        } else {
            egui::WindowLevel::Normal
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(lvl));
        self.show_osd_toast(if self.always_on_top {
            "Always-on-Top ON"
        } else {
            "Always-on-Top OFF"
        });
    }

    fn update_sleep_inhibit(&mut self) {
        let should_prevent = self.mode == AppMode::LocalPlayer
            && self
                .mpv
                .as_ref()
                .map(|m| m.loaded_path.is_some() && !m.snapshot.paused)
                .unwrap_or(false);
        if should_prevent != self.sleep_inhibited {
            self.sleep_inhibited = should_prevent;
            set_prevent_display_sleep(should_prevent);
        }
    }

    fn load_adjacent_video(&mut self, step: isize) {
        let cur_path = self
            .mpv
            .as_ref()
            .and_then(|m| m.loaded_path.clone())
            .or_else(|| self.current_media.as_ref().map(|m| m.path.clone()));
        let Some(cur) = cur_path else {
            return;
        };
        if let Some(next_path) = find_adjacent_video(&cur, step) {
            let fname = next_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            self.show_osd_toast(format!(
                "{} {fname}",
                if step > 0 { "⏭" } else { "⏮" }
            ));
            self.load_video_file(next_path);
        } else {
            self.show_osd_toast(if step > 0 {
                "Last video in folder"
            } else {
                "First video in folder"
            });
        }
    }

    fn take_local_screenshot(&mut self) {
        let Some(mpv) = &self.mpv else {
            return;
        };
        let Some(vid_path) = mpv.loaded_path.clone() else {
            return;
        };
        let stem = vid_path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let ts = Local::now().format("%Y%m%d_%H%M%S");
        let dir = vid_path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let out = dir.join(format!("{stem}_snap_{ts}.png"));
        if mpv.screenshot_to_file(&out) {
            let fname = out.file_name().unwrap_or_default().to_string_lossy().into_owned();
            self.push_log(format!("Screenshot saved: {}", out.display()));
            self.show_osd_toast(format!("Saved {fname}"));
        } else {
            self.show_osd_toast("Screenshot failed");
        }
    }

    fn switch_to_local(&mut self) {
        if self.mode == AppMode::LocalPlayer {
            return;
        }
        let was_casting = self.is_playback_active();
        let handoff_pos = if was_casting {
            Some(self.current_pos_sec.max(0.0))
        } else {
            None
        };
        if was_casting {
            self.stop_tv_for_handoff();
        }
        self.mode = AppMode::LocalPlayer;
        self.last_mouse_move = Instant::now();
        if let Some(media) = &self.current_media {
            let already_loaded = self
                .mpv
                .as_ref()
                .and_then(|m| m.loaded_path.as_ref())
                .map(|p| p == &media.path)
                .unwrap_or(false);
            if was_casting || !already_loaded {
                self.play_current_media_locally(handoff_pos);
            } else if let Some(mpv) = &self.mpv {
                mpv.set_paused(false);
            }
        } else if self.mpv_lib_path.is_none() {
            self.open_mpv_confirm_modal();
        }
    }

    fn switch_to_smart_tv(&mut self, ctx: &egui::Context) {
        if self.mode == AppMode::SmartTv {
            return;
        }
        self.set_fullscreen(ctx, false);
        self.save_local_resume_position();
        if let Some(mpv) = &self.mpv {
            mpv.set_paused(true);
            if mpv.loaded_path.is_some() {
                self.current_pos_sec = mpv.snapshot.time_pos;
            }
        }
        self.mode = AppMode::SmartTv;
        self.show_sync_popover = false;
        self.show_color_popover = false;
        self.show_upscale_popover = false;
    }

    /// Stops Smart TV playback gracefully: sends UPnP `Stop` FIRST while the HTTP stream is still
    /// alive, waits briefly for the TV to close its own socket cleanly, and only then reaps FFmpeg.
    fn stop_tv_gracefully(&mut self, label: &'static str, reset_position: bool) {
        self.save_tv_resume_position();
        let my_gen = self.cast_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.pending_seek = None;
        self.user_stopped_cast = true;
        self.was_playing_movie = false;
        self.playback_state = "STOPPED".to_string();
        if reset_position {
            self.current_pos_sec = 0.0;
            self.stream_offset_sec = 0.0;
        }
        self.active_cast_path = None;
        self.active_cast_uses_ffmpeg = false;
        self.pending_stream_apply = false;
        self.pending_resume_after_extract = None;
        self.telemetry.reset();

        let Some(ctrl) = self.controller.clone() else {
            if let Some(srv) = &self.server {
                srv.kill_all_ffmpeg();
            }
            return;
        };
        let srv_opt = self.server.clone();
        let cast_gen = Arc::clone(&self.cast_gen);
        let tv_lock = Arc::clone(&self.tv_cmd_lock);
        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            let _guard = tv_lock.lock();
            if cast_gen.load(Ordering::Acquire) != my_gen {
                return;
            }
            let msg = match ctrl.stop() {
                Ok(()) => format!("{label} OK"),
                Err(e) => format!("{label} error: {e}"),
            };
            if let Some(srv) = srv_opt {
                srv.wait_for_streams_to_close(Duration::from_millis(300), || {
                    cast_gen.load(Ordering::Acquire) != my_gen
                });
                if cast_gen.load(Ordering::Acquire) == my_gen {
                    srv.kill_all_ffmpeg();
                }
            }
            Self::send_event_bg(&tx, &ctx, AppEvent::Log(msg));
        });
    }

    fn stop_tv_for_handoff(&mut self) {
        self.stop_tv_gracefully("Stop (Handoff)", false);
    }

    fn throw_to_tv(&mut self, ctx: &egui::Context) {
        let local_pos = self
            .mpv
            .as_ref()
            .filter(|m| m.loaded_path.is_some())
            .map(|m| m.snapshot.time_pos)
            .unwrap_or(self.current_pos_sec);
        self.set_fullscreen(ctx, false);
        self.save_local_resume_position();
        let is_net = self
            .current_media
            .as_ref()
            .is_some_and(|m| m.is_network_stream());
        if let Some(mpv) = &mut self.mpv {
            if is_net {
                // Stop libmpv completely for web streams so its demuxer cache never keeps
                // downloading in the background while the Smart TV is streaming.
                mpv.stop();
            } else {
                mpv.set_paused(true);
            }
        }
        self.mode = AppMode::SmartTv;
        self.show_sync_popover = false;
        self.show_color_popover = false;
        self.show_upscale_popover = false;
        self.current_pos_sec = local_pos;
        if self.selected_tv.is_some() && self.current_media.is_some() {
            self.push_log(format!("Handoff PC -> Smart TV at {}", format_hms(local_pos)));
            self.cast_to_tv(local_pos);
        } else if self.selected_tv.is_none() {
            let s = i18n::strings(self.prefs.lang);
            self.push_log(s.log_select_tv_first.to_string());
        }
    }

    fn pull_to_pc(&mut self) {
        let tv_pos = self.current_pos_sec.max(0.0);
        if self.is_playback_active() {
            self.push_log(format!("Handoff Smart TV -> PC at {}", format_hms(tv_pos)));
            self.stop_tv_for_handoff();
        }
        self.mode = AppMode::LocalPlayer;
        self.last_mouse_move = Instant::now();
        if self.current_media.is_some() {
            self.play_current_media_locally(Some(tv_pos));
        } else if self.mpv_lib_path.is_none() {
            self.open_mpv_confirm_modal();
        }
    }

    fn maybe_poll_mpv(&mut self) {
        if self.mode != AppMode::LocalPlayer {
            return;
        }
        if let Some(mpv) = &mut self.mpv {
            mpv.flush_pending_load();
        }
        if self.ephemeral && self.mpv.is_none() {
            return;
        }
        if self.last_mpv_poll.elapsed() < Duration::from_millis(200) {
            return;
        }
        self.last_mpv_poll = Instant::now();
        let mut trigger_next_ep = false;
        if let Some(mpv) = &mut self.mpv {
            let snap = mpv.poll_snapshot().clone();
            if !self.local_slider_dragging && mpv.loaded_path.is_some() {
                self.current_pos_sec = snap.time_pos;
                if snap.duration > 0.0 {
                    self.total_dur_sec = snap.duration;
                }
            }
            if snap.eof_reached && mpv.loaded_path.is_some() && !self.local_eof_handled {
                self.local_eof_handled = true;
                trigger_next_ep = true;
            } else if !snap.eof_reached {
                self.local_eof_handled = false;
            }
        }
        if trigger_next_ep {
            self.save_local_resume_position();
            if self.prefs.auto_next_episode {
                let cur_path = self
                    .mpv
                    .as_ref()
                    .and_then(|m| m.loaded_path.clone());
                if let Some(cur) = cur_path
                    && find_adjacent_video(&cur, 1).is_some()
                {
                    self.load_adjacent_video(1);
                }
            }
        }
    }

    fn handle_local_shortcuts(&mut self, ctx: &egui::Context) {
        if self.mode != AppMode::LocalPlayer
            || self.show_sub_style_modal
            || self.show_web_stream_modal
            || !matches!(self.mpv_modal, MpvModal::None)
            || !matches!(self.ffmpeg_modal, FfmpegModal::None)
            || ctx.egui_wants_keyboard_input()
        {
            return;
        }

        let (
            key_space,
            key_f,
            key_esc,
            key_left,
            key_right,
            key_up,
            key_down,
            key_m,
            key_t,
            key_n,
            key_u,
            key_s,
            key_period,
            key_comma,
            key_lbracket,
            key_rbracket,
            key_pgup,
            key_pgdn,
            shift,
        ) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::Space),
                i.key_pressed(egui::Key::F),
                i.key_pressed(egui::Key::Escape),
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                i.key_pressed(egui::Key::ArrowUp),
                i.key_pressed(egui::Key::ArrowDown),
                i.key_pressed(egui::Key::M),
                i.key_pressed(egui::Key::T),
                i.key_pressed(egui::Key::N),
                i.key_pressed(egui::Key::U),
                i.key_pressed(egui::Key::S),
                i.key_pressed(egui::Key::Period),
                i.key_pressed(egui::Key::Comma),
                i.key_pressed(egui::Key::OpenBracket),
                i.key_pressed(egui::Key::CloseBracket),
                i.key_pressed(egui::Key::PageUp),
                i.key_pressed(egui::Key::PageDown),
                i.modifiers.shift,
            )
        });

        if key_esc {
            if self.show_upscale_popover {
                self.show_upscale_popover = false;
            } else if self.show_color_popover {
                self.show_color_popover = false;
            } else if self.show_sync_popover {
                self.show_sync_popover = false;
            } else if self.is_fullscreen {
                self.set_fullscreen(ctx, false);
            }
        }
        if key_f {
            self.toggle_fullscreen(ctx);
        }
        if key_t {
            self.toggle_always_on_top(ctx);
        }

        let has_loaded = self.mpv.as_ref().and_then(|m| m.loaded_path.as_ref()).is_some();
        if !has_loaded {
            return;
        }

        if key_space {
            if let Some(mpv) = &self.mpv {
                mpv.toggle_pause();
            }
            self.last_mouse_move = Instant::now();
        }
        if key_left || key_right {
            let step = if shift { 30.0 } else { 10.0 };
            let delta = if key_left { -step } else { step };
            if let Some(mpv) = &self.mpv {
                mpv.seek_relative(delta);
            }
            self.show_osd_toast(format!("{:+.0}s", delta));
            self.last_mouse_move = Instant::now();
        }
        if key_up || key_down {
            let delta = if key_up { 5.0 } else { -5.0 };
            if let Some(mpv) = &mut self.mpv {
                let next = (mpv.volume + delta).clamp(0.0, 150.0);
                mpv.set_volume(next);
                self.prefs.local_volume = next;
                self.save_prefs();
                self.show_osd_toast(format!("Volume {:.0}%", next));
            }
        }
        if key_m
            && let Some(mpv) = &mut self.mpv
        {
            let next = !mpv.muted;
            mpv.set_muted(next);
            self.show_osd_toast(if next { "Muted" } else { "Unmuted" });
        }
        if key_n
            && let Some(mpv) = &mut self.mpv
        {
            let next = !mpv.night_mode;
            mpv.set_night_mode(next);
            self.prefs.local_night_mode = next;
            self.save_prefs();
            self.show_osd_toast(if next { "Night Mode ON" } else { "Night Mode OFF" });
        }
        if key_u {
            if self.prefs.local_upscale.preset == UpscalePreset::Off {
                let rec = self.gpu_caps.recommended_local_preset();
                if rec != UpscalePreset::Off {
                    self.prefs.local_upscale = LocalUpscaleSettings::for_preset(rec);
                    self.upscale_ab_bypass = false;
                    self.apply_local_upscale();
                    self.save_prefs();
                    self.show_osd_toast(format!("AI Upscale: {}", rec.label()));
                }
            } else {
                self.upscale_ab_bypass = !self.upscale_ab_bypass;
                self.apply_local_upscale();
                if self.upscale_ab_bypass {
                    self.show_osd_toast("A/B Compare: ORIGINAL (Bypass)");
                } else {
                    self.show_osd_toast(format!(
                        "A/B Compare: {}",
                        self.prefs.local_upscale.preset.label()
                    ));
                }
            }
        }
        if key_s {
            self.take_local_screenshot();
        }
        if key_period
            && let Some(mpv) = &self.mpv
        {
            mpv.frame_step();
            self.show_osd_toast("Frame +1");
        }
        if key_comma
            && let Some(mpv) = &self.mpv
        {
            mpv.frame_back_step();
            self.show_osd_toast("Frame -1");
        }
        if (key_lbracket || key_rbracket)
            && let Some(mpv) = &mut self.mpv
        {
            let delta = if key_rbracket { 0.25 } else { -0.25 };
            let next = ((mpv.speed + delta) * 4.0).round() / 4.0;
            mpv.set_speed(next);
            let spd = mpv.speed;
            self.show_osd_toast(format!("Speed {spd:.2}×"));
        }
        if key_pgup {
            self.load_adjacent_video(-1);
        }
        if key_pgdn {
            self.load_adjacent_video(1);
        }
    }

    // -------------------------------------------------------------------------
    // TV Discovery & Manual IP
    // -------------------------------------------------------------------------

    fn persist_tvs(&mut self) {
        self.prefs.saved_tvs = self.devices.clone();
        self.prefs.last_selected_tv_url = self
            .selected_tv
            .and_then(|i| self.devices.get(i))
            .map(|d| d.av_transport_url.clone());
        self.save_prefs();
    }

    fn probe_selected_tv_online_async(&mut self) {
        if self.ephemeral {
            return;
        }
        self.tv_online_state = None;
        self.tv_offline_banner = None;
        let Some(dev) = self.selected_tv.and_then(|i| self.devices.get(i)).cloned() else {
            return;
        };
        let url = dev.av_transport_url.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            let online = check_tv_reachable(&dev, 1200);
            Self::send_event_bg(&tx, &ctx, AppEvent::TvReachability { url, online });
            if online
                && dev
                    .rendering_control_url
                    .as_deref()
                    .is_some_and(|s| !s.is_empty())
            {
                let ctrl = DLNAController::new(dev);
                let volume = ctrl.get_volume().ok();
                let muted = ctrl.get_mute().ok();
                if volume.is_some() || muted.is_some() {
                    Self::send_event_bg(&tx, &ctx, AppEvent::TvVolumeState { volume, muted });
                }
            }
        });
    }

    fn queue_tv_volume(&mut self, vol: u8) {
        let clamped = vol.min(100);
        self.tv_volume = Some(clamped);
        if self.tv_muted && clamped > 0 {
            self.tv_muted = false;
        }
        self.pending_tv_vol = Some((clamped, Instant::now()));
    }

    fn maybe_flush_pending_tv_vol(&mut self) {
        let Some((vol, at)) = self.pending_tv_vol else {
            return;
        };
        if at.elapsed() < Duration::from_millis(140) {
            return;
        }
        self.pending_tv_vol = None;
        let ctrl = self.controller.clone().or_else(|| {
            self.selected_tv
                .and_then(|i| self.devices.get(i))
                .cloned()
                .map(DLNAController::new)
        });
        let Some(ctrl) = ctrl.filter(|c| c.has_rendering_control()) else {
            return;
        };
        let tv_lock = Arc::clone(&self.tv_cmd_lock);
        thread::spawn(move || {
            let _guard = tv_lock.lock();
            let _ = ctrl.set_volume(vol);
        });
    }

    fn toggle_tv_mute(&mut self) {
        let ctrl = self.controller.clone().or_else(|| {
            self.selected_tv
                .and_then(|i| self.devices.get(i))
                .cloned()
                .map(DLNAController::new)
        });
        let Some(ctrl) = ctrl.filter(|c| c.has_rendering_control()) else {
            return;
        };
        let next = !self.tv_muted;
        self.tv_muted = next;
        let tv_lock = Arc::clone(&self.tv_cmd_lock);
        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            let _guard = tv_lock.lock();
            if let Err(e) = ctrl.set_mute(next) {
                Self::send_event_bg(&tx, &ctx, AppEvent::Log(format!("TV Mute error: {e}")));
            }
        });
    }

    fn cast_outro_card_to_tv(&mut self) {
        let Some(ctrl) = self.controller.clone() else {
            return;
        };
        let Some(server) = self.server.clone() else {
            return;
        };
        let lan_ip = get_local_lan_ip(&ctrl.device.host).to_string();
        let outro_url = server.get_outro_image_url(&lan_ip);
        let didl = build_image_didl_lite(
            "Thank you for watching — TxCaster",
            &outro_url,
            OUTRO_CARD_JPG.len(),
        );
        self.outro_cast_sent = true;
        self.push_log("Movie finished — showing TxCaster 'Thank you' card briefly on TV...".to_string());

        let my_gen = self.cast_gen.load(Ordering::Acquire);
        let cast_gen = Arc::clone(&self.cast_gen);
        let tv_lock = Arc::clone(&self.tv_cmd_lock);
        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            let _guard = tv_lock.lock();
            if cast_gen.load(Ordering::Acquire) != my_gen {
                return;
            }
            if let Err(e) = ctrl.set_av_transport_uri(&outro_url, &didl) {
                Self::send_event_bg(&tx, &ctx, AppEvent::Log(format!("Outro card skipped ({e})")));
                return;
            }
            if cast_gen.load(Ordering::Acquire) != my_gen {
                return;
            }
            if ctrl.play().is_ok() {
                drop(_guard);
                // Display the Cinema Amber "Thank you" card briefly (~1.5s visible after TV decode),
                // then send Stop so the TV ends playback cleanly instead of staying stuck on the photo.
                let wait_start = Instant::now();
                while wait_start.elapsed() < Duration::from_millis(1800) {
                    if cast_gen.load(Ordering::Acquire) != my_gen {
                        return;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                let _stop_guard = tv_lock.lock();
                if cast_gen.load(Ordering::Acquire) == my_gen {
                    let _ = ctrl.stop();
                }
            }
        });
    }

    fn merge_discovered_tvs(&mut self, found: Vec<TVDevice>) -> (usize, usize) {
        let mut added = 0usize;
        let mut updated = 0usize;
        for dev in found {
            if let Some(existing) = self.devices.iter_mut().find(|d| d.matches_same_tv(&dev)) {
                *existing = dev;
                updated += 1;
            } else {
                self.devices.push(dev);
                added += 1;
            }
        }
        if self.selected_tv.is_none() && !self.devices.is_empty() {
            self.selected_tv = Some(0);
        } else if let Some(idx) = self.selected_tv
            && idx >= self.devices.len()
        {
            self.selected_tv = if self.devices.is_empty() { None } else { Some(0) };
        }
        (added, updated)
    }

    fn discover_tvs_async(&mut self, replace_all: bool) {
        if self.discovering {
            return;
        }
        if replace_all {
            self.devices.clear();
            self.selected_tv = None;
            self.persist_tvs();
        }
        self.discovering = true;
        let s = i18n::strings(self.prefs.lang);
        self.push_log(s.log_searching.to_string());

        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            let log_tx = tx.clone();
            let log_ctx = ctx.clone();
            let log_cb: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |m| {
                Self::send_event_bg(&log_tx, &log_ctx, AppEvent::Log(m));
            });
            let devices = discover_dlna_tvs(3.0, log_cb, true);
            Self::send_event_bg(
                &tx,
                &ctx,
                AppEvent::TvsDiscovered {
                    devices,
                    replace_all,
                },
            );
        });
    }

    fn probe_manual_ip_async(&mut self) {
        let ip = self.manual_ip.trim().to_string();
        if ip.is_empty() || self.probing_ip {
            return;
        }
        self.prefs.last_manual_ip = ip.clone();
        self.save_prefs();
        self.probing_ip = true;
        self.push_log(format!("Probing DLNA TV at {ip}..."));

        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            let log_tx = tx.clone();
            let log_ctx = ctx.clone();
            let log_cb = move |m: String| Self::send_event_bg(&log_tx, &log_ctx, AppEvent::Log(m));
            let dev = probe_tv_by_ip(&ip, 2, Some(&log_cb));
            Self::send_event_bg(&tx, &ctx, AppEvent::ManualTvProbed(ip, dev));
        });
    }

    // -------------------------------------------------------------------------
    // Video & Subtitles loading
    // -------------------------------------------------------------------------

    fn load_video_file(&mut self, path: PathBuf) {
        if !path.is_file() {
            self.push_log(format!("File not found: {}", path.display()));
            return;
        }
        self.analyzing_media = true;
        self.push_log(format!(
            "Loading: {}",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));

        let ffprobe = self.ffprobe_bin.clone();
        let temp_dir = self.temp_dir.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();

        thread::spawn(move || {
            let info = probe_media(&path, ffprobe.as_deref());
            let mut subtitle = None;
            let mut sub_error = None;
            if let Some(srt_path) = find_matching_subtitle(&path) {
                match convert_srt_to_utf8(&srt_path, &temp_dir) {
                    Ok(prep) => subtitle = Some(prep),
                    Err(e) => sub_error = Some(e),
                }
            }
            Self::send_event_bg(
                &tx,
                &ctx,
                AppEvent::VideoAnalyzed {
                    info,
                    subtitle,
                    sub_error,
                },
            );
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn load_web_url(
        &mut self,
        raw_url: String,
        custom_referer: Option<String>,
        extra_headers: Vec<(String, String)>,
        custom_title: Option<String>,
        page_url: Option<String>,
        from_extension: bool,
        auto_play: bool,
    ) {
        let trimmed = raw_url.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        self.analyzing_media = true;
        self.web_stream_notice = None;
        self.push_log(format!("Resolving web stream: {trimmed}"));

        let target_mode = self.pending_web_target_mode;
        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            let result = resolve_web_url(
                &trimmed,
                custom_referer.as_deref(),
                extra_headers,
                custom_title.as_deref(),
                page_url.as_deref(),
                from_extension,
            );
            Self::send_event_bg(
                &tx,
                &ctx,
                AppEvent::WebStreamResolved {
                    result,
                    target_mode,
                    auto_play,
                },
            );
        });
    }

    fn sync_bridge_status(&self) {
        if let Ok(mut g) = self.bridge_status.write() {
            g.port = self
                .server
                .as_ref()
                .map(|s| s.port())
                .unwrap_or(DEFAULT_HTTP_PORT);
            g.selected_tv = self
                .selected_tv
                .and_then(|i| self.devices.get(i))
                .map(|d| d.friendly_name.clone());
            g.playback_state = self.playback_state.clone();
            g.mode = if self.mode == AppMode::LocalPlayer {
                "local".to_string()
            } else {
                "tv".to_string()
            };
            g.current_title = self.current_media.as_ref().map(|m| m.display_title());
        }
    }

    fn open_extension_folder(&mut self) {
        let mut candidates = Vec::new();
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            candidates.push(dir.join("extension"));
            if let Some(p1) = dir.parent() {
                candidates.push(p1.join("extension"));
                if let Some(p2) = p1.parent() {
                    candidates.push(p2.join("extension"));
                }
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            candidates.push(cwd.join("extension"));
        }
        let Some(ext_dir) = candidates.into_iter().find(|p| p.is_dir()) else {
            self.push_log("extension/ folder not found next to TxCaster executable.".to_string());
            return;
        };
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("explorer.exe").arg(&ext_dir).spawn();
        }
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("open").arg(&ext_dir).spawn();
        }
        #[cfg(target_os = "linux")]
        {
            let _ = std::process::Command::new("xdg-open").arg(&ext_dir).spawn();
        }
        self.push_log(format!("Opened browser extension folder: {}", ext_dir.display()));
    }

    fn active_prepared_subtitle(&self) -> Option<PreparedSubtitle> {
        match self.sub_selection {
            SubSelection::None => None,
            SubSelection::External => self.external_subtitle.clone(),
            SubSelection::Embedded(idx) => self
                .extracted_mkv_subtitle
                .as_ref()
                .filter(|(i, _)| *i == idx)
                .map(|(_, p)| p.clone()),
        }
    }

    fn active_bitmap_sub_index(&self) -> Option<usize> {
        if let SubSelection::Embedded(idx) = self.sub_selection
            && let Some(m) = &self.current_media
            && let Some(sub) = m.embedded_subtitles.get(idx)
            && !sub.is_text
        {
            return Some(sub.sub_index);
        }
        None
    }

    fn select_subtitle(&mut self, sel: SubSelection) {
        self.sub_selection = sel;
        self.sub_error_note = None;
        if let SubSelection::Embedded(idx) = sel {
            let Some(media) = self.current_media.clone() else {
                return;
            };
            let Some(sub) = media.embedded_subtitles.get(idx).cloned() else {
                return;
            };
            if !sub.is_text {
                self.extracting_mkv_sub = false;
                self.push_log(format!(
                    "Selected bitmap subtitle {} — will burn in via FFmpeg overlay.",
                    sub.display_label()
                ));
                return;
            }
            if let Some((cached_idx, _)) = &self.extracted_mkv_subtitle
                && *cached_idx == idx
            {
                return;
            }
            let Some(ff_bin) = self.ffmpeg_bin.clone() else {
                self.open_ffmpeg_confirm_modal();
                return;
            };
            self.extracting_mkv_sub = true;
            self.push_log(format!("Extracting embedded subtitle {}...", sub.display_label()));
            let video_path = media.path.clone();
            let temp_dir = self.temp_dir.clone();
            let tx = self.tx.clone();
            let ctx = self.ctx_ref.clone();
            thread::spawn(move || {
                let result = extract_embedded_subtitle_to_srt(&video_path, &sub, &ff_bin, &temp_dir);
                Self::send_event_bg(
                    &tx,
                    &ctx,
                    AppEvent::EmbeddedSubExtracted {
                        sub_index: idx,
                        result,
                    },
                );
            });
        }
    }

    fn pick_best_audio_track(&self, tracks: &[AudioTrack]) -> usize {
        if tracks.is_empty() {
            return 0;
        }
        let preferred_langs: &[&str] = match self.prefs.lang {
            Lang::Cs => &["cze", "ces", "cs", "slk", "slo", "sk"],
            Lang::De => &["deu", "ger", "de"],
            Lang::En => &["eng", "en"],
        };
        let lang_match = |t: &AudioTrack| {
            preferred_langs
                .iter()
                .any(|l| t.language.eq_ignore_ascii_case(l))
        };
        // 1) Track matching UI language (prefer default or direct-playable track first)
        if let Some((i, _)) = tracks.iter().enumerate().find(|(_, t)| t.is_default && lang_match(t)) {
            return i;
        }
        if let Some((i, _)) = tracks.iter().enumerate().find(|(_, t)| lang_match(t)) {
            return i;
        }
        // 2) Default track
        if let Some((i, _)) = tracks.iter().enumerate().find(|(_, t)| t.is_default) {
            return i;
        }
        0
    }

    fn pick_best_embedded_text_sub(&self, subs: &[EmbeddedSubtitle]) -> Option<usize> {
        let preferred_langs: &[&str] = match self.prefs.lang {
            Lang::Cs => &["cze", "ces", "cs", "slk", "slo", "sk"],
            Lang::De => &["deu", "ger", "de"],
            Lang::En => &["eng", "en"],
        };
        let lang_match = |s: &EmbeddedSubtitle| {
            preferred_langs
                .iter()
                .any(|l| s.language.eq_ignore_ascii_case(l))
        };
        // 1) Text subtitle matching UI language: clean normal first, then SDH, then forced
        if let Some((i, _)) = subs
            .iter()
            .enumerate()
            .find(|(_, s)| s.is_text && !s.is_forced && !s.is_sdh && lang_match(s))
        {
            return Some(i);
        }
        if let Some((i, _)) = subs
            .iter()
            .enumerate()
            .find(|(_, s)| s.is_text && !s.is_forced && lang_match(s))
        {
            return Some(i);
        }
        if let Some((i, _)) = subs.iter().enumerate().find(|(_, s)| s.is_text && lang_match(s)) {
            return Some(i);
        }
        // 2) Default text subtitle
        if let Some((i, _)) = subs.iter().enumerate().find(|(_, s)| s.is_text && s.is_default) {
            return Some(i);
        }
        // 3) First non-forced text subtitle, then any text subtitle
        if let Some((i, _)) = subs.iter().enumerate().find(|(_, s)| s.is_text && !s.is_forced) {
            return Some(i);
        }
        subs.iter().enumerate().find(|(_, s)| s.is_text).map(|(i, _)| i)
    }

    fn load_subtitle_file(&mut self, path: PathBuf) {
        match convert_srt_to_utf8(&path, &self.temp_dir) {
            Ok(prep) => {
                let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                self.push_log(format!("Subtitles ready: {name} ({} -> UTF-8)", prep.detected_encoding));
                self.external_subtitle = Some(prep.clone());
                self.sub_selection = SubSelection::External;
                self.sub_error_note = None;
                if self.mode == AppMode::LocalPlayer
                    && let Some(mpv) = &self.mpv
                    && mpv.loaded_path.is_some()
                {
                    mpv.set_subtitle_external(&prep.utf8_path);
                    self.show_osd_toast(format!("Subtitles: {name}"));
                } else if self.is_playback_active() {
                    self.pending_stream_apply = true;
                }
            }
            Err(e) => {
                self.sub_error_note = Some(e.clone());
                self.push_log(format!("Subtitle error: {e}"));
            }
        }
    }

    fn handle_dropped_paths(&mut self, paths: Vec<PathBuf>) {
        for p in paths {
            if p.is_dir() {
                let vids = list_sorted_videos_in_dir(&p);
                if let Some(first) = vids.first().cloned() {
                    let fname = first.file_name().unwrap_or_default().to_string_lossy();
                    self.push_log(format!(
                        "Loaded folder ({} video(s)) -> {fname}",
                        vids.len()
                    ));
                    self.load_video_file(first);
                    break;
                }
                continue;
            }
            if !p.is_file() {
                continue;
            }
            let is_srt = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("srt"))
                .unwrap_or(false);
            if is_srt {
                self.load_subtitle_file(p);
            } else {
                self.load_video_file(p);
                break;
            }
        }
    }

    // -------------------------------------------------------------------------
    // Cast & UPnP playback controls
    // -------------------------------------------------------------------------

    fn is_playback_active(&self) -> bool {
        self.controller.is_some()
            && matches!(
                self.playback_state.as_str(),
                "PLAYING" | "PAUSED_PLAYBACK" | "TRANSITIONING"
            )
    }

    fn apply_and_resume(&mut self) {
        let resume_pos = self.current_pos_sec.max(0.0);
        if self.extracting_mkv_sub {
            self.pending_resume_after_extract = Some(resume_pos);
            self.push_log(format!(
                "Waiting for MKV subtitle extraction, then resuming at {}...",
                format_hms(resume_pos)
            ));
            return;
        }
        self.pending_stream_apply = false;
        self.pending_resume_after_extract = None;
        self.cast_to_tv(resume_pos);
    }

    fn cast_to_tv(&mut self, start_sec: f64) {
        let s = i18n::strings(self.prefs.lang);
        let Some(dev_idx) = self.selected_tv else {
            self.push_log(s.log_select_tv_first.to_string());
            return;
        };
        let Some(device) = self.devices.get(dev_idx).cloned() else {
            return;
        };
        let Some(media) = self.current_media.clone() else {
            self.push_log(s.log_select_video_first.to_string());
            return;
        };

        if self.extracting_mkv_sub {
            self.pending_resume_after_extract = Some(start_sec);
            self.push_log("Please wait — still extracting MKV subtitle track...".to_string());
            return;
        }
        self.pending_stream_apply = false;
        self.pending_resume_after_extract = None;

        let active_sub = self.active_prepared_subtitle();
        let bitmap_sub = self.active_bitmap_sub_index();

        let effective_start = if start_sec > 0.5 { start_sec } else { 0.0 };
        let session = StreamSession {
            token: Uuid::new_v4().simple().to_string()[..12].to_string(),
            media: media.clone(),
            subtitle: active_sub,
            embedded_bitmap_sub: bitmap_sub,
            burn_in: self.prefs.burn_in,
            hdr_tonemap_burn_in: self.prefs.hdr_tonemap_burn_in,
            subtitle_style: self.prefs.subtitle_style.clone(),
            hw_accel: self.hw_accel,
            gpu_caps: self.gpu_caps.clone(),
            tv_upscale: self.prefs.tv_upscale.clone(),
            selected_audio_index: self.selected_audio,
            force_ffmpeg: self.prefs.force_ffmpeg,
            server_side_seek: effective_start > 0.5,
            start_sec: effective_start,
            audio_target: self.prefs.audio_target,
            container_format: self.prefs.container_format,
            stream_cache_mb: self.prefs.stream_cache_mb.clamp(16, 256),
            ffmpeg_bin: self.ffmpeg_bin.clone(),
            temp_dir: self.temp_dir.clone(),
        };

        if session.use_ffmpeg() && self.ffmpeg_bin.is_none() {
            self.open_ffmpeg_confirm_modal();
            return;
        }

        let use_ff = session.use_ffmpeg();
        let mime = session.mime_type().to_string();
        let file_size = if use_ff { None } else { Some(media.file_size) };
        let title = media.display_title();

        let Some(server) = self.server.clone() else {
            self.push_log("HTTP server is not running.".to_string());
            return;
        };

        self.pending_seek = None;
        let my_gen = self.cast_gen.fetch_add(1, Ordering::AcqRel) + 1;

        self.telemetry.reset();
        self.telemetry.live_audio_bps = session.effective_audio_bitrate_bps();
        if session.embedded_bitmap_sub.is_some() {
            self.telemetry.sub_mode = SubTelemetryMode::BurnInBitmap;
        } else if session.burn_in && session.subtitle.is_some() {
            self.telemetry.sub_mode = SubTelemetryMode::BurnInText;
            if let Some((sz, bps)) = session.subtitle_size_and_bps() {
                self.telemetry.sub_bytes = sz;
                self.telemetry.sub_bps = bps;
            }
        } else if session.subtitle.is_some() {
            self.telemetry.sub_mode = SubTelemetryMode::ExternalSrt;
            if let Some((sz, bps)) = session.subtitle_size_and_bps() {
                self.telemetry.sub_bytes = sz;
                self.telemetry.sub_bps = bps;
            }
        } else {
            self.telemetry.sub_mode = SubTelemetryMode::Off;
        }
        let controller = DLNAController::new(device.clone());
        self.controller = Some(controller.clone());
        self.stream_offset_sec = if use_ff { effective_start } else { 0.0 };
        self.current_pos_sec = effective_start;
        self.active_cast_uses_ffmpeg = use_ff;

        // Compute URLs without mutating the HTTP server yet: keeping the old stream alive until
        // the TV acknowledges UPnP Stop prevents mid-chunk TCP drops and transient TV network errors.
        let lan_ip = get_local_lan_ip(&device.host).to_string();
        let video_url = server.video_url_for(&lan_ip, &session);
        let sub_url = server.subtitle_url_for(&lan_ip, &session);

        let upscale_tag = session.active_tv_upscale_dims().map(|(uw, uh)| {
            let backend = self.gpu_caps.best_tv_backend_label(session.tv_upscale.quality);
            let enc = if session.use_hevc_for_upscale() {
                self.gpu_caps.hevc_encoder().unwrap_or("HEVC")
            } else {
                self.hw_accel.label()
            };
            format!("Upscale {}x{} -> {}x{} ({backend} · {enc})", media.width, media.height, uw, uh)
        });

        let mode_desc = if media.is_network_stream() {
            if media.is_live_stream() {
                "FFmpeg Live Web Relay (-c copy · MPEG-TS)".to_string()
            } else {
                "FFmpeg Web Stream Relay (-c copy · MPEG-TS)".to_string()
            }
        } else if session.embedded_bitmap_sub.is_some() {
            if let Some(u) = &upscale_tag {
                format!("FFmpeg Bitmap Burn-in + {u}")
            } else {
                "FFmpeg Bitmap Subtitle Overlay Burn-in".to_string()
            }
        } else if session.burn_in && session.subtitle.is_some() {
            if let Some(u) = &upscale_tag {
                format!("FFmpeg Burn-in + {u}")
            } else {
                "FFmpeg Burn-in".to_string()
            }
        } else if let Some(u) = upscale_tag {
            format!("FFmpeg {u}")
        } else if media.video_needs_transcode() {
            format!("FFmpeg Video Transcode ({} -> H.264)", media.video_codec.to_uppercase())
        } else if session.needs_stereo_downmix() {
            "FFmpeg 5.1->2.0 Stereo Dialogue+ (-c:v copy)".to_string()
        } else if use_ff
            && !session.selected_audio_needs_transcode()
            && !session.force_ffmpeg
            && (!media.embedded_subtitles.is_empty()
                || session.selected_audio_index > 0
                || media.mp4_needs_safe_remux().is_some())
        {
            if let Some(reason) = media.mp4_needs_safe_remux() {
                format!("FFmpeg Auto-Remux (-c:v copy -c:a copy, {reason})")
            } else {
                "FFmpeg Remux (-c:v copy -c:a copy -sn)".to_string()
            }
        } else if use_ff {
            "FFmpeg Remux (-c:v copy)".to_string()
        } else {
            "Direct Play (HTTP Range)".to_string()
        };

        self.push_log(format!("Casting -> {} | {mode_desc}", device.friendly_name));
        self.push_log(format!("Stream URL: {video_url}"));
        if let Some(su) = &sub_url {
            self.push_log(format!("Subtitles URL: {su}"));
        }

        let didl_duration = if media.is_live_stream() { 0.0 } else { media.duration };
        let didl = build_didl_lite(
            &title,
            &video_url,
            &mime,
            didl_duration,
            file_size,
            !use_ff,
            sub_url.as_deref(),
        );

        self.playback_state = "CONNECTING".to_string();
        self.active_cast_path = Some(media.path.clone());
        self.tv_offline_banner = None;
        self.was_playing_movie = false;
        self.user_stopped_cast = false;
        self.outro_cast_sent = false;

        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        let dev_check = device.clone();
        let srv_check = Arc::clone(&server);
        let cast_gen = Arc::clone(&self.cast_gen);
        let tv_lock = Arc::clone(&self.tv_cmd_lock);
        thread::spawn(move || {
            // Serialize all UPnP AVTransport commands so rapid scrubber clicks/drags never send
            // overlapping Stop / SetAVTransportURI / Play SOAP calls to the Smart TV.
            let _guard = tv_lock.lock();
            if cast_gen.load(Ordering::Acquire) != my_gen {
                return;
            }
            // Instant pre-flight TCP reachability check (<= 1.2s) so a powered-off TV fails
            // immediately instead of hanging 15+ seconds through UPnP SOAP retries.
            if !check_tv_reachable(&dev_check, 1200) {
                if cast_gen.load(Ordering::Acquire) != my_gen {
                    return;
                }
                srv_check.kill_all_ffmpeg();
                Self::send_event_bg(
                    &tx,
                    &ctx,
                    AppEvent::TvOffline {
                        cast_gen: my_gen,
                        tv_name: dev_check.friendly_name,
                        host: dev_check.host,
                    },
                );
                return;
            }
            let had_active_streams = srv_check.active_stream_count() > 0;
            // Send UPnP Stop BEFORE swapping/tearing down the HTTP session so Samsung Tizen /
            // Smart TV AVPlay exits playback cleanly instead of seeing an aborted mid-chunk TCP drop.
            let stop_ok = controller.stop().is_ok();
            let stopped_at = Instant::now();
            if stop_ok || had_active_streams {
                // Give the TV's media pipeline a brief window to close its own old HTTP socket
                // cleanly after Stop returns before we reap any lingering FFmpeg/cache state.
                srv_check.wait_for_streams_to_close(Duration::from_millis(300), || {
                    cast_gen.load(Ordering::Acquire) != my_gen
                });
            }
            if cast_gen.load(Ordering::Acquire) != my_gen {
                return;
            }
            // Activate the new session strictly inside `tv_cmd_lock` AFTER Stop, so rapid seeks
            // never overwrite an in-flight `SetAVTransportURI`'s URL token with a 404.
            srv_check.set_session(session);
            if stop_ok {
                // Ensure Smart TV DMR finishes tearing down the old decoder (~380 ms post-Stop)
                // while checking `cast_gen` in 25 ms slices so rapid skips abort immediately.
                while stopped_at.elapsed() < Duration::from_millis(380) {
                    if cast_gen.load(Ordering::Acquire) != my_gen {
                        return;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            }
            if cast_gen.load(Ordering::Acquire) != my_gen {
                return;
            }
            if let Err(e) = controller.set_av_transport_uri(&video_url, &didl) {
                if cast_gen.load(Ordering::Acquire) == my_gen {
                    Self::send_event_bg(&tx, &ctx, AppEvent::CastFailed(my_gen, e));
                }
                return;
            }
            if cast_gen.load(Ordering::Acquire) != my_gen {
                return;
            }
            if let Err(e) = controller.play() {
                if cast_gen.load(Ordering::Acquire) == my_gen {
                    Self::send_event_bg(&tx, &ctx, AppEvent::CastFailed(my_gen, e));
                }
                return;
            }
            if cast_gen.load(Ordering::Acquire) == my_gen {
                Self::send_event_bg(&tx, &ctx, AppEvent::CastStarted(my_gen));
            }
        });
    }

    fn send_simple_cmd(
        &mut self,
        name: &'static str,
        f: impl FnOnce(DLNAController) -> Result<(), String> + Send + 'static,
    ) {
        let Some(ctrl) = self.controller.clone() else {
            return;
        };
        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        let tv_lock = Arc::clone(&self.tv_cmd_lock);
        thread::spawn(move || {
            let _guard = tv_lock.lock();
            let msg = match f(ctrl) {
                Ok(()) => format!("{name} OK"),
                Err(e) => format!("{name} error: {e}"),
            };
            Self::send_event_bg(&tx, &ctx, AppEvent::Log(msg));
        });
    }

    /// Debounces rapid scrubber clicks / drags / ±30s taps (380 ms window) so clicking multiple
    /// times in a row smoothly updates the scrubber and sends only ONE clean seek to the TV.
    fn cmd_seek_absolute(&mut self, target_sec: f64) {
        if self.controller.is_none() {
            return;
        }
        let clamped = if self.total_dur_sec > 1.0 {
            target_sec.clamp(0.0, self.total_dur_sec - 1.0)
        } else {
            target_sec.max(0.0)
        };
        self.current_pos_sec = clamped;
        self.pending_seek = Some((clamped, Instant::now()));
    }

    fn maybe_flush_pending_seek(&mut self) {
        let Some((target_sec, queued_at)) = self.pending_seek else {
            return;
        };
        if self.slider_dragging || queued_at.elapsed() < Duration::from_millis(380) {
            return;
        }
        self.pending_seek = None;
        self.execute_tv_seek(target_sec);
    }

    fn execute_tv_seek(&mut self, clamped: f64) {
        let Some(ctrl) = self.controller.clone() else {
            return;
        };
        self.current_pos_sec = clamped;

        let use_ff = self.playback_state == "CONNECTING"
            || self.active_cast_uses_ffmpeg
            || self
                .server
                .as_ref()
                .and_then(|s| s.current_session())
                .map(|s| s.use_ffmpeg())
                .unwrap_or(true);
        if use_ff {
            self.push_log(format!("FFmpeg seek -> {}", format_hms(clamped)));
            self.cast_to_tv(clamped);
            return;
        }

        let my_gen = self.cast_gen.load(Ordering::Acquire);
        let cast_gen = Arc::clone(&self.cast_gen);
        let tv_lock = Arc::clone(&self.tv_cmd_lock);
        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            let _guard = tv_lock.lock();
            if cast_gen.load(Ordering::Acquire) != my_gen {
                return;
            }
            match ctrl.seek(clamped) {
                Ok(()) => {
                    Self::send_event_bg(&tx, &ctx, AppEvent::Log(format!("Seek -> {}", format_hms(clamped))));
                }
                Err(e) => {
                    if cast_gen.load(Ordering::Acquire) != my_gen {
                        return;
                    }
                    Self::send_event_bg(
                        &tx,
                        &ctx,
                        AppEvent::Log(format!("Native seek failed ({e}), falling back to FFmpeg -ss...")),
                    );
                    Self::send_event_bg(&tx, &ctx, AppEvent::RequestSeekRestart(my_gen, clamped));
                }
            }
        });
    }

    fn stop_tv_immediately_for_exit(&mut self) {
        if self.stop_sent_on_exit || self.ephemeral {
            return;
        }
        self.stop_sent_on_exit = true;

        self.save_local_resume_position();
        self.save_tv_resume_position();
        if self.sleep_inhibited {
            self.sleep_inhibited = false;
            set_prevent_display_sleep(false);
        }
        if let Some(mpv) = &self.mpv {
            mpv.shutdown();
        }

        // Send UPnP Stop on a helper thread with a strict 750 ms cap BEFORE tearing down the
        // HTTP server so the TV exits playback cleanly while closing the window can never hang.
        if let Some(ctrl) = self.controller.clone()
            && self.playback_state != "STOPPED"
            && self.playback_state != "READY"
        {
            let (done_tx, done_rx) = mpsc::channel();
            thread::spawn(move || {
                let _ = ctrl.stop_fast();
                let _ = done_tx.send(());
            });
            let _ = done_rx.recv_timeout(Duration::from_millis(750));
        }
        if let Some(srv) = &self.server {
            srv.shutdown();
        }
    }

    fn maybe_sample_telemetry(&mut self) {
        if self.ephemeral || !self.is_playback_active() {
            return;
        }
        let elapsed = self.telemetry.last_sample_at.elapsed().as_secs_f64();
        if elapsed < 1.0 {
            return;
        }
        self.telemetry.last_sample_at = Instant::now();

        let Some(srv) = &self.server else {
            return;
        };
        let snap = srv.stats_snapshot();
        let delta = snap.media_bytes.saturating_sub(self.telemetry.prev_media_bytes);
        self.telemetry.prev_media_bytes = snap.media_bytes;
        self.telemetry.sub_served = snap.sub_served;
        self.telemetry.buf_bytes = snap.buffer_bytes;
        self.telemetry.buf_cap_bytes = snap.buffer_cap_bytes;

        let inst_bps = (delta as f64 * 8.0) / elapsed.max(0.1);
        if self.telemetry.window_bps.len() >= 3 {
            self.telemetry.window_bps.pop_front();
        }
        self.telemetry.window_bps.push_back(inst_bps);

        let avg_bps = if self.telemetry.window_bps.is_empty() {
            0.0
        } else {
            self.telemetry.window_bps.iter().sum::<f64>() / self.telemetry.window_bps.len() as f64
        };
        let total_bps = avg_bps.round().max(0.0) as u64;
        self.telemetry.live_total_bps = total_bps;

        if let Some(sess) = srv.current_session() {
            let audio_bps = sess.effective_audio_bitrate_bps();
            self.telemetry.live_audio_bps = audio_bps;
            if self.playback_state == "PAUSED_PLAYBACK" && total_bps == 0 {
                self.telemetry.live_video_bps = 0;
            } else if total_bps > audio_bps {
                self.telemetry.live_video_bps = total_bps - audio_bps;
            } else if total_bps > 0 {
                self.telemetry.live_video_bps = total_bps;
            } else if self.playback_state == "PLAYING" {
                // Direct Play TV buffer idle between range reads: fall back to probed track rate
                self.telemetry.live_video_bps = sess.media.video_bitrate_bps;
            } else {
                self.telemetry.live_video_bps = 0;
            }
        }
    }

    fn draw_stream_telemetry(&self, ui: &mut egui::Ui) {
        if !self.ephemeral && !self.is_playback_active() {
            return;
        }
        let p = self.palette;
        let t = &self.telemetry;

        let video_str = if t.live_video_bps > 0 {
            format_bitrate(t.live_video_bps)
        } else {
            "—".to_string()
        };
        let audio_str = if t.live_audio_bps > 0 {
            format_bitrate(t.live_audio_bps)
        } else {
            "—".to_string()
        };
        let (sub_str, sub_col) = match t.sub_mode {
            SubTelemetryMode::Off => ("Off".to_string(), p.muted),
            SubTelemetryMode::BurnInBitmap => ("PGS".to_string(), p.gold),
            SubTelemetryMode::BurnInText => ("Burn".to_string(), p.accent),
            SubTelemetryMode::ExternalSrt => {
                let lbl = if t.sub_bps > 0 {
                    format_bitrate(t.sub_bps)
                } else if t.sub_bytes > 0 {
                    format!("{:.0} KB", (t.sub_bytes as f64 / 1024.0).max(1.0))
                } else {
                    "SRT".to_string()
                };
                (lbl, if t.sub_served { p.accent } else { p.text_secondary })
            }
        };

        let tooltip = {
            let mut lines = vec![format!(
                "Live stream: {} (1s refresh)",
                if t.live_total_bps > 0 {
                    format_bitrate(t.live_total_bps)
                } else {
                    "buffered / paused".to_string()
                }
            )];
            if let Some(m) = &self.current_media {
                lines.push(format!(
                    "Video: {} ({} {}x{})",
                    video_str,
                    m.video_codec.to_uppercase(),
                    m.width,
                    m.height
                ));
                let (acodec, ach) = m
                    .audio_track(self.selected_audio)
                    .map(|tr| (tr.codec_name.to_uppercase(), tr.channels))
                    .unwrap_or_else(|| (m.audio_codec.to_uppercase(), m.audio_channels));
                lines.push(format!("Audio: {audio_str} ({acodec} {ach}ch)"));
            } else {
                lines.push(format!("Video: {video_str}"));
                lines.push(format!("Audio: {audio_str}"));
            }
            let sub_detail = match t.sub_mode {
                SubTelemetryMode::Off => "Off".to_string(),
                SubTelemetryMode::BurnInBitmap => "PGS/DVD Bitmap (burned into video)".to_string(),
                SubTelemetryMode::BurnInText => format!(
                    "Burned into video ({:.1} KB UTF-8)",
                    t.sub_bytes as f64 / 1024.0
                ),
                SubTelemetryMode::ExternalSrt => format!(
                    "{} ({:.1} KB UTF-8 · {})",
                    format_bitrate(t.sub_bps),
                    t.sub_bytes as f64 / 1024.0,
                    if t.sub_served { "served to TV" } else { "ready" }
                ),
            };
            lines.push(format!("Subtitles: {sub_detail}"));
            if let Some(pct) = t.buffer_pct() {
                lines.push(format!(
                    "RAM Cache: {:.1} / {:.0} MB ({pct}%)",
                    t.buf_bytes as f64 / 1_048_576.0,
                    t.buf_cap_bytes as f64 / 1_048_576.0
                ));
            } else {
                lines.push(format!("RAM Cache: {} MB configured", self.prefs.stream_cache_mb));
            }
            lines.join("\n")
        };

        let (buf_str, buf_col) = match t.buffer_pct() {
            Some(pct) => {
                let col = if pct >= 45 {
                    p.accent
                } else if pct >= 15 {
                    p.gold
                } else {
                    p.text_secondary
                };
                (format!("{pct}%"), col)
            }
            None => ("—".to_string(), p.muted),
        };

        let draw_fixed_slot = |ui: &mut egui::Ui, width: f32, text: &str, color: Color32| {
            let (r, _) = ui.allocate_exact_size(vec2(width, 14.0), Sense::hover());
            ui.painter().text(
                pos2(r.right(), r.center().y),
                Align2::RIGHT_CENTER,
                text,
                FontId::monospace(11.0),
                color,
            );
        };

        let resp = Frame::new()
            .fill(p.surface)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(7))
            .inner_margin(Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;

                    // Video bitrate (fixed 62px slot — zero layout jump)
                    let (vr, _) = ui.allocate_exact_size(vec2(13.0, 13.0), Sense::hover());
                    icons::draw(ui.painter(), vr, Icon::Video, p.accent);
                    draw_fixed_slot(ui, 62.0, &video_str, p.text);

                    ui.label(RichText::new("│").size(10.5).color(p.border_strong));

                    // Audio bitrate (fixed 54px slot)
                    let (ar, _) = ui.allocate_exact_size(vec2(13.0, 13.0), Sense::hover());
                    icons::draw(ui.painter(), ar, Icon::Audio, p.accent_secondary);
                    draw_fixed_slot(ui, 54.0, &audio_str, p.text_secondary);

                    ui.label(RichText::new("│").size(10.5).color(p.border_strong));

                    // Subtitles bitrate / mode (fixed 44px slot)
                    let (sr, _) = ui.allocate_exact_size(vec2(13.0, 13.0), Sense::hover());
                    icons::draw(ui.painter(), sr, Icon::Subtitles, sub_col);
                    draw_fixed_slot(ui, 44.0, &sub_str, sub_col);

                    ui.label(RichText::new("│").size(10.5).color(p.border_strong));

                    // RAM read-ahead cache fill % (fixed 28px slot)
                    let (br, _) = ui.allocate_exact_size(vec2(13.0, 13.0), Sense::hover());
                    icons::draw(ui.painter(), br, Icon::Buffer, buf_col);
                    draw_fixed_slot(ui, 28.0, &buf_str, buf_col);
                });
            })
            .response;
        resp.on_hover_text(tooltip);
    }

    fn maybe_poll_tv(&mut self) {
        if self.ephemeral || self.slider_dragging || self.pending_seek.is_some() {
            return;
        }
        let active = matches!(
            self.playback_state.as_str(),
            "PLAYING" | "PAUSED_PLAYBACK" | "TRANSITIONING"
        );
        if !active || self.poll_in_flight || self.last_poll.elapsed() < Duration::from_millis(1500) {
            return;
        }
        let Some(ctrl) = self.controller.clone() else {
            return;
        };
        self.poll_in_flight = true;
        self.last_poll = Instant::now();

        let my_gen = self.cast_gen.load(Ordering::Acquire);
        let cast_gen = Arc::clone(&self.cast_gen);
        let tv_lock = Arc::clone(&self.tv_cmd_lock);
        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            // Skip polling if a Cast / Seek / Stop SOAP command is currently in flight so we never
            // contend with Samsung Tizen's UPnP daemon during stream transitions.
            if tv_lock.try_lock().is_err() || cast_gen.load(Ordering::Acquire) != my_gen {
                Self::send_event_bg(
                    &tx,
                    &ctx,
                    AppEvent::PlaybackStatus {
                        cast_gen: my_gen,
                        state: "SKIPPED".to_string(),
                        rel_time: 0.0,
                        tv_duration: 0.0,
                    },
                );
                return;
            }
            let state = ctrl.get_transport_state().unwrap_or_else(|_| "UNKNOWN".to_string());
            let (rel_time, tv_duration) = if cast_gen.load(Ordering::Acquire) == my_gen {
                ctrl.get_position_info().unwrap_or((0.0, 0.0))
            } else {
                (0.0, 0.0)
            };
            Self::send_event_bg(
                &tx,
                &ctx,
                AppEvent::PlaybackStatus {
                    cast_gen: my_gen,
                    state,
                    rel_time,
                    tv_duration,
                },
            );
            if cast_gen.load(Ordering::Acquire) == my_gen && ctrl.has_rendering_control() {
                let volume = ctrl.get_volume().ok();
                let muted = ctrl.get_mute().ok();
                if volume.is_some() || muted.is_some() {
                    Self::send_event_bg(&tx, &ctx, AppEvent::TvVolumeState { volume, muted });
                }
            }
        });
    }

    fn process_events(&mut self) {
        let mut restart_seek: Option<f64> = None;
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                AppEvent::Log(msg) => self.push_log(msg),
                AppEvent::TvsDiscovered {
                    devices,
                    replace_all,
                } => {
                    self.discovering = false;
                    let s = i18n::strings(self.prefs.lang);
                    if replace_all {
                        self.devices = devices;
                        self.selected_tv = if self.devices.is_empty() { None } else { Some(0) };
                        self.persist_tvs();
                        if self.devices.is_empty() {
                            self.push_log(s.log_none_found.to_string());
                        } else {
                            let names: Vec<String> = self.devices.iter().map(|d| d.friendly_name.clone()).collect();
                            self.push_log(format!(
                                "Refreshed home list — {} TV(s) saved: {}",
                                self.devices.len(),
                                names.join(", ")
                            ));
                        }
                    } else if devices.is_empty() {
                        if self.devices.is_empty() {
                            self.selected_tv = None;
                            self.push_log(s.log_none_found.to_string());
                        } else {
                            self.push_log(format!(
                                "No new TVs found on network ({} saved home TV(s) kept).",
                                self.devices.len()
                            ));
                        }
                    } else {
                        let (added, updated) = self.merge_discovered_tvs(devices);
                        self.persist_tvs();
                        let names: Vec<String> = self.devices.iter().map(|d| d.friendly_name.clone()).collect();
                        self.push_log(format!(
                            "Home TVs ({}): +{added} new, {updated} updated — {}",
                            self.devices.len(),
                            names.join(", ")
                        ));
                    }
                    self.probe_selected_tv_online_async();
                    if !self.devices.is_empty() && self.autoplay_pending && self.current_media.is_some() {
                        self.autoplay_pending = false;
                        self.cast_to_tv(0.0);
                    }
                }
                AppEvent::ManualTvProbed(ip, dev_opt) => {
                    self.probing_ip = false;
                    if let Some(dev) = dev_opt {
                        let label = dev.display_label();
                        let loc = dev.location.clone();
                        if let Some(idx) = self.devices.iter().position(|d| d.matches_same_tv(&dev)) {
                            self.devices[idx] = dev;
                            self.selected_tv = Some(idx);
                        } else {
                            self.devices.insert(0, dev);
                            self.selected_tv = Some(0);
                        }
                        self.persist_tvs();
                        self.tv_online_state = Some(true);
                        self.tv_offline_banner = None;
                        self.push_log(format!("Saved & connected: {label} ({loc})"));
                    } else {
                        self.push_log(format!("No DLNA MediaRenderer found at {ip}."));
                    }
                }
                AppEvent::VideoAnalyzed {
                    info,
                    subtitle,
                    sub_error,
                } => {
                    self.analyzing_media = false;
                    // If a different video is dropped/loaded while casting another movie in Smart TV
                    // mode, cleanly stop the old stream so UI controls and playback never desync.
                    if self.mode == AppMode::SmartTv
                        && self.active_cast_path.as_ref() != Some(&info.path)
                        && (self.is_playback_active() || self.playback_state == "CONNECTING")
                    {
                        self.stop_tv_for_handoff();
                        self.playback_state = "READY".to_string();
                    }
                    self.total_dur_sec = info.duration;
                    self.current_pos_sec = 0.0;
                    self.extracted_mkv_subtitle = None;
                    self.extracting_mkv_sub = false;
                    self.pending_stream_apply = false;
                    self.pending_resume_after_extract = None;
                    if !info.is_network_stream() {
                        self.prefs.record_recent_file(&info.path);
                        self.save_prefs();
                    }
                    self.push_log(info.summary());
                    if info.is_hdr {
                        self.push_log("HDR10/HLG BT.2020 video detected (passthrough on Direct Play / auto tone-map on Burn-in).".to_string());
                    }
                    if info.chapters.len() > 1 {
                        self.push_log(format!("Chapters detected: {}", info.chapters.len()));
                    }
                    if let Some(reason) = info.mp4_needs_safe_remux() {
                        self.push_log(format!(
                            "TV A/V sync guard: {reason} detected -> lossless FFmpeg remux (-c:v copy -c:a copy)."
                        ));
                    }
                    if info.audio_tracks.len() > 1 {
                        let list: Vec<String> = info
                            .audio_tracks
                            .iter()
                            .map(|t| t.display_label())
                            .collect();
                        self.push_log(format!(
                            "Audio tracks ({}): {}",
                            info.audio_tracks.len(),
                            list.join(", ")
                        ));
                    }
                    self.selected_audio = self.pick_best_audio_track(&info.audio_tracks);
                    if !info.embedded_subtitles.is_empty() {
                        let list: Vec<String> = info
                            .embedded_subtitles
                            .iter()
                            .map(|s| s.display_label())
                            .collect();
                        self.push_log(format!(
                            "Embedded subtitles ({}): {}",
                            info.embedded_subtitles.len(),
                            list.join(", ")
                        ));
                    }
                    let embedded_subs = info.embedded_subtitles.clone();
                    self.cached_adjacent_eps = if info.is_network_stream() {
                        (None, None)
                    } else {
                        (
                            find_adjacent_video(&info.path, -1),
                            find_adjacent_video(&info.path, 1),
                        )
                    };
                    self.current_media = Some(info);

                    if let Some(prep) = subtitle {
                        let name = prep
                            .original_path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        self.push_log(format!("External subtitles: {name} [{} -> UTF-8]", prep.detected_encoding));
                        self.external_subtitle = Some(prep);
                        self.sub_selection = SubSelection::External;
                        self.sub_error_note = None;
                    } else {
                        self.external_subtitle = None;
                        self.sub_error_note = sub_error.clone();
                        if let Some(err) = sub_error {
                            self.push_log(format!("Subtitle error: {err}"));
                        }
                        if let Some(best_idx) = self.pick_best_embedded_text_sub(&embedded_subs) {
                            self.select_subtitle(SubSelection::Embedded(best_idx));
                        } else {
                            self.sub_selection = SubSelection::None;
                        }
                    }

                    if let Some(target) = self.pending_web_target_mode.take() {
                        if target == AppMode::LocalPlayer && self.mode != AppMode::LocalPlayer {
                            self.switch_to_local();
                            continue;
                        } else if target == AppMode::SmartTv && self.mode != AppMode::SmartTv {
                            if let Some(mpv) = &mut self.mpv {
                                mpv.stop();
                            }
                            self.mode = AppMode::SmartTv;
                        }
                    }

                    if self.mode == AppMode::LocalPlayer {
                        self.play_current_media_locally(None);
                    } else if self.autoplay_pending && self.selected_tv.is_some() && !self.extracting_mkv_sub {
                        self.autoplay_pending = false;
                        self.cast_to_tv(0.0);
                    }
                }
                AppEvent::EmbeddedSubExtracted { sub_index, result } => {
                    self.extracting_mkv_sub = false;
                    match result {
                        Ok(prep) => {
                            self.push_log(format!(
                                "Extracted MKV subtitle #{} -> UTF-8 SRT ready.",
                                sub_index + 1
                            ));
                            self.extracted_mkv_subtitle = Some((sub_index, prep));
                            self.sub_error_note = None;
                            if let Some(resume_sec) = self.pending_resume_after_extract.take() {
                                self.cast_to_tv(resume_sec);
                            } else if self.autoplay_pending && self.selected_tv.is_some() {
                                self.autoplay_pending = false;
                                self.cast_to_tv(0.0);
                            }
                        }
                        Err(e) => {
                            self.pending_resume_after_extract = None;
                            self.sub_error_note = Some(e.clone());
                            self.push_log(format!("MKV subtitle extraction failed: {e}"));
                        }
                    }
                }
                AppEvent::CastStarted(g) => {
                    if g != self.cast_gen.load(Ordering::Acquire) {
                        continue;
                    }
                    self.playback_state = "PLAYING".to_string();
                    self.tv_online_state = Some(true);
                    self.tv_offline_banner = None;
                    self.last_poll = Instant::now();
                    let s = i18n::strings(self.prefs.lang);
                    self.push_log(s.log_playback_started.to_string());
                }
                AppEvent::CastFailed(g, err) => {
                    if g != self.cast_gen.load(Ordering::Acquire) {
                        continue;
                    }
                    if let Some(srv) = &self.server {
                        srv.kill_all_ffmpeg();
                    }
                    self.playback_state = "ERROR".to_string();
                    self.active_cast_path = None;
                    self.telemetry.reset();
                    self.push_log(format!("Cast error: {err}"));
                }
                AppEvent::TvReachability { url, online } => {
                    let matches_selected = self
                        .selected_tv
                        .and_then(|i| self.devices.get(i))
                        .map(|d| d.av_transport_url == url)
                        .unwrap_or(false);
                    if matches_selected {
                        self.tv_online_state = Some(online);
                        if online {
                            self.tv_offline_banner = None;
                        }
                    }
                }
                AppEvent::TvOffline { cast_gen: g, tv_name, host } => {
                    if g != self.cast_gen.load(Ordering::Acquire) {
                        continue;
                    }
                    let s = i18n::strings(self.prefs.lang);
                    if let Some(srv) = &self.server {
                        srv.kill_all_ffmpeg();
                    }
                    self.playback_state = "TV_OFFLINE".to_string();
                    self.tv_online_state = Some(false);
                    self.active_cast_path = None;
                    self.telemetry.reset();
                    let msg = format!("{tv_name} ({host}): {}", s.tv_offline_banner);
                    self.tv_offline_banner = Some(msg.clone());
                    self.push_log(format!("TV offline: {msg}"));
                }
                AppEvent::TvVolumeState { volume, muted } => {
                    if self.pending_tv_vol.is_none()
                        && let Some(v) = volume
                    {
                        self.tv_volume = Some(v);
                    }
                    if let Some(m) = muted {
                        self.tv_muted = m;
                    }
                }
                AppEvent::PlaybackStatus {
                    cast_gen: ev_gen,
                    state,
                    rel_time,
                    tv_duration,
                } => {
                    self.poll_in_flight = false;
                    if ev_gen != self.cast_gen.load(Ordering::Acquire) || state == "SKIPPED" {
                        continue;
                    }
                    let mut trigger_outro = false;
                    let mut auto_next_path: Option<PathBuf> = None;
                    let prev_state = self.playback_state.clone();
                    if state != "UNKNOWN" {
                        if state == "PAUSED_PLAYBACK" && prev_state == "PLAYING" {
                            self.save_tv_resume_position();
                        }
                        if state == "PLAYING" {
                            self.was_playing_movie = true;
                            // Auto-recover if the TV closed its chunked HTTP stream during a long
                            // remote-control pause and just resumed from its dying local buffer:
                            if prev_state == "PAUSED_PLAYBACK"
                                && let Some(srv) = &self.server
                                && srv.active_stream_count() == 0
                                && srv.current_session().map(|s| s.use_ffmpeg()).unwrap_or(false)
                                && self.current_pos_sec > 1.0
                                && (self.total_dur_sec <= 0.0 || self.current_pos_sec + 8.0 < self.total_dur_sec)
                            {
                                let resume_at = self.current_pos_sec;
                                self.push_log(format!(
                                    "TV resumed after long pause with closed stream — seamlessly re-casting from {}...",
                                    format_hms(resume_at)
                                ));
                                restart_seek = Some(resume_at);
                            }
                        }
                        if matches!(state.as_str(), "STOPPED" | "NO_MEDIA_PRESENT") {
                            let is_live_net = self
                                .current_media
                                .as_ref()
                                .is_some_and(|m| m.is_live_stream());
                            let near_end = !is_live_net
                                && (self.total_dur_sec <= 5.0
                                    || self.current_pos_sec
                                        >= (self.total_dur_sec - 25.0).max(self.total_dur_sec * 0.70));
                            if near_end {
                                if let Some(p) = self.active_cast_path.clone()
                                    && !self.current_media.as_ref().is_some_and(|m| m.is_network_stream())
                                {
                                    // Clear saved resume position for finished episode/movie
                                    self.prefs.record_resume_position(&p, self.total_dur_sec, self.total_dur_sec);
                                    self.save_prefs();
                                }
                            } else {
                                self.save_tv_resume_position();
                            }
                            if self.was_playing_movie
                                && !self.user_stopped_cast
                                && !self.outro_cast_sent
                                && near_end
                                && !is_live_net
                            {
                                if self.prefs.auto_next_episode
                                    && let Some(cur) = self.active_cast_path.as_ref()
                                    && let Some(next) = find_adjacent_video(cur, 1)
                                {
                                    auto_next_path = Some(next);
                                } else if self.prefs.show_outro_card {
                                    trigger_outro = true;
                                }
                            }
                            self.was_playing_movie = false;
                            self.active_cast_path = None;
                            self.telemetry.reset();
                            // CRITICAL: Always reap any running FFmpeg relay & live reconnect loop
                            // the instant the TV reports STOPPED / NO_MEDIA_PRESENT so zero
                            // invisible background streams can ever continue downloading!
                            if let Some(srv) = &self.server {
                                srv.kill_all_ffmpeg();
                            }
                        }
                        self.playback_state = state;
                    }
                    let known_dur = self
                        .current_media
                        .as_ref()
                        .map(|m| m.duration)
                        .filter(|&d| d > 0.0)
                        .unwrap_or(tv_duration);
                    if known_dur > 0.0 {
                        self.total_dur_sec = known_dur;
                    }
                    let state_is_active = matches!(
                        self.playback_state.as_str(),
                        "PLAYING" | "PAUSED_PLAYBACK" | "TRANSITIONING"
                    );
                    if !self.slider_dragging
                        && self.pending_seek.is_none()
                        && self.playback_state != "CONNECTING"
                        && (state_is_active || rel_time > 0.0)
                    {
                        let pos = rel_time + self.stream_offset_sec;
                        self.current_pos_sec = if self.total_dur_sec > 0.0 {
                            pos.min(self.total_dur_sec)
                        } else {
                            pos
                        };
                    }
                    if let Some(next_ep) = auto_next_path {
                        let fname = next_ep.file_name().unwrap_or_default().to_string_lossy();
                        self.push_log(format!("Auto-Next episode -> {fname}"));
                        self.autoplay_pending = true;
                        self.load_video_file(next_ep);
                    } else if trigger_outro {
                        self.cast_outro_card_to_tv();
                    }
                }
                AppEvent::RequestSeekRestart(g, sec) => {
                    if g == self.cast_gen.load(Ordering::Acquire) {
                        restart_seek = Some(sec);
                    }
                }
                AppEvent::FfmpegProgress {
                    stage,
                    downloaded,
                    total,
                } => {
                    if let FfmpegModal::Downloading {
                        stage: s,
                        downloaded: d,
                        total: t,
                        ..
                    } = &mut self.ffmpeg_modal
                    {
                        *s = stage;
                        *d = downloaded;
                        *t = total;
                    }
                }
                AppEvent::FfmpegDownloadDone(res) => match res {
                    Ok((ff, fp)) => {
                        self.push_log(format!("FFmpeg installed: {}", ff.display()));
                        self.detect_hw_accel_async(ff.clone());
                        self.ffmpeg_bin = Some(ff);
                        self.ffprobe_bin = Some(fp);
                        self.ffmpeg_modal = FfmpegModal::None;
                        if let Some(m) = self.current_media.clone() {
                            self.load_video_file(m.path);
                        }
                    }
                    Err(e) => {
                        let cancelled = e.to_lowercase().contains("zrušeno") || e.to_lowercase().contains("cancel");
                        self.push_log(format!("FFmpeg download: {e}"));
                        if cancelled {
                            self.ffmpeg_modal = FfmpegModal::None;
                        } else {
                            let s = i18n::strings(self.prefs.lang);
                            self.ffmpeg_modal = FfmpegModal::Notice {
                                title: s.ff_modal_failed.to_string(),
                                body: e,
                            };
                        }
                    }
                },
                AppEvent::MpvProgress {
                    stage,
                    downloaded,
                    total,
                } => {
                    if let MpvModal::Downloading {
                        stage: s,
                        downloaded: d,
                        total: t,
                        ..
                    } = &mut self.mpv_modal
                    {
                        *s = stage;
                        *d = downloaded;
                        *t = total;
                    }
                }
                AppEvent::MpvDownloadDone(res) => match res {
                    Ok(lib_path) => {
                        self.push_log(format!("Local engine installed: {}", lib_path.display()));
                        self.mpv_lib_path = Some(lib_path);
                        self.mpv_modal = MpvModal::None;
                        if self.mode == AppMode::LocalPlayer && self.current_media.is_some() {
                            self.play_current_media_locally(None);
                        }
                    }
                    Err(e) => {
                        let cancelled = e.to_lowercase().contains("zrušeno") || e.to_lowercase().contains("cancel");
                        self.push_log(format!("libmpv download: {e}"));
                        if cancelled {
                            self.mpv_modal = MpvModal::None;
                        } else {
                            let s = i18n::strings(self.prefs.lang);
                            self.mpv_modal = MpvModal::Notice {
                                title: s.mpv_modal_failed.to_string(),
                                body: e,
                            };
                        }
                    }
                },
                AppEvent::GpuCapabilitiesDetected(caps) => {
                    self.hw_accel = caps.hw_accel;
                    self.gpu_caps = caps;
                    self.push_log(self.gpu_caps.log_summary());
                    if self.mpv.is_some() {
                        self.apply_local_upscale();
                    }
                }
                AppEvent::WebStreamResolved {
                    result,
                    target_mode,
                    auto_play,
                } => match result {
                    Ok(ResolvedWebStream::Ready(stream_info)) => {
                        self.web_stream_notice = None;
                        self.show_web_stream_modal = false;
                        self.pending_web_target_mode = target_mode;
                        self.autoplay_pending = auto_play;
                        self.push_log(format!(
                            "Probing stream: {} ({})",
                            stream_info.display_title(),
                            stream_info.display_host()
                        ));
                        let ffprobe = self.ffprobe_bin.clone();
                        let tx = self.tx.clone();
                        let ctx = self.ctx_ref.clone();
                        thread::spawn(move || {
                            let info = probe_network_stream(stream_info, ffprobe.as_deref());
                            Self::send_event_bg(
                                &tx,
                                &ctx,
                                AppEvent::VideoAnalyzed {
                                    info,
                                    subtitle: None,
                                    sub_error: None,
                                },
                            );
                        });
                    }
                    Ok(ResolvedWebStream::NeedsBrowserExtension { title, reason }) => {
                        self.analyzing_media = false;
                        self.pending_web_target_mode = None;
                        let msg = format!("{title}\n\n{reason}");
                        self.web_stream_notice = Some(msg.clone());
                        self.show_web_stream_modal = true;
                        self.push_log(format!("Browser extension needed for {title}: {reason}"));
                    }
                    Err(err) => {
                        self.analyzing_media = false;
                        self.pending_web_target_mode = None;
                        self.web_stream_notice = Some(err.clone());
                        self.push_log(format!("Web stream error: {err}"));
                    }
                },
                AppEvent::ExternalStreamRequest(req) => {
                    let target_mode = match req.target.as_deref().map(|t| t.to_ascii_lowercase()).as_deref() {
                        Some("local") => Some(AppMode::LocalPlayer),
                        Some("tv") | None => Some(AppMode::SmartTv),
                        _ => Some(AppMode::SmartTv),
                    };
                    let auto_play = req.autoplay.unwrap_or(true);
                    let extra_headers: Vec<(String, String)> = req.headers.into_iter().collect();
                    let label = req
                        .title
                        .as_deref()
                        .unwrap_or(&req.url)
                        .to_string();
                    self.push_log(format!("Browser Bridge -> received stream: {label}"));
                    self.pending_web_target_mode = target_mode;
                    self.load_web_url(
                        req.url,
                        None,
                        extra_headers,
                        req.title,
                        req.page_url,
                        true,
                        auto_play,
                    );
                }
                AppEvent::ExternalStopRequest => {
                    self.push_log("Browser Bridge -> Stop requested.".to_string());
                    if self.mode == AppMode::LocalPlayer {
                        if let Some(mpv) = &mut self.mpv {
                            mpv.stop();
                        }
                    } else {
                        self.stop_tv_gracefully("Stopped from Browser Bridge.", true);
                    }
                }
            }
        }

        if let Some(sec) = restart_seek {
            self.cast_to_tv(sec);
        }
    }

    // -------------------------------------------------------------------------
    // UI Helpers (Studio cards, pills, custom scrubber)
    // -------------------------------------------------------------------------

    fn card_frame(&self) -> Frame {
        Frame::new()
            .fill(self.palette.panel)
            .stroke(Stroke::new(1.0, self.palette.border))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(14, 10))
    }

    fn pill(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32, border: Color32) {
        Frame::new()
            .fill(bg)
            .stroke(Stroke::new(1.0, border))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::symmetric(8, 2))
            .show(ui, |ui| {
                ui.label(RichText::new(text).size(11.0).strong().color(fg));
            });
    }

    fn draw_scrubber(&mut self, ui: &mut egui::Ui) {
        let p = self.palette;
        let s = i18n::strings(self.prefs.lang);
        let max_val = self.total_dur_sec.max(1.0);
        let frac = (self.current_pos_sec / max_val).clamp(0.0, 1.0) as f32;

        ui.horizontal(|ui| {
            // Left time readout: remaining time by default (-HH:MM:SS), click to toggle elapsed (HH:MM:SS)
            let left_time_str = if self.prefs.show_remaining_time && self.total_dur_sec > 0.0 {
                let rem = (self.total_dur_sec - self.current_pos_sec).max(0.0);
                format!("-{}", format_hms(rem))
            } else {
                format_hms(self.current_pos_sec)
            };
            let (time_rect, time_resp) = ui.allocate_exact_size(vec2(66.0, 20.0), Sense::click());
            let time_col = if time_resp.hovered() {
                p.accent
            } else {
                p.text_secondary
            };
            ui.painter().text(
                pos2(time_rect.right(), time_rect.center().y),
                Align2::RIGHT_CENTER,
                left_time_str,
                FontId::monospace(11.5),
                time_col,
            );
            if time_resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if time_resp.on_hover_text(s.tip_time_toggle).clicked() {
                self.prefs.show_remaining_time = !self.prefs.show_remaining_time;
                self.save_prefs();
            }

            let is_live_stream = self
                .current_media
                .as_ref()
                .is_some_and(|m| m.is_live_stream());
            let bar_w = (ui.available_width() - 74.0).max(120.0);
            let sense = if is_live_stream {
                Sense::hover()
            } else {
                Sense::click_and_drag()
            };
            let (rect, resp) = ui.allocate_exact_size(vec2(bar_w, 20.0), sense);
            let track_h = 5.0;
            let track = egui::Rect::from_center_size(rect.center(), vec2(rect.width(), track_h));

            let painter = ui.painter();
            painter.rect_filled(track, 3.0, p.surface_elevated);
            let effective_frac = if is_live_stream && self.is_playback_active() {
                1.0
            } else {
                frac
            };
            let fill_w = track.width() * effective_frac;
            if fill_w > 0.5 {
                let filled = egui::Rect::from_min_size(track.min, vec2(fill_w, track_h));
                painter.rect_filled(filled, 3.0, if is_live_stream { p.danger } else { p.accent });
            }

            // Subtle chapter marker ticks along the scrubber track
            if let Some(m) = &self.current_media
                && m.chapters.len() > 1
                && max_val > 1.0
            {
                for ch in &m.chapters {
                    if ch.start_sec <= 1.0 || ch.start_sec >= max_val - 1.0 {
                        continue;
                    }
                    let cf = (ch.start_sec / max_val).clamp(0.0, 1.0) as f32;
                    let tx = track.left() + track.width() * cf;
                    painter.line_segment(
                        [pos2(tx, track.top() - 2.0), pos2(tx, track.bottom() + 2.0)],
                        Stroke::new(1.2, Color32::from_rgba_unmultiplied(255, 255, 255, 145)),
                    );
                }
            }

            let knob_x = track.left() + fill_w;
            let knob_r = if !is_live_stream && (resp.hovered() || resp.dragged()) { 6.5 } else { 5.0 };
            painter.circle_filled(
                pos2(knob_x, track.center().y),
                knob_r,
                if is_live_stream { p.danger } else { p.accent },
            );
            painter.circle_stroke(pos2(knob_x, track.center().y), knob_r, Stroke::new(1.2, p.background));

            if !is_live_stream {
                if resp.drag_started() {
                    self.slider_dragging = true;
                }
                if (resp.dragged() || resp.drag_stopped() || resp.clicked())
                    && let Some(pos) = resp.interact_pointer_pos()
                {
                    let f = ((pos.x - track.left()) / track.width()).clamp(0.0, 1.0) as f64;
                    self.current_pos_sec = f * max_val;
                }
                if resp.drag_stopped() || resp.clicked() {
                    self.slider_dragging = false;
                    if self.controller.is_some() {
                        self.cmd_seek_absolute(self.current_pos_sec);
                    }
                }

                if let Some(hover_pos) = resp.hover_pos() {
                    let hf = ((hover_pos.x - track.left()) / track.width()).clamp(0.0, 1.0) as f64;
                    let hover_sec = hf * max_val;
                    let preview = if let Some(ch) = self
                        .current_media
                        .as_ref()
                        .filter(|m| m.chapters.len() > 1)
                        .and_then(|m| m.chapter_at(hover_sec))
                    {
                        format!("{} · {}", format_hms(hover_sec), ch.title)
                    } else {
                        format_hms(hover_sec)
                    };
                    resp.on_hover_text(preview);
                }
            }

            if is_live_stream {
                ui.label(
                    RichText::new(format!("● {}", s.web_stream_live_badge))
                        .monospace()
                        .strong()
                        .size(11.5)
                        .color(p.danger),
                );
            } else {
                ui.label(
                    RichText::new(format_hms(self.total_dur_sec))
                        .monospace()
                        .size(11.5)
                        .color(p.muted),
                );
            }
        });
    }

    fn draw_ffmpeg_modal(&mut self, ctx: &egui::Context) {
        let s = i18n::strings(self.prefs.lang);
        let mut action: Option<ModalAction> = None;

        match &self.ffmpeg_modal {
            FfmpegModal::None => return,
            FfmpegModal::Confirm {
                os_human,
                missing,
                install_dir,
            } => {
                egui::Window::new(s.ff_modal_title)
                    .collapsible(false)
                    .resizable(false)
                    .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                    .show(ctx, |ui| {
                        ui.set_max_width(450.0);
                        ui.label(format!("{} {}", s.ff_modal_missing, missing.join(", ")));
                        ui.add_space(6.0);
                        ui.label(format!("{} {os_human}", s.ff_modal_os));
                        ui.label(format!("{} {}", s.ff_modal_target, install_dir.display()));
                        ui.add_space(8.0);
                        ui.label(s.ff_modal_ask);
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            let primary = egui::Button::new(
                                RichText::new(s.ff_modal_download)
                                    .strong()
                                    .color(self.palette.on_accent()),
                            )
                            .fill(self.palette.accent);
                            if ui.add(primary).clicked() {
                                action = Some(ModalAction::StartDownload(install_dir.clone()));
                            }
                            if ui.button(s.ff_modal_later).clicked() {
                                action = Some(ModalAction::Dismiss);
                            }
                        });
                    });
            }
            FfmpegModal::Downloading {
                stage,
                downloaded,
                total,
                install_dir,
                cancel,
            } => {
                egui::Window::new(s.ff_modal_downloading)
                    .collapsible(false)
                    .resizable(false)
                    .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                    .show(ctx, |ui| {
                        ui.set_min_width(430.0);
                        ui.label(stage);
                        ui.add_space(6.0);
                        if *total > 0 {
                            let frac = (*downloaded as f32 / *total as f32).clamp(0.0, 1.0);
                            ui.add(egui::ProgressBar::new(frac).show_percentage());
                            if *total == 100 && *downloaded == 100 {
                                ui.label(format!("-> {}", install_dir.display()));
                            } else {
                                ui.label(format!(
                                    "{:.1} MB / {:.1} MB",
                                    *downloaded as f64 / 1_048_576.0,
                                    *total as f64 / 1_048_576.0
                                ));
                            }
                        } else {
                            ui.spinner();
                            if *downloaded > 0 {
                                ui.label(format!("{:.1} MB", *downloaded as f64 / 1_048_576.0));
                            }
                        }
                        ui.add_space(8.0);
                        if ui.button(s.ff_modal_cancel).clicked() {
                            cancel.store(true, Ordering::Relaxed);
                        }
                    });
            }
            FfmpegModal::Notice { title, body } => {
                egui::Window::new(title)
                    .collapsible(false)
                    .resizable(false)
                    .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                    .show(ctx, |ui| {
                        ui.set_max_width(430.0);
                        ui.label(body);
                        ui.add_space(8.0);
                        if ui.button(s.ff_modal_ok).clicked() {
                            action = Some(ModalAction::Dismiss);
                        }
                    });
            }
        }

        if let Some(act) = action {
            match act {
                ModalAction::StartDownload(dir) => self.start_ffmpeg_download(dir),
                ModalAction::Dismiss => {
                    self.ffmpeg_modal = FfmpegModal::None;
                    self.push_log(s.log_ffmpeg_postponed.to_string());
                }
            }
        }
    }

    fn draw_mpv_modal(&mut self, ctx: &egui::Context) {
        let s = i18n::strings(self.prefs.lang);
        let mut action: Option<MpvModalAction> = None;

        match &self.mpv_modal {
            MpvModal::None => return,
            MpvModal::Confirm {
                os_human,
                install_dir,
                can_auto,
            } => {
                egui::Window::new(s.mpv_modal_title)
                    .collapsible(false)
                    .resizable(false)
                    .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                    .show(ctx, |ui| {
                        ui.set_max_width(450.0);
                        ui.label(format!("{} {os_human}", s.ff_modal_os));
                        if *can_auto {
                            ui.label(format!("{} {}", s.ff_modal_target, install_dir.display()));
                            ui.add_space(8.0);
                            ui.label(s.mpv_modal_ask);
                        } else {
                            ui.add_space(8.0);
                            ui.label(s.mpv_modal_manual);
                            ui.add_space(4.0);
                            Frame::new()
                                .fill(self.palette.surface)
                                .stroke(Stroke::new(1.0, self.palette.border))
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(Margin::symmetric(10, 6))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(mpv_install_hint_for_os())
                                            .monospace()
                                            .size(11.5)
                                            .color(self.palette.accent),
                                    );
                                });
                        }
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            if *can_auto {
                                let primary = egui::Button::new(
                                    RichText::new(s.ff_modal_download)
                                        .strong()
                                        .color(self.palette.on_accent()),
                                )
                                .fill(self.palette.accent);
                                if ui.add(primary).clicked() {
                                    action = Some(MpvModalAction::StartDownload(install_dir.clone()));
                                }
                            } else {
                                let primary = egui::Button::new(
                                    RichText::new(s.mpv_recheck)
                                        .strong()
                                        .color(self.palette.on_accent()),
                                )
                                .fill(self.palette.accent);
                                if ui.add(primary).clicked() {
                                    action = Some(MpvModalAction::Recheck);
                                }
                            }
                            if ui.button(s.ff_modal_cancel).clicked() {
                                action = Some(MpvModalAction::Dismiss);
                            }
                        });
                    });
            }
            MpvModal::Downloading {
                stage,
                downloaded,
                total,
                install_dir,
                cancel,
            } => {
                egui::Window::new(s.mpv_modal_downloading)
                    .collapsible(false)
                    .resizable(false)
                    .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                    .show(ctx, |ui| {
                        ui.set_min_width(430.0);
                        ui.label(stage);
                        ui.add_space(6.0);
                        if *total > 0 {
                            let frac = (*downloaded as f32 / *total as f32).clamp(0.0, 1.0);
                            ui.add(egui::ProgressBar::new(frac).show_percentage());
                            if *total == 100 && *downloaded == 100 {
                                ui.label(format!("-> {}", install_dir.display()));
                            } else {
                                ui.label(format!(
                                    "{:.1} MB / {:.1} MB",
                                    *downloaded as f64 / 1_048_576.0,
                                    *total as f64 / 1_048_576.0
                                ));
                            }
                        } else {
                            ui.spinner();
                            if *downloaded > 0 {
                                ui.label(format!("{:.1} MB", *downloaded as f64 / 1_048_576.0));
                            }
                        }
                        ui.add_space(8.0);
                        if ui.button(s.ff_modal_cancel).clicked() {
                            cancel.store(true, Ordering::Relaxed);
                        }
                    });
            }
            MpvModal::Notice { title, body } => {
                egui::Window::new(title)
                    .collapsible(false)
                    .resizable(false)
                    .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                    .show(ctx, |ui| {
                        ui.set_max_width(430.0);
                        ui.label(body);
                        ui.add_space(8.0);
                        if ui.button(s.ff_modal_ok).clicked() {
                            action = Some(MpvModalAction::Dismiss);
                        }
                    });
            }
        }

        if let Some(act) = action {
            match act {
                MpvModalAction::StartDownload(dir) => self.start_mpv_download(dir),
                MpvModalAction::Recheck => {
                    self.mpv_lib_path = find_mpv_library();
                    if self.mpv_lib_path.is_some() {
                        self.mpv_modal = MpvModal::None;
                        if self.current_media.is_some() {
                            self.play_current_media_locally(None);
                        }
                    }
                }
                MpvModalAction::Dismiss => {
                    self.mpv_modal = MpvModal::None;
                }
            }
        }
    }

    fn draw_local_theater_workspace(&mut self, root: &mut egui::Ui, ctx: &egui::Context) {
        let p = self.palette;
        let s = i18n::strings(self.prefs.lang);

        // Track pointer movement for auto-hiding Theater HUD + cursor
        if let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) {
            let moved = self
                .last_pointer_pos
                .map(|prev| prev.distance_sq(pos) > 4.0)
                .unwrap_or(true);
            if moved {
                self.last_pointer_pos = Some(pos);
                self.last_mouse_move = Instant::now();
            }
        }

        let has_video = self
            .mpv
            .as_ref()
            .and_then(|m| m.loaded_path.as_ref())
            .is_some();
        let is_paused = self
            .mpv
            .as_ref()
            .map(|m| m.snapshot.paused)
            .unwrap_or(true);

        let hud_visible = !has_video
            || is_paused
            || self.hud_hovered
            || self.local_slider_dragging
            || self.show_sync_popover
            || self.show_color_popover
            || self.show_upscale_popover
            || self.show_sub_style_modal
            || self.show_web_stream_modal
            || self.context_menu_open
            || egui::Popup::is_any_open(ctx)
            || self.last_mouse_move.elapsed() < Duration::from_millis(2600);

        if has_video && self.is_fullscreen && !hud_visible {
            ctx.set_cursor_icon(CursorIcon::None);
        }

        let mut ctx_menu_was_open = false;

        egui::CentralPanel::default()
            .frame(Frame::new().fill(Color32::BLACK).inner_margin(Margin::ZERO))
            .show(root, |ui| {
                let canvas_rect = ui.available_rect_before_wrap();

                if has_video {
                    // 1) Zero-copy OpenGL FBO video surface
                    if let Some(mpv) = &self.mpv {
                        let shared = mpv.shared();
                        let cb = eframe::egui_glow::CallbackFn::new(move |info, painter| {
                            shared.render_into_egui(&info, painter.gl());
                        });
                        ui.painter().add(egui::PaintCallback {
                            rect: canvas_rect,
                            callback: Arc::new(cb),
                        });
                    }

                    // 2) Canvas click (play/pause), double-click (fullscreen), & right-click context menu
                    let click_rect = if hud_visible {
                        let top_cut = if self.is_fullscreen { 48.0 } else { 0.0 };
                        Rect::from_min_max(
                            pos2(canvas_rect.left(), (canvas_rect.top() + top_cut).min(canvas_rect.bottom())),
                            pos2(canvas_rect.right(), (canvas_rect.bottom() - 104.0).max(canvas_rect.top())),
                        )
                    } else {
                        canvas_rect
                    };
                    let canvas_resp = ui.interact(
                        click_rect,
                        ui.scope_id().with("local_video_canvas"),
                        Sense::click(),
                    );
                    if canvas_resp.double_clicked() {
                        // First click of a double-click toggled pause; toggle it back so fullscreen preserves state
                        if let Some(mpv) = &self.mpv {
                            mpv.toggle_pause();
                        }
                        self.toggle_fullscreen(ctx);
                    } else if canvas_resp.clicked() {
                        if let Some(mpv) = &self.mpv {
                            mpv.toggle_pause();
                        }
                        self.last_mouse_move = Instant::now();
                    }

                    // Mouse wheel over video canvas: Volume ±5% (or Ctrl/Shift + Wheel = Seek ±5s)
                    if canvas_resp.hovered()
                        && !self.context_menu_open
                        && !self.show_sub_style_modal
                        && !self.show_web_stream_modal
                        && !self.show_sync_popover
                        && !self.show_color_popover
                        && !self.show_upscale_popover
                        && !egui::Popup::is_any_open(ctx)
                    {
                        let (scroll_y, seek_mod) = ctx.input(|i| {
                            let wheel: f32 = i
                                .events
                                .iter()
                                .filter_map(|ev| match ev {
                                    egui::Event::MouseWheel { delta, .. } => Some(delta.y),
                                    _ => None,
                                })
                                .sum();
                            (wheel, i.modifiers.ctrl || i.modifiers.shift)
                        });
                        if scroll_y.abs() > 0.05 {
                            let dir = if scroll_y > 0.0 { 1.0 } else { -1.0 };
                            if seek_mod {
                                if let Some(mpv) = &self.mpv {
                                    mpv.seek_relative(dir * 5.0);
                                }
                                self.show_osd_toast(format!("{:+.0}s", dir * 5.0));
                            } else if let Some(mpv) = &mut self.mpv {
                                let next = (mpv.volume + dir * 5.0).clamp(0.0, 150.0);
                                mpv.set_volume(next);
                                if mpv.muted && next > 0.0 {
                                    mpv.set_muted(false);
                                }
                                self.prefs.local_volume = next;
                                self.save_prefs();
                                self.show_osd_toast(format!("Volume {:.0}%", next));
                            }
                        }
                    }

                    // Right-click Context Menu (Audio, Subtitles, Video/Aspect, Speed, Sync, Handoff)
                    let mut cm_open_video = false;
                    let mut cm_prev_ep = false;
                    let mut cm_next_ep = false;
                    let mut cm_pick_srt = false;
                    let mut cm_open_sub_style = false;
                    let mut cm_toggle_fs = false;
                    let mut cm_toggle_pin = false;
                    let mut cm_screenshot = false;
                    let mut cm_throw_tv = false;
                    let mut cm_stop = false;
                    let mut cm_save_prefs = false;
                    let mut cm_sub_changed: Option<SubSelection> = None;
                    let mut cm_audio_changed: Option<usize> = None;
                    let mut cm_seek_chapter: Option<(f64, String)> = None;
                    let mut cm_skip_intro = false;
                    let mut cm_open_recent: Option<PathBuf> = None;

                    let chapters_list: Vec<crate::ffmpeg::VideoChapter> = self
                        .current_media
                        .as_ref()
                        .map(|m| m.chapters.clone())
                        .unwrap_or_default();
                    let recent_list: Vec<String> = self.prefs.recent_files.clone();

                    let audio_list: Vec<AudioTrack> = self
                        .current_media
                        .as_ref()
                        .map(|m| m.audio_tracks.clone())
                        .unwrap_or_default();
                    let embedded_list: Vec<EmbeddedSubtitle> = self
                        .current_media
                        .as_ref()
                        .map(|m| m.embedded_subtitles.clone())
                        .unwrap_or_default();
                    let ext_sub_label = self.external_subtitle.as_ref().map(|sub| {
                        let fname = sub.original_path.file_name().unwrap_or_default().to_string_lossy();
                        format!("[SRT] {fname}")
                    });
                    let vid_title = self
                        .mpv
                        .as_ref()
                        .and_then(|m| m.loaded_path.as_ref())
                        .and_then(|p| p.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();

                    canvas_resp.context_menu(|ui| {
                        ctx_menu_was_open = true;
                        ui.set_min_width(210.0);

                        if !vid_title.is_empty() {
                            ui.label(RichText::new(&vid_title).small().strong().color(p.accent));
                            ui.separator();
                        }

                        // Play / Pause & Stop
                        let pp_lbl = if is_paused {
                            format!("▶  {}  (Space)", s.tip_play)
                        } else {
                            format!("⏸  {}  (Space)", s.tip_pause)
                        };
                        if ui.button(pp_lbl).clicked() {
                            if let Some(mpv) = &self.mpv {
                                mpv.toggle_pause();
                            }
                            ui.close();
                        }
                        if ui.button(format!("⏹  {}", s.tip_stop)).clicked() {
                            cm_stop = true;
                            ui.close();
                        }
                        if ui.button(s.local_open_file).clicked() {
                            cm_open_video = true;
                            ui.close();
                        }
                        if ui.button(format!("⏮  {}", s.ctx_prev_episode)).clicked() {
                            cm_prev_ep = true;
                            ui.close();
                        }
                        if ui.button(format!("⏭  {}", s.ctx_next_episode)).clicked() {
                            cm_next_ep = true;
                            ui.close();
                        }
                        if ui.button(format!("⏭  {}", s.skip_intro_btn)).clicked() {
                            cm_skip_intro = true;
                            ui.close();
                        }
                        if chapters_list.len() > 1 {
                            ui.menu_button(format!("{} ({})", s.chapters_btn, chapters_list.len()), |ui| {
                                ui.set_min_width(220.0);
                                ScrollArea::vertical()
                                    .id_salt("ctx_chapters_scroll")
                                    .max_height(260.0)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        let cur_t = self.current_pos_sec;
                                        for ch in &chapters_list {
                                            let active = cur_t + 0.25 >= ch.start_sec
                                                && (ch.end_sec <= ch.start_sec || cur_t < ch.end_sec);
                                            let mark = if active { "✓ " } else { "   " };
                                            let lbl = format!("{mark}{} · {}", format_hms(ch.start_sec), ch.title);
                                            if ui
                                                .button(RichText::new(lbl).color(if active { p.accent } else { p.text }))
                                                .clicked()
                                            {
                                                cm_seek_chapter = Some((ch.start_sec, ch.title.clone()));
                                                ui.close();
                                            }
                                        }
                                    });
                            });
                        }
                        if !recent_list.is_empty() {
                            ui.menu_button(s.recent_videos_btn, |ui| {
                                ui.set_min_width(240.0);
                                for raw in &recent_list {
                                    let path = PathBuf::from(raw);
                                    let fname = path.file_name().unwrap_or_default().to_string_lossy();
                                    let resume_tag = self
                                        .prefs
                                        .get_resume_position(&path)
                                        .map(|t| format!(" [{}]", format_hms(t)))
                                        .unwrap_or_default();
                                    if ui.button(format!("{fname}{resume_tag}")).clicked() {
                                        cm_open_recent = Some(path);
                                        ui.close();
                                    }
                                }
                            });
                        }

                        ui.separator();

                        // Audio Track + Night Mode + Mute + Audio Sync
                        ui.menu_button(s.ctx_audio_track, |ui| {
                            ui.set_min_width(210.0);
                            if audio_list.is_empty() {
                                ui.label(RichText::new(s.ctx_no_extra_audio).small().color(p.muted));
                            } else {
                                for (idx, tr) in audio_list.iter().enumerate() {
                                    let active = idx == self.selected_audio;
                                    let mark = if active { "✓ " } else { "   " };
                                    if ui
                                        .button(
                                            RichText::new(format!("{mark}{}", tr.display_label()))
                                                .color(if active { p.accent } else { p.text }),
                                        )
                                        .clicked()
                                    {
                                        cm_audio_changed = Some(idx);
                                        ui.close();
                                    }
                                }
                            }
                            ui.separator();
                            if let Some(mpv) = &mut self.mpv {
                                ui.menu_button(s.ctx_speaker_mix, |ui| {
                                    ui.set_min_width(235.0);
                                    if mpv.snapshot.audio_src_channels > 0 && mpv.snapshot.audio_out_channels > 0 {
                                        ui.label(
                                            RichText::new(format!(
                                                "{} → {}",
                                                format_ch_layout(mpv.snapshot.audio_src_channels),
                                                format_ch_layout(mpv.snapshot.audio_out_channels),
                                            ))
                                            .small()
                                            .monospace()
                                            .color(p.accent),
                                        );
                                        ui.separator();
                                    }
                                    let presets = [
                                        (AudioMixMode::Auto, s.mix_auto),
                                        (AudioMixMode::StereoDialogue, s.mix_stereo_dialogue),
                                        (AudioMixMode::StereoFlat, s.mix_stereo_flat),
                                    ];
                                    for (mode_val, lbl) in presets {
                                        let active = mpv.audio_mix == mode_val;
                                        if ui
                                            .button(
                                                RichText::new(format!("{}{lbl}", if active { "✓ " } else { "   " }))
                                                    .color(if active { p.accent } else { p.text }),
                                            )
                                            .clicked()
                                        {
                                            mpv.set_audio_mix(mode_val);
                                            self.prefs.local_audio_mix = mode_val;
                                            cm_save_prefs = true;
                                            self.osd_toast = Some((lbl.to_string(), Instant::now()));
                                            ui.close();
                                        }
                                    }
                                });
                                let night_mark = if mpv.night_mode { "✓ " } else { "   " };
                                if ui.button(format!("{night_mark}{}", s.ctx_night_mode)).clicked() {
                                    let next = !mpv.night_mode;
                                    mpv.set_night_mode(next);
                                    self.prefs.local_night_mode = next;
                                    cm_save_prefs = true;
                                    self.osd_toast = Some((
                                        if next { "Night Mode ON".into() } else { "Night Mode OFF".into() },
                                        Instant::now(),
                                    ));
                                    ui.close();
                                }
                                let mute_mark = if mpv.muted { "✓ " } else { "   " };
                                if ui.button(format!("{mute_mark}{}", s.ctx_mute)).clicked() {
                                    let next = !mpv.muted;
                                    mpv.set_muted(next);
                                    self.osd_toast = Some((
                                        if next { "Muted".into() } else { "Unmuted".into() },
                                        Instant::now(),
                                    ));
                                    ui.close();
                                }
                                ui.separator();
                                ui.label(
                                    RichText::new(format!("{} {:+} ms", s.local_audio_delay, mpv.audio_delay_ms))
                                        .small()
                                        .color(p.muted),
                                );
                                ui.horizontal(|ui| {
                                    if ui.small_button("-50 ms").clicked() {
                                        let v = mpv.audio_delay_ms - 50;
                                        mpv.set_audio_delay_ms(v);
                                    }
                                    if ui.small_button("+50 ms").clicked() {
                                        let v = mpv.audio_delay_ms + 50;
                                        mpv.set_audio_delay_ms(v);
                                    }
                                    if ui.small_button(s.ctx_sync_reset).clicked() {
                                        mpv.set_audio_delay_ms(0);
                                    }
                                });
                            }
                        });

                        // Subtitles + Load .srt + Live Subtitle Style + Sub Sync
                        ui.menu_button(s.ctx_subtitles, |ui| {
                            ui.set_min_width(240.0);
                            ScrollArea::vertical()
                                .id_salt("ctx_sub_scroll")
                                .max_height(280.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    let off_active = self.sub_selection == SubSelection::None;
                                    if ui
                                        .button(
                                            RichText::new(format!("{}{}", if off_active { "✓ " } else { "   " }, s.subs_off))
                                                .color(if off_active { p.accent } else { p.text }),
                                        )
                                        .clicked()
                                    {
                                        cm_sub_changed = Some(SubSelection::None);
                                        ui.close();
                                    }
                                    if let Some(lbl) = &ext_sub_label {
                                        let active = self.sub_selection == SubSelection::External;
                                        if ui
                                            .button(
                                                RichText::new(format!("{}{lbl}", if active { "✓ " } else { "   " }))
                                                    .color(if active { p.accent } else { p.text }),
                                            )
                                            .clicked()
                                        {
                                            cm_sub_changed = Some(SubSelection::External);
                                            ui.close();
                                        }
                                    }
                                    for (idx, sub) in embedded_list.iter().enumerate() {
                                        let active = self.sub_selection == SubSelection::Embedded(idx);
                                        if ui
                                            .button(
                                                RichText::new(format!(
                                                    "{}{}",
                                                    if active { "✓ " } else { "   " },
                                                    sub.display_label()
                                                ))
                                                .color(if active { p.accent } else { p.text }),
                                            )
                                            .clicked()
                                        {
                                            cm_sub_changed = Some(SubSelection::Embedded(idx));
                                            ui.close();
                                        }
                                    }
                                });
                            ui.separator();
                            if ui.button(s.ctx_load_sub).clicked() {
                                cm_pick_srt = true;
                                ui.close();
                            }
                            if ui.button(s.sub_style_btn).clicked() {
                                cm_open_sub_style = true;
                                ui.close();
                            }
                            if let Some(mpv) = &mut self.mpv {
                                ui.separator();
                                ui.label(
                                    RichText::new(format!("{} {:+} ms", s.local_sub_delay, mpv.sub_delay_ms))
                                        .small()
                                        .color(p.muted),
                                );
                                ui.horizontal(|ui| {
                                    if ui.small_button("-100 ms").clicked() {
                                        let v = mpv.sub_delay_ms - 100;
                                        mpv.set_sub_delay_ms(v);
                                    }
                                    if ui.small_button("+100 ms").clicked() {
                                        let v = mpv.sub_delay_ms + 100;
                                        mpv.set_sub_delay_ms(v);
                                    }
                                    if ui.small_button(s.ctx_sync_reset).clicked() {
                                        mpv.set_sub_delay_ms(0);
                                    }
                                });
                            }
                        });

                        // Video & Display (Upscale Studio, Color & HDR, Aspect Ratio, GPU hwdec, Deinterlace, Screenshot)
                        ui.menu_button(s.ctx_video, |ui| {
                            ui.set_min_width(220.0);
                            if ui
                                .button(RichText::new(s.ctx_upscale_studio).strong().color(p.accent))
                                .clicked()
                            {
                                self.show_upscale_popover = true;
                                self.show_color_popover = false;
                                self.show_sync_popover = false;
                                ui.close();
                            }
                            if ui
                                .button(RichText::new(s.ctx_color_studio).strong().color(p.accent))
                                .clicked()
                            {
                                self.show_color_popover = true;
                                self.show_upscale_popover = false;
                                self.show_sync_popover = false;
                                ui.close();
                            }
                            if let Some(mpv) = &mut self.mpv {
                                ui.menu_button(s.ctx_hdr_tonemap, |ui| {
                                    for &tm in HdrToneMapping::ALL {
                                        let active = self.prefs.local_color.tone_mapping == tm;
                                        if ui
                                            .button(
                                                RichText::new(format!(
                                                    "{}{}",
                                                    if active { "✓ " } else { "   " },
                                                    tm.label()
                                                ))
                                                .color(if active { p.accent } else { p.text }),
                                            )
                                            .clicked()
                                        {
                                            self.prefs.local_color.tone_mapping = tm;
                                            mpv.apply_color_settings(&self.prefs.local_color);
                                            cm_save_prefs = true;
                                            self.osd_toast = Some((format!("HDR: {}", tm.label()), Instant::now()));
                                            ui.close();
                                        }
                                    }
                                });
                                ui.separator();
                                ui.menu_button(s.ctx_aspect, |ui| {
                                    let presets = [
                                        ("-1", s.ctx_aspect_auto),
                                        ("16:9", "16:9"),
                                        ("21:9", "21:9 (CinemaScope)"),
                                        ("4:3", "4:3"),
                                    ];
                                    for (val, lbl) in presets {
                                        let active = mpv.aspect_override == val;
                                        if ui
                                            .button(
                                                RichText::new(format!("{}{lbl}", if active { "✓ " } else { "   " }))
                                                    .color(if active { p.accent } else { p.text }),
                                            )
                                            .clicked()
                                        {
                                            mpv.set_aspect_override(val);
                                            self.osd_toast = Some((format!("Aspect: {lbl}"), Instant::now()));
                                            ui.close();
                                        }
                                    }
                                });
                                ui.separator();
                                let hw_mark = if mpv.hwdec_enabled { "✓ " } else { "   " };
                                if ui.button(format!("{hw_mark}{}", s.ctx_hwdec)).clicked() {
                                    let next = !mpv.hwdec_enabled;
                                    mpv.set_hwdec_enabled(next);
                                    self.osd_toast = Some((
                                        if next { "GPU Decode ON".into() } else { "Software Decode".into() },
                                        Instant::now(),
                                    ));
                                    ui.close();
                                }
                                let di_mark = if mpv.deinterlace { "✓ " } else { "   " };
                                if ui.button(format!("{di_mark}{}", s.ctx_deinterlace)).clicked() {
                                    let next = !mpv.deinterlace;
                                    mpv.set_deinterlace(next);
                                    self.osd_toast = Some((
                                        if next { "Deinterlace ON".into() } else { "Deinterlace OFF".into() },
                                        Instant::now(),
                                    ));
                                    ui.close();
                                }
                            }
                            ui.separator();
                            if ui.button(format!("{}  (S)", s.ctx_screenshot)).clicked() {
                                cm_screenshot = true;
                                ui.close();
                            }
                        });

                        // Playback Speed
                        ui.menu_button(s.ctx_speed, |ui| {
                            if let Some(mpv) = &mut self.mpv {
                                for spd in [0.5_f64, 0.75, 1.0, 1.25, 1.5, 2.0, 2.5] {
                                    let active = (mpv.speed - spd).abs() < 0.02;
                                    let lbl = format!("{spd:.2}×")
                                        .replace(".00×", "×")
                                        .replace("0×", "×");
                                    if ui
                                        .button(
                                            RichText::new(format!("{}{lbl}", if active { "✓ " } else { "   " }))
                                                .color(if active { p.accent } else { p.text }),
                                        )
                                        .clicked()
                                    {
                                        mpv.set_speed(spd);
                                        self.osd_toast = Some((format!("Speed {lbl}"), Instant::now()));
                                        ui.close();
                                    }
                                }
                            }
                        });

                        ui.separator();

                        // Fullscreen, Always-on-Top, Throw to TV
                        let fs_lbl = if self.is_fullscreen {
                            format!("{}  (F / Esc)", s.ctx_exit_fullscreen)
                        } else {
                            format!("{}  (F)", s.ctx_fullscreen)
                        };
                        if ui.button(fs_lbl).clicked() {
                            cm_toggle_fs = true;
                            ui.close();
                        }
                        let pin_mark = if self.always_on_top { "✓ " } else { "   " };
                        if ui.button(format!("{pin_mark}{}  (T)", s.ctx_always_on_top)).clicked() {
                            cm_toggle_pin = true;
                            ui.close();
                        }

                        ui.separator();
                        if ui
                            .button(RichText::new(format!("↪  {}", s.handoff_throw_tv)).strong().color(p.accent))
                            .clicked()
                        {
                            cm_throw_tv = true;
                            ui.close();
                        }
                    });

                    if cm_save_prefs {
                        self.save_prefs();
                    }
                    if cm_stop {
                        self.save_local_resume_position();
                        if let Some(mpv) = &mut self.mpv {
                            mpv.stop();
                        }
                        self.current_pos_sec = 0.0;
                    }
                    if let Some(new_a) = cm_audio_changed {
                        self.selected_audio = new_a;
                        if let Some(mpv) = &self.mpv {
                            mpv.set_audio_track(new_a);
                        }
                        if let Some(tr) = audio_list.get(new_a) {
                            self.show_osd_toast(format!("Audio: {}", tr.display_label()));
                        }
                    }
                    if let Some(new_sub) = cm_sub_changed {
                        self.sub_selection = new_sub;
                        self.sync_local_subtitle_selection();
                        let lbl = match new_sub {
                            SubSelection::None => s.subs_off.to_string(),
                            SubSelection::External => ext_sub_label.unwrap_or_else(|| "SRT".to_string()),
                            SubSelection::Embedded(idx) => embedded_list
                                .get(idx)
                                .map(|sub| sub.display_label())
                                .unwrap_or_else(|| "Sub".to_string()),
                        };
                        self.show_osd_toast(lbl);
                    }
                    if cm_open_video
                        && let Some(path) = rfd::FileDialog::new()
                            .set_title(s.pick_video_title)
                            .add_filter("Video", VIDEO_EXTS)
                            .pick_file()
                    {
                        self.load_video_file(path);
                    }
                    if cm_prev_ep {
                        self.load_adjacent_video(-1);
                    }
                    if cm_next_ep {
                        self.load_adjacent_video(1);
                    }
                    if cm_skip_intro {
                        self.skip_intro_or_next_chapter();
                    }
                    if let Some((ch_sec, ch_title)) = cm_seek_chapter {
                        if let Some(mpv) = &self.mpv {
                            mpv.seek_absolute(ch_sec);
                        }
                        self.current_pos_sec = ch_sec;
                        self.show_osd_toast(format!("{} · {ch_title}", format_hms(ch_sec)));
                    }
                    if let Some(rec_path) = cm_open_recent {
                        self.load_video_file(rec_path);
                    }
                    if cm_pick_srt {
                        let mut dlg = rfd::FileDialog::new()
                            .set_title(s.pick_srt_title)
                            .add_filter("SubRip", &["srt"]);
                        if let Some(dir) = self.current_media.as_ref().and_then(|m| m.path.parent()) {
                            dlg = dlg.set_directory(dir);
                        }
                        if let Some(path) = dlg.pick_file() {
                            self.load_subtitle_file(path);
                        }
                    }
                    if cm_open_sub_style {
                        self.show_sub_style_modal = true;
                    }
                    if cm_screenshot {
                        self.take_local_screenshot();
                    }
                    if cm_toggle_pin {
                        self.toggle_always_on_top(ctx);
                    }
                    if cm_toggle_fs {
                        self.toggle_fullscreen(ctx);
                    }
                    if cm_throw_tv {
                        self.throw_to_tv(ctx);
                    }
                } else {
                    // Empty Theater Dropzone (no video loaded yet, or libmpv not yet installed)
                    let drop_resp = ui.interact(
                        canvas_rect,
                        ui.scope_id().with("local_empty_dropzone"),
                        Sense::click(),
                    );
                    let mut empty_open = false;
                    let mut empty_fs = false;
                    let mut empty_pin = false;
                    let mut empty_tv = false;
                    drop_resp.context_menu(|ui| {
                        ctx_menu_was_open = true;
                        ui.set_min_width(180.0);
                        if ui.button(s.local_open_file).clicked() {
                            empty_open = true;
                            ui.close();
                        }
                        ui.separator();
                        let fs_lbl = if self.is_fullscreen { s.ctx_exit_fullscreen } else { s.ctx_fullscreen };
                        if ui.button(fs_lbl).clicked() {
                            empty_fs = true;
                            ui.close();
                        }
                        let pin_mark = if self.always_on_top { "✓ " } else { "   " };
                        if ui.button(format!("{pin_mark}{}", s.ctx_always_on_top)).clicked() {
                            empty_pin = true;
                            ui.close();
                        }
                        ui.separator();
                        if ui.button(s.mode_smart_tv).clicked() {
                            empty_tv = true;
                            ui.close();
                        }
                    });
                    if empty_open
                        && let Some(path) = rfd::FileDialog::new()
                            .set_title(s.pick_video_title)
                            .add_filter("Video", VIDEO_EXTS)
                            .pick_file()
                    {
                        self.load_video_file(path);
                    }
                    if empty_fs {
                        self.toggle_fullscreen(ctx);
                    }
                    if empty_pin {
                        self.toggle_always_on_top(ctx);
                    }
                    if empty_tv {
                        self.switch_to_smart_tv(ctx);
                    }

                    ui.scope_builder(egui::UiBuilder::new().max_rect(canvas_rect), |ui| {
                        ui.centered_and_justified(|ui| {
                            Frame::new()
                                .fill(Color32::from_rgba_unmultiplied(p.panel.r(), p.panel.g(), p.panel.b(), 235))
                                .stroke(Stroke::new(1.2, p.border_strong))
                                .corner_radius(CornerRadius::same(14))
                                .inner_margin(Margin::symmetric(34, 28))
                                .show(ui, |ui| {
                                    ui.set_max_width(520.0);
                                    ui.vertical_centered(|ui| {
                                        let (ic_r, _) = ui.allocate_exact_size(vec2(44.0, 44.0), Sense::hover());
                                        icons::draw(ui.painter(), ic_r, Icon::Monitor, p.accent);
                                        ui.add_space(10.0);
                                        ui.label(RichText::new(s.local_drop_title).size(20.0).strong().color(p.text));
                                        ui.add_space(6.0);
                                        ui.label(RichText::new(s.local_drop_hint).size(12.5).color(p.text_secondary));
                                        ui.add_space(16.0);

                                        ui.horizontal(|ui| {
                                            ui.add_space(24.0);
                                            if self.mpv_lib_path.is_none() {
                                                let install_btn = egui::Button::new(
                                                    RichText::new(s.mpv_missing_btn)
                                                        .strong()
                                                        .size(13.0)
                                                        .color(p.on_accent()),
                                                )
                                                .fill(p.accent)
                                                .stroke(Stroke::new(1.0, p.accent))
                                                .corner_radius(CornerRadius::same(8))
                                                .min_size(vec2(210.0, 36.0));
                                                if ui.add(install_btn).clicked() {
                                                    self.open_mpv_confirm_modal();
                                                }
                                            } else {
                                                let open_btn = egui::Button::new(
                                                    RichText::new(s.local_open_file)
                                                        .strong()
                                                        .size(13.0)
                                                        .color(p.on_accent()),
                                                )
                                                .fill(p.accent)
                                                .stroke(Stroke::new(1.0, p.accent))
                                                .corner_radius(CornerRadius::same(8))
                                                .min_size(vec2(160.0, 36.0));
                                                if ui.add(open_btn).clicked()
                                                    && let Some(path) = rfd::FileDialog::new()
                                                        .set_title(s.pick_video_title)
                                                        .add_filter("Video", VIDEO_EXTS)
                                                        .pick_file()
                                                {
                                                    self.load_video_file(path);
                                                }
                                                ui.add_space(6.0);
                                                let web_local_btn = egui::Button::new(
                                                    RichText::new(s.web_stream_btn)
                                                        .size(12.5)
                                                        .color(p.accent),
                                                )
                                                .fill(p.surface)
                                                .stroke(Stroke::new(1.0, p.border_strong))
                                                .corner_radius(CornerRadius::same(8))
                                                .min_size(vec2(160.0, 32.0));
                                                if ui.add(web_local_btn).clicked() {
                                                    self.show_web_stream_modal = true;
                                                    self.web_stream_notice = None;
                                                }

                                                if let Some(media) = &self.current_media {
                                                    let fname = media.display_name();
                                                    let play_btn = egui::Button::new(
                                                        RichText::new(format!("▶ {fname}"))
                                                            .size(12.5)
                                                            .color(p.text),
                                                    )
                                                    .fill(p.surface)
                                                    .stroke(Stroke::new(1.0, p.border_strong))
                                                    .corner_radius(CornerRadius::same(8))
                                                    .min_size(vec2(180.0, 36.0));
                                                    if ui.add(play_btn).clicked() {
                                                        self.play_current_media_locally(None);
                                                    }
                                                }
                                            }
                                        });

                                        ui.add_space(14.0);
                                        if self.mpv_lib_path.is_some() {
                                            Self::pill(ui, s.mpv_ready, p.accent, p.accent_subtle, p.selected_border);
                                        }
                                        ui.add_space(8.0);
                                        ui.label(
                                            RichText::new(s.local_shortcuts_hint)
                                                .monospace()
                                                .size(10.5)
                                                .color(p.muted),
                                        );
                                    });
                                });
                        });
                    });
                }

                // 3) Brief translucent OSD toast (top-center)
                if let Some((msg, at)) = &self.osd_toast {
                    if at.elapsed() < Duration::from_millis(1500) {
                        let toast_rect = Rect::from_center_size(
                            pos2(canvas_rect.center().x, canvas_rect.top() + if self.is_fullscreen { 66.0 } else { 32.0 }),
                            vec2(260.0, 30.0),
                        );
                        let painter = ctx.layer_painter(egui::LayerId::new(
                            egui::Order::Foreground,
                            egui::Id::unique("local_osd_toast"),
                        ));
                        let galley = painter.layout_no_wrap(
                            msg.clone(),
                            FontId::proportional(13.0),
                            Color32::WHITE,
                        );
                        let pill_w = (galley.size().x + 28.0).max(90.0);
                        let bg_rect = Rect::from_center_size(toast_rect.center(), vec2(pill_w, 30.0));
                        painter.rect(
                            bg_rect,
                            CornerRadius::same(15),
                            Color32::from_rgba_unmultiplied(16, 15, 14, 215),
                            Stroke::new(1.0, p.accent),
                            StrokeKind::Inside,
                        );
                        painter.galley(
                            pos2(bg_rect.center().x - galley.size().x * 0.5, bg_rect.center().y - galley.size().y * 0.5),
                            galley,
                            Color32::WHITE,
                        );
                        ctx.request_repaint_after(Duration::from_millis(120));
                    } else {
                        self.osd_toast = None;
                    }
                }

                // 4) Floating Top Bar (in Fullscreen when HUD visible, or subtle telemetry bar in windowed mode)
                let mut any_hud_hovered = false;
                if has_video && hud_visible {
                    let top_h = if self.is_fullscreen { 44.0 } else { 32.0 };
                    let top_rect = Rect::from_min_size(
                        canvas_rect.min,
                        vec2(canvas_rect.width(), top_h),
                    );
                    let mut top_exit_fs = false;
                    let mut top_open_file = false;
                    let top_area = egui::Area::new(egui::Id::unique("local_hud_top"))
                        .order(egui::Order::Foreground)
                        .fixed_pos(top_rect.min)
                        .show(ctx, |ui| {
                            Frame::new()
                                .fill(Color32::from_rgba_unmultiplied(14, 13, 12, 195))
                                .inner_margin(Margin::symmetric(14, 6))
                                .show(ui, |ui| {
                                    ui.set_min_width(canvas_rect.width() - 28.0);
                                    ui.set_max_width(canvas_rect.width() - 28.0);
                                    ui.horizontal(|ui| {
                                        let title = self
                                            .mpv
                                            .as_ref()
                                            .and_then(|m| m.loaded_path.as_ref())
                                            .and_then(|p| p.file_name())
                                            .map(|n| n.to_string_lossy().into_owned())
                                            .unwrap_or_default();
                                        ui.label(RichText::new(title).strong().size(13.0).color(Color32::WHITE));

                                        if let Some(mpv) = &self.mpv {
                                            let snap = &mpv.snapshot;
                                            let hw = if snap.hwdec_current.is_empty() || snap.hwdec_current == "no" {
                                                "SW".to_string()
                                            } else {
                                                snap.hwdec_current.to_uppercase()
                                            };
                                            let fps_s = if snap.fps > 1.0 {
                                                format!("{:.1} fps", snap.fps)
                                            } else {
                                                "—".to_string()
                                            };
                                            let hdr_tag = if snap.primaries.contains("2020") {
                                                " · HDR"
                                            } else {
                                                ""
                                            };
                                            let ch_tag = if snap.audio_src_channels > 2 && snap.audio_out_channels == 2 {
                                                format!(
                                                    " · {}→2.0{}",
                                                    format_ch_layout(snap.audio_src_channels),
                                                    if mpv.audio_mix == AudioMixMode::StereoDialogue { "+" } else { "" }
                                                )
                                            } else {
                                                String::new()
                                            };
                                            let drop_tag = if snap.dropped_frames > 0 {
                                                format!(" · drop {}", snap.dropped_frames)
                                            } else {
                                                String::new()
                                            };
                                            let tele = format!("{hw} · {fps_s}{hdr_tag}{ch_tag}{drop_tag}");
                                            Self::pill(
                                                ui,
                                                &tele,
                                                p.accent,
                                                Color32::from_rgba_unmultiplied(p.accent.r(), p.accent.g(), p.accent.b(), 28),
                                                p.selected_border,
                                            );
                                        }

                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if self.is_fullscreen
                                                && icons::icon_button(
                                                    ui,
                                                    Icon::ExitFullscreen,
                                                    s.tip_exit_fullscreen,
                                                    26.0,
                                                    Color32::WHITE,
                                                    Color32::from_rgba_unmultiplied(36, 33, 30, 210),
                                                    p.hover,
                                                    p.border_strong,
                                                )
                                                .clicked()
                                            {
                                                top_exit_fs = true;
                                            }
                                            if icons::icon_button(
                                                ui,
                                                Icon::Folder,
                                                s.local_open_file,
                                                26.0,
                                                Color32::WHITE,
                                                Color32::from_rgba_unmultiplied(36, 33, 30, 210),
                                                p.hover,
                                                p.border_strong,
                                            )
                                            .clicked()
                                            {
                                                top_open_file = true;
                                            }
                                        });
                                    });
                                });
                        });
                    if top_area.response.hovered() {
                        any_hud_hovered = true;
                    }
                    if top_exit_fs {
                        self.set_fullscreen(ctx, false);
                    }
                    if top_open_file
                        && let Some(path) = rfd::FileDialog::new()
                            .set_title(s.pick_video_title)
                            .add_filter("Video", VIDEO_EXTS)
                            .pick_file()
                    {
                        self.load_video_file(path);
                    }

                    // 5) Floating Sync Popover (above bottom HUD)
                    if self.show_sync_popover {
                        let sync_pos = pos2(
                            (canvas_rect.right() - 320.0).max(canvas_rect.left() + 12.0),
                            (canvas_rect.bottom() - 196.0).max(canvas_rect.top() + 52.0),
                        );
                        let sync_area = egui::Area::new(egui::Id::unique("local_sync_popover"))
                            .order(egui::Order::Foreground)
                            .fixed_pos(sync_pos)
                            .show(ctx, |ui| {
                                Frame::new()
                                    .fill(Color32::from_rgba_unmultiplied(20, 18, 16, 240))
                                    .stroke(Stroke::new(1.0, p.accent))
                                    .corner_radius(CornerRadius::same(10))
                                    .inner_margin(Margin::symmetric(12, 10))
                                    .show(ui, |ui| {
                                        ui.set_min_width(280.0);
                                        if let Some(mpv) = &mut self.mpv {
                                            ui.horizontal(|ui| {
                                                ui.label(RichText::new(s.local_audio_delay).small().color(Color32::WHITE));
                                                if ui.small_button("-50").clicked() {
                                                    let v = mpv.audio_delay_ms - 50;
                                                    mpv.set_audio_delay_ms(v);
                                                }
                                                ui.label(
                                                    RichText::new(format!("{:+} ms", mpv.audio_delay_ms))
                                                        .monospace()
                                                        .strong()
                                                        .color(p.accent),
                                                );
                                                if ui.small_button("+50").clicked() {
                                                    let v = mpv.audio_delay_ms + 50;
                                                    mpv.set_audio_delay_ms(v);
                                                }
                                                if ui.small_button("0").clicked() {
                                                    mpv.set_audio_delay_ms(0);
                                                }
                                            });
                                            ui.add_space(4.0);
                                            ui.horizontal(|ui| {
                                                ui.label(RichText::new(s.local_sub_delay).small().color(Color32::WHITE));
                                                if ui.small_button("-100").clicked() {
                                                    let v = mpv.sub_delay_ms - 100;
                                                    mpv.set_sub_delay_ms(v);
                                                }
                                                ui.label(
                                                    RichText::new(format!("{:+} ms", mpv.sub_delay_ms))
                                                        .monospace()
                                                        .strong()
                                                        .color(p.accent),
                                                );
                                                if ui.small_button("+100").clicked() {
                                                    let v = mpv.sub_delay_ms + 100;
                                                    mpv.set_sub_delay_ms(v);
                                                }
                                                if ui.small_button("0").clicked() {
                                                    mpv.set_sub_delay_ms(0);
                                                }
                                            });
                                        }
                                    });
                            });
                        if sync_area.response.hovered() {
                            any_hud_hovered = true;
                        }
                    }

                    // 5b) Floating Color & HDR Studio Popover (live GPU shaders, above bottom HUD)
                    if self.show_color_popover {
                        let panel_w = 344.0;
                        let panel_h_est = 440.0;
                        let color_pos = pos2(
                            (canvas_rect.right() - panel_w - 14.0).max(canvas_rect.left() + 12.0),
                            (canvas_rect.bottom() - panel_h_est - 104.0).max(canvas_rect.top() + 48.0),
                        );
                        let src_is_hdr = self
                            .mpv
                            .as_ref()
                            .map(|m| m.snapshot.primaries.contains("2020"))
                            .unwrap_or(false);
                        let mut color_changed = false;
                        let mut close_color = false;
                        let mut toast_msg: Option<String> = None;

                        let color_area = egui::Area::new(egui::Id::unique("local_color_popover"))
                            .order(egui::Order::Foreground)
                            .fixed_pos(color_pos)
                            .show(ctx, |ui| {
                                Frame::new()
                                    .fill(Color32::from_rgba_unmultiplied(18, 16, 15, 238))
                                    .stroke(Stroke::new(1.0, p.accent))
                                    .corner_radius(CornerRadius::same(10))
                                    .inner_margin(Margin::symmetric(12, 10))
                                    .show(ui, |ui| {
                                        ui.set_min_width(panel_w - 24.0);
                                        ui.set_max_width(panel_w - 24.0);
                                        ui.spacing_mut().slider_width = 165.0;

                                        // Title bar + source badge + close button
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new(s.color_studio_title).strong().size(13.0).color(Color32::WHITE));
                                            if src_is_hdr {
                                                Self::pill(
                                                    ui,
                                                    "HDR · BT.2020",
                                                    p.accent,
                                                    Color32::from_rgba_unmultiplied(p.accent.r(), p.accent.g(), p.accent.b(), 30),
                                                    p.selected_border,
                                                );
                                            } else {
                                                Self::pill(
                                                    ui,
                                                    "SDR",
                                                    p.text_secondary,
                                                    Color32::from_rgba_unmultiplied(45, 42, 38, 200),
                                                    p.border,
                                                );
                                            }
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                if ui.small_button("×").clicked() {
                                                    close_color = true;
                                                }
                                            });
                                        });

                                        ui.add_space(6.0);

                                        // 1-click Presets
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                                            let presets: [(&str, VideoColorSettings); 5] = [
                                                (s.color_preset_reference, VideoColorSettings::preset_reference()),
                                                (s.color_preset_oled, VideoColorSettings::preset_oled_match()),
                                                (s.color_preset_icc, VideoColorSettings::preset_wide_gamut_icc()),
                                                (s.color_preset_vivid, VideoColorSettings::preset_vivid()),
                                                (s.color_preset_night, VideoColorSettings::preset_night_cinema()),
                                            ];
                                            for (lbl, preset_val) in presets {
                                                let active = self.prefs.local_color == preset_val;
                                                let btn = egui::Button::new(
                                                    RichText::new(lbl)
                                                        .size(10.5)
                                                        .color(if active { p.on_accent() } else { Color32::WHITE }),
                                                )
                                                .fill(if active { p.accent } else { Color32::from_rgba_unmultiplied(42, 38, 34, 220) })
                                                .stroke(Stroke::new(1.0, if active { p.accent } else { p.border_strong }))
                                                .corner_radius(CornerRadius::same(5));
                                                if ui.add(btn).clicked() {
                                                    self.prefs.local_color = preset_val;
                                                    color_changed = true;
                                                    toast_msg = Some(format!("Color: {lbl}"));
                                                }
                                            }
                                        });

                                        ui.add_space(6.0);
                                        ui.separator();
                                        ui.label(RichText::new(s.color_hdr_section).small().strong().color(p.accent));
                                        ui.add_space(3.0);

                                        // Tone-mapping selector
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new(s.color_tone_mapping).small().color(Color32::from_rgb(220, 214, 204)));
                                            let mut close_tm = false;
                                            egui::ComboBox::from_id_salt("color_hdr_tonemap_cb")
                                                .selected_text(self.prefs.local_color.tone_mapping.label())
                                                .width(178.0)
                                                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                                                .show_ui(ui, |ui| {
                                                    for &tm in HdrToneMapping::ALL {
                                                        if ui
                                                            .selectable_value(
                                                                &mut self.prefs.local_color.tone_mapping,
                                                                tm,
                                                                tm.label(),
                                                            )
                                                            .clicked()
                                                        {
                                                            color_changed = true;
                                                            close_tm = true;
                                                        }
                                                    }
                                                });
                                            if close_tm {
                                                egui::Popup::close_all(ui.ctx());
                                            }
                                        });

                                        // Monitor gamut / ICC profile selector
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new(s.color_monitor_gamut).small().color(Color32::from_rgb(220, 214, 204)));
                                            let mut close_gm = false;
                                            egui::ComboBox::from_id_salt("color_monitor_gamut_cb")
                                                .selected_text(self.prefs.local_color.target_gamut.label())
                                                .width(166.0)
                                                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                                                .show_ui(ui, |ui| {
                                                    for &gm in TargetGamut::ALL {
                                                        if ui
                                                            .selectable_value(
                                                                &mut self.prefs.local_color.target_gamut,
                                                                gm,
                                                                gm.label(),
                                                            )
                                                            .clicked()
                                                        {
                                                            color_changed = true;
                                                            close_gm = true;
                                                        }
                                                    }
                                                });
                                            if close_gm {
                                                egui::Popup::close_all(ui.ctx());
                                            }
                                        });

                                        // Highlight Desaturation slider
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new(s.color_desaturate).small().color(Color32::from_rgb(220, 214, 204)));
                                            let resp = ui.add(
                                                egui::Slider::new(&mut self.prefs.local_color.desaturate, 0.0..=1.0)
                                                    .step_by(0.05)
                                                    .fixed_decimals(2),
                                            );
                                            if resp.changed() {
                                                color_changed = true;
                                            }
                                            if resp.double_clicked() {
                                                self.prefs.local_color.desaturate = 0.75;
                                                color_changed = true;
                                            }
                                        });

                                        // Target Peak Nits (0 = Auto, 100..=600)
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new(s.color_target_peak).small().color(Color32::from_rgb(220, 214, 204)));
                                            let mut peak_step = if self.prefs.local_color.target_peak == 0 {
                                                90u16
                                            } else {
                                                self.prefs.local_color.target_peak.clamp(100, 600)
                                            };
                                            let resp = ui.add(
                                                egui::Slider::new(&mut peak_step, 90..=600)
                                                    .step_by(10.0)
                                                    .custom_formatter(|v, _| {
                                                        if v < 95.0 {
                                                            "Auto".to_string()
                                                        } else {
                                                            format!("{} nits", v.round() as u16)
                                                        }
                                                    }),
                                            );
                                            if resp.changed() {
                                                self.prefs.local_color.target_peak = if peak_step < 95 { 0 } else { peak_step };
                                                color_changed = true;
                                            }
                                            if resp.double_clicked() {
                                                self.prefs.local_color.target_peak = 0;
                                                color_changed = true;
                                            }
                                        });

                                        if ui
                                            .checkbox(&mut self.prefs.local_color.hdr_compute_peak, s.color_compute_peak)
                                            .changed()
                                        {
                                            color_changed = true;
                                        }

                                        ui.add_space(4.0);
                                        ui.separator();
                                        ui.label(RichText::new(s.color_eq_section).small().strong().color(p.accent));
                                        ui.add_space(2.0);

                                        // Picture EQ Sliders (-100..=100, double-click resets to 0)
                                        let mut eq_row = |ui: &mut egui::Ui, label: &str, val: &mut i32| {
                                            ui.horizontal(|ui| {
                                                ui.allocate_ui_with_layout(
                                                    vec2(86.0, 18.0),
                                                    Layout::left_to_right(Align::Center),
                                                    |ui| {
                                                        ui.label(RichText::new(label).small().color(Color32::from_rgb(220, 214, 204)));
                                                    },
                                                );
                                                let r = ui.add(egui::Slider::new(val, -100..=100));
                                                if r.changed() {
                                                    color_changed = true;
                                                }
                                                if r.double_clicked() {
                                                    *val = 0;
                                                    color_changed = true;
                                                }
                                            });
                                        };
                                        eq_row(ui, s.color_brightness, &mut self.prefs.local_color.brightness);
                                        eq_row(ui, s.color_contrast, &mut self.prefs.local_color.contrast);
                                        eq_row(ui, s.color_saturation, &mut self.prefs.local_color.saturation);
                                        eq_row(ui, s.color_gamma, &mut self.prefs.local_color.gamma);
                                        eq_row(ui, s.color_hue, &mut self.prefs.local_color.hue);

                                        ui.horizontal(|ui| {
                                            ui.allocate_ui_with_layout(
                                                vec2(86.0, 18.0),
                                                Layout::left_to_right(Align::Center),
                                                |ui| {
                                                    ui.label(RichText::new(s.color_sharpen).small().color(Color32::from_rgb(220, 214, 204)));
                                                },
                                            );
                                            let r = ui.add(
                                                egui::Slider::new(&mut self.prefs.local_color.sharpen, 0.0..=1.5)
                                                    .step_by(0.05)
                                                    .fixed_decimals(2),
                                            );
                                            if r.changed() {
                                                color_changed = true;
                                            }
                                            if r.double_clicked() {
                                                self.prefs.local_color.sharpen = 0.0;
                                                color_changed = true;
                                            }
                                        });

                                        ui.horizontal(|ui| {
                                            if ui.checkbox(&mut self.prefs.local_color.deband, s.color_deband).changed() {
                                                color_changed = true;
                                            }
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                if ui.small_button(s.color_reset_all).clicked() {
                                                    self.prefs.local_color = VideoColorSettings::default();
                                                    color_changed = true;
                                                    toast_msg = Some("Color & HDR Reset".to_string());
                                                }
                                            });
                                        });
                                    });
                            });

                        if color_area.response.hovered() {
                            any_hud_hovered = true;
                        }
                        if let Some(ptr) = ctx.input(|i| i.pointer.hover_pos())
                            && color_area.response.rect.expand(8.0).contains(ptr)
                        {
                            any_hud_hovered = true;
                        }
                        if close_color {
                            self.show_color_popover = false;
                        }
                        if color_changed {
                            if let Some(mpv) = &self.mpv {
                                mpv.apply_color_settings(&self.prefs.local_color);
                            }
                            if self.prefs.local_upscale.is_active() || self.upscale_ab_bypass {
                                self.apply_local_upscale();
                            }
                            self.save_prefs();
                        }
                        if let Some(msg) = toast_msg {
                            self.show_osd_toast(msg);
                        }
                    }

                    // 5c) Floating GPU Upscale Studio Popover (live neural GLSL shaders & A/B compare)
                    if self.show_upscale_popover {
                        let panel_w = 356.0;
                        let panel_h_est = 370.0;
                        let up_pos = pos2(
                            (canvas_rect.right() - panel_w - 14.0).max(canvas_rect.left() + 12.0),
                            (canvas_rect.bottom() - panel_h_est - 104.0).max(canvas_rect.top() + 48.0),
                        );
                        let mut up_changed = false;
                        let mut close_up = false;
                        let mut up_toast: Option<String> = None;

                        let src_dims = self
                            .current_media
                            .as_ref()
                            .filter(|m| m.width > 0 && m.height > 0)
                            .map(|m| (m.width, m.height))
                            .or_else(|| {
                                self.mpv
                                    .as_ref()
                                    .filter(|m| m.snapshot.video_width > 0 && m.snapshot.video_height > 0)
                                    .map(|m| (m.snapshot.video_width as u32, m.snapshot.video_height as u32))
                            });
                        let skipped_4k = self
                            .mpv
                            .as_ref()
                            .map(|m| m.upscale_auto_skipped_4k)
                            .unwrap_or(false);
                        let active_shaders = self
                            .mpv
                            .as_ref()
                            .map(|m| m.active_upscale_shaders)
                            .unwrap_or(0);

                        let up_area = egui::Area::new(egui::Id::unique("local_upscale_popover"))
                            .order(egui::Order::Foreground)
                            .fixed_pos(up_pos)
                            .show(ctx, |ui| {
                                Frame::new()
                                    .fill(Color32::from_rgba_unmultiplied(18, 16, 15, 240))
                                    .stroke(Stroke::new(1.0, p.accent))
                                    .corner_radius(CornerRadius::same(10))
                                    .inner_margin(Margin::symmetric(12, 10))
                                    .show(ui, |ui| {
                                        ui.set_min_width(panel_w - 24.0);
                                        ui.set_max_width(panel_w - 24.0);
                                        ui.spacing_mut().slider_width = 165.0;

                                        // Header + live status badge + close
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(s.upscale_studio_title)
                                                    .strong()
                                                    .size(13.0)
                                                    .color(Color32::WHITE),
                                            );
                                            if self.upscale_ab_bypass {
                                                Self::pill(
                                                    ui,
                                                    "A/B ORIGINAL",
                                                    p.gold,
                                                    p.gold_bg,
                                                    p.gold_border,
                                                );
                                            } else if skipped_4k {
                                                Self::pill(
                                                    ui,
                                                    "4K · Auto-Skip",
                                                    p.text_secondary,
                                                    Color32::from_rgba_unmultiplied(45, 42, 38, 200),
                                                    p.border,
                                                );
                                            } else if self.prefs.local_upscale.is_active() {
                                                let badge = if active_shaders > 0 {
                                                    format!("{} · {} shader", self.prefs.local_upscale.preset.short_badge(), active_shaders)
                                                } else {
                                                    self.prefs.local_upscale.preset.short_badge().to_string()
                                                };
                                                Self::pill(
                                                    ui,
                                                    &badge,
                                                    p.accent,
                                                    Color32::from_rgba_unmultiplied(p.accent.r(), p.accent.g(), p.accent.b(), 30),
                                                    p.selected_border,
                                                );
                                            }
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                if ui.small_button("×").clicked() {
                                                    close_up = true;
                                                }
                                            });
                                        });

                                        // Detected GPU & source info line
                                        ui.add_space(3.0);
                                        ui.horizontal_wrapped(|ui| {
                                            let gpu_txt = format!(
                                                "GPU: {} [{}]",
                                                self.gpu_caps.short_gpu_name(),
                                                self.gpu_caps.tier.label()
                                            );
                                            ui.label(RichText::new(gpu_txt).size(10.5).color(p.text_secondary));
                                            if let Some((sw, sh)) = src_dims {
                                                ui.label(
                                                    RichText::new(format!("· Source {sw}×{sh}"))
                                                        .size(10.5)
                                                        .color(p.muted),
                                                );
                                            }
                                        });

                                        ui.add_space(6.0);

                                        // Preset buttons + Auto-Best button
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                                            let rec_preset = self.gpu_caps.recommended_local_preset();
                                            let auto_btn = egui::Button::new(
                                                RichText::new(format!("★ {}", s.upscale_recommended_btn))
                                                    .size(10.5)
                                                    .strong()
                                                    .color(p.accent),
                                            )
                                            .fill(Color32::from_rgba_unmultiplied(p.accent.r(), p.accent.g(), p.accent.b(), 28))
                                            .stroke(Stroke::new(1.0, p.selected_border))
                                            .corner_radius(CornerRadius::same(5));
                                            if ui
                                                .add(auto_btn)
                                                .on_hover_text(format!("Recommended for your GPU: {}", rec_preset.label()))
                                                .clicked()
                                            {
                                                self.prefs.local_upscale = LocalUpscaleSettings::for_preset(rec_preset);
                                                self.upscale_ab_bypass = false;
                                                up_changed = true;
                                                up_toast = Some(format!("AI Upscale: {}", rec_preset.label()));
                                            }

                                            for &preset in UpscalePreset::ALL {
                                                let active = self.prefs.local_upscale.preset == preset;
                                                let btn = egui::Button::new(
                                                    RichText::new(preset.short_badge())
                                                        .size(10.5)
                                                        .color(if active { p.on_accent() } else { Color32::WHITE }),
                                                )
                                                .fill(if active { p.accent } else { Color32::from_rgba_unmultiplied(42, 38, 34, 220) })
                                                .stroke(Stroke::new(1.0, if active { p.accent } else { p.border_strong }))
                                                .corner_radius(CornerRadius::same(5));
                                                if ui
                                                    .add(btn)
                                                    .on_hover_text(format!("{}\n{}", preset.label(), preset.description()))
                                                    .clicked()
                                                {
                                                    self.prefs.local_upscale = LocalUpscaleSettings::for_preset(preset);
                                                    self.upscale_ab_bypass = false;
                                                    up_changed = true;
                                                    up_toast = Some(format!("Upscale: {}", preset.label()));
                                                }
                                            }
                                        });

                                        ui.add_space(5.0);

                                        // Full Preset Selector ComboBox + Description
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new(s.upscale_preset_label).small().color(Color32::from_rgb(220, 214, 204)));
                                            let mut close_cb = false;
                                            egui::ComboBox::from_id_salt("local_upscale_preset_cb")
                                                .selected_text(self.prefs.local_upscale.preset.label())
                                                .width(230.0)
                                                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                                                .show_ui(ui, |ui| {
                                                    for &preset in UpscalePreset::ALL {
                                                        let warn_tier = self.gpu_caps.tier != crate::upscale::GpuTier::Unknown
                                                            && self.gpu_caps.tier < preset.min_recommended_tier();
                                                        let lbl = if warn_tier {
                                                            format!("{} (Heavy)", preset.label())
                                                        } else {
                                                            preset.label().to_string()
                                                        };
                                                        if ui
                                                            .selectable_value(&mut self.prefs.local_upscale.preset, preset, lbl)
                                                            .clicked()
                                                        {
                                                            self.prefs.local_upscale = LocalUpscaleSettings::for_preset(preset);
                                                            self.upscale_ab_bypass = false;
                                                            up_changed = true;
                                                            close_cb = true;
                                                        }
                                                    }
                                                });
                                            if close_cb {
                                                egui::Popup::close_all(ui.ctx());
                                            }
                                        });

                                        ui.label(
                                            RichText::new(self.prefs.local_upscale.preset.description())
                                                .size(10.5)
                                                .color(p.muted),
                                        );

                                        ui.add_space(4.0);
                                        ui.separator();

                                        // Enhancement toggles
                                        if ui
                                            .checkbox(&mut self.prefs.local_upscale.chroma_upscale, s.upscale_chroma_label)
                                            .changed()
                                        {
                                            up_changed = true;
                                        }
                                        if ui
                                            .checkbox(&mut self.prefs.local_upscale.deband, s.upscale_deband_label)
                                            .changed()
                                        {
                                            up_changed = true;
                                        }
                                        if ui
                                            .checkbox(&mut self.prefs.local_upscale.auto_deinterlace, s.upscale_deint_label)
                                            .changed()
                                        {
                                            up_changed = true;
                                        }
                                        if ui
                                            .checkbox(&mut self.prefs.local_upscale.smart_auto_skip_4k, s.upscale_skip_4k_label)
                                            .changed()
                                        {
                                            up_changed = true;
                                        }

                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(s.upscale_crispness_label)
                                                    .small()
                                                    .color(Color32::from_rgb(220, 214, 204)),
                                            );
                                            let r = ui
                                                .add(
                                                    egui::Slider::new(
                                                        &mut self.prefs.local_upscale.adaptive_sharpen,
                                                        0.0..=1.5,
                                                    )
                                                    .step_by(0.05)
                                                    .fixed_decimals(2),
                                                )
                                                .on_hover_text(
                                                    "Halo-free Adaptive Sharpen shader (0.65 = Cinema, 0.90–1.20 = Extra Crisp for soft 90s TV / DVDs). Double-click to reset.",
                                                );
                                            if r.changed() {
                                                up_changed = true;
                                            }
                                            if r.double_clicked() {
                                                self.prefs.local_upscale.adaptive_sharpen = 0.65;
                                                up_changed = true;
                                            }
                                        });

                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new(s.color_sharpen).small().color(Color32::from_rgb(220, 214, 204)));
                                            let r = ui.add(
                                                egui::Slider::new(&mut self.prefs.local_upscale.sharpen, 0.0..=1.0)
                                                    .step_by(0.05)
                                                    .fixed_decimals(2),
                                            );
                                            if r.changed() {
                                                up_changed = true;
                                            }
                                            if r.double_clicked() {
                                                self.prefs.local_upscale.sharpen = 0.0;
                                                up_changed = true;
                                            }
                                        });

                                        ui.add_space(4.0);
                                        ui.horizontal(|ui| {
                                            let ab_active = self.upscale_ab_bypass;
                                            let ab_btn = egui::Button::new(
                                                RichText::new(if ab_active {
                                                    "● Showing Original (U)"
                                                } else {
                                                    s.upscale_ab_btn
                                                })
                                                .size(11.0)
                                                .strong()
                                                .color(if ab_active { p.on_accent() } else { Color32::WHITE }),
                                            )
                                            .fill(if ab_active { p.gold } else { Color32::from_rgba_unmultiplied(45, 42, 38, 220) })
                                            .stroke(Stroke::new(1.0, if ab_active { p.gold_border } else { p.border_strong }))
                                            .corner_radius(CornerRadius::same(6));
                                            if ui
                                                .add_enabled(self.prefs.local_upscale.is_active(), ab_btn)
                                                .on_hover_text(s.upscale_ab_tip)
                                                .clicked()
                                            {
                                                self.upscale_ab_bypass = !self.upscale_ab_bypass;
                                                up_changed = true;
                                                up_toast = Some(if self.upscale_ab_bypass {
                                                    "A/B Compare: ORIGINAL".to_string()
                                                } else {
                                                    format!("A/B Compare: {}", self.prefs.local_upscale.preset.label())
                                                });
                                            }

                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                if ui.small_button(s.color_reset_all).clicked() {
                                                    self.prefs.local_upscale = LocalUpscaleSettings::default();
                                                    self.upscale_ab_bypass = false;
                                                    up_changed = true;
                                                    up_toast = Some("Upscale: Off".to_string());
                                                }
                                            });
                                        });
                                    });
                            });

                        if up_area.response.hovered() {
                            any_hud_hovered = true;
                        }
                        if let Some(ptr) = ctx.input(|i| i.pointer.hover_pos())
                            && up_area.response.rect.expand(8.0).contains(ptr)
                        {
                            any_hud_hovered = true;
                        }
                        if close_up {
                            self.show_upscale_popover = false;
                        }
                        if up_changed {
                            self.apply_local_upscale();
                            self.save_prefs();
                        }
                        if let Some(msg) = up_toast {
                            self.show_osd_toast(msg);
                        }
                    }

                    // 5d) Contextual 1-Click Low-Res Upscale Decision Banner (Local Player)
                    if !self.prefs.local_upscale.is_active()
                        && !self.show_upscale_popover
                        && let Some(m) = self.current_media.clone()
                        && m.width >= 160
                        && m.height >= 120
                        && m.width <= 1360
                        && m.height <= 768
                        && self.dismissed_upscale_prompt_path.as_ref() != Some(&m.path)
                    {
                        let mut chosen_preset: Option<UpscalePreset> = None;
                        let mut dismiss_prompt = false;
                        let bar_w = 510.0f32.min((canvas_rect.width() - 28.0).max(300.0));
                        let bar_pos = pos2(
                            canvas_rect.center().x - bar_w * 0.5,
                            canvas_rect.top() + if self.is_fullscreen { 54.0 } else { 14.0 },
                        );
                        let banner_area = egui::Area::new(egui::Id::unique("local_lowres_upscale_prompt"))
                            .order(egui::Order::Foreground)
                            .fixed_pos(bar_pos)
                            .show(ctx, |ui| {
                                Frame::new()
                                    .fill(Color32::from_rgba_unmultiplied(20, 18, 16, 232))
                                    .stroke(Stroke::new(1.0, p.accent))
                                    .corner_radius(CornerRadius::same(8))
                                    .inner_margin(Margin::symmetric(12, 7))
                                    .show(ui, |ui| {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                RichText::new(format!(
                                                    "✨ {}×{} · {}",
                                                    m.width, m.height, s.upscale_prompt_lowres
                                                ))
                                                .size(11.5)
                                                .strong()
                                                .color(Color32::WHITE),
                                            );
                                            let rec = self.gpu_caps.recommended_local_preset();
                                            let btn_ai = egui::Button::new(
                                                RichText::new(format!("★ {}", rec.short_badge()))
                                                    .size(11.0)
                                                    .strong()
                                                    .color(p.on_accent()),
                                            )
                                            .fill(p.accent)
                                            .corner_radius(CornerRadius::same(5));
                                            if ui.add(btn_ai).clicked() {
                                                chosen_preset = Some(rec);
                                            }
                                            let btn_crisp = egui::Button::new(
                                                RichText::new(s.upscale_prompt_crisp_dvd)
                                                    .size(11.0)
                                                    .strong()
                                                    .color(p.gold),
                                            )
                                            .fill(p.gold_bg)
                                            .stroke(Stroke::new(1.0, p.gold_border))
                                            .corner_radius(CornerRadius::same(5));
                                            if ui.add(btn_crisp).clicked() {
                                                chosen_preset = Some(UpscalePreset::OldRipRescue);
                                            }
                                            if ui.small_button(s.upscale_prompt_no).clicked() {
                                                dismiss_prompt = true;
                                            }
                                        });
                                    });
                            });
                        if banner_area.response.hovered() {
                            any_hud_hovered = true;
                        }
                        if let Some(preset) = chosen_preset {
                            self.prefs.local_upscale = LocalUpscaleSettings::for_preset(preset);
                            self.upscale_ab_bypass = false;
                            self.apply_local_upscale();
                            self.save_prefs();
                            self.show_osd_toast(format!("AI Upscale: {} (Press U for A/B)", preset.label()));
                        } else if dismiss_prompt {
                            self.dismissed_upscale_prompt_path = Some(m.path);
                        }
                    }

                    // 6) Floating Bottom Cinema Amber Theater HUD
                    let hud_margin_x = if self.is_fullscreen { 28.0 } else { 12.0 };
                    let hud_w = (canvas_rect.width() - hud_margin_x * 2.0).max(400.0);
                    let hud_h = 84.0;
                    let hud_pos = pos2(
                        canvas_rect.left() + hud_margin_x,
                        canvas_rect.bottom() - hud_h - if self.is_fullscreen { 18.0 } else { 10.0 },
                    );

                    let mut act_throw_tv = false;
                    let mut act_toggle_fs = false;
                    let mut act_toggle_pin = false;
                    let mut act_screenshot = false;
                    let mut act_open_sub_style = false;
                    let mut act_pick_srt = false;
                    let mut act_sub_changed: Option<SubSelection> = None;
                    let mut act_audio_changed: Option<usize> = None;

                    let hud_area = egui::Area::new(egui::Id::unique("local_hud_bottom"))
                        .order(egui::Order::Foreground)
                        .fixed_pos(hud_pos)
                        .show(ctx, |ui| {
                            Frame::new()
                                .fill(Color32::from_rgba_unmultiplied(16, 15, 14, 224))
                                .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(p.border_strong.r(), p.border_strong.g(), p.border_strong.b(), 200)))
                                .corner_radius(CornerRadius::same(12))
                                .inner_margin(Margin::symmetric(14, 9))
                                .show(ui, |ui| {
                                    ui.set_min_width(hud_w - 28.0);
                                    ui.set_max_width(hud_w - 28.0);

                                    // Row 1: Scrubber
                                    let max_val = self.total_dur_sec.max(1.0);
                                    let frac = (self.current_pos_sec / max_val).clamp(0.0, 1.0) as f32;
                                    ui.horizontal(|ui| {
                                        let left_time_str = if self.prefs.show_remaining_time && self.total_dur_sec > 0.0 {
                                            let rem = (self.total_dur_sec - self.current_pos_sec).max(0.0);
                                            format!("-{}", format_hms(rem))
                                        } else {
                                            format_hms(self.current_pos_sec)
                                        };
                                        let (time_rect, time_resp) = ui.allocate_exact_size(vec2(64.0, 18.0), Sense::click());
                                        ui.painter().text(
                                            pos2(time_rect.right(), time_rect.center().y),
                                            Align2::RIGHT_CENTER,
                                            left_time_str,
                                            FontId::monospace(11.5),
                                            if time_resp.hovered() { p.accent } else { Color32::from_rgb(230, 224, 214) },
                                        );
                                        if time_resp.on_hover_text(s.tip_time_toggle).clicked() {
                                            self.prefs.show_remaining_time = !self.prefs.show_remaining_time;
                                            self.save_prefs();
                                        }

                                        let bar_w = (ui.available_width() - 72.0).max(120.0);
                                        let (rect, resp) = ui.allocate_exact_size(vec2(bar_w, 18.0), Sense::click_and_drag());
                                        let track_h = 5.0;
                                        let track = Rect::from_center_size(rect.center(), vec2(rect.width(), track_h));
                                        let painter = ui.painter();
                                        painter.rect_filled(track, 3.0, Color32::from_rgba_unmultiplied(255, 255, 255, 42));
                                        let fill_w = track.width() * frac;
                                        if fill_w > 0.5 {
                                            painter.rect_filled(
                                                Rect::from_min_size(track.min, vec2(fill_w, track_h)),
                                                3.0,
                                                p.accent,
                                            );
                                        }
                                        if let Some(m) = &self.current_media
                                            && m.chapters.len() > 1
                                            && max_val > 1.0
                                        {
                                            for ch in &m.chapters {
                                                if ch.start_sec <= 1.0 || ch.start_sec >= max_val - 1.0 {
                                                    continue;
                                                }
                                                let cf = (ch.start_sec / max_val).clamp(0.0, 1.0) as f32;
                                                let tx = track.left() + track.width() * cf;
                                                painter.line_segment(
                                                    [pos2(tx, track.top() - 2.0), pos2(tx, track.bottom() + 2.0)],
                                                    Stroke::new(1.2, Color32::from_rgba_unmultiplied(255, 255, 255, 165)),
                                                );
                                            }
                                        }
                                        let knob_x = track.left() + fill_w;
                                        let knob_r = if resp.hovered() || resp.dragged() { 6.5 } else { 5.0 };
                                        painter.circle_filled(pos2(knob_x, track.center().y), knob_r, p.accent);
                                        painter.circle_stroke(pos2(knob_x, track.center().y), knob_r, Stroke::new(1.2, Color32::BLACK));

                                        if resp.drag_started() {
                                            self.local_slider_dragging = true;
                                        }
                                        if (resp.dragged() || resp.drag_stopped() || resp.clicked())
                                            && let Some(pos) = resp.interact_pointer_pos()
                                        {
                                            let f = ((pos.x - track.left()) / track.width()).clamp(0.0, 1.0) as f64;
                                            self.current_pos_sec = f * max_val;
                                        }
                                        if resp.drag_stopped() || resp.clicked() {
                                            self.local_slider_dragging = false;
                                            if let Some(mpv) = &self.mpv {
                                                mpv.seek_absolute(self.current_pos_sec);
                                            }
                                        }
                                        if let Some(hover_pos) = resp.hover_pos() {
                                            let hf = ((hover_pos.x - track.left()) / track.width()).clamp(0.0, 1.0) as f64;
                                            let hsec = hf * max_val;
                                            let tip = if let Some(ch) = self
                                                .current_media
                                                .as_ref()
                                                .filter(|m| m.chapters.len() > 1)
                                                .and_then(|m| m.chapter_at(hsec))
                                            {
                                                format!("{} · {}", format_hms(hsec), ch.title)
                                            } else {
                                                format_hms(hsec)
                                            };
                                            resp.on_hover_text(tip);
                                        }

                                        ui.label(
                                            RichText::new(format_hms(self.total_dur_sec))
                                                .monospace()
                                                .size(11.5)
                                                .color(Color32::from_rgb(175, 168, 158)),
                                        );
                                    });

                                    ui.add_space(6.0);

                                    // Row 2: Transport + Volume + Tracks + Pro Tools + Throw to TV + Fullscreen
                                    let btn_bg = Color32::from_rgba_unmultiplied(36, 33, 30, 220);
                                    let btn_hover = Color32::from_rgba_unmultiplied(54, 49, 44, 240);
                                    let btn_border = Color32::from_rgba_unmultiplied(90, 82, 74, 170);

                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 5.0;

                                        // Play / Pause
                                        let play_icon = if is_paused { Icon::Play } else { Icon::Pause };
                                        let play_tip = if is_paused { s.tip_play } else { s.tip_pause };
                                        if icons::icon_button(ui, play_icon, play_tip, 30.0, p.accent, btn_bg, btn_hover, p.accent).clicked()
                                            && let Some(mpv) = &self.mpv
                                        {
                                            mpv.toggle_pause();
                                        }

                                        // -10s / +10s
                                        if icons::icon_button(ui, Icon::Rewind, "-10s (←)", 28.0, Color32::WHITE, btn_bg, btn_hover, btn_border).clicked()
                                            && let Some(mpv) = &self.mpv
                                        {
                                            mpv.seek_relative(-10.0);
                                        }
                                        if icons::icon_button(ui, Icon::Forward, "+10s (→)", 28.0, Color32::WHITE, btn_bg, btn_hover, btn_border).clicked()
                                            && let Some(mpv) = &self.mpv
                                        {
                                            mpv.seek_relative(10.0);
                                        }
                                        if is_paused {
                                            if ui
                                                .add(
                                                    egui::Button::new(RichText::new("‹|").monospace().size(11.0).color(Color32::WHITE))
                                                        .fill(btn_bg)
                                                        .stroke(Stroke::new(1.0, btn_border))
                                                        .corner_radius(CornerRadius::same(6))
                                                        .min_size(vec2(26.0, 26.0)),
                                                )
                                                .on_hover_text(s.tip_frame_back)
                                                .clicked()
                                                && let Some(mpv) = &self.mpv
                                            {
                                                mpv.frame_back_step();
                                            }
                                            if ui
                                                .add(
                                                    egui::Button::new(RichText::new("|›").monospace().size(11.0).color(Color32::WHITE))
                                                        .fill(btn_bg)
                                                        .stroke(Stroke::new(1.0, btn_border))
                                                        .corner_radius(CornerRadius::same(6))
                                                        .min_size(vec2(26.0, 26.0)),
                                                )
                                                .on_hover_text(s.tip_frame_step)
                                                .clicked()
                                                && let Some(mpv) = &self.mpv
                                            {
                                                mpv.frame_step();
                                            }
                                        }

                                        // Stop
                                        if icons::icon_button(ui, Icon::Stop, s.tip_stop, 28.0, p.danger, btn_bg, btn_hover, btn_border).clicked() {
                                            self.save_local_resume_position();
                                            if let Some(mpv) = &mut self.mpv {
                                                mpv.stop();
                                            }
                                            self.current_pos_sec = 0.0;
                                        }

                                        ui.add_space(4.0);

                                        // Precision Volume: Mute + [−] + 115px Slider + [+] + Readout (wheel-scrollable)
                                        let (cur_vol, cur_muted, cur_speed, cur_night) = self
                                            .mpv
                                            .as_ref()
                                            .map(|m| (m.volume, m.muted, m.speed, m.night_mode))
                                            .unwrap_or((100.0, false, 1.0, false));

                                        let vol_ic = if cur_muted || cur_vol < 0.5 { Icon::VolumeMute } else { Icon::Audio };
                                        if icons::icon_button(
                                            ui,
                                            vol_ic,
                                            s.tip_mute,
                                            26.0,
                                            if cur_muted { p.danger } else { Color32::WHITE },
                                            btn_bg,
                                            btn_hover,
                                            btn_border,
                                        )
                                        .clicked()
                                            && let Some(mpv) = &mut self.mpv
                                        {
                                            mpv.set_muted(!cur_muted);
                                        }

                                        let mut new_local_vol: Option<f64> = None;
                                        let shift_held = ctx.input(|i| i.modifiers.shift);
                                        let step_btn = if shift_held { 1.0 } else { 5.0 };

                                        if ui
                                            .add(
                                                egui::Button::new(RichText::new("−").strong().size(12.0).color(Color32::WHITE))
                                                    .fill(btn_bg)
                                                    .stroke(Stroke::new(1.0, btn_border))
                                                    .corner_radius(CornerRadius::same(5))
                                                    .min_size(vec2(22.0, 24.0)),
                                            )
                                            .on_hover_text("Volume −5% (Shift: −1%)")
                                            .clicked()
                                        {
                                            new_local_vol = Some((cur_vol - step_btn).clamp(0.0, 150.0));
                                        }

                                        let mut vol_f32 = cur_vol as f32;
                                        ui.spacing_mut().slider_width = 115.0;
                                        let vol_resp = ui
                                            .add(
                                                egui::Slider::new(&mut vol_f32, 0.0..=150.0)
                                                    .step_by(1.0)
                                                    .show_value(false),
                                            )
                                            .on_hover_text(format!("Volume: {:.0}% (scroll for ±2%, double-click for 100%)", vol_f32));
                                        if vol_resp.changed() {
                                            new_local_vol = Some(vol_f32.round() as f64);
                                        }
                                        if vol_resp.double_clicked() {
                                            new_local_vol = Some(100.0);
                                        }
                                        if vol_resp.hovered() {
                                            let wheel: f32 = ctx.input(|i| {
                                                i.events
                                                    .iter()
                                                    .filter_map(|ev| match ev {
                                                        egui::Event::MouseWheel { delta, .. } => Some(delta.y),
                                                        _ => None,
                                                    })
                                                    .sum()
                                            });
                                            if wheel.abs() > 0.01 {
                                                let dir = if wheel > 0.0 { 1.0 } else { -1.0 };
                                                let w_step = if shift_held { 1.0 } else { 2.0 };
                                                new_local_vol = Some((cur_vol + dir * w_step).clamp(0.0, 150.0));
                                            }
                                        }

                                        if ui
                                            .add(
                                                egui::Button::new(RichText::new("+").strong().size(12.0).color(Color32::WHITE))
                                                    .fill(btn_bg)
                                                    .stroke(Stroke::new(1.0, btn_border))
                                                    .corner_radius(CornerRadius::same(5))
                                                    .min_size(vec2(22.0, 24.0)),
                                            )
                                            .on_hover_text("Volume +5% (Shift: +1%)")
                                            .clicked()
                                        {
                                            new_local_vol = Some((cur_vol + step_btn).clamp(0.0, 150.0));
                                        }

                                        let vol_lbl = if cur_muted {
                                            "MUTE".to_string()
                                        } else {
                                            format!("{:.0}%", cur_vol)
                                        };
                                        if ui
                                            .add(
                                                egui::Label::new(
                                                    RichText::new(vol_lbl)
                                                        .monospace()
                                                        .size(11.0)
                                                        .color(if cur_muted { p.danger } else { Color32::from_rgb(225, 220, 212) }),
                                                )
                                                .sense(Sense::click()),
                                            )
                                            .on_hover_text("Click to reset to 100%")
                                            .clicked()
                                        {
                                            new_local_vol = Some(100.0);
                                        }

                                        if let Some(nv) = new_local_vol
                                            && let Some(mpv) = &mut self.mpv
                                        {
                                            mpv.set_volume(nv);
                                            if cur_muted && nv > 0.0 {
                                                mpv.set_muted(false);
                                            }
                                            self.prefs.local_volume = nv;
                                            self.save_prefs();
                                        }

                                        // Speed cycler button
                                        let spd_lbl = format!("{cur_speed:.2}×")
                                            .replace(".00×", "×")
                                            .replace("0×", "×");
                                        let spd_resp = ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new(spd_lbl)
                                                        .monospace()
                                                        .size(11.0)
                                                        .color(if (cur_speed - 1.0).abs() > 0.01 { p.accent } else { Color32::WHITE }),
                                                )
                                                .fill(btn_bg)
                                                .stroke(Stroke::new(1.0, btn_border))
                                                .corner_radius(CornerRadius::same(6))
                                                .min_size(vec2(38.0, 26.0)),
                                            )
                                            .on_hover_text(format!("{} [ / ] (Right-click: 1×)", s.local_speed_label));
                                        if spd_resp.clicked()
                                            && let Some(mpv) = &mut self.mpv
                                        {
                                            let steps = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0];
                                            let next = steps
                                                .iter()
                                                .copied()
                                                .find(|&v| v > cur_speed + 0.05)
                                                .unwrap_or(0.5);
                                            mpv.set_speed(next);
                                            self.show_osd_toast(format!("Speed {next:.2}×"));
                                        } else if spd_resp.secondary_clicked()
                                            && let Some(mpv) = &mut self.mpv
                                        {
                                            mpv.set_speed(1.0);
                                            self.show_osd_toast("Speed 1.0×");
                                        }

                                        // Right-aligned controls
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0;

                                            // Fullscreen button
                                            let fs_ic = if self.is_fullscreen { Icon::ExitFullscreen } else { Icon::Fullscreen };
                                            let fs_tip = if self.is_fullscreen { s.tip_exit_fullscreen } else { s.tip_fullscreen };
                                            if icons::icon_button(ui, fs_ic, fs_tip, 28.0, Color32::WHITE, btn_bg, btn_hover, btn_border).clicked() {
                                                act_toggle_fs = true;
                                            }

                                            // Throw to TV handoff button (Cinema Amber primary!)
                                            let throw_btn = egui::Button::new(
                                                RichText::new(s.handoff_throw_tv)
                                                    .strong()
                                                    .size(11.5)
                                                    .color(p.on_accent()),
                                            )
                                            .fill(p.accent)
                                            .stroke(Stroke::new(1.0, p.accent))
                                            .corner_radius(CornerRadius::same(7))
                                            .min_size(vec2(92.0, 28.0));
                                            if ui.add(throw_btn).on_hover_text(s.tip_throw_tv).clicked() {
                                                act_throw_tv = true;
                                            }

                                            // Always-on-Top Pin
                                            if icons::icon_button(
                                                ui,
                                                Icon::Pin,
                                                s.tip_always_on_top,
                                                26.0,
                                                if self.always_on_top { p.accent } else { Color32::WHITE },
                                                if self.always_on_top { p.accent_subtle } else { btn_bg },
                                                btn_hover,
                                                if self.always_on_top { p.accent } else { btn_border },
                                            )
                                            .clicked()
                                            {
                                                act_toggle_pin = true;
                                            }

                                            // Screenshot
                                            if icons::icon_button(ui, Icon::Camera, s.tip_screenshot, 26.0, Color32::WHITE, btn_bg, btn_hover, btn_border).clicked() {
                                                act_screenshot = true;
                                            }

                                            // Night Mode audio normalizer
                                            if icons::icon_button(
                                                ui,
                                                Icon::Moon,
                                                s.tip_night_mode,
                                                26.0,
                                                if cur_night { p.accent } else { Color32::WHITE },
                                                if cur_night { p.accent_subtle } else { btn_bg },
                                                btn_hover,
                                                if cur_night { p.accent } else { btn_border },
                                            )
                                            .clicked()
                                                && let Some(mpv) = &mut self.mpv
                                            {
                                                let next = !cur_night;
                                                mpv.set_night_mode(next);
                                                self.prefs.local_night_mode = next;
                                                self.save_prefs();
                                                self.show_osd_toast(if next { "Night Mode ON" } else { "Night Mode OFF" });
                                            }

                                            // GPU Upscale Studio popover toggle (live neural GLSL shaders)
                                            let up_skipped_4k = self
                                                .mpv
                                                .as_ref()
                                                .map(|m| m.upscale_auto_skipped_4k)
                                                .unwrap_or(false);
                                            let up_active = self.show_upscale_popover
                                                || (self.prefs.local_upscale.is_active() && !up_skipped_4k);
                                            let up_col = if self.upscale_ab_bypass {
                                                p.gold
                                            } else if up_skipped_4k && !self.show_upscale_popover {
                                                p.muted
                                            } else if up_active {
                                                p.accent
                                            } else {
                                                Color32::WHITE
                                            };
                                            let up_tip = if up_skipped_4k {
                                                "GPU Upscale Studio — Auto-skipped on native 4K video"
                                            } else {
                                                s.tip_upscale_btn
                                            };
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new(s.local_upscale_btn)
                                                            .size(11.0)
                                                            .strong()
                                                            .color(up_col),
                                                    )
                                                    .fill(if up_active { p.accent_subtle } else { btn_bg })
                                                    .stroke(Stroke::new(1.0, if up_active { up_col } else { btn_border }))
                                                    .corner_radius(CornerRadius::same(6))
                                                    .min_size(vec2(30.0, 26.0)),
                                                )
                                                .on_hover_text(up_tip)
                                                .clicked()
                                            {
                                                self.show_upscale_popover = !self.show_upscale_popover;
                                                if self.show_upscale_popover {
                                                    self.show_color_popover = false;
                                                    self.show_sync_popover = false;
                                                }
                                            }

                                            // Color & HDR Studio popover toggle (live GPU shaders)
                                            let color_active = self.show_color_popover
                                                || self.prefs.local_color.is_modified();
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new(s.local_color_btn)
                                                            .size(11.0)
                                                            .strong()
                                                            .color(if color_active { p.accent } else { Color32::WHITE }),
                                                    )
                                                    .fill(if color_active { p.accent_subtle } else { btn_bg })
                                                    .stroke(Stroke::new(1.0, if color_active { p.accent } else { btn_border }))
                                                    .corner_radius(CornerRadius::same(6))
                                                    .min_size(vec2(38.0, 26.0)),
                                                )
                                                .on_hover_text(s.tip_color_btn)
                                                .clicked()
                                            {
                                                self.show_color_popover = !self.show_color_popover;
                                                if self.show_color_popover {
                                                    self.show_upscale_popover = false;
                                                    self.show_sync_popover = false;
                                                }
                                            }

                                            // Sync popover toggle (±ms)
                                            let sync_active = self.show_sync_popover
                                                || self.mpv.as_ref().map(|m| m.audio_delay_ms != 0 || m.sub_delay_ms != 0).unwrap_or(false);
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new(s.local_sync_btn)
                                                            .size(11.0)
                                                            .color(if sync_active { p.accent } else { Color32::WHITE }),
                                                    )
                                                    .fill(if sync_active { p.accent_subtle } else { btn_bg })
                                                    .stroke(Stroke::new(1.0, if sync_active { p.accent } else { btn_border }))
                                                    .corner_radius(CornerRadius::same(6))
                                                    .min_size(vec2(42.0, 26.0)),
                                                )
                                                .on_hover_text(s.tip_sync_btn)
                                                .clicked()
                                            {
                                                self.show_sync_popover = !self.show_sync_popover;
                                                if self.show_sync_popover {
                                                    self.show_color_popover = false;
                                                    self.show_upscale_popover = false;
                                                }
                                            }

                                            // Subtitle Style (applies live!)
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("Aa").strong().size(11.5).color(Color32::WHITE),
                                                    )
                                                    .fill(btn_bg)
                                                    .stroke(Stroke::new(1.0, btn_border))
                                                    .corner_radius(CornerRadius::same(6))
                                                    .min_size(vec2(28.0, 26.0)),
                                                )
                                                .on_hover_text(s.sub_style_btn)
                                                .clicked()
                                            {
                                                act_open_sub_style = true;
                                            }

                                            // Quick Subtitle track dropdown
                                            let embedded_list: Vec<EmbeddedSubtitle> = self
                                                .current_media
                                                .as_ref()
                                                .map(|m| m.embedded_subtitles.clone())
                                                .unwrap_or_default();
                                            let ext_lbl = self.external_subtitle.as_ref().map(|sub| {
                                                let fname = sub.original_path.file_name().unwrap_or_default().to_string_lossy();
                                                format!("[SRT] {fname}")
                                            });
                                            let sub_short = match self.sub_selection {
                                                SubSelection::None => "SUB: Off".to_string(),
                                                SubSelection::External => "SUB: SRT".to_string(),
                                                SubSelection::Embedded(idx) => embedded_list
                                                    .get(idx)
                                                    .map(|sub| format!("SUB: {}", sub.language.to_uppercase()))
                                                    .unwrap_or_else(|| "SUB".to_string()),
                                            };
                                            let mut next_sub = self.sub_selection;
                                            let mut close_sub_popup = false;
                                            egui::ComboBox::from_id_salt("local_hud_sub_sel")
                                                .selected_text(sub_short)
                                                .width(88.0)
                                                .height(260.0)
                                                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                                                .show_ui(ui, |ui| {
                                                    if ui.selectable_value(&mut next_sub, SubSelection::None, s.subs_off).clicked() {
                                                        close_sub_popup = true;
                                                    }
                                                    if let Some(lbl) = &ext_lbl
                                                        && ui.selectable_value(&mut next_sub, SubSelection::External, lbl).clicked()
                                                    {
                                                        close_sub_popup = true;
                                                    }
                                                    for (idx, sub) in embedded_list.iter().enumerate() {
                                                        if ui
                                                            .selectable_value(&mut next_sub, SubSelection::Embedded(idx), sub.display_label())
                                                            .clicked()
                                                        {
                                                            close_sub_popup = true;
                                                        }
                                                    }
                                                    ui.separator();
                                                    if ui.button(s.pick_srt).clicked() {
                                                        act_pick_srt = true;
                                                        close_sub_popup = true;
                                                    }
                                                });
                                            if close_sub_popup {
                                                egui::Popup::close_all(ui.ctx());
                                            }
                                            if next_sub != self.sub_selection {
                                                act_sub_changed = Some(next_sub);
                                            }

                                            // Quick Audio track dropdown (only when 2+ tracks)
                                            let audio_list: Vec<AudioTrack> = self
                                                .current_media
                                                .as_ref()
                                                .map(|m| m.audio_tracks.clone())
                                                .unwrap_or_default();
                                            if audio_list.len() > 1 {
                                                let cur_a = audio_list
                                                    .get(self.selected_audio)
                                                    .map(|t| format!("AUD: {}", t.language.to_uppercase()))
                                                    .unwrap_or_else(|| "AUD".to_string());
                                                let mut next_a = self.selected_audio;
                                                egui::ComboBox::from_id_salt("local_hud_audio_sel")
                                                    .selected_text(cur_a)
                                                    .width(82.0)
                                                    .show_ui(ui, |ui| {
                                                        for (idx, tr) in audio_list.iter().enumerate() {
                                                            ui.selectable_value(&mut next_a, idx, tr.display_label());
                                                        }
                                                    });
                                                if next_a != self.selected_audio {
                                                    act_audio_changed = Some(next_a);
                                                }
                                            }
                                        });
                                    });
                                });
                        });

                    if hud_area.response.hovered() {
                        any_hud_hovered = true;
                    }
                    // Also check pointer inside HUD rect (covers open combo boxes / child widgets)
                    if let Some(ptr) = ctx.input(|i| i.pointer.hover_pos())
                        && hud_area.response.rect.expand(8.0).contains(ptr)
                    {
                        any_hud_hovered = true;
                    }

                    if let Some(new_sub) = act_sub_changed {
                        self.sub_selection = new_sub;
                        self.sync_local_subtitle_selection();
                    }
                    if let Some(new_a) = act_audio_changed {
                        self.selected_audio = new_a;
                        if let Some(mpv) = &self.mpv {
                            mpv.set_audio_track(new_a);
                        }
                    }
                    if act_pick_srt {
                        let mut dlg = rfd::FileDialog::new()
                            .set_title(s.pick_srt_title)
                            .add_filter("SubRip", &["srt"]);
                        if let Some(dir) = self.current_media.as_ref().and_then(|m| m.path.parent()) {
                            dlg = dlg.set_directory(dir);
                        }
                        if let Some(path) = dlg.pick_file() {
                            self.load_subtitle_file(path);
                        }
                    }
                    if act_open_sub_style {
                        self.show_sub_style_modal = true;
                    }
                    if act_screenshot {
                        self.take_local_screenshot();
                    }
                    if act_toggle_pin {
                        self.toggle_always_on_top(ctx);
                    }
                    if act_toggle_fs {
                        self.toggle_fullscreen(ctx);
                    }
                    if act_throw_tv {
                        self.throw_to_tv(ctx);
                    }
                }
                self.hud_hovered = any_hud_hovered;
            });
        self.context_menu_open = ctx_menu_was_open;
    }

    fn draw_subtitle_style_modal(&mut self, ctx: &egui::Context) {
        if !self.show_sub_style_modal {
            return;
        }
        let s = i18n::strings(self.prefs.lang);
        let p = self.palette;
        let mut open = self.show_sub_style_modal;
        let mut close_clicked = false;
        let mut apply_resume_clicked = false;
        let mut enable_burn_in_clicked = false;
        let mut changed = false;
        let active_playback = self.is_playback_active();
        let pos_label = format_hms(self.current_pos_sec.max(0.0));

        egui::Window::new(s.sub_style_title)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(470.0);
                ui.set_max_width(470.0);

                // --- 16:9 Live Cinema Preview ---
                ui.label(RichText::new(s.sub_style_preview).small().strong().color(p.muted));
                ui.add_space(4.0);
                let preview_w = ui.available_width();
                let preview_h = 132.0;
                let (rect, _) = ui.allocate_exact_size(vec2(preview_w, preview_h), Sense::hover());
                let painter = ui.painter_at(rect);

                // Dark cinema canvas with subtle letterbox bars
                painter.rect(
                    rect,
                    CornerRadius::same(8),
                    Color32::from_rgb(18, 22, 30),
                    Stroke::new(1.0, p.border_strong),
                    StrokeKind::Inside,
                );
                let bar_h = 14.0;
                painter.rect_filled(
                    egui::Rect::from_min_max(rect.min, pos2(rect.max.x, rect.min.y + bar_h)),
                    CornerRadius::ZERO,
                    Color32::from_rgb(9, 11, 15),
                );
                painter.rect_filled(
                    egui::Rect::from_min_max(pos2(rect.min.x, rect.max.y - bar_h), rect.max),
                    CornerRadius::ZERO,
                    Color32::from_rgb(9, 11, 15),
                );
                // Top-left subtle font spec tag inside preview
                painter.text(
                    pos2(rect.left() + 10.0, rect.top() + bar_h + 10.0),
                    Align2::LEFT_CENTER,
                    format!(
                        "{} · {}pt{}",
                        self.prefs.subtitle_style.sanitized_font_name(),
                        self.prefs.subtitle_style.font_size,
                        if self.prefs.subtitle_style.bold { " · Bold" } else { "" }
                    ),
                    FontId::monospace(10.0),
                    Color32::from_white_alpha(120),
                );

                // Styled sample subtitle text
                let st = &self.prefs.subtitle_style;
                let preview_pt = (st.font_size as f32 * 0.72).clamp(11.0, 28.0);
                let [r, g, b] = st.color_rgb;
                let text_col = Color32::from_rgb(r, g, b);
                let margin_px = ((st.margin_v as f32 / 90.0) * 44.0).clamp(6.0, 46.0);
                let baseline_y = rect.bottom() - bar_h - margin_px;

                let font_id = FontId::proportional(preview_pt);
                let galley = painter.layout(
                    s.sub_style_sample.to_string(),
                    font_id.clone(),
                    text_col,
                    preview_w - 32.0,
                );
                let text_size = galley.size();
                let text_pos = pos2(
                    rect.center().x - text_size.x * 0.5,
                    (baseline_y - text_size.y).max(rect.top() + bar_h + 18.0),
                );

                match st.bg_style {
                    SubtitleBgStyle::OpaqueBox => {
                        let pad_x = 8.0 + st.outline as f32 * 2.0;
                        let pad_y = 3.0 + st.outline as f32 * 1.2;
                        let box_rect = egui::Rect::from_min_size(
                            pos2(text_pos.x - pad_x, text_pos.y - pad_y),
                            vec2(text_size.x + pad_x * 2.0, text_size.y + pad_y * 2.0),
                        );
                        painter.rect_filled(box_rect, CornerRadius::same(4), Color32::from_black_alpha(178));
                    }
                    SubtitleBgStyle::OutlineShadow => {
                        let outline_px = (st.outline as f32 * 0.85).clamp(0.0, 3.5);
                        if outline_px > 0.1 {
                            let shadow_galley = painter.layout(
                                s.sub_style_sample.to_string(),
                                font_id.clone(),
                                Color32::from_black_alpha(150),
                                preview_w - 32.0,
                            );
                            painter.galley(
                                pos2(text_pos.x + outline_px + 1.0, text_pos.y + outline_px + 1.0),
                                shadow_galley,
                                Color32::BLACK,
                            );
                            let outline_galley = painter.layout(
                                s.sub_style_sample.to_string(),
                                font_id.clone(),
                                Color32::BLACK,
                                preview_w - 32.0,
                            );
                            for (dx, dy) in [
                                (-outline_px, 0.0),
                                (outline_px, 0.0),
                                (0.0, -outline_px),
                                (0.0, outline_px),
                                (-outline_px, -outline_px),
                                (outline_px, -outline_px),
                                (-outline_px, outline_px),
                                (outline_px, outline_px),
                            ] {
                                painter.galley(
                                    pos2(text_pos.x + dx, text_pos.y + dy),
                                    outline_galley.clone(),
                                    Color32::BLACK,
                                );
                            }
                        }
                    }
                }
                painter.galley(text_pos, galley.clone(), text_col);
                if st.bold {
                    painter.galley(pos2(text_pos.x + 0.7, text_pos.y), galley, text_col);
                }

                ui.add_space(10.0);

                // --- Font family + custom .ttf/.otf picker ---
                ui.horizontal(|ui| {
                    ui.label(RichText::new(s.sub_style_font).color(p.text_secondary));
                    let mut chosen_font = self.prefs.subtitle_style.font_name.clone();
                    egui::ComboBox::from_id_salt("sub_style_font_picker")
                        .selected_text(&chosen_font)
                        .width(170.0)
                        .show_ui(ui, |ui| {
                            for &fname in SubtitleStyle::PRESET_FONTS {
                                ui.selectable_value(&mut chosen_font, fname.to_string(), fname);
                            }
                        });
                    if chosen_font != self.prefs.subtitle_style.font_name {
                        self.prefs.subtitle_style.font_name = chosen_font;
                        self.prefs.subtitle_style.custom_font_path = None;
                        changed = true;
                    }

                    if ui.button(s.sub_style_load_font).clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .set_title(s.pick_font_title)
                            .add_filter("Font", &["ttf", "otf", "ttc"])
                            .pick_file()
                    {
                        let detected = read_ttf_family_name(&path).unwrap_or_else(|| {
                            path.file_stem()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned()
                        });
                        self.prefs.subtitle_style.font_name = detected.clone();
                        self.prefs.subtitle_style.custom_font_path = Some(path.clone());
                        self.push_log(format!("Custom subtitle font loaded: {detected} ({})", path.display()));
                        changed = true;
                    }
                });

                if let Some(fp) = self.prefs.subtitle_style.custom_font_path.clone() {
                    ui.horizontal(|ui| {
                        let fname = fp.file_name().unwrap_or_default().to_string_lossy();
                        Self::pill(ui, &format!("TTF/OTF: {fname}"), p.accent, p.accent_subtle, p.selected_border);
                        if ui.small_button(s.sub_style_clear_font).clicked() {
                            self.prefs.subtitle_style.custom_font_path = None;
                            self.prefs.subtitle_style.font_name = "Arial".to_string();
                            changed = true;
                        }
                    });
                }

                ui.add_space(6.0);

                // --- Font size & Bold ---
                ui.horizontal(|ui| {
                    ui.label(RichText::new(s.sub_style_size).color(p.text_secondary));
                    if ui
                        .add(egui::Slider::new(&mut self.prefs.subtitle_style.font_size, 12..=48).suffix(" pt"))
                        .changed()
                    {
                        changed = true;
                    }
                    ui.add_space(8.0);
                    if ui.checkbox(&mut self.prefs.subtitle_style.bold, s.sub_style_bold).changed() {
                        changed = true;
                    }
                });

                ui.add_space(6.0);

                // --- Text color swatches + custom picker ---
                ui.horizontal(|ui| {
                    ui.label(RichText::new(s.sub_style_color).color(p.text_secondary));
                    for &(label, rgb) in SubtitleStyle::COLOR_PRESETS {
                        let col = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                        let selected = self.prefs.subtitle_style.color_rgb == rgb;
                        let (r, resp) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::click());
                        ui.painter().rect(
                            r,
                            CornerRadius::same(5),
                            col,
                            Stroke::new(if selected { 2.0 } else { 1.0 }, if selected { p.accent } else { p.border_strong }),
                            StrokeKind::Inside,
                        );
                        if resp.on_hover_text(label).clicked() {
                            self.prefs.subtitle_style.color_rgb = rgb;
                            changed = true;
                        }
                    }
                    ui.add_space(4.0);
                    let mut srgb = self.prefs.subtitle_style.color_rgb;
                    if ui.color_edit_button_srgb(&mut srgb).changed() {
                        self.prefs.subtitle_style.color_rgb = srgb;
                        changed = true;
                    }
                });

                ui.add_space(6.0);

                // --- Backdrop mode (Outline vs Cinema Box) ---
                ui.horizontal(|ui| {
                    ui.label(RichText::new(s.sub_style_bg).color(p.text_secondary));
                    let prev_bg = self.prefs.subtitle_style.bg_style;
                    ui.selectable_value(
                        &mut self.prefs.subtitle_style.bg_style,
                        SubtitleBgStyle::OutlineShadow,
                        s.sub_style_bg_outline,
                    );
                    ui.selectable_value(
                        &mut self.prefs.subtitle_style.bg_style,
                        SubtitleBgStyle::OpaqueBox,
                        s.sub_style_bg_box,
                    );
                    if self.prefs.subtitle_style.bg_style != prev_bg {
                        changed = true;
                    }
                });

                ui.add_space(6.0);

                // --- Outline & Bottom Margin ---
                ui.horizontal(|ui| {
                    ui.label(RichText::new(s.sub_style_outline).color(p.text_secondary));
                    if ui
                        .add(egui::Slider::new(&mut self.prefs.subtitle_style.outline, 0..=4))
                        .changed()
                    {
                        changed = true;
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new(s.sub_style_margin).color(p.text_secondary));
                    if ui
                        .add(egui::Slider::new(&mut self.prefs.subtitle_style.margin_v, 8..=90).suffix(" px"))
                        .changed()
                    {
                        changed = true;
                    }
                });

                let is_bitmap_active = self.active_bitmap_sub_index().is_some();
                ui.add_space(8.0);
                Frame::new()
                    .fill(p.surface)
                    .stroke(Stroke::new(1.0, p.border))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(if is_bitmap_active {
                                s.sub_style_tip_bitmap
                            } else {
                                s.sub_style_note
                            })
                            .small()
                            .color(p.muted),
                        );
                        if !self.prefs.burn_in && !is_bitmap_active {
                            ui.add_space(2.0);
                            if ui.checkbox(&mut self.prefs.burn_in, s.burn_in_label).changed() {
                                changed = true;
                            }
                        }
                    });

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button(s.sub_style_reset).clicked() {
                        self.prefs.subtitle_style = SubtitleStyle::default();
                        changed = true;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if active_playback {
                            let primary_lbl = if self.prefs.burn_in || is_bitmap_active {
                                format!("{} ({pos_label})", s.sub_style_apply_resume)
                            } else {
                                format!("{} ({pos_label})", s.sub_style_enable_burn_in_resume)
                            };
                            let primary_btn = egui::Button::new(
                                RichText::new(primary_lbl).strong().color(p.on_accent()),
                            )
                            .fill(p.accent)
                            .stroke(Stroke::new(1.0, p.accent))
                            .corner_radius(CornerRadius::same(6));
                            if ui.add(primary_btn).clicked() {
                                if !self.prefs.burn_in && !is_bitmap_active {
                                    enable_burn_in_clicked = true;
                                }
                                apply_resume_clicked = true;
                                close_clicked = true;
                            }
                            if ui.button(s.sub_style_save_only).clicked() {
                                close_clicked = true;
                            }
                        } else if !self.prefs.burn_in && !is_bitmap_active {
                            let enable_btn = egui::Button::new(
                                RichText::new(s.sub_style_enable_burn_in_save)
                                    .strong()
                                    .color(p.on_accent()),
                            )
                            .fill(p.accent)
                            .stroke(Stroke::new(1.0, p.accent))
                            .corner_radius(CornerRadius::same(6));
                            if ui.add(enable_btn).clicked() {
                                enable_burn_in_clicked = true;
                                close_clicked = true;
                            }
                            if ui.button(s.sub_style_done).clicked() {
                                close_clicked = true;
                            }
                        } else if ui.button(RichText::new(s.sub_style_done).strong()).clicked() {
                            close_clicked = true;
                        }
                    });
                });
            });

        self.show_sub_style_modal = open && !close_clicked;
        if enable_burn_in_clicked {
            self.prefs.burn_in = true;
            changed = true;
        }
        if changed {
            self.save_prefs();
            if let Some(mpv) = &self.mpv {
                mpv.apply_subtitle_style(&self.prefs.subtitle_style);
            }
            if active_playback && !apply_resume_clicked {
                self.pending_stream_apply = true;
            }
        }
        if apply_resume_clicked {
            self.apply_and_resume();
        }
    }

    fn draw_web_stream_modal(&mut self, ctx: &egui::Context) {
        if !self.show_web_stream_modal {
            return;
        }
        let p = self.palette;
        let s = i18n::strings(self.prefs.lang);
        let mut open = self.show_web_stream_modal;
        let mut close_clicked = false;
        let mut action: Option<(Option<AppMode>, bool)> = None;
        let mut open_ext_dir = false;
        let port = self
            .server
            .as_ref()
            .map(|srv| srv.port())
            .unwrap_or(DEFAULT_HTTP_PORT);

        egui::Window::new(s.web_stream_modal_title)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .fixed_size(vec2(540.0, 265.0))
            .frame(
                Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.5, p.accent))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(18)),
            )
            .show(ctx, |ui| {
                ui.label(RichText::new(s.web_stream_url_label).small().strong().color(p.text));
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.web_stream_url_input)
                            .desired_width(430.0)
                            .hint_text(s.web_stream_url_hint),
                    );
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        action = Some((Some(AppMode::SmartTv), true));
                    }
                    if ui.button(s.web_stream_paste_btn).clicked() {
                        let mut cmd = std::process::Command::new(if cfg!(windows) {
                            "powershell"
                        } else {
                            "sh"
                        });
                        cmd.args(if cfg!(windows) {
                            &["-NoProfile", "-Command", "Get-Clipboard"][..]
                        } else if cfg!(target_os = "macos") {
                            &["-c", "pbpaste"][..]
                        } else {
                            &["-c", "xclip -o -selection clipboard 2>/dev/null || wl-paste 2>/dev/null"][..]
                        });
                        apply_no_window(&mut cmd);
                        if let Ok(out) = cmd.output() {
                            let pasted = String::from_utf8_lossy(&out.stdout).trim().to_string();
                            if !pasted.is_empty() {
                                self.web_stream_url_input = pasted;
                                self.web_stream_notice = None;
                            }
                        }
                    }
                });

                ui.add_space(8.0);
                ui.label(RichText::new(s.web_stream_referer_label).small().color(p.text_secondary));
                ui.add_space(3.0);
                ui.add(
                    egui::TextEdit::singleline(&mut self.web_stream_referer_input)
                        .desired_width(f32::INFINITY)
                        .hint_text(s.web_stream_referer_hint),
                );

                if let Some(notice) = &self.web_stream_notice {
                    ui.add_space(8.0);
                    Frame::new()
                        .fill(p.gold_bg)
                        .stroke(Stroke::new(1.0, p.gold_border))
                        .corner_radius(CornerRadius::same(7))
                        .inner_margin(Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.label(RichText::new(notice).small().color(p.gold));
                        });
                }

                ui.add_space(10.0);
                Frame::new()
                    .fill(p.surface)
                    .stroke(Stroke::new(1.0, p.border))
                    .corner_radius(CornerRadius::same(7))
                    .inner_margin(Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.label(RichText::new(s.web_stream_bridge_hint).small().color(p.text_secondary));
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            Self::pill(
                                ui,
                                &format!("Bridge API · http://127.0.0.1:{port}"),
                                p.accent,
                                p.accent_subtle,
                                p.selected_border,
                            );
                            if ui.small_button(s.web_stream_open_ext_btn).clicked() {
                                open_ext_dir = true;
                            }
                        });
                    });

                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    let valid = !self.web_stream_url_input.trim().is_empty() && !self.analyzing_media;
                    if ui
                        .add_enabled(
                            valid,
                            egui::Button::new(
                                RichText::new(s.web_stream_cast_tv_btn)
                                    .strong()
                                    .color(p.on_accent()),
                            )
                            .fill(p.accent),
                        )
                        .clicked()
                    {
                        action = Some((Some(AppMode::SmartTv), true));
                    }
                    if ui
                        .add_enabled(valid, egui::Button::new(s.web_stream_play_local_btn))
                        .clicked()
                    {
                        action = Some((Some(AppMode::LocalPlayer), true));
                    }
                    if ui
                        .add_enabled(valid, egui::Button::new(s.web_stream_load_btn))
                        .clicked()
                    {
                        action = Some((None, false));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button(s.sub_style_done).clicked() {
                            close_clicked = true;
                        }
                    });
                });
            });

        self.show_web_stream_modal = open && !close_clicked;
        if open_ext_dir {
            self.open_extension_folder();
        }
        if let Some((target_mode, auto_play)) = action {
            let url = self.web_stream_url_input.trim().to_string();
            let referer = {
                let r = self.web_stream_referer_input.trim();
                if r.is_empty() { None } else { Some(r.to_string()) }
            };
            self.pending_web_target_mode = target_mode;
            self.load_web_url(url, referer, Vec::new(), None, None, false, auto_play);
        }
    }

    fn maybe_capture_screenshot(&mut self, ctx: &egui::Context) {
        let Some(out_path) = self.screenshot_out.clone() else {
            return;
        };
        self.screenshot_frames += 1;
        let ready = if self.mode == AppMode::LocalPlayer {
            let played = self
                .mpv
                .as_ref()
                .map(|m| m.snapshot.time_pos >= 0.8 && m.snapshot.fps > 1.0)
                .unwrap_or(false);
            (played && self.screenshot_frames >= 30) || self.screenshot_frames >= 180
        } else {
            self.screenshot_frames >= 16
        };
        if ready && self.screenshot_frames < 10_000 {
            self.screenshot_frames = 10_000;
            let rect = ctx.content_rect();
            let ppp = ctx.pixels_per_point();
            let w = (rect.width() * ppp).round().max(1.0) as i32;
            let h = (rect.height() * ppp).round().max(1.0) as i32;
            let cb = eframe::egui_glow::CallbackFn::new(move |_info, painter| {
                use eframe::glow::{self, HasContext as _};
                let gl = painter.gl();
                let mut raw = vec![0u8; (w * h * 4) as usize];
                unsafe {
                    gl.finish();
                    gl.read_pixels(
                        0,
                        0,
                        w,
                        h,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelPackData::Slice(Some(&mut raw)),
                    );
                }
                let row_bytes = (w * 4) as usize;
                let mut flipped = vec![0u8; raw.len()];
                for y in 0..(h as usize) {
                    let src = (h as usize - 1 - y) * row_bytes;
                    let dst = y * row_bytes;
                    flipped[dst..dst + row_bytes].copy_from_slice(&raw[src..src + row_bytes]);
                }
                if let Some(parent) = out_path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if out_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"))
                    .unwrap_or(false)
                {
                    let rgb: Vec<u8> = flipped.as_chunks::<4>().0.iter().flat_map(|px| [px[0], px[1], px[2]]).collect();
                    let _ = image::save_buffer(&out_path, &rgb, w as u32, h as u32, image::ColorType::Rgb8);
                } else {
                    let _ = image::save_buffer(&out_path, &flipped, w as u32, h as u32, image::ColorType::Rgba8);
                }
            });
            let top_painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Debug,
                egui::Id::unique("txcaster_screenshot_layer"),
            ));
            top_painter.add(egui::PaintCallback {
                rect,
                callback: Arc::new(cb),
            });
        } else if self.screenshot_frames >= 10_003 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint();
    }
}

impl Drop for TxCasterApp {
    fn drop(&mut self) {
        self.stop_tv_immediately_for_exit();
        if let Some(srv) = &self.server {
            srv.shutdown();
        }
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

impl eframe::App for TxCasterApp {
    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = root.ctx().clone();
        if ctx.input(|i| i.viewport().close_requested()) {
            self.stop_tv_immediately_for_exit();
        }
        self.process_events();
        self.maybe_flush_pending_seek();
        self.maybe_flush_pending_tv_vol();
        self.maybe_poll_tv();
        self.maybe_poll_mpv();
        self.update_sleep_inhibit();
        self.maybe_sample_telemetry();
        self.sync_bridge_status();
        self.handle_local_shortcuts(&ctx);

        // Global Ctrl+U shortcut -> Open Web Stream modal
        if !ctx.egui_wants_keyboard_input()
            && ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::U))
        {
            self.show_web_stream_modal = true;
        }

        if self.pending_seek.is_some() || self.pending_tv_vol.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if matches!(self.playback_state.as_str(), "PLAYING" | "PAUSED_PLAYBACK" | "TRANSITIONING")
            || matches!(self.ffmpeg_modal, FfmpegModal::Downloading { .. })
            || matches!(self.mpv_modal, MpvModal::Downloading { .. })
            || self.discovering
        {
            ctx.request_repaint_after(Duration::from_millis(350));
        } else if self.mode == AppMode::LocalPlayer
            && self.mpv.as_ref().and_then(|m| m.loaded_path.as_ref()).is_some()
        {
            // Keep HUD time scrubber & auto-hide timer responsive without busy-spinning
            ctx.request_repaint_after(Duration::from_millis(200));
        }

        // Native cross-platform Drag & Drop
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            self.handle_dropped_paths(dropped);
        }

        let p = self.palette;
        let s = i18n::strings(self.prefs.lang);

        // =====================================================================
        // BORDERLESS STUDIO TITLE & HEADER BAR (Hidden in Local Fullscreen)
        // =====================================================================
        let is_focused = ctx.input(|i| i.focused);
        let is_maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let hide_chrome_for_fs = self.mode == AppMode::LocalPlayer && self.is_fullscreen;

        if !hide_chrome_for_fs {
        egui::Panel::top("header_bar")
            .frame(
                Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0, p.border))
                    .inner_margin(Margin::symmetric(14, 9)),
            )
            .show(root, |ui| {
                let mut close_win = false;
                let mut min_win = false;
                let mut toggle_max = false;

                ui.horizontal(|ui| {
                    // TxPlayer-style Traffic-Light window controls (Close / Minimize / Maximize)
                    let dot_r = 5.6;
                    let (dots_rect, _) = ui.allocate_exact_size(vec2(54.0, 26.0), Sense::hover());
                    let cy = dots_rect.center().y;
                    let start_x = dots_rect.left() + 8.0;
                    let spacing = 18.0;

                    let close_rect = Rect::from_center_size(pos2(start_x, cy), Vec2::splat(16.0));
                    let min_rect = Rect::from_center_size(pos2(start_x + spacing, cy), Vec2::splat(16.0));
                    let max_rect = Rect::from_center_size(pos2(start_x + spacing * 2.0, cy), Vec2::splat(16.0));

                    let close_resp = ui
                        .interact(close_rect, ui.scope_id().with("win_close"), Sense::click())
                        .on_hover_text("Close");
                    let min_resp = ui
                        .interact(min_rect, ui.scope_id().with("win_min"), Sense::click())
                        .on_hover_text("Minimize");
                    let max_resp = ui
                        .interact(max_rect, ui.scope_id().with("win_max"), Sense::click())
                        .on_hover_text(if is_maximized { "Restore" } else { "Maximize" });

                    let cluster_hovered = close_resp.hovered() || min_resp.hovered() || max_resp.hovered();
                    paint_traffic_dot(ui.painter(), close_rect.center(), dot_r, p.danger, is_focused, cluster_hovered, close_resp.hovered(), 0, &p);
                    paint_traffic_dot(ui.painter(), min_rect.center(), dot_r, p.gold, is_focused, cluster_hovered, min_resp.hovered(), 1, &p);
                    paint_traffic_dot(ui.painter(), max_rect.center(), dot_r, p.accent, is_focused, cluster_hovered, max_resp.hovered(), 2, &p);

                    if close_resp.clicked() {
                        close_win = true;
                    } else if min_resp.clicked() {
                        min_win = true;
                    } else if max_resp.clicked() {
                        toggle_max = true;
                    }

                    // Subtle vertical hairline divider
                    let (div_r, _) = ui.allocate_exact_size(vec2(8.0, 20.0), Sense::hover());
                    ui.painter().line_segment(
                        [pos2(div_r.center().x, div_r.top() + 2.0), pos2(div_r.center().x, div_r.bottom() - 2.0)],
                        Stroke::new(1.0, p.border_strong),
                    );

                    // Brand mark pill "Tx" + wordmark + version
                    let brand_left = ui.cursor().left();
                    Frame::new()
                        .fill(p.accent_subtle)
                        .stroke(Stroke::new(1.0, p.accent))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(7, 2))
                        .show(ui, |ui| {
                            ui.label(RichText::new("Tx").monospace().strong().size(12.5).color(p.accent));
                        });
                    ui.label(RichText::new("TxCaster").strong().size(15.5).color(p.text));
                    Self::pill(ui, &format!("v{APP_VERSION}"), p.accent, p.accent_subtle, p.border_strong);

                    ui.add_space(10.0);

                    // Segmented Two-World Mode Switcher: [Cast] Smart TV | [Monitor] Local
                    let mut req_mode: Option<AppMode> = None;
                    let switcher_resp = Frame::new()
                        .fill(p.surface)
                        .stroke(Stroke::new(1.0, p.border_strong))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(2))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;

                                let draw_seg = |ui: &mut egui::Ui,
                                                icon: Icon,
                                                label: &str,
                                                tip: &str,
                                                active: bool|
                                 -> bool {
                                    let (bg, fg) = if active {
                                        (p.accent, p.on_accent())
                                    } else {
                                        (Color32::TRANSPARENT, p.text_secondary)
                                    };
                                    let galley = ui.painter().layout_no_wrap(
                                        label.to_string(),
                                        FontId::proportional(11.5),
                                        fg,
                                    );
                                    let w = 14.0 + 5.0 + galley.size().x + 14.0;
                                    let (r, resp) = ui.allocate_exact_size(vec2(w, 22.0), Sense::click());
                                    let fill = if active {
                                        bg
                                    } else if resp.hovered() {
                                        p.hover
                                    } else {
                                        Color32::TRANSPARENT
                                    };
                                    ui.painter().rect_filled(r, CornerRadius::same(6), fill);
                                    let ic_rect = Rect::from_center_size(
                                        pos2(r.left() + 13.0, r.center().y),
                                        vec2(13.0, 13.0),
                                    );
                                    icons::draw(ui.painter(), ic_rect, icon, fg);
                                    ui.painter().galley(
                                        pos2(ic_rect.right() + 5.0, r.center().y - galley.size().y * 0.5),
                                        galley,
                                        fg,
                                    );
                                    if resp.hovered() {
                                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                    }
                                    resp.on_hover_text(tip).clicked()
                                };

                                if draw_seg(ui, Icon::Cast, s.mode_smart_tv, s.tip_mode_smart_tv, self.mode == AppMode::SmartTv) {
                                    req_mode = Some(AppMode::SmartTv);
                                }
                                if draw_seg(ui, Icon::Monitor, s.mode_local, s.tip_mode_local, self.mode == AppMode::LocalPlayer) {
                                    req_mode = Some(AppMode::LocalPlayer);
                                }
                            });
                        })
                        .response;
                    let drag_start_x = switcher_resp.rect.right() + 8.0;
                    if let Some(target_mode) = req_mode {
                        match target_mode {
                            AppMode::SmartTv => self.switch_to_smart_tv(&ctx),
                            AppMode::LocalPlayer => self.switch_to_local(),
                        }
                    }

                    let right_area_start = ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        // Event log toggle icon button
                        if self.mode == AppMode::SmartTv {
                            let log_bg = if self.prefs.show_log { p.selected } else { p.surface };
                            let log_fg = if self.prefs.show_log { p.accent } else { p.text_secondary };
                            if icons::icon_button(ui, Icon::Terminal, s.tip_log, 26.0, log_fg, log_bg, p.hover, p.border).clicked() {
                                self.prefs.show_log = !self.prefs.show_log;
                                self.save_prefs();
                            }
                            ui.add_space(4.0);
                        }

                        // Language pill switcher (EN / CS / DE)
                        for &lang in Lang::ALL.iter().rev() {
                            let active = self.prefs.lang == lang;
                            let btn = egui::Button::new(
                                RichText::new(lang.code())
                                    .monospace()
                                    .size(11.0)
                                    .strong()
                                    .color(if active { p.on_accent() } else { p.text_secondary }),
                            )
                            .fill(if active { p.accent } else { p.surface })
                            .stroke(Stroke::new(1.0, if active { p.accent } else { p.border }))
                            .corner_radius(CornerRadius::same(6))
                            .min_size(vec2(30.0, 25.0));
                            if ui.add(btn).clicked() && !active {
                                self.prefs.lang = lang;
                                self.save_prefs();
                            }
                        }

                        ui.add_space(6.0);

                        // Theme picker with live swatch dot
                        let mut chosen_theme = self.prefs.theme;
                        egui::ComboBox::from_id_salt("theme_picker")
                            .selected_text(chosen_theme.name())
                            .width(142.0)
                            .show_ui(ui, |ui| {
                                for &tid in ThemeId::ALL {
                                    let tp = tid.palette();
                                    ui.horizontal(|ui| {
                                        let (swatch, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                                        ui.painter().circle_filled(swatch.center(), 4.5, tp.accent);
                                        ui.selectable_value(&mut chosen_theme, tid, tid.name());
                                    });
                                }
                            });
                        if chosen_theme != self.prefs.theme {
                            self.prefs.theme = chosen_theme;
                            self.palette = theme::apply(&ctx, chosen_theme);
                            self.save_prefs();
                        }
                        let theme_lbl = ui.label(RichText::new(s.theme_label).small().color(p.muted));
                        theme_lbl.rect.left()
                    }).inner;

                    // Drag zone across the empty center of the titlebar (without stealing switcher clicks)
                    let drag_left = drag_start_x.max(brand_left);
                    if right_area_start - drag_left > 16.0 {
                        let drag_rect = Rect::from_min_max(
                            pos2(drag_left, dots_rect.top() - 6.0),
                            pos2(right_area_start - 8.0, dots_rect.bottom() + 6.0),
                        );
                        let drag_resp = ui.interact(
                            drag_rect,
                            ui.scope_id().with("studio_titlebar_drag"),
                            Sense::click_and_drag(),
                        );
                        if drag_resp.double_clicked() {
                            toggle_max = true;
                        } else if drag_resp.drag_started_by(egui::PointerButton::Primary) {
                            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                        }
                    }
                });

                if close_win {
                    self.stop_tv_immediately_for_exit();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else if min_win {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                } else if toggle_max {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
                }
            });
        }

        if self.mode == AppMode::LocalPlayer {
            self.draw_local_theater_workspace(root, &ctx);
        } else {
        // =====================================================================
        // BOTTOM TRANSPORT DECK (Smart TV Mode)
        // =====================================================================
        egui::Panel::bottom("transport_deck")
            .frame(
                Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0, p.border))
                    .inner_margin(Margin::symmetric(16, 12)),
            )
            .show(root, |ui| {
                self.draw_scrubber(ui);
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    // Primary accent Cast & Play button — disabled & greyed out while this movie is already casting
                    let same_media_casting = (self.is_playback_active()
                        || self.playback_state == "CONNECTING")
                        && self.current_media.as_ref().map(|m| &m.path) == self.active_cast_path.as_ref();
                    let can_cast = !same_media_casting && !self.extracting_mkv_sub;
                    let cast_btn = egui::Button::new(
                        RichText::new(s.cast_and_play)
                            .strong()
                            .size(12.5)
                            .color(if can_cast { p.on_accent() } else { p.muted }),
                    )
                    .fill(if can_cast { p.accent } else { p.surface })
                    .stroke(Stroke::new(1.0, if can_cast { p.accent } else { p.border }))
                    .corner_radius(CornerRadius::same(7))
                    .min_size(vec2(138.0, 32.0));
                    if ui.add_enabled(can_cast, cast_btn).clicked() {
                        self.cast_to_tv(0.0);
                    }

                    // 1-click Resume button when loaded video has a saved timestamp (synced across TV & Local)
                    let saved_resume_sec = self
                        .current_media
                        .as_ref()
                        .and_then(|m| self.prefs.get_resume_position(&m.path));
                    if can_cast
                        && !self.is_playback_active()
                        && let Some(rsec) = saved_resume_sec
                    {
                        let r_btn = egui::Button::new(
                            RichText::new(format!("{} {}", s.resume_btn, format_hms(rsec)))
                                .strong()
                                .size(11.5)
                                .color(p.accent),
                        )
                        .fill(p.accent_subtle)
                        .stroke(Stroke::new(1.0, p.selected_border))
                        .corner_radius(CornerRadius::same(7))
                        .min_size(vec2(106.0, 32.0));
                        if ui.add(r_btn).clicked() {
                            self.cast_to_tv(rsec);
                        }
                    }

                    ui.add_space(6.0);

                    if icons::icon_button(ui, Icon::Rewind, s.tip_rew, 32.0, p.text, p.surface, p.hover, p.border).clicked() {
                        self.cmd_seek_absolute((self.current_pos_sec - 30.0).max(0.0));
                    }
                    if icons::icon_button(ui, Icon::Play, s.tip_play, 32.0, p.accent, p.surface, p.hover, p.border).clicked() {
                        if self.is_playback_active()
                            && let Some(ctrl) = self.controller.clone()
                        {
                            let resume_pos = self.current_pos_sec.max(0.0);
                            let my_gen = self.cast_gen.load(Ordering::Acquire);
                            let cast_gen = Arc::clone(&self.cast_gen);
                            let tv_lock = Arc::clone(&self.tv_cmd_lock);
                            let tx = self.tx.clone();
                            let ctx = self.ctx_ref.clone();
                            thread::spawn(move || {
                                let _guard = tv_lock.lock();
                                if cast_gen.load(Ordering::Acquire) != my_gen {
                                    return;
                                }
                                match ctrl.play() {
                                    Ok(()) => Self::send_event_bg(&tx, &ctx, AppEvent::Log("Play OK".to_string())),
                                    Err(e) => {
                                        if cast_gen.load(Ordering::Acquire) != my_gen {
                                            return;
                                        }
                                        Self::send_event_bg(
                                            &tx,
                                            &ctx,
                                            AppEvent::Log(format!(
                                                "Play resume failed ({e}), re-casting from {}...",
                                                format_hms(resume_pos)
                                            )),
                                        );
                                        Self::send_event_bg(&tx, &ctx, AppEvent::RequestSeekRestart(my_gen, resume_pos));
                                    }
                                }
                            });
                        } else {
                            let resume_pos = if self.current_pos_sec > 1.0 && self.current_pos_sec + 2.0 < self.total_dur_sec {
                                self.current_pos_sec
                            } else {
                                0.0
                            };
                            self.cast_to_tv(resume_pos);
                        }
                    }
                    if icons::icon_button(ui, Icon::Pause, s.tip_pause, 32.0, p.text, p.surface, p.hover, p.border).clicked() {
                        self.send_simple_cmd("Pause", |c| c.pause());
                    }
                    if icons::icon_button(ui, Icon::Stop, s.tip_stop, 32.0, p.danger, p.surface, p.hover, p.border).clicked() {
                        self.stop_tv_gracefully("Stop", true);
                    }
                    if icons::icon_button(ui, Icon::Forward, s.tip_fwd, 32.0, p.text, p.surface, p.hover, p.border).clicked() {
                        self.cmd_seek_absolute(self.current_pos_sec + 30.0);
                    }

                    // Smart TV Precision Volume & Mute (UPnP RenderingControl:1)
                    // Mute + [−] + 130px Slider + [+] + Live Numeric Readout + Scroll Wheel ±1
                    let tv_has_vol = self
                        .selected_tv
                        .and_then(|i| self.devices.get(i))
                        .and_then(|d| d.rendering_control_url.as_deref())
                        .is_some_and(|s| !s.is_empty())
                        || self.tv_volume.is_some();
                    if tv_has_vol {
                        ui.add_space(6.0);
                        let cur_tv_vol = self.tv_volume.unwrap_or(20);
                        let vol_ic = if self.tv_muted || cur_tv_vol == 0 {
                            Icon::VolumeMute
                        } else {
                            Icon::Audio
                        };
                        if icons::icon_button(
                            ui,
                            vol_ic,
                            s.tip_tv_mute,
                            28.0,
                            if self.tv_muted { p.danger } else { p.text },
                            p.surface,
                            p.hover,
                            p.border,
                        )
                        .clicked()
                        {
                            self.toggle_tv_mute();
                        }

                        let shift_held = ctx.input(|i| i.modifiers.shift);
                        let step: i16 = if shift_held { 5 } else { 1 };
                        let mut next_tv_vol: Option<u8> = None;

                        if ui
                            .add(
                                egui::Button::new(RichText::new("−").strong().size(13.0).color(p.text))
                                    .fill(p.surface)
                                    .stroke(Stroke::new(1.0, p.border))
                                    .corner_radius(CornerRadius::same(5))
                                    .min_size(vec2(24.0, 26.0)),
                            )
                            .on_hover_text("TV Volume −1 (Shift: −5)")
                            .clicked()
                        {
                            next_tv_vol = Some((cur_tv_vol as i16 - step).clamp(0, 100) as u8);
                        }

                        let mut vol_val = cur_tv_vol as f32;
                        ui.spacing_mut().slider_width = 132.0;
                        let tv_vol_resp = ui
                            .add(
                                egui::Slider::new(&mut vol_val, 0.0..=100.0)
                                    .step_by(1.0)
                                    .show_value(false),
                            )
                            .on_hover_text(format!("{}: {} (scroll wheel for ±1, Shift+scroll ±5)", s.tip_tv_volume, cur_tv_vol));
                        if tv_vol_resp.changed() {
                            next_tv_vol = Some(vol_val.round().clamp(0.0, 100.0) as u8);
                        }
                        if tv_vol_resp.hovered() {
                            let wheel: f32 = ctx.input(|i| {
                                i.events
                                    .iter()
                                    .filter_map(|ev| match ev {
                                        egui::Event::MouseWheel { delta, .. } => Some(delta.y),
                                        _ => None,
                                    })
                                    .sum()
                            });
                            if wheel.abs() > 0.01 {
                                let dir: i16 = if wheel > 0.0 { 1 } else { -1 };
                                next_tv_vol = Some((cur_tv_vol as i16 + dir * step).clamp(0, 100) as u8);
                            }
                        }

                        if ui
                            .add(
                                egui::Button::new(RichText::new("+").strong().size(13.0).color(p.text))
                                    .fill(p.surface)
                                    .stroke(Stroke::new(1.0, p.border))
                                    .corner_radius(CornerRadius::same(5))
                                    .min_size(vec2(24.0, 26.0)),
                            )
                            .on_hover_text("TV Volume +1 (Shift: +5)")
                            .clicked()
                        {
                            next_tv_vol = Some((cur_tv_vol as i16 + step).clamp(0, 100) as u8);
                        }

                        let tv_vol_txt = if self.tv_muted {
                            "MUTE".to_string()
                        } else {
                            format!("{cur_tv_vol:>2}")
                        };
                        ui.label(
                            RichText::new(tv_vol_txt)
                                .monospace()
                                .strong()
                                .size(11.5)
                                .color(if self.tv_muted { p.danger } else { p.text_secondary }),
                        );

                        if let Some(nv) = next_tv_vol {
                            self.queue_tv_volume(nv);
                        }
                    }

                    ui.add_space(6.0);
                    self.draw_stream_telemetry(ui);

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let is_playing = self.playback_state == "PLAYING";
                        let is_err = self.playback_state == "ERROR" || self.playback_state == "TV_OFFLINE";
                        let (fg, bg, bd) = if is_playing {
                            (p.accent, p.accent_subtle, p.selected_border)
                        } else if is_err {
                            (p.danger, p.danger_bg, p.danger)
                        } else {
                            (p.text_secondary, p.surface, p.border)
                        };
                        Self::pill(ui, s.playback_state_label(&self.playback_state), fg, bg, bd);

                        if self.current_media.is_some() {
                            ui.add_space(6.0);
                            let pull_btn = egui::Button::new(
                                RichText::new(s.handoff_pull_pc)
                                    .size(11.0)
                                    .strong()
                                    .color(p.accent),
                            )
                            .fill(p.surface)
                            .stroke(Stroke::new(1.0, p.selected_border))
                            .corner_radius(CornerRadius::same(7))
                            .min_size(vec2(86.0, 26.0));
                            if ui.add(pull_btn).on_hover_text(s.tip_pull_pc).clicked() {
                                self.pull_to_pc();
                            }
                        }
                    });
                });
            });

        // =====================================================================
        // MAIN WORKSPACE
        // =====================================================================
        egui::CentralPanel::default()
            .frame(Frame::new().fill(p.background).inner_margin(Margin::symmetric(16, 12)))
            .show(root, |ui| {
                // CARD 1: Target Smart TV (Saved Home TVs)
                self.card_frame().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (ic_r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        icons::draw(ui.painter(), ic_r, Icon::Cast, p.accent);
                        ui.label(RichText::new(s.sec_tv).strong().color(p.text));
                        if self.discovering || self.probing_ip {
                            ui.spinner();
                        }
                        if !self.devices.is_empty() {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                Self::pill(
                                    ui,
                                    &format!("{}: {} TV", s.saved_tvs_label, self.devices.len()),
                                    p.accent,
                                    p.accent_subtle,
                                    p.selected_border,
                                );
                                match self.tv_online_state {
                                    Some(true) => {
                                        Self::pill(ui, s.tv_badge_online, p.accent, p.accent_subtle, p.selected_border);
                                    }
                                    Some(false) => {
                                        Self::pill(ui, s.tv_badge_offline, p.danger, p.danger_bg, p.danger);
                                    }
                                    None => {}
                                }
                            });
                        }
                    });
                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        let selected_label = self
                            .selected_tv
                            .and_then(|idx| self.devices.get(idx))
                            .map(|d| d.display_label())
                            .unwrap_or_else(|| {
                                if self.discovering {
                                    s.searching_tvs.to_string()
                                } else {
                                    s.no_tv_found.to_string()
                                }
                            });

                        let prev_selected = self.selected_tv;
                        let right_reserve = if self.selected_tv.is_some() { 150.0 } else { 116.0 };
                        egui::ComboBox::from_id_salt("tv_selector")
                            .selected_text(selected_label)
                            .width((ui.available_width() - right_reserve).max(200.0))
                            .show_ui(ui, |ui| {
                                for (idx, dev) in self.devices.iter().enumerate() {
                                    ui.selectable_value(&mut self.selected_tv, Some(idx), dev.display_label());
                                }
                            });
                        if self.selected_tv != prev_selected {
                            self.persist_tvs();
                            self.probe_selected_tv_online_async();
                        }

                        if ui
                            .add_enabled(!self.discovering, egui::Button::new(s.scan_tvs).min_size(vec2(100.0, 26.0)))
                            .on_hover_text(s.tip_scan)
                            .clicked()
                        {
                            self.discover_tvs_async(false);
                        }

                        if let Some(sel_idx) = self.selected_tv
                            && icons::icon_button(
                                ui,
                                Icon::Clear,
                                s.tip_delete_tv,
                                26.0,
                                p.danger,
                                p.surface,
                                p.hover,
                                p.border,
                            )
                            .clicked()
                        {
                            let removed = self.devices.remove(sel_idx);
                            self.selected_tv = if self.devices.is_empty() {
                                None
                            } else {
                                Some(sel_idx.min(self.devices.len() - 1))
                            };
                            self.persist_tvs();
                            self.push_log(format!("Removed saved TV: {}", removed.display_label()));
                        }
                    });

                    ui.add_space(5.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(s.manual_ip_label).small().color(p.muted));
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut self.manual_ip)
                                .hint_text(s.manual_ip_hint)
                                .desired_width(165.0),
                        );
                        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if (ui
                            .add_enabled(!self.probing_ip, egui::Button::new(s.connect_ip))
                            .clicked()
                            || enter)
                            && !self.manual_ip.trim().is_empty()
                        {
                            self.probe_manual_ip_async();
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add_enabled(!self.discovering, egui::Button::new(s.refresh_all_tvs))
                                .on_hover_text(s.tip_refresh_all)
                                .clicked()
                            {
                                self.discover_tvs_async(true);
                            }
                            if !self.devices.is_empty()
                                && ui.add_enabled(!self.discovering, egui::Button::new(s.clear_all_tvs)).clicked()
                            {
                                self.devices.clear();
                                self.selected_tv = None;
                                self.tv_online_state = None;
                                self.tv_offline_banner = None;
                                self.persist_tvs();
                                self.push_log("Cleared all saved home TVs.".to_string());
                            }
                        });
                    });

                    if let Some(banner) = &self.tv_offline_banner {
                        ui.add_space(6.0);
                        Frame::new()
                            .fill(p.danger_bg)
                            .stroke(Stroke::new(1.0, p.danger))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(RichText::new("⚠").strong().color(p.danger));
                                    ui.label(RichText::new(banner).small().strong().color(p.danger));
                                });
                            });
                    }
                });

                ui.add_space(8.0);

                // CARD 2: Media & Subtitles Drop Zone
                self.card_frame().show(ui, |ui| {
                    let mut load_recent_path: Option<PathBuf> = None;
                    let mut clear_recent_history = false;
                    let mut jump_chapter_sec: Option<f64> = None;
                    let mut do_skip_intro = false;
                    let mut ep_step: isize = 0;

                    ui.horizontal(|ui| {
                        let (ic_r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        icons::draw(ui.painter(), ic_r, Icon::Folder, p.accent);
                        ui.label(RichText::new(s.sec_media).strong().color(p.text));

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            // Web Stream / Browser Cast modal trigger (Ctrl+U)
                            let web_btn = ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(s.web_stream_btn)
                                            .small()
                                            .color(p.accent),
                                    ),
                                )
                                .on_hover_text(s.tip_web_stream_btn);
                            if web_btn.clicked() {
                                self.show_web_stream_modal = true;
                                self.web_stream_notice = None;
                            }

                            // Recent Videos quick menu
                            ui.menu_button(RichText::new(s.recent_videos_btn).small(), |ui| {
                                ui.set_min_width(260.0);
                                if self.prefs.recent_files.is_empty() {
                                    ui.label(RichText::new(s.recent_videos_empty).small().color(p.muted));
                                } else {
                                    for raw in &self.prefs.recent_files {
                                        let path = PathBuf::from(raw);
                                        let fname = path.file_name().unwrap_or_default().to_string_lossy();
                                        let rtag = self
                                            .prefs
                                            .get_resume_position(&path)
                                            .map(|t| format!("  [{}]", format_hms(t)))
                                            .unwrap_or_default();
                                        if ui.button(format!("{fname}{rtag}")).clicked() {
                                            load_recent_path = Some(path);
                                            ui.close();
                                        }
                                    }
                                    ui.separator();
                                    if ui.button(s.recent_videos_clear).clicked() {
                                        clear_recent_history = true;
                                        ui.close();
                                    }
                                }
                            });

                            // Prev / Next Episode buttons (cached on load — zero per-frame disk I/O)
                            let has_prev = self.cached_adjacent_eps.0.is_some();
                            let has_next = self.cached_adjacent_eps.1.is_some();
                            if has_next || has_prev {
                                if ui
                                    .add_enabled(has_next, egui::Button::new(RichText::new("⏭").small()))
                                    .on_hover_text(s.tip_next_episode)
                                    .clicked()
                                {
                                    ep_step = 1;
                                }
                                if ui
                                    .add_enabled(has_prev, egui::Button::new(RichText::new("⏮").small()))
                                    .on_hover_text(s.tip_prev_episode)
                                    .clicked()
                                {
                                    ep_step = -1;
                                }
                            }

                            // Skip Intro & MKV Chapters dropdown
                            if let Some(m) = &self.current_media {
                                if self.is_playback_active()
                                    && ui
                                        .add(egui::Button::new(RichText::new(s.skip_intro_btn).small().color(p.accent)))
                                        .on_hover_text(s.tip_skip_intro)
                                        .clicked()
                                {
                                    do_skip_intro = true;
                                }
                                if m.chapters.len() > 1 {
                                    let ch_lbl = format!("{} ({}) ▾", s.chapters_btn, m.chapters.len());
                                    ui.menu_button(RichText::new(ch_lbl).small(), |ui| {
                                        ui.set_min_width(230.0);
                                        ScrollArea::vertical()
                                            .id_salt("tv_chapters_scroll")
                                            .max_height(260.0)
                                            .auto_shrink([false, true])
                                            .show(ui, |ui| {
                                                let cur_t = self.current_pos_sec;
                                                for ch in &m.chapters {
                                                    let active = cur_t + 0.25 >= ch.start_sec
                                                        && (ch.end_sec <= ch.start_sec || cur_t < ch.end_sec);
                                                    let mark = if active { "✓ " } else { "   " };
                                                    let lbl = format!("{mark}{} · {}", format_hms(ch.start_sec), ch.title);
                                                    if ui
                                                        .button(RichText::new(lbl).color(if active { p.accent } else { p.text }))
                                                        .clicked()
                                                    {
                                                        jump_chapter_sec = Some(ch.start_sec);
                                                        ui.close();
                                                    }
                                                }
                                            });
                                    });
                                }
                            }
                        });
                    });
                    if let Some(rp) = load_recent_path {
                        self.load_video_file(rp);
                    }
                    if clear_recent_history {
                        self.prefs.recent_files.clear();
                        self.save_prefs();
                    }
                    if ep_step != 0 {
                        self.load_adjacent_episode_smart_tv(ep_step);
                    }
                    if do_skip_intro {
                        self.skip_intro_or_next_chapter();
                    }
                    if let Some(csec) = jump_chapter_sec {
                        if self.controller.is_some() {
                            self.cmd_seek_absolute(csec);
                        } else {
                            self.current_pos_sec = csec;
                        }
                    }
                    ui.add_space(6.0);

                    let drop_rect_w = ui.available_width();
                    let (drop_rect, drop_resp) = ui.allocate_exact_size(vec2(drop_rect_w, 54.0), Sense::click());
                    let hovered = drop_resp.hovered();
                    ui.painter().rect(
                        drop_rect,
                        CornerRadius::same(8),
                        if hovered { p.hover } else { p.surface },
                        Stroke::new(1.2, if hovered { p.accent } else { p.border_strong }),
                        StrokeKind::Inside,
                    );

                    let title_text = self
                        .current_media
                        .as_ref()
                        .map(|m| m.display_name())
                        .unwrap_or_else(|| s.drop_prompt.to_string());
                    let sub_path = self
                        .current_media
                        .as_ref()
                        .map(|m| m.display_subtitle_line());

                    if let Some(full) = sub_path {
                        ui.painter().text(
                            pos2(drop_rect.left() + 14.0, drop_rect.top() + 18.0),
                            Align2::LEFT_CENTER,
                            title_text,
                            FontId::proportional(13.5),
                            p.text,
                        );
                        ui.painter().text(
                            pos2(drop_rect.left() + 14.0, drop_rect.top() + 37.0),
                            Align2::LEFT_CENTER,
                            full,
                            FontId::monospace(10.5),
                            p.muted,
                        );
                    } else {
                        ui.painter().text(
                            drop_rect.center(),
                            Align2::CENTER_CENTER,
                            title_text,
                            FontId::proportional(13.0),
                            p.text_secondary,
                        );
                    }

                    if drop_resp.clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .set_title(s.pick_video_title)
                            .add_filter("Video", VIDEO_EXTS)
                            .pick_file()
                    {
                        self.load_video_file(path);
                    }

                    ui.add_space(6.0);
                    if self.analyzing_media {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(RichText::new(s.analyzing_video).small().color(p.muted));
                        });
                    } else if let Some(m) = &self.current_media {
                        ui.horizontal_wrapped(|ui| {
                            let res = if m.width >= 3800 {
                                format!("4K {}x{}", m.width, m.height)
                            } else if m.width > 0 {
                                format!("{}x{}", m.width, m.height)
                            } else {
                                "?".to_string()
                            };
                            if m.is_live_stream() {
                                Self::pill(ui, s.web_stream_live_badge, p.danger, p.danger_bg, p.danger);
                            }
                            Self::pill(ui, &m.video_codec.to_uppercase(), p.accent, p.accent_subtle, p.selected_border);
                            Self::pill(ui, &res, p.text, p.surface, p.border);
                            if m.is_hdr {
                                Self::pill(ui, "HDR", p.gold, p.gold_bg, p.gold_border);
                            }
                            let (audio_codec_lbl, audio_ch, audio_transcode) = m
                                .audio_track(self.selected_audio)
                                .map(|tr| (tr.codec_name.to_uppercase(), tr.channels, tr.needs_transcode()))
                                .unwrap_or_else(|| {
                                    (m.audio_codec.to_uppercase(), m.audio_channels, m.audio_needs_transcode())
                                });
                            let audio_txt = format!("{audio_codec_lbl} {audio_ch}ch");
                            if audio_transcode {
                                Self::pill(ui, &audio_txt, p.gold, p.gold_bg, p.gold_border);
                                Self::pill(ui, s.dts_transcode_badge, p.gold, p.gold_bg, p.gold_border);
                            } else {
                                Self::pill(ui, &audio_txt, p.text_secondary, p.surface, p.border);
                            }
                            if m.duration > 0.0 {
                                Self::pill(ui, &format_hms(m.duration), p.text_secondary, p.surface, p.border);
                            }
                            if m.audio_tracks.len() > 1 {
                                Self::pill(
                                    ui,
                                    &format!("Audio: {}", m.audio_tracks.len()),
                                    p.accent_secondary,
                                    p.surface,
                                    p.border_strong,
                                );
                            }
                            if !m.embedded_subtitles.is_empty() {
                                Self::pill(
                                    ui,
                                    &format!("MKV: {} sub(s)", m.embedded_subtitles.len()),
                                    p.accent,
                                    p.accent_subtle,
                                    p.selected_border,
                                );
                            }
                            let active_up_dims = compute_tv_upscale_dims(
                                m.width,
                                m.height,
                                self.prefs.tv_upscale.target,
                            );
                            if let Some((uw, uh)) = active_up_dims {
                                let up_lbl = format!(
                                    "★ {} → {uw}×{uh}",
                                    self.gpu_caps.best_tv_backend_label(self.prefs.tv_upscale.quality)
                                );
                                Self::pill(ui, &up_lbl, p.gold, p.gold_bg, p.gold_border);
                            } else {
                                let mode_pill = if m.is_network_stream() {
                                    s.web_stream_relay_badge
                                } else if self.active_bitmap_sub_index().is_some() {
                                    s.subs_bitmap_badge
                                } else if self.prefs.burn_in && self.active_prepared_subtitle().is_some() {
                                    s.burn_in_badge
                                } else if self.prefs.audio_target == AudioTarget::Stereo20 && audio_ch > 2 {
                                    s.stereo_downmix_badge
                                } else if self.prefs.force_ffmpeg
                                    || audio_transcode
                                    || (self.ffmpeg_bin.is_some()
                                        && (!m.embedded_subtitles.is_empty()
                                            || self.selected_audio > 0
                                            || m.mp4_needs_safe_remux().is_some()))
                                {
                                    s.remux_copy_badge
                                } else {
                                    s.direct_play_badge
                                };
                                Self::pill(ui, mode_pill, p.accent_secondary, p.surface, p.border_strong);
                            }
                        });

                        // Contextual 1-Click Low-Res Upscale Decision Banner (Smart TV mode)
                        let m_low_res = m.width >= 160 && m.height >= 120 && m.width <= 1360 && m.height <= 768;
                        let m_path_clone = m.path.clone();
                        let m_w = m.width;
                        let m_h = m.height;
                        if m_low_res
                            && self.prefs.tv_upscale.target == TvUpscaleTarget::Off
                            && self.dismissed_upscale_prompt_path.as_ref() != Some(&m_path_clone)
                        {
                            let mut pick_target: Option<(TvUpscaleTarget, TvUpscaleQuality)> = None;
                            let mut dismiss_tv_prompt = false;
                            ui.add_space(6.0);
                            Frame::new()
                                .fill(p.gold_bg)
                                .stroke(Stroke::new(1.0, p.gold_border))
                                .corner_radius(CornerRadius::same(7))
                                .inner_margin(Margin::symmetric(10, 6))
                                .show(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        let eng = self.gpu_caps.best_tv_backend_label(TvUpscaleQuality::OldRipRescue);
                                        ui.label(
                                            RichText::new(format!(
                                                "✨ {m_w}×{m_h} · {} ({eng})",
                                                s.upscale_prompt_lowres
                                            ))
                                            .small()
                                            .strong()
                                            .color(p.gold),
                                        );
                                        let btn_4k = egui::Button::new(
                                            RichText::new(s.upscale_prompt_yes_4k)
                                                .size(11.0)
                                                .strong()
                                                .color(p.on_accent()),
                                        )
                                        .fill(p.accent)
                                        .corner_radius(CornerRadius::same(5));
                                        if ui.add(btn_4k).clicked() {
                                            pick_target = Some((
                                                TvUpscaleTarget::AutoLowRes4K,
                                                TvUpscaleQuality::OldRipRescue,
                                            ));
                                        }
                                        let btn_1080 = egui::Button::new(
                                            RichText::new(s.upscale_prompt_yes_1080)
                                                .size(11.0)
                                                .color(p.text),
                                        )
                                        .fill(p.surface_elevated)
                                        .stroke(Stroke::new(1.0, p.border_strong))
                                        .corner_radius(CornerRadius::same(5));
                                        if ui.add(btn_1080).clicked() {
                                            pick_target = Some((
                                                TvUpscaleTarget::AutoLowRes1080p,
                                                TvUpscaleQuality::OldRipRescue,
                                            ));
                                        }
                                        if ui.small_button(s.upscale_prompt_no).clicked() {
                                            dismiss_tv_prompt = true;
                                        }
                                    });
                                });
                            if let Some((tgt, qual)) = pick_target {
                                self.prefs.tv_upscale.target = tgt;
                                self.prefs.tv_upscale.quality = qual;
                                self.prefs.tv_upscale.prefer_hevc = self.gpu_caps.hevc_encoder().is_some();
                                self.save_prefs();
                                self.push_log(format!(
                                    "Smart TV Upscale enabled: {} · {} ({})",
                                    tgt.label(),
                                    qual.label(),
                                    self.gpu_caps.best_tv_backend_label(qual)
                                ));
                                if self.is_playback_active() {
                                    self.pending_stream_apply = true;
                                }
                            } else if dismiss_tv_prompt {
                                self.dismissed_upscale_prompt_path = Some(m_path_clone);
                            }
                        }
                    } else {
                        ui.label(RichText::new(s.no_file_selected).small().color(p.muted));
                    }

                    // Audio Track Selector (shown automatically when a video has 2+ audio languages/tracks)
                    let audio_tracks_list: Vec<AudioTrack> = self
                        .current_media
                        .as_ref()
                        .map(|m| m.audio_tracks.clone())
                        .unwrap_or_default();
                    if audio_tracks_list.len() > 1 {
                        ui.add_space(5.0);
                        ui.horizontal(|ui| {
                            let (ic_r, _) = ui.allocate_exact_size(vec2(15.0, 15.0), Sense::hover());
                            icons::draw(ui.painter(), ic_r, Icon::Audio, p.accent_secondary);

                            let cur_label = audio_tracks_list
                                .get(self.selected_audio)
                                .or_else(|| audio_tracks_list.first())
                                .map(|tr| tr.display_label())
                                .unwrap_or_default();
                            let prev_audio = self.selected_audio;
                            egui::ComboBox::from_id_salt("audio_track_selector")
                                .selected_text(cur_label)
                                .width((ui.available_width() - 28.0).max(200.0))
                                .show_ui(ui, |ui| {
                                    for (idx, tr) in audio_tracks_list.iter().enumerate() {
                                        ui.selectable_value(&mut self.selected_audio, idx, tr.display_label());
                                    }
                                });
                            if self.selected_audio != prev_audio {
                                if let Some(tr) = audio_tracks_list.get(self.selected_audio) {
                                    self.push_log(format!("Selected audio track: {}", tr.display_label()));
                                }
                                if self.is_playback_active() {
                                    self.pending_stream_apply = true;
                                }
                            }
                        });
                    }

                    ui.add_space(6.0);
                    let has_active_sub = self.sub_selection != SubSelection::None;
                    let is_bitmap_sub = self.active_bitmap_sub_index().is_some();

                    // Subtitle Row 1: Unified MKV / .srt Track Selector + Browse / Clear
                    ui.horizontal(|ui| {
                        let (ic_r, _) = ui.allocate_exact_size(vec2(15.0, 15.0), Sense::hover());
                        icons::draw(
                            ui.painter(),
                            ic_r,
                            Icon::Subtitles,
                            if has_active_sub { p.accent } else { p.muted },
                        );

                        let embedded_list: Vec<EmbeddedSubtitle> = self
                            .current_media
                            .as_ref()
                            .map(|m| m.embedded_subtitles.clone())
                            .unwrap_or_default();
                        let ext_label: Option<String> = self.external_subtitle.as_ref().map(|sub| {
                            let fname = sub.original_path.file_name().unwrap_or_default().to_string_lossy();
                            format!("[SRT] {fname}")
                        });

                        let selected_sub_text = match self.sub_selection {
                            SubSelection::None => {
                                if self.current_media.is_none() {
                                    s.subs_none.to_string()
                                } else if embedded_list.is_empty() && ext_label.is_none() {
                                    s.subs_not_found.to_string()
                                } else {
                                    s.subs_off.to_string()
                                }
                            }
                            SubSelection::External => ext_label.clone().unwrap_or_else(|| s.subs_none.to_string()),
                            SubSelection::Embedded(idx) => embedded_list
                                .get(idx)
                                .map(|sub| sub.display_label())
                                .unwrap_or_else(|| s.subs_none.to_string()),
                        };

                        let mut new_sel = self.sub_selection;
                        let mut close_sub_combo = false;
                        let right_reserve = if has_active_sub { 166.0 } else { 104.0 };
                        egui::ComboBox::from_id_salt("sub_selector")
                            .selected_text(selected_sub_text)
                            .width((ui.available_width() - right_reserve).max(200.0))
                            .height(320.0)
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                            .show_ui(ui, |ui| {
                                if ui.selectable_value(&mut new_sel, SubSelection::None, s.subs_off).clicked() {
                                    close_sub_combo = true;
                                }
                                if let Some(lbl) = &ext_label
                                    && ui.selectable_value(&mut new_sel, SubSelection::External, lbl).clicked()
                                {
                                    close_sub_combo = true;
                                }
                                for (idx, sub) in embedded_list.iter().enumerate() {
                                    if ui
                                        .selectable_value(&mut new_sel, SubSelection::Embedded(idx), sub.display_label())
                                        .clicked()
                                    {
                                        close_sub_combo = true;
                                    }
                                }
                            });
                        if close_sub_combo {
                            egui::Popup::close_all(ui.ctx());
                        }
                        if new_sel != self.sub_selection {
                            self.select_subtitle(new_sel);
                            if self.is_playback_active() {
                                self.pending_stream_apply = true;
                            }
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button(s.pick_srt).clicked() {
                                let mut dlg = rfd::FileDialog::new()
                                    .set_title(s.pick_srt_title)
                                    .add_filter("SubRip", &["srt"]);
                                if let Some(dir) = self.current_media.as_ref().and_then(|m| m.path.parent()) {
                                    dlg = dlg.set_directory(dir);
                                }
                                if let Some(path) = dlg.pick_file() {
                                    self.load_subtitle_file(path);
                                }
                            }
                            if has_active_sub && ui.button(s.clear_subs).clicked() {
                                self.sub_selection = SubSelection::None;
                                self.extracting_mkv_sub = false;
                                if self.is_playback_active() {
                                    self.pending_stream_apply = true;
                                }
                                self.push_log(s.log_subs_removed.to_string());
                            }
                        });
                    });

                    // Subtitle Row 2: Track encoding/status + Active Style pill + Style button + Apply & Resume
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.add_space(21.0);
                        if self.extracting_mkv_sub {
                            ui.spinner();
                            ui.label(RichText::new(s.subs_extracting).small().color(p.muted));
                        } else if is_bitmap_sub {
                            Self::pill(ui, s.subs_bitmap_badge, p.gold, p.gold_bg, p.gold_border);
                        } else if let Some(prep) = self.active_prepared_subtitle() {
                            Self::pill(
                                ui,
                                &format!("{} -> UTF-8", prep.detected_encoding),
                                p.accent,
                                p.accent_subtle,
                                p.selected_border,
                            );
                        } else if let Some(err) = &self.sub_error_note {
                            ui.label(RichText::new(err).small().color(p.danger));
                        }

                        if is_bitmap_sub {
                            Self::pill(ui, s.sub_style_bitmap_locked, p.muted, p.surface, p.border);
                        } else if self.prefs.burn_in {
                            let badge = format!(
                                "{}: {}",
                                s.burn_in_badge,
                                self.prefs.subtitle_style.summary_badge()
                            );
                            Self::pill(ui, &badge, p.accent, p.accent_subtle, p.selected_border);
                        } else {
                            Self::pill(ui, s.sub_style_tv_default, p.muted, p.surface, p.border);
                        }

                        let mut trigger_resume = false;
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let style_resp = ui.button(s.sub_style_btn);
                            if style_resp
                                .on_hover_text(if is_bitmap_sub {
                                    s.sub_style_tip_bitmap
                                } else {
                                    s.sub_style_tip_tv_mode
                                })
                                .clicked()
                            {
                                self.show_sub_style_modal = true;
                            }

                            if self.pending_stream_apply && self.is_playback_active() {
                                let lbl = format!(
                                    "{} ({})",
                                    s.sub_style_apply_resume,
                                    format_hms(self.current_pos_sec.max(0.0))
                                );
                                let resume_btn = egui::Button::new(
                                    RichText::new(lbl).strong().size(11.5).color(p.on_accent()),
                                )
                                .fill(p.accent)
                                .stroke(Stroke::new(1.0, p.accent))
                                .corner_radius(CornerRadius::same(6));
                                if ui.add(resume_btn).clicked() {
                                    trigger_resume = true;
                                }
                            }
                        });
                        if trigger_resume {
                            self.apply_and_resume();
                        }
                    });
                });

                ui.add_space(8.0);

                // CARD 3: Stream & FFmpeg Options
                self.card_frame().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(s.sec_stream).strong().color(p.text));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if self.ffmpeg_bin.is_some() && self.ffprobe_bin.is_some() {
                                Self::pill(ui, s.ffmpeg_ready, p.accent, p.accent_subtle, p.selected_border);
                                if self.hw_accel.is_gpu() {
                                    Self::pill(ui, self.hw_accel.label(), p.accent_secondary, p.surface, p.border_strong);
                                }
                            } else if ui
                                .add(
                                    egui::Button::new(RichText::new(s.ffmpeg_missing_btn).color(p.gold))
                                        .fill(p.gold_bg)
                                        .stroke(Stroke::new(1.0, p.gold_border)),
                                )
                                .clicked()
                            {
                                self.open_ffmpeg_confirm_modal();
                            }
                        });
                    });
                    ui.add_space(4.0);

                    let mut changed = false;
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut self.prefs.burn_in, s.burn_in_label).changed() {
                            changed = true;
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let prev_cache = self.prefs.stream_cache_mb;
                            egui::ComboBox::from_id_salt("ram_cache_mb")
                                .selected_text(format!("{} MB", self.prefs.stream_cache_mb))
                                .width(76.0)
                                .show_ui(ui, |ui| {
                                    for &mb in &[16u32, 32, 64, 128, 256] {
                                        ui.selectable_value(
                                            &mut self.prefs.stream_cache_mb,
                                            mb,
                                            format!("{mb} MB"),
                                        );
                                    }
                                });
                            if self.prefs.stream_cache_mb != prev_cache {
                                changed = true;
                            }
                            ui.label(RichText::new(s.cache_label).small().color(p.muted))
                                .on_hover_text(s.cache_tip);
                        });
                    });
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut self.prefs.force_ffmpeg, s.force_remux_label).changed() {
                            changed = true;
                        }
                        ui.add_space(10.0);
                        ui.label(RichText::new(s.audio_label).small().color(p.muted));
                        let prev_a = self.prefs.audio_target;
                        egui::ComboBox::from_id_salt("audio_codec")
                            .selected_text(match self.prefs.audio_target {
                                AudioTarget::Ac3 => "AC3 5.1",
                                AudioTarget::Aac => "AAC",
                                AudioTarget::Stereo20 => s.audio_stereo_tv_label,
                            })
                            .width(96.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.prefs.audio_target, AudioTarget::Ac3, "AC3 5.1");
                                ui.selectable_value(&mut self.prefs.audio_target, AudioTarget::Aac, "AAC");
                                ui.selectable_value(
                                    &mut self.prefs.audio_target,
                                    AudioTarget::Stereo20,
                                    s.audio_stereo_tv_label,
                                );
                            });
                        if self.prefs.audio_target != prev_a {
                            changed = true;
                        }

                        ui.add_space(8.0);
                        ui.label(RichText::new(s.container_label).small().color(p.muted));
                        let prev_c = self.prefs.container_format;
                        egui::ComboBox::from_id_salt("container_fmt")
                            .selected_text(match self.prefs.container_format {
                                ContainerFormat::Matroska => "Matroska",
                                ContainerFormat::MpegTs => "MPEG-TS",
                            })
                            .width(88.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.prefs.container_format, ContainerFormat::Matroska, "Matroska");
                                ui.selectable_value(&mut self.prefs.container_format, ContainerFormat::MpegTs, "MPEG-TS");
                            });
                        if self.prefs.container_format != prev_c {
                            changed = true;
                        }
                    });
                    ui.horizontal(|ui| {
                        if ui
                            .checkbox(&mut self.prefs.auto_next_episode, s.auto_next_label)
                            .changed()
                        {
                            self.save_prefs();
                        }
                        ui.add_space(12.0);
                        if ui
                            .checkbox(&mut self.prefs.hdr_tonemap_burn_in, s.hdr_tonemap_burn_in_label)
                            .changed()
                        {
                            changed = true;
                        }
                    });
                    // Smart TV AI / GPU Upscaling row (probed dynamically per GPU & FFmpeg build;
                    // automatically grayed out when the loaded video is already native 4K or skipped by rule)
                    ui.add_space(2.0);
                    let loaded_dims = self
                        .current_media
                        .as_ref()
                        .filter(|m| m.width > 0 && m.height > 0)
                        .map(|m| (m.width, m.height));
                    let is_native_4k_loaded = loaded_dims.is_some_and(|(w, h)| w >= 3760 || h >= 2080);
                    let active_upscale_dims = loaded_dims
                        .and_then(|(w, h)| compute_tv_upscale_dims(w, h, self.prefs.tv_upscale.target));
                    let engine_controls_enabled = !is_native_4k_loaded
                        && (loaded_dims.is_none() || active_upscale_dims.is_some());

                    ui.horizontal_wrapped(|ui| {
                        // Target selector: disabled (grayed out) when loaded video is already native 4K
                        ui.add_enabled_ui(!is_native_4k_loaded, |ui| {
                            ui.label(RichText::new(s.tv_upscale_label).small().color(p.muted));
                            let prev_t = self.prefs.tv_upscale.target;
                            egui::ComboBox::from_id_salt("tv_upscale_target_cb")
                                .selected_text(self.prefs.tv_upscale.target.label())
                                .width(142.0)
                                .show_ui(ui, |ui| {
                                    for &t in TvUpscaleTarget::ALL {
                                        ui.selectable_value(&mut self.prefs.tv_upscale.target, t, t.label());
                                    }
                                });
                            if self.prefs.tv_upscale.target != prev_t {
                                changed = true;
                            }
                        });

                        if self.prefs.tv_upscale.target != TvUpscaleTarget::Off {
                            // Engine & HEVC controls: grayed out whenever upscaling is bypassed for current file
                            ui.add_enabled_ui(engine_controls_enabled, |ui| {
                                ui.add_space(6.0);
                                ui.label(RichText::new(s.tv_upscale_quality_label).small().color(p.muted));
                                let prev_q = self.prefs.tv_upscale.quality;
                                egui::ComboBox::from_id_salt("tv_upscale_quality_cb")
                                    .selected_text(self.prefs.tv_upscale.quality.label())
                                    .width(172.0)
                                    .show_ui(ui, |ui| {
                                        for &q in TvUpscaleQuality::ALL {
                                            ui.selectable_value(&mut self.prefs.tv_upscale.quality, q, q.label());
                                        }
                                    });
                                if self.prefs.tv_upscale.quality != prev_q {
                                    changed = true;
                                }

                                let hevc_enc = self.gpu_caps.hevc_encoder();
                                let hevc_tip = if let Some(enc) = hevc_enc {
                                    format!("Hardware HEVC encoder detected: {enc} (crisper 4K upscaled detail)")
                                } else {
                                    "No hardware HEVC encoder detected — will use H.264 automatically.".to_string()
                                };
                                if ui
                                    .add_enabled(
                                        hevc_enc.is_some(),
                                        egui::Checkbox::new(
                                            &mut self.prefs.tv_upscale.prefer_hevc,
                                            s.tv_upscale_hevc_label,
                                        ),
                                    )
                                    .on_hover_text(hevc_tip)
                                    .changed()
                                {
                                    changed = true;
                                }
                            });

                            let backend = self.gpu_caps.best_tv_backend(self.prefs.tv_upscale.quality);
                            let backend_lbl = self.gpu_caps.best_tv_backend_label(self.prefs.tv_upscale.quality);

                            if is_native_4k_loaded {
                                Self::pill(
                                    ui,
                                    "Skipped · Native 4K (Untouched)",
                                    p.muted,
                                    p.surface,
                                    p.border,
                                );
                            } else if let Some((uw, uh)) = active_upscale_dims {
                                let active_preview = format!("★ ACTIVE · {backend_lbl} → {uw}×{uh}");
                                Self::pill(
                                    ui,
                                    &active_preview,
                                    if backend.is_neural_or_hw_sr() { p.gold } else { p.accent },
                                    if backend.is_neural_or_hw_sr() { p.gold_bg } else { p.accent_subtle },
                                    if backend.is_neural_or_hw_sr() { p.gold_border } else { p.selected_border },
                                );
                            } else if let Some((sw, sh)) = loaded_dims {
                                let standby_lbl = format!("Standby · {sw}×{sh} (Skipped by rule)");
                                Self::pill(
                                    ui,
                                    &standby_lbl,
                                    p.muted,
                                    p.surface,
                                    p.border,
                                );
                            } else {
                                let ready_lbl = format!("Ready · {backend_lbl}");
                                Self::pill(
                                    ui,
                                    &ready_lbl,
                                    p.text_secondary,
                                    p.surface_elevated,
                                    p.border,
                                );
                            }

                            if cfg!(windows)
                                && engine_controls_enabled
                                && self.gpu_caps.can_upgrade_ffmpeg_for_vulkan_ai()
                            {
                                if ui
                                    .small_button(RichText::new(s.tv_upscale_upgrade_ffmpeg).color(p.accent))
                                    .on_hover_text("Downloads FFmpeg Full (with libplacebo + Vulkan) to unlock real-time FSRCNNX / ArtCNN neural shaders for Smart TV casting.")
                                    .clicked()
                                {
                                    self.open_ffmpeg_upgrade_modal();
                                }
                            }
                        } else if is_native_4k_loaded {
                            Self::pill(
                                ui,
                                "Native 4K (No upscale needed)",
                                p.muted,
                                p.surface,
                                p.border,
                            );
                        }
                    });
                    if changed {
                        self.save_prefs();
                        if self.is_playback_active() {
                            self.pending_stream_apply = true;
                        }
                    }
                });

                // OPTIONAL EVENT LOG DRAWER (Selectable TextEdit with native Ctrl+C + Copy All button)
                if self.prefs.show_log {
                    ui.add_space(8.0);
                    Frame::new()
                        .fill(p.panel)
                        .stroke(Stroke::new(1.0, p.border))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(s.log_title).small().strong().color(p.muted));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.small_button(s.clear_subs).clicked() {
                                        self.logs.clear();
                                    }
                                    let copied_recent = self
                                        .log_copied_at
                                        .map(|t| t.elapsed() < Duration::from_secs(2))
                                        .unwrap_or(false);
                                    let copy_lbl = if copied_recent { "Copied ✓" } else { "Copy All" };
                                    if ui
                                        .small_button(
                                            RichText::new(copy_lbl).color(if copied_recent {
                                                p.accent
                                            } else {
                                                p.text_secondary
                                            }),
                                        )
                                        .on_hover_text("Copy entire Event Log to clipboard (or select lines & press Ctrl+C)")
                                        .clicked()
                                    {
                                        ctx.copy_text(self.logs.join("\n"));
                                        self.log_copied_at = Some(Instant::now());
                                    }
                                });
                            });
                            ui.add_space(3.0);
                            ScrollArea::vertical()
                                .stick_to_bottom(true)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    let log_buf = self.logs.join("\n");
                                    let mut read_only = log_buf.as_str();
                                    let te = egui::TextEdit::multiline(&mut read_only)
                                        .font(FontId::monospace(11.0))
                                        .text_color(p.text_secondary)
                                        .background_color(Color32::TRANSPARENT)
                                        .frame(Frame::NONE)
                                        .desired_rows(1)
                                        .desired_width(f32::INFINITY);
                                    let resp = ui.add(te);
                                    resp.context_menu(|ui| {
                                        if ui.button("Copy All").clicked() {
                                            ctx.copy_text(log_buf.clone());
                                            self.log_copied_at = Some(Instant::now());
                                            ui.close();
                                        }
                                        if ui.button(s.clear_subs).clicked() {
                                            self.logs.clear();
                                            ui.close();
                                        }
                                    });
                                });
                        });
                }
            });
        }

        // Visual drag-and-drop overlay
        if !ctx.input(|i| i.raw.hovered_files.is_empty()) {
            let screen_rect = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("drop_overlay"),
            ));
            painter.rect_filled(screen_rect, 0.0, Color32::from_black_alpha(165));
            painter.rect_stroke(
                screen_rect.shrink(18.0),
                14.0,
                Stroke::new(2.0, p.accent),
                StrokeKind::Inside,
            );
            painter.text(
                screen_rect.center(),
                Align2::CENTER_CENTER,
                s.drop_overlay,
                FontId::proportional(22.0),
                Color32::WHITE,
            );
        }

        self.draw_ffmpeg_modal(&ctx);
        self.draw_mpv_modal(&ctx);
        self.draw_subtitle_style_modal(&ctx);
        self.draw_web_stream_modal(&ctx);
        if !hide_chrome_for_fs {
            draw_borderless_chrome(&ctx, &self.palette);
        }
        self.maybe_capture_screenshot(&ctx);
    }
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 { (x as f32 + (y as f32 - x as f32) * t).round() as u8 };
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

#[allow(clippy::too_many_arguments)]
fn paint_traffic_dot(
    painter: &egui::Painter,
    center: Pos2,
    dot_r: f32,
    base_col: Color32,
    is_focused: bool,
    cluster_hovered: bool,
    hovered: bool,
    kind: u8,
    p: &Palette,
) {
    let glyph_col = if p.is_light {
        Color32::from_rgb(24, 34, 38)
    } else {
        Color32::from_rgb(12, 16, 18)
    };
    let fill = if !is_focused && !cluster_hovered {
        p.surface
    } else if hovered {
        lerp_color(base_col, Color32::WHITE, 0.20)
    } else {
        base_col
    };
    let border = if !is_focused && !cluster_hovered {
        p.border_strong
    } else {
        Color32::from_rgba_unmultiplied(0, 0, 0, if p.is_light { 45 } else { 90 })
    };
    painter.circle_filled(center, dot_r, fill);
    painter.circle_stroke(center, dot_r, Stroke::new(0.8, border));

    if cluster_hovered {
        let st = Stroke::new(1.25, glyph_col);
        match kind {
            // Close (×)
            0 => {
                let d = 2.4;
                painter.line_segment(
                    [pos2(center.x - d, center.y - d), pos2(center.x + d, center.y + d)],
                    st,
                );
                painter.line_segment(
                    [pos2(center.x - d, center.y + d), pos2(center.x + d, center.y - d)],
                    st,
                );
            }
            // Minimize (−)
            1 => {
                let d = 2.9;
                painter.line_segment([pos2(center.x - d, center.y), pos2(center.x + d, center.y)], st);
            }
            // Maximize / Restore (⤢)
            _ => {
                let d = 2.3;
                painter.line_segment(
                    [pos2(center.x - d, center.y + d), pos2(center.x + d, center.y - d)],
                    st,
                );
                painter.line_segment(
                    [pos2(center.x + d - 2.0, center.y - d), pos2(center.x + d, center.y - d)],
                    st,
                );
                painter.line_segment(
                    [pos2(center.x + d, center.y - d), pos2(center.x + d, center.y - d + 2.0)],
                    st,
                );
                painter.line_segment(
                    [pos2(center.x - d, center.y + d), pos2(center.x - d + 2.0, center.y + d)],
                    st,
                );
                painter.line_segment(
                    [pos2(center.x - d, center.y + d - 2.0), pos2(center.x - d, center.y + d)],
                    st,
                );
            }
        }
    }
}

/// Draws a crisp 1px outer border, bottom-right resize grip, and enables 8-direction native
/// OS window resizing on all edges and corners for the borderless window.
fn draw_borderless_chrome(ctx: &egui::Context, p: &Palette) {
    let is_maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    if is_maximized {
        return;
    }
    let rect = ctx.content_rect();
    let fg_painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("txcaster_borderless_frame"),
    ));
    fg_painter.rect_stroke(rect, 0.0, Stroke::new(1.0, p.border_strong), StrokeKind::Inside);

    // Subtle bottom-right resize grip lines (TxPlayer style)
    let grip_col = Color32::from_rgba_unmultiplied(p.muted.r(), p.muted.g(), p.muted.b(), 120);
    for offset in [4.0_f32, 8.0, 12.0] {
        fg_painter.line_segment(
            [
                pos2(rect.right() - offset, rect.bottom() - 2.0),
                pos2(rect.right() - 2.0, rect.bottom() - offset),
            ],
            Stroke::new(1.1, grip_col),
        );
    }

    let Some(pos) = ctx.input(|i| i.pointer.hover_pos().or_else(|| i.pointer.interact_pos())) else {
        return;
    };
    let edge = 6.0;
    let corner = 14.0;
    let near_left = pos.x <= rect.left() + edge;
    let near_right = pos.x >= rect.right() - edge;
    let near_top = pos.y <= rect.top() + edge;
    let near_bottom = pos.y >= rect.bottom() - edge;
    let corner_left = pos.x <= rect.left() + corner;
    let corner_right = pos.x >= rect.right() - corner;
    let corner_top = pos.y <= rect.top() + corner;
    let corner_bottom = pos.y >= rect.bottom() - corner;

    let dir = if corner_left && corner_top {
        Some(ResizeDirection::NorthWest)
    } else if corner_right && corner_top {
        Some(ResizeDirection::NorthEast)
    } else if corner_left && corner_bottom {
        Some(ResizeDirection::SouthWest)
    } else if corner_right && corner_bottom {
        Some(ResizeDirection::SouthEast)
    } else if near_left {
        Some(ResizeDirection::West)
    } else if near_right {
        Some(ResizeDirection::East)
    } else if near_top {
        Some(ResizeDirection::North)
    } else if near_bottom {
        Some(ResizeDirection::South)
    } else {
        None
    };

    if let Some(d) = dir {
        let cursor = match d {
            ResizeDirection::NorthWest | ResizeDirection::SouthEast => CursorIcon::ResizeNwSe,
            ResizeDirection::NorthEast | ResizeDirection::SouthWest => CursorIcon::ResizeNeSw,
            ResizeDirection::West | ResizeDirection::East => CursorIcon::ResizeHorizontal,
            ResizeDirection::North | ResizeDirection::South => CursorIcon::ResizeVertical,
        };
        ctx.set_cursor_icon(cursor);
        if ctx.input(|i| i.pointer.primary_pressed()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(d));
        }
    }
}

fn format_ch_layout(ch: i64) -> String {
    match ch {
        1 => "1.0".to_string(),
        2 => "2.0".to_string(),
        6 => "5.1".to_string(),
        8 => "7.1".to_string(),
        other => format!("{other}ch"),
    }
}

/// Natural alphanumeric comparator so `S01E2.mp4` sorts before `S01E10.mp4`.
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();
    loop {
        match (ia.peek(), ib.peek()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(&ca), Some(&cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(&c) = ia.peek() {
                    if c.is_ascii_digit() {
                        na.push(c);
                        ia.next();
                    } else {
                        break;
                    }
                }
                let mut nb = String::new();
                while let Some(&c) = ib.peek() {
                    if c.is_ascii_digit() {
                        nb.push(c);
                        ib.next();
                    } else {
                        break;
                    }
                }
                let va = na.trim_start_matches('0');
                let vb = nb.trim_start_matches('0');
                let ord = va.len().cmp(&vb.len()).then_with(|| va.cmp(vb));
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(&ca), Some(&cb)) => {
                let ord = ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase());
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
                ia.next();
                ib.next();
            }
        }
    }
}

fn list_sorted_videos_in_dir(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut vids: Vec<PathBuf> = fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|de| de.path()))
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| VIDEO_EXTS.iter().any(|ext| e.eq_ignore_ascii_case(ext)))
                    .unwrap_or(false)
        })
        .collect();
    vids.sort_by(|a, b| {
        let na = a.file_name().unwrap_or_default().to_string_lossy();
        let nb = b.file_name().unwrap_or_default().to_string_lossy();
        natural_cmp(&na, &nb)
    });
    vids
}

fn find_adjacent_video(current: &std::path::Path, step: isize) -> Option<PathBuf> {
    let dir = current.parent()?;
    let vids = list_sorted_videos_in_dir(dir);
    let idx = vids.iter().position(|p| p == current)?;
    let target = idx as isize + step;
    if target >= 0 && (target as usize) < vids.len() {
        Some(vids[target as usize].clone())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_natural_sort_episode_order() {
        let mut list = vec!["Show_S01E10.mp4", "Show_S01E2.mp4", "Show_S01E1.mp4"];
        list.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(list, vec!["Show_S01E1.mp4", "Show_S01E2.mp4", "Show_S01E10.mp4"]);
    }

    #[test]
    fn test_event_log_readonly_textedit_ctrl_a_and_ctrl_c_copies() {
        let ctx = egui::Context::default();
        let sample_log = "[08:14:28] FFmpeg: Error submitting a packet\n[08:14:29] Line two";
        let te_id = egui::Id::unique("test_log_textedit");

        // Frame 1: render TextEdit and give it focus
        let mut out1 = ctx.run_ui(egui::RawInput::default(), |ui| {
            let mut ro = sample_log;
            let resp = ui.add(
                egui::TextEdit::multiline(&mut ro)
                    .id(te_id)
                    .desired_rows(6)
                    .desired_width(400.0),
            );
            resp.request_focus();
        });
        out1.textures_delta.clear();

        // Frame 2: send Ctrl+A (Select All) + Event::Copy (Ctrl+C)
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: egui::Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        });
        input.events.push(egui::Event::Copy);

        let mut out = ctx.run_ui(input, |ui| {
            let mut ro = sample_log;
            ui.add(
                egui::TextEdit::multiline(&mut ro)
                    .id(te_id)
                    .desired_rows(6)
                    .desired_width(400.0),
            );
        });
        out.textures_delta.clear();

        let copied: Vec<String> = out
            .platform_output
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                egui::OutputCommand::CopyText(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(copied, vec![sample_log.to_string()]);
    }
}
