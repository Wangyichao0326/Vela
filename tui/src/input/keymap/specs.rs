//! Per-scope action binding specifications mapping config overrides to defaults.

use crate::config::KeymapConfig;

use super::compiler::{ActionSpec, CompiledScope, KeymapDiagnostic, compile_scope};
use super::defaults::{
    ApprovalAction, CompletionAction, ComposerAction, DEFAULT_APPROVAL_ALLOW_FOR_SESSION,
    DEFAULT_APPROVAL_ALLOW_ONCE, DEFAULT_APPROVAL_CONFIRM, DEFAULT_APPROVAL_DENY,
    DEFAULT_APPROVAL_DENY_WITH_NOTE, DEFAULT_APPROVAL_INSPECT_DETAIL, DEFAULT_APPROVAL_SELECT_NEXT,
    DEFAULT_APPROVAL_SELECT_PREV, DEFAULT_COMPLETION_ACCEPT, DEFAULT_COMPLETION_DISMISS,
    DEFAULT_COMPLETION_SELECT_NEXT, DEFAULT_COMPLETION_SELECT_PREV, DEFAULT_COMPOSER_CLEAR,
    DEFAULT_COMPOSER_DELETE_WORD_BACK, DEFAULT_COMPOSER_MOVE_LINE_END,
    DEFAULT_COMPOSER_MOVE_LINE_START, DEFAULT_COMPOSER_MOVE_WORD_LEFT,
    DEFAULT_COMPOSER_MOVE_WORD_RIGHT, DEFAULT_COMPOSER_NEWLINE, DEFAULT_COMPOSER_PASTE,
    DEFAULT_COMPOSER_SUBMIT, DEFAULT_GLOBAL_CANCEL_OR_DISMISS, DEFAULT_GLOBAL_CYCLE_POLICY_MODE,
    DEFAULT_GLOBAL_INTERRUPT_OR_QUIT, DEFAULT_GLOBAL_OPEN_COMMAND_PALETTE,
    DEFAULT_GLOBAL_REDRAW_SCREEN, DEFAULT_GLOBAL_TOGGLE_SIDEBAR, DEFAULT_OVERLAY_CLOSE,
    DEFAULT_OVERLAY_CONFIRM, DEFAULT_OVERLAY_PAGE_DOWN, DEFAULT_OVERLAY_PAGE_UP,
    DEFAULT_OVERLAY_SCROLL_DOWN, DEFAULT_OVERLAY_SCROLL_UP, DEFAULT_OVERLAY_SELECT_NEXT,
    DEFAULT_OVERLAY_SELECT_PREV, DEFAULT_QUEUE_CLEAR, DEFAULT_QUEUE_RESUME, DEFAULT_SIDEBAR_CLOSE,
    DEFAULT_SIDEBAR_DELETE_SELECTED, DEFAULT_SIDEBAR_EMPTY_TRASH, DEFAULT_SIDEBAR_FOCUS_COMPOSER,
    DEFAULT_SIDEBAR_NEW_SESSION, DEFAULT_SIDEBAR_OPEN_SESSION, DEFAULT_SIDEBAR_RESTORE_SELECTED,
    DEFAULT_SIDEBAR_SELECT_NEXT, DEFAULT_SIDEBAR_SELECT_PREV, DEFAULT_SIDEBAR_TOGGLE_TAB,
    DEFAULT_TIMELINE_FOCUS_COMPOSER, DEFAULT_TIMELINE_PAGE_DOWN, DEFAULT_TIMELINE_PAGE_UP,
    DEFAULT_TIMELINE_SCROLL_DOWN, DEFAULT_TIMELINE_SCROLL_UP, DEFAULT_TIMELINE_TOGGLE_OR_INSPECT,
    GlobalAction, KeymapScope, OverlayCommonAction, OverlayPickerAction, OverlayViewerAction,
    QueuePausedAction, SidebarAction, TimelineAction,
};

fn spec<'a, A>(
    name: &'static str,
    action: A,
    defaults: &'a [&'a str],
    overrides: Option<&'a [String]>,
) -> ActionSpec<'a, A> {
    ActionSpec {
        name,
        action,
        defaults,
        overrides,
        require_non_empty: false,
    }
}

