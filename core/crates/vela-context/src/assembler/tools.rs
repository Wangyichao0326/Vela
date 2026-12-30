//! Resolve only native functions here. Extension definitions belong to conversation history.

use vela_protocol::contracts::tool::{
    DELEGATE_EYE, DELEGATE_HAND, DELEGATE_TASK, INVOKE_TOOL, READ_SKILL_PAGE,
    ToolDescriptorSummary, ToolExecutionMode, WEB_SEARCH, delegate_eye_allowed, is_delegate_tool,
};
use vela_protocol::{
    ModelCapabilities, SessionRole, ToolExposure, ToolFilter, ToolRiskLevel, ToolSchema,
};

#[derive(Debug, Default)]
pub(crate) struct SelectedTools {
    pub(crate) schemas: Vec<ToolSchema>,
    pub(crate) allow_hosted_web_search: bool,
}

pub(crate) struct ToolSelectionParams<'a> {
    pub(crate) all_tools: &'a [ToolDescriptorSummary],
    pub(crate) allowlist: &'a ToolFilter,
    pub(crate) role: SessionRole,
    pub(crate) has_hand: bool,
    pub(crate) capabilities: &'a ModelCapabilities,
}

pub(crate) fn effective_role(is_sub_session: bool, requested: SessionRole) -> SessionRole {
    match (is_sub_session, requested) {
        (true, SessionRole::Hand) => SessionRole::Hand,
        (true, _) => SessionRole::Eye,
        (false, SessionRole::Brain) => SessionRole::Brain,
        (false, _) => SessionRole::Standard,
    }
}

pub(crate) fn select_tools(params: &ToolSelectionParams<'_>) -> SelectedTools {
    let mut selected = SelectedTools::default();
    if !params.capabilities.tool_calling {
        return selected;
    }
    let filter = params.allowlist;
    for tool in params.all_tools {
        let name = tool.schema.name.as_str();
        if !tool_visible(tool, filter, params.role, params.has_hand) {
            continue;
        }
        if matches!(name, "activate_skill" | "discover_skills")
            && (!filter.allows(READ_SKILL_PAGE) || !filter.allows("activate_skill"))
        {
            continue;
        }
        match tool.exposure {
            ToolExposure::Core
                if name == WEB_SEARCH && tool.mode == ToolExecutionMode::SessionWebSearch =>
            {
                if params.capabilities.hosted_web_search {
                    selected.schemas.push(tool.schema.clone());
                }
            }
            ToolExposure::Core => selected.schemas.push(tool.schema.clone()),
            ToolExposure::ProviderHosted if name == WEB_SEARCH => {
                selected.allow_hosted_web_search = params.capabilities.hosted_web_search;
            }
            _ => {}
        }
    }
    selected.schemas.sort_by(|a, b| a.name.cmp(&b.name));
    selected.schemas.dedup_by(|a, b| a.name == b.name);
    if !["discover_tools", INVOKE_TOOL]
        .iter()
        .all(|name| selected.schemas.iter().any(|s| s.name == *name))
    {
        selected
            .schemas
            .retain(|s| !matches!(s.name.as_str(), "discover_tools" | INVOKE_TOOL));
    }
    if params.role == SessionRole::Brain {
        // Hints follow what the profile actually exposes, not what hybrid mode configured.
        let exposes_eye = selected
            .schemas
            .iter()
            .any(|schema| schema.name == DELEGATE_EYE);
        let exposes_hand = selected
            .schemas
            .iter()
            .any(|schema| schema.name == DELEGATE_HAND);
        for schema in &mut selected.schemas {
            append_brain_tool_hint(schema, exposes_eye, exposes_hand);
        }
    }
    selected
}

fn tool_visible(
    tool: &ToolDescriptorSummary,
    filter: &ToolFilter,
    role: SessionRole,
    has_hand: bool,
) -> bool {
    let name = tool.schema.name.as_str();
    if is_delegate_tool(name) {
        return match role {
            SessionRole::Eye | SessionRole::Hand => false,
            SessionRole::Standard => name == DELEGATE_TASK && filter.allows(DELEGATE_TASK),
            SessionRole::Brain => match name {
                DELEGATE_EYE => delegate_eye_allowed(filter),
                DELEGATE_HAND => has_hand && filter.allows(DELEGATE_HAND),
                _ => false,
            },
        };
    }
    if matches!(name, "files" | "shell") {
        return true;
    }
    if !filter.allows(name) {
        return false;
    }
    match role {
        SessionRole::Eye => {
            !tool.main_session_only
                && (name == INVOKE_TOOL || tool.risk_level == ToolRiskLevel::ReadOnly)
        }
        SessionRole::Hand | SessionRole::Standard | SessionRole::Brain => true,
    }
}

fn append_brain_tool_hint(schema: &mut ToolSchema, exposes_eye: bool, exposes_hand: bool) {
    let hint = match schema.name.as_str() {
        "files" if exposes_eye => {
            " In hybrid mode, prefer delegate_eye for reading, searching, and exploring code; use files directly only for quick verification checks."
        }
        "edit" if exposes_hand => {
            " In hybrid mode, prefer delegate_hand for file changes; use edit directly only for trivial one-line fixes or fallback when delegate_hand gets stuck."
        }
        "shell" if exposes_hand && exposes_eye => {
            " In hybrid mode, prefer delegate_hand for builds, tests, and commands (and delegate_eye for read-only inspection); use shell directly only for quick checks or fallback."
        }
        "shell" if exposes_hand => {
            " In hybrid mode, prefer delegate_hand for builds, tests, and commands; use shell directly only for quick checks or fallback."
        }
        "shell" if exposes_eye => {
            " In hybrid mode, prefer delegate_eye for broad read-only inspection; use shell directly for builds, tests, and commands."
        }
        _ => return,
    };
    schema.description.push_str(hint);
}

pub(crate) fn eligible_extension(
    tool: &ToolDescriptorSummary,
    filter: &ToolFilter,
    role: SessionRole,
) -> bool {
    tool.exposure == ToolExposure::Extension
        && filter.allows(&tool.schema.name)
        && match role {
            SessionRole::Eye => {
                !tool.main_session_only
                    && tool.risk_level == ToolRiskLevel::ReadOnly
                    && !tool.schema.name.starts_with("mcp__")
            }
            SessionRole::Hand => !tool.main_session_only,
            SessionRole::Standard | SessionRole::Brain => true,
        }
}
