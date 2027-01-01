use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use uuid::Uuid;

use crate::OUTRO_CARD_JPG;
use crate::dlna::{
    DLNAController, TVDevice, build_didl_lite, build_image_didl_lite, check_tv_reachable,
    discover_dlna_tvs, probe_tv_by_ip,
};
use crate::ffmpeg::{
    AudioTrack, EmbeddedSubtitle, StreamSession, detect_os_and_arch, download_and_install_ffmpeg,
    extract_embedded_subtitle_to_srt_cancellable, get_ffmpeg_download_plans,
    get_ffmpeg_install_dir, probe_media, read_ttf_family_name,
};
use crate::i18n::{self, Lang};
use crate::mpv_player::set_prevent_display_sleep;
use crate::net_utils::{format_hms, get_local_lan_ip};
use crate::subtitles::{PreparedSubtitle, convert_srt_to_utf8, find_matching_subtitle};

use super::TxCasterApp;
use super::playlist::{find_adjacent_video, list_sorted_videos_in_dir};
use super::types::{
    AppEvent, AppMode, FfmpegModal, FilePickPurpose, MpvModal, SubSelection, SubTelemetryMode,
    TvWorkerJob, VIDEO_EXTS,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DroppedPathsPlan {
    pub(super) video: Option<PathBuf>,
    pub(super) folder_video_count: Option<usize>,
    pub(super) subtitle: Option<PathBuf>,
    pub(super) ignored: Vec<PathBuf>,
}

fn is_video_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTS.iter().any(|ext| e.eq_ignore_ascii_case(ext)))
}

fn is_srt_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("srt"))
}

pub(super) fn plan_dropped_paths(paths: &[PathBuf]) -> DroppedPathsPlan {
    let mut plan = DroppedPathsPlan {
        video: None,
        folder_video_count: None,
        subtitle: None,
        ignored: Vec::new(),
    };
    for p in paths {
        if p.is_dir() {
            if plan.video.is_none() {
                let vids = list_sorted_videos_in_dir(p);
                if let Some(first) = vids.first().cloned() {
                    plan.video = Some(first);
                    plan.folder_video_count = Some(vids.len());
                } else {
                    plan.ignored.push(p.clone());
                }
            }
            continue;
        }
        if is_srt_extension(p) {
            if plan.subtitle.is_none() {
                plan.subtitle = Some(p.clone());
            }
        } else if is_video_extension(p) {
            if plan.video.is_none() {
                plan.video = Some(p.clone());
            }
        } else {
            plan.ignored.push(p.clone());
        }
    }
    plan
}

/// RAII guard ensuring `poll_in_flight` is always cleared even if the polling thread panics.
struct PollInFlightGuard {
    tx: Sender<AppEvent>,
    ctx: egui::Context,
    disarmed: bool,
}

impl Drop for PollInFlightGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            TxCasterApp::send_event_bg(&self.tx, &self.ctx, AppEvent::TvPollAborted);
        }
    }
}

/// RAII guard ensuring `tv_health_probe_in_flight` is always cleared even if the probe panics.
struct ProbeInFlightGuard {
    tx: Sender<AppEvent>,
    ctx: egui::Context,
    probe_gen: u64,
    disarmed: bool,
}

impl Drop for ProbeInFlightGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            TxCasterApp::send_event_bg(
                &self.tx,
                &self.ctx,
                AppEvent::TvProbeFinished {
                    probe_gen: self.probe_gen,
                },
            );
        }
    }
}

