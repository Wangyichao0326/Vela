//! Lock-protected `SessionTrash` / `FolderTrash` gates and `RunListActive` query handler.

use std::collections::HashSet;

use vela_bus::{
    BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId, ReplyHandle,
};
use vela_protocol::contracts::orchestrator::{
    FolderTrash, RunListActive, SessionTrash, SessionTrashError,
};
use vela_protocol::contracts::session::{
    ListScope, SessionDelete, SessionList, SessionMeta, SessionOpError,
};
use vela_protocol::contracts::session_folder::{
    FolderDelete, FolderFilter, FolderList, SessionFolder,
};
use vela_protocol::{
    BusError, Envelope, FolderId, MessageId, SessionId, SystemError, TraceContext, TrashBatchId,
};

use crate::service::{
    FolderTrashStage, FolderTrashTask, ORCHESTRATOR_MODULE_ID, OrchestratorServiceState,
    PendingTrash, ReplyTargetRoute,
};

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<OrchestratorServiceState>>,
) -> Result<(), BusError> {
    let op_list =
        bus.register_command::<RunListActive>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<RunListActive>(op_list, |ctx, env, reply| {
        if ctx.state.shutting_down {
            reply.reply(Err(SystemError::BusError(BusError::MailboxClosed {
                target: ORCHESTRATOR_MODULE_ID.to_owned(),
            })));
            return;
        }
        reply.reply(Ok(ctx.state.runs.list_for_session(&env.payload.session_id)));
    });

    let op_session_trash =
        bus.register_command::<SessionTrash>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SessionTrash>(op_session_trash, |ctx, env, reply| {
        handle_session_trash(ctx, env.payload.session_id, reply);
    });

    let op_folder_trash =
        bus.register_command::<FolderTrash>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<FolderTrash>(op_folder_trash, |ctx, env, reply| {
        handle_folder_trash(ctx, env.payload.folder_id, reply);
    });

    let op_session_del_reply = bus.registry().reply_opcode::<SessionDelete>();
    table.on_reply::<SessionDelete>(op_session_del_reply, |ctx, env| {
        handle_session_delete_reply(ctx, env.meta.correlation_id, env.payload);
    });

    let op_folder_list_reply = bus.registry().reply_opcode::<FolderList>();
    table.on_reply::<FolderList>(op_folder_list_reply, |ctx, env| {
        handle_folder_list_reply(ctx, env.meta.correlation_id, env.payload);
    });

    let op_session_list_reply = bus.registry().reply_opcode::<SessionList>();
    table.on_reply::<SessionList>(op_session_list_reply, |ctx, env| {
        handle_session_list_reply(ctx, env.meta.correlation_id, env.payload);
    });

    let op_folder_del_reply = bus.registry().reply_opcode::<FolderDelete>();
    table.on_reply::<FolderDelete>(op_folder_del_reply, |ctx, env| {
        handle_folder_delete_reply(ctx, env.meta.correlation_id, env.payload);
    });

    Ok(())
}

fn handle_session_trash(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    session_id: SessionId,
    reply: ReplyHandle<Result<(), SessionTrashError>>,
) {
    if ctx.state.shutting_down {
        reply.reply(Err(SessionTrashError::System(SystemError::BusError(
            BusError::MailboxClosed {
                target: ORCHESTRATOR_MODULE_ID.to_owned(),
            },
        ))));
        return;
    }

    if let Err(reason) = ctx
        .state
        .locks
        .try_acquire_deleting_for_session(&session_id)
    {
        reply.reply(Err(SessionTrashError::Busy(format!(
            "session {session_id} has {reason}"
        ))));
        return;
    }

    let trace = TraceContext::new().with_session_id(session_id.clone());
    match ctx.bus.send_command(
        &ctx.mailbox,
        Envelope::new(
            trace,
            SessionDelete {
                session_id: session_id.clone(),
            },
        ),
    ) {
        Ok(msg_id) => {
            let trash_id = ctx.state.next_seq_id();
            ctx.state
                .pending_trash
                .insert(trash_id, PendingTrash::Session { session_id, reply });
            ctx.state
                .track_reply(msg_id, ReplyTargetRoute::Trash(trash_id));
        }
        Err(bus_err) => {
            ctx.state.locks.release_deleting(&session_id);
            reply.reply(Err(SessionTrashError::System(SystemError::BusError(
                bus_err,
            ))));
        }
    }
}

