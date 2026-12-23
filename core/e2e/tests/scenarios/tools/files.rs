//! Exercise virtual filesystem alongside ordinary tools in a single assistant step.
use core_e2e::{
    CaseDefinitionError, FieldDifference, ModelExchange, ModelResponse, RequestMatcher,
    ScenarioContext, ScenarioError, ScenarioFuture, TestCase, TestConfigOverride, ToolCallScript,
};
use serde_json::{Value, json};

use super::SUITE;
use crate::support::{self, TestResult};

const ID: &str = "tools.files";
const INPUT: &str = "Inspect the workspace.";
const ANSWER: &str = "Checked.";

pub(super) fn case() -> Result<TestCase, CaseDefinitionError> {
    let config = TestConfigOverride::from_toml(
        r#"
[profiles.assistant]
policy_mode = "interactive"

[policy]
protected_paths = ["private.txt"]
"#,
    )?;
    let files =
        |id: &str, ops: Value| ToolCallScript::new(id, "files", [json!({"ops":ops}).to_string()]);
    let calls = [
        files(
            "batch",
            json!([
                {"op":"search","id":"find","query":"needle","path":"."},
                {"op":"context","id":"ctx","from":"find","context":1},
                {"op":"read","id":"miss","path":"missing","ranges":[[1,1]]},
                {"op":"search","id":"empty","query":"*.txt","output":"files"}
            ]),
        )?,
        files("single",json!([{"op":"read","id":"one","path":"a.txt","start_line":1,"end_line":1}]))?,
        files(
            "denied",
            json!([
                {"op":"list","id":"root","path":"."},
                {"op":"read","id":"secret","path":"private.txt","ranges":[[1,1]]}
            ]),
        )?,
        files(
            "invalid",
            json!([{"op":"shell","id":"a","command":"PRIVATE"}]),
        )?,
        ToolCallScript::new(
            "mixed",
            "files",
            [json!({"resume":"PRIVATE","ops":[]}).to_string()],
        )?,
        ToolCallScript::new(
            "unknown",
            "files",
            [json!({"resume":"0".repeat(32)}).to_string()],
        )?,
        ToolCallScript::new("edit_denied", "edit", [json!({"ops":[
            {"id":"first","path":"a.txt","version":"0".repeat(32),"line":1,"old_text":"start","new_text":"PRIVATE"},
            {"id":"second","path":"private.txt","version":"0".repeat(32),"line":1,"old_text":"needle","new_text":"PRIVATE"}
        ]}).to_string()])?,
        ToolCallScript::new("edit_invalid", "edit", [json!({"resume":"0".repeat(32)}).to_string()])?,
    ];
    let prefix = std::sync::Arc::new(std::sync::OnceLock::new());
    let check_prefix = move |body: &Value| {
        let current = json!([body["messages"][0], body["tools"]]);
        if body["messages"][0]["role"] != "system"
            || prefix.get_or_init(|| current.clone()) != &current
        {
            return Err(FieldDifference {
                path: "system and tools".into(),
                expected: "stable prefix".into(),
                actual: "prefix changed".into(),
            });
        }
        Ok(())
    };
    Ok(TestCase::new(
        ID,
        "Workspace filesystem preserves order, permissions and recovery",
    )
    .tags(["tools", "policy"])
    .config(config)
    .model_script([
        ModelExchange::new("read", ModelResponse::tool_calls(calls))
            .request(RequestMatcher::json("initial prefix", check_prefix.clone()))
            .request(RequestMatcher::tool_available("shell"))
            .request(RequestMatcher::tool_available("files"))
            .request(RequestMatcher::tool_available("edit")),
        ModelExchange::new("results", ModelResponse::text_sse([ANSWER]))
            .request(RequestMatcher::json("same prefix", check_prefix))
            .request(RequestMatcher::json("filesystem replies", check_results)),
    ])
    .scenario(scenario))
}

fn check_results(body: &Value) -> Result<(), FieldDifference> {
    if !body["messages"]
        .as_array()
        .and_then(|items| items.last())
        .is_some_and(|m| m["role"] == "tool")
    {
        return Err(FieldDifference {
            path: "messages[-1].role".into(),
            expected: "tool".into(),
            actual: "unexpected tail".into(),
        });
    }
    let messages = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "tool")
        .collect::<Vec<_>>();
    for (index, (id, expected)) in [
        (
            "batch",
            &[
                "[ops[0] find] ok",
                "[version=",
                "a.txt:2: needle",
                "a.txt:1: start",
                "failed missing",
                "[ops[3] empty] ok (0 files with matching content)",
            ][..],
        ),
        ("single", &["1: start"]),
        (
            "denied",
            &["policy_denied", "ops[1] access_denied: path_policy"],
        ),
        (
            "invalid",
            &["invalid_tool_args", "ops[0] id=a invalid_operation"],
        ),
        ("mixed", &["invalid_tool_args", "invalid_resume"]),
        ("unknown", &["tool_exec_failed", "resume_unavailable"]),
        ("edit_denied", &["policy_denied", "ops[1]", "access_denied"]),
        ("edit_invalid", &["invalid_tool_args", "invalid_plan"]),
    ]
    .into_iter()
    .enumerate()
    {
        if !messages.get(index).is_some_and(|m| {
            let text = m["content"].as_str().unwrap_or_default();
            m["tool_call_id"] == id
                && expected.iter().all(|part| text.contains(part))
                && !text.contains("PRIVATE")
                && !text.contains("private.txt")
        }) {
            return Err(FieldDifference {
                path: format!("tool result {index}"),
                expected: id.into(),
                actual: "missing, unsafe or out of order".into(),
            });
        }
    }
    Ok(())
}

pub(super) fn scenario<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async move {
        let root = ctx.working_directory("fixture")?.to_owned();
        for (name, contents) in [
            ("a.txt", "start\nneedle\n"),
            ("private.txt", "needle PRIVATE"),
        ] {
            tokio::fs::write(root.join(name), contents)
                .await
                .map_err(|err| ScenarioError::step("fixture", err))?;
        }
        let session = ctx.create_session("session", "files").await?;
        let run = ctx.send_message("start", &session, INPUT).await?;
        let output = ctx.collect_run_output("answer", &run).await?;
        ctx.assert_finished_text("answer", &output, ANSWER)
    })
}

#[tokio::test]
#[ignore = "run with core-e2e-run"]
async fn filesystem_round_trip() -> TestResult {
    support::run(SUITE, ID).await
}
