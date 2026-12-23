//! `PolicyCheck` intake, lazy metadata/config deferral, and worker evaluation callback handling.

use std::collections::VecDeque;
use std::sync::Arc;

use vela_bus::{BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId};
use vela_protocol::contracts::policy::{
    ApprovalWithdrawn, PolicyCheck, PolicyCheckReply, PolicyUpdateModes, ToolCallVerdict,
};
use vela_protocol::{BusError, Envelope, PolicyDecision, SessionId, SystemError, TraceContext};

use crate::approval::{
    BatchEnqueueRequest, CheckReply, HumanVerdicts, PendingMetadataBatch, QueuedApprovalEntry,
};
use crate::rules::{EvalContext, evaluate_batch_with_grants, summarize_args};
use crate::service::{InFlight, PolicyServiceState};
use crate::worker::BatchEvaluated;

use super::config_sync;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<PolicyServiceState>>,
) -> Result<(), BusError> {
    let op_check =
        bus.register_command::<PolicyCheck>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<PolicyCheck>(op_check, |ctx, env, reply| {
        handle_policy_check(
            ctx,
            env.meta.trace,
            env.payload,
            CheckReply::Ordinary(reply),
        );
    });

    let op_update = bus.register_command::<PolicyUpdateModes>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<PolicyUpdateModes>(op_update, |ctx, env, reply| {
        update_modes(ctx, env.payload);
        reply.reply(());
    });

    let op_done =
        bus.register_command::<BatchEvaluated>(module_id, mailbox.clone(), DeliveryLane::High)?;
    table.on_command::<BatchEvaluated>(op_done, |ctx, env, reply| {
        handle_batch_evaluated(ctx, env.payload);
        reply.reply(());
        if ctx.state.should_stop_now() {
            ctx.request_stop();
        }
    });
    table.on_reply::<BatchEvaluated>(bus.registry().reply_opcode::<BatchEvaluated>(), |_, _| {});

    Ok(())
}

fn update_modes(ctx: &mut ModuleContext<PolicyServiceState>, update: PolicyUpdateModes) {
    if ctx.state.shutting_down {
        return;
    }
    for (run_id, mode) in update.modes {
        ctx.state.pending_metadata.update_mode(&run_id, mode);
        for work in ctx.state.in_flight.values_mut() {
            if work.run_id.as_ref() == Some(&run_id) {
                work.updated_mode = Some(mode);
            }
        }
        for batch in ctx.state.pending_approvals.take_for_recheck(&run_id, mode) {
            ctx.bus.publish_event(&Envelope::new(
                batch.trace.clone(),
                ApprovalWithdrawn {
                    approval_id: batch.approval_id,
                },
            ));
            dispatch_evaluate_batch(
                ctx,
                batch.trace,
                batch.request,
                batch.human_verdicts,
                batch.reply,
            );
        }
    }
    ctx.state
        .metrics
        .set_pending_approval_batches(ctx.state.pending_approvals.len());
}

pub(super) fn handle_policy_check(
    ctx: &mut ModuleContext<PolicyServiceState>,
    trace: TraceContext,
    request: PolicyCheck,
    reply: CheckReply,
) {
    if ctx.state.shutting_down {
        reply.reply(Err(SystemError::BusError(BusError::MailboxClosed {
            target: "policy-shutting-down".to_owned(),
        })));
        return;
    }

    if request.cancellation.is_cancelled() {
        reply.reply(Err(SystemError::BusError(BusError::MailboxClosed {
            target: "policy-cancelled".to_owned(),
        })));
        return;
    }

    evaluate_or_defer(ctx, trace, request, reply, false);
}

