use std::num::NonZeroUsize;
use std::time::Duration;

use crate::{
    BatchEventData, CasePhase, CaseRunError, CaseRunner, ScenarioContext, ScenarioFuture, TestCase,
    TestSuite, run_suite,
};

use super::{TestResult, batch, noop, read_journal};

#[tokio::test]
async fn sequential_suite_keeps_order_and_continues_after_failures() -> TestResult {
    let reports = tempfile::tempdir()?;
    let batch = batch(reports.path())?;
    let suite = TestSuite::new("mixed")
        .case(
            TestCase::new("failed", "assertion failure")
                .no_model_requests()
                .scenario(fail),
        )
        .case(TestCase::new("undefined", "no scenario").no_model_requests())
        .case(
            TestCase::new("passed", "still runs")
                .no_model_requests()
                .scenario(noop),
        );

    let result = run_suite(&batch, &suite).await?;
    assert_eq!(result.suite_id, "mixed");
    assert_eq!((result.passed(), result.failed()), (1, 2));
    let ids: Vec<_> = result
        .cases
        .iter()
        .map(|case| case.case_id.as_str())
        .collect();
    assert_eq!(ids, ["failed", "undefined", "passed"]);
    assert!(
        matches!(&result.cases[0].result, Err(CaseRunError::Execution(error))
        if error.phase == CasePhase::Execute)
    );
    assert!(matches!(
        &result.cases[1].result,
        Err(CaseRunError::Definition(_))
    ));
    let events = read_journal(reports.path())?;
    let lifecycle: Vec<_> = events
        .iter()
        .filter_map(|event| match event.event {
            BatchEventData::CaseStarted { .. } => Some((event.case_id.as_str(), "start")),
            BatchEventData::CaseFinished { .. } => Some((event.case_id.as_str(), "finish")),
            _ => None,
        })
        .collect();
    assert_eq!(
        lifecycle,
        [
            ("failed", "start"),
            ("failed", "finish"),
            ("passed", "start"),
            ("passed", "finish"),
        ]
    );

    let repeated = run_suite(&batch, &suite).await?;
    assert_eq!(repeated.failed(), 3);
    assert!(
        repeated
            .cases
            .iter()
            .all(|case| matches!(case.result, Err(CaseRunError::Definition(_))))
    );
    batch.shutdown().await?;
    assert_eq!(read_journal(reports.path())?, events);
    Ok(())
}

#[tokio::test]
async fn rejects_ambiguous_catalog_or_invalid_wait_before_scheduling() -> TestResult {
    let reports = tempfile::tempdir()?;
    let writer = batch(reports.path())?;
    let case = || {
        TestCase::new("same", "duplicate")
            .no_model_requests()
            .scenario(noop)
    };
    let invalid = TestSuite::new("invalid").case(case()).case(case());
    assert!(run_suite(&writer, &invalid).await.is_err());
    assert!(
        CaseRunner::new(&writer)
            .run_suite_concurrent(
                &TestSuite::new("valid").case(case()),
                NonZeroUsize::MIN,
                Duration::ZERO
            )
            .await
            .is_err()
    );
    assert!(
        run_suite(&writer, &TestSuite::new("empty"))
            .await?
            .cases
            .is_empty()
    );
    writer.shutdown().await?;
    assert_eq!(read_journal(reports.path())?.len(), 0);
    Ok(())
}

fn fail<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async move { ctx.assert_that("fail", "deliberate mismatch", &1, &2) })
}
