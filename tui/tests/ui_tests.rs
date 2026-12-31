//! Deterministic `TestBackend` snapshot and `HitMap` consistency tests for `ui`.

// Snapshot tests read top to bottom (build the event sequence, render, locate hit
// targets); splitting them would scatter the assertions that mirror the snapshot.
// Only test functions are exempt from the length/complexity thresholds.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)]

#[path = "ui_tests/hosted_search.rs"]
mod hosted_search;
#[path = "ui_tests/selection.rs"]
mod selection;
#[path = "ui_tests/worker.rs"]
mod worker;

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use ratatui::Terminal;
use ratatui::backend::{Backend, TestBackend};
use ratatui::layout::Position;
use ratatui::style::{Color, Modifier};
use unicode_width::UnicodeWidthStr;
use vela_core::{VelaEvent, VelaEventKind, VelaReply, VelaSessionSnapshot};
use vela_protocol::contracts::model::{
    ModelDescriptor, ModelTextDelta, ModelThinkingDelta, ModelToolCallDelta,
};
use vela_protocol::contracts::orchestrator::{StepFinished, StepStarted};
use vela_protocol::contracts::policy::{ApprovalRequired, PendingApprovalItem};
use vela_protocol::contracts::session::{
    HistoryEntry, HistoryItem, SessionLoadResult, SessionMeta,
};
use vela_protocol::contracts::tool::{ToolFinished, ToolStarted};
use vela_protocol::{
    ApprovalId, ApprovalScope, ConversationMessage, EventDeliveryClass, ModelCapabilities,
    PolicyMode, RunId, SessionId, StepIndex, StepRecord, StepStatus, ThinkingEffort, TokenUsage,
    ToolArguments, ToolCall, ToolCallId, ToolResult, ToolRiskLevel, TraceContext,
};

use vela_tui::APP_VERSION_LABEL;
use vela_tui::config::{ReadingAlignment, TuiConfig, UiLanguage};
use vela_tui::contracts::{
    ApprovalEvent, CompletionEvent, ComposerEvent, FocusArea, HitMap, HitTarget, InputEvent,
    OverlayEvent, QueueEvent, SessionChoice, SidebarEvent, SidebarTab, TimelineEvent,
    TimelineItemId,
};
use vela_tui::i18n::UiText;
use vela_tui::input::{InputTranslator, KeyCode, KeyModifiers, RawInput};
use vela_tui::state::{
    ActiveOverlay, ActiveStreamBuffer, AgentPhase, AppStore, CommandId, CommandRegistry,
    CompletionItem, CompletionState, CompletionTrigger, InFlightToolCall, LocalExecEvent,
    ManagementEvent, NoticeLevel, PickerState, QueuedTurn, RepoStatus, SceneState, SelectedModel,
    SessionActivity, SessionState, StateEffect, StateEvent, StateHandler, TimelineItem, ToastLevel,
    ToastNotification, ToolCardStatus,
};
use vela_tui::ui::{
    ColorDepth, DEFAULT_STARFIELD_SEED, RenderLoop, UiEngine, VisualRuntime, render_frame,
};

fn render_to_buffer(
    width: u16,
    height: u16,
    store: &AppStore,
    visual: &mut VisualRuntime,
    now: Instant,
) -> (ratatui::buffer::Buffer, HitMap) {
    let backend = TestBackend::new(width, height);
    let Ok(mut terminal) = Terminal::new(backend);
    let mut hit_map = HitMap::new();
    let draw_res = terminal.draw(|frame| {
        hit_map = render_frame(frame, store, visual, now);
    });
    assert!(draw_res.is_ok(), "draw should succeed");
    (terminal.backend().buffer().clone(), hit_map)
}

fn buffer_row_text(buf: &ratatui::buffer::Buffer, row: u16) -> String {
    let mut out = String::new();
    let mut x = 0_u16;
    while x < buf.area.width {
        if let Some(cell) = buf.cell((x, row)) {
            let sym = cell.symbol();
            out.push_str(sym);
            let w = u16::try_from(sym.width()).unwrap_or(1).max(1);
            x = x.saturating_add(w);
        } else {
            x = x.saturating_add(1);
        }
    }
    out
}

fn buffer_all_text(buf: &ratatui::buffer::Buffer) -> String {
    (0..buf.area.height)
        .map(|y| buffer_row_text(buf, y))
        .collect::<Vec<_>>()
        .join("\n")
}

fn dummy_meta(id: &str, title: &str, root: &str) -> Option<SessionMeta> {
    let res = SessionId::new(id);
    assert!(res.is_ok(), "valid session id");
    let session_id = res.ok()?;
    Some(SessionMeta {
        busy_elsewhere: false,
        session_id: session_id.clone(),
        title: Some(title.to_owned()),
        folder_id: None,
        root_session_id: session_id,
        parent_session_id: None,
        parent_run_id: None,
        working_directory: PathBuf::from(root),
        default_profile_id: None,
        next_seq: 1,
        created_at: SystemTime::UNIX_EPOCH,
        updated_at: SystemTime::UNIX_EPOCH,
        deleted_at: None,
        trash_batch_id: None,
    })
}

fn find_row_col(buf: &ratatui::buffer::Buffer, row: u16, needle: &str) -> Option<u16> {
    let chars: Vec<char> = needle.chars().collect();
    if chars.is_empty() || row >= buf.area.height {
        return None;
    }
    let width = buf.area.width;
    for start in 0..width {
        if usize::from(width - start) < chars.len() {
            break;
        }
        let matches = chars.iter().enumerate().all(|(offset, expected)| {
            let col = start.saturating_add(u16::try_from(offset).unwrap_or(0));
            buf.cell((col, row))
                .and_then(|cell| cell.symbol().chars().next())
                == Some(*expected)
        });
        if matches {
            return Some(start);
        }
    }
    None
}

fn count_braille_and_assert_black_bg(buf: &ratatui::buffer::Buffer) -> usize {
    let mut braille_cells = 0_usize;
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            let Some(cell) = buf.cell((x, y)) else {
                continue;
            };
            let sym = cell.symbol();
            let mut chars = sym.chars();
            let is_braille =
                matches!(chars.next(), Some('\u{2800}'..='\u{28FF}')) && chars.next().is_none();
            if is_braille {
                braille_cells += 1;
                assert_eq!(cell.bg, Color::Rgb(0, 0, 0));
                if let Color::Rgb(r, g, b) = cell.fg {
                    assert!(b >= r && b.saturating_sub(r) <= 22);
                    assert!(g >= r);
                }
            } else if matches!(sym, "·" | "∙") {
                assert_eq!(cell.bg, Color::Rgb(0, 0, 0));
            }
        }
    }
    braille_cells
}

#[test]
fn welcome_screen_starfield_size_ceiling_badge_and_reversible_alignment() {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);

    let (buf, hit_map) = render_to_buffer(100, 32, &store, &mut visual, origin);
    let full_text = buffer_all_text(&buf);
    assert!(buffer_row_text(&buf, 31).contains("Use /provider to add a provider"));
    assert_eq!(
        find_row_col(&buf, 31, "/provider")
            .and_then(|x| buf.cell((x, 31)))
            .map(|cell| cell.fg),
        Some(Color::Rgb(138, 173, 244))
    );
    assert!(
        !full_text.contains('█')
            && !full_text.contains('▀')
            && !full_text.contains('▄')
            && !full_text.contains('▪'),
        "starfield must avoid full-block and bulky half-block stars"
    );
    assert_eq!(hit_map.hit_test(50, 14), Some(&HitTarget::ComposerArea));

    assert_eq!(
        buf.cell((0, 0)).map(|cell| cell.bg),
        Some(Color::Rgb(0, 0, 0))
    );
    let braille_cells = count_braille_and_assert_black_bg(&buf);
    assert!(
        braille_cells > 0,
        "welcome screen should render Braille sub-pixel galaxy dust"
    );

    // Configure model -> bottom-right badge updates in place.
    store.config.active_override.selected_model = Some(SelectedModel {
        provider: "anthropic".to_owned(),
        model_id: "claude-sonnet-4".to_owned(),
        thinking_effort: Some(ThinkingEffort::High),
        context_window: Some(200_000),
    });
    let (buf_model, _) = render_to_buffer(100, 32, &store, &mut visual, origin);
    assert!(buffer_row_text(&buf_model, 31).contains("anthropic · claude-sonnet-4 · high"));

    // Short text centers around middle, long text switches to left-aligned lane, clearing reverts.
    store.composer.buffer.set_text("hello".to_owned(), false);
    let (buf_short, _) = render_to_buffer(100, 32, &store, &mut visual, origin);
    let hello_col = find_row_col(&buf_short, 14, "hello").unwrap_or(0);
    assert!(hello_col > 40, "short text should be horizontally centered");

    store.composer.buffer.set_text("a".repeat(80), false);
    let (buf_long, _) = render_to_buffer(100, 32, &store, &mut visual, origin);
    let long_col = find_row_col(&buf_long, 13, "a").unwrap_or(99);
    assert!(
        long_col <= 20,
        "overflow text should align left inside 68-col lane"
    );

    store.composer.buffer.set_text("hi".to_owned(), false);
    let (buf_reverted, _) = render_to_buffer(100, 32, &store, &mut visual, origin);
    assert!(find_row_col(&buf_reverted, 14, "hi").unwrap_or(0) > 40);
}

#[test]
fn welcome_cursor_breathes_smoothly_across_sub_500ms_frames() {
    let origin = Instant::now();
    let store = AppStore::with_tui_config(TuiConfig::default());
    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);

    let (buf_0, _) = render_to_buffer(100, 32, &store, &mut visual, origin);
    let (buf_mid, _) = render_to_buffer(
        100,
        32,
        &store,
        &mut visual,
        origin + Duration::from_millis(450),
    );
    let (buf_trough, _) = render_to_buffer(
        100,
        32,
        &store,
        &mut visual,
        origin + Duration::from_millis(900),
    );

    let col_0 = find_row_col(&buf_0, 14, "│").unwrap_or(0);
    let col_mid = find_row_col(&buf_mid, 14, "│").unwrap_or(0);
    let col_trough = find_row_col(&buf_trough, 14, "│").unwrap_or(0);
    assert_eq!(col_0, col_mid);
    assert_eq!(col_mid, col_trough);

    let fg_0 = buf_0.cell((col_0, 14)).map(|c| c.fg);
    let fg_mid = buf_mid.cell((col_mid, 14)).map(|c| c.fg);
    let fg_trough = buf_trough.cell((col_trough, 14)).map(|c| c.fg);
    let cursor_style = buf_trough.cell((col_trough, 14));

    assert_ne!(fg_0, fg_mid);
    assert_ne!(fg_mid, fg_trough);
    assert!(cursor_style.is_some_and(|cell| cell.modifier.contains(Modifier::BOLD)));
    if let (Some(Color::Rgb(r0, _, _)), Some(Color::Rgb(rm, _, _)), Some(Color::Rgb(rt, _, _))) =
        (fg_0, fg_mid, fg_trough)
    {
        assert!(r0 > rm && rm > rt);
        assert!(rt >= 112 && r0.saturating_sub(rt) >= 140);
    }
}

fn assert_popup_clear_of_stars(
    buf: &ratatui::buffer::Buffer,
    start_row: u16,
    rows: u16,
    x0: u16,
    w: u16,
) {
    for row in start_row..start_row + rows {
        for col in x0..x0 + w {
            let sym = buf
                .cell((col, row))
                .map_or("", ratatui::buffer::Cell::symbol);
            let is_braille = sym
                .chars()
                .next()
                .is_some_and(|ch| ('\u{2800}'..='\u{28FF}').contains(&ch));
            assert!(
                !matches!(sym, "·" | "∙") && !is_braille,
                "starfield should stay clear of completion popup at ({col}, {row})"
            );
        }
    }
}

fn builtin_slash_completion() -> CompletionState {
    let items: Vec<CompletionItem> = CommandRegistry::builtin()
        .specs()
        .iter()
        .map(|spec| CompletionItem::SlashCommand {
            id: spec.id,
            name: spec.name,
            args_hint: spec.args_hint,
            description_key: spec.description_key,
        })
        .collect();
    CompletionState {
        trigger: CompletionTrigger::Slash,
        query: String::new(),
        items,
        selected: 0,
        scroll_offset: 0,
    }
}

fn setup_workspace_store(activity: SessionActivity) -> Option<AppStore> {
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let meta = dummy_meta("s-comp", "Comp", "/repo")?;
    let sid = meta.session_id.clone();
    let mut ws = SessionState::from_meta(meta);
    ws.activity = activity;
    store.sessions.summaries.push(ws.meta.clone());
    store.sessions.session_states.insert(sid.clone(), ws);
    store.sessions.active_session_id = Some(sid);
    store.ui_view.scene = SceneState::Workspace;
    store.composer.buffer.set_text("/".to_owned(), false);
    store.composer.completion = Some(builtin_slash_completion());
    Some(store)
}

#[test]
fn corner_status_uses_the_same_positions_across_scenes() {
    let now = Instant::now();
    let width = 100;
    let height = 32;
    let version_col = width - u16::try_from(APP_VERSION_LABEL.width()).unwrap_or(0) - 2;
    let mut store = AppStore::with_working_directory(TuiConfig::default(), "/启动目录".into());
    store.config.global_policy_mode = Some(PolicyMode::WorkspaceAuto);
    store.config.active_override.selected_model = Some(SelectedModel {
        provider: "anthropic".to_owned(),
        model_id: "claude-sonnet-4".to_owned(),
        thinking_effort: Some(ThinkingEffort::High),
        context_window: Some(200_000),
    });
    let status = "workspace auto · anthropic · claude-sonnet-4 · high";
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (welcome, _) = render_to_buffer(width, height, &store, &mut visual, now);
    let welcome_footer = buffer_row_text(&welcome, height - 1);
    assert!(welcome_footer.starts_with(" /启动目录 "));
    assert!(welcome_footer.ends_with(&format!("{status} ")));
    assert_eq!(
        find_row_col(&welcome, 0, APP_VERSION_LABEL),
        Some(version_col)
    );

    let Some(meta) = dummy_meta("s-status", "Status", "/当前会话") else {
        return;
    };
    let sid = meta.session_id.clone();
    store.sessions.summaries.push(meta.clone());
    store
        .sessions
        .session_states
        .insert(sid.clone(), SessionState::from_meta(meta));
    store.sessions.active_session_id = Some(sid);

    for scene in [
        SceneState::Transitioning { started_at: now },
        SceneState::Workspace,
    ] {
        store.ui_view.scene = scene;
        let (buf, _) = render_to_buffer(width, height, &store, &mut visual, now);
        let footer = buffer_row_text(&buf, height - 1);
        assert!(footer.starts_with(" /当前会话 "));
        assert!(footer.ends_with(&format!("{status} ")));
        assert_eq!(find_row_col(&buf, 0, APP_VERSION_LABEL), Some(version_col));
    }
}

#[test]
fn inline_cd_displays_an_empty_workspace_with_the_new_directory_in_the_footer() {
    let Some(mut store) = setup_workspace_store(SessionActivity::Idle) else {
        return;
    };
    let now = Instant::now();
    let handler = StateHandler::new();
    if let Some(ws) = store.sessions.active_session_state_mut() {
        ws.timeline_mut().push(TimelineItem::UserMessage {
            id: TimelineItemId::next(),
            text: "Original workspace history".to_owned(),
            run_id: None,
        });
    }
    store.composer.completion = None;
    store
        .composer
        .buffer
        .set_text("!cd /目标目录".to_owned(), false);
    let effects = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Composer(ComposerEvent::Submit)),
        now,
    );
    assert!(matches!(
        effects.as_slice(),
        [StateEffect::SpawnInlineShell { .. }]
    ));
    let [
        StateEffect::SpawnInlineShell {
            session_id,
            exec_id,
            ..
        },
    ] = effects.as_slice()
    else {
        return;
    };
    let _ = handler.handle_at(
        &mut store,
        StateEvent::LocalExec(LocalExecEvent::InlineDirectoryChanged {
            session_id: session_id.clone(),
            exec_id: *exec_id,
            cwd: PathBuf::from("/目标目录"),
        }),
        now,
    );
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (buf, hit_map) = render_to_buffer(100, 32, &store, &mut visual, now);
    assert!(buffer_row_text(&buf, 31).starts_with(" /目标目录 "));
    assert_eq!(store.ui_view.scene, SceneState::Workspace);
    assert!(store.sessions.active_session_id.is_none());
    assert!(!buffer_all_text(&buf).contains("Original workspace history"));
    assert!(
        hit_map
            .regions()
            .iter()
            .any(|region| region.target == HitTarget::TimelineArea)
    );
}

fn set_footer_repo_status(
    store: &mut AppStore,
    status: Option<RepoStatus>,
) -> Result<(), &'static str> {
    let root = store.effective_working_directory().to_path_buf();
    let id = store
        .repo
        .start_probe(&root)
        .ok_or("initial footer probe")?;
    store.repo.finish_probe(id, root, status);
    Ok(())
}

#[test]
fn footer_appends_the_git_branch_and_a_dirty_marker() -> Result<(), &'static str> {
    let mut store = setup_workspace_store(SessionActivity::Idle).ok_or("workspace")?;
    let now = Instant::now();
    store.composer.completion = None;
    set_footer_repo_status(
        &mut store,
        Some(RepoStatus {
            branch: Some("feature/footer".to_owned()),
            head: Some("abc1234".to_owned()),
            changed: 2,
        }),
    )?;

    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (buf, _) = render_to_buffer(100, 32, &store, &mut visual, now);
    let footer = buffer_row_text(&buf, 31);
    assert!(footer.starts_with(" /repo  feature/footer*"), "{footer}");
    assert_eq!(
        buf.cell((8, 31)).map(|cell| cell.fg),
        Some(Color::Rgb(236, 240, 246))
    );
    assert_eq!(
        buf.cell((22, 31)).map(|cell| cell.fg),
        Some(Color::Rgb(240, 172, 92))
    );
    Ok(())
}

#[test]
fn footer_shows_the_branch_without_a_marker_for_a_clean_tree() -> Result<(), &'static str> {
    let mut store = setup_workspace_store(SessionActivity::Idle).ok_or("workspace")?;
    let now = Instant::now();
    store.composer.completion = None;
    set_footer_repo_status(
        &mut store,
        Some(RepoStatus {
            branch: Some("main".to_owned()),
            head: Some("abc1234".to_owned()),
            changed: 0,
        }),
    )?;

    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (buf, _) = render_to_buffer(100, 32, &store, &mut visual, now);
    let footer = buffer_row_text(&buf, 31);
    assert!(footer.starts_with(" /repo  main "), "{footer}");
    Ok(())
}

#[test]
fn footer_keeps_path_only_outside_a_work_tree() -> Result<(), &'static str> {
    let mut store = setup_workspace_store(SessionActivity::Idle).ok_or("workspace")?;
    let now = Instant::now();
    store.composer.completion = None;
    set_footer_repo_status(&mut store, None)?;

    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (buf, _) = render_to_buffer(100, 32, &store, &mut visual, now);
    let footer = buffer_row_text(&buf, 31);
    assert!(footer.starts_with(" /repo "), "{footer}");
    assert!(!footer.contains("main"), "{footer}");
    Ok(())
}

#[test]
fn footer_fits_a_long_git_branch_without_clipping_the_right_status() -> Result<(), &'static str> {
    let mut store = setup_workspace_store(SessionActivity::Idle).ok_or("workspace")?;
    let now = Instant::now();
    store.composer.completion = None;
    store.config.global_policy_mode = Some(PolicyMode::Interactive);
    store.config.active_override.selected_model = Some(SelectedModel {
        provider: "anthropic".to_owned(),
        model_id: "claude-sonnet-4".to_owned(),
        thinking_effort: None,
        context_window: None,
    });
    set_footer_repo_status(
        &mut store,
        Some(RepoStatus {
            branch: Some(format!("feature/{}", "a".repeat(68))),
            head: None,
            changed: 1,
        }),
    )?;

    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (buf, _) = render_to_buffer(80, 32, &store, &mut visual, now);
    let footer = buffer_row_text(&buf, 31);
    assert!(footer.starts_with(" /repo  feature/"), "{footer}");
    assert!(footer.contains("…*"), "{footer}");
    assert!(
        footer.ends_with("interactive · anthropic · claude-sonnet-4 · — "),
        "{footer}"
    );

    let (buf, _) = render_to_buffer(46, 32, &store, &mut visual, now);
    let footer = buffer_row_text(&buf, 31);
    assert!(footer.starts_with(" /repo"), "{footer}");
    assert!(!footer.contains("feature"), "{footer}");
    assert!(footer.contains("interactive · anthropic"), "{footer}");
    Ok(())
}

#[test]
fn switching_language_repaints_cached_text_and_an_open_picker() {
    let Some(mut store) = setup_workspace_store(SessionActivity::Idle) else {
        return;
    };
    let now = Instant::now();
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    store.composer.completion = None;
    let Some(id) = store.sessions.active_session_id.clone() else {
        return;
    };
    let Some(workspace) = store.sessions.session_states.get_mut(&id) else {
        return;
    };
    workspace.timeline_mut().push(TimelineItem::SystemNotice {
        id: TimelineItemId::next(),
        level: NoticeLevel::Info,
        text: UiText::with_args("context-summary", [("summary", "C:/项目/demo")]),
    });
    store.ui_view.toast = Some(ToastNotification::new(
        ToastLevel::Warn,
        UiText::key("model-choose"),
        now,
    ));
    let (english, _) = render_to_buffer(100, 32, &store, &mut visual, now);
    assert!(buffer_all_text(&english).contains("Compacted context: C:/项目/demo"));
    assert!(buffer_row_text(&english, 0).contains("Use /model to add or select a model"));
    assert!(buffer_row_text(&english, 31).contains("Use /model to add a model"));

    store.ui_view.overlay = Some(ActiveOverlay::ModelPicker {
        picker: PickerState::default(),
    });
    let (picker, _) = render_to_buffer(100, 32, &store, &mut visual, now);
    assert!(buffer_all_text(&picker).contains("Switch model"));

    store.config.language_override = Some(UiLanguage::Chinese);
    let (picker, _) = render_to_buffer(100, 32, &store, &mut visual, now);
    assert!(buffer_all_text(&picker).contains("切换模型"));
    assert!(buffer_all_text(&picker).contains("管理供应商"));
    let (narrow, _) = render_to_buffer(40, 22, &store, &mut visual, now);
    let narrow_text = buffer_all_text(&narrow);
    assert!(narrow_text.contains("切换模型"));
    assert!(narrow_text.contains("管理供应商"));
    store.ui_view.overlay = None;
    let (chinese, _) = render_to_buffer(100, 32, &store, &mut visual, now);
    assert!(buffer_all_text(&chinese).contains("上下文压缩摘要：C:/项目/demo"));
    assert!(buffer_row_text(&chinese, 0).contains("请使用 /model 添加或选择模型"));
    assert!(buffer_row_text(&chinese, 31).contains("输入 /model 添加模型"));
}

