//! Resolve only native functions here. Extension definitions belong to conversation history.

use vela_protocol::contracts::tool::{
    INVOKE_TOOL, READ_SKILL_PAGE, ToolDescriptorSummary, ToolExecutionMode, WEB_SEARCH,
};
use vela_protocol::{ModelCapabilities, ToolExposure, ToolFilter, ToolRiskLevel, ToolSchema};

#[derive(Debug, Default)]
pub(crate) struct SelectedTools {
    pub(crate) schemas: Vec<ToolSchema>,
    pub(crate) allow_hosted_web_search: bool,
}

pub(crate) struct ToolSelectionParams<'a> {
    pub(crate) all_tools: &'a [ToolDescriptorSummary],
    pub(crate) allowlist: &'a ToolFilter,
    pub(crate) is_sub_session: bool,
    pub(crate) capabilities: &'a ModelCapabilities,
}

pub(crate) fn select_tools(params: &ToolSelectionParams<'_>) -> SelectedTools {
    let mut selected = SelectedTools::default();
    if !params.capabilities.tool_calling {
        return selected;
    }
    let filter = params.allowlist;
    for tool in params.all_tools {
        let name = tool.schema.name.as_str();
        let baseline = matches!(name, "files" | "shell");
        if !baseline
            && (!filter.allows(name)
                || params.is_sub_session
                    && (tool.main_session_only
                        || name != INVOKE_TOOL && tool.risk_level != ToolRiskLevel::ReadOnly))
        {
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
    selected
}

pub(crate) fn eligible_extension(
    tool: &ToolDescriptorSummary,
    filter: &ToolFilter,
    child: bool,
) -> bool {
    tool.exposure == ToolExposure::Extension
        && filter.allows(&tool.schema.name)
        && (!child
            || (!tool.main_session_only
                && tool.risk_level == ToolRiskLevel::ReadOnly
                && !tool.schema.name.starts_with("mcp__")))
}
