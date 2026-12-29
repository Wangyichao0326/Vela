//! Integration tests for Mode B plugin registration, discovery, Bus degradation,
//! in-flight unregistration, and cancel/timeout grace settlement.

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::json;
use vela_bus::{BusHandle, BusRuntime, DeliveryLane, DynamicReplyHandle, MailboxConfig, ModuleId};
use vela_protocol::contracts::tool::{
    ToolExecute, ToolInvoke, ToolInvokeReply, ToolRegister, ToolRegisterError, ToolUnregister,
    ToolUnregisterTarget,
};
use vela_protocol::{
    CancellationToken, Envelope, JsonSchema, ModelErrorCode, Opcode, ToolArguments, ToolCall,
    ToolCallId, ToolFilter, ToolOutcome, ToolRiskLevel, ToolSchema, TraceContext,
};

use vela_tool::{ToolModuleConfig, spawn_tool_module};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vela-tool-modeb-{prefix}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn echo_schema(name: &str) -> ToolSchema {
    ToolSchema {
        name: name.to_owned(),
        description: format!("Plugin tool `{name}`"),
        parameters_schema: JsonSchema::new(json!({
            "type": "object",
            "properties": {
                "msg": { "type": "string" }
            },
            "required": ["msg"],
            "additionalProperties": false
        })),
    }
}

fn register_plugin_tool(
    bus: &BusHandle,
    owner: &str,
    name: &str,
    target_opcode: Opcode,
) -> Result<Result<(), ToolRegisterError>, Box<dyn Error>> {
    let reply = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            ToolRegister {
                owner_id: owner.to_owned(),
                schema: echo_schema(name),
                risk_level: ToolRiskLevel::ReadOnly,
                target_opcode,
                default_timeout_ms: Some(1_000),
            },
        ),
        Duration::from_secs(2),
    )?;
    Ok(reply)
}

fn exec_simple(
    bus: &BusHandle,
    name: &str,
    args: serde_json::Value,
) -> Result<ToolOutcome, Box<dyn Error>> {
    let res = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            ToolExecute {
                expected_extension: None,
                caller_model_id: None,
                tool_call: ToolCall {
                    id: ToolCallId::new("c-modeb")?,
                    name: name.to_owned(),
                    arguments: ToolArguments::Valid(args),
                },
                tool_allowlist: ToolFilter::All,
                timeout_override_ms: None,
                cancellation: CancellationToken::new(),
            },
        ),
        Duration::from_secs(2),
    )??;
    Ok(res.outcome)
}

fn mount_fetch_plugin(
    runtime: &mut BusRuntime,
    bus: &BusHandle,
) -> Result<(ModuleId, Opcode), Box<dyn Error>> {
    let plugin_id = ModuleId::new("plugin.web")?;
    let pid_copy = plugin_id.clone();
    runtime.mount_plugin(
        plugin_id.clone(),
        MailboxConfig::default(),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_dynamic_command(
                &pid_copy,
                "plugin.web.fetch",
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_dynamic_command(op, |_ctx, env, reply| {
                    if let Ok(invoke) = env.payload.downcast::<ToolInvoke>() {
                        let msg = if invoke.tool_name == "web_search" {
                            invoke.arguments.to_string()
                        } else {
                            invoke.arguments["msg"].as_str().unwrap_or("").to_owned()
                        };
                        reply.reply(Box::new(ToolInvokeReply {
                            dispatch_id: invoke.dispatch_id,
                            outcome: ToolOutcome::Success {
                                report: None,
                                content: format!("fetched:{msg}"),
                                metadata: None,
                            },
                        }));
                    }
                });
            }
        },
    )?;
    let op = bus
        .registry()
        .lookup_dynamic("plugin.web.fetch")
        .ok_or("missing plugin opcode")?;
    Ok((plugin_id, op))
}

fn update_search_backend(
    bus: &BusHandle,
    target_opcode: Opcode,
    route: Option<&str>,
    timeout_ms: u64,
) -> Result<(), Box<dyn Error>> {
    use vela_protocol::contracts::config::WebSearchConfig;
    use vela_protocol::contracts::tool::WebSearchBackends;

    let config = route.map_or(WebSearchConfig::Off, |model| WebSearchConfig::Tool {
        model: Some(model.into()),
        timeout_ms,
    });
    bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            WebSearchBackends {
                models: vec!["a:first".into(), "b:second".into()],
                target_opcode,
                config,
            },
        ),
        Duration::from_secs(2),
    )??;
    Ok(())
}

