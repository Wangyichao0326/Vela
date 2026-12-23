//! Resolve the same immutable per-step binding for policy and execution.
//! Keep provider-facing calls and results paired under the native wrapper name.
use vela_protocol::contracts::context::ExtensionRoutes;
use vela_protocol::contracts::tool::{DiscoveryPage, INVOKE_TOOL, ToolDescriptorSummary};
use vela_protocol::{
    ModelFacingError, ToolArguments, ToolCall, ToolExposure, ToolFilter, ToolOutcome, ToolResult,
};

pub(crate) fn resolve<'a>(
    call: &ToolCall,
    native: &[String],
    routes: &'a ExtensionRoutes,
    filter: &ToolFilter,
) -> Result<(ToolCall, Option<&'a ToolDescriptorSummary>), ModelFacingError> {
    if !native.contains(&call.name) {
        return Err(ModelFacingError::tool_not_found(
            "Unavailable native tool. Use discover_tools and invoke_tool for extensions.",
        ));
    }
    if call.name != INVOKE_TOOL {
        return Ok((call.clone(), None));
    }
    let invalid = || {
        ModelFacingError::invalid_tool_args(
            "invoke_tool expects exactly name (string) and arguments (object)",
        )
    };
    let ToolArguments::Valid(value) = &call.arguments else {
        return Err(invalid());
    };
    let obj = value
        .as_object()
        .filter(|obj| obj.len() == 2)
        .ok_or_else(invalid)?;
    let name = obj
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(invalid)?;
    let args = obj
        .get("arguments")
        .filter(|v| v.is_object())
        .ok_or_else(invalid)?;
    let descriptor = routes
        .disclosed
        .get(name)
        .filter(|d| {
            d.exposure == ToolExposure::Extension
                && d.schema.name == name
                && filter.allows(name)
                && filter.allows(INVOKE_TOOL)
                && filter.allows("discover_tools")
                && routes.eligible.iter().any(|n| n == name)
                && !native.iter().any(|n| n == name)
        })
        .ok_or_else(|| {
            ModelFacingError::tool_not_found(
                "Extension unavailable or not loaded. Use discover_tools first.",
            )
        })?;
    Ok((
        ToolCall {
            id: call.id.clone(),
            name: name.into(),
            arguments: ToolArguments::Valid(args.clone()),
        },
        Some(descriptor),
    ))
}

pub(crate) fn for_policy(
    call: &ToolCall,
    native: &[String],
    routes: &ExtensionRoutes,
    filter: &ToolFilter,
) -> ToolCall {
    match resolve(call, native, routes, filter) {
        Ok((real, _)) => real,
        // Policy skips malformed slots without approval. Execution returns the original
        // validation error in that slot without dispatching any tool.
        Err(err) => ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: ToolArguments::Malformed {
                raw: String::new(),
                error: err.message,
            },
        },
    }
}

fn page(result: &ToolResult) -> Option<DiscoveryPage> {
    if result.retention() != vela_protocol::RetentionPolicy::Protected {
        return None;
    }
    let ToolOutcome::Success { content, .. } = &result.outcome else {
        return None;
    };
    serde_json::from_str(content).ok()
}

/// Each slot admits whole definitions only. Account for prior discoveries in this
/// batch without making them callable until the model has received their results.
pub(crate) fn fit_discovery(
    call: &ToolCall,
    result: ToolResult,
    routes: &ExtensionRoutes,
    prior: &[Option<ToolResult>],
    limit: usize,
) -> ToolResult {
    let Some(raw) = page(&result) else {
        return result;
    };
    let offset = match &call.arguments {
        ToolArguments::Valid(v) => v["offset"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0),
        ToolArguments::Malformed { .. } => 0,
    };
    let previous: Vec<_> = prior
        .iter()
        .flatten()
        .filter_map(page)
        .flat_map(|p| p.tools)
        .collect();
    let count = raw.tools.len();
    let mut fitted = DiscoveryPage {
        tools: vec![],
        next_offset: raw.next_offset,
        already_loaded: vec![],
    };
    for (idx, schema) in raw.tools.into_iter().enumerate() {
        let loaded = routes
            .disclosed
            .get(&schema.name)
            .is_some_and(|t| t.schema == schema)
            || previous.contains(&schema);
        if loaded {
            fitted.already_loaded.push(schema.name);
        } else {
            fitted.tools.push(schema);
        }
        fitted.next_offset = if idx + 1 == count {
            raw.next_offset
        } else {
            Some(offset.saturating_add(idx + 1))
        };
        if serde_json::json!(fitted).to_string().len() > limit {
            if idx == 0 {
                return ToolResult::from_error(
                    call.id.clone(),
                    &call.name,
                    ModelFacingError::tool_exec_failed(
                        "output_limit: complete tool definition does not fit. Reduce context or request fewer tools.",
                        true,
                    ),
                );
            }
            if loaded {
                fitted.already_loaded.pop();
            } else {
                fitted.tools.pop();
            }
            fitted.next_offset = Some(offset.saturating_add(idx));
            break;
        }
    }
    let names: Vec<_> = fitted.tools.iter().map(|s| &s.name).collect();
    ToolResult::success(
        call.id.clone(),
        &call.name,
        serde_json::json!(fitted).to_string(),
        Some(serde_json::json!({"tools":names})),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use vela_protocol::{JsonSchema, ToolCallId, ToolSchema};

    #[test]
    fn pages_never_slice_or_repeat_a_schema() -> Result<(), Box<dyn std::error::Error>> {
        let call = ToolCall {
            id: ToolCallId::new("discovery")?,
            name: "discover_tools".into(),
            arguments: ToolArguments::Valid(json!({"query":"repo","offset":8})),
        };
        let schema = |name: &str| ToolSchema {
            name: name.into(),
            description: "X".repeat(220),
            parameters_schema: JsonSchema::new(json!({"type":"object"})),
        };
        let raw = DiscoveryPage {
            tools: vec![schema("one"), schema("two")],
            next_offset: None,
            already_loaded: vec![],
        };
        let result = ToolResult::success(call.id.clone(), &call.name, json!(raw).to_string(), None);
        let routes = ExtensionRoutes::default();
        let first = fit_discovery(&call, result.clone(), &routes, &[], 400);
        let fitted = page(&first).ok_or("invalid page")?;
        assert_eq!(fitted.next_offset, Some(9));
        assert_eq!(fitted.tools, [schema("one")]);
        let second = fit_discovery(&call, result.clone(), &routes, &[Some(first)], 500);
        let fitted = page(&second).ok_or("invalid page")?;
        assert_eq!(fitted.already_loaded, ["one"]);
        assert_eq!(fitted.tools, [schema("two")]);
        assert_eq!(fitted.next_offset, None);
        let tiny = fit_discovery(&call, result, &routes, &[], 128);
        assert!(
            matches!(tiny.outcome,ToolOutcome::Error{message,..} if message.contains("complete tool definition"))
        );
        Ok(())
    }
}
