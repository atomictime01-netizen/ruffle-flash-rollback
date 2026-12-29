//! Input scripts: a tiny line format shared by the Node runner and the native screenshot tool.
//!
//! ```text
//! # frame  action   args              (frames are 1-based step numbers; '#' starts a comment)
//! 30       key      Enter             # tap: down at 30, up at 31
//! 40       keydown  ArrowLeft
//! 52       keyup    ArrowLeft
//! 60       move     320 200           # mouse move (stage pixels)
//! 61       click    320 200           # move + down at 61, up at 62
//! 70       down     100 100
//! 75       up       100 100
//! ```
//! Key names are DOM `KeyboardEvent.code` values (`Enter`, `KeyA`, `Digit1`, `ArrowDown`, …).

use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    KeyDown(String),
    KeyUp(String),
    MouseMove(f64, f64),
    MouseDown(f64, f64),
    MouseUp(f64, f64),
}

#[derive(Debug, Default, Clone)]
pub struct Script {
    events: BTreeMap<u64, Vec<Input>>,
}

impl Script {
    pub fn parse(text: &str) -> Result<Script, String> {
        let mut script = Script::default();
        for (n, raw) in text.lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let err = |m: &str| format!("script line {}: {m}: '{raw}'", n + 1);
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 2 {
                return Err(err("expected '<frame> <action> ...'"));
            }
            let at: u64 = parts[0].parse().map_err(|_| err("bad frame number"))?;
            let xy = || -> Result<(f64, f64), String> {
                if parts.len() != 4 {
                    return Err(err("expected x y"));
                }
                let x = parts[2].parse().map_err(|_| err("bad x"))?;
                let y = parts[3].parse().map_err(|_| err("bad y"))?;
                Ok((x, y))
            };
            let key = || -> Result<String, String> {
                parts.get(2).map(|s| s.to_string()).ok_or_else(|| err("expected key code"))
            };
            match parts[1] {
                "key" => {
                    let k = key()?;
                    script.push(at, Input::KeyDown(k.clone()));
                    script.push(at + 1, Input::KeyUp(k));
                }
                "keydown" => script.push(at, Input::KeyDown(key()?)),
                "keyup" => script.push(at, Input::KeyUp(key()?)),
                "move" => {
                    let (x, y) = xy()?;
                    script.push(at, Input::MouseMove(x, y));
                }
                "click" => {
                    let (x, y) = xy()?;
                    script.push(at, Input::MouseMove(x, y));
                    script.push(at, Input::MouseDown(x, y));
                    script.push(at + 1, Input::MouseUp(x, y));
                }
                "down" => {
                    let (x, y) = xy()?;
                    script.push(at, Input::MouseMove(x, y));
                    script.push(at, Input::MouseDown(x, y));
                }
                "up" => {
                    let (x, y) = xy()?;
                    script.push(at, Input::MouseMove(x, y));
                    script.push(at, Input::MouseUp(x, y));
                }
                other => return Err(err(&format!("unknown action '{other}'"))),
            }
        }
        Ok(script)
    }

    fn push(&mut self, at: u64, input: Input) {
        self.events.entry(at).or_default().push(input);
    }

    /// Inputs to apply before step number `frame` (1-based).
    pub fn at(&self, frame: u64) -> &[Input] {
        self.events.get(&frame).map_or(&[], Vec::as_slice)
    }

    pub fn last_frame(&self) -> u64 {
        self.events.keys().next_back().copied().unwrap_or(0)
    }
}

/// DOM `KeyboardEvent.key` for a DOM `code`, for the US layout.
pub fn key_for_code(code: &str) -> String {
    if let Some(c) = code.strip_prefix("Key") {
        return c.to_lowercase();
    }
    // Ruffle maps logical digits at location 3 to Flash NUMPAD_0..9.
    // Passing the physical name as the logical key produces Unknown.
    if let Some(d) = code.strip_prefix("Numpad") {
        if d.len() == 1 && d.as_bytes()[0].is_ascii_digit() {
            return d.to_string();
        }
    }
    if let Some(d) = code.strip_prefix("Digit") {
        return d.to_string();
    }
    match code {
        "Space" => " ".into(),
        "ShiftLeft" | "ShiftRight" => "Shift".into(),
        "ControlLeft" | "ControlRight" => "Control".into(),
        "AltLeft" | "AltRight" => "Alt".into(),
        "Comma" => ",".into(),
        "Period" => ".".into(),
        "Slash" => "/".into(),
        "Semicolon" => ";".into(),
        "Quote" => "'".into(),
        "BracketLeft" => "[".into(),
        "BracketRight" => "]".into(),
        "Minus" => "-".into(),
        "Equal" => "=".into(),
        other => other.to_string(),
    }
}

/// DOM `KeyboardEvent.location` for a DOM `code`.
pub fn location_for_code(code: &str) -> u32 {
    if code.ends_with("Left") && !code.starts_with("Arrow") && code != "BracketLeft" {
        1
    } else if code.ends_with("Right") && !code.starts_with("Arrow") && code != "BracketRight" {
        2
    } else if code.starts_with("Numpad") {
        3
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numpad_digits_keep_their_location_and_logical_digit() {
        for digit in 0..=9 {
            let code = format!("Numpad{digit}");
            assert_eq!(key_for_code(&code), digit.to_string());
            assert_eq!(location_for_code(&code), 3);
        }
        assert_eq!(key_for_code("NumpadEnter"), "NumpadEnter");
        assert_eq!(location_for_code("Digit3"), 0);
        assert_eq!(key_for_code("ArrowLeft"), "ArrowLeft");
    }

    #[test]
    fn parses_taps_and_clicks() {
        let s = Script::parse("30 key Enter # go\n61 click 320 200\n").unwrap();
        assert_eq!(s.at(30), &[Input::KeyDown("Enter".into())]);
        assert_eq!(s.at(31), &[Input::KeyUp("Enter".into())]);
        assert_eq!(s.at(61).len(), 2);
        assert_eq!(s.at(62), &[Input::MouseUp(320.0, 200.0)]);
        assert_eq!(s.last_frame(), 62);
    }

    #[test]
    fn rejects_garbage() {
        assert!(Script::parse("x key Enter").is_err());
        assert!(Script::parse("3 fly").is_err());
    }
}
