//! Reusable HTTP connection pools, bounded per-provider concurrency, and retry execution.

mod attempt;
mod executor;
mod sse;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use reqwest::Client;
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use vela_protocol::contracts::config::{ProviderConfig, ProviderSnapshot};
use vela_protocol::{SecretString, SystemError};

use crate::config::ModelModuleConfig;

pub(crate) use executor::{GenerateDispatch, WorkerEndpoints, spawn_generate_task};

/// Cached dynamic OAuth bearer token and metadata held for a single request attempt.
#[derive(Clone)]
pub(crate) struct CachedBearerToken {
    pub(crate) token: SecretString,
    pub(crate) fingerprint: String,
    pub(crate) base_url: Option<String>,
    pub(crate) extra_headers: Vec<(String, String)>,
}

impl CachedBearerToken {
    pub(crate) fn from_resolved(
        resolved: vela_protocol::contracts::config::ResolvedBearerToken,
    ) -> Self {
        let digest = Sha256::digest(resolved.token.expose().as_bytes());
        let mut fingerprint = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(fingerprint, "{byte:02x}");
        }
        Self {
            token: resolved.token,
            fingerprint,
            base_url: resolved.base_url,
            extra_headers: resolved.extra_headers,
        }
    }
}

/// Per-provider HTTP client pool and bounded concurrency/queue state.
pub(crate) struct ProviderPool {
    pub(crate) config: ProviderConfig,
    pub(crate) client: Client,
    semaphore: Arc<Semaphore>,
    queued: Arc<AtomicUsize>,
    max_concurrent: u32,
    max_queued: u32,
}

impl ProviderPool {
    pub(crate) fn build(
        provider_name: &str,
        config: ProviderConfig,
        module_cfg: &ModelModuleConfig,
        reusable_client: Option<Client>,
    ) -> Result<Self, SystemError> {
        let max_concurrent = config
            .max_concurrent_requests
            .unwrap_or(module_cfg.default_max_concurrent_requests)
            .max(1);
        let max_queued = config
            .max_queued_requests
            .unwrap_or(module_cfg.default_max_queued_requests)
            .max(1);

        let client = match reusable_client {
            Some(c) => c,
            None => build_http_client(provider_name, config.timeout_secs, max_concurrent)?,
        };

        Ok(Self {
            config,
            client,
            semaphore: Arc::new(Semaphore::new(max_concurrent as usize)),
            queued: Arc::new(AtomicUsize::new(0)),
            max_concurrent,
            max_queued,
        })
    }

    pub(crate) async fn acquire_permit(
        &self,
        provider_name: &str,
        cancel: &CancellationToken,
    ) -> Result<OwnedSemaphorePermit, AcquireError> {
        if cancel.is_cancelled() {
            return Err(AcquireError::Cancelled);
        }
        if let Ok(permit) = self.semaphore.clone().try_acquire_owned() {
            return Ok(permit);
        }

        let _queue_guard = self.try_reserve_queue_slot(provider_name)?;

        tokio::select! {
            () = cancel.cancelled() => Err(AcquireError::Cancelled),
            acquired = self.semaphore.clone().acquire_owned() => {
                acquired.map_err(|_| AcquireError::QueueOrClosed(
                    SystemError::model_provider_for(
                        provider_name,
                        format!("provider `{provider_name}` concurrency semaphore closed"),
                    ),
                ))
            }
        }
    }

    fn try_reserve_queue_slot(&self, provider_name: &str) -> Result<QueueSlotGuard, AcquireError> {
        let max_q = self.max_queued as usize;
        let mut queued = self.queued.load(Ordering::Acquire);
        while queued < max_q {
            match self.queued.compare_exchange_weak(
                queued,
                queued + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Ok(QueueSlotGuard {
                        queued: Arc::clone(&self.queued),
                    });
                }
                Err(current) => queued = current,
            }
        }
        Err(AcquireError::QueueFull(SystemError::model_provider_for(
            provider_name,
            format!(
                "provider `{provider_name}` request queue is full (max_queued_requests={max_q})"
            ),
        )))
    }
}

pub(crate) enum AcquireError {
    Cancelled,
    QueueFull(SystemError),
    QueueOrClosed(SystemError),
}

struct QueueSlotGuard {
    queued: Arc<AtomicUsize>,
}

impl Drop for QueueSlotGuard {
    fn drop(&mut self) {
        self.queued.fetch_sub(1, Ordering::AcqRel);
    }
}

fn build_http_client(
    provider_name: &str,
    timeout_secs: u64,
    max_concurrent: u32,
) -> Result<Client, SystemError> {
    let connect_secs = timeout_secs.clamp(1, 30);
    Client::builder()
        .connect_timeout(Duration::from_secs(connect_secs))
        .pool_max_idle_per_host(max_concurrent as usize)
        .build()
        .map_err(|err| {
            SystemError::model_provider_for(
                provider_name,
                format!("failed to initialize HTTP client for `{provider_name}`: {err}"),
            )
        })
}

/// Immutable atomic snapshot of provider configs and reusable HTTP connection pools.
#[derive(Clone)]
pub(crate) struct ProviderRegistrySnapshot {
    pub(crate) web_search: vela_protocol::contracts::config::WebSearchConfig,
    pub(crate) revision: u64,
    pub(crate) providers: HashMap<String, ProviderConfig>,
    pub(crate) pools: HashMap<String, Arc<ProviderPool>>,
}

impl ProviderRegistrySnapshot {
    pub(crate) fn build(
        snapshot: ProviderSnapshot,
        module_cfg: &ModelModuleConfig,
        previous: Option<&Self>,
    ) -> Result<Self, SystemError> {
        let mut pools = HashMap::with_capacity(snapshot.providers.len());
        for (name, cfg) in &snapshot.providers {
            if let Some(prev) = previous.and_then(|p| p.pools.get(name))
                && prev.config == *cfg
            {
                pools.insert(name.clone(), Arc::clone(prev));
                continue;
            }
            let reusable_client = previous
                .and_then(|p| p.pools.get(name))
                .filter(|prev| {
                    prev.config.timeout_secs == cfg.timeout_secs
                        && prev.max_concurrent
                            == cfg
                                .max_concurrent_requests
                                .unwrap_or(module_cfg.default_max_concurrent_requests)
                                .max(1)
                })
                .map(|prev| prev.client.clone());
            let pool = ProviderPool::build(name, cfg.clone(), module_cfg, reusable_client)?;
            pools.insert(name.clone(), Arc::new(pool));
        }

        Ok(Self {
            revision: snapshot.revision,
            web_search: snapshot.web_search,
            providers: snapshot.providers,
            pools,
        })
    }
}
