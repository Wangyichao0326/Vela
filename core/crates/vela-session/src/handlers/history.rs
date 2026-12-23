//! Append-only history, step commit, run completion, mask, and compaction Bus handlers.

use vela_bus::{
    BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId, ReplyHandle,
};
use vela_protocol::contracts::session::{
    SessionAppendUserMessage, SessionCommitStep, SessionFinishRun, SessionSaveCompaction,
    SessionSaveMask, SessionSavePrompt, SessionStepCommitted,
};
use vela_protocol::{BusError, Envelope, SystemError};

use crate::metrics::SessionMetricOp;
use crate::service::SessionServiceState;
use crate::store::guard::{validate_append_user_message, validate_commit_step};

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<SessionServiceState>>,
) -> Result<(), BusError> {
    let op_user = bus.register_command::<SessionAppendUserMessage>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<SessionAppendUserMessage>(op_user, |ctx, env, reply| {
        handle_append_user(&mut ctx.state, env, reply);
    });

    let op_step = bus.register_command::<SessionCommitStep>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<SessionCommitStep>(op_step, |ctx, env, reply| {
        handle_commit_step(&mut ctx.state, env, reply);
    });

    let op_finish =
        bus.register_command::<SessionFinishRun>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SessionFinishRun>(op_finish, |ctx, env, reply| {
        handle_finish_run(&mut ctx.state, env, reply);
    });

    let op_prompt = bus.register_command::<SessionSavePrompt>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<SessionSavePrompt>(op_prompt, |ctx, env, reply| {
        let Some(reply) = reject_if_shutting_down(&ctx.state, reply) else {
            return;
        };
        ctx.state.dispatch_write(
            SessionMetricOp::Other,
            Box::new(move |store, _bus| {
                let res = store.save_prompt(env.meta.trace.run_id.as_ref(), env.payload);
                let ok = res.is_ok();
                reply.reply(res);
                ok
            }),
        );
    });

    let op_mask =
        bus.register_command::<SessionSaveMask>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SessionSaveMask>(op_mask, |ctx, env, reply| {
        handle_save_mask(&mut ctx.state, env, reply);
    });

    let op_compact = bus.register_command::<SessionSaveCompaction>(
        module_id,
        mailbox.clone(),
        DeliveryLane::Normal,
    )?;
    table.on_command::<SessionSaveCompaction>(op_compact, |ctx, env, reply| {
        handle_save_compaction(&mut ctx.state, env, reply);
    });

    Ok(())
}

fn reject_if_shutting_down<T: Send + Sync + 'static>(
    state: &SessionServiceState,
    reply: ReplyHandle<Result<T, SystemError>>,
) -> Option<ReplyHandle<Result<T, SystemError>>> {
    if state.shutting_down {
        reply.reply(Err(SystemError::StorageError(
            "session module is shutting down".to_owned(),
        )));
        None
    } else {
        Some(reply)
    }
}

fn handle_append_user(
    state: &mut SessionServiceState,
    env: Envelope<SessionAppendUserMessage>,
    reply: ReplyHandle<Result<u64, SystemError>>,
) {
    let Some(reply) = reject_if_shutting_down(state, reply) else {
        return;
    };
    if let Err(err) = validate_append_user_message(&env.payload) {
        reply.reply(Err(err));
        return;
    }
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Other,
        Box::new(move |store, _bus| {
            let res = store.append_user_message(cmd);
            let ok = res.is_ok();
            reply.reply(res);
            ok
        }),
    );
}

fn handle_commit_step(
    state: &mut SessionServiceState,
    env: Envelope<SessionCommitStep>,
    reply: ReplyHandle<Result<u64, SystemError>>,
) {
    let Some(reply) = reject_if_shutting_down(state, reply) else {
        return;
    };
    if let Err(err) = validate_commit_step(&env.payload) {
        state
            .metrics
            .record_op(SessionMetricOp::CommitStep, 0, false);
        reply.reply(Err(err));
        return;
    }

    let trace = env.meta.trace;
    let cmd = env.payload;
    let session_id = cmd.session_id.clone();
    let run_id = cmd.step.run_id.clone();
    let step_index = cmd.step.step_index;

    state.dispatch_write(
        SessionMetricOp::CommitStep,
        Box::new(move |store, bus| match store.commit_step(cmd) {
            Ok(committed) => {
                if let Some(status) = committed.final_status {
                    let evt_trace = trace
                        .with_session_id(session_id.clone())
                        .with_root_session_id(committed.root_session_id)
                        .with_run_id(run_id.clone())
                        .with_step_index(step_index);
                    bus.publish_event(&Envelope::new(
                        evt_trace,
                        SessionStepCommitted {
                            session_id,
                            run_id,
                            step_index,
                            seq: committed.seq,
                            status,
                        },
                    ));
                }
                reply.reply(Ok(committed.seq));
                true
            }
            Err(err) => {
                reply.reply(Err(err));
                false
            }
        }),
    );
}

fn handle_finish_run(
    state: &mut SessionServiceState,
    env: Envelope<SessionFinishRun>,
    reply: ReplyHandle<Result<(), SystemError>>,
) {
    let Some(reply) = reject_if_shutting_down(state, reply) else {
        return;
    };
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Other,
        Box::new(move |store, _bus| {
            let res = store.finish_run(cmd);
            let ok = res.is_ok();
            reply.reply(res);
            ok
        }),
    );
}

fn handle_save_mask(
    state: &mut SessionServiceState,
    env: Envelope<SessionSaveMask>,
    reply: ReplyHandle<Result<u64, SystemError>>,
) {
    let Some(reply) = reject_if_shutting_down(state, reply) else {
        return;
    };
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Other,
        Box::new(move |store, _bus| {
            let res = store.save_mask(env.meta.trace.run_id.as_ref(), cmd);
            let ok = res.is_ok();
            reply.reply(res);
            ok
        }),
    );
}

fn handle_save_compaction(
    state: &mut SessionServiceState,
    env: Envelope<SessionSaveCompaction>,
    reply: ReplyHandle<Result<u64, SystemError>>,
) {
    let Some(reply) = reject_if_shutting_down(state, reply) else {
        return;
    };
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Other,
        Box::new(move |store, _bus| {
            let res = store.save_compaction(env.meta.trace.run_id.as_ref(), cmd);
            let ok = res.is_ok();
            reply.reply(res);
            ok
        }),
    );
}
