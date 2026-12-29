//! Single HTTP/SSE attempt execution, response error classification, and delta sink.

use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::header::HeaderMap;
use reqwest::{Response, StatusCode};
use tokio_util::sync::CancellationToken;
use tracing::debug;
use vela_bus::BusHandle;
use vela_protocol::contracts::config::{
    AuthResolveToken, ModelProtocol, OAuthBinding, OAuthScheme, oauth_request_url_allowed,
};
use vela_protocol::contracts::model::{
    ModelGenerate, ModelGenerateReply, ModelTextDelta, ModelThinkingDelta, ModelToolCallDelta,
    ModelWebSearch,
};
use vela_protocol::{ConversationMessage, Envelope, MessageRole, ModelVisibility, TraceContext};

use crate::adapter::{
    DeltaSink, NonStreamingDecodeTarget, ParsedStreamChunk, StreamAccumulator,
    finalize_non_streaming,
};
use crate::metrics::{ModelMetrics, ProviderErrorKind};

use super::CachedBearerToken;
use super::executor::{AttemptOutcome, AttemptTiming, RetryContext, elapsed_ms};
use super::sse::{NextSseFrame, into_sse_stream, next_sse_frame};

pub(super) async fn execute_single_attempt(
    ctx: &RetryContext<'_>,
    attempt: u32,
    force_refresh_fp: Option<&str>,
    allow_auth_retry: bool,
) -> AttemptOutcome {
    let io_timeout = Duration::from_secs(ctx.pool.config.timeout_secs.max(1));
    if let Some(outcome) = oauth_destination_error(ctx) {
        return outcome;
    }
    let oauth_token = match resolve_oauth_header(ctx, force_refresh_fp).await {
        Ok(tok) => tok,
        Err(outcome) => return outcome,
    };
    let effective_url = match resolve_effective_url(ctx, oauth_token.as_deref()) {
        Ok(url) => url,
        Err(outcome) => return outcome,
    };
    // Redirect only after route validation and native request encoding.
    #[cfg(any(test, debug_assertions))]
    let effective_url = ctx
        .module_config
        .mock_provider
        .map_or(effective_url, |addr| format!("http://{addr}"));
    let dynamic_headers = oauth_request_headers(
        ctx.pool.config.oauth.as_ref().map(|b| b.scheme),
        ctx.request,
    );
    let builder = apply_request_headers(
        ctx.pool.client.post(effective_url),
        &ctx.encoded.headers,
        oauth_token.as_deref(),
        &dynamic_headers,
    )
    .json(&ctx.encoded.body);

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
    if status == StatusCode::UNAUTHORIZED
        && allow_auth_retry
        && let Some(cached) = oauth_token
    {
        return AttemptOutcome::Unauthorized {
            rejected_fingerprint: cached.fingerprint.clone(),
        };
    }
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

fn oauth_destination_error(ctx: &RetryContext<'_>) -> Option<AttemptOutcome> {
    let binding = ctx.pool.config.oauth.as_ref()?;
    if oauth_request_url_allowed(binding.scheme, &ctx.encoded.url) {
        return None;
    }
    Some(AttemptOutcome::Fatal {
        kind: ProviderErrorKind::Rejected,
        message: "OAuth credentials cannot be sent to an unapproved provider URL".to_owned(),
    })
}

fn resolve_effective_url(
    ctx: &RetryContext<'_>,
    oauth_token: Option<&CachedBearerToken>,
) -> Result<String, AttemptOutcome> {
    let Some(binding) = ctx.pool.config.oauth.as_ref() else {
        return Ok(ctx.encoded.url.clone());
    };
    let Some(dynamic_base) = oauth_token.and_then(|tok| tok.base_url.as_deref()) else {
        return Ok(ctx.encoded.url.clone());
    };
    let rewritten =
        replace_oauth_base_url(&ctx.pool.config.base_url, &ctx.encoded.url, dynamic_base);
    if !oauth_request_url_allowed(binding.scheme, &rewritten) {
        return Err(AttemptOutcome::Fatal {
            kind: ProviderErrorKind::Rejected,
            message: "OAuth dynamic endpoint returned an unapproved provider URL".to_owned(),
        });
    }
    Ok(rewritten)
}

fn replace_oauth_base_url(configured_base: &str, encoded_url: &str, dynamic_base: &str) -> String {
    let base_trimmed = configured_base.trim_end_matches('/');
    let dyn_trimmed = dynamic_base.trim_end_matches('/');
    if let Some(suffix) = encoded_url.strip_prefix(base_trimmed)
        && (suffix.is_empty() || suffix.starts_with('/'))
    {
        return format!("{dyn_trimmed}{suffix}");
    }
    encoded_url.to_owned()
}

fn oauth_request_headers(
    scheme: Option<OAuthScheme>,
    request: &ModelGenerate,
) -> Vec<(&'static str, &'static str)> {
    if scheme != Some(OAuthScheme::GitHubCopilot) {
        return Vec::new();
    }
    let initiator = if request
        .messages
        .last()
        .is_some_and(|msg| msg.role != MessageRole::User)
    {
        "agent"
    } else {
        "user"
    };
    let mut headers = vec![("X-Initiator", initiator)];
    if request.messages.iter().any(ConversationMessage::has_image) {
        headers.push(("Copilot-Vision-Request", "true"));
    }
    headers
}

fn apply_request_headers(
    mut builder: reqwest::RequestBuilder,
    encoded_headers: &[(String, String)],
    oauth_token: Option<&CachedBearerToken>,
    dynamic_headers: &[(&str, &str)],
) -> reqwest::RequestBuilder {
    let overridden = |name: &str| {
        dynamic_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(name))
    };
    for (name, value) in encoded_headers {
        if let Some(cached) = oauth_token
            && (name.eq_ignore_ascii_case("authorization")
                || name.eq_ignore_ascii_case("x-api-key")
                || overridden(name)
                || cached
                    .extra_headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case(name)))
        {
            continue;
        }
        builder = builder.header(name.as_str(), value.as_str());
    }
    if let Some(cached) = oauth_token {
        for (name, value) in &cached.extra_headers {
            if overridden(name) {
                continue;
            }
            builder = builder.header(name.as_str(), value.as_str());
        }
        for (name, value) in dynamic_headers {
            builder = builder.header(*name, *value);
        }
        builder = builder.header("Authorization", format!("Bearer {}", cached.token.expose()));
    }
    builder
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

