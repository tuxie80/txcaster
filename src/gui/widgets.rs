use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Layout, Margin, Pos2,
    Rect, ResizeDirection, RichText, Sense, Stroke, StrokeKind, pos2, vec2,
};

use crate::i18n;
use crate::icons::{self, Icon};
use crate::net_utils::format_hms;
use crate::theme::Palette;

use super::TxCasterApp;
use super::types::{SubTelemetryMode, format_bitrate};

pub(super) const LOW_RES_UPSCALE_MIN_W: u32 = 160;
pub(super) const LOW_RES_UPSCALE_MAX_W: u32 = 1360;
pub(super) const LOW_RES_UPSCALE_MIN_H: u32 = 120;
pub(super) const LOW_RES_UPSCALE_MAX_H: u32 = 768;

/// Scopes high-contrast dark visuals for dark-chassis popovers and floating HUD panels
/// so light themes (e.g. Solarized Light) never render dark slate text on black.
pub(super) fn with_dark_hud_visuals<R>(
    ui: &mut egui::Ui,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    ui.scope(|ui| {
        let mut dark = egui::Visuals::dark();
        let fg = Color32::from_rgb(236, 240, 244);
        dark.override_text_color = Some(fg);
        dark.widgets.noninteractive.fg_stroke = Stroke::new(1.0, fg);
        dark.widgets.inactive.fg_stroke = Stroke::new(1.0, fg);
        dark.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
        dark.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
        *ui.visuals_mut() = dark;
        add_contents(ui)
    })
    .inner
}

/// Formats playback speed cleanly (`1×`, `1.5×`, `1.25×`, `10×`) without fragile string replacement.
pub(super) fn format_playback_speed(spd: f64) -> String {
    if !spd.is_finite() {
        return "1×".to_string();
    }
    let hundredths = (spd * 100.0).round() as i64;
    if hundredths % 100 == 0 {
        format!("{}×", hundredths / 100)
    } else if hundredths % 10 == 0 {
        format!("{:.1}×", hundredths as f64 / 100.0)
    } else {
        format!("{:.2}×", hundredths as f64 / 100.0)
    }
}

/// Deep OLED/LCD display well color (stays dark-recessed even on Light themes for crisp Hi-Fi contrast).
pub(super) fn lcd_well_bg(p: &Palette) -> Color32 {
    if p.is_light {
        Color32::from_rgb(18, 30, 34)
    } else {
        lerp_color(p.background, Color32::BLACK, 0.52)
    }
}

/// Primary crisp readout color inside a dark OLED/LCD well.
pub(super) fn lcd_text_primary(p: &Palette) -> Color32 {
    if p.is_light {
        Color32::from_rgb(236, 242, 238)
    } else {
        p.text
    }
}

/// Secondary dim readout color inside a dark OLED/LCD well.
pub(super) fn lcd_text_muted(p: &Palette) -> Color32 {
    if p.is_light {
        Color32::from_rgb(138, 160, 166)
    } else {
        p.muted
    }
}

/// Accent glow color tuned for dark OLED/LCD wells (keeps bright phosphor punch on Light themes too).
pub(super) fn lcd_accent(p: &Palette) -> Color32 {
    if p.is_light {
        lerp_color(p.accent, Color32::from_rgb(110, 224, 255), 0.35)
    } else {
        p.accent
    }
}

