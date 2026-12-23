use std::fs;
use std::time::Duration;

use crate::{
    BatchEventData, CaseOutcome, CasePhase, CaseRunError, CaseRunner, EventFilter, EventKind,
    ExpectedTurn, ModelExchange, ModelResponse, RequestMatcher, ScenarioContext, ScenarioError,
    ScenarioFuture, TestCase, TestConfigOverride, TestSuite,
};

use super::{TestResult, batch, noop, read_journal};

fn unconsumed() -> ModelExchange {
    ModelExchange::new("waiting-for-model", ModelResponse::text_sse(["unused"]))
}

#[tokio::test]
async fn success_runs_all_phases_and_reopens_the_same_sqlite_database() -> TestResult {
    let directory = tempfile::tempdir()?;
    let reports = directory.path().join("reports");
    let work = directory.path().join("work");
    fs::create_dir(&work)?;
    let batch = batch(&reports)?;
    let suite = TestSuite::new("persistence").case(
        TestCase::new("persist", "reopen SQLite")
            .model_script([
                ModelExchange::new("answer", ModelResponse::text_sse(["one"]))
                    .request(RequestMatcher::user_text("hello")),
            ])
            .scenario(persist),
    );
    let runner = CaseRunner::new(&batch).with_temp_parent(&work);
    runner.run(&suite, "persist").await?;
    assert!(matches!(
        runner.run(&suite, "persist").await,
        Err(CaseRunError::Definition(_))
    ));
    assert_eq!(fs::read_dir(&work)?.count(), 0);

    let events = read_journal(&reports)?;
    let phases: Vec<_> = events
        .iter()
        .filter_map(|event| match event.event {
            BatchEventData::PhaseChanged { phase } => Some(phase),
            _ => None,
        })
        .collect();
    assert_eq!(
        phases,
        [
            CasePhase::Setup,
            CasePhase::Execute,
            CasePhase::Verify,
            CasePhase::Teardown
        ]
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.event, BatchEventData::CaseFinished { .. }))
            .count(),
        1
    );
    assert!(matches!(
        events.last().map(|event| &event.event),
        Some(BatchEventData::CaseFinished { status: CaseOutcome::Passed, assertions, .. }) if assertions.passed == 6
    ));
    batch.shutdown().await?;
    Ok(())
}

fn persist<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async move {
        let workspace = ctx.working_directory("workspace")?.to_owned();
        ctx.expect_file_absent("before", "fixture.txt").await?;
        tokio::fs::write(workspace.join("fixture.txt"), "fixture")
            .await
            .map_err(|error| ScenarioError::step("write fixture", error))?;
        ctx.expect_file("after", "fixture.txt", "fixture").await?;
        let session = ctx.create_session("session", "persistence").await?;
        let run = ctx.send_message("start", &session, "hello").await?;
        ctx.wait_for_model_call("model input", "answer").await?;
        let output = ctx.collect_run_output("stream", &run).await?;
        ctx.assert_finished_text("output", &output, "one")?;
        let turns = [ExpectedTurn::complete(&run.run_id, "hello", "one")];
        let history = ctx.load_session("before reboot", &session).await?;
        ctx.assert_committed_turns("committed", &history, &turns)?;
        ctx.reopen_core("reopen").await?;
        let history = ctx.load_session("after reboot", &session).await?;
        ctx.assert_committed_turns("reloaded", &history, &turns)
    })
}

#[tokio::test]
async fn assertion_keeps_primary_failure_and_appends_model_failure() -> TestResult {
    let directory = tempfile::tempdir()?;
    let reports = directory.path().join("reports");
    let work = directory.path().join("work");
    fs::create_dir(&work)?;
    let batch = batch(&reports)?;
    let suite = TestSuite::new("diagnostics")
        .case(
            TestCase::new("failed", "assertion")
                .config(TestConfigOverride::from_toml(
                    "[providers.mock]\napi_key = \"private-fixture-value\"",
                )?)
                .model_script([unconsumed()])
                .scenario(fail_assertion),
        )
        .case(
            TestCase::new("next", "core available after failure")
                .no_model_requests()
                .scenario(noop),
        );
    let runner = CaseRunner::new(&batch).with_temp_parent(&work);
    let result = runner.run(&suite, "failed").await;
    assert!(matches!(result, Err(CaseRunError::Execution(error)) if
        error.phase == CasePhase::Execute && error.source.is::<ScenarioError>()
        && error.cleanup_errors.iter().any(|error| error.to_string().contains("waiting-for-model"))
    ));
    runner.run(&suite, "next").await?;
    assert_eq!(fs::read_dir(&work)?.count(), 0);
    let raw = fs::read_to_string(reports.join("events.jsonl"))?;
    assert!(!raw.contains("private-fixture-value"));
    let events = read_journal(&reports)?;
    assert!(events.iter().any(|event| matches!(
        &event.event,
        BatchEventData::CaseFinished { status: CaseOutcome::Failed, error: Some(failure), cleanup_errors, .. }
            if failure.step_id.as_deref() == Some("check") && cleanup_errors.len() == 1
    )));
    batch.shutdown().await?;
    Ok(())
}

