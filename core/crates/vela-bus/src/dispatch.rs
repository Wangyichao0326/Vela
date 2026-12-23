//! Lock-free per-module `Opcode -> handler` dispatch table.

use std::any::Any;
use std::collections::HashMap;

use tracing::warn;
use vela_protocol::{BusError, Command, Envelope, Event, Opcode};

use crate::mailbox::QueuedMessage;
use crate::reply::{DynamicReplyHandle, ReplyHandle};

type HandlerFn<Ctx> = Box<dyn FnMut(&mut Ctx, QueuedMessage)>;

/// Thread-local dispatch table mapping [`Opcode`]s to strongly-typed or dynamic handlers.
pub struct DispatchTable<Ctx> {
    handlers: HashMap<Opcode, HandlerFn<Ctx>>,
}

impl<Ctx> Default for DispatchTable<Ctx> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Ctx> DispatchTable<Ctx> {
    /// Creates an empty [`DispatchTable`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            handlers: HashMap::new(),
        }
    }

    /// Registers a handler for static command `C` at `opcode`.
    pub fn on_command<C: Command>(
        &mut self,
        opcode: Opcode,
        mut handler: impl FnMut(&mut Ctx, Envelope<C>, ReplyHandle<C::Reply>) + 'static,
    ) {
        self.handlers.insert(
            opcode,
            Box::new(move |ctx, msg| {
                let Ok(payload) = msg.payload.downcast::<C>() else {
                    warn!(opcode = %opcode, "command payload type mismatch");
                    return;
                };
                let Some(target) = msg.reply_target else {
                    warn!(opcode = %opcode, "command received without reply target");
                    return;
                };
                let envelope = Envelope::with_meta(msg.meta, *payload);
                handler(ctx, envelope, ReplyHandle::new(target));
            }),
        );
    }

    /// Registers a handler for asynchronous replies to static command `C` at `reply_opcode`.
    pub fn on_reply<C: Command>(
        &mut self,
        reply_opcode: Opcode,
        mut handler: impl FnMut(&mut Ctx, Envelope<Result<C::Reply, BusError>>) + 'static,
    ) {
        self.handlers.insert(
            reply_opcode,
            Box::new(move |ctx, msg| {
                let Ok(boxed_result) = msg
                    .payload
                    .downcast::<Result<Box<dyn Any + Send + Sync>, BusError>>()
                else {
                    warn!(opcode = %reply_opcode, "reply wrapper type mismatch");
                    return;
                };
                let typed = match *boxed_result {
                    Ok(inner) => {
                        if let Ok(val) = inner.downcast::<C::Reply>() {
                            Ok(*val)
                        } else {
                            warn!(opcode = %reply_opcode, "reply payload type mismatch");
                            return;
                        }
                    }
                    Err(err) => Err(err),
                };
                handler(ctx, Envelope::with_meta(msg.meta, typed));
            }),
        );
    }

    /// Registers a handler for broadcast event `E` at `event_opcode`.
    pub fn on_event<E: Event>(
        &mut self,
        event_opcode: Opcode,
        mut handler: impl FnMut(&mut Ctx, Envelope<E>) + 'static,
    ) {
        self.handlers.insert(
            event_opcode,
            Box::new(move |ctx, msg| {
                let Ok(payload) = msg.payload.downcast::<E>() else {
                    warn!(opcode = %event_opcode, "event payload type mismatch");
                    return;
                };
                handler(ctx, Envelope::with_meta(msg.meta, *payload));
            }),
        );
    }

    /// Registers a control-plane handler for message type `M` at `control_opcode`.
    pub fn on_control<M: Send + Sync + 'static>(
        &mut self,
        control_opcode: Opcode,
        mut handler: impl FnMut(&mut Ctx, Envelope<M>) + 'static,
    ) {
        self.handlers.insert(
            control_opcode,
            Box::new(move |ctx, msg| {
                let Ok(payload) = msg.payload.downcast::<M>() else {
                    warn!(opcode = %control_opcode, "control payload type mismatch");
                    return;
                };
                handler(ctx, Envelope::with_meta(msg.meta, *payload));
            }),
        );
    }

    /// Registers a handler for a dynamic command `Opcode`.
    pub fn on_dynamic_command(
        &mut self,
        opcode: Opcode,
        mut handler: impl FnMut(&mut Ctx, Envelope<Box<dyn Any + Send + Sync>>, DynamicReplyHandle)
        + 'static,
    ) {
        self.handlers.insert(
            opcode,
            Box::new(move |ctx, msg| {
                let Some(target) = msg.reply_target else {
                    warn!(opcode = %opcode, "dynamic command received without reply target");
                    return;
                };
                let envelope = Envelope::with_meta(msg.meta, msg.payload);
                handler(ctx, envelope, DynamicReplyHandle::new(target));
            }),
        );
    }

    /// Registers a handler for a dynamic event `Opcode`.
    pub fn on_dynamic_event(
        &mut self,
        opcode: Opcode,
        mut handler: impl FnMut(&mut Ctx, Envelope<Box<dyn Any + Send + Sync>>) + 'static,
    ) {
        self.handlers.insert(
            opcode,
            Box::new(move |ctx, msg| {
                handler(ctx, Envelope::with_meta(msg.meta, msg.payload));
            }),
        );
    }

    /// Returns `true` if a handler is registered for `opcode`.
    #[must_use]
    pub fn contains(&self, opcode: Opcode) -> bool {
        self.handlers.contains_key(&opcode)
    }

    /// Removes the handler registered for `opcode`, returning `true` if one existed.
    pub fn unregister(&mut self, opcode: Opcode) -> bool {
        self.handlers.remove(&opcode).is_some()
    }

    pub(crate) fn dispatch(&mut self, ctx: &mut Ctx, msg: QueuedMessage) -> bool {
        let opcode = msg.opcode;
        let Some(handler) = self.handlers.get_mut(&opcode) else {
            return false;
        };
        handler(ctx, msg);
        true
    }
}
