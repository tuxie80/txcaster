mod local_ctrl;
mod local_ui;
mod modals;
mod playlist;
mod tv_ctrl;
mod tv_ui;
mod types;
mod widgets;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;
use eframe::egui::{self, Pos2};
use eframe::glow::{self, HasContext as _};
use uuid::Uuid;

use crate::APP_VERSION;
use crate::dlna::{DLNAController, TVDevice};
use crate::ffmpeg::{AudioTrack, HwAccel, MediaInfo, detect_os_and_arch, find_ffmpeg_binaries};
use crate::http_server::{DEFAULT_HTTP_PORT, DLNAHTTPServer};
use crate::mpv_player::{LocalMpvPlayer, find_mpv_library, set_prevent_display_sleep};
use crate::net_utils::get_local_lan_ip;
use crate::prefs::Preferences;
use crate::subtitles::PreparedSubtitle;
use crate::theme::{self, Palette};
use crate::upscale::{GpuCapabilities, probe_gpu_capabilities};

pub use types::LaunchConfig;
use types::{AppEvent, AppMode, FfmpegModal, MpvModal, StreamTelemetry, SubSelection, SubTelemetryMode};
use widgets::draw_borderless_chrome;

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
    media_load_gen: u64,
    sub_extract_gen: u64,
    analyzing_media: bool,
    selected_audio: usize,
    tv_audio_delay_ms: i32,
    pending_tv_audio_sync: Option<Instant>,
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
    prefs_dirty_at: Option<Instant>,
    logs: Vec<String>,
    log_text_cache: String,
    log_copied_at: Option<Instant>,

    screenshot_out: Option<PathBuf>,
    screenshot_frames: u32,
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
            media_load_gen: 0,
            sub_extract_gen: 0,
            analyzing_media: false,
            selected_audio: 0,
            tv_audio_delay_ms: 0,
            pending_tv_audio_sync: None,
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
            prefs_dirty_at: None,
            logs: Vec::new(),
            log_text_cache: String::new(),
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
            app.load_video_file(path);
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
                av_transport_service_type: "urn:schemas-upnp-org:service:AVTransport:1".to_string(),
                rendering_control_service_type: "urn:schemas-upnp-org:service:RenderingControl:1".to_string(),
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
                av_transport_service_type: "urn:schemas-upnp-org:service:AVTransport:1".to_string(),
                rendering_control_service_type: "urn:schemas-upnp-org:service:RenderingControl:1".to_string(),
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
            start_time: 0.0,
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
            audio_sample_rate: 48_000,
            audio_bitrate_bps: 189_375,
            file_size: 40_630_393,
            audio_tracks: vec![AudioTrack {
                audio_index: 0,
                codec_name: "aac".into(),
                channels: 2,
                sample_rate: 48_000,
                bitrate_bps: 189_375,
                language: "und".into(),
                title: "Stereo 48kHz".into(),
                is_default: true,
            }],
            embedded_subtitles: Vec::new(),
            chapters: Vec::new(),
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
        self.log_text_cache = self.logs.join("\n");
    }

    pub(super) fn save_prefs(&mut self) {
        if !self.ephemeral {
            self.prefs_dirty_at = Some(Instant::now());
        }
    }

    pub(super) fn flush_prefs_now(&mut self) {
        if !self.ephemeral && self.prefs_dirty_at.take().is_some() {
            self.prefs.save();
        }
    }

    pub(super) fn maybe_flush_prefs(&mut self) {
        if let Some(dirty_at) = self.prefs_dirty_at
            && dirty_at.elapsed() >= Duration::from_millis(400)
        {
            self.flush_prefs_now();
        }
    }

    pub(super) fn detect_hw_accel_async(&self, ffmpeg_bin: PathBuf) {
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


    pub(super) fn push_log(&mut self, msg: String) {
        let ts = Local::now().format("%H:%M:%S");
        let line = format!("[{ts}] {msg}");
        if self.logs.len() >= 300 {
            self.logs.push(line);
            let drain = self.logs.len() - 300;
            self.logs.drain(0..drain);
            self.log_text_cache = self.logs.join("\n");
        } else {
            if !self.log_text_cache.is_empty() {
                self.log_text_cache.push('\n');
            }
            self.log_text_cache.push_str(&line);
            self.logs.push(line);
        }
    }

    pub(super) fn clear_logs(&mut self) {
        self.logs.clear();
        self.log_text_cache.clear();
    }

    fn send_event_bg(tx: &Sender<AppEvent>, ctx: &egui::Context, ev: AppEvent) {
        let _ = tx.send(ev);
        ctx.request_repaint();
    }

}

