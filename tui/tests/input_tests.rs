//! Black-box integration tests for `vela-tui` input translation and `HitMap` dispatch.

// Key-sequence cases keep the whole input -> routing -> effect chain in one place.
// Only test functions are exempt from the length/complexity thresholds.
#![allow(clippy::too_many_lines, clippy::cognitive_complexity)]

use std::time::{Duration, Instant};

use vela_protocol::SessionId;
use vela_tui::config::InputConfig;
use vela_tui::contracts::{
    ActivityContext, ApprovalContext, ApprovalEvent, CompletionEvent, CompletionKind,
    ComposerEvent, FocusArea, GlobalEvent, HitMap, HitTarget, InputContext, InputEvent,
    OverlayEvent, OverlayKind, QueueEvent, RectArea, SceneMode, SidebarEvent, SystemEvent,
    TimelineEvent, TimelineItemId,
};
use vela_tui::input::{InputTranslator, KeyCode, KeyModifiers, RawInput};
use vela_tui::state::{ActiveOverlay, AppStore, StateEvent, StateHandler};

fn base_ctx(hit_map: &HitMap) -> InputContext<'_> {
    InputContext {
        scene: SceneMode::Workspace,
        sidebar_open: false,
        focus: FocusArea::Composer,
        active_overlay: OverlayKind::None,
        approval: ApprovalContext::None,
        activity: ActivityContext::Idle {
            queue_paused: false,
        },
        completion: None,
        composer_empty: true,
        has_selection: false,
        shell_stdin_active: false,
        hit_map,
    }
}

#[test]
fn ctrl_c_switches_between_quit_and_interrupt_by_busy_state() {
    let hit_map = HitMap::new();
    let (mut translator, diagnostics) = InputTranslator::new(InputConfig::default());
    assert_eq!(diagnostics.len(), 0);

    let idle_ctx = base_ctx(&hit_map);
    let ev = translator.translate(
        RawInput::key_press(KeyCode::Char('c'), KeyModifiers::CTRL),
        &idle_ctx,
    );
    assert_eq!(ev, Some(InputEvent::Global(GlobalEvent::Quit)));

    let mut busy_ctx = base_ctx(&hit_map);
    busy_ctx.activity = ActivityContext::Busy {
        queue_paused: false,
    };
    busy_ctx.active_overlay = OverlayKind::CommandPalette;
    let ev = translator.translate(
        RawInput::key_press(KeyCode::Char('c'), KeyModifiers::CTRL),
        &busy_ctx,
    );
    assert_eq!(ev, Some(InputEvent::Global(GlobalEvent::InterruptTask)));
}

#[test]
fn clear_draft_is_local_to_the_composer_and_can_be_remapped()
-> Result<(), Box<dyn std::error::Error>> {
    let hit_map = HitMap::new();
    let mut ctx = base_ctx(&hit_map);
    let (mut translator, _) = InputTranslator::new(InputConfig::default());
    let ctrl_u = || RawInput::key_press(KeyCode::Char('u'), KeyModifiers::CTRL);
    let clear = Some(InputEvent::Composer(ComposerEvent::Clear));
    assert_eq!(translator.translate(ctrl_u(), &ctx), None);

    ctx.composer_empty = false;
    ctx.activity = ActivityContext::Busy {
        queue_paused: false,
    };
    assert_eq!(translator.translate(ctrl_u(), &ctx), clear);
    assert_eq!(
        translator.translate(
            RawInput::key_repeat(KeyCode::Char('u'), KeyModifiers::CTRL),
            &ctx
        ),
        None
    );
    ctx.focus = FocusArea::Timeline;
    assert_eq!(
        translator.translate(ctrl_u(), &ctx),
        Some(InputEvent::Timeline(TimelineEvent::PageUp))
    );
    ctx.focus = FocusArea::Sidebar;
    assert_eq!(translator.translate(ctrl_u(), &ctx), None);
    ctx.focus = FocusArea::Composer;
    ctx.active_overlay = OverlayKind::Help;
    assert_eq!(
        translator.translate(ctrl_u(), &ctx),
        Some(InputEvent::Overlay(OverlayEvent::PageUp))
    );
    ctx.active_overlay = OverlayKind::None;
    ctx.approval = ApprovalContext::Pending { has_scopes: false };
    assert_eq!(translator.translate(ctrl_u(), &ctx), None);
    ctx.approval = ApprovalContext::None;

    let config = toml::from_str("[keymap.composer]\nclear = ['ctrl+g']")?;
    assert_eq!(translator.apply_config(config).len(), 0);
    assert_eq!(translator.translate(ctrl_u(), &ctx), None);
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('g'), KeyModifiers::CTRL),
            &ctx
        ),
        clear
    );
    Ok(())
}

