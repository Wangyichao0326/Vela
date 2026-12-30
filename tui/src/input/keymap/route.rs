//! Strict priority-ordered key routing across all input scopes.

use crate::contracts::{
    ApprovalEvent, CompletionEvent, CompletionKind, ComposerEvent, FocusArea, GlobalEvent,
    InputContext, InputEvent, OverlayEvent, OverlayKind, QueueEvent, SceneMode, SidebarEvent,
    TimelineEvent,
};
use crate::input::normalize::NormalizedKey;

use super::chord::{KeyCode, KeyModifiers};
use super::compiler::CompiledKeymap;
use super::defaults::{
    ApprovalAction, CompletionAction, ComposerAction, GlobalAction, OverlayCommonAction,
    OverlayPickerAction, OverlayViewerAction, QueuePausedAction, SidebarAction, TimelineAction,
};

enum LayerResult {
    Matched(InputEvent),
    Swallow,
    PassThrough,
}

/// Routes a normalized keyboard event according to the priority stack.
#[must_use]
pub(crate) fn route_key(
    compiled: &CompiledKeymap,
    key: NormalizedKey,
    ctx: &InputContext<'_>,
) -> Option<InputEvent> {
    // Holding the copy/dismiss key must not interrupt a run after the selection clears.
    if key.is_repeat
        && matches!(
            (key.code, key.modifiers),
            (KeyCode::Char('c'), KeyModifiers::CTRL) | (KeyCode::Esc, KeyModifiers::NONE)
        )
    {
        return None;
    }
    if key.is_repeat && compiled.global.lookup(key) == Some(GlobalAction::RedrawScreen) {
        return None;
    }
    if ctx.has_selection && !ctx.active_overlay.is_active() && !ctx.is_approval_pending() {
        use crate::contracts::selection::SelectionEvent;
        match (key.code, key.modifiers) {
            (KeyCode::Char('c'), KeyModifiers::CTRL) => {
                return Some(InputEvent::Selection(SelectionEvent::Copy));
            }
            (KeyCode::Esc, KeyModifiers::NONE) => {
                return Some(InputEvent::Selection(SelectionEvent::Clear));
            }
            _ => {}
        }
    }
    if let Some(event) = route_global_hard(compiled, key, ctx) {
        return Some(event);
    }

    match route_modal_or_approval(compiled, key, ctx) {
        LayerResult::Matched(event) => return Some(event),
        LayerResult::Swallow => return None,
        LayerResult::PassThrough => {}
    }

    if let Some(event) = route_global_panel(compiled, key) {
        return Some(event);
    }

    match route_contextual_layers(compiled, key, ctx) {
        LayerResult::Matched(event) => return Some(event),
        LayerResult::Swallow => return None,
        LayerResult::PassThrough => {}
    }

    if compiled.global.lookup(key) == Some(GlobalAction::CancelOrDismiss) {
        return Some(if ctx.sidebar_open {
            InputEvent::Sidebar(SidebarEvent::Close)
        } else {
            InputEvent::Global(GlobalEvent::CancelOrDismiss)
        });
    }

    route_composer(compiled, key, ctx)
}

fn route_global_hard(
    compiled: &CompiledKeymap,
    key: NormalizedKey,
    ctx: &InputContext<'_>,
) -> Option<InputEvent> {
    match compiled.global.lookup(key)? {
        GlobalAction::InterruptOrQuit => {
            let ev = if ctx.is_busy() {
                GlobalEvent::InterruptTask
            } else {
                GlobalEvent::Quit
            };
            Some(InputEvent::Global(ev))
        }
        GlobalAction::RedrawScreen => Some(InputEvent::Global(GlobalEvent::RedrawScreen)),
        GlobalAction::CyclePolicyMode
            if ctx.is_approval_pending()
                && compiled.approval.lookup(key).is_none()
                && !ctx.is_approval_editing_note() =>
        {
            Some(InputEvent::Global(GlobalEvent::CyclePolicyMode))
        }
        _ => None,
    }
}

fn route_modal_or_approval(
    compiled: &CompiledKeymap,
    key: NormalizedKey,
    ctx: &InputContext<'_>,
) -> LayerResult {
    if ctx.active_overlay.is_active() {
        return route_overlay(compiled, key, ctx);
    }
    if ctx.is_approval_pending() {
        return route_approval(compiled, key, ctx);
    }
    LayerResult::PassThrough
}

