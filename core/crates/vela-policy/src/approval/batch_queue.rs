//! Sequential human approval queue (`PendingApprovals`) and same-batch grant reuse.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use super::CheckReply;
use uuid::Uuid;
use vela_protocol::contracts::policy::{
    ApprovalRequired, ApprovalSubmitError, PendingApprovalItem, PolicyCheck, ToolCallVerdict,
};
use vela_protocol::{
    ApprovalId, ApprovalScope, BusError, PolicyMode, RunId, SessionId, SystemError, ToolCall,
    ToolRiskLevel, TraceContext,
};

use crate::cache::SessionGrantCache;
use crate::rules::ValidatedDecision;

/// Single tool call inside a batch awaiting human confirmation.
#[derive(Debug, Clone)]
pub(crate) struct QueuedApprovalEntry {
    pub(crate) slot_index: usize,
    pub(crate) call: ToolCall,
    pub(crate) risk_level: ToolRiskLevel,
    pub(crate) risk: crate::rules::Risk,
    pub(crate) reason: String,
    pub(crate) args_summary: String,
    pub(crate) suggested_scopes: Vec<ApprovalScope>,
}

struct ActivePrompt {
    approval_id: ApprovalId,
    entry: QueuedApprovalEntry,
}

struct PendingBatch {
    batch_id: u64,
    trace: TraceContext,
    root_session_id: SessionId,
    session_id: SessionId,
    run_id: RunId,
    request: PolicyCheck,
    validating: bool,
    verdicts: Vec<Option<ToolCallVerdict>>,
    human_verdicts: HumanVerdicts,
    current: ActivePrompt,
    remaining: VecDeque<QueuedApprovalEntry>,
    reply: CheckReply,
}

/// Snapshot of an active pending approval extracted for worker-thread scope validation.
pub(crate) struct PendingSubmitTarget {
    pub(crate) current: QueuedApprovalEntry,
    pub(crate) mode: PolicyMode,
    pub(crate) working_directory: PathBuf,
    pub(crate) remaining_calls: VecDeque<QueuedApprovalEntry>,
}

/// Input bundle for registering a new approval-waiting batch.
pub(crate) struct BatchEnqueueRequest {
    pub(crate) trace: TraceContext,
    pub(crate) request: PolicyCheck,
    pub(crate) verdicts: Vec<Option<ToolCallVerdict>>,
    pub(crate) human_verdicts: HumanVerdicts,
    pub(crate) ask_entries: VecDeque<QueuedApprovalEntry>,
    pub(crate) reply: CheckReply,
}

pub(crate) type HumanVerdicts = HashMap<usize, ToolCallVerdict>;

pub(crate) struct BatchRecheck {
    pub(crate) trace: TraceContext,
    pub(crate) request: PolicyCheck,
    pub(crate) human_verdicts: HumanVerdicts,
    pub(crate) approval_id: ApprovalId,
    pub(crate) reply: CheckReply,
}

/// Outcome returned after applying a validated decision.
pub(crate) enum SubmitOutcome {
    /// Batch still has remaining `AskUser` entries; broadcast the next [`ApprovalRequired`].
    NextPrompt {
        trace: TraceContext,
        event: ApprovalRequired,
    },
    /// Batch completed; deliver final `PolicyCheckReply`.
    BatchComplete {
        reply: CheckReply,
        verdicts: Vec<ToolCallVerdict>,
    },
}

/// Summary of a committed batch submission before advancing.
pub(crate) struct SubmitResult {
    pub(crate) batch_reused_count: u64,
    pub(crate) denied: bool,
    pub(crate) outcome: SubmitOutcome,
}

/// Manages all batches suspended for human approval, keyed by active `ApprovalId`.
#[derive(Default)]
pub(crate) struct PendingApprovals {
    next_batch_id: u64,
    batches: HashMap<u64, PendingBatch>,
    by_approval_id: HashMap<ApprovalId, u64>,
}

impl PendingApprovals {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn len(&self) -> usize {
        self.batches.len()
    }