#[test]
fn composer_paging_respects_scene_and_explicit_bindings() -> Result<(), Box<dyn std::error::Error>>
{
    let hits = HitMap::new();
    let mut ctx = base_ctx(&hits);
    ctx.composer_empty = false;
    let (mut translator, _) = InputTranslator::new(InputConfig::default());
    let page = || RawInput::key_press(KeyCode::PageUp, KeyModifiers::NONE);
    ctx.scene = SceneMode::Welcome;
    assert_eq!(translator.translate(page(), &ctx), None);
    ctx.scene = SceneMode::Workspace;
    let config = toml::from_str("[keymap.composer]\nclear = ['pageup']")?;
    assert_eq!(translator.apply_config(config).len(), 0);
    assert_eq!(
        translator.translate(page(), &ctx),
        Some(InputEvent::Composer(ComposerEvent::Clear))
    );
    let config = toml::from_str("[keymap.timeline]\npage_up = ['ctrl+u']")?;
    assert_eq!(translator.apply_config(config).len(), 0);
    assert_eq!(translator.translate(page(), &ctx), None);
    Ok(())
}

#[test]
fn retired_external_terminal_keys_are_unbound_even_with_legacy_config()
-> Result<(), Box<dyn std::error::Error>> {
    let config = toml::from_str::<InputConfig>(
        r"
[keymap.global]
toggle_external_shell = ['ctrl+\', 'alt+t']
",
    )?;
    let (mut translator, diagnostics) = InputTranslator::new(config);
    assert_eq!(diagnostics.len(), 0);
    let hit_map = HitMap::new();
    let ctx = base_ctx(&hit_map);
    for (key, modifiers) in [('\\', KeyModifiers::CTRL), ('t', KeyModifiers::ALT)] {
        assert_eq!(
            translator.translate(RawInput::key_press(KeyCode::Char(key), modifiers), &ctx),
            None
        );
    }
    Ok(())
}

#[test]
fn overlay_picker_vs_viewer_handles_jk_and_modal_blocking() {
    let hit_map = HitMap::new();
    let (mut translator, _) = InputTranslator::new(InputConfig::default());

    let mut picker_ctx = base_ctx(&hit_map);
    picker_ctx.active_overlay = OverlayKind::CommandPalette;

    // Picker routes `k`/`j` to filter chars, Up/Down to selection, and blocks Ctrl+B.
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('k'), KeyModifiers::NONE),
            &picker_ctx,
        ),
        Some(InputEvent::Overlay(OverlayEvent::FilterChar('k')))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Up, KeyModifiers::NONE),
            &picker_ctx,
        ),
        Some(InputEvent::Overlay(OverlayEvent::SelectPrev))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('b'), KeyModifiers::CTRL),
            &picker_ctx,
        ),
        None
    );

    picker_ctx.active_overlay = OverlayKind::ModelPicker;
    for (key, event) in [
        (KeyCode::Char(' '), OverlayEvent::FilterChar(' ')),
        (KeyCode::Enter, OverlayEvent::Confirm),
        (KeyCode::Esc, OverlayEvent::Close),
        (KeyCode::F(2), OverlayEvent::OpenModelEffort),
        (KeyCode::Left, OverlayEvent::Cursor { left: true }),
        (KeyCode::Right, OverlayEvent::Cursor { left: false }),
    ] {
        assert_eq!(
            translator.translate(RawInput::key_press(key, KeyModifiers::NONE), &picker_ctx),
            Some(InputEvent::Overlay(event))
        );
    }

    let mut help_ctx = base_ctx(&hit_map);
    help_ctx.active_overlay = OverlayKind::Help;

    // Viewer routes `j`/`k` to ScrollLines and swallows unbound chars.
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('j'), KeyModifiers::NONE),
            &help_ctx,
        ),
        Some(InputEvent::Overlay(OverlayEvent::ScrollLines(1)))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('x'), KeyModifiers::NONE),
            &help_ctx,
        ),
        None
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Esc, KeyModifiers::NONE),
            &help_ctx,
        ),
        Some(InputEvent::Overlay(OverlayEvent::Close))
    );
    for kind in [
        OverlayKind::Help,
        OverlayKind::CommandPalette,
        OverlayKind::DetailPreview,
        OverlayKind::ApprovalDetail,
    ] {
        help_ctx.active_overlay = kind;
        assert_eq!(
            translator.translate(
                RawInput::key_press(KeyCode::Left, KeyModifiers::NONE),
                &help_ctx
            ),
            Some(InputEvent::Overlay(OverlayEvent::Close))
        );
    }
}

