//! `SessionLoad`, `SessionSaveMask`, `ModelGenerate`, and `SessionSaveCompaction` reply handlers.

use vela_bus::{BusHandle, DispatchTable, ModuleContext};
use vela_protocol::contracts::context::{ContextCompacted, ContextCompacting, ContextMasked};
use vela_protocol::contracts::model::{ModelGenerate, ModelGenerateReply};
use vela_protocol::contracts::session::{
    SessionLoad, SessionLoadResult, SessionSaveCompaction, SessionSaveMask, SessionSavePrompt,
};
use vela_protocol::{BusError, Envelope, SystemError};

use crate::assembler::mask::MaskPlan;
use crate::assembler::prompt::estimate_text_tokens;
use crate::pending::{DepWaiters, PendingAssemble, PendingPhase};
use crate::service::ContextServiceState;

use super::assemble;

pub(super) fn register(
    bus: &BusHandle,
    table: &mut DispatchTable<ModuleContext<ContextServiceState>>,
) {
    table.on_reply::<SessionLoad>(bus.registry().reply_opcode::<SessionLoad>(), |ctx, env| {
        handle_session_load_reply(ctx, env.meta.correlation_id, env.payload);
    });
    table.on_reply::<SessionSavePrompt>(
        bus.registry().reply_opcode::<SessionSavePrompt>(),
        |ctx, env| {
            let Some(mut entry) = take_active_by_correlation(ctx, env.meta.correlation_id) else {
                return;
            };
            if let Err(err) = unwrap_reply(env.payload) {
                fail_taken_entry(ctx, entry, err);
                return;
            }
            let PendingPhase::SavingPrompt { prompt, outcome } = entry.phase else {
                return;
            };
            if let Some(session) = &mut entry.session {
                ctx.state.history_cache.set_prompt(
                    &entry.request.session_id,
                    session.latest_seq,
                    prompt.clone(),
                );
                session.prompt = Some(prompt);
            }
            let id = entry.pending_id;
            entry.phase = PendingPhase::WaitingDeps(DepWaiters::default());
            ctx.state.pending.insert(entry);
            assemble::complete_outcome(ctx, id, *outcome);
        },
    );
    table.on_reply::<SessionSaveMask>(
        bus.registry().reply_opcode::<SessionSaveMask>(),
        |ctx, env| {
            handle_save_mask_reply(ctx, env.meta.correlation_id, env.payload);
        },
    );
    table.on_reply::<ModelGenerate>(
        bus.registry().reply_opcode::<ModelGenerate>(),
        |ctx, env| {
            handle_compaction_generate_reply(ctx, env.meta.correlation_id, env.payload);
        },
    );
    table.on_reply::<SessionSaveCompaction>(
        bus.registry().reply_opcode::<SessionSaveCompaction>(),
        |ctx, env| {
            handle_save_compaction_reply(ctx, env.meta.correlation_id, env.payload);
        },
    );
}

// Persist before starting reductions so a crash after compaction cannot orphan definitions.
pub(super) fn start_save_prompt(
    ctx: &mut ModuleContext<ContextServiceState>,
    pending_id: u64,
    prompt: std::sync::Arc<vela_protocol::contracts::context::SessionPrompt>,
    outcome: crate::assembler::AssemblyOutcome,
) {
    let Some(entry) = ctx.state.pending.get_mut(pending_id) else {
        return;
    };
    let Some(session) = &entry.session else {
        return;
    };
    let cmd = SessionSavePrompt {
        session_id: entry.request.session_id.clone(),
        expected_seq: session.latest_seq,
        prompt: prompt.clone(),
    };
    match ctx
        .bus
        .send_command(&ctx.mailbox, Envelope::new(entry.trace.clone(), cmd))
    {
        Ok(id) => {
            entry.phase = PendingPhase::SavingPrompt {
                prompt,
                outcome: Box::new(outcome),
            };
            ctx.state.pending.bind_correlation(id, pending_id);
        }
        Err(err) => assemble::fail_pending(ctx, pending_id, SystemError::BusError(err)),
    }
}

pub(super) fn start_save_mask(
    ctx: &mut ModuleContext<ContextServiceState>,
    pending_id: u64,
    plan: MaskPlan,
) {
    let Some(entry) = ctx.state.pending.get_mut(pending_id) else {
        return;
    };
    let cmd = SessionSaveMask {
        session_id: entry.request.session_id.clone(),
        masked_until_seq: plan.masked_until_seq,
    };
    let env = Envelope::new(entry.trace.clone(), cmd);
    match ctx.bus.send_command(&ctx.mailbox, env) {
        Ok(msg_id) => {
            entry.phase = PendingPhase::SavingMask { plan };
            ctx.state.pending.bind_correlation(msg_id, pending_id);
        }
        Err(bus_err) => assemble::fail_pending(ctx, pending_id, SystemError::BusError(bus_err)),
    }
}

