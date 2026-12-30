//! Offline deterministic input translator (zero terminal/async IO).

use std::time::Instant;

use crossterm::event::{
    Event as CrosstermEvent, KeyCode as CrosstermKeyCode, KeyEvent, KeyEventKind, KeyEventState,
    KeyModifiers as CrosstermModifiers, MouseButton as CrosstermMouseButton,
    MouseEvent as CrosstermMouseEvent, MouseEventKind as CrosstermMouseEventKind,
};

use crate::config::InputConfig;
use crate::contracts::{ComposerEvent, InputContext, InputEvent, SystemEvent};

use super::keymap::chord::{KeyCode, KeyModifiers};
use super::keymap::{KeyChord, defaults::DEFAULT_COMPOSER_CLEAR};
use super::keymap::{KeymapDiagnostic, KeymapRouter};
use super::mouse::MouseTranslator;
use super::normalize::{MouseButton, NormalizedInput, normalize_event};

/// Opaque raw terminal event returned by [`super::InputEngine::next_raw`] or constructed in tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawInput {
    inner: CrosstermEvent,
}

impl RawInput {
    pub(crate) const fn from_crossterm(event: CrosstermEvent) -> Self {
        Self { inner: event }
    }

    /// Creates a key-press raw event (for offline unit and integration tests).
    #[must_use]
    pub fn key_press(code: KeyCode, modifiers: KeyModifiers) -> Self {
        Self::key_with_kind(code, modifiers, KeyEventKind::Press)
    }

    /// Creates a key-repeat raw event (for offline unit and integration tests).
    #[must_use]
    pub fn key_repeat(code: KeyCode, modifiers: KeyModifiers) -> Self {
        Self::key_with_kind(code, modifiers, KeyEventKind::Repeat)
    }

    /// Creates a key-release raw event (for verifying release filtering).
    #[must_use]
    pub fn key_release(code: KeyCode, modifiers: KeyModifiers) -> Self {
        Self::key_with_kind(code, modifiers, KeyEventKind::Release)
    }

    /// Creates a bracketed-paste raw event.
    #[must_use]
    pub fn paste(text: impl Into<String>) -> Self {
        Self {
            inner: CrosstermEvent::Paste(text.into()),
        }
    }

    /// Creates a terminal resize raw event.
    #[must_use]
    pub const fn resize(cols: u16, rows: u16) -> Self {
        Self {
            inner: CrosstermEvent::Resize(cols, rows),
        }
    }

    /// Creates a focus-gained raw event.
    #[must_use]
    pub const fn focus_gained() -> Self {
        Self {
            inner: CrosstermEvent::FocusGained,
        }
    }

    /// Creates a focus-lost raw event.
    #[must_use]
    pub const fn focus_lost() -> Self {
        Self {
            inner: CrosstermEvent::FocusLost,
        }
    }

    /// Creates a left mouse-down raw event.
    #[must_use]
    pub const fn mouse_left_down(col: u16, row: u16) -> Self {
        Self::mouse(
            CrosstermMouseEventKind::Down(CrosstermMouseButton::Left),
            col,
            row,
        )
    }

    /// Creates a modified mouse-down event for testing terminal gestures.
    #[must_use]
    pub fn modified_left_down(col: u16, row: u16, modifiers: KeyModifiers) -> Self {
        let mut raw = Self::mouse_left_down(col, row);
        if let CrosstermEvent::Mouse(event) = &mut raw.inner {
            event.modifiers = to_crossterm_modifiers(modifiers);
        }
        raw
    }

    /// Creates a left mouse-up raw event.
    #[must_use]
    pub const fn mouse_left_up(col: u16, row: u16) -> Self {
        Self::mouse(
            CrosstermMouseEventKind::Up(CrosstermMouseButton::Left),
            col,
            row,
        )
    }

    /// Creates a left mouse-drag raw event.
    #[must_use]
    pub const fn mouse_left_drag(col: u16, row: u16) -> Self {
        Self::mouse(
            CrosstermMouseEventKind::Drag(CrosstermMouseButton::Left),
            col,
            row,
        )
    }

