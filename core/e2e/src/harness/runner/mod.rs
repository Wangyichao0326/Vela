//! Execute a case and confirm its final report.

mod error;
mod lifecycle;
mod suite;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::time::Duration;

use tokio::time::Instant;

use super::case::{PreparedCase, TestSuite, prepare};
use super::runtime::DEFAULT_CLEANUP_TIMEOUT;
use crate::{BatchReporter, CaseDefinitionError};

pub use error::{CaseExecutionError, CasePhase, CaseRunError};
pub use suite::{SuiteCaseResult, SuiteResult, run_suite};

/// Runs a case in a shared batch with the default cleanup budget.
///
/// # Errors
///
/// Returns a definition or lifecycle error. Valid cases end after the terminal
/// report is confirmed, or with an interruption error when cleanup exceeds its budget.
pub async fn run_case(
    batch: &BatchReporter,
    suite: &TestSuite,
    id: &str,
) -> Result<(), CaseRunError> {
    CaseRunner::new(batch).run(suite, id).await
}

/// Executes selected cases against a batch reporter.
#[derive(Debug)]
#[must_use]
pub struct CaseRunner<'batch> {
    batch: &'batch BatchReporter,
    temp_parent: Option<PathBuf>,
    cleanup_timeout: Duration,
}

impl<'batch> CaseRunner<'batch> {
    /// Uses the provided batch writer and the repository's cleanup budget.
    pub const fn new(batch: &'batch BatchReporter) -> Self {
        Self {
            batch,
            temp_parent: None,
            cleanup_timeout: DEFAULT_CLEANUP_TIMEOUT,
        }
    }

    /// Creates case directories under an existing batch-owned temporary root.
    pub fn with_temp_parent(mut self, path: impl Into<PathBuf>) -> Self {
        self.temp_parent = Some(path.into());
        self
    }

    /// Overrides the cleanup and terminal submission budget.
    pub const fn with_cleanup_timeout(mut self, timeout: Duration) -> Self {
        self.cleanup_timeout = timeout;
        self
    }

    /// Validates and runs the selected case once in this batch.
    ///
    /// The owned task continues cleanup if the calling future is dropped.
    ///
    /// # Errors
    ///
    /// Returns a definition error for invalid cases or a lifecycle error if execution fails.
    pub async fn run(&self, suite: &TestSuite, id: &str) -> Result<(), CaseRunError> {
        let started = Instant::now();
        let case = prepare(suite, id)?;
        self.run_prepared(case, started, None).await
    }

    async fn run_prepared(
        &self,
        case: PreparedCase,
        started: Instant,
        core_wait: Option<Duration>,
    ) -> Result<(), CaseRunError> {
        let deadline = started
            .checked_add(case.timeout)
            .ok_or_else(|| CaseDefinitionError {
                location: case.id.clone(),
                message: "case timeout exceeds the supported range".into(),
            })?;
        if self.cleanup_timeout.is_zero() || started.checked_add(self.cleanup_timeout).is_none() {
            return Err(CaseDefinitionError {
                location: case.id,
                message: "cleanup timeout must be positive and within range".into(),
            }
            .into());
        }
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|source| CaseExecutionError {
                phase: CasePhase::Setup,
                source: Box::new(source),
                cleanup_errors: Vec::new(),
            })?;
        if !self.batch.claim_case_id(&case.id) {
            return Err(CaseDefinitionError {
                location: case.id,
                message: "case id already selected in this batch".into(),
            }
            .into());
        }
        let protected: Vec<_> = case
            .config
            .protected_values
            .iter()
            .map(String::as_str)
            .collect();
        let reports = self.batch.case(case.id.clone(), &protected);
        let parent = self.temp_parent.clone();
        let timing = lifecycle::CaseTiming {
            deadline,
            cleanup_timeout: self.cleanup_timeout,
            core_wait,
        };
        runtime
            .spawn(lifecycle::run(case, reports, parent, timing))
            .await
            .map_err(|source| CaseExecutionError {
                phase: CasePhase::Teardown,
                source: Box::new(source),
                cleanup_errors: Vec::new(),
            })?
    }
}