#[test]
fn approval_lock_blocks_composer_and_respects_scopes_and_esc() {
    let hit_map = HitMap::new();
    let (mut translator, _) = InputTranslator::new(InputConfig::default());

    let mut ctx = base_ctx(&hit_map);
    ctx.activity = ActivityContext::Busy {
        queue_paused: false,
    };
    ctx.approval = ApprovalContext::Pending { has_scopes: false };

    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('y'), KeyModifiers::NONE),
            &ctx,
        ),
        Some(InputEvent::Approval(ApprovalEvent::AllowOnce))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('a'), KeyModifiers::NONE),
            &ctx,
        ),
        None
    );
    assert_eq!(
        translator.translate(RawInput::key_press(KeyCode::Esc, KeyModifiers::NONE), &ctx,),
        Some(InputEvent::Global(GlobalEvent::InterruptTask))
    );
    assert_eq!(translator.translate(RawInput::paste("hello"), &ctx), None);

    ctx.approval = ApprovalContext::Pending { has_scopes: true };
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('a'), KeyModifiers::NONE),
            &ctx,
        ),
        Some(InputEvent::Approval(ApprovalEvent::AllowForSession))
    );

    assert_eq!(
        translator.translate(RawInput::key_press(KeyCode::Left, KeyModifiers::NONE), &ctx),
        Some(InputEvent::Approval(ApprovalEvent::SelectPrev))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Right, KeyModifiers::NONE),
            &ctx
        ),
        Some(InputEvent::Approval(ApprovalEvent::SelectNext))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Enter, KeyModifiers::NONE),
            &ctx,
        ),
        Some(InputEvent::Approval(ApprovalEvent::ConfirmSelected))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('r'), KeyModifiers::NONE),
            &ctx,
        ),
        Some(InputEvent::Approval(ApprovalEvent::BeginDenyNote))
    );

    ctx.approval = ApprovalContext::EditingNote { has_scopes: true };
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('x'), KeyModifiers::NONE),
            &ctx,
        ),
        Some(InputEvent::Approval(ApprovalEvent::NoteChar('x')))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Backspace, KeyModifiers::NONE),
            &ctx,
        ),
        Some(InputEvent::Approval(ApprovalEvent::NoteBackspace))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Enter, KeyModifiers::NONE),
            &ctx,
        ),
        Some(InputEvent::Approval(ApprovalEvent::SubmitDenyNote))
    );
    assert_eq!(
        translator.translate(RawInput::key_press(KeyCode::Esc, KeyModifiers::NONE), &ctx),
        Some(InputEvent::Approval(ApprovalEvent::CancelDenyNote))
    );

    // ApprovalDetail overlay permits direct y/n/a/r decisions and clicking modal approval buttons.
    let mut detail_hit_map = HitMap::new();
    detail_hit_map.push(
        RectArea::new(22, 20, 9, 1),
        HitTarget::ApprovalButton(ApprovalEvent::AllowOnce),
    );
    let mut detail_ctx = base_ctx(&detail_hit_map);
    detail_ctx.activity = ActivityContext::Busy {
        queue_paused: false,
    };
    detail_ctx.approval = ApprovalContext::Pending { has_scopes: true };
    detail_ctx.active_overlay = OverlayKind::ApprovalDetail;
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('y'), KeyModifiers::NONE),
            &detail_ctx,
        ),
        Some(InputEvent::Approval(ApprovalEvent::AllowOnce))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('d'), KeyModifiers::NONE),
            &detail_ctx,
        ),
        Some(InputEvent::Overlay(OverlayEvent::Close))
    );
    assert_eq!(
        translator.translate(RawInput::mouse_left_down(24, 20), &detail_ctx),
        Some(InputEvent::Approval(ApprovalEvent::AllowOnce))
    );
}

