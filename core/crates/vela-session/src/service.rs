//! Bus-mounted `Session` module lifecycle and main-loop state container.

use std::collections::HashSet;
use std::sync::Arc;

use tracing::warn;
use vela_bus::{BusRuntime, ModuleId, ModuleSpec};
use vela_protocol::SystemError;
use vela_protocol::contracts::control::ShutdownPhase;

use crate::config::SessionModuleConfig;
use crate::handle::SessionHandle;
use crate::handlers::register_handlers;
use crate::metrics::{SessionMetricOp, SessionMetrics};
use crate::worker::{ReadJobFn, SessionWorker, WriteJobFn};

/// Canonical `Bus` module identifier for the `Session` service.
pub const SESSION_MODULE_ID: &str = "session";

pub(crate) struct SessionServiceState {
    pub(crate) metrics: Arc<SessionMetrics>,
    pub(crate) worker: SessionWorker,
    next_job_id: u64,
    pub(crate) in_flight_jobs: HashSet<u64>,
    pub(crate) shutting_down: bool,
}

impl SessionServiceState {
    fn new(worker: SessionWorker, metrics: Arc<SessionMetrics>) -> Self {
        Self {
            metrics,
            worker,
            next_job_id: 1,
            in_flight_jobs: HashSet::new(),
            shutting_down: false,
        }
    }

    fn allocate_job_id(&mut self) -> u64 {
        let id = self.next_job_id;
        self.next_job_id = self.next_job_id.saturating_add(1);
        self.in_flight_jobs.insert(id);
        self.metrics.adjust_pending(1);
        id
    }

    pub(crate) fn complete_job(&mut self, job_id: u64) {
        if self.in_flight_jobs.remove(&job_id) {
            self.metrics.adjust_pending(-1);
        }
    }

    pub(crate) fn dispatch_write(&mut self, op: SessionMetricOp, task: WriteJobFn) {
        let job_id = self.allocate_job_id();
        if !self.worker.submit_write(job_id, op, task) {
            self.complete_job(job_id);
        }
    }

    pub(crate) fn dispatch_read(&mut self, op: SessionMetricOp, task: ReadJobFn) {
        let job_id = self.allocate_job_id();
        if !self.worker.submit_read(job_id, op, task) {
            self.complete_job(job_id);
        }
    }

    pub(crate) fn should_stop_now(&self) -> bool {
        self.shutting_down && self.in_flight_jobs.is_empty()
    }
}

/// Spawns the `Session` persistence module onto [`BusRuntime`] in [`ShutdownPhase::Passive`].
///
/// When [`crate::SessionStorageBackend::Sqlite`] is selected, opens the database in WAL mode,
/// applies schema initialization, and runs startup crash reconciliation before serving requests.
///
/// # Errors
///
/// Returns [`SystemError`] if mounting on `BusRuntime` fails or initializing the storage backend
/// encounters an IO or schema error.
pub fn spawn_session_module(
    runtime: &mut BusRuntime,
    config: &SessionModuleConfig,
) -> Result<SessionHandle, SystemError> {
    let module_id = ModuleId::new(SESSION_MODULE_ID)?;
    let metrics = Arc::new(SessionMetrics::default());
    let worker = SessionWorker::build(config, Arc::clone(&metrics))?;
    let metrics_ref = Arc::clone(&metrics);

    let spec = ModuleSpec::new(module_id.clone(), ShutdownPhase::Passive);
    let mailbox = runtime.spawn_module(spec, move |bus, mailbox, table| {
        worker.bind_endpoints(bus.clone(), mailbox.clone());
        let mut state = SessionServiceState::new(worker, metrics_ref);
        if let Err(err) = register_handlers(bus, &module_id, mailbox, table) {
            warn!(error = %err, "failed to register one or more session bus routes");
            state.shutting_down = true;
        }
        state
    })?;

    Ok(SessionHandle { mailbox, metrics })
}