pub(crate) fn compile_global(
    config: &KeymapConfig,
    diagnostics: &mut Vec<KeymapDiagnostic>,
) -> CompiledScope<GlobalAction> {
    let g = &config.global;
    let specs = [
        ActionSpec {
            name: "interrupt_or_quit",
            action: GlobalAction::InterruptOrQuit,
            defaults: DEFAULT_GLOBAL_INTERRUPT_OR_QUIT,
            overrides: g.interrupt_or_quit.as_deref(),
            require_non_empty: true,
        },
        spec(
            "cancel_or_dismiss",
            GlobalAction::CancelOrDismiss,
            DEFAULT_GLOBAL_CANCEL_OR_DISMISS,
            g.cancel_or_dismiss.as_deref(),
        ),
        spec(
            "toggle_sidebar",
            GlobalAction::ToggleSidebar,
            DEFAULT_GLOBAL_TOGGLE_SIDEBAR,
            g.toggle_sidebar.as_deref(),
        ),
        spec(
            "open_command_palette",
            GlobalAction::OpenCommandPalette,
            DEFAULT_GLOBAL_OPEN_COMMAND_PALETTE,
            g.open_command_palette.as_deref(),
        ),
        spec(
            "cycle_policy_mode",
            GlobalAction::CyclePolicyMode,
            DEFAULT_GLOBAL_CYCLE_POLICY_MODE,
            g.cycle_policy_mode.as_deref(),
        ),
        spec(
            "redraw_screen",
            GlobalAction::RedrawScreen,
            DEFAULT_GLOBAL_REDRAW_SCREEN,
            g.redraw_screen.as_deref(),
        ),
    ];
    compile_scope(KeymapScope::Global, &specs, true, diagnostics)
}

pub(crate) fn compile_composer(
    config: &KeymapConfig,
    diagnostics: &mut Vec<KeymapDiagnostic>,
) -> CompiledScope<ComposerAction> {
    let c = &config.composer;
    let specs = [
        // Existing custom bindings must win over the new default on conflict.
        spec(
            "clear",
            ComposerAction::Clear,
            DEFAULT_COMPOSER_CLEAR,
            c.clear.as_deref(),
        ),
        spec(
            "submit",
            ComposerAction::Submit,
            DEFAULT_COMPOSER_SUBMIT,
            c.submit.as_deref(),
        ),
        spec(
            "newline",
            ComposerAction::Newline,
            DEFAULT_COMPOSER_NEWLINE,
            c.newline.as_deref(),
        ),
        spec(
            "delete_word_back",
            ComposerAction::DeleteWordBack,
            DEFAULT_COMPOSER_DELETE_WORD_BACK,
            c.delete_word_back.as_deref(),
        ),
        spec(
            "move_word_left",
            ComposerAction::MoveWordLeft,
            DEFAULT_COMPOSER_MOVE_WORD_LEFT,
            c.move_word_left.as_deref(),
        ),
        spec(
            "move_word_right",
            ComposerAction::MoveWordRight,
            DEFAULT_COMPOSER_MOVE_WORD_RIGHT,
            c.move_word_right.as_deref(),
        ),
        spec(
            "move_line_start",
            ComposerAction::MoveLineStart,
            DEFAULT_COMPOSER_MOVE_LINE_START,
            c.move_line_start.as_deref(),
        ),
        spec(
            "move_line_end",
            ComposerAction::MoveLineEnd,
            DEFAULT_COMPOSER_MOVE_LINE_END,
            c.move_line_end.as_deref(),
        ),
        spec(
            "paste",
            ComposerAction::Paste,
            DEFAULT_COMPOSER_PASTE,
            c.paste.as_deref(),
        ),
    ];
    compile_scope(KeymapScope::Composer, &specs, false, diagnostics)
}

pub(crate) fn compile_completion(
    config: &KeymapConfig,
    diagnostics: &mut Vec<KeymapDiagnostic>,
) -> CompiledScope<CompletionAction> {
    let c = &config.completion;
    let specs = [
        spec(
            "select_prev",
            CompletionAction::SelectPrev,
            DEFAULT_COMPLETION_SELECT_PREV,
            c.select_prev.as_deref(),
        ),
        spec(
            "select_next",
            CompletionAction::SelectNext,
            DEFAULT_COMPLETION_SELECT_NEXT,
            c.select_next.as_deref(),
        ),
        spec(
            "accept",
            CompletionAction::Accept,
            DEFAULT_COMPLETION_ACCEPT,
            c.accept.as_deref(),
        ),
        spec(
            "dismiss",
            CompletionAction::Dismiss,
            DEFAULT_COMPLETION_DISMISS,
            c.dismiss.as_deref(),
        ),
    ];
    compile_scope(KeymapScope::Completion, &specs, false, diagnostics)
}