#[test]
fn completion_intercepts_nav_and_esc_while_passing_chars_to_composer() {
    let hit_map = HitMap::new();
    let (mut translator, _) = InputTranslator::new(InputConfig::default());

    let mut ctx = base_ctx(&hit_map);
    assert_eq!(
        translator.translate(RawInput::key_press(KeyCode::Tab, KeyModifiers::NONE), &ctx),
        Some(InputEvent::Composer(ComposerEvent::CompleteShell))
    );
    ctx.completion = Some(CompletionKind::Slash);

    assert_eq!(
        translator.translate(RawInput::key_press(KeyCode::Esc, KeyModifiers::NONE), &ctx,),
        Some(InputEvent::Completion(CompletionEvent::Dismiss))
    );
    assert_eq!(
        translator.translate(RawInput::key_press(KeyCode::Tab, KeyModifiers::NONE), &ctx,),
        Some(InputEvent::Completion(CompletionEvent::Accept))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('m'), KeyModifiers::NONE),
            &ctx,
        ),
        Some(InputEvent::Composer(ComposerEvent::InsertChar('m')))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Backspace, KeyModifiers::NONE),
            &ctx,
        ),
        Some(InputEvent::Composer(ComposerEvent::Backspace))
    );

    let mut comp_map = HitMap::new();
    comp_map.push(RectArea::new(10, 16, 40, 6), HitTarget::CompletionPopup);
    comp_map.push(RectArea::new(10, 17, 40, 1), HitTarget::CompletionItem(1));
    let mut comp_ctx = base_ctx(&comp_map);
    for kind in [CompletionKind::File, CompletionKind::Shell] {
        comp_ctx.completion = Some(kind);
        for (key, event) in [
            (KeyCode::Left, ComposerEvent::MoveLeft),
            (KeyCode::Right, ComposerEvent::MoveRight),
        ] {
            assert_eq!(
                translator.translate(RawInput::key_press(key, KeyModifiers::NONE), &comp_ctx),
                Some(InputEvent::Composer(event))
            );
        }
    }
    comp_ctx.completion = Some(CompletionKind::File);
    let t0 = Instant::now();
    assert_eq!(
        translator.translate_at(RawInput::wheel_down(15, 17), &comp_ctx, t0),
        Some(InputEvent::Completion(CompletionEvent::ScrollLines(3)))
    );
    assert_eq!(
        translator.translate_at(RawInput::mouse_left_down(15, 17), &comp_ctx, t0),
        Some(InputEvent::Completion(CompletionEvent::AcceptIndex(1)))
    );
}

#[test]
fn open_file_picker_closes_on_a_press_outside_its_popup() {
    let mut hit_map = HitMap::new();
    hit_map.push(RectArea::new(0, 1, 120, 29), HitTarget::TimelineArea);
    hit_map.push(RectArea::new(30, 10, 60, 4), HitTarget::CompletionPopup);
    hit_map.push(RectArea::new(30, 11, 60, 1), HitTarget::CompletionItem(0));
    hit_map.push(RectArea::new(0, 33, 120, 1), HitTarget::ComposerArea);
    let mut ctx = base_ctx(&hit_map);
    ctx.completion = Some(CompletionKind::OpenFile);
    let (mut translator, _) = InputTranslator::new(InputConfig::default());
    let t0 = Instant::now();

    assert_eq!(
        translator.translate_at(RawInput::mouse_left_down(35, 11), &ctx, t0),
        Some(InputEvent::Completion(CompletionEvent::AcceptIndex(0))),
        "a click on a picker row still opens that file"
    );
    assert_eq!(
        translator.translate_at(RawInput::mouse_left_down(5, 20), &ctx, t0),
        Some(InputEvent::Completion(CompletionEvent::Dismiss)),
        "a click on the timeline closes the picker"
    );
    assert_eq!(
        translator.translate_at(RawInput::mouse_left_down(5, 33), &ctx, t0),
        Some(InputEvent::Completion(CompletionEvent::Dismiss)),
        "a click on the composer closes the picker"
    );

    ctx.completion = Some(CompletionKind::File);
    assert_eq!(
        translator.translate_at(RawInput::mouse_left_down(5, 20), &ctx, t0),
        None,
        "@ completions keep their existing outside-click behaviour"
    );
}

