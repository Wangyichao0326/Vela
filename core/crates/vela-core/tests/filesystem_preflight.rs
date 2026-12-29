//! End-to-end internal preflight with real Tool, Policy and Orchestrator services.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

use serde_json::json;
use vela_bus::{
    BusHandle, BusRuntime, DeliveryLane, DispatchTable, ModuleContext, ModuleId, ModuleSpec,
};
use vela_orchestrator::{OrchestratorModuleConfig, spawn_orchestrator_module};
use vela_policy::{PolicyModuleConfig, spawn_policy_module};
use vela_protocol::contracts::config::{
    ConfigGetPolicyRules, ConfigGetProfile, ConfigSection, ConfigUpdated, PolicyStaticConfig,
};
use vela_protocol::contracts::context::ContextAssemble;
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::filesystem::{
    AdmitFilesystem, AuthorizeFilesystem, CompileFilesystem, FilesystemScope, PreflightFilesystem,
};
use vela_protocol::contracts::orchestrator::RunStart;
use vela_protocol::contracts::policy::{ApprovalRequired, ApprovalSubmit, ApprovalSubmitError};
use vela_protocol::contracts::session::{
    SessionAppendUserMessage, SessionFinishRun, SessionLoad, SessionLoadResult, SessionMeta,
};
use vela_protocol::contracts::tool::{ToolExecute, ToolList};
use vela_protocol::{
    ApprovalDecision, ApprovalScope, CancellationToken, ConversationMessage, Envelope, JsonValue,
    ModelErrorCode, ModelOptions, PolicyMode, ProfileId, ProfileSnapshot, RunId, SessionId,
    StepIndex, ToolArguments, ToolCall, ToolCallId, ToolFilter, ToolOutcome, TraceContext,
};
use vela_tool::{ToolModuleConfig, spawn_tool_module};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const WAIT: Duration = Duration::from_secs(3);

fn call(ops: &JsonValue) -> TestResult<ToolCall> {
    Ok(ToolCall {
        id: ToolCallId::new("same-id")?,
        name: "files".into(),
        arguments: ToolArguments::Valid(json!({"ops": ops})),
    })
}

fn metadata(session: SessionId, root: &Path) -> SessionMeta {
    SessionMeta {
        busy_elsewhere: false,
        session_id: session.clone(),
        root_session_id: session,
        title: None,
        folder_id: None,
        parent_session_id: None,
        parent_run_id: None,
        working_directory: root.to_owned(),
        default_profile_id: None,
        next_seq: 1,
        created_at: SystemTime::now(),
        updated_at: SystemTime::now(),
        deleted_at: None,
        trash_batch_id: None,
    }
}

// Hold the first context request so the internal probe has a stable live step.
fn peers(
    runtime: &mut BusRuntime,
    root: PathBuf,
    paged: bool,
) -> TestResult<mpsc::Receiver<ApprovalRequired>> {
    let id = ModuleId::new("filesystem-fixture")?;
    let (tx, rx) = mpsc::channel();
    let profile = ProfileSnapshot {
        profile_id: ProfileId::new("test")?,
        config_revision: 1,
        system_prompt: String::new(),
        model_id: "test".into(),
        tool_allowlist: if paged {
            ToolFilter::Allow(["files", "shell", "edit"].map(String::from).into())
        } else {
            ToolFilter::All
        },
        policy_mode: PolicyMode::Interactive,
        max_steps: if paged { 12 } else { 2 },
        model_options: ModelOptions::default(),
    };
    runtime.spawn_module(
        ModuleSpec::new(id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            let op = bus.subscribe_event::<ApprovalRequired>(&id, mailbox.clone());
            table.on_event::<ApprovalRequired>(op, move |_, env| {
                let _ = tx.send(env.payload);
            });
            macro_rules! route {
                ($cmd:ty, $handler:expr) => {
                    if let Ok(op) =
                        bus.register_command::<$cmd>(&id, mailbox.clone(), DeliveryLane::Normal)
                    {
                        table.on_command::<$cmd>(op, $handler);
                    }
                };
            }
            route!(ConfigGetProfile, move |_, _, r| r
                .reply(Ok(profile.clone())));
            route!(ConfigGetPolicyRules, |_, _, r| r.reply(Ok(
                PolicyStaticConfig {
                    revision: 2,
                    deny: vec!["tool:files".into()],
                    ..PolicyStaticConfig::default()
                }
            )));
            route!(SessionLoad, move |_, env, r| r.reply(Ok(
                SessionLoadResult {
                    prompt: None,
                    meta: metadata(env.payload.session_id, &root),
                    latest_seq: 0,
                    latest_run: None,
                    entries: vec![],
                }
            )));
            route!(SessionAppendUserMessage, |_, _, r| r.reply(Ok(1)));
            route!(SessionFinishRun, |_, _, r| r.reply(Ok(())));
            if paged {
                return;
            }
            let mut pending = None;
            route!(ContextAssemble, move |_, _, r| {
                pending.replace(r);
            });
        },
    )?;
    Ok(rx)
}