#[test]
fn slash_completion_is_compact_localized_and_uses_text_accent_without_gray_bg() {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    store.composer.buffer.set_text("/".to_owned(), false);
    store.composer.completion = Some(CompletionState {
        trigger: CompletionTrigger::Slash,
        query: String::new(),
        items: vec![
            CompletionItem::SlashCommand {
                id: CommandId::Model,
                name: "model",
                args_hint: Some("[provider/model]"),
                description_key: "command-model",
            },
            CompletionItem::SlashCommand {
                id: CommandId::Reload,
                name: "reload",
                args_hint: None,
                description_key: "command-reload",
            },
        ],
        selected: 0,
        scroll_offset: 0,
    });
    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);
    let (buf, hit_map) = render_to_buffer(100, 32, &store, &mut visual, origin);
    let english = buffer_all_text(&buf);
    assert!(english.contains("Switch model or open model picker"));
    assert!(!english.contains("[provider/model]"));

    let model_row = (0..buf.area.height)
        .find(|row| find_row_col(&buf, *row, "Switch model").is_some())
        .unwrap_or(0);
    let model_col = find_row_col(&buf, model_row, "/model").unwrap_or(0);
    let reload_col = find_row_col(&buf, model_row + 1, "/reload").unwrap_or(0);
    let description_col = find_row_col(&buf, model_row, "Switch model").unwrap_or(0);
    assert_eq!(model_col, reload_col, "command names should align");
    assert_eq!(description_col - model_col, 11);

    let model_cell = buf.cell((model_col, model_row));
    let desc_cell = buf.cell((description_col, model_row));
    assert!(model_cell.is_some_and(|c| {
        c.fg == Color::Rgb(138, 173, 244)
            && c.bg == Color::Rgb(0, 0, 0)
            && c.modifier.contains(Modifier::BOLD)
    }));
    assert!(
        desc_cell.is_some_and(|c| c.fg == Color::Rgb(236, 240, 246) && c.bg == Color::Rgb(0, 0, 0))
    );

    let popup_w =
        u16::try_from(4 + 9 + 2 + "Switch model or open model picker".width()).unwrap_or(0);
    assert_popup_clear_of_stars(&buf, model_row, 2, model_col.saturating_sub(4), popup_w);
    assert_eq!(
        hit_map.hit_test(model_col, model_row),
        Some(&HitTarget::CompletionItem(0))
    );
    assert_eq!(
        hit_map.hit_test(reload_col, model_row + 1),
        Some(&HitTarget::CompletionItem(1))
    );

    store.config.tui_config.ui.language = UiLanguage::Chinese;
    let (chinese, _) = render_to_buffer(100, 32, &store, &mut visual, origin);
    let chinese_text = buffer_all_text(&chinese);
    assert!(chinese_text.contains("切换模型或打开模型选择浮层"));
    assert!(!chinese_text.contains("Switch model or open model picker"));
}

#[test]
fn slash_completion_scroll_rail_shortcuts_and_busy_dimming() {
    let origin = Instant::now();
    let Ok(run_id) = RunId::new("run-comp") else {
        return;
    };
    let Some(store) = setup_workspace_store(SessionActivity::AgentRunning {
        run_id,
        step_index: Some(StepIndex::FIRST),
        max_steps: Some(4),
        phase: AgentPhase::Streaming,
    }) else {
        return;
    };

    let mut visual = VisualRuntime::with_seed_and_origin(1, origin, ColorDepth::TrueColor);
    let (buf, hit_map) = render_to_buffer(100, 28, &store, &mut visual, origin);
    let text = buffer_all_text(&buf);
    assert!(text.contains("Ctrl+B"), "shortcut hints should be shown");
    assert!(
        !text.contains('▴') && !text.contains('▾'),
        "left rail should stay clean without triangle arrows"
    );
    assert!(text.contains('┃'), "rail thumb should render");

    // The wheel centers `/model` between `help`, `quit` and `provider`, `session`.
    let help_row = (0..buf.area.height)
        .find(|row| find_row_col(&buf, *row, "/help").is_some())
        .unwrap_or(0);
    let quit_row = (0..buf.area.height)
        .find(|row| find_row_col(&buf, *row, "/quit").is_some())
        .unwrap_or(0);
    let model_row = (0..buf.area.height)
        .find(|row| find_row_col(&buf, *row, "/model").is_some())
        .unwrap_or(0);
    let session_row = (0..buf.area.height)
        .find(|row| find_row_col(&buf, *row, "/session").is_some())
        .unwrap_or(0);
    let provider_row = (0..buf.area.height)
        .find(|row| find_row_col(&buf, *row, "/provider").is_some())
        .unwrap_or(0);
    assert_eq!(quit_row, help_row + 1);
    assert_eq!(model_row, help_row + 2, "selected item must stay centered");
    assert_eq!(provider_row, help_row + 3);
    assert_eq!(session_row, help_row + 4);

    let model_col = find_row_col(&buf, model_row, "/model").unwrap_or(0);
    assert_eq!(
        hit_map.hit_test(model_col, help_row),
        Some(&HitTarget::CompletionItem(10))
    );
    assert_eq!(
        hit_map.hit_test(model_col, model_row),
        Some(&HitTarget::CompletionItem(0))
    );
    assert_eq!(
        buf.cell((model_col, model_row)).map(|c| c.fg),
        Some(Color::Rgb(104, 112, 128))
    );
}

#[test]
fn slash_completion_animation_settles_to_zero_idle_redraw() {
    let origin = Instant::now();
    let Some(mut store) = setup_workspace_store(SessionActivity::Idle) else {
        return;
    };
    let handler = StateHandler::new();
    let visual = VisualRuntime::with_seed_and_origin(1, origin, ColorDepth::TrueColor);
    let mut render_loop = RenderLoop::with_visual(60, visual);
    let backend = TestBackend::new(100, 28);
    let Ok(mut terminal) = Terminal::new(backend);

    assert!(matches!(
        render_loop.draw_if_needed(&mut terminal, &store, origin),
        Ok(Some(_))
    ));

    // Scroll from `/model` to `/policy` and wait for the animation to settle.
    let t_start = origin + Duration::from_millis(20);
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Completion(CompletionEvent::ScrollLines(4))),
        t_start,
    );
    assert!(matches!(
        render_loop.draw_if_needed(&mut terminal, &store, t_start),
        Ok(Some(_))
    ));
    assert!(matches!(
        render_loop.draw_if_needed(&mut terminal, &store, t_start + Duration::from_millis(60)),
        Ok(Some(_))
    ));
    assert!(matches!(
        render_loop.draw_if_needed(&mut terminal, &store, t_start + Duration::from_millis(200)),
        Ok(Some(_))
    ));

    let buf_settled = terminal.backend().buffer();
    let text_settled = buffer_all_text(buf_settled);
    assert!(text_settled.contains("/policy"));
    assert!(
        !text_settled.contains('▴') && !text_settled.contains('▾'),
        "left rail should stay clean without triangle arrows"
    );
    let session_row = (0..buf_settled.area.height)
        .find(|row| find_row_col(buf_settled, *row, "/session").is_some())
        .unwrap_or(0);
    let policy_row = (0..buf_settled.area.height)
        .find(|row| find_row_col(buf_settled, *row, "/policy").is_some())
        .unwrap_or(0);
    assert_eq!(
        policy_row,
        session_row + 2,
        "newly selected `/policy` should remain in the middle row"
    );

    // Once settled (and before 500ms cursor blink), Workspace returns to 0% idle redraw.
    let idle =
        render_loop.draw_if_needed(&mut terminal, &store, t_start + Duration::from_millis(220));
    assert!(
        matches!(idle, Ok(None)),
        "RenderLoop should stop redrawing after completion scroll settles"
    );
}

#[test]
fn render_loop_energy_saving_and_single_focus_rhythm() {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let Some(meta) = dummy_meta("s1", "主会话", "/repo") else {
        return;
    };
    let sid = meta.session_id.clone();
    store.sessions.summaries.push(meta.clone());
    store
        .sessions
        .session_states
        .insert(sid.clone(), SessionState::from_meta(meta));
    store.sessions.active_session_id = Some(sid.clone());
    store.ui_view.scene = SceneState::Workspace;

    let visual = VisualRuntime::with_seed_and_origin(1, origin, ColorDepth::TrueColor);
    let mut render_loop = RenderLoop::with_visual(60, visual);
    let backend = TestBackend::new(90, 28);
    let Ok(mut terminal) = Terminal::new(backend);

    // First draw runs, immediate second tick at +16ms skips (0% idle redraw).
    let first = render_loop.draw_if_needed(&mut terminal, &store, origin);
    assert!(matches!(first, Ok(Some(_))));
    let skipped =
        render_loop.draw_if_needed(&mut terminal, &store, origin + Duration::from_millis(16));
    assert!(matches!(skipped, Ok(None)));
    assert!(buffer_row_text(terminal.backend().buffer(), 0).contains(APP_VERSION_LABEL));

    // Crossing 500ms cursor blink boundary triggers exactly one redraw.
    let blink =
        render_loop.draw_if_needed(&mut terminal, &store, origin + Duration::from_millis(500));
    assert!(matches!(blink, Ok(Some(_))));

    // While a tool is running, the divider breathes and the cursor stays steady.
    let run_res = RunId::new("run-1");
    assert!(run_res.is_ok());
    let Ok(run_id) = run_res else {
        return;
    };
    if let Some(ws) = store.sessions.session_states.get_mut(&sid) {
        ws.activity = SessionActivity::AgentRunning {
            run_id,
            step_index: Some(StepIndex::FIRST),
            max_steps: Some(10),
            phase: AgentPhase::ToolExecuting,
        };
    }
    let mut vis_busy = VisualRuntime::with_seed_and_origin(1, origin, ColorDepth::TrueColor);
    let (expanded, _) = render_to_buffer(
        90,
        28,
        &store,
        &mut vis_busy,
        origin + Duration::from_secs(1),
    );
    let (contracted, _) = render_to_buffer(
        90,
        28,
        &store,
        &mut vis_busy,
        origin + Duration::from_secs(3),
    );
    let composer_y = 25;
    let divider_shoulders = |buf: &ratatui::buffer::Buffer| {
        [9, 80].map(|x| buf.cell((x, composer_y - 1)).map(|cell| cell.fg))
    };
    let expanded_shoulders = divider_shoulders(&expanded);
    let contracted_shoulders = divider_shoulders(&contracted);
    assert_eq!(expanded_shoulders[0], expanded_shoulders[1]);
    assert_eq!(contracted_shoulders[0], contracted_shoulders[1]);
    assert_ne!(
        expanded_shoulders, contracted_shoulders,
        "the busy highlight should reach both outer columns at its widest"
    );

    let cursor_col = find_row_col(&expanded, composer_y, "│").unwrap_or(0);
    assert!(
        cursor_col >= 40,
        "workspace cursor should start centered inside composer"
    );
    assert_eq!(
        expanded.cell((cursor_col, composer_y)).map(|c| c.fg),
        contracted.cell((cursor_col, composer_y)).map(|c| c.fg),
        "cursor must stay steady while busy"
    );
}

#[test]
fn session_command_from_welcome_opens_interactive_sidebar() {
    let origin = Instant::now();
    let mut store = AppStore::with_working_directory(TuiConfig::default(), "/repo".into());
    assert_eq!(store.ui_view.scene, SceneState::Welcome);
    let Some(meta) = dummy_meta("s1", "Existing session", "/repo") else {
        return;
    };
    let sid = meta.session_id.clone();
    store.sessions.summaries.push(meta);

    let (mut translator, _) = InputTranslator::new(store.config.tui_config.input.clone());
    let handler = StateHandler::new();
    let mut interact = |store: &mut AppStore, hit_map: &HitMap, raw: RawInput| {
        let event = translator.translate_at(raw, &store.to_input_context(hit_map), origin);
        assert!(event.is_some(), "input should route to state");
        event.map(|event| handler.handle_at(store, StateEvent::Input(event), origin))
    };

    let empty_hit_map = HitMap::new();
    for ch in "/s".chars() {
        let _ = interact(
            &mut store,
            &empty_hit_map,
            RawInput::key_press(KeyCode::Char(ch), KeyModifiers::NONE),
        );
    }
    assert!(store.composer.completion.is_some());
    let effects = interact(
        &mut store,
        &empty_hit_map,
        RawInput::key_press(KeyCode::Enter, KeyModifiers::NONE),
    );
    // Opening the sidebar reveals the newest session so the reading pane renders immediately.
    assert!(effects.is_some_and(|effects| {
        matches!(
            effects.as_slice(),
            [StateEffect::LoadSession { session_id }] if session_id == &sid
        )
    }));
    assert_eq!(store.ui_view.scene, SceneState::Workspace);
    assert_eq!(store.ui_view.focus, FocusArea::Sidebar);
    assert_eq!(store.sessions.active_session_id.as_ref(), Some(&sid));
    assert_eq!(store.ui_view.sidebar.selected_index, 0);
    assert!(store.composer.buffer.is_empty());
    assert!(store.composer.completion.is_none());

    let mut visual = VisualRuntime::with_seed_and_origin(1, origin, ColorDepth::TrueColor);
    let (buf, hit_map) = render_to_buffer(100, 28, &store, &mut visual, origin);
    let heading = buffer_row_text(&buf, 0);
    assert!(heading.contains("Sessions") && !heading.contains("Trash"));
    let session_row = buffer_row_text(&buf, 2);
    assert!(session_row.contains("Existing session") && !session_row.contains('⋮'));
    assert_eq!(
        hit_map.hit_test(4, 2),
        Some(&HitTarget::SidebarSession(sid.clone()))
    );

    let close_button = find_row_col(&buf, 0, "×");
    assert!(close_button.is_some(), "sidebar close button should render");
    let Some(close_col) = close_button else {
        return;
    };
    let _ = interact(
        &mut store,
        &hit_map,
        RawInput::mouse_left_down(close_col, 0),
    );
    assert_eq!(store.ui_view.scene, SceneState::Workspace);
    assert_eq!(store.ui_view.focus, FocusArea::Composer);
    let (closed, hit_map) = render_to_buffer(100, 28, &store, &mut visual, origin);
    assert!(!buffer_row_text(&closed, 0).contains("Sessions"));
    assert_ne!(
        hit_map.hit_test(close_col, 0),
        Some(&HitTarget::SidebarClose)
    );

    let _ = interact(
        &mut store,
        &hit_map,
        RawInput::key_press(KeyCode::Char('b'), KeyModifiers::CTRL),
    );
    let (_, hit_map) = render_to_buffer(100, 28, &store, &mut visual, origin);
    let effects = interact(&mut store, &hit_map, RawInput::mouse_left_down(4, 2));
    assert_eq!(store.sessions.active_session_id.as_ref(), Some(&sid));
    // The reopen already revealed this session and its load is still in flight, so clicking the
    // row must not queue a duplicate `LoadSession`.
    assert!(effects.is_some_and(|effects| effects.is_empty()));

    let _ = interact(
        &mut store,
        &hit_map,
        RawInput::key_press(KeyCode::Char('b'), KeyModifiers::CTRL),
    );
    assert!(!store.ui_view.sidebar.open);
    assert_eq!(store.sessions.active_session_id.as_ref(), Some(&sid));
}

#[test]
fn trash_row_confirmation_defaults_to_cancel_and_keeps_the_reading_session()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let mut store = AppStore::with_working_directory(TuiConfig::default(), "/repo".into());
    store.config.language_override = Some(UiLanguage::English);
    store.ui_view.scene = SceneState::Workspace;
    store.ui_view.sidebar.open = true;
    store.ui_view.focus = FocusArea::Sidebar;
    let current = dummy_meta("current", "Keep reading", "/repo").ok_or("current session")?;
    store.sessions.active_session_id = Some(current.session_id.clone());
    store.sessions.summaries.push(current.clone());
    store.composer.buffer.insert_paste("draft");
    let mut trashed = dummy_meta("trashed", "Trashed session", "/repo").ok_or("trashed session")?;
    trashed.deleted_at = Some(SystemTime::now());
    let id = trashed.session_id.clone();

    let handler = StateHandler::new();
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (mut translator, _) = InputTranslator::new(store.config.tui_config.input.clone());
    let mut act = |store: &mut AppStore, map: &HitMap, raw| {
        translator
            .translate_at(raw, &store.to_input_context(map), now)
            .map(|event| handler.handle_at(store, StateEvent::Input(event), now))
    };
    let click = |map: &HitMap, target| {
        let area = map
            .regions()
            .iter()
            .find(|region| region.target == target)?
            .area;
        Some(RawInput::mouse_left_down(area.x, area.y))
    };
    let enter = || RawInput::key_press(KeyCode::Enter, KeyModifiers::NONE);

    let (_, map) = render_to_buffer(85, 22, &store, &mut visual, now);
    let switch = click(&map, HitTarget::SidebarTab(SidebarTab::Trash)).ok_or("trash tip")?;
    let effects = act(&mut store, &map, switch).ok_or("trash tab event")?;
    let [StateEffect::ListTrashedSessions { request_id }] = effects.as_slice() else {
        return Err("opening trash should list trashed sessions".into());
    };
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Management(ManagementEvent::TrashedSessionsListed {
            request_id: *request_id,
            outcome: Ok(vec![trashed]),
        }),
        now,
    );

    let (wide, _) = render_to_buffer(150, 22, &store, &mut visual, now);
    assert!(buffer_row_text(&wide, 21).contains("del Purge · shift+del Empty… · ctrl+b Close"));
    let (compact, _) = render_to_buffer(106, 22, &store, &mut visual, now);
    assert!(buffer_row_text(&compact, 21).contains("shift+del Empty…"));
    store.config.language_override = Some(UiLanguage::Chinese);
    store.config.tui_config.input.keymap.sidebar.empty_trash = Some(vec!["ctrl+e".into()]);
    let (custom, _) = render_to_buffer(150, 22, &store, &mut visual, now);
    assert!(buffer_row_text(&custom, 21).contains("ctrl+e 清空…"));
    store.config.tui_config.input.keymap.sidebar.empty_trash = Some(Vec::new());
    let (disabled, _) = render_to_buffer(150, 22, &store, &mut visual, now);
    assert!(!buffer_row_text(&disabled, 21).contains("清空"));
    store.config.tui_config.input.keymap.sidebar.empty_trash = None;
    store.config.language_override = Some(UiLanguage::English);

    let (_, map) = render_to_buffer(85, 22, &store, &mut visual, now);
    let clear = click(&map, HitTarget::SidebarEmptyTrash).ok_or("empty trash button")?;
    let _ = act(&mut store, &map, clear).ok_or("empty trash dialog")?;
    let (dialog, map) = render_to_buffer(85, 22, &store, &mut visual, now);
    assert!(buffer_all_text(&dialog).contains("Sessions to delete: 1"));
    assert!(act(&mut store, &map, enter()).is_some_and(|effects| effects.is_empty()));
    assert!(store.ui_view.overlay.is_none());
    let (_, map) = render_to_buffer(85, 22, &store, &mut visual, now);
    let _ = act(
        &mut store,
        &map,
        RawInput::key_press(KeyCode::Delete, KeyModifiers::SHIFT),
    )
    .ok_or("empty trash shortcut")?;
    assert!(matches!(
        store.ui_view.overlay,
        Some(ActiveOverlay::SessionActions(_))
    ));
    let (_, map) = render_to_buffer(85, 22, &store, &mut visual, now);
    let _ = act(
        &mut store,
        &map,
        RawInput::key_press(KeyCode::Esc, KeyModifiers::NONE),
    );

    let (_, map) = render_to_buffer(85, 22, &store, &mut visual, now);
    let row = click(&map, HitTarget::SidebarTrashedSession(id.clone())).ok_or("trashed row")?;
    let _ = act(&mut store, &map, row);
    assert!(act(&mut store, &map, enter()).is_some_and(|effects| effects.is_empty()));
    assert!(store.ui_view.overlay.is_none());
    let effects = act(
        &mut store,
        &map,
        RawInput::key_press(KeyCode::Delete, KeyModifiers::NONE),
    )
    .ok_or("request purge event")?;
    assert_eq!(effects.len(), 0);

    let (buf, map) = render_to_buffer(85, 22, &store, &mut visual, now);
    let region = |target| {
        map.regions()
            .iter()
            .find(|r| r.target == target)
            .map(|r| r.area)
            .ok_or("missing confirmation layout region")
    };
    let panel = region(HitTarget::OverlayBody)?;
    let timeline = region(HitTarget::TimelineArea)?;
    let composer = region(HitTarget::ComposerArea)?;
    assert_eq!(timeline.y + timeline.height, panel.y);
    assert_eq!(panel.y + panel.height, composer.y - 1);
    assert_eq!(panel.height, 7);
    let x = panel.x + 4;
    let y = panel.y;
    assert_eq!(find_row_col(&buf, y, "Delete permanently"), Some(x));
    assert_eq!(find_row_col(&buf, y + 1, "Trashed session"), Some(x));
    assert_eq!(find_row_col(&buf, y + 2, "/repo"), Some(x));
    assert!(buffer_row_text(&buf, y + 3).contains("The session and all history will be lost."));
    assert!(buffer_row_text(&buf, y + 4).contains("┃ Cancel"));
    assert!(buffer_row_text(&buf, y + 5).contains("│ Delete permanently"));
    assert!(buffer_row_text(&buf, y + 6).contains("↑↓ Move · Enter Confirm · Esc Cancel"));
    let selected = &buf[(x, y + 4)];
    assert_eq!(selected.bg, Color::Rgb(0, 0, 0));
    assert_eq!(selected.fg, buf[(x - 2, y + 4)].fg);
    assert!(selected.modifier.contains(Modifier::BOLD));
    assert_eq!(buf[(x, y + 5)].fg, buf[(x, y + 3)].fg);
    for (row, choice) in [
        (y + 4, SessionChoice::Cancel),
        (y + 5, SessionChoice::Purge),
    ] {
        assert_eq!(
            map.hit_test(x, row),
            Some(&HitTarget::SessionChoice(id.clone(), choice))
        );
        assert_eq!(map.hit_test(x + 20, row), Some(&HitTarget::OverlayBody));
    }

    let (small, _) = render_to_buffer(38, 9, &store, &mut visual, now);
    let text = buffer_all_text(&small);
    assert!(
        text.contains("The session and all history") && text.contains("will be lost."),
        "{text}"
    );
    assert!(
        text.contains("┃ Cancel") && text.contains("│ Delete permanently"),
        "{text}"
    );
    let (tiny, _) = render_to_buffer(20, 8, &store, &mut visual, now);
    let text = buffer_all_text(&tiny);
    assert!(
        text.contains("Trashed sessi…") && text.contains("No undo"),
        "{text}"
    );
    assert!(
        text.contains("┃ Cancel") && text.contains("│ Delete perman…"),
        "{text}"
    );
    assert!(act(&mut store, &map, enter()).is_some_and(|effects| effects.is_empty()));
    assert!(store.ui_view.overlay.is_none());

    let (_, map) = render_to_buffer(85, 22, &store, &mut visual, now);
    let _ = act(
        &mut store,
        &map,
        RawInput::key_press(KeyCode::Delete, KeyModifiers::NONE),
    );
    let _ = act(
        &mut store,
        &map,
        RawInput::key_press(KeyCode::Right, KeyModifiers::NONE),
    );
    let (focused, map) = render_to_buffer(85, 22, &store, &mut visual, now);
    assert!(buffer_row_text(&focused, y + 5).contains("┃ Delete permanently"));
    assert!(focused[(x, y + 5)].modifier.contains(Modifier::BOLD));
    assert!(
        act(
            &mut store,
            &map,
            RawInput::key_repeat(KeyCode::Enter, KeyModifiers::NONE)
        )
        .is_none()
    );
    let effects = act(&mut store, &map, enter()).ok_or("confirm purge")?;
    assert!(
        matches!(effects.as_slice(), [StateEffect::PurgeSession { session_id }] if *session_id == id)
    );
    let (pending, map) = render_to_buffer(150, 22, &store, &mut visual, now);
    assert!(!buffer_row_text(&pending, 21).contains("shift+del"));
    assert!(click(&map, HitTarget::SidebarEmptyTrash).is_none());
    let trashed_row = map
        .regions()
        .iter()
        .find(|r| r.target == HitTarget::SidebarTrashedSession(id.clone()))
        .ok_or("pending row")?;
    assert_eq!(find_row_col(&pending, trashed_row.area.y, "◌"), Some(2));
    assert_eq!(store.sessions.active_session_id, Some(current.session_id));
    assert_eq!(store.composer.buffer.as_str(), "draft");
    Ok(())
}

