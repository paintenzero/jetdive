//! Local-only overlay. Store coordinates in HID space so a resize during a
//! pulse keeps its center on the same pixel of the video, not the window.
use eframe::egui::{self, vec2, Color32, Painter, Pos2, Rect, Shape, Stroke};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

type Point = (u16, u16);
const FADE: Duration = Duration::from_millis(500);
const CYAN: Color32 = Color32::from_rgb(53, 222, 255);
const AMBER: Color32 = Color32::from_rgb(255, 176, 77);

#[derive(Clone, Copy)]
struct Click {
    point: Point,
    at: Instant,
    buttons: u8,
}

#[derive(Clone, Default)]
pub struct Trace {
    point: Option<Point>,
    buttons: u8,
    clicks: VecDeque<Click>,
}

impl Trace {
    pub fn report(&mut self, x: u16, y: u16, buttons: u8, at: Instant) {
        let point = (x, y);
        let pressed = buttons & !self.buttons;
        if pressed != 0 {
            if self.clicks.len() >= 12 {
                self.clicks.pop_front();
            }
            self.clicks.push_back(Click {
                point,
                at,
                buttons: pressed,
            });
        }
        self.point = Some(point);
        self.buttons = buttons;
    }

    pub fn snapshot(&mut self, now: Instant) -> Self {
        self.clicks
            .retain(|click| now.saturating_duration_since(click.at) < FADE);
        self.clone()
    }
}

fn map(rect: Rect, (x, y): Point) -> Pos2 {
    rect.min
        + vec2(
            rect.width() * x as f32 / 32767.,
            rect.height() * y as f32 / 32767.,
        )
}

#[derive(Default)]
pub struct Cursor {
    drawn: Option<Pos2>,
    preview: Option<Click>,
}
impl Cursor {
    pub fn preview(&mut self, point: Point, now: Instant) {
        // This animation never creates an InputEvent or changes the HID trace.
        self.preview = Some(Click {
            point,
            at: now,
            buttons: 1,
        });
    }

    pub fn paint(&mut self, ui: &egui::Ui, rect: Rect, trace: Trace, ai: bool, now: Instant) {
        if self
            .preview
            .is_some_and(|p| now.saturating_duration_since(p.at) >= FADE)
        {
            self.preview = None;
        }
        let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
        let manual = if !ai && ui.rect_contains_pointer(rect) {
            ui.ctx().pointer_hover_pos()
        } else {
            None
        };
        let mut animate = false;
        let mut scale = 1.;
        for click in trace.clicks.iter().chain(self.preview.iter()) {
            let age = now.saturating_duration_since(click.at).as_secs_f32() / FADE.as_secs_f32();
            let center = map(rect, click.point);
            let tint = if click.buttons & 2 != 0 { AMBER } else { CYAN };
            let alpha = 1. - age;
            let radius = 8. + 34. * (1. - alpha.powi(3));
            painter.circle_filled(center, radius, tint.gamma_multiply(0.20 * alpha * alpha));
            painter.circle_stroke(
                center,
                radius,
                Stroke::new(4., Color32::BLACK.gamma_multiply(0.42 * alpha)),
            );
            painter.circle_stroke(center, radius, Stroke::new(3., tint.gamma_multiply(alpha)));
            painter.circle_filled(center, 2.7, tint.gamma_multiply(alpha));
            if age < 0.4 {
                scale = 1. - 0.16 * (age * std::f32::consts::PI / 0.4).sin();
            }
            animate = true;
        }
        // JetKVM doesn't report the OS pointer. Before the first HID move,
        // show the same center estimate that Dexter receives in AI mode.
        let point = trace
            .point
            .or_else(|| self.preview.map(|p| p.point))
            .or_else(|| ai.then_some((16384, 16384)));
        let Some(target) = manual.or_else(|| point.map(|p| map(rect, p))) else {
            return;
        };
        if manual.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::None);
        }
        let mut tip = target;
        // Ease autonomous movement only. Never lag a manual pointer, a press,
        // or a drag. A click and release can both arrive between UI frames.
        if ai
            && self.preview.is_none()
            && trace.buttons == 0
            && trace
                .clicks
                .back()
                .is_none_or(|click| Some(click.point) != trace.point)
        {
            if let Some(from) = self.drawn.filter(|p| rect.contains(*p)) {
                if from.distance(target) > 0.5 {
                    let dt = ui.input(|i| i.stable_dt);
                    tip = from.lerp(target, 1. - (-42. * dt).exp());
                    animate = true;
                }
            }
        }
        self.drawn = Some(tip);
        if ai {
            painter.circle_stroke(tip, 10., Stroke::new(3., Color32::from_black_alpha(155)));
            painter.circle_stroke(tip, 10., Stroke::new(1.6, CYAN));
        }
        draw_arrow(
            &painter,
            tip,
            scale,
            if trace.buttons & 2 != 0 { AMBER } else { CYAN },
        );
        if animate {
            ui.ctx().request_repaint();
        }
    }
}

