//! Bounded Cache-Aside `SessionHistoryCache` with isolated child-session slots.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use vela_protocol::SessionId;
use vela_protocol::contracts::session::{
    HistoryEntry, HistoryItem, SessionLoadResult, SessionMeta,
};

/// Latest compaction summary anchor attached to a cached session snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompactionAnchor {
    pub(crate) compacted_until_seq: u64,
    pub(crate) summary: String,
}

/// Immutable point-in-time snapshot of a cached session's effective history.
#[derive(Debug, Clone)]
pub(crate) struct SessionSnapshot {
    pub(crate) prompt: Option<Arc<vela_protocol::contracts::context::SessionPrompt>>,
    pub(crate) meta: Arc<SessionMeta>,
    pub(crate) latest_seq: u64,
    pub(crate) masked_until_seq: Option<u64>,
    pub(crate) compaction: Option<CompactionAnchor>,
    pub(crate) entries: Vec<Arc<HistoryEntry>>,
}

impl SessionSnapshot {
    pub(crate) fn is_sub_session(&self) -> bool {
        self.meta.parent_session_id.is_some()
    }

    pub(crate) fn from_load_result(result: SessionLoadResult) -> Self {
        let mut compaction: Option<CompactionAnchor> = None;
        let mut masked_until_seq: Option<u64> = None;
        let mut entries = Vec::with_capacity(result.entries.len());

        for entry in result.entries {
            match entry.item {
                HistoryItem::Compaction {
                    compacted_until_seq,
                    summary,
                    ..
                } => {
                    compaction = Some(CompactionAnchor {
                        compacted_until_seq,
                        summary,
                    });
                }
                HistoryItem::ObservationMask {
                    masked_until_seq: seq,
                    ..
                } => {
                    masked_until_seq = Some(masked_until_seq.map_or(seq, |prev| prev.max(seq)));
                }
                HistoryItem::UserMessage { .. } | HistoryItem::Step(_) => {
                    entries.push(Arc::new(entry));
                }
            }
        }

        if let Some(comp) = &compaction
            && let Some(mask_seq) = masked_until_seq
            && mask_seq <= comp.compacted_until_seq
        {
            masked_until_seq = None;
        }

        Self {
            prompt: result.prompt,
            meta: Arc::new(result.meta),
            latest_seq: result.latest_seq,
            masked_until_seq,
            compaction,
            entries,
        }
    }

    fn matches_expected(&self, expected_seq: u64, delta: Option<&HistoryEntry>) -> bool {
        match delta {
            Some(entry) => entry.seq == self.latest_seq + 1 && expected_seq == entry.seq,
            None => expected_seq == self.latest_seq,
        }
    }

    fn apply_delta(&mut self, entry: HistoryEntry) {
        self.latest_seq = entry.seq;
        match entry.item {
            HistoryItem::ObservationMask {
                masked_until_seq, ..
            } => {
                self.masked_until_seq = Some(
                    self.masked_until_seq
                        .map_or(masked_until_seq, |prev| prev.max(masked_until_seq)),
                );
            }
            HistoryItem::Compaction {
                compacted_until_seq,
                summary,
                ..
            } => {
                self.apply_compaction_anchor(compacted_until_seq, summary);
            }
            HistoryItem::UserMessage { .. } | HistoryItem::Step(_) => {
                self.entries.push(Arc::new(entry));
            }
        }
    }

    pub(crate) fn apply_compaction_anchor(&mut self, compacted_until_seq: u64, summary: String) {
        self.compaction = Some(CompactionAnchor {
            compacted_until_seq,
            summary,
        });
        self.entries.retain(|entry| entry.seq > compacted_until_seq);
        if let Some(mask_seq) = self.masked_until_seq
            && mask_seq <= compacted_until_seq
        {
            self.masked_until_seq = None;
        }
    }
}

#[derive(Debug)]
struct LruPartition {
    capacity: usize,
    order: VecDeque<SessionId>,
    entries: HashMap<SessionId, SessionSnapshot>,
}