fn handle_session_delete_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    corr_id: Option<MessageId>,
    payload: Result<Result<(), SessionOpError>, BusError>,
) {
    let Some(ReplyTargetRoute::Trash(trash_id)) = ctx.state.take_reply_route(corr_id) else {
        return;
    };
    let Some(PendingTrash::Session { session_id, reply }) =
        ctx.state.pending_trash.remove(&trash_id)
    else {
        return;
    };
    ctx.state.locks.release_deleting(&session_id);

    let result = match payload {
        Ok(Ok(())) => Ok(()),
        Ok(Err(vela_protocol::contracts::session::SessionOpError::Busy)) => Err(
            SessionTrashError::Busy("session is running in another instance".into()),
        ),
        Ok(Err(op_err)) => Err(SessionTrashError::SessionOp(op_err)),
        Err(bus_err) => Err(SessionTrashError::System(SystemError::BusError(bus_err))),
    };
    let deleted = result.is_ok();
    reply.reply(result);
    if deleted {
        ctx.state.version_salts.forget(&session_id);
    }

    if ctx.state.should_stop_now() {
        ctx.state.timer.stop();
        ctx.request_stop();
    }
}

fn handle_folder_trash(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    folder_id: FolderId,
    reply: ReplyHandle<Result<TrashBatchId, SessionTrashError>>,
) {
    if ctx.state.shutting_down {
        reply.reply(Err(SessionTrashError::System(SystemError::BusError(
            BusError::MailboxClosed {
                target: ORCHESTRATOR_MODULE_ID.to_owned(),
            },
        ))));
        return;
    }

    let trash_id = ctx.state.next_seq_id();
    ctx.state.folder_trash_gate_count = ctx.state.folder_trash_gate_count.saturating_add(1);
    let task = FolderTrashTask {
        folder_id,
        reply,
        folders: None,
        sessions: None,
        locked_sessions: Vec::new(),
        gate_held: true,
        stage: FolderTrashStage::CollectingMeta,
    };
    ctx.state
        .pending_trash
        .insert(trash_id, PendingTrash::Folder(Box::new(task)));

    let folders_msg = ctx.bus.send_command(
        &ctx.mailbox,
        Envelope::new(
            TraceContext::new(),
            FolderList {
                parent_folder_id: FolderFilter::All,
                scope: ListScope::Active,
            },
        ),
    );
    let sessions_msg = ctx.bus.send_command(
        &ctx.mailbox,
        Envelope::new(
            TraceContext::new(),
            SessionList {
                folder_id: FolderFilter::All,
                scope: ListScope::Active,
                include_sub_sessions: false,
                limit: usize::MAX,
                offset: 0,
            },
        ),
    );

    match (folders_msg, sessions_msg) {
        (Ok(fid), Ok(sid)) => {
            ctx.state
                .track_reply(fid, ReplyTargetRoute::Trash(trash_id));
            ctx.state
                .track_reply(sid, ReplyTargetRoute::Trash(trash_id));
        }
        (Err(err), _) | (_, Err(err)) => {
            fail_folder_trash(
                ctx,
                trash_id,
                SessionTrashError::System(SystemError::BusError(err)),
            );
        }
    }
}

fn handle_folder_list_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    corr_id: Option<MessageId>,
    payload: Result<Result<Vec<SessionFolder>, SessionOpError>, BusError>,
) {
    let Some(ReplyTargetRoute::Trash(trash_id)) = ctx.state.take_reply_route(corr_id) else {
        return;
    };
    let folders = match payload {
        Ok(Ok(list)) => list,
        Ok(Err(op_err)) => {
            fail_folder_trash(ctx, trash_id, SessionTrashError::SessionOp(op_err));
            return;
        }
        Err(bus_err) => {
            fail_folder_trash(
                ctx,
                trash_id,
                SessionTrashError::System(SystemError::BusError(bus_err)),
            );
            return;
        }
    };

    if let Some(PendingTrash::Folder(task)) = ctx.state.pending_trash.get_mut(&trash_id) {
        task.folders = Some(folders);
    }
    try_advance_folder_trash(ctx, trash_id);
}

fn handle_session_list_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    corr_id: Option<MessageId>,
    payload: Result<Result<Vec<SessionMeta>, SystemError>, BusError>,
) {
    let Some(ReplyTargetRoute::Trash(trash_id)) = ctx.state.take_reply_route(corr_id) else {
        return;
    };
    let sessions = match payload {
        Ok(Ok(list)) => list,
        Ok(Err(sys_err)) => {
            fail_folder_trash(ctx, trash_id, SessionTrashError::System(sys_err));
            return;
        }
        Err(bus_err) => {
            fail_folder_trash(
                ctx,
                trash_id,
                SessionTrashError::System(SystemError::BusError(bus_err)),
            );
            return;
        }
    };

    if let Some(PendingTrash::Folder(task)) = ctx.state.pending_trash.get_mut(&trash_id) {
        task.sessions = Some(sessions);
    }
    try_advance_folder_trash(ctx, trash_id);
}