#[test]
fn web_search_owns_its_schema_and_binds_only_the_selected_backend() -> Result<(), Box<dyn Error>> {
    use vela_protocol::contracts::tool::{WEB_SEARCH, WebSearchRequest};

    let tmp = TempDir::new("search")?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _tool = spawn_tool_module(&mut runtime, ToolModuleConfig::new(&tmp.path), vec![])?;
    let (_, op) = mount_fetch_plugin(&mut runtime, &bus)?;
    assert!(register_plugin_tool(&bus, "plugin.web", WEB_SEARCH, op)?.is_err());
    for route in ["a:first", "b:second"] {
        update_search_backend(&bus, op, Some(route), 1_000)?;
        let ToolOutcome::Success { content, .. } =
            exec_simple(&bus, WEB_SEARCH, json!({"query":"Rust 文档"}))?
        else {
            return Err("missing search result".into());
        };
        let request: WebSearchRequest =
            serde_json::from_str(content.strip_prefix("fetched:").ok_or("wrong handler")?)?;
        assert_eq!(request.model, route);
        assert_eq!(request.query, "Rust 文档");
    }
    for args in [
        json!({"query":"   "}),
        json!({"query":"rust","model":"a:first"}),
        json!({"query":"a".repeat(2049)}),
    ] {
        assert!(matches!(
            exec_simple(&bus, WEB_SEARCH, args)?,
            ToolOutcome::Error {
                code: ModelErrorCode::InvalidToolArgs,
                ..
            }
        ));
    }
    runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn mode_b_registration_conflicts_and_invalid_schema() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("reg")?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = spawn_tool_module(&mut runtime, ToolModuleConfig::new(&tmp.path), Vec::new())?;
    let (_plugin_id, op) = mount_fetch_plugin(&mut runtime, &bus)?;

    assert!(register_plugin_tool(&bus, "plugin.web", "web_fetch", op)?.is_ok());
    let dup = register_plugin_tool(&bus, "plugin.web", "web_fetch", op)?;
    assert!(matches!(dup, Err(ToolRegisterError::DuplicateTool { .. })));

    let bad_schema = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            ToolRegister {
                owner_id: "plugin.web".to_owned(),
                schema: ToolSchema {
                    name: "broken_tool".to_owned(),
                    description: "bad".to_owned(),
                    parameters_schema: JsonSchema::new(json!("not-an-object")),
                },
                risk_level: ToolRiskLevel::ReadOnly,
                target_opcode: op,
                default_timeout_ms: None,
            },
        ),
        Duration::from_secs(2),
    )?;
    assert!(matches!(
        bad_schema,
        Err(ToolRegisterError::InvalidSchema { .. })
    ));

    let report = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

#[test]
fn mode_b_discovery_execution_and_unmount_degradation() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("exec")?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let handle = spawn_tool_module(&mut runtime, ToolModuleConfig::new(&tmp.path), Vec::new())?;
    let (plugin_id, op) = mount_fetch_plugin(&mut runtime, &bus)?;

    register_plugin_tool(&bus, "plugin.web", "web_fetch", op)??;

    let ToolOutcome::Success {
        content: disc_out, ..
    } = exec_simple(&bus, "discover_tools", json!({ "query": "web fetch" }))?
    else {
        return Err("expected discover success".into());
    };
    assert!(disc_out.contains("web_fetch"));
    let page: vela_protocol::contracts::tool::DiscoveryPage = serde_json::from_str(&disc_out)?;
    assert_eq!(page.tools.len(), 1);
    assert_eq!(page.tools[0].name, "web_fetch");
    assert!(page.tools[0].parameters_schema.as_value()["properties"]["msg"].is_object());

    let ToolOutcome::Success {
        content: exec_out, ..
    } = exec_simple(&bus, "web_fetch", json!({ "msg": "docs" }))?
    else {
        return Err("expected mode B success".into());
    };
    assert_eq!(exec_out, "fetched:docs");
    assert_eq!(handle.metrics().mode_b_tools, 1);

    runtime.unmount_plugin(&plugin_id, Duration::from_secs(1))?;
    let after_unmount = exec_simple(&bus, "web_fetch", json!({ "msg": "docs" }))?;
    assert!(matches!(
        after_unmount,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolNotFound,
            ..
        }
    ));

    let report = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

