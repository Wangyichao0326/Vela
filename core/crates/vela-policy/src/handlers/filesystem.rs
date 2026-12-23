//! Adapt an internal filesystem to a single slot in the ordinary approval queue.

use vela_bus::{BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::contracts::filesystem::{AuthorizeFilesystem, stale_filesystem};
use vela_protocol::contracts::policy::{ApprovalWithdrawn, PolicyCheck};
use vela_protocol::{BusError, CancellationToken, Envelope, ToolArguments, ToolCall};

use crate::approval::CheckReply;
use crate::service::PolicyServiceState;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<PolicyServiceState>>,
) -> Result<(), BusError> {
    let op = bus
        .registry()
        .control_opcode::<vela_protocol::contracts::filesystem::FilesystemCancelled>();
    table.on_control::<vela_protocol::contracts::filesystem::FilesystemCancelled>(op, |ctx, _| {
        withdraw_stale(ctx);
    });
    let op = bus.register_command::<AuthorizeFilesystem>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<AuthorizeFilesystem>(op, |ctx, env, target| {
        let plan = env.payload.0;
        if !plan.matches_trace(&env.meta.trace) {
            target.reply(Ok(Err(stale_filesystem())));
            return;
        }
        let request = PolicyCheck {
            policy_mode: plan.scope().mode,
            expected_config_revision: plan.scope().expected_revision,
            working_directory: plan.scope().working_directory.clone(),
            cancellation: plan.cancellation().clone(),
            tool_calls: vec![ToolCall {
                id: plan.call_id().clone(),
                name: plan.name().into(),
                arguments: ToolArguments::Valid(serde_json::json!({})),
            }],
        };
        let reply = CheckReply::Filesystem {
            plan,
            target,
            denied_at: None,
            resources: None,
            snapshot: None,
        };
        super::check::handle_policy_check(ctx, env.meta.trace, request, reply);
    });
    Ok(())
}

pub(super) fn bind_snapshot(
    state: &PolicyServiceState,
    request: &PolicyCheck,
    reply: &mut CheckReply,
) -> bool {
    if let CheckReply::Filesystem { plan, snapshot, .. } = reply {
        let revision = state.static_rules.revision();
        if request.policy_mode != plan.scope().mode
            || plan.scope().expected_revision < state.filesystem_profile_revision
            || revision < state.required_policy_revision
            || revision < plan.scope().expected_revision
            || state.filesystem_epoch.is_cancelled()
        {
            return false;
        }
        *snapshot = Some((revision, state.filesystem_epoch.clone()));
    }
    true
}

pub(super) fn invalidate(ctx: &mut ModuleContext<PolicyServiceState>) {
    ctx.state.filesystem_epoch.cancel();
    ctx.state.filesystem_epoch = CancellationToken::new();
    withdraw_stale(ctx);
}

fn withdraw_stale(ctx: &mut ModuleContext<PolicyServiceState>) {
    for (trace, approval_id) in ctx.state.pending_approvals.withdraw_stale() {
        ctx.bus
            .publish_event(&Envelope::new(trace, ApprovalWithdrawn { approval_id }));
    }
    ctx.state
        .metrics
        .set_pending_approval_batches(ctx.state.pending_approvals.len());
}
