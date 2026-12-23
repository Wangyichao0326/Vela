//! Module/plugin OS thread lifecycle management, slow-handler monitoring, and two-phase shutdown.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::{debug, warn};
use vela_protocol::contracts::control::{ShutdownPhase, ShutdownSignal};
use vela_protocol::{BusError, Envelope, TraceContext};

use crate::bus::BusHandle;
use crate::dispatch::DispatchTable;
use crate::mailbox::{
    DeliveryLane, MailboxConfig, MailboxReceiver, MailboxSender, QueuedMessage, priority_mailbox,
};
use crate::opcode::ModuleId;

/// Default threshold above which a module main-loop handler emits a blocking warning.
pub const DEFAULT_SLOW_HANDLER_THRESHOLD: Duration = Duration::from_millis(10);

/// Specification for launching a module or dynamic plugin on [`BusRuntime`].
#[derive(Debug, Clone)]
pub struct ModuleSpec {
    /// Unique module/plugin identifier.
    pub id: ModuleId,
    /// Shutdown phase ordering (`Active` drains before `Passive`).
    pub phase: ShutdownPhase,
    /// Bounded dual-lane mailbox configuration.
    pub mailbox_config: MailboxConfig,
}

impl ModuleSpec {
    /// Creates a new [`ModuleSpec`] with default mailbox settings.
    #[must_use]
    pub fn new(id: ModuleId, phase: ShutdownPhase) -> Self {
        Self {
            id,
            phase,
            mailbox_config: MailboxConfig::default(),
        }
    }

    /// Overrides the mailbox configuration.
    #[must_use]
    pub const fn with_mailbox_config(mut self, config: MailboxConfig) -> Self {
        self.mailbox_config = config;
        self
    }
}

/// Execution context owned exclusively by a module's OS thread.
pub struct ModuleContext<S> {
    /// Module-private mutable state (zero locking required).
    pub state: S,
    /// Shared bus handle for sending commands and publishing events.
    pub bus: BusHandle,
    /// Sender endpoint for this module's own mailbox (used as `reply_to`).
    pub mailbox: MailboxSender,
    module_id: ModuleId,
    stop_requested: bool,
}

impl<S> ModuleContext<S> {
    /// Returns this module's [`ModuleId`].
    #[must_use]
    pub const fn module_id(&self) -> &ModuleId {
        &self.module_id
    }

    /// Signals the module main loop to exit after completing the current handler.
    pub fn request_stop(&mut self) {
        self.stop_requested = true;
    }

    /// Returns `true` once [`Self::request_stop`] has been called.
    #[must_use]
    pub const fn is_stopping(&self) -> bool {
        self.stop_requested
    }
}

/// Summary produced by [`BusRuntime::shutdown_graceful`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShutdownReport {
    /// Modules stopped cleanly during Phase 1 (`Active`).
    pub active_stopped: Vec<ModuleId>,
    /// Modules stopped cleanly during Phase 2 (`Passive`).
    pub passive_stopped: Vec<ModuleId>,
    /// Modules that exceeded their grace timeout and had their mailboxes force-closed.
    pub timed_out: Vec<ModuleId>,
}

struct CompletionFlag {
    done: Mutex<bool>,
    cv: Condvar,
}

