//! Detect loops in the sequence of observed screens AND actions. Waiting for
//! an app to load shouldn't erase the evidence of a failed interaction.
use crate::{jetkvm::VideoFrame, mouse::Focus};
use std::collections::VecDeque;

pub(crate) struct Scene(Vec<[u8; 3]>);
impl Scene {
    pub(crate) fn sample(frame: &VideoFrame) -> Self {
        Self::area(frame, [0, 0, 1000, 1000])
    }

    fn area(frame: &VideoFrame, [left, top, right, bottom]: [u16; 4]) -> Self {
        let coordinate = |lo: u16, hi: u16, index: usize, count: usize, size: usize| {
            let scaled = 2 * count * usize::from(lo) + (2 * index + 1) * usize::from(hi - lo);
            scaled * size / (2000 * count)
        };
        let mut points = Vec::with_capacity(96 * 54);
        for row in 0..54 {
            let y = coordinate(top, bottom, row, 54, frame.height);
            for col in 0..96 {
                let x = coordinate(left, right, col, 96, frame.width);
                let i = 4 * (y * frame.width + x);
                points.push([frame.rgba[i], frame.rgba[i + 1], frame.rgba[i + 2]]);
            }
        }
        Self(points)
    }

    fn changed_percent(&self, other: &Self) -> f64 {
        // Ignore small compression changes, the pointer and the clock.
        let differences = self
            .0
            .iter()
            .zip(&other.0)
            .filter(|(a, b)| (0..3).any(|i| a[i].abs_diff(b[i]) > 30))
            .count();
        differences as f64 * 100. / self.0.len() as f64
    }

    fn similar(&self, other: &Self) -> bool {
        self.changed_percent(other) <= 2.
    }

    pub(crate) fn same_layout(&self, frame: &VideoFrame) -> bool {
        self.changed_percent(&Self::sample(frame)) <= 8.
    }

    // A small button can disappear without changing 8% of the screen.
    // Conversely, an animated background can exceed that threshold while
    // leaving the control, its center and its surroundings intact.
    pub(crate) fn stable_click(before: &VideoFrame, after: &VideoFrame, target: Focus) -> bool {
        if (before.width, before.height) != (after.width, after.height) {
            return false;
        }
        let change =
            |bounds| Self::area(before, bounds).changed_percent(&Self::area(after, bounds));
        let [l, t, r, b] = target.0;
        let (dx, dy) = ((r - l) * 3 / 8, (b - t) * 3 / 8);
        if change(target.0) > 8. || change([l + dx, t + dy, r - dx, b - dy]) > 8. {
            return false;
        }
        let global = change([0, 0, 1000, 1000]);
        if global <= 8. {
            return true;
        }
        if global > 25. {
            return false;
        }
        // Never relax the layout check for a featureless patch.
        let (x, y, span) = target.crop();
        let context = [x, y, x + span, y + span];
        let local = Self::area(before, context);
        let detailed = (0..3).any(|i| {
            let mean =
                (local.0.iter().map(|p| usize::from(p[i])).sum::<usize>() / local.0.len()) as u8;
            local.0.iter().filter(|p| p[i].abs_diff(mean) > 30).count() > local.0.len() / 20
        });
        detailed && local.changed_percent(&Self::area(after, context)) <= 5.
    }
}

struct Turn {
    action: String,
    before: Scene,
    click: Option<(Focus, Scene)>,
    step: usize,
    ineffective: bool,
}

#[derive(Default)]
pub struct Progress {
    turns: VecDeque<Turn>,
    refusals: usize,
}

impl Progress {
    /// Reject the action that would close a second lap, not the action
    /// reopening a menu where a different approach may still work.
    pub fn admit(
        &mut self,
        step: usize,
        action: String,
        frame: &VideoFrame,
        click: Option<Focus>,
    ) -> Result<(), String> {
        let before = Scene::sample(frame);
        let len = self.turns.len();
        let same = |t: &Turn| t.action == action && t.before.similar(&before);
        let repeated = self.turns.iter().rev().take(8).filter(|t| same(t)).count() >= 2;
        // A reworded click is still a click. Only count consecutive attempts
        // with no visible effect, so selecting an item can precede placing it.
        let method = |s: &str| {
            s.split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
        };
        let same_method = action.starts_with("mouse:")
            && len >= 2
            && self.turns.iter().rev().take(2).all(|t| {
                t.ineffective && t.before.similar(&before) && method(&t.action) == method(&action)
            });
        let cycle = (2..=6).any(|period| {
            if len + 1 < period * 2 || !same(&self.turns[len - period]) {
                return false;
            }
            (1..period).all(|offset| {
                let a = &self.turns[len - offset];
                let b = &self.turns[len - offset - period];
                a.action == b.action && a.before.similar(&b.before)
            })
        });
        // Outside animation can make identical clicks look like progress.
        // Compare both prior click locations against the current frame even
        // if the planner has slightly changed the label or box.
        let same_button = click.is_some_and(|Focus([l, t, r, b])| {
            let (x, y) = ((l + r) / 2, (t + b) / 2);
            len >= 2
                && self.turns.iter().rev().take(2).all(|turn| {
                    turn.click.as_ref().is_some_and(|(area, pixels)| {
                        let [left, top, right, bottom] = area.0;
                        (left..right).contains(&x)
                            && (top..bottom).contains(&y)
                            && pixels.changed_percent(&Scene::area(frame, area.0)) <= 8.
                    })
                })
        });
        if repeated || cycle || same_method || same_button {
            self.refusals += 1;
            return Err(format!("Step {step} NOT sent: that action repeats a failed path on the same screen. Choose a different method, not a rewording. If Start is open, type the application name now instead of clicking a pinned icon or pressing Win. If no alternative exists, report blocked."));
        }
        if len == 12 {
            self.turns.pop_front();
        }
        self.turns.push_back(Turn {
            action,
            before,
            click: click.map(|area| (area, Scene::area(frame, area.0))),
            step,
            ineffective: false,
        });
        Ok(())
    }
    pub fn exhausted(&self) -> bool {
        self.refusals >= 3
    }

