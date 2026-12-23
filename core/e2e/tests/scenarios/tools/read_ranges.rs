//! Check the actual model-facing messages for three independent calls in one step.

use core_e2e::{
    CaseDefinitionError, FieldDifference, ModelExchange, ModelResponse, RequestMatcher,
    ScenarioContext, ScenarioError, ScenarioFuture, TestCase, TestConfigOverride, ToolCallScript,
};
use serde_json::{Value, json};

use super::SUITE;
use crate::support::{self, TestResult};

const ID: &str = "tools.read-ranges";
const INPUT: &str = "Read selected lines.";
const ANSWER: &str = "Read two lines.";

pub(super) fn case() -> Result<TestCase, CaseDefinitionError> {
    let config = TestConfigOverride::from_toml(
        r#"
[profiles.assistant]
policy_mode = "interactive"
tool_allowlist = { allow = ["files"] }
[policy]
protected_paths = ["private.txt"]
"#,
    )?;
    let call = |id: &str, path: &str, ranges: Value| {
        let args = json!({"ops":[{"id":"selection","op":"read","path":path, "ranges":ranges}]});
        ToolCallScript::new(id, "files", [args.to_string()])
    };
    let calls = [
        call("selected", "note.txt", json!([[3, 3], [1, 1]]))?,
        call("bad", "note.txt", json!([[1, 1], [3, 2]]))?,
        call("denied", "private.txt", json!([[1, 1]]))?,
    ];
    Ok(TestCase::new(
        ID,
        "Pair selected lines, invalid ranges and a protected read",
    )
    .tags(["tools", "policy"])
    .config(config)
    .model_script([
        ModelExchange::new("read", ModelResponse::tool_calls(calls))
            .request(RequestMatcher::user_text(INPUT))
            .request(RequestMatcher::tool_available("files")),
        ModelExchange::new("results", ModelResponse::text_sse([ANSWER]))
            .request(RequestMatcher::tool_result(
                "selected",
                "[ops[0] selection] ok\nnote.txt:1: first\nnote.txt:3: last\n",
            ))
            .request(RequestMatcher::json("safe errors", check_errors)),
    ])
    .scenario(scenario))
}

fn check_errors(body: &Value) -> Result<(), FieldDifference> {
    for (id, code, hint) in [
        ("bad", "invalid_tool_args", "invalid_ranges"),
        ("denied", "policy_denied", "access_denied"),
    ] {
        let result = body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|msg| msg["role"] == "tool" && msg["tool_call_id"] == id)
            .and_then(|msg| msg["content"].as_str())
            .and_then(|text| serde_json::from_str::<Value>(text).ok());
        if !result.is_some_and(|reply| {
            reply["error"]["code"] == code
                && reply["error"]["retryable"] == (id == "bad")
                && reply["error"]["message"]
                    .as_str()
                    .is_some_and(|text| text.contains(hint))
                && !reply.to_string().contains("private.txt")
                && !reply.to_string().contains("PRIVATE")
        }) {
            return Err(FieldDifference {
                path: format!("$.messages[tool_call_id={id}]"),
                expected: code.into(),
                actual: "missing or unsafe diagnostic".into(),
            });
        }
    }
    Ok(())
}

fn scenario<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async move {
        let root = ctx.working_directory("fixture")?.to_owned();
        for (path, text) in [
            ("note.txt", "first\nPRIVATE\nlast\n"),
            ("private.txt", "PRIVATE"),
        ] {
            tokio::fs::write(root.join(path), text)
                .await
                .map_err(|err| ScenarioError::step("fixture", err))?;
        }
        let session = ctx.create_session("session", "ranges").await?;
        let run = ctx.send_message("start", &session, INPUT).await?;
        let output = ctx.collect_run_output("answer", &run).await?;
        ctx.assert_finished_text("answer", &output, ANSWER)
    })
}

#[tokio::test]
#[ignore = "run with core-e2e-run"]
async fn read_ranges_and_safe_errors() -> TestResult {
    support::run(SUITE, ID).await
}