    /// Registers a new batch with ≥ 1 `AskUser` entries and returns the first [`ApprovalRequired`].
    pub(crate) fn enqueue_batch(
        &mut self,
        mut req: BatchEnqueueRequest,
    ) -> Option<(TraceContext, ApprovalRequired)> {
        let first = req.ask_entries.pop_front()?;
        let Ok(approval_id) = allocate_approval_id() else {
            req.reply
                .reply(Err(SystemError::BusError(BusError::MailboxClosed {
                    target: "policy-approval-id".to_owned(),
                })));
            return None;
        };
        let Ok((root_session_id, session_id, run_id)) = resolve_trace_ids(&req.trace) else {
            req.reply
                .reply(Err(SystemError::BusError(BusError::MailboxClosed {
                    target: "policy-trace-ids".to_owned(),
                })));
            return None;
        };

        let batch_id = self.allocate_batch_id();
        let event = build_approval_required(&approval_id, &first);
        let trace = req.trace;
        let batch = PendingBatch {
            batch_id,
            trace: trace.clone(),
            root_session_id,
            session_id,
            run_id,
            request: req.request,
            validating: false,
            verdicts: req.verdicts,
            human_verdicts: req.human_verdicts,
            current: ActivePrompt {
                approval_id: approval_id.clone(),
                entry: first,
            },
            remaining: req.ask_entries,
            reply: req.reply,
        };
        self.by_approval_id.insert(approval_id, batch_id);
        self.batches.insert(batch_id, batch);
        Some((trace, event))
    }

    /// Lists all active (currently displayed) pending approvals beneath `root_session_id`.
    pub(crate) fn list_pending(&mut self, root_session_id: &SessionId) -> Vec<PendingApprovalItem> {
        self.purge_cancelled_tokens();
        let mut items: Vec<PendingApprovalItem> = self
            .batches
            .values()
            .filter(|b| &b.root_session_id == root_session_id)
            .map(|b| PendingApprovalItem {
                approval_id: b.current.approval_id.clone(),
                session_id: b.session_id.clone(),
                run_id: b.run_id.clone(),
                tool_call_id: b.current.entry.call.id.clone(),
                tool_name: b.current.entry.call.name.clone(),
                risk_level: b.current.entry.risk_level,
                reason: b.current.entry.reason.clone(),
                args_summary: b.current.entry.args_summary.clone(),
                suggested_scopes: b.current.entry.suggested_scopes.clone(),
            })
            .collect();
        items.sort_by(|a, b| a.approval_id.cmp(&b.approval_id));
        items
    }

    /// Marks `approval_id` as validating on `PolicyWorker` and returns data needed for validation.
    pub(crate) fn begin_submit(
        &mut self,
        approval_id: &ApprovalId,
    ) -> Result<PendingSubmitTarget, ApprovalSubmitError> {
        self.purge_cancelled_tokens();
        let Some(&batch_id) = self.by_approval_id.get(approval_id) else {
            return Err(ApprovalSubmitError::NotFoundOrExpired(approval_id.clone()));
        };
        let Some(batch) = self.batches.get_mut(&batch_id) else {
            return Err(ApprovalSubmitError::NotFoundOrExpired(approval_id.clone()));
        };
        if batch.validating {
            return Err(ApprovalSubmitError::NotFoundOrExpired(approval_id.clone()));
        }
        batch.validating = true;
        Ok(PendingSubmitTarget {
            current: batch.current.entry.clone(),
            mode: batch.request.policy_mode,
            working_directory: batch.request.working_directory.clone(),
            remaining_calls: batch.remaining.clone(),
        })
    }

    /// Releases the validating lock on `approval_id` if worker validation failed with `InvalidScope`.
    pub(crate) fn release_validating(&mut self, approval_id: &ApprovalId) {
        if let Some(&batch_id) = self.by_approval_id.get(approval_id)
            && let Some(batch) = self.batches.get_mut(&batch_id)
        {
            batch.validating = false;
        }
    }

