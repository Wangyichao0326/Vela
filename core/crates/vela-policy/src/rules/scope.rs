//! `ApprovalScope` validation, suggestion generation, and anti-bypass matching.

use std::path::{Path, PathBuf};

use vela_protocol::{
    ApprovalDecision, ApprovalScope, PolicyMode, ToolArguments, ToolCall, ToolRiskLevel,
};

use super::risk::{Level, Risk};
use crate::approval::PendingSubmitTarget;
use crate::cache::SessionGrant;
use crate::rules::path::{
    canonicalize_best_effort, extract_tool_paths, match_protected_path, resolve_and_canonicalize,
};
use crate::rules::shell::{
    has_forbidden_command_prefix_syntax, parse_single_simple_command_tokens,
};

const FORBIDDEN_WRAPPER_COMMANDS: &[&str] = &[
    "sh", "bash", "zsh", "fish", "dash", "python", "python3", "node", "ruby", "perl", "eval",
    "env", "xargs", "sudo", "su", "doas", "exec",
];

const HIGH_RISK_VERBS: &[&str] = &[
    "rm", "rmdir", "mv", "chmod", "chown", "dd", "mkfs", "kill", "pkill", "curl", "wget",
];

const MULTI_SUBCOMMAND_BINARIES: &[&str] =
    &["cargo", "git", "npm", "pnpm", "yarn", "docker", "kubectl"];

/// Pre-validated human approval decision ready to commit on the main loop.
pub(crate) enum ValidatedDecision {
    AllowOnce,
    AllowForSession {
        scope: SessionGrant,
        reused_slots: Vec<usize>,
    },
    Deny {
        reason: Option<String>,
    },
}

/// Validates an [`ApprovalDecision`] and pre-computes matching remaining slots off the main loop.
pub(crate) fn validate_submit_decision(
    decision: ApprovalDecision,
    target: &PendingSubmitTarget,
    configured_protected: &[PathBuf],
) -> Result<ValidatedDecision, String> {
    match decision {
        ApprovalDecision::AllowOnce => Ok(ValidatedDecision::AllowOnce),
        ApprovalDecision::Deny { reason } => Ok(ValidatedDecision::Deny { reason }),
        ApprovalDecision::AllowForSession { scope } => {
            let normalized = validate_approval_scope(
                scope,
                &target.current.call.name,
                target.current.risk_level,
                &target.working_directory,
                configured_protected,
            )?;
            let working_directory = canonicalize_best_effort(&target.working_directory);
            let entry = &target.current;
            if !entry.suggested_scopes.contains(&normalized)
                || !scope_matches_call(
                    &normalized,
                    &entry.call,
                    entry.risk_level,
                    &working_directory,
                )
            {
                return Err(
                    "scope must match the current operation and offered approval range".into(),
                );
            }
            let grant = SessionGrant {
                scope: normalized,
                mode: target.mode,
                cwd: grant_cwd(&entry.call, &working_directory),
                working_directory,
                risk: entry.risk,
            };
            let reused_slots = target
                .remaining_calls
                .iter()
                .filter_map(|e| {
                    grant
                        .matches(
                            target.mode,
                            &grant.working_directory,
                            &e.call,
                            e.risk_level,
                            e.risk,
                            &e.suggested_scopes,
                        )
                        .then_some(e.slot_index)
                })
                .collect();
            Ok(ValidatedDecision::AllowForSession {
                scope: grant,
                reused_slots,
            })
        }
    }
}

fn grant_cwd(call: &ToolCall, working_directory: &Path) -> PathBuf {
    if let ToolArguments::Valid(args) = &call.arguments
        && let Some(dir) = args.get("working_dir").and_then(serde_json::Value::as_str)
    {
        return resolve_and_canonicalize(working_directory, dir);
    }
    working_directory.to_owned()
}

impl SessionGrant {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn matches(
        &self,
        mode: PolicyMode,
        ws: &Path,
        call: &ToolCall,
        declared: ToolRiskLevel,
        risk: Risk,
        offered: &[ApprovalScope],
    ) -> bool {
        self.mode == mode
            && self.working_directory == ws
            && self.risk == risk
            && !offered.is_empty()
            && (matches!(self.scope, ApprovalScope::PathPrefix { .. })
                || offered.contains(&self.scope))
            && self.cwd == grant_cwd(call, ws)
            && scope_matches_call(&self.scope, call, declared, ws)
    }
}

