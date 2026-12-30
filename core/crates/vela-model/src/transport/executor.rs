//! Asynchronous single-request execution, jittered backoff retries, and stream resets.

use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use tokio::runtime::Handle as TokioHandle;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use vela_bus::{BusHandle, MailboxSender};
use vela_protocol::contracts::model::{
    ModelCitations, ModelGenerate, ModelGenerateReply, ModelRequestFinished, ModelRequestStarted,
    ModelRequestTiming, ModelStreamReset,
};
use vela_protocol::{Envelope, ModelVisibility, SystemError, TokenUsage, TraceContext};

use crate::adapter::{
    AdapterRequestContext, EncodedRequest, ProviderAdapter, RequestAdapter, adapter_for_request,
};
use crate::config::ModelModuleConfig;
use crate::metrics::{ModelMetrics, ProviderErrorKind};
use crate::router::{ResolvedRoute, resolve_route, validate_capabilities};
use crate::worker::GenerateCompleted;

use super::attempt::execute_single_attempt;
use super::{AcquireError, ProviderPool, ProviderRegistrySnapshot};

pub(crate) struct GenerateDispatch {
    pub(crate) dispatch_id: u64,
    pub(crate) request_seq: u64,
    pub(crate) trace: TraceContext,
    pub(crate) request: ModelGenerate,
    pub(crate) exec_cancel: CancellationToken,
    pub(crate) reply: crate::search::GenerationTarget,
    pub(crate) snapshot: Arc<ArcSwap<ProviderRegistrySnapshot>>,
    pub(crate) module_config: ModelModuleConfig,
}

#[derive(Clone)]
pub(crate) struct WorkerEndpoints {
    pub(crate) bus: BusHandle,
    pub(crate) mailbox: MailboxSender,
    pub(crate) metrics: Arc<ModelMetrics>,
}

pub(crate) fn spawn_generate_task(
    rt_handle: &TokioHandle,
    endpoints: WorkerEndpoints,
    dispatch: GenerateDispatch,
) {
    rt_handle.spawn(async move {
        let dispatch_id = dispatch.dispatch_id;
        let run_id = dispatch.trace.run_id.clone();
        let bus = endpoints.bus.clone();
        let mailbox = endpoints.mailbox.clone();
        let metrics = Arc::clone(&endpoints.metrics);

        run_generate(dispatch, &bus, &metrics).await;

        metrics.adjust_in_flight(-1);
        let done_env = Envelope::new(
            TraceContext::new(),
            GenerateCompleted {
                dispatch_id,
                run_id,
            },
        );
        let _ = bus.send_command(&mailbox, done_env);
    });
}

struct PreparedExecution {
    route: ResolvedRoute,
    pool: Arc<ProviderPool>,
    adapter: RequestAdapter,
    encoded: EncodedRequest,
}

struct ExecutionMeta<'a> {
    bus: &'a BusHandle,
    metrics: &'a ModelMetrics,
    request_seq: u64,
    trace: &'a TraceContext,
    request: &'a ModelGenerate,
    started: Instant,
}

// Bound model cost to one initial generation plus two PauseTurn continuations.
// Each generation retains its own HTTP retry policy and shares the tool deadline.
const MAX_SEARCH_CONTINUATIONS: usize = 2;

async fn run_generate(mut dispatch: GenerateDispatch, bus: &BusHandle, metrics: &ModelMetrics) {
    let snapshot = dispatch.snapshot.load_full();
    let search = dispatch.request.visibility == ModelVisibility::SearchTool;
    if !search {
        crate::search::select_mode(&mut dispatch.request, &snapshot);
    }
    // Only search tools own a private continuation loop. Normal pauses belong to Orchestrator.
    let mut usage = TokenUsage::default();
    let mut continuations_left = MAX_SEARCH_CONTINUATIONS;
    let result = loop {
        let mut output = match execute_request(&dispatch, &snapshot, bus, metrics).await {
            Ok(output) if search => output,
            result => break result,
        };
        usage.accumulate(&output.usage);
        if output.finish_reason != vela_protocol::FinishReason::PauseTurn
            || !output.assistant_message.tool_calls.is_empty()
            || continuations_left == 0
        {
            output.usage = usage;
            break Ok(output);
        }
        continuations_left -= 1;
        dispatch.request.messages.push(output.assistant_message);
    };
    dispatch.reply.finish(result, &dispatch.request);
}

