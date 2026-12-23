//! Fixtures for valid replies and deliberately interrupted streams.

use std::fmt;

use hyper::{StatusCode, header};
use serde_json::Value;
use vela_core::protocol::FinishReason;

use crate::CaseDefinitionError;

/// A tool call represented by valid JSON argument fragments.
#[derive(Clone)]
pub struct ToolCallScript {
    pub(in crate::adapters::model) id: String,
    pub(in crate::adapters::model) name: String,
    pub(in crate::adapters::model) fragments: Vec<String>,
}

impl fmt::Debug for ToolCallScript {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolCallScript")
            .finish_non_exhaustive()
    }
}

impl ToolCallScript {
    /// Splits a tool call's arguments into the specified SSE fragments.
    ///
    /// # Errors
    ///
    /// Returns an error when the ID or name is empty, or the joined arguments are invalid JSON.
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        fragments: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<Self, CaseDefinitionError> {
        let call = Self {
            id: id.into(),
            name: name.into(),
            fragments: strings(fragments),
        };
        let invalid = call.id.trim().is_empty()
            || call.name.trim().is_empty()
            || serde_json::from_str::<Value>(&call.fragments.concat()).is_err();
        if invalid {
            return Err(CaseDefinitionError {
                location: "tool response".into(),
                message: "tool id, name and valid JSON arguments are required".into(),
            });
        }
        Ok(call)
    }
}

/// Behavior after a request matches its script entry.
#[derive(Clone)]
pub enum ModelResponse {
    /// Send text deltas, a finish reason and `[DONE]`.
    TextSse {
        /// Text deltas in send order.
        chunks: Vec<String>,
        /// Finish reason sent after the last delta.
        finish_reason: FinishReason,
    },
    /// Send incremental function calls followed by a tool-call finish.
    ToolCallsSse {
        /// Tool calls in index order.
        calls: Vec<ToolCallScript>,
    },
    /// Send a complete HTTP error response.
    HttpError {
        /// HTTP client or server error status.
        status: StatusCode,
        /// Response body sent to the client.
        body: String,
        /// Additional headers, such as `Retry-After`.
        headers: header::HeaderMap,
    },
    /// Flush text deltas and abort the HTTP response body.
    Disconnect {
        /// Number of deltas to send before closing.
        after_chunks: usize,
    },
    /// Flush a prefix and wait for the named gate.
    PausedStream {
        /// Text deltas flushed before pausing.
        initial_chunks: Vec<String>,
        /// Gate released by the scenario.
        gate_id: String,
    },
}

impl fmt::Debug for ModelResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::TextSse { .. } => "TextSse",
            Self::ToolCallsSse { .. } => "ToolCallsSse",
            Self::HttpError { .. } => "HttpError",
            Self::Disconnect { .. } => "Disconnect",
            Self::PausedStream { .. } => "PausedStream",
        })
    }
}

impl ModelResponse {
    /// Builds a successful stream from text deltas.
    #[must_use]
    pub fn text_sse(chunks: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::TextSse {
            chunks: strings(chunks),
            finish_reason: FinishReason::Stop,
        }
    }

    /// Builds a stream containing the indicated tool calls.
    #[must_use]
    pub fn tool_calls(calls: impl IntoIterator<Item = ToolCallScript>) -> Self {
        Self::ToolCallsSse {
            calls: calls.into_iter().collect(),
        }
    }

    /// Builds an HTTP error response with no additional headers.
    #[must_use]
    pub fn http_error(status: StatusCode, body: impl Into<String>) -> Self {
        Self::HttpError {
            status,
            body: body.into(),
            headers: header::HeaderMap::new(),
        }
    }

    /// Flushes a number of synthetic text deltas, then aborts the response body.
    #[must_use]
    pub const fn disconnect_after(after_chunks: usize) -> Self {
        Self::Disconnect { after_chunks }
    }

    /// Flushes the prefix, then holds the stream until the gate is released.
    #[must_use]
    pub fn pause_after(
        chunks: impl IntoIterator<Item = impl Into<String>>,
        gate_id: impl Into<String>,
    ) -> Self {
        Self::PausedStream {
            initial_chunks: strings(chunks),
            gate_id: gate_id.into(),
        }
    }

    pub(super) fn invalid_reason(&self) -> Option<&'static str> {
        match self {
            Self::PausedStream {
                initial_chunks,
                gate_id,
            } if gate_id.trim().is_empty() || initial_chunks.is_empty() => {
                Some("paused stream requires a gate id and at least one chunk")
            }
            Self::HttpError {
                status, headers, ..
            } => invalid_http_error(*status, headers),
            Self::ToolCallsSse { calls } if calls.is_empty() => {
                Some("tool stream needs a tool call")
            }
            _ => None,
        }
    }
}

fn invalid_http_error(status: StatusCode, headers: &header::HeaderMap) -> Option<&'static str> {
    if !status.is_client_error() && !status.is_server_error() {
        return Some("expected an HTTP 4xx or 5xx status");
    }
    if [
        header::CONTENT_LENGTH,
        header::TRANSFER_ENCODING,
        header::CONNECTION,
    ]
    .iter()
    .any(|name| headers.contains_key(name))
    {
        return Some("HTTP framing headers are managed by the mock");
    }
    None
}

fn strings(items: impl IntoIterator<Item = impl Into<String>>) -> Vec<String> {
    items.into_iter().map(Into::into).collect()
}
