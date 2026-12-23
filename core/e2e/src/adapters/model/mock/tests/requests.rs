use std::fs;

use hyper::StatusCode;
use serde_json::{Value, json};

use super::{TestResult, deadline, exchange, post, start, user};
use crate::{
    BatchEvent, BatchEventData, FieldDifference, MessageMatcher, ModelExchange, ModelMatch,
    ModelResponse, ModelStreamEnd, RequestMatcher, ToolCallScript,
};

#[tokio::test]
async fn checks_fifo_preserves_mismatched_head_and_counts_extra_calls() -> TestResult {
    let directory = tempfile::tempdir()?;
    let entries = vec![
        exchange("first", "hello", ModelResponse::text_sse(["one"])),
        exchange("second", "continue", ModelResponse::text_sse(["two"])),
        exchange("missing", "third", ModelResponse::text_sse(["three"])),
    ];
    let (mock, batch, client) = start(directory.path(), entries).await?;
    let failed = post(&client, &mock, user("continue")).await?;
    assert_eq!(failed.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        mock.verification().unconsumed,
        ["first", "second", "missing"]
    );
    for prompt in ["hello", "continue", "third"] {
        assert!(
            post(&client, &mock, user(prompt))
                .await?
                .text()
                .await?
                .ends_with("data: [DONE]\n\n")
        );
    }
    let extra = post(&client, &mock, user("extra")).await?;
    assert_eq!(extra.status(), StatusCode::CONFLICT);
    let check = mock.shutdown().await?;
    assert_eq!(check.unconsumed.len(), 0);
    assert!(!check.is_clean());
    assert_eq!(
        check
            .calls
            .iter()
            .map(|call| call.request_seq)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4, 5]
    );
    assert!(matches!(
        &check.calls[0].matching,
        ModelMatch::Mismatch(differences) if differences[0].path == "$.messages[0].content"
            && differences[0].actual == "continue"
    ));
    assert_eq!(check.calls[0].step_id.as_deref(), Some("first"));
    assert!(matches!(check.calls[4].matching, ModelMatch::Extra));
    batch.shutdown().await?;
    let journal = fs::read_to_string(directory.path().join("events.jsonl"))?;
    assert!(!journal.contains("fixture-header-secret"));
    let records = journal
        .lines()
        .map(serde_json::from_str::<BatchEvent>)
        .collect::<Result<Vec<_>, _>>()?;
    assert!(records.iter().any(|record| matches!(
        &record.event, BatchEventData::ModelRequest { step_id: Some(id), matched: false, .. } if id == "first"
    )));
    Ok(())
}

const EDIT_FRAGMENTS: [&str; 2] = [
    r#"{"ops":[{"id":"a","path":"#,
    r#""output.txt","content":"ok"}]}"#,
];