async fn execute_request(
    dispatch: &GenerateDispatch,
    snapshot: &ProviderRegistrySnapshot,
    bus: &BusHandle,
    metrics: &ModelMetrics,
) -> Result<ModelGenerateReply, SystemError> {
    let started = Instant::now();
    let meta = ExecutionMeta {
        bus,
        metrics,
        request_seq: dispatch.request_seq,
        trace: &dispatch.trace,
        request: &dispatch.request,
        started,
    };
    let prep = prepare_execution(snapshot, &meta)?;
    let _permit = prep
        .pool
        .acquire_permit(&prep.route.provider_name, &dispatch.exec_cancel)
        .await
        .map_err(|err| handle_acquire_error(err, &meta, &prep.route))?;
    let ctx = RetryContext {
        bus,
        metrics,
        started,
        request_seq: dispatch.request_seq,
        trace: &dispatch.trace,
        request: &dispatch.request,
        route: &prep.route,
        pool: &prep.pool,
        adapter: &prep.adapter,
        encoded: &prep.encoded,
        module_config: &dispatch.module_config,
        cancel: &dispatch.exec_cancel,
    };
    execute_with_retries(&ctx).await
}

fn prepare_execution(
    snap: &ProviderRegistrySnapshot,
    meta: &ExecutionMeta<'_>,
) -> Result<PreparedExecution, SystemError> {
    let route = resolve_route(&snap.providers, &meta.request.model_id).inspect_err(|_| {
        meta.metrics.record_failure(
            "unrouted",
            ProviderErrorKind::Routing,
            elapsed_ms(meta.started),
        );
    })?;

    if let Err(err) = validate_capabilities(meta.request, &route) {
        fail_before_send(meta, &route, ProviderErrorKind::Rejected);
        return Err(err);
    }

    let Some(pool) = snap.pools.get(&route.provider_name).cloned() else {
        fail_before_send(meta, &route, ProviderErrorKind::Config);
        return Err(SystemError::model_provider_for(
            &route.provider_name,
            format!("provider pool `{}` is unavailable", route.provider_name),
        ));
    };

    if meta.request.visibility == ModelVisibility::SearchTool
        && (snap.revision != meta.request.expected_config_revision
            || !route.capabilities.hosted_web_search
            || !crate::adapter::official_endpoint(
                pool.config.protocols.dialect,
                route.protocol,
                &pool.config.base_url,
            ))
    {
        fail_before_send(meta, &route, ProviderErrorKind::Rejected);
        return Err(SystemError::model_provider(
            "search route changed or is not eligible",
        ));
    }

    let session_id = upstream_session_id(meta.trace, meta.request_seq);
    let (adapter, encoded) = match encode_for_route(&pool, &route, meta.request, session_id) {
        Ok(enc) => enc,
        Err(err) => {
            fail_before_send(meta, &route, ProviderErrorKind::Rejected);
            return Err(err);
        }
    };

    Ok(PreparedExecution {
        route,
        pool,
        adapter,
        encoded,
    })
}

fn fail_before_send(meta: &ExecutionMeta<'_>, route: &ResolvedRoute, kind: ProviderErrorKind) {
    meta.metrics
        .record_failure(&route.provider_name, kind, elapsed_ms(meta.started));
    emit_finished_if_visible(meta, route, None, None, false);
}

fn handle_acquire_error(
    err: AcquireError,
    meta: &ExecutionMeta<'_>,
    route: &ResolvedRoute,
) -> SystemError {
    let (kind, sys_err) = match err {
        AcquireError::Cancelled => (
            ProviderErrorKind::Cancelled,
            SystemError::model_provider_for(&route.provider_name, "model request cancelled"),
        ),
        AcquireError::QueueFull(e) => (ProviderErrorKind::QueueFull, e),
        AcquireError::QueueOrClosed(e) => (ProviderErrorKind::Config, e),
    };
    meta.metrics
        .record_failure(&route.provider_name, kind, elapsed_ms(meta.started));
    emit_finished_if_visible(meta, route, None, None, false);
    sys_err
}