pub(crate) fn compile_approval(
    config: &KeymapConfig,
    diagnostics: &mut Vec<KeymapDiagnostic>,
) -> CompiledScope<ApprovalAction> {
    let a = &config.approval;
    let specs = [
        spec(
            "allow_once",
            ApprovalAction::AllowOnce,
            DEFAULT_APPROVAL_ALLOW_ONCE,
            a.allow_once.as_deref(),
        ),
        spec(
            "deny",
            ApprovalAction::Deny,
            DEFAULT_APPROVAL_DENY,
            a.deny.as_deref(),
        ),
        spec(
            "allow_for_session",
            ApprovalAction::AllowForSession,
            DEFAULT_APPROVAL_ALLOW_FOR_SESSION,
            a.allow_for_session.as_deref(),
        ),
        spec(
            "deny_with_note",
            ApprovalAction::DenyWithNote,
            DEFAULT_APPROVAL_DENY_WITH_NOTE,
            a.deny_with_note.as_deref(),
        ),
        spec(
            "inspect_detail",
            ApprovalAction::InspectDetail,
            DEFAULT_APPROVAL_INSPECT_DETAIL,
            a.inspect_detail.as_deref(),
        ),
        spec(
            "select_prev",
            ApprovalAction::SelectPrev,
            DEFAULT_APPROVAL_SELECT_PREV,
            a.select_prev.as_deref(),
        ),
        spec(
            "select_next",
            ApprovalAction::SelectNext,
            DEFAULT_APPROVAL_SELECT_NEXT,
            a.select_next.as_deref(),
        ),
        spec(
            "confirm",
            ApprovalAction::Confirm,
            DEFAULT_APPROVAL_CONFIRM,
            a.confirm.as_deref(),
        ),
    ];
    compile_scope(KeymapScope::Approval, &specs, false, diagnostics)
}

pub(crate) fn compile_queue_paused(
    config: &KeymapConfig,
    diagnostics: &mut Vec<KeymapDiagnostic>,
) -> CompiledScope<QueuePausedAction> {
    let q = &config.queue_paused;
    let specs = [
        spec(
            "resume",
            QueuePausedAction::Resume,
            DEFAULT_QUEUE_RESUME,
            q.resume.as_deref(),
        ),
        spec(
            "clear",
            QueuePausedAction::Clear,
            DEFAULT_QUEUE_CLEAR,
            q.clear.as_deref(),
        ),
    ];
    compile_scope(KeymapScope::QueuePaused, &specs, false, diagnostics)
}

pub(crate) fn compile_overlay_common(
    config: &KeymapConfig,
    diagnostics: &mut Vec<KeymapDiagnostic>,
) -> CompiledScope<OverlayCommonAction> {
    let o = &config.overlay;
    let specs = [
        spec(
            "close",
            OverlayCommonAction::Close,
            DEFAULT_OVERLAY_CLOSE,
            o.close.as_deref(),
        ),
        spec(
            "page_up",
            OverlayCommonAction::PageUp,
            DEFAULT_OVERLAY_PAGE_UP,
            o.page_up.as_deref(),
        ),
        spec(
            "page_down",
            OverlayCommonAction::PageDown,
            DEFAULT_OVERLAY_PAGE_DOWN,
            o.page_down.as_deref(),
        ),
        spec(
            "confirm",
            OverlayCommonAction::Confirm,
            DEFAULT_OVERLAY_CONFIRM,
            o.confirm.as_deref(),
        ),
    ];
    compile_scope(KeymapScope::Overlay, &specs, false, diagnostics)
}

pub(crate) fn compile_overlay_picker(
    config: &KeymapConfig,
    diagnostics: &mut Vec<KeymapDiagnostic>,
) -> CompiledScope<OverlayPickerAction> {
    let o = &config.overlay;
    let specs = [
        spec(
            "select_prev",
            OverlayPickerAction::SelectPrev,
            DEFAULT_OVERLAY_SELECT_PREV,
            o.select_prev.as_deref(),
        ),
        spec(
            "select_next",
            OverlayPickerAction::SelectNext,
            DEFAULT_OVERLAY_SELECT_NEXT,
            o.select_next.as_deref(),
        ),
    ];
    compile_scope(KeymapScope::Overlay, &specs, false, diagnostics)
}

