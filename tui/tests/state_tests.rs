//! Black-box offline deterministic tests for `vela-tui` `state` subsystem (`FCIS`).

// Scenario tests read top to bottom (seed state, inject events, assert products);
// splitting them would turn shared fixtures into parameters. As elsewhere in this
// workspace, only test functions are exempt from the length/complexity thresholds.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)]

#[path = "state_tests/worker.rs"]
mod worker;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use vela_core::{
    DEFAULT_REQUEST_TIMEOUT, SessionBackend, VelaCallError, VelaCallErrorCode, VelaCore, VelaEvent,
    VelaEventKind, VelaOptions, VelaReply, VelaSessionSnapshot,
};
use vela_protocol::contracts::config::GlobalPolicyMode;
use vela_protocol::contracts::model::{ModelStreamReset, ModelTextDelta, ModelThinkingDelta};
use vela_protocol::contracts::orchestrator::{
    ActiveRunInfo, RunCancelled, RunFailed, RunFinished, RunStartReply, RunStarted, StepFinished,
    StepPhaseSummary, StepStarted,
};
use vela_protocol::contracts::policy::{ApprovalRequired, ApprovalWithdrawn, PendingApprovalItem};
use vela_protocol::contracts::session::{
    LoadView, SessionAppendUserMessage, SessionCreate, SessionLoad, SessionLoadResult, SessionMeta,
};
use vela_protocol::{
    ApprovalDecision, ApprovalId, ApprovalScope, CancelReason, ConversationMessage,
    EventDeliveryClass, FinishReason, PolicyMode, ProfileId, RunId, RunOutcome, SessionId,
    StepIndex, StepStatus, SystemError, TokenUsage, ToolCallId, ToolRiskLevel, TraceContext,
};
use vela_tui::config::TuiConfig;
use vela_tui::contracts::{
    ApprovalEvent, CompletionEvent, ComposerEvent, FocusArea, GlobalEvent, HitMap, InputEvent,
    OverlayEvent, QueueEvent, SidebarEvent, SidebarTab, SystemEvent,
};
use vela_tui::input::{InputTranslator, KeyCode, KeyModifiers, RawInput};
use vela_tui::state::{
    ActiveOverlay, AgentPhase, AppCommand, AppStore, ConfigSyncEvent, LocalExecEvent,
    ManagementEvent, PendingCoreRequest, QueuedTurn, RepoStatus, RepoStatusEvent, SceneState,
    SelectedModel, SessionActivity, SessionCreatePurpose, SessionState, SessionSyncStatus,
    StateEffect, StateEngine, StateEvent, StateHandler, TimelineItem, ToastLevel,
    TuiConfigLoadOutcome, WorkingDirectoryFileEntry,
};

// Only one VelaCore can run per test process.
static CORE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[test]
fn regaining_terminal_focus_refreshes_the_cached_git_status() -> Result<(), &'static str> {
    let root = PathBuf::from("/repo");
    let mut store = AppStore::with_working_directory(TuiConfig::default(), root.clone());
    let handler = StateHandler::new();
    let id = store.repo.start_probe(&root).ok_or("initial probe")?;
    let status = RepoStatus {
        branch: Some("main".to_owned()),
        head: None,
        changed: 0,
    };
    let _ = handler.handle(
        &mut store,
        StateEvent::RepoStatus(RepoStatusEvent::Probed {
            id,
            root: root.clone(),
            status: Some(status.clone()),
        }),
    );
    let _ = handler.handle(
        &mut store,
        StateEvent::Input(InputEvent::System(SystemEvent::FocusLost)),
    );
    assert_eq!(store.repo.start_probe(&root), None);
    let _ = handler.handle(
        &mut store,
        StateEvent::Input(InputEvent::System(SystemEvent::FocusGained)),
    );
    assert!(store.repo.start_probe(&root).is_some());
    assert_eq!(store.repo_status(), Some(&status));
    Ok(())
}

async fn wait_for(
    engine: &mut StateEngine,
    reached: impl Fn(&StateEvent) -> bool,
) -> Result<(), Box<dyn std::error::Error>> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = engine.next_event().await {
            let done = reached(&event);
            engine.dispatch(event)?;
            if done {
                return Ok(());
            }
        }
        Err("state events ended before the session operation completed".into())
    })
    .await?
}

async fn finish_fixture_run(
    core: &VelaCore,
    id: &vela_protocol::SessionId,
    run: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    core.request_async(
        vela_protocol::contracts::session::SessionFinishRun {
            session_id: id.clone(),
            run_id: RunId::new(run)?,
            outcome: vela_protocol::RunOutcome::Completed {
                total_steps: 0,
                total_usage: vela_protocol::TokenUsage::default(),
                finish_reason: vela_protocol::FinishReason::Stop,
                truncated: false,
            },
        },
        DEFAULT_REQUEST_TIMEOUT,
    )
    .await??;
    Ok(())
}

#[tokio::test]
async fn sidebar_moves_restores_and_purges_a_persisted_session()
-> Result<(), Box<dyn std::error::Error>> {
    let _core_guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let config = tmp.path().join("core.toml");
    std::fs::write(&config, "")?;
    let core = Arc::new(VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&config)
            .with_session_db_path(tmp.path().join("sessions.db")),
    )?);
    let session = core
        .request_async(
            SessionCreate {
                title: Some("Sidebar lifecycle".to_owned()),
                ..SessionCreate::default()
            },
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await??;
    let id = session.session_id;
    let _ = core
        .request_async(
            SessionAppendUserMessage {
                session_id: id.clone(),
                run_id: RunId::new("sidebar-run")?,
                parent_run_id: None,
                message: ConversationMessage::user_text("persisted history"),
            },
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await??;

    finish_fixture_run(&core, &id, "sidebar-run").await?;
    let (mut engine, _) = StateEngine::boot(Arc::clone(&core), None, tmp.path().to_path_buf())?;
    let sidebar = |engine: &mut StateEngine, event| {
        engine.dispatch(StateEvent::Input(InputEvent::Sidebar(event)))
    };
    wait_for(&mut engine, |event| {
        matches!(
            event,
            StateEvent::Management(ManagementEvent::SessionsListed(Ok(_)))
        )
    })
    .await?;
    engine.dispatch(StateEvent::Input(InputEvent::Global(
        GlobalEvent::ToggleSidebar,
    )))?;
    engine.dispatch(StateEvent::Input(InputEvent::Composer(
        ComposerEvent::InsertChar('x'),
    )))?;
    sidebar(&mut engine, SidebarEvent::DeleteSelected)?;
    wait_for(&mut engine, |event| {
        matches!(
            event,
            StateEvent::Management(ManagementEvent::SessionTrashed {
                outcome: Ok(()),
                ..
            })
        )
    })
    .await?;
    assert_eq!(engine.store().sessions.summaries.len(), 0);
    assert!(engine.store().ui_view.sidebar.open);
    assert!(engine.store().sessions.active_session_id.is_none());
    assert_eq!(engine.store().composer.buffer.as_str(), "x");

    sidebar(&mut engine, SidebarEvent::ToggleTab)?;
    wait_for(&mut engine, |event| matches!(event, StateEvent::Management(ManagementEvent::TrashedSessionsListed { outcome: Ok(entries), .. }) if entries.iter().any(|meta| meta.session_id == id))).await?;
    sidebar(&mut engine, SidebarEvent::RestoreSelected)?;
    wait_for(&mut engine, |event| {
        matches!(
            event,
            StateEvent::Management(ManagementEvent::SessionRestored { outcome: Ok(_), .. })
        )
    })
    .await?;
    assert_eq!(engine.store().ui_view.sidebar.tab, SidebarTab::Trash);
    assert_eq!(engine.store().sessions.summaries[0].session_id, id);
    let restored = core
        .request_async(
            SessionLoad {
                session_id: id.clone(),
                view: LoadView::Full,
                include_trashed: false,
            },
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await??;
    assert_eq!(restored.entries.len(), 1);

    sidebar(&mut engine, SidebarEvent::ToggleTab)?;
    sidebar(&mut engine, SidebarEvent::DeleteSelected)?;
    wait_for(&mut engine, |event| {
        matches!(
            event,
            StateEvent::Management(ManagementEvent::SessionTrashed {
                outcome: Ok(()),
                ..
            })
        )
    })
    .await?;
    sidebar(&mut engine, SidebarEvent::ToggleTab)?;
    wait_for(&mut engine, |event| matches!(event, StateEvent::Management(ManagementEvent::TrashedSessionsListed { outcome: Ok(entries), .. }) if entries.iter().any(|meta| meta.session_id == id))).await?;
    sidebar(&mut engine, SidebarEvent::DeleteSelected)?;
    overlay(&mut engine, OverlayEvent::SelectNext)?;
    overlay(&mut engine, OverlayEvent::Confirm)?;
    wait_for(&mut engine, |event| {
        matches!(
            event,
            StateEvent::Management(ManagementEvent::SessionPurged {
                outcome: Ok(()),
                ..
            })
        )
    })
    .await?;
    let purged = core
        .request_async(
            SessionLoad {
                session_id: id,
                view: LoadView::Full,
                include_trashed: true,
            },
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await?;
    assert!(matches!(purged, Err(SystemError::SessionNotFound(_))));
    engine.shutdown();
    Ok(())
}

#[tokio::test]
async fn sidebar_and_trash_follow_successful_inline_workspace_changes()
-> Result<(), Box<dyn std::error::Error>> {
    let _core_guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let config = tmp.path().join("core.toml");
    std::fs::write(&config, "")?;
    let child = tmp.path().join("child workspace");
    std::fs::create_dir(&child)?;
    let core = Arc::new(VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&config)
            .with_session_db_path(tmp.path().join("sessions.db")),
    )?);
    let mut ids = Vec::new();
    for (title, root, trashed) in [
        ("origin", tmp.path(), false),
        ("one", child.as_path(), false),
        ("two", child.as_path(), false),
        ("origin-trash", tmp.path(), true),
        ("child-trash", child.as_path(), true),
    ] {
        let session = core
            .request_async(
                SessionCreate {
                    title: Some(title.to_owned()),
                    working_directory: Some(root.to_path_buf()),
                    ..SessionCreate::default()
                },
                DEFAULT_REQUEST_TIMEOUT,
            )
            .await??;
        let _ = core
            .request_async(
                SessionAppendUserMessage {
                    session_id: session.session_id.clone(),
                    run_id: RunId::new(format!("history-{title}"))?,
                    parent_run_id: None,
                    message: ConversationMessage::user_text("saved history"),
                },
                DEFAULT_REQUEST_TIMEOUT,
            )
            .await??;
        finish_fixture_run(&core, &session.session_id, &format!("history-{title}")).await?;
        if trashed {
            core.trash_session(session.session_id.clone()).await?;
        }
        ids.push(session.session_id);
    }

    let (mut engine, _) = StateEngine::boot(Arc::clone(&core), None, tmp.path().to_path_buf())?;
    wait_for(&mut engine, |event| {
        matches!(
            event,
            StateEvent::Management(ManagementEvent::SessionsListed(Ok(_)))
        )
    })
    .await?;
    engine.dispatch(StateEvent::Input(InputEvent::Global(
        GlobalEvent::ToggleSidebar,
    )))?;
    wait_for(&mut engine, |event| {
        matches!(
            event,
            StateEvent::CoreResponse { outcome, .. } if matches!(outcome.as_ref(), Ok(VelaReply::SessionLoaded(_)))
        )
    })
    .await?;

    let rows = |engine: &StateEngine| engine.store().ui_view.sidebar.rows(engine.store());
    assert_eq!(rows(&engine)[0].session_id, ids[0]);
    assert_eq!(rows(&engine).len(), 1);
    let sidebar = |engine: &mut StateEngine, event| {
        engine.dispatch(StateEvent::Input(InputEvent::Sidebar(event)))
    };
    sidebar(&mut engine, SidebarEvent::FocusComposer)?;
    assert_eq!(
        run_inline_shell(&mut engine, r#"!cd "child workspace""#).await,
        Some(0)
    );
    assert_eq!(engine.store().effective_working_directory(), child);
    assert_eq!(engine.store().ui_view.scene, SceneState::Workspace);
    assert!(engine.store().sessions.active_session_id.is_none());
    assert!(
        engine.store().sessions.session_states[&ids[0]]
            .timeline
            .iter()
            .any(|item| {
                matches!(item, TimelineItem::UserMessage { text, .. } if text == "saved history")
            })
    );
    assert_eq!(
        engine.store().sessions.session_states[&ids[0]].working_directory(),
        tmp.path()
    );
    let visible: Vec<_> = rows(&engine)
        .into_iter()
        .map(|row| row.session_id)
        .collect();
    assert_eq!(visible.len(), 2);
    assert!(visible.contains(&ids[1]) && visible.contains(&ids[2]));
    for _ in 0..2 {
        engine.dispatch(StateEvent::Input(InputEvent::Global(
            GlobalEvent::ToggleSidebar,
        )))?;
        assert_eq!(engine.store().ui_view.scene, SceneState::Workspace);
        assert!(engine.store().sessions.active_session_id.is_none());
    }
    assert!(
        matches!(run_inline_shell(&mut engine, "!cd missing").await, Some(exit_code) if exit_code != 0)
    );
    assert_eq!(engine.store().effective_working_directory(), child);
    let fresh = engine
        .store()
        .sessions
        .active_session_state()
        .ok_or("new workspace session")?;
    let fresh_id = fresh.meta.session_id.clone();
    assert!(!ids.contains(&fresh_id));
    assert_eq!(fresh.meta.working_directory, child);
    assert!(matches!(
        fresh.timeline.as_slice(),
        [TimelineItem::ShellCard { .. }]
    ));
    assert_eq!(run_inline_shell(&mut engine, "!cd .").await, Some(0));
    assert_eq!(
        engine.store().sessions.active_session_id.as_ref(),
        Some(&fresh_id)
    );

    // A click from the previous frame cannot open a session outside the new workspace.
    sidebar(&mut engine, SidebarEvent::SelectById(ids[2].clone()))?;
    sidebar(&mut engine, SidebarEvent::SelectById(ids[0].clone()))?;
    assert_eq!(
        engine.store().sessions.active_session_id.as_ref(),
        Some(&ids[2])
    );
    wait_for(&mut engine, |event| {
        matches!(
            event,
            StateEvent::CoreResponse { outcome, .. } if matches!(outcome.as_ref(), Ok(VelaReply::SessionLoaded(_)))
        )
    })
    .await?;

    sidebar(&mut engine, SidebarEvent::ToggleTab)?;
    wait_for(&mut engine, |event| matches!(event,
        StateEvent::Management(ManagementEvent::TrashedSessionsListed { outcome: Ok(entries), .. }) if entries.len() == 2
    )).await?;
    sidebar(&mut engine, SidebarEvent::RequestEmptyTrash)?;
    overlay(&mut engine, OverlayEvent::SelectNext)?;
    overlay(&mut engine, OverlayEvent::Confirm)?;
    wait_for(&mut engine, |event| {
        matches!(event,
            StateEvent::Management(ManagementEvent::SessionTrashEmptied { outcomes })
                if matches!(outcomes.as_slice(), [(id, Ok(()))] if id == &ids[4])
        )
    })
    .await?;
    let load = |id: &SessionId| SessionLoad {
        session_id: id.clone(),
        view: LoadView::Full,
        include_trashed: true,
    };
    assert!(
        core.request_async(load(&ids[3]), DEFAULT_REQUEST_TIMEOUT)
            .await?
            .is_ok()
    );
    assert!(matches!(
        core.request_async(load(&ids[4]), DEFAULT_REQUEST_TIMEOUT)
            .await?,
        Err(SystemError::SessionNotFound(_))
    ));
    wait_for(&mut engine, |event| {
        matches!(event,
            StateEvent::Management(ManagementEvent::TrashedSessionsListed { outcome: Ok(entries), .. })
                if entries.len() == 1 && entries[0].session_id == ids[3]
        )
    })
    .await?;

    engine.dispatch(StateEvent::Input(InputEvent::Composer(
        ComposerEvent::FocusComposer,
    )))?;
    assert_eq!(run_inline_shell(&mut engine, "!cd ..").await, Some(0));
    assert_eq!(engine.store().effective_working_directory(), tmp.path());
    assert_eq!(engine.store().ui_view.scene, SceneState::Workspace);
    assert!(engine.store().sessions.active_session_id.is_none());
    assert_eq!(rows(&engine)[0].session_id, ids[0]);
    assert_eq!(rows(&engine).len(), 1);
    assert_eq!(engine.store().ui_view.sidebar.tab, SidebarTab::Trash);
    sidebar(&mut engine, SidebarEvent::RequestEmptyTrash)?;
    if engine.store().ui_view.overlay.is_none() {
        wait_for(&mut engine, |event| {
            matches!(
                event,
                StateEvent::Management(ManagementEvent::TrashedSessionsListed {
                    outcome: Ok(_),
                    ..
                })
            )
        })
        .await?;
        sidebar(&mut engine, SidebarEvent::RequestEmptyTrash)?;
    }
    assert!(matches!(
        engine.store().ui_view.overlay,
        Some(ActiveOverlay::SessionActions(_))
    ));
    overlay(&mut engine, OverlayEvent::Close)?;
    sidebar(&mut engine, SidebarEvent::SelectTab(SidebarTab::Sessions))?;

    assert_eq!(
        run_inline_shell(&mut engine, r#"!cd "child workspace""#).await,
        Some(0)
    );
    for ch in "/new".chars() {
        engine.dispatch(StateEvent::Input(InputEvent::Composer(
            ComposerEvent::InsertChar(ch),
        )))?;
    }
    engine.dispatch(StateEvent::Input(InputEvent::Composer(
        ComposerEvent::Submit,
    )))?;
    assert!(engine.store().sessions.active_session_id.is_none());
    assert_eq!(engine.store().effective_working_directory(), child);
    assert_eq!(rows(&engine).len(), 3);
    engine.shutdown();
    let report = Arc::try_unwrap(core)
        .map_err(|_| "core still in use")?
        .shutdown();
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

fn enable_prompt_submission(store: &mut AppStore) {
    store.config.active_override.active_profile_id = Some(ProfileId::default());
    store.config.active_override.selected_model = Some(SelectedModel {
        provider: "mock".to_owned(),
        model_id: "mock-gpt".to_owned(),
        thinking_effort: None,
        context_window: None,
    });
}

fn make_meta(id: &str, title: &str, working_directory: PathBuf) -> Option<SessionMeta> {
    let session_id = SessionId::new(id).ok()?;
    Some(SessionMeta {
        busy_elsewhere: false,
        session_id: session_id.clone(),
        title: Some(title.to_owned()),
        folder_id: None,
        root_session_id: session_id,
        parent_session_id: None,
        parent_run_id: None,
        working_directory,
        default_profile_id: None,
        next_seq: 1,
        created_at: SystemTime::UNIX_EPOCH,
        updated_at: SystemTime::UNIX_EPOCH,
        deleted_at: None,
        trash_batch_id: None,
    })
}

fn type_and_submit(
    handler: &StateHandler,
    store: &mut AppStore,
    text: &str,
    now: Instant,
) -> Vec<StateEffect> {
    for ch in text.chars() {
        let _ = handler.handle_at(
            store,
            StateEvent::Input(InputEvent::Composer(ComposerEvent::InsertChar(ch))),
            now,
        );
    }
    handler.handle_at(
        store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::Submit)),
        now,
    )
}

fn create_session(handler: &StateHandler, store: &mut AppStore, meta: SessionMeta, now: Instant) {
    let _ = handler.handle_at(
        store,
        StateEvent::CoreResponse {
            request_id: "create".to_owned(),
            pending: Some(PendingCoreRequest::CreateSession {
                purpose: SessionCreatePurpose { initial_turn: None },
            }),
            outcome: Box::new(Ok(VelaReply::SessionCreated(meta))),
        },
        now,
    );
}

fn ack_run_started(
    handler: &StateHandler,
    store: &mut AppStore,
    sess_id: &SessionId,
    run_id: &RunId,
    now: Instant,
) {
    let _ = handler.handle_at(
        store,
        StateEvent::CoreResponse {
            request_id: "start".to_owned(),
            pending: Some(PendingCoreRequest::StartRun {
                session_id: sess_id.clone(),
                prompt_text: String::new(),
            }),
            outcome: Box::new(Ok(VelaReply::RunStarted(RunStartReply {
                run_id: run_id.clone(),
                session_id: sess_id.clone(),
                root_session_id: sess_id.clone(),
                resolved_profile_id: ProfileId::default(),
            }))),
        },
        now,
    );
}

fn emit_core(
    handler: &StateHandler,
    store: &mut AppStore,
    trace: TraceContext,
    kind: VelaEventKind,
    now: Instant,
) -> Vec<StateEffect> {
    handler.handle_at(
        store,
        StateEvent::CoreEvent(Box::new(VelaEvent {
            delivery_class: EventDeliveryClass::CriticalState,
            trace,
            kind,
        })),
        now,
    )
}

#[test]
fn titled_new_session_stays_a_draft_until_first_submission() {
    let session_root = PathBuf::from("/workspace/previous");
    let mut store = AppStore::with_working_directory(TuiConfig::default(), session_root.clone());
    let handler = StateHandler::new();
    let now = Instant::now();
    let Some(mut previous) = make_meta("sess-previous", "Previous", session_root.clone()) else {
        return;
    };
    previous.next_seq = 2;

    let _ = handler.handle_at(
        &mut store,
        StateEvent::Management(ManagementEvent::SessionsListed(Ok(vec![previous.clone()]))),
        now,
    );
    assert_eq!(store.sessions.summaries.as_slice(), &[previous]);
    let _ = type_and_submit(&handler, &mut store, "/session Previous", now);
    assert_eq!(store.effective_working_directory(), session_root);

    let effects = type_and_submit(&handler, &mut store, "/new Named draft", now);
    assert_eq!(effects.len(), 0);
    assert_eq!(store.ui_view.scene, SceneState::Welcome);
    assert!(store.sessions.active_session_id.is_none());
    assert_eq!(store.sessions.summaries.len(), 1);
    assert_eq!(store.effective_working_directory(), session_root);

    enable_prompt_submission(&mut store);
    let effects = type_and_submit(&handler, &mut store, "first message", now);
    assert!(matches!(
        effects.as_slice(),
        [StateEffect::CreateSession {
            title: Some(title),
            working_directory: Some(root),
            purpose: SessionCreatePurpose {
                initial_turn: Some(QueuedTurn::Prompt { input }),
            },
            ..
        }] if title == "Named draft" && root == &session_root && input.plain_text() == "first message"
    ));
}

#[test]
fn welcome_submit_uses_terminal_cwd_creates_session_and_transitions() {
    let cwd = PathBuf::from("/workspace/demo");
    let mut store = AppStore::with_working_directory(TuiConfig::default(), cwd.clone());
    let handler = StateHandler::new();
    let t0 = Instant::now();

    enable_prompt_submission(&mut store);
    let effects = type_and_submit(&handler, &mut store, "hello vela", t0);
    assert!(matches!(
        effects.first(),
        Some(StateEffect::CreateSession { .. })
    ));
    let Some(StateEffect::CreateSession {
        working_directory,
        purpose,
        ..
    }) = effects.into_iter().next()
    else {
        return;
    };
    assert_eq!(working_directory, Some(cwd.clone()));

    let Some(meta) = make_meta("sess-welcome", "hello vela", cwd) else {
        return;
    };
    let reply_effects = handler.handle_at(
        &mut store,
        StateEvent::CoreResponse {
            request_id: "req-1".to_owned(),
            pending: Some(PendingCoreRequest::CreateSession { purpose }),
            outcome: Box::new(Ok(VelaReply::SessionCreated(meta.clone()))),
        },
        t0,
    );

    assert!(matches!(
        store.ui_view.scene,
        SceneState::Transitioning { .. }
    ));
    assert_eq!(
        store.sessions.active_session_id.as_ref(),
        Some(&meta.session_id)
    );
    assert_eq!(store.sessions.summaries.len(), 0);
    assert!(reply_effects.iter().any(
        |e| matches!(e, StateEffect::StartRun { input, .. } if input.plain_text() == "hello vela")
    ));
    let Ok(run_id) = RunId::new("run-welcome") else {
        return;
    };
    ack_run_started(&handler, &mut store, &meta.session_id, &run_id, t0);
    assert_eq!(store.sessions.summaries.len(), 0);
    let _ = emit_core(
        &handler,
        &mut store,
        TraceContext::new()
            .with_session_id(meta.session_id.clone())
            .with_run_id(run_id),
        VelaEventKind::StepStarted(StepStarted {
            step_index: StepIndex::FIRST,
            max_steps: 4,
        }),
        t0,
    );
    assert_eq!(store.sessions.summaries.as_slice(), &[meta]);
}

#[test]
fn welcome_shell_submission_enters_workspace_before_starting_command() {
    let root = PathBuf::from("/workspace");
    let mut store = AppStore::with_working_directory(TuiConfig::default(), root.clone());
    let handler = StateHandler::new();
    let now = Instant::now();
    let effects = type_and_submit(&handler, &mut store, "!sudo -v", now);
    assert!(matches!(
        effects.as_slice(),
        [StateEffect::CreateSession { .. }]
    ));
    let [StateEffect::CreateSession { purpose, .. }] = effects.as_slice() else {
        return;
    };
    let Some(meta) = make_meta("sess-welcome-shell", "shell", root.clone()) else {
        return;
    };
    let effects = handler.handle_at(
        &mut store,
        StateEvent::CoreResponse {
            request_id: "create".to_owned(),
            pending: Some(PendingCoreRequest::CreateSession {
                purpose: purpose.clone(),
            }),
            outcome: Box::new(Ok(VelaReply::SessionCreated(meta))),
        },
        now,
    );
    assert_eq!(store.ui_view.scene, SceneState::Workspace);
    assert!(
        matches!(effects.as_slice(), [StateEffect::SpawnInlineShell { command, cwd, .. }]
        if command == "sudo -v" && cwd == &root)
    );
    assert!(matches!(
        store.sessions.active_session_state().and_then(|ws| ws.timeline.last()),
        Some(TimelineItem::ShellCard { card, .. }) if card.command == "sudo -v"
    ));
}

#[test]
fn symmetric_queue_executes_fifo_and_pauses_on_interrupt() {
    use vela_protocol::ContentPart::{Image, Text};
    let Some(meta) = make_meta("sess-q", "queue", PathBuf::from(".")) else {
        return;
    };
    let sess_id = meta.session_id.clone();
    let Ok(run_id) = RunId::new("run-1") else {
        return;
    };
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let t0 = Instant::now();

    enable_prompt_submission(&mut store);
    create_session(&handler, &mut store, meta, t0);
    assert!(
        type_and_submit(&handler, &mut store, "first prompt", t0)
            .iter()
            .any(|e| matches!(e, StateEffect::StartRun { .. }))
    );
    ack_run_started(&handler, &mut store, &sess_id, &run_id, t0);

    assert_eq!(
        type_and_submit(&handler, &mut store, "!cargo check", t0).len(),
        0
    );
    let image = |data: &str| {
        vela_tui::contracts::ClipboardItem::Image(vela_protocol::ImageInput {
            media_type: "image/png".into(),
            data: data.into(),
            width: 1,
            height: 1,
        })
    };
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::Attach(vec![
            image("YQ=="),
            image("Yg=="),
        ]))),
        t0,
    );
    assert_eq!(
        type_and_submit(&handler, &mut store, "second prompt", t0).len(),
        0
    );

    let cancel_eff = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Global(GlobalEvent::InterruptTask)),
        t0,
    );
    assert!(
        cancel_eff
            .iter()
            .any(|e| matches!(e, StateEffect::CancelRun { .. }))
    );

    let trace = TraceContext::new()
        .with_session_id(sess_id.clone())
        .with_root_session_id(sess_id.clone())
        .with_run_id(run_id);
    let after_cancel = emit_core(
        &handler,
        &mut store,
        trace,
        VelaEventKind::RunCancelled(RunCancelled {
            outcome: RunOutcome::Cancelled {
                reason: CancelReason::UserRequested,
                total_steps: 1,
            },
        }),
        t0,
    );
    assert_eq!(after_cancel.len(), 0);

    let resumed = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Queue(QueueEvent::ResumePaused)),
        t0,
    );
    assert!(resumed.iter().any(
        |e| matches!(e, StateEffect::SpawnInlineShell { command, .. } if command == "cargo check")
    ));

    let Some(SessionActivity::InlineShellRunning { exec_id, .. }) = store
        .sessions
        .session_states
        .get(&sess_id)
        .map(|w| w.activity.clone())
    else {
        return;
    };
    let after_shell = handler.handle_at(
        &mut store,
        StateEvent::LocalExec(LocalExecEvent::InlineExited {
            session_id: sess_id,
            exec_id,
            exit_code: Some(0),
            cancelled: false,
            duration_ms: 12,
        }),
        t0,
    );
    assert!(after_shell.iter().any(|effect| matches!(effect,
        StateEffect::StartRun { input, .. } if matches!(input.parts.as_slice(),
            [Image(first), Text(space), Image(second), Text(prompt)]
            if &*first.data == "YQ==" && space == " " && &*second.data == "Yg==" && prompt == "second prompt"
        )
    )));
}