#[test]
fn slash_completion_arrows_dismiss_and_execute() -> Result<(), &'static str> {
    let hit_map = HitMap::new();
    let (mut translator, _) = InputTranslator::new(InputConfig::default());
    let mut store = AppStore::default();
    let handler = StateHandler::new();
    let now = Instant::now();
    let mut press = |store: &mut AppStore, key: KeyCode| -> Result<(), &'static str> {
        let event = translator
            .translate(
                RawInput::key_press(key, KeyModifiers::NONE),
                &store.to_input_context(&hit_map),
            )
            .ok_or("key should produce an input event")?;
        let _ = handler.handle_at(store, StateEvent::Input(event), now);
        Ok(())
    };

    for ch in "/hel".chars() {
        press(&mut store, KeyCode::Char(ch))?;
    }
    assert_eq!(
        store.to_input_context(&hit_map).completion,
        Some(CompletionKind::Slash)
    );
    press(&mut store, KeyCode::Left)?;
    assert!(store.composer.completion.is_none());
    assert_eq!(store.composer.buffer.as_str(), "/hel");
    assert_eq!(store.composer.buffer.cursor_byte(), "/hel".len());

    press(&mut store, KeyCode::Char('p'))?;
    press(&mut store, KeyCode::Right)?;
    assert!(matches!(
        store.ui_view.overlay,
        Some(ActiveOverlay::Help { .. })
    ));
    assert!(store.composer.completion.is_none());
    assert!(store.composer.buffer.is_empty());
    press(&mut store, KeyCode::Left)?;
    assert!(store.ui_view.overlay.is_none());
    Ok(())
}

#[test]
fn queue_paused_only_captures_keys_when_composer_is_empty() {
    let hit_map = HitMap::new();
    let (mut translator, _) = InputTranslator::new(InputConfig::default());

    let mut ctx = base_ctx(&hit_map);
    ctx.activity = ActivityContext::Idle { queue_paused: true };
    ctx.composer_empty = true;

    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Enter, KeyModifiers::NONE),
            &ctx,
        ),
        Some(InputEvent::Queue(QueueEvent::ResumePaused))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('x'), KeyModifiers::NONE),
            &ctx,
        ),
        Some(InputEvent::Queue(QueueEvent::ClearPaused))
    );

    ctx.composer_empty = false;
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Enter, KeyModifiers::NONE),
            &ctx,
        ),
        Some(InputEvent::Composer(ComposerEvent::Submit))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('x'), KeyModifiers::NONE),
            &ctx,
        ),
        Some(InputEvent::Composer(ComposerEvent::InsertChar('x')))
    );
}

