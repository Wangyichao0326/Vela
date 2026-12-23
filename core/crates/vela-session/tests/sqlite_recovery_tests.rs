//! Integration tests for `SQLite` WAL persistence and startup crash reconciliation.

use std::error::Error;
use std::path::Path;
use std::time::Duration;

use tempfile::TempDir;
use vela_bus::{BusHandle, BusRuntime};
use vela_protocol::contracts::session::{
    HistoryItem, LoadView, SessionAppendUserMessage, SessionCommitStep, SessionCreate, SessionLoad,
};
use vela_protocol::{
    ConversationMessage, Envelope, ModelErrorCode, RunId, RunOutcome, RunStatus, SessionId,
    StepIndex, StepRecord, StepStatus, SystemError, TokenUsage, ToolArguments, ToolCall,
    ToolCallId, ToolOutcome, ToolResult, TraceContext,
};
use vela_session::{SessionModuleConfig, SessionSyncMode, spawn_session_module};

const TIMEOUT: Duration = Duration::from_secs(2);

#[test]
#[allow(clippy::cognitive_complexity)]
fn sqlite_persists_a_draft_only_with_its_first_message() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new()?;
    let db_path = tmp.path().join("sessions.db");
    let committed_id = write_unsettled_session(&db_path, tmp.path())?;
    let db = rusqlite::Connection::open(&db_path)?;

    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let cfg = SessionModuleConfig::sqlite(&db_path, tmp.path());
    let _handle = spawn_session_module(&mut runtime, &cfg)?;
    let session_count = || {
        db.query_row("SELECT COUNT(*) FROM sessions", [], |row| {
            row.get::<_, u32>(0)
        })
    };

    let draft = bus.send_command_wait(
        Envelope::new(TraceContext::new(), SessionCreate::default()),
        TIMEOUT,
    )??;
    let load = || {
        bus.send_command_wait(
            Envelope::new(
                TraceContext::new(),
                SessionLoad {
                    session_id: draft.session_id.clone(),
                    view: LoadView::Full,
                    include_trashed: false,
                },
            ),
            TIMEOUT,
        )
    };
    let append = |run_id, text| {
        bus.send_command_wait(
            Envelope::new(
                TraceContext::new(),
                SessionAppendUserMessage {
                    session_id: draft.session_id.clone(),
                    run_id,
                    parent_run_id: None,
                    message: ConversationMessage::user_text(text),
                },
            ),
            TIMEOUT,
        )
    };
    assert_eq!(load()??.meta, draft);
    assert_eq!(session_count()?, 1);
    assert!(append(RunId::new("run-empty")?, " \t\n")?.is_err());

    // A duplicate run ID fails after the draft's session row was inserted in the transaction.
    assert!(append(RunId::new("run-crash-1")?, "Retry me")?.is_err());
    assert_eq!(session_count()?, 1);
    assert_eq!(load()??.latest_seq, 0);

    assert_eq!(append(RunId::new("run-retry")?, "Retry me")??, 1);
    assert_eq!(session_count()?, 2);
    let loaded = load()??;
    assert_eq!(loaded.latest_seq, 1);
    assert!(matches!(
        loaded.entries.as_slice(),
        [entry] if matches!(&entry.item, HistoryItem::UserMessage { message, .. }
            if message.plain_text() == "Retry me")
    ));
    assert_ne!(committed_id, draft.session_id);
    assert_eq!(
        runtime.shutdown_graceful(TIMEOUT, TIMEOUT).timed_out.len(),
        0
    );
    Ok(())
}

fn write_unsettled_session(db_path: &Path, workspace: &Path) -> Result<SessionId, Box<dyn Error>> {
    let (mut runtime, id) = start_unsettled(db_path, workspace)?;
    let report = runtime.shutdown_graceful(TIMEOUT, TIMEOUT);
    assert_eq!(report.timed_out.len(), 0);
    Ok(id)
}

