use std::sync::atomic::Ordering;

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Frame, Layout, Margin, RichText, Sense,
    Stroke, StrokeKind, pos2, vec2,
};

use crate::ffmpeg::{SubtitleBgStyle, SubtitleStyle};
use crate::i18n::{self, Lang};
use crate::mpv_player::{find_mpv_library, mpv_install_hint_for_os};
use crate::net_utils::format_hms;

use super::TxCasterApp;
use super::types::{AppMode, FfmpegModal, FilePickPurpose, ModalAction, MpvModal, MpvModalAction};

impl TxCasterApp {
    pub(super) fn draw_ffmpeg_modal(&mut self, ctx: &egui::Context) {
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
                        let cancelling = cancel.load(Ordering::Relaxed);
                        let cancel_lbl = if cancelling { "Cancelling..." } else { s.ff_modal_cancel };
                        if ui
                            .add_enabled(!cancelling, egui::Button::new(cancel_lbl))
                            .clicked()
                        {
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
                    let was_confirm = matches!(self.ffmpeg_modal, FfmpegModal::Confirm { .. });
                    self.ffmpeg_modal = FfmpegModal::None;
                    if was_confirm {
                        self.push_log(s.log_ffmpeg_postponed.to_string());
                    }
                }
            }
        }
    }

    pub(super) fn draw_mpv_modal(&mut self, ctx: &egui::Context) {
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
                        let cancelling = cancel.load(Ordering::Relaxed);
                        let cancel_lbl = if cancelling { "Cancelling..." } else { s.ff_modal_cancel };
                        if ui
                            .add_enabled(!cancelling, egui::Button::new(cancel_lbl))
                            .clicked()
                        {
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
                    if let Some(lib) = &self.mpv_lib_path {
                        self.push_log(format!("Local Player engine found: {}", lib.display()));
                        self.mpv_modal = MpvModal::None;
                        let start_pos = self.pending_pull_pos_sec.take();
                        if self.current_media.is_some() {
                            self.play_current_media_locally(start_pos);
                        }
                    } else {
                        self.push_log(
                            "libmpv still not found — please install libmpv and click Recheck again."
                                .to_string(),
                        );
                    }
                }
                MpvModalAction::Dismiss => {
                    self.pending_pull_pos_sec = None;
                    self.mpv_modal = MpvModal::None;
                }
            }
        }
    }


    pub(super) fn draw_subtitle_style_modal(&mut self, ctx: &egui::Context) {
        if !self.show_sub_style_modal {
            return;
        }
        let s = i18n::strings(self.prefs.lang);
        let p = self.palette;
        let mut open = self.show_sub_style_modal;
        let mut close_clicked = false;
        let mut apply_resume_clicked = false;
        let mut enable_burn_in_clicked = false;
        let mut pick_font_clicked = false;
        let mut changed = false;
        let is_local_mode = self.mode == AppMode::LocalPlayer;
        let active_playback = !is_local_mode && self.is_playback_active();
        let pos_label = format_hms(self.current_pos_sec.max(0.0));
        let local_live_note = match self.prefs.lang {
            Lang::Cs => "Styly se v Lokálním kině aplikují okamžitě bez překódování.",
            Lang::De => "Stile werden im Lokalen Kino sofort live ohne Transkodierung angewendet.",
            Lang::En => "Styles apply live in Local Theater immediately without transcoding.",
        };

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

                    if ui.button(s.sub_style_load_font).clicked() {
                        pick_font_clicked = true;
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
                        let note_txt = if is_local_mode {
                            if is_bitmap_active {
                                s.sub_style_tip_bitmap
                            } else {
                                local_live_note
                            }
                        } else if is_bitmap_active {
                            s.sub_style_tip_bitmap
                        } else {
                            s.sub_style_note
                        };
                        ui.label(RichText::new(note_txt).small().color(p.muted));
                        if !is_local_mode && !self.prefs.burn_in && !is_bitmap_active {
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
                        if is_local_mode {
                            let done_btn = egui::Button::new(
                                RichText::new(s.sub_style_done).strong().color(p.on_accent()),
                            )
                            .fill(p.accent)
                            .stroke(Stroke::new(1.0, p.accent))
                            .corner_radius(CornerRadius::same(6));
                            if ui.add(done_btn).clicked() {
                                close_clicked = true;
                            }
                        } else if active_playback {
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
        if pick_font_clicked {
            self.pick_file_async(FilePickPurpose::Font);
        }
        if !is_local_mode && enable_burn_in_clicked {
            self.prefs.burn_in = true;
            changed = true;
        }
        if changed {
            self.save_prefs();
            if let Some(mpv) = &self.mpv {
                mpv.apply_subtitle_style(&self.prefs.subtitle_style);
            }
            if !is_local_mode && active_playback && !apply_resume_clicked {
                self.pending_stream_apply = true;
            }
        }
        if !is_local_mode && apply_resume_clicked {
            self.apply_and_resume();
        }
    }

}