    /// Creates a raw pointer motion event with no button held down.
    #[must_use]
    pub const fn mouse_move(col: u16, row: u16) -> Self {
        Self::mouse(CrosstermMouseEventKind::Moved, col, row)
    }

    /// Creates a mouse-wheel up raw event.
    #[must_use]
    pub const fn wheel_up(col: u16, row: u16) -> Self {
        Self::mouse(CrosstermMouseEventKind::ScrollUp, col, row)
    }

    /// Creates a mouse-wheel down raw event.
    #[must_use]
    pub const fn wheel_down(col: u16, row: u16) -> Self {
        Self::mouse(CrosstermMouseEventKind::ScrollDown, col, row)
    }

    const fn mouse(kind: CrosstermMouseEventKind, col: u16, row: u16) -> Self {
        Self {
            inner: CrosstermEvent::Mouse(CrosstermMouseEvent {
                kind,
                column: col,
                row,
                modifiers: CrosstermModifiers::NONE,
            }),
        }
    }

    fn key_with_kind(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> Self {
        let ct_code = to_crossterm_key_code(code);
        let ct_mods = to_crossterm_modifiers(modifiers);
        Self {
            inner: CrosstermEvent::Key(KeyEvent {
                code: ct_code,
                modifiers: ct_mods,
                kind,
                state: KeyEventState::NONE,
            }),
        }
    }
}

#[cfg(unix)]
pub(crate) enum PasswordInput {
    Insert(char),
    Paste(zeroize::Zeroizing<String>),
    Backspace,
    Clear,
    Submit,
    Cancel,
    System(SystemEvent),
}

#[cfg(unix)]
impl RawInput {
    pub(crate) fn into_password_input(self) -> Option<PasswordInput> {
        if let CrosstermEvent::Paste(text) = self.inner {
            return Some(PasswordInput::Paste(zeroize::Zeroizing::new(text)));
        }
        match normalize_event(self.inner)? {
            NormalizedInput::Resize { cols, rows } => {
                Some(PasswordInput::System(SystemEvent::Resize { cols, rows }))
            }
            NormalizedInput::FocusGained => Some(PasswordInput::System(SystemEvent::FocusGained)),
            NormalizedInput::FocusLost => Some(PasswordInput::System(SystemEvent::FocusLost)),
            NormalizedInput::Key(key) if key.modifiers == KeyModifiers::CTRL => match key.code {
                KeyCode::Char('c') => Some(PasswordInput::Cancel),
                KeyCode::Char('u') => Some(PasswordInput::Clear),
                _ => None,
            },
            NormalizedInput::Key(key) if !key.modifiers.has_command_modifier() => match key.code {
                KeyCode::Char(ch) => Some(PasswordInput::Insert(ch)),
                KeyCode::Backspace => Some(PasswordInput::Backspace),
                KeyCode::Enter => Some(PasswordInput::Submit),
                KeyCode::Esc => Some(PasswordInput::Cancel),
                _ => None,
            },
            _ => None,
        }
    }
}

const fn to_crossterm_key_code(code: KeyCode) -> CrosstermKeyCode {
    match code {
        KeyCode::Char(c) => CrosstermKeyCode::Char(c),
        KeyCode::Enter => CrosstermKeyCode::Enter,
        KeyCode::Tab => CrosstermKeyCode::Tab,
        KeyCode::Esc => CrosstermKeyCode::Esc,
        KeyCode::Backspace => CrosstermKeyCode::Backspace,
        KeyCode::Delete => CrosstermKeyCode::Delete,
        KeyCode::Up => CrosstermKeyCode::Up,
        KeyCode::Down => CrosstermKeyCode::Down,
        KeyCode::Left => CrosstermKeyCode::Left,
        KeyCode::Right => CrosstermKeyCode::Right,
        KeyCode::Home => CrosstermKeyCode::Home,
        KeyCode::End => CrosstermKeyCode::End,
        KeyCode::PageUp => CrosstermKeyCode::PageUp,
        KeyCode::PageDown => CrosstermKeyCode::PageDown,
        KeyCode::Insert => CrosstermKeyCode::Insert,
        KeyCode::F(n) => CrosstermKeyCode::F(n),
    }
}

const fn to_crossterm_modifiers(modifiers: KeyModifiers) -> CrosstermModifiers {
    let mut out = CrosstermModifiers::NONE;
    if modifiers.contains(KeyModifiers::SHIFT) {
        out = out.union(CrosstermModifiers::SHIFT);
    }
    if modifiers.contains(KeyModifiers::CTRL) {
        out = out.union(CrosstermModifiers::CONTROL);
    }
    if modifiers.contains(KeyModifiers::ALT) {
        out = out.union(CrosstermModifiers::ALT);
    }
    if modifiers.contains(KeyModifiers::SUPER) {
        out = out.union(CrosstermModifiers::SUPER);
    }
    out
}

/// Pure-memory translator turning raw terminal events into semantic [`InputEvent`]s.
#[derive(Debug, Clone)]
pub struct InputTranslator {
    keymap: KeymapRouter,
    config: InputConfig,
    mouse: MouseTranslator,
}

impl InputTranslator {
    /// Builds a new [`InputTranslator`] and compiles `[input.keymap]`.
    #[must_use]
    pub fn new(config: InputConfig) -> (Self, Vec<KeymapDiagnostic>) {
        let (keymap, diagnostics) = KeymapRouter::compile(&config.keymap);
        let translator = Self {
            keymap,
            config,
            mouse: MouseTranslator::default(),
        };
        (translator, diagnostics)
    }

