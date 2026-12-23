//! Schedule a suite and collect case outcomes in declaration order.

use std::num::NonZeroUsize;
use std::time::Duration;

use futures_util::{StreamExt, stream};
use tokio::time::Instant;

use super::{CaseRunError, CaseRunner};
use crate::harness::case::prepare_case;
use crate::{BatchReporter, CaseDefinitionError, TestSuite, validate_catalog};

/// Result of executing a suite, in case declaration order.
#[derive(Debug)]
#[must_use]
pub struct SuiteResult {
    /// Identifier of the suite.
    pub suite_id: String,
    /// One result for each declared case, including definition and lifecycle failures.
    pub cases: Vec<SuiteCaseResult>,
}

impl SuiteResult {
    /// Counts the cases that passed and confirmed their terminal report.
    #[must_use]
    pub fn passed(&self) -> usize {
        self.cases.iter().filter(|case| case.result.is_ok()).count()
    }

    /// Counts the cases that returned an error.
    #[must_use]
    pub fn failed(&self) -> usize {
        self.cases.len() - self.passed()
    }
}

/// Result of one case in a suite.
#[derive(Debug)]
pub struct SuiteCaseResult {
    /// The declared case identifier.
    pub case_id: String,
    /// The result returned by the case runner, including any cleanup errors.
    pub result: Result<(), CaseRunError>,
}

/// Runs a suite sequentially in a shared batch with the default cleanup budget.
///
/// # Errors
///
/// Returns a catalog error before any case runs if the suite or case IDs are invalid.
/// Individual case errors are collected in the suite result.
pub async fn run_suite(
    batch: &BatchReporter,
    suite: &TestSuite,
) -> Result<SuiteResult, CaseDefinitionError> {
    CaseRunner::new(batch).run_suite(suite).await
}

impl CaseRunner<'_> {
    /// Runs each case to completion before starting the next one.
    ///
    /// The runner continues after individual failures. An empty suite has no case results.
    ///
    /// # Errors
    ///
    /// Returns a catalog error before any case runs if the suite or case IDs are invalid.
    pub async fn run_suite(&self, suite: &TestSuite) -> Result<SuiteResult, CaseDefinitionError> {
        self.run_cases(suite, NonZeroUsize::MIN, None).await
    }

    /// Runs at most `max_in_flight` case lifecycles at once.
    ///
    /// Case preparation and cleanup may overlap. The process-wide Core slot covers boot,
    /// scenario execution, in-case restarts, verification and shutdown. Waiting for the slot
    /// has its own `core_wait_timeout`. The case deadline resumes with its remaining budget
    /// once the slot is acquired. Cases that have yet to enter the scheduler spend no budget.
    ///
    /// Dropping the future stops scheduling further cases. Started lifecycle tasks retain
    /// their resources and finish cleanup on their runtime, as with [`Self::run`].
    ///
    /// # Errors
    ///
    /// Returns a catalog error for invalid IDs or a nonpositive or unsupported wait timeout.
    /// Individual case errors are collected in the suite result.
    pub async fn run_suite_concurrent(
        &self,
        suite: &TestSuite,
        max_in_flight: NonZeroUsize,
        core_wait_timeout: Duration,
    ) -> Result<SuiteResult, CaseDefinitionError> {
        if core_wait_timeout.is_zero() || Instant::now().checked_add(core_wait_timeout).is_none() {
            return Err(CaseDefinitionError {
                location: suite.id().to_owned(),
                message: "Core slot wait timeout must be positive and within range".into(),
            });
        }
        self.run_cases(suite, max_in_flight, Some(core_wait_timeout))
            .await
    }

    async fn run_cases(
        &self,
        suite: &TestSuite,
        max_in_flight: NonZeroUsize,
        core_wait: Option<Duration>,
    ) -> Result<SuiteResult, CaseDefinitionError> {
        validate_catalog(std::slice::from_ref(suite))?;
        let mut results: Vec<_> = stream::iter(suite.cases().iter().enumerate())
            .map(|(index, case)| async move {
                let started = Instant::now();
                let result = match prepare_case(suite, case) {
                    Ok(prepared) => self.run_prepared(prepared, started, core_wait).await,
                    Err(error) => Err(error.into()),
                };
                (
                    index,
                    SuiteCaseResult {
                        case_id: case.id().to_owned(),
                        result,
                    },
                )
            })
            .buffer_unordered(max_in_flight.get())
            .collect()
            .await;
        results.sort_unstable_by_key(|(index, _)| *index);
        Ok(SuiteResult {
            suite_id: suite.id().to_owned(),
            cases: results.into_iter().map(|(_, result)| result).collect(),
        })
    }
}
