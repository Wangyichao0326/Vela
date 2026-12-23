//! Black-box integration tests for `vela-session` across `InMemory` and `Sqlite` backends.

use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tempfile::TempDir;
use vela_bus::{BusHandle, BusRuntime, ModuleId, ModuleSpec};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::session::{
    HistoryItem, ListScope, LoadView, SessionAppendUserMessage, SessionCommitStep, SessionCreate,
    SessionCreated, SessionDelete, SessionFinishRun, SessionList, SessionLoad, SessionMeta,
    SessionMove, SessionOpError, SessionPurge, SessionRename, SessionRestore,
    SessionSaveCompaction, SessionSaveMask, SessionStepCommitted, SessionTrashAction,
    SessionTrashChanged,
};
use vela_protocol::contracts::session_folder::{
    FolderChangeAction, FolderChanged, FolderCreate, FolderDelete, FolderFilter, FolderList,
    FolderMove, FolderPurge, FolderRename, FolderRestore,
};
use vela_protocol::{
    ConversationMessage, Envelope, FinishReason, FolderId, RunId, RunOutcome, RunStatus, SessionId,
    StepIndex, StepRecord, StepStatus, SystemError, TokenUsage, ToolArguments, ToolCall,
    ToolCallId, ToolResult, TraceContext,
};
use vela_session::{SessionHandle, SessionModuleConfig, spawn_session_module};

const TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct RecordedEvents {
    created: Vec<SessionCreated>,
    trash: Vec<SessionTrashChanged>,
    steps: Vec<SessionStepCommitted>,
    folders: Vec<FolderChanged>,
}

struct TestHarness {
    bus: BusHandle,
    runtime: BusRuntime,
    handle: SessionHandle,
    events: Arc<Mutex<RecordedEvents>>,
    _tmp: Option<TempDir>,
}

impl TestHarness {
    fn in_memory() -> Result<Self, Box<dyn Error>> {
        let tmp = TempDir::new()?;
        let cfg = SessionModuleConfig::in_memory(tmp.path());
        Self::with_config(&cfg, Some(tmp))
    }

    fn sqlite() -> Result<Self, Box<dyn Error>> {
        let tmp = TempDir::new()?;
        let db_path = tmp.path().join("sessions.db");
        let cfg = SessionModuleConfig::sqlite(db_path, tmp.path());
        Self::with_config(&cfg, Some(tmp))
    }

    fn with_config(
        cfg: &SessionModuleConfig,
        tmp: Option<TempDir>,
    ) -> Result<Self, Box<dyn Error>> {
        let bus = BusHandle::new();
        let mut runtime = BusRuntime::new(bus.clone());
        let handle = spawn_session_module(&mut runtime, cfg)?;

        let events = Arc::new(Mutex::new(RecordedEvents::default()));
        let ev1 = Arc::clone(&events);
        let ev2 = Arc::clone(&events);
        let ev3 = Arc::clone(&events);
        let ev4 = Arc::clone(&events);

        let sub_id = ModuleId::new("test-observer")?;
        runtime.spawn_module(
            ModuleSpec::new(sub_id.clone(), ShutdownPhase::Active),
            move |bus, mailbox, table| {
                let op_c = bus.subscribe_event::<SessionCreated>(&sub_id, mailbox.clone());
                table.on_event::<SessionCreated>(op_c, move |_, env| {
                    if let Ok(mut g) = ev1.lock() {
                        g.created.push(env.payload);
                    }
                });

                let op_t = bus.subscribe_event::<SessionTrashChanged>(&sub_id, mailbox.clone());
                table.on_event::<SessionTrashChanged>(op_t, move |_, env| {
                    if let Ok(mut g) = ev2.lock() {
                        g.trash.push(env.payload);
                    }
                });

                let op_s = bus.subscribe_event::<SessionStepCommitted>(&sub_id, mailbox.clone());
                table.on_event::<SessionStepCommitted>(op_s, move |_, env| {
                    if let Ok(mut g) = ev3.lock() {
                        g.steps.push(env.payload);
                    }
                });

                let op_f = bus.subscribe_event::<FolderChanged>(&sub_id, mailbox.clone());
                table.on_event::<FolderChanged>(op_f, move |_, env| {
                    if let Ok(mut g) = ev4.lock() {
                        g.folders.push(env.payload);
                    }
                });
            },
        )?;

        Ok(Self {
            bus,
            runtime,
            handle,
            events,
            _tmp: tmp,
        })
    }

