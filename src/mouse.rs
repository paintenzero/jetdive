//! The planner chooses one visible target and a gesture. Dexter gets a
//! short, mechanically generated instruction, never the task or step goal.
use anyhow::{ensure, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    LeftClick,
    RightClick,
    DoubleClick,
    Hover,
    Drag,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Region {
    Left,
    Right,
    Top,
    Bottom,
    UpperLeft,
    UpperRight,
    LowerLeft,
    LowerRight,
}

impl Region {
    pub fn label(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Top => "top",
            Self::Bottom => "bottom",
            Self::UpperLeft => "upper left",
            Self::UpperRight => "upper right",
            Self::LowerLeft => "lower left",
            Self::LowerRight => "lower right",
        }
    }

    // Broad directional guardrails, not a replacement for Dexter grounding.
    // Avoid the area immediately around a centered character for movement.
    pub fn contains(self, x: u16, y: u16) -> bool {
        let (x, y) = (x as f32 / 32767., y as f32 / 32767.);
        let (left, right, top, bottom) = (x < 0.44, x > 0.56, y < 0.44, y > 0.56);
        match self {
            Self::Left => left,
            Self::Right => right,
            Self::Top => top,
            Self::Bottom => bottom,
            Self::UpperLeft => top && left,
            Self::UpperRight => top && right,
            Self::LowerLeft => bottom && left,
            Self::LowerRight => bottom && right,
        }
    }
}

/// Full-screen bounds in thousandths, independent of planner JPEG size.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Focus(pub [u16; 4]);

impl Focus {
    fn center(self) -> Result<(u16, u16)> {
        self.validate()?;
        let [l, t, r, b] = self.0;
        ensure!(
            r - l <= 180 && b - t <= 200,
            "Use tight boxes around individual objects (maximum 180 wide and 200 high)"
        );
        let mid = |a: u16, b: u16| (((a + b) as u32 * 32767 + 1000) / 2000) as u16;
        Ok((mid(l, r), mid(t, b)))
    }

    fn validate(self) -> Result<()> {
        let [l, t, r, b] = self.0;
        ensure!(
            l < r && t < b && r <= 1000 && b <= 1000 && r - l >= 10 && b - t >= 10,
            "Use [left, top, right, bottom] within 0..1000, at least 10 units per side"
        );
        Ok(())
    }

    // Include context without changing the displayed aspect ratio.
    pub fn crop(self) -> (u16, u16, u16) {
        let [l, t, r, b] = self.0;
        let span = (2 * (r - l).max(b - t)).clamp(100, 1000);
        let start = |a: u16, b: u16| ((a + b) / 2).saturating_sub(span / 2).min(1000 - span);
        (start(l, r), start(t, b), span)
    }

    pub fn unproject(self, (x, y): (u16, u16)) -> Result<(u16, u16)> {
        let (left, top, span) = self.crop();
        let [l, t, r, b] = self.0;
        let map = |origin: u16, n: u16| origin as u32 * 32767 + n as u32 * span as u32;
        let (x, y) = (map(left, x), map(top, y));
        ensure!(
            (l as u32 * 32767..=r as u32 * 32767).contains(&x)
                && (t as u32 * 32767..=b as u32 * 32767).contains(&y),
            "No input sent: Dexter missed the focus box. Check the object's outline and position."
        );
        Ok((
            ((x + 500) / 1000).max(1) as u16,
            ((y + 500) / 1000).max(1) as u16,
        ))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub gesture: Kind,
    pub target: String,
    pub label: Option<String>,
    pub region: Option<Region>,
    pub destination: Option<String>,
    pub target_box: Option<Focus>,
    pub destination_box: Option<Focus>,
    #[serde(default)]
    pub drag_centers: bool,
    #[serde(default)]
    pub click_center: bool,
    #[serde(default)]
    pub animated: bool,
}

fn short_phrase(text: &str) -> &str {
    text.trim().trim_end_matches('.').trim_end()
}

fn visible_target(text: &str) -> Result<()> {
    let words = short_phrase(text).to_ascii_lowercase();
    ensure!(
        !words.is_empty()
            && words.split_whitespace().count() <= 8
            && text.chars().count() <= 72
            && !text.contains(['\n', '\r', ';']),
        "Simplify target to 1–8 words. Example: target=button, label=Apply"
    );
    let first = words.split_whitespace().next().unwrap_or_default();
    ensure!(
        !matches!(
            first,
            "advance" | "walk" | "navigate" | "travel" | "click" | "drag" | "scroll"
        ) || !words.contains(' '),
        "The target must name one visible object, not an instruction. Put the action in gesture"
    );
    ensure!(
        ![
            " toward ",
            " towards ",
            " then ",
            " in order to ",
            " and click ",
            " to reach ",
            " to advance ",
            " to open ",
            " if needed",
            " if available",
            " if visible",
            " so that "
        ]
        .iter()
        .any(|s| words.contains(s)),
        "Separate the goal from the target. Name just the visible surface or control"
    );
    Ok(())
}

impl Command {
    pub fn click_point(&self) -> Result<(u16, u16)> {
        let (Kind::LeftClick, Some(area)) = (self.gesture, self.target_box) else {
            anyhow::bail!("Center click needs a left click with one visible box")
        };
        let point = area.center()?;
        ensure!(
            self.region.is_none_or(|r| r.contains(point.0, point.1)),
            "Target box outside requested region"
        );
        Ok(point)
    }