fn fail_assertion<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async move {
        ctx.assert_that(
            "check",
            "known mismatch",
            "private-fixture-value",
            "expected",
        )
    })
}

#[tokio::test]
async fn step_timeout_and_missing_expectations_land_in_their_own_phases() -> TestResult {
    let directory = tempfile::tempdir()?;
    let batch = batch(directory.path())?;
    let suite = TestSuite::new("bounds")
        .case(
            TestCase::new("timeout", "event timeout")
                .no_model_requests()
                .scenario(wait_for_missing),
        )
        .case(
            TestCase::new("verify", "script not used")
                .model_script([unconsumed()])
                .scenario(noop),
        );
    let runner = CaseRunner::new(&batch);
    let timeout = runner.run(&suite, "timeout").await;
    assert!(
        matches!(timeout, Err(CaseRunError::Execution(error)) if error.phase == CasePhase::Execute
        && error.source.downcast_ref::<ScenarioError>().is_some_and(|error| error.step_id() == "missing-event"))
    );
    let missing = runner.run(&suite, "verify").await;
    assert!(
        matches!(missing, Err(CaseRunError::Execution(error)) if error.phase == CasePhase::Verify
        && error.source.to_string().contains("waiting-for-model") && error.cleanup_errors.is_empty())
    );
    batch.shutdown().await?;
    Ok(())
}

fn wait_for_missing<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async move {
        ctx.set_step_timeout(Duration::from_millis(20));
        let cursor = ctx.cursor("missing-event")?;
        let filter = EventFilter {
            kind: Some(EventKind::RunFinished),
            ..EventFilter::default()
        };
        ctx.wait_for_event("missing-event", cursor, &filter).await?;
        Ok(())
    })
}

#[tokio::test]
async fn unwind_and_handled_assertion_still_fail_and_cleanup() -> TestResult {
    let directory = tempfile::tempdir()?;
    let reports = directory.path().join("reports");
    let work = directory.path().join("work");
    fs::create_dir(&work)?;
    let batch = batch(&reports)?;
    let suite = TestSuite::new("failures")
        .case(
            TestCase::new("unwind", "scenario unwind")
                .no_model_requests()
                .scenario(unwind),
        )
        .case(
            TestCase::new("ignored", "handled assertion")
                .no_model_requests()
                .scenario(ignore_assertion),
        );
    let runner = CaseRunner::new(&batch).with_temp_parent(&work);
    let unwind = runner.run(&suite, "unwind").await;
    assert!(
        matches!(unwind, Err(CaseRunError::Execution(error)) if error.phase == CasePhase::Execute
        && error.source.downcast_ref::<ScenarioError>().is_some_and(|error| error.step_id() == "panic-step"))
    );
    let ignored = runner.run(&suite, "ignored").await;
    assert!(
        matches!(ignored, Err(CaseRunError::Execution(error)) if error.phase == CasePhase::Execute
        && error.source.to_string().contains("assertions failed"))
    );
    assert_eq!(fs::read_dir(&work)?.count(), 0);
    let events = read_journal(&reports)?;
    let failed = events
        .iter()
        .filter(|event| {
            matches!(
                event.event,
                BatchEventData::CaseFinished {
                    status: CaseOutcome::Failed,
                    ..
                }
            )
        })
        .count();
    assert_eq!(failed, 2);
    batch.shutdown().await?;
    Ok(())
}

fn unwind<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async move {
        let _deadline = ctx.step("panic-step");
        std::panic::resume_unwind(Box::new("injected scenario unwind"));
    })
}

fn ignore_assertion<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async move {
        let _ = fail_assertion(ctx).await;
        Ok(())
    })
}

#[tokio::test]
async fn case_deadline_includes_waiting_for_the_core_slot() -> TestResult {
    let _busy = crate::adapters::CORE_SLOT.lock().await;
    let directory = tempfile::tempdir()?;
    let work = directory.path().join("work");
    fs::create_dir(&work)?;
    let batch = batch(directory.path())?;
    let suite = TestSuite::new("deadline").case(
        TestCase::new("waiting", "lease timeout")
            .timeout(Duration::from_millis(150))
            .no_model_requests()
            .scenario(noop),
    );
    let result = CaseRunner::new(&batch)
        .with_temp_parent(&work)
        .run(&suite, "waiting")
        .await;
    assert!(matches!(result, Err(CaseRunError::Execution(error))
        if error.phase == CasePhase::Setup && error.source.to_string().contains("deadline")));
    assert_eq!(fs::read_dir(&work)?.count(), 0);
    let events = read_journal(directory.path())?;
    assert!(matches!(
        events.last().map(|event| &event.event),
        Some(BatchEventData::CaseFinished {
            status: CaseOutcome::Failed,
            ..
        })
    ));
    batch.shutdown().await?;
    Ok(())
}