async fn resolve_oauth_header(
    ctx: &RetryContext<'_>,
    force_refresh_fp: Option<&str>,
) -> Result<Option<Arc<CachedBearerToken>>, AttemptOutcome> {
    let Some(binding) = ctx.pool.config.oauth.clone() else {
        return Ok(None);
    };
    // Always resolve through the auth store so logout and re-login in this process
    // or another CLI process take effect on the very next request.
    let token = fetch_oauth_token(ctx.bus, &binding, force_refresh_fp, ctx.cancel).await?;
    let cached = Arc::new(CachedBearerToken::from_resolved(token));
    Ok(Some(cached))
}

async fn fetch_oauth_token(
    bus: &BusHandle,
    binding: &OAuthBinding,
    force_refresh_fp: Option<&str>,
    cancel: &CancellationToken,
) -> Result<vela_protocol::contracts::config::ResolvedBearerToken, AttemptOutcome> {
    let bus = bus.clone();
    let req = AuthResolveToken {
        scheme: binding.scheme,
        account: binding.account.clone(),
        force_refresh: force_refresh_fp.is_some(),
        rejected_fingerprint: force_refresh_fp.map(str::to_owned),
    };
    let fut = tokio::task::spawn_blocking(move || {
        bus.send_command_wait(
            Envelope::new(TraceContext::new(), req),
            Duration::from_secs(45),
        )
    });
    tokio::select! {
        () = cancel.cancelled() => Err(AttemptOutcome::Cancelled),
        res = fut => match res {
            Ok(Ok(Ok(token))) => Ok(token),
            Ok(Ok(Err(err))) => Err(AttemptOutcome::Fatal {
                kind: ProviderErrorKind::Config,
                message: err.to_string(),
            }),
            Ok(Err(bus_err)) => Err(AttemptOutcome::Fatal {
                kind: ProviderErrorKind::Config,
                message: format!("OAuth token lookup failed: {bus_err}"),
            }),
            Err(join_err) => Err(AttemptOutcome::Fatal {
                kind: ProviderErrorKind::Config,
                message: format!("OAuth token lookup task aborted: {join_err}"),
            }),
        }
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