fn upstream_session_id(trace: &TraceContext, request_seq: u64) -> String {
    trace
        .session_id
        .as_ref()
        .or(trace.root_session_id.as_ref())
        .map(|id| id.as_str().to_owned())
        .or_else(|| trace.run_id.as_ref().map(|id| id.as_str().to_owned()))
        .unwrap_or_else(|| format!("vela-probe-{request_seq}"))
}

fn encode_for_route(
    pool: &ProviderPool,
    route: &ResolvedRoute,
    request: &ModelGenerate,
    session_id: String,
) -> Result<(RequestAdapter, EncodedRequest), SystemError> {
    let adapter_ctx = AdapterRequestContext {
        provider_name: &route.provider_name,
        wire_model_id: &route.wire_model_id,
        base_url: &pool.config.base_url,
        api_key: pool.config.api_key.as_ref(),
        capabilities: &route.capabilities,
    };
    let adapter = adapter_for_request(
        pool.config.protocols.dialect,
        route.protocol,
        &adapter_ctx,
        request,
    )
    .with_session_id(Some(session_id));
    let encoded = adapter.encode_request(&adapter_ctx, request)?;
    Ok((adapter, encoded))
}

pub(super) struct RetryContext<'a> {
    pub(super) bus: &'a BusHandle,
    pub(super) metrics: &'a ModelMetrics,
    pub(super) started: Instant,
    pub(super) request_seq: u64,
    pub(super) trace: &'a TraceContext,
    pub(super) request: &'a ModelGenerate,
    pub(super) route: &'a ResolvedRoute,
    pub(super) pool: &'a ProviderPool,
    pub(super) adapter: &'a dyn ProviderAdapter,
    pub(super) encoded: &'a EncodedRequest,
    pub(super) module_config: &'a ModelModuleConfig,
    pub(super) cancel: &'a CancellationToken,
}