fn start(
    rt: &mut BusRuntime,
    root: &Path,
) -> TestResult<(TraceContext, mpsc::Receiver<ApprovalRequired>)> {
    let events = peers(rt, root.to_owned(), false)?;
    spawn_tool_module(rt, ToolModuleConfig::new(root), vec![])?;
    spawn_policy_module(
        rt,
        PolicyModuleConfig::default(),
        PolicyStaticConfig {
            revision: 1,
            allow: vec!["tool:files".into()],
            protected_paths: vec!["private-target".into()],
            deny: vec!["path:restricted".into()],
        },
    )?;
    spawn_orchestrator_module(rt, OrchestratorModuleConfig::default())?;
    Ok((start_run(rt)?, events))
}

fn start_run(rt: &BusRuntime) -> TestResult<TraceContext> {
    let run = rt.bus().send_command_wait(
        Envelope::new(
            TraceContext::new(),
            RunStart {
                session_id: SessionId::new("session")?,
                input: ConversationMessage::user_text("preflight"),
                profile_id: None,
                policy_mode: None,
                root_session_id: None,
                parent_run_id: None,
            },
        ),
        WAIT,
    )??;
    let trace = TraceContext::new()
        .with_session_id(run.session_id)
        .with_root_session_id(run.root_session_id)
        .with_run_id(run.run_id)
        .with_step_index(StepIndex::FIRST);
    Ok(trace)
}

#[test]
fn orchestrates_only_internal_preflight_and_denies_before_prompting() -> TestResult {
    let temp = tempfile::tempdir()?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    let (trace, events) = start(&mut rt, temp.path())?;
    let list = bus.send_command_wait(Envelope::new(trace.clone(), ToolList::default()), WAIT)??;
    assert_eq!(
        vela_protocol::contracts::filesystem::FILESYSTEM_SUPPORTED,
        list.iter().any(|d| matches!(
            (d.schema.name.as_str(), d.mode),
            (
                "files" | "edit",
                vela_protocol::contracts::tool::ToolExecutionMode::FilesystemPlan
            )
        ))
    );
    let valid = call(&json!([
        {"op":"list","id":"root","path":"."},
        {"op":"search","id":"q","path":"src","query":"needle"},
        {"op":"context","id":"m","from":"q","context":2},
        {"op":"read","id":"r","path":"missing","ranges":[[1,2]]}
    ]))?;
    let ordinary = bus.send_command_wait(
        Envelope::new(
            trace.clone(),
            ToolExecute {
                expected_extension: None,
                caller_model_id: None,
                tool_call: valid.clone(),
                tool_allowlist: ToolFilter::All,
                timeout_override_ms: None,
                cancellation: CancellationToken::new(),
            },
        ),
        WAIT,
    )??;
    assert!(matches!(
        ordinary.outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolNotFound,
            ..
        }
    ));
    let preflight =
        |c| bus.send_command_wait(Envelope::new(trace.clone(), PreflightFilesystem(c)), WAIT);
    assert_eq!(preflight(valid.clone())???, 1);
    let denied = call(&json!([
        {"op":"search","id":"a","path":"src","query":"private-query"},
        {"op":"read","id":"b","path":"private-target","ranges":[[1,2]]}
    ]))?;
    let err = preflight(denied)??.err().ok_or("expected refusal")?;
    assert_eq!(err.code, ModelErrorCode::PolicyDenied);
    assert!(err.message.contains("ops[1] access_denied: path_policy"));
    assert!(!err.message.contains("private"));
    assert!(events.try_recv().is_err());
    let other = trace.with_run_id(RunId::new("other")?);
    assert!(
        bus.send_command_wait(Envelope::new(other, PreflightFilesystem(valid)), WAIT)??
            .is_err()
    );
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn noncanonical_paths_get_a_safe_hint_without_granting_access() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    std::fs::create_dir(root.join("docs"))?;
    std::fs::write(root.join("docs/private.md"), "PRIVATE")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink("docs", root.join("alias"))?;
    #[cfg(unix)]
    let alias = "alias/private.md";
    #[cfg(windows)]
    let alias = "DOCS/Private.md";
    #[cfg(windows)]
    if !root.join(alias).try_exists()? {
        // Case-sensitive Windows directories treat this as an ordinary missing file.
        return Ok(());
    }
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    let (trace, events) = start(&mut rt, root)?;
    let read = |path: &str| {
        call(&json!([
            {"op":"list","id":"root"},
            {"op":"read","id":"read","path":path}
        ]))
    };
    let preflight =
        |c| bus.send_command_wait(Envelope::new(trace.clone(), PreflightFilesystem(c)), WAIT);
    assert_eq!(preflight(read("docs/private.md")?)???, 1);
    let err = preflight(read(alias)?)??.err().ok_or("expected refusal")?;
    assert_eq!(err.code, ModelErrorCode::PolicyDenied);
    assert!(
        err.message
            .contains("ops[1] access_denied: noncanonical_path")
    );
    assert!(err.message.contains("exact case"));
    assert!(!err.message.to_lowercase().contains("private"));
    assert!(events.try_recv().is_err());
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}