fn draw_arrow(p: &Painter, tip: Pos2, s: f32, tint: Color32) {
    // Two facets, with a dark keyline for visibility on light and dark screens.
    // Keep the body on screen even when the hotspot is on the taskbar.
    let dx = if tip.x + 26. > p.clip_rect().right() {
        -1.
    } else {
        1.
    };
    let dy = if tip.y + 30. > p.clip_rect().bottom() {
        -1.
    } else {
        1.
    };
    let offset = |x: f32, y: f32| tip + vec2(dx * x, dy * y) * (1.35 * s);
    let wing = offset(17., 13.);
    let fold = offset(9., 13.5);
    let tail = offset(4., 20.);
    let outline = [tip, wing, fold, tail];
    p.add(Shape::closed_line(
        outline.map(|v| v + vec2(0., 1.5)).to_vec(),
        Stroke::new(3., Color32::from_black_alpha(90)),
    ));
    p.add(Shape::convex_polygon(
        vec![tip, wing, fold],
        Color32::WHITE,
        Stroke::NONE,
    ));
    p.add(Shape::convex_polygon(
        vec![tip, fold, tail],
        tint,
        Stroke::NONE,
    ));
    p.add(Shape::closed_line(
        outline.to_vec(),
        Stroke::new(1.6, Color32::from_rgb(12, 21, 34)),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn initial_ai_cursor_and_preview_paint_without_input() {
        let ctx = egui::Context::default();
        let mut cursor = Cursor::default();
        let now = Instant::now();
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(640., 360.));
        let paint = |cursor: &mut Cursor, time| {
            let mut out = ctx.run_ui(Default::default(), |ui| {
                cursor.paint(ui, rect, Trace::default(), true, time);
            });
            out.textures_delta.clear(); // No GPU backend in this test.
            ctx.tessellate(out.shapes, out.pixels_per_point)
                .iter()
                .map(|p| match &p.primitive {
                    egui::epaint::Primitive::Mesh(m) => m.vertices.len(),
                    _ => 0,
                })
                .sum::<usize>()
        };
        let idle = paint(&mut cursor, now);
        assert!(idle >= 6 && cursor.drawn.unwrap().distance(rect.center()) < 1.);
        cursor.preview((16384, 16384), now);
        assert!(paint(&mut cursor, now + Duration::from_millis(100)) > idle);
        assert_eq!(paint(&mut cursor, now + FADE), idle);
    }

    #[test]
    fn click_stays_at_press_and_expires_at_500_ms() {
        let mut trace = Trace::default();
        let t = Instant::now();
        trace.report(20, 30, 1, t);
        trace.report(40, 50, 1, t);
        trace.report(40, 50, 0, t);
        trace.report(70, 80, 2, t + Duration::from_millis(100));
        let snap = trace.snapshot(t + Duration::from_millis(499));
        assert_eq!(snap.clicks.len(), 2);
        assert_eq!(snap.clicks[0].point, (20, 30));
        assert_eq!(trace.snapshot(t + FADE).clicks.len(), 1);
        assert!(trace
            .snapshot(t + Duration::from_millis(600))
            .clicks
            .is_empty());
    }
}
