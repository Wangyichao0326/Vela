//! Resolve only native functions here. Extension definitions belong to conversation history.

use vela_protocol::contracts::tool::{
    DELEGATE_TASK, INVOKE_TOOL, READ_SKILL_PAGE, ToolDescriptorSummary, ToolExecutionMode,
    WEB_SEARCH, WORKER_TOOL, is_delegate_tool,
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
    pub(crate) allow_write: bool,
    pub(crate) capabilities: &'a ModelCapabilities,
}

pub(crate) fn effective_role(is_sub_session: bool, requested: SessionRole) -> SessionRole {
    match (is_sub_session, requested) {
        (true, _) => SessionRole::Worker,
        (false, SessionRole::Manager) => SessionRole::Manager,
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
        if !tool_visible(tool, filter, params.role, params.allow_write) {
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
    if params.role == SessionRole::Manager
        && selected
            .schemas
            .iter()
            .any(|schema| schema.name == WORKER_TOOL)
    {
        for schema in &mut selected.schemas {
            append_manager_tool_hint(schema);
        }
    }
    selected
}

fn tool_visible(
    tool: &ToolDescriptorSummary,
    filter: &ToolFilter,
    role: SessionRole,
    allow_write: bool,
) -> bool {
    let name = tool.schema.name.as_str();
    if is_delegate_tool(name) {
        return match role {
            SessionRole::Worker => false,
            SessionRole::Standard => name == DELEGATE_TASK && filter.allows(DELEGATE_TASK),
            SessionRole::Manager => name == WORKER_TOOL && filter.allows(WORKER_TOOL),
        };
    }
    if matches!(name, "files" | "shell") {
        return true;
    }
    if !filter.allows(name) {
        return false;
    }
    match role {
        SessionRole::Worker if !allow_write => {
            !tool.main_session_only
                && (name == INVOKE_TOOL || tool.risk_level == ToolRiskLevel::ReadOnly)
        }
        SessionRole::Worker | SessionRole::Standard | SessionRole::Manager => true,
    }
}

fn append_manager_tool_hint(schema: &mut ToolSchema) {
    let hint = match schema.name.as_str() {
        "files" => {
            " In hybrid mode, prefer worker (mode=read_only for surveys, or mode=write when editing follows) for reading and searching; use files directly only for quick verification checks."
        }
        "edit" => {
            " In hybrid mode, prefer worker(mode=\"write\") (or resume an existing agent_id) for file changes; use edit directly only for trivial one-line fixes or fallback when worker gets stuck."
        }
        "shell" => {
            " In hybrid mode, prefer worker for builds, tests, and exploration commands; use shell directly only for quick checks or fallback."
        }
        _ => return,
    };
    schema.description.push_str(hint);
}

pub(crate) fn eligible_extension(
    tool: &ToolDescriptorSummary,
    filter: &ToolFilter,
    role: SessionRole,
    allow_write: bool,
) -> bool {
    tool.exposure == ToolExposure::Extension
        && filter.allows(&tool.schema.name)
        && match role {
            SessionRole::Worker if !allow_write => {
                !tool.main_session_only
                    && tool.risk_level == ToolRiskLevel::ReadOnly
                    && !tool.schema.name.starts_with("mcp__")
            }
            SessionRole::Worker => !tool.main_session_only,
            SessionRole::Standard | SessionRole::Manager => true,
        }
}