fn pending_call() -> TestResult<PreflightFilesystem> {
    let mut request = call(&json!([
        {"id":"a","path":"one","content":"private-query"},
        {"id":"b","path":"two","content":"private-query"}
    ]))?;
    request.name = "edit".into();
    Ok(PreflightFilesystem(request))
}

#[test]
fn aggregates_approval_once_without_session_grants_or_query_text() -> TestResult {
    let temp = tempfile::tempdir()?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    let (trace, events) = start(&mut rt, temp.path())?;
    for allow in [true, false] {
        let request = Envelope::new(trace.clone(), pending_call()?);
        let sender = bus.clone();
        let task = std::thread::spawn(move || sender.send_command_wait(request, WAIT));
        let event = events.recv_timeout(WAIT)?;
        assert_eq!(event.suggested_scopes, Vec::<ApprovalScope>::new());
        assert!(event.args_summary.contains("one") && event.args_summary.contains("two"));
        assert!(!event.args_summary.contains("private-query"));
        let submit = |decision| {
            bus.send_command_wait(
                Envelope::new(
                    trace.clone(),
                    ApprovalSubmit {
                        approval_id: event.approval_id.clone(),
                        decision,
                    },
                ),
                WAIT,
            )
        };
        let grant = ApprovalDecision::AllowForSession {
            scope: ApprovalScope::Tool {
                tool_name: "files".into(),
            },
        };
        assert!(matches!(
            submit(grant)?,
            Err(ApprovalSubmitError::InvalidScope(_))
        ));
        submit(if allow {
            ApprovalDecision::AllowOnce
        } else {
            ApprovalDecision::Deny {
                reason: Some("private-reason".into()),
            }
        })??;
        let result = task.join().map_err(|_| "preflight failed")???;
        if allow {
            assert_eq!(result?, 1);
        } else {
            assert!(
                matches!(result, Err(e) if e.code == ModelErrorCode::PolicyDenied && !e.message.contains("private"))
            );
        }
        assert!(events.try_recv().is_err());
    }
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}

