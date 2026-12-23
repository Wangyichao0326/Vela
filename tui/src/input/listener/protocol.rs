//! Idempotent terminal input protocol management (Mouse, Bracketed Paste, Kitty keyboard).

use std::io::{self, Write};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::queue;
use crossterm::terminal::supports_keyboard_enhancement;
use tracing::debug;

use crate::config::{InputConfig, KittyProtocolMode};

use super::InputError;

/// Manages terminal input protocol toggles idempotently across startup, `/reload`, and `suspend`.
#[derive(Debug, Default)]
pub(crate) struct ProtocolController {
    mouse_capture_active: bool,
    bracketed_paste_active: bool,
    kitty_enhancement_active: bool,
}

impl ProtocolController {
    /// Enables configured protocols (bracketed paste, optional mouse capture & Kitty flags).
    pub(crate) fn activate(&mut self, config: &InputConfig) -> Result<(), InputError> {
        let mut stdout = io::stdout();

        if !self.bracketed_paste_active {
            queue!(stdout, EnableBracketedPaste)?;
            self.bracketed_paste_active = true;
        }

        self.sync_mouse_capture(&mut stdout, config.mouse_enabled)?;
        self.sync_kitty_protocol(&mut stdout, config.kitty_keyboard_protocol)?;
        stdout.flush()?;
        Ok(())
    }

    /// Applies updated config (such as `/reload` toggling `mouse_enabled`).
    pub(crate) fn apply_config(&mut self, config: &InputConfig) -> Result<(), InputError> {
        let mut stdout = io::stdout();
        self.sync_mouse_capture(&mut stdout, config.mouse_enabled)?;
        self.sync_kitty_protocol(&mut stdout, config.kitty_keyboard_protocol)?;
        stdout.flush()?;
        Ok(())
    }

    /// Idempotently disables all active input protocols before a terminal handoff or exit.
    pub(crate) fn deactivate(&mut self) -> Result<(), InputError> {
        let mut stdout = io::stdout();
        let mut changed = false;

        if self.mouse_capture_active {
            queue!(stdout, DisableMouseCapture)?;
            self.mouse_capture_active = false;
            changed = true;
        }

        if self.bracketed_paste_active {
            queue!(stdout, DisableBracketedPaste)?;
            self.bracketed_paste_active = false;
            changed = true;
        }

        if self.kitty_enhancement_active {
            queue!(stdout, PopKeyboardEnhancementFlags)?;
            self.kitty_enhancement_active = false;
            changed = true;
        }

        if changed {
            stdout.flush()?;
        }
        Ok(())
    }

    fn sync_mouse_capture(
        &mut self,
        stdout: &mut impl Write,
        enabled: bool,
    ) -> Result<(), InputError> {
        match (enabled, self.mouse_capture_active) {
            (true, false) => {
                queue!(stdout, EnableMouseCapture)?;
                self.mouse_capture_active = true;
            }
            (false, true) => {
                queue!(stdout, DisableMouseCapture)?;
                self.mouse_capture_active = false;
            }
            _ => {}
        }
        Ok(())
    }

    fn sync_kitty_protocol(
        &mut self,
        stdout: &mut impl Write,
        mode: KittyProtocolMode,
    ) -> Result<(), InputError> {
        let should_enable = match mode {
            KittyProtocolMode::Auto => probe_kitty_support(),
            KittyProtocolMode::Enable => true,
            KittyProtocolMode::Disable => false,
        };

        match (should_enable, self.kitty_enhancement_active) {
            (true, false) => {
                queue!(
                    stdout,
                    PushKeyboardEnhancementFlags(
                        KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    )
                )?;
                self.kitty_enhancement_active = true;
            }
            (false, true) => {
                queue!(stdout, PopKeyboardEnhancementFlags)?;
                self.kitty_enhancement_active = false;
            }
            _ => {}
        }
        Ok(())
    }
}

fn probe_kitty_support() -> bool {
    match supports_keyboard_enhancement() {
        Ok(supported) => supported,
        Err(err) => {
            debug!(error = %err, "kitty keyboard enhancement probe failed; falling back");
            false
        }
    }
}