#[test]
fn partial_prompt_and_tab_redirect_composer_to_running_shell_stdin() {
    let Some(meta) = make_meta("sess-stdin", "stdin", PathBuf::from(".")) else {
        return;
    };
    let sess_id = meta.session_id.clone();
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let t0 = Instant::now();

    create_session(&handler, &mut store, meta, t0);
    let spawn_eff = type_and_submit(&handler, &mut store, "!apt upgrade", t0);
    assert!(matches!(
        spawn_eff.first(),
        Some(StateEffect::SpawnInlineShell { .. })
    ));
    let Some(StateEffect::SpawnInlineShell { exec_id, .. }) = spawn_eff.first().cloned() else {
        return;
    };
    assert!(!store.is_shell_stdin_active());

    let _ = handler.handle_at(
        &mut store,
        StateEvent::LocalExec(LocalExecEvent::InlinePartialOutput {
            session_id: sess_id.clone(),
            exec_id,
            stream: vela_tui::state::ShellStreamKind::Stdout,
            line: "是否继续？ [Y/n] ".to_owned(),
            awaiting_input: true,
        }),
        t0,
    );
    assert!(store.is_shell_stdin_active());

    let stdin_eff = type_and_submit(&handler, &mut store, "y", t0);
    assert_eq!(
        stdin_eff,
        vec![StateEffect::SendShellStdin {
            exec_id,
            bytes: b"y\r".to_vec(),
        }]
    );
    assert_eq!(store.composer.buffer.as_str(), "");

    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::CompleteShell)),
        t0,
    );
    assert!(!store.is_shell_stdin_active());
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::CompleteShell)),
        t0,
    );
    assert!(store.is_shell_stdin_active());

    let _ = handler.handle_at(
        &mut store,
        StateEvent::LocalExec(LocalExecEvent::InlineExited {
            session_id: sess_id,
            exec_id,
            exit_code: Some(0),
            cancelled: false,
            duration_ms: 50,
        }),
        t0,
    );
    assert!(!store.is_shell_stdin_active());
}

#[test]
fn background_session_isolation_and_wake_toast() {
    let cwd = PathBuf::from(".");
    let (Some(meta_a), Some(meta_b)) = (
        make_meta("sess-a", "Alpha", cwd.clone()),
        make_meta("sess-b", "Beta", cwd),
    ) else {
        return;
    };
    let id_a = meta_a.session_id.clone();
    let id_b = meta_b.session_id.clone();
    let Ok(run_a) = RunId::new("run-a") else {
        return;
    };

    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let t0 = Instant::now();

    enable_prompt_submission(&mut store);
    create_session(&handler, &mut store, meta_a, t0);
    if let Some(ws_a) = store.sessions.session_states.get_mut(&id_a) {
        ws_a.activity = SessionActivity::AgentRunning {
            run_id: run_a.clone(),
            step_index: None,
            max_steps: None,
            phase: AgentPhase::Streaming,
        };
        ws_a.queue.pending.push_back(QueuedTurn::Prompt {
            input: ConversationMessage::user_text("queued on alpha"),
        });
    }

    create_session(&handler, &mut store, meta_b, t0);
    assert_eq!(store.sessions.active_session_id, Some(id_b));

    let trace_a = TraceContext::new()
        .with_session_id(id_a.clone())
        .with_root_session_id(id_a.clone())
        .with_run_id(run_a);
    let eff = emit_core(
        &handler,
        &mut store,
        trace_a,
        VelaEventKind::RunFinished(RunFinished {
            outcome: RunOutcome::Completed {
                total_steps: 1,
                total_usage: TokenUsage::default(),
                finish_reason: FinishReason::Stop,
                truncated: false,
            },
        }),
        t0,
    );

    assert!(eff.iter().any(|e| matches!(
        e,
        StateEffect::StartRun { session_id, input, .. } if session_id == &id_a && input.plain_text() == "queued on alpha"
    )));
    assert!(
        store
            .ui_view
            .toast
            .as_ref()
            .is_some_and(|t| t.level == ToastLevel::Info
                && t.message.display(store.config.language()).contains("Alpha"))
    );
}

#[allow(clippy::too_many_lines)]
#[test]
fn child_run_events_preserve_parent_activity_stream_and_queue()
-> Result<(), Box<dyn std::error::Error>> {
    let meta =
        make_meta("sess-parent", "Parent", PathBuf::from(".")).ok_or("invalid parent metadata")?;
    let session_id = meta.session_id.clone();
    let parent_run_id = RunId::new("run-parent")?;
    let child_session_id = SessionId::new("sess-child")?;
    let child_run_id = RunId::new("run-child")?;
    let parent_trace = TraceContext::new()
        .with_session_id(session_id.clone())
        .with_root_session_id(session_id.clone())
        .with_run_id(parent_run_id.clone());
    let child_trace = TraceContext::new()
        .with_session_id(child_session_id.clone())
        .with_root_session_id(session_id.clone())
        .with_run_id(child_run_id.clone())
        .with_parent_run_id(parent_run_id.clone());
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let now = Instant::now();
    enable_prompt_submission(&mut store);
    create_session(&handler, &mut store, meta, now);
    ack_run_started(&handler, &mut store, &session_id, &parent_run_id, now);
    let _ = emit_core(
        &handler,
        &mut store,
        parent_trace.clone(),
        VelaEventKind::ModelTextDelta(ModelTextDelta {
            delta: "parent output".to_owned(),
            attempt: 1,
        }),
        now,
    );
    assert_eq!(
        type_and_submit(&handler, &mut store, "next prompt", now).len(),
        0
    );
    let before = store.clone();
    let completed = RunOutcome::Completed {
        total_steps: 1,
        total_usage: TokenUsage::default(),
        finish_reason: FinishReason::Stop,
        truncated: false,
    };
    for event in [
        VelaEventKind::RunStarted(RunStarted {
            session_id: child_session_id,
            root_session_id: session_id.clone(),
            run_id: child_run_id,
            parent_run_id: Some(parent_run_id),
            parent_tool_call_id: None,
            profile_id: ProfileId::default(),
        }),
        VelaEventKind::StepStarted(StepStarted {
            step_index: StepIndex::FIRST,
            max_steps: 10,
        }),
        VelaEventKind::ModelTextDelta(ModelTextDelta {
            delta: "child output".to_owned(),
            attempt: 1,
        }),
        VelaEventKind::StepFinished(StepFinished {
            step_index: StepIndex::FIRST,
            has_tool_calls: false,
            usage: TokenUsage::default(),
            status: StepStatus::Complete,
        }),
        VelaEventKind::RunFinished(RunFinished {
            outcome: completed.clone(),
        }),
        VelaEventKind::RunFailed(RunFailed {
            outcome: RunOutcome::Failed {
                error: SystemError::model_provider("child failed"),
                total_steps: 1,
            },
        }),
        VelaEventKind::RunCancelled(RunCancelled {
            outcome: RunOutcome::Cancelled {
                reason: CancelReason::UserRequested,
                total_steps: 1,
            },
        }),
    ] {
        let effects = emit_core(&handler, &mut store, child_trace.clone(), event, now);
        assert_eq!(effects.len(), 0);
        assert_eq!(store, before);
    }

    let effects = emit_core(
        &handler,
        &mut store,
        parent_trace,
        VelaEventKind::RunFinished(RunFinished { outcome: completed }),
        now,
    );
    assert!(
        matches!(effects.as_slice(), [StateEffect::StartRun { session_id: id, input, .. }]
        if id == &session_id && input.plain_text() == "next prompt")
    );
    Ok(())
}

