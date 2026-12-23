//! Physical input normalization and sanitization layer.

use crossterm::event::{
    Event as CrosstermEvent, KeyCode as CrosstermKeyCode, KeyEvent, KeyEventKind,
    KeyModifiers as CrosstermModifiers, MouseButton as CrosstermMouseButton,
    MouseEvent as CrosstermMouseEvent, MouseEventKind as CrosstermMouseEventKind,
};

use super::keymap::chord::{KeyCode, KeyModifiers};

/// Normalized physical input event produced by stage 2 of the input pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NormalizedInput {
    Key(NormalizedKey),
    Paste(String),
    Mouse(NormalizedMouse),
    Resize { cols: u16, rows: u16 },
    FocusGained,
    FocusLost,
}

/// Normalized keyboard input (release events already filtered out).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct NormalizedKey {
    pub code: KeyCode,
    pub modifiers: KeyModifiers,
    pub is_repeat: bool,
}

/// Normalized mouse button identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Normalized mouse event kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MouseEventKind {
    Down(MouseButton),
    Up(MouseButton),
    Drag(MouseButton),
    Moved,
    ScrollUp,
    ScrollDown,
    ScrollLeft,
    ScrollRight,
}

/// Normalized mouse event with terminal coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NormalizedMouse {
    pub kind: MouseEventKind,
    pub col: u16,
    pub row: u16,
    pub modifiers: KeyModifiers,
}

/// Converts and sanitizes a raw `crossterm::event::Event`.
///
/// Returns `None` for events that must be suppressed (such as `KeyEventKind::Release`,
/// unsupported modifier-only key events, or empty sanitized pastes).
#[must_use]
pub(crate) fn normalize_event(event: CrosstermEvent) -> Option<NormalizedInput> {
    match event {
        CrosstermEvent::Key(key) => normalize_key(key).map(NormalizedInput::Key),
        CrosstermEvent::Paste(text) => sanitize_paste(&text).map(NormalizedInput::Paste),
        CrosstermEvent::Mouse(mouse) => Some(NormalizedInput::Mouse(normalize_mouse(mouse))),
        CrosstermEvent::Resize(cols, rows) => Some(NormalizedInput::Resize { cols, rows }),
        CrosstermEvent::FocusGained => Some(NormalizedInput::FocusGained),
        CrosstermEvent::FocusLost => Some(NormalizedInput::FocusLost),
    }
}

fn normalize_key(key: KeyEvent) -> Option<NormalizedKey> {
    if key.kind == KeyEventKind::Release {
        return None;
    }

    let is_repeat = key.kind == KeyEventKind::Repeat;
    let mut modifiers = map_modifiers(key.modifiers);

    let code = match key.code {
        CrosstermKeyCode::BackTab => {
            modifiers = modifiers.union(KeyModifiers::SHIFT);
            KeyCode::Tab
        }
        CrosstermKeyCode::Char(ch) => {
            if ch == '\0' {
                return None;
            }
            let normalized_ch = if modifiers.has_command_modifier() && ch.is_ascii_uppercase() {
                ch.to_ascii_lowercase()
            } else {
                ch
            };
            KeyCode::Char(normalized_ch)
        }
        CrosstermKeyCode::Enter => KeyCode::Enter,
        CrosstermKeyCode::Tab => KeyCode::Tab,
        CrosstermKeyCode::Esc => KeyCode::Esc,
        CrosstermKeyCode::Backspace => KeyCode::Backspace,
        CrosstermKeyCode::Delete => KeyCode::Delete,
        CrosstermKeyCode::Up => KeyCode::Up,
        CrosstermKeyCode::Down => KeyCode::Down,
        CrosstermKeyCode::Left => KeyCode::Left,
        CrosstermKeyCode::Right => KeyCode::Right,
        CrosstermKeyCode::Home => KeyCode::Home,
        CrosstermKeyCode::End => KeyCode::End,
        CrosstermKeyCode::PageUp => KeyCode::PageUp,
        CrosstermKeyCode::PageDown => KeyCode::PageDown,
        CrosstermKeyCode::Insert => KeyCode::Insert,
        CrosstermKeyCode::F(n) => KeyCode::F(n),
        _ => return None,
    };

    Some(NormalizedKey {
        code,
        modifiers,
        is_repeat,
    })
}

