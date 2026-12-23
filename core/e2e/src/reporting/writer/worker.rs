//! The single queue consumer and owner of the append-only output stream.

use std::io::Write;
use std::sync::Arc;

use tokio::sync::{mpsc, watch};

use super::{Acknowledgement, Command, Record, redact};
use crate::{BatchEvent, ReportError};

pub(super) fn write_batch(
    output: impl Write,
    batch_id: String,
    mut receiver: mpsc::Receiver<Command>,
    failure: watch::Sender<Option<ReportError>>,
) -> Result<(), ReportError> {
    let mut writer = Writer {
        output,
        batch_id,
        failure,
        last_seq: 0,
        last_elapsed_ms: 0,
    };
    while let Some(command) = receiver.blocking_recv() {
        match command {
            Command::Record(record) => writer.write_record(*record)?,
            Command::Flush(acknowledgement) => writer.flush(Some(acknowledgement))?,
            Command::Shutdown => receiver.close(),
        }
    }
    writer.flush(None)
}

struct Writer<W> {
    output: W,
    batch_id: String,
    failure: watch::Sender<Option<ReportError>>,
    last_seq: u64,
    last_elapsed_ms: u64,
}

impl<W: Write> Writer<W> {
    fn write_record(&mut self, record: Record) -> Result<(), ReportError> {
        let Some(seq) = self.last_seq.checked_add(1) else {
            return self.complete(record.acknowledgement, Err(ReportError::SequenceExhausted));
        };
        let event = BatchEvent {
            batch_id: self.batch_id.clone(),
            case_id: record.case.id.to_string(),
            seq,
            elapsed_ms: self.last_elapsed_ms.max(record.observed_us / 1_000),
            observed_us: Some(record.observed_us),
            event: record.data,
        };
        let mut line = match redact::encode(&event, &record.case.protected_values) {
            Ok(line) => line,
            Err(source) => {
                let error = ReportError::Encode {
                    case_id: record.case.id.clone(),
                    kind: event.kind(),
                    source: Arc::new(source),
                };
                record.case.note_failure(error.clone());
                reply(record.acknowledgement, Err(error));
                return Ok(());
            }
        };
        line.push(b'\n');
        let result = self.output.write_all(&line);
        if let Err(source) = result {
            return self.complete(
                record.acknowledgement,
                Err(ReportError::Write(Arc::new(source))),
            );
        }
        self.last_seq = seq;
        self.last_elapsed_ms = event.elapsed_ms;
        if record.acknowledgement.is_some() {
            self.flush(record.acknowledgement)?;
        }
        Ok(())
    }

    fn flush(&mut self, acknowledgement: Option<Acknowledgement>) -> Result<(), ReportError> {
        let result = self
            .output
            .flush()
            .map_err(|source| ReportError::Sync(Arc::new(source)));
        self.complete(acknowledgement, result)
    }

    fn complete(
        &self,
        acknowledgement: Option<Acknowledgement>,
        result: Result<(), ReportError>,
    ) -> Result<(), ReportError> {
        if let Err(error) = &result {
            self.failure.send_replace(Some(error.clone()));
        }
        if acknowledgement.is_some() {
            reply(acknowledgement, result.clone());
        }
        result
    }
}

fn reply(acknowledgement: Option<Acknowledgement>, result: Result<(), ReportError>) {
    if let Some(acknowledgement) = acknowledgement {
        let _ = acknowledgement.send(result);
    }
}
