//! Integration tests for `vela-bus` routing, runtime lifecycle, and shutdown.

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use vela_protocol::contracts::control::{ShutdownPhase, ShutdownSignal};
use vela_protocol::{BusError, Command, Envelope, Event, EventDeliveryClass, TraceContext};

use crate::prelude_helpers::wait_until;
use vela_bus::{
    BusHandle, BusRuntime, DeliveryLane, MailboxConfig, ModuleId, ModuleSpec, OpcodeKind,
};

mod prelude_helpers {
    use std::time::{Duration, Instant};

    pub fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while !cond() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        true
    }
}

#[derive(Debug, Clone)]
struct DoubleCmd {
    value: u32,
}

impl Command for DoubleCmd {
    type Reply = u32;
}

#[derive(Debug, Clone)]
struct DropReplyCmd;

impl Command for DropReplyCmd {
    type Reply = String;
}

#[derive(Debug, Clone)]
struct CommitFinalCmd {
    label: String,
}

impl Command for CommitFinalCmd {
    type Reply = bool;
}

#[derive(Debug, Clone)]
struct DemoDeltaEvent {
    text: String,
}

impl Event for DemoDeltaEvent {
    fn delivery_class(&self) -> EventDeliveryClass {
        EventDeliveryClass::DroppableDelta
    }
}

