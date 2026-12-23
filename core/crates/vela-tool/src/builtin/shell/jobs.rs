//! Shared lifecycle state for shell commands returned to the model while still running.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use vela_protocol::{RunId, ToolOutcome};

#[derive(Clone, Debug, Default)]
pub(super) struct JobState {
    pub(super) anomaly: Option<String>,
    pub(super) outcome: Option<ToolOutcome>,
}

pub(super) struct ShellJob {
    pub(super) run_id: Option<RunId>,
    pub(super) started: Instant,
    pub(super) interrupt: CancellationToken,
    pub(super) state: watch::Receiver<JobState>,
}

#[derive(Clone, Default)]
pub(crate) struct ShellJobs {
    entries: Arc<Mutex<HashMap<String, Arc<ShellJob>>>>,
}

impl ShellJobs {
    pub(super) fn insert(
        &self,
        execution_id: String,
        run_id: Option<RunId>,
        interrupt: CancellationToken,
        state: watch::Receiver<JobState>,
    ) -> bool {
        let Ok(mut entries) = self.entries.lock() else {
            return false;
        };
        entries.retain(|_, job| {
            !job.is_finished() || job.started.elapsed() < std::time::Duration::from_secs(3600)
        });
        while entries.len() >= 64 {
            let finished = entries
                .iter()
                .find_map(|(id, job)| job.is_finished().then(|| id.clone()));
            let Some(finished) = finished else {
                return false;
            };
            entries.remove(&finished);
        }
        entries.insert(
            execution_id,
            Arc::new(ShellJob {
                run_id,
                started: Instant::now(),
                interrupt,
                state,
            }),
        );
        true
    }

    pub(super) fn get(&self, execution_id: &str, run_id: Option<&RunId>) -> Option<Arc<ShellJob>> {
        let job = self.entries.lock().ok()?.get(execution_id).cloned()?;
        (job.run_id.as_ref() == run_id).then_some(job)
    }

    pub(super) fn remove(&self, execution_id: &str) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.remove(execution_id);
        }
    }

    pub(crate) fn cancel_run(&self, run_id: &RunId) {
        if let Ok(entries) = self.entries.lock() {
            for job in entries.values() {
                if job.run_id.as_ref() == Some(run_id) {
                    job.interrupt.cancel();
                }
            }
        }
    }

    pub(crate) fn cancel_all(&self) {
        if let Ok(entries) = self.entries.lock() {
            for job in entries.values() {
                job.interrupt.cancel();
            }
        }
    }
}

impl ShellJob {
    fn is_finished(&self) -> bool {
        self.state.borrow().outcome.is_some() || self.state.has_changed().is_err()
    }
}
