use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Margin, Pos2,
    ResizeDirection, RichText, Sense, Stroke, StrokeKind, pos2, vec2,
};

use crate::i18n;
use crate::icons::{self, Icon};
use crate::net_utils::format_hms;
use crate::theme::Palette;

use super::TxCasterApp;
use super::types::{SubTelemetryMode, format_bitrate};

impl TxCasterApp {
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

    pub(super) fn draw_stream_telemetry(&self, ui: &mut egui::Ui) {
        if !self.ephemeral && !self.is_playback_active() {
            return;
        }
        let p = self.palette;
        let t = &self.telemetry;

        let video_str = if t.live_video_bps > 0 {
            format_bitrate(t.live_video_bps)
        } else {
            "—".to_string()
        };
        let audio_str = if t.live_audio_bps > 0 {
            format_bitrate(t.live_audio_bps)
        } else {
            "—".to_string()
        };
        let (sub_str, sub_col) = match t.sub_mode {
            SubTelemetryMode::Off => ("Off".to_string(), p.muted),
            SubTelemetryMode::BurnInBitmap => ("PGS".to_string(), p.gold),
            SubTelemetryMode::BurnInText => ("Burn".to_string(), p.accent),
            SubTelemetryMode::ExternalSrt => {
                let lbl = if t.sub_bps > 0 {
                    format_bitrate(t.sub_bps)
                } else if t.sub_bytes > 0 {
                    format!("{:.0} KB", (t.sub_bytes as f64 / 1024.0).max(1.0))
                } else {
                    "SRT".to_string()
                };
                (lbl, if t.sub_served { p.accent } else { p.text_secondary })
            }
        };

        let (buf_str, buf_col) = match t.buffer_pct() {
            Some(pct) => {
                let col = if pct >= 45 {
                    p.accent
                } else if pct >= 15 {
                    p.gold
                } else {
                    p.text_secondary
                };
                (format!("{pct}%"), col)
            }
            None => ("—".to_string(), p.muted),
        };

        let draw_fixed_slot = |ui: &mut egui::Ui, width: f32, text: &str, color: Color32| {
            let (r, _) = ui.allocate_exact_size(vec2(width, 14.0), Sense::hover());
            ui.painter().text(
                pos2(r.right(), r.center().y),
                Align2::RIGHT_CENTER,
                text,
                FontId::monospace(11.0),
                color,
            );
        };

        let resp = Frame::new()
            .fill(p.surface)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(7))
            .inner_margin(Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;

                    // Video bitrate (fixed 62px slot — zero layout jump)
                    let (vr, _) = ui.allocate_exact_size(vec2(13.0, 13.0), Sense::hover());
                    icons::draw(ui.painter(), vr, Icon::Video, p.accent);
                    draw_fixed_slot(ui, 62.0, &video_str, p.text);

                    ui.label(RichText::new("│").size(10.5).color(p.border_strong));

                    // Audio bitrate (fixed 54px slot)
                    let (ar, _) = ui.allocate_exact_size(vec2(13.0, 13.0), Sense::hover());
                    icons::draw(ui.painter(), ar, Icon::Audio, p.accent_secondary);
                    draw_fixed_slot(ui, 54.0, &audio_str, p.text_secondary);

                    ui.label(RichText::new("│").size(10.5).color(p.border_strong));

                    // Subtitles bitrate / mode (fixed 44px slot)
                    let (sr, _) = ui.allocate_exact_size(vec2(13.0, 13.0), Sense::hover());
                    icons::draw(ui.painter(), sr, Icon::Subtitles, sub_col);
                    draw_fixed_slot(ui, 44.0, &sub_str, sub_col);

                    ui.label(RichText::new("│").size(10.5).color(p.border_strong));

                    // RAM read-ahead cache fill % (fixed 34px slot so "100%" never clips)
                    let (br, _) = ui.allocate_exact_size(vec2(13.0, 13.0), Sense::hover());
                    icons::draw(ui.painter(), br, Icon::Buffer, buf_col);
                    draw_fixed_slot(ui, 34.0, &buf_str, buf_col);
                });
            })
            .response;
        resp.on_hover_ui(|ui| {
            ui.label(format!(
                "Live stream: {} (1s refresh)",
                if t.live_total_bps > 0 {
                    format_bitrate(t.live_total_bps)
                } else {
                    "buffered / paused".to_string()
                }
            ));
            if let Some(m) = &self.current_media {
                ui.label(format!(
                    "Video: {} ({} {}x{})",
                    video_str,
                    m.video_codec.to_uppercase(),
                    m.width,
                    m.height
                ));
                let (acodec, ach) = m
                    .audio_track(self.selected_audio)
                    .map(|tr| (tr.codec_name.to_uppercase(), tr.channels))
                    .unwrap_or_else(|| (m.audio_codec.to_uppercase(), m.audio_channels));
                ui.label(format!("Audio: {audio_str} ({acodec} {ach}ch)"));
            } else {
                ui.label(format!("Video: {video_str}"));
                ui.label(format!("Audio: {audio_str}"));
            }
            let sub_detail = match t.sub_mode {
                SubTelemetryMode::Off => "Off".to_string(),
                SubTelemetryMode::BurnInBitmap => "PGS/DVD Bitmap (burned into video)".to_string(),
                SubTelemetryMode::BurnInText => format!(
                    "Burned into video ({:.1} KB UTF-8)",
                    t.sub_bytes as f64 / 1024.0
                ),
                SubTelemetryMode::ExternalSrt => format!(
                    "{} ({:.1} KB UTF-8 · {})",
                    format_bitrate(t.sub_bps),
                    t.sub_bytes as f64 / 1024.0,
                    if t.sub_served { "served to TV" } else { "ready" }
                ),
            };
            ui.label(format!("Subtitles: {sub_detail}"));
            if let Some(pct) = t.buffer_pct() {
                ui.label(format!(
                    "RAM Cache: {:.1} / {:.0} MB ({pct}%)",
                    t.buf_bytes as f64 / 1_048_576.0,
                    t.buf_cap_bytes as f64 / 1_048_576.0
                ));
            } else {
                ui.label(format!("RAM Cache: {} MB configured", self.prefs.stream_cache_mb));
            }
        });
    }


    // -------------------------------------------------------------------------
    // UI Helpers (Studio cards, pills, custom scrubber)
    // -------------------------------------------------------------------------

    pub(super) fn card_frame(&self) -> Frame {
        Frame::new()
            .fill(self.palette.panel)
            .stroke(Stroke::new(1.0, self.palette.border))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(14, 10))
    }

    pub(super) fn pill(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32, border: Color32) {
        Frame::new()
            .fill(bg)
            .stroke(Stroke::new(1.0, border))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::symmetric(8, 2))
            .show(ui, |ui| {
                ui.label(RichText::new(text).size(11.0).strong().color(fg));
            });
    }

    pub(super) fn draw_scrubber(&mut self, ui: &mut egui::Ui) {
        let p = self.palette;
        let s = i18n::strings(self.prefs.lang);
        let max_val = self.total_dur_sec.max(1.0);
        let frac = (self.current_pos_sec / max_val).clamp(0.0, 1.0) as f32;

        ui.horizontal(|ui| {
            // Left time readout: remaining time by default (-HH:MM:SS), click to toggle elapsed (HH:MM:SS)
            let left_time_str = if self.prefs.show_remaining_time && self.total_dur_sec > 0.0 {
                let rem = (self.total_dur_sec - self.current_pos_sec).max(0.0);
                format!("-{}", format_hms(rem))
            } else {
                format_hms(self.current_pos_sec)
            };
            let (time_rect, time_resp) = ui.allocate_exact_size(vec2(66.0, 20.0), Sense::click());
            let time_col = if time_resp.hovered() {
                p.accent
            } else {
                p.text_secondary
            };
            ui.painter().text(
                pos2(time_rect.right(), time_rect.center().y),
                Align2::RIGHT_CENTER,
                left_time_str,
                FontId::monospace(11.5),
                time_col,
            );
            if time_resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if time_resp.on_hover_text(s.tip_time_toggle).clicked() {
                self.prefs.show_remaining_time = !self.prefs.show_remaining_time;
                self.save_prefs();
            }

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

            // Subtle chapter marker ticks along the scrubber track
            if let Some(m) = &self.current_media
                && m.chapters.len() > 1
                && max_val > 1.0
            {
                for ch in &m.chapters {
                    if ch.start_sec <= 1.0 || ch.start_sec >= max_val - 1.0 {
                        continue;
                    }
                    let cf = (ch.start_sec / max_val).clamp(0.0, 1.0) as f32;
                    let tx = track.left() + track.width() * cf;
                    painter.line_segment(
                        [pos2(tx, track.top() - 2.0), pos2(tx, track.bottom() + 2.0)],
                        Stroke::new(1.2, Color32::from_rgba_unmultiplied(255, 255, 255, 145)),
                    );
                }
            }

            let knob_x = track.left() + fill_w;
            let knob_r = if resp.hovered() || resp.dragged() { 6.5 } else { 5.0 };
            painter.circle_filled(pos2(knob_x, track.center().y), knob_r, p.accent);
            painter.circle_stroke(pos2(knob_x, track.center().y), knob_r, Stroke::new(1.2, p.background));

            if resp.drag_started() {
                self.slider_dragging = true;
            }
            if (resp.dragged() || resp.drag_stopped() || resp.clicked())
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

            ui.label(
                RichText::new(format_hms(self.total_dur_sec))
                    .monospace()
                    .size(11.5)
                    .color(p.muted),
            );
        });
    }

}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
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

    if let Some(d) = dir {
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