#[test]
fn async_command_reply_correlation_and_event_broadcast() -> Result<(), Box<dyn Error>> {
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());

    let worker_id = ModuleId::new("worker")?;
    let caller_id = ModuleId::new("caller")?;

    let worker_reply_sum = Arc::new(AtomicUsize::new(0));
    let worker_reply_sum_ref = Arc::clone(&worker_reply_sum);
    let delta_seen = Arc::new(AtomicUsize::new(0));
    let delta_seen_ref = Arc::clone(&delta_seen);

    runtime.spawn_module(
        ModuleSpec::new(worker_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table| {
            let op = bus
                .register_command::<DoubleCmd>(&worker_id, mailbox.clone(), DeliveryLane::Normal)
                .unwrap_or_else(|_| bus.registry().command_opcode::<DoubleCmd>());
            table.on_command::<DoubleCmd>(op, |ctx, env, reply| {
                let evt = Envelope::new(
                    env.meta.trace.clone(),
                    DemoDeltaEvent {
                        text: format!("doubling {}", env.payload.value),
                    },
                );
                ctx.bus.publish_event(&evt);
                reply.reply(env.payload.value * 2);
            });
        },
    )?;

    let caller_mailbox = runtime.spawn_module(
        ModuleSpec::new(caller_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table| {
            let reply_op = bus.registry().reply_opcode::<DoubleCmd>();
            table.on_reply::<DoubleCmd>(reply_op, move |_ctx, env| {
                if let Ok(val) = env.payload {
                    worker_reply_sum_ref.fetch_add(val as usize, Ordering::SeqCst);
                }
            });

            let evt_op = bus.subscribe_event::<DemoDeltaEvent>(&caller_id, mailbox.clone());
            table.on_event::<DemoDeltaEvent>(evt_op, move |_ctx, env| {
                if env.payload.text.starts_with("doubling") {
                    delta_seen_ref.fetch_add(1, Ordering::SeqCst);
                }
            });
        },
    )?;

    let _msg_id_1 = bus.send_command(
        &caller_mailbox,
        Envelope::new(TraceContext::new(), DoubleCmd { value: 21 }),
    )?;
    let _msg_id_2 = bus.send_command(
        &caller_mailbox,
        Envelope::new(TraceContext::new(), DoubleCmd { value: 9 }),
    )?;

    assert!(wait_until(Duration::from_secs(1), || {
        worker_reply_sum.load(Ordering::SeqCst) == 60 && delta_seen.load(Ordering::SeqCst) == 2
    }));

    let report = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    assert_eq!(report.active_stopped.len(), 2);
    Ok(())
}

#[test]
fn dropped_reply_handle_notifies_caller_with_reply_dropped() -> Result<(), Box<dyn Error>> {
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());

    let buggy_id = ModuleId::new("buggy-worker")?;
    let caller_id = ModuleId::new("caller")?;
    let got_reply_dropped = Arc::new(AtomicBool::new(false));
    let got_reply_dropped_ref = Arc::clone(&got_reply_dropped);

    runtime.spawn_module(
        ModuleSpec::new(buggy_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_command::<DropReplyCmd>(
                &buggy_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<DropReplyCmd>(op, |_ctx, _env, reply| {
                    drop(reply);
                });
            }
        },
    )?;

    let caller_mailbox = runtime.spawn_module(
        ModuleSpec::new(caller_id, ShutdownPhase::Active),
        move |bus, _mailbox, table| {
            let reply_op = bus.registry().reply_opcode::<DropReplyCmd>();
            table.on_reply::<DropReplyCmd>(reply_op, move |_ctx, env| {
                if matches!(env.payload, Err(BusError::ReplyDropped { .. })) {
                    got_reply_dropped_ref.store(true, Ordering::SeqCst);
                }
            });
        },
    )?;

    bus.send_command(
        &caller_mailbox,
        Envelope::new(TraceContext::new(), DropReplyCmd),
    )?;

    assert!(wait_until(Duration::from_secs(1), || {
        got_reply_dropped.load(Ordering::SeqCst)
    }));

    let report = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

#[test]
fn two_phase_shutdown_drains_active_before_passive() -> Result<(), Box<dyn Error>> {
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());

    let passive_id = ModuleId::new("session")?;
    let active_id = ModuleId::new("orchestrator")?;
    let passive_committed = Arc::new(AtomicBool::new(false));
    let passive_committed_ref = Arc::clone(&passive_committed);
    let active_saw_ack = Arc::new(AtomicBool::new(false));
    let active_saw_ack_ref = Arc::clone(&active_saw_ack);

    runtime.spawn_module(
        ModuleSpec::new(passive_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_command::<CommitFinalCmd>(
                &passive_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<CommitFinalCmd>(op, move |_ctx, env, reply| {
                    if env.payload.label == "final-step" {
                        passive_committed_ref.store(true, Ordering::SeqCst);
                    }
                    reply.reply(true);
                });
            }
        },
    )?;

    runtime.spawn_module(
        ModuleSpec::new(active_id, ShutdownPhase::Active),
        move |bus, _mailbox, table| {
            let shutdown_op = bus.registry().control_opcode::<ShutdownSignal>();
            table.on_control::<ShutdownSignal>(shutdown_op, |ctx, _env| {
                let _ = ctx.bus.send_command(
                    &ctx.mailbox,
                    Envelope::new(
                        TraceContext::new(),
                        CommitFinalCmd {
                            label: "final-step".to_owned(),
                        },
                    ),
                );
            });

            let commit_reply_op = bus.registry().reply_opcode::<CommitFinalCmd>();
            table.on_reply::<CommitFinalCmd>(commit_reply_op, move |ctx, env| {
                if env.payload == Ok(true) {
                    active_saw_ack_ref.store(true, Ordering::SeqCst);
                    ctx.request_stop();
                }
            });
        },
    )?;

    let report = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    assert_eq!(report.timed_out.len(), 0);
    assert!(passive_committed.load(Ordering::SeqCst));
    assert!(active_saw_ack.load(Ordering::SeqCst));
    assert_eq!(report.active_stopped.len(), 1);
    assert_eq!(report.passive_stopped.len(), 1);
    Ok(())
}

fn mount_echo_plugin(
    runtime: &mut BusRuntime,
    plugin_id: &ModuleId,
) -> Result<vela_bus::MailboxSender, BusError> {
    let init_id = plugin_id.clone();
    runtime.mount_plugin(
        plugin_id.clone(),
        MailboxConfig::default(),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_dynamic_command(
                &init_id,
                "plugin.echo.ping",
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_dynamic_command(op, |_ctx, env, reply| {
                    if let Ok(input) = env.payload.downcast::<String>() {
                        reply.reply(Box::new(format!("pong:{input}")));
                    }
                });
            }
        },
    )
}

