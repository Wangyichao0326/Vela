//! Dedicated background worker thread and high-priority internal callback commands.

use std::sync::{Arc, OnceLock, mpsc};
use std::thread::{self, JoinHandle};

use vela_bus::{BusHandle, MailboxSender, ReplyHandle};
use vela_protocol::contracts::policy::{ApprovalSubmitAck, ApprovalSubmitError, PolicyCheck};
use vela_protocol::{ApprovalId, BusError, Command, SessionId, TraceContext};

use crate::approval::{CheckReply, HumanVerdicts};
use crate::rules::{FunnelOutcome, ValidatedDecision};

pub(crate) struct BatchEvaluated {
    pub(crate) dispatch_id: u64,
    pub(crate) trace: TraceContext,
    pub(crate) request: PolicyCheck,
    pub(crate) root_session_id: SessionId,
    pub(crate) grants_epoch: u64,
    pub(crate) outcomes: Vec<FunnelOutcome>,
    pub(crate) matched_scopes: Vec<Option<crate::cache::SessionGrant>>,
    pub(crate) human_verdicts: HumanVerdicts,
    pub(crate) reply: CheckReply,
}

impl Command for BatchEvaluated {
    type Reply = ();
}

pub(crate) struct ScopeValidated {
    pub(crate) dispatch_id: u64,
    pub(crate) approval_id: ApprovalId,
    pub(crate) result: Result<ValidatedDecision, ApprovalSubmitError>,
    pub(crate) reply: ReplyHandle<Result<ApprovalSubmitAck, ApprovalSubmitError>>,
}

impl Command for ScopeValidated {
    type Reply = ();
}

type WorkerTask = Box<dyn FnOnce(&BusHandle, &MailboxSender) + Send + 'static>;

#[derive(Clone)]
struct WorkerEndpoints {
    bus: BusHandle,
    mailbox: MailboxSender,
}

/// Thin single-thread background executor keeping filesystem path canonicalization off the main loop.
pub(crate) struct PolicyWorker {
    endpoints: Arc<OnceLock<WorkerEndpoints>>,
    tx: Option<mpsc::Sender<WorkerTask>>,
    thread: Option<JoinHandle<()>>,
}

impl PolicyWorker {
    pub(crate) fn spawn() -> Result<Self, BusError> {
        let endpoints = Arc::new(OnceLock::new());
        let worker_endpoints = Arc::clone(&endpoints);
        let (tx, rx) = mpsc::channel::<WorkerTask>();
        let thread = thread::Builder::new()
            .name("vela-policy-worker".to_owned())
            .spawn(move || run_worker_loop(&worker_endpoints, &rx))
            .map_err(|err| BusError::MailboxClosed {
                target: format!("policy-worker-init:{err}"),
            })?;
        Ok(Self {
            endpoints,
            tx: Some(tx),
            thread: Some(thread),
        })
    }

    pub(crate) fn bind_endpoints(&self, bus: BusHandle, mailbox: MailboxSender) {
        let _ = self.endpoints.set(WorkerEndpoints { bus, mailbox });
    }

    pub(crate) fn submit<F>(&self, task: F) -> bool
    where
        F: FnOnce(&BusHandle, &MailboxSender) + Send + 'static,
    {
        self.tx
            .as_ref()
            .is_some_and(|sender| sender.send(Box::new(task)).is_ok())
    }

    pub(crate) fn stop_accepting(&mut self) {
        self.tx.take();
    }
}

impl Drop for PolicyWorker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_worker_loop(endpoints: &Arc<OnceLock<WorkerEndpoints>>, rx: &mpsc::Receiver<WorkerTask>) {
    while let Ok(task) = rx.recv() {
        if let Some(ep) = endpoints.get() {
            task(&ep.bus, &ep.mailbox);
        }
    }
}
