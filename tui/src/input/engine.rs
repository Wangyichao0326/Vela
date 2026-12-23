//! Online input engine combining async terminal listening with deterministic translation.

use crate::config::InputConfig;
use crate::contracts::{InputContext, InputEvent};

use super::InputError;
use super::keymap::KeymapDiagnostic;
use super::listener::InputListener;
use super::translator::{InputTranslator, RawInput};

/// Runtime input subsystem controller held by the `app` main loop.
pub struct InputEngine {
    listener: InputListener,
    translator: InputTranslator,
}

impl InputEngine {
    /// Initializes terminal input protocols, builds the event stream, and compiles keymaps.
    ///
    /// # Errors
    ///
    /// Returns [`InputError`] if enabling terminal input protocols fails.
    pub fn start(config: InputConfig) -> Result<(Self, Vec<KeymapDiagnostic>), InputError> {
        let listener = InputListener::start(&config)?;
        let (translator, diagnostics) = InputTranslator::new(config);
        Ok((
            Self {
                listener,
                translator,
            },
            diagnostics,
        ))
    }

    /// Awaits the next raw terminal event without borrowing [`InputContext`].
    ///
    /// Returns `Ok(None)` when suspended, cancelled, or when stdin reaches EOF.
    ///
    /// # Errors
    ///
    /// Returns [`InputError::Io`] if reading from the terminal event stream fails.
    pub async fn next_raw(&mut self) -> Result<Option<RawInput>, InputError> {
        self.next_raw_in(false).await
    }

    /// Only the draft accepts the fallback for terminals that paste as keystrokes.
    pub(crate) async fn next_raw_in(
        &mut self,
        composing: bool,
    ) -> Result<Option<RawInput>, InputError> {
        self.listener.next_raw(composing).await
    }

    /// Synchronously translates a [`RawInput`] against the current [`InputContext`].
    #[must_use]
    pub fn translate(&mut self, raw: RawInput, ctx: &InputContext<'_>) -> Option<InputEvent> {
        self.translator.translate(raw, ctx)
    }

    pub(crate) fn clear_binding(&self, ctx: &InputContext<'_>) -> Option<&str> {
        self.translator.clear_binding(ctx)
    }

    /// Applies reloaded configuration to both terminal protocols and compiled keymaps.
    ///
    /// # Errors
    ///
    /// Returns [`InputError`] if updating terminal mouse/keyboard flags fails.
    pub fn apply_config(
        &mut self,
        config: InputConfig,
    ) -> Result<Vec<KeymapDiagnostic>, InputError> {
        self.listener.apply_config(&config)?;
        Ok(self.translator.apply_config(config))
    }

    /// Releases `EventStream`, disables input protocols, and clears transient gesture state
    /// before a foreground inline command or shutdown.
    ///
    /// # Errors
    ///
    /// Returns [`InputError`] if disabling terminal protocols fails.
    pub fn suspend(&mut self) -> Result<(), InputError> {
        self.translator.reset_transient_state();
        self.listener.suspend()
    }

    /// Re-enables input protocols and recreates `EventStream` after returning from a
    /// foreground inline command.
    ///
    /// # Errors
    ///
    /// Returns [`InputError`] if re-enabling terminal protocols fails.
    pub fn resume(&mut self) -> Result<(), InputError> {
        self.listener.resume(self.translator.config())
    }
}
