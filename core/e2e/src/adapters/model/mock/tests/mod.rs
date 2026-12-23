mod core;
mod requests;
mod streams;

use std::error::Error;
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Duration;

use reqwest::{Client, Response};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::{BatchReporter, CaseReporter, ModelExchange, ModelMock, ModelResponse, RequestMatcher};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
const DEADLINE: Duration = Duration::from_secs(5);

fn deadline() -> Instant {
    Instant::now() + DEADLINE
}

async fn start(
    dir: &Path,
    entries: Vec<ModelExchange>,
) -> TestResult<(ModelMock, BatchReporter, Client)> {
    let (batch, case) = reports(dir)?;
    let mock = ModelMock::start(entries, case).await?;
    let client = Client::builder().no_proxy().timeout(DEADLINE).build()?;
    Ok((mock, batch, client))
}

async fn post(client: &Client, mock: &ModelMock, body: Value) -> reqwest::Result<Response> {
    client
        .post(format!("{}/chat/completions", mock.base_url()))
        .bearer_auth("fixture-header-secret")
        .json(&body)
        .send()
        .await
}

fn user(text: &str) -> Value {
    json!({"model": "mock", "stream": true, "messages": [{"role":"user", "content":text}]})
}

fn exchange(id: &str, prompt: &str, response: ModelResponse) -> ModelExchange {
    ModelExchange::new(id, response).request(RequestMatcher::user_text(prompt))
}

fn reports(dir: &Path) -> TestResult<(BatchReporter, CaseReporter)> {
    let batch = BatchReporter::start(dir, "mock-tests", NonZeroUsize::MIN.saturating_add(255))?;
    let case = batch.case("model", &[]);
    Ok((batch, case))
}