impl RetryContext<'_> {
    fn as_meta(&self) -> ExecutionMeta<'_> {
        ExecutionMeta {
            bus: self.bus,
            metrics: self.metrics,
            request_seq: self.request_seq,
            trace: self.trace,
            request: self.request,
            started: self.started,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AttemptTiming {
    pub(super) attempt: Duration,
    pub(super) ttft: Option<Duration>,
    pub(super) decode: Option<Duration>,
}

pub(super) enum AttemptOutcome {
    Success {
        reply: Box<ModelGenerateReply>,
        timing: AttemptTiming,
    },
    Transient {
        message: String,
        retry_after: Option<Duration>,
        emitted_delta: bool,
    },
    Unauthorized {
        rejected_fingerprint: String,
    },
    Fatal {
        kind: ProviderErrorKind,
        message: String,
    },
    Cancelled,
}

async fn execute_attempt_with_auth_retry(
    ctx: &RetryContext<'_>,
    attempt: u32,
    auth_retried: &mut bool,
) -> AttemptOutcome {
    let allow_auth_retry = ctx.request.visibility != ModelVisibility::ConnectivityProbe;
    let mut force_refresh_fp: Option<String> = None;
    loop {
        let result = execute_single_attempt(
            ctx,
            attempt,
            force_refresh_fp.as_deref(),
            allow_auth_retry && !*auth_retried,
        )
        .await;
        match result {
            AttemptOutcome::Unauthorized {
                rejected_fingerprint,
            } if allow_auth_retry && !*auth_retried => {
                *auth_retried = true;
                force_refresh_fp = Some(rejected_fingerprint);
            }
            other => return other,
        }
    }
}

async fn execute_with_retries(ctx: &RetryContext<'_>) -> Result<ModelGenerateReply, SystemError> {
    let max_attempts = if ctx.request.visibility == ModelVisibility::ConnectivityProbe {
        1
    } else {
        ctx.pool.config.max_retries.saturating_add(1)
    };
    let mut auth_retried = false;
    for attempt in 1..=max_attempts {
        if ctx.cancel.is_cancelled() {
            return Err(record_terminal_error(
                ctx,
                ProviderErrorKind::Cancelled,
                "model request cancelled",
            ));
        }

        emit_started_if_visible(ctx, attempt);
        match execute_attempt_with_auth_retry(ctx, attempt, &mut auth_retried).await {
            AttemptOutcome::Success { reply, timing } => {
                tracing::debug!(
                    provider = %ctx.route.provider_name,
                    model = %ctx.route.wire_model_id,
                    attempt,
                    web_actions = reply.assistant_message.web_searches.len(),
                    citations = reply.assistant_message.citations.len(),
                    local_calls = reply.assistant_message.tool_calls.len(),
                    "decoded model response"
                );
                if ctx.request.visibility == ModelVisibility::UserFacing
                    && !reply.assistant_message.citations.is_empty()
                {
                    ctx.bus.publish_event(&Envelope::new(
                        ctx.trace.clone(),
                        ModelCitations {
                            attempt,
                            citations: reply.assistant_message.citations.clone(),
                        },
                    ));
                }
                record_terminal_success(ctx, reply.usage, timing);
                return Ok(*reply);
            }
            AttemptOutcome::Cancelled => {
                return Err(record_terminal_error(
                    ctx,
                    ProviderErrorKind::Cancelled,
                    "model request cancelled",
                ));
            }
            AttemptOutcome::Fatal { kind, message } => {
                return Err(record_terminal_error(ctx, kind, message));
            }
            AttemptOutcome::Unauthorized { .. } => {
                return Err(record_terminal_error(
                    ctx,
                    ProviderErrorKind::Rejected,
                    "upstream HTTP 401 after OAuth token refresh; please run `vela auth login`",
                ));
            }
            AttemptOutcome::Transient {
                message,
                retry_after,
                emitted_delta,
            } => {
                if attempt >= max_attempts {
                    return Err(record_terminal_error(
                        ctx,
                        ProviderErrorKind::TransientExhausted,
                        message,
                    ));
                }
                wait_and_maybe_reset(ctx, attempt, &message, retry_after, emitted_delta).await?;
            }
        }
    }

    Err(SystemError::model_provider_for(
        &ctx.route.provider_name,
        "retry loop exited unexpectedly",
    ))
}

async fn wait_and_maybe_reset(
    ctx: &RetryContext<'_>,
    attempt: u32,
    message: &str,
    retry_after: Option<Duration>,
    emitted_delta: bool,
) -> Result<(), SystemError> {
    let delay = compute_backoff_delay(
        attempt,
        retry_after,
        ctx.module_config.retry_base_delay_ms,
        ctx.module_config.retry_max_delay_ms,
    );
    ctx.metrics.record_retry(&ctx.route.provider_name);
    warn!(
        provider = %ctx.route.provider_name,
        model = %ctx.route.wire_model_id,
        attempt,
        delay_ms = delay.as_millis(),
        reason = %message,
        "transient model failure; scheduling retry"
    );

    tokio::select! {
        () = ctx.cancel.cancelled() => {
            return Err(record_terminal_error(
                ctx,
                ProviderErrorKind::Cancelled,
                "model request cancelled",
            ));
        }
        () = tokio::time::sleep(delay) => {}
    }

    if emitted_delta {
        ctx.metrics.record_stream_reset(&ctx.route.provider_name);
        if ctx.request.visibility == ModelVisibility::UserFacing {
            ctx.bus.publish_event(&Envelope::new(
                ctx.trace.clone(),
                ModelStreamReset {
                    failed_attempt: attempt,
                    next_attempt: attempt.saturating_add(1),
                    reason: message.to_owned(),
                },
            ));
        }
    }
    Ok(())
}

fn emit_started_if_visible(ctx: &RetryContext<'_>, attempt: u32) {
    if ctx.request.visibility != ModelVisibility::UserFacing {
        return;
    }
    ctx.bus.publish_event(&Envelope::new(
        ctx.trace.clone(),
        ModelRequestStarted {
            model_id: ctx.route.wire_model_id.clone(),
            provider: ctx.route.provider_name.clone(),
            attempt,
        },
    ));
}

fn record_terminal_success(
    ctx: &RetryContext<'_>,
    usage: TokenUsage,
    attempt_timing: AttemptTiming,
) {
    let duration_ms = elapsed_ms(ctx.started);
    ctx.metrics.record_success(
        &ctx.route.provider_name,
        &ctx.route.wire_model_id,
        duration_ms,
        &usage,
    );
    let timing = ModelRequestTiming {
        duration_ms,
        attempt_duration_ms: duration_to_ms(attempt_timing.attempt),
        ttft_ms: attempt_timing.ttft.map(duration_to_ms),
        decode_ms: attempt_timing.decode.map(duration_to_ms),
    };
    let cost_micros = request_cost(ctx.route, &usage);
    tracing::debug!(
        provider = %ctx.route.provider_name,
        model = %ctx.route.wire_model_id,
        visibility = ?ctx.request.visibility,
        duration_ms,
        ttft_ms = ?timing.ttft_ms,
        decode_ms = ?timing.decode_ms,
        input_tokens = usage.input_tokens,
        output_tokens = usage.output_tokens,
        cached_tokens = ?usage.cached_tokens,
        cache_write_tokens = ?usage.cache_write_tokens,
        reasoning_tokens = ?usage.reasoning_tokens,
        cache_hit_ratio = ?usage.cache_hit_ratio(),
        reasoning_ratio = ?usage.reasoning_ratio(),
        cost_micros = ?cost_micros,
        "model request completed"
    );
    emit_finished_if_visible(&ctx.as_meta(), ctx.route, Some(usage), Some(timing), true);
}

fn duration_to_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn record_terminal_error(
    ctx: &RetryContext<'_>,
    kind: ProviderErrorKind,
    message: impl Into<String>,
) -> SystemError {
    let msg = message.into();
    ctx.metrics
        .record_failure(&ctx.route.provider_name, kind, elapsed_ms(ctx.started));
    emit_finished_if_visible(&ctx.as_meta(), ctx.route, None, None, false);
    SystemError::model_provider_for(&ctx.route.provider_name, msg)
}

fn compute_backoff_delay(
    attempt: u32,
    retry_after: Option<Duration>,
    base_ms: u64,
    max_ms: u64,
) -> Duration {
    let shift = attempt.saturating_sub(1).min(10);
    let exp_ms = base_ms.saturating_mul(1_u64 << shift).min(max_ms);
    let jitter_span = (exp_ms / 4).max(1);
    let jitter = fastrand::u64(0..=jitter_span);
    let backoff = Duration::from_millis(exp_ms.saturating_add(jitter).min(max_ms));
    let max_cap = Duration::from_millis(max_ms);
    match retry_after {
        Some(server_wait) => server_wait.max(backoff).min(max_cap),
        None => backoff,
    }
}

fn request_cost(route: &ResolvedRoute, usage: &TokenUsage) -> Option<u64> {
    route
        .capabilities
        .pricing
        .map(|pricing| pricing.estimate_cost_micros(usage))
}

fn emit_finished_if_visible(
    meta: &ExecutionMeta<'_>,
    route: &ResolvedRoute,
    usage: Option<TokenUsage>,
    timing: Option<ModelRequestTiming>,
    success: bool,
) {
    if meta.request.visibility != ModelVisibility::UserFacing {
        return;
    }
    let cost_micros = usage.as_ref().and_then(|usage| request_cost(route, usage));
    meta.bus.publish_event(&Envelope::new(
        meta.trace.clone(),
        ModelRequestFinished {
            model_id: route.wire_model_id.clone(),
            provider: route.provider_name.clone(),
            usage,
            timing,
            cost_micros,
            success,
        },
    ));
}

pub(super) fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