fn start_unsettled(
    db_path: &Path,
    workspace: &Path,
) -> Result<(BusRuntime, SessionId), Box<dyn Error>> {
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let cfg = SessionModuleConfig::sqlite(db_path, workspace).with_sync_mode(SessionSyncMode::Full);
    let _handle = spawn_session_module(&mut runtime, &cfg)?;

    let meta = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            SessionCreate {
                title: Some("Crash Test".to_owned()),
                ..SessionCreate::default()
            },
        ),
        TIMEOUT,
    )??;

    let run_id = RunId::new("run-crash-1")?;
    bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            SessionAppendUserMessage {
                session_id: meta.session_id.clone(),
                run_id: run_id.clone(),
                parent_run_id: None,
                message: ConversationMessage::user_text("run tools"),
            },
        ),
        TIMEOUT,
    )??;

    let tc_done = ToolCallId::new("tc-done")?;
    let tc_pending = ToolCallId::new("tc-pending")?;
    let step = StepRecord {
        run_id,
        step_index: StepIndex::FIRST,
        assistant_message: ConversationMessage::assistant(
            Vec::new(),
            vec![
                ToolCall {
                    id: tc_done.clone(),
                    name: "files".to_owned(),
                    arguments: ToolArguments::Valid(
                        serde_json::json!({"ops":[{"id":"r","op":"read","path":"Cargo.toml"}]}),
                    ),
                },
                ToolCall {
                    id: tc_pending.clone(),
                    name: "edit".to_owned(),
                    arguments: ToolArguments::Valid(
                        serde_json::json!({"ops":[{"id":"e","path":"a","content":"new"}]}),
                    ),
                },
            ],
        ),
        tool_results: vec![
            completed_files(tc_done),
            ToolResult::pending(tc_pending, "edit"),
        ],
        usage: TokenUsage {
            input_tokens: 42,
            output_tokens: 18,
            ..TokenUsage::default()
        },
        status: StepStatus::InProgress,
    };

    bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            SessionCommitStep {
                session_id: meta.session_id.clone(),
                step,
            },
        ),
        TIMEOUT,
    )??;

    Ok((runtime, meta.session_id))
}

#[test]
fn sqlite_startup_reconciles_in_progress_step_and_running_run() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new()?;
    let db_path = tmp.path().join("nested").join("vela_sessions.db");
    let session_id = write_unsettled_session(&db_path, tmp.path())?;
    check_payload(&db_path)?;

    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let cfg = SessionModuleConfig::sqlite(&db_path, tmp.path());
    let handle = spawn_session_module(&mut runtime, &cfg)?;

    let loaded = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            SessionLoad {
                session_id,
                view: LoadView::AuditRaw,
                include_trashed: false,
            },
        ),
        TIMEOUT,
    )??;

    assert_eq!(loaded.latest_seq, 2);
    let latest_run = loaded.latest_run.ok_or("expected reconciled run summary")?;
    assert_eq!(latest_run.status, RunStatus::Failed);
    assert!(latest_run.finished_at.is_some());
    assert!(matches!(
        latest_run.outcome,
        Some(RunOutcome::Failed {
            error: SystemError::StorageError(_),
            total_steps: 1,
        })
    ));

    let step_entry = loaded
        .entries
        .iter()
        .find_map(|e| match &e.item {
            HistoryItem::Step(step) => Some(step),
            _ => None,
        })
        .ok_or("expected step entry")?;

    check_recovery(step_entry);
    let metrics = handle.metrics();
    assert_eq!(metrics.active_sessions, 1);
    assert_eq!(metrics.total_history_items, 2);

    let report = runtime.shutdown_graceful(TIMEOUT, TIMEOUT);
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

