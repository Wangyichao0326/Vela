//! Key chord parsing, configuration compilation, and priority-ordered key routing.

pub(crate) mod chord;
pub(crate) mod compiler;
pub(crate) mod defaults;
pub(crate) mod route;
pub(crate) mod specs;

pub use chord::{ChordParseError, KeyChord, KeyCode, KeyModifiers};
pub use compiler::KeymapDiagnostic;
pub use defaults::KeymapScope;

use crate::config::KeymapConfig;
use crate::contracts::{InputContext, InputEvent};
use crate::input::normalize::NormalizedKey;

use self::compiler::CompiledKeymap;

/// Pure-memory keymap router backed by a compiled keymap table.
#[derive(Debug, Clone)]
pub(crate) struct KeymapRouter {
    compiled: CompiledKeymap,
}

impl KeymapRouter {
    pub(crate) fn compile(config: &KeymapConfig) -> (Self, Vec<KeymapDiagnostic>) {
        let (compiled, diagnostics) = CompiledKeymap::compile(config);
        (Self { compiled }, diagnostics)
    }

    pub(crate) fn recompile(&mut self, config: &KeymapConfig) -> Vec<KeymapDiagnostic> {
        let (compiled, diagnostics) = CompiledKeymap::compile(config);
        self.compiled = compiled;
        diagnostics
    }

    #[must_use]
    pub(crate) fn route(&self, key: NormalizedKey, ctx: &InputContext<'_>) -> Option<InputEvent> {
        route::route_key(&self.compiled, key, ctx)
    }
}