#[test]
fn sidebar_ends_above_composer_rule_and_keeps_session_hits() {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let Some(meta) = dummy_meta("s1", "重构渲染层", "C:/code/Vela") else {
        return;
    };
    let sid = meta.session_id.clone();
    store.sessions.summaries.push(meta.clone());
    store
        .sessions
        .session_states
        .insert(sid.clone(), SessionState::from_meta(meta));
    store.sessions.active_session_id = Some(sid.clone());
    store.ui_view.scene = SceneState::Workspace;
    store.ui_view.sidebar.open = true;
    store.ui_view.toast = Some(ToastNotification::new(
        ToastLevel::Info,
        "已切换会话",
        origin,
    ));

    let mut visual = VisualRuntime::with_seed_and_origin(1, origin, ColorDepth::TrueColor);
    let (buf, hit_map) = render_to_buffer(100, 28, &store, &mut visual, origin);

    let row0 = buffer_row_text(&buf, 0);
    assert!(row0.contains("Sessions") && row0.contains('×') && !row0.contains("Trash"));
    assert!(row0.contains("已切换会话"));
    assert!(row0.contains(APP_VERSION_LABEL));

    // The 24-column sidebar leaves a 76-column main pane with two columns of reading padding.
    let symbol_at = |x, y| buf.cell((x, y)).map(ratatui::buffer::Cell::symbol);
    assert_eq!(symbol_at(23, 21), Some("│"));
    assert_eq!(symbol_at(23, 22), Some("╵"));
    assert_eq!(symbol_at(23, 23), Some(" "));
    assert_eq!(symbol_at(23, 24), Some(" "));
    assert_eq!(symbol_at(25, 24), Some(" "));
    assert!((26..98).all(|col| symbol_at(col, 24) == Some("─")));
    assert_eq!(symbol_at(98, 24), Some(" "));
    assert!(!buffer_row_text(&buf, 25).contains("n New"));
    let trash_col = find_row_col(&buf, 27, "t Trash");
    assert_eq!(
        trash_col.and_then(|x| hit_map.hit_test(x, 27)),
        Some(&HitTarget::SidebarTab(SidebarTab::Trash))
    );
    assert_eq!(hit_map.hit_test(42, 25), Some(&HitTarget::ComposerArea));

    assert_eq!(symbol_at(3, 1), Some(" "));
    assert_eq!(
        hit_map.hit_test(4, 2),
        Some(&HitTarget::SidebarSession(sid))
    );

    let handler = StateHandler::new();
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Sidebar(SidebarEvent::Close)),
        origin,
    );
    let (closed, _) = render_to_buffer(100, 28, &store, &mut visual, origin);
    assert_eq!(buffer_row_text(&closed, 24), "─".repeat(100));
}

#[test]
fn clear_tip_tracks_visible_characters_and_the_active_binding() {
    let now = Instant::now();
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let mut footer = |store: &AppStore, width| {
        let (input, _) = InputTranslator::new(store.config.tui_config.input.clone());
        visual.clear_key = input
            .clear_binding(&store.to_input_context(&HitMap::new()))
            .map(str::to_owned);
        let (buf, _) = render_to_buffer(width, 24, store, &mut visual, now);
        buffer_row_text(&buf, 23)
    };
    for scene in [SceneState::Welcome, SceneState::Workspace] {
        let mut store = AppStore::with_working_directory(TuiConfig::default(), "/repo".into());
        store.ui_view.scene = scene;
        let draft = format!("{}e\u{301}", "中".repeat(99));
        store.composer.buffer.set_text(draft, true);
        assert!(!footer(&store, 128).contains("Tips:"));
        store.composer.buffer.insert_char('x');
        let full = footer(&store, 128);
        let (left, right) = full
            .split_once("Tips: ctrl+u Clear input")
            .unwrap_or_default();
        assert!(left.starts_with(" /repo"), "{full}");
        assert!(right.contains("workspace auto"), "{full}");
        assert!(
            (left.len() - left.trim_end().len()).abs_diff(right.len() - right.trim_start().len())
                <= 1
        );
        assert!(!footer(&store, 58).contains("Tips:"));

        store.config.language_override = Some(UiLanguage::Chinese);
        store.config.tui_config.input.keymap.composer.clear =
            Some(vec!["ctrl+k".into(), "ctrl+g".into()]);
        assert!(footer(&store, 128).contains("提示： ctrl+g 清空输入"));
        store.ui_view.overlay = Some(ActiveOverlay::Help { scroll_offset: 0 });
        assert!(!footer(&store, 128).contains("清空输入"));
        store.ui_view.overlay = None;
        store.ui_view.focus = FocusArea::Timeline;
        assert!(!footer(&store, 128).contains("清空输入"));
        store.ui_view.focus = FocusArea::Composer;
        store.config.tui_config.input.keymap.composer.clear = Some(Vec::new());
        assert!(!footer(&store, 128).contains("提示："));
        store.config.tui_config.input.keymap.composer.clear = None;
        store.composer.buffer.clear();
        assert!(!footer(&store, 128).contains("提示："));
    }
}

#[test]
fn status_row_centers_sidebar_tips_and_hides_whole_items_when_crowded() -> Result<(), &'static str>
{
    let origin = Instant::now();
    let mut store = setup_workspace_store(SessionActivity::Idle).ok_or("workspace")?;
    store.composer.completion = None;
    store.config.global_policy_mode = Some(PolicyMode::Interactive);
    store.config.active_override.selected_model = Some(SelectedModel {
        provider: "anthropic".to_owned(),
        model_id: "claude-sonnet-4".to_owned(),
        thinking_effort: Some(ThinkingEffort::High),
        context_window: None,
    });
    set_footer_repo_status(
        &mut store,
        Some(RepoStatus {
            branch: Some("main".to_owned()),
            head: None,
            changed: 1,
        }),
    )?;

    store.ui_view.sidebar.open = true;
    store.ui_view.focus = FocusArea::Sidebar;
    let mut visual = VisualRuntime::with_seed_and_origin(1, origin, ColorDepth::TrueColor);
    store.composer.buffer.set_text("draft".repeat(30), false);
    let full_tips = "Tips: n New · t Trash · del Delete · ctrl+b Close";
    let (wide, hit_map) = render_to_buffer(150, 28, &store, &mut visual, origin);
    assert!(!buffer_row_text(&wide, 27).contains("Clear input"));
    let tips_x = find_row_col(&wide, 27, full_tips).ok_or("full tips")?;
    let path_end = u16::try_from(" /repo  main*".width()).map_err(|_| "path width")?;
    let model_x = find_row_col(&wide, 27, "interactive").ok_or("model status")?;
    let tips_width = u16::try_from(full_tips.width()).map_err(|_| "tips width")?;
    assert!((tips_x - path_end).abs_diff(model_x - tips_x - tips_width) <= 1);
    let trash_x = find_row_col(&wide, 27, "t Trash").ok_or("trash tip")?;
    assert_eq!(
        hit_map.hit_test(trash_x, 27),
        Some(&HitTarget::SidebarTab(SidebarTab::Trash))
    );

    let (compact, _) = render_to_buffer(92, 28, &store, &mut visual, origin);
    let footer = buffer_row_text(&compact, 27);
    assert!(footer.contains("Tips: n New · t Trash"), "{footer}");
    assert!(!footer.contains("del Delete") && !footer.contains("ctrl+b Close"));
    let (one_tip, _) = render_to_buffer(82, 28, &store, &mut visual, origin);
    let footer = buffer_row_text(&one_tip, 27);
    assert!(
        footer.contains("Tips: t Trash  ") && !footer.contains("n New"),
        "{footer}"
    );

    let (crowded, hit_map) = render_to_buffer(75, 28, &store, &mut visual, origin);
    let footer = buffer_row_text(&crowded, 27);
    assert!(footer.starts_with(" /repo  main*"));
    assert!(footer.ends_with("interactive · anthropic · claude-sonnet-4 · high "));
    assert!(!footer.contains("Tips:"));
    assert!(
        !hit_map
            .regions()
            .iter()
            .any(|region| region.target == HitTarget::SidebarTab(SidebarTab::Trash))
    );

    let (hidden, _) = render_to_buffer(47, 28, &store, &mut visual, origin);
    assert!(!buffer_row_text(&hidden, 27).contains("Tips:"));

    store.config.language_override = Some(UiLanguage::Chinese);
    store.config.tui_config.input.keymap.global.toggle_sidebar = Some(vec!["ctrl+j".to_owned()]);
    let (chinese, _) = render_to_buffer(150, 28, &store, &mut visual, origin);
    assert!(
        buffer_row_text(&chinese, 27).contains("提示： n 新建 · t 回收站 · del 删除 · ctrl+j 关闭")
    );

    store.ui_view.sidebar.tab = SidebarTab::Trash;
    let (trash, _) = render_to_buffer(150, 28, &store, &mut visual, origin);
    assert!(
        buffer_row_text(&trash, 27).contains("提示： r 恢复 · t 会话 · del 彻底删除 · ctrl+j 关闭")
    );
    Ok(())
}

#[test]
fn sidebar_keeps_full_row_hit_targets_and_a_fixed_title_column()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let wall = SystemTime::now();
    let mut store = AppStore::with_working_directory(TuiConfig::default(), "/repo".into());
    store.ui_view.scene = SceneState::Workspace;
    store.ui_view.sidebar.open = true;
    let mut current = dummy_meta("current", "commit changes", "/repo").ok_or("current")?;
    current.updated_at = wall - Duration::from_secs(45 * 60 + 10);
    let mut duplicate = dummy_meta("duplicate", "commit changes", "/repo").ok_or("duplicate")?;
    duplicate.updated_at = wall - Duration::from_secs(2 * 3600 + 10);
    let long_title = "Review terminal UX";
    let long = dummy_meta("long", long_title, "/repo").ok_or("long title")?;
    let other = dummy_meta("other", "commit changes", "/other").ok_or("other workspace")?;
    let long_id = long.session_id.clone();
    store.sessions.active_session_id = Some(current.session_id.clone());
    store
        .sessions
        .summaries
        .extend([current, duplicate, long, other]);

    let handler = StateHandler::new();
    let (mut translator, _) = InputTranslator::new(store.config.tui_config.input.clone());
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (buf, hits) = render_to_buffer(100, 28, &store, &mut visual, now);
    let sidebar = |buf: &ratatui::buffer::Buffer, y| {
        buffer_row_text(buf, y).chars().take(23).collect::<String>()
    };
    assert_eq!(find_row_col(&buf, 2, "▏"), Some(1));
    assert!(!sidebar(&buf, 2).contains(['⋮', '●']));
    assert!(sidebar(&buf, 2).contains("45m"));
    assert!(sidebar(&buf, 3).contains("2h") && !sidebar(&buf, 3).contains('⋮'));
    assert_eq!(find_row_col(&buf, 2, "commit"), Some(4));
    assert_eq!(find_row_col(&buf, 3, "commit"), Some(4));
    assert_eq!(find_row_col(&buf, 4, long_title), Some(4));
    assert_eq!(sidebar(&buf, 5).trim(), "");
    assert_eq!(
        hits.hit_test(21, 4),
        Some(&HitTarget::SidebarSession(long_id.clone()))
    );

    assert!(
        translator
            .translate_at(
                RawInput::mouse_move(21, 4),
                &store.to_input_context(&hits),
                now
            )
            .is_none()
    );
    let event = translator
        .translate_at(
            RawInput::mouse_left_down(21, 4),
            &store.to_input_context(&hits),
            now,
        )
        .ok_or("open session from row end")?;
    let _ = handler.handle_at(&mut store, StateEvent::Input(event), now);
    assert_eq!(store.sessions.active_session_id.as_ref(), Some(&long_id));
    assert!(store.ui_view.overlay.is_none());
    let (active, _) = render_to_buffer(100, 28, &store, &mut visual, now);
    assert_eq!(find_row_col(&active, 4, long_title), Some(4));
    Ok(())
}

#[test]
fn timeline_scroll_updates_the_next_frame_during_a_wheel_burst()
-> Result<(), Box<dyn std::error::Error>> {
    let mut now = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    store.config.tui_config.ui.starfield = false;
    store.ui_view.scene = SceneState::Workspace;
    store.ui_view.focus = FocusArea::Timeline;

    let meta = dummy_meta("scroll", "Scroll", ".").ok_or("valid session metadata")?;
    let mut ws = SessionState::from_meta(meta);
    ws.timeline_mut()
        .extend((0..30).map(|idx| TimelineItem::SystemNotice {
            id: TimelineItemId::next(),
            level: NoticeLevel::Info,
            text: format!("entry {idx:02}").into(),
        }));
    store.sessions.active_session_id = Some(ws.meta.session_id.clone());
    store
        .sessions
        .session_states
        .insert(ws.meta.session_id.clone(), ws);

    let mut terminal = Terminal::new(TestBackend::new(80, 20))?;
    let mut renderer = RenderLoop::new(60);
    let hits = renderer
        .draw_if_needed(&mut terminal, &store, now)?
        .ok_or("initial timeline frame")?;
    assert!(hits.scroll_extents().timeline.is_some_and(|max| max >= 9));
    let buffer = terminal.backend().buffer();
    let original_row = (0..buffer.area.height)
        .find(|&row| buffer_row_text(buffer, row).contains("entry 25"))
        .ok_or("entry 25 is initially visible")?;

    let handler = StateHandler::new();
    for (delta, expected_offset) in [(-3, 3), (-3, 6), (-3, 9), (3, 6)] {
        now += renderer.frame_interval();
        let _ = handler.handle_at(
            &mut store,
            StateEvent::Input(InputEvent::Timeline(TimelineEvent::ScrollLines(delta))),
            now,
        );
        assert!(
            renderer
                .draw_if_needed(&mut terminal, &store, now)?
                .is_some()
        );
        let row = buffer_row_text(terminal.backend().buffer(), original_row + expected_offset);
        assert!(row.contains("entry 25"), "scroll {delta}, row = {row:?}");
        assert!(!renderer.needs_redraw(&store, now + renderer.frame_interval()));
    }
    Ok(())
}

#[test]
fn markdown_cjk_wrap_streaming_unclosed_fence_and_card_hits() {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let Some(meta) = dummy_meta("s1", "Markdown", ".") else {
        return;
    };
    let sid = meta.session_id.clone();
    let mut ws = SessionState::from_meta(meta);

    let run_res = RunId::new("run-1");
    let tc_res = ToolCallId::new("tc-1");
    assert!(run_res.is_ok() && tc_res.is_ok());
    let (Ok(run_id), Ok(tc_id)) = (run_res, tc_res) else {
        return;
    };
    let card_id = TimelineItemId::next();
    ws.timeline_mut().push(TimelineItem::AssistantTurn {
            citations: Vec::new(),
        id: TimelineItemId::next(),
        run_id: run_id.clone(),
        step_index: StepIndex::FIRST,
        text: "这是一段包含中文与 English mixed tokens 的超长段落，用来验证 96 列精确折行不会把宽字符截断溢出，同时测试去框线渲染效果。".repeat(2),
        truncated: false,
    });
    ws.timeline_mut().push(TimelineItem::ToolCallCard {
        id: card_id,
        run_id: run_id.clone(),
        step_index: StepIndex::FIRST,
        tool_call_id: tc_id,
        tool_name: "edit".to_owned(),
        risk_level: ToolRiskLevel::Mutating,
        args_summary: "tui/src/ui/mod.rs".to_owned(),
        command: None,
        task: None,
        detail_output: Some("ok".to_owned()),
        status: ToolCardStatus::Finished {
            success: true,
            duration: None,
            report: None,
            output_summary: "ok".to_owned(),
            error_code: None,
            advisory: None,
            child: None,
        },
        collapsed: true,
    });

    let mut stream = ActiveStreamBuffer::new(run_id);
    stream.thinking_text = "step 1\nstep 2\nstep 3\nstep 4".to_owned();
    stream.assistant_text = "预览未闭合代码块：\n```rust\nlet x = 42;".to_owned();
    ws.stream = Some(stream);

    store.sessions.summaries.push(ws.meta.clone());
    store.sessions.session_states.insert(sid.clone(), ws);
    store.sessions.active_session_id = Some(sid);
    store.ui_view.scene = SceneState::Workspace;

    let mut visual = VisualRuntime::with_seed_and_origin(1, origin, ColorDepth::TrueColor);
    let (buf, hit_map) = render_to_buffer(120, 34, &store, &mut visual, origin);
    let all = buffer_all_text(&buf);

    assert!(all.contains("edit"));
    assert!(
        all.contains("│ let x = 42;"),
        "unclosed streaming fence should preview with │ guide"
    );
    assert!(
        all.contains("step 4"),
        "thinking tail should remain visible"
    );
    assert!(
        !all.contains("step 1"),
        "only last 2-3 thinking lines should be previewed"
    );
    assert!(
        hit_map
            .regions()
            .iter()
            .any(|r| r.target == HitTarget::TimelineCard(card_id))
    );
}

#[test]
fn assistant_label_marks_stream_start_and_prose() -> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let meta = dummy_meta("s-stream-label", "Stream label", ".").ok_or("valid session metadata")?;
    let sid = meta.session_id.clone();
    let run_id = RunId::new("r-stream-label")?;
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    store.ui_view.scene = SceneState::Workspace;
    store.sessions.active_session_id = Some(sid.clone());

    for (width, label_offset) in [(120, 0), (80, 2)] {
        let mut ws = SessionState::from_meta(meta.clone());
        ws.stream = Some(ActiveStreamBuffer::new(run_id.clone()));
        store.sessions.session_states.insert(sid.clone(), ws);

        for (thought, body, preparing_tool, labeled_blocks) in [
            ("", "\n  \n", false, &[][..]),
            ("reasoning preview", "", false, &["reasoning preview"][..]),
            ("", "", true, &["shell"][..]),
            ("", "reply starts here", false, &["reply starts here"][..]),
            (
                "reasoning preview\nmore reasoning",
                "reply starts here\n\nreply continues",
                true,
                &["reasoning preview", "reply starts here"][..],
            ),
        ] {
            let stream = store
                .sessions
                .active_session_state_mut()
                .and_then(|ws| ws.stream.as_mut())
                .ok_or("active stream")?;
            stream.thinking_text = thought.to_owned();
            stream.assistant_text = body.to_owned();
            stream.tool_calls_in_flight.clear();
            if preparing_tool {
                stream.tool_calls_in_flight.push(InFlightToolCall {
                    index: 0,
                    tool_call_id: None,
                    tool_name: Some("shell".to_owned()),
                    arguments_buf: String::new(),
                });
            }

            let (buf, _) = render_to_buffer(width, 34, &store, &mut visual, now);
            // Row 0 is the header badge (`APP_VERSION_LABEL`); skip it when locating assistant markers.
            let marker_rows: Vec<_> = (1..buf.area.height)
                .filter(|&row| find_row_col(&buf, row, "Vela").is_some())
                .collect();
            let expected_rows = labeled_blocks
                .iter()
                .map(|block| {
                    (0..buf.area.height)
                        .find(|&row| find_row_col(&buf, row, block).is_some())
                        .and_then(|row| row.checked_sub(label_offset))
                        .ok_or("labeled block visible")
                })
                .collect::<Result<Vec<_>, _>>()?;
            assert_eq!(marker_rows, expected_rows, "{width} columns");
        }
    }
    Ok(())
}

