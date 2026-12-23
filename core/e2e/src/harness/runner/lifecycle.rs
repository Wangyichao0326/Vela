//! Coordinate phase transitions, error precedence, and report confirmation.

use std::any::Any;
use std::future::Future;
use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::time::Duration;

use futures_util::FutureExt;
use thiserror::Error;
use tokio::time::{Instant, timeout_at};

use super::error::Failures;
use super::{CasePhase, CaseRunError};
use crate::harness::case::PreparedCase;
use crate::harness::runtime::{BoxError, Resources, Teardown, millis};
use crate::{
    AssertionSummary, BatchEventData, CaseReporter, ModelMatch, ModelVerification, ScenarioContext,
    ScenarioError, ScenarioFn,
};

#[cfg(test)]
#[path = "tests/admission.rs"]
mod tests;

#[derive(Debug, Error)]
enum LifecycleError {
    #[error("deadline elapsed during {0}")]
    Timeout(&'static str),
    #[error("deadline for {0} exceeds the supported range")]
    DeadlineRange(&'static str),
    #[error("scenario panicked: {0}")]
    Panic(String),
    #[error("{0} scenario assertions failed")]
    AssertionsFailed(u64),
    #[error("model verification failed: {0}")]
    Model(String),
}

#[derive(Clone, Copy)]
pub(super) struct CaseTiming {
    pub(super) deadline: Instant,
    pub(super) cleanup_timeout: Duration,
    pub(super) core_wait: Option<Duration>,
}

pub(super) async fn run(
    case: PreparedCase,
    reports: CaseReporter,
    parent: Option<PathBuf>,
    timing: CaseTiming,
) -> Result<(), CaseRunError> {
    let mut state = Execution::default();
    let scenario = case.scenario;
    match state.setup(case, parent, &reports, timing).await {
        Err(error) => state.failures.push(CasePhase::Setup, error),
        Ok(deadline) => {
            if let Err(error) = state.execute(scenario, &reports, deadline).await {
                state.failures.push(CasePhase::Execute, error);
            } else if let Err(error) = state.verify(&reports, deadline) {
                state.failures.push(CasePhase::Verify, error);
            }
        }
    }
    let cutoff = Instant::now()
        .checked_add(timing.cleanup_timeout)
        .unwrap_or_else(Instant::now);
    state.finalize(&reports, cutoff).await;
    state.failures.finish()
}

#[derive(Default)]
struct Execution {
    resources: Resources,
    failures: Failures,
    assertions: AssertionSummary,
    reported_start: bool,
    executed: bool,
    verified: Option<String>,
}

impl Execution {
    async fn setup(
        &mut self,
        case: PreparedCase,
        parent: Option<PathBuf>,
        reports: &CaseReporter,
        timing: CaseTiming,
    ) -> Result<Instant, BoxError> {
        let prepare = self.prepare(case, parent, reports);
        guarded(timing.deadline, reports, "setup", prepare).await?;
        let deadline = admit_core(
            reports,
            timing.deadline,
            timing.core_wait,
            self.resources.acquire_core_slot(),
        )
        .await?;
        let boot = self.resources.start_core(reports);
        guarded(deadline, reports, "Core startup", boot).await?;
        Ok(deadline)
    }

    async fn prepare(
        &mut self,
        case: PreparedCase,
        parent: Option<PathBuf>,
        reports: &CaseReporter,
    ) -> Result<(), BoxError> {
        let receipt = reports
            .submit(BatchEventData::CaseStarted {
                suite_id: case.suite_id,
                title: case.title,
                tags: case.tags,
                timeout_ms: millis(case.timeout),
                config: Some(case.config.summary),
            })
            .await?;
        self.reported_start = true;
        receipt.wait().await?;
        phase(reports, CasePhase::Setup)?;
        self.resources
            .prepare(parent, case.config.table, case.script, reports)
            .await
    }

    async fn execute(
        &mut self,
        scenario: ScenarioFn,
        reports: &CaseReporter,
        deadline: Instant,
    ) -> Result<(), BoxError> {
        phase(reports, CasePhase::Execute)?;
        self.executed = true;
        let mut context = ScenarioContext::new(&mut self.resources, reports, deadline);
        let body = AssertUnwindSafe(async { scenario(&mut context).await }).catch_unwind();
        let result = guarded(deadline, reports, "scenario execution", async {
            Ok(body.await)
        })
        .await;
        self.assertions = context.assertions;
        let step = context.last_step.as_deref().unwrap_or("scenario");
        match result {
            Ok(Ok(Ok(()))) if self.assertions.failed > 0 => {
                Err(LifecycleError::AssertionsFailed(self.assertions.failed).into())
            }
            Ok(Ok(outcome)) => outcome.map_err(Into::into),
            Ok(Err(panic)) => Err(ScenarioError::step(
                step,
                LifecycleError::Panic(panic_text(&*panic, reports)),
            )
            .into()),
            Err(error) if error.is::<LifecycleError>() => Err(ScenarioError::Step {
                step_id: step.into(),
                source: error,
            }
            .into()),
            Err(error) => Err(error),
        }
    }

    fn verify(&mut self, reports: &CaseReporter, deadline: Instant) -> Result<(), BoxError> {
        if Instant::now() >= deadline {
            return Err(LifecycleError::Timeout("model verification").into());
        }
        phase(reports, CasePhase::Verify)?;
        let ledger = self.resources.mock()?.verification();
        if let Some(error) = model_failure(&ledger, VerificationPoint::Running) {
            self.verified = Some(error.clone());
            return Err(LifecycleError::Model(error).into());
        }
        Ok(())
    }

    async fn finalize(&mut self, reports: &CaseReporter, cutoff: Instant) {
        if self.reported_start
            && let Err(error) = phase(reports, CasePhase::Teardown)
        {
            self.failures.note_report(error);
        }
        let mut cleanup = Teardown::default();
        let interrupted = {
            let release = self.resources.teardown(&mut cleanup);
            tokio::pin!(release);
            let interrupted = timeout_at(cutoff, &mut release).await.is_err();
            if interrupted {
                self.failures.push(
                    CasePhase::Teardown,
                    LifecycleError::Timeout("resource cleanup").into(),
                );
                interrupted_report(&self.failures, reports, "resource cleanup");
                // The same future retains the Core task, workspace and mock while they settle.
                release.await;
            }
            interrupted
        };
        for error in cleanup.errors {
            self.failures.push(CasePhase::Teardown, error);
        }
        if self.executed
            && let Some(error) = cleanup
                .ledger
                .as_ref()
                .and_then(|ledger| model_failure(ledger, VerificationPoint::Final))
            && self.verified.as_ref() != Some(&error)
        {
            self.failures
                .push(CasePhase::Teardown, LifecycleError::Model(error).into());
        }
        if !self.reported_start || interrupted {
            return;
        }
        self.finish_report(reports, cutoff).await;
    }

    async fn finish_report(&mut self, reports: &CaseReporter, cutoff: Instant) {
        match timeout_at(cutoff, reports.flush_case()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => self.failures.note_report(error),
            Err(_) => {
                self.failures.push(
                    CasePhase::Teardown,
                    LifecycleError::Timeout("report flush").into(),
                );
                interrupted_report(&self.failures, reports, "report flush");
                return;
            }
        }
        let terminal = self
            .failures
            .terminal(reports, std::mem::take(&mut self.assertions));
        match timeout_at(cutoff, reports.submit(terminal)).await {
            Ok(Ok(receipt)) => {
                if let Err(error) = receipt.wait().await {
                    self.failures.note_report(error);
                    interrupted_report(&self.failures, reports, "terminal confirmation");
                }
            }
            Ok(Err(error)) => {
                self.failures.note_report(error);
                interrupted_report(&self.failures, reports, "terminal submission");
            }
            Err(_) => {
                self.failures.push(
                    CasePhase::Teardown,
                    LifecycleError::Timeout("terminal submission").into(),
                );
                interrupted_report(&self.failures, reports, "terminal submission");
            }
        }
    }
}

async fn admit_core(
    reports: &CaseReporter,
    deadline: Instant,
    core_wait: Option<Duration>,
    acquire_slot: impl Future<Output = ()>,
) -> Result<Instant, BoxError> {
    let queued_at = Instant::now();
    let remaining = deadline.saturating_duration_since(queued_at);
    if remaining.is_zero() {
        return Err(LifecycleError::Timeout("setup").into());
    }
    let cutoff = match core_wait {
        Some(wait) => deadline_after(queued_at, wait, "Core slot admission")?,
        None => deadline,
    };
    guarded(cutoff, reports, "Core slot admission", async {
        acquire_slot.await;
        Ok(())
    })
    .await?;
    if core_wait.is_some() {
        deadline_after(Instant::now(), remaining, "case")
    } else {
        Ok(deadline)
    }
}

fn deadline_after(
    start: Instant,
    duration: Duration,
    operation: &'static str,
) -> Result<Instant, BoxError> {
    start
        .checked_add(duration)
        .ok_or_else(|| LifecycleError::DeadlineRange(operation).into())
}

fn interrupted_report(failures: &Failures, reports: &CaseReporter, operation: &str) {
    if let Some(diagnostic) = failures.diagnostic(reports) {
        let _ = writeln!(
            std::io::stderr().lock(),
            "core-e2e {operation}: {diagnostic:?}"
        );
        let _ = reports.try_record(BatchEventData::Error(diagnostic));
    }
}

fn phase(reports: &CaseReporter, phase: CasePhase) -> Result<(), crate::ReportError> {
    reports.try_record(BatchEventData::PhaseChanged { phase })
}

async fn guarded<T>(
    deadline: Instant,
    reports: &CaseReporter,
    operation: &'static str,
    work: impl Future<Output = Result<T, BoxError>>,
) -> Result<T, BoxError> {
    if Instant::now() >= deadline {
        return Err(LifecycleError::Timeout(operation).into());
    }
    tokio::select! {
        biased;
        result = timeout_at(deadline, work) => {
            let outcome = result.map_err(|_| LifecycleError::Timeout(operation))?;
            if outcome.is_ok() && Instant::now() >= deadline {
                Err(LifecycleError::Timeout(operation).into())
            } else {
                outcome
            }
        }
        error = reports.wait_for_failure() => Err(error.into()),
    }
}

fn panic_text(panic: &(dyn Any + Send), reports: &CaseReporter) -> String {
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("non-text panic payload");
    reports.safe_summary(message.into())
}

#[derive(Clone, Copy)]
enum VerificationPoint {
    Running,
    Final,
}

fn model_failure(ledger: &ModelVerification, point: VerificationPoint) -> Option<String> {
    const DIAGNOSTIC_LIMIT: usize = 5;
    let mut calls = ledger.calls.iter().filter(|call| {
        call.matching != ModelMatch::Matched
            || call.response_satisfied == Some(false)
            || (matches!(point, VerificationPoint::Final) && call.response_satisfied.is_none())
    });
    let examples: Vec<_> = calls.by_ref().take(DIAGNOSTIC_LIMIT).collect();
    if ledger.unconsumed.is_empty() && examples.is_empty() && ledger.service_errors.is_empty() {
        return None;
    }
    let count = examples.len() + calls.count();
    Some(format!(
        "{} unconsumed {:?}, {count} unexpected calls {examples:?}, {} service errors {:?}",
        ledger.unconsumed.len(),
        &ledger.unconsumed[..ledger.unconsumed.len().min(DIAGNOSTIC_LIMIT)],
        ledger.service_errors.len(),
        &ledger.service_errors[..ledger.service_errors.len().min(DIAGNOSTIC_LIMIT)],
    ))
}
