use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Frame, Layout, Margin, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, pos2, vec2,
};
use uuid::Uuid;

use crate::APP_VERSION;
use crate::dlna::{
    DLNAController, TVDevice, build_didl_lite, discover_dlna_tvs, probe_tv_by_ip,
};
use crate::ffmpeg::{
    AudioTarget, ContainerFormat, EmbeddedSubtitle, MediaInfo, StreamSession, SubtitleBgStyle,
    SubtitleStyle, detect_os_and_arch, download_and_install_ffmpeg,
    extract_embedded_subtitle_to_srt, find_ffmpeg_binaries, get_ffmpeg_download_plans,
    get_ffmpeg_install_dir, probe_media, read_ttf_family_name,
};
use crate::http_server::{DEFAULT_HTTP_PORT, DLNAHTTPServer};
use crate::i18n::{self, Lang};
use crate::icons::{self, Icon};
use crate::net_utils::{format_hms, get_local_lan_ip};
use crate::prefs::Preferences;
use crate::shell;
use crate::subtitles::{PreparedSubtitle, convert_srt_to_utf8, find_matching_subtitle};
use crate::theme::{self, Palette, ThemeId};

const VIDEO_EXTS: &[&str] = &[
    "mkv", "mp4", "m4v", "avi", "mov", "ts", "m2ts", "webm", "wmv", "mpg", "mpeg",
];

enum AppEvent {
    Log(String),
    TvsDiscovered(Vec<TVDevice>),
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
    CastStarted,
    CastFailed(String),
    PlaybackStatus {
        state: String,
        rel_time: f64,
        tv_duration: f64,
    },
    RequestSeekRestart(f64),
    FfmpegProgress {
        stage: String,
        downloaded: u64,
        total: u64,
    },
    FfmpegDownloadDone(Result<(PathBuf, PathBuf), String>),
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

    server: Option<Arc<DLNAHTTPServer>>,
    temp_dir: PathBuf,

    ffmpeg_bin: Option<PathBuf>,
    ffprobe_bin: Option<PathBuf>,
    ffmpeg_modal: FfmpegModal,
    show_sub_style_modal: bool,

    devices: Vec<TVDevice>,
    selected_tv: Option<usize>,
    discovering: bool,
    manual_ip: String,
    probing_ip: bool,

    current_media: Option<MediaInfo>,
    analyzing_media: bool,
    external_subtitle: Option<PreparedSubtitle>,
    extracted_mkv_subtitle: Option<(usize, PreparedSubtitle)>,
    sub_selection: SubSelection,
    extracting_mkv_sub: bool,
    sub_error_note: Option<String>,

    controller: Option<DLNAController>,
    playback_state: String,
    current_pos_sec: f64,
    total_dur_sec: f64,
    stream_offset_sec: f64,
    slider_dragging: bool,
    last_poll: Instant,
    poll_in_flight: bool,
    pending_stream_apply: bool,
    pending_resume_after_extract: Option<f64>,

    autoplay_pending: bool,
    context_menu_registered: bool,
    logs: Vec<String>,