#[test]
fn assistant_marker_stays_on_first_block_and_labels_later_prose()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let handler = StateHandler::new();
    let meta = dummy_meta("s-tool-label", "Tool label", ".").ok_or("valid session metadata")?;
    let sid = meta.session_id.clone();
    let run_id = RunId::new("r-tool-label")?;
    let call_id = ToolCallId::new("tc-shell")?;
    let trace = TraceContext::new()
        .with_session_id(sid.clone())
        .with_run_id(run_id.clone());
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);

    for thinking_first in [false, true] {
        let mut store = AppStore::with_tui_config(TuiConfig::default());
        store.config.tui_config.ui.language = UiLanguage::English;
        store.ui_view.scene = SceneState::Workspace;
        store.sessions.active_session_id = Some(sid.clone());
        let mut ws = SessionState::from_meta(meta.clone());
        ws.timeline_mut().push(TimelineItem::UserMessage {
            id: TimelineItemId::next(),
            run_id: Some(run_id.clone()),
            text: "Inspect the workspace".to_owned(),
        });
        ws.stream = Some(ActiveStreamBuffer::new(run_id.clone()));
        ws.activity = SessionActivity::AgentRunning {
            run_id: run_id.clone(),
            step_index: Some(StepIndex::FIRST),
            max_steps: Some(4),
            phase: AgentPhase::Thinking,
        };
        store.sessions.session_states.insert(sid.clone(), ws);

        let mut events = Vec::new();
        if thinking_first {
            events.push(VelaEventKind::ModelThinkingDelta(ModelThinkingDelta {
                attempt: 1,
                delta: "reasoning preview".to_owned(),
            }));
        }
        events.extend([
            VelaEventKind::ModelToolCallDelta(ModelToolCallDelta {
                index: 0,
                tool_call_id: Some(call_id.clone()),
                tool_name: Some("shell".to_owned()),
                arguments_delta: String::new(),
                attempt: 1,
            }),
            VelaEventKind::ToolStarted(ToolStarted {
                tool_call_id: call_id.clone(),
                tool_name: "shell".to_owned(),
                risk_level: ToolRiskLevel::ReadOnly,
                args_summary: "git status".to_owned(),
                command: None,
                task: None,
            }),
            VelaEventKind::ToolFinished(ToolFinished {
                tool_call_id: call_id.clone(),
                tool_name: "shell".to_owned(),
                success: true,
                report: None,
                output_summary: "clean".to_owned(),
                error_code: None,
                advisory: None,
            }),
            VelaEventKind::StepFinished(StepFinished {
                step_index: StepIndex::FIRST,
                has_tool_calls: true,
                usage: TokenUsage::default(),
                status: StepStatus::Complete,
            }),
            VelaEventKind::StepStarted(StepStarted {
                step_index: StepIndex::new(2)?,
                max_steps: 4,
            }),
            VelaEventKind::ModelTextDelta(ModelTextDelta {
                attempt: 1,
                delta: "Workspace checked.".to_owned(),
            }),
            VelaEventKind::StepFinished(StepFinished {
                step_index: StepIndex::new(2)?,
                has_tool_calls: false,
                usage: TokenUsage::default(),
                status: StepStatus::Complete,
            }),
        ]);

        let mut prose_visible = false;
        for kind in events {
            let tool_started = matches!(&kind, VelaEventKind::ToolStarted(_));
            prose_visible |= matches!(&kind, VelaEventKind::ModelTextDelta(_));
            let _ = handler.handle_at(
                &mut store,
                StateEvent::CoreEvent(Box::new(VelaEvent {
                    trace: trace.clone(),
                    kind,
                    delivery_class: EventDeliveryClass::default(),
                })),
                now,
            );
            for (width, label_row, first_block_row) in [(120, 3, 3), (80, 4, 6)] {
                let (buf, _) = render_to_buffer(width, 34, &store, &mut visual, now);
                // Row 0 is the header badge (`APP_VERSION_LABEL`); skip it when locating assistant labels.
                let labels: Vec<_> = (1..buf.area.height)
                    .filter(|&row| find_row_col(&buf, row, "Vela").is_some())
                    .collect();
                let mut expected_labels = vec![label_row];
                if prose_visible {
                    let prose_row = (0..buf.area.height)
                        .find(|&row| find_row_col(&buf, row, "Workspace checked.").is_some())
                        .ok_or("prose visible after shell")?;
                    expected_labels.push(prose_row - (first_block_row - label_row));
                }
                assert_eq!(labels, expected_labels);
                let first_block = if thinking_first { "✦" } else { "shell" };
                assert!(find_row_col(&buf, first_block_row, first_block).is_some());
                if tool_started {
                    assert!(buffer_all_text(&buf).contains("git status"));
                }
            }
        }
    }
    Ok(())
}

#[test]
fn live_and_reopened_tool_cards_render_summaries_and_hide_discovery()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    store.config.tui_config.ui.language = UiLanguage::English;
    store.ui_view.scene = SceneState::Workspace;
    let meta = dummy_meta("summary-session", "Tool calls", ".").ok_or("session metadata")?;
    let sid = meta.session_id.clone();
    let mut ws = SessionState::from_meta(meta.clone());
    let run_id = RunId::new("summary-run")?;
    ws.stream = Some(ActiveStreamBuffer::new(run_id.clone()));
    store.sessions.active_session_id = Some(sid.clone());
    store.sessions.session_states.insert(sid.clone(), ws);

    let call = ToolCall {
        id: ToolCallId::new("summary-call")?,
        name: "files".to_owned(),
        arguments: ToolArguments::Valid(
            r#"{"ops":[{"op":"search","id":"s","query":"needle","path":"tui"},{"op":"read","id":"r","path":"src/lib.rs"}]}"#.parse()?,
        ),
    };
    let discovery = ToolCall {
        id: ToolCallId::new("discovery-call")?,
        name: "discover_tools".to_owned(),
        arguments: ToolArguments::Valid(r#"{"category":"Engineering"}"#.parse()?),
    };
    let expected = "2/2 operations";
    let handler = StateHandler::new();
    let trace = TraceContext::new()
        .with_session_id(sid)
        .with_run_id(run_id.clone());
    let send = |store: &mut AppStore, kind, now| {
        let _ = handler.handle_at(
            store,
            StateEvent::CoreEvent(Box::new(VelaEvent {
                trace: trace.clone(),
                kind,
                delivery_class: EventDeliveryClass::default(),
            })),
            now,
        );
    };
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    for kind in [
        VelaEventKind::ModelToolCallDelta(ModelToolCallDelta {
            index: 0,
            tool_call_id: Some(discovery.id.clone()),
            tool_name: Some(discovery.name.clone()),
            arguments_delta: String::new(),
            attempt: 1,
        }),
        VelaEventKind::ToolStarted(ToolStarted {
            tool_call_id: discovery.id.clone(),
            tool_name: discovery.name.clone(),
            risk_level: ToolRiskLevel::ReadOnly,
            args_summary: "Engineering".to_owned(),
            command: None,
            task: None,
        }),
        VelaEventKind::ToolFinished(ToolFinished {
            tool_call_id: discovery.id.clone(),
            tool_name: discovery.name.clone(),
            success: true,
            report: None,
            output_summary: "Discovered tools".to_owned(),
            error_code: None,
            advisory: None,
        }),
    ] {
        send(&mut store, kind, now);
        let (buffer, hits) = render_to_buffer(100, 32, &store, &mut visual, now);
        assert!(!buffer_all_text(&buffer).contains(&discovery.name));
        assert!(
            !hits
                .regions()
                .iter()
                .any(|region| matches!(region.target, HitTarget::TimelineCard(_)))
        );
    }
    send(
        &mut store,
        VelaEventKind::ToolStarted(ToolStarted {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            risk_level: ToolRiskLevel::ReadOnly,
            args_summary: "read-only filesystem".to_owned(),
            command: None,
            task: None,
        }),
        now,
    );
    store.config.tui_config.ui.animations = false;
    let mut renderer = RenderLoop::new(60);
    let mut terminal = Terminal::new(TestBackend::new(100, 32))?;
    renderer.draw_if_needed(&mut terminal, &store, now)?;
    assert!(buffer_all_text(terminal.backend().buffer()).contains("running · 0.0s"));
    assert!(!renderer.needs_redraw(&store, now + Duration::from_millis(50)));
    renderer.draw_if_needed(&mut terminal, &store, now + Duration::from_millis(1200))?;
    assert!(buffer_all_text(terminal.backend().buffer()).contains("running · 1.2s"));
    let now = now + Duration::from_millis(1250);
    let mut result = ToolResult::success(call.id.clone(), &call.name, "PRIVATE", None);
    let op = |path: &str, stats| vela_protocol::FilesystemResult {
        path: Some(path.into()),
        stats,
        status: vela_protocol::FilesystemStatus::Ok,
        continued: false,
        capture_limit: false,
        next_start_line: None,
    };
    result.outcome = result
        .outcome
        .with_report(vela_protocol::FilesystemReport::Operations {
            ops: vec![
                op(
                    "tui",
                    vela_protocol::FilesystemStats::Search {
                        files: 2,
                        hits: Some(5),
                        preview: None,
                    },
                ),
                op(
                    "src/lib.rs",
                    vela_protocol::FilesystemStats::Read { lines: 3 },
                ),
            ],
        });
    send(
        &mut store,
        VelaEventKind::ToolFinished(ToolFinished::from_call(&call, &result.outcome)),
        now,
    );
    renderer.draw_if_needed(&mut terminal, &store, now)?;
    assert!(buffer_all_text(terminal.backend().buffer()).contains("Done · 1.25s"));
    assert!(!renderer.needs_redraw(&store, now + Duration::from_secs(2)));
    let (live, hits) = render_to_buffer(100, 32, &store, &mut visual, now);
    assert!(buffer_all_text(&live).contains(expected));
    assert!(buffer_all_text(&live).contains("search ×1 “needle”"));
    let (id, row) = hits
        .regions()
        .iter()
        .find_map(|region| match region.target {
            HitTarget::TimelineToolDetails(id, row) => Some((id, row)),
            _ => None,
        })
        .ok_or("workspace details")?;
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Timeline(TimelineEvent::ToggleCardAt(id, row))),
        now,
    );
    let (expanded, _) = render_to_buffer(100, 32, &store, &mut visual, now);
    let body = buffer_all_text(&expanded);
    assert!(
        body.contains("search tui · “needle” · 5 hits · 2 files")
            && body.contains("read src/lib.rs · 3 lines"),
        "{body}"
    );
    assert!(body.contains("Done · 1.25s"));
    assert!(!body.contains("PRIVATE"));
    let discovery_result = ToolResult::success(
        discovery.id.clone(),
        &discovery.name,
        "Discovered tools",
        None,
    );
    let _ = handler.handle_at(
        &mut store,
        StateEvent::CoreResponse {
            request_id: "summary-load".to_owned(),
            pending: None,
            outcome: Box::new(Ok(VelaReply::SessionLoaded(Box::new(
                VelaSessionSnapshot {
                    session: SessionLoadResult {
                        prompt: None,
                        meta,
                        entries: vec![HistoryEntry {
                            seq: 1,
                            item: HistoryItem::Step(StepRecord {
                                run_id,
                                step_index: StepIndex::FIRST,
                                assistant_message: ConversationMessage::assistant(
                                    Vec::new(),
                                    vec![discovery, call],
                                ),
                                tool_results: vec![discovery_result, result],
                                usage: TokenUsage::default(),
                                status: StepStatus::Complete,
                            }),
                        }],
                        latest_seq: 1,
                        latest_run: None,
                    },
                    active_runs: Vec::new(),
                    pending_approvals: Vec::new(),
                },
            )))),
        },
        now,
    );
    let (history, _) = render_to_buffer(100, 32, &store, &mut visual, now);
    let history = buffer_all_text(&history);
    assert!(history.contains(expected));
    assert!(history.contains("search ×1 “needle”"), "{history}");
    assert!(history.contains("Done") && !history.contains("Done ·"));
    assert!(!history.contains("discover_tools"));
    assert!(!history.contains("Valid(Object"));
    Ok(())
}

#[test]
fn shell_tool_details_show_the_full_command_before_the_output()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let handler = StateHandler::new();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    store.config.tui_config.ui.language = UiLanguage::English;
    store.ui_view.scene = SceneState::Workspace;
    let meta = dummy_meta("shell-details", "Shell details", ".").ok_or("session metadata")?;
    let sid = meta.session_id.clone();
    let run_id = RunId::new("shell-details-run")?;
    let call_id = ToolCallId::new("shell-details-call")?;
    let trace = TraceContext::new()
        .with_session_id(sid.clone())
        .with_run_id(run_id.clone());
    let mut ws = SessionState::from_meta(meta);
    ws.stream = Some(ActiveStreamBuffer::new(run_id.clone()));
    ws.timeline_mut().push(TimelineItem::UserMessage {
        id: TimelineItemId::next(),
        run_id: Some(run_id),
        text: "previous line\n".repeat(30),
    });
    store.sessions.active_session_id = Some(sid.clone());
    store.sessions.session_states.insert(sid, ws);
    let command = format!("echo {}\n    echo LAST_COMMAND_LINE", "x".repeat(110));
    for kind in [
        VelaEventKind::ToolStarted(ToolStarted {
            tool_call_id: call_id.clone(),
            tool_name: "shell".to_owned(),
            risk_level: ToolRiskLevel::Destructive,
            args_summary: format!("echo {} …", "x".repeat(70)),
            command: Some(command.clone()),
            task: None,
        }),
        VelaEventKind::ToolFinished(ToolFinished {
            tool_call_id: call_id,
            tool_name: "shell".to_owned(),
            success: true,
            report: None,
            output_summary: "stdout:\n\x1b[32;1mSHELL_RESULT\x1b[0m".to_owned(),
            error_code: None,
            advisory: None,
        }),
    ] {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::CoreEvent(Box::new(VelaEvent {
                trace: trace.clone(),
                kind,
                delivery_class: EventDeliveryClass::default(),
            })),
            now,
        );
    }

    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (collapsed, hits) = render_to_buffer(100, 24, &store, &mut visual, now);
    assert!(buffer_all_text(&collapsed).contains("▸ Details"));
    assert!(!buffer_all_text(&collapsed).contains("LAST_COMMAND_LINE"));
    let region = hits
        .regions()
        .iter()
        .find(|region| matches!(region.target, HitTarget::TimelineToolDetails(..)))
        .ok_or("shell details hitbox")?;
    let (mut input, _) = InputTranslator::new(store.config.tui_config.input.clone());
    let down = RawInput::mouse_left_down(region.area.x + 4, region.area.y);
    assert_eq!(
        input.translate_at(down, &store.to_input_context(&hits), now),
        None
    );
    let toggle = input
        .translate_at(
            RawInput::mouse_left_up(region.area.x + 4, region.area.y),
            &store.to_input_context(&hits),
            now,
        )
        .ok_or("expand action")?;
    let _ = handler.handle_at(&mut store, StateEvent::Input(toggle), now);
    let (expanded, _) = render_to_buffer(100, 24, &store, &mut visual, now);
    let expanded = buffer_all_text(&expanded);
    let command_label = expanded.find("Command").ok_or("command label")?;
    let command_tail = expanded
        .find("echo LAST_COMMAND_LINE")
        .ok_or("full command")?;
    let output = expanded.find("Output").ok_or("output label")?;
    assert!(command_label < command_tail && command_tail < output);
    assert!(expanded.contains("SHELL_RESULT"));
    assert!(!expanded.contains("[32;1m"));
    Ok(())
}

#[test]
fn edit_diff_previews_five_rows_and_toggles_in_place() -> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let handler = StateHandler::new();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    store.config.tui_config.ui.language = UiLanguage::English;
    store.ui_view.scene = SceneState::Workspace;
    let meta = dummy_meta("diff-session", "Inline diff", ".").ok_or("session metadata")?;
    let sid = meta.session_id.clone();
    let run_id = RunId::new("diff-run")?;
    let call_id = ToolCallId::new("diff-call")?;
    let trace = TraceContext::new()
        .with_session_id(sid.clone())
        .with_run_id(run_id.clone());
    let mut ws = SessionState::from_meta(meta);
    ws.stream = Some(ActiveStreamBuffer::new(run_id));
    store.sessions.active_session_id = Some(sid.clone());
    store.sessions.session_states.insert(sid, ws);
    for kind in [
        VelaEventKind::ToolStarted(ToolStarted {
            tool_call_id: call_id.clone(),
            tool_name: "edit".to_owned(),
            risk_level: ToolRiskLevel::Mutating,
            args_summary: "src/theme.rs".to_owned(),
            command: None,
            task: None,
        }),
        VelaEventKind::ToolFinished(ToolFinished {
            tool_call_id: call_id,
            tool_name: "edit".to_owned(),
            success: true,
            report: Some(vela_protocol::FilesystemReport::Edit {
                ops:vec![vela_protocol::EditResult{path:"src/theme.rs".into(),op:vela_protocol::EditKind::Overwrite,status:vela_protocol::CommitState::Committed}],
                failed_at:None,
                files:vec![vela_protocol::FileChange {first_op:0,bytes:36,lines:Some(vela_protocol::LineChanges{added:6,removed:1}),truncated:false,
                diff:Some("@@ -4 +4,6 @@\n-before\n+first\n+second\n+third\n+fourth\n+fifth\n+last\n".into())}],
            }.into()),
            output_summary: "1 committed".to_owned(),
            error_code: None,
            advisory: None,
        }),
    ] {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::CoreEvent(Box::new(VelaEvent {
                trace: trace.clone(),
                kind,
                delivery_class: EventDeliveryClass::default(),
            })),
            now,
        );
    }
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (preview, hits) = render_to_buffer(100, 32, &store, &mut visual, now);
    let preview = buffer_all_text(&preview);
    assert!(preview.contains("src/theme.rs"));
    assert!(preview.contains("▸ Expand diff"));
    assert!(preview.contains("4 − before"));
    assert!(preview.contains("4 + first"));
    assert!(preview.contains("7 + fourth"));
    assert!(!preview.contains("+ fifth"));
    let region = hits
        .regions()
        .iter()
        .find(|region| matches!(region.target, HitTarget::TimelineDiff(..)))
        .ok_or("inline diff hitbox")?;
    assert_eq!(region.area.height, 6);
    let (mut input, _) = InputTranslator::new(store.config.tui_config.input.clone());
    let mut click = |store: &AppStore, hits: &HitMap, at| {
        let ctx = store.to_input_context(hits);
        let (x, y) = (region.area.x + 4, region.area.y);
        assert_eq!(
            input.translate_at(RawInput::mouse_left_down(x, y), &ctx, at),
            None
        );
        input.translate_at(RawInput::mouse_left_up(x, y), &ctx, at)
    };
    let toggle = click(&store, &hits, now).ok_or("single click expands diff")?;
    assert!(matches!(
        toggle,
        InputEvent::Timeline(TimelineEvent::ToggleCardAt(..))
    ));
    let _ = handler.handle_at(&mut store, StateEvent::Input(toggle), now);

    let (expanded, expanded_hits) = render_to_buffer(100, 32, &store, &mut visual, now);
    assert!(buffer_row_text(&expanded, region.area.y).contains("▾ Collapse diff"));
    assert!(buffer_all_text(&expanded).contains("9 + last"));
    assert_eq!(store.ui_view.overlay, None);
    let (mut drag, _) = InputTranslator::new(store.config.tui_config.input.clone());
    let y = region.area.y + 3;
    let x = find_row_col(&expanded, y, "first").ok_or("first added line")?;
    let ctx = store.to_input_context(&expanded_hits);
    assert_eq!(drag.translate(RawInput::mouse_left_down(x, y), &ctx), None);
    let release = drag
        .translate(RawInput::mouse_left_up(x + 5, y + 1), &ctx)
        .ok_or("select diff")?;
    let mut selected = store.clone();
    let effects = handler.handle_at(&mut selected, StateEvent::Input(release), now);
    assert_eq!(
        effects,
        [StateEffect::CopyText {
            text: "first\nsecond".into(),
            dismiss: false
        }]
    );
    assert_eq!(selected.sessions, store.sessions);
    let (small_view, small_hits) = render_to_buffer(100, 13, &store, &mut visual, now);
    assert!(buffer_row_text(&small_view, region.area.y).contains("▾ Collapse diff"));
    assert!(
        small_hits
            .scroll_extents()
            .timeline_anchor_offset
            .is_some_and(|offset| offset > 0)
    );
    assert_eq!(
        click(&store, &expanded_hits, now + Duration::from_millis(30)),
        None
    );

    let collapse_at = now + Duration::from_secs(1);
    let collapse =
        click(&store, &expanded_hits, collapse_at).ok_or("single click collapses diff")?;
    let _ = handler.handle_at(&mut store, StateEvent::Input(collapse), collapse_at);
    let (collapsed, _) = render_to_buffer(100, 32, &store, &mut visual, collapse_at);
    assert!(!buffer_all_text(&collapsed).contains("9 + last"));
    Ok(())
}