fn completed_files(id: ToolCallId) -> ToolResult {
    let mut result = ToolResult::success(id, "files", "[package]", None);
    result.outcome = result
        .outcome
        .with_report(vela_protocol::FilesystemReport::Operations {
            ops: vec![vela_protocol::FilesystemResult {
                path: Some("Cargo.toml".into()),
                stats: vela_protocol::FilesystemStats::Read { lines: 1 },
                status: vela_protocol::FilesystemStatus::Ok,
                continued: false,
                capture_limit: false,
                next_start_line: None,
            }],
        });
    result
}

fn check_payload(path: &Path) -> Result<(), Box<dyn Error>> {
    let db = rusqlite::Connection::open(path)?;
    let raw: String = db.query_row(
        "SELECT payload_json FROM history_items WHERE kind='step'",
        [],
        |r| r.get(0),
    )?;
    let mut step: serde_json::Value = serde_json::from_str(&raw)?;
    let call = &step["executions"][0];
    assert_eq!(call["call"]["name"], "files");
    assert_eq!(call["outcome"]["Success"]["report"]["ops"][0]["lines"], 1);
    assert_eq!(
        step["executions"][1]["outcome"]["Error"]["code"],
        "ToolPending"
    );
    for key in [
        "duration_ms",
        "tool_call_id",
        "tool_results",
        "assistant_message",
    ] {
        assert!(!raw.contains(key));
    }
    step["executions"][0]["outcome"]["Success"]["report"]["ops"][0]["path"] = "unknown".into();
    assert!(serde_json::from_value::<StepRecord>(step).is_err());
    Ok(())
}

fn check_recovery(step_entry: &StepRecord) {
    assert_eq!(step_entry.status, StepStatus::Interrupted);
    assert_eq!(step_entry.tool_results.len(), 2);
    assert!(!step_entry.tool_results[0].is_error());
    assert!(matches!(
        step_entry.tool_results[1]
            .outcome
            .report()
            .map(AsRef::as_ref),
        Some(vela_protocol::FilesystemReport::Unknown)
    ));
    assert!(matches!(
        &step_entry.tool_results[1].outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolInterrupted,
            retryable: false,
            ..
        }
    ));
}

// Keep a real OS lock and an unfinished tool call alive in a separate process.
#[test]
fn live_writer_helper() -> Result<(), Box<dyn Error>> {
    let Some(dir) = std::env::var_os("VELA_TEST_LIVE_WRITER") else {
        return Ok(());
    };
    let root = Path::new(&dir);
    let (_runtime, session) = start_unsettled(&root.join("sessions.db"), root)?;
    std::fs::write(root.join("ready.tmp"), session.as_str())?;
    std::fs::rename(root.join("ready.tmp"), root.join("ready"))?;
    std::thread::sleep(Duration::from_secs(30));
    Ok(())
}

