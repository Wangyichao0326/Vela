//! Approval, workspace mutation, and the paired result returned to the model.

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod files;
mod read_ranges;

use core_e2e::{
    CaseDefinitionError, EventKind, FieldDifference, ModelExchange, ModelResponse, RequestMatcher,
    RunObservation, ScenarioContext, ScenarioError, ScenarioFuture, TestCase, TestConfigOverride,
    TestSuite, ToolCallScript,
};
use serde_json::{Value, json};
use vela_core::prelude::{ApprovalDecision, VelaEventKind, VelaSessionSnapshot};
use vela_core::protocol::contracts::session::HistoryItem;
use vela_core::protocol::{StepStatus, ToolOutcome};

use super::{run_event, unexpected};
use crate::support::{self, TestResult};

const SUITE: &str = "tools";
const ID: &str = "tools.write-file-approval";
const TOOL: &str = "edit";
const CALL: &str = "write-note-1";
const FILE: &str = "approved-note.txt";
const CONTENT: &str = "written after approval\n";
const INPUT: &str = "Write the approved note to the workspace.";
const ANSWER: &str = "The note was written.";

pub(super) fn suite() -> Result<TestSuite, CaseDefinitionError> {
    let config = TestConfigOverride::from_toml(
        r#"
[profiles.assistant]
policy_mode = "interactive"

[policy]
allow = []
deny = []
"#,
    )?;
    let args = json!({"ops":[{"id":"create","path":FILE,"content":CONTENT}]}).to_string();
    let tool = ToolCallScript::new(CALL, TOOL, [args])?;
    let suite = TestSuite::new(SUITE).case(read_ranges::case()?);
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    let suite = suite.case(files::case()?);
    Ok(suite.case(
        TestCase::new(ID, "One-time approval gates the file write and result")
            .tags(["approval", "tools"])
            .config(config)
            .model_script([
                ModelExchange::new("call-tool", ModelResponse::tool_calls([tool]))
                    .request(RequestMatcher::user_text(INPUT))
                    .request(RequestMatcher::tool_available(TOOL)),
                ModelExchange::new("receive-result", ModelResponse::text_sse([ANSWER])).request(
                    RequestMatcher::json("paired successful write", match_result),
                ),
            ])
            .scenario(scenario),
    ))
}

#[tokio::test]
#[ignore = "run with core-e2e-run"]
async fn edit_approval_round_trip() -> TestResult {
    support::run(SUITE, ID).await
}

fn scenario<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async move {
        let session = ctx.create_session("create-session", "approval").await?;
        let run = ctx.send_message("start-run", &session, INPUT).await?;
        approve_write(ctx, &run).await?;
        ctx.wait_for_model_call("tool-result-returned", "receive-result")
            .await?;
        let output = ctx.collect_run_output("final-answer", &run).await?;
        ctx.assert_finished_text("final-answer", &output, ANSWER)?;
        ctx.expect_file("verify-file", FILE, CONTENT).await?;
        let history = ctx.load_session("load-tool-history", &session).await?;
        assert_tool_history(ctx, &run, &history)
    })
}