#[test]
fn batch_edit_opens_every_operation_instead_of_a_count_summary()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let handler = StateHandler::new();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    store.config.tui_config.ui.language = UiLanguage::English;
    store.ui_view.scene = SceneState::Workspace;
    let meta = dummy_meta("batch-session", "Batch edit", ".").ok_or("session metadata")?;
    let sid = meta.session_id.clone();
    let run_id = RunId::new("batch-run")?;
    let call_id = ToolCallId::new("batch-call")?;
    let trace = TraceContext::new()
        .with_session_id(sid.clone())
        .with_run_id(run_id.clone());
    let mut ws = SessionState::from_meta(meta);
    ws.stream = Some(ActiveStreamBuffer::new(run_id));
    store.sessions.active_session_id = Some(sid.clone());
    store.sessions.session_states.insert(sid, ws);
    let change = |first_op, text: &str| vela_protocol::FileChange {
        first_op,
        bytes: 12,
        lines: Some(vela_protocol::LineChanges {
            added: 1,
            removed: 0,
        }),
        truncated: false,
        diff: Some(format!("@@ -1,0 +1 @@\n+{text}\n")),
    };
    let report = vela_protocol::FilesystemReport::Edit {
        ops: ["src/a.rs", "src/b.rs", "src/c.rs"]
            .into_iter()
            .map(|path| vela_protocol::EditResult {
                path: path.into(),
                op: vela_protocol::EditKind::Anchor,
                status: vela_protocol::CommitState::Committed,
            })
            .collect(),
        files: vec![change(0, "ALPHA"), change(1, "BETA"), change(2, "GAMMA")],
        failed_at: None,
    };
    for kind in [
        VelaEventKind::ToolStarted(ToolStarted {
            tool_call_id: call_id.clone(),
            tool_name: "edit".to_owned(),
            risk_level: ToolRiskLevel::Mutating,
            args_summary: "3 ops".to_owned(),
            command: None,
            task: None,
        }),
        VelaEventKind::ToolFinished(ToolFinished {
            tool_call_id: call_id,
            tool_name: "edit".to_owned(),
            success: true,
            report: Some(report.into()),
            output_summary: "3/3 committed".to_owned(),
            error_code: None,
            advisory: None,
        }),
    ] {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::CoreEvent(Box::new(VelaEvent {
                trace: trace.clone(),
                kind,
                delivery_class: EventDeliveryClass::default(),
            })),
            now,
        );
    }
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (opened, hits) = render_to_buffer(100, 32, &store, &mut visual, now);
    let opened_text = buffer_all_text(&opened);
    for expected in [
        "src/a.rs", "+ ALPHA", "src/b.rs", "+ BETA", "src/c.rs", "+ GAMMA",
    ] {
        assert!(opened_text.contains(expected), "{expected}\n{opened_text}");
    }
    assert!(opened_text.contains("▾ Hide details"), "{opened_text}");
    let region = hits
        .regions()
        .iter()
        .find(|region| matches!(region.target, HitTarget::TimelineDiff(..)))
        .ok_or("batch edit hitbox")?;
    let (mut input, _) = InputTranslator::new(store.config.tui_config.input.clone());
    let (x, y) = (region.area.x + 4, region.area.y);
    let ctx = store.to_input_context(&hits);
    assert_eq!(
        input.translate_at(RawInput::mouse_left_down(x, y), &ctx, now),
        None
    );
    let collapse = input
        .translate_at(RawInput::mouse_left_up(x, y), &ctx, now)
        .ok_or("single click collapses the batch")?;
    let _ = handler.handle_at(&mut store, StateEvent::Input(collapse), now);
    let (collapsed, _) = render_to_buffer(100, 32, &store, &mut visual, now);
    let collapsed_text = buffer_all_text(&collapsed);
    assert!(collapsed_text.contains("3/3 committed"), "{collapsed_text}");
    assert!(collapsed_text.contains("▸ Details"), "{collapsed_text}");
    assert!(!collapsed_text.contains("+ ALPHA"), "{collapsed_text}");
    Ok(())
}

fn assert_approval_focus(
    buf: &ratatui::buffer::Buffer,
    hits: &HitMap,
    expected: ApprovalEvent,
    expected_color: Color,
) {
    let focus_color = hits
        .regions()
        .iter()
        .find(|region| region.target == HitTarget::ApprovalButton(expected))
        .map(|region| buf[(region.area.x, region.area.y)].fg);
    assert_eq!(focus_color, Some(expected_color), "focused action color");
    for region in hits.regions() {
        if let HitTarget::ApprovalButton(event) = region.target {
            let a = region.area;
            let label = &buf[(a.x, a.y)];
            assert_eq!(Some(label.fg) == focus_color, event == expected);
            let shortcut = &buf[(a.x + a.width - 1, a.y)];
            assert_eq!(shortcut.fg, label.fg);
            assert_eq!(label.modifier.contains(Modifier::BOLD), event == expected);
            assert_eq!(
                shortcut.modifier.contains(Modifier::BOLD),
                event == expected
            );
            assert!(!label.modifier.contains(Modifier::UNDERLINED));
        }
    }
}

#[test]
fn overlay_approval_queue_pill_hits_and_256_color_quantization()
-> Result<(), Box<dyn std::error::Error>> {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let Some(meta) = dummy_meta("s1", "Approval", ".") else {
        return Ok(());
    };
    let sid = meta.session_id.clone();
    let mut ws = SessionState::from_meta(meta);
    let run_res = RunId::new("r1");
    let appr_res = ApprovalId::new("a1");
    let tc_res = ToolCallId::new("c1");
    assert!(run_res.is_ok() && appr_res.is_ok() && tc_res.is_ok());
    let (Ok(run_id), Ok(appr_id), Ok(tc_id)) = (run_res, appr_res, tc_res) else {
        return Ok(());
    };
    ws.activity = SessionActivity::WaitingApproval {
        run_id: run_id.clone(),
        step_index: Some(StepIndex::FIRST),
        approval: PendingApprovalItem {
            approval_id: appr_id,
            session_id: sid.clone(),
            run_id,
            tool_call_id: tc_id,
            tool_name: "shell".to_owned(),
            risk_level: ToolRiskLevel::Mutating,
            reason: "run tests".to_owned(),
            args_summary: "cargo test".to_owned(),
            suggested_scopes: vec![ApprovalScope::Tool {
                tool_name: "shell".to_owned(),
            }],
        },
    };
    ws.queue.pending.push_back(QueuedTurn::InlineShell {
        command: "cargo check".to_owned(),
    });
    ws.queue.paused = true;

    store.sessions.summaries.push(ws.meta.clone());
    store.sessions.session_states.insert(sid.clone(), ws);
    store.sessions.active_session_id = Some(sid);
    store.ui_view.scene = SceneState::Workspace;

    let mut visual_256 = VisualRuntime::with_seed_and_origin(1, origin, ColorDepth::Ansi256);
    let (buf, hit_map) = render_to_buffer(100, 28, &store, &mut visual_256, origin);
    let text = buffer_all_text(&buf);
    assert!(!text.contains("Run this command?"));
    assert!(text.contains("$ cargo test"));
    assert!(!text.contains("mutating"));
    assert!(text.contains("Allow [y]"));
    assert_approval_focus(
        &buf,
        &hit_map,
        ApprovalEvent::AllowOnce,
        Color::Indexed(115),
    );
    assert!(text.contains("Session: shell"));
    assert!(text.contains("Deny [n]"));
    assert!(text.contains("Note"));
    assert!(text.contains("Details"));
    assert!(text.contains("Paused #1"));

    // Check 256-color quantization produced Indexed/Reset colors (no raw RGB).
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            if let Some(cell) = buf.cell((x, y)) {
                assert!(!matches!(cell.fg, Color::Rgb(_, _, _)));
            }
        }
    }

    assert!(hit_map.regions().iter().any(|r| {
        matches!(
            r.target,
            HitTarget::ApprovalButton(ApprovalEvent::AllowOnce)
        )
    }));
    assert!(
        hit_map
            .regions()
            .iter()
            .any(|r| { matches!(r.target, HitTarget::QueueAction(QueueEvent::ResumePaused)) })
    );

    for sidebar_open in [false, true] {
        store.ui_view.sidebar.open = sidebar_open;
        let (frame, hits) = render_to_buffer(100, 28, &store, &mut visual_256, origin);
        let pane_start = if sidebar_open { 24 } else { 0 };
        let label = "$ cargo test";
        let x = (0..28)
            .find_map(|y| find_row_col(&frame, y, label))
            .ok_or("visible command")?;
        let w = u16::try_from(label.width())?;
        assert!((x - pane_start).abs_diff(100 - x - w) <= 1);
        let buttons: Vec<_> = hits
            .regions()
            .iter()
            .filter(|r| matches!(r.target, HitTarget::ApprovalButton(_)))
            .collect();
        let left = buttons.first().ok_or("first action")?.area.x;
        let last = buttons.last().ok_or("last action")?.area;
        assert!((left - pane_start).abs_diff(100 - last.x - last.width) <= 1);
        for (region, key) in buttons.iter().zip(["y", "a", "n", "r", "d"]) {
            let a = region.area;
            let x = a.x + a.width - 2;
            assert_eq!(a.height, 1);
            assert_eq!(frame[(x, a.y)].symbol(), key);
            assert_eq!(hits.hit_test(x, a.y), Some(&region.target));
        }
    }
    store.ui_view.sidebar.open = false;

    // Modal overlay blocks underlying targets with ModalBackdrop / OverlayBody.
    let _ = StateHandler::new().handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Approval(ApprovalEvent::InspectDetail)),
        origin,
    );
    let (modal, modal_hits) = render_to_buffer(100, 28, &store, &mut visual_256, origin);
    assert!(buffer_all_text(&modal).contains("run tests"));
    assert_eq!(modal_hits.hit_test(0, 0), Some(&HitTarget::ModalBackdrop));
    let modal_body = modal_hits
        .regions()
        .iter()
        .find(|region| region.target == HitTarget::OverlayBody)
        .ok_or("missing approval preview")?
        .area;
    assert_eq!(
        modal_hits.hit_test(50, modal_body.y),
        Some(&HitTarget::OverlayBody)
    );
    assert!(modal_hits.regions().iter().any(|r| {
        matches!(
            r.target,
            HitTarget::ApprovalButton(ApprovalEvent::AllowOnce)
        )
    }));
    Ok(())
}

#[test]
fn approval_card_shows_allow_by_default_queue_count_and_inline_deny_note() {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let Ok(sid) = SessionId::new("sess-appr-ui") else {
        return;
    };
    let meta = SessionMeta {
        busy_elsewhere: false,
        session_id: sid.clone(),
        title: Some("Approval Card".to_owned()),
        folder_id: None,
        root_session_id: sid.clone(),
        parent_session_id: None,
        parent_run_id: None,
        working_directory: PathBuf::from("."),
        default_profile_id: None,
        next_seq: 1,
        created_at: SystemTime::UNIX_EPOCH,
        updated_at: SystemTime::UNIX_EPOCH,
        deleted_at: None,
        trash_batch_id: None,
    };
    let mut ws = SessionState::from_meta(meta);
    let (Ok(run_id), Ok(appr1), Ok(appr2), Ok(tc1), Ok(tc2)) = (
        RunId::new("r1"),
        ApprovalId::new("a1"),
        ApprovalId::new("a2"),
        ToolCallId::new("c1"),
        ToolCallId::new("c2"),
    ) else {
        return;
    };
    let item = PendingApprovalItem {
        approval_id: appr1.clone(),
        session_id: sid.clone(),
        run_id: run_id.clone(),
        tool_call_id: tc1,
        tool_name: "shell".to_owned(),
        risk_level: ToolRiskLevel::Destructive,
        reason: "clean build artifacts".to_owned(),
        args_summary: "rm -rf target/tmp".to_owned(),
        suggested_scopes: vec![ApprovalScope::CommandPrefix {
            tokens: vec!["rm".to_owned(), "-rf".to_owned()],
        }],
    };
    ws.activity = SessionActivity::WaitingApproval {
        run_id: run_id.clone(),
        step_index: Some(StepIndex::FIRST),
        approval: item,
    };
    store.sessions.summaries.push(ws.meta.clone());
    store.sessions.session_states.insert(sid.clone(), ws);
    store.sessions.active_session_id = Some(sid.clone());
    store.ui_view.scene = SceneState::Workspace;

    let handler = StateHandler::new();
    let trace = TraceContext::new()
        .with_session_id(sid.clone())
        .with_root_session_id(sid)
        .with_run_id(run_id);
    let _ = handler.handle_at(
        &mut store,
        StateEvent::CoreEvent(Box::new(VelaEvent {
            trace,
            kind: VelaEventKind::ApprovalRequired(ApprovalRequired {
                approval_id: appr2,
                tool_call_id: tc2,
                tool_name: "edit".to_owned(),
                risk_level: ToolRiskLevel::Mutating,
                reason: "update readme".to_owned(),
                args_summary: "README.md".to_owned(),
                suggested_scopes: Vec::new(),
            }),
            delivery_class: EventDeliveryClass::default(),
        })),
        origin,
    );

    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);
    let (buf, hits) = render_to_buffer(100, 28, &store, &mut visual, origin);
    let text = buffer_all_text(&buf);
    assert!(text.contains("1/2"));
    assert!(!text.contains("destructive"));
    assert!(text.contains("$ rm -rf target/tmp"));
    assert!(text.contains("Session: rm -rf*"));
    assert_approval_focus(
        &buf,
        &hits,
        ApprovalEvent::AllowOnce,
        Color::Rgb(126, 206, 180),
    );

    // Move past the session grant to Deny, then verify its narrow-screen highlight.
    for _ in 0..2 {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::Input(InputEvent::Approval(ApprovalEvent::SelectNext)),
            origin,
        );
    }
    let (narrow, narrow_hits) = render_to_buffer(26, 20, &store, &mut visual, origin);
    assert!(!buffer_all_text(&narrow).contains("destructive"));
    assert_approval_focus(
        &narrow,
        &narrow_hits,
        ApprovalEvent::Deny,
        Color::Rgb(230, 118, 124),
    );

    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Approval(ApprovalEvent::SelectNext)),
        origin,
    );
    let (note_choice, note_hits) = render_to_buffer(100, 28, &store, &mut visual, origin);
    assert_approval_focus(
        &note_choice,
        &note_hits,
        ApprovalEvent::BeginDenyNote,
        Color::Rgb(240, 172, 92),
    );

    // Inline deny-note mode displays the input prompt and anchors the cursor.
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Approval(ApprovalEvent::BeginDenyNote)),
        origin,
    );
    for ch in "use cargo clean".chars() {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::Input(InputEvent::Approval(ApprovalEvent::NoteChar(ch))),
            origin,
        );
    }
    let (note_buf, _) = render_to_buffer(100, 28, &store, &mut visual, origin);
    let note_text = buffer_all_text(&note_buf);
    assert!(note_text.contains("Deny reason: use cargo clean"));
    assert!(note_text.contains("Enter Submit  ·  Esc Back"));

    // Cancelling note entry preserves the selected Note action after a language switch.
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Approval(ApprovalEvent::CancelDenyNote)),
        origin,
    );
    store.config.tui_config.ui.language = UiLanguage::Chinese;
    let (zh_buf, zh_hits) = render_to_buffer(100, 28, &store, &mut visual, origin);
    assert_approval_focus(
        &zh_buf,
        &zh_hits,
        ApprovalEvent::BeginDenyNote,
        Color::Rgb(240, 172, 92),
    );
    let zh_text = buffer_all_text(&zh_buf);
    assert!(zh_text.contains("1/2"));
    assert!(!zh_text.contains("高危"));
    assert!(zh_text.contains("本会话: rm -rf*"));
    assert!(zh_text.contains("拒绝 [n]"));
}

#[tokio::test]
async fn ui_engine_facade_handles_fps_and_suspend_resume() {
    let origin = Instant::now();
    let store = AppStore::with_tui_config(TuiConfig::default());
    let mut engine = UiEngine::start(60);
    assert_eq!(engine.fps(), 60);
    assert!(!engine.is_suspended());

    let backend = TestBackend::new(80, 24);
    let Ok(mut terminal) = Terminal::new(backend);

    // First tick fires immediately; render draws the initial frame.
    engine.next_tick().await;
    let drawn = engine.render_at(&mut terminal, &store, origin);
    assert!(matches!(drawn, Ok(Some(_))));

    // While suspended, rendering is skipped and next_tick stays pending.
    engine.suspend();
    assert!(engine.is_suspended());
    assert!(matches!(
        engine.render_at(&mut terminal, &store, origin),
        Ok(None)
    ));
    let tick_timed_out = tokio::time::timeout(Duration::from_millis(20), engine.next_tick()).await;
    assert!(tick_timed_out.is_err());

    // After resume and set_fps, tick wakes immediately and forces redraw.
    engine.set_fps(120);
    assert_eq!(engine.fps(), 120);
    engine.resume();
    assert!(!engine.is_suspended());
    let resumed_tick = tokio::time::timeout(Duration::from_millis(20), engine.next_tick()).await;
    assert!(resumed_tick.is_ok());
    let redrawn = engine.render_at(&mut terminal, &store, origin);
    assert!(matches!(redrawn, Ok(Some(_))));
}

fn render_with_cursor(
    store: &AppStore,
    visual: &mut VisualRuntime,
    at: Instant,
) -> (ratatui::buffer::Buffer, Option<Position>, bool) {
    let backend = TestBackend::new(100, 32);
    let Ok(mut terminal) = Terminal::new(backend);
    let res = terminal.draw(|frame| {
        let _ = render_frame(frame, store, visual, at);
    });
    assert!(res.is_ok());
    let buf = terminal.backend().buffer().clone();
    let cursor = terminal.backend_mut().get_cursor_position().ok();
    let visible = terminal.backend().cursor_visible();
    (buf, cursor, visible)
}

#[test]
fn provider_form_shows_input_box_and_masked_cursor() -> Result<(), &'static str> {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);
    let handler = StateHandler::new();
    let snapshot = vela_protocol::contracts::config::ModelPresets {
        metadata: std::collections::BTreeMap::new(),
        revision: 1,
        providers: vec![vela_protocol::contracts::config::ProviderPreset {
            id: "example".into(),
            name: "Example".into(),
            available: true,
            protocols: vela_protocol::contracts::config::ProviderProtocols::single(
                vela_protocol::contracts::config::ModelProtocol::ChatCompletions,
            ),
            base_url: "https://example.org".into(),
            api_key_env: Some("EXAMPLE_API_KEY".into()),
            models: Vec::new(),
        }],
    };
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Management(ManagementEvent::ConfiguredModelsLoaded(Ok(
            vela_protocol::contracts::config::ConfiguredModels {
                presets: snapshot.into(),
                sync_status: vela_protocol::contracts::config::PresetSyncStatus::default(),
                policy_mode: None,
                revision: 1,
                providers: std::collections::BTreeMap::new(),
                models: Vec::new(),
                profiles: Vec::new(),
                hybrid: vela_protocol::contracts::config::HybridSummary::default(),
            },
        ))),
        origin,
    );
    store.ui_view.overlay = Some(ActiveOverlay::ModelPicker {
        picker: PickerState {
            selected: 1,
            ..PickerState::default()
        },
    });
    for event in [
        OverlayEvent::Cursor { left: false },
        OverlayEvent::Confirm,
        OverlayEvent::Confirm,
    ] {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::Input(InputEvent::Overlay(event)),
            origin,
        );
    }

    let (empty, cursor, visible) = render_with_cursor(&store, &mut visual, origin);
    assert!(visible);
    let cursor = cursor.ok_or("API key field has a cursor")?;
    let empty_row = buffer_row_text(&empty, cursor.y);
    assert!(empty_row.contains("API key  [│"), "row={empty_row:?}");
    assert!(empty_row.contains(']'));
    assert_eq!(
        empty.cell(cursor).map(ratatui::buffer::Cell::symbol),
        Some("│")
    );

    let key = "sk-abcdefghijklmnopqrstuvwxyz0123456789";
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Overlay(OverlayEvent::Paste(
            vela_protocol::SecretString::new(key),
        ))),
        origin,
    );
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Overlay(OverlayEvent::Cursor { left: true })),
        origin,
    );
    let (filled, cursor, visible) = render_with_cursor(&store, &mut visual, origin);
    assert!(visible);
    let cursor = cursor.ok_or("masked field has a cursor")?;
    let filled_row = buffer_row_text(&filled, cursor.y);
    assert!(filled_row.contains("[••"), "row={filled_row:?}");
    assert!(filled_row.contains("│•]"), "row={filled_row:?}");
    assert!(!buffer_all_text(&filled).contains(key));
    assert_eq!(
        filled.cell(cursor).map(ratatui::buffer::Cell::symbol),
        Some("│")
    );
    Ok(())
}

#[test]
fn model_search_opens_the_role_menu_and_escape_returns_to_the_query() -> Result<(), &'static str> {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    store.config.language_override = Some(UiLanguage::Chinese);
    store.config.models.push(ModelDescriptor {
        provider: "beta".into(),
        model_id: "flash".into(),
        display_name: None,
        capabilities: ModelCapabilities::default(),
    });
    store.config.hybrid.worker = Some("beta/flash".into());
    store.ui_view.overlay = Some(ActiveOverlay::ModelPicker {
        picker: PickerState::default(),
    });
    let mut visual = VisualRuntime::with_seed_and_origin(1, origin, ColorDepth::TrueColor);
    let (mut translator, _) = InputTranslator::new(store.config.tui_config.input.clone());
    let handler = StateHandler::new();
    let hits = HitMap::new();
    let mut press = |store: &mut AppStore, code| {
        let raw = RawInput::key_press(code, KeyModifiers::NONE);
        let event = translator
            .translate_at(raw, &store.to_input_context(&hits), origin)
            .ok_or("missing model picker key")?;
        let effects = handler.handle_at(store, StateEvent::Input(event), origin);
        assert_eq!(effects, [] as [StateEffect; 0]);
        Ok::<_, &'static str>(())
    };
    for ch in "fl ".chars() {
        press(&mut store, KeyCode::Char(ch))?;
    }
    let (menu, _) = render_to_buffer(90, 24, &store, &mut visual, origin);
    let text = buffer_all_text(&menu);
    assert!(text.contains("模型 / 选择角色"));
    assert!(text.contains("beta · flash"));
    assert!(text.contains("设为 Manager"));
    assert!(text.contains("取消 Worker"));
    press(&mut store, KeyCode::Esc)?;
    let (list, _) = render_to_buffer(90, 24, &store, &mut visual, origin);
    let text = buffer_all_text(&list);
    assert!(text.contains("› fl"));
    assert!(text.contains("Space 角色"));
    press(&mut store, KeyCode::Enter)?;
    assert!(store.ui_view.overlay.is_none());
    assert_eq!(store.config.hybrid.worker.as_deref(), Some("beta/flash"));
    Ok(())
}