/// Paints a recessed Hi-Fi OLED / LCD display bezel with dark inner shadow, subtle scanlines,
/// and outer anodized catchlight (Winamp / TxPlayer hardware display well).
pub(super) fn paint_lcd_well(painter: &egui::Painter, rect: Rect, p: &Palette, radius: u8) {
    let bg = lcd_well_bg(p);
    let r = CornerRadius::same(radius);
    painter.rect_filled(rect, r, bg);

    // Subtle horizontal OLED micro-scanlines (3px cadence, low alpha so text stays razor sharp)
    let scan_col = Color32::from_rgba_unmultiplied(255, 255, 255, 5);
    let mut y = rect.top() + 3.0;
    while y < rect.bottom() - 2.0 {
        painter.line_segment([pos2(rect.left() + 2.0, y), pos2(rect.right() - 2.0, y)], Stroke::new(1.0, scan_col));
        y += 3.0;
    }

    // Recessed inner top/left shadow
    let inset_shadow = Color32::from_rgba_unmultiplied(0, 0, 0, 145);
    painter.line_segment(
        [pos2(rect.left() + 2.0, rect.top() + 1.5), pos2(rect.right() - 2.0, rect.top() + 1.5)],
        Stroke::new(1.5, inset_shadow),
    );
    painter.line_segment(
        [pos2(rect.left() + 1.5, rect.top() + 2.0), pos2(rect.left() + 1.5, rect.bottom() - 2.0)],
        Stroke::new(1.0, inset_shadow),
    );

    // Subtle bottom catchlight simulating recessed bezel edge
    let catchlight = Color32::from_rgba_unmultiplied(255, 255, 255, if p.is_light { 36 } else { 18 });
    painter.line_segment(
        [pos2(rect.left() + 3.0, rect.bottom() - 0.5), pos2(rect.right() - 3.0, rect.bottom() - 0.5)],
        Stroke::new(1.0, catchlight),
    );

    // Crisp outer machined border
    let border_col = if p.is_light {
        Color32::from_rgb(56, 74, 80)
    } else {
        p.border_strong
    };
    painter.rect_stroke(rect, r, Stroke::new(1.0, border_col), StrokeKind::Inside);
}

