use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Layout, Margin, Rect,
    RichText, ScrollArea, Sense, Stroke, StrokeKind, Vec2, pos2, vec2,
};

use crate::APP_VERSION;
use crate::ffmpeg::{AudioTarget, ContainerFormat, MAX_TV_AUDIO_SAMPLE_RATE};
use crate::i18n::{self, Lang};
use crate::icons::{self, Icon};
use crate::net_utils::format_hms;
use crate::theme::{self, ThemeId};
use crate::upscale::{TvUpscaleQuality, TvUpscaleTarget, compute_tv_upscale_dims};

use super::TxCasterApp;
use super::types::{AppEvent, AppMode, FilePickPurpose, SubSelection, SubTelemetryMode, format_bitrate};
use super::widgets::{
    LOW_RES_UPSCALE_MAX_H, LOW_RES_UPSCALE_MAX_W, LOW_RES_UPSCALE_MIN_H, LOW_RES_UPSCALE_MIN_W,
    draw_hifi_fader, hifi_led_chip, hifi_rack_toggle, lcd_accent, lcd_text_muted, lcd_text_primary,
    lcd_well_bg, lerp_color, paint_lcd_well, paint_traffic_dot,
};

impl TxCasterApp {
    pub(super) fn draw_header_bar(&mut self, root: &mut egui::Ui, ctx: &egui::Context) {
        let p = self.palette;
        let s = i18n::strings(self.prefs.lang);
        let is_focused = ctx.input(|i| i.focused);
        let is_maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));

        let bar_fill = if p.is_light {
            p.panel
        } else {
            lerp_color(p.panel, p.background, 0.25)
        };

        egui::Panel::top("header_bar")
            .frame(
                Frame::new()
                    .fill(bar_fill)
                    .stroke(Stroke::new(1.0, p.border_strong))
                    .inner_margin(Margin::symmetric(12, 6)),
            )
            .show(root, |ui| {
                let mut close_win = false;
                let mut min_win = false;
                let mut toggle_max = false;
                let mut req_toggle_shade = false;

                ui.horizontal(|ui| {
                    // TxPlayer-style Traffic-Light window controls (Close / Minimize / Maximize)
                    let dot_r = 5.4;
                    let (dots_rect, _) = ui.allocate_exact_size(vec2(52.0, 22.0), Sense::hover());
                    let cy = dots_rect.center().y;
                    let start_x = dots_rect.left() + 7.0;
                    let spacing = 17.5;

                    let close_rect = Rect::from_center_size(pos2(start_x, cy), Vec2::splat(15.0));
                    let min_rect = Rect::from_center_size(pos2(start_x + spacing, cy), Vec2::splat(15.0));
                    let max_rect = Rect::from_center_size(pos2(start_x + spacing * 2.0, cy), Vec2::splat(15.0));

                    let close_resp = ui
                        .interact(close_rect, ui.scope_id().with("win_close"), Sense::click())
                        .on_hover_text(s.win_close);
                    let min_resp = ui
                        .interact(min_rect, ui.scope_id().with("win_min"), Sense::click())
                        .on_hover_text(s.win_minimize);
                    let max_resp = ui
                        .interact(max_rect, ui.scope_id().with("win_max"), Sense::click())
                        .on_hover_text(if is_maximized { s.win_restore } else { s.win_maximize });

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

                    // Winamp Windowshade collapse/expand button (Smart TV mode)
                    if self.mode == AppMode::SmartTv {
                        let sh_ic = if self.shade_mode { Icon::Unshade } else { Icon::Shade };
                        let sh_tip = if self.shade_mode {
                            s.tip_shade_expand
                        } else {
                            s.tip_shade_collapse
                        };
                        if icons::icon_button(
                            ui,
                            sh_ic,
                            sh_tip,
                            22.0,
                            if self.shade_mode { p.accent } else { p.text_secondary },
                            if self.shade_mode { p.accent_subtle } else { p.surface },
                            p.hover,
                            if self.shade_mode { p.selected_border } else { p.border },
                        )
                        .clicked()
                        {
                            req_toggle_shade = true;
                        }
                    }

                    // Subtle vertical hairline divider
                    let (div_r, _) = ui.allocate_exact_size(vec2(6.0, 18.0), Sense::hover());
                    ui.painter().line_segment(
                        [pos2(div_r.center().x, div_r.top() + 2.0), pos2(div_r.center().x, div_r.bottom() - 2.0)],
                        Stroke::new(1.0, p.border_strong),
                    );

                    // Brand mark pill "Tx" + wordmark + LCD version tag
                    let brand_left = ui.cursor().left();
                    Frame::new()
                        .fill(p.accent_subtle)
                        .stroke(Stroke::new(1.0, p.accent))
                        .corner_radius(CornerRadius::same(4))
                        .inner_margin(Margin::symmetric(6, 1))
                        .show(ui, |ui| {
                            ui.label(RichText::new("Tx").monospace().strong().size(11.5).color(p.accent));
                        });
                    ui.label(RichText::new("TxCaster").strong().size(14.0).color(p.text));
                    hifi_led_chip(ui, &format!("v{APP_VERSION}"), lcd_accent(&p), lcd_well_bg(&p), p.border_strong);

                    ui.add_space(6.0);

                    // Segmented Two-World Mode Switcher: [Cast] Smart TV | [Monitor] Local
                    let mut req_mode: Option<AppMode> = None;
                    let switcher_resp = Frame::new()
                        .fill(lcd_well_bg(&p))
                        .stroke(Stroke::new(1.0, p.border_strong))
                        .corner_radius(CornerRadius::same(6))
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
                                        (Color32::TRANSPARENT, lcd_text_muted(&p))
                                    };
                                    let galley = ui.painter().layout_no_wrap(
                                        label.to_string(),
                                        FontId::monospace(10.8),
                                        fg,
                                    );
                                    let w = 13.0 + 4.0 + galley.size().x + 12.0;
                                    let (r, resp) = ui.allocate_exact_size(vec2(w, 20.0), Sense::click());
                                    let fill = if active {
                                        bg
                                    } else if resp.hovered() {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 18)
                                    } else {
                                        Color32::TRANSPARENT
                                    };
                                    ui.painter().rect_filled(r, CornerRadius::same(4), fill);
                                    let ic_rect = Rect::from_center_size(
                                        pos2(r.left() + 11.0, r.center().y),
                                        vec2(12.0, 12.0),
                                    );
                                    icons::draw(ui.painter(), ic_rect, icon, fg);
                                    ui.painter().galley(
                                        pos2(ic_rect.right() + 4.0, r.center().y - galley.size().y * 0.5),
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
                            AppMode::SmartTv => self.switch_to_smart_tv(ctx),
                            AppMode::LocalPlayer => self.switch_to_local(),
                        }
                    }

                    let right_area_start = ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        // Language pill switcher (EN / CS / DE)
                        for &lang in Lang::ALL.iter().rev() {
                            let active = self.prefs.lang == lang;
                            let btn = egui::Button::new(
                                RichText::new(lang.code())
                                    .monospace()
                                    .size(10.2)
                                    .strong()
                                    .color(if active { p.on_accent() } else { p.text_secondary }),
                            )
                            .fill(if active { p.accent } else { p.surface })
                            .stroke(Stroke::new(1.0, if active { p.accent } else { p.border }))
                            .corner_radius(CornerRadius::same(4))
                            .min_size(vec2(26.0, 22.0));
                            if ui.add(btn).clicked() && !active {
                                self.prefs.lang = lang;
                                self.save_prefs();
                            }
                        }

                        ui.add_space(4.0);

                        // Theme picker with live swatch dot
                        let mut chosen_theme = self.prefs.theme;
                        let theme_w = if ui.available_width() < 360.0 { 112.0 } else { 136.0 };
                        egui::ComboBox::from_id_salt("theme_picker")
                            .selected_text(chosen_theme.name())
                            .width(theme_w)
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
                            self.palette = theme::apply(ctx, chosen_theme);
                            self.save_prefs();
                        }
                        let theme_lbl = ui.label(RichText::new(s.theme_label).small().color(p.muted));
                        theme_lbl.rect.left()
                    }).inner;

                    // Drag zone across the empty center of the titlebar
                    let drag_left = drag_start_x.max(brand_left);
                    if right_area_start - drag_left > 16.0 {
                        let drag_rect = Rect::from_min_max(
                            pos2(drag_left, dots_rect.top() - 4.0),
                            pos2(right_area_start - 8.0, dots_rect.bottom() + 4.0),
                        );
                        let drag_resp = ui.interact(
                            drag_rect,
                            ui.scope_id().with("studio_titlebar_drag"),
                            Sense::click_and_drag(),
                        );
                        if drag_resp.double_clicked() {
                            if self.shade_mode {
                                req_toggle_shade = true;
                            } else {
                                toggle_max = true;
                            }
                        } else if drag_resp.drag_started_by(egui::PointerButton::Primary) {
                            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                        }
                    }
                });

                if close_win {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else if min_win {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                } else if req_toggle_shade {
                    self.set_shade_mode(ctx, !self.shade_mode);
                } else if toggle_max {
                    if self.shade_mode {
                        self.set_shade_mode(ctx, false);
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
                }
            });
    }

    // =========================================================================
    // WINAMP WINDOWSHADE MINI-BAR (Smart TV Compact Mode)
    // =========================================================================
    pub(super) fn draw_windowshade_bar(&mut self, root: &mut egui::Ui, ctx: &egui::Context) {
        let p = self.palette;
        let s = i18n::strings(self.prefs.lang);

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(p.panel)
                    .inner_margin(Margin::symmetric(10, 5)),
            )
            .show(root, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;

                    // Right transport controls first width calculation (5 × 26px buttons + spacing + optional Pull + Unshade)
                    let show_pull = self.current_media.is_some();
                    let right_w = 26.0 * 5.0 + 5.0 * 5.0 + if show_pull { 84.0 + 5.0 } else { 0.0 } + 26.0 + 5.0;
                    let lcd_w = (ui.available_width() - right_w - 6.0).max(160.0);

                    // Compact Recessed LCD Pill
                    let (lcd_rect, lcd_resp) = ui.allocate_exact_size(vec2(lcd_w, 28.0), Sense::click());
                    paint_lcd_well(ui.painter(), lcd_rect, &p, 5);

                    let is_playing = self.playback_state == "PLAYING";
                    let is_err = self.playback_state == "ERROR" || self.playback_state == "TV_OFFLINE";
                    let led_col = if is_playing {
                        lcd_accent(&p)
                    } else if is_err {
                        p.danger
                    } else if self.playback_state == "PAUSED_PLAYBACK" || self.playback_state == "CONNECTING" {
                        p.gold
                    } else {
                        lcd_text_muted(&p)
                    };

                    let led_c = pos2(lcd_rect.left() + 11.0, lcd_rect.center().y);
                    if is_playing || is_err {
                        ui.painter().circle_filled(
                            led_c,
                            5.0,
                            Color32::from_rgba_unmultiplied(led_col.r(), led_col.g(), led_col.b(), 60),
                        );
                    }
                    ui.painter().circle_filled(led_c, 2.8, led_col);

                    let time_str = if self.prefs.show_remaining_time && self.total_dur_sec > 0.0 {
                        format!("-{}", format_hms((self.total_dur_sec - self.current_pos_sec).max(0.0)))
                    } else {
                        format_hms(self.current_pos_sec)
                    };
                    let time_x = lcd_rect.left() + 21.0;
                    ui.painter().text(
                        pos2(time_x, lcd_rect.center().y),
                        Align2::LEFT_CENTER,
                        &time_str,
                        FontId::monospace(13.0),
                        lcd_accent(&p),
                    );

                    // Optional live buffer % on far right of mini-LCD
                    let buf_reserve = if let Some(pct) = self.telemetry.buffer_pct() {
                        let btxt = format!("{pct}%");
                        ui.painter().text(
                            pos2(lcd_rect.right() - 8.0, lcd_rect.center().y),
                            Align2::RIGHT_CENTER,
                            btxt,
                            FontId::monospace(10.5),
                            if pct >= 45 { lcd_accent(&p) } else { p.gold },
                        );
                        42.0
                    } else {
                        10.0
                    };

                    let title_left = time_x + 76.0;
                    let title_max_w = (lcd_rect.right() - buf_reserve - title_left).max(0.0);
                    if title_max_w > 12.0 {
                        let raw_title = self
                            .current_media
                            .as_ref()
                            .and_then(|m| m.path.file_name().map(|n| n.to_string_lossy().into_owned()))
                            .unwrap_or_else(|| s.drop_prompt.to_string());
                        let (disp_title, _) = Self::ellipsize_to_width(
                            ui.painter(),
                            &raw_title,
                            FontId::proportional(11.5),
                            title_max_w,
                        );
                        ui.painter().text(
                            pos2(title_left, lcd_rect.center().y),
                            Align2::LEFT_CENTER,
                            disp_title,
                            FontId::proportional(11.5),
                            lcd_text_primary(&p),
                        );
                    }

                    if lcd_resp.hovered() {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                    if lcd_resp.clicked() {
                        if let Some(pos) = lcd_resp.interact_pointer_pos()
                            && pos.x < title_left
                        {
                            self.prefs.show_remaining_time = !self.prefs.show_remaining_time;
                            self.save_prefs();
                        } else {
                            self.pick_file_async(FilePickPurpose::Video);
                        }
                    }

                    // Compact tactile transport buttons
                    if icons::icon_button(ui, Icon::Rewind, s.tip_rew, 26.0, p.text, p.surface, p.hover, p.border).clicked() {
                        self.cmd_seek_absolute((self.current_pos_sec - 30.0).max(0.0));
                    }
                    if icons::icon_button(ui, Icon::Play, s.tip_play, 26.0, p.accent, p.surface, p.hover, p.selected_border).clicked() {
                        self.handle_smart_tv_play_button();
                    }
                    if icons::icon_button(ui, Icon::Pause, s.tip_pause, 26.0, p.text, p.surface, p.hover, p.border).clicked() {
                        self.send_simple_cmd("Pause", |c| c.pause());
                    }
                    if icons::icon_button(ui, Icon::Stop, s.tip_stop, 26.0, p.danger, p.surface, p.hover, p.border).clicked() {
                        self.stop_tv_gracefully("Stop", true);
                    }
                    if icons::icon_button(ui, Icon::Forward, s.tip_fwd, 26.0, p.text, p.surface, p.hover, p.border).clicked() {
                        self.cmd_seek_absolute(self.current_pos_sec + 30.0);
                    }

                    if show_pull {
                        let pull_btn = egui::Button::new(
                            RichText::new(s.handoff_pull_pc)
                                .monospace()
                                .size(10.5)
                                .strong()
                                .color(p.accent),
                        )
                        .fill(p.surface)
                        .stroke(Stroke::new(1.0, p.selected_border))
                        .corner_radius(CornerRadius::same(5))
                        .min_size(vec2(78.0, 26.0));
                        if ui.add(pull_btn).on_hover_text(s.tip_pull_pc).clicked() {
                            self.pull_to_pc();
                        }
                    }

                    if icons::icon_button(
                        ui,
                        Icon::Unshade,
                        s.tip_shade_expand_short,
                        26.0,
                        p.accent,
                        p.accent_subtle,
                        p.hover,
                        p.selected_border,
                    )
                    .clicked()
                    {
                        self.set_shade_mode(ctx, false);
                    }
                });

                // Ultra-slim full-width mini progress bar right underneath
                ui.add_space(4.0);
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
                let (bar_r, bar_resp) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::click_and_drag());
                ui.painter().rect_filled(bar_r, 3.0, lcd_well_bg(&p));
                ui.painter().rect_stroke(bar_r, 3.0, Stroke::new(1.0, p.border_strong), StrokeKind::Inside);
                let bar_w = bar_r.width().max(1.0);
                let fw = bar_w * frac;
                if fw > 1.0 {
                    ui.painter().rect_filled(Rect::from_min_size(bar_r.min, vec2(fw, bar_r.height())), 3.0, p.accent);
                }
                if bar_resp.hovered() {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                if (bar_resp.clicked() || bar_resp.drag_stopped())
                    && let Some(pos) = bar_resp.interact_pointer_pos()
                {
                    let f = ((pos.x - bar_r.left()) / bar_w).clamp(0.0, 1.0) as f64;
                    if f.is_finite() {
                        self.current_pos_sec = f * max_val;
                        if self.controller.is_some() {
                            self.cmd_seek_absolute(self.current_pos_sec);
                        }
                    }
                }
            });
    }

    fn handle_smart_tv_play_button(&mut self) {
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

    // =========================================================================
    // MAIN HYBRID TXPLAYER HI-FI DECK + WINAMP RACK DRAWERS (Smart TV Mode)
    // =========================================================================
    pub(super) fn draw_smart_tv_dashboard(&mut self, root: &mut egui::Ui, ctx: &egui::Context) {
        let p = self.palette;
        let s = i18n::strings(self.prefs.lang);

        let mut load_recent_path: Option<PathBuf> = None;
        let mut clear_recent_history = false;
        let mut jump_chapter_sec: Option<f64> = None;
        let mut do_skip_intro = false;
        let mut ep_step: isize = 0;

        // ---------------------------------------------------------------------
        // TOP HERO HI-FI CONTROL DECK (Always visible — Winamp/TxPlayer Head Unit)
        // ---------------------------------------------------------------------
        egui::Panel::top("hifi_main_deck")
            .frame(
                Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0, p.border_strong))
                    .inner_margin(Margin::symmetric(14, 10)),
            )
            .show(root, |ui| {
                // === 1. RECESSED OLED / LCD DISPLAY WELL ===
                let lcd_h = 94.0;
                let lcd_w = ui.available_width();
                let (lcd_rect, _) = ui.allocate_exact_size(vec2(lcd_w, lcd_h), Sense::hover());
                paint_lcd_well(ui.painter(), lcd_rect, &p, 7);

                let left_w = 158.0_f32;
                let right_w = 228.0_f32;
                let div1_x = lcd_rect.left() + left_w;
                let div2_x = (lcd_rect.right() - right_w).max(div1_x + 180.0);
                let div_col = Color32::from_rgba_unmultiplied(255, 255, 255, 18);
                ui.painter().line_segment(
                    [pos2(div1_x, lcd_rect.top() + 8.0), pos2(div1_x, lcd_rect.bottom() - 8.0)],
                    Stroke::new(1.0, div_col),
                );
                ui.painter().line_segment(
                    [pos2(div2_x, lcd_rect.top() + 8.0), pos2(div2_x, lcd_rect.bottom() - 8.0)],
                    Stroke::new(1.0, div_col),
                );

                // --- LCD LEFT: Glowing Timecode + Status LED ---
                let left_rect = Rect::from_min_max(
                    pos2(lcd_rect.left() + 10.0, lcd_rect.top() + 7.0),
                    pos2(div1_x - 8.0, lcd_rect.bottom() - 7.0),
                );
                let time_click_rect = Rect::from_min_max(
                    left_rect.min,
                    pos2(left_rect.right(), left_rect.top() + 36.0),
                );
                let time_resp = ui
                    .interact(time_click_rect, ui.scope_id().with("lcd_timecode_toggle"), Sense::click())
                    .on_hover_text(s.tip_time_toggle);
                if time_resp.hovered() {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                if time_resp.clicked() {
                    self.prefs.show_remaining_time = !self.prefs.show_remaining_time;
                    self.save_prefs();
                }

                let main_time_str = if self.prefs.show_remaining_time && self.total_dur_sec > 0.0 {
                    format!("-{}", format_hms((self.total_dur_sec - self.current_pos_sec).max(0.0)))
                } else {
                    format_hms(self.current_pos_sec)
                };
                let time_col = if time_resp.hovered() {
                    lerp_color(lcd_accent(&p), Color32::WHITE, 0.25)
                } else {
                    lcd_accent(&p)
                };
                ui.painter().text(
                    pos2(left_rect.left(), left_rect.top() + 18.0),
                    Align2::LEFT_CENTER,
                    main_time_str,
                    FontId::monospace(21.5),
                    time_col,
                );
                ui.painter().text(
                    pos2(left_rect.left() + 2.0, left_rect.top() + 41.0),
                    Align2::LEFT_CENTER,
                    format!(
                        "{} {}",
                        if self.prefs.show_remaining_time && self.total_dur_sec > 0.0 { "REM /" } else { "ELP /" },
                        format_hms(self.total_dur_sec)
                    ),
                    FontId::monospace(10.2),
                    lcd_text_muted(&p),
                );

                // Status LED Pill inside LCD bottom-left
                let is_playing = self.playback_state == "PLAYING";
                let is_paused = self.playback_state == "PAUSED_PLAYBACK";
                let is_err = self.playback_state == "ERROR" || self.playback_state == "TV_OFFLINE";
                let (st_fg, st_bg, st_bd) = if is_playing {
                    (lcd_accent(&p), Color32::from_rgba_unmultiplied(p.accent.r(), p.accent.g(), p.accent.b(), 28), p.selected_border)
                } else if is_err {
                    (p.danger, p.danger_bg, p.danger)
                } else if is_paused || self.playback_state == "CONNECTING" {
                    (p.gold, p.gold_bg, p.gold_border)
                } else {
                    (lcd_text_muted(&p), Color32::from_rgba_unmultiplied(255, 255, 255, 10), p.border_strong)
                };
                let st_label = s.playback_state_label(&self.playback_state);
                let st_rect = Rect::from_min_max(
                    pos2(left_rect.left(), left_rect.bottom() - 19.0),
                    pos2(left_rect.right(), left_rect.bottom()),
                );
                ui.painter().rect(st_rect, CornerRadius::same(4), st_bg, Stroke::new(1.0, st_bd), StrokeKind::Inside);
                let st_dot = pos2(st_rect.left() + 9.0, st_rect.center().y);
                if is_playing || is_err {
                    ui.painter().circle_filled(
                        st_dot,
                        4.2,
                        Color32::from_rgba_unmultiplied(st_fg.r(), st_fg.g(), st_fg.b(), 60),
                    );
                }
                ui.painter().circle_filled(st_dot, 2.3, st_fg);
                ui.painter().text(
                    pos2(st_rect.left() + 17.0, st_rect.center().y),
                    Align2::LEFT_CENTER,
                    st_label,
                    FontId::monospace(10.5),
                    st_fg,
                );

                // --- LCD CENTER: Clickable Track Title Marquee + Codec LEDs + Target TV ---
                let center_rect = Rect::from_min_max(
                    pos2(div1_x + 10.0, lcd_rect.top() + 6.0),
                    pos2(div2_x - 10.0, lcd_rect.bottom() - 5.0),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(center_rect), |ui| {
                    ui.set_clip_rect(center_rect);
                    // Ensure dark OLED micro-controls stay high-contrast even on Light themes
                    let dark_btn = Color32::from_rgba_unmultiplied(255, 255, 255, 16);
                    let dark_btn_hov = Color32::from_rgba_unmultiplied(255, 255, 255, 32);
                    let dark_bd = Color32::from_rgba_unmultiplied(255, 255, 255, 38);
                    let vis = ui.visuals_mut();
                    vis.widgets.inactive.weak_bg_fill = dark_btn;
                    vis.widgets.inactive.bg_fill = dark_btn;
                    vis.widgets.inactive.bg_stroke = Stroke::new(1.0, dark_bd);
                    vis.widgets.inactive.fg_stroke = Stroke::new(1.0, lcd_text_primary(&p));
                    vis.widgets.hovered.weak_bg_fill = dark_btn_hov;
                    vis.widgets.hovered.bg_fill = dark_btn_hov;
                    vis.widgets.hovered.bg_stroke = Stroke::new(1.0, p.selected_border);
                    vis.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
                    vis.widgets.open.weak_bg_fill = dark_btn_hov;
                    vis.widgets.open.bg_fill = dark_btn_hov;
                    vis.widgets.open.fg_stroke = Stroke::new(1.0, Color32::WHITE);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.spacing_mut().interact_size.y = 20.0;
                    ui.spacing_mut().button_padding = vec2(7.0, 2.0);
                    // Top line: Track filename (clickable drop/open zone) + Recent/Prev/Next/Chapters
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;

                        let has_prev = self.cached_adjacent_eps.0.is_some();
                        let has_next = self.cached_adjacent_eps.1.is_some();
                        let has_chapters = self.current_media.as_ref().is_some_and(|m| m.chapters.len() > 1);
                        let show_skip = self.current_media.is_some() && self.is_playback_active();
                        let quick_reserve = 68.0
                            + if has_prev || has_next { 52.0 } else { 0.0 }
                            + if has_chapters { 78.0 } else { 0.0 }
                            + if show_skip { 68.0 } else { 0.0 };
                        let avail_center = ui.available_width();
                        let title_w = (avail_center - quick_reserve)
                            .clamp(32.0, (avail_center - 68.0).max(32.0));

                        let title_text = self
                            .current_media
                            .as_ref()
                            .and_then(|m| m.path.file_name().map(|n| n.to_string_lossy().into_owned()))
                            .unwrap_or_else(|| s.drop_prompt.to_string());
                        let full_path_tip = self
                            .current_media
                            .as_ref()
                            .map(|m| m.path.to_string_lossy().into_owned())
                            .unwrap_or_else(|| s.pick_video_title.to_string());

                        let (t_rect, t_resp) = ui.allocate_exact_size(vec2(title_w, 20.0), Sense::click());
                        let (disp_title, _) = Self::ellipsize_to_width(
                            ui.painter(),
                            &title_text,
                            FontId::proportional(13.2),
                            (title_w - 4.0).max(0.0),
                        );
                        ui.painter().text(
                            pos2(t_rect.left(), t_rect.center().y),
                            Align2::LEFT_CENTER,
                            disp_title,
                            FontId::proportional(13.2),
                            if t_resp.hovered() {
                                lcd_accent(&p)
                            } else if self.current_media.is_some() {
                                lcd_text_primary(&p)
                            } else {
                                lcd_text_muted(&p)
                            },
                        );
                        if t_resp.hovered() {
                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                        }
                        let mut open_video_from_lcd = false;
                        if t_resp.on_hover_text(full_path_tip).clicked() {
                            open_video_from_lcd = true;
                        }

                        // Right-aligned compact LCD media utilities
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 3.0;

                            ui.menu_button(
                                RichText::new(s.recent_videos_btn).monospace().size(10.0).color(lcd_text_primary(&p)),
                                |ui| {
                                    // Restore theme visuals inside popup menu so items stay legible on Light themes
                                    let vis = ui.visuals_mut();
                                    vis.override_text_color = Some(p.text);
                                    vis.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
                                    vis.widgets.inactive.bg_fill = p.surface;
                                    vis.widgets.inactive.bg_stroke = Stroke::new(1.0, p.border);
                                    vis.widgets.inactive.fg_stroke = Stroke::new(1.0, p.text);
                                    vis.widgets.hovered.weak_bg_fill = p.hover;
                                    vis.widgets.hovered.bg_fill = p.hover;
                                    vis.widgets.hovered.bg_stroke = Stroke::new(1.0, p.border_strong);
                                    vis.widgets.hovered.fg_stroke = Stroke::new(1.0, p.text);
                                    vis.widgets.active.weak_bg_fill = p.selected;
                                    vis.widgets.active.bg_fill = p.selected;
                                    vis.widgets.active.fg_stroke = Stroke::new(1.0, p.accent);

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
                                },
                            );

                            if has_prev || has_next {
                                if ui
                                    .add_enabled(has_next, egui::Button::new(RichText::new("⏭").size(10.5)).min_size(vec2(22.0, 19.0)))
                                    .on_hover_text(s.tip_next_episode)
                                    .clicked()
                                {
                                    ep_step = 1;
                                }
                                if ui
                                    .add_enabled(has_prev, egui::Button::new(RichText::new("⏮").size(10.5)).min_size(vec2(22.0, 19.0)))
                                    .on_hover_text(s.tip_prev_episode)
                                    .clicked()
                                {
                                    ep_step = -1;
                                }
                            }

                            if let Some(m) = &self.current_media {
                                if self.is_playback_active()
                                    && ui
                                        .add(
                                            egui::Button::new(RichText::new(s.skip_intro_btn).size(10.0).color(lcd_accent(&p)))
                                                .min_size(vec2(0.0, 19.0)),
                                        )
                                        .on_hover_text(s.tip_skip_intro)
                                        .clicked()
                                {
                                    do_skip_intro = true;
                                }
                                if m.chapters.len() > 1 {
                                    let ch_lbl = format!("Ch ({}) ▾", m.chapters.len());
                                    ui.menu_button(
                                        RichText::new(ch_lbl).monospace().size(10.0).color(lcd_text_primary(&p)),
                                        |ui| {
                                            // Restore theme visuals inside popup menu so items stay legible on Light themes
                                            let vis = ui.visuals_mut();
                                            vis.override_text_color = Some(p.text);
                                            vis.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
                                            vis.widgets.inactive.bg_fill = p.surface;
                                            vis.widgets.inactive.bg_stroke = Stroke::new(1.0, p.border);
                                            vis.widgets.inactive.fg_stroke = Stroke::new(1.0, p.text);
                                            vis.widgets.hovered.weak_bg_fill = p.hover;
                                            vis.widgets.hovered.bg_fill = p.hover;
                                            vis.widgets.hovered.bg_stroke = Stroke::new(1.0, p.border_strong);
                                            vis.widgets.hovered.fg_stroke = Stroke::new(1.0, p.text);
                                            vis.widgets.active.weak_bg_fill = p.selected;
                                            vis.widgets.active.bg_fill = p.selected;
                                            vis.widgets.active.fg_stroke = Stroke::new(1.0, p.accent);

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
                                        },
                                    );
                                }
                            }
                        });
                        if open_video_from_lcd {
                            self.pick_file_async(FilePickPurpose::Video);
                        }
                    });

                    ui.add_space(3.0);

                    // Middle line: Hardware Codec / Resolution / Audio / Pipeline LED Chips
                    if self.analyzing_media {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(RichText::new(s.analyzing_video).monospace().size(10.5).color(lcd_text_muted(&p)));
                        });
                    } else if let Some(m) = &self.current_media {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let chip_bg = Color32::from_rgba_unmultiplied(255, 255, 255, 11);
                            let chip_bd = Color32::from_rgba_unmultiplied(255, 255, 255, 26);

                            hifi_led_chip(
                                ui,
                                &m.video_codec.to_uppercase(),
                                lcd_accent(&p),
                                Color32::from_rgba_unmultiplied(p.accent.r(), p.accent.g(), p.accent.b(), 26),
                                p.selected_border,
                            );
                            let res = if m.width >= 3800 {
                                format!("4K {}×{}", m.width, m.height)
                            } else if m.width > 0 {
                                format!("{}×{}", m.width, m.height)
                            } else {
                                "?".to_string()
                            };
                            hifi_led_chip(ui, &res, lcd_text_primary(&p), chip_bg, chip_bd);
                            if m.is_hdr {
                                hifi_led_chip(ui, "HDR", p.gold, p.gold_bg, p.gold_border);
                            }

                            let (audio_codec_lbl, audio_ch, audio_sr, audio_transcode) = m
                                .audio_track(self.selected_audio)
                                .map(|tr| {
                                    (
                                        tr.codec_name.to_uppercase(),
                                        tr.channels,
                                        tr.sample_rate,
                                        tr.needs_transcode(),
                                    )
                                })
                                .unwrap_or_else(|| {
                                    (
                                        m.audio_codec.to_uppercase(),
                                        m.audio_channels,
                                        m.audio_sample_rate,
                                        m.audio_needs_transcode(),
                                    )
                                });
                            let audio_txt = if audio_sr > MAX_TV_AUDIO_SAMPLE_RATE {
                                format!("{audio_codec_lbl} {audio_ch}ch {}kHz", audio_sr / 1000)
                            } else {
                                format!("{audio_codec_lbl} {audio_ch}ch")
                            };
                            if audio_transcode {
                                hifi_led_chip(ui, &audio_txt, p.gold, p.gold_bg, p.gold_border);
                                hifi_led_chip(ui, s.dts_transcode_badge, p.gold, p.gold_bg, p.gold_border);
                            } else {
                                hifi_led_chip(ui, &audio_txt, lcd_text_primary(&p), chip_bg, chip_bd);
                            }

                            if self.tv_audio_delay_ms != 0 {
                                hifi_led_chip(
                                    ui,
                                    &format!("SYNC {:+}ms", self.tv_audio_delay_ms),
                                    p.gold,
                                    p.gold_bg,
                                    p.gold_border,
                                );
                            }

                            let active_up_dims = compute_tv_upscale_dims(
                                m.width,
                                m.height,
                                self.prefs.tv_upscale.target,
                            );
                            if let Some((uw, uh)) = active_up_dims {
                                hifi_led_chip(
                                    ui,
                                    &format!("★ AI → {uw}×{uh}"),
                                    p.gold,
                                    p.gold_bg,
                                    p.gold_border,
                                );
                            } else {
                                let mode_pill = if self.active_bitmap_sub_index().is_some() {
                                    s.subs_bitmap_badge
                                } else if self.prefs.burn_in && self.active_prepared_subtitle().is_some() {
                                    s.burn_in_badge
                                } else if self.prefs.audio_target == AudioTarget::Stereo20 && audio_ch > 2 {
                                    s.stereo_downmix_badge
                                } else if self.prefs.force_ffmpeg
                                    || audio_transcode
                                    || self.tv_audio_delay_ms != 0
                                    || (self.ffmpeg_bin.is_some()
                                        && (!m.embedded_subtitles.is_empty()
                                            || self.selected_audio > 0
                                            || m.mp4_needs_safe_remux().is_some()))
                                {
                                    s.remux_copy_badge
                                } else {
                                    s.direct_play_badge
                                };
                                hifi_led_chip(ui, mode_pill, p.accent_secondary, chip_bg, chip_bd);
                            }
                        });
                    } else {
                        ui.label(
                            RichText::new(s.no_file_selected)
                                .monospace()
                                .size(10.5)
                                .color(lcd_text_muted(&p)),
                        );
                    }

                    ui.add_space(2.0);

                    // Bottom line: Active Target TV & Clickable Online/Offline LED readout
                    let mut req_check_tv_lcd = false;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let tv_lbl = self
                            .selected_tv
                            .and_then(|i| self.devices.get(i))
                            .map(|d| format!("TV: {}", d.display_label()))
                            .unwrap_or_else(|| {
                                if self.discovering {
                                    s.searching_tvs.to_string()
                                } else {
                                    s.no_tv_found.to_string()
                                }
                            });
                        let (online_txt, online_col) = match self.tv_online_state {
                            Some(true) => (s.lcd_online, lcd_accent(&p)),
                            Some(false) => (s.lcd_offline, p.danger),
                            None => (s.lcd_checking, lcd_text_muted(&p)),
                        };
                        let avail = (ui.available_width() - 88.0).max(80.0);
                        let (disp_tv, _) = Self::ellipsize_to_width(
                            ui.painter(),
                            &tv_lbl,
                            FontId::monospace(10.3),
                            avail,
                        );
                        ui.label(RichText::new(disp_tv).monospace().size(10.3).color(lcd_text_muted(&p)));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let badge = ui.add(
                                egui::Label::new(
                                    RichText::new(online_txt)
                                        .monospace()
                                        .strong()
                                        .size(10.0)
                                        .color(online_col),
                                )
                                .sense(Sense::click()),
                            );
                            if badge.hovered() && self.selected_tv.is_some() {
                                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                            }
                            if badge.on_hover_text(s.tip_check_tv).clicked() && self.selected_tv.is_some() {
                                req_check_tv_lcd = true;
                            }
                        });
                    });
                    if req_check_tv_lcd {
                        self.check_selected_tv_online_now();
                    }
                });

                // --- LCD RIGHT: Pure Live Stream Statistics (zero animation overhead) ---
                let right_rect = Rect::from_min_max(
                    pos2(div2_x + 10.0, lcd_rect.top() + 7.0),
                    pos2(lcd_rect.right() - 10.0, lcd_rect.bottom() - 7.0),
                );
                let tele_resp = ui.interact(
                    right_rect,
                    ui.scope_id().with("lcd_telemetry_block"),
                    Sense::hover(),
                );
                let t = &self.telemetry;
                let show_live = self.ephemeral || self.is_playback_active();
                let total_str = if show_live && t.live_total_bps > 0 {
                    format_bitrate(t.live_total_bps)
                } else {
                    "—".to_string()
                };
                let video_str = if show_live && t.live_video_bps > 0 {
                    format_bitrate(t.live_video_bps)
                } else {
                    "—".to_string()
                };
                let audio_str = if show_live && t.live_audio_bps > 0 {
                    format_bitrate(t.live_audio_bps)
                } else {
                    "—".to_string()
                };
                let (sub_str, sub_col) = if !show_live {
                    ("—".to_string(), lcd_text_muted(&p))
                } else {
                    match t.sub_mode {
                        SubTelemetryMode::Off => (s.tele_sub_off.to_string(), lcd_text_muted(&p)),
                        SubTelemetryMode::BurnInBitmap => ("PGS".to_string(), p.gold),
                        SubTelemetryMode::BurnInText => (s.lcd_sub_burn.to_string(), lcd_accent(&p)),
                        SubTelemetryMode::ExternalSrt => {
                            let lbl = if t.sub_bps > 0 {
                                format_bitrate(t.sub_bps)
                            } else if t.sub_bytes > 0 {
                                format!("{:.0} KB", (t.sub_bytes as f64 / 1024.0).max(1.0))
                            } else {
                                "SRT".to_string()
                            };
                            (lbl, if t.sub_served { lcd_accent(&p) } else { lcd_text_primary(&p) })
                        }
                    }
                };
                let (buf_str, buf_col) = match if show_live { t.buffer_pct() } else { None } {
                    Some(pct) => {
                        let used_mb = t.buf_bytes as f64 / 1_048_576.0;
                        let cap_mb = (t.buf_cap_bytes as f64 / 1_048_576.0).round();
                        let c = if pct >= 45 {
                            lcd_accent(&p)
                        } else if pct >= 15 {
                            p.gold
                        } else {
                            lcd_text_primary(&p)
                        };
                        (format!("{used_mb:.0}/{cap_mb:.0} MB ({pct}%)"), c)
                    }
                    None => (format!("{} MB {}", self.prefs.stream_cache_mb, s.lcd_cache_ready), lcd_text_muted(&p)),
                };

                let rx_lbl = right_rect.left();
                let rx_val = right_rect.right();
                for (row_i, (tag, val, col)) in [
                    (s.lcd_tag_stream, total_str.as_str(), if show_live && t.live_total_bps > 0 { lcd_accent(&p) } else { lcd_text_muted(&p) }),
                    (s.lcd_tag_video, video_str.as_str(), lcd_text_primary(&p)),
                    (s.lcd_tag_audio, audio_str.as_str(), p.accent_secondary),
                    (s.lcd_tag_subs, sub_str.as_str(), sub_col),
                    (s.lcd_tag_cache, buf_str.as_str(), buf_col),
                ]
                .into_iter()
                .enumerate()
                {
                    let ry = right_rect.top() + 8.0 + row_i as f32 * 16.0;
                    ui.painter().text(pos2(rx_lbl, ry), Align2::LEFT_CENTER, tag, FontId::monospace(9.8), lcd_text_muted(&p));
                    ui.painter().text(pos2(rx_val, ry), Align2::RIGHT_CENTER, val, FontId::monospace(10.5), col);
                }
                self.attach_telemetry_tooltip(tele_resp, &video_str, &audio_str);

                // Apply any LCD quick actions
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

                // === 2. MACHINED HARDWARE SCRUBBER ===
                ui.add_space(7.0);
                self.draw_scrubber(ui);

                // === 3. TACTILE TRANSPORT DECK + WINAMP RACK DRAWER SWITCHES ===
                ui.add_space(7.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;

                    // Primary glowing Cast & Play button
                    let same_media_casting = (self.is_playback_active()
                        || self.playback_state == "CONNECTING")
                        && self.current_media.as_ref().map(|m| &m.path) == self.active_cast_path.as_ref();
                    let can_cast = !same_media_casting && !self.extracting_mkv_sub;
                    let cast_btn = egui::Button::new(
                        RichText::new(s.cast_and_play)
                            .strong()
                            .size(12.0)
                            .color(if can_cast { p.on_accent() } else { p.muted }),
                    )
                    .fill(if can_cast { p.accent } else { p.surface })
                    .stroke(Stroke::new(1.0, if can_cast { p.accent } else { p.border }))
                    .corner_radius(CornerRadius::same(5))
                    .min_size(vec2(126.0, 30.0));
                    if ui.add_enabled(can_cast, cast_btn).clicked() {
                        self.cast_to_tv(0.0);
                    }

                    // 1-click Resume button when loaded video has a saved timestamp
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
                                .monospace()
                                .strong()
                                .size(11.0)
                                .color(p.accent),
                        )
                        .fill(p.accent_subtle)
                        .stroke(Stroke::new(1.0, p.selected_border))
                        .corner_radius(CornerRadius::same(5))
                        .min_size(vec2(102.0, 30.0));
                        if ui.add(r_btn).clicked() {
                            self.cast_to_tv(rsec);
                        }
                    }

                    ui.add_space(4.0);

                    if icons::icon_button(ui, Icon::Rewind, s.tip_rew, 30.0, p.text, p.surface, p.hover, p.border_strong).clicked() {
                        self.cmd_seek_absolute((self.current_pos_sec - 30.0).max(0.0));
                    }
                    if icons::icon_button(ui, Icon::Play, s.tip_play, 30.0, p.accent, p.surface, p.hover, p.selected_border).clicked() {
                        self.handle_smart_tv_play_button();
                    }
                    if icons::icon_button(ui, Icon::Pause, s.tip_pause, 30.0, p.text, p.surface, p.hover, p.border_strong).clicked() {
                        self.send_simple_cmd("Pause", |c| c.pause());
                    }
                    if icons::icon_button(ui, Icon::Stop, s.tip_stop, 30.0, p.danger, p.surface, p.hover, p.border_strong).clicked() {
                        self.stop_tv_gracefully("Stop", true);
                    }
                    if icons::icon_button(ui, Icon::Forward, s.tip_fwd, 30.0, p.text, p.surface, p.hover, p.border_strong).clicked() {
                        self.cmd_seek_absolute(self.current_pos_sec + 30.0);
                    }

                    // Right side: Winamp-style Rack Toggle Bank [TV] [SUB] [ENG] [LOG] + Pull to PC
                    let mut prefs_changed = false;
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;

                        if hifi_rack_toggle(ui, "LOG", self.prefs.show_log, false, s.tip_log, &p).clicked() {
                            self.prefs.show_log = !self.prefs.show_log;
                            prefs_changed = true;
                        }
                        let eng_attn = self.ffmpeg_bin.is_none() || self.ffprobe_bin.is_none();
                        if hifi_rack_toggle(
                            ui,
                            "ENG",
                            self.prefs.drawer_engine,
                            eng_attn,
                            s.tip_drawer_engine,
                            &p,
                        )
                        .clicked()
                        {
                            self.prefs.drawer_engine = !self.prefs.drawer_engine;
                            prefs_changed = true;
                        }
                        let sub_attn = self.pending_stream_apply && self.is_playback_active();
                        if hifi_rack_toggle(
                            ui,
                            "SUB",
                            self.prefs.drawer_media,
                            sub_attn,
                            s.tip_drawer_media,
                            &p,
                        )
                        .clicked()
                        {
                            self.prefs.drawer_media = !self.prefs.drawer_media;
                            prefs_changed = true;
                        }
                        let tv_attn = self.tv_online_state == Some(false) || self.devices.is_empty();
                        if hifi_rack_toggle(
                            ui,
                            "TV",
                            self.prefs.drawer_tv,
                            tv_attn,
                            s.tip_drawer_tv,
                            &p,
                        )
                        .clicked()
                        {
                            self.prefs.drawer_tv = !self.prefs.drawer_tv;
                            prefs_changed = true;
                        }

                        if self.current_media.is_some() {
                            ui.add_space(4.0);
                            let pull_btn = egui::Button::new(
                                RichText::new(s.handoff_pull_pc)
                                    .monospace()
                                    .size(10.8)
                                    .strong()
                                    .color(p.accent),
                            )
                            .fill(p.surface)
                            .stroke(Stroke::new(1.0, p.selected_border))
                            .corner_radius(CornerRadius::same(5))
                            .min_size(vec2(88.0, 25.0));
                            if ui.add(pull_btn).on_hover_text(s.tip_pull_pc).clicked() {
                                self.pull_to_pc();
                            }
                        }
                    });
                    if prefs_changed {
                        self.save_prefs();
                    }
                });

                // === 4. OPTIONAL SMART TV PRECISION VOLUME FADER RAIL ===
                let tv_has_vol = self
                    .selected_tv
                    .and_then(|i| self.devices.get(i))
                    .and_then(|d| d.rendering_control_url.as_deref())
                    .is_some_and(|u| !u.is_empty())
                    || self.tv_volume.is_some();
                if tv_has_vol {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        ui.label(RichText::new("TV VOL").monospace().size(10.0).strong().color(p.muted));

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
                            24.0,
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
                                egui::Button::new(RichText::new("−").strong().size(12.0).color(p.text))
                                    .fill(p.surface)
                                    .stroke(Stroke::new(1.0, p.border))
                                    .corner_radius(CornerRadius::same(4))
                                    .min_size(vec2(22.0, 22.0)),
                            )
                            .on_hover_text(s.tip_tv_vol_minus)
                            .clicked()
                        {
                            next_tv_vol = Some((cur_tv_vol as i16 - step).clamp(0, 100) as u8);
                        }

                        let mut vol_val = cur_tv_vol as f32;
                        let tv_vol_resp = draw_hifi_fader(ui, &mut vol_val, 0.0, 100.0, 156.0, p.accent, &p)
                            .on_hover_text(format!(
                                "{}: {} ({})",
                                s.tip_tv_volume, cur_tv_vol, s.tip_tv_vol_wheel
                            ));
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
                                egui::Button::new(RichText::new("+").strong().size(12.0).color(p.text))
                                    .fill(p.surface)
                                    .stroke(Stroke::new(1.0, p.border))
                                    .corner_radius(CornerRadius::same(4))
                                    .min_size(vec2(22.0, 22.0)),
                            )
                            .on_hover_text(s.tip_tv_vol_plus)
                            .clicked()
                        {
                            next_tv_vol = Some((cur_tv_vol as i16 + step).clamp(0, 100) as u8);
                        }

                        let tv_vol_txt = if self.tv_muted {
                            s.badge_mute.to_string()
                        } else {
                            format!("{cur_tv_vol:>3}")
                        };
                        hifi_led_chip(
                            ui,
                            &tv_vol_txt,
                            if self.tv_muted { p.danger } else { lcd_accent(&p) },
                            lcd_well_bg(&p),
                            p.border_strong,
                        );

                        if let Some(nv) = next_tv_vol {
                            self.queue_tv_volume(nv);
                        }
                    });
                }
            });

        // ---------------------------------------------------------------------
        // MODULAR WINAMP-STYLE RACK BAY (Scrollable — zero clipping at any height)
        // ---------------------------------------------------------------------
        egui::CentralPanel::default()
            .frame(Frame::new().fill(p.background).inner_margin(Margin::symmetric(14, 10)))
            .show(root, |ui| {
                let any_drawer_open = self.prefs.drawer_tv
                    || self.prefs.drawer_media
                    || self.prefs.drawer_engine
                    || self.prefs.show_log;

                if !any_drawer_open {
                    ui.vertical_centered(|ui| {
                        ui.add_space(28.0);
                        Frame::new()
                            .fill(p.panel)
                            .stroke(Stroke::new(1.0, p.border_strong))
                            .corner_radius(CornerRadius::same(7))
                            .inner_margin(Margin::symmetric(20, 14))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(s.compact_deck_title)
                                        .monospace()
                                        .strong()
                                        .size(11.5)
                                        .color(p.accent),
                                );
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(s.compact_deck_hint)
                                        .small()
                                        .color(p.muted),
                                );
                            });
                    });
                    return;
                }

                ScrollArea::vertical()
                    .id_salt("hifi_rack_bay_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let mut rack_toggled = false;

                        // =====================================================
                        // RACK 01 // DLNA RENDERER (Smart TVs)
                        // =====================================================
                        if self.prefs.drawer_tv {
                            let mut open_tv = self.prefs.drawer_tv;
                            let mut req_scan = false;
                            let mut req_refresh_all = false;
                            let mut req_clear_all = false;
                            let mut req_probe_ip = false;
                            let mut req_check_tv = false;
                            let mut req_remove_tv: Option<usize> = None;
                            let mut next_selected_tv = self.selected_tv;
                            let mut manual_ip_buf = std::mem::take(&mut self.manual_ip);

                            if self.show_rack_drawer(
                                ui,
                                "01",
                                s.sec_tv,
                                Icon::Cast,
                                &mut open_tv,
                                |ui| {
                                    if !self.devices.is_empty() {
                                        Self::pill(
                                            ui,
                                            &format!("{}: {} TV", s.saved_tvs_label, self.devices.len()),
                                            p.accent,
                                            p.accent_subtle,
                                            p.selected_border,
                                        );
                                        let (badge_txt, badge_fg, badge_bg, badge_bd) = match self.tv_online_state {
                                            Some(true) => (s.tv_badge_online, p.accent, p.accent_subtle, p.selected_border),
                                            Some(false) => (s.tv_badge_offline, p.danger, p.danger_bg, p.danger),
                                            None => (s.tv_badge_check, p.muted, p.surface, p.border),
                                        };
                                        let status_btn = egui::Button::new(
                                            RichText::new(badge_txt).monospace().size(10.2).strong().color(badge_fg),
                                        )
                                        .fill(badge_bg)
                                        .stroke(Stroke::new(1.0, badge_bd))
                                        .corner_radius(CornerRadius::same(4))
                                        .min_size(vec2(0.0, 18.0));
                                        if ui
                                            .add(status_btn)
                                            .on_hover_text(s.tip_check_tv)
                                            .clicked()
                                        {
                                            req_check_tv = true;
                                        }
                                    }
                                    if self.discovering || self.probing_ip || self.tv_health_probe_in_flight {
                                        ui.spinner();
                                    }
                                },
                                |ui| {
                                    ui.horizontal(|ui| {
                                        let selected_label = next_selected_tv
                                            .and_then(|idx| self.devices.get(idx))
                                            .map(|d| d.display_label())
                                            .unwrap_or_else(|| {
                                                if self.discovering {
                                                    s.searching_tvs.to_string()
                                                } else {
                                                    s.no_tv_found.to_string()
                                                }
                                            });

                                        let right_reserve = if next_selected_tv.is_some() { 148.0 } else { 114.0 };
                                        egui::ComboBox::from_id_salt("tv_selector")
                                            .selected_text(selected_label)
                                            .width((ui.available_width() - right_reserve).max(180.0))
                                            .show_ui(ui, |ui| {
                                                for (idx, dev) in self.devices.iter().enumerate() {
                                                    ui.selectable_value(&mut next_selected_tv, Some(idx), dev.display_label());
                                                }
                                            });

                                        if ui
                                            .add_enabled(!self.discovering, egui::Button::new(s.scan_tvs).min_size(vec2(98.0, 25.0)))
                                            .on_hover_text(s.tip_scan)
                                            .clicked()
                                        {
                                            req_scan = true;
                                        }

                                        if let Some(sel_idx) = next_selected_tv
                                            && sel_idx < self.devices.len()
                                            && icons::icon_button(
                                                ui,
                                                Icon::Clear,
                                                s.tip_delete_tv,
                                                25.0,
                                                p.danger,
                                                p.surface,
                                                p.hover,
                                                p.border,
                                            )
                                            .clicked()
                                        {
                                            req_remove_tv = Some(sel_idx);
                                        }
                                    });

                                    ui.add_space(5.0);
                                    ui.horizontal(|ui| {
                                        ui.label(RichText::new(s.manual_ip_label).small().color(p.muted));
                                        let edit = ui.add(
                                            egui::TextEdit::singleline(&mut manual_ip_buf)
                                                .hint_text(s.manual_ip_hint)
                                                .desired_width(160.0),
                                        );
                                        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                        if (ui
                                            .add_enabled(!self.probing_ip, egui::Button::new(s.connect_ip))
                                            .clicked()
                                            || enter)
                                            && !manual_ip_buf.trim().is_empty()
                                        {
                                            req_probe_ip = true;
                                        }

                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if ui
                                                .add_enabled(!self.discovering, egui::Button::new(s.refresh_all_tvs))
                                                .on_hover_text(s.tip_refresh_all)
                                                .clicked()
                                            {
                                                req_refresh_all = true;
                                            }
                                            if !self.devices.is_empty()
                                                && ui.add_enabled(!self.discovering, egui::Button::new(s.clear_all_tvs)).clicked()
                                            {
                                                req_clear_all = true;
                                            }
                                        });
                                    });

                                    if let Some(banner) = &self.tv_offline_banner {
                                        ui.add_space(5.0);
                                        Frame::new()
                                            .fill(p.danger_bg)
                                            .stroke(Stroke::new(1.0, p.danger))
                                            .corner_radius(CornerRadius::same(5))
                                            .inner_margin(Margin::symmetric(10, 5))
                                            .show(ui, |ui| {
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.label(RichText::new("⚠").strong().color(p.danger));
                                                    ui.label(RichText::new(banner).small().strong().color(p.danger));
                                                });
                                            });
                                    }
                                },
                            ) {
                                self.prefs.drawer_tv = open_tv;
                                rack_toggled = true;
                            }

                            self.manual_ip = manual_ip_buf;
                            if next_selected_tv != self.selected_tv {
                                self.selected_tv = next_selected_tv;
                                self.reset_selected_tv_state();
                                self.persist_tvs();
                                self.probe_selected_tv_online_async();
                            }
                            if let Some(sel_idx) = req_remove_tv
                                && sel_idx < self.devices.len()
                            {
                                let removed = self.devices.remove(sel_idx);
                                self.selected_tv = if self.devices.is_empty() {
                                    None
                                } else {
                                    Some(sel_idx.min(self.devices.len() - 1))
                                };
                                self.reset_selected_tv_state();
                                self.persist_tvs();
                                self.probe_selected_tv_online_async();
                                self.push_log(format!("Removed saved TV: {}", removed.display_label()));
                            }
                            if req_scan {
                                self.discover_tvs_async(false);
                            }
                            if req_refresh_all {
                                self.discover_tvs_async(true);
                            }
                            if req_clear_all {
                                self.devices.clear();
                                self.selected_tv = None;
                                self.reset_selected_tv_state();
                                self.persist_tvs();
                                self.push_log("Cleared all saved home TVs.".to_string());
                            }
                            if req_probe_ip {
                                self.probe_manual_ip_async();
                            }
                            if req_check_tv {
                                self.check_selected_tv_online_now();
                            }
                            ui.add_space(7.0);
                        }

                        // =====================================================
                        // RACK 02 // TRACKS & SUBTITLES
                        // =====================================================
                        if self.prefs.drawer_media {
                            let mut open_media = self.prefs.drawer_media;
                            let mut next_audio = self.selected_audio;
                            let mut next_sub = self.sub_selection;
                            let mut req_pick_video = false;
                            let mut req_pick_srt = false;
                            let mut req_clear_sub = false;
                            let mut req_open_sub_style = false;
                            let mut req_apply_resume = false;
                            let mut pick_lowres_up: Option<(TvUpscaleTarget, TvUpscaleQuality)> = None;
                            let mut dismiss_tv_prompt_path: Option<PathBuf> = None;

                            let audio_tracks_slice = self
                                .current_media
                                .as_ref()
                                .map(|m| m.audio_tracks.as_slice())
                                .unwrap_or(&[]);
                            let embedded_slice = self
                                .current_media
                                .as_ref()
                                .map(|m| m.embedded_subtitles.as_slice())
                                .unwrap_or(&[]);
                            let ext_label: Option<String> = self.external_subtitle.as_ref().map(|sub| {
                                let fname = sub.original_path.file_name().unwrap_or_default().to_string_lossy();
                                format!("[SRT] {fname}")
                            });
                            let has_active_sub = self.sub_selection != SubSelection::None;
                            let is_bitmap_sub = self.active_bitmap_sub_index().is_some();

                            if self.show_rack_drawer(
                                ui,
                                "02",
                                s.sec_media,
                                Icon::Subtitles,
                                &mut open_media,
                                |ui| {
                                    if ui.small_button(s.browse_video_btn).clicked() {
                                        req_pick_video = true;
                                    }
                                    if !embedded_slice.is_empty() {
                                        Self::pill(
                                            ui,
                                            &format!("MKV: {} sub(s)", embedded_slice.len()),
                                            p.accent,
                                            p.accent_subtle,
                                            p.selected_border,
                                        );
                                    }
                                    if audio_tracks_slice.len() > 1 {
                                        Self::pill(
                                            ui,
                                            &format!("{} {}", s.audio_label, audio_tracks_slice.len()),
                                            p.accent_secondary,
                                            p.surface,
                                            p.border_strong,
                                        );
                                    }
                                },
                                |ui| {
                                    // Contextual 1-Click Low-Res Upscale Banner
                                    if let Some(m) = &self.current_media {
                                        let m_low_res = m.width >= LOW_RES_UPSCALE_MIN_W
                                            && m.height >= LOW_RES_UPSCALE_MIN_H
                                            && m.width <= LOW_RES_UPSCALE_MAX_W
                                            && m.height <= LOW_RES_UPSCALE_MAX_H;
                                        if m_low_res
                                            && self.prefs.tv_upscale.target == TvUpscaleTarget::Off
                                            && self.dismissed_upscale_prompt_path.as_ref() != Some(&m.path)
                                        {
                                            Frame::new()
                                                .fill(p.gold_bg)
                                                .stroke(Stroke::new(1.0, p.gold_border))
                                                .corner_radius(CornerRadius::same(6))
                                                .inner_margin(Margin::symmetric(10, 5))
                                                .show(ui, |ui| {
                                                    ui.horizontal_wrapped(|ui| {
                                                        let eng = self.gpu_caps.best_tv_backend_label(TvUpscaleQuality::OldRipRescue);
                                                        ui.label(
                                                            RichText::new(format!(
                                                                "✨ {}×{} · {} ({eng})",
                                                                m.width, m.height, s.upscale_prompt_lowres
                                                            ))
                                                            .small()
                                                            .strong()
                                                            .color(p.gold),
                                                        );
                                                        let btn_4k = egui::Button::new(
                                                            RichText::new(s.upscale_prompt_yes_4k)
                                                                .size(10.8)
                                                                .strong()
                                                                .color(p.on_accent()),
                                                        )
                                                        .fill(p.accent)
                                                        .corner_radius(CornerRadius::same(4));
                                                        if ui.add(btn_4k).clicked() {
                                                            pick_lowres_up = Some((
                                                                TvUpscaleTarget::AutoLowRes4K,
                                                                TvUpscaleQuality::OldRipRescue,
                                                            ));
                                                        }
                                                        let btn_1080 = egui::Button::new(
                                                            RichText::new(s.upscale_prompt_yes_1080).size(10.8).color(p.text),
                                                        )
                                                        .fill(p.surface_elevated)
                                                        .stroke(Stroke::new(1.0, p.border_strong))
                                                        .corner_radius(CornerRadius::same(4));
                                                        if ui.add(btn_1080).clicked() {
                                                            pick_lowres_up = Some((
                                                                TvUpscaleTarget::AutoLowRes1080p,
                                                                TvUpscaleQuality::OldRipRescue,
                                                            ));
                                                        }
                                                        if ui.small_button(s.upscale_prompt_no).clicked() {
                                                            dismiss_tv_prompt_path = Some(m.path.clone());
                                                        }
                                                    });
                                                });
                                            ui.add_space(6.0);
                                        }
                                    }

                                    // Audio track selector (when 2+ audio tracks)
                                    if audio_tracks_slice.len() > 1 {
                                        ui.horizontal(|ui| {
                                            let (ic_r, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                                            icons::draw(ui.painter(), ic_r, Icon::Audio, p.accent_secondary);

                                            let cur_label = audio_tracks_slice
                                                .get(next_audio)
                                                .or_else(|| audio_tracks_slice.first())
                                                .map(|tr| tr.display_label())
                                                .unwrap_or_default();
                                            egui::ComboBox::from_id_salt("audio_track_selector")
                                                .selected_text(cur_label)
                                                .width((ui.available_width() - 24.0).max(180.0))
                                                .show_ui(ui, |ui| {
                                                    for (idx, tr) in audio_tracks_slice.iter().enumerate() {
                                                        ui.selectable_value(&mut next_audio, idx, tr.display_label());
                                                    }
                                                });
                                        });
                                        ui.add_space(5.0);
                                    }

                                    // Subtitle Row 1: Unified MKV / .srt Track Selector + Browse / Clear
                                    ui.horizontal(|ui| {
                                        let (ic_r, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                                        icons::draw(
                                            ui.painter(),
                                            ic_r,
                                            Icon::Subtitles,
                                            if has_active_sub { p.accent } else { p.muted },
                                        );

                                        let selected_sub_text = match next_sub {
                                            SubSelection::None => {
                                                if self.current_media.is_none() {
                                                    s.subs_none.to_string()
                                                } else if embedded_slice.is_empty() && ext_label.is_none() {
                                                    s.subs_not_found.to_string()
                                                } else {
                                                    s.subs_off.to_string()
                                                }
                                            }
                                            SubSelection::External => ext_label.clone().unwrap_or_else(|| s.subs_none.to_string()),
                                            SubSelection::Embedded(idx) => embedded_slice
                                                .get(idx)
                                                .map(|sub| sub.display_label())
                                                .unwrap_or_else(|| s.subs_none.to_string()),
                                        };

                                        let mut close_sub_combo = false;
                                        let right_reserve = if has_active_sub { 182.0 } else { 112.0 };
                                        egui::ComboBox::from_id_salt("sub_selector")
                                            .selected_text(selected_sub_text)
                                            .width((ui.available_width() - right_reserve).max(180.0))
                                            .height(320.0)
                                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                                            .show_ui(ui, |ui| {
                                                if ui.selectable_value(&mut next_sub, SubSelection::None, s.subs_off).clicked() {
                                                    close_sub_combo = true;
                                                }
                                                if let Some(lbl) = &ext_label
                                                    && ui.selectable_value(&mut next_sub, SubSelection::External, lbl).clicked()
                                                {
                                                    close_sub_combo = true;
                                                }
                                                for (idx, sub) in embedded_slice.iter().enumerate() {
                                                    if ui
                                                        .selectable_value(&mut next_sub, SubSelection::Embedded(idx), sub.display_label())
                                                        .clicked()
                                                    {
                                                        close_sub_combo = true;
                                                    }
                                                }
                                            });
                                        if close_sub_combo {
                                            egui::Popup::close_all(ui.ctx());
                                        }

                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if ui.button(s.pick_srt).clicked() {
                                                req_pick_srt = true;
                                            }
                                            if has_active_sub && ui.button(s.clear_subs).clicked() {
                                                req_clear_sub = true;
                                            }
                                        });
                                    });

                                    // Subtitle Row 2: Encoding / Active Style LEDs + Style button + Apply & Resume
                                    ui.add_space(5.0);
                                    ui.horizontal(|ui| {
                                        ui.add_space(20.0);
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

                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if ui
                                                .button(s.sub_style_btn)
                                                .on_hover_text(if is_bitmap_sub {
                                                    s.sub_style_tip_bitmap
                                                } else {
                                                    s.sub_style_tip_tv_mode
                                                })
                                                .clicked()
                                            {
                                                req_open_sub_style = true;
                                            }

                                            if self.pending_stream_apply && self.is_playback_active() {
                                                let lbl = format!(
                                                    "{} ({})",
                                                    s.sub_style_apply_resume,
                                                    format_hms(self.current_pos_sec.max(0.0))
                                                );
                                                let resume_btn = egui::Button::new(
                                                    RichText::new(lbl).strong().size(11.0).color(p.on_accent()),
                                                )
                                                .fill(p.accent)
                                                .stroke(Stroke::new(1.0, p.accent))
                                                .corner_radius(CornerRadius::same(5));
                                                if ui.add(resume_btn).clicked() {
                                                    req_apply_resume = true;
                                                }
                                            }
                                        });
                                    });
                                },
                            ) {
                                self.prefs.drawer_media = open_media;
                                rack_toggled = true;
                            }

                            if req_pick_video {
                                self.pick_file_async(FilePickPurpose::Video);
                            }
                            if let Some((tgt, qual)) = pick_lowres_up {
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
                            } else if let Some(dpath) = dismiss_tv_prompt_path {
                                self.dismissed_upscale_prompt_path = Some(dpath);
                            }
                            if next_audio != self.selected_audio {
                                self.selected_audio = next_audio;
                                if let Some(lbl) = self
                                    .current_media
                                    .as_ref()
                                    .and_then(|m| m.audio_tracks.get(self.selected_audio))
                                    .map(|tr| tr.display_label())
                                {
                                    self.push_log(format!("Selected audio track: {lbl}"));
                                }
                                if self.is_playback_active() {
                                    self.pending_stream_apply = true;
                                }
                            }
                            if next_sub != self.sub_selection {
                                self.select_subtitle(next_sub);
                                if self.is_playback_active() {
                                    self.pending_stream_apply = true;
                                }
                            }
                            if req_pick_srt {
                                self.pick_file_async(FilePickPurpose::Subtitle);
                            }
                            if req_clear_sub {
                                self.select_subtitle(SubSelection::None);
                                if self.is_playback_active() {
                                    self.pending_stream_apply = true;
                                }
                                self.push_log(s.log_subs_removed.to_string());
                            }
                            if req_open_sub_style {
                                self.show_sub_style_modal = true;
                            }
                            if req_apply_resume {
                                self.apply_and_resume();
                            }
                            ui.add_space(7.0);
                        }

                        // =====================================================
                        // RACK 03 // STREAM ENGINE & AI UPSCALE
                        // =====================================================
                        if self.prefs.drawer_engine {
                            let mut open_eng = self.prefs.drawer_engine;
                            let mut req_install_ffmpeg = false;
                            let mut req_upgrade_ffmpeg = false;
                            let mut changed = false;
                            let mut next_delay: Option<i32> = None;

                            let mut burn_in = self.prefs.burn_in;
                            let mut force_ffmpeg = self.prefs.force_ffmpeg;
                            let mut hdr_tm = self.prefs.hdr_tonemap_burn_in;
                            let mut cache_mb = self.prefs.stream_cache_mb;
                            let mut audio_target = self.prefs.audio_target;
                            let mut container_fmt = self.prefs.container_format;
                            let mut tv_up_target = self.prefs.tv_upscale.target;
                            let mut tv_up_quality = self.prefs.tv_upscale.quality;
                            let mut tv_up_hevc = self.prefs.tv_upscale.prefer_hevc;

                            let loaded_dims = self
                                .current_media
                                .as_ref()
                                .filter(|m| m.width > 0 && m.height > 0)
                                .map(|m| (m.width, m.height));
                            let is_native_4k_loaded = loaded_dims.is_some_and(|(w, h)| w >= 3760 || h >= 2080);
                            let active_upscale_dims = loaded_dims
                                .and_then(|(w, h)| compute_tv_upscale_dims(w, h, tv_up_target));
                            let engine_controls_enabled = !is_native_4k_loaded
                                && (loaded_dims.is_none() || active_upscale_dims.is_some());

                            if self.show_rack_drawer(
                                ui,
                                "03",
                                s.sec_stream,
                                Icon::Video,
                                &mut open_eng,
                                |ui| {
                                    if self.ffmpeg_bin.is_some() && self.ffprobe_bin.is_some() {
                                        Self::pill(ui, s.ffmpeg_ready, p.accent, p.accent_subtle, p.selected_border);
                                        if self.hw_accel.is_gpu() {
                                            Self::pill(ui, self.hw_accel.label(), p.accent_secondary, p.surface, p.border_strong);
                                        }
                                    } else if ui
                                        .add(
                                            egui::Button::new(RichText::new(s.ffmpeg_missing_btn).size(10.5).color(p.gold))
                                                .fill(p.gold_bg)
                                                .stroke(Stroke::new(1.0, p.gold_border)),
                                        )
                                        .clicked()
                                    {
                                        req_install_ffmpeg = true;
                                    }
                                },
                                |ui| {
                                    ui.horizontal(|ui| {
                                        if ui.checkbox(&mut burn_in, s.burn_in_label).changed() {
                                            changed = true;
                                        }
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            let prev_cache = cache_mb;
                                            egui::ComboBox::from_id_salt("ram_cache_mb")
                                                .selected_text(format!("{cache_mb} MB"))
                                                .width(74.0)
                                                .show_ui(ui, |ui| {
                                                    for &mb in &[16u32, 32, 64, 128, 256] {
                                                        ui.selectable_value(&mut cache_mb, mb, format!("{mb} MB"));
                                                    }
                                                });
                                            if cache_mb != prev_cache {
                                                changed = true;
                                            }
                                            ui.label(RichText::new(s.cache_label).small().color(p.muted))
                                                .on_hover_text(s.cache_tip);
                                        });
                                    });

                                    ui.horizontal(|ui| {
                                        if ui.checkbox(&mut force_ffmpeg, s.force_remux_label).changed() {
                                            changed = true;
                                        }
                                        ui.add_space(10.0);
                                        ui.label(RichText::new(s.audio_label).small().color(p.muted));
                                        let prev_a = audio_target;
                                        egui::ComboBox::from_id_salt("audio_codec")
                                            .selected_text(match audio_target {
                                                AudioTarget::Ac3 => "AC3 5.1",
                                                AudioTarget::Aac => "AAC",
                                                AudioTarget::Stereo20 => s.audio_stereo_tv_label,
                                            })
                                            .width(96.0)
                                            .show_ui(ui, |ui| {
                                                ui.selectable_value(&mut audio_target, AudioTarget::Ac3, "AC3 5.1");
                                                ui.selectable_value(&mut audio_target, AudioTarget::Aac, "AAC");
                                                ui.selectable_value(&mut audio_target, AudioTarget::Stereo20, s.audio_stereo_tv_label);
                                            });
                                        if audio_target != prev_a {
                                            changed = true;
                                        }

                                        ui.add_space(8.0);
                                        ui.label(RichText::new(s.container_label).small().color(p.muted));
                                        let prev_c = container_fmt;
                                        egui::ComboBox::from_id_salt("container_fmt")
                                            .selected_text(match container_fmt {
                                                ContainerFormat::Matroska => "Matroska",
                                                ContainerFormat::MpegTs => "MPEG-TS",
                                            })
                                            .width(88.0)
                                            .show_ui(ui, |ui| {
                                                ui.selectable_value(&mut container_fmt, ContainerFormat::Matroska, "Matroska");
                                                ui.selectable_value(&mut container_fmt, ContainerFormat::MpegTs, "MPEG-TS");
                                            });
                                        if container_fmt != prev_c {
                                            changed = true;
                                        }
                                    });

                                    ui.horizontal(|ui| {
                                        if ui.checkbox(&mut hdr_tm, s.hdr_tonemap_burn_in_label).changed() {
                                            changed = true;
                                        }

                                        // Live manual TV Audio Sync (±ms)
                                        let shift_held = ctx.input(|i| i.modifiers.shift);
                                        let fine_step = if shift_held { 250 } else { 50 };
                                        let coarse_step = if shift_held { 500 } else { 100 };

                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            ui.spacing_mut().item_spacing.x = 3.0;
                                            let sync_tip = s.tv_audio_sync_tip;

                                            if ui
                                                .add(
                                                    egui::Button::new(RichText::new(format!("+{coarse_step}")).monospace().size(10.0).color(p.text))
                                                        .fill(p.surface)
                                                        .stroke(Stroke::new(1.0, p.border))
                                                        .corner_radius(CornerRadius::same(4))
                                                        .min_size(vec2(36.0, 21.0)),
                                                )
                                                .on_hover_text(sync_tip)
                                                .clicked()
                                            {
                                                next_delay = Some(self.tv_audio_delay_ms + coarse_step);
                                            }
                                            if ui
                                                .add(
                                                    egui::Button::new(RichText::new(format!("+{fine_step}")).monospace().size(10.0).color(p.text))
                                                        .fill(p.surface)
                                                        .stroke(Stroke::new(1.0, p.border))
                                                        .corner_radius(CornerRadius::same(4))
                                                        .min_size(vec2(30.0, 21.0)),
                                                )
                                                .on_hover_text(sync_tip)
                                                .clicked()
                                            {
                                                next_delay = Some(self.tv_audio_delay_ms + fine_step);
                                            }

                                            let delay_active = self.tv_audio_delay_ms != 0;
                                            let delay_lbl = if delay_active {
                                                format!("{:+} ms", self.tv_audio_delay_ms)
                                            } else {
                                                "0 ms".to_string()
                                            };
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new(delay_lbl)
                                                            .monospace()
                                                            .strong()
                                                            .size(10.5)
                                                            .color(if delay_active { p.gold } else { lcd_text_primary(&p) }),
                                                    )
                                                    .fill(if delay_active { p.gold_bg } else { lcd_well_bg(&p) })
                                                    .stroke(Stroke::new(1.0, if delay_active { p.gold_border } else { p.border_strong }))
                                                    .corner_radius(CornerRadius::same(4))
                                                    .min_size(vec2(58.0, 21.0)),
                                                )
                                                .on_hover_text(s.tv_audio_sync_reset_tip)
                                                .clicked()
                                                && delay_active
                                            {
                                                next_delay = Some(0);
                                            }

                                            if ui
                                                .add(
                                                    egui::Button::new(RichText::new(format!("-{fine_step}")).monospace().size(10.0).color(p.text))
                                                        .fill(p.surface)
                                                        .stroke(Stroke::new(1.0, p.border))
                                                        .corner_radius(CornerRadius::same(4))
                                                        .min_size(vec2(30.0, 21.0)),
                                                )
                                                .on_hover_text(sync_tip)
                                                .clicked()
                                            {
                                                next_delay = Some(self.tv_audio_delay_ms - fine_step);
                                            }
                                            if ui
                                                .add(
                                                    egui::Button::new(RichText::new(format!("-{coarse_step}")).monospace().size(10.0).color(p.text))
                                                        .fill(p.surface)
                                                        .stroke(Stroke::new(1.0, p.border))
                                                        .corner_radius(CornerRadius::same(4))
                                                        .min_size(vec2(36.0, 21.0)),
                                                )
                                                .on_hover_text(sync_tip)
                                                .clicked()
                                            {
                                                next_delay = Some(self.tv_audio_delay_ms - coarse_step);
                                            }

                                            ui.label(RichText::new(s.local_audio_delay).small().color(p.muted))
                                                .on_hover_text(sync_tip);
                                        });
                                    });

                                    ui.add_space(3.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.add_enabled_ui(!is_native_4k_loaded, |ui| {
                                            ui.label(RichText::new(s.tv_upscale_label).small().color(p.muted));
                                            let prev_t = tv_up_target;
                                            egui::ComboBox::from_id_salt("tv_upscale_target_cb")
                                                .selected_text(tv_up_target.label())
                                                .width(142.0)
                                                .show_ui(ui, |ui| {
                                                    for &t in TvUpscaleTarget::ALL {
                                                        ui.selectable_value(&mut tv_up_target, t, t.label());
                                                    }
                                                });
                                            if tv_up_target != prev_t {
                                                changed = true;
                                            }
                                        });

                                        if tv_up_target != TvUpscaleTarget::Off {
                                            ui.add_enabled_ui(engine_controls_enabled, |ui| {
                                                ui.add_space(5.0);
                                                ui.label(RichText::new(s.tv_upscale_quality_label).small().color(p.muted));
                                                let prev_q = tv_up_quality;
                                                egui::ComboBox::from_id_salt("tv_upscale_quality_cb")
                                                    .selected_text(tv_up_quality.label())
                                                    .width(170.0)
                                                    .show_ui(ui, |ui| {
                                                        for &q in TvUpscaleQuality::ALL {
                                                            ui.selectable_value(&mut tv_up_quality, q, q.label());
                                                        }
                                                    });
                                                if tv_up_quality != prev_q {
                                                    changed = true;
                                                }

                                                let hevc_enc = self.gpu_caps.hevc_encoder();
                                                let hevc_tip = if let Some(enc) = hevc_enc {
                                                    format!("{}: {enc}", s.hevc_detected_tip)
                                                } else {
                                                    s.hevc_missing_tip.to_string()
                                                };
                                                if ui
                                                    .add_enabled(
                                                        hevc_enc.is_some(),
                                                        egui::Checkbox::new(&mut tv_up_hevc, s.tv_upscale_hevc_label),
                                                    )
                                                    .on_hover_text(hevc_tip)
                                                    .changed()
                                                {
                                                    changed = true;
                                                }
                                            });

                                            let backend = self.gpu_caps.best_tv_backend(tv_up_quality);
                                            let backend_lbl = self.gpu_caps.best_tv_backend_label(tv_up_quality);

                                            if is_native_4k_loaded {
                                                Self::pill(ui, s.tv_up_skipped_4k, p.muted, p.surface, p.border);
                                            } else if let Some((uw, uh)) = active_upscale_dims {
                                                let active_preview = format!("{} · {backend_lbl} → {uw}×{uh}", s.tv_up_active_prefix);
                                                Self::pill(
                                                    ui,
                                                    &active_preview,
                                                    if backend.is_neural_or_hw_sr() { p.gold } else { p.accent },
                                                    if backend.is_neural_or_hw_sr() { p.gold_bg } else { p.accent_subtle },
                                                    if backend.is_neural_or_hw_sr() { p.gold_border } else { p.selected_border },
                                                );
                                            } else if let Some((sw, sh)) = loaded_dims {
                                                Self::pill(
                                                    ui,
                                                    &format!("{} · {sw}×{sh} ({})", s.tv_up_standby_prefix, s.tv_up_skipped_by_rule),
                                                    p.muted,
                                                    p.surface,
                                                    p.border,
                                                );
                                            } else {
                                                Self::pill(
                                                    ui,
                                                    &format!("{} · {backend_lbl}", s.tv_up_ready_prefix),
                                                    p.text_secondary,
                                                    p.surface_elevated,
                                                    p.border,
                                                );
                                            }

                                            if cfg!(windows)
                                                && engine_controls_enabled
                                                && self.gpu_caps.can_upgrade_ffmpeg_for_vulkan_ai()
                                                && ui
                                                    .small_button(RichText::new(s.tv_upscale_upgrade_ffmpeg).color(p.accent))
                                                    .on_hover_text(s.tv_up_upgrade_tip)
                                                    .clicked()
                                            {
                                                req_upgrade_ffmpeg = true;
                                            }
                                        } else if is_native_4k_loaded {
                                            Self::pill(ui, s.tv_up_native_4k, p.muted, p.surface, p.border);
                                        }
                                    });
                                },
                            ) {
                                self.prefs.drawer_engine = open_eng;
                                rack_toggled = true;
                            }

                            if req_install_ffmpeg {
                                self.open_ffmpeg_confirm_modal();
                            }
                            if req_upgrade_ffmpeg {
                                self.open_ffmpeg_upgrade_modal();
                            }
                            if let Some(ms) = next_delay {
                                self.queue_tv_audio_delay_ms(ms);
                            }
                            if changed {
                                self.prefs.burn_in = burn_in;
                                self.prefs.force_ffmpeg = force_ffmpeg;
                                self.prefs.hdr_tonemap_burn_in = hdr_tm;
                                self.prefs.stream_cache_mb = cache_mb;
                                self.prefs.audio_target = audio_target;
                                self.prefs.container_format = container_fmt;
                                self.prefs.tv_upscale.target = tv_up_target;
                                self.prefs.tv_upscale.quality = tv_up_quality;
                                self.prefs.tv_upscale.prefer_hevc = tv_up_hevc;
                                self.save_prefs();
                                if self.is_playback_active() {
                                    self.pending_stream_apply = true;
                                }
                            }
                            ui.add_space(7.0);
                        }

                        // =====================================================
                        // RACK 04 // SYSTEM TELEMETRY LOG (Recessed OLED Well)
                        // =====================================================
                        if self.prefs.show_log {
                            let mut open_log = self.prefs.show_log;
                            let mut req_clear_hdr = false;
                            let mut req_copy_hdr = false;
                            let mut req_clear_body = false;
                            let mut req_copy_body = false;

                            let copied_recent = if let Some(t) = self.log_copied_at {
                                let elapsed = t.elapsed();
                                let limit = Duration::from_secs(2);
                                if elapsed < limit {
                                    ctx.request_repaint_after(limit.saturating_sub(elapsed));
                                    true
                                } else {
                                    self.log_copied_at = None;
                                    false
                                }
                            } else {
                                false
                            };

                            if self.show_rack_drawer(
                                ui,
                                "04",
                                s.log_title,
                                Icon::Terminal,
                                &mut open_log,
                                |ui| {
                                    if ui.small_button(s.clear_subs).clicked() {
                                        req_clear_hdr = true;
                                    }
                                    let copy_lbl = if copied_recent { s.log_copied } else { s.log_copy_all };
                                    if ui
                                        .small_button(RichText::new(copy_lbl).color(if copied_recent {
                                            p.accent
                                        } else {
                                            p.text_secondary
                                        }))
                                        .on_hover_text(s.tip_log_copy)
                                        .clicked()
                                    {
                                        req_copy_hdr = true;
                                    }
                                },
                                |ui| {
                                    Frame::new()
                                        .fill(lcd_well_bg(&p))
                                        .stroke(Stroke::new(1.0, p.border_strong))
                                        .corner_radius(CornerRadius::same(5))
                                        .inner_margin(Margin::symmetric(8, 6))
                                        .show(ui, |ui| {
                                            ScrollArea::vertical()
                                                .id_salt("event_log_scroll")
                                                .max_height(148.0)
                                                .stick_to_bottom(true)
                                                .auto_shrink([false, true])
                                                .show(ui, |ui| {
                                                    let mut read_only = self.log_text_cache.as_str();
                                                    let te = egui::TextEdit::multiline(&mut read_only)
                                                        .font(FontId::monospace(10.8))
                                                        .text_color(lcd_text_primary(&p))
                                                        .background_color(Color32::TRANSPARENT)
                                                        .frame(Frame::NONE)
                                                        .desired_rows(5)
                                                        .desired_width(f32::INFINITY);
                                                    let resp = ui.add(te);
                                                    resp.context_menu(|ui| {
                                                        if ui.button(s.log_copy_all).clicked() {
                                                            req_copy_body = true;
                                                            ui.close();
                                                        }
                                                        if ui.button(s.clear_subs).clicked() {
                                                            req_clear_body = true;
                                                            ui.close();
                                                        }
                                                    });
                                                });
                                        });
                                },
                            ) {
                                self.prefs.show_log = open_log;
                                rack_toggled = true;
                            }

                            if req_copy_hdr || req_copy_body {
                                ctx.copy_text(self.log_text_cache.clone());
                                self.log_copied_at = Some(Instant::now());
                                ctx.request_repaint_after(Duration::from_secs(2));
                            }
                            if req_clear_hdr || req_clear_body {
                                self.clear_logs();
                            }
                        }

                        if rack_toggled {
                            self.save_prefs();
                        }
                    });
            });
    }

    pub(super) fn draw_drag_drop_overlay(&self, ctx: &egui::Context) {
        let p = self.palette;
        let s = i18n::strings(self.prefs.lang);
        if !ctx.input(|i| i.raw.hovered_files.is_empty()) {
            let screen_rect = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("drop_overlay"),
            ));
            painter.rect_filled(screen_rect, 0.0, Color32::from_black_alpha(175));
            painter.rect_stroke(
                screen_rect.shrink(16.0),
                8.0,
                Stroke::new(2.0, p.accent),
                StrokeKind::Inside,
            );
            painter.text(
                screen_rect.center(),
                Align2::CENTER_CENTER,
                s.drop_overlay,
                FontId::monospace(18.0),
                p.accent,
            );
        }
    }
}
