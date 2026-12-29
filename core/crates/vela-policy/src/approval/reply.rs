//! The shared approval queue resolves ordinary batches and one atomic filesystem differently.

use vela_bus::ReplyHandle;
use vela_protocol::contracts::filesystem::{
    FilesystemPermit, FilesystemPlan, FilesystemReply, WorkspaceRoots, stale_filesystem,
};
use vela_protocol::contracts::policy::{PolicyCheckReply, ToolCallVerdict};
use vela_protocol::{CancellationToken, ModelFacingError, SystemError};

use crate::rules::PathDenial;

fn unknown_workspace_message(index: usize, roots: &WorkspaceRoots) -> String {
    let labels: Vec<&str> = roots.roots.iter().map(|root| root.id.as_str()).collect();
    let available = if labels.is_empty() {
        "none".to_owned()
    } else {
        labels.join(", ")
    };
    format!(
        "ops[{index}] workspace_not_found: unknown workspace label. Available labels: {available}. Omit 'workspace' to use the default root."
    )
}

fn denial_error(
    denied_at: Option<(usize, PathDenial)>,
    roots: &WorkspaceRoots,
) -> ModelFacingError {
    if let Some((index, PathDenial::UnknownWorkspace)) = denied_at {
        return ModelFacingError::invalid_tool_args(unknown_workspace_message(index, roots));
    }
    ModelFacingError::policy_denied(denial_message(denied_at, roots))
}

fn denial_message(denied_at: Option<(usize, PathDenial)>, roots: &WorkspaceRoots) -> String {
    let Some((index, category)) = denied_at else {
        return "access_denied: plan refused. No files opened".into();
    };
    let hint = match category {
        PathDenial::UnknownWorkspace => return unknown_workspace_message(index, roots),
        PathDenial::Noncanonical => {
            "noncanonical_path. Use the exact case shown by list and avoid links"
        }
        PathDenial::Policy => "path_policy. Remove this operation",
        PathDenial::Workspace(reason) => {
            return format!("access_denied: {reason}. No files opened");
        }
    };
    format!("ops[{index}] access_denied: {hint}. No files opened")
}

pub(crate) enum CheckReply {
    Ordinary(ReplyHandle<Result<PolicyCheckReply, SystemError>>),
    Filesystem {
        plan: FilesystemPlan,
        denied_at: Option<(usize, PathDenial)>,
        resources: Option<Box<vela_protocol::contracts::filesystem::FilesystemResources>>,
        snapshot: Option<(u64, CancellationToken)>,
        target: ReplyHandle<FilesystemReply<FilesystemPermit>>,
    },
}

impl CheckReply {
    pub(crate) fn plan(&self) -> Option<&FilesystemPlan> {
        match self {
            Self::Filesystem { plan, .. } => Some(plan),
            Self::Ordinary(_) => None,
        }
    }

    pub(crate) fn stale(&self) -> bool {
        matches!(self, Self::Filesystem {plan, snapshot: Some((_, token)), ..} if token.is_cancelled() || plan.cancellation().is_cancelled())
    }

    pub(crate) fn reject(self, error: ModelFacingError) {
        if let Self::Filesystem { target, .. } = self {
            target.reply(Ok(Err(error)));
        }
    }

    pub(crate) fn reply(self, result: Result<PolicyCheckReply, SystemError>) {
        match self {
            Self::Ordinary(target) => target.reply(result),
            Self::Filesystem {
                plan,
                denied_at,
                resources,
                snapshot,
                target,
            } => {
                if plan.cancellation().is_cancelled() {
                    target.reply(Ok(Err(ModelFacingError::tool_cancelled(
                        "filesystem cancelled",
                    ))));
                    return;
                }
                target.reply(result.map(|response| {
                    let Some((revision, revoked)) = snapshot else {
                        return Err(stale_filesystem());
                    };
                    if revoked.is_cancelled() {
                        return Err(stale_filesystem());
                    }
                    if let [ToolCallVerdict::Allow { .. }] = response.verdicts.as_slice() {
                        Ok(FilesystemPermit::issue(
                            plan,
                            revision,
                            revoked,
                            *resources.ok_or_else(stale_filesystem)?,
                        ))
                    } else {
                        Err(denial_error(denied_at, &plan.scope().workspace_roots))
                    }
                }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(labels: &[&str]) -> WorkspaceRoots {
        WorkspaceRoots {
            default_id: labels.first().copied().unwrap_or_default().to_owned(),
            roots: labels
                .iter()
                .map(
                    |label| vela_protocol::contracts::filesystem::WorkspaceRoot {
                        id: (*label).to_owned(),
                        path: format!("/{label}").into(),
                        description: None,
                    },
                )
                .collect(),
        }
    }

    #[test]
    fn workspace_denials_reach_the_model_with_specific_safe_reasons() {
        for reason in [
            "workspace id already exists",
            "workspace path must be an existing directory",
            "workspace path overlaps an existing workspace root",
        ] {
            let message = denial_message(Some((0, PathDenial::Workspace(reason))), &roots(&[]));
            assert!(message.contains(reason));
            assert!(message.contains("No files opened"));
        }
    }

    #[test]
    fn unknown_workspace_is_a_retryable_invalid_argument() {
        let error = denial_error(
            Some((1, PathDenial::UnknownWorkspace)),
            &roots(&["workspace", "docs"]),
        );
        assert_eq!(error.code, vela_protocol::ModelErrorCode::InvalidToolArgs);
        assert!(error.retryable);
        assert!(error.message.contains("ops[1] workspace_not_found"));
        assert!(error.message.contains("Available labels: workspace, docs"));

        let error = denial_error(Some((2, PathDenial::Policy)), &roots(&["workspace"]));
        assert_eq!(error.code, vela_protocol::ModelErrorCode::PolicyDenied);
        assert!(error.message.contains("ops[2] access_denied: path_policy"));
    }

    #[test]
    fn unknown_workspace_has_a_specific_hint() {
        let message = unknown_workspace_message(2, &roots(&["workspace", "docs"]));
        assert!(message.contains("ops[2]"));
        assert!(message.contains("workspace_not_found"));
        assert!(message.contains("Available labels: workspace, docs"));
        let empty = unknown_workspace_message(0, &roots(&[]));
        assert!(empty.contains("Available labels: none"));
        assert!(!empty.contains("Available labels: ."));
    }
}