fn route_global_panel(compiled: &CompiledKeymap, key: NormalizedKey) -> Option<InputEvent> {
    let ev = match compiled.global.lookup(key)? {
        GlobalAction::ToggleSidebar => GlobalEvent::ToggleSidebar,
        GlobalAction::OpenCommandPalette => GlobalEvent::OpenCommandPalette,
        GlobalAction::CyclePolicyMode => GlobalEvent::CyclePolicyMode,
        _ => return None,
    };
    Some(InputEvent::Global(ev))
}

fn route_contextual_layers(
    compiled: &CompiledKeymap,
    key: NormalizedKey,
    ctx: &InputContext<'_>,
) -> LayerResult {
    if ctx.focus != FocusArea::Sidebar
        && let Some(kind) = ctx.completion
        && let Some(event) = route_completion(compiled, key, kind)
    {
        return LayerResult::Matched(event);
    }

    if ctx.focus != FocusArea::Sidebar
        && ctx.is_queue_paused()
        && ctx.composer_empty
        && let Some(event) = route_queue_paused(compiled, key)
    {
        return LayerResult::Matched(event);
    }

    match ctx.focus {
        FocusArea::Sidebar => route_sidebar(compiled, key),
        FocusArea::Timeline => route_timeline(compiled, key),
        FocusArea::Composer => LayerResult::PassThrough,
    }
}

fn route_overlay(
    compiled: &CompiledKeymap,
    key: NormalizedKey,
    ctx: &InputContext<'_>,
) -> LayerResult {
    let kind = ctx.active_overlay;
    let filterable = kind.is_filterable();
    let choices_only = matches!(
        kind,
        OverlayKind::SessionActions | OverlayKind::PolicyPicker
    );
    if let Some(event) = overlay_navigation_key(kind, key) {
        return LayerResult::Matched(InputEvent::Overlay(event));
    }
    if kind == OverlayKind::ModelManager
        && compiled.overlay_common.lookup(key) == Some(OverlayCommonAction::PageUp)
        && key.code == KeyCode::Char('u')
    {
        return LayerResult::Matched(InputEvent::Overlay(OverlayEvent::ClearField));
    }
    if kind == OverlayKind::ModelManager
        && !key.is_repeat
        && key.modifiers == KeyModifiers::CTRL
        && key.code == KeyCode::Char('a')
    {
        return LayerResult::Matched(InputEvent::Overlay(OverlayEvent::SelectAll));
    }
    if let Some(action) = compiled.overlay_common.lookup(key) {
        let ev = match action {
            OverlayCommonAction::Close => Some(OverlayEvent::Close),
            OverlayCommonAction::PageUp => Some(OverlayEvent::PageUp),
            OverlayCommonAction::PageDown => Some(OverlayEvent::PageDown),
            OverlayCommonAction::Confirm => {
                (filterable || (choices_only && !key.is_repeat)).then_some(OverlayEvent::Confirm)
            }
        };
        if let Some(ev) = ev {
            return LayerResult::Matched(InputEvent::Overlay(ev));
        }
    }

    if filterable || choices_only {
        return route_overlay_picker(compiled, key, kind != OverlayKind::PolicyPicker);
    }

    if let Some(action) = compiled.overlay_viewer.lookup(key) {
        let ev = match action {
            OverlayViewerAction::ScrollUp => OverlayEvent::ScrollLines(-1),
            OverlayViewerAction::ScrollDown => OverlayEvent::ScrollLines(1),
        };
        return LayerResult::Matched(InputEvent::Overlay(ev));
    }

    if kind == OverlayKind::ApprovalDetail
        && ctx.is_approval_pending()
        && let Some(action) = compiled.approval.lookup(key)
    {
        match action {
            ApprovalAction::AllowOnce => {
                return LayerResult::Matched(InputEvent::Approval(ApprovalEvent::AllowOnce));
            }
            ApprovalAction::Deny => {
                return LayerResult::Matched(InputEvent::Approval(ApprovalEvent::Deny));
            }
            ApprovalAction::AllowForSession if ctx.approval_has_scopes() => {
                return LayerResult::Matched(InputEvent::Approval(ApprovalEvent::AllowForSession));
            }
            ApprovalAction::DenyWithNote => {
                return LayerResult::Matched(InputEvent::Approval(ApprovalEvent::BeginDenyNote));
            }
            ApprovalAction::InspectDetail => {
                return LayerResult::Matched(InputEvent::Overlay(OverlayEvent::Close));
            }
            ApprovalAction::AllowForSession
            | ApprovalAction::SelectPrev
            | ApprovalAction::SelectNext
            | ApprovalAction::Confirm => {}
        }
    }

    LayerResult::Swallow
}