    fn send<C: vela_protocol::Command>(&self, cmd: C) -> Result<C::Reply, Box<dyn Error>> {
        Ok(self
            .bus
            .send_command_wait(Envelope::new(TraceContext::new(), cmd), TIMEOUT)?)
    }

    fn shutdown(mut self) {
        let report = self.runtime.shutdown_graceful(TIMEOUT, TIMEOUT);
        assert_eq!(report.timed_out.len(), 0);
    }
}

fn wait_until(mut cond: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + TIMEOUT;
    while !cond() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

fn run_folder_and_trash_suite(h: &TestHarness) -> Result<(), Box<dyn Error>> {
    let (f_parent, f_child) = setup_folder_hierarchy(h)?;
    verify_batch_trash_and_restore(h, &f_parent, &f_child)?;
    verify_orphan_restore_and_purge(h, f_parent)
}

fn setup_folder_hierarchy(h: &TestHarness) -> Result<(FolderId, FolderId), Box<dyn Error>> {
    let f_parent = h.send(FolderCreate {
        name: "Work".to_owned(),
        parent_folder_id: None,
    })??;
    let dup_err = h
        .send(FolderCreate {
            name: "Work".to_owned(),
            parent_folder_id: None,
        })?
        .err()
        .ok_or("expected duplicate folder error")?;
    assert!(matches!(
        dup_err,
        SessionOpError::DuplicateFolderName { .. }
    ));

    let f_child = h.send(FolderCreate {
        name: "Rust".to_owned(),
        parent_folder_id: Some(f_parent.folder_id.clone()),
    })??;
    let f_child = h.send(FolderRename {
        folder_id: f_child.folder_id,
        name: "Vela".to_owned(),
    })??;
    assert_eq!(f_child.name, "Vela");

    let cycle_err = h
        .send(FolderMove {
            folder_id: f_parent.folder_id.clone(),
            new_parent_id: Some(f_child.folder_id.clone()),
        })?
        .err()
        .ok_or("expected cycle error")?;
    assert!(matches!(cycle_err, SessionOpError::FolderCycle));
    Ok((f_parent.folder_id, f_child.folder_id))
}

fn finish_fixture(h: &TestHarness, id: &SessionId, run: &str) -> Result<(), Box<dyn Error>> {
    h.send(SessionFinishRun {
        session_id: id.clone(),
        run_id: RunId::new(run)?,
        outcome: RunOutcome::Completed {
            total_steps: 0,
            total_usage: TokenUsage::default(),
            finish_reason: FinishReason::Stop,
            truncated: false,
        },
    })??;
    Ok(())
}

fn verify_batch_trash_and_restore(
    h: &TestHarness,
    parent_id: &FolderId,
    child_id: &FolderId,
) -> Result<(), Box<dyn Error>> {
    let ses_a = h.send(SessionCreate {
        title: Some("Individually Trashed".to_owned()),
        folder_id: Some(parent_id.clone()),
        ..SessionCreate::default()
    })??;
    h.send(SessionAppendUserMessage {
        session_id: ses_a.session_id.clone(),
        run_id: RunId::new("run-folder-a")?,
        parent_run_id: None,
        message: ConversationMessage::user_text("First message in folder A"),
    })??;
    finish_fixture(h, &ses_a.session_id, "run-folder-a")?;
    h.send(SessionDelete {
        session_id: ses_a.session_id.clone(),
    })??;

    let ses_b = h.send(SessionCreate {
        title: Some("Folder Member".to_owned()),
        folder_id: Some(child_id.clone()),
        ..SessionCreate::default()
    })??;
    h.send(SessionAppendUserMessage {
        session_id: ses_b.session_id.clone(),
        run_id: RunId::new("run-folder-b")?,
        parent_run_id: None,
        message: ConversationMessage::user_text("First message in folder B"),
    })??;

    finish_fixture(h, &ses_b.session_id, "run-folder-b")?;
    let not_trash = h
        .send(FolderPurge {
            folder_id: parent_id.clone(),
        })?
        .err()
        .ok_or("expected NotInTrash")?;
    assert!(matches!(not_trash, SessionOpError::NotInTrash));

    let _batch = h.send(FolderDelete {
        folder_id: parent_id.clone(),
    })??;
    assert_eq!(
        h.send(FolderList {
            parent_folder_id: FolderFilter::All,
            scope: ListScope::Active,
        })??
        .len(),
        0
    );

    let hidden = h
        .send(SessionLoad {
            session_id: ses_b.session_id.clone(),
            view: LoadView::Full,
            include_trashed: false,
        })?
        .err()
        .ok_or("expected SessionNotFound for trashed session")?;
    assert!(matches!(hidden, SystemError::SessionNotFound(_)));

    h.send(FolderRestore {
        folder_id: parent_id.clone(),
    })??;
    let ses_b_loaded = h.send(SessionLoad {
        session_id: ses_b.session_id,
        view: LoadView::Full,
        include_trashed: false,
    })??;
    assert_eq!(ses_b_loaded.meta.folder_id.as_ref(), Some(child_id));

    let ses_a_still_trashed = h
        .send(SessionLoad {
            session_id: ses_a.session_id,
            view: LoadView::Full,
            include_trashed: false,
        })?
        .err()
        .ok_or("ses_a must stay in trash")?;
    assert!(matches!(
        ses_a_still_trashed,
        SystemError::SessionNotFound(_)
    ));
    Ok(())
}

fn verify_orphan_restore_and_purge(
    h: &TestHarness,
    parent_id: FolderId,
) -> Result<(), Box<dyn Error>> {
    let trashed = h.send(SessionList {
        folder_id: FolderFilter::All,
        scope: ListScope::Trashed,
        include_sub_sessions: false,
        limit: 10,
        offset: 0,
    })??;
    let ses_a_id = trashed
        .first()
        .ok_or("expected individually trashed session")?
        .session_id
        .clone();

    h.send(FolderDelete {
        folder_id: parent_id.clone(),
    })??;

    // Restoring ses_a while its original folder is still in trash falls back to root (None).
    let ses_a_restored = h.send(SessionRestore {
        session_id: ses_a_id.clone(),
    })??;
    assert_eq!(ses_a_restored.folder_id, None);

    h.send(FolderPurge {
        folder_id: parent_id,
    })??;

    let renamed = h.send(SessionRename {
        session_id: ses_a_id.clone(),
        title: "Restored Root".to_owned(),
    })??;
    assert_eq!(renamed.title.as_deref(), Some("Restored Root"));
    h.send(SessionDelete {
        session_id: ses_a_id.clone(),
    })??;
    h.send(SessionPurge {
        session_id: ses_a_id,
    })??;
    Ok(())
}

fn run_history_and_subsession_suite(h: &TestHarness) -> Result<(), Box<dyn Error>> {
    let (parent_id, run_id) = verify_subsession_creation_and_guards(h)?;
    verify_step_pairing_and_inplace_commit(h, &parent_id, &run_id)?;
    verify_views_listing_and_events(h, &parent_id)
}

fn verify_subsession_creation_and_guards(
    h: &TestHarness,
) -> Result<(SessionId, RunId), Box<dyn Error>> {
    let parent = h.send(SessionCreate {
        title: Some("Main".to_owned()),
        ..SessionCreate::default()
    })??;
    let run_id = RunId::new("run-main-1")?;

    let child = h.send(SessionCreate {
        parent_session_id: Some(parent.session_id.clone()),
        parent_run_id: Some(run_id.clone()),
        ..SessionCreate::default()
    })??;
    assert_eq!(child.root_session_id, parent.session_id);
    assert_eq!(child.working_directory, parent.working_directory);
    assert_eq!(child.folder_id, None);

    let move_sub_err = h
        .send(SessionMove {
            session_id: child.session_id.clone(),
            target_folder_id: None,
        })?
        .err()
        .ok_or("expected InvalidOperation moving sub-session")?;
    assert!(matches!(move_sub_err, SessionOpError::InvalidOperation(_)));

    let nested_err = h
        .send(SessionCreate {
            parent_session_id: Some(child.session_id),
            ..SessionCreate::default()
        })?
        .err()
        .ok_or("expected nested sub-session rejection")?;
    assert!(matches!(nested_err, SystemError::StorageError(_)));

    let seq1 = h.send(SessionAppendUserMessage {
        session_id: parent.session_id.clone(),
        run_id: run_id.clone(),
        parent_run_id: None,
        message: ConversationMessage::user_text("hello"),
    })??;
    assert_eq!(seq1, 1);
    Ok((parent.session_id, run_id))
}

fn verify_step_pairing_and_inplace_commit(
    h: &TestHarness,
    session_id: &SessionId,
    run_id: &RunId,
) -> Result<(), Box<dyn Error>> {
    let tc1 = ToolCallId::new("tc-1")?;
    let invalid_step = StepRecord {
        run_id: run_id.clone(),
        step_index: StepIndex::FIRST,
        assistant_message: ConversationMessage::assistant(
            Vec::new(),
            vec![ToolCall {
                id: tc1.clone(),
                name: "shell".to_owned(),
                arguments: ToolArguments::Valid(serde_json::json!({ "path": "a.rs" })),
            }],
        ),
        tool_results: Vec::new(),
        usage: TokenUsage::default(),
        status: StepStatus::InProgress,
    };
    let pair_err = h
        .send(SessionCommitStep {
            session_id: session_id.clone(),
            step: invalid_step,
        })?
        .err()
        .ok_or("expected pairing error")?;
    assert!(matches!(pair_err, SystemError::StorageError(_)));

    let mut step = StepRecord {
        run_id: run_id.clone(),
        step_index: StepIndex::FIRST,
        assistant_message: ConversationMessage::assistant(
            Vec::new(),
            vec![ToolCall {
                id: tc1.clone(),
                name: "shell".to_owned(),
                arguments: ToolArguments::Valid(serde_json::json!({ "path": "a.rs" })),
            }],
        ),
        tool_results: vec![ToolResult::pending(tc1.clone(), "shell")],
        usage: TokenUsage::default(),
        status: StepStatus::InProgress,
    };
    assert_eq!(
        h.send(SessionCommitStep {
            session_id: session_id.clone(),
            step: step.clone(),
        })??,
        2
    );

    step.tool_results = vec![ToolResult::success(tc1, "shell", "fn main() {}", None)];
    step.status = StepStatus::Complete;
    assert_eq!(
        h.send(SessionCommitStep {
            session_id: session_id.clone(),
            step,
        })??,
        2
    );

    h.send(SessionFinishRun {
        session_id: session_id.clone(),
        run_id: run_id.clone(),
        outcome: RunOutcome::Completed {
            total_steps: 1,
            total_usage: TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                ..TokenUsage::default()
            },
            finish_reason: FinishReason::Stop,
            truncated: false,
        },
    })??;
    Ok(())
}

