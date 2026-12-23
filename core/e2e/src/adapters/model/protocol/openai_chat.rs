//! Decode Chat Completions requests and build its SSE frames.

use bytes::Bytes;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::body::Incoming;
use hyper::{Method, Request, StatusCode};
use serde_json::{Value, json};
use vela_core::protocol::FinishReason;

use super::super::script::ToolCallScript;
use crate::FieldDifference;

const PATH: &str = "/v1/chat/completions";
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

pub(in crate::adapters::model) struct Rejection {
    pub status: StatusCode,
    pub difference: FieldDifference,
}

pub(in crate::adapters::model) async fn decode(
    request: Request<Incoming>,
) -> Result<Value, Rejection> {
    if request.uri().path() != PATH {
        return Err(reject(
            StatusCode::NOT_FOUND,
            "$.path",
            PATH,
            "different route",
        ));
    }
    if request.method() != Method::POST {
        return Err(reject(
            StatusCode::METHOD_NOT_ALLOWED,
            "$.method",
            "POST",
            "different method",
        ));
    }
    let body = Limited::new(request.into_body(), MAX_BODY_BYTES)
        .collect()
        .await
        .map_err(|error| {
            if error.is::<LengthLimitError>() {
                reject(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "$",
                    "body at most 8 MiB",
                    "body too large",
                )
            } else {
                reject(
                    StatusCode::BAD_REQUEST,
                    "$",
                    "complete HTTP body",
                    "body read failed",
                )
            }
        })?;
    match serde_json::from_slice::<Value>(&body.to_bytes()) {
        Ok(value) if value.is_object() => Ok(value),
        _ => Err(reject(
            StatusCode::BAD_REQUEST,
            "$",
            "a JSON object",
            "invalid JSON object",
        )),
    }
}

fn reject(status: StatusCode, path: &str, expected: &str, actual: &str) -> Rejection {
    Rejection {
        status,
        difference: FieldDifference {
            path: path.into(),
            expected: expected.into(),
            actual: actual.into(),
        },
    }
}

pub(in crate::adapters::model) fn text(delta: &str) -> Bytes {
    frame(&json!({ "content": delta }), None)
}

pub(in crate::adapters::model) fn tool_frames(calls: Vec<ToolCallScript>) -> Vec<Bytes> {
    let mut frames = Vec::new();
    for (index, call) in calls.into_iter().enumerate() {
        frames.push(frame(
            &json!({ "tool_calls": [{
            "index": index, "id": call.id, "type": "function", "function": { "name": call.name }
        }] }),
            None,
        ));
        frames.extend(call.fragments.into_iter().map(|argument| {
            frame(
                &json!({ "tool_calls": [{
                "index": index, "function": { "arguments": argument }
            }] }),
                None,
            )
        }));
    }
    frames
}

pub(in crate::adapters::model) fn finish(reason: &FinishReason) -> [Bytes; 2] {
    let reason = match reason {
        FinishReason::Stop => "stop",
        FinishReason::Length => "length",
        FinishReason::ToolCalls => "tool_calls",
        FinishReason::ContentFilter => "content_filter",
        FinishReason::PauseTurn => "pause_turn",
        FinishReason::Other(reason) => reason,
    };
    [
        frame(&json!({}), Some(reason)),
        Bytes::from_static(b"data: [DONE]\n\n"),
    ]
}

fn frame(delta: &Value, finish_reason: Option<&str>) -> Bytes {
    let payload = json!({
        "id": "core-e2e-mock",
        "object": "chat.completion.chunk",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
    });
    Bytes::from(format!("data: {payload}\n\n"))
}