fn overlay_navigation_key(kind: OverlayKind, key: NormalizedKey) -> Option<OverlayEvent> {
    if kind == OverlayKind::PolicyPicker && key.modifiers == KeyModifiers::NONE {
        return match key.code {
            KeyCode::Left => Some(OverlayEvent::Close),
            KeyCode::Right if !key.is_repeat => Some(OverlayEvent::Confirm),
            _ => None,
        };
    }
    if key.code == KeyCode::Left
        && key.modifiers == KeyModifiers::NONE
        && matches!(
            kind,
            OverlayKind::CommandPalette
                | OverlayKind::Help
                | OverlayKind::DetailPreview
                | OverlayKind::ApprovalDetail
        )
    {
        return Some(OverlayEvent::Close);
    }
    if key.modifiers.has_command_modifier()
        || !matches!(
            kind,
            OverlayKind::ModelPicker | OverlayKind::ModelManager | OverlayKind::SessionActions
        )
    {
        return None;
    }
    match key.code {
        KeyCode::Tab => Some(OverlayEvent::Tab {
            backward: key.modifiers.contains(super::chord::KeyModifiers::SHIFT),
        }),
        KeyCode::Left => Some(OverlayEvent::Cursor { left: true }),
        KeyCode::Right => Some(OverlayEvent::Cursor { left: false }),
        KeyCode::F(2) if kind == OverlayKind::ModelPicker && !key.is_repeat => {
            Some(OverlayEvent::OpenModelEffort)
        }
        KeyCode::Home => Some(OverlayEvent::Edge { start: true }),
        KeyCode::End => Some(OverlayEvent::Edge { start: false }),
        KeyCode::Delete => Some(OverlayEvent::Delete),
        _ => None,
    }
}

fn route_overlay_picker(
    compiled: &CompiledKeymap,
    key: NormalizedKey,
    accepts_filter: bool,
) -> LayerResult {
    if let Some(action) = compiled.overlay_picker.lookup(key) {
        let ev = match action {
            OverlayPickerAction::SelectPrev => OverlayEvent::SelectPrev,
            OverlayPickerAction::SelectNext => OverlayEvent::SelectNext,
        };
        return LayerResult::Matched(InputEvent::Overlay(ev));
    }

    if accepts_filter && !key.modifiers.has_command_modifier() {
        match key.code {
            KeyCode::Backspace => {
                return LayerResult::Matched(InputEvent::Overlay(OverlayEvent::FilterBackspace));
            }
            KeyCode::Char(ch) => {
                return LayerResult::Matched(InputEvent::Overlay(OverlayEvent::FilterChar(ch)));
            }
            _ => {}
        }
    }

    LayerResult::Swallow
}

fn route_approval(
    compiled: &CompiledKeymap,
    key: NormalizedKey,
    ctx: &InputContext<'_>,
) -> LayerResult {
    if ctx.is_approval_editing_note() {
        return route_approval_note(compiled, key);
    }

    if compiled.global.lookup(key) == Some(GlobalAction::CancelOrDismiss) {
        // An open sidebar is dismissed before Esc reaches the approval lock's interrupt.
        return LayerResult::Matched(if ctx.sidebar_open {
            InputEvent::Sidebar(SidebarEvent::Close)
        } else {
            InputEvent::Global(GlobalEvent::InterruptTask)
        });
    }

    let has_scopes = ctx.approval_has_scopes();
    if let Some(action) = compiled.approval.lookup(key) {
        let ev = match action {
            ApprovalAction::AllowOnce => Some(ApprovalEvent::AllowOnce),
            ApprovalAction::Deny => Some(ApprovalEvent::Deny),
            ApprovalAction::AllowForSession => has_scopes.then_some(ApprovalEvent::AllowForSession),
            ApprovalAction::DenyWithNote => Some(ApprovalEvent::BeginDenyNote),
            ApprovalAction::InspectDetail => Some(ApprovalEvent::InspectDetail),
            ApprovalAction::SelectPrev => Some(ApprovalEvent::SelectPrev),
            ApprovalAction::SelectNext => Some(ApprovalEvent::SelectNext),
            ApprovalAction::Confirm => Some(ApprovalEvent::ConfirmSelected),
        };
        if let Some(ev) = ev {
            return LayerResult::Matched(InputEvent::Approval(ev));
        }
    }

    LayerResult::Swallow
}