fn normalize_mouse(mouse: CrosstermMouseEvent) -> NormalizedMouse {
    let kind = match mouse.kind {
        CrosstermMouseEventKind::Down(btn) => MouseEventKind::Down(map_button(btn)),
        CrosstermMouseEventKind::Up(btn) => MouseEventKind::Up(map_button(btn)),
        CrosstermMouseEventKind::Drag(btn) => MouseEventKind::Drag(map_button(btn)),
        CrosstermMouseEventKind::Moved => MouseEventKind::Moved,
        CrosstermMouseEventKind::ScrollUp => MouseEventKind::ScrollUp,
        CrosstermMouseEventKind::ScrollDown => MouseEventKind::ScrollDown,
        CrosstermMouseEventKind::ScrollLeft => MouseEventKind::ScrollLeft,
        CrosstermMouseEventKind::ScrollRight => MouseEventKind::ScrollRight,
    };
    NormalizedMouse {
        kind,
        col: mouse.column,
        row: mouse.row,
        modifiers: map_modifiers(mouse.modifiers),
    }
}

const fn map_button(button: CrosstermMouseButton) -> MouseButton {
    match button {
        CrosstermMouseButton::Left => MouseButton::Left,
        CrosstermMouseButton::Right => MouseButton::Right,
        CrosstermMouseButton::Middle => MouseButton::Middle,
    }
}

const fn map_modifiers(mods: CrosstermModifiers) -> KeyModifiers {
    let mut out = KeyModifiers::NONE;
    if mods.contains(CrosstermModifiers::SHIFT) {
        out = out.union(KeyModifiers::SHIFT);
    }
    if mods.contains(CrosstermModifiers::CONTROL) {
        out = out.union(KeyModifiers::CTRL);
    }
    if mods.contains(CrosstermModifiers::ALT) {
        out = out.union(KeyModifiers::ALT);
    }
    if mods.intersects(CrosstermModifiers::SUPER.union(CrosstermModifiers::HYPER)) {
        out = out.union(KeyModifiers::SUPER);
    }
    out
}

/// Normalizes CRLF/CR to LF and strips unsafe control characters (preserving `\n` and `\t`).
#[must_use]
pub(crate) fn sanitize_paste(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                out.push('\n');
            }
            '\n' | '\t' => out.push(ch),
            c if !c.is_control() => out.push(c),
            _ => {}
        }
    }

    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use crossterm::event::{
        Event as CrosstermEvent, KeyCode as CrosstermKeyCode, KeyEvent, KeyEventKind,
        KeyEventState, KeyModifiers as CrosstermModifiers,
    };

    use super::*;

    fn ct_key(
        code: CrosstermKeyCode,
        modifiers: CrosstermModifiers,
        kind: KeyEventKind,
    ) -> CrosstermEvent {
        CrosstermEvent::Key(KeyEvent {
            code,
            modifiers,
            kind,
            state: KeyEventState::NONE,
        })
    }

    #[test]
    fn filters_release_and_keeps_press_and_repeat() {
        assert!(
            normalize_event(ct_key(
                CrosstermKeyCode::Char('a'),
                CrosstermModifiers::NONE,
                KeyEventKind::Release,
            ))
            .is_none()
        );

        assert_eq!(
            normalize_event(ct_key(
                CrosstermKeyCode::Char('a'),
                CrosstermModifiers::NONE,
                KeyEventKind::Press,
            )),
            Some(NormalizedInput::Key(NormalizedKey {
                code: KeyCode::Char('a'),
                modifiers: KeyModifiers::NONE,
                is_repeat: false,
            }))
        );

        assert_eq!(
            normalize_event(ct_key(
                CrosstermKeyCode::Char('a'),
                CrosstermModifiers::NONE,
                KeyEventKind::Repeat,
            )),
            Some(NormalizedInput::Key(NormalizedKey {
                code: KeyCode::Char('a'),
                modifiers: KeyModifiers::NONE,
                is_repeat: true,
            }))
        );
    }

    #[test]
    fn normalizes_backtab_and_ctrl_uppercase() {
        assert_eq!(
            normalize_event(ct_key(
                CrosstermKeyCode::BackTab,
                CrosstermModifiers::NONE,
                KeyEventKind::Press,
            )),
            Some(NormalizedInput::Key(NormalizedKey {
                code: KeyCode::Tab,
                modifiers: KeyModifiers::SHIFT,
                is_repeat: false,
            }))
        );

        assert_eq!(
            normalize_event(ct_key(
                CrosstermKeyCode::Char('C'),
                CrosstermModifiers::CONTROL,
                KeyEventKind::Press,
            )),
            Some(NormalizedInput::Key(NormalizedKey {
                code: KeyCode::Char('c'),
                modifiers: KeyModifiers::CTRL,
                is_repeat: false,
            }))
        );
    }

    #[test]
    fn sanitizes_paste_newlines_and_control_chars() {
        let raw = "line1\r\nline2\rline3\t\x00\x1b[31m\x07";
        assert_eq!(
            normalize_event(CrosstermEvent::Paste(raw.to_owned())),
            Some(NormalizedInput::Paste(
                "line1\nline2\nline3\t[31m".to_owned()
            ))
        );

        assert!(normalize_event(CrosstermEvent::Paste("\x00\x07".to_owned())).is_none());
    }
}
