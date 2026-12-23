//! Case lifecycle diagnostics with primary and cleanup errors.

use std::error::Error as StdError;
use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::harness::runtime::BoxError;
use crate::{
    AssertionSummary, BatchEventData, CaseOutcome, CaseReporter, Diagnostic, ReportError,
    ScenarioError,
};

/// Stage of an individual case's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CasePhase {
    /// Validate the definition and start the case resources.
    Setup,
    /// Run the scenario.
    Execute,
    /// Check the model exchange ledger.
    Verify,
    /// Release resources and finalize the case.
    Teardown,
}

impl fmt::Display for CasePhase {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Setup => "setup",
            Self::Execute => "execute",
            Self::Verify => "verify",
            Self::Teardown => "teardown",
        };
        formatter.write_str(name)
    }
}

/// A case failure that preserves the first cause and any later cleanup failures.
#[derive(Debug, Error)]
#[error("case {phase} failed: {source}")]
pub struct CaseExecutionError {
    /// Lifecycle phase of the first failure.
    pub phase: CasePhase,
    /// Original error that led to the failure.
    #[source]
    pub source: Box<dyn StdError + Send + Sync>,
    /// Additional errors encountered during subsequent cleanup, in occurrence order.
    pub cleanup_errors: Vec<Box<dyn StdError + Send + Sync>>,
}

/// Failure to define or execute the selected case.
#[derive(Debug, Error)]
pub enum CaseRunError {
    /// The suite, case, model script, or effective configuration was invalid.
    #[error(transparent)]
    Definition(#[from] crate::CaseDefinitionError),
    /// The case failed during its lifecycle.
    #[error(transparent)]
    Execution(#[from] CaseExecutionError),
}

#[derive(Default)]
pub(super) struct Failures(Option<CaseExecutionError>);

impl Failures {
    pub(super) fn push(&mut self, phase: CasePhase, source: BoxError) {
        if let Some(error) = &mut self.0 {
            error.cleanup_errors.push(source);
        } else {
            self.0 = Some(CaseExecutionError {
                phase,
                source,
                cleanup_errors: Vec::new(),
            });
        }
    }

    pub(super) fn note_report(&mut self, report: ReportError) {
        if let Some(failure) = &self.0 {
            let present = std::iter::once(&failure.source)
                .chain(&failure.cleanup_errors)
                .any(|error| {
                    let source = error
                        .downcast_ref::<ScenarioError>()
                        .and_then(StdError::source)
                        .unwrap_or(&**error);
                    source
                        .downcast_ref::<ReportError>()
                        .is_some_and(|source| source.to_string() == report.to_string())
                });
            if present {
                return;
            }
        }
        self.push(CasePhase::Teardown, Box::new(report));
    }

    pub(super) fn diagnostic(&self, reports: &CaseReporter) -> Option<Diagnostic> {
        self.0
            .as_ref()
            .map(|error| diagnostic(reports, error.phase, &*error.source))
    }

    pub(super) fn terminal(
        &self,
        reports: &CaseReporter,
        assertions: AssertionSummary,
    ) -> BatchEventData {
        let error = self.diagnostic(reports);
        let cleanup_errors = self.0.as_ref().map_or_else(Vec::new, |failure| {
            failure
                .cleanup_errors
                .iter()
                .map(|error| diagnostic(reports, CasePhase::Teardown, &**error))
                .collect()
        });
        BatchEventData::CaseFinished {
            status: if error.is_some() {
                CaseOutcome::Failed
            } else {
                CaseOutcome::Passed
            },
            assertions,
            error,
            cleanup_errors,
        }
    }

    pub(super) fn finish(self) -> Result<(), CaseRunError> {
        let Some(error) = self.0 else { return Ok(()) };
        if error.cleanup_errors.is_empty() {
            return match error.source.downcast::<crate::CaseDefinitionError>() {
                Ok(error) => Err((*error).into()),
                Err(source) => Err(CaseExecutionError { source, ..error }.into()),
            };
        }
        Err(error.into())
    }
}

fn diagnostic(
    reports: &CaseReporter,
    phase: CasePhase,
    error: &(dyn StdError + 'static),
) -> Diagnostic {
    Diagnostic {
        source: "case_runner".into(),
        message: reports.safe_summary(error.to_string()),
        phase: Some(phase),
        step_id: error
            .downcast_ref::<ScenarioError>()
            .map(|error| reports.safe_summary(error.step_id().into())),
        request_id: None,
        run_id: None,
    }
}
