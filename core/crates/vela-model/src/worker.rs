//! Bounded Tokio HTTP worker pool and high-priority internal callback commands for `Model`.

use std::time::Duration;

use tokio::runtime::{Builder as TokioRuntimeBuilder, Handle as TokioHandle, Runtime};
use vela_protocol::{BusError, Command, RunId};

use crate::transport::ProviderRegistrySnapshot;

pub(crate) struct GenerateCompleted {
    pub(crate) dispatch_id: u64,
    pub(crate) run_id: Option<RunId>,
}

impl Command for GenerateCompleted {
    type Reply = ();
}

pub(crate) struct ProviderSnapshotBuilt {
    pub(crate) snapshot: ProviderRegistrySnapshot,
}

impl Command for ProviderSnapshotBuilt {
    type Reply = ();
}

pub(crate) struct ModelWorker {
    runtime: Option<Runtime>,
}

impl ModelWorker {
    pub(crate) fn build(worker_threads: usize) -> Result<Self, BusError> {
        let runtime = TokioRuntimeBuilder::new_multi_thread()
            .worker_threads(worker_threads.max(1))
            .thread_name("vela-model-worker")
            .enable_all()
            .build()
            .map_err(|err| BusError::MailboxClosed {
                target: format!("model-tokio-init:{err}"),
            })?;
        Ok(Self {
            runtime: Some(runtime),
        })
    }

    pub(crate) fn handle(&self) -> Option<&TokioHandle> {
        self.runtime.as_ref().map(Runtime::handle)
    }
}

impl Drop for ModelWorker {
    fn drop(&mut self) {
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_millis(500));
        }
    }
}