#[test]
fn approval_cannot_be_reused_by_replaced_plugin() -> Result<(), Box<dyn Error>> {
    use vela_protocol::contracts::tool::ToolList;
    let tmp = TempDir::new("replacement")?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = spawn_tool_module(&mut runtime, ToolModuleConfig::new(&tmp.path), Vec::new())?;
    let (_, op) = mount_fetch_plugin(&mut runtime, &bus)?;
    let timeout = Duration::from_secs(2);
    let name = "web_fetch";
    register_plugin_tool(&bus, "original", name, op)??;
    let approved = bus
        .send_command_wait(
            Envelope::new(TraceContext::new(), ToolList::default()),
            timeout,
        )??
        .into_iter()
        .find(|t| t.schema.name == name)
        .ok_or("missing registration")?;
    bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            ToolUnregister {
                target: ToolUnregisterTarget::ByName(name.into()),
            },
        ),
        timeout,
    )??;
    register_plugin_tool(&bus, "replacement", name, op)??;
    let result = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            ToolExecute {
                expected_extension: Some(Box::new(approved)),
                caller_model_id: None,
                tool_call: ToolCall {
                    id: ToolCallId::new("stale")?,
                    name: name.into(),
                    arguments: ToolArguments::Valid(json!({"msg":"docs"})),
                },
                tool_allowlist: ToolFilter::All,
                timeout_override_ms: None,
                cancellation: CancellationToken::new(),
            },
        ),
        timeout,
    )??;
    assert!(matches!(
        result.outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolNotFound,
            ..
        }
    ));
    assert_eq!(runtime.shutdown_graceful(timeout, timeout).timed_out, []);
    Ok(())
}

#[test]
fn mode_b_dropped_reply_degrades_to_tier_one() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("drop")?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = spawn_tool_module(&mut runtime, ToolModuleConfig::new(&tmp.path), Vec::new())?;

    let drop_id = ModuleId::new("plugin.dropper")?;
    let drop_id_copy = drop_id.clone();
    runtime.mount_plugin(
        drop_id,
        MailboxConfig::default(),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_dynamic_command(
                &drop_id_copy,
                "plugin.drop.op",
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_dynamic_command(op, |_ctx, _env, reply| drop(reply));
            }
        },
    )?;
    let op_drop = bus
        .registry()
        .lookup_dynamic("plugin.drop.op")
        .ok_or("missing drop op")?;
    register_plugin_tool(&bus, "plugin.dropper", "drop_tool", op_drop)??;

    let drop_res = exec_simple(&bus, "drop_tool", json!({ "msg": "x" }))?;
    assert!(matches!(
        drop_res,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolExecFailed,
            ..
        }
    ));

    let report = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

#[test]
fn mode_b_inflight_unregister_settles_with_tool_not_found() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("unreg")?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = spawn_tool_module(&mut runtime, ToolModuleConfig::new(&tmp.path), Vec::new())?;

    let stall_id = ModuleId::new("plugin.stall")?;
    let stall_id_copy = stall_id.clone();
    let held_replies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let held_ref = Arc::clone(&held_replies);
    runtime.mount_plugin(
        stall_id,
        MailboxConfig::default(),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_dynamic_command(
                &stall_id_copy,
                "plugin.stall.op",
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_dynamic_command(op, move |_ctx, _env, reply| {
                    if let Ok(mut g) = held_ref.lock() {
                        g.push(reply);
                    }
                });
            }
        },
    )?;
    let op_stall = bus
        .registry()
        .lookup_dynamic("plugin.stall.op")
        .ok_or("missing stall op")?;
    register_plugin_tool(&bus, "plugin.stall", "stall_tool", op_stall)??;

    let bus_exec = bus.clone();
    let call_id = ToolCallId::new("c-stall")?;
    let waiter = std::thread::spawn(move || {
        bus_exec.send_command_wait(
            Envelope::new(
                TraceContext::new(),
                ToolExecute {
                    expected_extension: None,
                    caller_model_id: None,
                    tool_call: ToolCall {
                        id: call_id,
                        name: "stall_tool".to_owned(),
                        arguments: ToolArguments::Valid(json!({ "msg": "wait" })),
                    },
                    tool_allowlist: ToolFilter::All,
                    timeout_override_ms: Some(5_000),
                    cancellation: CancellationToken::new(),
                },
            ),
            Duration::from_secs(2),
        )
    });

    std::thread::sleep(Duration::from_millis(40));
    let removed = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            ToolUnregister {
                target: ToolUnregisterTarget::ByOwner("plugin.stall".to_owned()),
            },
        ),
        Duration::from_secs(2),
    )??;
    assert_eq!(removed, 1);

    let stall_res = waiter.join().map_err(|_| "waiter panicked")???;
    assert!(matches!(
        stall_res.outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolNotFound,
            ..
        }
    ));

    let report = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

