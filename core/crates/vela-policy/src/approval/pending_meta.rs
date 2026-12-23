//! Pending metadata/config reconciliation queue for `PolicyCheck` batches.

use std::collections::VecDeque;

use super::CheckReply;
use vela_protocol::contracts::policy::PolicyCheck;
use vela_protocol::{BusError, PolicyMode, RunId, SystemError, TraceContext};

/// A `PolicyCheck` batch suspended while waiting for `ConfigGetPolicyRules` or `ToolList`.
pub(crate) struct PendingMetadataBatch {
    pub(crate) trace: TraceContext,
    pub(crate) request: PolicyCheck,
    pub(crate) reply: CheckReply,
    pub(crate) waiting_for_config: bool,
    pub(crate) waiting_for_tools: bool,
    pub(crate) tools_refreshed: bool,
}

/// Queue of `PolicyCheck` batches waiting for external metadata or static rule sync.
#[derive(Default)]
pub(crate) struct PendingMetadata {
    batches: VecDeque<PendingMetadataBatch>,
}

impl PendingMetadata {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn push(&mut self, batch: PendingMetadataBatch) {
        self.batches.push_back(batch);
    }

    pub(crate) fn len(&self) -> usize {
        self.batches.len()
    }

    pub(crate) fn update_mode(&mut self, run_id: &RunId, mode: PolicyMode) {
        for batch in &mut self.batches {
            if batch.trace.run_id.as_ref() == Some(run_id) {
                batch.request.policy_mode = mode;
            }
        }
    }

    pub(crate) fn on_config_synced(&mut self, revision: u64) -> Vec<PendingMetadataBatch> {
        let mut ready = Vec::new();
        let mut remaining = VecDeque::with_capacity(self.batches.len());
        while let Some(mut batch) = self.batches.pop_front() {
            // A stale configuration response must not cause a tight refresh loop.
            if batch.reply.plan().is_some() && batch.request.expected_config_revision > revision {
                batch
                    .reply
                    .reject(vela_protocol::contracts::filesystem::stale_filesystem());
                continue;
            }
            batch.waiting_for_config = false;
            if batch.waiting_for_tools {
                remaining.push_back(batch);
            } else {
                ready.push(batch);
            }
        }
        self.batches = remaining;
        ready
    }

    pub(crate) fn on_config_failed(&mut self, err: &SystemError) -> Vec<PendingMetadataBatch> {
        let mut non_config = VecDeque::new();
        let ready = Vec::new();
        while let Some(batch) = self.batches.pop_front() {
            if batch.waiting_for_config {
                batch.reply.reply(Err(err.clone()));
            } else {
                non_config.push_back(batch);
            }
        }
        self.batches = non_config;
        ready
    }

    pub(crate) fn on_tools_refreshed(&mut self) -> Vec<PendingMetadataBatch> {
        let mut ready = Vec::new();
        let mut remaining = VecDeque::with_capacity(self.batches.len());
        while let Some(mut batch) = self.batches.pop_front() {
            if batch.waiting_for_tools {
                batch.waiting_for_tools = false;
                batch.tools_refreshed = true;
            }
            if !batch.waiting_for_config && !batch.waiting_for_tools {
                ready.push(batch);
            } else {
                remaining.push_back(batch);
            }
        }
        self.batches = remaining;
        ready
    }

    pub(crate) fn on_tools_failed(&mut self, err: &SystemError) {
        let mut remaining = VecDeque::new();
        while let Some(batch) = self.batches.pop_front() {
            if batch.waiting_for_tools {
                batch.reply.reply(Err(err.clone()));
            } else {
                remaining.push_back(batch);
            }
        }
        self.batches = remaining;
    }

    pub(crate) fn cancel_run(&mut self, run_id: &RunId) -> u64 {
        let mut cancelled = 0_u64;
        let mut remaining = VecDeque::with_capacity(self.batches.len());
        while let Some(batch) = self.batches.pop_front() {
            if batch.trace.run_id.as_ref() == Some(run_id) {
                cancelled += 1;
                batch
                    .reply
                    .reply(Err(SystemError::BusError(BusError::MailboxClosed {
                        target: "policy-run-cancelled".to_owned(),
                    })));
            } else {
                remaining.push_back(batch);
            }
        }
        self.batches = remaining;
        cancelled
    }

    pub(crate) fn cancel_all(&mut self) -> u64 {
        let mut cancelled = 0_u64;
        while let Some(batch) = self.batches.pop_front() {
            cancelled += 1;
            batch
                .reply
                .reply(Err(SystemError::BusError(BusError::MailboxClosed {
                    target: "policy-shutting-down".to_owned(),
                })));
        }
        cancelled
    }
}
