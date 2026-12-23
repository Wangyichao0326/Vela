//! Folder hierarchy and two-stage trash Bus handlers.

use vela_bus::{
    BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId, ReplyHandle,
};
use vela_protocol::contracts::session::SessionOpError;
use vela_protocol::contracts::session_folder::{
    FolderChangeAction, FolderChanged, FolderCreate, FolderDelete, FolderList, FolderMove,
    FolderPurge, FolderRename, FolderRestore, SessionFolder,
};
use vela_protocol::{BusError, Envelope, FolderId, TraceContext, TrashBatchId};

use crate::metrics::SessionMetricOp;
use crate::service::SessionServiceState;
use crate::store::guard::validate_folder_name;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<SessionServiceState>>,
) -> Result<(), BusError> {
    let op_create =
        bus.register_command::<FolderCreate>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<FolderCreate>(op_create, |ctx, env, reply| {
        handle_create(&mut ctx.state, env, reply);
    });

    let op_rename =
        bus.register_command::<FolderRename>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<FolderRename>(op_rename, |ctx, env, reply| {
        handle_rename(&mut ctx.state, env, reply);
    });

    let op_move =
        bus.register_command::<FolderMove>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<FolderMove>(op_move, |ctx, env, reply| {
        handle_move(&mut ctx.state, env, reply);
    });

    let op_list =
        bus.register_command::<FolderList>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<FolderList>(op_list, |ctx, env, reply| {
        handle_list(&mut ctx.state, env, reply);
    });

    let op_delete =
        bus.register_command::<FolderDelete>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<FolderDelete>(op_delete, |ctx, env, reply| {
        handle_delete(&mut ctx.state, env, reply);
    });

    let op_restore =
        bus.register_command::<FolderRestore>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<FolderRestore>(op_restore, |ctx, env, reply| {
        handle_restore(&mut ctx.state, env, reply);
    });

    let op_purge =
        bus.register_command::<FolderPurge>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<FolderPurge>(op_purge, |ctx, env, reply| {
        handle_purge(&mut ctx.state, env, reply);
    });

    Ok(())
}

fn reject_if_shutting_down<T: Send + Sync + 'static>(
    state: &SessionServiceState,
    reply: ReplyHandle<Result<T, SessionOpError>>,
) -> Option<ReplyHandle<Result<T, SessionOpError>>> {
    if state.shutting_down {
        reply.reply(Err(SessionOpError::StorageError(
            "session module is shutting down".to_owned(),
        )));
        None
    } else {
        Some(reply)
    }
}

fn handle_create(
    state: &mut SessionServiceState,
    env: Envelope<FolderCreate>,
    reply: ReplyHandle<Result<SessionFolder, SessionOpError>>,
) {
    let Some(reply) = reject_if_shutting_down(state, reply) else {
        return;
    };
    if let Err(err) = validate_folder_name(&env.payload.name) {
        reply.reply(Err(err));
        return;
    }
    let trace = env.meta.trace;
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Other,
        Box::new(move |store, bus| {
            let res = store.create_folder(cmd);
            let ok = res.is_ok();
            if let Ok(ref folder) = res {
                publish_folder_changed(bus, &trace, &folder.folder_id, FolderChangeAction::Created);
            }
            reply.reply(res);
            ok
        }),
    );
}

fn handle_rename(
    state: &mut SessionServiceState,
    env: Envelope<FolderRename>,
    reply: ReplyHandle<Result<SessionFolder, SessionOpError>>,
) {
    let Some(reply) = reject_if_shutting_down(state, reply) else {
        return;
    };
    if let Err(err) = validate_folder_name(&env.payload.name) {
        reply.reply(Err(err));
        return;
    }
    let trace = env.meta.trace;
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Other,
        Box::new(move |store, bus| {
            let res = store.rename_folder(cmd);
            let ok = res.is_ok();
            if let Ok(ref folder) = res {
                publish_folder_changed(bus, &trace, &folder.folder_id, FolderChangeAction::Renamed);
            }
            reply.reply(res);
            ok
        }),
    );
}

fn handle_move(
    state: &mut SessionServiceState,
    env: Envelope<FolderMove>,
    reply: ReplyHandle<Result<SessionFolder, SessionOpError>>,
) {
    let Some(reply) = reject_if_shutting_down(state, reply) else {
        return;
    };
    let trace = env.meta.trace;
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Other,
        Box::new(move |store, bus| {
            let res = store.move_folder(cmd);
            let ok = res.is_ok();
            if let Ok(ref folder) = res {
                publish_folder_changed(bus, &trace, &folder.folder_id, FolderChangeAction::Moved);
            }
            reply.reply(res);
            ok
        }),
    );
}

fn handle_list(
    state: &mut SessionServiceState,
    env: Envelope<FolderList>,
    reply: ReplyHandle<Result<Vec<SessionFolder>, SessionOpError>>,
) {
    let Some(reply) = reject_if_shutting_down(state, reply) else {
        return;
    };
    let cmd = env.payload;
    state.dispatch_read(
        SessionMetricOp::Other,
        Box::new(move |reader| {
            let res = reader.list_folders(&cmd);
            let ok = res.is_ok();
            reply.reply(res);
            ok
        }),
    );
}

fn handle_delete(
    state: &mut SessionServiceState,
    env: Envelope<FolderDelete>,
    reply: ReplyHandle<Result<TrashBatchId, SessionOpError>>,
) {
    let Some(reply) = reject_if_shutting_down(state, reply) else {
        return;
    };
    let trace = env.meta.trace;
    let folder_id = env.payload.folder_id.clone();
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Other,
        Box::new(move |store, bus| {
            let res = store.delete_folder(cmd);
            let ok = res.is_ok();
            if ok {
                publish_folder_changed(bus, &trace, &folder_id, FolderChangeAction::Trashed);
            }
            reply.reply(res);
            ok
        }),
    );
}

fn handle_restore(
    state: &mut SessionServiceState,
    env: Envelope<FolderRestore>,
    reply: ReplyHandle<Result<SessionFolder, SessionOpError>>,
) {
    let Some(reply) = reject_if_shutting_down(state, reply) else {
        return;
    };
    let trace = env.meta.trace;
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Other,
        Box::new(move |store, bus| {
            let res = store.restore_folder(cmd);
            let ok = res.is_ok();
            if let Ok(ref folder) = res {
                publish_folder_changed(
                    bus,
                    &trace,
                    &folder.folder_id,
                    FolderChangeAction::Restored,
                );
            }
            reply.reply(res);
            ok
        }),
    );
}

fn handle_purge(
    state: &mut SessionServiceState,
    env: Envelope<FolderPurge>,
    reply: ReplyHandle<Result<(), SessionOpError>>,
) {
    let Some(reply) = reject_if_shutting_down(state, reply) else {
        return;
    };
    let trace = env.meta.trace;
    let folder_id = env.payload.folder_id.clone();
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Purge,
        Box::new(move |store, bus| {
            let res = store.purge_folder(cmd);
            let ok = res.is_ok();
            if ok {
                publish_folder_changed(bus, &trace, &folder_id, FolderChangeAction::Purged);
            }
            reply.reply(res);
            ok
        }),
    );
}

fn publish_folder_changed(
    bus: &BusHandle,
    trace: &TraceContext,
    folder_id: &FolderId,
    action: FolderChangeAction,
) {
    bus.publish_event(&Envelope::new(
        trace.clone(),
        FolderChanged {
            folder_id: folder_id.clone(),
            action,
        },
    ));
}