#[allow(clippy::too_many_lines)]
#[test]
fn child_approvals_preserve_parent_run_across_live_events_and_snapshot()
-> Result<(), Box<dyn std::error::Error>> {
    for from_snapshot in [false, true] {
        let meta = make_meta("sess-parent", "Parent", PathBuf::from("."))
            .ok_or("invalid parent metadata")?;
        let session_id = meta.session_id.clone();
        let parent_run_id = RunId::new("run-parent")?;
        let parent_step = StepIndex::new(5)?;
        let mut active_runs = Vec::new();
        let mut approvals = Vec::new();
        for i in 1..=2 {
            let child_session = SessionId::new(format!("sess-child-{i}"))?;
            let child_run = RunId::new(format!("run-child-{i}"))?;
            active_runs.push(ActiveRunInfo {
                run_id: child_run.clone(),
                session_id: child_session.clone(),
                root_session_id: session_id.clone(),
                parent_run_id: Some(parent_run_id.clone()),
                step_index: StepIndex::FIRST,
                phase: StepPhaseSummary::CheckingPolicy,
                policy_mode: PolicyMode::Interactive,
            });
            approvals.push(PendingApprovalItem {
                approval_id: ApprovalId::new(format!("approval-{i}"))?,
                session_id: child_session,
                run_id: child_run,
                tool_call_id: ToolCallId::new(format!("tool-{i}"))?,
                tool_name: "shell".to_owned(),
                risk_level: ToolRiskLevel::Mutating,
                reason: "confirm child tool".to_owned(),
                args_summary: "command".to_owned(),
                suggested_scopes: Vec::new(),
            });
        }
        active_runs.push(ActiveRunInfo {
            run_id: parent_run_id.clone(),
            session_id: session_id.clone(),
            root_session_id: session_id.clone(),
            parent_run_id: None,
            step_index: parent_step,
            phase: StepPhaseSummary::ExecutingTools,
            policy_mode: PolicyMode::WorkspaceAuto,
        });
        let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
        let handler = StateHandler::new();
        let now = Instant::now();
        enable_prompt_submission(&mut store);
        create_session(&handler, &mut store, meta.clone(), now);
        ack_run_started(&handler, &mut store, &session_id, &parent_run_id, now);
        if let Some(ws) = store.sessions.session_states.get_mut(&session_id) {
            ws.activity = SessionActivity::AgentRunning {
                run_id: parent_run_id.clone(),
                step_index: Some(parent_step),
                max_steps: Some(10),
                phase: AgentPhase::ToolExecuting,
            };
        }
        store.composer.buffer.insert_paste("draft");

        if from_snapshot {
            let _ = handler.handle_at(
                &mut store,
                StateEvent::CoreResponse {
                    request_id: "load".to_owned(),
                    pending: Some(PendingCoreRequest::LoadSession {
                        session_id: session_id.clone(),
                    }),
                    outcome: Box::new(Ok(VelaReply::SessionLoaded(Box::new(
                        VelaSessionSnapshot {
                            session: SessionLoadResult {
                                prompt: None,
                                meta,
                                entries: Vec::new(),
                                latest_seq: 0,
                                latest_run: None,
                            },
                            active_runs,
                            pending_approvals: approvals.clone(),
                        },
                    )))),
                },
                now,
            );
        } else {
            for approval in &approvals {
                let trace = TraceContext::new()
                    .with_session_id(approval.session_id.clone())
                    .with_root_session_id(session_id.clone())
                    .with_run_id(approval.run_id.clone())
                    .with_parent_run_id(parent_run_id.clone())
                    .with_step_index(StepIndex::FIRST);
                let _ = emit_core(
                    &handler,
                    &mut store,
                    trace,
                    VelaEventKind::ApprovalRequired(ApprovalRequired {
                        approval_id: approval.approval_id.clone(),
                        tool_call_id: approval.tool_call_id.clone(),
                        tool_name: approval.tool_name.clone(),
                        risk_level: approval.risk_level,
                        reason: approval.reason.clone(),
                        args_summary: approval.args_summary.clone(),
                        suggested_scopes: approval.suggested_scopes.clone(),
                    }),
                    now,
                );
            }
        }

        for (index, expected) in approvals.iter().enumerate() {
            let ws = store
                .sessions
                .active_session_state()
                .ok_or("missing workspace")?;
            assert!(
                matches!(&ws.activity, SessionActivity::WaitingApproval { run_id, step_index, approval }
                if run_id == &parent_run_id && *step_index == Some(parent_step) && approval == expected)
            );
            assert_eq!(
                ws.stream.as_ref().map(|stream| &stream.run_id),
                Some(&parent_run_id)
            );
            assert_eq!(store.composer.buffer.as_str(), "");
            if from_snapshot && index == 0 {
                let trace = TraceContext::new()
                    .with_session_id(expected.session_id.clone())
                    .with_root_session_id(session_id.clone())
                    .with_run_id(expected.run_id.clone())
                    .with_parent_run_id(parent_run_id.clone());
                let effects = emit_core(
                    &handler,
                    &mut store,
                    trace,
                    VelaEventKind::RunCancelled(RunCancelled {
                        outcome: RunOutcome::Cancelled {
                            reason: CancelReason::Timeout,
                            total_steps: 1,
                        },
                    }),
                    now,
                );
                assert_eq!(effects.len(), 0);
                continue;
            }
            let effects = handler.handle_at(
                &mut store,
                StateEvent::Input(InputEvent::Approval(ApprovalEvent::AllowOnce)),
                now,
            );
            assert!(
                matches!(effects.as_slice(), [StateEffect::SubmitApproval { approval_id, .. }]
                if approval_id == &expected.approval_id)
            );
        }
        assert_eq!(store.composer.buffer.as_str(), "draft");
        let effects = handler.handle_at(
            &mut store,
            StateEvent::Input(InputEvent::Global(GlobalEvent::InterruptTask)),
            now,
        );
        assert!(
            matches!(effects.as_slice(), [StateEffect::CancelRun { run_id, .. }] if run_id == &parent_run_id)
        );
    }
    Ok(())
}

#[test]
fn stale_run_terminal_preserves_current_run() -> Result<(), Box<dyn std::error::Error>> {
    let meta = make_meta("sess-current", "Current", PathBuf::from("."))
        .ok_or("invalid session metadata")?;
    let session_id = meta.session_id.clone();
    let run_id = RunId::new("run-current")?;
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let now = Instant::now();
    create_session(&handler, &mut store, meta, now);
    ack_run_started(&handler, &mut store, &session_id, &run_id, now);
    let before = store.clone();
    let effects = emit_core(
        &handler,
        &mut store,
        TraceContext::new()
            .with_session_id(session_id)
            .with_run_id(RunId::new("run-old")?),
        VelaEventKind::RunCancelled(RunCancelled {
            outcome: RunOutcome::Cancelled {
                reason: CancelReason::UserRequested,
                total_steps: 1,
            },
        }),
        now,
    );
    assert_eq!(effects.len(), 0);
    assert_eq!(store, before);
    Ok(())
}

#[test]
fn unchanged_event_keeps_the_shared_timeline_buffer() -> Result<(), &'static str> {
    let Some(meta) = make_meta("sess-arc", "Arc", PathBuf::from(".")) else {
        return Err("valid session metadata");
    };
    let sess_id = meta.session_id.clone();
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let t0 = Instant::now();
    create_session(&handler, &mut store, meta, t0);
    // A `!cmd` card is enough timeline content for a copy to be detectable.
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::Paste(
            "!echo hello".to_owned(),
        ))),
        t0,
    );
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::Submit)),
        t0,
    );
    let before = store
        .sessions
        .session_states
        .get(&sess_id)
        .ok_or("workspace")?
        .timeline
        .clone();
    assert!(
        !before.is_empty(),
        "the pasted shell card must reach the timeline"
    );

    // A terminal event for an unknown run is a no-op: the reducer compares the whole store against
    // its before-image, so an unchanged event must leave the shared timeline buffer in place.
    let revision = store.revision();
    let _ = emit_core(
        &handler,
        &mut store,
        TraceContext::new()
            .with_session_id(sess_id.clone())
            .with_root_session_id(sess_id.clone())
            .with_run_id(RunId::new("run-old").map_err(|_| "run id")?),
        VelaEventKind::RunCancelled(RunCancelled {
            outcome: RunOutcome::Cancelled {
                reason: CancelReason::UserRequested,
                total_steps: 1,
            },
        }),
        t0,
    );
    assert_eq!(
        store.revision(),
        revision,
        "a no-op event must not bump the revision"
    );
    let after = store
        .sessions
        .session_states
        .get(&sess_id)
        .ok_or("workspace")?
        .timeline
        .clone();
    assert!(
        Arc::ptr_eq(&before, &after),
        "a no-op event must not replace the shared timeline buffer"
    );
    Ok(())
}

#[test]
fn revision_tracks_the_store_passed_to_each_reducer_call() {
    let handler = StateHandler::new();
    let mut first = AppStore::default();
    let mut second = AppStore::default();
    let resize = StateEvent::Input(InputEvent::System(SystemEvent::Resize {
        cols: 80,
        rows: 24,
    }));

    let _ = handler.handle(&mut first, resize.clone());
    let _ = handler.handle(&mut second, resize.clone());
    let _ = handler.handle(&mut first, resize);
    assert_eq!(first.revision(), 1);
    assert_eq!(second.revision(), 1);
}

#[test]
fn stream_reset_discards_failed_attempt_and_accumulates_usage() {
    let Some(meta) = make_meta("sess-s", "Stream", PathBuf::from(".")) else {
        return;
    };
    let sess_id = meta.session_id.clone();
    let Ok(run_id) = RunId::new("run-s") else {
        return;
    };

    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let t0 = Instant::now();
    create_session(&handler, &mut store, meta, t0);

    let trace = TraceContext::new()
        .with_session_id(sess_id.clone())
        .with_root_session_id(sess_id.clone())
        .with_run_id(run_id.clone());

    for kind in [
        VelaEventKind::RunStarted(RunStarted {
            session_id: sess_id.clone(),
            root_session_id: sess_id.clone(),
            run_id,
            parent_run_id: None,
            parent_tool_call_id: None,
            profile_id: ProfileId::default(),
        }),
        VelaEventKind::StepStarted(StepStarted {
            step_index: StepIndex::FIRST,
            max_steps: 10,
        }),
        VelaEventKind::ModelThinkingDelta(ModelThinkingDelta {
            delta: "stale thought".to_owned(),
            attempt: 1,
        }),
        VelaEventKind::ModelTextDelta(ModelTextDelta {
            delta: "stale text".to_owned(),
            attempt: 1,
        }),
        VelaEventKind::ModelStreamReset(ModelStreamReset {
            failed_attempt: 1,
            next_attempt: 2,
            reason: "retry".to_owned(),
        }),
        VelaEventKind::ModelTextDelta(ModelTextDelta {
            delta: "fresh text".to_owned(),
            attempt: 2,
        }),
        VelaEventKind::StepFinished(StepFinished {
            step_index: StepIndex::FIRST,
            has_tool_calls: false,
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 20,
                ..TokenUsage::default()
            },
            status: StepStatus::Complete,
        }),
    ] {
        let before = store.revision();
        let _ = emit_core(&handler, &mut store, trace.clone(), kind, t0);
        assert_eq!(store.revision(), before + 1);
    }

    let Some(ws) = store.sessions.session_states.get(&sess_id) else {
        return;
    };
    assert!(
        ws.timeline
            .iter()
            .any(|i| matches!(i, TimelineItem::AssistantTurn { text, .. } if text == "fresh text"))
    );
    assert!(!ws.timeline.iter().any(
        |i| matches!(i, TimelineItem::ThinkingBlock { text, .. } if text.contains("stale thought"))
    ));
    assert_eq!(ws.usage.cumulative.input_tokens, 100);
}

#[test]
fn approval_stashes_and_restores_composer_draft() {
    let Some(meta) = make_meta("sess-appr", "Approval", PathBuf::from(".")) else {
        return;
    };
    let sess_id = meta.session_id.clone();
    let (Ok(run_id), Ok(approval_id), Ok(tool_call_id)) = (
        RunId::new("run-a"),
        ApprovalId::new("appr-a"),
        ToolCallId::new("tc-a"),
    ) else {
        return;
    };

    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let t0 = Instant::now();
    create_session(&handler, &mut store, meta, t0);

    let trace = TraceContext::new()
        .with_session_id(sess_id.clone())
        .with_root_session_id(sess_id)
        .with_run_id(run_id);

    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::Paste(
            "queued draft".to_owned(),
        ))),
        t0,
    );
    let _ = emit_core(
        &handler,
        &mut store,
        trace,
        VelaEventKind::ApprovalRequired(ApprovalRequired {
            approval_id: approval_id.clone(),
            tool_call_id,
            tool_name: "edit".to_owned(),
            risk_level: ToolRiskLevel::Mutating,
            reason: "confirm".to_owned(),
            args_summary: "file.rs".to_owned(),
            suggested_scopes: vec![ApprovalScope::Tool {
                tool_name: "edit".to_owned(),
            }],
        }),
        t0,
    );
    assert_eq!(store.composer.buffer.as_str(), "");
    assert!(store.composer.stashed_draft.is_some());

    let eff = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Approval(ApprovalEvent::AllowOnce)),
        t0,
    );
    assert!(eff.iter().any(|e| matches!(
        e,
        StateEffect::SubmitApproval { approval_id: id, decision: ApprovalDecision::AllowOnce, .. }
            if id == &approval_id
    )));
    assert_eq!(store.composer.buffer.as_str(), "queued draft");
    assert!(store.composer.stashed_draft.is_none());
}

#[test]
fn permission_mode_shortcuts_and_slash_command_save_the_global_setting() -> Result<(), String> {
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let now = Instant::now();
    let hit_map = HitMap::new();
    let (mut translator, _) = InputTranslator::new(store.config.tui_config.input.clone());
    assert_eq!(store.config.policy_mode(), PolicyMode::WorkspaceAuto);
    for (revision, (key, modifiers, expected)) in (1..).zip([
        (KeyCode::Tab, KeyModifiers::SHIFT, PolicyMode::FullAuto),
        (
            KeyCode::Char('m'),
            KeyModifiers::ALT,
            PolicyMode::Interactive,
        ),
        (KeyCode::Tab, KeyModifiers::SHIFT, PolicyMode::WorkspaceAuto),
    ]) {
        let input = translator
            .translate(
                RawInput::key_press(key, modifiers),
                &store.to_input_context(&hit_map),
            )
            .ok_or("policy shortcut was not routed")?;
        let before = store.revision();
        let effects = handler.handle_at(&mut store, StateEvent::Input(input), now);
        assert_eq!(
            effects,
            [StateEffect::SetPolicyMode {
                policy_mode: expected
            }]
        );
        assert_eq!(store.revision(), before + 1);
        let _ = handler.handle_at(
            &mut store,
            StateEvent::CoreResponse {
                request_id: "policy".into(),
                pending: Some(PendingCoreRequest::SetPolicyMode),
                outcome: Box::new(Ok(VelaReply::PolicyModeSet(Some(GlobalPolicyMode {
                    revision,
                    policy_mode: Some(expected),
                })))),
            },
            now,
        );
        assert_eq!(store.config.policy_mode(), expected);
    }

    let mut press = |store: &mut AppStore, key| -> Result<Vec<StateEffect>, String> {
        let input = translator
            .translate(
                RawInput::key_press(key, KeyModifiers::NONE),
                &store.to_input_context(&hit_map),
            )
            .ok_or("policy picker key was not routed")?;
        Ok(handler.handle_at(store, StateEvent::Input(input), now))
    };
    assert_eq!(
        type_and_submit(&handler, &mut store, "/policy", now).len(),
        0
    );
    assert!(matches!(
        store.ui_view.overlay,
        Some(ActiveOverlay::PolicyPicker { selected: 1 })
    ));
    assert_eq!(press(&mut store, KeyCode::Left)?.len(), 0);
    assert!(store.ui_view.overlay.is_none());

    assert_eq!(
        type_and_submit(&handler, &mut store, "/policy", now).len(),
        0
    );
    assert_eq!(press(&mut store, KeyCode::Down)?.len(), 0);
    assert_eq!(
        press(&mut store, KeyCode::Right)?,
        [StateEffect::SetPolicyMode {
            policy_mode: PolicyMode::FullAuto
        }]
    );
    assert!(store.ui_view.overlay.is_none());

    for (command, expected) in [
        ("/policy interactive", PolicyMode::Interactive),
        ("/policy WORKSPACE_AUTO", PolicyMode::WorkspaceAuto),
        ("/policy full auto", PolicyMode::FullAuto),
    ] {
        assert_eq!(
            type_and_submit(&handler, &mut store, command, now),
            [StateEffect::SetPolicyMode {
                policy_mode: expected
            }]
        );
    }

    let _ = type_and_submit(&handler, &mut store, "/policy unknown", now);
    assert_eq!(store.config.policy_mode(), PolicyMode::WorkspaceAuto);
    assert_eq!(
        store.ui_view.toast.as_ref().map(|t| t.level),
        Some(ToastLevel::Warn)
    );

    let meta = make_meta("sess-policy", "Policy", PathBuf::from(".")).ok_or("invalid session")?;
    let session_id = meta.session_id.clone();
    create_session(&handler, &mut store, meta, now);
    enable_prompt_submission(&mut store);
    let effects = type_and_submit(&handler, &mut store, "hello", now);
    assert!(matches!(effects.as_slice(), [StateEffect::StartRun {
        session_id: id,
        profile_id: Some(profile),
        ..
    }] if id == &session_id && profile == &ProfileId::default()));
    Ok(())
}