#[test]
fn model_multiselect_shows_select_all_and_save_hint_for_long_lists() {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);
    let handler = StateHandler::new();
    let models: Vec<_> = (1..=25)
        .map(|i| vela_protocol::contracts::config::ModelSpec {
            id: format!("model-{i:02}"),
            protocol: vela_protocol::contracts::config::ModelProtocol::ChatCompletions,
            display_name: None,
            capabilities: vela_protocol::ModelCapabilities::default(),
        })
        .collect();
    let snapshot = vela_protocol::contracts::config::ModelPresets {
        metadata: std::collections::BTreeMap::new(),
        revision: 1,
        providers: vec![vela_protocol::contracts::config::ProviderPreset {
            id: "example".into(),
            name: "Example".into(),
            available: true,
            protocols: vela_protocol::contracts::config::ProviderProtocols::single(
                vela_protocol::contracts::config::ModelProtocol::ChatCompletions,
            ),
            base_url: "https://example.org".into(),
            api_key_env: None,
            models,
        }],
    };
    let mut providers = std::collections::BTreeMap::new();
    providers.insert(
        "example".into(),
        vela_protocol::contracts::config::ProviderSummary {
            preset_id: Some("example".into()),
            protocols: vela_protocol::contracts::config::ProviderProtocols::single(
                vela_protocol::contracts::config::ModelProtocol::ChatCompletions,
            ),
            template_protocols: std::collections::BTreeMap::new(),
        },
    );
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Management(ManagementEvent::ConfiguredModelsLoaded(Ok(
            vela_protocol::contracts::config::ConfiguredModels {
                presets: snapshot.into(),
                sync_status: vela_protocol::contracts::config::PresetSyncStatus::default(),
                policy_mode: None,
                revision: 1,
                providers,
                models: Vec::new(),
                profiles: Vec::new(),
                hybrid: vela_protocol::contracts::config::HybridSummary::default(),
            },
        ))),
        origin,
    );
    // Open Manage -> example -> Add models
    store.ui_view.overlay = Some(ActiveOverlay::ModelPicker {
        picker: PickerState::default(),
    });
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Overlay(OverlayEvent::Tab { backward: false })),
        origin,
    );
    for _ in 0..2 {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::Input(InputEvent::Overlay(OverlayEvent::Confirm)),
            origin,
        );
    }

    let (initial, _, _) = render_with_cursor(&store, &mut visual, origin);
    let initial_text = buffer_all_text(&initial);
    assert!(
        initial_text.contains("[ ] Select all (25)"),
        "{initial_text}"
    );
    assert!(initial_text.contains("Ctrl+A All"), "{initial_text}");

    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Overlay(OverlayEvent::SelectAll)),
        origin,
    );
    let (selected, _, _) = render_with_cursor(&store, &mut visual, origin);
    let selected_text = buffer_all_text(&selected);
    assert!(
        selected_text.contains("[x] Select all (25)"),
        "{selected_text}"
    );
    assert!(
        selected_text.contains("example · 25 selected"),
        "{selected_text}"
    );
    assert!(
        selected_text.contains("→ Save (25) · ← Back"),
        "{selected_text}"
    );

    store.config.tui_config.ui.language = UiLanguage::Chinese;
    let (zh, _, _) = render_with_cursor(&store, &mut visual, origin);
    let zh_text = buffer_all_text(&zh);
    assert!(zh_text.contains("[x] 全选 (25)"), "{zh_text}");
    assert!(zh_text.contains("example · 已选 25 个"), "{zh_text}");
    assert!(zh_text.contains("→ 确认保存 (25) · ← 返回"), "{zh_text}");
}

#[test]
fn welcome_anchors_terminal_cursor_across_cjk_and_overlays() {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);

    // Welcome empty: cursor stays anchored on '│' across sub-500ms starfield frames.
    for offset_ms in [0_u64, 16, 150] {
        let (buf, cursor, visible) = render_with_cursor(
            &store,
            &mut visual,
            origin + Duration::from_millis(offset_ms),
        );
        assert!(visible);
        let expected_col = find_row_col(&buf, 14, "│").unwrap_or(0);
        assert_eq!(cursor, Some(Position::new(expected_col, 14)));
    }

    // Welcome CJK input + cursor in middle of string must match wide-char display width.
    store.composer.buffer.set_text("你好世界".to_owned(), false);
    assert!(store.composer.buffer.move_left());
    assert!(store.composer.buffer.move_left());
    let (buf_cjk, cursor_cjk, visible_cjk) = render_with_cursor(&store, &mut visual, origin);
    assert!(visible_cjk);
    let expected_cjk_col = find_row_col(&buf_cjk, 14, "│").unwrap_or(0);
    assert_eq!(cursor_cjk, Some(Position::new(expected_cjk_col, 14)));

    // ModelPicker places the cursor at the end of the search query.
    store.composer.buffer.clear();
    let picker = PickerState {
        query: "claude".to_owned(),
        ..PickerState::default()
    };
    store.ui_view.overlay = Some(ActiveOverlay::ModelPicker { picker });
    let (buf_modal, cursor_modal, visible_modal) = render_with_cursor(&store, &mut visual, origin);
    assert!(visible_modal);
    let pos = cursor_modal.unwrap_or(Position::ORIGIN);
    let row_text = buffer_row_text(&buf_modal, pos.y);
    let query_col = find_row_col(&buf_modal, pos.y, "› claude");
    assert_eq!(query_col.map(|x| x + 8), Some(pos.x), "row={row_text:?}");
    let modal_text = buffer_all_text(&buf_modal);
    assert!(modal_text.contains("Manage providers"));
    assert!(modal_text.contains("No models configured"));
}

#[test]
fn workspace_list_overlays_share_the_completion_anchor_and_canvas() -> Result<(), &'static str> {
    let now = Instant::now();
    let mut store = AppStore::default();
    store.ui_view.scene = SceneState::Workspace;
    store.config.models.push(ModelDescriptor {
        model_id: "model-1".to_owned(),
        provider: "provider-1".to_owned(),
        display_name: None,
        capabilities: ModelCapabilities::default(),
    });
    store.config.active_override.selected_model = Some(SelectedModel {
        provider: "provider-1".to_owned(),
        model_id: "model-1".to_owned(),
        thinking_effort: None,
        context_window: None,
    });
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let hit_area = |hits: &HitMap, target| {
        hits.regions()
            .iter()
            .find(|region| region.target == target)
            .map(|region| region.area)
            .ok_or("missing hit area")
    };

    for (sidebar_open, alignment, draft) in [
        (false, ReadingAlignment::Center, "/"),
        (true, ReadingAlignment::Left, "first row\nsecond row @"),
    ] {
        store.ui_view.sidebar.open = sidebar_open;
        store.config.tui_config.ui.reading_alignment = alignment;
        store.config.tui_config.ui.max_reading_width = 68;
        store.composer.buffer.set_text(draft.to_owned(), false);
        store.composer.completion = Some(if sidebar_open {
            CompletionState {
                trigger: CompletionTrigger::AtFile {
                    anchor_byte: draft.len() - 1,
                },
                query: String::new(),
                items: vec![CompletionItem::FilePath {
                    relative_path: "tui/Cargo.toml".to_owned(),
                    is_dir: false,
                }],
                selected: 0,
                scroll_offset: 0,
            }
        } else {
            builtin_slash_completion()
        });
        let (completion_frame, hits) = render_to_buffer(132, 32, &store, &mut visual, now);
        let completion = hit_area(&hits, HitTarget::CompletionPopup)?;
        let composer = hit_area(&hits, HitTarget::ComposerArea)?;
        assert_eq!(completion.y + completion.height, composer.y - 1);

        store.composer.completion = None;
        for overlay in [
            ActiveOverlay::ModelPicker {
                picker: PickerState::default(),
            },
            ActiveOverlay::Help { scroll_offset: 0 },
            ActiveOverlay::PolicyPicker { selected: 1 },
        ] {
            let is_model_picker = matches!(overlay, ActiveOverlay::ModelPicker { .. });
            store.ui_view.overlay = Some(overlay);
            let (buf, hits) = render_to_buffer(132, 32, &store, &mut visual, now);
            let modal = hit_area(&hits, HitTarget::OverlayBody)?;
            let timeline = hit_area(&hits, HitTarget::TimelineArea)?;
            assert_eq!(timeline.y + timeline.height, modal.y);
            assert_eq!(modal.y + modal.height, completion.y + completion.height);
            assert!((2 * modal.x + modal.width).abs_diff(2 * completion.x + completion.width) <= 1);
            assert_eq!(buf[(modal.x, modal.y)].symbol(), " ");
            assert_eq!(
                buf[(modal.x, modal.y)].bg,
                completion_frame[(completion.x, completion.y)].bg
            );
            assert_eq!(
                buf[(modal.x, composer.y - 1)],
                completion_frame[(modal.x, composer.y - 1)]
            );
            assert_eq!(
                hits.hit_test(modal.x, composer.y),
                Some(&HitTarget::ModalBackdrop)
            );
            if is_model_picker {
                assert_eq!(
                    find_row_col(&buf, modal.y + 4, "provider-1"),
                    Some(modal.x + 4)
                );
                let y = modal.y + 5;
                assert_eq!(find_row_col(&buf, y, "┃ 🧠  model-1"), Some(modal.x + 2));
                assert_ne!(buf[(modal.x + 2, y)].fg, buf[(modal.x + 7, y)].fg);
                assert_eq!(buf[(modal.x + 7, y)].bg, buf[(modal.x, y)].bg);
            }
        }
        store.ui_view.overlay = None;
    }

    store.ui_view.sidebar.open = false;
    store.ui_view.overlay = Some(ActiveOverlay::PolicyPicker { selected: 2 });
    let (buf, hits) = render_to_buffer(40, 8, &store, &mut visual, now);
    let modal = hit_area(&hits, HitTarget::OverlayBody)?;
    let composer = hit_area(&hits, HitTarget::ComposerArea)?;
    assert_eq!(modal.y + modal.height, composer.y - 1);
    assert!(buffer_all_text(&buf).contains("┃ full auto"));
    Ok(())
}

#[test]
fn policy_picker_shows_all_modes_and_marks_the_current_one() -> Result<(), &'static str> {
    let now = Instant::now();
    let mut store = AppStore::default();
    store.ui_view.overlay = Some(ActiveOverlay::PolicyPicker { selected: 0 });
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);

    let (buf, hits) = render_to_buffer(100, 28, &store, &mut visual, now);
    let panel = hits
        .regions()
        .iter()
        .find(|hit| hit.target == HitTarget::OverlayBody)
        .ok_or("missing policy picker")?
        .area;
    assert_eq!(panel.height, 5);
    assert!(buffer_row_text(&buf, panel.y).contains("Permission mode"));
    assert!(buffer_row_text(&buf, panel.y + 1).contains("┃ interactive"));
    let selected = &buf[(panel.x + 4, panel.y + 1)];
    assert_eq!(selected.bg, buf[(panel.x, panel.y)].bg);
    assert_eq!(selected.fg, buf[(panel.x + 2, panel.y + 1)].fg);
    assert!(selected.modifier.contains(Modifier::BOLD));
    let current = buffer_row_text(&buf, panel.y + 2);
    assert!(current.contains("│ workspace auto") && current.contains("Current"));
    assert!(buffer_row_text(&buf, panel.y + 3).contains("│ full auto"));
    Ok(())
}

#[test]
fn help_and_command_palette_share_compact_command_rows() -> Result<(), &'static str> {
    use vela_tui::contracts::GlobalEvent;

    let now = Instant::now();
    let handler = StateHandler::new();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let viewport = (148, 46);
    let panel_area = |hits: &HitMap| {
        hits.regions()
            .iter()
            .find(|region| region.target == HitTarget::OverlayBody)
            .map(|region| region.area)
            .ok_or("missing overlay body")
    };

    for ch in "/help".chars() {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::Input(InputEvent::Composer(ComposerEvent::InsertChar(ch))),
            now,
        );
    }
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Completion(CompletionEvent::Accept)),
        now,
    );
    let (help, help_hits) = render_to_buffer(viewport.0, viewport.1, &store, &mut visual, now);
    let area = panel_area(&help_hits)?;
    assert_eq!(area.height, 13);
    assert!(buffer_all_text(&help).contains("/skills"));
    assert!(buffer_all_text(&help).contains("/mcp"));
    assert_eq!(area.x, (viewport.0 - area.width) / 2);
    assert_eq!(area.y, (viewport.1 - area.height) / 2);
    assert_eq!(help_hits.scroll_extents().overlay, Some(0));
    let title = buffer_row_text(&help, area.y);
    assert!(title.contains("Commands & shortcuts") && title.contains("← / Esc to close"));
    let session = buffer_row_text(&help, area.y + 3);
    let policy = buffer_row_text(&help, area.y + 5);
    assert!(
        session.contains("│ /session")
            && session.contains("Open sessions or switch session")
            && session.contains("Ctrl+B")
    );
    assert!(policy.contains("Choose the permission mode"));
    assert_eq!(
        find_row_col(&help, area.y + 3, "Open sessions"),
        find_row_col(&help, area.y + 5, "Choose the permission")
    );

    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Global(GlobalEvent::OpenCommandPalette)),
        now,
    );
    let (_, palette_hits) = render_to_buffer(viewport.0, viewport.1, &store, &mut visual, now);
    let palette_area = panel_area(&palette_hits)?;
    assert_eq!(palette_area.width, area.width);
    assert_eq!(palette_area.height, area.height + 1);
    for ch in "help".chars() {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::Input(InputEvent::Overlay(OverlayEvent::FilterChar(ch))),
            now,
        );
    }
    let (filtered, hits) = render_to_buffer(viewport.0, viewport.1, &store, &mut visual, now);
    let filtered_area = panel_area(&hits)?;
    assert_eq!(filtered_area.width, palette_area.width);
    assert_eq!(filtered_area.height, 3);
    assert!(buffer_row_text(&filtered, filtered_area.y + 1).contains("› help"));
    let selected = buffer_row_text(&filtered, filtered_area.y + 2);
    assert!(
        selected.contains("┃ /help") && selected.contains("Show commands and keyboard shortcuts")
    );
    let y = filtered_area.y + 2;
    assert_eq!(
        filtered[(filtered_area.x + 4, y)].bg,
        filtered[(filtered_area.x, y)].bg
    );
    Ok(())
}

#[test]
fn narrow_help_keeps_descriptions_and_scrolls_by_command() {
    let now = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    store.config.tui_config.ui.language = UiLanguage::Chinese;
    store.ui_view.overlay = Some(ActiveOverlay::Help { scroll_offset: 0 });
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::Ansi256);

    let (first, hits) = render_to_buffer(40, 10, &store, &mut visual, now);
    assert_eq!(hits.scroll_extents().overlay, Some(9));
    assert!(buffer_row_text(&first, 2).contains("│ /model"));
    assert!(buffer_row_text(&first, 3).contains("│ 切换模型或打开模型选择浮层"));
    assert!(buffer_row_text(&first, 4).contains("│ /provider"));
    assert!(buffer_row_text(&first, 5).contains("添加或管理供应商"));

    store.ui_view.overlay = Some(ActiveOverlay::Help { scroll_offset: 99 });
    let (last, hits) = render_to_buffer(40, 10, &store, &mut visual, now);
    assert_eq!(hits.scroll_extents().overlay, Some(9));
    assert!(buffer_row_text(&last, 4).contains("/help"));
    assert!(buffer_row_text(&last, 6).contains("/quit"));
    assert!(buffer_row_text(&last, 7).contains("安全回收并退出 Vela TUI"));
}

#[test]
fn welcome_slash_completion_stays_centered_while_filtering() -> Result<(), &'static str> {
    let now = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let handler = StateHandler::new();
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);

    for language in [UiLanguage::English, UiLanguage::Chinese] {
        store.config.tui_config.ui.language = language;
        store.composer.buffer.clear();
        for input in ["/", "h", "elp"] {
            for ch in input.chars() {
                let _ = handler.handle_at(
                    &mut store,
                    StateEvent::Input(InputEvent::Composer(ComposerEvent::InsertChar(ch))),
                    now,
                );
            }
            let draft = store.composer.buffer.as_str();
            for width in [20, 40, 83, 120, 150] {
                let (buf, hits) = render_to_buffer(width, 24, &store, &mut visual, now);
                let popup = hits
                    .regions()
                    .iter()
                    .find(|region| region.target == HitTarget::CompletionPopup)
                    .ok_or("missing command popup")?
                    .area;
                assert_eq!(
                    popup.x,
                    (width - popup.width) / 2,
                    "{draft} in {language:?} at {width} columns"
                );
                if draft == "/help" {
                    assert_eq!(popup.height, 1);
                    let command_x = find_row_col(&buf, popup.y, "/help").ok_or("missing /help")?;
                    assert_eq!(
                        hits.hit_test(command_x, popup.y),
                        Some(&HitTarget::CompletionItem(0))
                    );
                }
            }
        }
    }
    Ok(())
}

#[test]
fn welcome_file_completion_stays_centered_while_filtering() -> Result<(), &'static str> {
    let now = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    for (draft, path) in [
        ("@", "core/crates/vela-config/src/handlers/query.rs"),
        ("@tui", "tui/Cargo.toml"),
        ("查看 @tui", "tui/Cargo.toml"),
    ] {
        let anchor_byte = draft.find('@').ok_or("missing file trigger")?;
        store.composer.buffer.set_text(draft.to_owned(), false);
        store.composer.completion = Some(CompletionState {
            trigger: CompletionTrigger::AtFile { anchor_byte },
            query: draft[anchor_byte + 1..].to_owned(),
            items: vec![CompletionItem::FilePath {
                relative_path: path.to_owned(),
                is_dir: false,
            }],
            selected: 0,
            scroll_offset: 0,
        });
        for width in [40, 83, 120] {
            let (_, hits) = render_to_buffer(width, 24, &store, &mut visual, now);
            let popup = hits
                .regions()
                .iter()
                .find(|region| region.target == HitTarget::CompletionPopup)
                .ok_or("missing file popup")?
                .area;
            assert_eq!(
                popup.x,
                (width - popup.width) / 2,
                "{draft} at {width} columns"
            );
        }
    }
    Ok(())
}

#[test]
fn composer_displays_file_paths_and_shell_label_at_the_edit_cursor() {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);

    // Keep the marker visible until the candidate is accepted.
    for draft in ["see @", "see @src/你"] {
        store.composer.buffer.set_text(draft.to_owned(), false);
        let (buf, _, _) = render_with_cursor(&store, &mut visual, origin);
        assert!(buffer_row_text(&buf, 14).contains(draft));
    }

    let handler = StateHandler::new();
    store.composer.completion = Some(CompletionState {
        trigger: CompletionTrigger::AtFile { anchor_byte: 4 },
        query: "src/你".to_owned(),
        items: vec![CompletionItem::FilePath {
            relative_path: "src/你好 world.rs".to_owned(),
            is_dir: false,
        }],
        selected: 0,
        scroll_offset: 0,
    });
    let (buf_pending, _, _) = render_with_cursor(&store, &mut visual, origin);
    assert!(buffer_row_text(&buf_pending, 14).contains("see @src/你"));
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Completion(CompletionEvent::Accept)),
        origin,
    );
    let (buf_file, cursor_file, visible_file) = render_with_cursor(&store, &mut visual, origin);
    assert!(visible_file);
    assert!(buffer_row_text(&buf_file, 14).contains("see src/你好 world.rs │"));
    let path_col = find_row_col(&buf_file, 14, "/").unwrap_or(3) - 3;
    assert!(path_col >= 2);
    assert_ne!(
        buf_file.cell((path_col, 14)).map(|cell| cell.fg),
        buf_file.cell((path_col - 2, 14)).map(|cell| cell.fg)
    );
    let expected_file_col = find_row_col(&buf_file, 14, "│").unwrap_or(0);
    assert_eq!(cursor_file, Some(Position::new(expected_file_col, 14)));

    store.composer.buffer.insert_paste("@later");
    assert!(store.composer.buffer.move_line_start());
    store.composer.buffer.insert_char('>');
    let (buf_mixed, _, _) = render_with_cursor(&store, &mut visual, origin);
    assert!(buffer_row_text(&buf_mixed, 14).contains(">│see src/你好 world.rs @later"));

    store.composer.buffer.set_text("!你好".to_owned(), false);
    let (buf_shell, cursor_shell, visible_shell) = render_with_cursor(&store, &mut visual, origin);
    assert!(visible_shell);
    let shell_row = buffer_row_text(&buf_shell, 14);
    assert!(shell_row.contains("run shell: 你好│"), "row={shell_row:?}");
    assert!(!shell_row.contains('!'));
    let expected_shell_col = find_row_col(&buf_shell, 14, "│").unwrap_or(0);
    assert_eq!(cursor_shell, Some(Position::new(expected_shell_col, 14)));
}

#[test]
fn workspace_anchors_terminal_cursor_during_busy_divider() {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);
    let Some(meta) = dummy_meta("s1", "主会话", "/repo") else {
        return;
    };
    let sid = meta.session_id.clone();
    let mut ws = SessionState::from_meta(meta);
    let Ok(run_id) = RunId::new("run-ime") else {
        return;
    };
    ws.activity = SessionActivity::AgentRunning {
        run_id,
        step_index: Some(StepIndex::FIRST),
        max_steps: Some(4),
        phase: AgentPhase::Streaming,
    };
    store.sessions.summaries.push(ws.meta.clone());
    store.sessions.session_states.insert(sid.clone(), ws);
    store.sessions.active_session_id = Some(sid);
    store.ui_view.scene = SceneState::Workspace;
    store.composer.buffer.set_text("中文".to_owned(), false);

    let (buf, cursor, visible) = render_with_cursor(&store, &mut visual, origin);
    assert!(visible);
    let expected_col = find_row_col(&buf, 29, "│").unwrap_or(0);
    assert_eq!(cursor, Some(Position::new(expected_col, 29)));
}

