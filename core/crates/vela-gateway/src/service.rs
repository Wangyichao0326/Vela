//! Bus-mounted `Gateway` module lifecycle and main-loop state container.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use tracing::warn;
use vela_bus::{BusRuntime, MailboxConfig, ModuleId, ModuleSpec};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::orchestrator::ActiveRunInfo;
use vela_protocol::contracts::policy::PendingApprovalItem;
use vela_protocol::contracts::session::SessionLoadResult;
use vela_protocol::{BusError, MessageId, SecretString, SessionId, SystemError};

use crate::config::GatewayModuleConfig;
use crate::handle::GatewayHandle;
use crate::handlers::register_handlers;
use crate::metrics::GatewayMetrics;
use crate::routing::{ConnId, RoutingTable};
use crate::transport::ws;
use crate::worker::GatewayWorker;

/// Canonical `Bus` module identifier for the `Gateway` service.
pub const GATEWAY_MODULE_ID: &str = "gateway";

#[derive(Debug, Clone)]
pub(crate) enum PendingRequest {
    SessionCreate { conn_id: ConnId, request_id: String },
    SessionGetLoad { sync_id: u64 },
    SessionGetRuns { sync_id: u64 },
    SessionGetPolicy { sync_id: u64 },
    RunStart { conn_id: ConnId, request_id: String },
    SetPolicyMode { conn_id: ConnId, request_id: String },
    RunCancel { conn_id: ConnId, request_id: String },
    ApprovalSubmit { conn_id: ConnId, request_id: String },
}

pub(crate) struct PendingSessionGet {
    pub(crate) conn_id: ConnId,
    pub(crate) request_id: String,
    pub(crate) session_id: SessionId,
    pub(crate) session: Option<Result<SessionLoadResult, SystemError>>,
    pub(crate) active_runs: Option<Result<Vec<ActiveRunInfo>, SystemError>>,
    pub(crate) pending_approvals: Option<Result<Vec<PendingApprovalItem>, SystemError>>,
}

impl PendingSessionGet {
    pub(crate) fn new(conn_id: ConnId, request_id: String, session_id: SessionId) -> Self {
        Self {
            conn_id,
            request_id,
            session_id,
            session: None,
            active_runs: None,
            pending_approvals: None,
        }
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.session.is_some() && self.active_runs.is_some() && self.pending_approvals.is_some()
    }
}

pub(crate) struct GatewayServiceState {
    pub(crate) config: GatewayModuleConfig,
    pub(crate) routing: RoutingTable,
    pub(crate) pending_requests: HashMap<MessageId, PendingRequest>,
    pub(crate) pending_session_gets: HashMap<u64, PendingSessionGet>,
    pub(crate) worker: GatewayWorker,
    pub(crate) metrics: Arc<GatewayMetrics>,
    pub(crate) shutting_down: bool,
    next_sync_id: u64,
}

/// Spawns the `Gateway` edge-access module onto [`BusRuntime`] in [`ShutdownPhase::Active`],
/// initialized with `config`.
///
/// # Errors
///
/// Returns [`BusError`] if `config` validation fails, a `gateway` module is already mounted,
/// building the internal Tokio worker fails, or binding the loopback WebSocket listener fails.
pub fn spawn_gateway_module(
    runtime: &mut BusRuntime,
    config: GatewayModuleConfig,
) -> Result<GatewayHandle, BusError> {
    config.validate().map_err(|err| BusError::MailboxClosed {
        target: format!("gateway-config:{err}"),
    })?;

    let module_id = ModuleId::new(GATEWAY_MODULE_ID)?;
    let metrics = Arc::new(GatewayMetrics::default());
    let worker = GatewayWorker::build(config.worker_threads)?;
    let worker_endpoint = worker.endpoint();

    let ws_setup = if config.enable_ws {
        let bound = ws::bind_loopback_listener(&config.ws_bind_addr)?;
        let token = SecretString::new(uuid::Uuid::new_v4().to_string());
        Some((bound, token))
    } else {
        None
    };

    let ws_addr: Option<SocketAddr> = ws_setup.as_ref().map(|(b, _)| b.addr);
    let ws_token: Option<SecretString> = ws_setup.as_ref().map(|(_, t)| t.clone());

    let state_config = config.clone();
    let state_metrics = Arc::clone(&metrics);
    let mod_id_clone = module_id.clone();

    let spec = ModuleSpec::new(module_id, ShutdownPhase::Active)
        .with_mailbox_config(MailboxConfig::high_throughput(16_384));

    let mailbox = runtime.spawn_module(spec, move |bus, mailbox, table| {
        let mut state = GatewayServiceState::new(state_config, worker, state_metrics);
        if let Err(err) = register_handlers(bus, &mod_id_clone, mailbox, table) {
            warn!(error = %err, "failed to register one or more gateway bus routes");
            state.shutting_down = true;
            state.worker.stop_all_transports();
        }
        state
    })?;

    let bus = runtime.bus();
    let queue_capacity = config.connection_queue_capacity;
    if let Some((bound, token)) = ws_setup {
        ws::spawn_accept_loop(ws::AcceptLoopParams {
            worker: worker_endpoint.clone(),
            listener: bound.listener,
            token,
            bus: bus.clone(),
            gateway_mailbox: mailbox.clone(),
            config,
            metrics: Arc::clone(&metrics),
        })?;
    }

    Ok(GatewayHandle {
        mailbox,
        bus,
        worker: worker_endpoint,
        metrics,
        queue_capacity,
        ws_addr,
        ws_token,
    })
}

impl GatewayServiceState {
    fn new(
        config: GatewayModuleConfig,
        worker: GatewayWorker,
        metrics: Arc<GatewayMetrics>,
    ) -> Self {
        Self {
            config,
            routing: RoutingTable::new(),
            pending_requests: HashMap::new(),
            pending_session_gets: HashMap::new(),
            worker,
            metrics,
            shutting_down: false,
            next_sync_id: 1,
        }
    }

    pub(crate) fn next_sync_id(&mut self) -> u64 {
        let id = self.next_sync_id;
        self.next_sync_id = self.next_sync_id.saturating_add(1);
        id
    }

    pub(crate) fn track_request(&mut self, msg_id: MessageId, route: PendingRequest) {
        self.pending_requests.insert(msg_id, route);
    }

    pub(crate) fn take_request(&mut self, corr_id: Option<MessageId>) -> Option<PendingRequest> {
        let id = corr_id?;
        self.pending_requests.remove(&id)
    }

    pub(crate) fn sync_metrics(&self) {
        let (active, cli, ws_count, subs) = self.routing.counts();
        self.metrics
            .set_connection_counts(active, cli, ws_count, subs);
        self.metrics
            .set_pending_requests(self.pending_requests.len());
    }
}