/// Winamp / TxPlayer hardware toggle switch with glowing LED status pip (for `TV`, `SUB`, `ENG`, `LOG`).
pub(super) fn hifi_rack_toggle(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    attention: bool,
    tooltip: &str,
    p: &Palette,
) -> egui::Response {
    let font = FontId::monospace(10.5);
    let base_col = if active { p.text } else { p.muted };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), base_col);
    let w = (16.0 + galley.size().x + 10.0).max(46.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 25.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let pressed = resp.is_pointer_button_down_on();
        let hovered = resp.hovered();
        let fill = if pressed {
            p.surface.gamma_multiply(0.85)
        } else if active {
            if hovered { p.hover } else { p.selected }
        } else if hovered {
            p.hover
        } else {
            p.surface
        };
        let border = if attention {
            p.gold
        } else if active {
            p.selected_border
        } else if hovered {
            p.border_strong
        } else {
            p.border
        };

        let painter = ui.painter();
        painter.rect(rect, CornerRadius::same(5), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        if !pressed {
            let hi = Color32::from_rgba_unmultiplied(255, 255, 255, if active { 26 } else { 15 });
            painter.line_segment(
                [pos2(rect.left() + 3.0, rect.top() + 1.5), pos2(rect.right() - 3.0, rect.top() + 1.5)],
                Stroke::new(1.0, hi),
            );
        }

        // LED pip
        let led_c = pos2(rect.left() + 9.0, rect.center().y + if pressed { 0.5 } else { 0.0 });
        let led_col = if attention {
            p.gold
        } else if active {
            p.accent
        } else {
            Color32::from_rgba_unmultiplied(p.muted.r(), p.muted.g(), p.muted.b(), 85)
        };
        if active || attention {
            painter.circle_filled(
                led_c,
                4.2,
                Color32::from_rgba_unmultiplied(led_col.r(), led_col.g(), led_col.b(), 55),
            );
        }
        painter.circle_filled(led_c, 2.3, led_col);

        // Label (reuse initial galley when color matches; only re-layout on inactive hover)
        let txt_col = if active {
            p.text
        } else if hovered {
            p.text_secondary
        } else {
            p.muted
        };
        let galley = if txt_col == base_col {
            galley
        } else {
            painter.layout_no_wrap(label.to_string(), font, txt_col)
        };
        painter.galley(
            pos2(
                rect.left() + 16.0,
                rect.center().y - galley.size().y * 0.5 + if pressed { 0.5 } else { 0.0 },
            ),
            galley,
            txt_col,
        );
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if tooltip.is_empty() {
        resp
    } else {
        resp.on_hover_text(tooltip)
    }
}

/// Machined Hi-Fi horizontal fader slider (recessed channel + glowing track + milled knob).
pub(super) fn draw_hifi_fader(
    ui: &mut egui::Ui,
    value: &mut f32,
    min_v: f32,
    max_v: f32,
    width: f32,
    accent: Color32,
    p: &Palette,
) -> egui::Response {
    let (rect, mut resp) = ui.allocate_exact_size(vec2(width, 22.0), Sense::click_and_drag());
    let span = (max_v - min_v).max(0.0001);
    let pad = 6.0;
    let track_l = rect.left() + pad;
    let track_r = (rect.right() - pad).max(track_l + 4.0);
    let track_w = track_r - track_l;

    if (resp.clicked() || resp.dragged())
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let f = ((pos.x - track_l) / track_w).clamp(0.0, 1.0);
        let next = (min_v + f * span).round();
        if (next - *value).abs() > 0.001 {
            *value = next;
            resp.mark_changed();
        }
    }

    if ui.is_rect_visible(rect) {
        let frac = ((*value - min_v) / span).clamp(0.0, 1.0);
        let painter = ui.painter();
        let track_h = 5.0;
        let track = Rect::from_min_max(
            pos2(track_l, rect.center().y - track_h * 0.5),
            pos2(track_r, rect.center().y + track_h * 0.5),
        );
        // Recessed groove
        painter.rect_filled(track, 2.5, lcd_well_bg(p));
        painter.rect_stroke(track, 2.5, Stroke::new(1.0, p.border_strong), StrokeKind::Inside);

        let fill_w = track_w * frac;
        if fill_w > 1.0 {
            let filled = Rect::from_min_size(track.min, vec2(fill_w, track_h));
            painter.rect_filled(filled, 2.5, accent);
        }

        // Machined fader thumb with vertical grip notch
        let knob_x = track_l + fill_w;
        let active = resp.hovered() || resp.dragged();
        let knob_w = if active { 11.0 } else { 9.5 };
        let knob_h = if active { 15.0 } else { 13.5 };
        let knob = Rect::from_center_size(pos2(knob_x, rect.center().y), vec2(knob_w, knob_h));
        let knob_fill = if active {
            lerp_color(p.surface_elevated, Color32::WHITE, 0.14)
        } else {
            p.surface_elevated
        };
        painter.rect(
            knob,
            CornerRadius::same(3),
            knob_fill,
            Stroke::new(1.0, if active { accent } else { p.border_strong }),
            StrokeKind::Inside,
        );
        painter.line_segment(
            [pos2(knob.center().x, knob.top() + 3.0), pos2(knob.center().x, knob.bottom() - 3.0)],
            Stroke::new(1.2, if active { accent } else { p.muted }),
        );
    }

    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

/// Paints a small crisp Hi-Fi hardware status LED pill (compact rectangular chassis tag).
pub(super) fn hifi_led_chip(
    ui: &mut egui::Ui,
    text: &str,
    fg: Color32,
    bg: Color32,
    border: Color32,
) {
    Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(text).monospace().size(10.0).strong().color(fg));
        });
}

