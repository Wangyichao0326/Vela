//! Bounded Tokio worker pool and internal completion/deadline callback commands for `Tool`.

use std::time::Duration;

use tokio::runtime::{Builder as TokioRuntimeBuilder, Handle as TokioHandle, Runtime};
use vela_protocol::{BusError, Command, RunId};

pub(crate) struct ModeACompleted {
    pub(crate) dispatch_id: u64,
    pub(crate) run_id: Option<RunId>,
}

impl Command for ModeACompleted {
    type Reply = ();
}

pub(crate) struct ModeBDeadline {
    pub(crate) dispatch_id: u64,
    pub(crate) timed_out: bool,
}

impl Command for ModeBDeadline {
    type Reply = ();
}

pub(crate) struct ModeBGraceExpired {
    pub(crate) dispatch_id: u64,
}

impl Command for ModeBGraceExpired {
    type Reply = ();
}

pub(crate) struct ToolWorker {
    runtime: Option<Runtime>,
}

impl ToolWorker {
    pub(crate) fn build(worker_threads: usize) -> Result<Self, BusError> {
        let runtime = TokioRuntimeBuilder::new_multi_thread()
            .worker_threads(worker_threads.max(1))
            .thread_name("vela-tool-worker")
            .enable_all()
            .build()
            .map_err(|err| BusError::MailboxClosed {
                target: format!("tool-tokio-init:{err}"),
            })?;
        Ok(Self {
            runtime: Some(runtime),
        })
    }

    pub(crate) fn handle(&self) -> Option<&TokioHandle> {
        self.runtime.as_ref().map(Runtime::handle)
    }
}

impl Drop for ToolWorker {
    fn drop(&mut self) {
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_millis(500));
        }
    }
}
