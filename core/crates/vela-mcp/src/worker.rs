//! Dedicated Tokio worker runtime for `MCP` server connections, tool calls, and browsing.

use std::time::Duration;

use tokio::runtime::{Builder, Handle, Runtime};
use vela_protocol::BusError;

use crate::bridge::closed;

/// Multi-threaded Tokio worker pool owned by [`crate::service::McpServiceState`].
pub(crate) struct McpWorker {
    runtime: Option<Runtime>,
    handle: Handle,
}

impl McpWorker {
    pub(crate) fn build(worker_threads: usize) -> Result<Self, BusError> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(worker_threads.max(1))
            .enable_all()
            .thread_name("vela-mcp")
            .build()
            .map_err(|_| closed())?;
        let handle = runtime.handle().clone();
        Ok(Self {
            runtime: Some(runtime),
            handle,
        })
    }

    pub(crate) fn handle(&self) -> Handle {
        self.handle.clone()
    }
}

impl Drop for McpWorker {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(Duration::from_millis(500));
        }
    }
}