#[test]
fn admission_binds_identity_scope_and_cancellation_and_revokes_on_reload() -> TestResult {
    let temp = tempfile::tempdir()?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    let (trace, events) = start(&mut rt, temp.path())?;
    let scope = FilesystemScope {
        working_directory: temp.path().to_owned(),
        workspace_roots: vela_protocol::contracts::filesystem::WorkspaceRoots::single(
            temp.path().to_owned(),
        ),
        filter: ToolFilter::All,
        mode: PolicyMode::Interactive,
        expected_revision: 1,
    };
    let compile = |expected_revision| -> TestResult<_> {
        Ok(bus.send_command_wait(
            Envelope::new(
                trace.clone(),
                CompileFilesystem {
                    call: call(&json!([{"op":"read","id":"a","path":"file","ranges":[[1,1]]}]))?,
                    scope: FilesystemScope {
                        expected_revision,
                        ..scope.clone()
                    },
                    cancellation: CancellationToken::new(),
                },
            ),
            WAIT,
        )???)
    };
    let plan = compile(1)?;
    let authorize = || {
        bus.send_command_wait(
            Envelope::new(trace.clone(), AuthorizeFilesystem(plan.clone())),
            WAIT,
        )
    };
    let admit = |trace, plan, scope, permit| {
        bus.send_command_wait(
            Envelope::new(
                trace,
                AdmitFilesystem {
                    plan,
                    scope,
                    permit,
                },
            ),
            WAIT,
        )
    };
    assert!(admit(trace.clone(), compile(1)?, scope.clone(), authorize()???)??.is_err());
    let other = trace.clone().with_run_id(RunId::new("other")?);
    assert!(admit(other, plan.clone(), scope.clone(), authorize()???)??.is_err());
    let mut different = scope.clone();
    different.working_directory.push("other");
    assert!(admit(trace.clone(), plan.clone(), different, authorize()???)??.is_err());
    let cancelled = compile(1)?;
    let permit = bus.send_command_wait(
        Envelope::new(trace.clone(), AuthorizeFilesystem(cancelled.clone())),
        WAIT,
    )???;
    cancelled.cancellation().cancel();
    assert!(
        matches!(admit(trace.clone(), cancelled, scope.clone(), permit)??, Err(e) if e.code == ModelErrorCode::ToolCancelled)
    );
    let permit = authorize()???;
    reload_during_approval(&bus, &trace, &events, ConfigSection::Policy)?;
    assert!(admit(trace.clone(), plan.clone(), scope.clone(), permit)??.is_err());
    check_updated_rules(&bus, &trace, compile)?;
    assert!(matches!(authorize()??, Err(e) if e.code == ModelErrorCode::PolicyDenied));
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}

fn check_updated_rules(
    bus: &BusHandle,
    trace: &TraceContext,
    compile: impl Fn(u64) -> TestResult<vela_protocol::contracts::filesystem::FilesystemPlan>,
) -> TestResult {
    let missing = bus.send_command_wait(
        Envelope::new(trace.clone(), AuthorizeFilesystem(compile(3)?)),
        WAIT,
    )??;
    assert!(matches!(missing, Err(e) if e.code == ModelErrorCode::ToolExecFailed && e.retryable));
    let refreshed = bus.send_command_wait(
        Envelope::new(trace.clone(), AuthorizeFilesystem(compile(2)?)),
        WAIT,
    )??;
    assert!(matches!(refreshed, Err(e) if e.code == ModelErrorCode::PolicyDenied));
    Ok(())
}

fn reload_during_approval(
    bus: &BusHandle,
    trace: &TraceContext,
    events: &mpsc::Receiver<ApprovalRequired>,
    section: ConfigSection,
) -> TestResult {
    let sender = bus.clone();
    let request = Envelope::new(trace.clone(), pending_call()?);
    let task = std::thread::spawn(move || sender.send_command_wait(request, WAIT));
    let pending = events.recv_timeout(WAIT)?;
    bus.publish_event(&Envelope::new(
        trace.clone(),
        ConfigUpdated {
            revision: 2,
            changed_sections: vec![section],
        },
    ));
    assert!(task.join().map_err(|_| "preflight failed")???.is_err());
    let late = ApprovalSubmit {
        approval_id: pending.approval_id,
        decision: ApprovalDecision::AllowOnce,
    };
    assert!(matches!(
        bus.send_command_wait(Envelope::new(trace.clone(), late), WAIT)?,
        Err(ApprovalSubmitError::NotFoundOrExpired(_))
    ));
    Ok(())
}

