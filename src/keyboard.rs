//! US keyboard text and platform-neutral USB HID shortcuts.
use crate::{
    dexter::{latest, Output},
    jetkvm::Shared,
    keymap,
};
use anyhow::{bail, ensure, Context, Result};
use std::{sync::Mutex, time::Duration};

type Stroke = (u8, u8); // modifier mask, usage (0 for a modifier by itself)

fn character(c: char) -> Result<Stroke> {
    if c.is_ascii_alphabetic() {
        return Ok((
            if c.is_ascii_uppercase() { 2 } else { 0 },
            4 + c.to_ascii_lowercase() as u8 - b'a',
        ));
    }
    let normal = "1234567890\n\x1b\x08\t -=[]\\#;'`,./";
    let shifted = "!@#$%^&*()\0\0\0\0\0_+{}|\0:\"~<>?";
    ensure!(
        c.is_ascii_graphic() || matches!(c, ' ' | '\t' | '\n'),
        "Only US ASCII text, Tab and newline are supported"
    );
    // '#' is Shift+3 on US keyboards, not the non-US usage 0x32.
    if let Some(i) = shifted.find(c) {
        return Ok((2, 0x1e + i as u8));
    }
    Ok((
        0,
        0x1e + normal.find(c).context("Unsupported character")? as u8,
    ))
}

pub fn text(s: &str) -> Result<Vec<Stroke>> {
    ensure!(
        !s.is_empty() && s.len() <= 2048,
        "Type between 1 and 2048 ASCII characters"
    );
    s.replace("\r\n", "\n").chars().map(character).collect()
}

fn chord(s: &str) -> Result<Stroke> {
    let mut modifiers = 0;
    let mut code = 0;
    for key in s.split('+').map(|s| s.trim().to_ascii_lowercase()) {
        match key.as_str() {
            "ctrl" | "control" => modifiers |= 1,
            "shift" => modifiers |= 2,
            "alt" | "option" => modifiers |= 4,
            "meta" | "win" | "windows" | "super" | "cmd" | "command" => modifiers |= 8,
            _ => {
                ensure!(code == 0, "One base key per shortcut");
                if key.len() == 1 {
                    let (shift, usage) = character(key.chars().next().unwrap())?;
                    modifiers |= shift;
                    code = usage;
                } else {
                    let alias = match key.as_str() {
                        "esc" => "escape",
                        "del" => "delete",
                        "return" => "enter",
                        "pgup" => "pageup",
                        "pgdn" => "pagedown",
                        "plus" => {
                            modifiers |= 2;
                            "equals"
                        }
                        _ => key.trim_start_matches("arrow"),
                    };
                    let Some(usage) = eframe::egui::Key::ALL
                        .iter()
                        .copied()
                        .find(|k| {
                            k.name().eq_ignore_ascii_case(alias)
                                || k.name()
                                    .trim_start_matches("Arrow")
                                    .eq_ignore_ascii_case(alias)
                        })
                        .and_then(keymap::hid_usage)
                    else {
                        bail!("Unknown key: {key}")
                    };
                    code = usage;
                }
            }
        }
    }
    Ok((modifiers, code))
}

// Models sometimes spell a single shortcut as ["Ctrl", "S"]. Validate the
// entire sequence before emitting any reports, never type the S separately.
pub fn normalize(keys: &mut Vec<String>) -> Result<()> {
    let strokes = shortcuts(keys)?;
    if strokes.len() > 1
        && strokes[..strokes.len() - 1]
            .iter()
            .all(|&(_, code)| code == 0)
    {
        *keys = vec![keys.join("+")];
    } else {
        ensure!(
            strokes.len() == 1 || strokes.iter().all(|&(_, code)| code != 0),
            "Use Ctrl+S formatted chords or a single modifier"
        );
    }
    Ok(())
}

pub fn shortcuts(keys: &[String]) -> Result<Vec<Stroke>> {
    ensure!((1..=8).contains(&keys.len()), "Provide 1 to 8 shortcuts");
    keys.iter().map(|s| chord(s)).collect()
}

pub async fn play(
    strokes: Vec<Stroke>,
    typing: bool,
    shared: &Shared,
    sink: &Mutex<Output>,
) -> Result<()> {
    for (modifier, code) in strokes {
        latest(shared)?;
        sink.lock().unwrap().key(modifier, code)?;
        tokio::time::sleep(Duration::from_millis(if typing { 14 } else { 45 })).await;
        sink.lock().unwrap().key(0, 0)?;
        tokio::time::sleep(Duration::from_millis(if typing { 14 } else { 95 })).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn us_layout() {
        for c in ' '..='~' {
            character(c).unwrap();
        }
        assert_eq!(text("A#?\n").unwrap(), [(2, 4), (2, 32), (2, 56), (0, 40)]);
        assert_eq!(chord("Ctrl+Shift+S").unwrap(), (3, 22));
        let mut keys = vec!["Ctrl".into(), "S".into()];
        normalize(&mut keys).unwrap();
        assert_eq!(shortcuts(&keys).unwrap(), [(1, 22)]);
        assert!(normalize(&mut vec!["Alt".into(), "F4".into(), "Enter".into()]).is_err());
        assert_eq!(chord("Win+R").unwrap(), (8, 21));
        assert_eq!(chord("Alt+F4").unwrap(), (4, 61));
        assert_eq!(chord("Enter").unwrap(), (0, 40));
        assert_eq!(chord("Left").unwrap(), (0, 80));
        assert_eq!(chord("Down").unwrap(), (0, 0x51));
        assert_eq!(chord("ArrowDown").unwrap(), (0, 0x51));
        assert_eq!(chord("PageDown").unwrap(), (0, 0x4e));
        assert!(text("badé").is_err() && chord("bad").is_err());
    }
}