fn verify_views_listing_and_events(
    h: &TestHarness,
    session_id: &SessionId,
) -> Result<(), Box<dyn Error>> {
    assert_eq!(
        h.send(SessionSaveMask {
            session_id: session_id.clone(),
            masked_until_seq: 2,
        })??,
        3
    );
    assert_eq!(
        h.send(SessionSaveCompaction {
            session_id: session_id.clone(),
            compacted_until_seq: 2,
            summary: "Earlier summary".to_owned(),
        })??,
        4
    );
    assert_eq!(
        h.send(SessionAppendUserMessage {
            session_id: session_id.clone(),
            run_id: RunId::new("run-main-2")?,
            parent_run_id: None,
            message: ConversationMessage::user_text("next"),
        })??,
        5
    );
    assert_eq!(
        h.send(SessionSaveMask {
            session_id: session_id.clone(),
            masked_until_seq: 5,
        })??,
        6
    );

    verify_load_views_and_counts(h, session_id)?;
    verify_recorded_events_and_metrics(h)
}

fn verify_load_views_and_counts(
    h: &TestHarness,
    session_id: &SessionId,
) -> Result<(), Box<dyn Error>> {
    let effective = h.send(SessionLoad {
        session_id: session_id.clone(),
        view: LoadView::Effective,
        include_trashed: false,
    })??;
    assert_eq!(effective.latest_seq, 6);
    assert_eq!(
        effective.latest_run.as_ref().map(|r| r.status),
        Some(RunStatus::Running)
    );
    let eff_seqs: Vec<u64> = effective.entries.iter().map(|e| e.seq).collect();
    assert_eq!(eff_seqs, vec![4, 5, 6]);

    let full = h.send(SessionLoad {
        session_id: session_id.clone(),
        view: LoadView::Full,
        include_trashed: false,
    })??;
    assert!(
        full.entries
            .iter()
            .all(|e| !matches!(e.item, HistoryItem::ObservationMask { .. }))
    );

    let raw = h.send(SessionLoad {
        session_id: session_id.clone(),
        view: LoadView::AuditRaw,
        include_trashed: false,
    })??;
    assert_eq!(raw.entries.len(), 6);

    assert_eq!(
        h.send(SessionList {
            folder_id: FolderFilter::All,
            scope: ListScope::Active,
            include_sub_sessions: false,
            limit: 10,
            offset: 0,
        })??
        .len(),
        1
    );
    assert_eq!(
        h.send(SessionList {
            folder_id: FolderFilter::All,
            scope: ListScope::Active,
            include_sub_sessions: true,
            limit: 10,
            offset: 0,
        })??
        .len(),
        1
    );
    Ok(())
}