#[test]
fn alt_m_changes_the_current_run_and_withdrawn_approval_restores_the_draft()
-> Result<(), Box<dyn std::error::Error>> {
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let now = Instant::now();
    let meta =
        make_meta("sess-live-mode", "Policy", PathBuf::from(".")).ok_or("invalid session")?;
    let session_id = meta.session_id.clone();
    create_session(&handler, &mut store, meta, now);
    let run_id = RunId::new("run-live-mode")?;
    ack_run_started(&handler, &mut store, &session_id, &run_id, now);
    let draft = StateEvent::Input(InputEvent::Composer(ComposerEvent::Paste(
        "next turn".into(),
    )));
    let _ = handler.handle_at(&mut store, draft, now);
    let approval_id = ApprovalId::new("approval-live-mode")?;
    let trace = TraceContext::new()
        .with_session_id(session_id.clone())
        .with_run_id(run_id);
    let _ = emit_core(
        &handler,
        &mut store,
        trace.clone(),
        VelaEventKind::ApprovalRequired(ApprovalRequired {
            approval_id: approval_id.clone(),
            tool_call_id: ToolCallId::new("live-mode-call")?,
            tool_name: "shell".into(),
            risk_level: ToolRiskLevel::Destructive,
            reason: "confirm".into(),
            args_summary: "git diff".into(),
            suggested_scopes: Vec::new(),
        }),
        now,
    );
    let hit_map = HitMap::new();
    let (mut translator, _) = InputTranslator::new(store.config.tui_config.input.clone());
    let input = translator
        .translate(
            RawInput::key_press(KeyCode::Char('m'), KeyModifiers::ALT),
            &store.to_input_context(&hit_map),
        )
        .ok_or("Alt+m should work while waiting for approval")?;
    let effects = handler.handle_at(&mut store, StateEvent::Input(input), now);
    assert!(matches!(
        effects.as_slice(),
        [StateEffect::SetPolicyMode {
            policy_mode: PolicyMode::FullAuto,
        }]
    ));
    assert_eq!(store.composer.buffer.as_str(), "");
    let _ = emit_core(
        &handler,
        &mut store,
        trace,
        VelaEventKind::ApprovalWithdrawn(ApprovalWithdrawn { approval_id }),
        now,
    );
    assert!(
        store
            .sessions
            .active_session_state()
            .is_some_and(|ws| matches!(ws.activity, SessionActivity::AgentRunning { .. }))
    );
    assert_eq!(store.composer.buffer.as_str(), "next turn");
    Ok(())
}

#[test]
fn path_passthrough_error_rollback_and_reload_preserve() {
    let Some(meta) = make_meta("sess-p", "Path", PathBuf::from(".")) else {
        return;
    };
    let sess_id = meta.session_id.clone();
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let t0 = Instant::now();

    create_session(&handler, &mut store, meta, t0);
    enable_prompt_submission(&mut store);
    let path_eff = type_and_submit(&handler, &mut store, "/etc/hosts", t0);
    assert!(path_eff.iter().any(
        |e| matches!(e, StateEffect::StartRun { input, .. } if input.plain_text() == "/etc/hosts")
    ));

    let _ = handler.handle_at(
        &mut store,
        StateEvent::CoreResponse {
            request_id: "r-fail".to_owned(),
            pending: Some(PendingCoreRequest::StartRun {
                session_id: sess_id.clone(),
                prompt_text: "/etc/hosts".to_owned(),
            }),
            outcome: Box::new(Err(VelaCallError {
                code: VelaCallErrorCode::SessionBusy,
                message: "session busy".to_owned(),
                retryable: true,
            })),
        },
        t0,
    );
    assert!(
        store
            .sessions
            .session_states
            .get(&sess_id)
            .is_some_and(|w| w.timeline.is_empty())
    );
    assert!(
        store
            .ui_view
            .toast
            .as_ref()
            .is_some_and(|t| t.level == ToastLevel::Error)
    );

    let mut custom = TuiConfig::default();
    custom.ui.fps = 120;
    let _ = handler.handle_at(
        &mut store,
        StateEvent::ConfigSync(Box::new(ConfigSyncEvent::Loaded(TuiConfigLoadOutcome {
            config: custom,
            diagnostics: Vec::new(),
        }))),
        t0,
    );
    let _ = handler.handle_at(
        &mut store,
        StateEvent::ConfigSync(Box::new(ConfigSyncEvent::Reloaded(Err(
            "syntax error".to_owned()
        )))),
        t0 + Duration::from_secs(1),
    );
    assert_eq!(store.config.tui_config.ui.fps, 120);
}

fn write_minimal_core_toml(path: &std::path::Path) {
    let content = r#"
[core]
default_profile = "assistant"

[profiles.assistant]
model_id = "mock-gpt:mock"
system_prompt = "assistant"
policy_mode = "interactive"
"#;
    let _ = std::fs::write(path, content);
    let _ = std::fs::write(
        path.with_file_name("providers.toml"),
        r#"
[providers.mock]
default_protocol = "chat_completions"
base_url = "http://127.0.0.1:9/v1"
models = ["mock-gpt"]
"#,
    );
}

async fn receive_configured_models(
    engine: &mut StateEngine,
) -> Result<(), Box<dyn std::error::Error>> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = engine.next_event().await {
            let loaded = matches!(
                event,
                StateEvent::Management(ManagementEvent::ConfiguredModelsLoaded(Ok(_)))
            );
            engine.dispatch(event)?;
            if loaded {
                return Ok(());
            }
        }
        Err("catalog event stream closed".into())
    })
    .await?
}

async fn receive_model_edit(engine: &mut StateEngine) -> Result<(), Box<dyn std::error::Error>> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = engine.next_event().await {
            let outcome = match &event {
                StateEvent::Management(ManagementEvent::ModelConfigEdited { outcome, .. }) => {
                    Some(outcome.clone())
                }
                _ => None,
            };
            engine.dispatch(event)?;
            if let Some(result) = outcome {
                result.map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;
                return Ok(());
            }
        }
        Err("catalog event stream closed".into())
    })
    .await?
}

fn overlay(
    engine: &mut StateEngine,
    event: OverlayEvent,
) -> Result<(), Box<dyn std::error::Error>> {
    engine.dispatch(StateEvent::Input(InputEvent::Overlay(event)))?;
    Ok(())
}

#[tokio::test]
async fn model_menu_reloads_user_presets_without_editing_config()
-> Result<(), Box<dyn std::error::Error>> {
    check_preset_menu(false).await
}

#[tokio::test]
#[ignore = "explicit live check of the models.dev menu action"]
async fn model_menu_checks_live_directory_without_editing_config()
-> Result<(), Box<dyn std::error::Error>> {
    check_preset_menu(true).await
}

async fn check_preset_menu(live: bool) -> Result<(), Box<dyn std::error::Error>> {
    let _guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let config = tmp.path().join("core.toml");
    let offline = "[models]\nauto_update = false\n";
    std::fs::write(&config, offline)?;
    let core = Arc::new(VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&config)
            .with_session_backend(SessionBackend::InMemory),
    )?);
    let (mut engine, _) = StateEngine::boot(core, None, tmp.path().to_path_buf())?;
    receive_configured_models(&mut engine).await?;
    let revision = engine.store().config.core_config_revision;
    let presets = tmp.path().join("presets.toml");
    let hidden = "[[models.presets]]\nid = 'openai'\nhidden = true\n";
    if !live {
        std::fs::write(&presets, hidden)?;
    }
    for ch in (if live { "/model" } else { "/reload" }).chars() {
        engine.dispatch(StateEvent::Input(InputEvent::Composer(
            ComposerEvent::InsertChar(ch),
        )))?;
    }
    engine.dispatch(StateEvent::Input(InputEvent::Composer(
        ComposerEvent::Submit,
    )))?;
    if live {
        overlay(&mut engine, OverlayEvent::Confirm)?;
        overlay(&mut engine, OverlayEvent::SelectNext)?;
        overlay(&mut engine, OverlayEvent::Confirm)?;
    }
    let mut updated = false;
    let mut finished = false;
    tokio::time::timeout(Duration::from_secs(if live { 105 } else { 5 }), async {
        while let Some(event) = engine.next_event().await {
            match &event {
                StateEvent::Management(ManagementEvent::ConfiguredModelsLoaded(Ok(view))) => {
                    assert!(!view.sync_status.auto_update);
                    updated = if live {
                        view.sync_status.checked_at.is_some()
                    } else {
                        !view.presets.providers.iter().any(|p| p.id == "openai")
                    };
                }
                StateEvent::Management(ManagementEvent::PresetsRefreshed(result)) if live => {
                    assert_eq!(result.as_ref(), Ok(&()));
                    finished = true;
                }
                StateEvent::Management(ManagementEvent::CoreConfigReloaded(Ok(_))) if !live => {
                    finished = true;
                }
                _ => {}
            }
            engine.dispatch(event)?;
            if updated && finished {
                break;
            }
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    })
    .await??;
    assert!(updated && finished);
    if live {
        assert!(matches!(
            engine.store().ui_view.overlay,
            Some(ActiveOverlay::ModelManager(_))
        ));
    }
    assert_eq!(engine.store().config.core_config_revision, revision);
    assert_eq!(std::fs::read_to_string(config)?, offline);
    if !live {
        assert_eq!(std::fs::read_to_string(presets)?, hidden);
    }
    engine.shutdown();
    Ok(())
}

#[tokio::test]
async fn model_menu_preset_selection_and_effort_persist_across_reload()
-> Result<(), Box<dyn std::error::Error>> {
    let _core_guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let core_cfg = tmp.path().join("core.toml");
    std::fs::write(&core_cfg, "")?;
    let core = Arc::new(VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&core_cfg)
            .with_session_backend(SessionBackend::InMemory),
    )?);
    let (mut engine, _) = StateEngine::boot(Arc::clone(&core), None, tmp.path().to_path_buf())?;
    receive_configured_models(&mut engine).await?;
    for ch in "/model".chars() {
        engine.dispatch(StateEvent::Input(InputEvent::Composer(
            ComposerEvent::InsertChar(ch),
        )))?;
    }
    engine.dispatch(StateEvent::Input(InputEvent::Composer(
        ComposerEvent::Submit,
    )))?;
    // Right opens management in an empty picker. OpenAI focuses the API key field.
    overlay(&mut engine, OverlayEvent::Cursor { left: false })?;
    overlay(&mut engine, OverlayEvent::Confirm)?;
    for _ in 0..vela_core::auth::providers::OAUTH_PROVIDERS.len() {
        overlay(&mut engine, OverlayEvent::SelectNext)?;
    }
    overlay(&mut engine, OverlayEvent::Confirm)?;
    overlay(&mut engine, OverlayEvent::SelectNext)?;
    overlay(&mut engine, OverlayEvent::Confirm)?;
    assert_eq!(std::fs::read_to_string(&core_cfg)?.len(), 0);
    // Saving an empty key returns focus to the field.
    let key = "test-inline-openai-key";
    overlay(
        &mut engine,
        OverlayEvent::Paste(vela_protocol::SecretString::new(format!("  {key}  "))),
    )?;
    assert!(!format!("{:?}", engine.store().ui_view.overlay).contains(key));
    overlay(&mut engine, OverlayEvent::SelectNext)?;
    overlay(&mut engine, OverlayEvent::Confirm)?;
    receive_model_edit(&mut engine).await?;
    assert_eq!(engine.store().config.models.len(), 0);
    let snapshot = core
        .request_async(
            vela_protocol::contracts::config::ConfigGetModels,
            Duration::from_secs(2),
        )
        .await??;
    let openai = snapshot
        .presets
        .providers
        .iter()
        .find(|p| p.id == "openai")
        .ok_or("missing OpenAI preset")?;
    let first_id = &openai.models[0].id;
    // Select the first two presets, then wrap back to Save regardless of catalog length.
    overlay(&mut engine, OverlayEvent::SelectNext)?;
    overlay(&mut engine, OverlayEvent::FilterChar(' '))?;
    overlay(&mut engine, OverlayEvent::SelectNext)?;
    overlay(&mut engine, OverlayEvent::FilterChar(' '))?;
    overlay(&mut engine, OverlayEvent::SelectPrev)?;
    overlay(&mut engine, OverlayEvent::SelectPrev)?;
    overlay(&mut engine, OverlayEvent::SelectPrev)?;
    overlay(&mut engine, OverlayEvent::Confirm)?;
    receive_model_edit(&mut engine).await?;
    assert_eq!(engine.store().config.models.len(), 2);
    for (configured, preset) in engine.store().config.models.iter().zip(&openai.models) {
        assert_eq!(configured.model_id, preset.id);
        assert_eq!(configured.capabilities, preset.capabilities);
    }
    // Saved page selects one of the two added models.
    overlay(&mut engine, OverlayEvent::Confirm)?;
    overlay(&mut engine, OverlayEvent::Confirm)?;
    assert_eq!(
        engine
            .store()
            .config
            .active_override
            .selected_model
            .as_ref()
            .map(|model| model.model_id.as_str()),
        Some(first_id.as_str())
    );
    // Right opens the current model's effort menu and confirms the selected effort.
    for ch in "/model".chars() {
        engine.dispatch(StateEvent::Input(InputEvent::Composer(
            ComposerEvent::InsertChar(ch),
        )))?;
    }
    engine.dispatch(StateEvent::Input(InputEvent::Composer(
        ComposerEvent::Submit,
    )))?;
    overlay(&mut engine, OverlayEvent::Cursor { left: false })?;
    for _ in 0..3 {
        overlay(&mut engine, OverlayEvent::SelectNext)?;
    }
    overlay(&mut engine, OverlayEvent::Cursor { left: false })?;
    receive_model_edit(&mut engine).await?;
    assert!(matches!(
        engine.store().ui_view.overlay,
        Some(ActiveOverlay::ModelPicker { .. })
    ));
    assert_eq!(
        engine
            .store()
            .config
            .active_override
            .selected_model
            .as_ref()
            .and_then(|model| model.thinking_effort),
        Some(vela_protocol::ThinkingEffort::High)
    );
    core.reload_config().await?;
    assert_eq!(
        core.list_profiles()
            .await?
            .iter()
            .find(|profile| profile.model_id == format!("{first_id}:openai"))
            .and_then(|profile| profile.thinking_effort),
        Some(vela_protocol::ThinkingEffort::High)
    );
    assert_eq!(std::fs::read_to_string(&core_cfg)?, "");
    let config_text = std::fs::read_to_string(tmp.path().join("providers.toml"))?;
    assert!(!config_text.contains("[profiles"));
    assert!(!config_text.contains("thinking_efforts"));
    assert!(config_text.contains("preset = \"openai\""));
    assert!(!config_text.contains("capabilities"));
    assert!(config_text.contains(&format!("api_key = \"{key}\"")));
    assert!(!config_text.contains("api_key_env"));
    let state_text = std::fs::read_to_string(tmp.path().join("state.toml"))?;
    assert!(state_text.contains("thinking_efforts"));
    assert!(!state_text.contains(key));
    engine.shutdown();
    drop(core);
    let restarted = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&core_cfg)
            .with_session_backend(SessionBackend::InMemory),
    )?;
    let providers = restarted
        .request_async(
            vela_protocol::contracts::config::ConfigGetProviders,
            Duration::from_secs(2),
        )
        .await??;
    assert!(
        providers.providers["openai"]
            .api_key
            .as_ref()
            .is_some_and(|saved| saved.expose() == key)
    );
    Ok(())
}

