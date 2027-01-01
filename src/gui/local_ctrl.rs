use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;
use eframe::egui;

use crate::ffmpeg::detect_os_and_arch;
use crate::i18n;
use crate::mpv_player::{
    LocalMpvPlayer, can_auto_download_mpv, download_and_install_mpv, find_mpv_library,
    get_mpv_install_dir, set_prevent_display_sleep,
};
use crate::net_utils::format_hms;
use crate::upscale::{LocalUpscaleSettings, UpscalePreset};

use super::TxCasterApp;
use super::playlist::find_adjacent_video;
use super::types::{AppEvent, AppMode, FfmpegModal, MpvModal, ScreenshotState, SubSelection};

impl TxCasterApp {
    pub(super) fn apply_local_upscale(&mut self) {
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


    // -------------------------------------------------------------------------
    // Local Desktop Theater Player (libmpv), Fullscreen & Bidirectional Handoff
    // -------------------------------------------------------------------------

    pub(super) fn show_osd_toast(&mut self, msg: impl Into<String>) {
        self.osd_toast = Some((msg.into(), Instant::now()));
        self.ctx_ref.request_repaint();
    }

    pub(super) fn open_mpv_confirm_modal(&mut self) {
        let (_, _, os_human) = detect_os_and_arch();
        let install_dir = get_mpv_install_dir();
        self.mpv_modal = MpvModal::Confirm {
            os_human,
            install_dir,
            can_auto: can_auto_download_mpv(),
        };
    }

    pub(super) fn start_mpv_download(&mut self, install_dir: PathBuf) {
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

    pub(super) fn ensure_mpv_ready(&mut self) -> bool {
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

    pub(super) fn save_local_resume_position(&mut self) {
        if self.ephemeral {
            return;
        }
        if let Some(mpv) = &self.mpv
            && let Some(path) = mpv.loaded_path.clone()
        {
            let pos = mpv.snapshot.time_pos;
            let dur = if mpv.snapshot.duration.is_finite() && mpv.snapshot.duration > 0.0 {
                mpv.snapshot.duration
            } else {
                self.current_media
                    .as_ref()
                    .filter(|m| m.path == path)
                    .map(|m| m.duration)
                    .unwrap_or(0.0)
            };
            self.prefs.record_resume_position(&path, pos, dur);
            self.save_prefs();
        }
    }


    pub(super) fn skip_intro_or_next_chapter(&mut self) {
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
            let next = if self.total_dur_sec > 1.0 {
                (pos + 85.0).min(self.total_dur_sec - 1.0)
            } else {
                pos + 85.0
            };
            (next, format!("⏭ +85s ({})", format_hms(next)))
        };

        if self.mode == AppMode::LocalPlayer {
            if let Some(mpv) = &self.mpv {
                mpv.seek_absolute(target);
                self.current_pos_sec = target;
                self.show_osd_toast(label);
            }
        } else if self.is_playback_active() {
            self.push_log(label);
            self.cmd_seek_absolute(target);
        } else {
            self.current_pos_sec = target;
        }
    }


    pub(super) fn play_current_media_locally(&mut self, explicit_start_sec: Option<f64>) {
        let Some(media) = self.current_media.clone() else {
            return;
        };
        if !self.ensure_mpv_ready() {
            if explicit_start_sec.is_some() {
                self.pending_pull_pos_sec = explicit_start_sec;
            }
            return;
        }
        self.pending_pull_pos_sec = None;
        self.save_local_resume_position();
        let start_sec = explicit_start_sec
            .unwrap_or_else(|| self.prefs.get_resume_position(&media.path).unwrap_or(0.0));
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
        let fname = media.path.file_name().unwrap_or_default().to_string_lossy();
        if start_sec > 1.0 {
            self.push_log(format!("Local playback: {fname} (resuming at {})", format_hms(start_sec)));
            self.show_osd_toast(format!("Resuming at {}", format_hms(start_sec)));
        } else {
            self.push_log(format!("Local playback: {fname}"));
        }
    }

    pub(super) fn sync_local_subtitle_selection(&mut self) {
        let Some(mpv) = &mut self.mpv else {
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

    pub(super) fn set_fullscreen(&mut self, ctx: &egui::Context, fs_on: bool) {
        if self.is_fullscreen == fs_on {
            return;
        }
        self.is_fullscreen = fs_on;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(fs_on));
        self.last_mouse_move = Instant::now();
    }

    pub(super) fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        let next = !self.is_fullscreen;
        self.set_fullscreen(ctx, next);
    }

    pub(super) fn toggle_always_on_top(&mut self, ctx: &egui::Context) {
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

    pub(super) fn update_sleep_inhibit(&mut self) {
        if self.stop_sent_on_exit || self.ephemeral {
            return;
        }
        let local_active = self.mode == AppMode::LocalPlayer
            && self
                .mpv
                .as_ref()
                .map(|m| m.loaded_path.is_some() && !m.snapshot.paused)
                .unwrap_or(false);
        let tv_active = self.playback_state == "PLAYING";
        let should_prevent = local_active || tv_active;
        if should_prevent != self.sleep_inhibited {
            self.sleep_inhibited = should_prevent;
            set_prevent_display_sleep(should_prevent);
        }
    }

    pub(super) fn load_adjacent_video(&mut self, step: isize) {
        let cur_path = self
            .mpv
            .as_ref()
            .and_then(|m| m.loaded_path.clone())
            .or_else(|| self.current_media.as_ref().map(|m| m.path.clone()));
        let Some(cur) = cur_path else {
            return;
        };
        let cache_matches = self
            .current_media
            .as_ref()
            .is_some_and(|m| m.path == cur);
        let next_path = if cache_matches && step == -1 {
            self.cached_adjacent_eps.0.clone()
        } else if cache_matches && step == 1 {
            self.cached_adjacent_eps.1.clone()
        } else {
            find_adjacent_video(&cur, step)
        };
        if let Some(next_path) = next_path {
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

    pub(super) fn take_local_screenshot(&mut self) {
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

    pub(super) fn switch_to_local(&mut self) {
        if self.mode == AppMode::LocalPlayer {
            return;
        }
        self.pending_resume_after_extract = None;
        self.autoplay_pending = false;
        let was_casting = self.is_playback_active() || self.playback_state == "CONNECTING";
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
            } else {
                // Keep the user's paused state intact when returning to an already-loaded local
                // video, while syncing any audio/subtitle changes made in Smart TV mode.
                if let Some(mpv) = &self.mpv {
                    mpv.set_audio_track(self.selected_audio);
                }
                self.sync_local_subtitle_selection();
            }
        } else if self.mpv_lib_path.is_none() {
            self.open_mpv_confirm_modal();
        }
    }

    pub(super) fn switch_to_smart_tv(&mut self, ctx: &egui::Context) {
        if self.mode == AppMode::SmartTv {
            return;
        }
        self.pending_pull_pos_sec = None;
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


    pub(super) fn throw_to_tv(&mut self, ctx: &egui::Context) {
        let local_pos = self
            .mpv
            .as_ref()
            .filter(|m| m.loaded_path.is_some())
            .map(|m| m.snapshot.time_pos)
            .unwrap_or(self.current_pos_sec);
        self.pending_pull_pos_sec = None;
        self.set_fullscreen(ctx, false);
        self.save_local_resume_position();
        if let Some(mpv) = &self.mpv {
            mpv.set_paused(true);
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

    pub(super) fn pull_to_pc(&mut self) {
        self.pending_resume_after_extract = None;
        self.autoplay_pending = false;
        let tv_pos = self.current_pos_sec.max(0.0);
        if self.is_playback_active() || self.playback_state == "CONNECTING" {
            self.push_log(format!("Handoff Smart TV -> PC at {}", format_hms(tv_pos)));
            self.stop_tv_for_handoff();
        }
        self.mode = AppMode::LocalPlayer;
        self.last_mouse_move = Instant::now();
        if self.current_media.is_some() {
            self.pending_pull_pos_sec = Some(tv_pos);
            self.play_current_media_locally(Some(tv_pos));
        } else if self.mpv_lib_path.is_none() {
            self.open_mpv_confirm_modal();
        }
    }

    pub(super) fn maybe_poll_mpv(&mut self) {
        if self.mode != AppMode::LocalPlayer {
            // Keep libmpv's event queue drained even while parked in Smart TV mode so events
            // cannot accumulate and end-file errors are still surfaced.
            let mpv_err = if let Some(mpv) = &self.mpv {
                mpv.drain_events();
                mpv.take_last_error()
            } else {
                None
            };
            if let Some(err) = mpv_err {
                self.push_log(format!("Local Player error: {err}"));
            }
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
        let mut mpv_err: Option<String> = None;
        if let Some(mpv) = &mut self.mpv {
            let snap = mpv.poll_snapshot().clone();
            mpv_err = mpv.take_last_error();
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
        if let Some(err) = mpv_err {
            self.push_log(format!("Local Player error: {err}"));
            self.show_osd_toast(format!("Playback error: {err}"));
        }
        if trigger_next_ep {
            self.save_local_resume_position();
        }
    }

    pub(super) fn handle_local_shortcuts(&mut self, ctx: &egui::Context) {
        if self.mode != AppMode::LocalPlayer
            || self.show_sub_style_modal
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


    pub(super) fn maybe_capture_screenshot(&mut self, ctx: &egui::Context) {
        let Some(out_path) = self.screenshot_out.clone() else {
            return;
        };
        match self.screenshot_state {
            ScreenshotState::WaitingFrames(frames) => {
                let next_frames = frames.saturating_add(1);
                let ready = if self.mode == AppMode::LocalPlayer {
                    let played = self
                        .mpv
                        .as_ref()
                        .map(|m| m.snapshot.time_pos >= 0.8 && m.snapshot.fps > 1.0)
                        .unwrap_or(false);
                    (played && next_frames >= 30) || next_frames >= 180
                } else {
                    next_frames >= 16
                };
                if ready {
                    self.screenshot_state = ScreenshotState::CapturedFramesAfter(0);
                    let rect = ctx.content_rect();
                    let tx = self.tx.clone();
                    let ctx_bg = self.ctx_ref.clone();
                    let cb = eframe::egui_glow::CallbackFn::new(move |info, painter| {
                        use eframe::glow::{self, HasContext as _};
                        let [w_u32, h_u32] = info.screen_size_px;
                        if w_u32 == 0 || h_u32 == 0 {
                            return;
                        }
                        let Ok(w) = i32::try_from(w_u32) else {
                            return;
                        };
                        let Ok(h) = i32::try_from(h_u32) else {
                            return;
                        };
                        let Some(row_bytes) = (w_u32 as usize).checked_mul(4) else {
                            return;
                        };
                        let Some(total_bytes) = row_bytes.checked_mul(h_u32 as usize) else {
                            return;
                        };
                        let gl = painter.gl();
                        let mut raw = vec![0u8; total_bytes];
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
                        let mut flipped = vec![0u8; raw.len()];
                        for y in 0..(h_u32 as usize) {
                            let src = (h_u32 as usize - 1 - y) * row_bytes;
                            let dst = y * row_bytes;
                            flipped[dst..dst + row_bytes]
                                .copy_from_slice(&raw[src..src + row_bytes]);
                        }
                        if let Some(parent) = out_path.parent()
                            && !parent.as_os_str().is_empty()
                            && let Err(e) = fs::create_dir_all(parent)
                        {
                            eprintln!(
                                "TxCaster screenshot dir creation failed ({}): {e}",
                                parent.display()
                            );
                            TxCasterApp::send_event_bg(
                                &tx,
                                &ctx_bg,
                                AppEvent::Log(format!("Screenshot error: {e}")),
                            );
                            return;
                        }
                        let save_res = if out_path
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"))
                            .unwrap_or(false)
                        {
                            let rgb: Vec<u8> = flipped
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .flat_map(|px| [px[0], px[1], px[2]])
                                .collect();
                            image::save_buffer(&out_path, &rgb, w_u32, h_u32, image::ColorType::Rgb8)
                        } else {
                            image::save_buffer(
                                &out_path,
                                &flipped,
                                w_u32,
                                h_u32,
                                image::ColorType::Rgba8,
                            )
                        };
                        if let Err(e) = save_res {
                            eprintln!(
                                "TxCaster screenshot save failed ({}): {e}",
                                out_path.display()
                            );
                            TxCasterApp::send_event_bg(
                                &tx,
                                &ctx_bg,
                                AppEvent::Log(format!("Screenshot save error: {e}")),
                            );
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
                } else {
                    self.screenshot_state = ScreenshotState::WaitingFrames(next_frames);
                }
                ctx.request_repaint();
            }
            ScreenshotState::CapturedFramesAfter(k) => {
                if k >= 3 {
                    self.screenshot_state = ScreenshotState::Done;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else {
                    self.screenshot_state = ScreenshotState::CapturedFramesAfter(k + 1);
                    ctx.request_repaint();
                }
            }
            ScreenshotState::Done => {}
        }
    }
}
