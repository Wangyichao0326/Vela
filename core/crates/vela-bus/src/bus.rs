//! Concurrent `BusHandle` routing commands, replies, and broadcast events across mailboxes.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, RwLock, mpsc};
use std::time::Duration;

use vela_protocol::{
    BusError, Command, Envelope, Event, EventDeliveryClass, MessageId, Opcode, OpcodeKind,
};

use crate::mailbox::{DeliveryLane, MailboxSender, QueuedMessage};
use crate::opcode::{ModuleId, OpcodeRegistry};
use crate::reply::ReplyTarget;

#[derive(Clone)]
struct CommandRoute {
    owner: ModuleId,
    mailbox: MailboxSender,
    lane: DeliveryLane,
}

#[derive(Clone)]
struct EventSubscriber {
    owner: ModuleId,
    mailbox: MailboxSender,
}

#[derive(Default)]
struct RoutingTable {
    commands: HashMap<Opcode, CommandRoute>,
    events: HashMap<Opcode, Vec<EventSubscriber>>,
}

struct BusInner {
    registry: OpcodeRegistry,
    routes: RwLock<RoutingTable>,
}

/// Global bus routing snapshot metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BusMetricsSnapshot {
    /// Number of active command routes.
    pub registered_commands: usize,
    /// Number of event topics with at least one subscriber.
    pub subscribed_event_topics: usize,
    /// Number of active dynamic opcodes.
    pub active_dynamic_opcodes: usize,
}

/// Cheaply cloneable handle for registering handlers, dispatching commands, and publishing events.
#[derive(Clone)]
pub struct BusHandle {
    inner: Arc<BusInner>,
}

impl std::fmt::Debug for BusHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BusHandle")
            .field("metrics", &self.metrics())
            .finish_non_exhaustive()
    }
}

