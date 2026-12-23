//! Vela `Model` module: streaming LLM gateway, provider routing,
//! bounded concurrency pools, jittered retry with stream reset, and config hot reload.

mod adapter;
mod config;
mod handle;
mod handlers;
mod metrics;
mod router;
mod search;
mod service;
mod transport;
mod worker;

pub use adapter::{
    AdapterRequestContext, EncodedRequest, NonStreamingResponse, ParsedStreamChunk,
    ProviderAdapter, ReplayDelta, StreamDecodeState, ToolCallDeltaChunk, UsageUpdate,
};
pub use config::{
    DEFAULT_MAX_CONCURRENT_REQUESTS, DEFAULT_MAX_QUEUED_REQUESTS, DEFAULT_RETRY_BASE_DELAY_MS,
    DEFAULT_RETRY_MAX_DELAY_MS, DEFAULT_WORKER_THREADS, ModelModuleConfig,
};
pub use handle::ModelHandle;
pub use metrics::{ModelMetrics, ModelMetricsSnapshot, ProviderErrorKind, ProviderMetrics};
pub use service::{MODEL_MODULE_ID, spawn_model_module};
