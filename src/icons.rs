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
    Globe,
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
    let ppp = painter.pixels_per_point().max(1.0);
    let c = snap_pos(rect.center(), ppp);
    let s = rect.width().min(rect.height());
    let sw = ((s * 0.115).clamp(1.3, 2.0) * ppp).round().max(1.0) / ppp;
    let stroke = Stroke::new(sw, color);

    match icon {
        Icon::Play => {
            let r = s * 0.36;
            let pts = vec![
                pos2(c.x - r * 0.65, c.y - r),
                pos2(c.x + r * 0.95, c.y),
                pos2(c.x - r * 0.65, c.y + r),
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
                    pos2(c.x + dx + r * 0.55, c.y - r * 0.9),
                    pos2(c.x + dx - r * 0.75, c.y),
                    pos2(c.x + dx + r * 0.55, c.y + r * 0.9),
                ];
                painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
            }
        }
        Icon::Forward => {
            let r = s * 0.30;
            for dx in [-r * 0.52, r * 0.62] {
                let pts = vec![
                    pos2(c.x + dx - r * 0.55, c.y - r * 0.9),
                    pos2(c.x + dx + r * 0.75, c.y),
                    pos2(c.x + dx - r * 0.55, c.y + r * 0.9),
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
                pos2(r.left(), r.bottom()),
            ];
            painter.add(Shape::line(pts, stroke));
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
            // Speaker cone + two soundwave arcs
            let sx = c.x - s * 0.36;
            let spk = vec![
                pos2(sx, c.y - s * 0.14),
                pos2(sx + s * 0.18, c.y - s * 0.14),
                pos2(sx + s * 0.38, c.y - s * 0.32),
                pos2(sx + s * 0.38, c.y + s * 0.32),
                pos2(sx + s * 0.18, c.y + s * 0.14),
                pos2(sx, c.y + s * 0.14),
            ];
            painter.add(Shape::convex_polygon(spk, color, Stroke::NONE));
            let origin = pos2(sx + s * 0.40, c.y);
            for rad in [s * 0.18, s * 0.32] {
                let mut arc = Vec::with_capacity(9);
                for i in 0..=8 {
                    let a = -0.82 + (i as f32 / 8.0) * 1.64;
                    arc.push(pos2(origin.x + rad * a.cos(), origin.y + rad * a.sin()));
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
                let corner = pos2(c.x + sx * d, c.y + sy * d);
                painter.line_segment([corner, pos2(corner.x - sx * k, corner.y)], stroke);
                painter.line_segment([corner, pos2(corner.x, corner.y - sy * k)], stroke);
            }
        }
        Icon::ExitFullscreen => {
            let d = s * 0.16;
            let k = s * 0.20;
            for (sx, sy) in [(-1.0f32, -1.0f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let corner = pos2(c.x + sx * d, c.y + sy * d);
                painter.line_segment([corner, pos2(corner.x + sx * k, corner.y)], stroke);
                painter.line_segment([corner, pos2(corner.x, corner.y + sy * k)], stroke);
            }
        }
        Icon::VolumeMute => {
            let sx = c.x - s * 0.36;
            let spk = vec![
                pos2(sx, c.y - s * 0.14),
                pos2(sx + s * 0.18, c.y - s * 0.14),
                pos2(sx + s * 0.38, c.y - s * 0.32),
                pos2(sx + s * 0.38, c.y + s * 0.32),
                pos2(sx + s * 0.18, c.y + s * 0.14),
                pos2(sx, c.y + s * 0.14),
            ];
            painter.add(Shape::convex_polygon(spk, color, Stroke::NONE));
            let x0 = c.x + s * 0.12;
            let d = s * 0.16;
            painter.line_segment([pos2(x0, c.y - d), pos2(x0 + d * 2.0, c.y + d)], stroke);
            painter.line_segment([pos2(x0 + d * 2.0, c.y - d), pos2(x0, c.y + d)], stroke);
        }
        Icon::Pin => {
            // Minimal thumbtack / always-on-top pin
            let top = pos2(c.x, c.y - s * 0.32);
            painter.line_segment([pos2(c.x - s * 0.22, top.y), pos2(c.x + s * 0.22, top.y)], stroke);
            painter.line_segment([pos2(c.x - s * 0.14, top.y), pos2(c.x - s * 0.24, c.y + s * 0.06)], stroke);
            painter.line_segment([pos2(c.x + s * 0.14, top.y), pos2(c.x + s * 0.24, c.y + s * 0.06)], stroke);
            painter.line_segment([pos2(c.x - s * 0.28, c.y + s * 0.06), pos2(c.x + s * 0.28, c.y + s * 0.06)], stroke);
            painter.line_segment([pos2(c.x, c.y + s * 0.06), pos2(c.x, c.y + s * 0.38)], stroke);
        }
        Icon::Moon => {
            // Crescent moon for Night Mode audio normalization
            let r = s * 0.32;
            let mut pts = Vec::with_capacity(14);
            for i in 0..=12 {
                let a = 0.55 + (i as f32 / 12.0) * 4.5;
                pts.push(pos2(c.x + r * a.cos(), c.y + r * a.sin()));
            }
            painter.add(Shape::line(pts, stroke));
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
        Icon::Globe => {
            let r = s * 0.38;
            painter.circle_stroke(c, r, stroke);
            // Horizontal equator line
            painter.line_segment([pos2(c.x - r, c.y), pos2(c.x + r, c.y)], stroke);
            // Vertical meridian
            painter.line_segment([pos2(c.x, c.y - r), pos2(c.x, c.y + r)], stroke);
            // Subtle curved meridian arcs (left & right)
            let mx = r * 0.48;
            let mut left_arc = Vec::with_capacity(9);
            let mut right_arc = Vec::with_capacity(9);
            for i in 0..=8 {
                let t = -std::f32::consts::FRAC_PI_2 + (i as f32 / 8.0) * std::f32::consts::PI;
                let y = c.y + r * t.sin();
                let dx = mx * t.cos();
                left_arc.push(pos2(c.x - dx, y));
                right_arc.push(pos2(c.x + dx, y));
            }
            painter.add(Shape::line(left_arc, stroke));
            painter.add(Shape::line(right_arc, stroke));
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
        let fill = if resp.hovered() { hover_bg } else { bg };
        ui.painter().rect(
            rect,
            egui::CornerRadius::same(7),
            fill,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        draw(ui.painter(), rect.shrink(size * 0.22), icon, fg);
    }
    resp.on_hover_text(tooltip)
}