/// Spawns a single dedicated FIFO worker thread for all Smart TV UPnP commands so rapid
/// volume/mute/play/pause/seek clicks execute strictly in order with `tv_vol_seq` latest-wins
/// coalescing and `cast_gen` fencing.
pub(super) fn spawn_tv_command_worker(
    cast_gen: Arc<AtomicU64>,
    tv_lock: Arc<Mutex<()>>,
    tv_vol_seq: Arc<AtomicU64>,
    tx: Sender<AppEvent>,
    ctx: egui::Context,
) -> Sender<TvWorkerJob> {
    let (cmd_tx, cmd_rx) = mpsc::channel::<TvWorkerJob>();
    let _ = thread::Builder::new()
        .name("tv-cmd-worker".to_string())
        .spawn(move || {
            while let Ok(job) = cmd_rx.recv() {
                match job {
                    TvWorkerJob::SetVolume {
                        seq,
                        controller,
                        volume,
                    } => {
                        if tv_vol_seq.load(Ordering::Acquire) != seq {
                            continue;
                        }
                        let _guard = tv_lock.lock();
                        if tv_vol_seq.load(Ordering::Acquire) != seq {
                            continue;
                        }
                        let _ = controller.set_volume(volume);
                    }
                    TvWorkerJob::SetMute { controller, muted } => {
                        let _guard = tv_lock.lock();
                        if let Err(e) = controller.set_mute(muted) {
                            TxCasterApp::send_event_bg(
                                &tx,
                                &ctx,
                                AppEvent::Log(format!("TV Mute error: {e}")),
                            );
                        }
                    }
                    TvWorkerJob::SimpleCmd {
                        my_gen,
                        name,
                        controller,
                        cmd,
                    } => {
                        if cast_gen.load(Ordering::Acquire) != my_gen {
                            continue;
                        }
                        let _guard = tv_lock.lock();
                        if cast_gen.load(Ordering::Acquire) != my_gen {
                            continue;
                        }
                        let msg = match cmd(controller) {
                            Ok(()) => format!("{name} OK"),
                            Err(e) => format!("{name} error: {e}"),
                        };
                        TxCasterApp::send_event_bg(&tx, &ctx, AppEvent::Log(msg));
                    }
                    TvWorkerJob::SeekNative {
                        my_gen,
                        controller,
                        target_sec,
                    } => {
                        if cast_gen.load(Ordering::Acquire) != my_gen {
                            continue;
                        }
                        let _guard = tv_lock.lock();
                        if cast_gen.load(Ordering::Acquire) != my_gen {
                            continue;
                        }
                        match controller.seek(target_sec) {
                            Ok(()) => {
                                TxCasterApp::send_event_bg(
                                    &tx,
                                    &ctx,
                                    AppEvent::Log(format!("Seek -> {}", format_hms(target_sec))),
                                );
                            }
                            Err(e) => {
                                if cast_gen.load(Ordering::Acquire) != my_gen {
                                    continue;
                                }
                                TxCasterApp::send_event_bg(
                                    &tx,
                                    &ctx,
                                    AppEvent::Log(format!(
                                        "Native seek failed ({e}), falling back to FFmpeg -ss..."
                                    )),
                                );
                                TxCasterApp::send_event_bg(
                                    &tx,
                                    &ctx,
                                    AppEvent::RequestSeekRestart(my_gen, target_sec),
                                );
                            }
                        }
                    }
                    TvWorkerJob::StopGraceful {
                        my_gen,
                        label,
                        controller,
                        server,
                    } => {
                        if cast_gen.load(Ordering::Acquire) != my_gen {
                            continue;
                        }
                        let _guard = tv_lock.lock();
                        if cast_gen.load(Ordering::Acquire) != my_gen {
                            continue;
                        }
                        let msg = match controller.stop() {
                            Ok(()) => format!("{label} OK"),
                            Err(e) => format!("{label} error: {e}"),
                        };
                        if let Some(srv) = server {
                            srv.wait_for_streams_to_close(Duration::from_millis(300), || {
                                cast_gen.load(Ordering::Acquire) != my_gen
                            });
                            if cast_gen.load(Ordering::Acquire) == my_gen {
                                srv.kill_all_ffmpeg();
                            }
                        }
                        TxCasterApp::send_event_bg(&tx, &ctx, AppEvent::Log(msg));
                    }
                    TvWorkerJob::Cast {
                        my_gen,
                        controller,
                        device,
                        server,
                        session,
                        video_url,
                        didl,
                        was_active_before,
                    } => {
                        if cast_gen.load(Ordering::Acquire) != my_gen {
                            continue;
                        }
                        let _guard = tv_lock.lock();
                        if cast_gen.load(Ordering::Acquire) != my_gen {
                            continue;
                        }
                        if !check_tv_reachable(&device, 1200) {
                            if cast_gen.load(Ordering::Acquire) != my_gen {
                                continue;
                            }
                            server.kill_all_ffmpeg();
                            TxCasterApp::send_event_bg(
                                &tx,
                                &ctx,
                                AppEvent::TvOffline {
                                    cast_gen: my_gen,
                                    tv_name: device.friendly_name,
                                    host: device.host,
                                },
                            );
                            continue;
                        }
                        let had_active_streams = server.active_stream_count() > 0;
                        let stop_ok = if had_active_streams || was_active_before {
                            controller.stop().is_ok()
                        } else {
                            false
                        };
                        let stopped_at = Instant::now();
                        if stop_ok || had_active_streams {
                            server.wait_for_streams_to_close(Duration::from_millis(300), || {
                                cast_gen.load(Ordering::Acquire) != my_gen
                            });
                        }
                        if cast_gen.load(Ordering::Acquire) != my_gen {
                            continue;
                        }
                        server.set_session(*session);
                        if stop_ok {
                            while stopped_at.elapsed() < Duration::from_millis(380) {
                                if cast_gen.load(Ordering::Acquire) != my_gen {
                                    break;
                                }
                                thread::sleep(Duration::from_millis(25));
                            }
                        }
                        if cast_gen.load(Ordering::Acquire) != my_gen {
                            continue;
                        }
                        if let Err(e) = controller.set_av_transport_uri(&video_url, &didl) {
                            if cast_gen.load(Ordering::Acquire) == my_gen {
                                TxCasterApp::send_event_bg(
                                    &tx,
                                    &ctx,
                                    AppEvent::CastFailed(my_gen, e),
                                );
                            }
                            continue;
                        }
                        if cast_gen.load(Ordering::Acquire) != my_gen {
                            continue;
                        }
                        if let Err(e) = controller.play() {
                            if cast_gen.load(Ordering::Acquire) == my_gen {
                                TxCasterApp::send_event_bg(
                                    &tx,
                                    &ctx,
                                    AppEvent::CastFailed(my_gen, e),
                                );
                            }
                            continue;
                        }
                        if cast_gen.load(Ordering::Acquire) == my_gen {
                            TxCasterApp::send_event_bg(
                                &tx,
                                &ctx,
                                AppEvent::CastStarted(my_gen),
                            );
                        }
                    }
                    TvWorkerJob::Outro {
                        my_gen,
                        controller,
                        outro_url,
                        didl,
                    } => {
                        if cast_gen.load(Ordering::Acquire) != my_gen {
                            continue;
                        }
                        let guard = tv_lock.lock();
                        if cast_gen.load(Ordering::Acquire) != my_gen {
                            continue;
                        }
                        if let Err(e) = controller.set_av_transport_uri(&outro_url, &didl) {
                            TxCasterApp::send_event_bg(
                                &tx,
                                &ctx,
                                AppEvent::Log(format!("Outro card skipped ({e})")),
                            );
                            continue;
                        }
                        if cast_gen.load(Ordering::Acquire) != my_gen {
                            continue;
                        }
                        if controller.play().is_ok() {
                            drop(guard);
                            let wait_start = Instant::now();
                            while wait_start.elapsed() < Duration::from_millis(1800) {
                                if cast_gen.load(Ordering::Acquire) != my_gen {
                                    break;
                                }
                                thread::sleep(Duration::from_millis(50));
                            }
                            let _stop_guard = tv_lock.lock();
                            if cast_gen.load(Ordering::Acquire) == my_gen {
                                let _ = controller.stop();
                            }
                        }
                    }
                }
            }
        });
    cmd_tx
}

impl TxCasterApp {
    // -------------------------------------------------------------------------
    // FFmpeg download modal
    // -------------------------------------------------------------------------

    pub(super) fn open_ffmpeg_confirm_modal(&mut self) {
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

    pub(super) fn open_ffmpeg_upgrade_modal(&mut self) {
        let (os_key, arch_key, os_human) = detect_os_and_arch();
        if get_ffmpeg_download_plans(os_key, arch_key).is_empty() {
            return;
        }
        let is_dir_writable = |dir: &std::path::Path| -> bool {
            let probe = dir.join(format!(".txcaster_write_test_{}", Uuid::new_v4().simple()));
            match fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
                Ok(_) => {
                    let _ = fs::remove_file(&probe);
                    true
                }
                Err(_) => false,
            }
        };
        let install_dir = self
            .ffmpeg_bin
            .as_ref()
            .and_then(|p| p.parent().map(PathBuf::from))
            .filter(|dir| is_dir_writable(dir))
            .unwrap_or_else(get_ffmpeg_install_dir);
        self.ffmpeg_modal = FfmpegModal::Confirm {
            os_human,
            missing: vec!["FFmpeg Full (Vulkan + libplacebo AI shaders)".to_string()],
            install_dir,
        };
    }