fn try_advance_folder_trash(ctx: &mut ModuleContext<OrchestratorServiceState>, trash_id: u64) {
    let Some(PendingTrash::Folder(task)) = ctx.state.pending_trash.get_mut(&trash_id) else {
        return;
    };
    if task.stage != FolderTrashStage::CollectingMeta {
        return;
    }
    let (Some(folders), Some(sessions)) = (task.folders.as_ref(), task.sessions.as_ref()) else {
        return;
    };

    let subtree = collect_folder_subtree(&task.folder_id, folders);
    let target_sessions: Vec<SessionId> = sessions
        .iter()
        .filter(|s| {
            s.folder_id
                .as_ref()
                .is_some_and(|fid| subtree.contains(fid))
        })
        .map(|s| s.session_id.clone())
        .collect();

    if let Err(reason) = ctx.state.locks.try_acquire_deleting_batch(&target_sessions) {
        fail_folder_trash(
            ctx,
            trash_id,
            SessionTrashError::Busy(format!("folder contains busy session ({reason})")),
        );
        return;
    }

    task.locked_sessions = target_sessions;
    if task.gate_held {
        task.gate_held = false;
        ctx.state.folder_trash_gate_count = ctx.state.folder_trash_gate_count.saturating_sub(1);
    }
    task.stage = FolderTrashStage::DeletingFolder;
    let folder_id = task.folder_id.clone();

    match ctx.bus.send_command(
        &ctx.mailbox,
        Envelope::new(TraceContext::new(), FolderDelete { folder_id }),
    ) {
        Ok(msg_id) => {
            ctx.state
                .track_reply(msg_id, ReplyTargetRoute::Trash(trash_id));
        }
        Err(bus_err) => {
            fail_folder_trash(
                ctx,
                trash_id,
                SessionTrashError::System(SystemError::BusError(bus_err)),
            );
        }
    }
}

fn handle_folder_delete_reply(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    corr_id: Option<MessageId>,
    payload: Result<Result<TrashBatchId, SessionOpError>, BusError>,
) {
    let Some(ReplyTargetRoute::Trash(trash_id)) = ctx.state.take_reply_route(corr_id) else {
        return;
    };
    let Some(PendingTrash::Folder(mut task)) = ctx.state.pending_trash.remove(&trash_id) else {
        return;
    };
    let deleted: Vec<SessionId> = if matches!(&payload, Ok(Ok(_))) {
        task.locked_sessions.clone()
    } else {
        Vec::new()
    };
    release_folder_task_locks(ctx, &mut task);
    for session_id in &deleted {
        ctx.state.version_salts.forget(session_id);
    }

    let res = match payload {
        Ok(Ok(batch_id)) => Ok(batch_id),
        Ok(Err(vela_protocol::contracts::session::SessionOpError::Busy)) => Err(
            SessionTrashError::Busy("session is running in another instance".into()),
        ),
        Ok(Err(op_err)) => Err(SessionTrashError::SessionOp(op_err)),
        Err(bus_err) => Err(SessionTrashError::System(SystemError::BusError(bus_err))),
    };
    task.reply.reply(res);

    if ctx.state.should_stop_now() {
        ctx.state.timer.stop();
        ctx.request_stop();
    }
}

fn fail_folder_trash(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    trash_id: u64,
    err: SessionTrashError,
) {
    let Some(PendingTrash::Folder(mut task)) = ctx.state.pending_trash.remove(&trash_id) else {
        return;
    };
    release_folder_task_locks(ctx, &mut task);
    task.reply.reply(Err(err));

    if ctx.state.should_stop_now() {
        ctx.state.timer.stop();
        ctx.request_stop();
    }
}

fn release_folder_task_locks(
    ctx: &mut ModuleContext<OrchestratorServiceState>,
    task: &mut FolderTrashTask,
) {
    if task.gate_held {
        task.gate_held = false;
        ctx.state.folder_trash_gate_count = ctx.state.folder_trash_gate_count.saturating_sub(1);
    }
    if !task.locked_sessions.is_empty() {
        ctx.state
            .locks
            .release_deleting_batch(&task.locked_sessions);
        task.locked_sessions.clear();
    }
}

fn collect_folder_subtree(root: &FolderId, folders: &[SessionFolder]) -> HashSet<FolderId> {
    let mut set = HashSet::new();
    set.insert(root.clone());
    loop {
        let mut added = false;
        for folder in folders {
            let matches_parent = folder
                .parent_folder_id
                .as_ref()
                .is_some_and(|pid| set.contains(pid));
            if !set.contains(&folder.folder_id) && matches_parent {
                set.insert(folder.folder_id.clone());
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    set
}
