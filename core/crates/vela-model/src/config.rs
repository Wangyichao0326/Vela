//! Startup configuration and default limits for `vela-model`.

/// Default number of Tokio worker threads dedicated to async HTTP/SSE IO (`1..=2`).
pub const DEFAULT_WORKER_THREADS: usize = 2;
/// Default per-provider concurrent in-flight request limit when omitted in config.
pub const DEFAULT_MAX_CONCURRENT_REQUESTS: u32 = 16;
/// Default per-provider bounded request queue capacity when omitted in config.
pub const DEFAULT_MAX_QUEUED_REQUESTS: u32 = 64;
/// Default initial exponential backoff delay in milliseconds before retrying transient errors.
pub const DEFAULT_RETRY_BASE_DELAY_MS: u64 = 300;
/// Default maximum exponential backoff delay cap in milliseconds.
pub const DEFAULT_RETRY_MAX_DELAY_MS: u64 = 10_000;

/// Startup configuration for the `Model` streaming gateway module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelModuleConfig {
    #[cfg(any(test, debug_assertions))]
    pub(crate) mock_provider: Option<std::net::SocketAddr>,
    /// Number of Tokio worker threads (`1..=2` recommended).
    pub worker_threads: usize,
    /// Fallback per-provider concurrent in-flight limit when `ProviderConfig` omits it.
    pub default_max_concurrent_requests: u32,
    /// Fallback per-provider bounded queue limit when `ProviderConfig` omits it.
    pub default_max_queued_requests: u32,
    /// Base delay in milliseconds for jittered exponential backoff on transient failures.
    pub retry_base_delay_ms: u64,
    /// Ceiling delay in milliseconds for backoff (including `Retry-After` clamping).
    pub retry_max_delay_ms: u64,
}

impl Default for ModelModuleConfig {
    fn default() -> Self {
        Self {
            #[cfg(any(test, debug_assertions))]
            mock_provider: None,
            worker_threads: DEFAULT_WORKER_THREADS,
            default_max_concurrent_requests: DEFAULT_MAX_CONCURRENT_REQUESTS,
            default_max_queued_requests: DEFAULT_MAX_QUEUED_REQUESTS,
            retry_base_delay_ms: DEFAULT_RETRY_BASE_DELAY_MS,
            retry_max_delay_ms: DEFAULT_RETRY_MAX_DELAY_MS,
        }
    }
}

impl ModelModuleConfig {
    /// Creates a [`ModelModuleConfig`] with default worker, concurrency, and backoff settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Overrides the Tokio worker thread count (clamped to at least `1`).
    #[must_use]
    pub fn with_worker_threads(mut self, threads: usize) -> Self {
        self.worker_threads = threads.max(1);
        self
    }

    /// Routes all model HTTP traffic to a local test server in debug builds.
    #[cfg(any(test, debug_assertions))]
    #[doc(hidden)]
    #[must_use]
    pub fn with_mock_provider(mut self, addr: std::net::SocketAddr) -> Self {
        self.mock_provider = Some(addr);
        self
    }

    /// Overrides fallback per-provider concurrency and bounded queue capacities.
    #[must_use]
    pub fn with_default_concurrency(mut self, max_concurrent: u32, max_queued: u32) -> Self {
        self.default_max_concurrent_requests = max_concurrent.max(1);
        self.default_max_queued_requests = max_queued.max(1);
        self
    }

    /// Overrides base and maximum backoff delays in milliseconds.
    #[must_use]
    pub fn with_retry_delays_ms(mut self, base_ms: u64, max_ms: u64) -> Self {
        let clamped_base = base_ms.max(1);
        self.retry_base_delay_ms = clamped_base;
        self.retry_max_delay_ms = max_ms.max(clamped_base);
        self
    }
}
