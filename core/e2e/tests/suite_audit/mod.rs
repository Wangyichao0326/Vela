//! Run overlapping case lifecycles against real Core and isolated `SQLite` stores.

use std::num::NonZeroUsize;
use std::time::Duration;

use core_e2e::{
    BatchEvent, BatchEventData, BatchReporter, CaseOutcome, CaseRunner, ExpectedTurn,
    ModelExchange, ModelResponse, ReportReader, RequestMatcher, ScenarioContext, ScenarioError,
    ScenarioFuture, TestCase, TestSuite,
};

use crate::support::TestResult;

const CASES: usize = 8;
const CONCURRENCY: NonZeroUsize = NonZeroUsize::MIN.saturating_add(2);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bounded_suite_isolates_workspaces_sqlite_and_journal() -> TestResult {
    let root = tempfile::tempdir()?;
    let reports = root.path().join("reports");
    let work = root.path().join("work");
    std::fs::create_dir(&work)?;
    let batch = BatchReporter::start(
        &reports,
        "concurrency-audit",
        NonZeroUsize::MIN.saturating_add(255),
    )?;
    let mut suite = TestSuite::new("concurrency-audit");
    for index in 0..CASES {
        suite = suite.case(
            TestCase::new(
                format!("audit-{index}"),
                "independent workspace and SQLite WAL",
            )
            .model_script(
                [ModelExchange::new("reply", ModelResponse::text_sse(["ok"]))
                    .request(RequestMatcher::user_text("audit"))],
            )
            .scenario(audit),
        );
    }

    let result = CaseRunner::new(&batch)
        .with_temp_parent(&work)
        .run_suite_concurrent(&suite, CONCURRENCY, Duration::from_secs(30))
        .await?;
    assert_eq!(
        (result.passed(), result.failed()),
        (CASES, 0),
        "{result:#?}"
    );
    for (index, case) in result.cases.iter().enumerate() {
        assert_eq!(case.case_id, format!("audit-{index}"));
    }
    batch.shutdown().await?;
    assert!(std::fs::read_dir(&work)?.next().transpose()?.is_none());
    let events = ReportReader::new(reports).events("concurrency-audit", 0, None)?;
    verify_journal(&events);
    Ok(())
}

fn verify_journal(events: &[BatchEvent]) {
    let mut active = std::collections::HashSet::new();
    let mut finished = std::collections::HashSet::new();
    let mut peak = 0;
    for (expected_seq, event) in (1..).zip(events) {
        assert_eq!(event.seq, expected_seq);
        let id = event.case_id.as_str();
        match event.event {
            BatchEventData::CaseStarted { .. } => {
                assert!(!finished.contains(id));
                assert!(active.insert(id));
                peak = peak.max(active.len());
            }
            BatchEventData::CaseFinished { status, .. } => {
                assert_eq!(status, CaseOutcome::Passed);
                assert!(active.remove(id));
                assert!(finished.insert(id));
            }
            _ => assert!(active.contains(id)),
        }
    }
    assert!(active.is_empty());
    assert_eq!(finished.len(), CASES);
    assert!(
        (2..=CONCURRENCY.get()).contains(&peak),
        "peak lifecycles: {peak}"
    );
}

fn audit<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async move {
        let workspace = ctx.working_directory("workspace")?.to_owned();
        ctx.expect_file_absent("clean workspace", "note.txt")
            .await?;
        tokio::fs::write(workspace.join("note.txt"), "suite audit")
            .await
            .map_err(|error| ScenarioError::step("write note", error))?;
        ctx.expect_file("check note", "note.txt", "suite audit")
            .await?;

        let session = ctx.create_session("session", "audit").await?;
        let wal = workspace.join("../sessions.db-wal");
        let metadata = tokio::fs::metadata(wal)
            .await
            .map_err(|error| ScenarioError::step("SQLite WAL", error))?;
        ctx.assert_that("SQLite WAL", "own journal file", &metadata.is_file(), &true)?;

        let run = ctx.send_message("start", &session, "audit").await?;
        let output = ctx.collect_run_output("output", &run).await?;
        ctx.assert_finished_text("output", &output, "ok")?;
        ctx.reopen_core("reopen SQLite").await?;
        let history = ctx.load_session("reloaded history", &session).await?;
        let turns = [ExpectedTurn::complete(&run.run_id, "audit", "ok")];
        ctx.assert_committed_turns("durable history", &history, &turns)
    })
}
