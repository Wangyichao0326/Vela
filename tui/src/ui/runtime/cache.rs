//! Incremental line cache for archived timeline items.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::time::Instant;

use crate::ui::widgets::selection::RenderedLine;

use crate::config::{ReadingAlignment, UiLanguage};
use crate::contracts::TimelineItemId;
use crate::state::store::{ShellCardStatus, TimelineItem, ToolCardStatus};

/// Composite fingerprint detecting in-place item updates and reader-configuration changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ItemFingerprint {
    alignment: ReadingAlignment,
    language: UiLanguage,
    has_gutter: bool,
    show_assistant_label: bool,
    worker_compact: bool,
    worker_summary: Option<(u32, u32)>,
    item_hash: u64,
}

impl ItemFingerprint {
    /// Computes a deterministic fingerprint for `item` under the active alignment and language.
    #[must_use]
    pub fn compute(
        item: &TimelineItem,
        alignment: ReadingAlignment,
        language: UiLanguage,
        has_gutter: bool,
        now: Instant,
    ) -> Self {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        hash_timeline_item(item, now, &mut hasher);
        Self {
            alignment,
            language,
            has_gutter,
            show_assistant_label: false,
            worker_compact: false,
            worker_summary: None,
            item_hash: hasher.finish(),
        }
    }

    /// Includes the per-run speaker decoration in the cached layout identity.
    pub(crate) const fn with_assistant_label(mut self, show: bool) -> Self {
        self.show_assistant_label = show;
        self
    }

    /// Includes worker group compactness and summary counts in the cached layout identity.
    pub(crate) const fn with_worker_group(
        mut self,
        compact: bool,
        summary: Option<(u32, u32)>,
    ) -> Self {
        self.worker_compact = compact;
        self.worker_summary = summary;
        self
    }
}

/// Hashes the fields that can change after an item is archived.
///
/// `UserMessage` / `AssistantTurn` bodies are written once at construction and their
/// [`TimelineItemId`] is allocated monotonically, so hashing the byte length is a sufficient
/// change detector: re-hashing the whole conversation every frame would make cache validation
/// O(total transcript) per repaint. Mutable payloads (`ShellCard` ring buffer, `ToolCallCard`
/// status) still hash their content discriminators below.
fn hash_timeline_item(item: &TimelineItem, now: Instant, hasher: &mut impl Hasher) {
    match item {
        TimelineItem::UserMessage { text, .. } => {
            0_u8.hash(hasher);
            text.len().hash(hasher);
        }
        TimelineItem::AssistantTurn {
            text, truncated, ..
        } => {
            1_u8.hash(hasher);
            text.len().hash(hasher);
            truncated.hash(hasher);
        }
        TimelineItem::ThinkingBlock {
            text,
            duration_ms,
            collapsed,
            ..
        } => {
            2_u8.hash(hasher);
            text.len().hash(hasher);
            duration_ms.hash(hasher);
            collapsed.hash(hasher);
        }
        TimelineItem::WebSearch { collapsed, .. } => {
            6_u8.hash(hasher);
            collapsed.hash(hasher);
        }
        TimelineItem::ToolCallCard { .. } => hash_tool_card(item, now, hasher),
        TimelineItem::ShellCard { card, .. } => hash_shell_card(card, hasher),
        TimelineItem::SystemNotice { level, text, .. } => {
            5_u8.hash(hasher);
            let tag: u8 = match level {
                crate::state::store::NoticeLevel::Info => 0,
                crate::state::store::NoticeLevel::Warn => 1,
                crate::state::store::NoticeLevel::Error => 2,
            };
            tag.hash(hasher);
            text.hash(hasher);
        }
        TimelineItem::RunMetrics { metrics, .. } => {
            7_u8.hash(hasher);
            metrics.total_duration_ms.hash(hasher);
            metrics.approval_wait_ms.hash(hasher);
            metrics.llm.tps_tokens.hash(hasher);
            metrics.llm.tps_duration_ms.hash(hasher);
            metrics.llm.usage.input_tokens.hash(hasher);
            metrics.llm.usage.output_tokens.hash(hasher);
            metrics.llm.usage.cached_tokens.hash(hasher);
            metrics.llm.usage.cache_write_tokens.hash(hasher);
            metrics.llm.usage.reasoning_tokens.hash(hasher);
            metrics.llm.cost_micros.hash(hasher);
            metrics.llm.cost_partial.hash(hasher);
        }
    }
}