pub(super) fn evaluate_or_defer(
    ctx: &mut ModuleContext<PolicyServiceState>,
    trace: TraceContext,
    request: PolicyCheck,
    reply: CheckReply,
    tools_refreshed: bool,
) {
    if request.cancellation.is_cancelled() {
        reply.reply(Err(SystemError::BusError(BusError::MailboxClosed {
            target: "policy-cancelled".to_owned(),
        })));
        return;
    }

    let need_config = request.expected_config_revision > ctx.state.static_rules.revision();
    let need_tools = !tools_refreshed
        && if reply.plan().is_some() {
            !ctx.state.tool_risk_cache.is_populated()
        } else {
            ctx.state.tool_risk_cache.needs_refresh(&request.tool_calls)
        };

    if need_config || need_tools {
        ctx.state.pending_metadata.push(PendingMetadataBatch {
            trace,
            request,
            reply,
            waiting_for_config: need_config,
            waiting_for_tools: need_tools,
            tools_refreshed,
        });
        ctx.state
            .metrics
            .set_pending_metadata_batches(ctx.state.pending_metadata.len());
        if need_config {
            config_sync::request_policy_sync(ctx);
        }
        if need_tools {
            config_sync::request_tool_list(ctx);
        }
        return;
    }

    dispatch_evaluate_batch(ctx, trace, request, HumanVerdicts::new(), reply);
}

fn dispatch_evaluate_batch(
    ctx: &mut ModuleContext<PolicyServiceState>,
    trace: TraceContext,
    request: PolicyCheck,
    human_verdicts: HumanVerdicts,
    reply: CheckReply,
) {
    let mut reply = reply;
    if !super::filesystem::bind_snapshot(&ctx.state, &request, &mut reply) {
        reply.reject(vela_protocol::contracts::filesystem::stale_filesystem());
        return;
    }
    let root_session_id = match resolve_root_session_id(&trace) {
        Ok(id) => id,
        Err(err) => {
            reply.reply(Err(err));
            return;
        }
    };

    let dispatch_id = ctx.state.next_dispatch_id();
    let grants_epoch = ctx.state.session_grants.epoch();
    let grants_snapshot = if reply.plan().is_some() {
        Vec::new()
    } else {
        ctx.state
            .session_grants
            .snapshot_for_session(&root_session_id)
    };
    let run_id = trace.run_id.clone();
    let static_rules = Arc::clone(&ctx.state.static_rules);
    let tool_risks = Arc::clone(&ctx.state.tool_risk_cache);

    ctx.state.in_flight.insert(
        dispatch_id,
        InFlight {
            run_id,
            updated_mode: None,
        },
    );
    let queued = ctx.state.worker.submit(move |bus, mailbox| {
        let eval_ctx = EvalContext {
            policy_mode: request.policy_mode,
            working_directory: &request.working_directory,
            static_rules: &static_rules,
            tool_risks: &tool_risks,
        };
        let (outcomes, matched_scopes) = if let CheckReply::Filesystem {
            plan,
            denied_at,
            resources,
            ..
        } = &mut reply
        {
            *resources = Some(Box::new(crate::rules::filesystem_resources(
                plan, &eval_ctx,
            )));
            (
                vec![crate::rules::evaluate_filesystem(
                    plan,
                    &request.tool_calls[0],
                    &eval_ctx,
                    denied_at,
                )],
                vec![None],
            )
        } else {
            evaluate_batch_with_grants(&request.tool_calls, &eval_ctx, &grants_snapshot)
        };
        let callback = BatchEvaluated {
            dispatch_id,
            trace,
            request,
            root_session_id,
            grants_epoch,
            outcomes,
            matched_scopes,
            human_verdicts,
            reply,
        };
        let _ = bus.send_command(mailbox, Envelope::new(TraceContext::new(), callback));
    });
    if !queued {
        ctx.state.in_flight.remove(&dispatch_id);
    }
}