    screenshot_out: Option<PathBuf>,
    screenshot_frames: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubSelection {
    None,
    External,
    Embedded(usize),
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
        let (_, _, os_human) = detect_os_and_arch();
        let manual_ip = prefs.last_manual_ip.clone();
        let ready_status = i18n::strings(prefs.lang).status_ready.to_string();

        let mut app = Self {
            tx,
            rx,
            ctx_ref,
            prefs,
            palette,
            ephemeral,
            server,
            temp_dir,
            ffmpeg_bin,
            ffprobe_bin,
            ffmpeg_modal: FfmpegModal::None,
            show_sub_style_modal: false,
            devices: Vec::new(),
            selected_tv: None,
            discovering: false,
            manual_ip,
            probing_ip: false,
            current_media: None,
            analyzing_media: false,
            external_subtitle: None,
            extracted_mkv_subtitle: None,
            sub_selection: SubSelection::None,
            extracting_mkv_sub: false,
            sub_error_note: None,
            controller: None,
            playback_state: ready_status,
            current_pos_sec: 0.0,
            total_dur_sec: 0.0,
            stream_offset_sec: 0.0,
            slider_dragging: false,
            last_poll: Instant::now(),
            poll_in_flight: false,
            pending_stream_apply: false,
            pending_resume_after_extract: None,
            autoplay_pending: cfg.autoplay && cfg.initial_file.is_some(),
            context_menu_registered: shell::is_context_menu_registered(),
            logs: Vec::new(),
            screenshot_out: cfg.screenshot_out,
            screenshot_frames: 0,
        };

        if app.ephemeral {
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

        if let (Some(ff), Some(_fp)) = (&app.ffmpeg_bin, &app.ffprobe_bin) {
            app.push_log(format!("FFmpeg: {}", ff.display()));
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

        if let Some(path) = cfg.initial_file {
            app.load_video_file(path);
        }

        app.discover_tvs_async();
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
        self.manual_ip = "192.168.0.50".to_string();
        self.ffmpeg_bin = Some(PathBuf::from("ffmpeg.exe"));
        self.ffprobe_bin = Some(PathBuf::from("ffprobe.exe"));
        self.current_media = Some(MediaInfo {
            path: PathBuf::from(r"D:\Movies\Dune.Part.Two.2024.2160p.4K.HDR.mkv"),
            duration: 9972.0,
            video_codec: "hevc".to_string(),
            width: 3840,
            height: 2160,
            audio_codec: "dts".to_string(),
            audio_channels: 6,
            file_size: 28_450_000_000,
            embedded_subtitles: vec![
                EmbeddedSubtitle {
                    sub_index: 0,
                    codec_name: "subrip".into(),
                    language: "cze".into(),
                    title: "České titulky".into(),
                    is_default: true,
                    is_forced: false,
                    is_sdh: false,
                    is_text: true,
                },
                EmbeddedSubtitle {
                    sub_index: 1,
                    codec_name: "subrip".into(),
                    language: "eng".into(),
                    title: "English SDH".into(),
                    is_default: false,
                    is_forced: false,
                    is_sdh: true,
                    is_text: true,
                },
            ],
        });
        self.external_subtitle = Some(PreparedSubtitle {
            original_path: PathBuf::from(r"D:\Movies\Dune.Part.Two.2024.2160p.4K.HDR.cs.srt"),
            utf8_path: self.temp_dir.join("subs.srt"),
            detected_encoding: "windows-1250".to_string(),
        });
        self.sub_selection = SubSelection::External;
        self.playback_state = "PLAYING".to_string();
        self.current_pos_sec = 2538.0;
        self.total_dur_sec = 9972.0;
        self.prefs.show_log = true;
        self.logs = vec![
            "[20:14:02] TxCaster v1.0.0 · Windows (64-bit x86_64) · HTTP 192.168.0.231:8200".into(),
            "[20:14:03] SSDP discovered 2 DLNA renderers: Living Room Q80T 65\", OLED55C3".into(),
            "[20:14:08] Subtitles detected: Dune.Part.Two.2024.2160p.4K.HDR.cs.srt (windows-1250 -> UTF-8)".into(),
            "[20:14:09] Casting -> Living Room Q80T 65\" | 4K HEVC (-c:v copy) + DTS -> AC3 5.1 (640k) + CaptionInfoEx".into(),
        ];
    }

    fn save_prefs(&self) {
        if !self.ephemeral {
            self.prefs.save();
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
    // TV Discovery & Manual IP
    // -------------------------------------------------------------------------

    fn discover_tvs_async(&mut self) {
        if self.discovering {
            return;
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
            Self::send_event_bg(&tx, &ctx, AppEvent::TvsDiscovered(devices));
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
                self.external_subtitle = Some(prep);
                self.sub_selection = SubSelection::External;
                self.sub_error_note = None;
                if self.is_playback_active() {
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

        let session = StreamSession {
            token: Uuid::new_v4().simple().to_string()[..12].to_string(),
            media: media.clone(),
            subtitle: active_sub,
            embedded_bitmap_sub: bitmap_sub,
            burn_in: self.prefs.burn_in,
            subtitle_style: self.prefs.subtitle_style.clone(),
            force_ffmpeg: self.prefs.force_ffmpeg,
            audio_target: self.prefs.audio_target,
            container_format: self.prefs.container_format,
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
        let title = media
            .path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();

        let Some(server) = self.server.clone() else {
            self.push_log("HTTP server is not running.".to_string());
            return;
        };

        server.set_session(session.clone());
        let controller = DLNAController::new(device.clone());
        self.controller = Some(controller.clone());
        self.stream_offset_sec = if use_ff { start_sec } else { 0.0 };

        let lan_ip = get_local_lan_ip(&device.host).to_string();
        let Some(video_url) = server.get_video_url(&lan_ip, start_sec) else {
            return;
        };
        let sub_url = server.get_subtitle_url(&lan_ip);

        let mode_desc = if session.embedded_bitmap_sub.is_some() {
            "FFmpeg Bitmap Subtitle Overlay Burn-in"
        } else if session.burn_in && session.subtitle.is_some() {
            "FFmpeg Burn-in"
        } else if use_ff {
            "FFmpeg Remux (-c:v copy)"
        } else {
            "Direct Play (HTTP Range)"
        };

        self.push_log(format!("Casting -> {} | {mode_desc}", device.friendly_name));
        self.push_log(format!("Stream URL: {video_url}"));
        if let Some(su) = &sub_url {
            self.push_log(format!("Subtitles URL: {su}"));
        }

        let didl = build_didl_lite(
            &title,
            &video_url,
            &mime,
            media.duration,
            file_size,
            !use_ff,
            sub_url.as_deref(),
        );

        self.playback_state = s.status_connecting.to_string();

        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            let _ = controller.stop();
            if let Err(e) = controller.set_av_transport_uri(&video_url, &didl) {
                Self::send_event_bg(&tx, &ctx, AppEvent::CastFailed(e));
                return;
            }
            if let Err(e) = controller.play() {
                Self::send_event_bg(&tx, &ctx, AppEvent::CastFailed(e));
                return;
            }
            Self::send_event_bg(&tx, &ctx, AppEvent::CastStarted);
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
        thread::spawn(move || {
            let msg = match f(ctrl) {
                Ok(()) => format!("{name} OK"),
                Err(e) => format!("{name} error: {e}"),
            };
            Self::send_event_bg(&tx, &ctx, AppEvent::Log(msg));
        });
    }

    fn cmd_seek_absolute(&mut self, target_sec: f64) {
        let Some(ctrl) = self.controller.clone() else {
            return;
        };
        let Some(sess) = self.server.as_ref().and_then(|s| s.current_session()) else {
            return;
        };
        let clamped = if self.total_dur_sec > 1.0 {
            target_sec.clamp(0.0, self.total_dur_sec - 1.0)
        } else {
            target_sec.max(0.0)
        };
        self.current_pos_sec = clamped;

        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            if !sess.use_ffmpeg() {
                match ctrl.seek(clamped) {
                    Ok(()) => {
                        Self::send_event_bg(&tx, &ctx, AppEvent::Log(format!("Seek -> {}", format_hms(clamped))));
                        return;
                    }
                    Err(e) => {
                        Self::send_event_bg(
                            &tx,
                            &ctx,
                            AppEvent::Log(format!("Native seek failed ({e}), falling back to FFmpeg -ss...")),
                        );
                    }
                }
            }
            Self::send_event_bg(
                &tx,
                &ctx,
                AppEvent::Log(format!("FFmpeg seek -> {}", format_hms(clamped))),
            );
            Self::send_event_bg(&tx, &ctx, AppEvent::RequestSeekRestart(clamped));
        });
    }

    fn maybe_poll_tv(&mut self) {
        if self.ephemeral {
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

        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            let state = ctrl.get_transport_state().unwrap_or_else(|_| "UNKNOWN".to_string());
            let (rel_time, tv_duration) = ctrl.get_position_info().unwrap_or((0.0, 0.0));
            Self::send_event_bg(
                &tx,
                &ctx,
                AppEvent::PlaybackStatus {
                    state,
                    rel_time,
                    tv_duration,
                },
            );
        });
    }

    fn process_events(&mut self) {
        let mut restart_seek: Option<f64> = None;
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                AppEvent::Log(msg) => self.push_log(msg),
                AppEvent::TvsDiscovered(devices) => {
                    self.discovering = false;
                    self.devices = devices;
                    let s = i18n::strings(self.prefs.lang);
                    if self.devices.is_empty() {
                        self.selected_tv = None;
                        self.push_log(s.log_none_found.to_string());
                    } else {
                        self.selected_tv = Some(0);
                        let names: Vec<String> = self.devices.iter().map(|d| d.friendly_name.clone()).collect();
                        self.push_log(format!("Found {} TV(s): {}", self.devices.len(), names.join(", ")));
                        if self.autoplay_pending && self.current_media.is_some() {
                            self.autoplay_pending = false;
                            self.cast_to_tv(0.0);
                        }
                    }
                }
                AppEvent::ManualTvProbed(ip, dev_opt) => {
                    self.probing_ip = false;
                    if let Some(dev) = dev_opt {
                        let label = dev.display_label();
                        let loc = dev.location.clone();
                        if let Some(idx) = self
                            .devices
                            .iter()
                            .position(|d| d.av_transport_url == dev.av_transport_url)
                        {
                            self.selected_tv = Some(idx);
                        } else {
                            self.devices.insert(0, dev);
                            self.selected_tv = Some(0);
                        }
                        self.push_log(format!("Connected: {label} ({loc})"));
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
                    self.total_dur_sec = info.duration;
                    self.current_pos_sec = 0.0;
                    self.extracted_mkv_subtitle = None;
                    self.extracting_mkv_sub = false;
                    self.pending_stream_apply = false;
                    self.pending_resume_after_extract = None;
                    self.push_log(info.summary());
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

                    if self.autoplay_pending && self.selected_tv.is_some() && !self.extracting_mkv_sub {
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
                AppEvent::CastStarted => {
                    self.playback_state = "PLAYING".to_string();
                    self.last_poll = Instant::now();
                    let s = i18n::strings(self.prefs.lang);
                    self.push_log(s.log_playback_started.to_string());
                }
                AppEvent::CastFailed(err) => {
                    let s = i18n::strings(self.prefs.lang);
                    self.playback_state = s.status_cast_error.to_string();
                    self.push_log(format!("Cast error: {err}"));
                }
                AppEvent::PlaybackStatus {
                    state,
                    rel_time,
                    tv_duration,
                } => {
                    self.poll_in_flight = false;
                    if state != "UNKNOWN" {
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
                    if !self.slider_dragging {
                        let pos = rel_time + self.stream_offset_sec;
                        self.current_pos_sec = if self.total_dur_sec > 0.0 {
                            pos.min(self.total_dur_sec)
                        } else {
                            pos
                        };
                    }
                }
                AppEvent::RequestSeekRestart(sec) => {
                    restart_seek = Some(sec);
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
        let max_val = self.total_dur_sec.max(1.0);
        let frac = (self.current_pos_sec / max_val).clamp(0.0, 1.0) as f32;

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format_hms(self.current_pos_sec))
                    .monospace()
                    .size(11.5)
                    .color(p.text_secondary),
            );

            let bar_w = (ui.available_width() - 74.0).max(120.0);
            let (rect, resp) = ui.allocate_exact_size(vec2(bar_w, 20.0), Sense::click_and_drag());
            let track_h = 5.0;
            let track = egui::Rect::from_center_size(rect.center(), vec2(rect.width(), track_h));

            let painter = ui.painter();
            painter.rect_filled(track, 3.0, p.surface_elevated);
            let fill_w = track.width() * frac;
            if fill_w > 0.5 {
                let filled = egui::Rect::from_min_size(track.min, vec2(fill_w, track_h));
                painter.rect_filled(filled, 3.0, p.accent);
            }

            let knob_x = track.left() + fill_w;
            let knob_r = if resp.hovered() || resp.dragged() { 6.5 } else { 5.0 };
            painter.circle_filled(pos2(knob_x, track.center().y), knob_r, p.accent);
            painter.circle_stroke(pos2(knob_x, track.center().y), knob_r, Stroke::new(1.2, p.background));

            if resp.drag_started() {
                self.slider_dragging = true;
            }
            if (resp.dragged() || resp.clicked())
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
                let preview = format_hms(hf * max_val);
                resp.on_hover_text(preview);
            }

            ui.label(
                RichText::new(format_hms(self.total_dur_sec))
                    .monospace()
                    .size(11.5)
                    .color(p.muted),
            );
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

                ui.add_space(8.0);
                Frame::new()
                    .fill(p.surface)
                    .stroke(Stroke::new(1.0, p.border))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.label(RichText::new(s.sub_style_note).small().color(p.muted));
                        if !self.prefs.burn_in {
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
                            let primary_lbl = if self.prefs.burn_in {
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
                                if !self.prefs.burn_in {
                                    enable_burn_in_clicked = true;
                                }
                                apply_resume_clicked = true;
                                close_clicked = true;
                            }
                            if ui.button(s.sub_style_save_only).clicked() {
                                close_clicked = true;
                            }
                        } else if !self.prefs.burn_in {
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
            if active_playback && !apply_resume_clicked {
                self.pending_stream_apply = true;
            }
        }
        if apply_resume_clicked {
            self.apply_and_resume();
        }
    }

    fn maybe_capture_screenshot(&mut self, ctx: &egui::Context) {
        let Some(out_path) = self.screenshot_out.clone() else {
            return;
        };
        self.screenshot_frames += 1;
        if self.screenshot_frames == 16 {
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
        } else if self.screenshot_frames >= 20 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint();
    }
}

impl Drop for TxCasterApp {
    fn drop(&mut self) {
        if let Some(srv) = &self.server {
            srv.shutdown();
        }
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

impl eframe::App for TxCasterApp {
    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = root.ctx().clone();
        self.process_events();
        self.maybe_poll_tv();

        if matches!(self.playback_state.as_str(), "PLAYING" | "PAUSED_PLAYBACK" | "TRANSITIONING")
            || matches!(self.ffmpeg_modal, FfmpegModal::Downloading { .. })
            || self.discovering
        {
            ctx.request_repaint_after(Duration::from_millis(350));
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
        // TOP STUDIO HEADER BAR (Brand + Version + Theme + Language + Log)
        // =====================================================================
        egui::Panel::top("header_bar")
            .frame(
                Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0, p.border))
                    .inner_margin(Margin::symmetric(16, 10)),
            )
            .show(root, |ui| {
                ui.horizontal(|ui| {
                    // Brand mark pill "Tx"
                    Frame::new()
                        .fill(p.accent_subtle)
                        .stroke(Stroke::new(1.0, p.accent))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(7, 2))
                        .show(ui, |ui| {
                            ui.label(RichText::new("Tx").monospace().strong().size(12.5).color(p.accent));
                        });
                    ui.label(RichText::new("TxCaster").strong().size(16.0).color(p.text));
                    Self::pill(ui, &format!("v{APP_VERSION}"), p.accent, p.accent_subtle, p.border_strong);

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        // Event log toggle icon button
                        let log_bg = if self.prefs.show_log { p.selected } else { p.surface };
                        let log_fg = if self.prefs.show_log { p.accent } else { p.text_secondary };
                        if icons::icon_button(ui, Icon::Terminal, s.tip_log, 28.0, log_fg, log_bg, p.hover, p.border).clicked() {
                            self.prefs.show_log = !self.prefs.show_log;
                            self.save_prefs();
                        }

                        ui.add_space(4.0);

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
                            .min_size(vec2(30.0, 26.0));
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
                        ui.label(RichText::new(s.theme_label).small().color(p.muted));
                    });
                });
            });

        // =====================================================================
        // BOTTOM TRANSPORT DECK (Scrubber + Play/Pause/Stop/Seek + Status)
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
                    // Primary accent Cast & Play button
                    let cast_btn = egui::Button::new(
                        RichText::new(s.cast_and_play)
                            .strong()
                            .size(12.5)
                            .color(p.on_accent()),
                    )
                    .fill(p.accent)
                    .stroke(Stroke::new(1.0, p.accent))
                    .corner_radius(CornerRadius::same(7))
                    .min_size(vec2(138.0, 32.0));
                    if ui.add(cast_btn).clicked() {
                        self.cast_to_tv(0.0);
                    }

                    ui.add_space(6.0);

                    if icons::icon_button(ui, Icon::Rewind, s.tip_rew, 32.0, p.text, p.surface, p.hover, p.border).clicked() {
                        self.cmd_seek_absolute((self.current_pos_sec - 30.0).max(0.0));
                    }
                    if icons::icon_button(ui, Icon::Play, s.tip_play, 32.0, p.accent, p.surface, p.hover, p.border).clicked() {
                        if self.controller.is_some() {
                            self.send_simple_cmd("Play", |c| c.play());
                        } else {
                            self.cast_to_tv(0.0);
                        }
                    }
                    if icons::icon_button(ui, Icon::Pause, s.tip_pause, 32.0, p.text, p.surface, p.hover, p.border).clicked() {
                        self.send_simple_cmd("Pause", |c| c.pause());
                    }
                    if icons::icon_button(ui, Icon::Stop, s.tip_stop, 32.0, p.danger, p.surface, p.hover, p.border).clicked() {
                        if let Some(srv) = &self.server {
                            srv.kill_all_ffmpeg();
                        }
                        self.playback_state = "STOPPED".to_string();
                        self.pending_stream_apply = false;
                        self.pending_resume_after_extract = None;
                        self.send_simple_cmd("Stop", |c| c.stop());
                    }
                    if icons::icon_button(ui, Icon::Forward, s.tip_fwd, 32.0, p.text, p.surface, p.hover, p.border).clicked() {
                        self.cmd_seek_absolute(self.current_pos_sec + 30.0);
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let is_playing = self.playback_state == "PLAYING";
                        let is_err = self.playback_state == s.status_cast_error;
                        let (fg, bg, bd) = if is_playing {
                            (p.accent, p.accent_subtle, p.selected_border)
                        } else if is_err {
                            (p.danger, p.danger_bg, p.danger)
                        } else {
                            (p.text_secondary, p.surface, p.border)
                        };
                        Self::pill(ui, &self.playback_state, fg, bg, bd);

                        if shell::is_context_menu_supported() {
                            ui.add_space(6.0);
                            let lbl = if self.context_menu_registered { s.ctx_remove } else { s.ctx_add };
                            if ui.button(RichText::new(lbl).size(11.0)).clicked() {
                                let res = if self.context_menu_registered {
                                    shell::unregister_context_menu()
                                } else {
                                    shell::register_context_menu(self.prefs.lang)
                                };
                                match res {
                                    Ok(()) => {
                                        self.context_menu_registered = shell::is_context_menu_registered();
                                        self.push_log(if self.context_menu_registered {
                                            "Windows context menu registered (Shift + Right-Click).".into()
                                        } else {
                                            "Windows context menu removed.".into()
                                        });
                                    }
                                    Err(e) => self.push_log(format!("Registry error: {e}")),
                                }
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
                // CARD 1: Target Smart TV
                self.card_frame().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (ic_r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        icons::draw(ui.painter(), ic_r, Icon::Cast, p.accent);
                        ui.label(RichText::new(s.sec_tv).strong().color(p.text));
                        if self.discovering || self.probing_ip {
                            ui.spinner();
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

                        egui::ComboBox::from_id_salt("tv_selector")
                            .selected_text(selected_label)
                            .width((ui.available_width() - 108.0).max(200.0))
                            .show_ui(ui, |ui| {
                                for (idx, dev) in self.devices.iter().enumerate() {
                                    ui.selectable_value(&mut self.selected_tv, Some(idx), dev.display_label());
                                }
                            });

                        if ui
                            .add_enabled(!self.discovering, egui::Button::new(s.scan_tvs).min_size(vec2(92.0, 26.0)))
                            .on_hover_text(s.tip_scan)
                            .clicked()
                        {
                            self.discover_tvs_async();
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
                    });
                });

                ui.add_space(8.0);

                // CARD 2: Media & Subtitles Drop Zone
                self.card_frame().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (ic_r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        icons::draw(ui.painter(), ic_r, Icon::Folder, p.accent);
                        ui.label(RichText::new(s.sec_media).strong().color(p.text));
                    });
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
                        .and_then(|m| m.path.file_name().map(|n| n.to_string_lossy().into_owned()))
                        .unwrap_or_else(|| s.drop_prompt.to_string());
                    let sub_path = self
                        .current_media
                        .as_ref()
                        .map(|m| m.path.to_string_lossy().into_owned());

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
                            Self::pill(ui, &m.video_codec.to_uppercase(), p.accent, p.accent_subtle, p.selected_border);
                            Self::pill(ui, &res, p.text, p.surface, p.border);
                            let audio_txt = format!("{} {}ch", m.audio_codec.to_uppercase(), m.audio_channels);
                            if m.audio_needs_transcode() {
                                Self::pill(ui, &audio_txt, p.gold, p.gold_bg, p.gold_border);
                                Self::pill(ui, s.dts_transcode_badge, p.gold, p.gold_bg, p.gold_border);
                            } else {
                                Self::pill(ui, &audio_txt, p.text_secondary, p.surface, p.border);
                            }
                            if m.duration > 0.0 {
                                Self::pill(ui, &format_hms(m.duration), p.text_secondary, p.surface, p.border);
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
                            let mode_pill = if self.active_bitmap_sub_index().is_some() {
                                s.subs_bitmap_badge
                            } else if self.prefs.burn_in && self.active_prepared_subtitle().is_some() {
                                s.burn_in_badge
                            } else if self.prefs.force_ffmpeg || m.audio_needs_transcode() {
                                s.remux_copy_badge
                            } else {
                                s.direct_play_badge
                            };
                            Self::pill(ui, mode_pill, p.accent_secondary, p.surface, p.border_strong);
                        });
                    } else {
                        ui.label(RichText::new(s.no_file_selected).small().color(p.muted));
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
                        let right_reserve = if has_active_sub { 166.0 } else { 104.0 };
                        egui::ComboBox::from_id_salt("sub_selector")
                            .selected_text(selected_sub_text)
                            .width((ui.available_width() - right_reserve).max(200.0))
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut new_sel, SubSelection::None, s.subs_off);
                                if let Some(lbl) = &ext_label {
                                    ui.selectable_value(&mut new_sel, SubSelection::External, lbl);
                                }
                                for (idx, sub) in embedded_list.iter().enumerate() {
                                    ui.selectable_value(&mut new_sel, SubSelection::Embedded(idx), sub.display_label());
                                }
                            });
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
                            let style_resp = ui.add_enabled(!is_bitmap_sub, egui::Button::new(s.sub_style_btn));
                            if style_resp
                                .on_hover_text(if is_bitmap_sub {
                                    s.sub_style_tip_bitmap
                                } else {
                                    s.sub_style_tip_tv_mode
                                })
                                .on_disabled_hover_text(s.sub_style_tip_bitmap)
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
                    if ui.checkbox(&mut self.prefs.burn_in, s.burn_in_label).changed() {
                        changed = true;
                    }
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
                            })
                            .width(74.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.prefs.audio_target, AudioTarget::Ac3, "AC3 5.1");
                                ui.selectable_value(&mut self.prefs.audio_target, AudioTarget::Aac, "AAC");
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
                    if changed {
                        self.save_prefs();
                        if self.is_playback_active() {
                            self.pending_stream_apply = true;
                        }
                    }
                });

                // OPTIONAL EVENT LOG DRAWER
                if self.prefs.show_log {
                    ui.add_space(8.0);
                    Frame::new()
                        .fill(p.panel)
                        .stroke(Stroke::new(1.0, p.border))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.label(RichText::new(s.log_title).small().strong().color(p.muted));
                            ui.add_space(2.0);
                            ScrollArea::vertical()
                                .stick_to_bottom(true)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    for line in &self.logs {
                                        ui.label(
                                            RichText::new(line)
                                                .monospace()
                                                .size(11.0)
                                                .color(p.text_secondary),
                                        );
                                    }
                                });
                        });
                }
            });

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
        self.draw_subtitle_style_modal(&ctx);
        self.maybe_capture_screenshot(&ctx);
    }
}