impl LruPartition {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            order: VecDeque::new(),
            entries: HashMap::new(),
        }
    }

    fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity.max(1);
        self.evict_excess();
    }

    fn get_mut_touch(&mut self, session_id: &SessionId) -> Option<&mut SessionSnapshot> {
        if !self.entries.contains_key(session_id) {
            return None;
        }
        self.touch(session_id);
        self.entries.get_mut(session_id)
    }

    fn insert(&mut self, session_id: &SessionId, snapshot: SessionSnapshot) {
        self.entries.insert(session_id.clone(), snapshot);
        self.touch(session_id);
        self.evict_excess();
    }

    fn remove(&mut self, session_id: &SessionId) -> bool {
        let removed = self.entries.remove(session_id).is_some();
        if removed {
            self.order.retain(|id| id != session_id);
        }
        removed
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn touch(&mut self, session_id: &SessionId) {
        self.order.retain(|id| id != session_id);
        self.order.push_back(session_id.clone());
    }

    fn evict_excess(&mut self) {
        while self.entries.len() > self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

/// Cache-Aside session history store isolating single-level sub-sessions from root LRU.
#[derive(Debug)]
pub(crate) struct SessionHistoryCache {
    root_lru: LruPartition,
    sub_lru: LruPartition,
}

impl SessionHistoryCache {
    pub(crate) fn new(root_capacity: usize, sub_capacity: usize) -> Self {
        Self {
            root_lru: LruPartition::new(root_capacity),
            sub_lru: LruPartition::new(sub_capacity),
        }
    }

    pub(crate) fn set_root_capacity(&mut self, root_capacity: usize) {
        self.root_lru.set_capacity(root_capacity);
    }

    pub(crate) fn counts(&self) -> (usize, usize) {
        (self.root_lru.len(), self.sub_lru.len())
    }

    pub(crate) fn try_hit_and_apply(
        &mut self,
        session_id: &SessionId,
        expected_seq: u64,
        committed_delta: Option<&HistoryEntry>,
    ) -> Option<SessionSnapshot> {
        if let Some(snapshot) = self.root_lru.get_mut_touch(session_id) {
            return apply_if_continuous(snapshot, expected_seq, committed_delta);
        }
        if let Some(snapshot) = self.sub_lru.get_mut_touch(session_id) {
            return apply_if_continuous(snapshot, expected_seq, committed_delta);
        }
        None
    }

    pub(crate) fn insert_loaded(&mut self, result: SessionLoadResult) -> SessionSnapshot {
        let session_id = result.meta.session_id.clone();
        let snapshot = SessionSnapshot::from_load_result(result);
        if snapshot.is_sub_session() {
            self.root_lru.remove(&session_id);
            self.sub_lru.insert(&session_id, snapshot.clone());
        } else {
            self.sub_lru.remove(&session_id);
            self.root_lru.insert(&session_id, snapshot.clone());
        }
        snapshot
    }

    pub(crate) fn set_prompt(
        &mut self,
        id: &SessionId,
        seq: u64,
        prompt: Arc<vela_protocol::contracts::context::SessionPrompt>,
    ) {
        if let Some(s) = self.get_mut(id)
            && s.latest_seq == seq
        {
            s.prompt = Some(prompt);
        }
    }

    pub(crate) fn apply_saved_mask(
        &mut self,
        session_id: &SessionId,
        masked_until_seq: u64,
        new_seq: u64,
    ) -> Option<SessionSnapshot> {
        let snapshot = self.get_mut(session_id)?;
        if new_seq != snapshot.latest_seq + 1 {
            self.invalidate(session_id);
            return None;
        }
        snapshot.latest_seq = new_seq;
        snapshot.masked_until_seq = Some(
            snapshot
                .masked_until_seq
                .map_or(masked_until_seq, |prev| prev.max(masked_until_seq)),
        );
        Some(snapshot.clone())
    }

    pub(crate) fn apply_saved_compaction(
        &mut self,
        session_id: &SessionId,
        compacted_until_seq: u64,
        summary: String,
        new_seq: u64,
    ) -> Option<SessionSnapshot> {
        let snapshot = self.get_mut(session_id)?;
        if new_seq != snapshot.latest_seq + 1 {
            self.invalidate(session_id);
            return None;
        }
        snapshot.latest_seq = new_seq;
        snapshot.apply_compaction_anchor(compacted_until_seq, summary);
        Some(snapshot.clone())
    }

    pub(crate) fn invalidate(&mut self, session_id: &SessionId) -> bool {
        let r = self.root_lru.remove(session_id);
        let s = self.sub_lru.remove(session_id);
        r || s
    }

    fn get_mut(&mut self, session_id: &SessionId) -> Option<&mut SessionSnapshot> {
        self.root_lru
            .get_mut_touch(session_id)
            .or_else(|| self.sub_lru.get_mut_touch(session_id))
    }
}

fn apply_if_continuous(
    snapshot: &mut SessionSnapshot,
    expected_seq: u64,
    committed_delta: Option<&HistoryEntry>,
) -> Option<SessionSnapshot> {
    if !snapshot.matches_expected(expected_seq, committed_delta) {
        return None;
    }
    if let Some(delta) = committed_delta {
        snapshot.apply_delta(delta.clone());
    }
    Some(snapshot.clone())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::SystemTime;

    use vela_protocol::contracts::session::{SessionLoadResult, SessionMeta};
    use vela_protocol::{ConversationMessage, RunId, SessionId};

    use super::*;

    fn sid(raw: &str) -> SessionId {
        SessionId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
    }

    fn rid(raw: &str) -> RunId {
        RunId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
    }

    fn make_meta(session: &str, parent: Option<&str>) -> SessionMeta {
        let now = SystemTime::now();
        SessionMeta {
            busy_elsewhere: false,
            session_id: sid(session),
            title: None,
            folder_id: None,
            root_session_id: sid(parent.unwrap_or(session)),
            parent_session_id: parent.map(sid),
            parent_run_id: None,
            working_directory: PathBuf::from("/tmp"),
            default_profile_id: None,
            next_seq: 1,
            created_at: now,
            updated_at: now,
            deleted_at: None,
            trash_batch_id: None,
        }
    }

    fn user_entry(seq: u64, text: &str) -> HistoryEntry {
        HistoryEntry {
            seq,
            item: HistoryItem::UserMessage {
                run_id: rid("run-1"),
                message: ConversationMessage::user_text(text),
                created_at: SystemTime::now(),
            },
        }
    }

    #[test]
    fn continuous_delta_hits_without_reload_and_sub_session_isolated() {
        let mut cache = SessionHistoryCache::new(2, 1);
        let root_a = SessionLoadResult {
            prompt: None,
            meta: make_meta("root-a", None),
            latest_seq: 1,
            latest_run: None,
            entries: vec![user_entry(1, "hi")],
        };
        cache.insert_loaded(root_a);
        let root_b = SessionLoadResult {
            prompt: None,
            meta: make_meta("root-b", None),
            latest_seq: 1,
            latest_run: None,
            entries: vec![user_entry(1, "b")],
        };
        cache.insert_loaded(root_b);

        // Sub-session must not evict root-a or root-b.
        let sub_1 = SessionLoadResult {
            prompt: None,
            meta: make_meta("sub-1", Some("root-a")),
            latest_seq: 1,
            latest_run: None,
            entries: vec![user_entry(1, "sub")],
        };
        cache.insert_loaded(sub_1);
        assert_eq!(cache.counts(), (2, 1));

        let delta = user_entry(2, "next");
        let hit = cache.try_hit_and_apply(&sid("root-a"), 2, Some(&delta));
        assert!(hit.is_some());
        assert_eq!(hit.as_ref().map(|s| s.latest_seq), Some(2));
        assert_eq!(hit.as_ref().map(|s| s.entries.len()), Some(2));

        // Non-continuous seq misses cache.
        assert!(cache.try_hit_and_apply(&sid("root-a"), 4, None).is_none());
    }
}
