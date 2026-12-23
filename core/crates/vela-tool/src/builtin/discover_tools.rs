//! Built-in `discover_tools` tool for progressive extension disclosure.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use vela_protocol::{JsonValue, ToolExposure, ToolOutcome, ToolRiskLevel, ToolSchema};

use crate::builtin::{parse_args, schema_for};
use crate::registry::{
    ExtensionCatalog, ModeAToolContext, ModeAToolFuture, ModeAToolHandler, ModeAToolRegistration,
    TimeoutPolicy,
};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DiscoverToolsArgs {
    /// Space-separated keywords matching a server, tool name or description.
    #[schemars(length(min = 1, max = 256))]
    query: String,
    /// Continue a previous search with its `next_offset`.
    #[serde(default)]
    offset: usize,
}

struct DiscoverTools {
    catalog: ExtensionCatalog,
}

pub(super) fn registration(catalog: ExtensionCatalog) -> ModeAToolRegistration {
    ModeAToolRegistration {
        schema: ToolSchema {
            name: "discover_tools".to_owned(),
            description: "Search extensions only by space-separated keywords. Returns complete schemas for up to 8 matches. Page with next_offset, then use invoke_tool. Native functions such as files and shell are not in this index.".to_owned(),
            parameters_schema: schema_for::<DiscoverToolsArgs>(),
        },
        risk_level: ToolRiskLevel::ReadOnly,
        exposure: ToolExposure::Core,
        main_session_only: false,
        timeout_policy: TimeoutPolicy::Budget,
        default_timeout_ms: None,
        handler: Arc::new(DiscoverTools { catalog }),
    }
}

impl ModeAToolHandler for DiscoverTools {
    fn invoke(&self, args: JsonValue, ctx: ModeAToolContext) -> ModeAToolFuture {
        let catalog = self.catalog.clone();
        Box::pin(async move {
            let parsed: DiscoverToolsArgs = match parse_args("discover_tools", args) {
                Ok(val) => val,
                Err(err) => return err.into(),
            };
            if parsed.query.trim().is_empty() {
                return vela_protocol::ModelFacingError::invalid_tool_args(
                    "query must not be blank",
                )
                .into();
            }
            let items = catalog.discover_page(&parsed.query, &ctx.tool_allowlist, parsed.offset);
            let next_offset = (items.len() > 8).then(|| parsed.offset.saturating_add(8));
            let page = vela_protocol::contracts::tool::DiscoveryPage {
                tools: items.into_iter().take(8).map(|item| item.schema).collect(),
                next_offset,
                already_loaded: Vec::new(),
            };
            let names: Vec<_> = page.tools.iter().map(|tool| &tool.name).collect();
            ToolOutcome::Success {
                report: None,
                content: json!(page).to_string(),
                metadata: Some(json!({"tools":names})),
            }
        })
    }
}