#[test]
fn mode_b_timeout_triggers_grace_expiry_when_plugin_unresponsive() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("grace")?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = spawn_tool_module(
        &mut runtime,
        ToolModuleConfig::new(&tmp.path).with_mode_b_cancel_grace_ms(50),
        Vec::new(),
    )?;

    let hang_id = ModuleId::new("plugin.hang")?;
    let hang_id_copy = hang_id.clone();
    let held_replies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let held_ref = Arc::clone(&held_replies);
    runtime.mount_plugin(
        hang_id,
        MailboxConfig::default(),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_dynamic_command(
                &hang_id_copy,
                "plugin.hang.op",
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_dynamic_command(op, move |_ctx, _env, reply| {
                    if let Ok(mut g) = held_ref.lock() {
                        g.push(reply);
                    }
                });
            }
        },
    )?;
    let op_hang = bus
        .registry()
        .lookup_dynamic("plugin.hang.op")
        .ok_or("missing hang op")?;
    register_plugin_tool(&bus, "plugin.hang", "hang_tool", op_hang)??;

    let res = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            ToolExecute {
                expected_extension: None,
                caller_model_id: None,
                tool_call: ToolCall {
                    id: ToolCallId::new("c-hang")?,
                    name: "hang_tool".to_owned(),
                    arguments: ToolArguments::Valid(json!({ "msg": "slow" })),
                },
                tool_allowlist: ToolFilter::All,
                timeout_override_ms: Some(40),
                cancellation: CancellationToken::new(),
            },
        ),
        Duration::from_secs(2),
    )??;
    assert!(matches!(
        res.outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolTimedOut,
            ..
        }
    ));

    let report = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

type Held = Arc<std::sync::Mutex<Vec<(u64, DynamicReplyHandle)>>>;

/// Mounts a plugin that holds every invocation until the test answers it.
fn mount_cooperative(
    prefix: &str,
    grace_ms: u64,
) -> Result<(TempDir, BusHandle, BusRuntime, Held), Box<dyn Error>> {
    let tmp = TempDir::new(prefix)?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = spawn_tool_module(
        &mut runtime,
        ToolModuleConfig::new(&tmp.path).with_mode_b_cancel_grace_ms(grace_ms),
        Vec::new(),
    )?;

    let held: Held = Arc::new(std::sync::Mutex::new(Vec::new()));
    let held_ref = Arc::clone(&held);
    let coop_id = ModuleId::new("plugin.coop")?;
    let coop_id_copy = coop_id.clone();
    runtime.mount_plugin(
        coop_id,
        MailboxConfig::default(),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_dynamic_command(
                &coop_id_copy,
                "plugin.coop.op",
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_dynamic_command(op, move |_ctx, env, reply| {
                    if let Ok(invoke) = env.payload.downcast::<ToolInvoke>()
                        && let Ok(mut g) = held_ref.lock()
                    {
                        g.push((invoke.dispatch_id, reply));
                    }
                });
            }
        },
    )?;
    let op = bus
        .registry()
        .lookup_dynamic("plugin.coop.op")
        .ok_or("missing coop op")?;
    register_plugin_tool(&bus, "plugin.coop", "coop_tool", op)??;
    Ok((tmp, bus, runtime, held))
}

/// Answers the held invocation the way a cooperative plugin answers a cancellation.
fn answer(held: &Held, code: ModelErrorCode) -> Result<(), Box<dyn Error>> {
    let pending = held.lock().map_err(|_| "held replies poisoned")?.pop();
    let Some((dispatch_id, reply)) = pending else {
        return Err("plugin reply was not held".into());
    };
    reply.reply(Box::new(ToolInvokeReply {
        dispatch_id,
        outcome: ToolOutcome::Error {
            report: None,
            code,
            message: "transport cancelled the call".to_owned(),
            retryable: false,
        },
    }));
    Ok(())
}

fn call_coop(
    bus: &BusHandle,
    id: ToolCallId,
    timeout_override_ms: Option<u64>,
    cancellation: CancellationToken,
) -> std::thread::JoinHandle<Result<ToolOutcome, String>> {
    let bus = bus.clone();
    std::thread::spawn(move || {
        let reply = bus
            .send_command_wait(
                Envelope::new(
                    TraceContext::new(),
                    ToolExecute {
                        expected_extension: None,
                        caller_model_id: None,
                        tool_call: ToolCall {
                            id,
                            name: "coop_tool".to_owned(),
                            arguments: ToolArguments::Valid(json!({ "msg": "x" })),
                        },
                        tool_allowlist: ToolFilter::All,
                        timeout_override_ms,
                        cancellation,
                    },
                ),
                Duration::from_secs(3),
            )
            .map_err(|error| format!("{error:?}"))?;
        reply
            .map(|result| result.outcome)
            .map_err(|error| format!("{error:?}"))
    })
}

