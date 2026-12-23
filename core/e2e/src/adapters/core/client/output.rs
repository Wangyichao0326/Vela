//! Reconstruct text from the current attempt of each step of a run.

use std::collections::BTreeMap;

use tokio::time::Instant;
use vela_core::VelaEventKind;
use vela_core::prelude::RunId;
use vela_core::protocol::contracts::orchestrator::RunStartReply;

use super::{ClientError, ClientReply, EventCursor, EventFilter, EventMatch, TestClient};

/// Text collected for a run and the original terminal event.
#[derive(Debug, Clone)]
pub struct RunOutput {
    /// Text from the latest attempt of each step, in step order.
    pub text: String,
    /// The run's terminal event and the cursor after it.
    pub terminal: EventMatch,
}

impl TestClient {
    /// Collects the started run's output from its pre-dispatch cursor.
    ///
    /// A stream reset clears only the affected step. Finished, failed, and canceled
    /// runs all return their terminal event for the caller to files.
    ///
    /// # Errors
    ///
    /// Returns the event wait error if the connection closes or the deadline passes first.
    pub async fn collect_run_output(
        &self,
        started: &ClientReply<RunStartReply>,
        deadline: Instant,
    ) -> Result<RunOutput, ClientError> {
        self.collect_output_from(&started.reply.run_id, started.cursor, deadline)
            .await
    }

    pub(crate) async fn collect_output_from(
        &self,
        run_id: &RunId,
        start: EventCursor,
        deadline: Instant,
    ) -> Result<RunOutput, ClientError> {
        let filter = EventFilter {
            run_id: Some(run_id.clone()),
            ..EventFilter::default()
        };
        let mut cursor = start;
        let mut steps = BTreeMap::<_, String>::new();
        loop {
            let matched = self.wait_for_event(cursor, &filter, deadline).await?;
            cursor = matched.cursor;
            let step = matched.event.trace.step_index;
            match &matched.event.kind {
                VelaEventKind::ModelTextDelta(delta) => {
                    steps.entry(step).or_default().push_str(&delta.delta);
                }
                VelaEventKind::ModelStreamReset(_) => {
                    steps.remove(&step);
                }
                VelaEventKind::RunFinished(_)
                | VelaEventKind::RunFailed(_)
                | VelaEventKind::RunCancelled(_) => {
                    return Ok(RunOutput {
                        text: steps.into_values().collect(),
                        terminal: matched,
                    });
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(ClientError::EventTimeout(Box::new(
                    self.events.diagnostics(start, &filter, deadline),
                )));
            }
        }
    }
}