    pub fn feedback(&mut self, frame: &VideoFrame) -> Option<String> {
        let after = Scene::sample(frame);
        let last = self.turns.back_mut()?;
        if last.before.similar(&after) {
            last.ineffective = true;
            return Some("No substantial visual change. Check the target; wait if loading, otherwise try a different method.".into());
        }
        self.turns.iter().rev().skip(1).find(|turn|turn.before.similar(&after))
            .map(|turn|format!("Screen resembles the one BEFORE step {}. The last action may have undone progress. Do not retry the same sequence.",turn.step))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn screen(value: u8) -> VideoFrame {
        VideoFrame {
            width: 96,
            height: 54,
            rgba: vec![value; 96 * 54 * 4],
            decoded_at: std::time::Instant::now(),
        }
    }
    #[test]
    fn animated_background_can_leave_a_stable_click_target() {
        let button = Focus([450, 260, 550, 430]);
        let render = |columns: usize, show_button: bool| {
            let mut frame = screen(20);
            for y in 0..frame.height {
                for x in 0..frame.width {
                    if x < columns
                        || (show_button && (43..53).contains(&x) && (14..23).contains(&y))
                    {
                        frame.rgba[4 * (y * frame.width + x)] = 220;
                    }
                }
            }
            frame
        };
        let before = render(0, true);
        let animated = render(15, true);
        assert!(!Scene::sample(&before).same_layout(&animated));
        assert!(Scene::stable_click(&before, &animated, button));
        assert!(!Scene::stable_click(&before, &render(35, true), button));
        assert!(!Scene::stable_click(
            &screen(20),
            &render(15, false),
            button
        ));

        // Whole-screen checks alone would have missed the disappearing control.
        assert!(Scene::sample(&before).same_layout(&screen(20)));
        assert!(!Scene::stable_click(&before, &screen(20), button));
        let mut center_changed = render(0, true);
        center_changed.rgba[4 * (18 * 96 + 48)] = 20;
        assert!(!Scene::stable_click(&before, &center_changed, button));
    }

    #[test]
    fn animation_does_not_authorize_repeated_clicks_on_the_same_button() {
        let mut progress = Progress::default();
        let mut frame = screen(20);
        for (i, label) in ["card", "pack", "emblem"].iter().enumerate() {
            frame.rgba[..96 * 8 * 4].fill((i * 80) as u8);
            let area = Focus([450 + i as u16, 260, 550, 430]);
            let result = progress.admit(
                i,
                format!("mouse:centers click {label}"),
                &frame,
                Some(area),
            );
            assert_eq!(result.is_ok(), i < 2);
        }
        assert!(progress
            .admit(
                4,
                "mouse:centers click close".into(),
                &frame,
                Some(Focus([800, 230, 900, 320]))
            )
            .is_ok());
    }

    #[test]
    fn rewording_two_ineffective_clicks_requires_a_new_method() {
        let mut p = Progress::default();
        let frame = screen(20);
        for (i, label) in ["green card", "first card"].iter().enumerate() {
            p.admit(i, format!("mouse:click the {label}"), &frame, None)
                .unwrap();
            p.feedback(&frame);
        }
        assert!(p
            .admit(3, "mouse:click the glowing card".into(), &frame, None)
            .is_err());
        assert!(p
            .admit(4, "mouse:drag the card to the board".into(), &frame, None)
            .is_ok());
        assert!(!Scene::sample(&frame).same_layout(&screen(200)));
    }

    #[test]
    fn start_menu_loop_replans_before_second_click() {
        let mut p = Progress::default();
        p.admit(2, "Win".into(), &screen(20), None).unwrap();
        p.admit(3, "pinned icon".into(), &screen(150), None)
            .unwrap();
        assert!(p.feedback(&screen(23)).unwrap().contains("BEFORE step 2"));
        p.admit(4, "Win".into(), &screen(23), None).unwrap();
        assert!(p
            .admit(5, "pinned icon".into(), &screen(152), None)
            .is_err());
        p.admit(6, "type name".into(), &screen(152), None).unwrap();
    }
    #[test]
    fn allow_scrolling_but_stop_stuck_controls() {
        let mut p = Progress::default();
        for i in 0..5 {
            p.admit(i, "scroll".into(), &screen(i as u8 * 50), None)
                .unwrap();
        }
        p.admit(6, "scroll".into(), &screen(201), None).unwrap();
        for i in 7..10 {
            assert!(p.admit(i, "scroll".into(), &screen(202), None).is_err());
        }
        assert!(p.exhausted());
    }
}
