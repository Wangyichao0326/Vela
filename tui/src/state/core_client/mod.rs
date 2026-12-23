//! Dual-channel bridge to `vela-core` (`VelaClient` stream + `VelaCore::request_async`).
//!
//! `commands` holds the blocking session and run control calls, and `background`
//! the probes that spawn work and stream results back through a channel.

mod background;
mod commands;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use thiserror::Error;
use vela_core::{VelaClient, VelaCore, VelaError, VelaInbound};
use vela_protocol::{ApprovalId, RunId, SessionId, SystemError};

use crate::state::effect::SessionCreatePurpose;
use crate::state::events::StateEvent;

/// Metadata retained for each in-flight `VelaClient` request to enable rollback on `VelaCallError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingCoreRequest {
    /// In-flight `create_session` / `create_session_with`.
    CreateSession {
        /// Purpose used to chain the first prompt or `!cmd` after `SessionCreated`.
        purpose: SessionCreatePurpose,
    },
    /// In-flight `load_session`.
    LoadSession {
        /// Session being loaded.
        session_id: SessionId,
    },
    /// In-flight `send_message` / `start_run_with`.
    StartRun {
        /// Target session identifier.
        session_id: SessionId,
        /// Optimistically inserted user message text.
        prompt_text: String,
    },
    /// In-flight `cancel_run`.
    CancelRun {
        /// Target session identifier.
        session_id: SessionId,
        /// Target run identifier.
        run_id: RunId,
    },
    /// In-flight permission mode change.
    SetPolicyMode,
    /// In-flight `submit_approval`.
    SubmitApproval {
        /// Target session identifier.
        session_id: SessionId,
        /// Target approval identifier.
        approval_id: ApprovalId,
    },
}

/// Error raised by `state::core_client` operations.
#[derive(Debug, Error)]
pub enum CoreClientError {
    /// Underlying `vela-core` transport or runtime failure.
    #[error("vela-core error: {0}")]
    Core(#[from] VelaError),
    /// Client stream is already closed.
    #[error("vela client is closed")]
    ClientClosed,
}

/// Correlation tracker mapping `request_id` -> [`PendingCoreRequest`].
#[derive(Debug, Default)]
pub struct CoreClientTracker {
    pending: HashMap<String, PendingCoreRequest>,
    next_seq: AtomicU64,
}

impl CoreClientTracker {
    /// Creates an empty [`CoreClientTracker`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocates a unique `request_id` string for an outbound request.
    pub fn alloc_request_id(&self) -> String {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
        format!("tui-req-{seq}")
    }

    /// Registers an outbound `request_id` and its rollback context.
    pub fn insert(&mut self, request_id: String, req: PendingCoreRequest) {
        self.pending.insert(request_id, req);
    }

    /// Removes and returns the correlation context when `VelaInbound::Response` arrives.
    pub fn take(&mut self, request_id: &str) -> Option<PendingCoreRequest> {
        self.pending.remove(request_id)
    }

    /// Translates a raw [`VelaInbound`] frame into a [`StateEvent`] with correlation context.
    pub fn map_inbound(&mut self, inbound: VelaInbound) -> StateEvent {
        match inbound {
            VelaInbound::Response {
                request_id,
                outcome,
            } => {
                let pending = self.take(&request_id);
                StateEvent::CoreResponse {
                    request_id,
                    pending,
                    outcome: Box::new(outcome),
                }
            }
            VelaInbound::Event(evt) => StateEvent::CoreEvent(Box::new(evt)),
        }
    }

    /// Returns the number of currently tracked in-flight requests.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// Returns `true` when no `VelaClient` requests are awaiting responses.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Runtime dual-channel bridge connecting `state` to [`VelaCore`] and [`VelaClient`].
#[derive(Debug)]
pub struct CoreClientBridge {
    pub(super) core: Arc<VelaCore>,
    pub(super) client: Option<VelaClient>,
    pub(super) tracker: CoreClientTracker,
    pub(super) probes: HashMap<u64, tokio_util::sync::CancellationToken>,
}

impl CoreClientBridge {
    /// Opens a [`VelaClient`] from `core` and initializes the bridge.
    ///
    /// # Errors
    ///
    /// Returns [`CoreClientError::Core`] if opening the gateway client fails.
    pub fn connect(core: Arc<VelaCore>) -> Result<Self, CoreClientError> {
        let client = core.open_client()?;
        Ok(Self {
            core,
            client: Some(client),
            tracker: CoreClientTracker::new(),
            probes: HashMap::new(),
        })
    }

    /// Returns `true` when the underlying [`VelaClient`] stream has been closed.
    #[must_use]
    pub const fn is_closed(&self) -> bool {
        self.client.is_none()
    }

    /// Awaits the next inbound frame from `VelaClient` and pairs responses with rollback metadata.
    pub async fn recv_event(&mut self) -> Option<StateEvent> {
        let client = self.client.as_mut()?;
        if let Some(inbound) = client.recv().await {
            Some(self.tracker.map_inbound(inbound))
        } else {
            self.client = None;
            None
        }
    }

    /// Explicitly closes the underlying [`VelaClient`] before `VelaCore::shutdown`.
    pub fn close(&mut self) {
        for (_, token) in self.probes.drain() {
            token.cancel();
        }
        if let Some(client) = self.client.take() {
            client.close();
        }
    }
}

fn probe_error(error: SystemError) -> String {
    let key = if let SystemError::ModelProviderError { message, .. } = error {
        let status = message
            .strip_prefix("upstream HTTP ")
            .map(|value| value.trim_start_matches("status "))
            .and_then(|value| value.split([':', ' ']).next());
        match status {
            Some("401" | "403") => "model-test-auth-error",
            Some("404") => "model-test-not-found",
            Some("429") => "model-test-rate-limit",
            Some("408") => "model-test-timeout",
            None if message.contains("timed out") || message.contains("timeout") => {
                "model-test-timeout"
            }
            _ => "model-test-request-error",
        }
    } else {
        "model-test-request-error"
    };
    key.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vela_core::{VelaCallError, VelaCallErrorCode};
    use vela_protocol::contracts::session::SessionMeta;

    #[test]
    fn tracker_correlates_response_with_pending_context_and_clears_entry() {
        let mut tracker = CoreClientTracker::new();
        let req_id = tracker.alloc_request_id();
        let Ok(session_id) = SessionId::new("sess-1") else {
            return;
        };
        tracker.insert(
            req_id.clone(),
            PendingCoreRequest::StartRun {
                session_id: session_id.clone(),
                prompt_text: "hello".to_owned(),
            },
        );
        assert_eq!(tracker.len(), 1);

        let event = tracker.map_inbound(VelaInbound::Response {
            request_id: req_id,
            outcome: Err(VelaCallError {
                code: VelaCallErrorCode::SessionBusy,
                message: "busy".to_owned(),
                retryable: false,
            }),
        });

        assert!(tracker.is_empty());
        assert!(matches!(
            event,
            StateEvent::CoreResponse {
                pending: Some(PendingCoreRequest::StartRun {
                    session_id: s,
                    prompt_text,
                }),
                outcome,
                ..
            } if s == session_id && prompt_text == "hello" && outcome.is_err()
        ));
        let _ = SessionMeta::clone;
    }
}
