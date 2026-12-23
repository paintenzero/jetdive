//! Detect loops in the sequence of observed screens AND actions. Waiting for
//! an app to load shouldn't erase the evidence of a failed interaction.
use crate::jetkvm::VideoFrame;
use std::collections::VecDeque;

pub(crate) struct Scene(Vec<[u8; 3]>);
impl Scene {
    pub(crate) fn sample(frame: &VideoFrame) -> Self {
        let mut points = Vec::with_capacity(96 * 54);
        for row in 0..54 {
            let y = (2 * row + 1) * frame.height / 108;
            for col in 0..96 {
                let x = (2 * col + 1) * frame.width / 192;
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
}

struct Turn {
    action: String,
    before: Scene,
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
    pub fn admit(&mut self, step: usize, action: String, frame: &VideoFrame) -> Result<(), String> {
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
        if repeated || cycle || same_method {
            self.refusals += 1;
            return Err(format!("Step {step} NOT sent: that action repeats a failed path on the same screen. Choose a different method, not a rewording. If Start is open, type the application name now instead of clicking a pinned icon or pressing Win. If no alternative exists, report blocked."));
        }
        if len == 12 {
            self.turns.pop_front();
        }
        self.turns.push_back(Turn {
            action,
            before,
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
    fn rewording_two_ineffective_clicks_requires_a_new_method() {
        let mut p = Progress::default();
        let frame = screen(20);
        for (i, label) in ["green card", "first card"].iter().enumerate() {
            p.admit(i, format!("mouse:click the {label}"), &frame)
                .unwrap();
            p.feedback(&frame);
        }
        assert!(p
            .admit(3, "mouse:click the glowing card".into(), &frame)
            .is_err());
        assert!(p
            .admit(4, "mouse:drag the card to the board".into(), &frame)
            .is_ok());
        assert!(!Scene::sample(&frame).same_layout(&screen(200)));
    }

    #[test]
    fn start_menu_loop_replans_before_second_click() {
        let mut p = Progress::default();
        p.admit(2, "Win".into(), &screen(20)).unwrap();
        p.admit(3, "pinned icon".into(), &screen(150)).unwrap();
        assert!(p.feedback(&screen(23)).unwrap().contains("BEFORE step 2"));
        p.admit(4, "Win".into(), &screen(23)).unwrap();
        assert!(p.admit(5, "pinned icon".into(), &screen(152)).is_err());
        p.admit(6, "type name".into(), &screen(152)).unwrap();
    }
    #[test]
    fn allow_scrolling_but_stop_stuck_controls() {
        let mut p = Progress::default();
        for i in 0..5 {
            p.admit(i, "scroll".into(), &screen(i as u8 * 50)).unwrap();
        }
        p.admit(6, "scroll".into(), &screen(201)).unwrap();
        for i in 7..10 {
            assert!(p.admit(i, "scroll".into(), &screen(202)).is_err());
        }
        assert!(p.exhausted());
    }
}