impl CompletionFlag {
    fn new() -> Self {
        Self {
            done: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    fn mark_done(&self) {
        if let Ok(mut guard) = self.done.lock() {
            *guard = true;
            self.cv.notify_all();
        }
    }

    fn wait(&self) {
        let Ok(mut guard) = self.done.lock() else {
            return;
        };
        while !*guard {
            let Ok(next) = self.cv.wait(guard) else {
                return;
            };
            guard = next;
        }
    }

    fn wait_until(&self, deadline: Instant) -> bool {
        let Ok(mut guard) = self.done.lock() else {
            return true;
        };
        while !*guard {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let Ok((next, _)) = self
                .cv
                .wait_timeout(guard, deadline.saturating_duration_since(now))
            else {
                return true;
            };
            guard = next;
        }
        true
    }
}

struct ThreadLaunch {
    module_id: ModuleId,
    sender: MailboxSender,
    receiver: MailboxReceiver,
    ready: Arc<CompletionFlag>,
    finished: Arc<CompletionFlag>,
}

struct ManagedModule {
    id: ModuleId,
    phase: ShutdownPhase,
    mailbox: MailboxSender,
    finished: Arc<CompletionFlag>,
    thread: Option<JoinHandle<()>>,
}

/// Manages OS thread lifecycles, dynamic plugin mount/unmount, and two-phase graceful shutdown.
pub struct BusRuntime {
    bus: BusHandle,
    modules: HashMap<ModuleId, ManagedModule>,
    slow_handler_threshold: Duration,
    slow_handler_warnings: Arc<AtomicU64>,
}

impl BusRuntime {
    /// Creates a new [`BusRuntime`] bound to `bus`.
    #[must_use]
    pub fn new(bus: BusHandle) -> Self {
        Self {
            bus,
            modules: HashMap::new(),
            slow_handler_threshold: DEFAULT_SLOW_HANDLER_THRESHOLD,
            slow_handler_warnings: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Configures the handler duration threshold that triggers slow-loop warnings.
    #[must_use]
    pub const fn with_slow_handler_threshold(mut self, threshold: Duration) -> Self {
        self.slow_handler_threshold = threshold;
        self
    }

    /// Returns a clone of the underlying [`BusHandle`].
    #[must_use]
    pub fn bus(&self) -> BusHandle {
        self.bus.clone()
    }

    /// Returns the number of currently mounted modules/plugins.
    #[must_use]
    pub fn module_count(&self) -> usize {
        self.modules.len()
    }

    /// Returns the total number of slow main-loop handler warnings recorded.
    #[must_use]
    pub fn slow_handler_warnings(&self) -> u64 {
        self.slow_handler_warnings.load(Ordering::Relaxed)
    }

    /// Spawns a dedicated OS thread for a module and mounts it onto the `Bus`.
    ///
    /// # Errors
    ///
    /// Returns [`BusError::OpcodeConflict`] if a module with the same [`ModuleId`] is already
    /// mounted, or [`BusError::MailboxClosed`] if spawning the OS thread fails.
    pub fn spawn_module<S, F>(
        &mut self,
        spec: ModuleSpec,
        init: F,
    ) -> Result<MailboxSender, BusError>
    where
        S: 'static,
        F: FnOnce(&BusHandle, &MailboxSender, &mut DispatchTable<ModuleContext<S>>) -> S
            + Send
            + 'static,
    {
        if self.modules.contains_key(&spec.id) {
            return Err(BusError::OpcodeConflict {
                opcode_name: format!("module:{}", spec.id),
            });
        }

        let (sender, receiver) = priority_mailbox(spec.id.clone(), spec.mailbox_config);
        let ready = Arc::new(CompletionFlag::new());
        let finished = Arc::new(CompletionFlag::new());
        let launch = ThreadLaunch {
            module_id: spec.id.clone(),
            sender: sender.clone(),
            receiver,
            ready: Arc::clone(&ready),
            finished: Arc::clone(&finished),
        };

        let thread = self.spawn_module_thread(launch, init)?;
        ready.wait();

        self.modules.insert(
            spec.id.clone(),
            ManagedModule {
                id: spec.id,
                phase: spec.phase,
                mailbox: sender.clone(),
                finished,
                thread: Some(thread),
            },
        );
        Ok(sender)
    }

    /// Mounts a dynamic plugin on its own OS thread in [`ShutdownPhase::Active`].
    ///
    /// # Errors
    ///
    /// Returns [`BusError`] if the plugin ID conflicts or thread creation fails.
    pub fn mount_plugin<S, F>(
        &mut self,
        id: ModuleId,
        mailbox_config: MailboxConfig,
        init: F,
    ) -> Result<MailboxSender, BusError>
    where
        S: 'static,
        F: FnOnce(&BusHandle, &MailboxSender, &mut DispatchTable<ModuleContext<S>>) -> S
            + Send
            + 'static,
    {
        let spec = ModuleSpec::new(id, ShutdownPhase::Active).with_mailbox_config(mailbox_config);
        self.spawn_module(spec, init)
    }

    /// Unmounts a dynamic plugin: deregisters its routes, signals shutdown on High Lane,
    /// and waits up to `timeout` for the plugin thread to exit.
    ///
    /// # Errors
    ///
    /// Returns [`BusError::NoHandler`] if `id` is not mounted.
    pub fn unmount_plugin(&mut self, id: &ModuleId, timeout: Duration) -> Result<(), BusError> {
        let mut module = self.modules.remove(id).ok_or_else(|| BusError::NoHandler {
            opcode_name: format!("module:{id}"),
        })?;

        self.bus.unregister_owner(id);
        let _ = self.send_shutdown_signal(&module, timeout);

        let deadline = Instant::now() + timeout;
        if !module.finished.wait_until(deadline) {
            warn!(module = %module.id, "plugin unmount timed out; closing mailbox");
            module.mailbox.close();
        }
        if let Some(handle) = module.thread.take() {
            let _ = handle.join();
        }
        Ok(())
    }

    /// Executes the two-phase graceful shutdown sequence:
    /// 1. Drains [`ShutdownPhase::Active`] modules first while storage stays online.
    /// 2. Signals and drains [`ShutdownPhase::Passive`] modules afterwards.
    pub fn shutdown_graceful(
        &mut self,
        active_grace: Duration,
        passive_grace: Duration,
    ) -> ShutdownReport {
        let mut report = ShutdownReport::default();
        self.shutdown_phase(ShutdownPhase::Active, active_grace, &mut report);
        self.shutdown_phase(ShutdownPhase::Passive, passive_grace, &mut report);
        report
    }

    fn spawn_module_thread<S, F>(
        &self,
        launch: ThreadLaunch,
        init: F,
    ) -> Result<JoinHandle<()>, BusError>
    where
        S: 'static,
        F: FnOnce(&BusHandle, &MailboxSender, &mut DispatchTable<ModuleContext<S>>) -> S
            + Send
            + 'static,
    {
        let bus = self.bus.clone();
        let shutdown_opcode = bus.registry().control_opcode::<ShutdownSignal>();
        let threshold = self.slow_handler_threshold;
        let warnings = Arc::clone(&self.slow_handler_warnings);
        let target_name = launch.module_id.to_string();

        thread::Builder::new()
            .name(format!("vela-{target_name}"))
            .spawn(move || {
                let mut table = DispatchTable::new();
                let state = init(&bus, &launch.sender, &mut table);
                if !table.contains(shutdown_opcode) {
                    table.on_control::<ShutdownSignal>(shutdown_opcode, |ctx, _env| {
                        ctx.request_stop();
                    });
                }
                launch.ready.mark_done();

                let mut ctx = ModuleContext {
                    state,
                    bus: bus.clone(),
                    mailbox: launch.sender.clone(),
                    module_id: launch.module_id.clone(),
                    stop_requested: false,
                };

                run_module_loop(&mut ctx, &launch.receiver, &mut table, threshold, &warnings);

                bus.unregister_owner(&launch.module_id);
                launch.sender.close();
                launch.finished.mark_done();
                debug!(module = %launch.module_id, "module thread exited cleanly");
            })
            .map_err(|_| BusError::MailboxClosed {
                target: target_name,
            })
    }

    fn shutdown_phase(
        &mut self,
        phase: ShutdownPhase,
        grace: Duration,
        report: &mut ShutdownReport,
    ) {
        let ids: Vec<ModuleId> = self
            .modules
            .values()
            .filter(|m| m.phase == phase)
            .map(|m| m.id.clone())
            .collect();
        if ids.is_empty() {
            return;
        }

        let mut phase_modules = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(module) = self.modules.remove(&id) {
                let _ = self.send_shutdown_signal(&module, grace);
                phase_modules.push(module);
            }
        }

        let deadline = Instant::now() + grace;
        for mut module in phase_modules {
            let clean = module.finished.wait_until(deadline);
            if clean {
                match phase {
                    ShutdownPhase::Active => report.active_stopped.push(module.id.clone()),
                    ShutdownPhase::Passive => report.passive_stopped.push(module.id.clone()),
                }
            } else {
                warn!(module = %module.id, phase = ?phase, "module shutdown grace exceeded; closing mailbox");
                module.mailbox.close();
                report.timed_out.push(module.id.clone());
            }
            if let Some(handle) = module.thread.take() {
                let _ = handle.join();
            }
        }
    }

    fn send_shutdown_signal(
        &self,
        module: &ManagedModule,
        grace: Duration,
    ) -> Result<(), BusError> {
        let opcode = self.bus.registry().control_opcode::<ShutdownSignal>();
        let grace_ms = u64::try_from(grace.as_millis()).ok();
        let signal = ShutdownSignal {
            phase: module.phase,
            grace_period_ms: grace_ms,
        };
        let envelope = Envelope::new(TraceContext::new(), signal);
        let msg = QueuedMessage {
            opcode,
            meta: envelope.meta,
            payload: Box::new(envelope.payload),
            reply_target: None,
        };
        module.mailbox.push_command(DeliveryLane::High, msg)
    }
}

impl Drop for BusRuntime {
    fn drop(&mut self) {
        if !self.modules.is_empty() {
            let fallback = Duration::from_millis(200);
            let _ = self.shutdown_graceful(fallback, fallback);
        }
    }
}

fn run_module_loop<S>(
    ctx: &mut ModuleContext<S>,
    receiver: &MailboxReceiver,
    table: &mut DispatchTable<ModuleContext<S>>,
    slow_threshold: Duration,
    slow_warnings: &AtomicU64,
) {
    while !ctx.is_stopping() {
        let Some(msg) = receiver.recv() else {
            break;
        };
        let opcode = msg.opcode;
        let started = Instant::now();
        let handled = table.dispatch(ctx, msg);
        let elapsed = started.elapsed();

        if !handled {
            let name = ctx.bus.registry().name_of(opcode);
            warn!(module = %ctx.module_id, opcode = %name, "no local handler registered for opcode");
        }
        if elapsed > slow_threshold {
            let name = ctx.bus.registry().name_of(opcode);
            slow_warnings.fetch_add(1, Ordering::Relaxed);
            warn!(
                module = %ctx.module_id,
                opcode = %name,
                elapsed_ms = elapsed.as_millis(),
                "module main loop handler exceeded latency threshold"
            );
        }
    }
}
