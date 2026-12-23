//! Key chord representation, string parsing, and formatting.

use std::fmt;

use thiserror::Error;

/// Key modifier bitmask isolated from terminal backend types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct KeyModifiers(u8);

impl KeyModifiers {
    /// No modifiers held.
    pub const NONE: Self = Self(0);
    /// Shift modifier.
    pub const SHIFT: Self = Self(1 << 0);
    /// Control modifier.
    pub const CTRL: Self = Self(1 << 1);
    /// Alt / Option modifier.
    pub const ALT: Self = Self(1 << 2);
    /// Super / Command / Meta modifier.
    pub const SUPER: Self = Self(1 << 3);

    /// Returns `true` when no modifiers are set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` if all bits in `other` are present in `self`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns the union of `self` and `other`.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns the intersection of `self` and `other`.
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Returns `self` with `other` bits removed.
    #[must_use]
    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// Returns `true` if `CTRL`, `ALT`, or `SUPER` is held.
    #[must_use]
    pub const fn has_command_modifier(self) -> bool {
        (self.0 & (Self::CTRL.0 | Self::ALT.0 | Self::SUPER.0)) != 0
    }
}

/// Logical key codes normalized across terminal protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyCode {
    /// Unicode character key.
    Char(char),
    /// Enter / Return.
    Enter,
    /// Tab.
    Tab,
    /// Escape.
    Esc,
    /// Backspace.
    Backspace,
    /// Delete.
    Delete,
    /// Up arrow.
    Up,
    /// Down arrow.
    Down,
    /// Left arrow.
    Left,
    /// Right arrow.
    Right,
    /// Home.
    Home,
    /// End.
    End,
    /// Page Up.
    PageUp,
    /// Page Down.
    PageDown,
    /// Insert.
    Insert,
    /// Function key (`F1`..`F24`).
    F(u8),
}

/// A normalized key combination used for lookup and compilation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyChord {
    /// Primary key code.
    pub code: KeyCode,
    /// Modifier flags.
    pub modifiers: KeyModifiers,
}

/// Error returned when parsing a keybinding string fails.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ChordParseError {
    /// Binding string was empty or whitespace-only.
    #[error("empty key chord")]
    Empty,
    /// Unrecognized modifier token.
    #[error("unknown modifier `{0}`")]
    UnknownModifier(String),
    /// Unrecognized key name.
    #[error("unknown key `{0}`")]
    UnknownKey(String),
}

impl KeyChord {
    /// Constructs a new [`KeyChord`].
    #[must_use]
    pub const fn new(code: KeyCode, modifiers: KeyModifiers) -> Self {
        Self { code, modifiers }
    }

    /// Parses a keybinding expression such as `"ctrl+k"`, `"shift+tab"`, or `"ctrl+\\"`.
    ///
    /// # Errors
    ///
    /// Returns [`ChordParseError`] if the string is empty or contains an unknown
    /// modifier or key token.
    pub fn parse(spec: &str) -> Result<Self, ChordParseError> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err(ChordParseError::Empty);
        }

        let (modifier_part, key_token) = split_chord_tokens(trimmed)?;
        let mut modifiers = KeyModifiers::NONE;

        if let Some(mod_str) = modifier_part {
            for token in mod_str.split('+') {
                let parsed = parse_modifier(token.trim())?;
                modifiers = modifiers.union(parsed);
            }
        }

        let (code, extra_mod) = parse_key_token(key_token, modifiers)?;
        Ok(Self {
            code,
            modifiers: modifiers.union(extra_mod),
        })
    }
}

fn split_chord_tokens(trimmed: &str) -> Result<(Option<&str>, &str), ChordParseError> {
    if trimmed == "+" {
        return Ok((None, "+"));
    }
    if let Some(prefix) = trimmed.strip_suffix("++") {
        if prefix.is_empty() {
            return Err(ChordParseError::Empty);
        }
        return Ok((Some(prefix), "+"));
    }
    match trimmed.rsplit_once('+') {
        Some((mods, key)) => {
            if mods.trim().is_empty() || key.trim().is_empty() {
                return Err(ChordParseError::UnknownKey(trimmed.to_owned()));
            }
            Ok((Some(mods), key.trim()))
        }
        None => Ok((None, trimmed)),
    }
}

fn parse_modifier(token: &str) -> Result<KeyModifiers, ChordParseError> {
    if token.is_empty() {
        return Err(ChordParseError::UnknownModifier(String::new()));
    }
    match token.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Ok(KeyModifiers::CTRL),
        "alt" | "opt" | "option" | "meta" => Ok(KeyModifiers::ALT),
        "shift" => Ok(KeyModifiers::SHIFT),
        "super" | "cmd" | "win" => Ok(KeyModifiers::SUPER),
        _ => Err(ChordParseError::UnknownModifier(token.to_owned())),
    }
}

fn parse_key_token(
    token: &str,
    modifiers: KeyModifiers,
) -> Result<(KeyCode, KeyModifiers), ChordParseError> {
    if token.is_empty() {
        return Err(ChordParseError::Empty);
    }

    if let Some((code, extra)) = parse_named_key(&token.to_ascii_lowercase()) {
        return Ok((code, extra));
    }

    let mut chars = token.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        let normalized = if modifiers.has_command_modifier() && ch.is_ascii_uppercase() {
            ch.to_ascii_lowercase()
        } else {
            ch
        };
        return Ok((KeyCode::Char(normalized), KeyModifiers::NONE));
    }

    Err(ChordParseError::UnknownKey(token.to_owned()))
}