pub(super) fn start_compaction_generate(
    ctx: &mut ModuleContext<ContextServiceState>,
    pending_id: u64,
    target_until_seq: u64,
    generate_request: ModelGenerate,
) {
    let Some(entry) = ctx.state.pending.get_mut(pending_id) else {
        return;
    };
    let compacting_evt = ContextCompacting {
        session_id: entry.request.session_id.clone(),
        target_until_seq,
    };
    ctx.bus
        .publish_event(&Envelope::new(entry.trace.clone(), compacting_evt));

    let env = Envelope::new(entry.trace.clone(), generate_request);
    match ctx.bus.send_command(&ctx.mailbox, env) {
        Ok(msg_id) => {
            entry.phase = PendingPhase::Compacting { target_until_seq };
            ctx.state.pending.bind_correlation(msg_id, pending_id);
        }
        Err(bus_err) => assemble::fail_pending(ctx, pending_id, SystemError::BusError(bus_err)),
    }
}

fn handle_session_load_reply(
    ctx: &mut ModuleContext<ContextServiceState>,
    correlation_id: Option<vela_protocol::MessageId>,
    reply: Result<Result<SessionLoadResult, SystemError>, BusError>,
) {
    let Some(mut entry) = take_active_by_correlation(ctx, correlation_id) else {
        return;
    };

    let load_res = match unwrap_reply(reply) {
        Ok(res) => res,
        Err(err) => {
            fail_taken_entry(ctx, entry, err);
            return;
        }
    };

    let snapshot = ctx.state.history_cache.insert_loaded(load_res);
    entry.session = Some(snapshot);

    let pending_id = entry.pending_id;
    let is_ready = match &mut entry.phase {
        PendingPhase::WaitingDeps(waiters) => {
            waiters.session_msg_id = None;
            !waiters.is_waiting()
        }
        _ => false,
    };
    ctx.state.pending.insert(entry);
    ctx.state.sync_cache_metrics();

    if is_ready {
        assemble::submit_ready_pending(ctx, pending_id);
    }
}

fn handle_save_mask_reply(
    ctx: &mut ModuleContext<ContextServiceState>,
    correlation_id: Option<vela_protocol::MessageId>,
    reply: Result<Result<u64, SystemError>, BusError>,
) {
    let Some(mut entry) = take_active_by_correlation(ctx, correlation_id) else {
        return;
    };

    let new_seq = match unwrap_reply(reply) {
        Ok(seq) => seq,
        Err(err) => {
            fail_taken_entry(ctx, entry, err);
            return;
        }
    };
    let PendingPhase::SavingMask { plan } = entry.phase else {
        return;
    };

    if let Some(updated) = ctx.state.history_cache.apply_saved_mask(
        &entry.request.session_id,
        plan.masked_until_seq,
        new_seq,
    ) {
        entry.session = Some(updated);
    } else if let Some(sess) = &mut entry.session {
        sess.masked_until_seq = Some(
            sess.masked_until_seq
                .map_or(plan.masked_until_seq, |p| p.max(plan.masked_until_seq)),
        );
        if new_seq == sess.latest_seq + 1 {
            sess.latest_seq = new_seq;
        }
    }

    entry.stats.newly_masked_until_seq = Some(plan.masked_until_seq);
    ctx.state
        .metrics
        .record_mask(plan.masked_tool_outputs, plan.saved_tokens_est);
    ctx.bus.publish_event(&Envelope::new(
        entry.trace.clone(),
        ContextMasked {
            session_id: entry.request.session_id.clone(),
            masked_until_seq: plan.masked_until_seq,
            masked_tool_outputs: plan.masked_tool_outputs,
            saved_tokens_est: plan.saved_tokens_est,
        },
    ));

    let pending_id = entry.pending_id;
    entry.phase = PendingPhase::WaitingDeps(DepWaiters::default());
    ctx.state.pending.insert(entry);
    ctx.state.sync_cache_metrics();
    assemble::dispatch_worker_eval(ctx, pending_id, false, true);
}