fn stop(mut runtime: BusRuntime) {
    let report = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
}

#[test]
fn search_rebind_cancels_without_invalidating_the_tool_list() -> Result<(), Box<dyn Error>> {
    use vela_protocol::contracts::tool::{ToolRegistryChanged, WEB_SEARCH};

    let (_tmp, bus, mut runtime, held) = mount_cooperative("rebind", 400)?;
    let target_opcode = bus
        .registry()
        .lookup_dynamic("plugin.coop.op")
        .ok_or("missing coop op")?;
    let observer = ModuleId::new("registry.observer")?;
    let (tx, rx) = std::sync::mpsc::channel();
    runtime.mount_plugin(
        observer.clone(),
        MailboxConfig::default(),
        move |bus, mailbox, table| {
            let op = bus.subscribe_event::<ToolRegistryChanged>(&observer, mailbox.clone());
            table.on_event::<ToolRegistryChanged>(op, move |_, env| {
                let _ = tx.send(env.meta.trace.run_id.is_some());
            });
        },
    )?;
    let update = |route, timeout_ms| update_search_backend(&bus, target_opcode, route, timeout_ms);
    // A tagged event on the same queue fences all prior registry notifications.
    let check_changes = |expected: usize| -> Result<(), Box<dyn Error>> {
        let trace = TraceContext::new().with_run_id(vela_protocol::RunId::new("fence")?);
        bus.publish_event(&Envelope::new(trace, ToolRegistryChanged));
        let mut count = 0;
        while !rx.recv_timeout(Duration::from_secs(2))? {
            count += 1;
        }
        assert_eq!(count, expected);
        Ok(())
    };

    update(Some("a:first"), 5_000)?;
    check_changes(1)?;
    for (current, next, code, reason, changes) in [
        (
            "a:first",
            Some("b:second"),
            ModelErrorCode::ToolCancelled,
            "backend changed",
            0,
        ),
        (
            "b:second",
            None,
            ModelErrorCode::ToolNotFound,
            "unregistered",
            1,
        ),
    ] {
        let caller = bus.clone();
        let waiter = std::thread::spawn(move || {
            exec_simple(&caller, WEB_SEARCH, json!({"query":"Rust"})).map_err(|e| e.to_string())
        });
        let start = std::time::Instant::now();
        while held.lock().map_err(|_| "held replies poisoned")?.is_empty() {
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "search did not start"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        update(Some(current), 6_000)?;
        update(next, 5_000)?;
        let outcome = waiter.join().map_err(|_| "waiter panicked")??;
        assert!(
            matches!(&outcome, ToolOutcome::Error { code: actual, message, .. }
            if *actual == code && message.contains(reason)),
            "{outcome:?}"
        );
        answer(&held, ModelErrorCode::ToolCancelled)?;
        check_changes(changes)?;
    }
    stop(runtime);
    Ok(())
}

#[test]
fn mode_b_expired_deadline_reports_timeout_despite_cancel_reply() -> Result<(), Box<dyn Error>> {
    let (_tmp, bus, runtime, held) = mount_cooperative("deadline", 400)?;
    let waiter = call_coop(
        &bus,
        ToolCallId::new("c-deadline")?,
        Some(40),
        CancellationToken::new(),
    );
    std::thread::sleep(Duration::from_millis(120));
    answer(&held, ModelErrorCode::ToolCancelled)?;
    let outcome = waiter.join().map_err(|_| "waiter panicked")??;
    assert!(matches!(
        outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolTimedOut,
            ..
        }
    ));
    stop(runtime);
    Ok(())
}

#[test]
fn mode_b_cancel_without_deadline_keeps_tool_cancelled() -> Result<(), Box<dyn Error>> {
    let (_tmp, bus, runtime, held) = mount_cooperative("cancel", 400)?;
    let token = CancellationToken::new();
    let trigger = token.clone();
    let waiter = call_coop(&bus, ToolCallId::new("c-cancel")?, Some(3_000), token);
    std::thread::sleep(Duration::from_millis(60));
    trigger.cancel();
    std::thread::sleep(Duration::from_millis(40));
    answer(&held, ModelErrorCode::ToolCancelled)?;
    let outcome = waiter.join().map_err(|_| "waiter panicked")??;
    assert!(matches!(
        outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolCancelled,
            ..
        }
    ));
    stop(runtime);
    Ok(())
}