    /// Applies updated configuration (used by `/reload`).
    pub fn apply_config(&mut self, config: InputConfig) -> Vec<KeymapDiagnostic> {
        self.reset_transient_state();
        let diagnostics = self.keymap.recompile(&config.keymap);
        self.config = config;
        diagnostics
    }

    /// Returns the currently active [`InputConfig`].
    #[must_use]
    pub const fn config(&self) -> &InputConfig {
        &self.config
    }

    /// Resolve the label with the same priority and conflicts as a real key press.
    #[must_use]
    pub fn clear_binding(&self, ctx: &InputContext<'_>) -> Option<&str> {
        if ctx.composer_empty || !ctx.accepts_composer_paste() {
            return None;
        }
        let configured = self.config.keymap.composer.clear.as_deref();
        let keys = configured.into_iter().flatten().map(|s| s.trim());
        keys.chain(DEFAULT_COMPOSER_CLEAR.iter().copied())
            .find(|key| {
                let Ok(chord) = KeyChord::parse(key) else {
                    return false;
                };
                let press = super::normalize::NormalizedKey {
                    code: chord.code,
                    modifiers: chord.modifiers,
                    is_repeat: false,
                };
                self.keymap.route(press, ctx) == Some(InputEvent::Composer(ComposerEvent::Clear))
            })
    }

    /// Clears transient physical gesture state (double-click timer and drag origin).
    pub fn reset_transient_state(&mut self) {
        self.mouse.reset();
    }

    /// Translates a [`RawInput`] event using the current wall-clock time.
    #[must_use]
    pub fn translate(&mut self, raw: RawInput, ctx: &InputContext<'_>) -> Option<InputEvent> {
        self.translate_at(raw, ctx, Instant::now())
    }

    /// Deterministic translation entry point with explicit timestamp injection for tests.
    #[must_use]
    pub fn translate_at(
        &mut self,
        raw: RawInput,
        ctx: &InputContext<'_>,
        now: Instant,
    ) -> Option<InputEvent> {
        let normalized = normalize_event(raw.inner)?;
        self.translate_normalized(normalized, ctx, now)
    }