fn verify_recorded_events_and_metrics(h: &TestHarness) -> Result<(), Box<dyn Error>> {
    assert!(wait_until(|| {
        h.events
            .lock()
            .is_ok_and(|g| !g.steps.is_empty() && !g.created.is_empty())
    }));
    let events_guard = h.events.lock().map_err(|_| "lock poisoned")?;
    assert_eq!(events_guard.steps.len(), 1);
    assert_eq!(events_guard.steps[0].status, StepStatus::Complete);
    assert!(
        events_guard
            .trash
            .iter()
            .any(|e| e.action == SessionTrashAction::Purged)
    );
    assert!(
        events_guard
            .folders
            .iter()
            .any(|e| e.action == FolderChangeAction::Purged)
    );
    drop(events_guard);

    let metrics = h.handle.metrics();
    assert_eq!(metrics.active_sessions, 1);
    assert!(metrics.total_history_items >= 6);
    assert!(metrics.commit_step_stats.calls >= 2);
    Ok(())
}

fn list_active_sessions(h: &TestHarness) -> Result<Vec<SessionMeta>, Box<dyn Error>> {
    Ok(h.send(SessionList {
        folder_id: FolderFilter::All,
        scope: ListScope::Active,
        include_sub_sessions: false,
        limit: 10,
        offset: 0,
    })??)
}

