//! `ApprovalSubmit` and `PolicyListPending` handlers with worker-offloaded scope validation.

use std::sync::Arc;

use vela_bus::{
    BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId, ReplyHandle,
};
use vela_protocol::contracts::policy::{
    ApprovalSubmit, ApprovalSubmitAck, ApprovalSubmitError, PendingApprovalItem, PolicyCheckReply,
    PolicyListPending,
};
use vela_protocol::{ApprovalDecision, ApprovalId, BusError, Envelope, SystemError, TraceContext};

use crate::approval::SubmitOutcome;
use crate::rules::{ValidatedDecision, validate_submit_decision};
use crate::service::{InFlight, PolicyServiceState};
use crate::worker::ScopeValidated;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<PolicyServiceState>>,
) -> Result<(), BusError> {
    let op_submit =
        bus.register_command::<ApprovalSubmit>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<ApprovalSubmit>(op_submit, |ctx, env, reply| {
        handle_approval_submit(ctx, env.payload, reply);
    });

    let op_validated =
        bus.register_command::<ScopeValidated>(module_id, mailbox.clone(), DeliveryLane::High)?;
    table.on_command::<ScopeValidated>(op_validated, |ctx, env, reply| {
        handle_scope_validated(ctx, env.payload);
        reply.reply(());
        if ctx.state.should_stop_now() {
            ctx.request_stop();
        }
    });
    table.on_reply::<ScopeValidated>(bus.registry().reply_opcode::<ScopeValidated>(), |_, _| {});

    let op_list = bus.register_command::<PolicyListPending>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<PolicyListPending>(op_list, |ctx, env, reply| {
        handle_list_pending(ctx, &env.payload, reply);
    });

    Ok(())
}

fn handle_approval_submit(
    ctx: &mut ModuleContext<PolicyServiceState>,
    request: ApprovalSubmit,
    reply: ReplyHandle<Result<ApprovalSubmitAck, ApprovalSubmitError>>,
) {
    if ctx.state.shutting_down {
        reply.reply(Err(ApprovalSubmitError::NotFoundOrExpired(
            request.approval_id,
        )));
        return;
    }

    let target = match ctx
        .state
        .pending_approvals
        .begin_submit(&request.approval_id)
    {
        Ok(target) => target,
        Err(err) => {
            ctx.state
                .metrics
                .set_pending_approval_batches(ctx.state.pending_approvals.len());
            reply.reply(Err(err));
            return;
        }
    };

    // Only session scopes need filesystem validation. Commit direct decisions in mailbox order.
    match request.decision {
        ApprovalDecision::AllowOnce => {
            apply_decision(
                ctx,
                request.approval_id,
                ValidatedDecision::AllowOnce,
                reply,
            );
            return;
        }
        ApprovalDecision::Deny { reason } => {
            apply_decision(
                ctx,
                request.approval_id,
                ValidatedDecision::Deny { reason },
                reply,
            );
            return;
        }
        ApprovalDecision::AllowForSession { .. } => {}
    }

    let dispatch_id = ctx.state.next_dispatch_id();
    let approval_id = request.approval_id.clone();
    let static_rules = Arc::clone(&ctx.state.static_rules);

    ctx.state.in_flight.insert(dispatch_id, InFlight::default());
    let queued = ctx.state.worker.submit(move |bus, mailbox| {
        let result =
            validate_submit_decision(request.decision, &target, static_rules.protected_paths())
                .map_err(ApprovalSubmitError::InvalidScope);
        let callback = ScopeValidated {
            dispatch_id,
            approval_id,
            result,
            reply,
        };
        let _ = bus.send_command(mailbox, Envelope::new(TraceContext::new(), callback));
    });
    if !queued {
        ctx.state.in_flight.remove(&dispatch_id);
        ctx.state
            .pending_approvals
            .release_validating(&request.approval_id);
    }
}

fn handle_scope_validated(ctx: &mut ModuleContext<PolicyServiceState>, done: ScopeValidated) {
    ctx.state.in_flight.remove(&done.dispatch_id);
    let was_cancelled = ctx.state.cancelled_dispatches.remove(&done.dispatch_id);

    if ctx.state.shutting_down || was_cancelled {
        ctx.state
            .pending_approvals
            .release_validating(&done.approval_id);
        done.reply.reply(Err(ApprovalSubmitError::NotFoundOrExpired(
            done.approval_id,
        )));
        return;
    }

    let decision = match done.result {
        Ok(valid) => valid,
        Err(err) => {
            ctx.state
                .pending_approvals
                .release_validating(&done.approval_id);
            done.reply.reply(Err(err));
            return;
        }
    };

    apply_decision(ctx, done.approval_id, decision, done.reply);
}

fn apply_decision(
    ctx: &mut ModuleContext<PolicyServiceState>,
    approval_id: ApprovalId,
    decision: ValidatedDecision,
    reply: ReplyHandle<Result<ApprovalSubmitAck, ApprovalSubmitError>>,
) {
    let result = ctx.state.pending_approvals.commit_validated_decision(
        &approval_id,
        decision,
        &mut ctx.state.session_grants,
    );

    match result {
        Err(err) => {
            ctx.state
                .metrics
                .set_pending_approval_batches(ctx.state.pending_approvals.len());
            reply.reply(Err(err));
        }
        Ok(submit_res) => {
            reply.reply(Ok(ApprovalSubmitAck { approval_id }));
            for _ in 0..submit_res.batch_reused_count {
                ctx.state.metrics.record_allow_session_grant();
            }
            if submit_res.denied {
                ctx.state.metrics.record_deny();
            }
            match submit_res.outcome {
                SubmitOutcome::NextPrompt { trace, event } => {
                    ctx.state.metrics.record_prompt();
                    ctx.bus.publish_event(&Envelope::new(trace, event));
                }
                SubmitOutcome::BatchComplete { reply, verdicts } => {
                    reply.reply(Ok(PolicyCheckReply { verdicts }));
                }
            }
            ctx.state
                .metrics
                .set_pending_approval_batches(ctx.state.pending_approvals.len());
        }
    }
}

fn handle_list_pending(
    ctx: &mut ModuleContext<PolicyServiceState>,
    query: &PolicyListPending,
    reply: ReplyHandle<Result<Vec<PendingApprovalItem>, SystemError>>,
) {
    if ctx.state.shutting_down {
        reply.reply(Ok(Vec::new()));
        return;
    }
    let items = ctx
        .state
        .pending_approvals
        .list_pending(&query.root_session_id);
    ctx.state
        .metrics
        .set_pending_approval_batches(ctx.state.pending_approvals.len());
    reply.reply(Ok(items));
}