fn parse_named_key(lower: &str) -> Option<(KeyCode, KeyModifiers)> {
    let pair = match lower {
        "enter" | "return" | "cr" => (KeyCode::Enter, KeyModifiers::NONE),
        "tab" => (KeyCode::Tab, KeyModifiers::NONE),
        "backtab" => (KeyCode::Tab, KeyModifiers::SHIFT),
        "esc" | "escape" => (KeyCode::Esc, KeyModifiers::NONE),
        "backspace" | "bs" => (KeyCode::Backspace, KeyModifiers::NONE),
        "delete" | "del" => (KeyCode::Delete, KeyModifiers::NONE),
        "up" => (KeyCode::Up, KeyModifiers::NONE),
        "down" => (KeyCode::Down, KeyModifiers::NONE),
        "left" => (KeyCode::Left, KeyModifiers::NONE),
        "right" => (KeyCode::Right, KeyModifiers::NONE),
        "home" => (KeyCode::Home, KeyModifiers::NONE),
        "end" => (KeyCode::End, KeyModifiers::NONE),
        "pageup" | "pgup" | "page_up" => (KeyCode::PageUp, KeyModifiers::NONE),
        "pagedown" | "pgdn" | "page_down" => (KeyCode::PageDown, KeyModifiers::NONE),
        "insert" | "ins" => (KeyCode::Insert, KeyModifiers::NONE),
        "space" => (KeyCode::Char(' '), KeyModifiers::NONE),
        "plus" => (KeyCode::Char('+'), KeyModifiers::NONE),
        _ => return parse_function_key(lower).map(|n| (KeyCode::F(n), KeyModifiers::NONE)),
    };
    Some(pair)
}

fn parse_function_key(lower: &str) -> Option<u8> {
    let rest = lower.strip_prefix('f')?;
    let num: u8 = rest.parse().ok()?;
    (1..=24).contains(&num).then_some(num)
}

impl fmt::Display for KeyChord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.modifiers.contains(KeyModifiers::CTRL) {
            f.write_str("ctrl+")?;
        }
        if self.modifiers.contains(KeyModifiers::ALT) {
            f.write_str("alt+")?;
        }
        if self.modifiers.contains(KeyModifiers::SHIFT) {
            f.write_str("shift+")?;
        }
        if self.modifiers.contains(KeyModifiers::SUPER) {
            f.write_str("super+")?;
        }
        fmt_key_code(self.code, f)
    }
}

fn fmt_key_code(code: KeyCode, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match code {
        KeyCode::Char(' ') => f.write_str("space"),
        KeyCode::Char(c) => write!(f, "{c}"),
        KeyCode::Enter => f.write_str("enter"),
        KeyCode::Tab => f.write_str("tab"),
        KeyCode::Esc => f.write_str("esc"),
        KeyCode::Backspace => f.write_str("backspace"),
        KeyCode::Delete => f.write_str("delete"),
        KeyCode::Up => f.write_str("up"),
        KeyCode::Down => f.write_str("down"),
        KeyCode::Left => f.write_str("left"),
        KeyCode::Right => f.write_str("right"),
        KeyCode::Home => f.write_str("home"),
        KeyCode::End => f.write_str("end"),
        KeyCode::PageUp => f.write_str("pageup"),
        KeyCode::PageDown => f.write_str("pagedown"),
        KeyCode::Insert => f.write_str("insert"),
        KeyCode::F(n) => write!(f, "f{n}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chords_and_formats_roundtrip() {
        let cases = [
            ("ctrl+c", KeyCode::Char('c'), KeyModifiers::CTRL, "ctrl+c"),
            (
                "ctrl+\\",
                KeyCode::Char('\\'),
                KeyModifiers::CTRL,
                "ctrl+\\",
            ),
            ("alt+t", KeyCode::Char('t'), KeyModifiers::ALT, "alt+t"),
            ("shift+tab", KeyCode::Tab, KeyModifiers::SHIFT, "shift+tab"),
            ("backtab", KeyCode::Tab, KeyModifiers::SHIFT, "shift+tab"),
            ("alt+enter", KeyCode::Enter, KeyModifiers::ALT, "alt+enter"),
            ("space", KeyCode::Char(' '), KeyModifiers::NONE, "space"),
            ("ctrl++", KeyCode::Char('+'), KeyModifiers::CTRL, "ctrl++"),
            ("f12", KeyCode::F(12), KeyModifiers::NONE, "f12"),
        ];

        for (raw, code, modifiers, display) in cases {
            let parsed = KeyChord::parse(raw);
            assert_eq!(parsed, Ok(KeyChord::new(code, modifiers)), "raw={raw}");
            if let Ok(chord) = parsed {
                assert_eq!(chord.to_string(), display);
            }
        }
    }

    #[test]
    fn rejects_invalid_chords() {
        assert_eq!(KeyChord::parse(""), Err(ChordParseError::Empty));
        assert!(matches!(
            KeyChord::parse("ctlr+k"),
            Err(ChordParseError::UnknownModifier(_))
        ));
        assert!(matches!(
            KeyChord::parse("ctrl+unknownkey"),
            Err(ChordParseError::UnknownKey(_))
        ));
    }
}