#[tokio::test]
async fn matches_fragmented_tools_and_ordered_history() -> TestResult {
    let directory = tempfile::tempdir()?;
    let tool = ToolCallScript::new("call-1", "edit", EDIT_FRAGMENTS)?;
    let entries = vec![
        exchange("tool", "write", ModelResponse::tool_calls([tool]))
            .request(RequestMatcher::tool_available("edit")),
        ModelExchange::new("result", ModelResponse::text_sse(["done"]))
            .request(RequestMatcher::messages_include_all([
                MessageMatcher::user_text("write"),
                MessageMatcher::assistant_text("written"),
                MessageMatcher::user_text("continue"),
            ]))
            .request(RequestMatcher::tool_result("call-1", "ok"))
            .request(RequestMatcher::json("model choice", |body| {
                if body["model"] == "mock" {
                    Ok(())
                } else {
                    Err(FieldDifference {
                        path: "$.model".into(),
                        expected: "mock".into(),
                        actual: "different model".into(),
                    })
                }
            })),
    ];
    let (mock, batch, client) = start(directory.path(), entries).await?;
    let request = json!({
        "messages": [{"role": "user", "content": "write"}],
        "tools": [{"type": "function", "function":{"name": "edit"}}]
    });
    let payload = post(&client, &mock, request).await?.text().await?;
    let frames = payload
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|value| *value != "[DONE]")
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        frames[0]["choices"][0]["delta"]["tool_calls"][0]["id"],
        "call-1"
    );
    assert_eq!(
        frames[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
        "edit"
    );
    let args: String = frames
        .iter()
        .filter_map(|frame| {
            frame
                .pointer("/choices/0/delta/tool_calls/0/function/arguments")
                .and_then(Value::as_str)
        })
        .collect();
    assert_eq!(
        serde_json::from_str::<Value>(&args)?,
        json!({"ops":[{"id":"a","path":"output.txt","content":"ok"}]})
    );
    assert_eq!(
        frames
            .last()
            .and_then(|frame| frame.pointer("/choices/0/finish_reason")),
        Some(&json!("tool_calls"))
    );

    let request = json!({"model":"mock","temperature":0.7,"messages":[
        {"role":"system","content":"setup"}, {"role":"user","content":"write"},
        {"role":"assistant","content":"written"}, {"role":"tool","tool_call_id":"call-1","content":"ok"},
        {"role":"user","content":"continue"}
    ]});
    assert!(
        post(&client, &mock, request)
            .await?
            .text()
            .await?
            .contains("\"content\":\"done\"")
    );
    assert!(mock.shutdown().await?.is_clean());
    batch.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn distinguishes_http_errors_from_invalid_requests_and_redacts_diagnostics() -> TestResult {
    let directory = tempfile::tempdir()?;
    let mut headers = hyper::HeaderMap::new();
    headers.insert(
        hyper::header::RETRY_AFTER,
        hyper::header::HeaderValue::from_static("1"),
    );
    let entry = exchange(
        "limit",
        "retry",
        ModelResponse::HttpError {
            status: StatusCode::TOO_MANY_REQUESTS,
            body: "try again".into(),
            headers,
        },
    )
    .request(RequestMatcher::json("credential field", |body| {
        if let Some(secret) = body["api_key"].as_str() {
            Err(FieldDifference {
                path: "$.api_key".into(),
                expected: "absent".into(),
                actual: secret.into(),
            })
        } else {
            Ok(())
        }
    }));
    let (mock, batch, client) = start(directory.path(), vec![entry]).await?;
    let url = format!("{}/chat/completions", mock.base_url());
    let invalid = client.post(&url).body("{bad json").send().await?;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    let mut request = user("retry");
    request["api_key"] = json!("fixture-body-secret");
    assert_eq!(
        post(&client, &mock, request).await?.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let scripted = post(&client, &mock, user("retry")).await?;
    assert_eq!(scripted.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        scripted
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    assert_eq!(scripted.text().await?, "try again");
    let call = mock.wait_for_stream_end("limit", deadline()).await?;
    assert_eq!(call.stream_end, Some(ModelStreamEnd::HttpError));
    let check = mock.shutdown().await?;
    assert!(matches!(check.calls[0].matching, ModelMatch::Invalid(_)));
    assert!(
        matches!(&check.calls[1].matching, ModelMatch::Mismatch(diff) if diff[0].actual == "[redacted]")
    );
    assert!(!check.is_clean());
    batch.shutdown().await?;
    let journal = fs::read_to_string(directory.path().join("events.jsonl"))?;
    assert!(!journal.contains("fixture-body-secret"));
    Ok(())
}

#[tokio::test]
async fn delayed_body_cannot_take_the_sequence_of_an_earlier_match() -> TestResult {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpStream;
    use tokio::time::timeout_at;

    let directory = tempfile::tempdir()?;
    let (mock, batch, client) = start(
        directory.path(),
        vec![
            exchange("ready", "ready", ModelResponse::text_sse(["first"])),
            exchange("delayed", "later", ModelResponse::text_sse(["second"])),
        ],
    )
    .await?;
    let address = reqwest::Url::parse(&mock.base_url())?;
    let address = ("127.0.0.1", address.port().ok_or("missing mock port")?);
    let mut socket = BufReader::new(TcpStream::connect(address).await?);
    let payload = user("later").to_string();
    let headers = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nExpect: 100-continue\r\n\r\n",
        payload.len()
    );
    socket.get_mut().write_all(headers.as_bytes()).await?;
    let mut line = String::new();
    timeout_at(deadline(), socket.read_line(&mut line)).await??;
    assert!(line.starts_with("HTTP/1.1 100 "));

    assert!(
        post(&client, &mock, user("ready"))
            .await?
            .text()
            .await?
            .contains("first")
    );
    socket.get_mut().write_all(payload.as_bytes()).await?;
    let mut response = String::new();
    timeout_at(deadline(), socket.read_to_string(&mut response)).await??;
    assert!(response.contains("second"));
    let ledger = mock.shutdown().await?;
    assert!(ledger.is_clean());
    let order: Vec<_> = ledger
        .calls
        .iter()
        .map(|call| (call.request_seq, call.step_id.as_deref()))
        .collect();
    assert_eq!(order, [(1, Some("ready")), (2, Some("delayed"))]);
    batch.shutdown().await?;
    Ok(())
}