#[tokio::test]
async fn deepseek_preset_is_selectable_and_supports_max_effort()
-> Result<(), Box<dyn std::error::Error>> {
    let _core_guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let core_cfg = tmp.path().join("core.toml");
    std::fs::write(&core_cfg, "")?;
    let core = Arc::new(VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&core_cfg)
            .with_session_backend(SessionBackend::InMemory),
    )?);
    let (mut engine, _) = StateEngine::boot(Arc::clone(&core), None, tmp.path().to_path_buf())?;
    receive_configured_models(&mut engine).await?;
    for ch in "/model".chars() {
        engine.dispatch(StateEvent::Input(InputEvent::Composer(
            ComposerEvent::InsertChar(ch),
        )))?;
    }
    engine.dispatch(StateEvent::Input(InputEvent::Composer(
        ComposerEvent::Submit,
    )))?;
    overlay(&mut engine, OverlayEvent::Cursor { left: false })?;
    overlay(&mut engine, OverlayEvent::Confirm)?;
    for _ in 0..=vela_core::auth::providers::OAUTH_PROVIDERS.len() {
        overlay(&mut engine, OverlayEvent::SelectNext)?;
    }
    overlay(&mut engine, OverlayEvent::Confirm)?;
    // Environment-variable authentication remains available with the preset's suggested name.
    overlay(&mut engine, OverlayEvent::SelectPrev)?;
    overlay(&mut engine, OverlayEvent::Confirm)?;
    for _ in 0..2 {
        overlay(&mut engine, OverlayEvent::SelectNext)?;
    }
    overlay(&mut engine, OverlayEvent::Confirm)?;
    receive_model_edit(&mut engine).await?;
    overlay(&mut engine, OverlayEvent::SelectNext)?;
    overlay(&mut engine, OverlayEvent::FilterChar(' '))?;
    for _ in 0..3 {
        overlay(&mut engine, OverlayEvent::SelectNext)?;
    }
    overlay(&mut engine, OverlayEvent::Confirm)?;
    receive_model_edit(&mut engine).await?;
    overlay(&mut engine, OverlayEvent::Confirm)?;
    assert_eq!(
        engine
            .store()
            .config
            .active_override
            .selected_model
            .as_ref()
            .map(|model| model.model_id.as_str()),
        Some("deepseek-flash")
    );
    for ch in "/model".chars() {
        engine.dispatch(StateEvent::Input(InputEvent::Composer(
            ComposerEvent::InsertChar(ch),
        )))?;
    }
    engine.dispatch(StateEvent::Input(InputEvent::Composer(
        ComposerEvent::Submit,
    )))?;
    overlay(&mut engine, OverlayEvent::OpenModelEffort)?;
    // Default, Off, Low, High, Max.
    for _ in 0..4 {
        overlay(&mut engine, OverlayEvent::SelectNext)?;
    }
    overlay(&mut engine, OverlayEvent::Confirm)?;
    receive_model_edit(&mut engine).await?;
    assert_eq!(
        engine
            .store()
            .config
            .active_override
            .selected_model
            .as_ref()
            .and_then(|model| model.thinking_effort),
        Some(vela_protocol::ThinkingEffort::Max)
    );
    assert!(matches!(
        engine.store().ui_view.overlay,
        Some(ActiveOverlay::ModelPicker { .. })
    ));
    overlay(&mut engine, OverlayEvent::Close)?;
    assert!(engine.store().ui_view.overlay.is_none());
    // Reopen the picker and add another model through its provider.
    for ch in "/model".chars() {
        engine.dispatch(StateEvent::Input(InputEvent::Composer(
            ComposerEvent::InsertChar(ch),
        )))?;
    }
    engine.dispatch(StateEvent::Input(InputEvent::Composer(
        ComposerEvent::Submit,
    )))?;
    overlay(&mut engine, OverlayEvent::Tab { backward: false })?;
    overlay(&mut engine, OverlayEvent::Cursor { left: false })?; // DeepSeek provider
    overlay(&mut engine, OverlayEvent::Cursor { left: false })?; // Add models
    overlay(&mut engine, OverlayEvent::SelectNext)?; // Skip Select all
    overlay(&mut engine, OverlayEvent::SelectNext)?; // Skip the already installed Flash model
    overlay(&mut engine, OverlayEvent::FilterChar(' '))?;
    overlay(&mut engine, OverlayEvent::Cursor { left: false })?; // Confirm directly from the model row
    receive_model_edit(&mut engine).await?;
    overlay(&mut engine, OverlayEvent::Cursor { left: true })?; // Provider
    overlay(&mut engine, OverlayEvent::Cursor { left: true })?; // Manage providers
    overlay(&mut engine, OverlayEvent::Cursor { left: true })?; // Switch model
    for ch in "v4-pro".chars() {
        overlay(&mut engine, OverlayEvent::FilterChar(ch))?;
    }
    overlay(&mut engine, OverlayEvent::Cursor { left: false })?;
    assert!(matches!(
        engine.store().ui_view.overlay,
        Some(ActiveOverlay::ModelManager(_))
    ));
    overlay(&mut engine, OverlayEvent::Cursor { left: true })?;
    assert!(matches!(
        engine.store().ui_view.overlay.as_ref(),
        Some(ActiveOverlay::ModelPicker { picker }) if picker.query == "v4-pro" && picker.selected == 0
    ));
    overlay(&mut engine, OverlayEvent::Cursor { left: false })?;
    overlay(&mut engine, OverlayEvent::SelectNext)?; // Off
    overlay(&mut engine, OverlayEvent::SelectNext)?; // Low
    overlay(&mut engine, OverlayEvent::Cursor { left: false })?;
    receive_model_edit(&mut engine).await?;
    assert!(matches!(
        engine.store().ui_view.overlay.as_ref(),
        Some(ActiveOverlay::ModelPicker { picker }) if picker.query == "v4-pro" && picker.selected == 0
    ));
    assert_eq!(
        engine
            .store()
            .config
            .active_override
            .selected_model
            .as_ref()
            .map(|model| (model.model_id.as_str(), model.thinking_effort)),
        Some(("deepseek-flash", Some(vela_protocol::ThinkingEffort::Max)))
    );
    assert!(engine.store().config.profiles.iter().any(|profile| {
        profile.model_id == "deepseek-v4-pro:deepseek"
            && profile.thinking_effort == Some(vela_protocol::ThinkingEffort::Low)
    }));
    assert_eq!(std::fs::read_to_string(&core_cfg)?, "");
    let config_text = std::fs::read_to_string(tmp.path().join("providers.toml"))?;
    assert!(!config_text.contains("[profiles"));
    assert!(!config_text.contains("thinking_efforts"));
    assert!(config_text.contains("preset = \"deepseek\""));
    assert!(!config_text.contains("default_protocol ="));
    assert!(!config_text.contains("base_url"));
    assert!(!config_text.contains("capabilities"));
    core.reload_config().await?;
    let configured = core
        .request_async(
            vela_protocol::contracts::config::ConfigGetProviders,
            Duration::from_secs(2),
        )
        .await??;
    let models = &configured.providers["deepseek"].models;
    assert!(models[0].capabilities.hosted_web_search);
    assert_eq!(
        models[0].protocol,
        vela_protocol::contracts::config::ModelProtocol::ChatCompletions
    );
    assert!(models[1].capabilities.hosted_web_search);
    assert_eq!(
        models[1].protocol,
        vela_protocol::contracts::config::ModelProtocol::Responses
    );
    assert!(config_text.contains("api_key_env = \"DEEPSEEK_API_KEY\""));
    engine.shutdown();
    drop(core);
    Ok(())
}

async fn change_filtered_worker(
    engine: &mut StateEngine,
    query: &str,
    expected: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let manager = engine.store().config.active_override.clone();
    for ch in query.chars() {
        overlay(engine, OverlayEvent::FilterChar(ch))?;
    }
    overlay(engine, OverlayEvent::FilterChar(' '))?;
    overlay(engine, OverlayEvent::SelectNext)?;
    overlay(engine, OverlayEvent::Confirm)?;
    receive_model_edit(engine).await?;
    assert_eq!(engine.store().config.hybrid.worker.as_deref(), expected);
    assert_eq!(engine.store().config.active_override, manager);
    assert!(matches!(
        engine.store().ui_view.overlay.as_ref(),
        Some(ActiveOverlay::ModelPicker { picker }) if picker.query == query && picker.selected == 0
    ));
    Ok(())
}

#[tokio::test]
async fn model_selection_persists_across_restart() -> Result<(), Box<dyn std::error::Error>> {
    let _core_guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let core_cfg = tmp.path().join("core.toml");
    std::fs::write(&core_cfg, "")?;
    std::fs::write(
        core_cfg.with_file_name("providers.toml"),
        r#"
[providers.mock]
default_protocol = "chat_completions"
base_url = "http://127.0.0.1:9/v1"
models = ["first", "second"]
"#,
    )?;
    let boot = |cfg: &std::path::Path| -> Result<(Arc<VelaCore>, StateEngine), Box<dyn std::error::Error>> {
        let core = Arc::new(VelaCore::boot(
            VelaOptions::new()
                .with_working_directory(tmp.path())
                .with_user_config_path(cfg)
                .with_session_backend(SessionBackend::InMemory),
        )?);
        let (engine, _) = StateEngine::boot(Arc::clone(&core), None, tmp.path().to_path_buf())?;
        Ok((core, engine))
    };

    let (core, mut engine) = boot(&core_cfg)?;
    receive_configured_models(&mut engine).await?;
    assert_eq!(
        engine
            .store()
            .config
            .active_override
            .selected_model
            .as_ref()
            .map(|m| m.model_id.as_str()),
        Some("first")
    );

    // Switch via Space and confirm Manager in the role submenu.
    open_model_picker(&mut engine)?;
    overlay(&mut engine, OverlayEvent::SelectNext)?;
    overlay(&mut engine, OverlayEvent::FilterChar(' '))?;
    overlay(&mut engine, OverlayEvent::Confirm)?;
    receive_model_edit(&mut engine).await?;
    assert_eq!(
        engine
            .store()
            .config
            .active_override
            .selected_model
            .as_ref()
            .map(|m| m.model_id.as_str()),
        Some("second")
    );
    assert!(matches!(
        engine.store().ui_view.overlay.as_ref(),
        Some(ActiveOverlay::ModelPicker { picker }) if picker.selected == 1
    ));
    change_filtered_worker(&mut engine, "fir", Some("mock/first")).await?;
    // Enter on the Worker row closes the list without switching the Manager.
    overlay(&mut engine, OverlayEvent::Confirm)?;
    assert!(engine.store().ui_view.overlay.is_none());
    assert_eq!(
        engine
            .store()
            .config
            .active_override
            .selected_model
            .as_ref()
            .map(|m| m.model_id.as_str()),
        Some("second")
    );
    engine.shutdown();
    drop(core);

    // Restart and verify the switched model is restored as active.
    let (restarted_core, mut restarted_engine) = boot(&core_cfg)?;
    receive_configured_models(&mut restarted_engine).await?;
    assert_eq!(
        restarted_engine
            .store()
            .config
            .active_override
            .selected_model
            .as_ref()
            .map(|m| m.model_id.as_str()),
        Some("second")
    );
    assert_eq!(
        restarted_engine.store().config.hybrid.worker.as_deref(),
        Some("mock/first")
    );
    open_model_picker(&mut restarted_engine)?;
    change_filtered_worker(&mut restarted_engine, "fir", None).await?;
    restarted_engine.shutdown();
    drop(restarted_core);
    Ok(())
}

#[tokio::test]
async fn model_selection_and_last_provider_removal() -> Result<(), Box<dyn std::error::Error>> {
    let _core_guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let core_cfg = tmp.path().join("core.toml");
    std::fs::write(&core_cfg, "")?;
    std::fs::write(
        core_cfg.with_file_name("providers.toml"),
        r#"
[providers.local]
default_protocol = "chat_completions"
base_url = "http://127.0.0.1:9/v1"
models = ["first", "second"]
"#,
    )?;
    let core = Arc::new(VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&core_cfg)
            .with_session_backend(SessionBackend::InMemory),
    )?);
    let (mut engine, _) = StateEngine::boot(Arc::clone(&core), None, tmp.path().to_path_buf())?;
    receive_configured_models(&mut engine).await?;
    for ch in "/model local/second".chars() {
        engine.dispatch(StateEvent::Input(InputEvent::Composer(
            ComposerEvent::InsertChar(ch),
        )))?;
    }
    engine.dispatch(StateEvent::Input(InputEvent::Composer(
        ComposerEvent::Submit,
    )))?;
    receive_model_edit(&mut engine).await?;
    assert_eq!(
        engine
            .store()
            .config
            .active_override
            .selected_model
            .as_ref()
            .map(|model| model.model_id.as_str()),
        Some("second")
    );

    for ch in "/model".chars() {
        engine.dispatch(StateEvent::Input(InputEvent::Composer(
            ComposerEvent::InsertChar(ch),
        )))?;
    }
    engine.dispatch(StateEvent::Input(InputEvent::Composer(
        ComposerEvent::Submit,
    )))?;
    overlay(&mut engine, OverlayEvent::Tab { backward: false })?;
    overlay(&mut engine, OverlayEvent::Confirm)?;
    for _ in 0..2 {
        overlay(&mut engine, OverlayEvent::SelectNext)?;
    }
    overlay(&mut engine, OverlayEvent::Confirm)?;
    overlay(&mut engine, OverlayEvent::SelectNext)?;
    overlay(&mut engine, OverlayEvent::Confirm)?;
    receive_model_edit(&mut engine).await?;
    assert!(!engine.store().config.has_selected_model());
    assert!(
        !std::fs::read_to_string(tmp.path().join("providers.toml"))?.contains("[providers.local]")
    );
    overlay(&mut engine, OverlayEvent::Confirm)?;
    assert!(matches!(
        engine.store().ui_view.overlay,
        Some(ActiveOverlay::ModelPicker { .. })
    ));
    overlay(&mut engine, OverlayEvent::Cursor { left: false })?;
    assert!(matches!(
        engine.store().ui_view.overlay,
        Some(ActiveOverlay::ModelManager(_))
    ));
    engine.shutdown();
    drop(core);
    Ok(())
}

async fn cycle_policy_and_wait(engine: &mut StateEngine) -> Result<(), Box<dyn std::error::Error>> {
    engine.dispatch(StateEvent::Input(InputEvent::Global(
        GlobalEvent::CyclePolicyMode,
    )))?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = engine.next_event().await {
            let applied = matches!(
                event,
                StateEvent::CoreResponse {
                    pending: Some(PendingCoreRequest::SetPolicyMode),
                    ..
                }
            );
            engine.dispatch(event)?;
            if applied {
                break;
            }
        }
        Ok::<(), vela_tui::state::StateError>(())
    })
    .await??;
    Ok(())
}

fn open_model_picker(engine: &mut StateEngine) -> Result<(), Box<dyn std::error::Error>> {
    for ch in "/model".chars() {
        engine.dispatch(StateEvent::Input(InputEvent::Composer(
            ComposerEvent::InsertChar(ch),
        )))?;
    }
    engine.dispatch(StateEvent::Input(InputEvent::Composer(
        ComposerEvent::Submit,
    )))?;
    Ok(())
}

fn open_effort_picker(engine: &mut StateEngine) -> Result<(), Box<dyn std::error::Error>> {
    open_model_picker(engine)?;
    overlay(engine, OverlayEvent::Cursor { left: false })
}

async fn boot_effort_test(
    dir: &std::path::Path,
    model: &str,
) -> Result<(Arc<VelaCore>, StateEngine), Box<dyn std::error::Error>> {
    let core_cfg = dir.join("core.toml");
    std::fs::write(&core_cfg, "[models]\nauto_update=false\n")?;
    std::fs::write(
        dir.join("providers.toml"),
        format!("[providers.work]\npreset='opencode-go'\nmodels=['{model}']\n"),
    )?;
    let core = Arc::new(VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(dir)
            .with_user_config_path(&core_cfg)
            .with_session_backend(SessionBackend::InMemory),
    )?);
    let (mut engine, _) = StateEngine::boot(Arc::clone(&core), None, dir.to_path_buf())?;
    receive_configured_models(&mut engine).await?;
    Ok((core, engine))
}

#[tokio::test]
async fn opencode_deepseek_off_persists_and_default_clears_it()
-> Result<(), Box<dyn std::error::Error>> {
    use vela_protocol::ThinkingEffort;
    let _core_guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let model = "deepseek-v4.1-flash";
    let (core, mut engine) = boot_effort_test(tmp.path(), model).await?;
    for (event, expected, saved) in [
        (OverlayEvent::SelectNext, Some(ThinkingEffort::Off), "off"),
        (OverlayEvent::SelectPrev, None, "default"),
    ] {
        open_effort_picker(&mut engine)?;
        overlay(&mut engine, event)?;
        overlay(&mut engine, OverlayEvent::Confirm)?;
        receive_model_edit(&mut engine).await?;
        assert_eq!(
            engine
                .store()
                .config
                .active_override
                .selected_model
                .as_ref()
                .ok_or("no selected model")?
                .thinking_effort,
            expected
        );
        let state = std::fs::read_to_string(tmp.path().join("state.toml"))?;
        assert!(state.contains(&format!("\"{saved}\"")), "{state}");
    }
    engine.shutdown();
    drop(core);
    Ok(())
}

#[tokio::test]
async fn thinking_effort_saves_immediately_after_a_permission_change()
-> Result<(), Box<dyn std::error::Error>> {
    use vela_protocol::ThinkingEffort;
    let _core_guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let (core, mut engine) = boot_effort_test(tmp.path(), "glm-5.4").await?;
    cycle_policy_and_wait(&mut engine).await?;
    assert_eq!(engine.store().config.policy_mode(), PolicyMode::FullAuto);
    // Do not wait for another background read between the permission reply and the save.
    open_effort_picker(&mut engine)?;
    overlay(&mut engine, OverlayEvent::SelectNext)?;
    overlay(&mut engine, OverlayEvent::Confirm)?;
    receive_model_edit(&mut engine).await?;
    assert!(matches!(
        engine.store().ui_view.overlay,
        Some(ActiveOverlay::ModelPicker { .. })
    ));
    assert_eq!(engine.store().config.policy_mode(), PolicyMode::FullAuto);
    assert_eq!(
        engine
            .store()
            .config
            .active_override
            .selected_model
            .as_ref()
            .and_then(|m| m.thinking_effort),
        Some(ThinkingEffort::Low)
    );
    let view = core
        .request_async(
            vela_protocol::contracts::config::ConfigGetModels,
            DEFAULT_REQUEST_TIMEOUT,
        )
        .await??;
    assert_eq!(
        engine.store().config.core_config_revision,
        Some(view.revision)
    );
    assert!(std::fs::read_to_string(tmp.path().join("state.toml"))?.contains("low"));
    engine.shutdown();
    Ok(())
}