struct Peer(std::process::Child);

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_peer(dir: &Path) -> Result<(Peer, SessionId), Box<dyn Error>> {
    let mut peer = Peer(
        std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "live_writer_helper"])
            .env("VELA_TEST_LIVE_WRITER", dir)
            .stdout(std::process::Stdio::null())
            .spawn()?,
    );
    let ready = dir.join("ready");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        if peer.0.try_wait()?.is_some() || std::time::Instant::now() >= deadline {
            return Err("child failed to persist its live step".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok((peer, SessionId::new(std::fs::read_to_string(ready)?)?))
}

fn check_foreign_mutations(bus: &BusHandle, id: &SessionId) -> Result<(), Box<dyn Error>> {
    use vela_protocol::contracts::session::{
        SessionDelete, SessionFinishRun, SessionOpError, SessionSaveMask,
    };
    let foreign_finish = SessionFinishRun {
        session_id: id.clone(),
        run_id: RunId::new("run-crash-1")?,
        outcome: RunOutcome::Failed {
            total_steps: 0,
            error: SystemError::StorageError("foreign".into()),
        },
    };
    assert!(matches!(
        bus.send_command_wait(Envelope::new(TraceContext::new(), foreign_finish), TIMEOUT)?,
        Err(SystemError::SessionBusy(_))
    ));
    let mask = SessionSaveMask {
        session_id: id.clone(),
        masked_until_seq: 1,
    };
    assert!(matches!(
        bus.send_command_wait(Envelope::new(TraceContext::new(), mask), TIMEOUT)?,
        Err(SystemError::SessionBusy(_))
    ));
    let trash = SessionDelete {
        session_id: id.clone(),
    };
    assert_eq!(
        bus.send_command_wait(Envelope::new(TraceContext::new(), trash), TIMEOUT)?,
        Err(SessionOpError::Busy)
    );
    Ok(())
}

#[test]
fn concurrent_boot_preserves_a_live_step_and_recovers_only_after_process_death()
-> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new()?;
    let path = tmp.path().join("sessions.db");
    let (peer, id) = start_peer(tmp.path())?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = spawn_session_module(
        &mut runtime,
        &SessionModuleConfig::sqlite(&path, tmp.path()),
    )?;
    let load = || {
        bus.send_command_wait(
            Envelope::new(
                TraceContext::new(),
                SessionLoad {
                    session_id: id.clone(),
                    view: LoadView::Full,
                    include_trashed: false,
                },
            ),
            TIMEOUT,
        )
    };
    let retry = RunId::new("retry")?;
    let append = || {
        bus.send_command_wait(
            Envelope::new(
                TraceContext::new(),
                SessionAppendUserMessage {
                    session_id: id.clone(),
                    run_id: retry.clone(),
                    parent_run_id: None,
                    message: ConversationMessage::user_text("new turn"),
                },
            ),
            TIMEOUT,
        )
    };
    let before = load()??;
    assert!(before.meta.busy_elsewhere);
    assert_eq!(
        before.latest_run.ok_or("missing run")?.status,
        RunStatus::Running
    );
    check_payload(&path)?;
    assert!(matches!(append()?, Err(SystemError::SessionBusy(_))));
    check_foreign_mutations(&bus, &id)?;
    assert_eq!(load()??.entries, before.entries);
    drop(peer);
    // The surviving writer can continue immediately without restarting.
    assert_eq!(append()??, 3);
    let after = load()??;
    assert!(!after.meta.busy_elsewhere);
    assert_eq!(
        after.latest_run.ok_or("missing next run")?.status,
        RunStatus::Running
    );
    let HistoryItem::Step(step) = &after.entries[1].item else {
        return Err("missing interrupted step".into());
    };
    check_recovery(step);
    let db = rusqlite::Connection::open(path)?;
    let state: String = db.query_row(
        "SELECT status FROM runs WHERE run_id = 'run-crash-1'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(state, "Failed");
    assert_eq!(
        runtime.shutdown_graceful(TIMEOUT, TIMEOUT).timed_out.len(),
        0
    );
    Ok(())
}

#[test]
fn legacy_schema_upgrades_and_preserves_history() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new()?;
    let path = tmp.path().join("sessions.db");
    let id = write_unsettled_session(&path, tmp.path())?;
    let db = rusqlite::Connection::open(&path)?;
    db.execute_batch("DROP TRIGGER protect_running_session; DROP TABLE session_owners;")?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = spawn_session_module(
        &mut runtime,
        &SessionModuleConfig::sqlite(&path, tmp.path()),
    )?;
    let data = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            SessionLoad {
                session_id: id,
                view: LoadView::Full,
                include_trashed: false,
            },
        ),
        TIMEOUT,
    )??;
    assert_eq!(
        data.latest_run.ok_or("missing run")?.status,
        RunStatus::Failed
    );
    assert_eq!(data.entries.len(), 2);
    assert!(!data.meta.busy_elsewhere);
    assert_eq!(
        runtime.shutdown_graceful(TIMEOUT, TIMEOUT).timed_out.len(),
        0
    );
    Ok(())
}