#[test]
fn mode_change_invalidates_pending_review() -> TestResult {
    use vela_protocol::contracts::orchestrator::SetPolicyMode;
    let temp = tempfile::tempdir()?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    let (trace, events) = start(&mut rt, temp.path())?;
    let sender = bus.clone();
    let request = Envelope::new(trace.clone(), pending_call()?);
    let task = std::thread::spawn(move || sender.send_command_wait(request, WAIT));
    let pending = events.recv_timeout(WAIT)?;
    bus.send_command_wait(
        Envelope::new(
            trace.clone(),
            SetPolicyMode {
                session_id: trace.session_id.clone(),
                policy_mode: PolicyMode::FullAuto,
            },
        ),
        WAIT,
    )??;
    assert!(task.join().map_err(|_| "preflight failed")???.is_err());
    let late = ApprovalSubmit {
        approval_id: pending.approval_id,
        decision: ApprovalDecision::AllowOnce,
    };
    assert!(matches!(
        bus.send_command_wait(Envelope::new(trace.clone(), late), WAIT)?,
        Err(ApprovalSubmitError::NotFoundOrExpired(_))
    ));
    assert_eq!(
        bus.send_command_wait(Envelope::new(trace, pending_call()?), WAIT)???,
        1
    );
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod execution {
    use super::*;
    use std::fs;
    use vela_protocol::contracts::filesystem::ExecuteFilesystem;

    fn approved(
        bus: &BusHandle,
        trace: &TraceContext,
        root: &Path,
        ops: &JsonValue,
    ) -> TestResult<Envelope<ExecuteFilesystem>> {
        let scope = FilesystemScope {
            working_directory: root.to_owned(),
            workspace_roots: vela_protocol::contracts::filesystem::WorkspaceRoots::single(
                root.to_owned(),
            ),
            filter: ToolFilter::Allow(["files"].map(String::from).into()),
            mode: PolicyMode::Interactive,
            expected_revision: 1,
        };
        let plan = bus.send_command_wait(
            Envelope::new(
                trace.clone(),
                CompileFilesystem {
                    call: call(ops)?,
                    scope: scope.clone(),
                    cancellation: CancellationToken::new(),
                },
            ),
            WAIT,
        )???;
        let permit = bus.send_command_wait(
            Envelope::new(trace.clone(), AuthorizeFilesystem(plan.clone())),
            WAIT,
        )???;
        Ok(Envelope::new(
            trace.clone(),
            ExecuteFilesystem(
                AdmitFilesystem {
                    plan,
                    scope,
                    permit,
                },
                std::sync::Arc::new(vela_protocol::contracts::filesystem::FilesystemPage {
                    version_salt: [1; 16],
                    limit: 32768,
                    remainder: std::sync::OnceLock::new(),
                }),
            ),
        ))
    }

    #[test]
    fn filters_descendants_and_expands_only_authorized_hits() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        for dir in ["src", "private-target", "restricted", ".aws", "target"] {
            fs::create_dir(root.join(dir))?;
        }
        for file in [
            "private-target/a",
            "restricted/b",
            ".aws/credentials",
            "target/c",
            "ignored.txt",
            "src/ignored.txt",
        ] {
            fs::write(root.join(file), "needle PRIVATE")?;
        }
        fs::write(root.join(".gitignore"), "ignored.txt\n")?;
        fs::write(root.join("src/a"), "begin\nneedle\nneedle\nend\n")?;
        fs::write(root.join("b"), "other\n")?;
        fs::write(root.join("binary"), "needle\0PRIVATE")?;
        fs::hard_link(root.join("restricted/b"), root.join("alias"))?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("private-target"), root.join("redirect"))?;
        let bus = BusHandle::new();
        let mut rt = BusRuntime::new(bus.clone());
        let (trace, _) = start(&mut rt, root)?;
        let cmd = approved(
            &bus,
            &trace,
            root,
            &json!([
                {"op":"list","id":"layout","path":"."},
                {"op":"search","id":"q","query":"needle","path":"."},
                {"op":"context","id":"context","from":"q","context":1},
                {"op":"search","id":"q2","query":"other","path":"."},
                {"op":"read","id":"part","path":"src/a","ranges":[[4,4],[1,1]]},
                {"op":"read","id":"bin","path":"binary","ranges":[[1,1]]},
                {"op":"search","id":"bad","query":"x","path":"missing"},
                {"op":"context","id":"dependent","from":"bad","context":0},
                {"op":"read","id":"last","path":"b","ranges":[[1,1]]},
                {"op":"search","id":"sub","path":"src","query":"needle"}
            ]),
        )?;
        let result = bus.send_command_wait(cmd, WAIT)??;
        let ToolOutcome::Success {
            content,
            report: Some(report),
            ..
        } = &result.outcome
        else {
            return Err(format!("unexpected result {result:?}").into());
        };
        for hidden in [
            "PRIVATE",
            "restricted",
            "private-target",
            "alias",
            "redirect",
            "credentials",
            "ignored.txt",
            "target/",
        ] {
            assert!(!content.contains(hidden), "{content}");
        }
        assert!(
            content.contains("src/a:1: begin\nsrc/a:2: needle\nsrc/a:3: needle\nsrc/a:4: end"),
            "{content}"
        );
        assert_eq!(content.matches("b:1: other").count(), 2);
        assert!(content.contains("src/a:1: begin\nsrc/a:4: end"));
        assert!(content.contains("skipped dependency_failed"));
        assert!(content.contains("failed non_text"));
        check_operations(report)?;
        let _ = rt.shutdown_graceful(WAIT, WAIT);
        Ok(())
    }

    fn check_operations(report: &vela_protocol::FilesystemReport) -> TestResult {
        let vela_protocol::FilesystemReport::Operations { ops } = report else {
            return Err("missing report".into());
        };
        assert_eq!(ops[6].status, vela_protocol::FilesystemStatus::Unavailable);
        assert_eq!(ops[7].status, vela_protocol::FilesystemStatus::Skipped);
        assert_eq!(ops[8].status, vela_protocol::FilesystemStatus::Ok);
        assert!(matches!(
            ops[8].stats,
            vela_protocol::FilesystemStats::Read { lines: 1 }
        ));
        Ok(())
    }

    #[test]
    fn profile_reload_withdraws_permits_and_blocks_old_run_snapshot() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let bus = BusHandle::new();
        let mut rt = BusRuntime::new(bus.clone());
        let (trace, events) = start(&mut rt, root)?;
        let cmd = approved(
            &bus,
            &trace,
            root,
            &json!([{"op":"list","id":"x","path":"."}]),
        )?;
        let plan = cmd.payload.0.plan.clone();
        reload_during_approval(&bus, &trace, &events, ConfigSection::Profiles)?;
        let result = bus.send_command_wait(cmd, WAIT)??;
        assert!(matches!(
            result.outcome,
            ToolOutcome::Error {
                code: ModelErrorCode::ToolExecFailed,
                ..
            }
        ));
        let retry =
            bus.send_command_wait(Envelope::new(trace, AuthorizeFilesystem(plan)), WAIT)??;
        assert!(matches!(retry,Err(err) if err.message.contains("stale_filesystem")));
        let _ = rt.shutdown_graceful(WAIT, WAIT);
        Ok(())
    }

    #[test]
    fn rejects_replacement_and_revocation_after_authorization() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::create_dir(root.join("src"))?;
        fs::write(root.join("src/a"), "before")?;
        let bus = BusHandle::new();
        let mut rt = BusRuntime::new(bus.clone());
        let (trace, events) = start(&mut rt, root)?;
        let prepare = || {
            approved(
                &bus,
                &trace,
                root,
                &json!([{"op":"read","id":"x","path":"src/a","ranges":[[1,1]]}]),
            )
        };
        let stale = |cmd: Envelope<ExecuteFilesystem>| -> TestResult {
            let result = bus.send_command_wait(cmd, WAIT)??;
            assert!(
                matches!(result.outcome, ToolOutcome::Error {code:ModelErrorCode::ToolExecFailed, message, ..}
                if message.contains("stale_filesystem") && !message.contains("PRIVATE"))
            );
            Ok(())
        };
        let cmd = prepare()?;
        fs::write(root.join("src/b"), "PRIVATE")?;
        fs::rename(root.join("src/b"), root.join("src/a"))?;
        stale(cmd)?;
        let cmd = prepare()?;
        fs::rename(root.join("src/a"), root.join("src/b"))?;
        #[cfg(unix)]
        std::os::unix::fs::symlink("b", root.join("src/a"))?;
        stale(cmd)?;
        fs::rename(root.join("src/b"), root.join("src/a"))?;
        let cmd = prepare()?;
        reload_during_approval(&bus, &trace, &events, ConfigSection::Policy)?;
        stale(cmd)?;
        let _ = rt.shutdown_graceful(WAIT, WAIT);
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[path = "filesystem/paging.rs"]
mod paging;
