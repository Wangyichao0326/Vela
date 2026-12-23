//! In-flight `ContextAssemble` state machines indexed by pending ID and correlation ID.

use std::collections::HashMap;

use tokio_util::sync::CancellationToken;
use vela_bus::ReplyHandle;
use vela_protocol::contracts::context::{AssembleStats, ContextAssemble, ModelInput};
use vela_protocol::{BusError, MessageId, RunId, SystemError, TraceContext};

use crate::assembler::mask::MaskPlan;
use crate::cache::SessionSnapshot;

#[derive(Debug, Clone, Default)]
pub(crate) struct DepWaiters {
    pub(crate) session_msg_id: Option<MessageId>,
    pub(crate) waiting_config: bool,
    pub(crate) waiting_tools: bool,
    pub(crate) waiting_models: bool,
}

impl DepWaiters {
    pub(crate) const fn is_waiting(&self) -> bool {
        self.session_msg_id.is_some()
            || self.waiting_config
            || self.waiting_tools
            || self.waiting_models
    }
}

pub(crate) enum PendingPhase {
    WaitingDeps(DepWaiters),
    Computing {
        dispatch_id: u64,
    },
    SavingPrompt {
        prompt: std::sync::Arc<vela_protocol::contracts::context::SessionPrompt>,
        outcome: Box<crate::assembler::AssemblyOutcome>,
    },
    SavingMask {
        plan: MaskPlan,
    },
    Compacting {
        target_until_seq: u64,
    },
    SavingCompaction {
        target_until_seq: u64,
        summary: String,
    },
}

pub(crate) struct PendingAssemble {
    pub(crate) pending_id: u64,
    pub(crate) trace: TraceContext,
    pub(crate) request: ContextAssemble,
    pub(crate) reply: ReplyHandle<Result<ModelInput, SystemError>>,
    pub(crate) child_token: CancellationToken,
    pub(crate) session: Option<SessionSnapshot>,
    pub(crate) stats: AssembleStats,
    pub(crate) phase: PendingPhase,
}

#[derive(Default)]
pub(crate) struct PendingAssembles {
    next_id: u64,
    entries: HashMap<u64, PendingAssemble>,
    by_correlation: HashMap<MessageId, u64>,
}

impl PendingAssembles {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn allocate_id(&mut self) -> u64 {
        self.next_id = self.next_id.saturating_add(1);
        self.next_id
    }

    pub(crate) fn insert(&mut self, entry: PendingAssemble) {
        self.entries.insert(entry.pending_id, entry);
    }

    pub(crate) fn bind_correlation(&mut self, msg_id: MessageId, pending_id: u64) {
        self.by_correlation.insert(msg_id, pending_id);
    }

    pub(crate) fn take_by_id(&mut self, pending_id: u64) -> Option<PendingAssemble> {
        let entry = self.entries.remove(&pending_id)?;
        self.by_correlation.retain(|_, pid| *pid != pending_id);
        Some(entry)
    }

    pub(crate) fn take_by_correlation(&mut self, msg_id: MessageId) -> Option<PendingAssemble> {
        let pending_id = self.by_correlation.remove(&msg_id)?;
        self.take_by_id(pending_id)
    }

    pub(crate) fn get_mut(&mut self, pending_id: u64) -> Option<&mut PendingAssemble> {
        self.entries.get_mut(&pending_id)
    }

    pub(crate) fn drain_ready_on_config(&mut self) -> Vec<u64> {
        let mut ready = Vec::new();
        for (&pid, entry) in &mut self.entries {
            if let PendingPhase::WaitingDeps(waiters) = &mut entry.phase
                && waiters.waiting_config
            {
                waiters.waiting_config = false;
                if !waiters.is_waiting() {
                    ready.push(pid);
                }
            }
        }
        ready
    }

    pub(crate) fn drain_waiting_config_failed(&mut self) -> Vec<PendingAssemble> {
        let ids: Vec<u64> = self
            .entries
            .iter()
            .filter_map(|(&pid, entry)| match &entry.phase {
                PendingPhase::WaitingDeps(w) if w.waiting_config => Some(pid),
                _ => None,
            })
            .collect();
        ids.into_iter()
            .filter_map(|id| self.take_by_id(id))
            .collect()
    }

    pub(crate) fn drain_ready_on_tools(&mut self) -> Vec<u64> {
        let mut ready = Vec::new();
        for (&pid, entry) in &mut self.entries {
            if let PendingPhase::WaitingDeps(waiters) = &mut entry.phase
                && waiters.waiting_tools
            {
                waiters.waiting_tools = false;
                if !waiters.is_waiting() {
                    ready.push(pid);
                }
            }
        }
        ready
    }

    pub(crate) fn drain_waiting_tools_failed(&mut self) -> Vec<PendingAssemble> {
        let ids: Vec<u64> = self
            .entries
            .iter()
            .filter_map(|(&pid, entry)| match &entry.phase {
                PendingPhase::WaitingDeps(w) if w.waiting_tools => Some(pid),
                _ => None,
            })
            .collect();
        ids.into_iter()
            .filter_map(|id| self.take_by_id(id))
            .collect()
    }

    pub(crate) fn drain_ready_on_models(&mut self) -> Vec<u64> {
        let mut ready = Vec::new();
        for (&pid, entry) in &mut self.entries {
            if let PendingPhase::WaitingDeps(waiters) = &mut entry.phase
                && waiters.waiting_models
            {
                waiters.waiting_models = false;
                if !waiters.is_waiting() {
                    ready.push(pid);
                }
            }
        }
        ready
    }

    pub(crate) fn drain_waiting_models_failed(&mut self) -> Vec<PendingAssemble> {
        let ids: Vec<u64> = self
            .entries
            .iter()
            .filter_map(|(&pid, entry)| match &entry.phase {
                PendingPhase::WaitingDeps(w) if w.waiting_models => Some(pid),
                _ => None,
            })
            .collect();
        ids.into_iter()
            .filter_map(|id| self.take_by_id(id))
            .collect()
    }

    pub(crate) fn cancel_run(&mut self, run_id: &RunId) -> (usize, Vec<u64>) {
        let ids: Vec<u64> = self
            .entries
            .iter()
            .filter_map(|(&pid, entry)| {
                let matches_run = entry.trace.run_id.as_ref() == Some(run_id);
                (matches_run || entry.request.cancellation.is_cancelled()).then_some(pid)
            })
            .collect();
        self.cancel_ids(&ids, "context-cancelled")
    }

    pub(crate) fn cancel_all(&mut self, reason: &str) -> (usize, Vec<u64>) {
        let ids: Vec<u64> = self.entries.keys().copied().collect();
        self.cancel_ids(&ids, reason)
    }

    fn cancel_ids(&mut self, ids: &[u64], reason: &str) -> (usize, Vec<u64>) {
        let mut cancelled_count = 0usize;
        let mut cancelled_dispatches = Vec::new();
        for &pid in ids {
            if let Some(entry) = self.take_by_id(pid) {
                cancelled_count += 1;
                entry.child_token.cancel();
                if let PendingPhase::Computing { dispatch_id } = entry.phase {
                    cancelled_dispatches.push(dispatch_id);
                }
                entry
                    .reply
                    .reply(Err(SystemError::BusError(BusError::MailboxClosed {
                        target: reason.to_owned(),
                    })));
            }
        }
        (cancelled_count, cancelled_dispatches)
    }
}
