//! Two-phase graceful shutdown coordination for [`crate::VelaCore`].

use tracing::info;
use vela_bus::{BusRuntime, ShutdownReport};

use crate::config::ShutdownGraceConfig;

pub(crate) fn shutdown_runtime(
    runtime: &mut BusRuntime,
    grace: ShutdownGraceConfig,
) -> ShutdownReport {
    let report = runtime.shutdown_graceful(grace.active, grace.passive);
    info!(
        active_stopped = report.active_stopped.len(),
        passive_stopped = report.passive_stopped.len(),
        timed_out = report.timed_out.len(),
        "vela core shutdown completed"
    );
    report
}
