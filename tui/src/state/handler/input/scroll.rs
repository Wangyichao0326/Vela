//! Shared scroll limits for keyboard, mouse, and changes to the visible viewport.

use crate::contracts::{
    ComposerEvent, InputEvent, OverlayEvent, ScrollExtents, SidebarEvent, TimelineEvent,
};
use crate::state::store::{ActiveOverlay, AppStore, CompletionState};

const PAGE_LINES: i16 = 12;

pub(in crate::state::handler) fn handle_scroll(
    store: &mut AppStore,
    event: &InputEvent,
    extents: ScrollExtents,
) -> Option<bool> {
    let dismissed = dismiss_picker_on_page_scroll(store, event);
    let view = &mut store.ui_view;
    let changed = match *event {
        InputEvent::Composer(ComposerEvent::ScrollLines(delta)) => {
            scroll_composer(&mut view.composer_scroll, delta, extents)
        }
        InputEvent::Timeline(event) => {
            let delta = match event {
                TimelineEvent::ScrollLines(delta) => delta,
                TimelineEvent::PageUp => -PAGE_LINES,
                TimelineEvent::PageDown => PAGE_LINES,
                _ => return None,
            };
            if let Some(start) = view
                .selection
                .as_mut()
                .and_then(|selection| selection.viewport.as_mut())
            {
                let changed = scroll_offset(start, isize::from(delta), extents.timeline);
                let offset = extents.timeline.unwrap_or(0).saturating_sub(*start);
                view.set_timeline_offset(offset, extents);
                changed
            } else {
                let mut offset = view.timeline_offset(extents.timeline);
                let changed = scroll_offset(&mut offset, -isize::from(delta), extents.timeline);
                if changed {
                    view.set_timeline_offset(offset, extents);
                }
                changed
            }
        }
        InputEvent::Sidebar(SidebarEvent::ScrollLines(delta)) => scroll_offset(
            view.sidebar.scroll_offset_mut(),
            isize::from(delta),
            extents.sidebar,
        ),
        InputEvent::Overlay(ref event)
            if !matches!(
                view.overlay,
                Some(ActiveOverlay::ModelManager(_) | ActiveOverlay::ModelPicker { .. })
            ) =>
        {
            let delta = match *event {
                OverlayEvent::ScrollLines(delta) => delta,
                OverlayEvent::PageUp => -PAGE_LINES,
                OverlayEvent::PageDown => PAGE_LINES,
                _ => return None,
            };
            overlay_offset(&mut view.overlay)
                .is_some_and(|offset| scroll_offset(offset, isize::from(delta), extents.overlay))
        }
        _ => return None,
    };
    Some(changed || dismissed)
}

/// The open-file picker floats over the timeline, so scrolling the page behind it
/// withdraws the choice. Typing-driven completions stay attached to the draft.
fn dismiss_picker_on_page_scroll(store: &mut AppStore, event: &InputEvent) -> bool {
    let page_scrolled = matches!(
        event,
        InputEvent::Timeline(
            TimelineEvent::ScrollLines(_) | TimelineEvent::PageUp | TimelineEvent::PageDown
        )
    );
    if !page_scrolled
        || !store
            .composer
            .completion
            .as_ref()
            .is_some_and(CompletionState::is_file_picker)
    {
        return false;
    }
    store.composer.completion = None;
    true
}

pub(in crate::state) fn reconcile_scroll_extents(store: &mut AppStore, extents: ScrollExtents) {
    let view = &mut store.ui_view;
    let mut changed = false;
    if extents.timeline.is_some() {
        view.timeline_card_anchor = None;
        let offset = extents
            .timeline_anchor_offset
            .unwrap_or_else(|| view.timeline_offset(extents.timeline));
        // This frame already shows the resolved position. Refreshing the distance
        // to the growing tail must not schedule a second draw for every delta.
        view.set_timeline_offset(offset, extents);
    }
    changed |= scroll_composer(&mut view.composer_scroll, 0, extents);
    if view.composer_edit_start.is_some() {
        let start = extents
            .composer
            .filter(|&max| max > 0)
            .map(|_| extents.composer_cursor_offset);
        changed |= view.composer_edit_start != start;
        view.composer_edit_start = start;
    }
    changed |= scroll_offset(view.sidebar.scroll_offset_mut(), 0, extents.sidebar);
    changed |= overlay_offset(&mut view.overlay)
        .is_some_and(|offset| scroll_offset(offset, 0, extents.overlay));
    if let Some(rows) = extents.sidebar_visible_rows
        && view.sidebar.visible_rows != rows
    {
        view.sidebar.visible_rows = rows;
        changed = true;
    }
    if changed {
        store.bump_revision();
    }
}

fn scroll_composer(scroll: &mut Option<usize>, delta: i16, extents: ScrollExtents) -> bool {
    let max = extents.composer.unwrap_or(0);
    let automatic = extents.composer_cursor_offset.min(max);
    let mut start = scroll.unwrap_or(automatic);
    scroll_offset(&mut start, isize::from(delta), Some(max));
    let next = (start != automatic).then_some(start);
    let changed = *scroll != next;
    *scroll = next;
    changed
}

fn overlay_offset(overlay: &mut Option<ActiveOverlay>) -> Option<&mut usize> {
    match overlay {
        Some(
            ActiveOverlay::DetailPreview { scroll_offset, .. }
            | ActiveOverlay::Help { scroll_offset },
        ) => Some(scroll_offset),
        _ => None,
    }
}

