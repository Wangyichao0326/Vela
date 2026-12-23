//! Session lifecycle, listing, loading, metadata, and trash Bus handlers.

use vela_bus::{
    BusHandle, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId, ReplyHandle,
};
use vela_protocol::contracts::session::{
    SessionCreate, SessionCreated, SessionDelete, SessionList, SessionLoad, SessionLoadResult,
    SessionMeta, SessionMetaUpdated, SessionMove, SessionOpError, SessionPurge, SessionRename,
    SessionRestore, SessionTrashAction, SessionTrashChanged,
};
use vela_protocol::{BusError, Envelope, SystemError, TraceContext};

use crate::metrics::SessionMetricOp;
use crate::service::SessionServiceState;

pub(super) fn register(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<SessionServiceState>>,
) -> Result<(), BusError> {
    register_lifecycle(bus, module_id, mailbox, table)?;
    register_trash_and_meta(bus, module_id, mailbox, table)?;
    Ok(())
}

fn register_lifecycle(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<SessionServiceState>>,
) -> Result<(), BusError> {
    let op_create =
        bus.register_command::<SessionCreate>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SessionCreate>(op_create, |ctx, env, reply| {
        handle_create(&mut ctx.state, env, reply);
    });

    let op_load =
        bus.register_command::<SessionLoad>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SessionLoad>(op_load, |ctx, env, reply| {
        handle_load(&mut ctx.state, env, reply);
    });

    let op_list =
        bus.register_command::<SessionList>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SessionList>(op_list, |ctx, env, reply| {
        handle_list(&mut ctx.state, env, reply);
    });
    Ok(())
}

fn register_trash_and_meta(
    bus: &BusHandle,
    module_id: &ModuleId,
    mailbox: &MailboxSender,
    table: &mut DispatchTable<ModuleContext<SessionServiceState>>,
) -> Result<(), BusError> {
    let op_rename =
        bus.register_command::<SessionRename>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SessionRename>(op_rename, |ctx, env, reply| {
        handle_rename(&mut ctx.state, env, reply);
    });

    let op_move =
        bus.register_command::<SessionMove>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SessionMove>(op_move, |ctx, env, reply| {
        handle_move(&mut ctx.state, env, reply);
    });

    let op_delete =
        bus.register_command::<SessionDelete>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SessionDelete>(op_delete, |ctx, env, reply| {
        handle_delete(&mut ctx.state, env, reply);
    });

    let op_restore =
        bus.register_command::<SessionRestore>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SessionRestore>(op_restore, |ctx, env, reply| {
        handle_restore(&mut ctx.state, env, reply);
    });

    let op_purge =
        bus.register_command::<SessionPurge>(module_id, mailbox.clone(), DeliveryLane::Normal)?;
    table.on_command::<SessionPurge>(op_purge, |ctx, env, reply| {
        handle_purge(&mut ctx.state, env, reply);
    });
    Ok(())
}

fn reject_if_shutting_down_sys<T: Send + Sync + 'static>(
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

fn reject_if_shutting_down_op<T: Send + Sync + 'static>(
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
    env: Envelope<SessionCreate>,
    reply: ReplyHandle<Result<SessionMeta, SystemError>>,
) {
    let Some(reply) = reject_if_shutting_down_sys(state, reply) else {
        return;
    };
    let trace = env.meta.trace;
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Other,
        Box::new(move |store, bus| {
            let res = store.create_session(cmd);
            let ok = res.is_ok();
            if let Ok(ref meta) = res {
                let evt_trace = trace
                    .with_session_id(meta.session_id.clone())
                    .with_root_session_id(meta.root_session_id.clone());
                bus.publish_event(&Envelope::new(
                    evt_trace,
                    SessionCreated {
                        session_id: meta.session_id.clone(),
                        root_session_id: meta.root_session_id.clone(),
                        folder_id: meta.folder_id.clone(),
                    },
                ));
            }
            reply.reply(res);
            ok
        }),
    );
}

fn handle_load(
    state: &mut SessionServiceState,
    env: Envelope<SessionLoad>,
    reply: ReplyHandle<Result<SessionLoadResult, SystemError>>,
) {
    let Some(reply) = reject_if_shutting_down_sys(state, reply) else {
        return;
    };
    let cmd = env.payload;
    state.dispatch_read(
        SessionMetricOp::Load,
        Box::new(move |reader| {
            let res = reader.load_session(&cmd);
            let ok = res.is_ok();
            reply.reply(res);
            ok
        }),
    );
}

