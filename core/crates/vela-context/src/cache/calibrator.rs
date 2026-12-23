//! Real-usage `TokenCalibrator` tracking per-session `input_tokens` baselines and incremental deltas.

use std::collections::{HashMap, VecDeque};

use vela_protocol::{SessionId, TokenUsage};

/// Immutable snapshot of calibration state passed to `ContextWorker` for prompt budgeting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CalibrationSnapshot {
    pub(crate) baseline_seq: u64,
    pub(crate) actual_input_tokens: u64,
    pub(crate) baseline_raw_tokens: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SessionCalibration {
    baseline: Option<CalibrationSnapshot>,
    last_estimate: Option<(u64, u64)>,
}

#[derive(Debug)]
struct CalibratorPartition {
    capacity: usize,
    order: VecDeque<SessionId>,
    entries: HashMap<SessionId, SessionCalibration>,
}

impl CalibratorPartition {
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

    fn get(&self, session_id: &SessionId) -> Option<&SessionCalibration> {
        self.entries.get(session_id)
    }

    fn upsert(&mut self, session_id: &SessionId, value: SessionCalibration) {
        self.entries.insert(session_id.clone(), value);
        self.order.retain(|id| id != session_id);
        self.order.push_back(session_id.clone());
        self.evict_excess();
    }

    fn remove(&mut self, session_id: &SessionId) {
        if self.entries.remove(session_id).is_some() {
            self.order.retain(|id| id != session_id);
        }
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

/// Tracks real `TokenUsage.input_tokens` per session to calibrate incremental token estimates.
#[derive(Debug)]
pub(crate) struct TokenCalibrator {
    root: CalibratorPartition,
    sub: CalibratorPartition,
}

impl TokenCalibrator {
    pub(crate) fn new(root_capacity: usize, sub_capacity: usize) -> Self {
        Self {
            root: CalibratorPartition::new(root_capacity),
            sub: CalibratorPartition::new(sub_capacity),
        }
    }

    pub(crate) fn set_root_capacity(&mut self, root_capacity: usize) {
        self.root.set_capacity(root_capacity);
    }

    /// Updates calibration baseline from `last_usage` if newer than stored baseline.
    /// Returns the absolute calibration error when matching an earlier estimate.
    pub(crate) fn observe_usage(
        &mut self,
        session_id: &SessionId,
        is_sub_session: bool,
        usage: Option<TokenUsage>,
        usage_seq: Option<u64>,
    ) -> Option<u64> {
        let (Some(u), Some(seq)) = (usage, usage_seq) else {
            return None;
        };
        let part = if is_sub_session {
            &mut self.sub
        } else {
            &mut self.root
        };
        let mut entry = part.get(session_id).copied().unwrap_or(SessionCalibration {
            baseline: None,
            last_estimate: None,
        });

        let abs_err = entry.last_estimate.and_then(|(est_seq, est_tokens)| {
            (est_seq == seq).then(|| u.input_tokens.abs_diff(est_tokens))
        });

        let baseline_raw_tokens = entry
            .last_estimate
            .filter(|(est_seq, _)| *est_seq == seq)
            .map_or(u.input_tokens, |(_, est_tokens)| est_tokens);

        entry.baseline = Some(CalibrationSnapshot {
            baseline_seq: seq,
            actual_input_tokens: u.input_tokens,
            baseline_raw_tokens,
        });
        part.upsert(session_id, entry);
        abs_err
    }

    pub(crate) fn baseline_for(
        &self,
        session_id: &SessionId,
        is_sub_session: bool,
    ) -> Option<CalibrationSnapshot> {
        let part = if is_sub_session {
            &self.sub
        } else {
            &self.root
        };
        part.get(session_id).and_then(|entry| entry.baseline)
    }

    pub(crate) fn record_estimate(
        &mut self,
        session_id: &SessionId,
        is_sub_session: bool,
        seq: u64,
        estimated_tokens: u64,
    ) {
        let part = if is_sub_session {
            &mut self.sub
        } else {
            &mut self.root
        };
        let mut entry = part.get(session_id).copied().unwrap_or(SessionCalibration {
            baseline: None,
            last_estimate: None,
        });
        entry.last_estimate = Some((seq, estimated_tokens));
        part.upsert(session_id, entry);
    }

    pub(crate) fn invalidate(&mut self, session_id: &SessionId) {
        self.root.remove(session_id);
        self.sub.remove(session_id);
    }
}