fn scroll_offset(offset: &mut usize, delta: isize, max: Option<usize>) -> bool {
    let max = max.unwrap_or(usize::MAX);
    let next = (*offset).min(max).saturating_add_signed(delta).min(max);
    let changed = *offset != next;
    *offset = next;
    changed
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crate::state::{StateEvent, StateHandler};

    use super::{handle_scroll, reconcile_scroll_extents};
    use crate::contracts::{InputEvent, OverlayEvent, ScrollExtents, TimelineEvent};
    use crate::state::{
        ActiveOverlay, AppStore, CompletionItem, CompletionState, CompletionTrigger, ScrollState,
    };

    #[test]
    fn page_and_wheel_share_the_timeline_bound() {
        let handler = StateHandler::new();
        let mut store = AppStore::default();
        let extents = ScrollExtents {
            timeline: Some(10),
            ..ScrollExtents::default()
        };
        let now = Instant::now();
        for event in [
            TimelineEvent::PageUp,
            TimelineEvent::PageUp,
            TimelineEvent::ScrollLines(-3),
        ] {
            let _ = handler.handle_with_scroll_extents(
                &mut store,
                StateEvent::Input(InputEvent::Timeline(event)),
                now,
                extents,
            );
        }
        assert_eq!(store.ui_view.timeline_scroll.offset, 10);
        assert_eq!(store.revision(), 1);

        let _ = handler.handle_with_scroll_extents(
            &mut store,
            StateEvent::Input(InputEvent::Timeline(TimelineEvent::ScrollLines(3))),
            now,
            extents,
        );
        assert_eq!(store.ui_view.timeline_scroll.offset, 7);
        assert_eq!(store.revision(), 2);
    }

    #[test]
    fn growing_tail_updates_the_distance_without_requesting_another_frame() {
        let mut store = AppStore::default();
        let mut extents = ScrollExtents {
            timeline: Some(20),
            ..ScrollExtents::default()
        };
        let up = InputEvent::Timeline(TimelineEvent::ScrollLines(-3));
        assert_eq!(handle_scroll(&mut store, &up, extents), Some(true));
        let revision = store.revision();
        for max in [21, 28, 25] {
            extents.timeline = Some(max);
            reconcile_scroll_extents(&mut store, extents);
            assert_eq!(store.ui_view.timeline_scroll.offset, max - 17);
            assert_eq!(store.revision(), revision);
        }
        let down = InputEvent::Timeline(TimelineEvent::PageDown);
        assert_eq!(handle_scroll(&mut store, &down, extents), Some(true));
        assert_eq!(store.ui_view.timeline_scroll, ScrollState::default());
        assert!(store.ui_view.timeline_reading.is_none());
    }

    #[test]
    fn timeline_scroll_dismisses_an_open_file_picker_but_not_typed_completions() {
        let handler = StateHandler::new();
        let now = Instant::now();
        let picker = || CompletionState {
            trigger: CompletionTrigger::OpenFile {
                root: "/repo".into(),
            },
            query: "mod.rs".to_owned(),
            items: vec![CompletionItem::FilePath {
                relative_path: "tui/mod.rs".to_owned(),
                is_dir: false,
            }],
            selected: 0,
            scroll_offset: 0,
        };
        let extents = ScrollExtents {
            timeline: Some(10),
            ..ScrollExtents::default()
        };

        let mut store = AppStore::default();
        store.composer.completion = Some(picker());
        let _ = handler.handle_with_scroll_extents(
            &mut store,
            StateEvent::Input(InputEvent::Timeline(TimelineEvent::ScrollLines(-2))),
            now,
            extents,
        );
        assert!(store.composer.completion.is_none());
        assert_eq!(store.ui_view.timeline_scroll.offset, 2);

        store.composer.completion = Some(CompletionState {
            trigger: CompletionTrigger::AtFile { anchor_byte: 4 },
            ..picker()
        });
        let _ = handler.handle_with_scroll_extents(
            &mut store,
            StateEvent::Input(InputEvent::Timeline(TimelineEvent::ScrollLines(-1))),
            now,
            extents,
        );
        assert!(store.composer.completion.is_some());
        assert_eq!(store.ui_view.timeline_scroll.offset, 3);
    }

    #[test]
    fn composer_scroll_clamps_after_reflow_and_resets_when_hidden() {
        let mut store = AppStore::default();
        store.ui_view.composer_scroll = Some(12);
        let mut extents = ScrollExtents {
            composer: Some(5),
            composer_cursor_offset: 2,
            ..ScrollExtents::default()
        };
        reconcile_scroll_extents(&mut store, extents);
        assert_eq!(store.ui_view.composer_scroll, Some(5));
        extents.composer = None;
        reconcile_scroll_extents(&mut store, extents);
        assert_eq!(store.ui_view.composer_scroll, None);
    }

    #[test]
    fn a_new_frame_reconciles_offsets_when_content_shrinks() {
        let mut store = AppStore::default();
        store.ui_view.timeline_scroll = ScrollState {
            offset: 20,
            pinned_to_bottom: false,
        };
        store.ui_view.sidebar.scroll_offset = 15;
        store.ui_view.overlay = Some(ActiveOverlay::Help { scroll_offset: 30 });
        let extents = ScrollExtents {
            timeline: Some(0),
            sidebar: Some(4),
            overlay: Some(6),
            ..ScrollExtents::default()
        };

        reconcile_scroll_extents(&mut store, extents);
        assert_eq!(store.ui_view.timeline_scroll, ScrollState::default());
        assert_eq!(store.ui_view.sidebar.scroll_offset, 4);

        let page_down = InputEvent::Overlay(OverlayEvent::PageDown);
        assert_eq!(handle_scroll(&mut store, &page_down, extents), Some(false));
        let scroll_up = InputEvent::Overlay(OverlayEvent::ScrollLines(-3));
        assert_eq!(handle_scroll(&mut store, &scroll_up, extents), Some(true));
        assert_eq!(
            store.ui_view.overlay,
            Some(ActiveOverlay::Help { scroll_offset: 3 })
        );
    }
}