#[test]
fn workspace_empty_afterglow_horizon_lightbar_and_telemetry_footer() {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let Some(meta) = dummy_meta("s-cosmic", "Cosmic", "/home/wyc/code/Vela") else {
        return;
    };
    let sid = meta.session_id.clone();
    store.sessions.summaries.push(meta.clone());
    store
        .sessions
        .session_states
        .insert(sid.clone(), SessionState::from_meta(meta));
    store.sessions.active_session_id = Some(sid);
    store.ui_view.scene = SceneState::Workspace;

    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);
    let (empty_buf, _) = render_to_buffer(120, 34, &store, &mut visual, origin);

    // Height 34: status at 33, bottom_pad=1 -> composer at 31, divider directly above at 30.
    let cursor_col = find_row_col(&empty_buf, 31, "│").unwrap_or(0);
    assert!(
        (55..=65).contains(&cursor_col),
        "empty workspace cursor should center around mid-viewport (got {cursor_col})"
    );

    let mid_luma = match empty_buf.cell((60, 30)).map(|c| c.fg) {
        Some(Color::Rgb(r, g, b)) => u16::from(r) + u16::from(g) + u16::from(b),
        _ => 0,
    };
    let edge_luma = match empty_buf.cell((0, 30)).map(|c| c.fg) {
        Some(Color::Rgb(r, g, b)) => u16::from(r) + u16::from(g) + u16::from(b),
        _ => 0,
    };
    assert_eq!(buffer_row_text(&empty_buf, 30), "─".repeat(120));
    assert!(mid_luma > edge_luma);

    let empty_stars = count_workspace_stars(&empty_buf, 1..30, 0..120);
    assert!(empty_stars > 0, "empty workspace should show distant stars");

    let parent_col = find_row_col(&empty_buf, 33, "/home/wyc/code/").unwrap_or(1);
    let leaf_col = find_row_col(&empty_buf, 33, "Vela").unwrap_or(16);
    assert_ne!(
        empty_buf.cell((parent_col, 33)).map(|c| c.fg),
        empty_buf.cell((leaf_col, 33)).map(|c| c.fg)
    );
}

#[test]
fn composer_displays_centered_stdin_prefix_and_shell_pending_line() {
    use vela_tui::state::{ExecId, ShellCardState, ShellStreamKind};

    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let Some(meta) = dummy_meta("s-stdin", "Shell", "/repo") else {
        return;
    };
    let sid = meta.session_id.clone();
    let mut ws = SessionState::from_meta(meta);
    let exec_id = ExecId::next();
    let mut card =
        ShellCardState::running(exec_id, "apt upgrade".to_owned(), "/repo".into(), origin);
    card.set_pending_line(ShellStreamKind::Stdout, "是否继续？ [Y/n] ".to_owned());
    let item_id = TimelineItemId::next();
    ws.timeline_mut()
        .push(TimelineItem::ShellCard { id: item_id, card });
    ws.activity = SessionActivity::InlineShellRunning {
        exec_id,
        command: "apt upgrade".to_owned(),
        item_id,
        started_at: origin,
    };
    store.sessions.summaries.push(ws.meta.clone());
    store.sessions.session_states.insert(sid.clone(), ws);
    store.sessions.active_session_id = Some(sid);
    store.ui_view.scene = SceneState::Workspace;
    store.ui_view.shell_stdin_exec = Some(exec_id);
    store.composer.buffer.set_text("y".to_owned(), false);

    let mut visual = VisualRuntime::with_seed_and_origin(1, origin, ColorDepth::TrueColor);
    let (buf, _) = render_to_buffer(100, 32, &store, &mut visual, origin);
    let all = buffer_all_text(&buf);
    assert!(all.contains("是否继续？ [Y/n]"));
    // Row 0 is the header badge (`APP_VERSION_LABEL`); the timeline must not render an assistant `Vela` label.
    assert!(
        (1..buf.area.height).all(|row| find_row_col(&buf, row, "Vela").is_none()),
        "composer-only screen should not render an assistant marker"
    );
    let comp_row = buffer_row_text(&buf, 29);
    assert!(comp_row.contains("stdin › y│"), "row={comp_row:?}");
}

#[test]
fn workspace_trigger_anchored_popup_peripheral_stars_and_optical_rails() {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let Some(meta) = dummy_meta("s-cosmic-2", "Cosmic", "/home/wyc/code/Vela") else {
        return;
    };
    let sid = meta.session_id.clone();
    store.sessions.summaries.push(meta.clone());
    store
        .sessions
        .session_states
        .insert(sid.clone(), SessionState::from_meta(meta));
    store.sessions.active_session_id = Some(sid.clone());
    store.ui_view.scene = SceneState::Workspace;
    store.composer.buffer.set_text("/".to_owned(), false);
    store.composer.completion = Some(builtin_slash_completion());

    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);
    let (comp_buf, _) = render_to_buffer(120, 34, &store, &mut visual, origin);
    let session_row = (1..31)
        .find(|row| find_row_col(&comp_buf, *row, "/session").is_some())
        .unwrap_or(0);
    let rail_col = find_row_col(&comp_buf, session_row, "┃")
        .or_else(|| find_row_col(&comp_buf, session_row, "│"))
        .unwrap_or(0);
    let popup_left = rail_col.saturating_sub(2);
    let row_len = buffer_row_text(&comp_buf, session_row).trim_end().width();
    let right_margin = 120_usize.saturating_sub(row_len);
    assert!(
        usize::from(popup_left).abs_diff(right_margin) <= 2,
        "workspace completion popup should be visually centered (left={popup_left}, right={right_margin})"
    );

    store.config.tui_config.ui.reading_alignment = ReadingAlignment::Left;
    store.config.tui_config.ui.max_reading_width = 54;
    let (_, left_hits) = render_to_buffer(120, 34, &store, &mut visual, origin);
    let left_popup = left_hits
        .regions()
        .iter()
        .find(|region| region.target == HitTarget::CompletionPopup)
        .map(|region| region.area);
    assert!(left_popup.is_some_and(|popup| {
        popup.x >= 2 && popup.x + popup.width <= 56 && (2 * popup.x + popup.width).abs_diff(58) <= 1
    }));
    store.config.tui_config.ui = TuiConfig::default().ui;

    store.composer.completion = None;
    store.composer.buffer.clear();
    if let Some(ws) = store.sessions.session_states.get_mut(&sid) {
        ws.timeline_mut().push(TimelineItem::UserMessage {
            id: TimelineItemId::next(),
            text: "Hello space".to_owned(),
            run_id: None,
        });
    }
    let (active_buf, _) = render_to_buffer(140, 34, &store, &mut visual, origin);
    // Default reading column is centered at 88 cols (x = 26..114 on 140-col viewport).
    assert_eq!(find_row_col(&active_buf, 1, "You"), Some(22));
    assert_eq!(find_row_col(&active_buf, 1, "▌"), Some(26));
    assert_eq!(find_row_col(&active_buf, 1, "Hello space"), Some(28));
    assert_eq!(count_workspace_stars(&active_buf, 4..31, 26..114), 0);
    assert!(
        count_workspace_stars(&active_buf, 1..30, 0..23) > 0
            && count_workspace_stars(&active_buf, 1..30, 117..140) > 0,
        "peripheral afterglow stars should flank both sides of the centered reading column"
    );

    store.ui_view.sidebar.open = true;
    store.ui_view.focus = FocusArea::Sidebar;
    let (side_buf, _) = render_to_buffer(120, 34, &store, &mut visual, origin);
    assert!(buffer_row_text(&side_buf, 2).contains('▏'));
    let sel_bg = side_buf
        .cell((find_row_col(&side_buf, 2, "Cosmic").unwrap_or(4), 2))
        .map(|c| c.bg);
    assert_eq!(sel_bg, Some(Color::Rgb(0, 0, 0)));
}

#[test]
fn workspace_open_file_picker_floats_centered_over_the_timeline() {
    let origin = Instant::now();
    let Some(mut store) = setup_workspace_store(SessionActivity::Idle) else {
        return;
    };
    store.composer.completion = None;
    let sid = store.sessions.active_session_id.clone();
    if let Some(ws) = sid.and_then(|sid| store.sessions.session_states.get_mut(&sid)) {
        for _ in 0..32 {
            ws.timeline_mut().push(TimelineItem::UserMessage {
                id: TimelineItemId::next(),
                text: "Background prose the floating picker must cover.".to_owned(),
                run_id: None,
            });
        }
    }
    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);
    let region_area = |hits: &HitMap, target: HitTarget| {
        hits.regions()
            .iter()
            .find(|region| region.target == target)
            .map(|region| region.area)
    };
    let (idle_buf, idle_hits) = render_to_buffer(120, 34, &store, &mut visual, origin);
    let Some(timeline) = region_area(&idle_hits, HitTarget::TimelineArea) else {
        return;
    };
    assert!(buffer_all_text(&idle_buf).contains("Background prose"));

    store.composer.completion = Some(CompletionState {
        trigger: CompletionTrigger::OpenFile {
            root: std::path::PathBuf::from("/repo"),
        },
        query: "mod.rs".to_owned(),
        items: vec![
            CompletionItem::FilePath {
                relative_path: "core/mod.rs".to_owned(),
                is_dir: false,
            },
            CompletionItem::FilePath {
                relative_path: "tui/mod.rs".to_owned(),
                is_dir: false,
            },
        ],
        selected: 0,
        scroll_offset: 0,
    });
    let (buf, hits) = render_to_buffer(120, 34, &store, &mut visual, origin);
    let Some(popup) = region_area(&hits, HitTarget::CompletionPopup) else {
        return;
    };
    assert_eq!(
        region_area(&hits, HitTarget::TimelineArea),
        Some(timeline),
        "the centered picker must not shrink the timeline behind it"
    );
    assert_eq!(popup.height, 3, "two rows plus the header");
    assert_eq!(popup.width, 60, "the popup keeps its compact width");
    let mut panel_text = String::new();
    for row in popup.y..popup.y + popup.height {
        for col in popup.x..popup.x + popup.width {
            if let Some(cell) = buf.cell((col, row)) {
                panel_text.push_str(cell.symbol());
            }
        }
    }
    assert!(
        panel_text.contains("Open file") && !panel_text.contains("Background"),
        "the compact popup paints its own rows: {panel_text:?}"
    );
    // The cleared backdrop reaches past the popup across the reading column plus
    // one row above and below, while prose outside it stays visible.
    let washed_top = popup.y.saturating_sub(1);
    let washed_bottom = popup.y + popup.height + 1;
    for row in washed_top..washed_bottom {
        assert!(
            !buffer_row_text(&buf, row).contains("Background"),
            "timeline prose leaked beside the picker at row {row}"
        );
    }
    assert!(buffer_row_text(&buf, washed_top.saturating_sub(1)).contains("Background prose"));
    assert!(buffer_row_text(&buf, washed_bottom).contains("Background prose"));
    assert!(
        buffer_all_text(&buf).contains("Background prose"),
        "prose outside the washed area stays visible"
    );
    let timeline_center = timeline.y + timeline.height / 2;
    let popup_center = popup.y + popup.height / 2;
    assert!(
        timeline_center.abs_diff(popup_center) <= 1,
        "picker should be vertically centered (timeline={timeline:?}, popup={popup:?})"
    );
    let timeline_mid_x = timeline.x + timeline.width / 2;
    let popup_mid_x = popup.x + popup.width / 2;
    assert!(
        timeline_mid_x.abs_diff(popup_mid_x) <= 1,
        "picker should be horizontally centered (timeline={timeline:?}, popup={popup:?})"
    );
    assert!(
        matches!(
            hits.hit_test(popup.x + 3, popup.y + 1),
            Some(HitTarget::CompletionItem(0))
        ),
        "item rows must stay clickable at the centered position"
    );
}

fn count_workspace_stars(
    buf: &ratatui::buffer::Buffer,
    rows: std::ops::Range<u16>,
    cols: std::ops::Range<u16>,
) -> usize {
    let mut stars = 0_usize;
    for row in rows {
        for col in cols.clone() {
            let sym = buf
                .cell((col, row))
                .map_or("", ratatui::buffer::Cell::symbol);
            let is_braille = sym
                .chars()
                .next()
                .is_some_and(|ch| ('\u{2800}'..='\u{28FF}').contains(&ch));
            assert!(
                !is_braille,
                "workspace afterglow must not render Braille dust"
            );
            if matches!(sym, "·" | "∙") {
                stars += 1;
            }
        }
    }
    stars
}

#[test]
fn centered_timeline_aligns_with_multiline_composer_cards_and_queue_pill() {
    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    let Some(meta) = dummy_meta("s-center-align", "CenterAlign", "/repo") else {
        return;
    };
    let sid = meta.session_id.clone();
    let mut ws = SessionState::from_meta(meta);
    let (Ok(run_id), Ok(tc_id)) = (RunId::new("r-align"), ToolCallId::new("tc-align")) else {
        return;
    };

    ws.timeline_mut().push(TimelineItem::UserMessage {
        id: TimelineItemId::next(),
        text: "aligned prompt".to_owned(),
        run_id: Some(run_id.clone()),
    });
    ws.timeline_mut().push(TimelineItem::ToolCallCard {
        id: TimelineItemId::next(),
        run_id,
        step_index: StepIndex::FIRST,
        tool_call_id: tc_id,
        tool_name: "read".to_owned(),
        risk_level: ToolRiskLevel::ReadOnly,
        args_summary: "tui/src/ui/mod.rs".to_owned(),
        command: None,
        task: None,
        detail_output: None,
        status: ToolCardStatus::Finished {
            success: true,
            duration: None,
            report: None,
            output_summary: "ok".to_owned(),
            error_code: None,
            advisory: None,
            child: None,
        },
        collapsed: true,
    });
    ws.queue.pending.push_back(QueuedTurn::InlineShell {
        command: "cargo check".to_owned(),
    });
    store.sessions.summaries.push(ws.meta.clone());
    store.sessions.session_states.insert(sid.clone(), ws);
    store.sessions.active_session_id = Some(sid);
    store.ui_view.scene = SceneState::Workspace;
    // Multiline input triggers left-aligned composer mode inside its centered 86-col lane.
    store
        .composer
        .buffer
        .set_text("line one\nline two".to_owned(), false);

    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);
    let (buf, _) = render_to_buffer(140, 34, &store, &mut visual, origin);

    // 140-col viewport: 88-col timeline -> col.x = 26, `You` sits in left gutter (col 22),
    // `▌` sits on col 26, and prose starts on the same row at col 28;
    // 86-col composer -> lane.x = 27, multiline text starts at 28 (shared vertical spine).
    let timeline_body_col = find_row_col(&buf, 1, "aligned prompt");
    let composer_body_col = find_row_col(&buf, 30, "line one");
    assert_eq!(find_row_col(&buf, 1, "You"), Some(22));
    assert_eq!(find_row_col(&buf, 1, "▌"), Some(26));
    assert_eq!(timeline_body_col, Some(28));
    assert_eq!(composer_body_col, Some(28));

    assert!(!buffer_all_text(&buf).contains("0.02s"));

    // Queue pill right-aligns to reading column right edge (col 114).
    let queue_row = 28;
    let queue_text_end =
        u16::try_from(buffer_row_text(&buf, queue_row).trim_end().width()).unwrap_or(0);
    assert_eq!(queue_text_end, 114);

    // Explicit `left` reading alignment still restores left-margin anchoring at col 2.
    store.config.tui_config.ui.reading_alignment = ReadingAlignment::Left;
    store.config.tui_config.ui.max_reading_width = 54;
    let (left_buf, _) = render_to_buffer(140, 34, &store, &mut visual, origin);
    assert_eq!(find_row_col(&left_buf, 1, "▌"), Some(2));
    assert_eq!(find_row_col(&left_buf, 2, "aligned prompt"), Some(4));
    assert_eq!(buffer_row_text(&left_buf, 29), "─".repeat(140));
    assert_eq!(find_row_col(&left_buf, 30, "line one"), Some(4));

    store.ui_view.sidebar.open = true;
    let (with_sidebar, _) = render_to_buffer(140, 34, &store, &mut visual, origin);
    assert_eq!(
        buffer_row_text(&with_sidebar, 29),
        format!("{}{}{}", " ".repeat(35), "─".repeat(54), " ".repeat(51))
    );
}

#[test]
fn parallel_delegations_update_only_their_own_parent_cards()
-> Result<(), Box<dyn std::error::Error>> {
    use vela_protocol::contracts::orchestrator::RunStarted;
    use vela_protocol::{ModelErrorCode, ProfileId};

    let now = Instant::now();
    let handler = StateHandler::new();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    store.config.tui_config.ui.language = UiLanguage::English;
    store.ui_view.scene = SceneState::Workspace;
    let meta = dummy_meta("root", "Parallel", ".").ok_or("metadata")?;
    let sid = meta.session_id.clone();
    let run = RunId::new("parent")?;
    let parent = TraceContext::new()
        .with_session_id(sid.clone())
        .with_run_id(run.clone());
    store.sessions.active_session_id = Some(sid.clone());
    store
        .sessions
        .session_states
        .insert(sid.clone(), SessionState::from_meta(meta));
    let send = |store: &mut AppStore, trace: &TraceContext, kind| {
        let _ = handler.handle_at(
            store,
            StateEvent::CoreEvent(Box::new(VelaEvent {
                trace: trace.clone(),
                kind,
                delivery_class: EventDeliveryClass::default(),
            })),
            now,
        );
    };
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let mut screen =
        |store: &AppStore| buffer_all_text(&render_to_buffer(104, 32, store, &mut visual, now).0);
    send(
        &mut store,
        &parent,
        VelaEventKind::RunStarted(RunStarted {
            session_id: sid.clone(),
            root_session_id: sid.clone(),
            run_id: run.clone(),
            parent_run_id: None,
            parent_tool_call_id: None,
            profile_id: ProfileId::default(),
        }),
    );
    send(
        &mut store,
        &parent,
        VelaEventKind::StepStarted(StepStarted {
            step_index: StepIndex::FIRST,
            max_steps: 12,
        }),
    );
    send(
        &mut store,
        &parent,
        VelaEventKind::ModelToolCallDelta(ModelToolCallDelta {
            index: 0,
            tool_call_id: Some(ToolCallId::new("a")?),
            tool_name: Some("delegate_task".into()),
            arguments_delta: String::new(),
            attempt: 1,
        }),
    );
    assert!(screen(&store).contains("preparing arguments"));
    let start = |id: ToolCallId, tool: &str, summary: &str| {
        VelaEventKind::ToolStarted(ToolStarted {
            tool_call_id: id,
            tool_name: tool.into(),
            risk_level: ToolRiskLevel::ReadOnly,
            args_summary: summary.into(),
            command: None,
            task: None,
        })
    };
    for (id, summary) in [("a", "inspect alpha"), ("b", "inspect beta")] {
        send(
            &mut store,
            &parent,
            start(ToolCallId::new(id)?, "delegate_task", summary),
        );
    }
    let waiting = screen(&store);
    assert!(!waiting.contains("preparing arguments"));
    assert_eq!(waiting.matches("waiting to start").count(), 2);
    let before = store.sessions.session_states[&sid].clone();
    assert!(matches!(
        before.activity,
        SessionActivity::AgentRunning {
            phase: AgentPhase::ToolExecuting,
            ..
        }
    ));
    for id in ["b", "a"] {
        let child = TraceContext::new()
            .with_session_id(SessionId::new(id)?)
            .with_root_session_id(sid.clone())
            .with_run_id(RunId::new(id)?)
            .with_parent_run_id(run.clone());
        send(
            &mut store,
            &child,
            VelaEventKind::RunStarted(RunStarted {
                session_id: SessionId::new(id)?,
                root_session_id: sid.clone(),
                run_id: RunId::new(id)?,
                parent_run_id: Some(run.clone()),
                parent_tool_call_id: Some(ToolCallId::new(id)?),
                profile_id: ProfileId::default(),
            }),
        );
        send(
            &mut store,
            &child,
            VelaEventKind::StepStarted(StepStarted {
                step_index: StepIndex::FIRST,
                max_steps: 5,
            }),
        );
        send(
            &mut store,
            &child,
            VelaEventKind::ModelTextDelta(ModelTextDelta {
                attempt: 1,
                delta: "private child text".into(),
            }),
        );
        if id == "b" {
            // A child tool can have the same call ID as a different parent delegation.
            send(
                &mut store,
                &child,
                start(ToolCallId::new("a")?, "search", "private query"),
            );
        }
    }
    let live = screen(&store);
    assert!(
        live.lines()
            .any(|line| line.contains("inspect alpha") && line.contains("step 1 · writing")),
        "{live}"
    );
    assert!(
        live.lines()
            .any(|line| line.contains("inspect beta") && line.contains("step 1 · search")),
        "{live}"
    );
    assert!(!live.contains("private"));
    let ws = &store.sessions.session_states[&sid];
    assert_eq!(ws.timeline.len(), 2);
    assert_eq!(ws.stream, before.stream);
    assert_eq!(ws.activity, before.activity);
    assert_eq!(ws.usage, before.usage);
    send(
        &mut store,
        &parent,
        VelaEventKind::ToolFinished(ToolFinished {
            tool_call_id: ToolCallId::new("a")?,
            tool_name: "delegate_task".into(),
            success: false,
            report: None,
            output_summary: "sub-agent cancelled (UserRequested)".into(),
            error_code: Some(ModelErrorCode::ToolCancelled),
            advisory: None,
        }),
    );
    let end = screen(&store);
    assert!(end.contains("cancelled"), "{end}");
    assert!(end.contains("step 1 · search"));
    let beta = TraceContext::new()
        .with_session_id(SessionId::new("b")?)
        .with_root_session_id(sid)
        .with_run_id(RunId::new("b")?)
        .with_parent_run_id(run);
    send(
        &mut store,
        &beta,
        VelaEventKind::StepStarted(StepStarted {
            step_index: StepIndex::new(2)?,
            max_steps: 5,
        }),
    );
    let next = screen(&store);
    assert!(next.contains("step 2 · thinking"), "{next}");
    assert!(next.contains("cancelled"));
    Ok(())
}

