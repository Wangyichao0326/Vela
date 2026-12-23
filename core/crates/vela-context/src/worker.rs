//! Dedicated background computation worker thread and internal callback commands for `Context`.

use std::sync::{Arc, OnceLock, mpsc};
use std::thread::{self, JoinHandle};

use vela_bus::{BusHandle, MailboxSender};
use vela_protocol::{BusError, Command};

use crate::assembler::AssemblyOutcome;

/// High-priority internal callback delivered when `ContextWorker` completes prompt evaluation.
pub(crate) struct AssemblyComputed {
    pub(crate) prompt: Option<std::sync::Arc<vela_protocol::contracts::context::SessionPrompt>>,
    pub(crate) dispatch_id: u64,
    pub(crate) pending_id: u64,
    pub(crate) outcome: AssemblyOutcome,
}

impl Command for AssemblyComputed {
    type Reply = ();
}

type WorkerTask = Box<dyn FnOnce(&BusHandle, &MailboxSender) + Send + 'static>;

#[derive(Clone)]
struct WorkerEndpoints {
    bus: BusHandle,
    mailbox: MailboxSender,
}

/// Thin single-thread background executor keeping prompt assembly and mask/compaction planning
/// off the `Context` main mailbox loop.
pub(crate) struct ContextWorker {
    endpoints: Arc<OnceLock<WorkerEndpoints>>,
    tx: Option<mpsc::Sender<WorkerTask>>,
    thread: Option<JoinHandle<()>>,
}

impl ContextWorker {
    pub(crate) fn spawn() -> Result<Self, BusError> {
        let endpoints = Arc::new(OnceLock::new());
        let worker_endpoints = Arc::clone(&endpoints);
        let (tx, rx) = mpsc::channel::<WorkerTask>();
        let thread = thread::Builder::new()
            .name("vela-context-worker".to_owned())
            .spawn(move || run_worker_loop(&worker_endpoints, &rx))
            .map_err(|err| BusError::MailboxClosed {
                target: format!("context-worker-init:{err}"),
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

impl Drop for ContextWorker {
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
