//! Terminal input capture, normalization, keymap routing, and mouse translation.
//!
//! External callers interact solely with this facade (`InputEngine`, `InputTranslator`,
//! `RawInput`, `InputError`, `KeymapDiagnostic`), consuming/producing types from `contracts`
//! and `config`.

mod engine;
mod keymap;
pub(crate) mod listener;
mod mouse;
pub(crate) mod normalize;
mod translator;

use thiserror::Error;

pub use engine::InputEngine;
pub use keymap::{ChordParseError, KeyChord, KeyCode, KeyModifiers, KeymapDiagnostic, KeymapScope};
#[cfg(unix)]
pub(crate) use translator::PasswordInput;
pub use translator::{InputTranslator, RawInput};

/// Error produced by terminal input IO or protocol control.
#[derive(Debug, Error)]
pub enum InputError {
    /// Underlying terminal IO failure.
    #[error("terminal input io failed: {0}")]
    Io(#[from] std::io::Error),
}
