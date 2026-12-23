//! Run, observe, and stop the local model mock.

mod io;
mod ledger;
mod server;
mod stream;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use thiserror::Error;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::{JoinError, JoinHandle};
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use super::{ModelExchange, ModelResponse};
use crate::{CaseDefinitionError, CaseReporter};

pub use ledger::{ModelCall, ModelMatch, ModelStreamEnd, ModelVerification};

/// The model mock could not start, observe a request, or shut down.
#[derive(Debug, Error)]
pub enum ModelMockError {
    /// The case's model script was invalid.
    #[error(transparent)]
    Definition(#[from] CaseDefinitionError),
    /// The loopback listener could not be started.
    #[error("cannot open model mock listener: {0}")]
    Listen(#[source] std::io::Error),
    /// The named gate was not declared by the script.
    #[error("unknown model response gate {0:?}")]
    UnknownGate(String),
    /// The required model activity was not observed by the deadline.
    #[error("timed out waiting for {activity} at model step {step_id:?}")]
    WaitTimeout {
        /// Script entry the caller was waiting on.
        step_id: String,
        /// Expected activity.
        activity: &'static str,
    },
    /// The service stopped before the required model activity was observed.
    #[error("model mock stopped while waiting for {activity} at step {step_id:?}")]
    Stopped {
        /// Script entry the caller was waiting on.
        step_id: String,
        /// Expected activity.
        activity: &'static str,
    },
    /// A stream ended with a reason other than peer closure.
    #[error("model step {step_id:?} ended with {end:?} before peer close")]
    UnexpectedStreamEnd {
        /// Script entry that served the response.
        step_id: String,
        /// End actually observed.
        end: ModelStreamEnd,
    },
    /// The server task could not be joined.
    #[error("cannot join model mock: {0}")]
    Join(#[source] JoinError),
}

type Gates = Arc<HashMap<String, CancellationToken>>;

/// One isolated HTTP server, script queue, and request ledger.
#[must_use]
pub struct ModelMock {
    addr: SocketAddr,
    ledger: watch::Receiver<ledger::Ledger>,
    gates: Gates,
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl fmt::Debug for ModelMock {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModelMock")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

impl ModelMock {
    /// Starts a local provider with expectations in the supplied order.
    ///
    /// An empty script accepts zero model calls. Additional calls are recorded as failures.
    ///
    /// # Errors
    ///
    /// Returns a definition error or a failure to open the loopback listener.
    pub async fn start(
        exchanges: impl IntoIterator<Item = ModelExchange>,
        reports: CaseReporter,
    ) -> Result<Self, ModelMockError> {
        let exchanges: Vec<_> = exchanges.into_iter().collect();
        let gates = Arc::new(validate(&exchanges)?);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(ModelMockError::Listen)?;
        let addr = listener.local_addr().map_err(ModelMockError::Listen)?;
        let ledger = ledger::Ledger::shared(exchanges, reports);
        let reader = ledger.subscribe();
        let stop = CancellationToken::new();
        let task = tokio::spawn(server::run(listener, ledger, gates.clone(), stop.clone()));
        Ok(Self {
            addr,
            ledger: reader,
            gates,
            stop,
            task,
        })
    }

    /// Returns the HTTP base URL for the provider's configuration.
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    /// Releases the named case-local gate. Releasing it repeatedly is harmless.
    ///
    /// # Errors
    ///
    /// Returns an error if the script declared no such gate.
    pub fn release_gate(&self, gate_id: &str) -> Result<(), ModelMockError> {
        let gate = self
            .gates
            .get(gate_id)
            .ok_or_else(|| ModelMockError::UnknownGate(gate_id.into()))?;
        gate.cancel();
        Ok(())
    }

    /// Waits for the specified exchange to match its request.
    ///
    /// # Errors
    ///
    /// Returns an error if the deadline passes or the service stops before the match.
    pub async fn wait_for_model_call(
        &self,
        step_id: &str,
        deadline: Instant,
    ) -> Result<ModelCall, ModelMockError> {
        self.wait(step_id, "request match", deadline, |call| {
            Some(Ok(call.clone()))
        })
        .await
    }

    /// Waits for the HTTP response of the matching exchange to end.
    ///
    /// # Errors
    ///
    /// Returns an error if the deadline passes or the service stops before recording the end.
    pub async fn wait_for_stream_end(
        &self,
        step_id: &str,
        deadline: Instant,
    ) -> Result<ModelCall, ModelMockError> {
        self.wait(step_id, "stream end", deadline, |call| {
            call.stream_end.map(|_| Ok(call.clone()))
        })
        .await
    }

    /// Waits until the client closes the matched exchange's HTTP response.
    ///
    /// # Errors
    ///
    /// Returns an error on a different end reason, deadline, or early service stop.
    pub async fn wait_for_model_peer_close(
        &self,
        step_id: &str,
        deadline: Instant,
    ) -> Result<ModelCall, ModelMockError> {
        self.wait(step_id, "peer close", deadline, |call| {
            call.stream_end.map(|end| {
                if end == ModelStreamEnd::PeerClosed {
                    Ok(call.clone())
                } else {
                    Err(ModelMockError::UnexpectedStreamEnd {
                        step_id: step_id.into(),
                        end,
                    })
                }
            })
        })
        .await
    }

    /// Returns the current ledger, including missing expectations and service failures.
    #[must_use]
    pub fn verification(&self) -> ModelVerification {
        self.ledger.borrow().verify()
    }

    /// Stops accepting requests, joins active connections, and returns the final ledger.
    ///
    /// # Errors
    ///
    /// Returns an error if the server task cannot be joined.
    pub async fn shutdown(mut self) -> Result<ModelVerification, ModelMockError> {
        self.stop.cancel();
        (&mut self.task).await.map_err(ModelMockError::Join)?;
        Ok(self.verification())
    }

    async fn wait(
        &self,
        step_id: &str,
        activity: &'static str,
        deadline: Instant,
        result: impl Fn(&ModelCall) -> Option<Result<ModelCall, ModelMockError>>,
    ) -> Result<ModelCall, ModelMockError> {
        let mut receiver = self.ledger.clone();
        loop {
            {
                let ledger = receiver.borrow_and_update();
                if let Some(result) = ledger.matched(step_id).and_then(&result) {
                    return result;
                }
                if ledger.closed {
                    break;
                }
            }
            if Instant::now() >= deadline {
                return Err(ModelMockError::WaitTimeout {
                    step_id: step_id.into(),
                    activity,
                });
            }
            match timeout_at(deadline, receiver.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => break,
                Err(_) => {
                    return Err(ModelMockError::WaitTimeout {
                        step_id: step_id.into(),
                        activity,
                    });
                }
            }
        }
        Err(ModelMockError::Stopped {
            step_id: step_id.into(),
            activity,
        })
    }
}

impl Drop for ModelMock {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

fn validate(
    exchanges: &[ModelExchange],
) -> Result<HashMap<String, CancellationToken>, CaseDefinitionError> {
    validate_model_script(exchanges)?;
    let mut gates = HashMap::new();
    for exchange in exchanges {
        if let ModelResponse::PausedStream { gate_id, .. } = &exchange.response {
            gates
                .entry(gate_id.clone())
                .or_insert_with(CancellationToken::new);
        }
    }
    Ok(gates)
}

pub(crate) fn validate_model_script(
    exchanges: &[ModelExchange],
) -> Result<(), CaseDefinitionError> {
    let mut ids = HashSet::new();
    for exchange in exchanges {
        exchange.validate()?;
        if !ids.insert(&exchange.step_id) {
            return Err(CaseDefinitionError {
                location: format!("model script step {:?}", exchange.step_id),
                message: "duplicate step id".into(),
            });
        }
    }
    Ok(())
}
