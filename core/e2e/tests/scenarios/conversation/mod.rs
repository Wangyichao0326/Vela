//! Conversation history passed to the model and persisted in the session.

use core_e2e::{
    EventKind, ExpectedTurn, MessageMatcher, ModelExchange, ModelResponse, RequestMatcher,
    ScenarioContext, ScenarioFuture, TestCase, TestSuite,
};
use vela_core::VelaEventKind;

use super::{run_event, unexpected};
use crate::support::{self, TestResult};

const SUITE: &str = "conversation";
const ID: &str = "conversation.history-is-preserved";
const FIRST: &str = "Remember the blue notebook.";
const FIRST_REPLY: &str = "I remember the blue notebook.";
const SECOND: &str = "What did I ask you to remember?";
const SECOND_REPLY: &str = "The blue notebook.";

pub(super) fn suite() -> TestSuite {
    TestSuite::new(SUITE).case(
        TestCase::new(ID, "Two streamed turns survive a Core restart")
            .tags(["conversation", "history", "streaming"])
            .model_script([
                ModelExchange::new(
                    "first-turn",
                    ModelResponse::text_sse(["I remember ", "the blue notebook."]),
                )
                .request(RequestMatcher::user_text(FIRST)),
                ModelExchange::new(
                    "second-turn",
                    ModelResponse::text_sse(["The blue ", "notebook."]),
                )
                .request(RequestMatcher::messages_include_all([
                    MessageMatcher::user_text(FIRST),
                    MessageMatcher::assistant_text(FIRST_REPLY),
                    MessageMatcher::user_text(SECOND),
                ])),
            ])
            .scenario(scenario),
    )
}

#[tokio::test]
#[ignore = "run with core-e2e-run"]
async fn history_is_preserved() -> TestResult {
    support::run(SUITE, ID).await
}

fn scenario<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async move {
        let session = ctx.create_session("create-session", "history").await?;

        let first = ctx.send_message("first-run", &session, FIRST).await?;
        let delta = run_event(
            ctx,
            "first-delta",
            &first,
            first.cursor,
            EventKind::ModelTextDelta,
        )
        .await?;
        let VelaEventKind::ModelTextDelta(first_delta) = &delta.event.kind else {
            return Err(unexpected("first-delta"));
        };
        ctx.assert_that(
            "first-delta",
            "first streamed chunk",
            first_delta.delta.as_str(),
            "I remember ",
        )?;
        let output = ctx.collect_run_output("first-answer", &first).await?;
        ctx.assert_finished_text("first-answer", &output, FIRST_REPLY)?;

        let second = ctx.send_message("second-run", &session, SECOND).await?;
        ctx.assert_that(
            "second-run",
            "separate run identifiers",
            &(first.run_id != second.run_id),
            &true,
        )?;
        ctx.wait_for_model_call("second-request-history", "second-turn")
            .await?;
        let output = ctx.collect_run_output("second-answer", &second).await?;
        ctx.assert_finished_text("second-answer", &output, SECOND_REPLY)?;

        let turns = [
            ExpectedTurn::complete(&first.run_id, FIRST, FIRST_REPLY),
            ExpectedTurn::complete(&second.run_id, SECOND, SECOND_REPLY),
        ];
        let history = ctx.load_session("load-history", &session).await?;
        ctx.assert_committed_turns("committed-history", &history, &turns)?;
        ctx.reopen_core("restart-sqlite").await?;
        let history = ctx.load_session("load-after-restart", &session).await?;
        ctx.assert_committed_turns("persisted-history", &history, &turns)
    })
}
