//! Pre-check bypasses and four-layer policy decision funnel.

use std::path::Path;

use vela_protocol::{
    ApprovalScope, JsonValue, PolicyDecision, PolicyMode, ToolArguments, ToolCall, ToolRiskLevel,
};

use super::{
    matrix,
    risk::{self, Level, Risk},
};
use crate::cache::{SessionGrant, ToolRiskCache};
use crate::rules::path::canonicalize_best_effort;
use crate::rules::scope::suggest_scopes;
use crate::rules::static_rules::{StaticRules, check_layer1_deny, check_layer2_allow};

const SUMMARY_MAX_CHARS: usize = 200;

/// Outcome of evaluating a single [`ToolCall`] through pre-check bypasses and the 4-layer funnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FunnelOutcome {
    pub(crate) decision: PolicyDecision,
    pub(crate) risk_level: ToolRiskLevel,
    pub(crate) risk: Risk,
    pub(crate) from_session_grant: bool,
    pub(crate) from_shell_auto_approval: bool,
}

/// Shared read-only context passed into the four-layer policy funnel.
pub(crate) struct EvalContext<'a> {
    pub(crate) policy_mode: PolicyMode,
    pub(crate) working_directory: &'a Path,
    pub(crate) static_rules: &'a StaticRules,
    pub(crate) tool_risks: &'a ToolRiskCache,
}

/// Evaluates an entire batch of [`ToolCall`]s against a point-in-time session grant snapshot.
pub(crate) fn evaluate_batch_with_grants(
    calls: &[ToolCall],
    eval_ctx: &EvalContext<'_>,
    grants_snapshot: &[SessionGrant],
) -> (Vec<FunnelOutcome>, Vec<Option<SessionGrant>>) {
    let mut outcomes = Vec::with_capacity(calls.len());
    let mut matched_scopes = Vec::with_capacity(calls.len());
    for call in calls {
        let (outcome, matched) = evaluate_tool_call_with_grants(call, eval_ctx, grants_snapshot);
        outcomes.push(outcome);
        matched_scopes.push(matched);
    }
    (outcomes, matched_scopes)
}

pub(super) fn evaluate_tool_call_with_grants(
    call: &ToolCall,
    eval_ctx: &EvalContext<'_>,
    grants_snapshot: &[SessionGrant],
) -> (FunnelOutcome, Option<SessionGrant>) {
    let declared = tool_risk(eval_ctx, &call.name);
    let risk_level = declared.unwrap_or(ToolRiskLevel::Mutating);
    let outcome = |decision, risk| FunnelOutcome {
        decision,
        risk,
        risk_level,
        from_session_grant: false,
        from_shell_auto_approval: false,
    };
    let allow = |rule: String, risk| {
        outcome(
            PolicyDecision::Allow {
                matched_rule: Some(rule),
            },
            risk,
        )
    };
    // The executor reports malformed arguments and unavailable tools as tool errors.
    if matches!(call.arguments, ToolArguments::Malformed { .. }) {
        return (allow("bypass:malformed_args".into(), Risk::READ), None);
    }
    if declared.is_none() {
        return (allow("bypass:unknown_tool".into(), Risk::READ), None);
    }
    let ws = canonicalize_best_effort(eval_ctx.working_directory);
    let rules = eval_ctx.static_rules;
    let mode = eval_ctx.policy_mode;
    let registered = eval_ctx.tool_risks.risk_of(&call.name).is_some();
    let analysis = match check_layer1_deny(call, &ws, rules) {
        Some(reason) => Err(reason),
        None => risk::analyze(call, risk_level, registered, &ws, rules),
    };
    let risk = match analysis {
        Ok(risk) => risk,
        Err(reason) => return (outcome(PolicyDecision::Deny { reason }, Risk::DENY), None),
    };
    // A generic allow must never silently approve critical actions. Explicit MCP trust
    // rules can authorize an as-yet uncached server, subject to the deny list above.
    if (risk.level < Level::Critical || (!registered && call.name.starts_with("mcp__")))
        && let Some(label) = check_layer2_allow(call, &ws, rules)
    {
        return (allow(label, risk), None);
    }
    if matrix::automatic(mode, risk.level) {
        let mut result = allow(format!("matrix:{mode:?}:{:?}", risk.level), risk);
        result.from_shell_auto_approval = call.name == "shell" && mode == PolicyMode::WorkspaceAuto;
        return (result, None);
    }
    let suggested_scopes = suggest_scopes(call, risk_level, risk, &ws, rules.protected_paths());
    if !suggested_scopes.is_empty()
        && let Some(grant) = grants_snapshot
            .iter()
            .rev()
            .find(|g| g.matches(mode, &ws, call, risk_level, risk, &suggested_scopes))
    {
        let mut result = allow(
            format!("session_grant:{}", describe_scope(&grant.scope)),
            risk,
        );
        result.from_session_grant = true;
        return (result, Some(grant.clone()));
    }
    (
        outcome(
            PolicyDecision::AskUser {
                reason: format!("{mode:?}: {}", risk.reason),
                suggested_scopes,
            },
            risk,
        ),
        None,
    )
}

// A newly registered MCP tool must never fall through the unknown-tool bypass.
fn tool_risk(ctx: &EvalContext<'_>, name: &str) -> Option<ToolRiskLevel> {
    if name == vela_protocol::contracts::tool::WEB_SEARCH && !ctx.tool_risks.is_populated() {
        // Only while initial ToolList sync is in flight. Never bypass a network check.
        return Some(ToolRiskLevel::ReadOnly);
    }
    ctx.tool_risks
        .risk_of(name)
        .or_else(|| name.starts_with("mcp__").then_some(ToolRiskLevel::Mutating))
}

fn describe_scope(scope: &ApprovalScope) -> String {
    match scope {
        ApprovalScope::Tool { tool_name } => format!("tool:{tool_name}"),
        ApprovalScope::PathPrefix {
            tool_name,
            root_path,
        } => format!("path:{tool_name}:{}", root_path.display()),
        ApprovalScope::CommandPrefix { tokens } => format!("cmd:{}", tokens.join(" ")),
    }
}

/// Builds a concise, secret-redacted argument summary for `ApprovalRequired` prompts.
#[must_use]
pub(crate) fn summarize_args(tool_name: &str, args: &ToolArguments) -> String {
    let raw = match args {
        ToolArguments::Malformed { raw, .. } => raw.clone(),
        ToolArguments::Valid(val) => {
            if tool_name == "shell"
                && let Some(cmd) = val.get("command").and_then(JsonValue::as_str)
            {
                cmd.to_owned()
            } else {
                redact_json_value(val).to_string()
            }
        }
    };
    truncate_chars(&raw, SUMMARY_MAX_CHARS)
}

fn redact_json_value(val: &JsonValue) -> JsonValue {
    match val {
        JsonValue::Object(map) => {
            let redacted = map
                .iter()
                .map(|(k, v)| {
                    let lower = k.to_ascii_lowercase();
                    if lower.contains("secret")
                        || lower.contains("token")
                        || lower.contains("password")
                        || lower.contains("api_key")
                    {
                        (k.clone(), JsonValue::String("***".to_owned()))
                    } else {
                        (k.clone(), redact_json_value(v))
                    }
                })
                .collect();
            JsonValue::Object(redacted)
        }
        JsonValue::Array(items) => JsonValue::Array(items.iter().map(redact_json_value).collect()),
        other => other.clone(),
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}
