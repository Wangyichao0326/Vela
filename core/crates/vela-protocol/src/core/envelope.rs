//! Message envelope, tracing context, and open `Command` / `Event` primitives.

use std::time::SystemTime;

use crate::core::id::{MessageId, ParentRunId, RunId, SessionId, StepIndex};

/// Timestamp type used across protocol envelopes and persisted metadata.
pub type Timestamp = SystemTime;

/// Delivery reliability class for broadcast [`Event`] messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum EventDeliveryClass {
    /// High-frequency streaming delta that may be dropped above the mailbox high-watermark.
    DroppableDelta,
    /// Critical state transition event with reserved mailbox capacity.
    #[default]
    CriticalState,
}

/// Open trait implemented by point-to-point `Bus` commands.
pub trait Command: Send + Sync + 'static {
    /// Strongly-typed reply delivered asynchronously back to the caller.
    type Reply: Send + Sync + 'static;
}

/// Open trait implemented by broadcast `Bus` events.
pub trait Event: Clone + Send + Sync + 'static {
    /// Declares whether this event is a droppable delta or a critical state transition.
    fn delivery_class(&self) -> EventDeliveryClass {
        EventDeliveryClass::CriticalState
    }
}

/// Correlation and session-tree tracing metadata carried on every [`Envelope`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TraceContext {
    /// Target session identifier, if scoped to a session.
    pub session_id: Option<SessionId>,
    /// Top-level root session identifier propagated to single-level sub-sessions.
    pub root_session_id: Option<SessionId>,
    /// Active run identifier, if scoped to a run.
    pub run_id: Option<RunId>,
    /// Parent run identifier when executing inside a single-level sub-agent run.
    pub parent_run_id: Option<ParentRunId>,
    /// Current one-based step index within the run.
    pub step_index: Option<StepIndex>,
}

impl TraceContext {
    /// Creates an empty [`TraceContext`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets `session_id` on this trace context.
    #[must_use]
    pub fn with_session_id(mut self, session_id: SessionId) -> Self {
        self.session_id = Some(session_id);
        self
    }

    /// Sets `root_session_id` on this trace context.
    #[must_use]
    pub fn with_root_session_id(mut self, root_session_id: SessionId) -> Self {
        self.root_session_id = Some(root_session_id);
        self
    }

    /// Sets `run_id` on this trace context.
    #[must_use]
    pub fn with_run_id(mut self, run_id: RunId) -> Self {
        self.run_id = Some(run_id);
        self
    }

    /// Sets `parent_run_id` on this trace context.
    #[must_use]
    pub fn with_parent_run_id(mut self, parent_run_id: ParentRunId) -> Self {
        self.parent_run_id = Some(parent_run_id);
        self
    }

    /// Sets `step_index` on this trace context.
    #[must_use]
    pub fn with_step_index(mut self, step_index: StepIndex) -> Self {
        self.step_index = Some(step_index);
        self
    }

    /// Returns `root_session_id`, falling back to `session_id` if unset.
    #[must_use]
    pub fn effective_root_session_id(&self) -> Option<&SessionId> {
        self.root_session_id.as_ref().or(self.session_id.as_ref())
    }
}

/// Transport-level metadata attached to every message traversing the `Bus`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageMeta {
    /// Unique identifier of this message instance.
    pub message_id: MessageId,
    /// Optional identifier of the originating command message when this is a reply.
    pub correlation_id: Option<MessageId>,
    /// Session and run tracing context.
    pub trace: TraceContext,
    /// Timestamp recorded when constructing or dispatching the envelope.
    pub timestamp: Timestamp,
}

impl MessageMeta {
    /// Creates new [`MessageMeta`] with a freshly allocated [`MessageId`] and current timestamp.
    #[must_use]
    pub fn new(trace: TraceContext) -> Self {
        Self {
            message_id: MessageId::next(),
            correlation_id: None,
            trace,
            timestamp: SystemTime::now(),
        }
    }

    /// Attaches a correlation identifier linking a reply to its originating request.
    #[must_use]
    pub fn with_correlation_id(mut self, correlation_id: MessageId) -> Self {
        self.correlation_id = Some(correlation_id);
        self
    }
}

/// Unified typed envelope wrapping every `Command`, `Reply`, `Event`, and control message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope<T> {
    /// Message metadata and tracing context.
    pub meta: MessageMeta,
    /// Strongly-typed message payload.
    pub payload: T,
}

impl<T> Envelope<T> {
    /// Wraps `payload` in an [`Envelope`] with the given [`TraceContext`].
    #[must_use]
    pub fn new(trace: TraceContext, payload: T) -> Self {
        Self {
            meta: MessageMeta::new(trace),
            payload,
        }
    }

    /// Wraps `payload` in an [`Envelope`] using explicit [`MessageMeta`].
    #[must_use]
    pub const fn with_meta(meta: MessageMeta, payload: T) -> Self {
        Self { meta, payload }
    }

    /// Maps the payload while preserving `meta`.
    #[must_use]
    pub fn map<U>(self, transform: impl FnOnce(T) -> U) -> Envelope<U> {
        Envelope {
            meta: self.meta,
            payload: transform(self.payload),
        }
    }
}
