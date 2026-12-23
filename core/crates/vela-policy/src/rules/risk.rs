//! Operation risk is independent of both the registered tool and the active mode.
use std::path::Path;

use vela_protocol::{ToolArguments, ToolCall, ToolRiskLevel};

use super::path::{extract_tool_paths, is_within_workspace, trusted_read};
use super::shell::analyze_shell;
use super::static_rules::StaticRules;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    SafeRead,
    Workspace,
    Development,
    Elevated,
    Critical,
    Forbidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Risk {
    pub(crate) level: Level,
    pub(crate) reason: &'static str,
}

impl Risk {
    pub(super) const READ: Self = Self::new(Level::SafeRead, "read-only operation");
    pub(crate) const EDIT: Self = Self::new(Level::Workspace, "modifies the workspace");
    pub(super) const BUILD: Self =
        Self::new(Level::Development, "runs project code or development tools");
    pub(super) const DOWNLOAD: Self =
        Self::new(Level::Development, "downloads dependencies or public data");
    pub(super) const OUTSIDE: Self =
        Self::new(Level::Elevated, "targets a path outside the workspace");
    pub(super) const WORKSPACE_EXPANSION: Self = Self::new(
        Level::Elevated,
        "expands filesystem access with a new workspace root",
    );
    pub(super) const DYNAMIC: Self = Self::new(
        Level::Elevated,
        "cannot determine the effects of this script",
    );
    pub(super) const REMOTE: Self = Self::new(
        Level::Elevated,
        "external operation or authenticated network request",
    );
    pub(super) const PUSH: Self =
        Self::new(Level::Elevated, "pushes changes to a remote repository");
    pub(super) const DISCARD: Self =
        Self::new(Level::Elevated, "may discard existing files or Git history");
    pub(super) const GLOBAL: Self = Self::new(
        Level::Elevated,
        "modifies the global development environment",
    );
    pub(super) const SYSTEM: Self =
        Self::new(Level::Critical, "changes system packages or privileges");
    pub(super) const PUBLISH: Self = Self::new(
        Level::Critical,
        "publishes, deploys or replaces remote data",
    );
    pub(super) const BULK: Self =
        Self::new(Level::Critical, "may delete a large part of the workspace");
    pub(super) const DENY: Self = Self::new(Level::Forbidden, "denied by policy");

    const fn new(level: Level, reason: &'static str) -> Self {
        Self { level, reason }
    }

    pub(super) fn include(&mut self, other: Self) {
        if other.level > self.level {
            *self = other;
        }
    }
}

/// Static denial carries a specific diagnostic. Scan every shell segment even after an Ask.
pub(super) fn analyze(
    call: &ToolCall,
    declared: ToolRiskLevel,
    registered: bool,
    workspace: &Path,
    rules: &StaticRules,
) -> Result<Risk, String> {
    let ToolArguments::Valid(args) = &call.arguments else {
        return Ok(Risk::DYNAMIC);
    };
    if call.name == vela_protocol::contracts::tool::WEB_SEARCH {
        return Ok(Risk::REMOTE);
    }
    if call.name == "shell" {
        return analyze_shell(args, workspace, rules.protected_paths());
    }
    if call.name.starts_with("mcp__") {
        // Registration establishes availability, not a trusted description of side effects.
        return Ok(match (registered, declared) {
            (false, _) => Risk::new(Level::Critical, "unregistered external MCP tool"),
            (_, ToolRiskLevel::Destructive) => {
                Risk::new(Level::Critical, "destructive MCP operation")
            }
            (_, ToolRiskLevel::ReadOnly) => Risk::READ,
            (_, ToolRiskLevel::Mutating) => Risk::REMOTE,
        });
    }
    let mut risk = match declared {
        ToolRiskLevel::ReadOnly => Risk::READ,
        ToolRiskLevel::Mutating => Risk::EDIT,
        ToolRiskLevel::Destructive => Risk::DISCARD,
    };
    for path in extract_tool_paths(&call.name, args, workspace) {
        if !(is_within_workspace(workspace, &path) || risk == Risk::READ && trusted_read(&path)) {
            risk.include(Risk::OUTSIDE);
        }
    }
    Ok(risk)
}