#[tokio::test]
async fn conflicting_model_change_refreshes_the_effort_picker_before_retry()
-> Result<(), Box<dyn std::error::Error>> {
    use vela_protocol::ThinkingEffort;
    let _core_guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let accounts = tmp.path().join("providers.toml");
    let (core, mut engine) = boot_effort_test(tmp.path(), "glm-5.4").await?;
    open_effort_picker(&mut engine)?;
    overlay(&mut engine, OverlayEvent::SelectNext)?;
    overlay(&mut engine, OverlayEvent::SelectNext)?;
    // Move High down by one while the menu is open and the UI still has the old snapshot.
    let changed = r"[providers.work]
preset='opencode-go'
models=[{id='glm-5.4', capabilities={thinking={supported_efforts=['minimal','low','high','max']}}}]
";
    std::fs::write(&accounts, changed)?;
    let revision = core.reload_config().await?.revision;
    overlay(&mut engine, OverlayEvent::Confirm)?;
    let conflict = receive_model_edit(&mut engine)
        .await
        .err()
        .ok_or("stale edit was accepted")?;
    assert!(
        conflict.to_string().contains("model configuration changed"),
        "{conflict}"
    );
    receive_configured_models(&mut engine).await?;
    assert_eq!(engine.store().config.core_config_revision, Some(revision));
    assert!(!tmp.path().join("state.toml").exists());
    assert!(matches!(
        engine.store().ui_view.overlay,
        Some(ActiveOverlay::ModelManager(_))
    ));
    overlay(&mut engine, OverlayEvent::Confirm)?;
    receive_model_edit(&mut engine).await?;
    assert_eq!(
        engine
            .store()
            .config
            .active_override
            .selected_model
            .as_ref()
            .and_then(|m| m.thinking_effort),
        Some(ThinkingEffort::High)
    );
    assert_eq!(std::fs::read_to_string(accounts)?, changed);
    engine.shutdown();
    Ok(())
}

#[tokio::test]
async fn model_selection_tracks_configured_routes_across_reload()
-> Result<(), Box<dyn std::error::Error>> {
    let _core_guard = CORE_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir()?;
    let core_cfg = tmp.path().join("core.toml");
    std::fs::write(&core_cfg, "")?;
    let core = Arc::new(VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(tmp.path())
            .with_user_config_path(&core_cfg)
            .with_session_backend(SessionBackend::InMemory),
    )?);
    let (mut engine, _) = StateEngine::boot(Arc::clone(&core), None, tmp.path().to_path_buf())?;
    receive_configured_models(&mut engine).await?;
    assert!(!engine.store().config.has_selected_model());

    let handler = StateHandler::new();
    let now = Instant::now();
    let mut store = engine.store().clone();
    let effects = type_and_submit(&handler, &mut store, "keep this draft", now);
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, StateEffect::CreateSession { .. }))
    );
    assert_eq!(store.composer.buffer.as_str(), "keep this draft");
    assert!(store.ui_view.toast.as_ref().is_some_and(|toast| {
        toast
            .message
            .display(store.config.language())
            .contains("/model")
    }));

    std::fs::write(
        &core_cfg,
        r#"
[profiles.local]
model_id = "qwen:7b:mock"
policy_mode = "workspace_auto"
"#,
    )?;
    std::fs::write(
        core_cfg.with_file_name("providers.toml"),
        r#"
[providers.mock]
default_protocol = "chat_completions"
base_url = "http://127.0.0.1:9/v1"
models = ["default", "qwen:7b", "unbound"]
"#,
    )?;
    let reload = |engine: &mut StateEngine| -> Result<(), Box<dyn std::error::Error>> {
        for ch in "/reload".chars() {
            engine.dispatch(StateEvent::Input(InputEvent::Composer(
                ComposerEvent::InsertChar(ch),
            )))?;
        }
        engine.dispatch(StateEvent::Input(InputEvent::Composer(
            ComposerEvent::Submit,
        )))?;
        Ok(())
    };
    reload(&mut engine)?;
    receive_configured_models(&mut engine).await?;
    let mut store = engine.store().clone();
    let active = &store.config.active_override;
    assert_eq!(
        active
            .selected_model
            .as_ref()
            .map(|model| model.model_id.as_str()),
        Some("default")
    );
    let initial = active.clone();

    let _ = type_and_submit(&handler, &mut store, "/model mock/unbound", now);
    assert_eq!(store.config.active_override, initial);

    let _ = type_and_submit(&handler, &mut store, "/model mock/qwen:7b", now);
    let active = &store.config.active_override;
    assert_eq!(
        active
            .selected_model
            .as_ref()
            .map(|model| model.model_id.as_str()),
        Some("qwen:7b")
    );
    assert_eq!(store.config.policy_mode(), PolicyMode::WorkspaceAuto);
    let meta =
        make_meta("sess-model", "Model", tmp.path().to_path_buf()).ok_or("invalid test session")?;
    create_session(&handler, &mut store, meta, now);
    let effects = type_and_submit(&handler, &mut store, "use local model", now);
    assert!(effects.iter().any(|effect| matches!(
        effect, StateEffect::StartRun { profile_id: Some(id), .. } if id.as_str() == "local"
    )));

    cycle_policy_and_wait(&mut engine).await?;
    assert_eq!(engine.store().config.policy_mode(), PolicyMode::FullAuto);
    receive_configured_models(&mut engine).await?;
    std::fs::write(tmp.path().join("providers.toml"), "")?;
    std::fs::write(&core_cfg, "[core]\npolicy_mode = \"workspace_auto\"\n")?;
    reload(&mut engine)?;
    receive_configured_models(&mut engine).await?;
    assert!(!engine.store().config.has_selected_model());
    assert_eq!(
        engine.store().config.policy_mode(),
        PolicyMode::WorkspaceAuto
    );
    engine.shutdown();
    let shutdown = Arc::try_unwrap(core)
        .map_err(|_| "core still in use")?
        .shutdown();
    assert_eq!(shutdown.timed_out.len(), 0);
    Ok(())
}

async fn complete_inline_shell_draft(engine: &mut StateEngine, ws_root: &std::path::Path) {
    assert!(std::fs::write(ws_root.join("facade-ok.txt"), "").is_ok());
    assert!(std::fs::write(ws_root.join("facade-other.txt"), "").is_ok());
    for ch in "!echo facade-".chars() {
        let _ = engine.dispatch(StateEvent::Input(InputEvent::Composer(
            ComposerEvent::InsertChar(ch),
        )));
    }
    press_shell_tab(engine).await;
    assert_eq!(engine.store().composer.buffer.as_str(), "!echo facade-o");
    assert!(engine.store().composer.completion.is_none());

    press_shell_tab(engine).await;
    assert_eq!(
        engine
            .store()
            .composer
            .completion
            .as_ref()
            .map(|popup| popup.items.len()),
        Some(2)
    );
    assert!(
        engine
            .dispatch(StateEvent::Input(InputEvent::Completion(
                CompletionEvent::Accept,
            )))
            .is_ok()
    );
    assert_eq!(
        engine.store().composer.buffer.as_str(),
        "!echo facade-ok.txt "
    );
}

async fn press_shell_tab(engine: &mut StateEngine) {
    assert!(
        engine
            .dispatch(StateEvent::Input(InputEvent::Composer(
                ComposerEvent::CompleteShell,
            )))
            .is_ok()
    );
    let scanned = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = engine.next_event().await {
            let is_scan = matches!(
                ev,
                StateEvent::LocalExec(LocalExecEvent::ShellCompletionsScanned { .. })
            );
            assert!(engine.dispatch(ev).is_ok());
            if is_scan {
                return true;
            }
        }
        false
    })
    .await;
    assert!(matches!(scanned, Ok(true)));
}

async fn check_inline_shell_changes_working_directory(
    engine: &mut StateEngine,
    root: &std::path::Path,
) {
    let target = root.join("child workspace");
    assert!(std::fs::create_dir(&target).is_ok());
    assert_eq!(
        run_inline_shell(engine, r#"!cd "child workspace""#).await,
        Some(0)
    );
    assert_eq!(engine.store().effective_working_directory(), target);
    #[cfg(unix)]
    let print_directory = "!pwd";
    #[cfg(windows)]
    let print_directory = "!cmd.exe /C cd";
    assert_eq!(run_inline_shell(engine, print_directory).await, Some(0));
    let last_item = engine
        .store()
        .sessions
        .active_session_state()
        .and_then(|ws| ws.timeline.last());
    assert!(
        matches!(last_item, Some(TimelineItem::ShellCard { card, .. })
        if card.cwd == target && card.lines.iter().any(|line| std::path::Path::new(&line.text) == target))
    );

    assert!(matches!(
        run_inline_shell(engine, "!cd does-not-exist").await,
        Some(code) if code != 0
    ));
    assert_eq!(engine.store().effective_working_directory(), target);
    #[cfg(unix)]
    let compound_cd = "!cd .. && pwd";
    #[cfg(windows)]
    let compound_cd = "!cd .. && cmd.exe /C cd";
    assert_eq!(run_inline_shell(engine, compound_cd).await, Some(0));
    assert_eq!(engine.store().effective_working_directory(), target);
    assert_eq!(run_inline_shell(engine, "!cd ..").await, Some(0));
    assert_eq!(engine.store().effective_working_directory(), root);
}

async fn run_inline_shell(engine: &mut StateEngine, input: &str) -> Option<i32> {
    for event in [
        ComposerEvent::Paste(input.to_owned()),
        ComposerEvent::Submit,
    ] {
        assert!(
            engine
                .dispatch(StateEvent::Input(InputEvent::Composer(event)))
                .is_ok()
        );
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = engine.next_event().await {
            let exit = match &ev {
                StateEvent::LocalExec(LocalExecEvent::InlineExited { exit_code, .. }) => {
                    Some(*exit_code)
                }
                _ => None,
            };
            assert!(engine.dispatch(ev).is_ok());
            if let Some(exit_code) = exit {
                return exit_code;
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

#[test]
fn state_engine_facade_boots_runs_inline_shell_and_shuts_down() {
    let _core_guard = CORE_TEST_LOCK.blocking_lock();
    let Ok(tmp) = tempfile::tempdir() else {
        return;
    };
    let core_cfg = tmp.path().join("core.toml");
    let ws_root = tmp.path().join("ws");
    let _ = std::fs::create_dir_all(ws_root.join(".vela"));
    write_minimal_core_toml(&core_cfg);
    let _ = std::fs::write(ws_root.join(".vela").join("tui.toml"), "[ui]\nfps = 120\n");

    let Ok(core) = VelaCore::boot(
        VelaOptions::new()
            .with_working_directory(&ws_root)
            .with_user_config_path(&core_cfg)
            .with_session_backend(SessionBackend::InMemory),
    ) else {
        return;
    };
    let core = Arc::new(core);

    let Ok(rt) = tokio::runtime::Runtime::new() else {
        return;
    };
    rt.block_on(async {
        let Ok((mut engine, startup_cmds)) =
            StateEngine::boot(Arc::clone(&core), None, ws_root.clone())
        else {
            return;
        };
        assert!(startup_cmds.contains(&AppCommand::UpdateRenderFps(120)));
        assert_eq!(
            engine.store().effective_working_directory(),
            ws_root.as_path()
        );

        complete_inline_shell_draft(&mut engine, &ws_root).await;
        let _ = engine.dispatch(StateEvent::Input(InputEvent::Composer(
            ComposerEvent::Submit,
        )));

        let mut saw_exited = false;
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = engine.next_event().await {
                let is_exit = matches!(
                    ev,
                    StateEvent::LocalExec(LocalExecEvent::InlineExited {
                        exit_code: Some(0),
                        ..
                    })
                );
                let _ = engine.dispatch(ev);
                if is_exit {
                    saw_exited = true;
                    break;
                }
            }
        })
        .await;
        assert!(saw_exited);
        assert!(matches!(core.list_sessions().await, Ok(sessions) if sessions.is_empty()));

        check_inline_shell_changes_working_directory(&mut engine, &ws_root).await;

        let quit_cmds = engine.dispatch(StateEvent::Input(InputEvent::Global(GlobalEvent::Quit)));
        assert!(matches!(quit_cmds.as_deref(), Ok([AppCommand::Quit])));
        engine.shutdown();
    });

    if let Ok(owned) = Arc::try_unwrap(core) {
        assert_eq!(owned.shutdown().timed_out.len(), 0);
    }
}

#[test]
fn provider_command_opens_management_and_uses_the_model_tabs() {
    let handler = StateHandler::new();
    let mut store = AppStore::default();
    let now = Instant::now();
    let press = |store: &mut AppStore, event| {
        let effects = handler.handle_at(store, StateEvent::Input(InputEvent::Overlay(event)), now);
        assert_eq!(effects.len(), 0);
    };

    assert_eq!(
        type_and_submit(&handler, &mut store, "/provider", now).len(),
        0
    );
    let direct = store.ui_view.overlay.clone();
    assert!(matches!(direct, Some(ActiveOverlay::ModelManager(_))));
    press(&mut store, OverlayEvent::Cursor { left: false });
    assert_ne!(store.ui_view.overlay, direct);
    press(&mut store, OverlayEvent::Cursor { left: true });
    assert_eq!(store.ui_view.overlay, direct);
    press(&mut store, OverlayEvent::Cursor { left: true });
    assert!(store.ui_view.overlay.is_none());

    assert_eq!(
        type_and_submit(&handler, &mut store, "/provider", now).len(),
        0
    );
    press(&mut store, OverlayEvent::Tab { backward: false });
    assert!(matches!(
        store.ui_view.overlay,
        Some(ActiveOverlay::ModelPicker { .. })
    ));
    press(&mut store, OverlayEvent::Tab { backward: false });
    assert!(matches!(
        store.ui_view.overlay,
        Some(ActiveOverlay::ModelManager(_))
    ));
    press(&mut store, OverlayEvent::Cursor { left: true });
    assert!(matches!(
        store.ui_view.overlay,
        Some(ActiveOverlay::ModelPicker { .. })
    ));
}

#[test]
fn completion_circular_center_wheel_and_click_accept_preserve_centering() {
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let t0 = Instant::now();

    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::InsertChar('/'))),
        t0,
    );
    assert!(store.composer.completion.is_some());
    let Some(comp) = store.composer.completion.as_ref() else {
        return;
    };
    let count = comp.items.len();
    assert_eq!(count, 12);
    assert_eq!(comp.visible_start(5), count - 2);

    // Wrap to the last item with two commands above it.
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Completion(CompletionEvent::SelectPrev)),
        t0,
    );
    let comp = store.composer.completion.as_ref();
    assert_eq!(
        comp.map(|c| (c.selected, c.scroll_offset)),
        Some((count - 1, count - 3))
    );

    // Moving up keeps the selection centered.
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Completion(CompletionEvent::SelectPrev)),
        t0,
    );
    let comp = store.composer.completion.as_ref();
    assert_eq!(
        comp.map(|c| (c.selected, c.scroll_offset)),
        Some((count - 2, count - 4))
    );

    // Mouse wheel rotates three rows.
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Completion(CompletionEvent::ScrollLines(-3))),
        t0,
    );
    let comp = store.composer.completion.as_ref();
    assert_eq!(
        comp.map(|c| (c.selected, c.scroll_offset)),
        Some((count - 5, count - 7))
    );

    // Clicking index 2 runs `/session` even when another item is highlighted.
    let effects = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Completion(CompletionEvent::AcceptIndex(2))),
        t0,
    );
    assert_eq!(effects.len(), 0);
    assert!(store.ui_view.sidebar.open);
    assert_eq!(store.ui_view.scene, SceneState::Workspace);
    assert_eq!(store.composer.buffer.as_str(), "");
    assert!(store.composer.completion.is_none());
    assert_eq!(
        store.composer.history.recall_prev(""),
        Some("/session".to_owned())
    );
}

#[test]
fn sidebar_cursor_movement_previews_the_highlighted_session() {
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("/repo"));
    let handler = StateHandler::new();
    let now = Instant::now();
    let Some(first) = make_meta("s1", "First session", PathBuf::from("/repo")) else {
        return;
    };
    let Some(second) = make_meta("s2", "Second session", PathBuf::from("/repo")) else {
        return;
    };
    let first_id = first.session_id.clone();
    let second_id = second.session_id.clone();
    store.sessions.summaries.push(first);
    store.sessions.summaries.push(second);

    // `Ctrl+B` reveals the newest session instead of leaving the reading pane blank.
    let effects = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Global(GlobalEvent::ToggleSidebar)),
        now,
    );
    assert_eq!(
        effects.as_slice(),
        [StateEffect::LoadSession {
            session_id: first_id.clone(),
        }]
    );
    assert_eq!(store.sessions.active_session_id.as_ref(), Some(&first_id));
    assert_eq!(store.ui_view.focus, FocusArea::Sidebar);

    // Moving the cursor previews the next session and keeps the keyboard in the sidebar.
    let effects = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Sidebar(SidebarEvent::SelectNext)),
        now,
    );
    assert_eq!(
        effects.as_slice(),
        [StateEffect::LoadSession {
            session_id: second_id.clone(),
        }]
    );
    assert_eq!(store.sessions.active_session_id.as_ref(), Some(&second_id));
    assert_eq!(store.ui_view.sidebar.selected_index, 1);
    assert_eq!(store.ui_view.focus, FocusArea::Sidebar);

    // Wrapping back onto the first session reuses its in-flight load: no duplicate request.
    let effects = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Sidebar(SidebarEvent::SelectNext)),
        now,
    );
    assert_eq!(effects.len(), 0);
    assert_eq!(store.sessions.active_session_id.as_ref(), Some(&first_id));
    assert_eq!(store.ui_view.sidebar.selected_index, 0);
    assert_eq!(store.ui_view.focus, FocusArea::Sidebar);

    // `Enter` promotes the previewed session, hides the sidebar, and returns the keyboard.
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Sidebar(SidebarEvent::OpenSelected)),
        now,
    );
    assert_eq!(store.ui_view.focus, FocusArea::Composer);
    assert!(!store.ui_view.sidebar.open);
    assert_eq!(store.sessions.active_session_id.as_ref(), Some(&first_id));
}

