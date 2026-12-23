//! Geometric hit-testing and mouse gesture translation.

pub(crate) mod dispatch;
pub(crate) mod tracker;

use std::time::Instant;

use crate::config::{InputConfig, PathLinkModifier};
use crate::contracts::{InputContext, InputEvent};
use crate::input::keymap::chord::KeyModifiers;
use crate::input::normalize::{MouseButton, MouseEventKind, NormalizedMouse};

use self::tracker::{ClickKind, MouseTracker};
use crate::contracts::{
    CompletionEvent, CompletionKind, HitTarget,
    selection::{SelectionEvent, TextSelection},
};

#[derive(Debug, Clone)]
struct Pending {
    selection: TextSelection,
    click: Option<InputEvent>,
    expand: Option<bool>,
}

/// Pure-memory mouse event translator maintaining transient gesture state.
#[derive(Debug, Clone, Default)]
pub(crate) struct MouseTranslator {
    tracker: MouseTracker,
    pending: Option<Pending>,
    double: Option<(u16, u16, Instant)>,
}

impl MouseTranslator {
    pub(crate) fn reset(&mut self) {
        self.tracker.reset();
        self.pending = None;
        self.double = None;
    }

    pub(crate) fn translate(
        &mut self,
        mouse: NormalizedMouse,
        ctx: &InputContext<'_>,
        config: &InputConfig,
        now: Instant,
    ) -> Option<InputEvent> {
        if !config.mouse_enabled {
            return None;
        }

        let locked = ctx.active_overlay.is_active() || ctx.is_approval_pending();
        if locked {
            self.pending = None;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                dispatch::dispatch_wheel(mouse, ctx, config.wheel_scroll_lines)
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let event = self.left_down(mouse, ctx, config, now);
                // The open-file picker floats over the timeline, so a press anywhere
                // else dismisses it while the click itself still completes on release.
                let outside_picker = ctx.completion == Some(CompletionKind::OpenFile)
                    && !matches!(
                        ctx.hit_map.hit_test(mouse.col, mouse.row),
                        Some(HitTarget::CompletionPopup | HitTarget::CompletionItem(_))
                    );
                outside_picker
                    .then_some(InputEvent::Completion(CompletionEvent::Dismiss))
                    .or(event)
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.tracker.record_left_drag(mouse.col, mouse.row);
                let pending = self.pending.as_mut()?;
                if pending.selection.pointer.is_none()
                    && self.tracker.drag_origin() == Some((mouse.col, mouse.row))
                {
                    return None;
                }
                pending
                    .selection
                    .extend(&ctx.hit_map.text, mouse.col, mouse.row);
                Some(InputEvent::Selection(SelectionEvent::Set(Box::new(
                    pending.selection.clone(),
                ))))
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let moved = self.tracker.drag_origin() != Some((mouse.col, mouse.row));
                self.tracker.record_left_up();
                let Pending {
                    mut selection,
                    click,
                    expand,
                } = self.pending.take()?;
                if moved || selection.pointer.is_some() {
                    self.reset();
                    selection.extend(&ctx.hit_map.text, mouse.col, mouse.row);
                    selection.pointer = None;
                    selection.viewport = None;
                } else if let Some(line) = expand {
                    selection.expand(line);
                } else {
                    if let Some(InputEvent::OpenPath(path)) = &click {
                        self.reset();
                        // Streaming, scrolling or a resize can change what's under the pointer.
                        if ctx.hit_map.text.path_at(mouse.col, mouse.row).as_ref() != Some(path) {
                            return None;
                        }
                    }
                    return click;
                }
                Some(InputEvent::Selection(SelectionEvent::Set(Box::new(
                    selection,
                ))))
            }
            _ => None,
        }
    }

    fn left_down(
        &mut self,
        mouse: NormalizedMouse,
        ctx: &InputContext<'_>,
        config: &InputConfig,
        now: Instant,
    ) -> Option<InputEvent> {
        self.pending = None;
        let triple = self.double.take().is_some_and(|(x, y, t)| {
            x.abs_diff(mouse.col) <= 1
                && y == mouse.row
                && now.saturating_duration_since(t).as_millis()
                    <= u128::from(config.double_click_ms)
        });
        let click =
            self.tracker
                .record_left_down(mouse.col, mouse.row, now, config.double_click_ms);
        let event = dispatch::dispatch_left_click(mouse, ctx, click);
        if ctx.active_overlay.is_active() || ctx.is_approval_pending() {
            return event;
        }
        let map = &ctx.hit_map.text;
        let (x, y) = (mouse.col, mouse.row);
        if let Some((_, code)) = map.buttons.iter().find(|(area, _)| area.contains(x, y)) {
            return Some(InputEvent::Selection(SelectionEvent::CopyCode(
                code.to_string(),
            )));
        }
        let target = ctx.hit_map.hit_test(x, y);
        let composer = matches!(target, Some(HitTarget::ComposerArea));
        let body = matches!(target, Some(HitTarget::TimelineArea)) || composer;
        // The first click may have inserted a soft cursor under the pointer.
        let anchor_x = if composer
            && (triple || click == ClickKind::Double)
            && map.composer_cursor == Some((x, y))
        {
            x.saturating_add(1)
        } else {
            x
        };
        if (body
            || matches!(
                target,
                Some(
                    HitTarget::TimelineCard(_)
                        | HitTarget::TimelineDiff(..)
                        | HitTarget::TimelineToolDetails(..)
                )
            ))
            && let Some(selection) = map.begin(anchor_x, y, composer)
        {
            let link = path_click(config.path_link_modifier, mouse, ctx);
            let expand = if link.is_some() || !body || !selection.starts_on_text() {
                None
            } else if triple {
                Some(true)
            } else if click == ClickKind::Double {
                self.double = Some((x, y, now));
                Some(false)
            } else {
                None
            };
            self.pending = Some(Pending {
                selection,
                click: link.or(event),
                expand,
            });
            return ctx
                .has_selection
                .then_some(InputEvent::Selection(SelectionEvent::Clear));
        }
        event.or_else(|| {
            ctx.has_selection
                .then_some(InputEvent::Selection(SelectionEvent::Clear))
        })
    }

    #[cfg(test)]
    pub(crate) const fn drag_origin(&self) -> Option<(u16, u16)> {
        self.tracker.drag_origin()
    }
}

fn path_click(
    modifier: PathLinkModifier,
    mouse: NormalizedMouse,
    ctx: &InputContext<'_>,
) -> Option<InputEvent> {
    let required = match modifier {
        PathLinkModifier::Ctrl => KeyModifiers::CTRL,
        PathLinkModifier::Alt => KeyModifiers::ALT,
        PathLinkModifier::Shift => KeyModifiers::SHIFT,
        PathLinkModifier::Off => return None,
    };
    if mouse.modifiers != required {
        return None;
    }
    ctx.hit_map
        .text
        .path_at(mouse.col, mouse.row)
        .map(InputEvent::OpenPath)
}