pub(crate) fn compile_overlay_viewer(
    config: &KeymapConfig,
    diagnostics: &mut Vec<KeymapDiagnostic>,
) -> CompiledScope<OverlayViewerAction> {
    let o = &config.overlay;
    let specs = [
        spec(
            "scroll_up",
            OverlayViewerAction::ScrollUp,
            DEFAULT_OVERLAY_SCROLL_UP,
            o.scroll_up.as_deref(),
        ),
        spec(
            "scroll_down",
            OverlayViewerAction::ScrollDown,
            DEFAULT_OVERLAY_SCROLL_DOWN,
            o.scroll_down.as_deref(),
        ),
    ];
    compile_scope(KeymapScope::Overlay, &specs, false, diagnostics)
}

pub(crate) fn compile_sidebar(
    config: &KeymapConfig,
    diagnostics: &mut Vec<KeymapDiagnostic>,
) -> CompiledScope<SidebarAction> {
    let s = &config.sidebar;
    let specs = [
        spec(
            "select_prev",
            SidebarAction::SelectPrev,
            DEFAULT_SIDEBAR_SELECT_PREV,
            s.select_prev.as_deref(),
        ),
        spec(
            "select_next",
            SidebarAction::SelectNext,
            DEFAULT_SIDEBAR_SELECT_NEXT,
            s.select_next.as_deref(),
        ),
        spec(
            "open_session",
            SidebarAction::OpenSession,
            DEFAULT_SIDEBAR_OPEN_SESSION,
            s.open_session.as_deref(),
        ),
        spec(
            "close",
            SidebarAction::Close,
            DEFAULT_SIDEBAR_CLOSE,
            s.close.as_deref(),
        ),
        spec(
            "focus_composer",
            SidebarAction::FocusComposer,
            DEFAULT_SIDEBAR_FOCUS_COMPOSER,
            s.focus_composer.as_deref(),
        ),
        spec(
            "toggle_tab",
            SidebarAction::ToggleTab,
            DEFAULT_SIDEBAR_TOGGLE_TAB,
            s.toggle_tab.as_deref(),
        ),
        spec(
            "empty_trash",
            SidebarAction::EmptyTrash,
            DEFAULT_SIDEBAR_EMPTY_TRASH,
            s.empty_trash.as_deref(),
        ),
        spec(
            "delete_selected",
            SidebarAction::DeleteSelected,
            DEFAULT_SIDEBAR_DELETE_SELECTED,
            s.delete_selected.as_deref(),
        ),
        spec(
            "restore_selected",
            SidebarAction::RestoreSelected,
            DEFAULT_SIDEBAR_RESTORE_SELECTED,
            s.restore_selected.as_deref(),
        ),
        spec(
            "new_session",
            SidebarAction::NewSession,
            DEFAULT_SIDEBAR_NEW_SESSION,
            s.new_session.as_deref(),
        ),
    ];
    compile_scope(KeymapScope::Sidebar, &specs, false, diagnostics)
}

pub(crate) fn compile_timeline(
    config: &KeymapConfig,
    diagnostics: &mut Vec<KeymapDiagnostic>,
) -> CompiledScope<TimelineAction> {
    let t = &config.timeline;
    let specs = [
        spec(
            "scroll_up",
            TimelineAction::ScrollUp,
            DEFAULT_TIMELINE_SCROLL_UP,
            t.scroll_up.as_deref(),
        ),
        spec(
            "scroll_down",
            TimelineAction::ScrollDown,
            DEFAULT_TIMELINE_SCROLL_DOWN,
            t.scroll_down.as_deref(),
        ),
        spec(
            "page_up",
            TimelineAction::PageUp,
            DEFAULT_TIMELINE_PAGE_UP,
            t.page_up.as_deref(),
        ),
        spec(
            "page_down",
            TimelineAction::PageDown,
            DEFAULT_TIMELINE_PAGE_DOWN,
            t.page_down.as_deref(),
        ),
        spec(
            "toggle_or_inspect",
            TimelineAction::ToggleOrInspect,
            DEFAULT_TIMELINE_TOGGLE_OR_INSPECT,
            t.toggle_or_inspect.as_deref(),
        ),
        spec(
            "focus_composer",
            TimelineAction::FocusComposer,
            DEFAULT_TIMELINE_FOCUS_COMPOSER,
            t.focus_composer.as_deref(),
        ),
    ];
    compile_scope(KeymapScope::Timeline, &specs, false, diagnostics)
}