#[test]
fn esc_closes_the_open_sidebar_before_interrupting_the_running_session() {
    let Some(meta) = make_meta("s1", "Running session", PathBuf::from("/repo")) else {
        return;
    };
    let session_id = meta.session_id.clone();
    let Ok(run_id) = RunId::new("run-1") else {
        return;
    };
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("/repo"));
    let handler = StateHandler::new();
    let now = Instant::now();
    enable_prompt_submission(&mut store);
    store.sessions.summaries.push(meta.clone());
    let mut ws = SessionState::from_meta(meta);
    ws.sync_status = SessionSyncStatus::Synced;
    ws.activity = SessionActivity::AgentRunning {
        run_id: run_id.clone(),
        step_index: None,
        max_steps: None,
        phase: AgentPhase::Streaming,
    };
    store.sessions.session_states.insert(session_id.clone(), ws);
    store.sessions.active_session_id = Some(session_id.clone());
    store.ui_view.scene = SceneState::Workspace;
    store.ui_view.sidebar.open = true;
    store.ui_view.focus = FocusArea::Composer;

    // Sidebar visible: the first Esc only dismisses it and leaves the run untouched.
    let effects = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Global(GlobalEvent::CancelOrDismiss)),
        now,
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, StateEffect::CancelRun { .. }))
    );
    assert!(!store.ui_view.sidebar.open);
    assert_eq!(store.ui_view.focus, FocusArea::Composer);
    assert!(matches!(
        store.sessions.session_states[&session_id].activity,
        SessionActivity::AgentRunning { .. }
    ));

    // The second Esc reaches the interrupt path.
    let effects = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Global(GlobalEvent::CancelOrDismiss)),
        now,
    );
    assert!(effects.iter().any(
        |effect| matches!(effect, StateEffect::CancelRun { run_id: id, .. } if id == &run_id)
    ));
}

#[test]
fn sidebar_new_session_returns_to_the_welcome_page() {
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("/repo"));
    let handler = StateHandler::new();
    let now = Instant::now();
    let Some(meta) = make_meta("s1", "Existing session", PathBuf::from("/repo")) else {
        return;
    };
    let id = meta.session_id.clone();
    store.sessions.summaries.push(meta);
    store.sessions.active_session_id = Some(id.clone());
    store.ui_view.scene = SceneState::Workspace;
    store.ui_view.sidebar.open = true;
    store.ui_view.sidebar.tab = SidebarTab::Trash;
    store.ui_view.focus = FocusArea::Sidebar;

    let effects = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Sidebar(SidebarEvent::NewSession)),
        now,
    );
    assert_eq!(effects.len(), 0);
    // Same outcome as `/new`: blank welcome page, no draft, keyboard back in the composer.
    assert_eq!(store.ui_view.scene, SceneState::Welcome);
    assert_eq!(store.ui_view.focus, FocusArea::Composer);
    assert!(store.sessions.active_session_id.is_none());
    // A cleared viewport falls back to the launch root, proving no `/new <title>` draft was kept.
    assert_eq!(store.effective_working_directory(), PathBuf::from("/repo"));
    assert_eq!(store.ui_view.sidebar.tab, SidebarTab::Sessions);
    // Existing sessions stay on disk; nothing is deleted.
    assert_eq!(store.sessions.summaries.len(), 1);
    assert_eq!(store.sessions.summaries[0].session_id, id);
}

#[test]
fn sidebar_browsing_keeps_a_pending_new_draft() {
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("/repo"));
    let handler = StateHandler::new();
    let now = Instant::now();
    let Some(first) = make_meta("s1", "First session", PathBuf::from("/repo")) else {
        return;
    };
    let Some(second) = make_meta("s2", "Second session", PathBuf::from("/repo")) else {
        return;
    };
    store.sessions.summaries.push(first);
    store.sessions.summaries.push(second);

    let effects = type_and_submit(&handler, &mut store, "/new Plan", now);
    assert_eq!(effects.len(), 0);
    assert!(store.sessions.active_session_id.is_none());

    // A pending `/new` draft owns the workspace, so opening and browsing must not replace it.
    let effects = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Global(GlobalEvent::ToggleSidebar)),
        now,
    );
    assert_eq!(effects.len(), 0);
    assert!(store.sessions.active_session_id.is_none());

    let effects = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Sidebar(SidebarEvent::SelectNext)),
        now,
    );
    assert_eq!(effects.len(), 0);
    assert_eq!(store.ui_view.sidebar.selected_index, 1);
    assert!(store.sessions.active_session_id.is_none());
}

#[test]
fn sidebar_cursor_scrolls_the_list_to_keep_its_row_visible() {
    fn step(
        handler: &StateHandler,
        store: &mut AppStore,
        event: SidebarEvent,
        now: Instant,
    ) -> (Option<usize>, usize) {
        let _ = handler.handle_at(store, StateEvent::Input(InputEvent::Sidebar(event)), now);
        (
            store.ui_view.sidebar.selected_row(store),
            store.ui_view.sidebar.scroll_offset,
        )
    }

    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("/repo"));
    let handler = StateHandler::new();
    let now = Instant::now();
    for id in ["s1", "s2", "s3", "s4", "s5"] {
        let Some(meta) = make_meta(id, id, PathBuf::from("/repo")) else {
            return;
        };
        store.sessions.summaries.push(meta);
    }
    // The last rendered frame reported a three-row sidebar viewport.
    store.ui_view.sidebar.visible_rows = 3;

    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Global(GlobalEvent::ToggleSidebar)),
        now,
    );
    assert_eq!(store.ui_view.sidebar.selected_row(&store), Some(0));
    assert_eq!(store.ui_view.sidebar.scroll_offset, 0);

    // Rows 0..3 stay visible; the cursor reaches the bottom edge before the list scrolls by one.
    assert_eq!(
        step(&handler, &mut store, SidebarEvent::SelectNext, now),
        (Some(1), 0)
    );
    assert_eq!(
        step(&handler, &mut store, SidebarEvent::SelectNext, now),
        (Some(2), 0)
    );
    assert_eq!(
        step(&handler, &mut store, SidebarEvent::SelectNext, now),
        (Some(3), 1)
    );
    assert_eq!(
        step(&handler, &mut store, SidebarEvent::SelectNext, now),
        (Some(4), 2)
    );

    // Wrapping to the first session scrolls back up by the minimum amount only.
    assert_eq!(
        step(&handler, &mut store, SidebarEvent::SelectNext, now),
        (Some(0), 0)
    );
    // Wrapping backwards lands the last session on the bottom edge of the viewport.
    assert_eq!(
        step(&handler, &mut store, SidebarEvent::SelectPrev, now),
        (Some(4), 2)
    );
}

#[test]
fn the_first_prompt_titles_the_session_from_its_first_line() {
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("/repo"));
    enable_prompt_submission(&mut store);
    let handler = StateHandler::new();
    let now = Instant::now();
    let Some(mut meta) = make_meta("s1", "placeholder", PathBuf::from("/repo")) else {
        return;
    };
    meta.title = None;
    let session_id = meta.session_id.clone();
    store.sessions.summaries.push(meta.clone());
    let mut ws = SessionState::from_meta(meta);
    ws.sync_status = SessionSyncStatus::Synced;
    store.sessions.session_states.insert(session_id.clone(), ws);
    store.sessions.active_session_id = Some(session_id.clone());
    store.ui_view.scene = SceneState::Workspace;

    let effects = type_and_submit(&handler, &mut store, "帮我把侧边栏  标题改成首句", now);
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, StateEffect::StartRun { .. }))
    );
    // The sidebar row and the workspace metadata both follow the first message, like vela-core.
    assert_eq!(
        store.sessions.summaries[0].title.as_deref(),
        Some("帮我把侧边栏 标题改成首句")
    );
    assert_eq!(
        store.sessions.session_states[&session_id]
            .meta
            .title
            .as_deref(),
        Some("帮我把侧边栏 标题改成首句")
    );
}

#[test]
fn file_completion_replaces_the_whole_reference_and_keeps_prompt_text() {
    let root = PathBuf::from(".");
    let mut store = AppStore::with_working_directory(TuiConfig::default(), root.clone());
    let handler = StateHandler::new();
    let now = Instant::now();
    store
        .composer
        .buffer
        .set_text("看\u{3000}@core/源xx then".to_owned(), false);
    for _ in 0..6 {
        assert!(store.composer.buffer.move_left());
    }
    let effects = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::MoveLeft)),
        now,
    );
    assert!(
        matches!(effects.as_slice(), [StateEffect::ScanWorkingDirectoryFiles { working_directory }] if *working_directory == root)
    );

    let _ = handler.handle_at(
        &mut store,
        StateEvent::ConfigSync(Box::new(ConfigSyncEvent::WorkingDirectoryFilesScanned {
            working_directory: root,
            entries: vec![WorkingDirectoryFileEntry {
                relative_path: "core/源码 文档.rs".to_owned(),
                is_dir: false,
            }],
        })),
        now,
    );
    assert_eq!(
        store
            .composer
            .completion
            .as_ref()
            .map(|comp| comp.items.len()),
        Some(1)
    );
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Completion(CompletionEvent::Accept)),
        now,
    );
    let expected = r"看　@core/源码\ 文档.rs ";
    assert_eq!(store.composer.buffer.as_str(), format!("{expected}then"));
    assert_eq!(store.composer.buffer.cursor_byte(), expected.len());
    assert!(store.composer.completion.is_none());
}

#[test]
fn approval_focus_defaults_to_allow_once_and_supports_inline_deny_note() {
    let Some(meta) = make_meta("sess-appr-note", "Approval Note", PathBuf::from(".")) else {
        return;
    };
    let sess_id = meta.session_id.clone();
    let (Ok(run_id), Ok(appr1), Ok(appr2), Ok(tc1), Ok(tc2)) = (
        RunId::new("run-n"),
        ApprovalId::new("appr-1"),
        ApprovalId::new("appr-2"),
        ToolCallId::new("tc-1"),
        ToolCallId::new("tc-2"),
    ) else {
        return;
    };

    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let t0 = Instant::now();
    create_session(&handler, &mut store, meta, t0);

    let trace = TraceContext::new()
        .with_session_id(sess_id.clone())
        .with_root_session_id(sess_id)
        .with_run_id(run_id);

    let _ = emit_core(
        &handler,
        &mut store,
        trace.clone(),
        VelaEventKind::ApprovalRequired(ApprovalRequired {
            approval_id: appr1.clone(),
            tool_call_id: tc1,
            tool_name: "shell".to_owned(),
            risk_level: ToolRiskLevel::Destructive,
            reason: "delete temp".to_owned(),
            args_summary: "rm -rf tmp".to_owned(),
            suggested_scopes: Vec::new(),
        }),
        t0,
    );
    let _ = emit_core(
        &handler,
        &mut store,
        trace,
        VelaEventKind::ApprovalRequired(ApprovalRequired {
            approval_id: appr2.clone(),
            tool_call_id: tc2,
            tool_name: "edit".to_owned(),
            risk_level: ToolRiskLevel::Mutating,
            reason: "write fix".to_owned(),
            args_summary: "src/lib.rs".to_owned(),
            suggested_scopes: vec![ApprovalScope::Tool {
                tool_name: "edit".to_owned(),
            }],
        }),
        t0,
    );

    // The first choice is AllowOnce even for a destructive tool.
    assert_eq!(store.ui_view.approval_prompt.selected, 0);

    // Inspect detail opens ApprovalDetail; Enter from DenyWithNote enters inline note mode.
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Approval(ApprovalEvent::InspectDetail)),
        t0,
    );
    assert!(store.ui_view.overlay.is_some());

    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Approval(ApprovalEvent::BeginDenyNote)),
        t0,
    );
    assert!(store.ui_view.overlay.is_none());
    assert!(store.ui_view.approval_prompt.editing_note);

    for ch in "use cargo clean".chars() {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::Input(InputEvent::Approval(ApprovalEvent::NoteChar(ch))),
            t0,
        );
    }
    let eff = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Approval(ApprovalEvent::SubmitDenyNote)),
        t0,
    );
    assert!(eff.iter().any(|e| matches!(
        e,
        StateEffect::SubmitApproval {
            approval_id,
            decision: ApprovalDecision::Deny { reason: Some(r) },
            ..
        } if approval_id == &appr1 && r == "use cargo clean"
    )));

    // Advances cleanly to the queued mutating approval, defaulting focus back to AllowOnce (0).
    assert_eq!(
        store.ui_view.approval_prompt.approval_id.as_ref(),
        Some(&appr2)
    );
    assert_eq!(store.ui_view.approval_prompt.selected, 0);
    assert!(!store.ui_view.approval_prompt.editing_note);

    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Approval(ApprovalEvent::SelectNext)),
        t0,
    );
    let eff2 = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Approval(ApprovalEvent::ConfirmSelected)),
        t0,
    );
    assert!(eff2.iter().any(|e| matches!(
        e,
        StateEffect::SubmitApproval {
            approval_id,
            decision: ApprovalDecision::AllowForSession { .. },
            ..
        } if approval_id == &appr2
    )));
}

#[test]
fn arrows_browse_history_only_while_the_composer_is_empty() {
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let now = Instant::now();
    store.composer.history.push("first".to_owned());
    store.composer.history.push("second".to_owned());

    // Empty composer: `Up` walks back through history and stops at the oldest entry.
    for expected in ["second", "first", "first"] {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::Input(InputEvent::Composer(ComposerEvent::MoveUp)),
            now,
        );
        assert_eq!(store.composer.buffer.as_str(), expected);
    }

    // `Down` walks forward again and finally restores the empty draft.
    for expected in ["second", ""] {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::Input(InputEvent::Composer(ComposerEvent::MoveDown)),
            now,
        );
        assert_eq!(store.composer.buffer.as_str(), expected);
    }
}

#[test]
fn arrows_move_the_cursor_inside_a_non_empty_draft() {
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let now = Instant::now();
    store.composer.history.push("recalled".to_owned());
    store
        .composer
        .buffer
        .set_text("alpha\nbeta".to_owned(), false);

    // Cursor starts at the end, so `Up` moves it to the same column of the first line.
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::MoveUp)),
        now,
    );
    assert_eq!(store.composer.buffer.as_str(), "alpha\nbeta");
    assert_eq!(store.composer.buffer.cursor_byte(), 4);

    // At the top of the draft `Up` is a no-op instead of replacing the text with history.
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::MoveUp)),
        now,
    );
    assert_eq!(store.composer.buffer.as_str(), "alpha\nbeta");
    assert_eq!(store.composer.buffer.cursor_byte(), 4);

    // `Down` returns to the last line and stays there.
    for _ in 0..2 {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::Input(InputEvent::Composer(ComposerEvent::MoveDown)),
            now,
        );
        assert_eq!(store.composer.buffer.as_str(), "alpha\nbeta");
        assert_eq!(store.composer.buffer.cursor_byte(), "alpha\nbeta".len());
    }
}

#[test]
fn arrows_jump_to_line_start_and_end_of_a_single_line_draft() {
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let now = Instant::now();
    store.composer.history.push("recalled".to_owned());
    store
        .composer
        .buffer
        .set_text("hello world".to_owned(), false);

    // `Up` at the end of a single-line draft goes to the line start instead of history.
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::MoveUp)),
        now,
    );
    assert_eq!(store.composer.buffer.cursor_byte(), 0);
    assert_eq!(store.composer.buffer.as_str(), "hello world");

    // Already at the line start: stays put and never recalls history.
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::MoveUp)),
        now,
    );
    assert_eq!(store.composer.buffer.cursor_byte(), 0);
    assert_eq!(store.composer.buffer.as_str(), "hello world");

    // `Down` returns to the line end and then stays put.
    for _ in 0..2 {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::Input(InputEvent::Composer(ComposerEvent::MoveDown)),
            now,
        );
        assert_eq!(store.composer.buffer.cursor_byte(), "hello world".len());
        assert_eq!(store.composer.buffer.as_str(), "hello world");
    }
}

#[test]
fn editing_a_recalled_entry_ends_history_browsing() {
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let now = Instant::now();
    store.composer.history.push("older".to_owned());
    store.composer.history.push("newer".to_owned());

    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::MoveUp)),
        now,
    );
    assert_eq!(store.composer.buffer.as_str(), "newer");

    // Typing turns the recalled line into a draft: `Up` must not jump to `older`.
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::InsertChar('!'))),
        now,
    );
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::MoveUp)),
        now,
    );
    assert_eq!(store.composer.buffer.as_str(), "newer!");
    // The edited line is a single-line draft, so `Up` parks the cursor at the line start.
    assert_eq!(store.composer.buffer.cursor_byte(), 0);
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::MoveLineEnd)),
        now,
    );

    // Clearing the composer restarts browsing from the newest entry again.
    for _ in 0.."newer!".len() {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::Input(InputEvent::Composer(ComposerEvent::Backspace)),
            now,
        );
    }
    assert_eq!(store.composer.buffer.as_str(), "");
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::MoveUp)),
        now,
    );
    assert_eq!(store.composer.buffer.as_str(), "newer");
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::MoveUp)),
        now,
    );
    assert_eq!(store.composer.buffer.as_str(), "older");
}