fn verify_derived_title_from_first_user_message(h: &TestHarness) -> Result<(), Box<dyn Error>> {
    let untitled = h.send(SessionCreate::default())??;
    assert_eq!(untitled.title, None);

    h.send(SessionAppendUserMessage {
        session_id: untitled.session_id.clone(),
        run_id: RunId::new("run-derived-title")?,
        parent_run_id: None,
        message: ConversationMessage::user_text("\n  帮我把侧边栏  标题改成首句\n第二行"),
    })??;

    let listed = list_active_sessions(h)?;
    let derived = listed
        .iter()
        .find(|meta| meta.session_id == untitled.session_id)
        .ok_or("untitled session missing from listing")?;
    assert_eq!(derived.title.as_deref(), Some("帮我把侧边栏 标题改成首句"));

    // An explicit title always wins over the message-derived one.
    let titled = h.send(SessionCreate {
        title: Some("Explicit title".to_owned()),
        ..SessionCreate::default()
    })??;
    h.send(SessionAppendUserMessage {
        session_id: titled.session_id.clone(),
        run_id: RunId::new("run-explicit-title")?,
        parent_run_id: None,
        message: ConversationMessage::user_text("ignored first message"),
    })??;

    let listed = list_active_sessions(h)?;
    let explicit = listed
        .iter()
        .find(|meta| meta.session_id == titled.session_id)
        .ok_or("titled session missing from listing")?;
    assert_eq!(explicit.title.as_deref(), Some("Explicit title"));
    Ok(())
}