#[test]
fn esc_closes_the_open_sidebar_before_cancelling_or_interrupting() {
    let hit_map = HitMap::new();
    let (mut translator, _) = InputTranslator::new(InputConfig::default());
    let esc = || RawInput::key_press(KeyCode::Esc, KeyModifiers::NONE);

    // Focused sidebar: Esc dismisses the panel itself.
    let mut sidebar_ctx = base_ctx(&hit_map);
    sidebar_ctx.focus = FocusArea::Sidebar;
    sidebar_ctx.sidebar_open = true;
    assert_eq!(
        translator.translate(esc(), &sidebar_ctx),
        Some(InputEvent::Sidebar(SidebarEvent::Close))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('z'), KeyModifiers::NONE),
            &sidebar_ctx,
        ),
        None
    );
    // Tab still hands the keyboard back to the composer without closing the sidebar.
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Tab, KeyModifiers::NONE),
            &sidebar_ctx,
        ),
        Some(InputEvent::Sidebar(SidebarEvent::FocusComposer))
    );

    // Sidebar visible but the composer holds focus: Esc still closes the sidebar first.
    let mut open_sidebar_ctx = base_ctx(&hit_map);
    open_sidebar_ctx.sidebar_open = true;
    open_sidebar_ctx.activity = ActivityContext::Busy {
        queue_paused: false,
    };
    assert_eq!(
        translator.translate(esc(), &open_sidebar_ctx),
        Some(InputEvent::Sidebar(SidebarEvent::Close))
    );
    // With the sidebar closed, the next Esc falls through to the cancel/interrupt path.
    let composer_ctx = base_ctx(&hit_map);
    assert_eq!(
        translator.translate(esc(), &composer_ctx),
        Some(InputEvent::Global(GlobalEvent::CancelOrDismiss))
    );

    // Pending approval also dismisses the sidebar before interrupting the run.
    let mut approval_ctx = base_ctx(&hit_map);
    approval_ctx.approval = ApprovalContext::Pending { has_scopes: false };
    approval_ctx.sidebar_open = true;
    assert_eq!(
        translator.translate(esc(), &approval_ctx),
        Some(InputEvent::Sidebar(SidebarEvent::Close))
    );
    approval_ctx.sidebar_open = false;
    assert_eq!(
        translator.translate(esc(), &approval_ctx),
        Some(InputEvent::Global(GlobalEvent::InterruptTask))
    );
}

#[test]
fn system_resize_and_sanitized_paste_and_release_filtering() {
    let hit_map = HitMap::new();
    let (mut translator, _) = InputTranslator::new(InputConfig::default());
    let ctx = base_ctx(&hit_map);

    assert_eq!(
        translator.translate(RawInput::resize(120, 40), &ctx),
        Some(InputEvent::System(SystemEvent::Resize {
            cols: 120,
            rows: 40,
        }))
    );
    assert_eq!(
        translator.translate(RawInput::paste("a\r\nb\x00"), &ctx),
        Some(InputEvent::Composer(ComposerEvent::Paste(
            "a\nb".to_owned()
        )))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_release(KeyCode::Char('a'), KeyModifiers::NONE),
            &ctx,
        ),
        None
    );
}

#[test]
fn sidebar_n_starts_a_new_session_and_swallows_repeat() {
    let hit_map = HitMap::new();
    let (mut translator, _) = InputTranslator::new(InputConfig::default());

    let mut sidebar_ctx = base_ctx(&hit_map);
    sidebar_ctx.focus = FocusArea::Sidebar;

    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('n'), KeyModifiers::NONE),
            &sidebar_ctx,
        ),
        Some(InputEvent::Sidebar(SidebarEvent::NewSession))
    );
    // Holding `n` must not spawn one session per repeat event.
    assert_eq!(
        translator.translate(
            RawInput::key_repeat(KeyCode::Char('n'), KeyModifiers::NONE),
            &sidebar_ctx,
        ),
        None
    );
    // Neighbouring sidebar keys keep their own bindings.
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('r'), KeyModifiers::NONE),
            &sidebar_ctx,
        ),
        Some(InputEvent::Sidebar(SidebarEvent::RestoreSelected))
    );

    // Outside the sidebar, `n` still types text and still denies an approval.
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('n'), KeyModifiers::NONE),
            &base_ctx(&hit_map),
        ),
        Some(InputEvent::Composer(ComposerEvent::InsertChar('n')))
    );

    let mut approval_ctx = base_ctx(&hit_map);
    approval_ctx.approval = ApprovalContext::Pending { has_scopes: false };
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Char('n'), KeyModifiers::NONE),
            &approval_ctx,
        ),
        Some(InputEvent::Approval(ApprovalEvent::Deny))
    );
}

