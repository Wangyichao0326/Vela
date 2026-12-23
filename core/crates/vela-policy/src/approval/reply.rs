//! The shared approval queue resolves ordinary batches and one atomic filesystem differently.

use vela_bus::ReplyHandle;
use vela_protocol::contracts::filesystem::{
    FilesystemPermit, FilesystemPlan, FilesystemReply, stale_filesystem,
};
use vela_protocol::contracts::policy::{PolicyCheckReply, ToolCallVerdict};
use vela_protocol::{CancellationToken, ModelFacingError, SystemError};

use crate::rules::PathDenial;

fn denial_message(denied_at: Option<(usize, PathDenial)>) -> String {
    let Some((index, category)) = denied_at else {
        return "access_denied: plan refused. No files opened".into();
    };
    let hint = match category {
        PathDenial::Noncanonical => {
            "noncanonical_path. Use the exact case shown by list and avoid links"
        }
        PathDenial::Policy => "path_policy. Remove this operation",
        PathDenial::Workspace(reason) => {
            return format!("access_denied: {reason}. No files opened");
        }
        PathDenial::UnknownWorkspace => "workspace_not_found. Use an approved workspace label",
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
                        Err(ModelFacingError::policy_denied(denial_message(denied_at)))
                    }
                }));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_denials_reach_the_model_with_specific_safe_reasons() {
        for reason in [
            "workspace id already exists",
            "workspace path must be an existing directory",
            "workspace path overlaps an existing workspace root",
        ] {
            let message = denial_message(Some((0, PathDenial::Workspace(reason))));
            assert!(message.contains(reason));
            assert!(message.contains("No files opened"));
        }
    }

    #[test]
    fn unknown_workspace_has_a_specific_hint() {
        let message = denial_message(Some((2, PathDenial::UnknownWorkspace)));
        assert!(message.contains("ops[2]"));
        assert!(message.contains("workspace_not_found"));
    }
}