#[test]
fn web_search_progress_resets_and_archives_once() -> Result<(), Box<dyn std::error::Error>> {
    use vela_protocol::contracts::model::{ModelStreamReset, ModelWebSearch};
    use vela_protocol::{WebSearchAction, WebSearchCall, WebSearchStatus};

    let now = Instant::now();
    let handler = StateHandler::new();
    let meta = dummy_meta("s-web", "Test", ".").ok_or("session metadata")?;
    let sid = meta.session_id.clone();
    let run_id = RunId::new("run-web")?;
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    store.config.tui_config.ui.language = UiLanguage::Chinese;
    store.ui_view.scene = SceneState::Workspace;
    let mut ws = SessionState::from_meta(meta.clone());
    ws.stream = Some(ActiveStreamBuffer::new(run_id.clone()));
    store.sessions.active_session_id = Some(sid.clone());
    store.sessions.session_states.insert(sid.clone(), ws);
    let trace = TraceContext::new()
        .with_session_id(sid)
        .with_run_id(run_id.clone());
    let send = |store: &mut AppStore, kind| {
        let _ = handler.handle_at(
            store,
            StateEvent::CoreEvent(Box::new(VelaEvent {
                trace: trace.clone(),
                kind,
                delivery_class: EventDeliveryClass::default(),
            })),
            now,
        );
    };
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let mut render =
        |store: &AppStore| buffer_all_text(&render_to_buffer(100, 32, store, &mut visual, now).0);
    let search = |attempt, id: &str, status| {
        VelaEventKind::ModelWebSearch(ModelWebSearch {
            attempt,
            call: WebSearchCall {
                id: id.into(),
                action: WebSearchAction::Search(vec![format!("query-{id}")]),
                status,
            },
        })
    };
    let citations = vec![vela_protocol::WebCitation {
        url: "https://example.org/docs".into(),
        title: Some("Docs".into()),
        spans: std::iter::once(0..6).collect(),
    }];
    let sources = |attempt| {
        VelaEventKind::ModelCitations(vela_protocol::contracts::model::ModelCitations {
            attempt,
            citations: citations.clone(),
        })
    };
    send(&mut store, sources(1));
    send(&mut store, search(1, "old", WebSearchStatus::Running));
    let live = render(&store);
    assert!(live.contains("联网搜索 · 进行中"));
    assert!(live.contains("query-old"));
    send(
        &mut store,
        VelaEventKind::ModelStreamReset(ModelStreamReset {
            failed_attempt: 1,
            next_attempt: 2,
            reason: "retry".into(),
        }),
    );
    send(&mut store, search(1, "old", WebSearchStatus::Completed));
    send(&mut store, sources(1));
    assert!(!render(&store).contains("example.org"));
    assert!(!render(&store).contains("query-old"));
    for id in ["one", "two", "three", "four"] {
        send(&mut store, search(2, id, WebSearchStatus::Running));
    }
    send(&mut store, search(2, "three", WebSearchStatus::Failed));
    send(&mut store, search(2, "four", WebSearchStatus::Completed));
    let live = render(&store);
    assert!(live.contains("联网搜索 · 失败"));
    assert!(live.contains("联网搜索 · 已完成"));
    assert_eq!(live.matches("query-four").count(), 1);
    send(
        &mut store,
        VelaEventKind::ModelTextDelta(ModelTextDelta {
            attempt: 2,
            delta: "Answer".into(),
        }),
    );
    send(&mut store, sources(2));
    assert!(render(&store).contains("引用来源"));
    send(
        &mut store,
        VelaEventKind::StepFinished(StepFinished {
            step_index: StepIndex::FIRST,
            has_tool_calls: false,
            usage: TokenUsage::default(),
            status: StepStatus::Complete,
        }),
    );
    let archived = render(&store);
    assert!(archived.contains("未完成"));
    assert!(archived.contains("Answer〔1〕"));
    assert_eq!(archived.matches("https://example.org/docs").count(), 1);
    assert!(!archived.contains("进行中"));
    assert!(!archived.contains("query-one"));
    assert!(
        archived.find("query-four").ok_or("search")? < archived.find("Answer").ok_or("answer")?
    );
    let [
        TimelineItem::WebSearch { id, calls, .. },
        TimelineItem::AssistantTurn { .. },
    ] = store
        .sessions
        .active_session_state()
        .ok_or("workspace")?
        .timeline
        .as_slice()
    else {
        return Err("unexpected timeline".into());
    };
    let mut assistant_message = ConversationMessage::assistant(vec![], vec![]);
    assistant_message.web_searches = calls.clone();
    assistant_message
        .parts
        .push(vela_protocol::ContentPart::Text("Answer".into()));
    assistant_message.citations = citations;
    let id = *id;
    let _ = handler.handle_at(
        &mut store,
        StateEvent::Input(InputEvent::Timeline(TimelineEvent::ToggleCard(id))),
        now,
    );
    assert!(render(&store).contains("query-one"));
    store.config.tui_config.ui.language = UiLanguage::English;
    let _ = handler.handle_at(
        &mut store,
        StateEvent::CoreResponse {
            request_id: "load-web".into(),
            pending: None,
            outcome: Box::new(Ok(VelaReply::SessionLoaded(Box::new(
                VelaSessionSnapshot {
                    session: SessionLoadResult {
                        prompt: None,
                        meta,
                        entries: vec![HistoryEntry {
                            seq: 1,
                            item: HistoryItem::Step(StepRecord {
                                run_id,
                                step_index: StepIndex::FIRST,
                                assistant_message,
                                tool_results: vec![],
                                usage: TokenUsage::default(),
                                status: StepStatus::Complete,
                            }),
                        }],
                        latest_seq: 1,
                        latest_run: None,
                    },
                    active_runs: vec![],
                    pending_approvals: vec![],
                },
            )))),
        },
        now,
    );
    let history = render(&store);
    assert!(history.contains("Web search · Done"));
    assert!(history.contains("Answer〔1〕"));
    assert!(history.contains("Sources"));
    assert_eq!(history.matches("https://example.org/docs").count(), 1);
    assert_eq!(history.matches("query-four").count(), 1);
    Ok(())
}

#[test]
fn completed_run_renders_duration_and_tps_footer_in_both_languages()
-> Result<(), Box<dyn std::error::Error>> {
    use vela_tui::state::{LlmRunStats, RunCompletionMetrics};

    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    store.config.tui_config.ui.language = UiLanguage::Chinese;
    store.ui_view.scene = SceneState::Workspace;
    let meta = dummy_meta("s-metrics-ui", "Metrics", "/repo").ok_or("metadata")?;
    let sid = meta.session_id.clone();
    let run_id = RunId::new("r-metrics-ui")?;
    let mut ws = SessionState::from_meta(meta);
    ws.timeline_mut().push(TimelineItem::AssistantTurn {
        id: TimelineItemId::next(),
        run_id: run_id.clone(),
        step_index: StepIndex::FIRST,
        text: "完成分析。".to_owned(),
        citations: Vec::new(),
        truncated: false,
    });
    ws.timeline_mut().push(TimelineItem::RunMetrics {
        id: TimelineItemId::next(),
        run_id: run_id.clone(),
        metrics: RunCompletionMetrics {
            total_duration_ms: 5_000,
            approval_wait_ms: 0,
            llm: LlmRunStats {
                tps_tokens: 400,
                tps_duration_ms: 4_000,
                ..LlmRunStats::default()
            },
        },
    });
    store.sessions.session_states.insert(sid.clone(), ws);
    store.sessions.active_session_id = Some(sid.clone());

    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);
    let (zh_buf, _) = render_to_buffer(100, 20, &store, &mut visual, origin);
    let zh_text = buffer_all_text(&zh_buf);
    assert!(zh_text.contains("✓ 用时 5.0s · 100.0 tok/s"));
    let metrics_row = (1..zh_buf.area.height)
        .find(|&row| buffer_row_text(&zh_buf, row).contains("✓ 用时 5.0s · 100.0 tok/s"))
        .ok_or("missing right-aligned Chinese metrics row")?;
    // 100-col centered viewport with 88-col reading column -> col.x = 6, right edge = 94.
    assert_eq!(buffer_row_text(&zh_buf, metrics_row).trim_end().width(), 94);
    // Metrics footer must not emit an extra "Vela" speaker tag.
    let vela_labels = (1..zh_buf.area.height)
        .filter(|&row| find_row_col(&zh_buf, row, "Vela").is_some())
        .count();
    assert_eq!(vela_labels, 1);

    store.config.tui_config.ui.language = UiLanguage::English;
    let (en_buf, _) = render_to_buffer(100, 20, &store, &mut visual, origin);
    let en_row = (1..en_buf.area.height)
        .find(|&row| buffer_row_text(&en_buf, row).contains("✓ 5.0s · 100.0 tok/s"))
        .ok_or("missing right-aligned English metrics row")?;
    assert_eq!(buffer_row_text(&en_buf, en_row).trim_end().width(), 94);

    // Left reading alignment (`side_pad = 2` + 88-col reading column) ends at col 90.
    store.config.tui_config.ui.reading_alignment = ReadingAlignment::Left;
    let (left_buf, _) = render_to_buffer(100, 20, &store, &mut visual, origin);
    let left_row = (1..left_buf.area.height)
        .find(|&row| buffer_row_text(&left_buf, row).contains("✓ 5.0s · 100.0 tok/s"))
        .ok_or("missing left-aligned English metrics row")?;
    assert_eq!(buffer_row_text(&left_buf, left_row).trim_end().width(), 90);
    store.config.tui_config.ui.reading_alignment = ReadingAlignment::Center;

    // Without valid TPS samples, render duration only.
    if let Some(ws) = store.sessions.session_states.get_mut(&sid) {
        ws.timeline_mut().pop();
        ws.timeline_mut().push(TimelineItem::RunMetrics {
            id: TimelineItemId::next(),
            run_id,
            metrics: RunCompletionMetrics {
                total_duration_ms: 75_000,
                ..RunCompletionMetrics::default()
            },
        });
    }
    let (dur_only_buf, _) = render_to_buffer(100, 20, &store, &mut visual, origin);
    let dur_only_text = buffer_all_text(&dur_only_buf);
    assert!(dur_only_text.contains("✓ 1m 15s"));
    assert!(!dur_only_text.contains("tok/s"));
    Ok(())
}

#[test]
fn run_metrics_renders_reasoning_stats_and_omits_cache_stats_and_truncates_gracefully()
-> Result<(), Box<dyn std::error::Error>> {
    use vela_tui::state::{LlmRunStats, RunCompletionMetrics};

    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    store.config.tui_config.ui.language = UiLanguage::Chinese;
    store.ui_view.scene = SceneState::Workspace;
    let meta = dummy_meta("sess-usage-metrics", "Usage", "/repo").ok_or("metadata")?;
    let sid = meta.session_id.clone();
    let run_id = RunId::new("run-usage-metrics")?;
    store
        .sessions
        .session_states
        .insert(sid.clone(), SessionState::from_meta(meta));
    store.sessions.active_session_id = Some(sid.clone());

    // Rewrites the trailing footer so one store can serve every scenario below.
    let push_metrics = |store: &mut AppStore, metrics: RunCompletionMetrics| {
        let Some(ws) = store.sessions.session_states.get_mut(&sid) else {
            return;
        };
        ws.timeline_mut().pop();
        ws.timeline_mut().push(TimelineItem::RunMetrics {
            id: TimelineItemId::next(),
            run_id: run_id.clone(),
            metrics,
        });
    };
    push_metrics(
        &mut store,
        RunCompletionMetrics {
            total_duration_ms: 5_000,
            approval_wait_ms: 0,
            llm: LlmRunStats {
                tps_tokens: 400,
                tps_duration_ms: 4_000,
                usage: TokenUsage {
                    input_tokens: 20_000,
                    output_tokens: 2_000,
                    cached_tokens: Some(15_000),
                    cache_write_tokens: Some(4_200),
                    reasoning_tokens: Some(1_200),
                },
                ..LlmRunStats::default()
            },
        },
    );

    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);
    let (zh_buf, _) = render_to_buffer(100, 12, &store, &mut visual, origin);
    let zh_text = buffer_all_text(&zh_buf);
    assert!(zh_text.contains("✓ 用时 5.0s · 100.0 tok/s · 思考 1.2k (60%)"));
    assert!(!zh_text.contains("缓存"));
    store.config.tui_config.ui.language = UiLanguage::English;
    let (en_buf, _) = render_to_buffer(100, 12, &store, &mut visual, origin);
    let en_text = buffer_all_text(&en_buf);
    assert!(en_text.contains("✓ 5.0s · 100.0 tok/s · think 1.2k (60%)"));
    assert!(!en_text.contains("cache"));
    let en_row = (1..en_buf.area.height)
        .find(|&row| buffer_row_text(&en_buf, row).contains("think 1.2k (60%)"))
        .ok_or("missing English metrics row")?;
    // 100-col centered viewport ends its 88-col reading column at col 94.
    assert_eq!(buffer_row_text(&en_buf, en_row).trim_end().width(), 94);

    // 40 cols leave a 32-col budget: duration and tps stay, think drops.
    let (mid_buf, _) = render_to_buffer(40, 12, &store, &mut visual, origin);
    let mid_text = buffer_all_text(&mid_buf);
    assert!(mid_text.contains("✓ 5.0s · 100.0 tok/s"));
    assert!(!mid_text.contains("cache") && !mid_text.contains("think"));

    // 36 cols shrink the budget further; only duration and tps remain.
    let (narrow_buf, _) = render_to_buffer(36, 12, &store, &mut visual, origin);
    let narrow_row = (1..narrow_buf.area.height)
        .find(|&row| buffer_row_text(&narrow_buf, row).contains("✓ 5.0s · 100.0 tok/s"))
        .ok_or("missing narrow metrics row")?;
    let narrow_row_text = buffer_row_text(&narrow_buf, narrow_row);
    assert!(!narrow_row_text.contains("cache") && !narrow_row_text.contains("think"));
    assert!(
        narrow_row_text.trim_end().width() <= 36,
        "narrow metrics row must stay inside the viewport: {narrow_row_text:?}"
    );

    // A zero cache read never renders a cache segment.
    push_metrics(
        &mut store,
        RunCompletionMetrics {
            total_duration_ms: 2_000,
            llm: LlmRunStats {
                usage: TokenUsage {
                    input_tokens: 1_000,
                    output_tokens: 100,
                    cached_tokens: Some(0),
                    ..TokenUsage::default()
                },
                ..LlmRunStats::default()
            },
            ..RunCompletionMetrics::default()
        },
    );
    let (miss_buf, _) = render_to_buffer(100, 12, &store, &mut visual, origin);
    let miss_text = buffer_all_text(&miss_buf);
    assert!(
        miss_text.contains("✓ 2.0s")
            && !miss_text.contains("cache")
            && !miss_text.contains("think")
    );

    // Reasoning tokens without a usable output denominator fall back to a bare count.
    push_metrics(
        &mut store,
        RunCompletionMetrics {
            total_duration_ms: 1_000,
            llm: LlmRunStats {
                usage: TokenUsage {
                    reasoning_tokens: Some(1_200),
                    ..TokenUsage::default()
                },
                ..LlmRunStats::default()
            },
            ..RunCompletionMetrics::default()
        },
    );
    let (bare_buf, _) = render_to_buffer(100, 12, &store, &mut visual, origin);
    let bare_text = buffer_all_text(&bare_buf);
    assert!(bare_text.contains("✓ 1.0s · think 1.2k"));
    assert!(!bare_text.contains("think 1.2k ("));
    Ok(())
}

#[test]
fn run_metrics_renders_cost_formatting_and_truncates_after_cost()
-> Result<(), Box<dyn std::error::Error>> {
    use vela_tui::state::{LlmRunStats, RunCompletionMetrics};

    let origin = Instant::now();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    store.config.tui_config.ui.language = UiLanguage::English;
    store.ui_view.scene = SceneState::Workspace;
    let meta = dummy_meta("sess-cost-metrics", "Cost", "/repo").ok_or("metadata")?;
    let sid = meta.session_id.clone();
    let run_id = RunId::new("run-cost-metrics")?;
    store
        .sessions
        .session_states
        .insert(sid.clone(), SessionState::from_meta(meta));
    store.sessions.active_session_id = Some(sid.clone());
    let mut visual =
        VisualRuntime::with_seed_and_origin(DEFAULT_STARFIELD_SEED, origin, ColorDepth::TrueColor);

    let render_cost = |store: &mut AppStore,
                       visual: &mut VisualRuntime,
                       width: u16,
                       cost_micros: Option<u64>,
                       cost_partial: bool| {
        if let Some(ws) = store.sessions.session_states.get_mut(&sid) {
            ws.timeline_mut().pop();
            ws.timeline_mut().push(TimelineItem::RunMetrics {
                id: TimelineItemId::next(),
                run_id: run_id.clone(),
                metrics: RunCompletionMetrics {
                    total_duration_ms: 5_000,
                    approval_wait_ms: 0,
                    llm: LlmRunStats {
                        tps_tokens: 400,
                        tps_duration_ms: 4_000,
                        cost_micros,
                        cost_partial,
                        usage: TokenUsage {
                            input_tokens: 20_000,
                            output_tokens: 2_000,
                            cached_tokens: Some(15_000),
                            ..TokenUsage::default()
                        },
                        ..LlmRunStats::default()
                    },
                },
            });
        }
        let (buf, _) = render_to_buffer(width, 12, store, visual, origin);
        buffer_all_text(&buf)
    };

    let full = render_cost(&mut store, &mut visual, 100, Some(53_000), false);
    assert!(full.contains("✓ 5.0s · 100.0 tok/s · $0.053"));
    assert!(!full.contains("cache"));

    // 40 cols leave a 36-col budget: cost stays right after tok/s.
    let narrow = render_cost(&mut store, &mut visual, 40, Some(53_000), false);
    assert!(narrow.contains("✓ 5.0s · 100.0 tok/s · $0.053"));
    assert!(!narrow.contains("cache"));

    assert!(render_cost(&mut store, &mut visual, 100, Some(53_000), true).contains("~$0.053"));
    assert!(render_cost(&mut store, &mut visual, 100, Some(42), false).contains("<$0.0001"));
    assert!(render_cost(&mut store, &mut visual, 100, Some(4_200), false).contains("$0.0042"));
    // Threshold rounding stays consistent on both sides of $0.01 and $1.
    assert!(render_cost(&mut store, &mut visual, 100, Some(9_999), false).contains("$0.01"));
    assert!(render_cost(&mut store, &mut visual, 100, Some(999_999), false).contains("$1 "));
    assert!(render_cost(&mut store, &mut visual, 100, Some(1_250_000), false).contains("$1.25"));
    assert!(render_cost(&mut store, &mut visual, 100, Some(0), false).contains("100.0 tok/s · $0"));
    assert!(!render_cost(&mut store, &mut visual, 100, None, false).contains('$'));
    Ok(())
}

#[test]
fn shell_advisory_renders_an_amber_notice_instead_of_a_red_error()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let handler = StateHandler::new();
    let mut store = AppStore::with_tui_config(TuiConfig::default());
    store.config.tui_config.ui.language = UiLanguage::English;
    store.ui_view.scene = SceneState::Workspace;
    let meta = dummy_meta("shell-advisory", "Shell advisory", ".").ok_or("session metadata")?;
    let sid = meta.session_id.clone();
    let run_id = RunId::new("shell-advisory-run")?;
    let call_id = ToolCallId::new("shell-advisory-call")?;
    let trace = TraceContext::new()
        .with_session_id(sid.clone())
        .with_run_id(run_id.clone());
    let mut ws = SessionState::from_meta(meta);
    ws.stream = Some(ActiveStreamBuffer::new(run_id.clone()));
    store.sessions.active_session_id = Some(sid.clone());
    store.sessions.session_states.insert(sid, ws);

    for kind in [
        VelaEventKind::ToolStarted(ToolStarted {
            tool_call_id: call_id.clone(),
            tool_name: "shell".to_owned(),
            risk_level: ToolRiskLevel::Destructive,
            args_summary: "cat src/lib.rs".to_owned(),
            command: Some("cat src/lib.rs".to_owned()),
            task: None,
        }),
        VelaEventKind::ToolFinished(ToolFinished {
            tool_call_id: call_id,
            tool_name: "shell".to_owned(),
            success: true,
            report: None,
            output_summary: "stdout:\npub fn hello() {}\n\n[note: prefer_files]".to_owned(),
            error_code: None,
            advisory: Some(vela_protocol::ToolAdvisory::PreferFiles),
        }),
    ] {
        let _ = handler.handle_at(
            &mut store,
            StateEvent::CoreEvent(Box::new(VelaEvent {
                trace: trace.clone(),
                kind,
                delivery_class: EventDeliveryClass::default(),
            })),
            now,
        );
    }

    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (buf, _) = render_to_buffer(100, 24, &store, &mut visual, now);
    let text = buffer_all_text(&buf);
    assert!(text.contains("notice"), "{text}");
    assert!(!text.contains("error"), "{text}");
    let row = (0..buf.area.height)
        .find(|&row| buffer_row_text(&buf, row).contains("notice"))
        .ok_or("notice row")?;
    let dot = find_row_col(&buf, row, "●").ok_or("status dot")?;
    assert_eq!(
        buf.cell((dot, row)).map(|cell| cell.fg),
        Some(Color::Rgb(240, 172, 92)),
        "an advisory must render amber, not the error red"
    );
    Ok(())
}
