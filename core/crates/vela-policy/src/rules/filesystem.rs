//! Inspect is one approval unit. Neither an outer allow nor an unknown tool bypass grants a child.

use vela_protocol::contracts::filesystem::{Change, FileStamp, FilesystemOp, FilesystemPlan};
use vela_protocol::{PolicyDecision, ToolArguments, ToolCall, ToolRiskLevel};

use super::funnel::{EvalContext, FunnelOutcome, evaluate_tool_call_with_grants};
use super::path::canonicalize_best_effort;
use super::risk::Risk;
use super::static_rules::check_layer1_deny;

/// Only coarse, path-free categories may cross into model-facing diagnostics.
pub(crate) enum PathDenial {
    Noncanonical,
    Policy,
    Workspace(&'static str),
    UnknownWorkspace,
}

pub(crate) fn filesystem_resources(
    plan: &FilesystemPlan,
    ctx: &EvalContext<'_>,
) -> vela_protocol::contracts::filesystem::FilesystemResources {
    let filters: Vec<_> = plan
        .scope()
        .workspace_roots
        .roots
        .iter()
        .map(|root| {
            let path = canonicalize_best_effort(&root.path);
            let filter = super::path::filesystem_filter(
                &path,
                ctx.static_rules.denied_paths().cloned().collect(),
            );
            (path, filter)
        })
        .collect();
    // A sibling workspace's relative deny rules cannot authorize this workspace's files.
    let allows = move |path: &std::path::Path| {
        filters
            .iter()
            .any(|(root, filter)| path.starts_with(root) && filter(path))
    };
    let targets = (0..plan.steps().len())
        .map(|index| {
            if plan.issue(index).is_some() {
                return None;
            }
            let access = plan.access(index)?;
            let root = plan.scope().workspace_roots.get(access.workspace)?;
            let root = canonicalize_best_effort(&root.path);
            let path = root.join(access.path);
            if !path.starts_with(&root)
                || !allows(&path)
                || std::fs::canonicalize(&path).ok()? != path
            {
                return None;
            }
            FileStamp::at(&path).ok()
        })
        .collect();
    vela_protocol::contracts::filesystem::FilesystemResources {
        root: FileStamp::at(ctx.working_directory).ok(),
        workspace_roots: plan
            .scope()
            .workspace_roots
            .roots
            .iter()
            .filter_map(|root| {
                FileStamp::at(&root.path)
                    .ok()
                    .map(|stamp| (root.id.clone(), stamp))
            })
            .collect(),
        targets,
        allows_path: Box::new(allows),
    }
}

pub(crate) fn evaluate_filesystem(
    plan: &FilesystemPlan,
    outer: &ToolCall,
    ctx: &EvalContext<'_>,
    denied_at: &mut Option<(usize, PathDenial)>,
) -> FunnelOutcome {
    *denied_at = None;
    let filter = &plan.scope().filter;
    let ws = canonicalize_best_effort(ctx.working_directory);
    if outer.name != plan.name()
        || !filter.allows(plan.name())
        || (plan.is_edit() && !vela_protocol::contracts::filesystem::edit_enabled(filter))
        || check_layer1_deny(outer, &ws, ctx.static_rules).is_some()
    {
        return denied();
    }
    if let Some(shell) = plan.shell() {
        if shell.name != "shell"
            || !filter.allows("shell")
            || !ctx.tool_risks.has_builtin_shell()
            || !matches!(shell.arguments, ToolArguments::Valid(_))
            || !plan.steps().is_empty()
            || !plan.is_resume()
        {
            return denied();
        }
        let (checked, _) = evaluate_tool_call_with_grants(shell, ctx, &[]);
        return match checked.decision {
            PolicyDecision::Deny { .. } => denied(),
            PolicyDecision::Allow { .. } => outcome(checked.decision, Risk::READ),
            PolicyDecision::AskUser { .. } => outcome(
                PolicyDecision::AskUser {
                    reason: "Read previously captured shell output? No command will run.".into(),
                    suggested_scopes: Vec::new(),
                },
                Risk::READ,
            ),
        };
    }
    if !(1..=16).contains(&plan.steps().len()) {
        return denied();
    }
    if let Some((id, path, _description)) = plan.workspace_add() {
        return evaluate_workspace_add(plan, ctx, id, path, denied_at);
    }
    let mut risk = Risk::READ;
    let mut ask = false;
    for index in 0..plan.steps().len() {
        if plan.issue(index).is_some() {
            continue;
        }
        *denied_at = Some((index, PathDenial::Policy));
        let Some(access) = plan.access(index) else {
            return denied();
        };
        let Some(root) = plan.scope().workspace_roots.get(access.workspace) else {
            *denied_at = Some((index, PathDenial::UnknownWorkspace));
            return denied();
        };
        // A root may be registered through a symlinked path (for example /var on macOS).
        // Its canonical form is the directory the user approved, so compare declared paths
        // against that: the noncanonical check must catch links and case differences inside
        // the workspace, not the root itself.
        let base = canonicalize_best_effort(&root.path);
        if vela_protocol::contracts::filesystem::filesystem_enabled(filter) {
            let declared = base.join(access.path);
            if !declared.starts_with(&base) {
                return denied();
            }
            if canonicalize_best_effort(&declared) != declared {
                *denied_at = Some((index, PathDenial::Noncanonical));
                return denied();
            }
        }
        let child = checked_target(plan, ctx, &base, access.path);
        risk.include(child.risk);
        match child.decision {
            PolicyDecision::Deny { .. } => return denied(),
            PolicyDecision::AskUser { .. } => ask = true,
            PolicyDecision::Allow { .. } => {}
        }
    }
    *denied_at = None;
    aggregate(plan, risk, ask)
}

fn evaluate_workspace_add(
    plan: &FilesystemPlan,
    ctx: &EvalContext<'_>,
    id: &str,
    path: &str,
    denied_at: &mut Option<(usize, PathDenial)>,
) -> FunnelOutcome {
    let ws = canonicalize_best_effort(ctx.working_directory);
    if !valid_workspace_id(id) {
        return workspace_denied(denied_at, "workspace id is invalid");
    }
    if plan.scope().workspace_roots.get(id).is_some() {
        return workspace_denied(denied_at, "workspace id already exists");
    }
    let requested = std::path::Path::new(path);
    let target = if requested.is_absolute() {
        requested.to_owned()
    } else {
        ws.join(requested)
    };
    let canonical = match std::fs::canonicalize(&target) {
        Ok(path) if path.is_dir() => path,
        _ => return workspace_denied(denied_at, "workspace path must be an existing directory"),
    };
    if plan.scope().workspace_roots.roots.iter().any(|root| {
        let existing = canonicalize_best_effort(&root.path);
        canonical == existing
            || canonical.starts_with(&existing)
            || existing.starts_with(&canonical)
    }) {
        return workspace_denied(
            denied_at,
            "workspace path overlaps an existing workspace root",
        );
    }
    if super::path::match_protected_path(&canonical, &ws, ctx.static_rules.protected_paths())
        .is_some()
    {
        return workspace_denied(denied_at, "workspace path is protected by policy");
    }
    let decision = match ctx.policy_mode {
        vela_protocol::PolicyMode::Interactive | vela_protocol::PolicyMode::WorkspaceAuto => {
            PolicyDecision::AskUser {
                reason: format!(
                    "Add workspace root `{id}` at `{}`? This expands filesystem access.",
                    canonical.display()
                ),
                suggested_scopes: Vec::new(),
            }
        }
        vela_protocol::PolicyMode::FullAuto => PolicyDecision::Allow {
            matched_rule: Some("matrix:FullAuto:Elevated".into()),
        },
    };
    let mut result = outcome(decision, Risk::WORKSPACE_EXPANSION);
    result.risk_level = ToolRiskLevel::Mutating;
    result
}

fn aggregate(plan: &FilesystemPlan, risk: Risk, ask: bool) -> FunnelOutcome {
    let decision = if ask {
        // Never invite a decision on a truncated list of targets.
        if filesystem_summary(plan).len() > 4096 {
            return denied();
        }
        PolicyDecision::AskUser {
            reason: if plan.is_edit() {
                "Create or modify these files once? Each file commits separately. Earlier changes may remain on failure."
            } else { "This filesystem reaches outside the working directory. Approve once? Derived files require separate checks." }
                .into(),
            suggested_scopes: Vec::new(),
        }
    } else {
        PolicyDecision::Allow { matched_rule: None }
    };
    let mut result = outcome(decision, risk);
    if plan.is_edit() {
        result.risk_level = ToolRiskLevel::Mutating;
    }
    result
}

fn checked_target(
    plan: &FilesystemPlan,
    ctx: &EvalContext<'_>,
    ws: &std::path::Path,
    path: &str,
) -> FunnelOutcome {
    let call = ToolCall {
        id: plan.call_id().clone(),
        name: plan.name().to_owned(),
        arguments: ToolArguments::Valid(serde_json::json!({ "path": path })),
    };
    let declared = if plan.is_edit() {
        ToolRiskLevel::Mutating
    } else {
        ToolRiskLevel::ReadOnly
    };
    let analysis = match check_layer1_deny(&call, ws, ctx.static_rules) {
        Some(reason) => Err(reason),
        None => super::risk::analyze(&call, declared, true, ws, ctx.static_rules),
    };
    let risk = match analysis {
        Ok(risk) => risk,
        Err(reason) => return outcome(PolicyDecision::Deny { reason }, Risk::DENY),
    };
    if risk.level < super::risk::Level::Critical
        && let Some(label) = super::static_rules::check_layer2_allow(&call, ws, ctx.static_rules)
    {
        return outcome(
            PolicyDecision::Allow {
                matched_rule: Some(label),
            },
            risk,
        );
    }
    if super::matrix::automatic(ctx.policy_mode, risk.level) {
        return outcome(
            PolicyDecision::Allow {
                matched_rule: Some(format!("matrix:{:?}:{:?}", ctx.policy_mode, risk.level)),
            },
            risk,
        );
    }
    outcome(
        PolicyDecision::AskUser {
            reason: format!("{:?}: {}", ctx.policy_mode, risk.reason),
            suggested_scopes: Vec::new(),
        },
        risk,
    )
}

fn denied() -> FunnelOutcome {
    outcome(
        PolicyDecision::Deny {
            reason: "filesystem refused".into(),
        },
        Risk::DENY,
    )
}

fn workspace_denied(
    denied_at: &mut Option<(usize, PathDenial)>,
    reason: &'static str,
) -> FunnelOutcome {
    *denied_at = Some((0, PathDenial::Workspace(reason)));
    let mut result = outcome(
        PolicyDecision::Deny {
            reason: reason.into(),
        },
        Risk::DENY,
    );
    result.risk_level = ToolRiskLevel::Mutating;
    result
}

fn outcome(decision: PolicyDecision, risk: Risk) -> FunnelOutcome {
    FunnelOutcome {
        decision,
        risk,
        risk_level: ToolRiskLevel::ReadOnly,
        from_session_grant: false,
        from_shell_auto_approval: false,
    }
}

/// Called only after every target passed explicit deny checks. Never include query text or labels.
pub(crate) fn filesystem_summary(plan: &FilesystemPlan) -> String {
    if plan.shell().is_some() {
        return "Captured shell output from this run (read only)".into();
    }
    plan.steps()
        .iter()
        .enumerate()
        .filter_map(|(i, step)| {
            let access = plan.access(i)?;
            let action = match &step.op {
                FilesystemOp::List { .. } => "files.list",
                FilesystemOp::Search { .. } => "files.search",
                FilesystemOp::Read { .. } => "files.read",
                FilesystemOp::Context { .. } => "files.context (search root)",
                FilesystemOp::Replace(edit) => match &edit.change {
                    Change::Content(_) if edit.version.is_none() => "edit.create",
                    Change::Content(_) => "edit.overwrite",
                    Change::Anchor { .. } => "edit.anchor",
                    Change::Sequence(_) => "edit.replace",
                },
                FilesystemOp::WorkspaceAdd { id, path, .. } => {
                    return Some(format!("workspace.add {id} {path:?}"));
                }
            };
            Some(format!("{action} {:?}", access.path))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn valid_workspace_id(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::ToolRiskCache;
    use crate::rules::StaticRules;
    use vela_protocol::contracts::config::PolicyStaticConfig;
    use vela_protocol::contracts::filesystem::{
        CompileFilesystem, FilesystemOp, FilesystemPlan, FilesystemScope, FilesystemStep,
        WorkspaceRoots,
    };
    use vela_protocol::contracts::tool::{ToolDescriptorSummary, ToolExecutionMode};
    use vela_protocol::{
        CancellationToken, JsonSchema, PolicyMode, ToolCallId, ToolExposure, ToolFilter,
        ToolSchema, TraceContext,
    };

    #[test]
    fn capability_risk_is_independent_of_registry_and_checks_both_names()
    -> Result<(), Box<dyn std::error::Error>> {
        let ws = tempfile::tempdir()?;
        let outer = ToolCall {
            id: ToolCallId::new("batch")?,
            name: "files".into(),
            arguments: ToolArguments::Valid(serde_json::json!({})),
        };
        let plan = FilesystemPlan::compiled(
            TraceContext::new(),
            CompileFilesystem {
                call: outer.clone(),
                cancellation: CancellationToken::new(),
                scope: FilesystemScope {
                    working_directory: ws.path().to_owned(),
                    workspace_roots: vela_protocol::contracts::filesystem::WorkspaceRoots::single(
                        ws.path().to_owned(),
                    ),
                    filter: ToolFilter::All,
                    mode: PolicyMode::FullAuto,
                    expected_revision: 1,
                },
            },
            vec![FilesystemStep {
                id: "a".into(),
                workspace: "workspace".into(),
                op: FilesystemOp::List {
                    path: ".".into(),
                    options: vela_protocol::contracts::filesystem::ListOptions {
                        max_depth: 2,
                        include_ignored: false,
                        subtree_counts: false,
                    },
                },
            }],
        );
        let mut descriptor = ToolDescriptorSummary {
            registration_id: 0,
            schema: ToolSchema {
                name: "files".into(),
                description: String::new(),
                parameters_schema: JsonSchema::new(serde_json::json!({})),
            },
            risk_level: ToolRiskLevel::ReadOnly,
            exposure: ToolExposure::Core,
            mode: ToolExecutionMode::FilesystemPlan,
            main_session_only: false,
        };
        let allows = |descriptors: &[ToolDescriptorSummary], deny| {
            let mut tools = ToolRiskCache::new();
            tools.replace_from_descriptors(descriptors);
            let rules = StaticRules::compile(PolicyStaticConfig {
                deny,
                ..PolicyStaticConfig::default()
            });
            let ctx = EvalContext {
                working_directory: ws.path(),
                policy_mode: PolicyMode::FullAuto,
                static_rules: &rules,
                tool_risks: &tools,
            };
            matches!(
                evaluate_filesystem(&plan, &outer, &ctx, &mut None).decision,
                PolicyDecision::Allow { .. }
            )
        };
        assert!(allows(&[], vec![]));
        assert!(allows(std::slice::from_ref(&descriptor), vec![]));
        for rule in ["tool:files", "path:."] {
            assert!(!allows(
                std::slice::from_ref(&descriptor),
                vec![rule.into()]
            ));
        }
        descriptor.mode = ToolExecutionMode::ModeB;
        assert!(allows(std::slice::from_ref(&descriptor), vec![]));
        descriptor.mode = ToolExecutionMode::FilesystemPlan;
        descriptor.risk_level = ToolRiskLevel::Mutating;
        assert!(allows(&[descriptor], vec![]));
        Ok(())
    }

    fn workspace_add_plan(
        ws: &std::path::Path,
        roots: WorkspaceRoots,
        id: &str,
        path: &str,
    ) -> Result<(FilesystemPlan, ToolCall), Box<dyn std::error::Error>> {
        let call = ToolCall {
            id: ToolCallId::new("workspace_add")?,
            name: "files".into(),
            arguments: ToolArguments::Valid(serde_json::json!({
                "workspace": {"action": "add", "id": id, "path": path}
            })),
        };
        let plan = FilesystemPlan::compiled(
            TraceContext::new(),
            CompileFilesystem {
                call: call.clone(),
                cancellation: CancellationToken::new(),
                scope: FilesystemScope {
                    working_directory: ws.to_owned(),
                    workspace_roots: roots,
                    filter: ToolFilter::All,
                    mode: PolicyMode::Interactive,
                    expected_revision: 1,
                },
            },
            vec![FilesystemStep {
                id: "workspace_add".into(),
                workspace: "workspace".into(),
                op: FilesystemOp::WorkspaceAdd {
                    id: id.into(),
                    path: path.into(),
                    description: None,
                },
            }],
        );
        Ok((plan, call))
    }

    #[test]
    fn workspace_add_reports_specific_denials_and_elevated_risk()
    -> Result<(), Box<dyn std::error::Error>> {
        let ws = tempfile::tempdir()?;
        let sibling = tempfile::tempdir()?;
        let roots = WorkspaceRoots::single(ws.path().to_owned());
        let (plan, call) = workspace_add_plan(
            ws.path(),
            roots.clone(),
            "extra",
            sibling.path().to_str().ok_or("non-UTF8 path")?,
        )?;
        let rules = StaticRules::compile(PolicyStaticConfig::default());
        let tools = ToolRiskCache::new();
        let ctx = EvalContext {
            working_directory: ws.path(),
            policy_mode: PolicyMode::Interactive,
            static_rules: &rules,
            tool_risks: &tools,
        };
        let mut denied_at = None;
        let result = evaluate_filesystem(&plan, &call, &ctx, &mut denied_at);
        assert!(matches!(result.decision, PolicyDecision::AskUser { .. }));
        assert_eq!(result.risk_level, ToolRiskLevel::Mutating);

        let (missing, missing_call) = workspace_add_plan(
            ws.path(),
            roots.clone(),
            "missing",
            &ws.path().join("missing").to_string_lossy(),
        )?;
        let result = evaluate_filesystem(&missing, &missing_call, &ctx, &mut None);
        assert!(
            matches!(result.decision, PolicyDecision::Deny { reason } if reason.contains("existing directory"))
        );

        let (duplicate, duplicate_call) = workspace_add_plan(
            ws.path(),
            roots,
            "workspace",
            sibling.path().to_str().ok_or("non-UTF8 path")?,
        )?;
        let result = evaluate_filesystem(&duplicate, &duplicate_call, &ctx, &mut None);
        assert!(
            matches!(result.decision, PolicyDecision::Deny { reason } if reason.contains("already exists"))
        );
        Ok(())
    }

    #[test]
    fn workspace_add_rejects_overlapping_roots_before_approval()
    -> Result<(), Box<dyn std::error::Error>> {
        let ws = tempfile::tempdir()?;
        let nested = ws.path().join("nested");
        std::fs::create_dir(&nested)?;
        let (plan, call) = workspace_add_plan(
            ws.path(),
            WorkspaceRoots::single(ws.path().to_owned()),
            "nested",
            nested.to_str().ok_or("non-UTF8 path")?,
        )?;
        let rules = StaticRules::compile(PolicyStaticConfig::default());
        let tools = ToolRiskCache::new();
        let ctx = EvalContext {
            working_directory: ws.path(),
            policy_mode: PolicyMode::WorkspaceAuto,
            static_rules: &rules,
            tool_risks: &tools,
        };
        assert!(
            matches!(evaluate_filesystem(&plan, &call, &ctx, &mut None).decision, PolicyDecision::Deny { reason } if reason.contains("overlaps"))
        );
        Ok(())
    }
}
