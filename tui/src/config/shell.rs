//! `[shell]` configuration model for `tui.toml`.

use serde::{Deserialize, Serialize};

/// Default bounded line retention per in-memory `ShellCard`.
pub const DEFAULT_SHELL_CARD_MAX_LINES: usize = 1000;

/// Top-level `[shell]` configuration section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellConfig {
    /// Maximum lines retained per in-memory inline `ShellCard`.
    pub shell_card_max_lines: usize,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            shell_card_max_lines: DEFAULT_SHELL_CARD_MAX_LINES,
        }
    }
}
