//! Bus-mounted `MCP` Mode B bridge module lifecycle and main-loop state container.

use std::sync::{Arc, mpsc};

use vela_bus::{BusRuntime, ModuleId};
use vela_protocol::BusError;

use crate::bridge::lifecycle::McpManager;
use crate::bridge::{Bridge, Servers, closed};
use crate::config::McpModuleConfig;
use crate::handle::McpHandle;
use crate::handlers::register_handlers;
use crate::metrics::McpMetrics;
use crate::worker::McpWorker;

/// Canonical `Bus` module identifier for the `MCP` bridge plugin.
pub const MCP_MODULE_ID: &str = "plugin.mcp";

pub(crate) struct McpServiceState {
    pub(crate) worker: McpWorker,
    pub(crate) peers: Servers,
    pub(crate) metrics: Arc<McpMetrics>,
    pub(crate) shutting_down: bool,
}

impl McpServiceState {
    fn new(worker: McpWorker, peers: Servers, metrics: Arc<McpMetrics>) -> Self {
        Self {
            worker,
            peers,
            metrics,
            shutting_down: false,
        }
    }
}

/// Spawns the `MCP` bridge plugin onto [`BusRuntime`] in active phase (`mount_plugin`),
/// even with zero initial servers so later configuration reloads can start servers dynamically.
///
/// # Errors
///
/// Returns [`BusError`] if building the worker pool fails, `plugin.mcp` is already mounted,
/// or registering handlers/dynamic opcodes fails.
pub fn spawn_mcp_module(
    runtime: &mut BusRuntime,
    config: McpModuleConfig,
) -> Result<McpHandle, BusError> {
    let module_id = ModuleId::new(MCP_MODULE_ID)?;
    let worker = McpWorker::build(config.worker_threads)?;
    let tokio_handle = worker.handle();
    let metrics = Arc::new(McpMetrics::default());
    let peers = Servers::default();

    let (tx, rx) = mpsc::channel();
    let peers_ref = Arc::clone(&peers);
    let metrics_ref = Arc::clone(&metrics);
    let mailbox = runtime.mount_plugin(
        module_id.clone(),
        config.mailbox_config,
        move |bus, mailbox, table| {
            let _ = tx.send(register_handlers(bus, &module_id, mailbox, table));
            McpServiceState::new(worker, peers_ref, metrics_ref)
        },
    )?;

    let opcode = rx.recv().map_err(|_| closed())??;
    let bridge = Bridge {
        bus: runtime.bus(),
        opcode,
        peers,
    };
    let manager = McpManager::new(tokio_handle, bridge, config.servers, Arc::clone(&metrics));
    Ok(McpHandle::new(mailbox, metrics, manager))
}