#[test]
fn sidebar_left_closes_and_right_opens_the_highlighted_session() {
    let hit_map = HitMap::new();
    let (mut translator, _) = InputTranslator::new(InputConfig::default());

    let mut sidebar_ctx = base_ctx(&hit_map);
    sidebar_ctx.focus = FocusArea::Sidebar;

    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Left, KeyModifiers::NONE),
            &sidebar_ctx,
        ),
        Some(InputEvent::Sidebar(SidebarEvent::Close))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Right, KeyModifiers::NONE),
            &sidebar_ctx,
        ),
        Some(InputEvent::Sidebar(SidebarEvent::OpenSelected))
    );

    // Arrow keys keep their composer meaning once the sidebar no longer holds focus.
    let composer_ctx = base_ctx(&hit_map);
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Left, KeyModifiers::NONE),
            &composer_ctx,
        ),
        Some(InputEvent::Composer(ComposerEvent::MoveLeft))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_press(KeyCode::Right, KeyModifiers::NONE),
            &composer_ctx,
        ),
        Some(InputEvent::Composer(ComposerEvent::MoveRight))
    );
}

#[test]
fn mouse_hit_map_handles_wheel_backdrop_single_double_click_and_suspend_reset() {
    let mut hit_map = HitMap::new();
    let card_id = TimelineItemId::new(42);
    let Ok(session_id) = SessionId::new("sess-1") else {
        assert!(SessionId::new("sess-1").is_ok());
        return;
    };

    hit_map.push(RectArea::new(0, 0, 20, 20), HitTarget::SidebarArea);
    hit_map.push(
        RectArea::new(1, 2, 18, 1),
        HitTarget::SidebarSession(session_id.clone()),
    );
    hit_map.push(RectArea::new(21, 0, 60, 18), HitTarget::TimelineArea);
    hit_map.push(
        RectArea::new(22, 4, 50, 2),
        HitTarget::TimelineCard(card_id),
    );
    hit_map.push(RectArea::new(21, 19, 60, 3), HitTarget::ComposerArea);

    let (mut translator, _) = InputTranslator::new(InputConfig::default());
    let ctx = base_ctx(&hit_map);
    let t0 = Instant::now();

    // Wheel scrolls whichever region the cursor hovers over without changing focus.
    assert_eq!(
        translator.translate_at(RawInput::wheel_up(5, 10), &ctx, t0),
        Some(InputEvent::Sidebar(SidebarEvent::ScrollLines(-3)))
    );
    assert_eq!(
        translator.translate_at(RawInput::wheel_down(30, 10), &ctx, t0),
        Some(InputEvent::Timeline(TimelineEvent::ScrollLines(3)))
    );
    assert_eq!(
        translator.translate_at(RawInput::wheel_up(30, 20), &ctx, t0),
        Some(InputEvent::Composer(ComposerEvent::ScrollLines(-3)))
    );

    // Clicking sidebar session selects by ID.
    assert_eq!(
        translator.translate_at(RawInput::mouse_left_down(5, 2), &ctx, t0),
        Some(InputEvent::Sidebar(SidebarEvent::SelectById(session_id)))
    );

    // Single click toggles card; fast second click does not open card detail popup.
    assert_eq!(
        translator.translate_at(
            RawInput::mouse_left_down(25, 4),
            &ctx,
            t0 + Duration::from_millis(500),
        ),
        Some(InputEvent::Timeline(TimelineEvent::ToggleCard(card_id)))
    );
    assert_eq!(
        translator.translate_at(
            RawInput::mouse_left_down(25, 4),
            &ctx,
            t0 + Duration::from_millis(650),
        ),
        None
    );

    // Suspending clears double-click history so an immediate click becomes Single again.
    translator.reset_transient_state();
    assert_eq!(
        translator.translate_at(
            RawInput::mouse_left_down(25, 4),
            &ctx,
            t0 + Duration::from_millis(700),
        ),
        Some(InputEvent::Timeline(TimelineEvent::ToggleCard(card_id)))
    );

    // Modal backdrop click closes active overlay.
    let mut overlay_map = HitMap::new();
    overlay_map.push(RectArea::new(0, 0, 80, 24), HitTarget::ModalBackdrop);
    overlay_map.push(RectArea::new(20, 5, 40, 12), HitTarget::OverlayBody);

    let mut overlay_ctx = base_ctx(&overlay_map);
    overlay_ctx.active_overlay = OverlayKind::DetailPreview;
    assert_eq!(
        translator.translate_at(
            RawInput::mouse_left_down(2, 2),
            &overlay_ctx,
            t0 + Duration::from_millis(1200),
        ),
        Some(InputEvent::Overlay(OverlayEvent::Close))
    );
    assert_eq!(
        translator.translate_at(
            RawInput::wheel_down(30, 8),
            &overlay_ctx,
            t0 + Duration::from_millis(1250),
        ),
        Some(InputEvent::Overlay(OverlayEvent::ScrollLines(3)))
    );
}