    /// Commits a worker-validated decision in pure memory and advances the batch.
    pub(crate) fn commit_validated_decision(
        &mut self,
        approval_id: &ApprovalId,
        decision: ValidatedDecision,
        session_grants: &mut SessionGrantCache,
    ) -> Result<SubmitResult, ApprovalSubmitError> {
        self.purge_cancelled_tokens();
        let Some(batch_id) = self.by_approval_id.remove(approval_id) else {
            return Err(ApprovalSubmitError::NotFoundOrExpired(approval_id.clone()));
        };
        let Some(mut batch) = self.batches.remove(&batch_id) else {
            return Err(ApprovalSubmitError::NotFoundOrExpired(approval_id.clone()));
        };

        let (verdict, denied) = resolve_validated_verdict(&decision);
        let slot = batch.current.entry.slot_index;
        if let Some(target) = batch.verdicts.get_mut(slot) {
            batch.human_verdicts.insert(slot, verdict.clone());
            *target = Some(verdict);
        }

        let mut batch_reused_count = 0_u64;
        if let ValidatedDecision::AllowForSession {
            scope,
            reused_slots,
        } = decision
        {
            session_grants.insert(&batch.root_session_id, scope);
            batch_reused_count = apply_reused_slots(&mut batch, &reused_slots);
        }

        let outcome = self.advance_batch(batch);
        Ok(SubmitResult {
            batch_reused_count,
            denied,
            outcome,
        })
    }

    pub(crate) fn withdraw_stale(&mut self) -> Vec<(TraceContext, ApprovalId)> {
        let ids: Vec<_> = self
            .batches
            .values()
            .filter(|b| b.reply.stale())
            .map(|b| b.batch_id)
            .collect();
        ids.into_iter()
            .filter_map(|id| {
                let batch = self.batches.remove(&id)?;
                self.by_approval_id.remove(&batch.current.approval_id);
                batch
                    .reply
                    .reject(vela_protocol::contracts::filesystem::stale_filesystem());
                Some((batch.trace, batch.current.approval_id))
            })
            .collect()
    }

    pub(crate) fn take_for_recheck(
        &mut self,
        run_id: &RunId,
        mode: PolicyMode,
    ) -> Vec<BatchRecheck> {
        self.purge_cancelled_tokens();
        let batch_ids: Vec<_> = self
            .batches
            .values()
            .filter(|batch| &batch.run_id == run_id && batch.request.policy_mode != mode)
            .map(|batch| batch.batch_id)
            .collect();
        batch_ids
            .into_iter()
            .filter_map(|id| {
                let mut batch = self.batches.remove(&id)?;
                self.by_approval_id.remove(&batch.current.approval_id);
                batch.request.policy_mode = mode;
                Some(BatchRecheck {
                    trace: batch.trace,
                    request: batch.request,
                    human_verdicts: batch.human_verdicts,
                    approval_id: batch.current.approval_id,
                    reply: batch.reply,
                })
            })
            .collect()
    }

    fn advance_batch(&mut self, mut batch: PendingBatch) -> SubmitOutcome {
        if let Some(next_entry) = batch.remaining.pop_front()
            && let Ok(next_id) = allocate_approval_id()
        {
            let event = build_approval_required(&next_id, &next_entry);
            let trace = batch.trace.clone();
            batch.validating = false;
            batch.current = ActivePrompt {
                approval_id: next_id.clone(),
                entry: next_entry,
            };
            self.by_approval_id.insert(next_id, batch.batch_id);
            self.batches.insert(batch.batch_id, batch);
            SubmitOutcome::NextPrompt { trace, event }
        } else {
            let verdicts = finalize_verdicts(batch.verdicts);
            SubmitOutcome::BatchComplete {
                reply: batch.reply,
                verdicts,
            }
        }
    }

    /// Cancels all batches associated with `run_id` and returns the count of removed batches.
    pub(crate) fn cancel_run(&mut self, run_id: &RunId) -> u64 {
        let target_ids: Vec<u64> = self
            .batches
            .iter()
            .filter(|(_, b)| &b.run_id == run_id)
            .map(|(id, _)| *id)
            .collect();
        self.cancel_batch_ids(&target_ids, "policy-run-cancelled")
    }

    /// Cancels all pending batches during module shutdown.
    pub(crate) fn cancel_all(&mut self) -> u64 {
        let target_ids: Vec<u64> = self.batches.keys().copied().collect();
        self.cancel_batch_ids(&target_ids, "policy-shutting-down")
    }

