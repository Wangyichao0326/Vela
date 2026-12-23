//! Two interrupted attempts demonstrate stream reset and retry isolation.

use core_e2e::{
    CaseDefinitionError, EventKind, ExpectedTurn, ModelExchange, ModelResponse, RequestMatcher,
    ScenarioContext, ScenarioFuture, TestCase, TestConfigOverride,
};
use vela_core::VelaEventKind;

use super::super::{run_event, unexpected};
use super::SUITE;
use crate::support::{self, TestResult};

const ID: &str = "streaming.disconnect-retry";
const INPUT: &str = "Retry until the response completes.";
const ANSWER: &str = "Only the final attempt remains.";

pub(super) fn case() -> Result<TestCase, CaseDefinitionError> {
    let config = TestConfigOverride::from_toml("[providers.mock]\nmax_retries = 2")?;
    let interrupted = |id| {
        ModelExchange::new(id, ModelResponse::disconnect_after(1))
            .request(RequestMatcher::user_text(INPUT))
    };
    Ok(
        TestCase::new(ID, "Interrupted attempts reset text before retry")
            .tags(["retry", "streaming"])
            .config(config)
            .model_script([
                interrupted("first-disconnect"),
                interrupted("second-disconnect"),
                ModelExchange::new("complete-attempt", ModelResponse::text_sse([ANSWER]))
                    .request(RequestMatcher::user_text(INPUT)),
            ])
            .scenario(scenario),
    )
}

#[tokio::test]
#[ignore = "run with core-e2e-run"]
async fn disconnect_retries_and_resets_partial_text() -> TestResult {
    support::run(SUITE, ID).await
}

fn scenario<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async move {
        let session = ctx.create_session("create-session", "retry").await?;
        let run = ctx.send_message("start-run", &session, INPUT).await?;
        let mut cursor = run.cursor;
        for (step, attempt) in [("first-reset", 1), ("second-reset", 2)] {
            let frame = run_event(ctx, step, &run, cursor, EventKind::ModelStreamReset).await?;
            let VelaEventKind::ModelStreamReset(reset) = &frame.event.kind else {
                return Err(unexpected(step));
            };
            ctx.assert_that(
                step,
                "failed and next attempt",
                &(reset.failed_attempt, reset.next_attempt),
                &(attempt, attempt + 1),
            )?;
            cursor = frame.cursor;
        }
        let final_call = ctx
            .wait_for_model_call("final-model-call", "complete-attempt")
            .await?;
        ctx.assert_that(
            "final-model-call",
            "third model request",
            &final_call.request_seq,
            &3,
        )?;
        let output = ctx
            .collect_run_output("collect-after-retries", &run)
            .await?;
        ctx.assert_finished_text("collect-after-retries", &output, ANSWER)?;
        let history = ctx.load_session("load-retried-history", &session).await?;
        ctx.assert_committed_turns(
            "retry-history",
            &history,
            &[ExpectedTurn::complete(&run.run_id, INPUT, ANSWER)],
        )
    })
}