    pub(super) fn start_ffmpeg_download(&mut self, install_dir: PathBuf) {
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


    pub(super) fn pick_file_async(&self, purpose: FilePickPurpose) {
        let s = i18n::strings(self.prefs.lang);
        let title = match purpose {
            FilePickPurpose::Video => s.pick_video_title,
            FilePickPurpose::Subtitle => s.pick_srt_title,
            FilePickPurpose::Font => s.pick_font_title,
        };
        let start_dir = match purpose {
            FilePickPurpose::Subtitle => self
                .current_media
                .as_ref()
                .and_then(|m| m.path.parent().map(PathBuf::from)),
            _ => None,
        };
        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            let mut dlg = rfd::FileDialog::new().set_title(title);
            dlg = match purpose {
                FilePickPurpose::Video => dlg.add_filter("Video", VIDEO_EXTS),
                FilePickPurpose::Subtitle => dlg.add_filter("SubRip", &["srt"]),
                FilePickPurpose::Font => dlg.add_filter("Font", &["ttf", "otf", "ttc"]),
            };
            if let Some(dir) = start_dir {
                dlg = dlg.set_directory(dir);
            }
            if let Some(path) = dlg.pick_file() {
                Self::send_event_bg(&tx, &ctx, AppEvent::FilePicked { purpose, path });
            }
        });
    }

    pub(super) fn cancel_active_sub_extract(&mut self) {
        if let Some(flag) = self.sub_extract_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn sync_http_allowed_peer_ip(&self) {
        if let Some(srv) = &self.server {
            let ip = if (self.is_playback_active() || self.playback_state == "CONNECTING")
                && let Some(ctrl) = &self.controller
            {
                ctrl.device.host.parse::<Ipv4Addr>().ok()
            } else {
                self.selected_tv
                    .and_then(|i| self.devices.get(i))
                    .and_then(|tv| tv.host.parse::<Ipv4Addr>().ok())
            };
            srv.set_allowed_peer_ip(ip);
        }
    }

    pub(super) fn save_tv_resume_position(&mut self) {
        if self.ephemeral {
            return;
        }
        let Some(p) = self.active_cast_path.clone() else {
            return;
        };
        let dur = self
            .current_media
            .as_ref()
            .filter(|m| m.path == p)
            .map(|m| m.duration)
            .unwrap_or(0.0)
            .max(self.total_dur_sec);
        if dur > 30.0 && self.current_pos_sec > 10.0 {
            self.prefs.record_resume_position(&p, self.current_pos_sec, dur);
            self.save_prefs();
        }
    }


    pub(super) fn load_adjacent_episode_smart_tv(&mut self, step: isize) {
        let Some(cur) = self.current_media.as_ref().map(|m| m.path.clone()) else {
            return;
        };
        let next_path = match step {
            -1 => self.cached_adjacent_eps.0.clone(),
            1 => self.cached_adjacent_eps.1.clone(),
            _ => find_adjacent_video(&cur, step),
        };
        if let Some(next_path) = next_path {
            let was_casting = self.is_playback_active() || self.playback_state == "CONNECTING";
            if was_casting {
                self.autoplay_pending = true;
            }
            self.load_video_file(next_path);
        }
    }


    /// Stops Smart TV playback gracefully: sends UPnP `Stop` FIRST while the HTTP stream is still
    /// alive, waits briefly for the TV to close its own socket cleanly, and only then reaps FFmpeg.
    pub(super) fn stop_tv_gracefully(&mut self, label: &'static str, reset_position: bool) {
        self.save_tv_resume_position();
        let my_gen = self.cast_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.pending_seek = None;
        self.pending_tv_audio_sync = None;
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
        let _ = self.tv_cmd_tx.send(TvWorkerJob::StopGraceful {
            my_gen,
            label,
            controller: ctrl,
            server: self.server.clone(),
        });
    }

    pub(super) fn stop_tv_for_handoff(&mut self) {
        self.stop_tv_gracefully("Stop (Handoff)", false);
    }


    // -------------------------------------------------------------------------
    // TV Discovery & Manual IP
    // -------------------------------------------------------------------------

    pub(super) fn persist_tvs(&mut self) {
        self.prefs.saved_tvs = self.devices.clone();
        self.prefs.last_selected_tv_url = self
            .selected_tv
            .and_then(|i| self.devices.get(i))
            .map(|d| d.av_transport_url.clone());
        self.save_prefs();
    }

    pub(super) fn probe_selected_tv_online_async(&mut self) {
        self.probe_selected_tv_online_inner(true);
    }

    /// On-demand TV power/reachability check (triggered by clicking the Online/Offline indicator).
    pub(super) fn check_selected_tv_online_now(&mut self) {
        if self.ephemeral || self.tv_health_probe_in_flight {
            return;
        }
        self.probe_selected_tv_online_inner(false);
    }

    /// Periodic 5-second background reachability check while idle or offline in Smart TV mode
    /// so turning the TV on or off is detected automatically without getting stuck.
    pub(super) fn maybe_probe_tv_online(&mut self) {
        if self.ephemeral
            || self.mode != AppMode::SmartTv
            || self.discovering
            || self.probing_ip
            || self.tv_health_probe_in_flight
            || self.is_playback_active()
            || self.playback_state == "CONNECTING"
            || self.selected_tv.is_none()
        {
            return;
        }
        if self.last_tv_health_probe.elapsed() < Duration::from_secs(5) {
            return;
        }
        self.probe_selected_tv_online_inner(false);
    }

    fn probe_selected_tv_online_inner(&mut self, clear_status: bool) {
        if self.ephemeral {
            return;
        }
        self.last_tv_health_probe = Instant::now();
        if clear_status {
            self.tv_online_state = None;
            self.tv_offline_banner = None;
        }
        let Some(dev) = self.selected_tv.and_then(|i| self.devices.get(i)).cloned() else {
            return;
        };
        self.tv_probe_gen = self.tv_probe_gen.wrapping_add(1);
        let probe_gen = self.tv_probe_gen;
        self.tv_health_probe_in_flight = true;
        let url = dev.av_transport_url.clone();
        let need_vol = self.tv_volume.is_none();
        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        thread::spawn(move || {
            let mut guard = ProbeInFlightGuard {
                tx: tx.clone(),
                ctx: ctx.clone(),
                probe_gen,
                disarmed: false,
            };
            let online = check_tv_reachable(&dev, 900);
            Self::send_event_bg(
                &tx,
                &ctx,
                AppEvent::TvReachability {
                    url: url.clone(),
                    probe_gen,
                    online,
                },
            );
            guard.disarmed = true;
            if online
                && need_vol
                && dev
                    .rendering_control_url
                    .as_deref()
                    .is_some_and(|s| !s.is_empty())
            {
                let ctrl = DLNAController::new(dev);
                let volume = ctrl.get_volume().ok();
                let muted = ctrl.get_mute().ok();
                if volume.is_some() || muted.is_some() {
                    Self::send_event_bg(&tx, &ctx, AppEvent::TvVolumeState { url, volume, muted });
                }
            }
        });
    }

    pub(super) fn queue_tv_volume(&mut self, vol: u8) {
        let clamped = vol.min(100);
        self.tv_volume = Some(clamped);
        if self.tv_muted && clamped > 0 {
            self.tv_muted = false;
        }
        self.tv_vol_seq.fetch_add(1, Ordering::AcqRel);
        self.pending_tv_vol = Some((clamped, Instant::now()));
    }

    pub(super) fn reset_selected_tv_state(&mut self) {
        self.tv_online_state = None;
        self.tv_offline_banner = None;
        self.tv_probe_gen = self.tv_probe_gen.wrapping_add(1);
        self.tv_health_probe_in_flight = false;
        self.tv_poll_failures = 0;
        self.tv_volume = None;
        self.tv_muted = false;
        self.pending_tv_vol = None;
        if self.devices.is_empty() {
            self.manual_tv_urls.clear();
        }
        if !self.is_playback_active() && self.playback_state != "CONNECTING" {
            self.controller = None;
        }
        self.sync_http_allowed_peer_ip();
    }

    pub(super) fn resolve_volume_controller(&self) -> Option<DLNAController> {
        let ctrl = if self.is_playback_active() || self.playback_state == "CONNECTING" {
            self.controller.clone()
        } else {
            self.selected_tv
                .and_then(|i| self.devices.get(i))
                .cloned()
                .map(DLNAController::new)
                .or_else(|| self.controller.clone())
        };
        ctrl.filter(|c| c.has_rendering_control())
    }

    pub(super) fn maybe_flush_pending_tv_vol(&mut self) {
        let Some((vol, at)) = self.pending_tv_vol else {
            return;
        };
        if at.elapsed() < Duration::from_millis(140) {
            return;
        }
        self.pending_tv_vol = None;
        let Some(ctrl) = self.resolve_volume_controller() else {
            return;
        };
        let seq = self.tv_vol_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.tv_cmd_tx.send(TvWorkerJob::SetVolume {
            seq,
            controller: ctrl,
            volume: vol,
        });
    }

    pub(super) fn toggle_tv_mute(&mut self) {
        let Some(ctrl) = self.resolve_volume_controller() else {
            return;
        };
        let next = !self.tv_muted;
        self.tv_muted = next;
        let _ = self.tv_cmd_tx.send(TvWorkerJob::SetMute {
            controller: ctrl,
            muted: next,
        });
    }

    pub(super) fn cast_outro_card_to_tv(&mut self) {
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
        let _ = self.tv_cmd_tx.send(TvWorkerJob::Outro {
            my_gen,
            controller: ctrl,
            outro_url,
            didl,
        });
    }

    pub(super) fn merge_discovered_tvs(&mut self, found: Vec<TVDevice>) -> (usize, usize) {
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

    pub(super) fn discover_tvs_async(&mut self, replace_all: bool) {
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

    pub(super) fn probe_manual_ip_async(&mut self) {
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

    pub(super) fn load_video_file(&mut self, path: PathBuf) {
        if !path.is_file() {
            self.push_log(format!("File not found: {}", path.display()));
            return;
        }
        self.media_load_gen = self.media_load_gen.wrapping_add(1);
        let load_gen = self.media_load_gen;
        self.sub_extract_gen = self.sub_extract_gen.wrapping_add(1);
        self.cancel_active_sub_extract();
        self.pending_dropped_sub = None;
        self.pending_pull_pos_sec = None;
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
            let adjacent_eps = (
                find_adjacent_video(&info.path, -1),
                find_adjacent_video(&info.path, 1),
            );
            Self::send_event_bg(
                &tx,
                &ctx,
                AppEvent::VideoAnalyzed {
                    load_gen,
                    info,
                    subtitle,
                    sub_error,
                    adjacent_eps,
                },
            );
        });
    }

    pub(super) fn active_prepared_subtitle(&self) -> Option<PreparedSubtitle> {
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

    pub(super) fn active_bitmap_sub_index(&self) -> Option<usize> {
        if let SubSelection::Embedded(idx) = self.sub_selection
            && let Some(m) = &self.current_media
            && let Some(sub) = m.embedded_subtitles.get(idx)
            && !sub.is_text
        {
            return Some(sub.sub_index);
        }
        None
    }

    pub(super) fn select_subtitle(&mut self, sel: SubSelection) {
        let prev_sel = self.sub_selection;
        self.sub_error_note = None;
        self.sub_extract_gen = self.sub_extract_gen.wrapping_add(1);
        let extract_gen = self.sub_extract_gen;
        self.cancel_active_sub_extract();
        self.extracting_mkv_sub = false;
        if let SubSelection::Embedded(idx) = sel {
            let Some(media) = self.current_media.clone() else {
                self.sub_selection = sel;
                return;
            };
            let Some(sub) = media.embedded_subtitles.get(idx).cloned() else {
                self.sub_selection = sel;
                return;
            };
            if !sub.is_text {
                self.sub_selection = sel;
                self.push_log(format!(
                    "Selected bitmap subtitle {} — will burn in via FFmpeg overlay.",
                    sub.display_label()
                ));
                return;
            }
            if let Some((cached_idx, _)) = &self.extracted_mkv_subtitle
                && *cached_idx == idx
            {
                self.sub_selection = sel;
                return;
            }
            let Some(ff_bin) = self.ffmpeg_bin.clone() else {
                self.sub_selection = if prev_sel == sel {
                    SubSelection::None
                } else {
                    prev_sel
                };
                self.open_ffmpeg_confirm_modal();
                return;
            };
            self.sub_selection = sel;
            self.extracting_mkv_sub = true;
            let cancel = Arc::new(AtomicBool::new(false));
            self.sub_extract_cancel = Some(Arc::clone(&cancel));
            self.push_log(format!("Extracting embedded subtitle {}...", sub.display_label()));
            let video_path = media.path.clone();
            let sub_stream_index = sub.sub_index;
            let temp_dir = self.temp_dir.clone();
            let tx = self.tx.clone();
            let ctx = self.ctx_ref.clone();
            thread::spawn(move || {
                let result = extract_embedded_subtitle_to_srt_cancellable(
                    &ff_bin,
                    &video_path,
                    sub_stream_index,
                    &temp_dir,
                    Some(cancel.as_ref()),
                );
                Self::send_event_bg(
                    &tx,
                    &ctx,
                    AppEvent::EmbeddedSubExtracted {
                        extract_gen,
                        sub_index: idx,
                        result,
                    },
                );
            });
        } else {
            self.sub_selection = sel;
        }
    }

    pub(super) fn pick_best_audio_track(&self, tracks: &[AudioTrack]) -> usize {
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

    pub(super) fn pick_best_embedded_text_sub(&self, subs: &[EmbeddedSubtitle]) -> Option<usize> {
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

    pub(super) fn load_subtitle_file(&mut self, path: PathBuf) {
        match convert_srt_to_utf8(&path, &self.temp_dir) {
            Ok(prep) => {
                let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                self.push_log(format!("Subtitles ready: {name} ({} -> UTF-8)", prep.detected_encoding));
                self.external_subtitle = Some(prep.clone());
                self.sub_selection = SubSelection::External;
                self.sub_extract_gen = self.sub_extract_gen.wrapping_add(1);
                self.cancel_active_sub_extract();
                self.extracting_mkv_sub = false;
                self.sub_error_note = None;
                if self.mode == AppMode::LocalPlayer
                    && let Some(mpv) = &mut self.mpv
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

    pub(super) fn handle_dropped_paths(&mut self, paths: Vec<PathBuf>) {
        let existing: Vec<PathBuf> = paths
            .into_iter()
            .filter(|p| p.is_dir() || p.is_file())
            .collect();
        let plan = plan_dropped_paths(&existing);
        for ignored in plan.ignored {
            let fname = ignored.file_name().unwrap_or_default().to_string_lossy();
            self.push_log(format!("Ignored unsupported dropped file: {fname}"));
        }
        match (plan.video, plan.subtitle) {
            (Some(video), Some(srt)) => {
                if let Some(count) = plan.folder_video_count {
                    let fname = video.file_name().unwrap_or_default().to_string_lossy();
                    self.push_log(format!("Loaded folder ({count} video(s)) -> {fname}"));
                }
                self.load_video_file(video);
                self.pending_dropped_sub = Some(srt);
            }
            (Some(video), None) => {
                if let Some(count) = plan.folder_video_count {
                    let fname = video.file_name().unwrap_or_default().to_string_lossy();
                    self.push_log(format!("Loaded folder ({count} video(s)) -> {fname}"));
                }
                self.load_video_file(video);
            }
            (None, Some(srt)) => {
                self.load_subtitle_file(srt);
            }
            (None, None) => {}
        }
    }

    // -------------------------------------------------------------------------
    // Cast & UPnP playback controls
    // -------------------------------------------------------------------------

    pub(super) fn is_playback_active(&self) -> bool {
        self.controller.is_some()
            && matches!(
                self.playback_state.as_str(),
                "PLAYING" | "PAUSED_PLAYBACK" | "TRANSITIONING"
            )
    }

    pub(super) fn apply_and_resume(&mut self) {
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

    pub(super) fn cast_to_tv(&mut self, start_sec: f64) {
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
        // If an embedded text subtitle was selected in Local Player mode (where libmpv renders it
        // natively without extraction) and the user throws playback to Smart TV, extract it first.
        if let SubSelection::Embedded(idx) = self.sub_selection
            && media.embedded_subtitles.get(idx).is_some_and(|s| s.is_text)
            && !self
                .extracted_mkv_subtitle
                .as_ref()
                .is_some_and(|(cached_idx, _)| *cached_idx == idx)
        {
            self.select_subtitle(SubSelection::Embedded(idx));
            if self.extracting_mkv_sub {
                self.pending_resume_after_extract = Some(start_sec);
                return;
            }
        }
        self.pending_stream_apply = false;
        self.pending_resume_after_extract = None;

        let active_sub = self.active_prepared_subtitle();
        let bitmap_sub = self.active_bitmap_sub_index();

        let effective_start = if start_sec > 0.5 { start_sec } else { 0.0 };
        let session = StreamSession {
            token: Uuid::new_v4().simple().to_string(),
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
            audio_delay_ms: self.tv_audio_delay_ms,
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

        self.pending_seek = None;
        self.pending_tv_audio_sync = None;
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

        let mode_desc = if session.embedded_bitmap_sub.is_some() {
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

        let sync_tag = if session.audio_delay_ms != 0 {
            format!(" · Sync {:+}ms", session.audio_delay_ms)
        } else {
            String::new()
        };
        self.push_log(format!("Casting -> {} | {mode_desc}{sync_tag}", device.friendly_name));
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

        self.playback_state = "CONNECTING".to_string();
        let was_active_before = self.was_playing_movie || self.active_cast_path.is_some();
        self.active_cast_path = Some(media.path.clone());
        self.tv_offline_banner = None;
        self.tv_poll_failures = 0;
        self.was_playing_movie = false;
        self.user_stopped_cast = false;
        self.outro_cast_sent = false;

        server.set_allowed_peer_ip(device.host.parse::<Ipv4Addr>().ok());
        let _ = self.tv_cmd_tx.send(TvWorkerJob::Cast {
            my_gen,
            controller,
            device: Box::new(device),
            server,
            session: Box::new(session),
            video_url,
            didl,
            was_active_before,
        });
    }

    pub(super) fn send_simple_cmd(
        &mut self,
        name: &'static str,
        f: impl FnOnce(DLNAController) -> Result<(), String> + Send + 'static,
    ) {
        let Some(ctrl) = self.controller.clone() else {
            return;
        };
        let my_gen = self.cast_gen.load(Ordering::Acquire);
        let _ = self.tv_cmd_tx.send(TvWorkerJob::SimpleCmd {
            my_gen,
            name,
            controller: ctrl,
            cmd: Box::new(f),
        });
    }

    /// Debounces rapid scrubber clicks / drags / ±30s taps (380 ms window) so clicking multiple
    /// times in a row smoothly updates the scrubber and sends only ONE clean seek to the TV.
    pub(super) fn cmd_seek_absolute(&mut self, target_sec: f64) {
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

    pub(super) fn maybe_flush_pending_seek(&mut self) {
        let Some((target_sec, queued_at)) = self.pending_seek else {
            return;
        };
        if self.slider_dragging || queued_at.elapsed() < Duration::from_millis(380) {
            return;
        }
        self.pending_seek = None;
        self.execute_tv_seek(target_sec);
    }

    /// Updates manual TV audio sync (`±ms`) and debounces a live stream restart at the current
    /// playback position (550 ms window) so rapid `-100`/`+100` taps coalesce into one clean re-cast.
    pub(super) fn queue_tv_audio_delay_ms(&mut self, ms: i32) {
        let clamped = ms.clamp(-10_000, 10_000);
        if clamped == self.tv_audio_delay_ms {
            return;
        }
        self.tv_audio_delay_ms = clamped;
        if self.is_playback_active() || self.playback_state == "CONNECTING" {
            self.pending_tv_audio_sync = Some(Instant::now());
        }
    }

    pub(super) fn maybe_flush_pending_tv_audio_sync(&mut self) {
        let Some(queued_at) = self.pending_tv_audio_sync else {
            return;
        };
        if queued_at.elapsed() < Duration::from_millis(550) {
            return;
        }
        self.pending_tv_audio_sync = None;
        if self.is_playback_active() || self.playback_state == "CONNECTING" {
            let resume_at = self.current_pos_sec.max(0.0);
            self.push_log(format!(
                "Live TV audio sync {:+} ms -> resuming at {}",
                self.tv_audio_delay_ms,
                format_hms(resume_at)
            ));
            self.cast_to_tv(resume_at);
        }
    }

    pub(super) fn execute_tv_seek(&mut self, clamped: f64) {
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
        let _ = self.tv_cmd_tx.send(TvWorkerJob::SeekNative {
            my_gen,
            controller: ctrl,
            target_sec: clamped,
        });
    }

    /// Phase 1 of exit (runs while UI / OpenGL context are still alive, e.g. on `close_requested()`).
    /// Saves resume positions, flushes prefs synchronously, cancels active jobs, pauses mpv
    /// WITHOUT destroying its OpenGL render context, and fires non-blocking TV `stop_fast` once.
    pub(super) fn prepare_exit_before_gl_teardown(&mut self) {
        if self.exit_prepared {
            return;
        }
        self.exit_prepared = true;
        self.stop_sent_on_exit = true;

        // Cancel any in-flight Cast / Seek / Outro / Poll / Download / Subtitle extraction work.
        self.cast_gen.fetch_add(1, Ordering::AcqRel);
        self.cancel_active_sub_extract();
        if let FfmpegModal::Downloading { cancel, .. } = &self.ffmpeg_modal {
            cancel.store(true, Ordering::Relaxed);
        }
        if let MpvModal::Downloading { cancel, .. } = &self.mpv_modal {
            cancel.store(true, Ordering::Relaxed);
        }

        // Drain and stop the background prefs saver BEFORE writing the final synchronous snapshot
        // so an in-flight async save can never overwrite the exit resume position.
        self.prefs_tx = None;
        if let Some(handle) = self.prefs_thread.take() {
            let _ = handle.join();
        }

        if !self.ephemeral {
            self.save_local_resume_position();
            self.save_tv_resume_position();
            self.flush_prefs_now();
        }

        // Pause local playback without taking/destroying `self.mpv` so `on_exit(gl)` can tear down
        // mpv's OpenGL context while `gl` is still current.
        if let Some(mpv) = &self.mpv {
            mpv.set_paused(true);
        }

        // Fire UPnP Stop once on a helper thread BEFORE tearing down the HTTP server so the TV
        // exits playback cleanly without blocking the UI frame; awaited in `finish_exit_shutdown()`.
        if !self.ephemeral
            && let Some(ctrl) = self.controller.clone()
            && ((self.playback_state != "STOPPED" && self.playback_state != "READY")
                || self.outro_cast_sent)
        {
            let (done_tx, done_rx) = mpsc::channel();
            self.exit_stop_rx = Some(done_rx);
            thread::spawn(move || {
                let _ = ctrl.stop_fast();
                let _ = done_tx.send(());
            });
        }
    }

    /// Phase 2 of exit (runs in `on_exit(gl)` AFTER `mpv.shutdown_gl(gl)` and idempotently in `Drop`).
    /// Awaits the bounded 750 ms TV stop, shuts down the HTTP server & prefs saver, releases
    /// display sleep inhibit, and removes the temporary directory.
    pub(super) fn finish_exit_shutdown(&mut self) {
        if self.exit_finished {
            return;
        }
        self.exit_finished = true;

        if let Some(done_rx) = self.exit_stop_rx.take() {
            let _ = done_rx.recv_timeout(Duration::from_millis(750));
        }
        if let Some(srv) = &self.server {
            srv.shutdown();
        }
        self.prefs_tx = None;
        if let Some(handle) = self.prefs_thread.take() {
            let _ = handle.join();
        }
        if self.sleep_inhibited {
            self.sleep_inhibited = false;
            set_prevent_display_sleep(false);
        }
        let _ = fs::remove_dir_all(&self.temp_dir);
    }

    pub(super) fn maybe_sample_telemetry(&mut self) {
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
        if snap.tv_time_seek_active && self.stream_offset_sec > 0.0 {
            self.stream_offset_sec = 0.0;
        }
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


    pub(super) fn maybe_poll_tv(&mut self) {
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
            let mut poll_guard = PollInFlightGuard {
                tx: tx.clone(),
                ctx: ctx.clone(),
                disarmed: false,
            };
            // Hold `tv_cmd_lock` for the duration of the poll so SOAP status reads never overlap
            // with Cast / Seek / Stop transitions, while skipping immediately if a command owns it.
            let _guard = match tv_lock.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    Self::send_event_bg(
                        &tx,
                        &ctx,
                        AppEvent::PlaybackStatus {
                            cast_gen: my_gen,
                            state: "SKIPPED".to_string(),
                            rel_time: 0.0,
                            tv_duration: 0.0,
                            poll_failed: false,
                        },
                    );
                    poll_guard.disarmed = true;
                    return;
                }
            };
            if cast_gen.load(Ordering::Acquire) != my_gen {
                Self::send_event_bg(
                    &tx,
                    &ctx,
                    AppEvent::PlaybackStatus {
                        cast_gen: my_gen,
                        state: "SKIPPED".to_string(),
                        rel_time: 0.0,
                        tv_duration: 0.0,
                        poll_failed: false,
                    },
                );
                poll_guard.disarmed = true;
                return;
            }
            let (state, poll_failed) = match ctrl.get_transport_state() {
                Ok(st) => (st, false),
                Err(_) => {
                    let reachable = check_tv_reachable(&ctrl.device, 800);
                    ("UNKNOWN".to_string(), !reachable)
                }
            };
            let (rel_time, tv_duration) = if !poll_failed && cast_gen.load(Ordering::Acquire) == my_gen {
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
                    poll_failed,
                },
            );
            poll_guard.disarmed = true;
            if !poll_failed && cast_gen.load(Ordering::Acquire) == my_gen && ctrl.has_rendering_control() {
                let volume = ctrl.get_volume().ok();
                let muted = ctrl.get_mute().ok();
                if volume.is_some() || muted.is_some() {
                    Self::send_event_bg(
                        &tx,
                        &ctx,
                        AppEvent::TvVolumeState {
                            url: ctrl.device.av_transport_url.clone(),
                            volume,
                            muted,
                        },
                    );
                }
            }
        });
    }

    pub(super) fn process_events(&mut self) {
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
                        let prev_selected_url = self
                            .selected_tv
                            .and_then(|i| self.devices.get(i))
                            .map(|d| d.av_transport_url.clone());
                        let manual_ip_trimmed = self.prefs.last_manual_ip.trim().to_string();
                        let mut preserved_manual: Vec<TVDevice> = Vec::new();
                        for d in self.devices.iter().chain(self.prefs.saved_tvs.iter()) {
                            let is_manual = self.manual_tv_urls.contains(&d.av_transport_url)
                                || (!manual_ip_trimmed.is_empty() && d.host == manual_ip_trimmed);
                            if is_manual
                                && !preserved_manual.iter().any(|p| p.matches_same_tv(d))
                            {
                                preserved_manual.push(d.clone());
                            }
                        }

                        let mut merged = devices;
                        for manual_dev in preserved_manual {
                            if !merged.iter().any(|d| d.matches_same_tv(&manual_dev)) {
                                merged.push(manual_dev);
                            }
                        }
                        self.devices = merged;
                        self.selected_tv = if self.devices.is_empty() {
                            None
                        } else {
                            prev_selected_url
                                .as_deref()
                                .and_then(|url| {
                                    self.devices.iter().position(|d| d.av_transport_url == url)
                                })
                                .or(Some(0))
                        };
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
                    self.sync_http_allowed_peer_ip();
                    self.probe_selected_tv_online_async();
                    if self.mode == AppMode::SmartTv
                        && !self.devices.is_empty()
                        && self.autoplay_pending
                        && self.current_media.is_some()
                        && !self.extracting_mkv_sub
                    {
                        self.autoplay_pending = false;
                        self.cast_to_tv(0.0);
                    }
                }
                AppEvent::ManualTvProbed(ip, dev_opt) => {
                    self.probing_ip = false;
                    if let Some(dev) = dev_opt {
                        let label = dev.display_label();
                        let loc = dev.location.clone();
                        self.manual_tv_urls.insert(dev.av_transport_url.clone());
                        if let Some(idx) = self.devices.iter().position(|d| d.matches_same_tv(&dev)) {
                            self.devices[idx] = dev;
                            self.selected_tv = Some(idx);
                        } else {
                            self.devices.insert(0, dev);
                            self.selected_tv = Some(0);
                        }
                        self.persist_tvs();
                        self.sync_http_allowed_peer_ip();
                        self.tv_online_state = Some(true);
                        self.tv_offline_banner = None;
                        self.push_log(format!("Saved & connected: {label} ({loc})"));
                    } else {
                        self.push_log(format!("No DLNA MediaRenderer found at {ip}."));
                    }
                }
                AppEvent::VideoAnalyzed {
                    load_gen,
                    info,
                    subtitle,
                    sub_error,
                    adjacent_eps,
                } => {
                    if load_gen != self.media_load_gen {
                        continue;
                    }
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
                    self.sub_extract_gen = self.sub_extract_gen.wrapping_add(1);
                    self.cancel_active_sub_extract();
                    self.pending_stream_apply = false;
                    self.pending_resume_after_extract = None;
                    self.prefs.record_recent_file(&info.path);
                    self.save_prefs();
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
                    self.tv_audio_delay_ms = 0;
                    self.pending_tv_audio_sync = None;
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
                    self.cached_adjacent_eps = adjacent_eps;
                    self.current_media = Some(info);

                    if let Some(dropped_srt) = self.pending_dropped_sub.take() {
                        self.external_subtitle = None;
                        self.sub_selection = SubSelection::None;
                        self.sub_error_note = None;
                        self.load_subtitle_file(dropped_srt);
                    } else if let Some(prep) = subtitle {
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
                            if self.mode == AppMode::LocalPlayer {
                                // libmpv renders embedded text tracks natively; avoid spawning FFmpeg
                                // unless the user later throws playback to Smart TV.
                                self.sub_selection = SubSelection::Embedded(best_idx);
                            } else {
                                self.select_subtitle(SubSelection::Embedded(best_idx));
                            }
                        } else {
                            self.sub_selection = SubSelection::None;
                        }
                    }

                    if self.mode == AppMode::LocalPlayer {
                        self.autoplay_pending = false;
                        self.play_current_media_locally(None);
                    } else if self.autoplay_pending && self.selected_tv.is_some() && !self.extracting_mkv_sub {
                        self.autoplay_pending = false;
                        self.cast_to_tv(0.0);
                    }
                }
                AppEvent::EmbeddedSubExtracted {
                    extract_gen,
                    sub_index,
                    result,
                } => {
                    if extract_gen != self.sub_extract_gen {
                        continue;
                    }
                    self.extracting_mkv_sub = false;
                    self.sub_extract_cancel = None;
                    match result {
                        Ok(prep) => {
                            self.push_log(format!(
                                "Extracted MKV subtitle #{} -> UTF-8 SRT ready.",
                                sub_index + 1
                            ));
                            self.extracted_mkv_subtitle = Some((sub_index, prep));
                            self.sub_error_note = None;
                            if self.mode == AppMode::SmartTv {
                                if let Some(resume_sec) = self.pending_resume_after_extract.take() {
                                    self.cast_to_tv(resume_sec);
                                } else if self.autoplay_pending && self.selected_tv.is_some() {
                                    self.autoplay_pending = false;
                                    self.cast_to_tv(0.0);
                                }
                            } else {
                                self.pending_resume_after_extract = None;
                                self.autoplay_pending = false;
                            }
                        }
                        Err(e) => {
                            let pending_resume = self.pending_resume_after_extract.take();
                            let was_autoplay = std::mem::take(&mut self.autoplay_pending);
                            self.sub_error_note = Some(e.clone());
                            self.push_log(format!("MKV subtitle extraction failed: {e}"));
                            if self.mode == AppMode::SmartTv {
                                if let Some(resume_sec) = pending_resume {
                                    self.sub_selection = SubSelection::None;
                                    self.push_log(
                                        "Falling back to casting without subtitles so playback can continue."
                                            .to_string(),
                                    );
                                    self.cast_to_tv(resume_sec);
                                } else if was_autoplay && self.selected_tv.is_some() {
                                    self.sub_selection = SubSelection::None;
                                    self.push_log(
                                        "Falling back to casting without subtitles so playback can continue."
                                            .to_string(),
                                    );
                                    self.cast_to_tv(0.0);
                                }
                            }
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
                    self.tv_poll_failures = 0;
                    self.last_poll = Instant::now();
                    let s = i18n::strings(self.prefs.lang);
                    self.push_log(s.log_playback_started.to_string());
                }
                AppEvent::CastFailed(g, err) => {
                    if g != self.cast_gen.load(Ordering::Acquire) {
                        continue;
                    }
                    self.playback_state = "ERROR".to_string();
                    self.active_cast_path = None;
                    self.controller = None;
                    self.tv_poll_failures = 0;
                    self.telemetry.reset();
                    if let Some(srv) = &self.server {
                        srv.kill_all_ffmpeg();
                    }
                    self.push_log(format!("Cast error: {err}"));
                    self.probe_selected_tv_online_inner(false);
                }
                AppEvent::TvReachability {
                    url,
                    probe_gen,
                    online,
                } => {
                    if probe_gen != self.tv_probe_gen {
                        continue;
                    }
                    self.tv_health_probe_in_flight = false;
                    self.last_tv_health_probe = Instant::now();
                    let selected_info = self
                        .selected_tv
                        .and_then(|i| self.devices.get(i))
                        .filter(|d| d.av_transport_url == url)
                        .map(|d| (d.friendly_name.clone(), d.host.clone()));
                    if let Some((tv_name, host)) = selected_info {
                        let prev = self.tv_online_state;
                        self.tv_online_state = Some(online);
                        if online {
                            self.tv_offline_banner = None;
                            if matches!(self.playback_state.as_str(), "TV_OFFLINE" | "ERROR") {
                                self.playback_state = "READY".to_string();
                            }
                            if prev == Some(false) {
                                self.push_log(format!("TV back online: {tv_name} ({host})"));
                            }
                        } else if prev == Some(true) {
                            self.push_log(format!("TV went offline: {tv_name} ({host})"));
                        }
                    }
                }
                AppEvent::TvProbeFinished { probe_gen } => {
                    if probe_gen == self.tv_probe_gen {
                        self.tv_health_probe_in_flight = false;
                    }
                }
                AppEvent::TvPollAborted => {
                    self.poll_in_flight = false;
                }
                AppEvent::TvOffline { cast_gen: g, tv_name, host } => {
                    if g != self.cast_gen.load(Ordering::Acquire) {
                        continue;
                    }
                    let s = i18n::strings(self.prefs.lang);
                    self.playback_state = "TV_OFFLINE".to_string();
                    self.tv_online_state = Some(false);
                    self.active_cast_path = None;
                    self.controller = None;
                    self.tv_poll_failures = 0;
                    self.last_tv_health_probe = Instant::now();
                    self.telemetry.reset();
                    let msg = format!("{tv_name} ({host}): {}", s.tv_offline_banner);
                    self.tv_offline_banner = Some(msg.clone());
                    self.push_log(format!("TV offline: {msg}"));
                }
                AppEvent::TvVolumeState { url, volume, muted } => {
                    let matches_active = (self.is_playback_active() || self.playback_state == "CONNECTING")
                        && self
                            .controller
                            .as_ref()
                            .is_some_and(|c| c.device.av_transport_url == url);
                    let matches_selected = self
                        .selected_tv
                        .and_then(|i| self.devices.get(i))
                        .is_some_and(|d| d.av_transport_url == url);
                    if !matches_active && !matches_selected {
                        continue;
                    }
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
                    poll_failed,
                } => {
                    self.poll_in_flight = false;
                    if ev_gen != self.cast_gen.load(Ordering::Acquire) || state == "SKIPPED" {
                        continue;
                    }
                    if poll_failed {
                        self.tv_poll_failures = self.tv_poll_failures.saturating_add(1);
                        if self.tv_poll_failures >= 2 {
                            self.save_tv_resume_position();
                            self.cast_gen.fetch_add(1, Ordering::AcqRel);
                            self.tv_poll_failures = 0;
                            self.was_playing_movie = false;
                            self.active_cast_path = None;
                            self.playback_state = "TV_OFFLINE".to_string();
                            self.tv_online_state = Some(false);
                            self.last_tv_health_probe = Instant::now();
                            self.telemetry.reset();
                            if let Some(srv) = &self.server {
                                srv.kill_all_ffmpeg();
                            }
                            let (tv_name, host) = self
                                .controller
                                .take()
                                .map(|c| (c.device.friendly_name, c.device.host))
                                .or_else(|| {
                                    self.selected_tv
                                        .and_then(|i| self.devices.get(i))
                                        .map(|d| (d.friendly_name.clone(), d.host.clone()))
                                })
                                .unwrap_or_else(|| ("TV".to_string(), String::new()));
                            let s = i18n::strings(self.prefs.lang);
                            let msg = format!("{tv_name} ({host}): {}", s.tv_offline_banner);
                            self.tv_offline_banner = Some(msg.clone());
                            self.push_log(format!("TV disconnected / powered off: {msg}"));
                        }
                        continue;
                    }
                    self.tv_poll_failures = 0;
                    self.tv_online_state = Some(true);
                    let mut trigger_outro = false;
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
                            let near_end = self.total_dur_sec <= 5.0
                                || self.current_pos_sec
                                    >= (self.total_dur_sec - 25.0).max(self.total_dur_sec * 0.70);
                            if near_end {
                                if let Some(p) = self.active_cast_path.clone() {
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
                                && self.prefs.show_outro_card
                            {
                                trigger_outro = true;
                            }
                            self.was_playing_movie = false;
                            self.active_cast_path = None;
                            self.telemetry.reset();
                            if let Some(srv) = &self.server {
                                srv.kill_all_ffmpeg();
                            }
                        }
                        self.playback_state = state;
                    }
                    let tv_duration = if tv_duration.is_finite() && tv_duration > 0.0 {
                        tv_duration
                    } else {
                        0.0
                    };
                    let rel_time = if rel_time.is_finite() && rel_time >= 0.0 {
                        rel_time
                    } else {
                        0.0
                    };
                    let known_dur = self
                        .current_media
                        .as_ref()
                        .map(|m| m.duration)
                        .filter(|&d| d.is_finite() && d > 0.0)
                        .unwrap_or(tv_duration);
                    if known_dur > 0.0 {
                        self.total_dur_sec = known_dur;
                    }
                    if let Some(srv) = &self.server
                        && srv.stats_snapshot().tv_time_seek_active
                        && self.stream_offset_sec > 0.0
                    {
                        self.stream_offset_sec = 0.0;
                    }
                    let state_is_active = matches!(
                        self.playback_state.as_str(),
                        "PLAYING" | "PAUSED_PLAYBACK" | "TRANSITIONING"
                    );
                    if restart_seek.is_none()
                        && !self.slider_dragging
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
                    if trigger_outro {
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
                        let cancelled = matches!(
                            &self.ffmpeg_modal,
                            FfmpegModal::Downloading { cancel, .. }
                                if cancel.load(Ordering::Relaxed)
                        );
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
                        let start_pos = self.pending_pull_pos_sec.take();
                        if self.mode == AppMode::LocalPlayer && self.current_media.is_some() {
                            self.play_current_media_locally(start_pos);
                        }
                    }
                    Err(e) => {
                        let cancelled = matches!(
                            &self.mpv_modal,
                            MpvModal::Downloading { cancel, .. }
                                if cancel.load(Ordering::Relaxed)
                        );
                        self.pending_pull_pos_sec = None;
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
                AppEvent::FilePicked { purpose, path } => match purpose {
                    FilePickPurpose::Video => self.load_video_file(path),
                    FilePickPurpose::Subtitle => self.load_subtitle_file(path),
                    FilePickPurpose::Font => {
                        let detected = read_ttf_family_name(&path).unwrap_or_else(|| {
                            path.file_stem()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned()
                        });
                        self.prefs.subtitle_style.font_name = detected.clone();
                        self.prefs.subtitle_style.custom_font_path = Some(path.clone());
                        self.push_log(format!(
                            "Custom subtitle font loaded: {detected} ({})",
                            path.display()
                        ));
                        self.save_prefs();
                        if let Some(mpv) = &self.mpv {
                            mpv.apply_subtitle_style(&self.prefs.subtitle_style);
                        }
                        if self.mode == AppMode::SmartTv && self.is_playback_active() {
                            self.pending_stream_apply = true;
                        }
                    }
                },
            }
        }

        if let Some(sec) = restart_seek {
            self.cast_to_tv(sec);
        }
    }

}
