use eframe::egui::{self, Color32, Painter, Pos2, Rect, Shape, Stroke, StrokeKind, Vec2, pos2, vec2};

#[derive(Clone, Copy)]
#[allow(dead_code)]
pub enum Icon {
    Cast,
    Play,
    Pause,
    Stop,
    Rewind,
    Forward,
    Refresh,
    Folder,
    Subtitles,
    Video,
    Audio,
    Buffer,
    Clear,
    Terminal,
    Monitor,
    Fullscreen,
    ExitFullscreen,
    VolumeMute,
    Pin,
    Moon,
    Camera,
    Shade,
    Unshade,
}

fn snap_px(v: f32, ppp: f32) -> f32 {
    (v * ppp).round() / ppp
}

fn snap_pos(p: Pos2, ppp: f32) -> Pos2 {
    pos2(snap_px(p.x, ppp), snap_px(p.y, ppp))
}

fn snap_rect(r: Rect, ppp: f32) -> Rect {
    Rect::from_min_max(snap_pos(r.min, ppp), snap_pos(r.max, ppp))
}

pub fn draw(painter: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let ppp = painter.pixels_per_point().max(0.1);
    let c = snap_pos(rect.center(), ppp);
    let s = rect.width().min(rect.height());
    if !s.is_finite() || s <= 0.0 {
        return;
    }
    let sw = ((s * 0.115).clamp(1.3, 2.0) * ppp).round().max(1.0) / ppp;
    let stroke = Stroke::new(sw, color);

    match icon {
        Icon::Play => {
            let r = s * 0.36;
            let pts = vec![
                snap_pos(pos2(c.x - r * 0.65, c.y - r), ppp),
                snap_pos(pos2(c.x + r * 0.95, c.y), ppp),
                snap_pos(pos2(c.x - r * 0.65, c.y + r), ppp),
            ];
            painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        Icon::Pause => {
            let bw = (s * 0.22).max(2.5);
            let bh = s * 0.66;
            let gap = s * 0.15;
            let left = snap_rect(
                Rect::from_center_size(pos2(c.x - gap - bw * 0.5, c.y), vec2(bw, bh)),
                ppp,
            );
            let right = snap_rect(
                Rect::from_center_size(pos2(c.x + gap + bw * 0.5, c.y), vec2(bw, bh)),
                ppp,
            );
            painter.rect_filled(left, 1.5, color);
            painter.rect_filled(right, 1.5, color);
        }
        Icon::Stop => {
            let side = s * 0.58;
            let r = snap_rect(Rect::from_center_size(c, Vec2::splat(side)), ppp);
            painter.rect_filled(r, 2.0, color);
        }
        Icon::Rewind => {
            let r = s * 0.30;
            for dx in [-r * 0.62, r * 0.52] {
                let pts = vec![
                    snap_pos(pos2(c.x + dx + r * 0.55, c.y - r * 0.9), ppp),
                    snap_pos(pos2(c.x + dx - r * 0.75, c.y), ppp),
                    snap_pos(pos2(c.x + dx + r * 0.55, c.y + r * 0.9), ppp),
                ];
                painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
            }
        }
        Icon::Forward => {
            let r = s * 0.30;
            for dx in [-r * 0.52, r * 0.62] {
                let pts = vec![
                    snap_pos(pos2(c.x + dx - r * 0.55, c.y - r * 0.9), ppp),
                    snap_pos(pos2(c.x + dx + r * 0.75, c.y), ppp),
                    snap_pos(pos2(c.x + dx - r * 0.55, c.y + r * 0.9), ppp),
                ];
                painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
            }
        }
        Icon::Cast => {
            // TV frame + bottom-left broadcast arcs
            let frame = snap_rect(
                Rect::from_center_size(c, vec2(s * 0.84, s * 0.64)),
                ppp,
            );
            let pts = [
                pos2(frame.left(), frame.top() + frame.height() * 0.32),
                frame.left_top(),
                frame.right_top(),
                frame.right_bottom(),
                pos2(frame.left() + frame.width() * 0.56, frame.bottom()),
            ];
            painter.add(Shape::line(pts.to_vec(), stroke));

            // 2 quarter-circle broadcast arcs + origin dot
            let origin = pos2(frame.left() + sw * 0.6, frame.bottom() - sw * 0.6);
            painter.circle_filled(origin, sw * 0.95, color);
            for radius in [s * 0.19, s * 0.33] {
                let mut arc = Vec::with_capacity(9);
                for i in 0..=8 {
                    let a = (i as f32 / 8.0) * std::f32::consts::FRAC_PI_2;
                    arc.push(pos2(origin.x + radius * a.cos(), origin.y - radius * a.sin()));
                }
                painter.add(Shape::line(arc, stroke));
            }
        }
        Icon::Refresh => {
            let rad = s * 0.34;
            let mut pts = Vec::with_capacity(18);
            for i in 0..=16 {
                let a = -0.5 + (i as f32 / 16.0) * (std::f32::consts::TAU * 0.78);
                pts.push(pos2(c.x + rad * a.cos(), c.y + rad * a.sin()));
            }
            painter.add(Shape::line(pts, stroke));
            let tip = pos2(c.x + rad * (-0.5f32).cos(), c.y + rad * (-0.5f32).sin());
            painter.line_segment([tip, pos2(tip.x - s * 0.18, tip.y - s * 0.04)], stroke);
            painter.line_segment([tip, pos2(tip.x + s * 0.03, tip.y - s * 0.20)], stroke);
        }
        Icon::Folder => {
            let r = snap_rect(Rect::from_center_size(c, vec2(s * 0.80, s * 0.60)), ppp);
            let pts = vec![
                pos2(r.left(), r.bottom()),
                pos2(r.left(), r.top()),
                pos2(r.left() + r.width() * 0.38, r.top()),
                pos2(r.left() + r.width() * 0.48, r.top() + r.height() * 0.22),
                pos2(r.right(), r.top() + r.height() * 0.22),
                pos2(r.right(), r.bottom()),
            ];
            painter.add(Shape::closed_line(pts, stroke));
        }
        Icon::Subtitles => {
            let r = snap_rect(Rect::from_center_size(c, vec2(s * 0.82, s * 0.58)), ppp);
            painter.rect_stroke(r, 2.5, stroke, StrokeKind::Inside);
            let y1 = snap_px(r.top() + r.height() * 0.52, ppp);
            let y2 = snap_px(r.top() + r.height() * 0.74, ppp);
            painter.line_segment([pos2(r.left() + r.width() * 0.18, y1), pos2(r.left() + r.width() * 0.52, y1)], stroke);
            painter.line_segment([pos2(r.left() + r.width() * 0.62, y1), pos2(r.right() - r.width() * 0.18, y1)], stroke);
            painter.line_segment([pos2(r.left() + r.width() * 0.18, y2), pos2(r.left() + r.width() * 0.36, y2)], stroke);
            painter.line_segment([pos2(r.left() + r.width() * 0.46, y2), pos2(r.right() - r.width() * 0.18, y2)], stroke);
        }
        Icon::Video => {
            // Crisp cinema film frame with miniature play triangle inside
            let r = snap_rect(Rect::from_center_size(c, vec2(s * 0.84, s * 0.62)), ppp);
            painter.rect_stroke(r, 2.5, stroke, StrokeKind::Inside);
            let tr = s * 0.16;
            let pts = vec![
                pos2(c.x - tr * 0.55, c.y - tr * 0.85),
                pos2(c.x + tr * 0.95, c.y),
                pos2(c.x - tr * 0.55, c.y + tr * 0.85),
            ];
            painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        Icon::Audio => {
            // Strictly convex speaker body (rect) + flared cone (trapezoid) + two soundwave arcs
            let sx = c.x - s * 0.36;
            let body = snap_rect(
                Rect::from_min_max(
                    pos2(sx, c.y - s * 0.14),
                    pos2(sx + s * 0.18, c.y + s * 0.14),
                ),
                ppp,
            );
            painter.rect_filled(body, 0.5, color);
            let cone = vec![
                snap_pos(pos2(sx + s * 0.18, c.y - s * 0.14), ppp),
                snap_pos(pos2(sx + s * 0.38, c.y - s * 0.32), ppp),
                snap_pos(pos2(sx + s * 0.38, c.y + s * 0.32), ppp),
                snap_pos(pos2(sx + s * 0.18, c.y + s * 0.14), ppp),
            ];
            painter.add(Shape::convex_polygon(cone, color, Stroke::NONE));
            let origin = snap_pos(pos2(sx + s * 0.40, c.y), ppp);
            for rad in [s * 0.18, s * 0.32] {
                let mut arc = Vec::with_capacity(9);
                for i in 0..=8 {
                    let a = -0.82 + (i as f32 / 8.0) * 1.64;
                    arc.push(snap_pos(pos2(origin.x + rad * a.cos(), origin.y + rad * a.sin()), ppp));
                }
                painter.add(Shape::line(arc, stroke));
            }
        }
        Icon::Buffer => {
            // Three crisp stacked horizontal memory/cache bars
            let w = s * 0.78;
            let x0 = snap_px(c.x - w * 0.5, ppp);
            let x1 = snap_px(c.x + w * 0.5, ppp);
            for dy in [-s * 0.25, 0.0, s * 0.25] {
                let y = snap_px(c.y + dy, ppp);
                painter.line_segment([pos2(x0, y), pos2(x1, y)], stroke);
            }
        }
        Icon::Clear => {
            let d = s * 0.26;
            painter.line_segment([pos2(c.x - d, c.y - d), pos2(c.x + d, c.y + d)], stroke);
            painter.line_segment([pos2(c.x + d, c.y - d), pos2(c.x - d, c.y + d)], stroke);
        }
        Icon::Terminal => {
            let r = snap_rect(Rect::from_center_size(c, vec2(s * 0.80, s * 0.62)), ppp);
            painter.rect_stroke(r, 2.5, stroke, StrokeKind::Inside);
            let x0 = r.left() + r.width() * 0.22;
            let mid_y = r.center().y;
            painter.add(Shape::line(
                vec![
                    pos2(x0, mid_y - r.height() * 0.18),
                    pos2(x0 + r.width() * 0.16, mid_y),
                    pos2(x0, mid_y + r.height() * 0.18),
                ],
                stroke,
            ));
            painter.line_segment(
                [
                    pos2(r.center().x, mid_y + r.height() * 0.16),
                    pos2(r.right() - r.width() * 0.20, mid_y + r.height() * 0.16),
                ],
                stroke,
            );
        }
        Icon::Monitor => {
            // Crisp desktop display monitor with stand
            let scr = snap_rect(
                Rect::from_center_size(pos2(c.x, c.y - s * 0.08), vec2(s * 0.82, s * 0.56)),
                ppp,
            );
            painter.rect_stroke(scr, 2.0, stroke, StrokeKind::Inside);
            painter.line_segment(
                [pos2(c.x, scr.bottom()), pos2(c.x, scr.bottom() + s * 0.15)],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(c.x - s * 0.22, scr.bottom() + s * 0.16),
                    pos2(c.x + s * 0.22, scr.bottom() + s * 0.16),
                ],
                stroke,
            );
        }
        Icon::Fullscreen => {
            let d = s * 0.36;
            let k = s * 0.20;
            // 4 outward corner brackets
            for (sx, sy) in [(-1.0f32, -1.0f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let corner = snap_pos(pos2(c.x + sx * d, c.y + sy * d), ppp);
                painter.line_segment([corner, snap_pos(pos2(corner.x - sx * k, corner.y), ppp)], stroke);
                painter.line_segment([corner, snap_pos(pos2(corner.x, corner.y - sy * k), ppp)], stroke);
            }
        }
        Icon::ExitFullscreen => {
            let d = s * 0.16;
            let k = s * 0.20;
            for (sx, sy) in [(-1.0f32, -1.0f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let corner = snap_pos(pos2(c.x + sx * d, c.y + sy * d), ppp);
                painter.line_segment([corner, snap_pos(pos2(corner.x + sx * k, corner.y), ppp)], stroke);
                painter.line_segment([corner, snap_pos(pos2(corner.x, corner.y + sy * k), ppp)], stroke);
            }
        }
        Icon::VolumeMute => {
            let sx = c.x - s * 0.36;
            let body = snap_rect(
                Rect::from_min_max(
                    pos2(sx, c.y - s * 0.14),
                    pos2(sx + s * 0.18, c.y + s * 0.14),
                ),
                ppp,
            );
            painter.rect_filled(body, 0.5, color);
            let cone = vec![
                snap_pos(pos2(sx + s * 0.18, c.y - s * 0.14), ppp),
                snap_pos(pos2(sx + s * 0.38, c.y - s * 0.32), ppp),
                snap_pos(pos2(sx + s * 0.38, c.y + s * 0.32), ppp),
                snap_pos(pos2(sx + s * 0.18, c.y + s * 0.14), ppp),
            ];
            painter.add(Shape::convex_polygon(cone, color, Stroke::NONE));
            let x0 = c.x + s * 0.12;
            let d = s * 0.16;
            painter.line_segment(
                [snap_pos(pos2(x0, c.y - d), ppp), snap_pos(pos2(x0 + d * 2.0, c.y + d), ppp)],
                stroke,
            );
            painter.line_segment(
                [snap_pos(pos2(x0 + d * 2.0, c.y - d), ppp), snap_pos(pos2(x0, c.y + d), ppp)],
                stroke,
            );
        }
        Icon::Pin => {
            // Minimal thumbtack / always-on-top pin
            let top = snap_pos(pos2(c.x, c.y - s * 0.32), ppp);
            painter.line_segment(
                [snap_pos(pos2(c.x - s * 0.22, top.y), ppp), snap_pos(pos2(c.x + s * 0.22, top.y), ppp)],
                stroke,
            );
            painter.line_segment(
                [snap_pos(pos2(c.x - s * 0.14, top.y), ppp), snap_pos(pos2(c.x - s * 0.24, c.y + s * 0.06), ppp)],
                stroke,
            );
            painter.line_segment(
                [snap_pos(pos2(c.x + s * 0.14, top.y), ppp), snap_pos(pos2(c.x + s * 0.24, c.y + s * 0.06), ppp)],
                stroke,
            );
            painter.line_segment(
                [snap_pos(pos2(c.x - s * 0.28, c.y + s * 0.06), ppp), snap_pos(pos2(c.x + s * 0.28, c.y + s * 0.06), ppp)],
                stroke,
            );
            painter.line_segment(
                [snap_pos(pos2(c.x, c.y + s * 0.06), ppp), snap_pos(pos2(c.x, c.y + s * 0.38), ppp)],
                stroke,
            );
        }
        Icon::Moon => {
            // Closed crescent moon silhouette for Night Mode audio normalization
            let r_outer = s * 0.34;
            let r_inner = s * 0.26;
            let inner_c = pos2(c.x + s * 0.14, c.y - s * 0.08);
            let mut pts = Vec::with_capacity(22);
            for i in 0..=12 {
                let a = 0.65 + (i as f32 / 12.0) * 4.25;
                pts.push(pos2(c.x + r_outer * a.cos(), c.y + r_outer * a.sin()));
            }
            for i in (0..=8).rev() {
                let a = 1.15 + (i as f32 / 8.0) * 3.15;
                pts.push(pos2(inner_c.x + r_inner * a.cos(), inner_c.y + r_inner * a.sin()));
            }
            painter.add(Shape::closed_line(pts, stroke));
        }
        Icon::Camera => {
            // Snapshot camera icon
            let r = snap_rect(
                Rect::from_center_size(pos2(c.x, c.y + s * 0.04), vec2(s * 0.80, s * 0.54)),
                ppp,
            );
            painter.rect_stroke(r, 2.5, stroke, StrokeKind::Inside);
            painter.circle_stroke(r.center(), s * 0.15, stroke);
            painter.line_segment(
                [
                    pos2(c.x - s * 0.14, r.top() - s * 0.08),
                    pos2(c.x + s * 0.14, r.top() - s * 0.08),
                ],
                stroke,
            );
        }
        Icon::Shade => {
            // Winamp Windowshade collapse icon (top bar + upward chevron)
            let bar = snap_rect(
                Rect::from_center_size(pos2(c.x, c.y - s * 0.24), vec2(s * 0.72, (s * 0.14).max(2.0))),
                ppp,
            );
            painter.rect_filled(bar, 1.0, color);
            let cy = c.y + s * 0.12;
            let hw = s * 0.24;
            let hh = s * 0.16;
            painter.add(Shape::line(
                vec![
                    snap_pos(pos2(c.x - hw, cy + hh), ppp),
                    snap_pos(pos2(c.x, cy - hh), ppp),
                    snap_pos(pos2(c.x + hw, cy + hh), ppp),
                ],
                stroke,
            ));
        }
        Icon::Unshade => {
            // Winamp Windowshade expand icon (top bar + downward chevron)
            let bar = snap_rect(
                Rect::from_center_size(pos2(c.x, c.y - s * 0.24), vec2(s * 0.72, (s * 0.14).max(2.0))),
                ppp,
            );
            painter.rect_filled(bar, 1.0, color);
            let cy = c.y + s * 0.12;
            let hw = s * 0.24;
            let hh = s * 0.16;
            painter.add(Shape::line(
                vec![
                    snap_pos(pos2(c.x - hw, cy - hh), ppp),
                    snap_pos(pos2(c.x, cy + hh), ppp),
                    snap_pos(pos2(c.x + hw, cy - hh), ppp),
                ],
                stroke,
            ));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn icon_button(
    ui: &mut egui::Ui,
    icon: Icon,
    tooltip: &str,
    size: f32,
    fg: Color32,
    bg: Color32,
    hover_bg: Color32,
    border: Color32,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let pressed = resp.is_pointer_button_down_on();
        let fill = if pressed {
            hover_bg.gamma_multiply(0.82)
        } else if resp.hovered() {
            hover_bg
        } else {
            bg
        };
        let p = ui.painter();
        p.rect(
            rect,
            egui::CornerRadius::same(5),
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        // Subtle machined top bevel highlight (Winamp/TxPlayer tactile keycap feel)
        if !pressed {
            let hi = Color32::from_rgba_unmultiplied(255, 255, 255, if resp.hovered() { 30 } else { 18 });
            p.line_segment(
                [
                    pos2(rect.left() + 3.0, rect.top() + 1.5),
                    pos2(rect.right() - 3.0, rect.top() + 1.5),
                ],
                Stroke::new(1.0, hi),
            );
        }
        let icon_rect = if pressed {
            rect.shrink(size * 0.22).translate(vec2(0.0, 0.75))
        } else {
            rect.shrink(size * 0.22)
        };
        draw(p, icon_rect, icon, fg);
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if tooltip.is_empty() {
        resp
    } else {
        resp.on_hover_text(tooltip)
    }
}
