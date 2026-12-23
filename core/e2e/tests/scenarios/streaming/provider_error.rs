//! A rejected model HTTP request surfaces publicly as a failed run.

use core_e2e::{
    ModelExchange, ModelResponse, RequestMatcher, ScenarioContext, ScenarioFuture, TestCase,
};
use hyper::StatusCode;
use vela_core::prelude::{RunOutcome, RunStatus, VelaEventKind};
use vela_core::protocol::SystemError;
use vela_core::protocol::contracts::session::HistoryItem;

use super::super::unexpected;
use super::SUITE;
use crate::support::{self, TestResult};

const ID: &str = "streaming.model-http-error";
const INPUT: &str = "Exercise a provider rejection.";
const ERROR: &str = "fixture provider rejected the prompt";

pub(super) fn case() -> TestCase {
    TestCase::new(ID, "HTTP rejection is a public run failure")
        .tags(["model-error"])
        .model_script([ModelExchange::new(
            "reject",
            ModelResponse::http_error(StatusCode::BAD_REQUEST, ERROR),
        )
        .request(RequestMatcher::user_text(INPUT))])
        .scenario(scenario)
}

#[tokio::test]
#[ignore = "run with core-e2e-run"]
async fn model_http_error_surfaces_as_run_failure() -> TestResult {
    support::run(SUITE, ID).await
}

fn scenario<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async move {
        let session = ctx
            .create_session("create-session", "provider-error")
            .await?;
        let run = ctx.send_message("start-run", &session, INPUT).await?;
        let output = ctx.collect_run_output("provider-failure", &run).await?;
        let VelaEventKind::RunFailed(failed) = &output.terminal.event.kind else {
            return Err(unexpected("provider-failure"));
        };
        let details = match &failed.outcome {
            RunOutcome::Failed {
                error: SystemError::ModelProviderError { provider, message },
                ..
            } => Some((
                provider.as_deref(),
                message.contains("HTTP 400"),
                message.contains(ERROR),
            )),
            _ => None,
        };
        ctx.assert_that(
            "provider-failure",
            "upstream rejection reaches the run",
            &details,
            &Some((Some("mock"), true, true)),
        )?;
        ctx.assert_that(
            "provider-failure",
            "no streamed reply",
            output.text.as_str(),
            "",
        )?;
        let history = ctx.load_session("load-after-rejection", &session).await?;
        let status = history
            .session
            .latest_run
            .as_ref()
            .map(|summary| (&summary.run_id, summary.status));
        ctx.assert_that(
            "failed-history",
            "committed failed run",
            &status,
            &Some((&run.run_id, RunStatus::Failed)),
        )?;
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
            "failed-history",
            "rejected run committed only the input",
            entries.as_slice(),
            &[("user", INPUT.to_owned())],
        )?;
        ctx.assert_that(
            "failed-history",
            "session released the failed run",
            &history.active_runs.is_empty(),
            &true,
        )
    })
}
