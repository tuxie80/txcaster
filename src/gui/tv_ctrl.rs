use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::OUTRO_CARD_JPG;
use crate::dlna::{
    DLNAController, TVDevice, build_didl_lite, build_image_didl_lite, check_tv_reachable,
    discover_dlna_tvs, probe_tv_by_ip,
};
use crate::ffmpeg::{
    AudioTrack, EmbeddedSubtitle, StreamSession, detect_os_and_arch, download_and_install_ffmpeg,
    extract_embedded_subtitle_to_srt, get_ffmpeg_download_plans, get_ffmpeg_install_dir,
    probe_media,
};
use crate::i18n::{self, Lang};
use crate::mpv_player::set_prevent_display_sleep;
use crate::net_utils::{format_hms, get_local_lan_ip};
use crate::subtitles::{PreparedSubtitle, convert_srt_to_utf8, find_matching_subtitle};

use super::TxCasterApp;
use super::playlist::{find_adjacent_video, list_sorted_videos_in_dir};
use super::types::{AppEvent, AppMode, FfmpegModal, MpvModal, SubSelection, SubTelemetryMode};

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


    pub(super) fn save_tv_resume_position(&mut self) {
        if self.ephemeral {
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


    pub(super) fn load_adjacent_episode_smart_tv(&mut self, step: isize) {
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
            Self::send_event_bg(
                &tx,
                &ctx,
                AppEvent::TvReachability {
                    url: url.clone(),
                    online,
                },
            );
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
        self.pending_tv_vol = Some((clamped, Instant::now()));
    }

    pub(super) fn reset_selected_tv_state(&mut self) {
        self.tv_online_state = None;
        self.tv_offline_banner = None;
        self.tv_volume = None;
        self.tv_muted = false;
        self.pending_tv_vol = None;
        if !self.is_playback_active() && self.playback_state != "CONNECTING" {
            self.controller = None;
        }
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
        let tv_lock = Arc::clone(&self.tv_cmd_lock);
        thread::spawn(move || {
            let _guard = tv_lock.lock();
            let _ = ctrl.set_volume(vol);
        });
    }

    pub(super) fn toggle_tv_mute(&mut self) {
        let Some(ctrl) = self.resolve_volume_controller() else {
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
        self.sub_selection = sel;
        self.sub_error_note = None;
        self.sub_extract_gen = self.sub_extract_gen.wrapping_add(1);
        let extract_gen = self.sub_extract_gen;
        self.extracting_mkv_sub = false;
        if let SubSelection::Embedded(idx) = sel {
            let Some(media) = self.current_media.clone() else {
                return;
            };
            let Some(sub) = media.embedded_subtitles.get(idx).cloned() else {
                return;
            };
            if !sub.is_text {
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
                        extract_gen,
                        sub_index: idx,
                        result,
                    },
                );
            });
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

    pub(super) fn send_simple_cmd(
        &mut self,
        name: &'static str,
        f: impl FnOnce(DLNAController) -> Result<(), String> + Send + 'static,
    ) {
        let Some(ctrl) = self.controller.clone() else {
            return;
        };
        let my_gen = self.cast_gen.load(Ordering::Acquire);
        let cast_gen = Arc::clone(&self.cast_gen);
        let tx = self.tx.clone();
        let ctx = self.ctx_ref.clone();
        let tv_lock = Arc::clone(&self.tv_cmd_lock);
        thread::spawn(move || {
            let _guard = tv_lock.lock();
            if cast_gen.load(Ordering::Acquire) != my_gen {
                return;
            }
            let msg = match f(ctrl) {
                Ok(()) => format!("{name} OK"),
                Err(e) => format!("{name} error: {e}"),
            };
            Self::send_event_bg(&tx, &ctx, AppEvent::Log(msg));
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

    pub(super) fn stop_tv_immediately_for_exit(&mut self) {
        if self.stop_sent_on_exit || self.ephemeral {
            return;
        }
        self.stop_sent_on_exit = true;
        // Cancel any in-flight Cast / Seek / Outro / Poll worker immediately.
        self.cast_gen.fetch_add(1, Ordering::AcqRel);
        if let FfmpegModal::Downloading { cancel, .. } = &self.ffmpeg_modal {
            cancel.store(true, Ordering::Relaxed);
        }
        if let MpvModal::Downloading { cancel, .. } = &self.mpv_modal {
            cancel.store(true, Ordering::Relaxed);
        }

        self.save_local_resume_position();
        self.save_tv_resume_position();
        self.flush_prefs_now();
        if self.sleep_inhibited {
            self.sleep_inhibited = false;
            set_prevent_display_sleep(false);
        }
        if let Some(mpv) = self.mpv.take() {
            mpv.shutdown();
        }

        // Send UPnP Stop on a helper thread with a strict 750 ms cap BEFORE tearing down the
        // HTTP server so the TV exits playback cleanly while closing the window can never hang.
        if let Some(ctrl) = self.controller.clone()
            && ((self.playback_state != "STOPPED" && self.playback_state != "READY")
                || self.outro_cast_sent)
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
                        },
                    );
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
                            self.autoplay_pending = false;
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
                    self.playback_state = "ERROR".to_string();
                    self.active_cast_path = None;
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
                    self.playback_state = "TV_OFFLINE".to_string();
                    self.tv_online_state = Some(false);
                    self.active_cast_path = None;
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
                } => {
                    self.poll_in_flight = false;
                    if ev_gen != self.cast_gen.load(Ordering::Acquire) || state == "SKIPPED" {
                        continue;
                    }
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
            }
        }

        if let Some(sec) = restart_seek {
            self.cast_to_tv(sec);
        }
    }

}