#[test]
fn ctrl_v_only_reads_the_clipboard_in_the_composer() {
    let hit_map = HitMap::new();
    let mut ctx = base_ctx(&hit_map);
    let (mut translator, _) = InputTranslator::new(InputConfig::default());
    let paste = || RawInput::key_press(KeyCode::Char('v'), KeyModifiers::CTRL);
    let alt_paste = || RawInput::key_press(KeyCode::Char('v'), KeyModifiers::ALT);
    let expected = Some(InputEvent::Composer(ComposerEvent::PasteClipboard));
    assert_eq!(translator.translate(paste(), &ctx), expected);
    assert_eq!(
        translator.translate(alt_paste(), &ctx),
        cfg!(windows).then_some(InputEvent::Composer(ComposerEvent::PasteClipboard))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_repeat(KeyCode::Char('v'), KeyModifiers::CTRL),
            &ctx
        ),
        None
    );
    ctx.shell_stdin_active = true;
    assert_eq!(translator.translate(paste(), &ctx), None);
    ctx.shell_stdin_active = false;
    ctx.active_overlay = OverlayKind::CommandPalette;
    assert_eq!(translator.translate(paste(), &ctx), None);
    ctx.active_overlay = OverlayKind::None;
    ctx.focus = FocusArea::Timeline;
    assert_eq!(translator.translate(paste(), &ctx), None);
    ctx.focus = FocusArea::Composer;
    let mut cfg = InputConfig::default();
    cfg.keymap.composer.paste = Some(vec!["alt+v".into()]);
    translator.apply_config(cfg);
    assert_eq!(translator.translate(paste(), &ctx), None);
    assert_eq!(translator.translate(alt_paste(), &ctx), expected);
}

#[test]
fn ctrl_a_routes_to_select_all_only_in_model_manager() {
    let hit_map = HitMap::new();
    let mut ctx = base_ctx(&hit_map);
    let (mut translator, _) = InputTranslator::new(InputConfig::default());
    let ctrl_a = || RawInput::key_press(KeyCode::Char('a'), KeyModifiers::CTRL);
    ctx.active_overlay = OverlayKind::ModelManager;
    assert_eq!(
        translator.translate(ctrl_a(), &ctx),
        Some(InputEvent::Overlay(OverlayEvent::SelectAll))
    );
    assert_eq!(
        translator.translate(
            RawInput::key_repeat(KeyCode::Char('a'), KeyModifiers::CTRL),
            &ctx
        ),
        None
    );
    ctx.active_overlay = OverlayKind::ModelPicker;
    assert_eq!(translator.translate(ctrl_a(), &ctx), None);
}

#[test]
fn ctrl_l_requests_redraw_across_contexts_and_ignores_repeats() {
    let hit_map = HitMap::new();
    let (mut translator, _) = InputTranslator::new(InputConfig::default());
    let ctrl_l = || RawInput::key_press(KeyCode::Char('l'), KeyModifiers::CTRL);
    let ctrl_l_repeat = || RawInput::key_repeat(KeyCode::Char('l'), KeyModifiers::CTRL);

    let mut ctx = base_ctx(&hit_map);
    assert_eq!(
        translator.translate(ctrl_l(), &ctx),
        Some(InputEvent::Global(GlobalEvent::RedrawScreen))
    );
    assert_eq!(translator.translate(ctrl_l_repeat(), &ctx), None);

    ctx.active_overlay = OverlayKind::ModelManager;
    assert_eq!(
        translator.translate(ctrl_l(), &ctx),
        Some(InputEvent::Global(GlobalEvent::RedrawScreen))
    );
    assert_eq!(translator.translate(ctrl_l_repeat(), &ctx), None);

    ctx.active_overlay = OverlayKind::None;
    ctx.approval = ApprovalContext::EditingNote { has_scopes: true };
    assert_eq!(
        translator.translate(ctrl_l(), &ctx),
        Some(InputEvent::Global(GlobalEvent::RedrawScreen))
    );
}
