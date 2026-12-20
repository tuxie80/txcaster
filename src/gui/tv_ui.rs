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
use crate::ffmpeg::{
    AudioTarget, AudioTrack, ContainerFormat, EmbeddedSubtitle, MAX_TV_AUDIO_SAMPLE_RATE,
};
use crate::i18n::{self, Lang};
use crate::icons::{self, Icon};
use crate::net_utils::format_hms;
use crate::theme::{self, ThemeId};
use crate::upscale::{TvUpscaleQuality, TvUpscaleTarget, compute_tv_upscale_dims};

use super::TxCasterApp;
use super::types::{AppEvent, AppMode, SubSelection, VIDEO_EXTS};
use super::widgets::paint_traffic_dot;

impl TxCasterApp {
    pub(super) fn draw_header_bar(&mut self, root: &mut egui::Ui, ctx: &egui::Context) {
        let p = self.palette;
        let s = i18n::strings(self.prefs.lang);
        let is_focused = ctx.input(|i| i.focused);
        let is_maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));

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
                            AppMode::SmartTv => self.switch_to_smart_tv(ctx),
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

                        // Theme picker with live swatch dot (adapts cleanly down to 840px min width)
                        let mut chosen_theme = self.prefs.theme;
                        let theme_w = if ui.available_width() < 420.0 { 116.0 } else { 142.0 };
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

    pub(super) fn draw_smart_tv_dashboard(&mut self, root: &mut egui::Ui, ctx: &egui::Context) {
        let p = self.palette;
        let s = i18n::strings(self.prefs.lang);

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

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                        let is_playing = self.playback_state == "PLAYING";
                        let is_err = self.playback_state == "ERROR" || self.playback_state == "TV_OFFLINE";
                        let (fg, bg, bd) = if is_playing {
                            (p.accent, p.accent_subtle, p.selected_border)
                        } else if is_err {
                            (p.danger, p.danger_bg, p.danger)
                        } else {
                            (p.text_secondary, p.surface, p.border)
                        };
                        let status_badge = egui::Button::new(
                            RichText::new(s.playback_state_label(&self.playback_state))
                                .size(11.0)
                                .strong()
                                .color(fg),
                        )
                        .fill(bg)
                        .stroke(Stroke::new(1.0, bd))
                        .corner_radius(CornerRadius::same(7))
                        .min_size(vec2(0.0, 26.0))
                        .sense(Sense::hover());
                        ui.add(status_badge);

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

                // Dedicated lower telemetry & TV volume strip so live bitrate + RAM cache %
                // can never be overlapped by transport or handoff buttons at any window width.
                let show_telemetry = self.ephemeral || self.is_playback_active();
                let tv_has_vol = self
                    .selected_tv
                    .and_then(|i| self.devices.get(i))
                    .and_then(|d| d.rendering_control_url.as_deref())
                    .is_some_and(|s| !s.is_empty())
                    || self.tv_volume.is_some();
                if show_telemetry || tv_has_vol {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if show_telemetry {
                            self.draw_stream_telemetry(ui);
                        }

                        // Smart TV Precision Volume & Mute (UPnP RenderingControl:1)
                        // Mute + [−] + 132px Slider + [+] + Live Numeric Readout + Scroll Wheel ±1
                        if tv_has_vol {
                            if show_telemetry {
                                let vol_est_w = 280.0;
                                let gap = (ui.available_width() - vol_est_w).max(12.0);
                                ui.add_space(gap);
                            }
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
                    });
                }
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
                            self.reset_selected_tv_state();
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
                            && sel_idx < self.devices.len()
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
                            self.reset_selected_tv_state();
                            self.persist_tvs();
                            self.probe_selected_tv_online_async();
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
                                self.reset_selected_tv_state();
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
                        .and_then(|m| m.path.file_name().map(|n| n.to_string_lossy().into_owned()))
                        .unwrap_or_else(|| s.drop_prompt.to_string());
                    let sub_path = self
                        .current_media
                        .as_ref()
                        .map(|m| m.path.to_string_lossy().into_owned());

                    let text_max_w = (drop_rect.width() - 28.0).max(80.0);
                    if let Some(full) = &sub_path {
                        let (disp_title, _) = Self::ellipsize_to_width(
                            ui.painter(),
                            &title_text,
                            FontId::proportional(13.5),
                            text_max_w,
                        );
                        let (disp_full, _) = Self::ellipsize_to_width(
                            ui.painter(),
                            full,
                            FontId::monospace(10.5),
                            text_max_w,
                        );
                        ui.painter().text(
                            pos2(drop_rect.left() + 14.0, drop_rect.top() + 18.0),
                            Align2::LEFT_CENTER,
                            disp_title,
                            FontId::proportional(13.5),
                            p.text,
                        );
                        ui.painter().text(
                            pos2(drop_rect.left() + 14.0, drop_rect.top() + 37.0),
                            Align2::LEFT_CENTER,
                            disp_full,
                            FontId::monospace(10.5),
                            p.muted,
                        );
                    } else {
                        let (disp_prompt, _) = Self::ellipsize_to_width(
                            ui.painter(),
                            &title_text,
                            FontId::proportional(13.0),
                            text_max_w,
                        );
                        ui.painter().text(
                            drop_rect.center(),
                            Align2::CENTER_CENTER,
                            disp_prompt,
                            FontId::proportional(13.0),
                            p.text_secondary,
                        );
                    }

                    let drop_resp = if let Some(full) = &sub_path {
                        drop_resp.on_hover_text(full)
                    } else {
                        drop_resp
                    };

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
                            if m.is_hdr {
                                Self::pill(ui, "HDR", p.gold, p.gold_bg, p.gold_border);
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
                                Self::pill(ui, &audio_txt, p.gold, p.gold_bg, p.gold_border);
                                Self::pill(ui, s.dts_transcode_badge, p.gold, p.gold_bg, p.gold_border);
                            } else {
                                Self::pill(ui, &audio_txt, p.text_secondary, p.surface, p.border);
                            }
                            if self.tv_audio_delay_ms != 0 {
                                Self::pill(
                                    ui,
                                    &format!("Sync {:+}ms", self.tv_audio_delay_ms),
                                    p.gold,
                                    p.gold_bg,
                                    p.gold_border,
                                );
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
                        let right_reserve = if has_active_sub { 184.0 } else { 114.0 };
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
                                self.sub_extract_gen = self.sub_extract_gen.wrapping_add(1);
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
                            .checkbox(&mut self.prefs.hdr_tonemap_burn_in, s.hdr_tonemap_burn_in_label)
                            .changed()
                        {
                            changed = true;
                        }

                        // Live manual TV Audio Sync (±ms, applies automatically while casting)
                        let shift_held = ctx.input(|i| i.modifiers.shift);
                        let fine_step = if shift_held { 250 } else { 50 };
                        let coarse_step = if shift_held { 500 } else { 100 };
                        let mut next_delay: Option<i32> = None;

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let sync_tip = "Live TV audio sync: + delays audio, − advances audio (Shift: ±250/±500 ms). Applies automatically while casting.";

                            if ui
                                .add(
                                    egui::Button::new(RichText::new(format!("+{coarse_step}")).monospace().size(10.5).color(p.text))
                                        .fill(p.surface)
                                        .stroke(Stroke::new(1.0, p.border))
                                        .corner_radius(CornerRadius::same(5))
                                        .min_size(vec2(38.0, 22.0)),
                                )
                                .on_hover_text(sync_tip)
                                .clicked()
                            {
                                next_delay = Some(self.tv_audio_delay_ms + coarse_step);
                            }
                            if ui
                                .add(
                                    egui::Button::new(RichText::new(format!("+{fine_step}")).monospace().size(10.5).color(p.text))
                                        .fill(p.surface)
                                        .stroke(Stroke::new(1.0, p.border))
                                        .corner_radius(CornerRadius::same(5))
                                        .min_size(vec2(32.0, 22.0)),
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
                                            .size(11.0)
                                            .color(if delay_active { p.gold } else { p.text_secondary }),
                                    )
                                    .fill(if delay_active { p.gold_bg } else { p.surface })
                                    .stroke(Stroke::new(1.0, if delay_active { p.gold_border } else { p.border }))
                                    .corner_radius(CornerRadius::same(5))
                                    .min_size(vec2(62.0, 22.0)),
                                )
                                .on_hover_text("Click to reset TV audio sync to 0 ms")
                                .clicked()
                                && delay_active
                            {
                                next_delay = Some(0);
                            }

                            if ui
                                .add(
                                    egui::Button::new(RichText::new(format!("-{fine_step}")).monospace().size(10.5).color(p.text))
                                        .fill(p.surface)
                                        .stroke(Stroke::new(1.0, p.border))
                                        .corner_radius(CornerRadius::same(5))
                                        .min_size(vec2(32.0, 22.0)),
                                )
                                .on_hover_text(sync_tip)
                                .clicked()
                            {
                                next_delay = Some(self.tv_audio_delay_ms - fine_step);
                            }
                            if ui
                                .add(
                                    egui::Button::new(RichText::new(format!("-{coarse_step}")).monospace().size(10.5).color(p.text))
                                        .fill(p.surface)
                                        .stroke(Stroke::new(1.0, p.border))
                                        .corner_radius(CornerRadius::same(5))
                                        .min_size(vec2(38.0, 22.0)),
                                )
                                .on_hover_text(sync_tip)
                                .clicked()
                            {
                                next_delay = Some(self.tv_audio_delay_ms - coarse_step);
                            }

                            ui.label(RichText::new(s.local_audio_delay).small().color(p.muted))
                                .on_hover_text(sync_tip);
                        });

                        if let Some(ms) = next_delay {
                            self.queue_tv_audio_delay_ms(ms);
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
                                && ui
                                    .small_button(RichText::new(s.tv_upscale_upgrade_ffmpeg).color(p.accent))
                                    .on_hover_text("Downloads FFmpeg Full (with libplacebo + Vulkan) to unlock real-time FSRCNNX / ArtCNN neural shaders for Smart TV casting.")
                                    .clicked()
                            {
                                self.open_ffmpeg_upgrade_modal();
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
                                        self.clear_logs();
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
                                        ctx.copy_text(self.log_text_cache.clone());
                                        self.log_copied_at = Some(Instant::now());
                                    }
                                });
                            });
                            ui.add_space(3.0);
                            ScrollArea::vertical()
                                .stick_to_bottom(true)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    let mut clear_from_menu = false;
                                    let mut read_only = self.log_text_cache.as_str();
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
                                            ctx.copy_text(self.log_text_cache.clone());
                                            self.log_copied_at = Some(Instant::now());
                                            ui.close();
                                        }
                                        if ui.button(s.clear_subs).clicked() {
                                            clear_from_menu = true;
                                            ui.close();
                                        }
                                    });
                                    if clear_from_menu {
                                        self.clear_logs();
                                    }
                                });
                        });
                }
            });
    }

    pub(super) fn draw_drag_drop_overlay(&self, ctx: &egui::Context) {
        let p = self.palette;
        let s = i18n::strings(self.prefs.lang);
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
    }
}