impl TxCasterApp {
    /// Toggles Winamp Windowshade mode (collapses Smart TV deck into a slim ~86px floating control bar
    /// and restores the previous expanded height when unshaded).
    pub(super) fn set_shade_mode(&mut self, ctx: &egui::Context, shaded: bool) {
        if self.shade_mode == shaded {
            return;
        }
        let cur_size = ctx.content_rect().size();
        if shaded {
            if cur_size.y > 240.0 {
                self.saved_expanded_height = cur_size.y;
            }
            self.shade_mode = true;
            let w = cur_size.x.max(760.0);
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(w, 96.0)));
        } else {
            self.shade_mode = false;
            let w = cur_size.x.max(840.0);
            let h = self.saved_expanded_height.clamp(540.0, 1200.0);
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(w, h)));
        }
    }

    pub(super) fn ellipsize_to_width(
        painter: &egui::Painter,
        text: &str,
        font_id: FontId,
        max_width: f32,
    ) -> (String, bool) {
        if max_width <= 8.0 || text.is_empty() {
            return (String::new(), !text.is_empty());
        }
        if painter
            .layout_no_wrap(text.to_string(), font_id.clone(), Color32::WHITE)
            .size()
            .x
            <= max_width
        {
            return (text.to_string(), false);
        }
        let chars: Vec<char> = text.chars().collect();
        let mut lo = 0usize;
        let mut hi = chars.len();
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let mut cand: String = chars[..mid].iter().collect();
            cand.push('…');
            let w = painter
                .layout_no_wrap(cand, font_id.clone(), Color32::WHITE)
                .size()
                .x;
            if w <= max_width {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let mut out: String = chars[..lo].iter().collect();
        out.push('…');
        (out, true)
    }

    /// Renders a Winamp/TxPlayer modular Hi-Fi rack drawer with anodized header bar,
    /// rack index number, screw pips, right-side status LEDs, and collapsible body.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn show_rack_drawer(
        &self,
        ui: &mut egui::Ui,
        code: &str,
        title: &str,
        icon: Icon,
        is_open: &mut bool,
        header_right: impl FnOnce(&mut egui::Ui),
        body: impl FnOnce(&mut egui::Ui),
    ) -> bool {
        let p = self.palette;
        let mut toggled = false;
        Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0, p.border_strong))
            .corner_radius(CornerRadius::same(7))
            .inner_margin(Margin::ZERO)
            .show(ui, |ui| {
                // Header rail
                let hdr_fill = if p.is_light {
                    p.surface
                } else {
                    lerp_color(p.panel, p.surface, 0.55)
                };
                let hdr_resp = Frame::new()
                    .fill(hdr_fill)
                    .corner_radius(CornerRadius {
                        nw: 6,
                        ne: 6,
                        sw: if *is_open { 0 } else { 6 },
                        se: if *is_open { 0 } else { 6 },
                    })
                    .inner_margin(Margin::symmetric(11, 5))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            // Tiny left rack accent bar + index code
                            let (bar_r, _) = ui.allocate_exact_size(vec2(3.0, 14.0), Sense::hover());
                            ui.painter().rect_filled(
                                bar_r,
                                1.5,
                                if *is_open { p.accent } else { p.border_strong },
                            );

                            let (ic_r, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                            icons::draw(ui.painter(), ic_r, icon, if *is_open { p.accent } else { p.muted });

                            let chev = if *is_open { "▾" } else { "▸" };
                            let clean_title = title
                                .split_once("·")
                                .filter(|(prefix, _)| prefix.trim().chars().all(|c| c.is_ascii_digit()))
                                .map(|(_, rest)| rest.trim())
                                .unwrap_or(title);
                            let hdr_lbl = ui.add(
                                egui::Label::new(
                                    RichText::new(format!("{code} // {} {chev}", clean_title.to_uppercase()))
                                        .monospace()
                                        .size(10.8)
                                        .strong()
                                        .color(if *is_open { p.text } else { p.muted }),
                                )
                                .sense(Sense::click()),
                            );
                            if hdr_lbl.hovered() {
                                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                            }
                            if hdr_lbl.clicked() {
                                *is_open = !*is_open;
                                toggled = true;
                            }

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                header_right(ui);
                            });
                        });
                    })
                    .response;

                if *is_open {
                    // Crisp hairline rule separating rack header from controls
                    let r = hdr_resp.rect;
                    ui.painter().line_segment(
                        [pos2(r.left() + 1.0, r.bottom()), pos2(r.right() - 1.0, r.bottom())],
                        Stroke::new(1.0, p.border),
                    );
                    Frame::new()
                        .inner_margin(Margin::symmetric(12, 9))
                        .show(ui, body);
                }
            });
        toggled
    }

    pub(super) fn attach_telemetry_tooltip(
        &self,
        resp: egui::Response,
        video_str: &str,
        audio_str: &str,
    ) {
        let s = i18n::strings(self.prefs.lang);
        let t = &self.telemetry;
        let video_owned = video_str.to_string();
        let audio_owned = audio_str.to_string();
        resp.on_hover_ui(move |ui| {
            ui.label(format!(
                "{} {} ({})",
                s.tele_live_stream,
                if t.live_total_bps > 0 {
                    format_bitrate(t.live_total_bps)
                } else {
                    s.tele_buffered_paused.to_string()
                },
                s.tele_refresh_1s
            ));
            if let Some(m) = &self.current_media {
                ui.label(format!(
                    "{} {} ({} {}x{})",
                    s.tele_video,
                    video_owned,
                    m.video_codec.to_uppercase(),
                    m.width,
                    m.height
                ));
                let (acodec, ach) = m
                    .audio_track(self.selected_audio)
                    .map(|tr| (tr.codec_name.to_uppercase(), tr.channels))
                    .unwrap_or_else(|| (m.audio_codec.to_uppercase(), m.audio_channels));
                ui.label(format!("{} {audio_owned} ({acodec} {ach}ch)", s.tele_audio));
            } else {
                ui.label(format!("{} {video_owned}", s.tele_video));
                ui.label(format!("{} {audio_owned}", s.tele_audio));
            }
            let sub_detail = match t.sub_mode {
                SubTelemetryMode::Off => s.tele_sub_off.to_string(),
                SubTelemetryMode::BurnInBitmap => s.tele_sub_bitmap.to_string(),
                SubTelemetryMode::BurnInText => format!(
                    "{} ({:.1} KB UTF-8)",
                    s.tele_sub_burned_text,
                    t.sub_bytes as f64 / 1024.0
                ),
                SubTelemetryMode::ExternalSrt => format!(
                    "{} ({:.1} KB UTF-8 · {})",
                    format_bitrate(t.sub_bps),
                    t.sub_bytes as f64 / 1024.0,
                    if t.sub_served {
                        s.tele_sub_served
                    } else {
                        s.tele_sub_ready
                    }
                ),
            };
            ui.label(format!("{} {sub_detail}", s.tele_subtitles));
            if let Some(pct) = t.buffer_pct() {
                ui.label(format!(
                    "{} {:.1} / {:.0} MB ({pct}%)",
                    s.tele_ram_cache,
                    t.buf_bytes as f64 / 1_048_576.0,
                    t.buf_cap_bytes as f64 / 1_048_576.0
                ));
            } else {
                ui.label(format!(
                    "{} {} MB {}",
                    s.tele_ram_cache, self.prefs.stream_cache_mb, s.tele_configured
                ));
            }
        });
    }

    // -------------------------------------------------------------------------
    // UI Helpers (Hi-Fi cards, pills, machined scrubber)
    // -------------------------------------------------------------------------

    #[allow(dead_code)]
    pub(super) fn card_frame(&self) -> Frame {
        Frame::new()
            .fill(self.palette.panel)
            .stroke(Stroke::new(1.0, self.palette.border_strong))
            .corner_radius(CornerRadius::same(7))
            .inner_margin(Margin::symmetric(12, 9))
    }

    pub(super) fn pill(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32, border: Color32) {
        Frame::new()
            .fill(bg)
            .stroke(Stroke::new(1.0, border))
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::symmetric(6, 1))
            .show(ui, |ui| {
                ui.label(RichText::new(text).monospace().size(10.2).strong().color(fg));
            });
    }

    /// Machined Hi-Fi timeline scrubber (grooved recessed channel + glowing fill + chapter ticks
    /// + milled slider thumb).
    pub(super) fn draw_scrubber(&mut self, ui: &mut egui::Ui) {
        let p = self.palette;
        let s = i18n::strings(self.prefs.lang);
        if self.slider_dragging && !ui.ctx().input(|i| i.pointer.any_down()) {
            self.slider_dragging = false;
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
            let left_time_str = if self.prefs.show_remaining_time && self.total_dur_sec.is_finite() && self.total_dur_sec > 0.0 {
                let rem = (self.total_dur_sec - cur_pos).max(0.0);
                format!("-{}", format_hms(rem))
            } else {
                format_hms(cur_pos)
            };
            let (time_rect, time_resp) = ui.allocate_exact_size(vec2(64.0, 20.0), Sense::click());
            let time_col = if time_resp.hovered() {
                p.accent
            } else {
                p.text_secondary
            };
            ui.painter().text(
                pos2(time_rect.right(), time_rect.center().y),
                Align2::RIGHT_CENTER,
                left_time_str,
                FontId::monospace(11.0),
                time_col,
            );
            if time_resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if time_resp.on_hover_text(s.tip_time_toggle).clicked() {
                self.prefs.show_remaining_time = !self.prefs.show_remaining_time;
                self.save_prefs();
            }

            let bar_w = (ui.available_width() - 72.0).max(100.0);
            let (rect, resp) = ui.allocate_exact_size(vec2(bar_w, 20.0), Sense::click_and_drag());
            let track_h = 7.0;
            let track = Rect::from_center_size(rect.center(), vec2(rect.width(), track_h));
            let track_w = track.width().max(1.0);

            let painter = ui.painter();
            // Recessed machined track groove
            painter.rect_filled(track, 3.5, lcd_well_bg(&p));
            painter.rect_stroke(track, 3.5, Stroke::new(1.0, p.border_strong), StrokeKind::Inside);

            let fill_w = track_w * frac;
            if fill_w > 1.0 {
                let filled = Rect::from_min_size(track.min, vec2(fill_w, track_h));
                painter.rect_filled(filled, 3.5, p.accent);
                // Subtle glossy top highlight along active progress
                painter.line_segment(
                    [
                        pos2(filled.left() + 2.0, filled.top() + 1.5),
                        pos2((filled.right() - 2.0).max(filled.left() + 2.0), filled.top() + 1.5),
                    ],
                    Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 65)),
                );
            }

            // Chapter marker ticks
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
                        Stroke::new(1.3, Color32::from_rgba_unmultiplied(255, 255, 255, 165)),
                    );
                }
            }

            // Machined Winamp/TxPlayer slider thumb
            let knob_x = (track.left() + fill_w).clamp(track.left() + 5.0, track.right() - 5.0);
            let hot = resp.hovered() || resp.dragged();
            let knob_w = if hot { 14.0 } else { 12.0 };
            let knob_h = if hot { 14.0 } else { 12.0 };
            let knob = Rect::from_center_size(pos2(knob_x, track.center().y), vec2(knob_w, knob_h));
            let knob_fill = if hot {
                lerp_color(p.surface_elevated, Color32::WHITE, 0.16)
            } else {
                p.surface_elevated
            };
            painter.rect(
                knob,
                CornerRadius::same(3),
                knob_fill,
                Stroke::new(1.2, if hot { p.accent } else { p.selected_border }),
                StrokeKind::Inside,
            );
            painter.line_segment(
                [pos2(knob.center().x, knob.top() + 2.5), pos2(knob.center().x, knob.bottom() - 2.5)],
                Stroke::new(1.5, p.accent),
            );

            if resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if resp.drag_started() {
                self.slider_dragging = true;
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
                self.slider_dragging = false;
                if self.controller.is_some() && self.current_pos_sec.is_finite() {
                    self.cmd_seek_absolute(self.current_pos_sec);
                }
            }

            if let Some(hover_pos) = resp.hover_pos() {
                let hf = ((hover_pos.x - track.left()) / track_w).clamp(0.0, 1.0) as f64;
                if hf.is_finite() {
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

            ui.label(
                RichText::new(format_hms(if self.total_dur_sec.is_finite() {
                    self.total_dur_sec.max(0.0)
                } else {
                    0.0
                }))
                .monospace()
                .size(11.0)
                .color(p.muted),
            );
        });
    }
}

pub(super) fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 { (x as f32 + (y as f32 - x as f32) * t).round() as u8 };
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_traffic_dot(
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
pub(super) fn draw_borderless_chrome(ctx: &egui::Context, p: &Palette) {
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

    if let Some(d) = dir
        && !ctx.egui_wants_pointer_input()
        && !egui::Popup::is_any_open(ctx)
    {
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
