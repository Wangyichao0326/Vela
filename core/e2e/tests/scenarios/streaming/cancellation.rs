//! Cancel a paused stream and start a new run in the same session.

use core_e2e::{
    CaseDefinitionError, EventKind, ExpectedTurn, ModelExchange, ModelResponse, ModelStreamEnd,
    RequestMatcher, RunObservation, ScenarioContext, ScenarioError, ScenarioFuture, TestCase,
    TestConfigOverride,
};
use vela_core::prelude::{CancelReason, RunOutcome, VelaEventKind, VelaSessionSnapshot};
use vela_core::protocol::contracts::session::HistoryItem;

use super::super::{run_event, unexpected};
use super::SUITE;
use crate::support::{self, TestResult};

const ID: &str = "streaming.cancel-and-recover";
const CANCEL: &str = "Start a response that can be stopped.";
const PREFIX: &str = "unfinished prefix";
const RECOVER: &str = "Continue with a clean response.";
const ANSWER: &str = "The session recovered.";

pub(super) fn case() -> Result<TestCase, CaseDefinitionError> {
    let config = TestConfigOverride::from_toml("[providers.mock]\ntimeout_secs = 30")?;
    Ok(
        TestCase::new(ID, "Canceled streaming run releases the session")
            .tags(["cancellation", "streaming"])
            .config(config)
            .model_script([
                ModelExchange::new("pause", ModelResponse::pause_after([PREFIX], "hold"))
                    .request(RequestMatcher::user_text(CANCEL)),
                ModelExchange::new("recover", ModelResponse::text_sse([ANSWER]))
                    .request(RequestMatcher::user_text(RECOVER)),
            ])
            .scenario(scenario),
    )
}

#[tokio::test]
#[ignore = "run with core-e2e-run"]
async fn paused_stream_can_be_canceled_and_session_recovers() -> TestResult {
    support::run(SUITE, ID).await
}

fn scenario<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async move {
        let session = ctx.create_session("create-session", "cancellation").await?;
        let stopped = ctx.send_message("run-to-cancel", &session, CANCEL).await?;
        cancel_after_delta(ctx, &stopped).await?;

        let next = ctx
            .send_message("recover-session", &session, RECOVER)
            .await?;
        let output = ctx.collect_run_output("recovery-answer", &next).await?;
        ctx.assert_finished_text("recovery-answer", &output, ANSWER)?;
        let request = ctx
            .wait_for_model_call("recovery-model-request", "recover")
            .await?;
        ctx.assert_that(
            "recovery-model-request",
            "second model request",
            &request.request_seq,
            &2,
        )?;
        let history = ctx.load_session("load-after-recovery", &session).await?;
        assert_canceled_history(ctx, &stopped, &history)?;
        ctx.assert_committed_turns(
            "recovered-history",
            &history,
            &[ExpectedTurn::complete(&next.run_id, RECOVER, ANSWER)],
        )
    })
}

async fn cancel_after_delta(
    ctx: &mut ScenarioContext<'_>,
    run: &RunObservation,
) -> Result<(), ScenarioError> {
    let first = run_event(
        ctx,
        "first-delta",
        run,
        run.cursor,
        EventKind::ModelTextDelta,
    )
    .await?;
    let VelaEventKind::ModelTextDelta(delta) = &first.event.kind else {
        return Err(unexpected("first-delta"));
    };
    let ack = ctx.cancel_run("cancel-run", &run.run_id).await?;
    ctx.assert_that(
        "first-delta",
        "paused prefix reached Core",
        delta.delta.as_str(),
        PREFIX,
    )?;
    ctx.assert_that("cancel-run", "cancel accepted", &ack.accepted, &true)?;
    let terminal = run_event(ctx, "canceled", run, first.cursor, EventKind::RunCancelled).await?;
    let VelaEventKind::RunCancelled(canceled) = &terminal.event.kind else {
        return Err(unexpected("canceled"));
    };
    let reason = match canceled.outcome {
        RunOutcome::Cancelled { reason, .. } => Some(reason),
        _ => None,
    };
    ctx.assert_that(
        "canceled",
        "user cancellation reason",
        &reason,
        &Some(CancelReason::UserRequested),
    )?;
    let closed = ctx
        .wait_for_model_peer_close("provider-peer-closed", "pause")
        .await?;
    ctx.assert_that(
        "provider-peer-closed",
        "first stream closed by Core",
        &(closed.request_seq, closed.stream_end),
        &(1, Some(ModelStreamEnd::PeerClosed)),
    )
}

fn assert_canceled_history(
    ctx: &mut ScenarioContext<'_>,
    run: &RunObservation,
    history: &VelaSessionSnapshot,
) -> Result<(), ScenarioError> {
    let entries: Vec<_> = history
        .session
        .entries
        .iter()
        .filter_map(|entry| match &entry.item {
            HistoryItem::UserMessage {
                run_id, message, ..
            } if *run_id == run.run_id => Some(("user", message.plain_text())),
            HistoryItem::Step(step) if step.run_id == run.run_id => {
                Some(("assistant", step.assistant_message.plain_text()))
            }
            _ => None,
        })
        .collect();
    ctx.assert_that(
        "canceled-history",
        "canceled run committed only the input",
        entries.as_slice(),
        &[("user", CANCEL.to_owned())],
    )
}
