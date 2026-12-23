//! Single HTTP/SSE attempt execution, response error classification, and delta sink.

use std::time::{Duration, Instant};

use reqwest::header::HeaderMap;
use reqwest::{Response, StatusCode};
use tokio_util::sync::CancellationToken;
use tracing::debug;
use vela_bus::BusHandle;
use vela_protocol::contracts::config::ModelProtocol;
use vela_protocol::contracts::model::{
    ModelGenerateReply, ModelTextDelta, ModelThinkingDelta, ModelToolCallDelta, ModelWebSearch,
};
use vela_protocol::{Envelope, ModelVisibility, TraceContext};

use crate::adapter::{
    DeltaSink, NonStreamingDecodeTarget, ParsedStreamChunk, StreamAccumulator,
    finalize_non_streaming,
};
use crate::metrics::{ModelMetrics, ProviderErrorKind};

use super::executor::{AttemptOutcome, AttemptTiming, RetryContext, elapsed_ms};
use super::sse::{NextSseFrame, into_sse_stream, next_sse_frame};

pub(super) async fn execute_single_attempt(ctx: &RetryContext<'_>, attempt: u32) -> AttemptOutcome {
    let io_timeout = Duration::from_secs(ctx.pool.config.timeout_secs.max(1));
    let url = &ctx.encoded.url;
    // Redirect only after route validation and native request encoding.
    #[cfg(test)]
    let url = ctx
        .module_config
        .mock_provider
        .map_or_else(|| url.clone(), |addr| format!("http://{addr}"));
    let mut builder = ctx.pool.client.post(url);
    for (name, value) in &ctx.encoded.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    builder = builder.json(&ctx.encoded.body);

    let send_started = Instant::now();
    let send_fut = tokio::time::timeout(io_timeout, builder.send());
    let response = tokio::select! {
        () = ctx.cancel.cancelled() => return AttemptOutcome::Cancelled,
        res = send_fut => match res {
            Err(_) => {
                return AttemptOutcome::Transient {
                    message: format!("HTTP request timed out after {}s", io_timeout.as_secs()),
                    retry_after: None,
                    emitted_delta: false,
                };
            }
            Ok(Err(err)) => {
                return AttemptOutcome::Transient {
                    message: format!("HTTP transport error: {err}"),
                    retry_after: None,
                    emitted_delta: false,
                };
            }
            Ok(Ok(resp)) => resp,
        }
    };

    let status = response.status();
    if !status.is_success() {
        return classify_http_error(status, response, ctx.cancel, io_timeout).await;
    }

    let mut sink = BusDeltaSink {
        bus: ctx.bus,
        trace: ctx.trace,
        visibility: ctx.request.visibility,
        metrics: ctx.metrics,
        provider_name: &ctx.route.provider_name,
        send_started,
        attempt_started: Instant::now(),
        first_delta_at: None,
        recorded_ttft: false,
    };

    if ctx.encoded.stream {
        consume_streaming_response(ctx, response, attempt, io_timeout, &mut sink).await
    } else {
        consume_non_streaming_response(ctx, response, attempt, io_timeout, &mut sink).await
    }
}

async fn consume_streaming_response(
    ctx: &RetryContext<'_>,
    response: Response,
    attempt: u32,
    io_timeout: Duration,
    sink: &mut BusDeltaSink<'_>,
) -> AttemptOutcome {
    let mut stream = into_sse_stream(response);
    let mut acc = StreamAccumulator::new(ctx.request_seq);
    let mut state = crate::StreamDecodeState::default();
    let mut saw_done = false;
    let mut saw_finish_reason = false;

    'frames: loop {
        match next_sse_frame(&mut stream, io_timeout, ctx.cancel).await {
            NextSseFrame::Cancelled => return AttemptOutcome::Cancelled,
            NextSseFrame::StreamError(reason) => {
                return AttemptOutcome::Transient {
                    message: format!("stream interrupted: {reason}"),
                    retry_after: None,
                    emitted_delta: acc.has_emitted_delta(),
                };
            }
            NextSseFrame::Eof => break,
            NextSseFrame::Frame(frame) => {
                if frame.data.trim() == "[DONE]" {
                    saw_done = true;
                    break;
                }
                let chunks = match ctx.adapter.decode_sse_frame(
                    frame.event.as_deref(),
                    &frame.data,
                    &mut state,
                ) {
                    Ok(c) => c,
                    Err(err) => {
                        return AttemptOutcome::Fatal {
                            kind: ProviderErrorKind::Rejected,
                            message: err.to_string(),
                        };
                    }
                };
                for chunk in chunks {
                    if matches!(chunk, ParsedStreamChunk::StreamEnd) {
                        saw_done = true;
                        break 'frames;
                    }
                    if matches!(chunk, ParsedStreamChunk::FinishReason(_)) {
                        saw_finish_reason = true;
                    }
                    acc.apply_chunk(chunk, attempt, sink);
                }
            }
        }
    }

    if !saw_done && (!saw_finish_reason || ctx.adapter.protocol() == ModelProtocol::Messages) {
        return AttemptOutcome::Transient {
            message: "stream closed before completion marker".to_owned(),
            retry_after: None,
            emitted_delta: acc.has_emitted_delta(),
        };
    }

    let timing = sink.attempt_timing(true, Instant::now());
    finalize_stream_outcome(
        acc.finalize(
            ctx.route.provider_name.clone(),
            &ctx.route.wire_model_id,
            ctx.adapter.protocol(),
        ),
        timing,
    )
}

