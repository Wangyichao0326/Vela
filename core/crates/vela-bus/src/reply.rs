//! Drop-safe asynchronous command reply targets and handles.

use std::any::Any;
use std::marker::PhantomData;
use std::sync::mpsc;

use vela_protocol::{BusError, MessageId, MessageMeta, Opcode, TraceContext};

use crate::mailbox::{MailboxSender, QueuedMessage};

pub(crate) type AnyPayload = Box<dyn Any + Send + Sync>;

#[derive(Clone)]
pub(crate) enum ReplyTarget {
    Mailbox {
        sender: MailboxSender,
        reply_opcode: Opcode,
        opcode_name: String,
        correlation_id: MessageId,
        trace: TraceContext,
    },
    Oneshot {
        tx: mpsc::SyncSender<Result<AnyPayload, BusError>>,
        opcode_name: String,
    },
}

impl ReplyTarget {
    pub(crate) fn send_boxed(self, result: Result<AnyPayload, BusError>) {
        match self {
            Self::Mailbox {
                sender,
                reply_opcode,
                correlation_id,
                trace,
                ..
            } => {
                let meta = MessageMeta::new(trace).with_correlation_id(correlation_id);
                let msg = QueuedMessage {
                    opcode: reply_opcode,
                    meta,
                    payload: Box::new(result),
                    reply_target: None,
                };
                if let Err(err) = sender.push_reply(msg) {
                    tracing::warn!(error = %err, "failed to deliver command reply to caller mailbox");
                }
            }
            Self::Oneshot { tx, .. } => {
                let _ = tx.try_send(result);
            }
        }
    }

    pub(crate) fn drop_abandoned(target: &mut Option<Self>) {
        if let Some(t) = target.take() {
            let opcode_name = t.opcode_name().to_owned();
            t.send_boxed(Err(BusError::ReplyDropped { opcode_name }));
        }
    }

    fn opcode_name(&self) -> &str {
        match self {
            Self::Mailbox { opcode_name, .. } | Self::Oneshot { opcode_name, .. } => opcode_name,
        }
    }
}

/// Typed asynchronous reply handle passed to command handlers.
///
/// Dropping this handle without calling [`Self::reply`] automatically delivers
/// [`BusError::ReplyDropped`] to the caller so callers never hang waiting for a reply.
pub struct ReplyHandle<R: Send + Sync + 'static> {
    target: Option<ReplyTarget>,
    _marker: PhantomData<fn(R)>,
}

impl<R: Send + Sync + 'static> ReplyHandle<R> {
    pub(crate) fn new(target: ReplyTarget) -> Self {
        Self {
            target: Some(target),
            _marker: PhantomData,
        }
    }

    /// Delivers the strongly-typed command reply back to the initiator.
    pub fn reply(mut self, value: R) {
        if let Some(target) = self.target.take() {
            target.send_boxed(Ok(Box::new(value)));
        }
    }
}

impl<R: Send + Sync + 'static> Drop for ReplyHandle<R> {
    fn drop(&mut self) {
        ReplyTarget::drop_abandoned(&mut self.target);
    }
}

/// Type-erased reply handle passed to dynamic command handlers.
///
/// Dropping this handle without replying automatically emits [`BusError::ReplyDropped`].
pub struct DynamicReplyHandle {
    target: Option<ReplyTarget>,
}

impl DynamicReplyHandle {
    pub(crate) fn new(target: ReplyTarget) -> Self {
        Self {
            target: Some(target),
        }
    }

    /// Delivers a boxed reply value back to the caller.
    pub fn reply(mut self, value: AnyPayload) {
        if let Some(target) = self.target.take() {
            target.send_boxed(Ok(value));
        }
    }
}

impl Drop for DynamicReplyHandle {
    fn drop(&mut self) {
        ReplyTarget::drop_abandoned(&mut self.target);
    }
}