/// Validates a user-submitted [`ApprovalScope`] against security and anti-bypass invariants.
///
/// Returns the normalized [`ApprovalScope`] (with canonicalized `PathPrefix`) on success.
pub(crate) fn validate_approval_scope(
    scope: ApprovalScope,
    target_tool_name: &str,
    target_risk: ToolRiskLevel,
    working_directory: &Path,
    configured_protected: &[PathBuf],
) -> Result<ApprovalScope, String> {
    match scope {
        ApprovalScope::Tool { tool_name } => {
            if target_risk == ToolRiskLevel::Destructive || tool_name == "shell" {
                return Err("Tool scope is forbidden for Destructive/shell tools".to_owned());
            }
            if tool_name != target_tool_name {
                return Err(format!(
                    "ApprovalScope::Tool `{tool_name}` does not match `{target_tool_name}`"
                ));
            }
            Ok(ApprovalScope::Tool { tool_name })
        }
        ApprovalScope::PathPrefix {
            tool_name,
            root_path,
        } => {
            if target_risk == ToolRiskLevel::Destructive || tool_name == "shell" {
                return Err("PathPrefix scope is forbidden for Destructive/shell tools".to_owned());
            }
            if tool_name != target_tool_name {
                return Err(format!(
                    "ApprovalScope::PathPrefix `{tool_name}` does not match `{target_tool_name}`"
                ));
            }
            let canonical_ws = canonicalize_best_effort(working_directory);
            let canonical_root = if root_path.is_absolute() {
                canonicalize_best_effort(&root_path)
            } else {
                canonicalize_best_effort(&canonical_ws.join(&root_path))
            };
            if canonical_root.parent().is_none() {
                return Err("PathPrefix cannot grant filesystem root `/`".to_owned());
            }
            if let Some(reason) =
                match_protected_path(&canonical_root, &canonical_ws, configured_protected)
            {
                return Err(format!("PathPrefix cannot target protected path: {reason}"));
            }
            Ok(ApprovalScope::PathPrefix {
                tool_name,
                root_path: canonical_root,
            })
        }
        ApprovalScope::CommandPrefix { tokens } => {
            if target_tool_name != "shell" {
                return Err("CommandPrefix scope is only valid for `shell`".to_owned());
            }
            validate_command_prefix_tokens(&tokens)?;
            Ok(ApprovalScope::CommandPrefix { tokens })
        }
    }
}

fn validate_command_prefix_tokens(tokens: &[String]) -> Result<(), String> {
    if tokens.is_empty() {
        return Err("CommandPrefix tokens must not be empty".to_owned());
    }
    for tok in tokens {
        if tok.trim().is_empty() || has_forbidden_command_prefix_syntax(tok) {
            return Err(format!("disallowed token in CommandPrefix: `{tok}`"));
        }
    }
    let first = command_basename(&tokens[0]);
    if FORBIDDEN_WRAPPER_COMMANDS.contains(&first) || HIGH_RISK_VERBS.contains(&first) {
        return Err(format!(
            "command `{first}` only supports AllowOnce, not CommandPrefix"
        ));
    }
    if MULTI_SUBCOMMAND_BINARIES.contains(&first) && tokens.len() < 2 {
        return Err(format!(
            "multi-subcommand tool `{first}` requires at least 2 prefix tokens"
        ));
    }
    Ok(())
}

/// Generates safe `suggested_scopes` presented in `ApprovalRequired` prompts.
#[must_use]
pub(crate) fn suggest_scopes(
    call: &ToolCall,
    risk: ToolRiskLevel,
    operation: Risk,
    working_directory: &Path,
    configured_protected: &[PathBuf],
) -> Vec<ApprovalScope> {
    if operation.level >= Level::Critical
        || matches!(operation, Risk::DISCARD | Risk::DYNAMIC | Risk::GLOBAL)
    {
        return Vec::new();
    }
    if call.name == "shell" {
        if matches!(operation, Risk::OUTSIDE | Risk::REMOTE) {
            return Vec::new();
        }
        return suggest_shell_scopes(call, operation);
    }
    if risk == ToolRiskLevel::Destructive {
        return Vec::new();
    }

    let mut suggestions = Vec::new();
    let canonical_ws = canonicalize_best_effort(working_directory);
    if let ToolArguments::Valid(ref args) = call.arguments {
        let paths = extract_tool_paths(&call.name, args, &canonical_ws);
        if let Some(first_path) = paths.first()
            && let Some(parent) = first_path.parent()
            && parent.parent().is_some()
            && match_protected_path(parent, &canonical_ws, configured_protected).is_none()
        {
            suggestions.push(ApprovalScope::PathPrefix {
                tool_name: call.name.clone(),
                root_path: parent.to_path_buf(),
            });
        }
    }
    if operation != Risk::OUTSIDE {
        suggestions.push(ApprovalScope::Tool {
            tool_name: call.name.clone(),
        });
    }
    suggestions
}

fn suggest_shell_scopes(call: &ToolCall, operation: Risk) -> Vec<ApprovalScope> {
    let ToolArguments::Valid(ref args) = call.arguments else {
        return Vec::new();
    };
    let Some(command) = args.get("command").and_then(serde_json::Value::as_str) else {
        return Vec::new();
    };
    let Some(tokens) = parse_single_simple_command_tokens(command) else {
        return Vec::new();
    };
    if tokens.is_empty() {
        return Vec::new();
    }
    let first = command_basename(&tokens[0]);
    let prefix_len = if operation == Risk::PUSH {
        if first != "git" || tokens.get(1).is_none_or(|s| s != "push") {
            return Vec::new();
        }
        if tokens.len() != 4
            || tokens[2..]
                .iter()
                .any(|arg| arg.starts_with('-') || arg.contains([':', '@', '+']))
        {
            return Vec::new();
        }
        4
    } else if matches!(first, "npm" | "yarn" | "pnpm" | "bun")
        && tokens.get(1).is_some_and(|s| s == "run")
    {
        if tokens.len() < 3 || tokens[2].starts_with('-') {
            return Vec::new();
        }
        3
    } else if MULTI_SUBCOMMAND_BINARIES.contains(&first) {
        if tokens.len() < 2 || tokens[1].starts_with('-') {
            return Vec::new();
        }
        2
    } else {
        1
    };
    let candidate = tokens[..prefix_len].to_vec();
    if validate_command_prefix_tokens(&candidate).is_ok() {
        vec![ApprovalScope::CommandPrefix { tokens: candidate }]
    } else {
        Vec::new()
    }
}

