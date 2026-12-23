//! Maps normalized mouse events + `HitMap` hits into semantic `InputEvent`s.

use crate::contracts::{
    ApprovalEvent, CompletionEvent, ComposerEvent, HitTarget, InputContext, InputEvent,
    OverlayEvent, OverlayKind, SidebarEvent, TimelineEvent,
};
use crate::input::normalize::{MouseButton, MouseEventKind, NormalizedMouse};

use super::tracker::ClickKind;

/// Translates a mouse wheel tick using the target under the pointer.
#[must_use]
pub(crate) fn dispatch_wheel(
    mouse: NormalizedMouse,
    ctx: &InputContext<'_>,
    wheel_scroll_lines: u16,
) -> Option<InputEvent> {
    let step = i16::try_from(wheel_scroll_lines).unwrap_or(i16::MAX).max(1);
    let delta = match mouse.kind {
        MouseEventKind::ScrollUp => -step,
        MouseEventKind::ScrollDown => step,
        _ => return None,
    };

    let target = ctx.hit_map.hit_test(mouse.col, mouse.row)?;
    if ctx.active_overlay.is_active() {
        return matches!(target, HitTarget::OverlayBody)
            .then_some(InputEvent::Overlay(OverlayEvent::ScrollLines(delta)));
    }

    match target {
        HitTarget::ComposerArea => Some(InputEvent::Composer(ComposerEvent::ScrollLines(delta))),
        HitTarget::CompletionPopup | HitTarget::CompletionItem(_) => {
            Some(InputEvent::Completion(CompletionEvent::ScrollLines(delta)))
        }
        HitTarget::SidebarSession(_)
        | HitTarget::SidebarTrashedSession(_)
        | HitTarget::SidebarTab(_)
        | HitTarget::SidebarEmptyTrash
        | HitTarget::SidebarClose
        | HitTarget::SidebarArea => Some(InputEvent::Sidebar(SidebarEvent::ScrollLines(delta))),
        HitTarget::TimelineCard(_)
        | HitTarget::TimelineDiff(..)
        | HitTarget::TimelineToolDetails(..)
        | HitTarget::TimelineArea => Some(InputEvent::Timeline(TimelineEvent::ScrollLines(delta))),
        _ => None,
    }
}

/// Translates a left click at `(mouse.col, mouse.row)` against `ctx.hit_map`.
#[must_use]
pub(crate) fn dispatch_left_click(
    mouse: NormalizedMouse,
    ctx: &InputContext<'_>,
    click: ClickKind,
) -> Option<InputEvent> {
    if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
        return None;
    }

    let target = ctx.hit_map.hit_test(mouse.col, mouse.row)?;
    if ctx.active_overlay.is_active() {
        return match target {
            HitTarget::ModalBackdrop => Some(InputEvent::Overlay(OverlayEvent::Close)),
            HitTarget::ApprovalButton(action)
                if ctx.active_overlay == OverlayKind::ApprovalDetail
                    && ctx.is_approval_pending() =>
            {
                dispatch_approval_target(
                    &HitTarget::ApprovalButton(*action),
                    ctx.approval_has_scopes(),
                )
            }
            HitTarget::SessionChoice(id, choice)
                if ctx.active_overlay == OverlayKind::SessionActions
                    && click == ClickKind::Single =>
            {
                Some(InputEvent::Overlay(OverlayEvent::SessionChoice(
                    id.clone(),
                    *choice,
                )))
            }
            HitTarget::EmptyTrashChoice(choice)
                if ctx.active_overlay == OverlayKind::SessionActions
                    && click == ClickKind::Single =>
            {
                Some(InputEvent::Overlay(OverlayEvent::EmptyTrashChoice(*choice)))
            }
            _ => None,
        };
    }

    if ctx.is_approval_pending() {
        return dispatch_approval_target(target, ctx.approval_has_scopes());
    }

    if matches!(target, HitTarget::ComposerArea)
        && let Some(byte) = ctx.hit_map.text.composer_byte(mouse.col, mouse.row)
    {
        return Some(InputEvent::Composer(ComposerEvent::PlaceCursor {
            byte,
            first_row: ctx.hit_map.text.composer_start,
        }));
    }
    dispatch_workspace_target(target, ctx, click)
}

fn dispatch_approval_target(target: &HitTarget, has_scopes: bool) -> Option<InputEvent> {
    let HitTarget::ApprovalButton(action) = target else {
        return None;
    };
    if *action == ApprovalEvent::AllowForSession && !has_scopes {
        return None;
    }
    Some(InputEvent::Approval(*action))
}

fn dispatch_workspace_target(
    target: &HitTarget,
    ctx: &InputContext<'_>,
    click: ClickKind,
) -> Option<InputEvent> {
    match target {
        HitTarget::CompletionItem(idx) => {
            Some(InputEvent::Completion(CompletionEvent::AcceptIndex(*idx)))
        }
        HitTarget::CompletionPopup | HitTarget::ComposerArea => {
            Some(InputEvent::Composer(ComposerEvent::FocusComposer))
        }
        HitTarget::QueueAction(action) if ctx.is_queue_paused() => Some(InputEvent::Queue(*action)),
        HitTarget::SidebarSession(session_id) => Some(InputEvent::Sidebar(
            SidebarEvent::SelectById(session_id.clone()),
        )),
        HitTarget::SidebarTrashedSession(id) => Some(InputEvent::Sidebar(
            SidebarEvent::SelectTrashedById(id.clone()),
        )),
        HitTarget::SidebarTab(tab) => Some(InputEvent::Sidebar(SidebarEvent::SelectTab(*tab))),
        HitTarget::SidebarEmptyTrash => Some(InputEvent::Sidebar(SidebarEvent::RequestEmptyTrash)),
        HitTarget::SidebarClose => Some(InputEvent::Sidebar(SidebarEvent::Close)),
        HitTarget::TimelineCard(card_id) if click == ClickKind::Single => {
            Some(InputEvent::Timeline(TimelineEvent::ToggleCard(*card_id)))
        }
        HitTarget::TimelineDiff(id, row) | HitTarget::TimelineToolDetails(id, row)
            if click == ClickKind::Single =>
        {
            Some(InputEvent::Timeline(TimelineEvent::ToggleCardAt(*id, *row)))
        }
        _ => None,
    }
}
