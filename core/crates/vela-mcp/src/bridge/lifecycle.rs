//! Serialize configuration updates, keeping unchanged connections and runtime overrides.

use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
    time::Instant,
};
use tokio::{
    runtime::Handle,
    sync::{Mutex, watch},
    task::JoinHandle,
};
use vela_protocol::{BusError, contracts::mcp::McpServerConfig};

use super::{Bridge, Settings, closed, supervisor};
use crate::metrics::McpMetrics;

/// Runtime state of a configured server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerState {
    /// Stopped by configuration or operator.
    Disabled,
    /// Launching or negotiating capabilities.
    Connecting,
    /// Registration finished.
    Online,
    /// Waiting for retry.
    Offline,
}

/// Non-sensitive connection diagnostics.
#[derive(Debug, Clone)]
pub struct Status {
    /// Current connection state.
    pub state: ServerState,
    /// Most recent failed stage.
    pub failure: Option<&'static str>,
    /// Consecutive short-lived connection failures.
    pub failures: u32,
    /// Deadline of the next automatic retry.
    pub retry_at: Option<Instant>,
    pub(super) generation: u64,
}

impl Status {
    fn new(enabled: bool) -> Self {
        Self {
            state: if enabled {
                ServerState::Connecting
            } else {
                ServerState::Disabled
            },
            failure: None,
            failures: 0,
            retry_at: None,
            generation: 0,
        }
    }
}

struct Slot {
    settings: McpServerConfig,
    status: Arc<watch::Sender<Status>>,
    task: JoinHandle<()>,
}

type Slots = Arc<RwLock<BTreeMap<String, Slot>>>;

/// Internal lifecycle manager coordinating server supervisors and configuration reloads.
#[derive(Clone)]
pub(crate) struct McpManager {
    pool: Handle,
    bridge: Bridge,
    slots: Slots,
    revision: Arc<Mutex<u64>>,
    metrics: Arc<McpMetrics>,
}

impl McpManager {
    pub(crate) fn new(
        pool: Handle,
        bridge: Bridge,
        servers: Settings,
        metrics: Arc<McpMetrics>,
    ) -> Self {
        let manager = Self {
            pool,
            bridge,
            slots: Slots::default(),
            revision: Arc::default(),
            metrics,
        };
        manager.add(servers);
        manager
    }

    fn add(&self, servers: Settings) {
        let mut slots = self
            .slots
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (name, settings) in servers {
            slots.entry(name.clone()).or_insert_with(|| {
                let (status, rx) = watch::channel(Status::new(settings.enabled));
                let status = Arc::new(status);
                let task = self.pool.spawn(supervisor::run(
                    self.bridge.clone(),
                    name,
                    settings.clone(),
                    Arc::downgrade(&status),
                    rx,
                ));
                Slot {
                    settings,
                    status,
                    task,
                }
            });
        }
    }

    pub(crate) async fn apply(&self, revision: u64, servers: Settings) -> Result<(), BusError> {
        let manager = self.clone();
        self.pool
            .spawn(async move {
                let mut current = manager.revision.lock().await;
                if revision <= *current {
                    return;
                }
                let retired: Vec<_> = manager
                    .slots
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extract_if(.., |name, slot| servers.get(name) != Some(&slot.settings))
                    .map(|(_, slot)| slot.task)
                    .collect();
                for task in retired {
                    let _ = task.await;
                }
                manager.add(servers);
                *current = revision;
                manager.metrics.inc_config_reloads();
            })
            .await
            .map_err(|_| closed())
    }

    pub(crate) fn states(&self) -> BTreeMap<String, ServerState> {
        self.diagnostics()
            .into_iter()
            .map(|(name, s)| (name, s.state))
            .collect()
    }

    pub(crate) fn diagnostics(&self) -> BTreeMap<String, Status> {
        self.slots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(name, slot)| (name.clone(), slot.status.borrow().clone()))
            .collect()
    }

    fn change(&self, name: &str, enabled: bool, retry: bool) -> bool {
        let slots = self
            .slots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slots.get(name).is_some_and(|slot| {
            slot.status.send_if_modified(|s| {
                if retry && s.state != ServerState::Offline
                    || !retry && enabled != (s.state == ServerState::Disabled)
                {
                    return false;
                }
                *s = Status {
                    generation: s.generation.wrapping_add(1),
                    ..Status::new(enabled)
                };
                true
            })
        })
    }

    pub(crate) fn retry(&self, name: &str) -> bool {
        self.change(name, true, true)
    }

    pub(crate) fn set_running(&self, name: &str, enabled: bool) -> bool {
        self.change(name, enabled, false)
    }
}
