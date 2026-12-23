//! Case-local scenario operations, assertions, and deadlines.

mod assertions;
mod error;
mod model;
mod session;
mod workspace;

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use tokio::time::Instant;

use super::runtime::{DEFAULT_STEP_TIMEOUT, Resources, step_deadline};
use crate::{AssertionSummary, BatchEventData, CaseReporter, EventCursor, TestClient};

pub use assertions::ExpectedTurn;
pub use error::ScenarioError;
pub use session::RunObservation;

/// Future returned by a scenario adapter.
pub type ScenarioFuture<'a> = Pin<Box<dyn Future<Output = Result<(), ScenarioError>> + Send + 'a>>;

/// A scenario receives one mutable context for the lifetime of its future.
pub type ScenarioFn = for<'a, 'case> fn(&'a mut ScenarioContext<'case>) -> ScenarioFuture<'a>;

/// Operations and observations for an isolated case.
pub struct ScenarioContext<'case> {
    resources: &'case mut Resources,
    reports: &'case CaseReporter,
    deadline: Instant,
    step_timeout: Duration,
    pub(super) assertions: AssertionSummary,
    pub(super) last_step: Option<String>,
}

impl std::fmt::Debug for ScenarioContext<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScenarioContext")
            .field("deadline", &self.deadline)
            .field("step_timeout", &self.step_timeout)
            .field("last_step", &self.last_step)
            .finish_non_exhaustive()
    }
}

impl<'case> ScenarioContext<'case> {
    pub(super) fn new(
        resources: &'case mut Resources,
        reports: &'case CaseReporter,
        deadline: Instant,
    ) -> Self {
        Self {
            resources,
            reports,
            deadline,
            step_timeout: DEFAULT_STEP_TIMEOUT,
            assertions: AssertionSummary::default(),
            last_step: None,
        }
    }

    /// Sets the maximum duration for subsequent scenario operations.
    pub fn set_step_timeout(&mut self, timeout: Duration) {
        self.step_timeout = timeout;
    }

    /// Returns the deadline for a low-level operation with an explicit budget.
    #[must_use]
    pub fn deadline_with(&self, budget: Duration) -> Instant {
        step_deadline(self.deadline, budget)
    }

    /// Starts a named step and returns its deadline for a low-level operation.
    #[must_use]
    pub fn step(&mut self, step_id: &str) -> Instant {
        self.last_step = Some(step_id.into());
        self.deadline_with(self.step_timeout)
    }

    /// Returns the underlying client, including the full `*_with` methods.
    ///
    /// # Errors
    ///
    /// Returns a step error when the connection is unavailable.
    pub fn client(&self, step_id: &str) -> Result<&TestClient, ScenarioError> {
        self.resources
            .client()
            .map_err(|error| ScenarioError::step(step_id, error))
    }

    /// Captures the current cursor for an action and later event wait.
    ///
    /// # Errors
    ///
    /// Returns a step error when the connection is unavailable.
    pub fn cursor(&self, step_id: &str) -> Result<EventCursor, ScenarioError> {
        Ok(self.client(step_id)?.cursor())
    }

    /// Records the number of simultaneous streaming sessions and the host's resident memory.
    ///
    /// # Errors
    ///
    /// Returns a step error if the report cannot accept the sample.
    pub fn record_concurrency_sample(
        &mut self,
        wave: u32,
        sessions: u32,
    ) -> Result<(), ScenarioError> {
        let step = format!("wave-{wave}-concurrency");
        self.last_step = Some(step.clone());
        self.reports
            .try_record(BatchEventData::ConcurrentSessions {
                wave,
                sessions,
                resident_bytes: crate::adapters::resident_bytes(),
            })
            .map_err(|error| ScenarioError::step(&step, error))
    }

    /// Waits for earlier report records to be written before generating the next wave.
    ///
    /// # Errors
    ///
    /// Returns a step error if the journal writer fails.
    pub async fn flush_report(&mut self) -> Result<(), ScenarioError> {
        self.last_step = Some("flush-report".into());
        self.reports
            .flush_case()
            .await
            .map_err(|error| ScenarioError::step("flush-report", error))
    }

    /// Returns the isolated working directory used by Core.
    ///
    /// # Errors
    ///
    /// Returns a step error when setup did not provide a workspace.
    pub fn working_directory(&self, step_id: &str) -> Result<&std::path::Path, ScenarioError> {
        self.resources
            .workspace()
            .map_err(|error| ScenarioError::step(step_id, error))
    }
}
