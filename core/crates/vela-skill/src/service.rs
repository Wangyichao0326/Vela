//! Bus-mounted `Skill` module lifecycle and main-loop state container.

use std::collections::HashMap;
use std::sync::{Arc, mpsc};

use arc_swap::ArcSwap;
use vela_bus::{BusRuntime, ModuleId};
use vela_protocol::contracts::skill::{SkillCatalog, SkillSettings};
use vela_protocol::{BusError, MessageId};

use crate::activation::Activation;
use crate::config::SkillModuleConfig;
use crate::discovery::{self, Roots};
use crate::handle::SkillHandle;
use crate::handlers::register_handlers;
use crate::metrics::SkillMetrics;
use crate::worker::Scanner;

/// Canonical `Bus` module identifier for the `Skill` service.
pub const SKILL_MODULE_ID: &str = "skill";

pub(crate) struct SkillServiceState {
    pub(crate) catalog: Arc<ArcSwap<SkillCatalog>>,
    pub(crate) scanner: Scanner,
    pub(crate) settings: SkillSettings,
    pub(crate) pending: HashMap<MessageId, Activation>,
    pub(crate) metrics: Arc<SkillMetrics>,
    pub(crate) shutting_down: bool,
}

impl SkillServiceState {
    fn new(
        catalog: Arc<ArcSwap<SkillCatalog>>,
        scanner: Scanner,
        metrics: Arc<SkillMetrics>,
    ) -> Self {
        Self {
            catalog,
            scanner,
            settings: SkillSettings::default(),
            pending: HashMap::new(),
            metrics,
            shutting_down: false,
        }
    }

    pub(crate) fn sync_pending_metric(&self) {
        self.metrics.set_pending_activations(self.pending.len());
    }
}

/// Spawns the `Skill` metadata index and activation module onto [`BusRuntime`] in active phase
/// (`mount_plugin`), scanning configured roots once at startup.
///
/// # Errors
///
/// Returns [`BusError`] if a `skill` module is already mounted, spawning the scanner thread fails,
/// or registering bus handlers fails.
pub fn spawn_skill_module(
    runtime: &mut BusRuntime,
    config: SkillModuleConfig,
) -> Result<SkillHandle, BusError> {
    let module_id = ModuleId::new(SKILL_MODULE_ID)?;
    let roots = Roots {
        home: config.home,
        workspace: config.workspace,
    };
    let initial_catalog = discovery::scan(&roots, &config.skill_dirs);
    let metrics = Arc::new(SkillMetrics::default());
    metrics.record_scan(initial_catalog.skills.len());

    let catalog = Arc::new(ArcSwap::from_pointee(initial_catalog));
    let scanner = Scanner::spawn(
        runtime.bus(),
        roots,
        Arc::clone(&catalog),
        Arc::clone(&metrics),
        config.scan_queue_capacity,
    )?;

    let (tx, rx) = mpsc::channel();
    let catalog_ref = Arc::clone(&catalog);
    let metrics_ref = Arc::clone(&metrics);
    let mailbox = runtime.mount_plugin(
        module_id.clone(),
        config.mailbox_config,
        move |bus, mailbox, table| {
            let _ = tx.send(register_handlers(bus, &module_id, mailbox, table));
            SkillServiceState::new(catalog_ref, scanner, metrics_ref)
        },
    )?;

    rx.recv().map_err(|_| BusError::MailboxClosed {
        target: SKILL_MODULE_ID.into(),
    })??;

    Ok(SkillHandle {
        mailbox,
        metrics,
        catalog,
    })
}
