//! The only mode-specific thresholds for automatic execution.
use vela_protocol::PolicyMode;

use super::risk::Level;

pub(super) fn automatic(mode: PolicyMode, level: Level) -> bool {
    level
        <= match mode {
            PolicyMode::Interactive => Level::SafeRead,
            PolicyMode::WorkspaceAuto => Level::Development,
            PolicyMode::FullAuto => Level::Elevated,
        }
}
