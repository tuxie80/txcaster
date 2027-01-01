use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Layout, Margin, Rect,
    RichText, ScrollArea, Sense, Stroke, StrokeKind, pos2, vec2,
};

use crate::ffmpeg::{AudioTrack, EmbeddedSubtitle};
use crate::i18n;
use crate::icons::{self, Icon};
use crate::mpv_player::{AudioMixMode, HdrToneMapping, TargetGamut, VideoColorSettings};
use crate::net_utils::format_hms;
use crate::upscale::{LocalUpscaleSettings, UpscalePreset};

use super::TxCasterApp;
use super::types::{FilePickPurpose, SubSelection, format_ch_layout};
use super::widgets::{
    LOW_RES_UPSCALE_MAX_H, LOW_RES_UPSCALE_MAX_W, LOW_RES_UPSCALE_MIN_H, LOW_RES_UPSCALE_MIN_W,
    draw_hifi_fader, format_playback_speed, lcd_accent, lcd_well_bg, lerp_color, paint_lcd_well,
    with_dark_hud_visuals,
};

impl TxCasterApp {
    pub(super) fn draw_local_theater_workspace(&mut self, root: &mut egui::Ui, ctx: &egui::Context) {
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
                                self.show_osd_toast(format!("{} {:.0}%", s.osd_volume, next));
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

                    canvas_resp.context_menu(|ui| {
                        ctx_menu_was_open = true;
                        ui.set_min_width(210.0);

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
                                        if next { s.osd_night_on.into() } else { s.osd_night_off.into() },
                                        Instant::now(),
                                    ));
                                    ui.close();
                                }
                                let mute_mark = if mpv.muted { "✓ " } else { "   " };
                                if ui.button(format!("{mute_mark}{}", s.ctx_mute)).clicked() {
                                    let next = !mpv.muted;
                                    mpv.set_muted(next);
                                    self.osd_toast = Some((
                                        if next { s.osd_muted.into() } else { s.osd_unmuted.into() },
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
                                            self.osd_toast = Some((format!("{}: {lbl}", s.osd_aspect), Instant::now()));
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
                                        if next { s.osd_gpu_decode_on.into() } else { s.osd_sw_decode.into() },
                                        Instant::now(),
                                    ));
                                    ui.close();
                                }
                                let di_mark = if mpv.deinterlace { "✓ " } else { "   " };
                                if ui.button(format!("{di_mark}{}", s.ctx_deinterlace)).clicked() {
                                    let next = !mpv.deinterlace;
                                    mpv.set_deinterlace(next);
                                    self.osd_toast = Some((
                                        if next { s.osd_deint_on.into() } else { s.osd_deint_off.into() },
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
                                    let lbl = format_playback_speed(spd);
                                    if ui
                                        .button(
                                            RichText::new(format!("{}{lbl}", if active { "✓ " } else { "   " }))
                                                .color(if active { p.accent } else { p.text }),
                                        )
                                        .clicked()
                                    {
                                        mpv.set_speed(spd);
                                        self.osd_toast = Some((format!("{} {lbl}", s.osd_speed), Instant::now()));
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
                        if let Some(lbl) = self
                            .current_media
                            .as_ref()
                            .and_then(|m| m.audio_tracks.get(new_a))
                            .map(|tr| tr.display_label())
                        {
                            self.show_osd_toast(format!("Audio: {lbl}"));
                        }
                    }
                    if let Some(new_sub) = cm_sub_changed {
                        self.sub_selection = new_sub;
                        self.sync_local_subtitle_selection();
                        let lbl = match new_sub {
                            SubSelection::None => s.subs_off.to_string(),
                            SubSelection::External => self
                                .external_subtitle
                                .as_ref()
                                .map(|sub| {
                                    let fname = sub
                                        .original_path
                                        .file_name()
                                        .unwrap_or_default()
                                        .to_string_lossy();
                                    format!("[SRT] {fname}")
                                })
                                .unwrap_or_else(|| "SRT".to_string()),
                            SubSelection::Embedded(idx) => self
                                .current_media
                                .as_ref()
                                .and_then(|m| m.embedded_subtitles.get(idx))
                                .map(|sub| sub.display_label())
                                .unwrap_or_else(|| "Sub".to_string()),
                        };
                        self.show_osd_toast(lbl);
                    }
                    if cm_open_video {
                        self.pick_file_async(FilePickPurpose::Video);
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
                        self.pick_file_async(FilePickPurpose::Subtitle);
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
                    if empty_open {
                        self.pick_file_async(FilePickPurpose::Video);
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

                    let card_w = 540.0_f32.min((canvas_rect.width() - 32.0).max(320.0));
                    let card_h_est = 276.0_f32;
                    let card_rect = Rect::from_center_size(
                        canvas_rect.center(),
                        vec2(card_w, card_h_est),
                    );
                    ui.scope_builder(egui::UiBuilder::new().max_rect(card_rect), |ui| {
                        Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(p.panel.r(), p.panel.g(), p.panel.b(), 242))
                            .stroke(Stroke::new(1.2, p.border_strong))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::ZERO)
                            .show(ui, |ui| {
                                ui.set_width(card_w);
                                // Anodized top rail header (TxPlayer Hi-Fi Theater Deck)
                                let hdr_fill = if p.is_light {
                                    p.surface
                                } else {
                                    lerp_color(p.panel, p.surface, 0.6)
                                };
                                Frame::new()
                                    .fill(hdr_fill)
                                    .corner_radius(CornerRadius { nw: 7, ne: 7, sw: 0, se: 0 })
                                    .inner_margin(Margin::symmetric(14, 7))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            let (bar_r, _) = ui.allocate_exact_size(vec2(3.0, 14.0), Sense::hover());
                                            ui.painter().rect_filled(bar_r, 1.5, p.accent);
                                            ui.label(
                                                RichText::new(s.local_deck_header)
                                                    .monospace()
                                                    .strong()
                                                    .size(11.0)
                                                    .color(p.text),
                                            );
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                if self.mpv_lib_path.is_some() {
                                                    Self::pill(ui, s.mpv_ready, p.accent, p.accent_subtle, p.selected_border);
                                                }
                                            });
                                        });
                                    });

                                Frame::new()
                                    .inner_margin(Margin::symmetric(28, 22))
                                    .show(ui, |ui| {
                                        ui.vertical_centered(|ui| {
                                            // Recessed OLED Monitor emblem well
                                            let (well_r, _) = ui.allocate_exact_size(vec2(64.0, 50.0), Sense::hover());
                                            paint_lcd_well(ui.painter(), well_r, &p, 6);
                                            icons::draw(ui.painter(), well_r.shrink(11.0), Icon::Monitor, lcd_accent(&p));

                                            ui.add_space(12.0);
                                            ui.label(RichText::new(s.local_drop_title).size(18.5).strong().color(p.text));
                                            ui.add_space(5.0);
                                            ui.label(RichText::new(s.local_drop_hint).size(12.0).color(p.text_secondary));
                                            ui.add_space(16.0);

                                            ui.horizontal(|ui| {
                                                ui.add_space(20.0);
                                                if self.mpv_lib_path.is_none() {
                                                    let install_btn = egui::Button::new(
                                                        RichText::new(s.mpv_missing_btn)
                                                            .strong()
                                                            .size(12.5)
                                                            .color(p.on_accent()),
                                                    )
                                                    .fill(p.accent)
                                                    .stroke(Stroke::new(1.0, p.accent))
                                                    .corner_radius(CornerRadius::same(5))
                                                    .min_size(vec2(210.0, 34.0));
                                                    if ui.add(install_btn).clicked() {
                                                        self.open_mpv_confirm_modal();
                                                    }
                                                } else {
                                                    let open_btn = egui::Button::new(
                                                        RichText::new(s.local_open_file)
                                                            .strong()
                                                            .size(12.5)
                                                            .color(p.on_accent()),
                                                    )
                                                    .fill(p.accent)
                                                    .stroke(Stroke::new(1.0, p.accent))
                                                    .corner_radius(CornerRadius::same(5))
                                                    .min_size(vec2(158.0, 34.0));
                                                    if ui.add(open_btn).clicked() {
                                                        self.pick_file_async(FilePickPurpose::Video);
                                                    }

                                                    if let Some(media) = &self.current_media {
                                                        let fname = media
                                                            .path
                                                            .file_name()
                                                            .unwrap_or_default()
                                                            .to_string_lossy()
                                                            .into_owned();
                                                        let play_btn = egui::Button::new(
                                                            RichText::new(format!("▶ {fname}"))
                                                                .size(12.0)
                                                                .color(p.text),
                                                        )
                                                        .fill(p.surface)
                                                        .stroke(Stroke::new(1.0, p.border_strong))
                                                        .corner_radius(CornerRadius::same(5))
                                                        .min_size(vec2(180.0, 34.0));
                                                        if ui.add(play_btn).clicked() {
                                                            self.play_current_media_locally(None);
                                                        }
                                                    }
                                                }
                                            });

                                            ui.add_space(14.0);
                                            ui.label(
                                                RichText::new(s.local_shortcuts_hint)
                                                    .monospace()
                                                    .size(10.2)
                                                    .color(p.muted),
                                            );
                                        });
                                    });
                            });
                    });
                }

                // 3) Brief translucent OSD toast (top-center)
                if let Some((msg, at)) = &self.osd_toast {
                    let elapsed = at.elapsed();
                    let ttl = Duration::from_millis(1500);
                    if elapsed < ttl {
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
                            FontId::monospace(12.5),
                            lcd_accent(&p),
                        );
                        let pill_w = (galley.size().x + 28.0).max(96.0);
                        let bg_rect = Rect::from_center_size(toast_rect.center(), vec2(pill_w, 28.0));
                        painter.rect(
                            bg_rect,
                            CornerRadius::same(5),
                            Color32::from_rgba_unmultiplied(12, 13, 15, 232),
                            Stroke::new(1.0, p.accent),
                            StrokeKind::Inside,
                        );
                        painter.galley(
                            pos2(bg_rect.center().x - galley.size().x * 0.5, bg_rect.center().y - galley.size().y * 0.5),
                            galley,
                            lcd_accent(&p),
                        );
                        ctx.request_repaint_after(ttl.saturating_sub(elapsed));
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
                                .fill(Color32::from_rgba_unmultiplied(12, 13, 15, 218))
                                .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(p.border_strong.r(), p.border_strong.g(), p.border_strong.b(), 150)))
                                .inner_margin(Margin::symmetric(14, 5))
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

                                        let tele_opt = self.mpv.as_ref().map(|mpv| {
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
                                            format!("{hw} · {fps_s}{hdr_tag}{ch_tag}{drop_tag}")
                                        });

                                        let tele_w = tele_opt
                                            .as_ref()
                                            .map(|tele| {
                                                ui.painter()
                                                    .layout_no_wrap(tele.clone(), FontId::proportional(11.0), p.accent)
                                                    .size()
                                                    .x
                                                    + 24.0
                                            })
                                            .unwrap_or(0.0);
                                        let right_btn_w = if self.is_fullscreen { 70.0 } else { 38.0 };
                                        let title_max_w = (ui.available_width() - tele_w - right_btn_w - 16.0).max(120.0);
                                        let (disp_title, was_truncated) = Self::ellipsize_to_width(
                                            ui.painter(),
                                            &title,
                                            FontId::proportional(13.0),
                                            title_max_w,
                                        );
                                        let title_resp = ui.label(
                                            RichText::new(disp_title).strong().size(13.0).color(Color32::WHITE),
                                        );
                                        if was_truncated {
                                            title_resp.on_hover_text(&title);
                                        }

                                        if let Some(tele) = &tele_opt {
                                            Self::pill(
                                                ui,
                                                tele,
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
                    if top_open_file {
                        self.pick_file_async(FilePickPurpose::Video);
                    }

                    // Precompute bottom HUD dimensions so all floating popovers sit cleanly above it.
                    // Keep the single-row threshold independent of pause state so Space/Play/Pause
                    // never causes a 32px vertical HUD jump.
                    let hud_margin_x = if self.is_fullscreen { 28.0 } else { 12.0 };
                    let hud_w = (canvas_rect.width() - hud_margin_x * 2.0).max(400.0);
                    let hud_inner_w = hud_w - 28.0;
                    let has_multi_audio = self.current_media.as_ref().is_some_and(|m| m.audio_tracks.len() > 1);
                    let min_single_row_w = 984.0 + if has_multi_audio { 88.0 } else { 0.0 };
                    let hud_two_row = hud_inner_w < min_single_row_w;
                    let hud_h = if hud_two_row { 116.0 } else { 84.0 };
                    let hud_bottom_gap = if self.is_fullscreen { 18.0 } else { 10.0 };
                    let popover_bottom_pad = hud_h + hud_bottom_gap + 10.0;

                    // 5) Floating Sync Popover (above bottom HUD)
                    if self.show_sync_popover {
                        let sync_pos = pos2(
                            (canvas_rect.right() - 320.0).max(canvas_rect.left() + 12.0),
                            (canvas_rect.bottom() - 92.0 - popover_bottom_pad).max(canvas_rect.top() + 52.0),
                        );
                        let sync_area = egui::Area::new(egui::Id::unique("local_sync_popover"))
                            .order(egui::Order::Foreground)
                            .fixed_pos(sync_pos)
                            .show(ctx, |ui| {
                                Frame::new()
                                    .fill(Color32::from_rgba_unmultiplied(16, 17, 19, 244))
                                    .stroke(Stroke::new(1.0, p.accent))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(Margin::symmetric(12, 10))
                                    .show(ui, |ui| {
                                        with_dark_hud_visuals(ui, |ui| {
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
                            (canvas_rect.bottom() - panel_h_est - popover_bottom_pad).max(canvas_rect.top() + 48.0),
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
                                    .fill(Color32::from_rgba_unmultiplied(15, 16, 18, 242))
                                    .stroke(Stroke::new(1.0, p.accent))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(Margin::symmetric(12, 10))
                                    .show(ui, |ui| {
                                        with_dark_hud_visuals(ui, |ui| {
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
                                                            s.color_auto.to_string()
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
                                                    toast_msg = Some(s.osd_color_reset.to_string());
                                                }
                                            });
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
                            if let Some(mpv) = &mut self.mpv {
                                mpv.apply_color_settings(&self.prefs.local_color);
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
                            (canvas_rect.bottom() - panel_h_est - popover_bottom_pad).max(canvas_rect.top() + 48.0),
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
                                    .fill(Color32::from_rgba_unmultiplied(15, 16, 18, 244))
                                    .stroke(Stroke::new(1.0, p.accent))
                                    .corner_radius(CornerRadius::same(7))
                                    .inner_margin(Margin::symmetric(12, 10))
                                    .show(ui, |ui| {
                                        with_dark_hud_visuals(ui, |ui| {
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
                                                    s.upscale_4k_auto_skip,
                                                    Color32::from_rgb(205, 210, 216),
                                                    Color32::from_rgba_unmultiplied(45, 42, 38, 200),
                                                    p.border,
                                                );
                                            } else if self.prefs.local_upscale.is_active() {
                                                let badge = if active_shaders > 0 {
                                                    let shader_word = if active_shaders == 1 {
                                                        s.upscale_shader_singular
                                                    } else {
                                                        s.upscale_shader_plural
                                                    };
                                                    format!(
                                                        "{} · {} {}",
                                                        self.prefs.local_upscale.preset.short_badge(),
                                                        active_shaders,
                                                        shader_word
                                                    )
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
                                            ui.label(RichText::new(gpu_txt).size(10.5).color(Color32::from_rgb(205, 212, 220)));
                                            if let Some((sw, sh)) = src_dims {
                                                ui.label(
                                                    RichText::new(format!("· {} {sw}×{sh}", s.upscale_source_label))
                                                        .size(10.5)
                                                        .color(Color32::from_rgb(162, 170, 180)),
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
                                                .on_hover_text(format!("{}: {}", s.upscale_recommended_tip, rec_preset.label()))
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
                                                            format!("{} ({})", preset.label(), s.upscale_heavy_tag)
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
                                                .color(Color32::from_rgb(168, 176, 186)),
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
                                                .on_hover_text(s.upscale_crispness_tip);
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
                                                    s.upscale_ab_showing_orig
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
                                                    s.osd_ab_original.to_string()
                                                } else {
                                                    format!("A/B: {}", self.prefs.local_upscale.preset.label())
                                                });
                                            }

                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                if ui.small_button(s.color_reset_all).clicked() {
                                                    self.prefs.local_upscale = LocalUpscaleSettings::default();
                                                    self.upscale_ab_bypass = false;
                                                    up_changed = true;
                                                    up_toast = Some(s.osd_upscale_off.to_string());
                                                }
                                            });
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
                    let lowres_dims = if !self.prefs.local_upscale.is_active() && !self.show_upscale_popover {
                        self.current_media.as_ref().and_then(|m| {
                            if m.width >= LOW_RES_UPSCALE_MIN_W
                                && m.height >= LOW_RES_UPSCALE_MIN_H
                                && m.width <= LOW_RES_UPSCALE_MAX_W
                                && m.height <= LOW_RES_UPSCALE_MAX_H
                                && self.dismissed_upscale_prompt_path.as_ref() != Some(&m.path)
                            {
                                Some((m.width, m.height))
                            } else {
                                None
                            }
                        })
                    } else {
                        None
                    };
                    if let Some((low_w, low_h)) = lowres_dims {
                        let mut chosen_preset: Option<UpscalePreset> = None;
                        let mut dismiss_prompt = false;
                        let bar_w = 510.0f32.min((canvas_rect.width() - 28.0).max(300.0));
                        let bar_pos = pos2(
                            canvas_rect.center().x - bar_w * 0.5,
                            canvas_rect.top() + if hud_visible { top_h + 10.0 } else { 14.0 },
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
                                        with_dark_hud_visuals(ui, |ui| {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                RichText::new(format!(
                                                    "✨ {}×{} · {}",
                                                    low_w, low_h, s.upscale_prompt_lowres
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
                            self.dismissed_upscale_prompt_path =
                                self.current_media.as_ref().map(|m| m.path.clone());
                        }
                    }

                    // 6) Floating Bottom Cinema Amber Theater HUD
                    let hud_pos = pos2(
                        canvas_rect.left() + hud_margin_x,
                        canvas_rect.bottom() - hud_h - hud_bottom_gap,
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
                            let hud_resp = Frame::new()
                                .fill(Color32::from_rgba_unmultiplied(14, 15, 17, 234))
                                .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(p.border_strong.r(), p.border_strong.g(), p.border_strong.b(), 220)))
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(Margin::symmetric(14, 9))
                                .show(ui, |ui| {
                                    with_dark_hud_visuals(ui, |ui| {
                                    ui.set_min_width(hud_w - 28.0);
                                    ui.set_max_width(hud_w - 28.0);

                                    // Row 1: Machined Hi-Fi Scrubber + Recessed OLED Timecode
                                    if self.local_slider_dragging && !ctx.input(|i| i.pointer.any_down()) {
                                        self.local_slider_dragging = false;
                                    }
                                    let max_val = if self.total_dur_sec.is_finite() && self.total_dur_sec > 0.0 {
                                        self.total_dur_sec
                                    } else {
                                        1.0
                                    };
                                    let cur_pos = if self.current_pos_sec.is_finite() {
                                        self.current_pos_sec.max(0.0)
                                    } else {
                                        0.0
                                    };
                                    let frac = (cur_pos / max_val).clamp(0.0, 1.0) as f32;
                                    ui.horizontal(|ui| {
                                        let left_time_str = if self.prefs.show_remaining_time
                                            && self.total_dur_sec.is_finite()
                                            && self.total_dur_sec > 0.0
                                        {
                                            let rem = (self.total_dur_sec - cur_pos).max(0.0);
                                            format!("-{}", format_hms(rem))
                                        } else {
                                            format_hms(cur_pos)
                                        };
                                        let (time_rect, time_resp) = ui.allocate_exact_size(vec2(68.0, 19.0), Sense::click());
                                        ui.painter().rect(
                                            time_rect,
                                            CornerRadius::same(4),
                                            lcd_well_bg(&p),
                                            Stroke::new(1.0, p.border_strong),
                                            StrokeKind::Inside,
                                        );
                                        ui.painter().text(
                                            pos2(time_rect.right() - 5.0, time_rect.center().y),
                                            Align2::RIGHT_CENTER,
                                            left_time_str,
                                            FontId::monospace(11.0),
                                            if time_resp.hovered() { Color32::WHITE } else { lcd_accent(&p) },
                                        );
                                        if time_resp.hovered() {
                                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                        }
                                        if time_resp.on_hover_text(s.tip_time_toggle).clicked() {
                                            self.prefs.show_remaining_time = !self.prefs.show_remaining_time;
                                            self.save_prefs();
                                        }

                                        let bar_w = (ui.available_width() - 74.0).max(120.0);
                                        let (rect, resp) = ui.allocate_exact_size(vec2(bar_w, 19.0), Sense::click_and_drag());
                                        let track_h = 7.0;
                                        let track = Rect::from_center_size(rect.center(), vec2(rect.width(), track_h));
                                        let track_w = track.width().max(1.0);
                                        let painter = ui.painter();
                                        painter.rect_filled(track, 3.5, lcd_well_bg(&p));
                                        painter.rect_stroke(track, 3.5, Stroke::new(1.0, p.border_strong), StrokeKind::Inside);
                                        let fill_w = track_w * frac;
                                        if fill_w > 1.0 {
                                            let filled = Rect::from_min_size(track.min, vec2(fill_w, track_h));
                                            painter.rect_filled(filled, 3.5, p.accent);
                                            painter.line_segment(
                                                [
                                                    pos2(filled.left() + 2.0, filled.top() + 1.5),
                                                    pos2((filled.right() - 2.0).max(filled.left() + 2.0), filled.top() + 1.5),
                                                ],
                                                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 70)),
                                            );
                                        }
                                        if let Some(m) = &self.current_media
                                            && m.chapters.len() > 1
                                            && max_val > 1.0
                                        {
                                            for ch in &m.chapters {
                                                if !ch.start_sec.is_finite() || ch.start_sec <= 1.0 || ch.start_sec >= max_val - 1.0 {
                                                    continue;
                                                }
                                                let cf = (ch.start_sec / max_val).clamp(0.0, 1.0) as f32;
                                                let tx = track.left() + track_w * cf;
                                                painter.line_segment(
                                                    [pos2(tx, track.top() - 2.5), pos2(tx, track.bottom() + 2.5)],
                                                    Stroke::new(1.3, Color32::from_rgba_unmultiplied(255, 255, 255, 175)),
                                                );
                                            }
                                        }
                                        let knob_x = (track.left() + fill_w).clamp(track.left() + 5.0, track.right() - 5.0);
                                        let hot = resp.hovered() || resp.dragged();
                                        let knob = Rect::from_center_size(
                                            pos2(knob_x, track.center().y),
                                            vec2(if hot { 13.0 } else { 11.0 }, if hot { 14.0 } else { 12.0 }),
                                        );
                                        painter.rect(
                                            knob,
                                            CornerRadius::same(3),
                                            Color32::from_rgb(44, 47, 52),
                                            Stroke::new(1.2, if hot { p.accent } else { p.selected_border }),
                                            StrokeKind::Inside,
                                        );
                                        painter.line_segment(
                                            [pos2(knob.center().x, knob.top() + 2.5), pos2(knob.center().x, knob.bottom() - 2.5)],
                                            Stroke::new(1.4, p.accent),
                                        );
                                        if resp.hovered() {
                                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                        }

                                        if resp.drag_started() {
                                            self.local_slider_dragging = true;
                                        }
                                        if (resp.dragged() || resp.drag_stopped() || resp.clicked())
                                            && let Some(pos) = resp.interact_pointer_pos()
                                        {
                                            let f = ((pos.x - track.left()) / track_w).clamp(0.0, 1.0) as f64;
                                            if f.is_finite() {
                                                self.current_pos_sec = f * max_val;
                                            }
                                        }
                                        if resp.drag_stopped() || resp.clicked() {
                                            self.local_slider_dragging = false;
                                            if let Some(mpv) = &self.mpv
                                                && self.current_pos_sec.is_finite()
                                            {
                                                mpv.seek_absolute(self.current_pos_sec);
                                            }
                                        }
                                        if let Some(hover_pos) = resp.hover_pos() {
                                            let hf = ((hover_pos.x - track.left()) / track_w).clamp(0.0, 1.0) as f64;
                                            if hf.is_finite() {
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
                                        }

                                        ui.label(
                                            RichText::new(format_hms(if self.total_dur_sec.is_finite() {
                                                self.total_dur_sec.max(0.0)
                                            } else {
                                                0.0
                                            }))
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
                                    let (cur_vol, cur_muted, cur_speed, cur_night) = self
                                        .mpv
                                        .as_ref()
                                        .map(|m| (m.volume, m.muted, m.speed, m.night_mode))
                                        .unwrap_or((100.0, false, 1.0, false));

                                    let mut draw_secondary_tools = |app: &mut Self, ui: &mut egui::Ui| {
                                        // Always-on-Top Pin
                                        if icons::icon_button(
                                            ui,
                                            Icon::Pin,
                                            s.tip_always_on_top,
                                            26.0,
                                            if app.always_on_top { p.accent } else { Color32::WHITE },
                                            if app.always_on_top { p.accent_subtle } else { btn_bg },
                                            btn_hover,
                                            if app.always_on_top { p.accent } else { btn_border },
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
                                            && let Some(mpv) = &mut app.mpv
                                        {
                                            let next = !cur_night;
                                            mpv.set_night_mode(next);
                                            app.prefs.local_night_mode = next;
                                            app.save_prefs();
                                            app.show_osd_toast(if next { s.osd_night_on } else { s.osd_night_off });
                                        }

                                        // GPU Upscale Studio popover toggle (live neural GLSL shaders)
                                        let up_skipped_4k = app
                                            .mpv
                                            .as_ref()
                                            .map(|m| m.upscale_auto_skipped_4k)
                                            .unwrap_or(false);
                                        let up_active = app.show_upscale_popover
                                            || (app.prefs.local_upscale.is_active() && !up_skipped_4k);
                                        let up_col = if app.upscale_ab_bypass {
                                            p.gold
                                        } else if up_skipped_4k && !app.show_upscale_popover {
                                            p.muted
                                        } else if up_active {
                                            p.accent
                                        } else {
                                            Color32::WHITE
                                        };
                                        let up_tip = if up_skipped_4k {
                                            s.upscale_4k_skip_tip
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
                                            app.show_upscale_popover = !app.show_upscale_popover;
                                            if app.show_upscale_popover {
                                                app.show_color_popover = false;
                                                app.show_sync_popover = false;
                                            }
                                        }

                                        // Color & HDR Studio popover toggle (live GPU shaders)
                                        let color_active = app.show_color_popover
                                            || app.prefs.local_color.is_modified();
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
                                            app.show_color_popover = !app.show_color_popover;
                                            if app.show_color_popover {
                                                app.show_upscale_popover = false;
                                                app.show_sync_popover = false;
                                            }
                                        }

                                        // Sync popover toggle (±ms)
                                        let sync_active = app.show_sync_popover
                                            || app.mpv.as_ref().map(|m| m.audio_delay_ms != 0 || m.sub_delay_ms != 0).unwrap_or(false);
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
                                            app.show_sync_popover = !app.show_sync_popover;
                                            if app.show_sync_popover {
                                                app.show_color_popover = false;
                                                app.show_upscale_popover = false;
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
                                        let embedded_list: Vec<EmbeddedSubtitle> = app
                                            .current_media
                                            .as_ref()
                                            .map(|m| m.embedded_subtitles.clone())
                                            .unwrap_or_default();
                                        let ext_lbl = app.external_subtitle.as_ref().map(|sub| {
                                            let fname = sub.original_path.file_name().unwrap_or_default().to_string_lossy();
                                            format!("[SRT] {fname}")
                                        });
                                        let sub_short = match app.sub_selection {
                                            SubSelection::None => s.hud_sub_off.to_string(),
                                            SubSelection::External => "SUB: SRT".to_string(),
                                            SubSelection::Embedded(idx) => embedded_list
                                                .get(idx)
                                                .map(|sub| format!("SUB: {}", sub.language.to_uppercase()))
                                                .unwrap_or_else(|| "SUB".to_string()),
                                        };
                                        let mut next_sub = app.sub_selection;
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
                                        if next_sub != app.sub_selection {
                                            act_sub_changed = Some(next_sub);
                                        }

                                        // Quick Audio track dropdown (only when 2+ tracks)
                                        let audio_list: Vec<AudioTrack> = app
                                            .current_media
                                            .as_ref()
                                            .map(|m| m.audio_tracks.clone())
                                            .unwrap_or_default();
                                        if audio_list.len() > 1 {
                                            let cur_a = audio_list
                                                .get(app.selected_audio)
                                                .map(|t| format!("AUD: {}", t.language.to_uppercase()))
                                                .unwrap_or_else(|| "AUD".to_string());
                                            let mut next_a = app.selected_audio;
                                            egui::ComboBox::from_id_salt("local_hud_audio_sel")
                                                .selected_text(cur_a)
                                                .width(82.0)
                                                .show_ui(ui, |ui| {
                                                    for (idx, tr) in audio_list.iter().enumerate() {
                                                        ui.selectable_value(&mut next_a, idx, tr.display_label());
                                                    }
                                                });
                                            if next_a != app.selected_audio {
                                                act_audio_changed = Some(next_a);
                                            }
                                        }
                                    };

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
                                        if icons::icon_button(ui, Icon::Rewind, s.tip_local_rew_10s, 28.0, Color32::WHITE, btn_bg, btn_hover, btn_border).clicked()
                                            && let Some(mpv) = &self.mpv
                                        {
                                            mpv.seek_relative(-10.0);
                                        }
                                        if icons::icon_button(ui, Icon::Forward, s.tip_local_fwd_10s, 28.0, Color32::WHITE, btn_bg, btn_hover, btn_border).clicked()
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
                                            .on_hover_text(s.tip_local_vol_minus)
                                            .clicked()
                                        {
                                            new_local_vol = Some((cur_vol - step_btn).clamp(0.0, 150.0));
                                        }

                                        let mut vol_f32 = cur_vol as f32;
                                        let vol_resp = draw_hifi_fader(ui, &mut vol_f32, 0.0, 150.0, 115.0, p.accent, &p)
                                            .on_hover_text(format!("{}: {:.0}% ({})", s.osd_volume, vol_f32, s.tip_local_vol_wheel));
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
                                            .on_hover_text(s.tip_local_vol_plus)
                                            .clicked()
                                        {
                                            new_local_vol = Some((cur_vol + step_btn).clamp(0.0, 150.0));
                                        }

                                        let vol_lbl = if cur_muted {
                                            s.badge_mute.to_string()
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
                                            .on_hover_text(s.tip_local_vol_reset)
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
                                        let spd_lbl = format_playback_speed(cur_speed);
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
                                            .on_hover_text(format!("{} [ / ] ({})", s.local_speed_label, s.tip_speed_right_click));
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
                                            self.show_osd_toast(format!("{} {}", s.osd_speed, format_playback_speed(next)));
                                        } else if spd_resp.secondary_clicked()
                                            && let Some(mpv) = &mut self.mpv
                                        {
                                            mpv.set_speed(1.0);
                                            self.show_osd_toast(format!("{} {}", s.osd_speed, format_playback_speed(1.0)));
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

                                            if !hud_two_row {
                                                draw_secondary_tools(self, ui);
                                            }
                                        });
                                    });

                                    if hud_two_row {
                                        ui.add_space(4.0);
                                        ui.horizontal(|ui| {
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                ui.spacing_mut().item_spacing.x = 5.0;
                                                draw_secondary_tools(self, ui);
                                            });
                                        });
                                    }
                                    });
                                })
                                .response;
                            // Subtle top anodized catchlight along bottom HUD chassis
                            let hr = hud_resp.rect;
                            ui.painter().line_segment(
                                [pos2(hr.left() + 8.0, hr.top() + 1.5), pos2(hr.right() - 8.0, hr.top() + 1.5)],
                                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 24)),
                            );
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
                        self.pick_file_async(FilePickPurpose::Subtitle);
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

}