#[test]
fn dynamic_plugin_mount_unmount_and_conflict_rejection() -> Result<(), Box<dyn Error>> {
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());

    let plugin_a = ModuleId::new("plugin.echo")?;
    let plugin_b = ModuleId::new("plugin.other")?;
    let plugin_a_mailbox = mount_echo_plugin(&mut runtime, &plugin_a)?;

    // Same command cannot be claimed twice.
    let conflict = bus.register_dynamic_command(
        &plugin_b,
        "plugin.echo.ping",
        plugin_a_mailbox,
        DeliveryLane::Normal,
    );
    assert!(matches!(conflict, Err(BusError::OpcodeConflict { .. })));

    let op_first = bus
        .registry()
        .lookup_dynamic("plugin.echo.ping")
        .ok_or("missing dynamic opcode")?;
    assert_eq!(op_first.kind(), OpcodeKind::Command);

    let caller_id = ModuleId::new("caller")?;
    let reply_text = Arc::new(std::sync::Mutex::new(String::new()));
    let reply_text_ref = Arc::clone(&reply_text);
    let reply_op = bus
        .registry()
        .register_or_get_static::<String>(OpcodeKind::Reply);

    let caller_mailbox = runtime.spawn_module(
        ModuleSpec::new(caller_id, ShutdownPhase::Active),
        move |_bus, _mailbox, table| {
            table.on_dynamic_event(reply_op, move |_ctx, env| {
                if let Ok(res) = env
                    .payload
                    .downcast::<Result<Box<dyn std::any::Any + Send + Sync>, BusError>>()
                    && let Ok(inner) = *res
                    && let Ok(text) = inner.downcast::<String>()
                    && let Ok(mut guard) = reply_text_ref.lock()
                {
                    *guard = *text;
                }
            });
        },
    )?;

    bus.send_dynamic_command(
        op_first,
        reply_op,
        &caller_mailbox,
        Envelope::new(TraceContext::new(), Box::new("hello".to_owned())),
    )?;

    assert!(wait_until(Duration::from_secs(1), || {
        reply_text.lock().is_ok_and(|g| g.as_str() == "pong:hello")
    }));

    runtime.unmount_plugin(&plugin_a, Duration::from_secs(1))?;
    assert!(bus.registry().lookup_dynamic("plugin.echo.ping").is_none());

    let send_after_unmount = bus.send_dynamic_command(
        op_first,
        reply_op,
        &caller_mailbox,
        Envelope::new(TraceContext::new(), Box::new("hello".to_owned())),
    );
    assert!(matches!(
        send_after_unmount,
        Err(BusError::NoHandler { .. })
    ));

    let report = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

#[test]
fn slow_handler_warning_counter_increments() -> Result<(), Box<dyn Error>> {
    let bus = BusHandle::new();
    let mut runtime =
        BusRuntime::new(bus.clone()).with_slow_handler_threshold(Duration::from_millis(2));

    let slow_id = ModuleId::new("slow-mod")?;
    runtime.spawn_module(
        ModuleSpec::new(slow_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table| {
            if let Ok(op) =
                bus.register_command::<DoubleCmd>(&slow_id, mailbox.clone(), DeliveryLane::Normal)
            {
                table.on_command::<DoubleCmd>(op, |_ctx, env, reply| {
                    std::thread::sleep(Duration::from_millis(12));
                    reply.reply(env.payload.value * 2);
                });
            }
        },
    )?;

    let doubled = bus.send_command_wait(
        Envelope::new(TraceContext::new(), DoubleCmd { value: 5 }),
        Duration::from_secs(1),
    )?;
    assert_eq!(doubled, 10);
    assert!(wait_until(Duration::from_secs(1), || {
        runtime.slow_handler_warnings() >= 1
    }));

    let report = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}