    fn translate_normalized(
        &mut self,
        normalized: NormalizedInput,
        ctx: &InputContext<'_>,
        now: Instant,
    ) -> Option<InputEvent> {
        match normalized {
            NormalizedInput::Resize { cols, rows } => {
                Some(InputEvent::System(SystemEvent::Resize { cols, rows }))
            }
            NormalizedInput::FocusGained => Some(InputEvent::System(SystemEvent::FocusGained)),
            NormalizedInput::FocusLost => {
                self.mouse.reset();
                Some(InputEvent::System(SystemEvent::FocusLost))
            }
            NormalizedInput::Paste(text) => {
                self.mouse.reset();
                route_paste(text, ctx)
            }
            NormalizedInput::Key(key) => {
                let event = self.keymap.route(key, ctx)?;
                if !matches!(
                    event,
                    InputEvent::Timeline(_)
                        | InputEvent::Global(
                            crate::contracts::GlobalEvent::ToggleSidebar
                                | crate::contracts::GlobalEvent::RedrawScreen
                        )
                ) {
                    self.mouse.reset();
                }
                Some(event)
            }
            NormalizedInput::Mouse(mouse) => {
                let _ = MouseButton::Left;
                self.mouse.translate(mouse, ctx, &self.config, now)
            }
        }
    }

    #[cfg(test)]
    pub(crate) const fn drag_origin(&self) -> Option<(u16, u16)> {
        self.mouse.drag_origin()
    }
}

fn route_paste(text: String, ctx: &InputContext<'_>) -> Option<InputEvent> {
    if matches!(
        ctx.active_overlay,
        crate::contracts::OverlayKind::ModelPicker | crate::contracts::OverlayKind::ModelManager
    ) {
        return Some(InputEvent::Overlay(crate::contracts::OverlayEvent::Paste(
            vela_protocol::SecretString::new(text),
        )));
    }
    ctx.accepts_composer_paste()
        .then_some(InputEvent::Composer(ComposerEvent::Paste(text)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ComposerKeymapConfig;
    use crate::contracts::{
        ActivityContext, ApprovalContext, FocusArea, HitMap, HitTarget, OverlayKind, RectArea,
        SceneMode,
    };

    #[test]
    fn tracks_and_resets_drag_and_supports_hot_reload() {
        let mut hit_map = HitMap::new();
        hit_map.push(RectArea::new(0, 0, 40, 10), HitTarget::TimelineArea);

        let ctx = InputContext {
            scene: SceneMode::Workspace,
            sidebar_open: false,
            focus: FocusArea::Composer,
            active_overlay: OverlayKind::None,
            approval: ApprovalContext::None,
            activity: ActivityContext::Idle {
                queue_paused: false,
            },
            completion: None,
            composer_empty: true,
            has_selection: false,
            shell_stdin_active: false,
            hit_map: &hit_map,
        };

        let (mut translator, diagnostics) = InputTranslator::new(InputConfig::default());
        assert_eq!(diagnostics.len(), 0);

        let _ = translator.translate(RawInput::mouse_left_down(4, 3), &ctx);
        let _ = translator.translate(RawInput::mouse_left_drag(8, 5), &ctx);
        assert_eq!(translator.drag_origin(), Some((4, 3)));
        let _ = translator.translate(RawInput::mouse_left_up(8, 5), &ctx);
        assert_eq!(translator.drag_origin(), None);

        let mut updated = InputConfig {
            mouse_enabled: false,
            ..InputConfig::default()
        };
        updated.keymap.composer = ComposerKeymapConfig {
            submit: Some(vec!["ctrl+enter".to_owned()]),
            ..ComposerKeymapConfig::default()
        };
        let reload_diags = translator.apply_config(updated);
        assert_eq!(reload_diags.len(), 0);

        // Mouse disabled after reload.
        assert_eq!(translator.translate(RawInput::wheel_up(5, 5), &ctx), None);
        // Submit rebound to Ctrl+Enter.
        assert_eq!(
            translator.translate(
                RawInput::key_press(KeyCode::Enter, KeyModifiers::CTRL),
                &ctx,
            ),
            Some(InputEvent::Composer(ComposerEvent::Submit))
        );
    }
}