fn handle_compaction_generate_reply(
    ctx: &mut ModuleContext<ContextServiceState>,
    correlation_id: Option<vela_protocol::MessageId>,
    reply: Result<Result<ModelGenerateReply, SystemError>, BusError>,
) {
    let Some(mut entry) = take_active_by_correlation(ctx, correlation_id) else {
        return;
    };

    let PendingPhase::Compacting { target_until_seq } = entry.phase else {
        return;
    };
    let gen_reply = match unwrap_reply(reply) {
        Ok(res) => res,
        Err(err) => {
            fail_taken_entry(ctx, entry, err);
            return;
        }
    };

    let summary = gen_reply.assistant_message.plain_text().trim().to_owned();
    if summary.is_empty() {
        fail_taken_entry(
            ctx,
            entry,
            SystemError::model_provider("compaction model returned an empty summary"),
        );
        return;
    }

    let cmd = SessionSaveCompaction {
        session_id: entry.request.session_id.clone(),
        compacted_until_seq: target_until_seq,
        summary: summary.clone(),
    };
    let env = Envelope::new(entry.trace.clone(), cmd);
    let pending_id = entry.pending_id;
    match ctx.bus.send_command(&ctx.mailbox, env) {
        Ok(msg_id) => {
            entry.phase = PendingPhase::SavingCompaction {
                target_until_seq,
                summary,
            };
            ctx.state.pending.insert(entry);
            ctx.state.pending.bind_correlation(msg_id, pending_id);
        }
        Err(bus_err) => fail_taken_entry(ctx, entry, SystemError::BusError(bus_err)),
    }
}

fn handle_save_compaction_reply(
    ctx: &mut ModuleContext<ContextServiceState>,
    correlation_id: Option<vela_protocol::MessageId>,
    reply: Result<Result<u64, SystemError>, BusError>,
) {
    let Some(mut entry) = take_active_by_correlation(ctx, correlation_id) else {
        return;
    };

    let new_seq = match unwrap_reply(reply) {
        Ok(seq) => seq,
        Err(err) => {
            fail_taken_entry(ctx, entry, err);
            return;
        }
    };
    let PendingPhase::SavingCompaction {
        target_until_seq,
        summary,
    } = entry.phase
    else {
        return;
    };

    if let Some(updated) = ctx.state.history_cache.apply_saved_compaction(
        &entry.request.session_id,
        target_until_seq,
        summary.clone(),
        new_seq,
    ) {
        entry.session = Some(updated);
    } else if let Some(sess) = &mut entry.session {
        sess.apply_compaction_anchor(target_until_seq, summary.clone());
        if new_seq == sess.latest_seq + 1 {
            sess.latest_seq = new_seq;
        }
    }

    entry.stats.newly_compacted_until_seq = Some(target_until_seq);
    ctx.state.metrics.record_compaction();
    ctx.bus.publish_event(&Envelope::new(
        entry.trace.clone(),
        ContextCompacted {
            session_id: entry.request.session_id.clone(),
            compacted_until_seq: target_until_seq,
            summary_tokens_est: estimate_text_tokens(&summary),
        },
    ));

    let pending_id = entry.pending_id;
    entry.phase = PendingPhase::WaitingDeps(DepWaiters::default());
    ctx.state.pending.insert(entry);
    ctx.state.sync_cache_metrics();
    assemble::dispatch_worker_eval(ctx, pending_id, false, false);
}

fn take_active_by_correlation(
    ctx: &mut ModuleContext<ContextServiceState>,
    correlation_id: Option<vela_protocol::MessageId>,
) -> Option<PendingAssemble> {
    let corr_id = correlation_id?;
    let entry = ctx.state.pending.take_by_correlation(corr_id)?;
    if ctx.state.shutting_down || entry.request.cancellation.is_cancelled() {
        entry.child_token.cancel();
        ctx.state.metrics.record_assemble_cancelled(1);
        ctx.state.sync_cache_metrics();
        entry
            .reply
            .reply(Err(SystemError::BusError(BusError::MailboxClosed {
                target: "context-cancelled".to_owned(),
            })));
        return None;
    }
    Some(entry)
}

fn fail_taken_entry(
    ctx: &mut ModuleContext<ContextServiceState>,
    entry: PendingAssemble,
    err: SystemError,
) {
    entry.child_token.cancel();
    ctx.state.metrics.record_assemble_failed();
    ctx.state.sync_cache_metrics();
    entry.reply.reply(Err(err));
}

fn unwrap_reply<T>(reply: Result<Result<T, SystemError>, BusError>) -> Result<T, SystemError> {
    match reply {
        Ok(Ok(val)) => Ok(val),
        Ok(Err(err)) => Err(err),
        Err(bus_err) => Err(SystemError::BusError(bus_err)),
    }
}
