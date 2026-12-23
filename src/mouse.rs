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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub gesture: Kind,
    pub target: String,
    pub label: Option<String>,
    pub region: Option<Region>,
    pub destination: Option<String>,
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
    pub fn validate(&self) -> Result<()> {
        visible_target(&self.target)?;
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