async fn approve_write(
    ctx: &mut ScenarioContext<'_>,
    run: &RunObservation,
) -> Result<(), ScenarioError> {
    let approval = run_event(
        ctx,
        "approval-required",
        run,
        run.cursor,
        EventKind::ApprovalRequired,
    )
    .await?;
    let VelaEventKind::ApprovalRequired(required) = &approval.event.kind else {
        return Err(unexpected("approval-required"));
    };
    ctx.assert_that(
        "approval-required",
        "tool and call",
        &(required.tool_name.as_str(), required.tool_call_id.as_str()),
        &(TOOL, CALL),
    )?;
    ctx.expect_file_absent("before-approval", FILE).await?;
    let accepted = ctx
        .approve(
            "allow-once",
            &required.approval_id,
            ApprovalDecision::AllowOnce,
        )
        .await?;
    ctx.assert_that(
        "allow-once",
        "approval id",
        &accepted.approval_id,
        &required.approval_id,
    )?;

    let started = run_event(
        ctx,
        "tool-started",
        run,
        approval.cursor,
        EventKind::ToolStarted,
    )
    .await?;
    let VelaEventKind::ToolStarted(tool) = &started.event.kind else {
        return Err(unexpected("tool-started"));
    };
    ctx.assert_that(
        "tool-started",
        "started tool and call",
        &(tool.tool_name.as_str(), tool.tool_call_id.as_str()),
        &(TOOL, CALL),
    )?;
    let finished = run_event(
        ctx,
        "tool-finished",
        run,
        started.cursor,
        EventKind::ToolFinished,
    )
    .await?;
    let VelaEventKind::ToolFinished(tool) = &finished.event.kind else {
        return Err(unexpected("tool-finished"));
    };
    ctx.assert_that(
        "tool-finished",
        "successful tool and call",
        &(
            tool.tool_name.as_str(),
            tool.tool_call_id.as_str(),
            tool.success,
        ),
        &(TOOL, CALL, true),
    )
}

fn assert_tool_history(
    ctx: &mut ScenarioContext<'_>,
    run: &RunObservation,
    history: &VelaSessionSnapshot,
) -> Result<(), ScenarioError> {
    let completed: Vec<_> = history
        .session
        .entries
        .iter()
        .filter_map(|entry| match &entry.item {
            HistoryItem::Step(step)
                if step.run_id == run.run_id && !step.assistant_message.tool_calls.is_empty() =>
            {
                Some(step)
            }
            _ => None,
        })
        .collect();
    ctx.assert_that(
        "verify-tool-history",
        "one committed tool step",
        &completed.len(),
        &1,
    )?;
    let recorded = completed.first().and_then(|step| {
        let [call] = step.assistant_message.tool_calls.as_slice() else {
            return None;
        };
        let [result] = step.tool_results.as_slice() else {
            return None;
        };
        let ToolOutcome::Success { content, .. } = &result.outcome else {
            return None;
        };
        Some((
            step.status,
            call.name.as_str(),
            call.id.as_str(),
            result.tool_name.as_str(),
            result.tool_call_id.as_str(),
            successful_write(content),
        ))
    });
    ctx.assert_that(
        "verify-tool-history",
        "complete paired tool result",
        &recorded,
        &Some((StepStatus::Complete, TOOL, CALL, TOOL, CALL, true)),
    )
}

fn match_result(body: &Value) -> Result<(), FieldDifference> {
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let call = messages.iter().position(|message| {
        message.get("role").and_then(Value::as_str) == Some("assistant")
            && message
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|calls| {
                    calls.iter().any(|call| {
                        call.get("id").and_then(Value::as_str) == Some(CALL)
                            && call.pointer("/function/name").and_then(Value::as_str) == Some(TOOL)
                    })
                })
    });
    let Some(call) = call else {
        return Err(FieldDifference {
            path: "$.messages[].tool_calls".into(),
            expected: format!("{TOOL} call {CALL}"),
            actual: "matching assistant tool call missing".into(),
        });
    };
    let result = messages
        .iter()
        .enumerate()
        .skip(call + 1)
        .find(|(_, message)| {
            message.get("role").and_then(Value::as_str) == Some("tool")
                && message.get("tool_call_id").and_then(Value::as_str) == Some(CALL)
        });
    let Some((position, result)) = result else {
        return Err(FieldDifference {
            path: "$.messages[].tool_call_id".into(),
            expected: CALL.into(),
            actual: "paired tool result missing".into(),
        });
    };
    let output = result.get("content").and_then(Value::as_str);
    if output.is_some_and(successful_write) {
        return Ok(());
    }
    Err(FieldDifference {
        path: format!("$.messages[{position}].content"),
        expected: format!("successful write to {FILE}"),
        actual: output.unwrap_or("missing text").into(),
    })
}

fn successful_write(text: &str) -> bool {
    text.starts_with("committed all 1 op in 1 file\n")
        && text.contains(&format!("+++ {FILE}\n"))
        && text.contains(&format!("+{CONTENT}"))
}