#[test]
fn clipboard_references_survive_edits_and_submit_as_ordered_parts() -> Result<(), &'static str> {
    use vela_protocol::{ContentPart, ImageInput, Modality, contracts::model::ModelDescriptor};
    use vela_tui::contracts::ClipboardItem;
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let handler = StateHandler::new();
    enable_prompt_submission(&mut store);
    store.config.models.push(ModelDescriptor {
        provider: "mock".into(),
        model_id: "mock-gpt".into(),
        display_name: None,
        capabilities: vela_protocol::ModelCapabilities::default(),
    });
    let edit = |store: &mut AppStore, event| {
        handler.handle(store, StateEvent::Input(InputEvent::Composer(event)))
    };
    let image = ImageInput {
        media_type: "image/png".into(),
        data: "ZGF0YQ==".into(),
        width: 1,
        height: 1,
    };
    let attach = || ComposerEvent::Attach(vec![ClipboardItem::Image(image.clone())]);
    assert_eq!(
        edit(&mut store, ComposerEvent::PasteClipboard),
        [StateEffect::ReadClipboard]
    );
    edit(&mut store, attach());
    edit(&mut store, ComposerEvent::Submit);
    assert_eq!(store.composer.buffer.as_str(), "[Image]");
    store.config.models[0]
        .capabilities
        .input_modalities
        .push(Modality::Image);
    edit(&mut store, ComposerEvent::MoveLeft);
    assert_eq!(store.composer.buffer.cursor_byte(), 0);
    edit(&mut store, ComposerEvent::Delete);
    assert_eq!(store.composer.buffer.as_str(), "");
    edit(&mut store, attach());
    edit(&mut store, ComposerEvent::Backspace);
    assert_eq!(store.composer.buffer.as_str(), "");
    edit(&mut store, attach());
    edit(&mut store, ComposerEvent::Clear);
    edit(&mut store, ComposerEvent::Paste("看这里".into()));
    edit(&mut store, ComposerEvent::MoveLeft);
    edit(
        &mut store,
        ComposerEvent::Attach(vec![
            ClipboardItem::File("src/文 件.rs".into()),
            ClipboardItem::Image(image.clone()),
        ]),
    );
    edit(&mut store, ComposerEvent::MoveLineStart);
    edit(&mut store, ComposerEvent::InsertChar('请'));
    let draft = store.composer.buffer.as_str().to_owned();
    assert_eq!(draft, "请看这 @src/文\\ 件.rs [Image]里");
    store.composer.stash_for_approval();
    store.composer.restore_after_approval();
    let effects = edit(&mut store, ComposerEvent::Submit);
    let [StateEffect::CreateSession { purpose, .. }] = effects.as_slice() else {
        return Err("missing session request");
    };
    let meta = make_meta("images", "new", ".".into()).ok_or("meta")?;
    let reply = handler.handle(
        &mut store,
        StateEvent::CoreResponse {
            request_id: "create".to_owned(),
            pending: Some(PendingCoreRequest::CreateSession {
                purpose: purpose.clone(),
            }),
            outcome: Box::new(Ok(VelaReply::SessionCreated(meta))),
        },
    );
    let input = reply
        .iter()
        .find_map(|effect| match effect {
            StateEffect::StartRun { input, .. } => Some(input),
            _ => None,
        })
        .ok_or("missing run")?;
    assert_eq!(input.display_text(), draft);
    assert_eq!(
        input.parts,
        [
            ContentPart::Text("请看这 @src/文\\ 件.rs ".into()),
            ContentPart::Image(image),
            ContentPart::Text("里".into())
        ]
    );
    assert!(!format!("{input:?}").contains("ZGF0YQ=="));
    assert_eq!(store.composer.buffer.as_str(), "");
    edit(&mut store, ComposerEvent::MoveUp);
    assert_eq!(store.composer.buffer.as_str(), input.plain_text());
    Ok(())
}

#[test]
fn large_paste_collapses_in_composer_and_expands_on_submit() -> Result<(), &'static str> {
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let handler = StateHandler::new();
    enable_prompt_submission(&mut store);
    let edit = |store: &mut AppStore, event| {
        handler.handle(store, StateEvent::Input(InputEvent::Composer(event)))
    };

    let whitespace_only = " ".repeat(1500);
    edit(&mut store, ComposerEvent::Paste(whitespace_only));
    assert_eq!(
        store.composer.buffer.as_str(),
        "[Pasted Content 1500 chars]"
    );
    assert_eq!(edit(&mut store, ComposerEvent::Submit), []);
    edit(&mut store, ComposerEvent::Clear);

    let payload = format!("日志开头\n{}", "x".repeat(2924));
    assert_eq!(payload.chars().count(), 2929);
    edit(&mut store, ComposerEvent::Paste("请分析 ".into()));
    edit(&mut store, ComposerEvent::Paste(payload.clone()));
    assert_eq!(
        store.composer.buffer.as_str(),
        "请分析 [Pasted Content 2929 chars]"
    );
    store.composer.stash_for_approval();
    store.composer.restore_after_approval();
    assert_eq!(
        store.composer.buffer.as_str(),
        "请分析 [Pasted Content 2929 chars]"
    );

    let effects = edit(&mut store, ComposerEvent::Submit);
    let [StateEffect::CreateSession { purpose, .. }] = effects.as_slice() else {
        return Err("missing session request");
    };
    let meta = make_meta("large-paste", "new", ".".into()).ok_or("meta")?;
    let reply = handler.handle(
        &mut store,
        StateEvent::CoreResponse {
            request_id: "create".to_owned(),
            pending: Some(PendingCoreRequest::CreateSession {
                purpose: purpose.clone(),
            }),
            outcome: Box::new(Ok(VelaReply::SessionCreated(meta))),
        },
    );
    let input = reply
        .iter()
        .find_map(|effect| match effect {
            StateEffect::StartRun { input, .. } => Some(input),
            _ => None,
        })
        .ok_or("missing run")?;
    let expected = format!("请分析 {payload}");
    assert_eq!(input.plain_text(), expected);
    assert!(store.composer.buffer.is_empty());

    edit(&mut store, ComposerEvent::MoveUp);
    assert_eq!(store.composer.buffer.as_str(), expected);
    Ok(())
}

#[allow(clippy::too_many_lines)]
#[test]
fn run_metrics_deducts_queued_approval_waits_and_tracks_llm_tps()
-> Result<(), Box<dyn std::error::Error>> {
    use vela_protocol::contracts::model::{ModelRequestFinished, ModelRequestTiming};

    let meta =
        make_meta("sess-metrics", "Metrics", PathBuf::from(".")).ok_or("session metadata")?;
    let sess_id = meta.session_id.clone();
    let run_id = RunId::new("run-metrics")?;
    let child_run_id = RunId::new("run-child-metrics")?;
    let child_sess_id = SessionId::new("sess-child-metrics")?;
    let call_1 = ToolCallId::new("call-1")?;
    let call_2 = ToolCallId::new("call-2")?;
    let appr_1 = ApprovalId::new("appr-1")?;
    let appr_2 = ApprovalId::new("appr-2")?;

    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let t0 = Instant::now();
    enable_prompt_submission(&mut store);
    create_session(&handler, &mut store, meta, t0);

    let submit_effects = type_and_submit(&handler, &mut store, "hello metrics", t0);
    assert!(matches!(
        submit_effects.as_slice(),
        [StateEffect::StartRun { .. }]
    ));

    let trace = TraceContext::new()
        .with_session_id(sess_id.clone())
        .with_root_session_id(sess_id.clone())
        .with_run_id(run_id.clone());
    let child_trace = TraceContext::new()
        .with_session_id(child_sess_id)
        .with_root_session_id(sess_id.clone())
        .with_run_id(child_run_id)
        .with_parent_run_id(run_id.clone());

    let _ = emit_core(
        &handler,
        &mut store,
        trace.clone(),
        VelaEventKind::RunStarted(RunStarted {
            session_id: sess_id.clone(),
            root_session_id: sess_id.clone(),
            run_id: run_id.clone(),
            parent_run_id: None,
            parent_tool_call_id: None,
            profile_id: ProfileId::default(),
        }),
        t0 + Duration::from_millis(50),
    );
    let _ = emit_core(
        &handler,
        &mut store,
        trace.clone(),
        VelaEventKind::StepStarted(StepStarted {
            step_index: StepIndex::FIRST,
            max_steps: 4,
        }),
        t0 + Duration::from_millis(60),
    );
    let _ = emit_core(
        &handler,
        &mut store,
        trace.clone(),
        VelaEventKind::ModelRequestFinished(ModelRequestFinished {
            model_id: "gpt-4o".to_owned(),
            provider: "openai".to_owned(),
            usage: Some(TokenUsage {
                input_tokens: 100,
                output_tokens: 120,
                ..TokenUsage::default()
            }),
            timing: Some(ModelRequestTiming {
                duration_ms: 1600,
                attempt_duration_ms: 1600,
                ttft_ms: Some(400),
                decode_ms: Some(1200),
            }),
            cost_micros: Some(1200),
            success: true,
        }),
        t0 + Duration::from_millis(1650),
    );
    let _ = emit_core(
        &handler,
        &mut store,
        trace.clone(),
        VelaEventKind::StepFinished(StepFinished {
            step_index: StepIndex::FIRST,
            has_tool_calls: true,
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 120,
                ..TokenUsage::default()
            },
            status: StepStatus::Complete,
        }),
        t0 + Duration::from_millis(1660),
    );

    // Child model completions must not leak into the parent's LLM throughput stats.
    let _ = emit_core(
        &handler,
        &mut store,
        child_trace,
        VelaEventKind::ModelRequestFinished(ModelRequestFinished {
            model_id: "gpt-4o".to_owned(),
            provider: "openai".to_owned(),
            usage: Some(TokenUsage {
                input_tokens: 999,
                output_tokens: 999,
                ..TokenUsage::default()
            }),
            timing: Some(ModelRequestTiming {
                duration_ms: 5000,
                attempt_duration_ms: 5000,
                ttft_ms: Some(100),
                decode_ms: Some(4900),
            }),
            cost_micros: Some(9999),
            success: true,
        }),
        t0 + Duration::from_millis(1680),
    );

    // Two queued approvals keep WaitingApproval continuous from t0 + 1700ms until t0 + 31700ms.
    for (approval_id, tool_call_id, at_ms) in [
        (appr_1, call_1, 1700_u64),
        (appr_2.clone(), call_2, 5000_u64),
    ] {
        let _ = emit_core(
            &handler,
            &mut store,
            trace.clone(),
            VelaEventKind::ApprovalRequired(ApprovalRequired {
                approval_id,
                tool_call_id,
                tool_name: "shell".to_owned(),
                risk_level: ToolRiskLevel::Destructive,
                reason: "confirm".to_owned(),
                args_summary: "ls".to_owned(),
                suggested_scopes: Vec::new(),
            }),
            t0 + Duration::from_millis(at_ms),
        );
    }
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Approval(ApprovalEvent::AllowOnce)),
        t0 + Duration::from_secs(20),
    );
    // Second approval withdrawn by policy reevaluation also ends WaitingApproval cleanly.
    let _ = emit_core(
        &handler,
        &mut store,
        trace.clone(),
        VelaEventKind::ApprovalWithdrawn(ApprovalWithdrawn {
            approval_id: appr_2,
        }),
        t0 + Duration::from_millis(31_700),
    );

    let step2 = StepIndex::new(2)?;
    let _ = emit_core(
        &handler,
        &mut store,
        trace.clone(),
        VelaEventKind::StepStarted(StepStarted {
            step_index: step2,
            max_steps: 4,
        }),
        t0 + Duration::from_millis(31_800),
    );
    let _ = emit_core(
        &handler,
        &mut store,
        trace.clone(),
        VelaEventKind::ModelTextDelta(ModelTextDelta {
            delta: "All done.".to_owned(),
            attempt: 1,
        }),
        t0 + Duration::from_secs(32),
    );
    let _ = emit_core(
        &handler,
        &mut store,
        trace.clone(),
        VelaEventKind::ModelRequestFinished(ModelRequestFinished {
            model_id: "gpt-4o".to_owned(),
            provider: "openai".to_owned(),
            usage: Some(TokenUsage {
                input_tokens: 220,
                output_tokens: 280,
                ..TokenUsage::default()
            }),
            timing: Some(ModelRequestTiming {
                duration_ms: 3000,
                attempt_duration_ms: 3000,
                ttft_ms: Some(200),
                decode_ms: Some(2800),
            }),
            cost_micros: None,
            success: true,
        }),
        t0 + Duration::from_millis(34_800),
    );
    let _ = emit_core(
        &handler,
        &mut store,
        trace.clone(),
        VelaEventKind::StepFinished(StepFinished {
            step_index: step2,
            has_tool_calls: false,
            usage: TokenUsage {
                input_tokens: 220,
                output_tokens: 280,
                ..TokenUsage::default()
            },
            status: StepStatus::Complete,
        }),
        t0 + Duration::from_millis(34_900),
    );
    let _ = emit_core(
        &handler,
        &mut store,
        trace,
        VelaEventKind::RunFinished(RunFinished {
            outcome: RunOutcome::Completed {
                total_steps: 2,
                total_usage: TokenUsage {
                    input_tokens: 320,
                    output_tokens: 400,
                    ..TokenUsage::default()
                },
                finish_reason: FinishReason::Stop,
                truncated: false,
            },
        }),
        t0 + Duration::from_secs(35),
    );

    let ws = store
        .sessions
        .session_states
        .get(&sess_id)
        .ok_or("missing workspace")?;
    let Some(TimelineItem::RunMetrics { metrics, .. }) = ws.timeline.last() else {
        return Err("expected trailing RunMetrics timeline item".into());
    };
    assert_eq!(metrics.approval_wait_ms, 30_000);
    assert_eq!(metrics.total_duration_ms, 5_000);
    assert_eq!(metrics.llm.request_duration_ms, 4_600);
    assert_eq!(metrics.llm.decode_duration_ms, 4_000);
    assert_eq!(metrics.llm.first_ttft_ms, Some(400));
    assert_eq!(metrics.llm.total_ttft_ms, 600);
    assert_eq!(metrics.llm.usage.input_tokens, 320);
    assert_eq!(metrics.llm.usage.output_tokens, 400);
    // Child-run cost never leaks, and an unpriced parent step marks the total partial.
    assert_eq!(metrics.llm.cost_micros, Some(1200));
    assert!(metrics.llm.cost_partial);
    assert_eq!(metrics.tps().map(|v| (v * 10.0).round()), Some(1000.0));
    Ok(())
}

#[test]
fn cancelled_run_clears_metrics_without_adding_completion_footer()
-> Result<(), Box<dyn std::error::Error>> {
    let meta =
        make_meta("sess-cancel-metrics", "Cancel", PathBuf::from(".")).ok_or("session metadata")?;
    let sess_id = meta.session_id.clone();
    let run_id = RunId::new("run-cancel-metrics")?;
    let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
    let handler = StateHandler::new();
    let t0 = Instant::now();
    create_session(&handler, &mut store, meta, t0);
    let trace = TraceContext::new()
        .with_session_id(sess_id.clone())
        .with_root_session_id(sess_id.clone())
        .with_run_id(run_id.clone());
    let _ = emit_core(
        &handler,
        &mut store,
        trace.clone(),
        VelaEventKind::RunStarted(RunStarted {
            session_id: sess_id.clone(),
            root_session_id: sess_id.clone(),
            run_id,
            parent_run_id: None,
            parent_tool_call_id: None,
            profile_id: ProfileId::default(),
        }),
        t0,
    );
    let _ = emit_core(
        &handler,
        &mut store,
        trace,
        VelaEventKind::RunCancelled(RunCancelled {
            outcome: RunOutcome::Cancelled {
                reason: CancelReason::UserRequested,
                total_steps: 1,
            },
        }),
        t0 + Duration::from_secs(3),
    );
    let ws = store
        .sessions
        .session_states
        .get(&sess_id)
        .ok_or("missing workspace")?;
    assert!(
        !ws.timeline
            .iter()
            .any(|item| matches!(item, TimelineItem::RunMetrics { .. }))
    );
    Ok(())
}

#[test]
fn another_terminal_marks_the_session_read_only_and_keeps_the_composer() -> Result<(), &'static str>
{
    let root = PathBuf::from("/repo");
    let mut store = AppStore::with_working_directory(TuiConfig::default(), root.clone());
    let handler = StateHandler::new();
    let mut meta = make_meta("shared", "work", root).ok_or("metadata")?;
    let id = meta.session_id.clone();
    let mut ws = SessionState::from_meta(meta.clone());
    ws.sync_status = SessionSyncStatus::Synced;
    store.sessions.session_states.insert(id.clone(), ws);
    store.sessions.active_session_id = Some(id.clone());
    store.ui_view.scene = SceneState::Workspace;
    let now = Instant::now();
    meta.busy_elsewhere = true;
    meta.next_seq = 2;
    let effects = handler.handle_at(
        &mut store,
        StateEvent::Management(ManagementEvent::SessionsChanged {
            sessions: vec![meta],
            removed: vec![],
        }),
        now,
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e,StateEffect::LoadSession{session_id} if session_id==&id))
    );
    assert!(
        store
            .sessions
            .active_session_state()
            .ok_or("session")?
            .meta
            .busy_elsewhere
    );
    let effects = type_and_submit(&handler, &mut store, "keep this draft", now);
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, StateEffect::StartRun { .. }))
    );
    assert_eq!(store.composer.buffer.as_str(), "keep this draft");
    Ok(())
}

#[test]
fn resize_and_redraw_screen_emit_redraw_effect_without_clearing_selection() {
    let handler = StateHandler::new();
    let mut store = AppStore::default();
    let now = Instant::now();

    let resize_effects = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::System(SystemEvent::Resize {
            cols: 120,
            rows: 40,
        })),
        now,
    );
    assert_eq!(store.ui_view.viewport.cols, 120);
    assert_eq!(store.ui_view.viewport.rows, 40);
    assert!(resize_effects.contains(&StateEffect::RedrawScreen));

    let redraw_effects = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Global(GlobalEvent::RedrawScreen)),
        now,
    );
    assert_eq!(redraw_effects, vec![StateEffect::RedrawScreen]);
}