fn hash_tool_card(item: &TimelineItem, now: Instant, hasher: &mut impl Hasher) {
    let TimelineItem::ToolCallCard {
        tool_name,
        args_summary,
        task,
        detail_output,
        status,
        collapsed,
        ..
    } = item
    else {
        return;
    };
    3_u8.hash(hasher);
    tool_name.hash(hasher);
    args_summary.hash(hasher);
    task.as_deref().hash(hasher);
    detail_output.as_ref().map(String::len).hash(hasher);
    collapsed.hash(hasher);
    match status {
        ToolCardStatus::Running { child, started_at } => {
            if let Some(progress) = child.as_deref() {
                if progress.is_running() {
                    // Worker preview and current-phase elapsed text refresh once per second.
                    for stamp in [progress.started_at, progress.phase_started_at]
                        .into_iter()
                        .flatten()
                    {
                        now.saturating_duration_since(stamp).as_secs().hash(hasher);
                    }
                }
            } else {
                // Ordinary tools keep their 100ms live clock.
                started_at
                    .map(|start| now.saturating_duration_since(start).as_millis() / 100)
                    .hash(hasher);
            }
            child.hash(hasher);
            0_u8.hash(hasher);
        }
        ToolCardStatus::Finished {
            success,
            duration,
            report,
            output_summary,
            error_code,
            advisory,
            child,
        } => {
            1_u8.hash(hasher);
            success.hash(hasher);
            duration.hash(hasher);
            report.hash(hasher);
            output_summary.hash(hasher);
            error_code.hash(hasher);
            advisory.hash(hasher);
            child.hash(hasher);
        }
    }
}

fn hash_shell_card(card: &crate::state::store::ShellCardState, hasher: &mut impl Hasher) {
    4_u8.hash(hasher);
    card.command.hash(hasher);
    card.lines.len().hash(hasher);
    card.lines.back().map(|l| &l.text).hash(hasher);
    card.pending_line.as_ref().map(|l| &l.text).hash(hasher);
    card.evicted_lines.hash(hasher);
    card.collapsed.hash(hasher);
    match &card.status {
        ShellCardStatus::Running { .. } => 0_u8.hash(hasher),
        ShellCardStatus::Exited {
            exit_code,
            duration_ms,
        } => {
            1_u8.hash(hasher);
            exit_code.hash(hasher);
            duration_ms.hash(hasher);
        }
        ShellCardStatus::Cancelled { duration_ms } => {
            2_u8.hash(hasher);
            duration_ms.hash(hasher);
        }
        ShellCardStatus::SpawnFailed { error } => {
            3_u8.hash(hasher);
            error.hash(hasher);
        }
    }
}

#[derive(Debug, Clone)]
struct CachedEntry {
    fingerprint: ItemFingerprint,
    /// Wrapped line count, kept for every archived item so viewport math never needs the lines.
    line_count: usize,
    /// Rendered lines, retained only for items painted during the current frame.
    lines: Option<Vec<RenderedLine>>,
    /// Frame generation in which this entry was last requested.
    frame: u64,
    /// Whether `lines()` served this entry during the current frame.
    painted: bool,
}

/// Per-frame reused incremental cache keyed by `(TimelineItemId, render_width)`.
///
/// Line counts are tracked for every archived item, but rendered lines are kept only for items
/// actually painted. A long transcript therefore costs O(items) small records instead of
/// O(transcript) rendered lines, and the previous "clear everything at a fixed entry cap"
/// policy — which thrashed on long timelines and reset every cache hit after a resize — is gone:
/// entries for a superseded width are dropped when the width changes, and entries for removed
/// items are dropped at the end of each frame.
#[derive(Debug, Default)]
pub struct RenderCache {
    /// Next update for a visible tool timer, even with animations disabled.
    pub(crate) tool_refresh_at: Option<Instant>,
    entries: HashMap<(TimelineItemId, u16), CachedEntry>,
    width: Option<u16>,
    frame: u64,
}

