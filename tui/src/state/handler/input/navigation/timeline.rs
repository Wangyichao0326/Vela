//! timeline input region reducers.

use crate::contracts::{FocusArea, TimelineEvent, TimelineItemId};
use crate::state::store::{AppStore, TimelineItem};

pub(in crate::state::handler::input) fn handle_timeline(
    store: &mut AppStore,
    event: TimelineEvent,
) {
    match event {
        TimelineEvent::FocusComposer => store.ui_view.focus = FocusArea::Composer,
        TimelineEvent::ScrollLines(_) | TimelineEvent::PageUp | TimelineEvent::PageDown => {}
        TimelineEvent::ToggleCard(item_id) => toggle_timeline_card(store, item_id),
        TimelineEvent::ToggleCardAt(item_id, row) => {
            toggle_timeline_card(store, item_id);
            store.ui_view.timeline_card_anchor = Some((item_id, row));
        }
        TimelineEvent::ToggleOrInspectSelected => {
            if let Some(last_id) = store
                .sessions
                .active_session_state()
                .and_then(|ws| ws.timeline.last())
                .map(TimelineItem::id)
            {
                toggle_timeline_card(store, last_id);
            }
        }
    }
}

fn toggle_timeline_card(store: &mut AppStore, item_id: TimelineItemId) {
    let Some(ws) = store.sessions.active_session_state_mut() else {
        return;
    };
    for item in ws.timeline_mut() {
        if item.id() == item_id {
            match item {
                TimelineItem::ThinkingBlock { collapsed, .. }
                | TimelineItem::WebSearch { collapsed, .. } => *collapsed = !*collapsed,
                TimelineItem::ToolCallCard {
                    collapsed, status, ..
                } => {
                    *collapsed = !*collapsed;
                    if let Some(child) = status.child_mut() {
                        // A manual collapse suppresses the automatic recent-activity preview.
                        child.auto_preview_suppressed = *collapsed;
                    }
                }
                TimelineItem::ShellCard { card, .. } => card.collapsed = !card.collapsed,
                TimelineItem::UserMessage { .. }
                | TimelineItem::AssistantTurn { .. }
                | TimelineItem::SystemNotice { .. }
                | TimelineItem::RunMetrics { .. } => {}
            }
            break;
        }
    }
}
