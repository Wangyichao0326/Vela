//! Overlap independent session runs on one Core using a shared gate per wave.

mod options;
mod wave;

use std::num::NonZeroUsize;
use std::sync::Mutex;

use core_e2e::{
    CaseDefinitionError, FieldDifference, ModelExchange, ModelResponse, RequestMatcher,
    ScenarioContext, ScenarioError, ScenarioFuture, TestCase, TestSuite,
};
use serde_json::Value;

use self::options::Load;
use crate::support::{self, TestResult};

const SUITE: &str = "concurrency";
const ID: &str = "concurrency.independent-sessions";
const INPUT_PREFIX: &str = "Concurrent session ";
const REPLY: &str = "Session reply";

pub(in crate::scenarios) fn suite() -> Result<TestSuite, CaseDefinitionError> {
    let load = Load::read()?;
    let title = format!(
        "{} sessions at concurrency {}",
        load.sessions, load.concurrency
    );
    Ok(TestSuite::new(SUITE).case(
        TestCase::new(ID, title)
            .tags(["concurrency", "load", "sqlite"])
            .config(load.config()?)
            .timeout(load.timeout)
            .model_script(model_script(load))
            .scenario(scenario),
    ))
}

pub(crate) fn report_capacity() -> Result<NonZeroUsize, CaseDefinitionError> {
    Load::read()?.queue_capacity(32, 1024)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "run with core-e2e-run"]
async fn multiple_sessions_run_concurrently() -> TestResult {
    support::run(SUITE, ID).await
}

fn scenario<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async move {
        let load = Load::read().map_err(|error| ScenarioError::step("load options", error))?;
        ctx.set_step_timeout(load.timeout);
        for (wave, sessions) in load.waves() {
            wave::run(ctx, wave, sessions).await?;
        }
        Ok(())
    })
}

fn model_script(load: Load) -> impl Iterator<Item = ModelExchange> {
    load.waves().flat_map(move |(wave, sessions)| {
        let matcher = match_wave_inputs(sessions.clone());
        sessions.map(move |ordinal| {
            ModelExchange::new(
                format!("wave-{wave}-request-{ordinal}"),
                ModelResponse::pause_after([REPLY], gate(wave)),
            )
            .request(matcher.clone())
            .with_timeout(load.timeout)
        })
    })
}

fn match_wave_inputs(sessions: std::ops::Range<u32>) -> RequestMatcher {
    let seen = Mutex::new(vec![false; sessions.len()]);
    RequestMatcher::json("one unique load input per session", move |body| {
        let messages = body.get("messages").and_then(Value::as_array);
        let mut users = messages
            .into_iter()
            .flatten()
            .filter(|message| message.get("role").and_then(Value::as_str) == Some("user"))
            .filter_map(|message| message.get("content").and_then(Value::as_str))
            .filter(|text| text.starts_with(INPUT_PREFIX));
        let text = users.next();
        let index = text
            .and_then(|text| text.strip_prefix(INPUT_PREFIX))
            .and_then(|index| index.parse::<u32>().ok())
            .filter(|index| sessions.contains(index));
        if let Some(index) = index
            && users.next().is_none()
        {
            let slot = (index - sessions.start) as usize;
            let mut seen = seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !std::mem::replace(&mut seen[slot], true) {
                return Ok(());
            }
        }
        Err(FieldDifference {
            path: "$.messages".into(),
            expected: format!("a new session input in {sessions:?}"),
            actual: text.unwrap_or("missing user text").into(),
        })
    })
}

fn input(session: u32) -> String {
    format!("{INPUT_PREFIX}{session}")
}

fn gate(wave: u32) -> String {
    format!("wave-{wave}")
}