impl RenderCache {
    /// Creates an empty [`RenderCache`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears all cached rendered lines.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.width = None;
    }

    /// Starts a render pass at `width`, discarding entries cached for a superseded width.
    ///
    /// Dropping other widths here replaces the old "clear everything at a fixed entry cap"
    /// policy, which both thrashed on long timelines and threw away every hit after a resize.
    pub fn begin_frame(&mut self, width: u16) {
        self.frame = self.frame.wrapping_add(1);
        if self.width != Some(width) {
            self.entries
                .retain(|&(_, entry_width), _| entry_width == width);
            self.width = Some(width);
        }
    }

    /// Returns the wrapped line count for `id`, rebuilding only when the item changed.
    ///
    /// Cached counts survive frames in which the item is off-screen, so viewport math never
    /// triggers a rebuild for content the user cannot see.
    pub(crate) fn line_count(
        &mut self,
        id: TimelineItemId,
        width: u16,
        fingerprint: ItemFingerprint,
        build: impl FnOnce() -> Vec<RenderedLine>,
    ) -> usize {
        let key = (id, width);
        if let Some(entry) = self.entries.get_mut(&key)
            && entry.fingerprint == fingerprint
        {
            entry.frame = self.frame;
            return entry.line_count;
        }
        let lines = build();
        let line_count = lines.len();
        self.entries.insert(
            key,
            CachedEntry {
                fingerprint,
                line_count,
                lines: Some(lines),
                frame: self.frame,
                painted: false,
            },
        );
        line_count
    }

    /// Returns rendered lines for a visible `id`, rebuilding when absent or stale.
    pub(crate) fn lines(
        &mut self,
        id: TimelineItemId,
        width: u16,
        fingerprint: ItemFingerprint,
        build: impl FnOnce() -> Vec<RenderedLine>,
    ) -> &[RenderedLine] {
        let key = (id, width);
        let reusable = self
            .entries
            .get(&key)
            .is_some_and(|entry| entry.fingerprint == fingerprint && entry.lines.is_some());
        if reusable {
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.frame = self.frame;
                entry.painted = true;
            }
        } else {
            let lines = build();
            self.entries.insert(
                key,
                CachedEntry {
                    fingerprint,
                    line_count: lines.len(),
                    lines: Some(lines),
                    frame: self.frame,
                    painted: true,
                },
            );
        }
        self.entries
            .get(&key)
            .and_then(|entry| entry.lines.as_deref())
            .unwrap_or_default()
    }

    /// Ends the current render pass, releasing payloads that are no longer needed.
    ///
    /// Entries not requested during this pass belong to items removed from the timeline and are
    /// dropped. Entries that were requested but never painted — off-screen blocks, whose counts
    /// are still needed for viewport math — keep their line count but release rendered lines, so
    /// markdown payloads stay bounded by roughly one viewport instead of the whole transcript.
    /// Single pass over the entry map: no per-entry scan of a painted-id list.
    pub fn end_frame(&mut self) {
        let frame = self.frame;
        self.entries.retain(|_, entry| {
            if entry.frame != frame {
                return false;
            }
            if entry.painted {
                entry.painted = false;
            } else {
                entry.lines = None;
            }
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::ui::widgets::selection::RenderedLine;

    use super::{ItemFingerprint, RenderCache};
    use crate::config::{ReadingAlignment, UiLanguage};
    use crate::contracts::TimelineItemId;

    fn fingerprint(tag: u64) -> ItemFingerprint {
        ItemFingerprint {
            alignment: ReadingAlignment::Left,
            language: UiLanguage::English,
            has_gutter: false,
            show_assistant_label: false,
            worker_compact: false,
            worker_summary: None,
            item_hash: tag,
        }
    }

    fn lines(text: &'static str) -> Vec<RenderedLine> {
        vec![RenderedLine::from(text)]
    }

    #[test]
    fn counts_persist_when_nothing_is_painted() {
        let mut cache = RenderCache::new();
        let id = TimelineItemId::new(1);
        cache.begin_frame(80);
        let mut built = 0_usize;
        let count = cache.line_count(id, 80, fingerprint(0), || {
            built += 1;
            lines("hello")
        });
        assert_eq!(count, 1);
        assert_eq!(built, 1);

        // Nothing was painted, so end_frame releases the payload but keeps the count.
        cache.end_frame();

        cache.begin_frame(80);
        let count = cache.line_count(id, 80, fingerprint(0), || {
            built += 1;
            lines("hello")
        });
        assert_eq!(count, 1);
        assert_eq!(built, 1, "cached count must not rebuild markdown");
    }

    #[test]
    fn long_timeline_never_wipes_the_cache() {
        let mut cache = RenderCache::new();
        cache.begin_frame(80);
        let mut built = 0_usize;
        // Well past the old 1024-entry clear-everything cliff.
        for raw in 1..=1500_u64 {
            let id = TimelineItemId::new(raw);
            cache.line_count(id, 80, fingerprint(0), || {
                built += 1;
                lines("x")
            });
        }
        assert_eq!(built, 1500, "every item built exactly once");

        cache.end_frame();

        // A second pass over the same items must be pure cache hits.
        cache.begin_frame(80);
        for raw in 1..=1500_u64 {
            let id = TimelineItemId::new(raw);
            cache.line_count(id, 80, fingerprint(0), || {
                built += 1;
                lines("x")
            });
        }
        assert_eq!(built, 1500, "no rebuilds on the following frame");
    }

    #[test]
    fn width_change_discards_stale_entries() {
        let mut cache = RenderCache::new();
        let id = TimelineItemId::new(1);
        cache.begin_frame(80);
        cache.line_count(id, 80, fingerprint(0), || lines("wide"));
        cache.end_frame();

        cache.begin_frame(40);
        let mut rebuilt = false;
        let count = cache.line_count(id, 40, fingerprint(0), || {
            rebuilt = true;
            lines("narrow")
        });
        assert!(rebuilt, "new width must render again");
        assert_eq!(count, 1);
    }

    #[test]
    fn removed_items_are_dropped_at_frame_end() {
        let mut cache = RenderCache::new();
        let keep = TimelineItemId::new(1);
        let gone = TimelineItemId::new(2);

        // Frame 1: both items are still in the timeline.
        cache.begin_frame(80);
        cache.line_count(keep, 80, fingerprint(0), || lines("a"));
        cache.line_count(gone, 80, fingerprint(1), || lines("b"));
        cache.end_frame();

        // Frame 2: `gone` was removed, so layout never asks for it again.
        cache.begin_frame(80);
        cache.line_count(keep, 80, fingerprint(0), || lines("a"));
        cache.end_frame();

        // Frame 3: requesting it again must miss, proving the entry did not linger.
        cache.begin_frame(80);
        let mut rebuilt = false;
        cache.line_count(gone, 80, fingerprint(1), || {
            rebuilt = true;
            lines("b")
        });
        assert!(rebuilt, "removed item must not linger in the cache");
    }

    #[test]
    fn off_screen_items_release_lines_but_keep_count() {
        let mut cache = RenderCache::new();
        let id = TimelineItemId::new(1);

        // Frame 1: the item is on screen, so its rendered lines are retained.
        cache.begin_frame(80);
        cache.line_count(id, 80, fingerprint(0), || lines("a"));
        let mut rebuilt_payload = false;
        cache.lines(id, 80, fingerprint(0), || {
            rebuilt_payload = true;
            lines("a")
        });
        assert!(!rebuilt_payload, "painted lines must reuse the count build");
        cache.end_frame();

        // Frame 2: still in the timeline (count requested) but scrolled out of view, so
        // end_frame drops the rendered payload.
        cache.begin_frame(80);
        let mut rebuilt_count = false;
        cache.line_count(id, 80, fingerprint(0), || {
            rebuilt_count = true;
            lines("a")
        });
        assert!(
            !rebuilt_count,
            "count must stay cached for off-screen items"
        );
        cache.end_frame();

        // Frame 3: the count is still a hit, and asking for lines rebuilds only the payload.
        cache.begin_frame(80);
        let mut rebuilt_count = false;
        let count = cache.line_count(id, 80, fingerprint(0), || {
            rebuilt_count = true;
            lines("a")
        });
        assert_eq!(count, 1);
        assert!(!rebuilt_count, "count must stay cached");
        let mut rebuilt = false;
        cache.lines(id, 80, fingerprint(0), || {
            rebuilt = true;
            lines("a")
        });
        assert!(rebuilt, "released payload must be rebuilt on demand");
    }

    #[test]
    fn fingerprint_change_rebuilds_and_reports_new_count() {
        let mut cache = RenderCache::new();
        let id = TimelineItemId::new(1);
        cache.begin_frame(80);
        assert_eq!(cache.line_count(id, 80, fingerprint(0), || lines("one")), 1);
        assert_eq!(
            cache.line_count(id, 80, fingerprint(1), || vec![
                RenderedLine::from("one"),
                RenderedLine::from("two")
            ]),
            2,
            "stale entry must be rebuilt with the new line count"
        );
    }
}