fn handle_batch_evaluated(ctx: &mut ModuleContext<PolicyServiceState>, mut done: BatchEvaluated) {
    let updated_mode = ctx
        .state
        .in_flight
        .remove(&done.dispatch_id)
        .and_then(|work| work.updated_mode);
    let was_cancelled = ctx.state.cancelled_dispatches.remove(&done.dispatch_id);

    if ctx.state.shutting_down {
        done.reply
            .reply(Err(SystemError::BusError(BusError::MailboxClosed {
                target: "policy-shutting-down".to_owned(),
            })));
        return;
    }

    if was_cancelled || done.request.cancellation.is_cancelled() {
        done.reply
            .reply(Err(SystemError::BusError(BusError::MailboxClosed {
                target: "policy-cancelled".to_owned(),
            })));
        return;
    }

    if done.reply.stale() {
        done.reply
            .reject(vela_protocol::contracts::filesystem::stale_filesystem());
        return;
    }
    let has_ask = done
        .outcomes
        .iter()
        .any(|o| matches!(o.decision, PolicyDecision::AskUser { .. }));
    let new_mode = updated_mode.unwrap_or(done.request.policy_mode);
    if new_mode != done.request.policy_mode
        || (has_ask
            && done.reply.plan().is_none()
            && done.grants_epoch != ctx.state.session_grants.epoch())
    {
        done.request.policy_mode = new_mode;
        dispatch_evaluate_batch(
            ctx,
            done.trace,
            done.request,
            done.human_verdicts,
            done.reply,
        );
        return;
    }

    for matched in done.matched_scopes.iter().flatten() {
        ctx.state
            .session_grants
            .touch_scope(&done.root_session_id, matched);
    }

    commit_evaluated_outcomes(ctx, done);
}

fn commit_evaluated_outcomes(ctx: &mut ModuleContext<PolicyServiceState>, done: BatchEvaluated) {
    let total = done.request.tool_calls.len();
    let mut verdicts: Vec<Option<ToolCallVerdict>> = vec![None; total];
    let mut ask_entries = VecDeque::new();

    for (idx, (call, outcome)) in done
        .request
        .tool_calls
        .iter()
        .zip(done.outcomes)
        .enumerate()
    {
        if let Some(human) = done.human_verdicts.get(&idx)
            && !matches!(outcome.decision, PolicyDecision::Deny { .. })
        {
            verdicts[idx] = Some(human.clone());
            continue;
        }
        ctx.state
            .metrics
            .record_evaluation(done.request.policy_mode, &call.name, &outcome);
        match outcome.decision {
            PolicyDecision::Allow { matched_rule } => {
                verdicts[idx] = Some(ToolCallVerdict::Allow { matched_rule });
            }
            // Static diagnostics may contain protected paths or private rule text.
            // Only the public verdict goes into model history. Human feedback is separate.
            PolicyDecision::Deny { .. } => {
                verdicts[idx] = Some(ToolCallVerdict::Deny {
                    reason: "access_denied: policy prohibits this operation".to_owned(),
                });
            }
            PolicyDecision::AskUser {
                reason,
                suggested_scopes,
            } => {
                ask_entries.push_back(QueuedApprovalEntry {
                    slot_index: idx,
                    call: call.clone(),
                    risk_level: outcome.risk_level,
                    risk: outcome.risk,
                    reason,
                    args_summary: done.reply.plan().map_or_else(
                        || summarize_args(&call.name, &call.arguments),
                        crate::rules::filesystem_summary,
                    ),
                    suggested_scopes,
                });
            }
        }
    }

    if ask_entries.is_empty() {
        let resolved = verdicts
            .into_iter()
            .map(|v| {
                v.unwrap_or_else(|| ToolCallVerdict::Deny {
                    reason: "missing policy verdict".to_owned(),
                })
            })
            .collect();
        done.reply
            .reply(Ok(PolicyCheckReply { verdicts: resolved }));
        return;
    }

    if let Some((evt_trace, event)) =
        ctx.state
            .pending_approvals
            .enqueue_batch(BatchEnqueueRequest {
                trace: done.trace,
                request: done.request,
                verdicts,
                human_verdicts: done.human_verdicts,
                ask_entries,
                reply: done.reply,
            })
    {
        ctx.state
            .metrics
            .set_pending_approval_batches(ctx.state.pending_approvals.len());
        ctx.state.metrics.record_prompt();
        ctx.bus.publish_event(&Envelope::new(evt_trace, event));
    }
}

fn resolve_root_session_id(trace: &TraceContext) -> Result<SessionId, SystemError> {
    if let Some(id) = trace.effective_root_session_id() {
        return Ok(id.clone());
    }
    SessionId::new("default-session").map_err(|err| {
        SystemError::BusError(BusError::MailboxClosed {
            target: format!("policy-session-id:{err}"),
        })
    })
}