impl Default for BusHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl BusHandle {
    /// Creates a new isolated `Bus` instance.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(BusInner {
                registry: OpcodeRegistry::new(),
                routes: RwLock::new(RoutingTable::default()),
            }),
        }
    }

    /// Returns the underlying [`OpcodeRegistry`].
    #[must_use]
    pub fn registry(&self) -> &OpcodeRegistry {
        &self.inner.registry
    }

    /// Registers a static command handler for `C`, rejecting conflicts if already registered.
    ///
    /// # Errors
    ///
    /// Returns [`BusError::OpcodeConflict`] if command `C` already has an active handler.
    pub fn register_command<C: Command>(
        &self,
        owner: &ModuleId,
        mailbox: MailboxSender,
        lane: DeliveryLane,
    ) -> Result<Opcode, BusError> {
        let opcode = self.inner.registry.command_opcode::<C>();
        self.insert_command_route(opcode, owner, mailbox, lane)?;
        Ok(opcode)
    }

    /// Atomically replaces the handler route for static command `C`.
    #[must_use]
    pub fn replace_command<C: Command>(
        &self,
        owner: &ModuleId,
        mailbox: MailboxSender,
        lane: DeliveryLane,
    ) -> Opcode {
        let opcode = self.inner.registry.command_opcode::<C>();
        if let Ok(mut guard) = self.inner.routes.write() {
            guard.commands.insert(
                opcode,
                CommandRoute {
                    owner: owner.clone(),
                    mailbox,
                    lane,
                },
            );
        }
        opcode
    }

    /// Allocates and registers a dynamic command handler bound to `name`.
    ///
    /// # Errors
    ///
    /// Returns [`BusError::OpcodeConflict`] if `name` is empty or already active.
    pub fn register_dynamic_command(
        &self,
        owner: &ModuleId,
        name: impl Into<String>,
        mailbox: MailboxSender,
        lane: DeliveryLane,
    ) -> Result<Opcode, BusError> {
        let opcode = self
            .inner
            .registry
            .register_dynamic(owner, name, OpcodeKind::Command)?;
        if let Err(err) = self.insert_command_route(opcode, owner, mailbox, lane) {
            self.inner.registry.unregister_dynamic(opcode);
            return Err(err);
        }
        Ok(opcode)
    }

    /// Subscribes `mailbox` to broadcast event `E` (deduplicated per owner/mailbox).
    #[must_use]
    pub fn subscribe_event<E: Event>(&self, owner: &ModuleId, mailbox: MailboxSender) -> Opcode {
        let opcode = self.inner.registry.event_opcode::<E>();
        self.add_event_subscriber(opcode, owner, mailbox);
        opcode
    }

    /// Allocates a dynamic event [`Opcode`] owned by `owner`.
    ///
    /// # Errors
    ///
    /// Returns [`BusError::OpcodeConflict`] if `name` is empty or already active.
    pub fn register_dynamic_event(
        &self,
        owner: &ModuleId,
        name: impl Into<String>,
    ) -> Result<Opcode, BusError> {
        self.inner
            .registry
            .register_dynamic(owner, name, OpcodeKind::Event)
    }

    /// Subscribes `mailbox` to a dynamic event [`Opcode`].
    ///
    /// # Errors
    ///
    /// Returns [`BusError::NoHandler`] if `opcode` is not an event opcode.
    pub fn subscribe_dynamic_event(
        &self,
        owner: &ModuleId,
        opcode: Opcode,
        mailbox: MailboxSender,
    ) -> Result<(), BusError> {
        if opcode.kind() != OpcodeKind::Event {
            return Err(BusError::NoHandler {
                opcode_name: self.inner.registry.name_of(opcode),
            });
        }
        self.add_event_subscriber(opcode, owner, mailbox);
        Ok(())
    }

    /// Unregisters a single command/event [`Opcode`] and retires it if dynamic.
    #[must_use]
    pub fn unregister_opcode(&self, opcode: Opcode) -> bool {
        let removed = if let Ok(mut guard) = self.inner.routes.write() {
            let cmd_removed = guard.commands.remove(&opcode).is_some();
            let evt_removed = guard.events.remove(&opcode).is_some();
            cmd_removed || evt_removed
        } else {
            false
        };
        let dyn_removed = self.inner.registry.unregister_dynamic(opcode);
        removed || dyn_removed
    }

    /// Unregisters all command routes, event subscriptions, and dynamic opcodes owned by `owner`.
    pub fn unregister_owner(&self, owner: &ModuleId) {
        if let Ok(mut guard) = self.inner.routes.write() {
            guard.commands.retain(|_, route| &route.owner != owner);
            guard.events.retain(|_, subs| {
                subs.retain(|sub| &sub.owner != owner);
                !subs.is_empty()
            });
        }
        let retired = self.inner.registry.unregister_dynamic_by_owner(owner);
        if !retired.is_empty()
            && let Ok(mut guard) = self.inner.routes.write()
        {
            for op in retired {
                guard.commands.remove(&op);
                guard.events.remove(&op);
            }
        }
    }

    /// Sends a typed command asynchronously, routing the reply back to `reply_to`.
    ///
    /// Returns the originating [`MessageId`] (delivered on the reply's `correlation_id`).
    ///
    /// # Errors
    ///
    /// Returns [`BusError::NoHandler`], [`BusError::MailboxClosed`], or
    /// [`BusError::BackpressureTimeout`].
    pub fn send_command<C: Command>(
        &self,
        reply_to: &MailboxSender,
        envelope: Envelope<C>,
    ) -> Result<MessageId, BusError> {
        let cmd_opcode = self.inner.registry.command_opcode::<C>();
        let reply_opcode = self.inner.registry.reply_opcode::<C>();
        self.dispatch_mailbox_command(
            cmd_opcode,
            reply_opcode,
            reply_to,
            envelope.map(|payload| Box::new(payload) as Box<dyn Any + Send + Sync>),
        )
    }

    /// Sends a typed command from outside a module thread and blocks up to `timeout` for its reply.
    ///
    /// Intended for tests, startup initialization, or edge adapters; module main loops must use
    /// non-blocking [`Self::send_command`].
    ///
    /// # Errors
    ///
    /// Returns [`BusError`] if routing, mailbox delivery, reply wait, or type conversion fails.
    pub fn send_command_wait<C: Command>(
        &self,
        envelope: Envelope<C>,
        timeout: Duration,
    ) -> Result<C::Reply, BusError> {
        let cmd_opcode = self.inner.registry.command_opcode::<C>();
        let opcode_name = self.inner.registry.name_of(cmd_opcode);
        let route = self.lookup_command_route(cmd_opcode)?;
        let (tx, rx) = mpsc::sync_channel(1);
        let msg = QueuedMessage {
            opcode: cmd_opcode,
            meta: envelope.meta,
            payload: Box::new(envelope.payload),
            reply_target: Some(ReplyTarget::Oneshot {
                tx,
                opcode_name: opcode_name.clone(),
            }),
        };
        route.mailbox.push_command(route.lane, msg)?;
        let boxed = rx
            .recv_timeout(timeout)
            .map_err(|_| BusError::BackpressureTimeout {
                target: format!("reply:{opcode_name}"),
            })??;
        boxed
            .downcast::<C::Reply>()
            .map(|val| *val)
            .map_err(|_| BusError::ReplyDropped { opcode_name })
    }

    /// Sends a dynamic command to a registered dynamic `Opcode`, delivering the reply to `reply_to`.
    ///
    /// # Errors
    ///
    /// Returns [`BusError`] if no handler is registered or delivery fails.
    pub fn send_dynamic_command(
        &self,
        opcode: Opcode,
        reply_opcode: Opcode,
        reply_to: &MailboxSender,
        envelope: Envelope<Box<dyn Any + Send + Sync>>,
    ) -> Result<MessageId, BusError> {
        self.dispatch_mailbox_command(opcode, reply_opcode, reply_to, envelope)
    }

    /// Broadcasts a typed event to all current subscribers without blocking the publisher.
    pub fn publish_event<E: Event>(&self, envelope: &Envelope<E>) {
        let opcode = self.inner.registry.event_opcode::<E>();
        self.fan_out_event(opcode, envelope.payload.delivery_class(), envelope);
    }

    /// Broadcasts a dynamic event payload to all subscribers of `opcode` without blocking.
    pub fn publish_dynamic_event<T: Clone + Send + Sync + 'static>(
        &self,
        opcode: Opcode,
        class: EventDeliveryClass,
        envelope: &Envelope<T>,
    ) {
        self.fan_out_event(opcode, class, envelope);
    }

    /// Delivers a priority-lane control-plane signal directly to `target` mailbox.
    ///
    /// # Errors
    ///
    /// Returns [`BusError::MailboxClosed`] or [`BusError::BackpressureTimeout`] on failure.
    pub fn send_control<M: Send + Sync + 'static>(
        &self,
        target: &MailboxSender,
        envelope: Envelope<M>,
    ) -> Result<(), BusError> {
        let opcode = self.inner.registry.control_opcode::<M>();
        let msg = QueuedMessage {
            opcode,
            meta: envelope.meta,
            payload: Box::new(envelope.payload),
            reply_target: None,
        };
        target.push_command(DeliveryLane::High, msg)
    }

    /// Delivers a priority-lane control-plane signal to the registered handler of command `C`.
    ///
    /// # Errors
    ///
    /// Returns [`BusError::NoHandler`], [`BusError::MailboxClosed`], or
    /// [`BusError::BackpressureTimeout`] on failure.
    pub fn send_control_to_command_owner<C: Command, M: Send + Sync + 'static>(
        &self,
        envelope: Envelope<M>,
    ) -> Result<(), BusError> {
        let cmd_opcode = self.inner.registry.command_opcode::<C>();
        let route = self.lookup_command_route(cmd_opcode)?;
        self.send_control(&route.mailbox, envelope)
    }

    fn dispatch_mailbox_command(
        &self,
        opcode: Opcode,
        reply_opcode: Opcode,
        reply_to: &MailboxSender,
        envelope: Envelope<Box<dyn Any + Send + Sync>>,
    ) -> Result<MessageId, BusError> {
        let route = self.lookup_command_route(opcode)?;
        let message_id = envelope.meta.message_id;
        let reply_target = ReplyTarget::Mailbox {
            sender: reply_to.clone(),
            reply_opcode,
            opcode_name: self.inner.registry.name_of(opcode),
            correlation_id: message_id,
            trace: envelope.meta.trace.clone(),
        };
        let msg = QueuedMessage {
            opcode,
            meta: envelope.meta,
            payload: envelope.payload,
            reply_target: Some(reply_target),
        };
        route.mailbox.push_command(route.lane, msg)?;
        Ok(message_id)
    }

    fn fan_out_event<T: Clone + Send + Sync + 'static>(
        &self,
        opcode: Opcode,
        class: EventDeliveryClass,
        envelope: &Envelope<T>,
    ) {
        for sub in self.snapshot_event_subscribers(opcode) {
            let msg = QueuedMessage {
                opcode,
                meta: envelope.meta.clone(),
                payload: Box::new(envelope.payload.clone()),
                reply_target: None,
            };
            let _ = sub.mailbox.try_push_event(class, msg);
        }
    }

    /// Returns global routing counters.
    #[must_use]
    pub fn metrics(&self) -> BusMetricsSnapshot {
        let (registered_commands, subscribed_event_topics) = self
            .inner
            .routes
            .read()
            .map_or((0, 0), |guard| (guard.commands.len(), guard.events.len()));
        BusMetricsSnapshot {
            registered_commands,
            subscribed_event_topics,
            active_dynamic_opcodes: self.inner.registry.active_dynamic_count(),
        }
    }

    fn insert_command_route(
        &self,
        opcode: Opcode,
        owner: &ModuleId,
        mailbox: MailboxSender,
        lane: DeliveryLane,
    ) -> Result<(), BusError> {
        let opcode_name = self.inner.registry.name_of(opcode);
        let mut guard = self
            .inner
            .routes
            .write()
            .map_err(|_| BusError::OpcodeConflict {
                opcode_name: opcode_name.clone(),
            })?;
        if guard.commands.contains_key(&opcode) {
            return Err(BusError::OpcodeConflict { opcode_name });
        }
        guard.commands.insert(
            opcode,
            CommandRoute {
                owner: owner.clone(),
                mailbox,
                lane,
            },
        );
        Ok(())
    }

    fn add_event_subscriber(&self, opcode: Opcode, owner: &ModuleId, mailbox: MailboxSender) {
        let Ok(mut guard) = self.inner.routes.write() else {
            return;
        };
        let list = guard.events.entry(opcode).or_default();
        if list
            .iter()
            .any(|sub| &sub.owner == owner && sub.mailbox.same_mailbox(&mailbox))
        {
            return;
        }
        list.push(EventSubscriber {
            owner: owner.clone(),
            mailbox,
        });
    }

    fn lookup_command_route(&self, opcode: Opcode) -> Result<CommandRoute, BusError> {
        let guard = self.inner.routes.read().map_err(|_| BusError::NoHandler {
            opcode_name: self.inner.registry.name_of(opcode),
        })?;
        guard
            .commands
            .get(&opcode)
            .cloned()
            .ok_or_else(|| BusError::NoHandler {
                opcode_name: self.inner.registry.name_of(opcode),
            })
    }

    fn snapshot_event_subscribers(&self, opcode: Opcode) -> Vec<EventSubscriber> {
        let Ok(guard) = self.inner.routes.read() else {
            return Vec::new();
        };
        guard.events.get(&opcode).cloned().unwrap_or_default()
    }
}