    /// Purges batches whose [`CancellationToken`] was cancelled directly.
    pub(crate) fn purge_cancelled_tokens(&mut self) -> u64 {
        let cancelled_ids: Vec<u64> = self
            .batches
            .iter()
            .filter(|(_, b)| b.request.cancellation.is_cancelled())
            .map(|(id, _)| *id)
            .collect();
        self.cancel_batch_ids(&cancelled_ids, "policy-token-cancelled")
    }

    fn cancel_batch_ids(&mut self, batch_ids: &[u64], reason_target: &str) -> u64 {
        let mut removed = 0_u64;
        for id in batch_ids {
            if let Some(batch) = self.batches.remove(id) {
                removed += 1;
                self.by_approval_id.remove(&batch.current.approval_id);
                batch
                    .reply
                    .reply(Err(SystemError::BusError(BusError::MailboxClosed {
                        target: reason_target.to_owned(),
                    })));
            }
        }
        removed
    }

    fn allocate_batch_id(&mut self) -> u64 {
        let id = self.next_batch_id;
        self.next_batch_id = self.next_batch_id.saturating_add(1);
        id
    }
}

fn resolve_validated_verdict(decision: &ValidatedDecision) -> (ToolCallVerdict, bool) {
    match decision {
        ValidatedDecision::AllowOnce => (
            ToolCallVerdict::Allow {
                matched_rule: Some("approval:allow_once".to_owned()),
            },
            false,
        ),
        ValidatedDecision::AllowForSession { .. } => (
            ToolCallVerdict::Allow {
                matched_rule: Some("approval:allow_for_session".to_owned()),
            },
            false,
        ),
        ValidatedDecision::Deny { reason } => (
            ToolCallVerdict::Deny {
                reason: reason
                    .clone()
                    .unwrap_or_else(|| "denied by user".to_owned()),
            },
            true,
        ),
    }
}

fn apply_reused_slots(batch: &mut PendingBatch, reused_slots: &[usize]) -> u64 {
    let slot_set: HashSet<usize> = reused_slots.iter().copied().collect();
    let mut reused = 0_u64;
    let mut still_pending = VecDeque::with_capacity(batch.remaining.len());
    while let Some(entry) = batch.remaining.pop_front() {
        if slot_set.contains(&entry.slot_index) {
            if let Some(slot) = batch.verdicts.get_mut(entry.slot_index) {
                *slot = Some(ToolCallVerdict::Allow {
                    matched_rule: Some("session_grant:batch_reuse".to_owned()),
                });
            }
            reused += 1;
        } else {
            still_pending.push_back(entry);
        }
    }
    batch.remaining = still_pending;
    reused
}

fn build_approval_required(
    approval_id: &ApprovalId,
    entry: &QueuedApprovalEntry,
) -> ApprovalRequired {
    ApprovalRequired {
        approval_id: approval_id.clone(),
        tool_call_id: entry.call.id.clone(),
        tool_name: entry.call.name.clone(),
        risk_level: entry.risk_level,
        reason: entry.reason.clone(),
        args_summary: entry.args_summary.clone(),
        suggested_scopes: entry.suggested_scopes.clone(),
    }
}

fn finalize_verdicts(slots: Vec<Option<ToolCallVerdict>>) -> Vec<ToolCallVerdict> {
    slots
        .into_iter()
        .map(|slot| {
            slot.unwrap_or_else(|| ToolCallVerdict::Deny {
                reason: "missing policy verdict".to_owned(),
            })
        })
        .collect()
}

fn allocate_approval_id() -> Result<ApprovalId, vela_protocol::ProtocolIdError> {
    ApprovalId::new(format!("appr-{}", Uuid::new_v4()))
}

fn resolve_trace_ids(
    trace: &TraceContext,
) -> Result<(SessionId, SessionId, RunId), vela_protocol::ProtocolIdError> {
    let root = match trace.effective_root_session_id() {
        Some(id) => id.clone(),
        None => SessionId::new("default-session")?,
    };
    let session = trace.session_id.clone().unwrap_or_else(|| root.clone());
    let run = match trace.run_id.as_ref() {
        Some(id) => id.clone(),
        None => RunId::new("default-run")?,
    };
    Ok((root, session, run))
}
