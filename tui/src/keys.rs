use std::collections::HashMap;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use mannd::error::ManndError;

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum KeyAction {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Escape,
    Backspace,
    Char(char),
    Paste(String),
    None,
}

impl KeyAction {
    fn from_name(name: &str) -> Result<Self, ManndError> {
        match name {
            "up" => Ok(Self::Up),
            "down" => Ok(Self::Down),
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "enter" => Ok(Self::Enter),
            "bs" | "backspace" => Ok(Self::Backspace),
            "esc" | "escape" => Ok(Self::Escape),
            _ => Err(ManndError::InvalidPropertyFormat(format!(
                "unknown keybind action: '{name}'"
            ))),
        }
    }
}

#[derive(Debug, Default)]
pub struct Keymap {
    bindings: HashMap<(KeyCode, KeyModifiers), KeyAction>,
}

impl Keymap {
    pub fn from_config<S: std::hash::BuildHasher>(
        raw: &HashMap<String, String, S>,
    ) -> Result<Self, ManndError> {
        let mut bindings = HashMap::with_capacity(raw.len());
        for (key, action_name) in raw {
            let parsed = parse_key(key)?;
            let action = KeyAction::from_name(action_name)?;
            bindings.insert(parsed, action);
        }
        Ok(Self { bindings })
    }

    pub fn resolve(&self, key: KeyEvent) -> KeyAction {
        if key.kind != KeyEventKind::Press {
            return KeyAction::None;
        }
        if let Some(action) = self.bindings.get(&(key.code, key.modifiers)) {
            return action.clone();
        }
        if let KeyCode::Char(c) = key.code
            && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
        {
            return KeyAction::Char(c);
        }
        KeyAction::None
    }
}

// Follows https://vimhelp.org/intro.txt.html#key-notation for bracketed keys.
fn parse_key(key: &str) -> Result<(KeyCode, KeyModifiers), ManndError> {
    let Some(mut rest) = key.strip_prefix('<').and_then(|k| k.strip_suffix('>')) else {
        return Err(ManndError::InputKey);
    };

    let mut modifiers = KeyModifiers::NONE;
    while let Some((prefix, tail)) = rest.split_once('-') {
        let flag = match prefix {
            "S" => KeyModifiers::SHIFT,
            "C" => KeyModifiers::CONTROL,
            "M" => KeyModifiers::META,
            "A" => KeyModifiers::ALT,
            "D" => KeyModifiers::SUPER,
            _ => break,
        };
        if tail.is_empty() {
            return Err(ManndError::InputKey);
        }
        modifiers.insert(flag);
        rest = tail;
    }

    let mut chars = rest.chars();
    let code = if let (Some(c), None) = (chars.next(), chars.next()) {
        KeyCode::Char(c)
    } else {
        match rest {
            "Up" => KeyCode::Up,
            "Down" => KeyCode::Down,
            "Left" => KeyCode::Left,
            "Right" => KeyCode::Right,
            "Home" => KeyCode::Home,
            "Insert" => KeyCode::Insert,
            "End" => KeyCode::End,
            "PageUp" => KeyCode::PageUp,
            "PageDown" => KeyCode::PageDown,
            "Del" => KeyCode::Delete,
            "Tab" => KeyCode::Tab,
            "Return" | "CR" | "Enter" => KeyCode::Enter,
            "BS" => KeyCode::Backspace,
            "Esc" => KeyCode::Esc,
            _ => match rest.strip_prefix('F').and_then(|n| n.parse::<u8>().ok()) {
                Some(n @ 1..=12) => KeyCode::F(n),
                _ => return Err(ManndError::InputKey),
            },
        }
    };

    Ok((code, modifiers))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEventState;

    #[test]
    fn keys_outside_angle_brackets_are_rejected() {
        for key in [
            "", "<>", "<", "a", "Up", "<Up", "é", "<C->", "<X-a>", "<F0>", "<F13>",
        ] {
            assert!(
                matches!(parse_key(key), Err(ManndError::InputKey)),
                "{key:?}"
            );
        }
    }

    #[test]
    fn bracketed_keys_are_parsed() {
        assert_eq!(
            parse_key("<BS>").unwrap(),
            (KeyCode::Backspace, KeyModifiers::NONE)
        );
        assert_eq!(
            parse_key("<C-q>").unwrap(),
            (KeyCode::Char('q'), KeyModifiers::CONTROL)
        );
        assert_eq!(
            parse_key("<->").unwrap(),
            (KeyCode::Char('-'), KeyModifiers::NONE)
        );
        assert_eq!(
            parse_key("<C-->").unwrap(),
            (KeyCode::Char('-'), KeyModifiers::CONTROL)
        );
        assert_eq!(
            parse_key("<é>").unwrap(),
            (KeyCode::Char('é'), KeyModifiers::NONE)
        );
        assert_eq!(
            parse_key("<F1>").unwrap(),
            (KeyCode::F(1), KeyModifiers::NONE)
        );
        assert_eq!(
            parse_key("<F12>").unwrap(),
            (KeyCode::F(12), KeyModifiers::NONE)
        );
    }

    #[test]
    fn unknown_action_is_an_error() {
        let map = HashMap::from([("<Up>".to_string(), "bogus".to_string())]);
        assert!(matches!(
            Keymap::from_config(&map),
            Err(ManndError::InvalidPropertyFormat(_))
        ));
    }

    #[test]
    fn resolve_filters_release_events_and_modified_char_fallbacks() {
        let map = HashMap::from([("<CR>".to_string(), "enter".to_string())]);
        let keymap = Keymap::from_config(&map).unwrap();

        let mut enter_with_caps = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        enter_with_caps.state = KeyEventState::CAPS_LOCK;
        assert_eq!(keymap.resolve(enter_with_caps), KeyAction::Enter);

        let release = KeyEvent::new_with_kind(
            KeyCode::Char('a'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        assert_eq!(keymap.resolve(release), KeyAction::None);

        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(keymap.resolve(ctrl_c), KeyAction::None);

        let shift_a = KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT);
        assert_eq!(keymap.resolve(shift_a), KeyAction::Char('A'));
    }
}