impl Drop for TxCasterApp {
    fn drop(&mut self) {
        self.stop_tv_immediately_for_exit();
        self.flush_prefs_now();
        if self.sleep_inhibited {
            self.sleep_inhibited = false;
            set_prevent_display_sleep(false);
        }
        if let Some(srv) = &self.server {
            srv.shutdown();
        }
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

impl eframe::App for TxCasterApp {
    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        if let Some(mpv) = self.mpv.take() {
            mpv.shutdown_gl(gl);
        }
        self.stop_tv_immediately_for_exit();
    }

    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = root.ctx().clone();
        if ctx.input(|i| i.viewport().close_requested()) {
            self.stop_tv_immediately_for_exit();
        }
        self.process_events();
        self.maybe_flush_prefs();
        self.maybe_flush_pending_seek();
        self.maybe_flush_pending_tv_vol();
        self.maybe_flush_pending_tv_audio_sync();
        self.maybe_poll_tv();
        self.maybe_poll_mpv();
        self.update_sleep_inhibit();
        self.maybe_sample_telemetry();
        self.handle_local_shortcuts(&ctx);

        if self.pending_seek.is_some()
            || self.pending_tv_vol.is_some()
            || self.pending_tv_audio_sync.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if matches!(self.ffmpeg_modal, FfmpegModal::Downloading { .. })
            || matches!(self.mpv_modal, MpvModal::Downloading { .. })
            || self.discovering
        {
            ctx.request_repaint_after(Duration::from_millis(250));
        } else if self.prefs_dirty_at.is_some() {
            ctx.request_repaint_after(Duration::from_millis(200));
        } else if matches!(
            self.playback_state.as_str(),
            "PLAYING" | "PAUSED_PLAYBACK" | "TRANSITIONING"
        ) {
            ctx.request_repaint_after(Duration::from_millis(500));
        } else if self.mode == AppMode::LocalPlayer
            && let Some(mpv) = &self.mpv
            && mpv.loaded_path.is_some()
        {
            let hud_hide_pending = self.last_mouse_move.elapsed() < Duration::from_millis(2800);
            let toast_active = self.osd_toast.is_some();
            if !mpv.snapshot.paused || hud_hide_pending || toast_active {
                // Keep HUD time scrubber, OSD toast & auto-hide timer responsive without waking
                // continuously while paused and idle.
                ctx.request_repaint_after(Duration::from_millis(200));
            }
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


        let hide_chrome_for_fs = self.mode == AppMode::LocalPlayer && self.is_fullscreen;
        if !hide_chrome_for_fs {
            self.draw_header_bar(root, &ctx);
        }

        if self.mode == AppMode::LocalPlayer {
            self.draw_local_theater_workspace(root, &ctx);
        } else {
            self.draw_smart_tv_dashboard(root, &ctx);
        }

        self.draw_drag_drop_overlay(&ctx);
        self.draw_ffmpeg_modal(&ctx);
        self.draw_mpv_modal(&ctx);
        self.draw_subtitle_style_modal(&ctx);
        if !hide_chrome_for_fs {
            draw_borderless_chrome(&ctx, &self.palette);
        }
        self.maybe_capture_screenshot(&ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