fn route_approval_note(compiled: &CompiledKeymap, key: NormalizedKey) -> LayerResult {
    if compiled.global.lookup(key) == Some(GlobalAction::CancelOrDismiss) {
        return LayerResult::Matched(InputEvent::Approval(ApprovalEvent::CancelDenyNote));
    }
    if !key.modifiers.has_command_modifier() {
        let ev = match key.code {
            KeyCode::Enter => Some(ApprovalEvent::SubmitDenyNote),
            KeyCode::Backspace => Some(ApprovalEvent::NoteBackspace),
            KeyCode::Delete => Some(ApprovalEvent::NoteDelete),
            KeyCode::Left => Some(ApprovalEvent::NoteCursor { left: true }),
            KeyCode::Right => Some(ApprovalEvent::NoteCursor { left: false }),
            KeyCode::Home => Some(ApprovalEvent::NoteEdge { start: true }),
            KeyCode::End => Some(ApprovalEvent::NoteEdge { start: false }),
            KeyCode::Char(ch) => Some(ApprovalEvent::NoteChar(ch)),
            _ => None,
        };
        if let Some(ev) = ev {
            return LayerResult::Matched(InputEvent::Approval(ev));
        }
    }
    LayerResult::Swallow
}

fn route_completion(
    compiled: &CompiledKeymap,
    key: NormalizedKey,
    kind: CompletionKind,
) -> Option<InputEvent> {
    let action = compiled
        .completion
        .lookup(key)
        .or(match (kind, key.code, key.modifiers) {
            (CompletionKind::Slash, KeyCode::Left, KeyModifiers::NONE) => {
                Some(CompletionAction::Dismiss)
            }
            (CompletionKind::Slash, KeyCode::Right, KeyModifiers::NONE) => {
                Some(CompletionAction::Accept)
            }
            _ => None,
        })?;
    let ev = match action {
        CompletionAction::SelectPrev => CompletionEvent::SelectPrev,
        CompletionAction::SelectNext => CompletionEvent::SelectNext,
        CompletionAction::Accept => CompletionEvent::Accept,
        CompletionAction::Dismiss => CompletionEvent::Dismiss,
    };
    Some(InputEvent::Completion(ev))
}

fn route_queue_paused(compiled: &CompiledKeymap, key: NormalizedKey) -> Option<InputEvent> {
    let ev = match compiled.queue_paused.lookup(key)? {
        QueuePausedAction::Resume => QueueEvent::ResumePaused,
        QueuePausedAction::Clear => QueueEvent::ClearPaused,
    };
    Some(InputEvent::Queue(ev))
}

fn route_sidebar(compiled: &CompiledKeymap, key: NormalizedKey) -> LayerResult {
    let Some(action) = compiled.sidebar.lookup(key) else {
        return LayerResult::Swallow;
    };
    if key.is_repeat
        && matches!(
            action,
            SidebarAction::DeleteSelected
                | SidebarAction::RestoreSelected
                | SidebarAction::EmptyTrash
                | SidebarAction::ToggleTab
                | SidebarAction::NewSession
        )
    {
        return LayerResult::Swallow;
    }
    let ev = match action {
        SidebarAction::SelectPrev => SidebarEvent::SelectPrev,
        SidebarAction::SelectNext => SidebarEvent::SelectNext,
        SidebarAction::OpenSession => SidebarEvent::OpenSelected,
        SidebarAction::Close => SidebarEvent::Close,
        SidebarAction::FocusComposer => SidebarEvent::FocusComposer,
        SidebarAction::ToggleTab => SidebarEvent::ToggleTab,
        SidebarAction::DeleteSelected => SidebarEvent::DeleteSelected,
        SidebarAction::RestoreSelected => SidebarEvent::RestoreSelected,
        SidebarAction::EmptyTrash => SidebarEvent::RequestEmptyTrash,
        SidebarAction::NewSession => SidebarEvent::NewSession,
    };
    LayerResult::Matched(InputEvent::Sidebar(ev))
}