async fn consume_non_streaming_response(
    ctx: &RetryContext<'_>,
    response: Response,
    attempt: u32,
    io_timeout: Duration,
    sink: &mut BusDeltaSink<'_>,
) -> AttemptOutcome {
    let body_fut = tokio::time::timeout(io_timeout, response.json::<serde_json::Value>());
    let json = tokio::select! {
        () = ctx.cancel.cancelled() => return AttemptOutcome::Cancelled,
        res = body_fut => match res {
            Err(_) => {
                return AttemptOutcome::Transient {
                    message: format!("response body timed out after {}s", io_timeout.as_secs()),
                    retry_after: None,
                    emitted_delta: false,
                };
            }
            Ok(Err(err)) => {
                return AttemptOutcome::Transient {
                    message: format!("failed reading response body: {err}"),
                    retry_after: None,
                    emitted_delta: false,
                };
            }
            Ok(Ok(val)) => val,
        }
    };

    let timing = sink.attempt_timing(false, Instant::now());
    let target = NonStreamingDecodeTarget {
        resolved_provider: ctx.route.provider_name.clone(),
        wire_model_id: &ctx.route.wire_model_id,
        request_seq: ctx.request_seq,
        attempt,
        body: &json,
    };
    finalize_stream_outcome(finalize_non_streaming(ctx.adapter, target, sink), timing)
}

fn finalize_stream_outcome(
    res: Result<ModelGenerateReply, vela_protocol::SystemError>,
    timing: AttemptTiming,
) -> AttemptOutcome {
    match res {
        Ok(reply) => AttemptOutcome::Success {
            reply: Box::new(reply),
            timing,
        },
        Err(err) => AttemptOutcome::Fatal {
            kind: ProviderErrorKind::Rejected,
            message: err.to_string(),
        },
    }
}

async fn classify_http_error(
    status: StatusCode,
    response: Response,
    cancel: &CancellationToken,
    io_timeout: Duration,
) -> AttemptOutcome {
    let retry_after = parse_retry_after(response.headers());
    let snippet = read_error_snippet(response, cancel, io_timeout).await;
    let message = if snippet.is_empty() {
        format!("upstream HTTP status {}", status.as_u16())
    } else {
        format!("upstream HTTP {}: {snippet}", status.as_u16())
    };

    if is_transient_status(status) {
        AttemptOutcome::Transient {
            message,
            retry_after,
            emitted_delta: false,
        }
    } else {
        AttemptOutcome::Fatal {
            kind: ProviderErrorKind::Rejected,
            message,
        }
    }
}

const fn is_transient_status(status: StatusCode) -> bool {
    let code = status.as_u16();
    code == 429 || code == 408 || (code >= 500 && code < 600)
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    let secs = raw.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs))
}

async fn read_error_snippet(
    response: Response,
    cancel: &CancellationToken,
    io_timeout: Duration,
) -> String {
    const MAX_SNIPPET_CHARS: usize = 512;
    let read_timeout = io_timeout.min(Duration::from_secs(5));
    let fut = tokio::time::timeout(read_timeout, response.text());
    let text = tokio::select! {
        () = cancel.cancelled() => return String::new(),
        res = fut => match res {
            Ok(Ok(body)) => body,
            _ => return String::new(),
        }
    };
    let trimmed = text.trim();
    if trimmed.chars().count() <= MAX_SNIPPET_CHARS {
        trimmed.to_owned()
    } else {
        let truncated: String = trimmed.chars().take(MAX_SNIPPET_CHARS).collect();
        format!("{truncated}...")
    }
}

struct BusDeltaSink<'a> {
    bus: &'a BusHandle,
    trace: &'a TraceContext,
    visibility: ModelVisibility,
    metrics: &'a ModelMetrics,
    provider_name: &'a str,
    send_started: Instant,
    attempt_started: Instant,
    first_delta_at: Option<Instant>,
    recorded_ttft: bool,
}

impl BusDeltaSink<'_> {
    fn maybe_record_ttft(&mut self) {
        if !self.recorded_ttft {
            self.recorded_ttft = true;
            self.first_delta_at = Some(Instant::now());
            self.metrics
                .record_ttft(self.provider_name, elapsed_ms(self.attempt_started));
        }
    }

    fn attempt_timing(&self, streaming: bool, finished_at: Instant) -> AttemptTiming {
        let attempt = finished_at.saturating_duration_since(self.send_started);
        let (ttft, decode) = if streaming {
            (
                self.first_delta_at
                    .map(|first| first.saturating_duration_since(self.send_started)),
                self.first_delta_at
                    .map(|first| finished_at.saturating_duration_since(first)),
            )
        } else {
            (None, None)
        };
        AttemptTiming {
            attempt,
            ttft,
            decode,
        }
    }
}

impl DeltaSink for BusDeltaSink<'_> {
    fn on_text_delta(&mut self, event: ModelTextDelta) {
        self.maybe_record_ttft();
        if self.visibility == ModelVisibility::UserFacing {
            debug!(provider = %self.provider_name, len = event.delta.len(), "publishing text delta");
            self.bus
                .publish_event(&Envelope::new(self.trace.clone(), event));
        }
    }

    fn on_thinking_delta(&mut self, event: ModelThinkingDelta) {
        self.maybe_record_ttft();
        if self.visibility == ModelVisibility::UserFacing {
            self.bus
                .publish_event(&Envelope::new(self.trace.clone(), event));
        }
    }

    fn on_web_search(&mut self, event: ModelWebSearch) {
        if self.visibility == ModelVisibility::UserFacing {
            self.bus
                .publish_event(&Envelope::new(self.trace.clone(), event));
        }
    }

    fn on_tool_call_delta(&mut self, event: ModelToolCallDelta) {
        self.maybe_record_ttft();
        if self.visibility == ModelVisibility::UserFacing {
            self.bus
                .publish_event(&Envelope::new(self.trace.clone(), event));
        }
    }
}