#[test]
fn in_memory_session_lifecycle_and_views() -> Result<(), Box<dyn Error>> {
    let h = TestHarness::in_memory()?;
    run_folder_and_trash_suite(&h)?;
    run_history_and_subsession_suite(&h)?;
    verify_derived_title_from_first_user_message(&h)?;
    h.shutdown();
    Ok(())
}

#[test]
fn sqlite_session_lifecycle_and_views() -> Result<(), Box<dyn Error>> {
    let h = TestHarness::sqlite()?;
    run_folder_and_trash_suite(&h)?;
    run_history_and_subsession_suite(&h)?;
    verify_derived_title_from_first_user_message(&h)?;
    h.shutdown();
    Ok(())
}

#[test]
fn concurrent_claim_is_atomic_and_protects_the_whole_folder() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new()?;
    let path = tmp.path().join("shared.db");
    let cfg = SessionModuleConfig::sqlite(&path, tmp.path());
    let a = TestHarness::with_config(&cfg, None)?;
    let b = TestHarness::with_config(&cfg, None)?;
    let (root, child) = setup_folder_hierarchy(&a)?;
    let session = a
        .send(SessionCreate {
            folder_id: Some(child),
            ..SessionCreate::default()
        })??
        .session_id;
    let append = |name: &str| -> Result<_, Box<dyn Error>> {
        Ok(SessionAppendUserMessage {
            session_id: session.clone(),
            run_id: RunId::new(name)?,
            parent_run_id: None,
            message: ConversationMessage::user_text(name),
        })
    };
    let finish = |name: &str| -> Result<_, Box<dyn Error>> {
        Ok(SessionFinishRun {
            session_id: session.clone(),
            run_id: RunId::new(name)?,
            outcome: RunOutcome::Completed {
                total_steps: 0,
                total_usage: TokenUsage::default(),
                finish_reason: FinishReason::Stop,
                truncated: false,
            },
        })
    };
    a.send(append("initial")?)??;
    a.send(finish("initial")?)??;
    let barrier = std::sync::Barrier::new(2);
    let race = |bus: BusHandle, cmd| {
        barrier.wait();
        bus.send_command_wait(Envelope::new(TraceContext::new(), cmd), TIMEOUT)
    };
    let first = append("first")?;
    let second = append("second")?;
    let (x, y) = std::thread::scope(|s| -> Result<_, Box<dyn Error>> {
        let other = s.spawn(|| race(b.bus.clone(), second));
        let x = race(a.bus.clone(), first)?;
        Ok((x, other.join().map_err(|_| "race thread panicked")??))
    })?;
    let (winner, loser, name) = match (x, y) {
        (Ok(2), Err(SystemError::SessionBusy(_))) => (&a, &b, "first"),
        (Err(SystemError::SessionBusy(_)), Ok(2)) => (&b, &a, "second"),
        other => return Err(format!("unexpected simultaneous claims {other:?}").into()),
    };
    assert_eq!(
        loser.send(FolderDelete {
            folder_id: root.clone()
        })?,
        Err(SessionOpError::Busy)
    );
    assert!(list_active_sessions(loser)?[0].busy_elsewhere);
    assert!(!list_active_sessions(winner)?[0].busy_elsewhere);
    winner.send(finish(name)?)??;
    loser.send(append("next")?)??;
    assert!(matches!(
        winner.send(finish(name)?)?,
        Err(SystemError::SessionBusy(_))
    ));
    loser.send(finish("next")?)??;
    winner.send(FolderDelete { folder_id: root })??;
    a.shutdown();
    b.shutdown();
    Ok(())
}