/// Returns `true` when a cached `ApprovalScope` authorizes `call`.
#[must_use]
pub(crate) fn scope_matches_call(
    scope: &ApprovalScope,
    call: &ToolCall,
    risk: ToolRiskLevel,
    working_directory: &Path,
) -> bool {
    match scope {
        ApprovalScope::Tool { tool_name } => {
            risk != ToolRiskLevel::Destructive && call.name != "shell" && call.name == *tool_name
        }
        ApprovalScope::PathPrefix {
            tool_name,
            root_path,
        } => {
            if risk == ToolRiskLevel::Destructive || call.name == "shell" || call.name != *tool_name
            {
                return false;
            }
            let ToolArguments::Valid(ref args) = call.arguments else {
                return false;
            };
            let paths = extract_tool_paths(&call.name, args, working_directory);
            !paths.is_empty() && paths.iter().all(|p| p.starts_with(root_path))
        }
        ApprovalScope::CommandPrefix { tokens } => {
            if call.name != "shell" || tokens.is_empty() {
                return false;
            }
            let ToolArguments::Valid(ref args) = call.arguments else {
                return false;
            };
            let Some(command) = args.get("command").and_then(serde_json::Value::as_str) else {
                return false;
            };
            if let Some(working_dir) = args.get("working_dir").and_then(serde_json::Value::as_str) {
                let canonical_ws = canonicalize_best_effort(working_directory);
                let resolved_cwd = resolve_and_canonicalize(&canonical_ws, working_dir);
                if !resolved_cwd.starts_with(&canonical_ws) {
                    return false;
                }
            }
            let Some(cmd_tokens) = parse_single_simple_command_tokens(command) else {
                return false;
            };
            cmd_tokens.starts_with(tokens)
        }
    }
}

fn command_basename(token: &str) -> &str {
    Path::new(token)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(token)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::tempdir;
    use vela_protocol::ToolCallId;

    use super::*;

    fn shell_call(command: &str) -> ToolCall {
        ToolCall {
            id: ToolCallId::new("c1").unwrap_or_else(|_| unreachable!()),
            name: "shell".to_owned(),
            arguments: ToolArguments::Valid(json!({ "command": command })),
        }
    }

    #[test]
    fn forbids_tool_scope_for_shell() {
        let Ok(dir) = tempdir() else {
            return;
        };
        let res = validate_approval_scope(
            ApprovalScope::Tool {
                tool_name: "shell".to_owned(),
            },
            "shell",
            ToolRiskLevel::Destructive,
            dir.path(),
            &[],
        );
        assert!(res.is_err());
    }

    #[test]
    fn enforces_two_token_minimum_for_multi_subcommand_tools() {
        let Ok(dir) = tempdir() else {
            return;
        };
        let err = validate_approval_scope(
            ApprovalScope::CommandPrefix {
                tokens: vec!["git".to_owned()],
            },
            "shell",
            ToolRiskLevel::Destructive,
            dir.path(),
            &[],
        );
        assert!(err.is_err());

        let ok = validate_approval_scope(
            ApprovalScope::CommandPrefix {
                tokens: vec!["cargo".to_owned(), "build".to_owned()],
            },
            "shell",
            ToolRiskLevel::Destructive,
            dir.path(),
            &[],
        );
        assert!(ok.is_ok());
    }

    #[test]
    fn command_prefix_uses_token_matching_not_string_prefix() {
        let Ok(dir) = tempdir() else {
            return;
        };
        let scope = ApprovalScope::CommandPrefix {
            tokens: vec!["ls".to_owned()],
        };
        assert!(scope_matches_call(
            &scope,
            &shell_call("ls -la"),
            ToolRiskLevel::Destructive,
            dir.path()
        ));
        assert!(!scope_matches_call(
            &scope,
            &shell_call("lsof -i"),
            ToolRiskLevel::Destructive,
            dir.path()
        ));
        assert!(!scope_matches_call(
            &scope,
            &shell_call("ls && rm -rf tmp"),
            ToolRiskLevel::Destructive,
            dir.path()
        ));
    }

    #[test]
    fn high_risk_verbs_produce_no_command_prefix_suggestions() {
        let Ok(dir) = tempdir() else {
            return;
        };
        let suggestions = suggest_scopes(
            &shell_call("rm temp.txt"),
            ToolRiskLevel::Destructive,
            Risk::EDIT,
            dir.path(),
            &[],
        );
        assert_eq!(suggestions.len(), 0);
    }
}