    pub fn centers(&self) -> Result<[(u16, u16); 2]> {
        let (Kind::Drag, Some(start), Some(end)) =
            (self.gesture, self.target_box, self.destination_box)
        else {
            anyhow::bail!("Center drag needs a drag with both visible boxes")
        };
        let a = start.center()?;
        let b = end.center()?;
        ensure!(
            self.region.is_none_or(|r| r.contains(a.0, a.1)),
            "Source box outside requested region"
        );
        let ([l, t, r, bottom], [x, y, right, lower]) = (start.0, end.0);
        ensure!(
            r <= x || right <= l || bottom <= y || lower <= t,
            "Use two separate non-overlapping objects"
        );
        Ok([a, b])
    }

    pub fn drag_endpoints(&self) -> Result<[Self; 2]> {
        self.validate()?;
        ensure!(self.gesture == Kind::Drag, "Expected drag");
        let mut source = self.clone();
        source.drag_centers = false;
        source.gesture = Kind::LeftClick;
        let target = source.destination.take().unwrap();
        let drop = Self {
            gesture: Kind::LeftClick,
            target,
            region: None,
            label: None,
            destination: None,
            target_box: source.destination_box.take(),
            destination_box: None,
            drag_centers: false,
            click_center: false,
            animated: false,
        };
        Ok([source, drop])
    }

    pub fn settle_ms(&self, configured: u64) -> u64 {
        if self.animated || self.gesture == Kind::Drag {
            configured.max(2200)
        } else {
            configured
        }
    }

    pub fn validate(&self) -> Result<()> {
        visible_target(&self.target)?;
        if self.drag_centers {
            self.centers()?;
        }
        if self.click_center {
            self.click_point()?;
        }
        if let Some(area) = self.target_box {
            ensure!(
                matches!(self.gesture, Kind::Drag | Kind::LeftClick),
                "Use target_box only for left_click or drag"
            );
            area.validate()?;
        }
        if let Some(area) = self.destination_box {
            ensure!(
                self.gesture == Kind::Drag,
                "Use destination_box only for drag"
            );
            area.validate()?;
        }
        if let Some(label) = &self.label {
            let text = label.trim().trim_matches('"');
            ensure!(
                !text.trim().is_empty()
                    && label.chars().count() <= 80
                    && !text.contains(['\n', '\r', '"']),
                "Use the exact visible label without extra instructions, or omit label"
            );
        }
        ensure!(
            (self.gesture == Kind::Drag) == self.destination.is_some(),
            "Only a drag needs a separate visible destination"
        );
        if let Some(end) = &self.destination {
            visible_target(end)?;
        }
        let words = self.target.to_ascii_lowercase();
        let terrain = words
            .split_whitespace()
            .any(|w| matches!(w, "ground" | "road" | "path" | "trail" | "pavement"));
        if terrain
            && matches!(self.gesture, Kind::LeftClick | Kind::RightClick)
            && !words.contains("button")
            && !words.contains("label")
        {
            ensure!(
                self.region.is_some(),
                "Choose a screen region for a movement waypoint, e.g. upper_right"
            );
        }
        ensure!(
            ![
                "of the hero",
                "of my character",
                "of the character",
                "of the player",
                "above the hero",
                "below the hero"
            ]
            .iter()
            .any(|s| words.contains(s)),
            "Use a screen region and a visible landmark, not a position relative to a character"
        );
        Ok(())
    }

    pub fn instruction(&self) -> String {
        let verb = match self.gesture {
            Kind::LeftClick => "Click",
            Kind::RightClick => "Right-click",
            Kind::DoubleClick => "Double-click",
            Kind::Hover => "Hover over",
            Kind::Drag => "Drag",
        };
        let target = short_phrase(&self.target);
        let target = target
            .strip_prefix("the ")
            .or_else(|| target.strip_prefix("The "))
            .unwrap_or(target);
        let mut line = format!("{verb} the ");
        if let Some(label) = &self.label {
            let label = label.trim().trim_matches('"');
            line.push_str(&format!("\"{label}\""));
            let kind = target
                .strip_prefix(label)
                .filter(|s| s.is_empty() || s.starts_with(' '))
                .unwrap_or(target)
                .trim();
            if !kind.is_empty() {
                line.push(' ');
                line.push_str(kind);
            }
        } else {
            line.push_str(target);
        }
        if let Some(region) = self.region {
            let prep = match region {
                Region::Right | Region::Left => "on",
                Region::Top | Region::Bottom => "at",
                _ => "in",
            };
            line.push_str(&format!(" {prep} the {}", region.label()));
        }
        if let Some(end) = &self.destination {
            line.push_str(&format!(" to {}", short_phrase(end)));
        }
        line
    }
}