fn route_timeline(compiled: &CompiledKeymap, key: NormalizedKey) -> LayerResult {
    let Some(action) = compiled.timeline.lookup(key) else {
        return LayerResult::Swallow;
    };
    let ev = match action {
        TimelineAction::ScrollUp => TimelineEvent::ScrollLines(-1),
        TimelineAction::ScrollDown => TimelineEvent::ScrollLines(1),
        TimelineAction::PageUp => TimelineEvent::PageUp,
        TimelineAction::PageDown => TimelineEvent::PageDown,
        TimelineAction::ToggleOrInspect => TimelineEvent::ToggleOrInspectSelected,
        TimelineAction::FocusComposer => TimelineEvent::FocusComposer,
    };
    LayerResult::Matched(InputEvent::Timeline(ev))
}

fn route_composer(
    compiled: &CompiledKeymap,
    key: NormalizedKey,
    ctx: &InputContext<'_>,
) -> Option<InputEvent> {
    if let Some(action) = compiled.composer.lookup(key) {
        let ev = match action {
            ComposerAction::Paste
                if key.is_repeat || ctx.shell_stdin_active || !ctx.accepts_composer_paste() =>
            {
                return None;
            }
            ComposerAction::Paste => ComposerEvent::PasteClipboard,
            ComposerAction::Clear if key.is_repeat || ctx.composer_empty => return None,
            ComposerAction::Clear => ComposerEvent::Clear,
            ComposerAction::Submit => ComposerEvent::Submit,
            ComposerAction::Newline => ComposerEvent::InsertNewline,
            ComposerAction::DeleteWordBack => ComposerEvent::DeleteWordBack,
            ComposerAction::MoveWordLeft => ComposerEvent::MoveWordLeft,
            ComposerAction::MoveWordRight => ComposerEvent::MoveWordRight,
            ComposerAction::MoveLineStart => ComposerEvent::MoveLineStart,
            ComposerAction::MoveLineEnd => ComposerEvent::MoveLineEnd,
        };
        return Some(InputEvent::Composer(ev));
    }

    // Page through the conversation without leaving the draft. Only forward
    // the physical paging keys, since Ctrl+U and Ctrl+D have editing meanings.
    if ctx.scene == SceneMode::Workspace
        && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
        && key.modifiers == KeyModifiers::NONE
    {
        return match compiled.timeline.lookup(key)? {
            TimelineAction::PageUp => Some(InputEvent::Timeline(TimelineEvent::PageUp)),
            TimelineAction::PageDown => Some(InputEvent::Timeline(TimelineEvent::PageDown)),
            _ => None,
        };
    }

    if ctx.shell_stdin_active
        && key.modifiers == KeyModifiers::CTRL
        && key.code == KeyCode::Char('d')
    {
        return Some(InputEvent::Composer(ComposerEvent::SendShellEof));
    }

    if key.modifiers.has_command_modifier() {
        return None;
    }

    let ev = match key.code {
        KeyCode::Tab if key.modifiers == KeyModifiers::NONE => ComposerEvent::CompleteShell,
        KeyCode::Backspace => ComposerEvent::Backspace,
        KeyCode::Delete => ComposerEvent::Delete,
        KeyCode::Left => ComposerEvent::MoveLeft,
        KeyCode::Right => ComposerEvent::MoveRight,
        KeyCode::Up => ComposerEvent::MoveUp,
        KeyCode::Down => ComposerEvent::MoveDown,
        KeyCode::Char(ch) => ComposerEvent::InsertChar(ch),
        _ => return None,
    };
    Some(InputEvent::Composer(ev))
}