fn handle_list(
    state: &mut SessionServiceState,
    env: Envelope<SessionList>,
    reply: ReplyHandle<Result<Vec<SessionMeta>, SystemError>>,
) {
    let Some(reply) = reject_if_shutting_down_sys(state, reply) else {
        return;
    };
    let cmd = env.payload;
    state.dispatch_read(
        SessionMetricOp::Other,
        Box::new(move |reader| {
            let res = reader.list_sessions(&cmd);
            let ok = res.is_ok();
            reply.reply(res);
            ok
        }),
    );
}

fn handle_rename(
    state: &mut SessionServiceState,
    env: Envelope<SessionRename>,
    reply: ReplyHandle<Result<SessionMeta, SessionOpError>>,
) {
    let Some(reply) = reject_if_shutting_down_op(state, reply) else {
        return;
    };
    let trace = env.meta.trace;
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Other,
        Box::new(move |store, bus| {
            let res = store.rename_session(cmd);
            let ok = res.is_ok();
            if let Ok(ref meta) = res {
                publish_meta_updated(bus, &trace, meta);
            }
            reply.reply(res);
            ok
        }),
    );
}

fn handle_move(
    state: &mut SessionServiceState,
    env: Envelope<SessionMove>,
    reply: ReplyHandle<Result<SessionMeta, SessionOpError>>,
) {
    let Some(reply) = reject_if_shutting_down_op(state, reply) else {
        return;
    };
    let trace = env.meta.trace;
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Other,
        Box::new(move |store, bus| {
            let res = store.move_session(cmd);
            let ok = res.is_ok();
            if let Ok(ref meta) = res {
                publish_meta_updated(bus, &trace, meta);
            }
            reply.reply(res);
            ok
        }),
    );
}

fn handle_delete(
    state: &mut SessionServiceState,
    env: Envelope<SessionDelete>,
    reply: ReplyHandle<Result<(), SessionOpError>>,
) {
    let Some(reply) = reject_if_shutting_down_op(state, reply) else {
        return;
    };
    let trace = env.meta.trace;
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Other,
        Box::new(move |store, bus| match store.delete_session(cmd) {
            Ok(outcome) => {
                for sid in outcome.affected_sessions {
                    let evt_trace = trace.clone().with_session_id(sid.clone());
                    bus.publish_event(&Envelope::new(
                        evt_trace,
                        SessionTrashChanged {
                            session_id: sid,
                            action: SessionTrashAction::Trashed,
                        },
                    ));
                }
                reply.reply(Ok(()));
                true
            }
            Err(err) => {
                reply.reply(Err(err));
                false
            }
        }),
    );
}

fn handle_restore(
    state: &mut SessionServiceState,
    env: Envelope<SessionRestore>,
    reply: ReplyHandle<Result<SessionMeta, SessionOpError>>,
) {
    let Some(reply) = reject_if_shutting_down_op(state, reply) else {
        return;
    };
    let trace = env.meta.trace;
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Other,
        Box::new(move |store, bus| {
            let res = store.restore_session(cmd);
            let ok = res.is_ok();
            if let Ok(ref meta) = res {
                let evt_trace = trace
                    .with_session_id(meta.session_id.clone())
                    .with_root_session_id(meta.root_session_id.clone());
                bus.publish_event(&Envelope::new(
                    evt_trace,
                    SessionTrashChanged {
                        session_id: meta.session_id.clone(),
                        action: SessionTrashAction::Restored,
                    },
                ));
            }
            reply.reply(res);
            ok
        }),
    );
}

fn handle_purge(
    state: &mut SessionServiceState,
    env: Envelope<SessionPurge>,
    reply: ReplyHandle<Result<(), SessionOpError>>,
) {
    let Some(reply) = reject_if_shutting_down_op(state, reply) else {
        return;
    };
    let trace = env.meta.trace;
    let cmd = env.payload;
    state.dispatch_write(
        SessionMetricOp::Purge,
        Box::new(move |store, bus| match store.purge_session(cmd) {
            Ok(outcome) => {
                for sid in outcome.affected_sessions {
                    let evt_trace = trace.clone().with_session_id(sid.clone());
                    bus.publish_event(&Envelope::new(
                        evt_trace,
                        SessionTrashChanged {
                            session_id: sid,
                            action: SessionTrashAction::Purged,
                        },
                    ));
                }
                reply.reply(Ok(()));
                true
            }
            Err(err) => {
                reply.reply(Err(err));
                false
            }
        }),
    );
}

fn publish_meta_updated(bus: &BusHandle, trace: &TraceContext, meta: &SessionMeta) {
    let evt_trace = trace
        .clone()
        .with_session_id(meta.session_id.clone())
        .with_root_session_id(meta.root_session_id.clone());
    bus.publish_event(&Envelope::new(
        evt_trace,
        SessionMetaUpdated {
            session_id: meta.session_id.clone(),
            title: meta.title.clone(),
            folder_id: meta.folder_id.clone(),
        },
    ));
}
