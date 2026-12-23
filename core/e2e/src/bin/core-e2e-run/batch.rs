//! Publish immutable batch metadata around the supervised process lifetime.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use core_e2e::{
    BatchEndReason, BatchFinished, BatchMetadata, ReportReader, TerminalReportOptions,
    render_batch_report,
};
use serde::Serialize;
use tempfile::{NamedTempFile, TempDir};
use uuid::Uuid;

use super::{Options, RunResult, process::ProcessResult};

pub(super) struct Batch {
    pub(super) id: String,
    pub(super) directory: PathBuf,
    pub(super) temp: TempDir,
}

impl Batch {
    pub(super) fn start(workspace: &Path, options: &Options) -> RunResult<Self> {
        let id = Uuid::new_v4().to_string();
        let root = workspace.join("target/core-e2e-runs");
        let directory = root.join(&id);
        let temp = tempfile::Builder::new()
            .prefix("vela-core-e2e-batch-")
            .tempdir()?;
        fs::create_dir_all(root)?;
        fs::create_dir(&directory)?;
        publish(
            &directory,
            "batch.json",
            &BatchMetadata {
                batch_id: id.clone(),
                test_args: options
                    .test_args
                    .iter()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect(),
                started_unix_ms: timestamp(),
                timeout_secs: options.timeout.as_secs(),
            },
        )?;
        Ok(Self {
            id,
            directory,
            temp,
        })
    }

    pub(super) fn finish(self, process: ProcessResult) -> RunResult<ExitCode> {
        let cleanup_error = cleanup_temp(self.temp, process.reaped);
        let record = BatchFinished {
            batch_id: self.id,
            reason: process.reason,
            exit_code: process.status.and_then(|status| status.code()),
            exit_status: process.status.map(|status| status.to_string()),
            process_error: process.error,
            cleanup_error,
            finished_unix_ms: timestamp(),
        };
        publish(&self.directory, "batch_finished.json", &record)?;
        report(&record);
        print_terminal_summary(&self.directory, &record.batch_id);
        Ok(exit_code(&record))
    }
}

fn print_terminal_summary(directory: &Path, batch_id: &str) {
    let reader = ReportReader::new(directory);
    let summary = match reader.batches() {
        Ok(batches) => batches.into_iter().find(|batch| batch.batch_id == batch_id),
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "core-e2e-run: {error}");
            return;
        }
    };
    let Some(summary) = summary else {
        return;
    };
    let events = match reader.events(batch_id, 0, None) {
        Ok(events) => events,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "core-e2e-run: {error}");
            return;
        }
    };
    let options = TerminalReportOptions {
        max_message_rows: Some(20),
        ..TerminalReportOptions::default()
    };
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout);
    let _ = render_batch_report(&summary, &events, &options, &mut stdout);
}

fn publish(directory: &Path, name: &str, record: &impl Serialize) -> RunResult<()> {
    let mut temporary = NamedTempFile::new_in(directory)?;
    serde_json::to_writer_pretty(&mut temporary, record)?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    temporary.persist_noclobber(directory.join(name))?;
    Ok(())
}

fn cleanup_temp(temp: TempDir, reaped: bool) -> Option<String> {
    if reaped {
        return temp.close().err().map(|error| error.to_string());
    }
    Some(format!(
        "test process may still be active, retained {}",
        temp.keep().display()
    ))
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or_default()
}

fn report(record: &BatchFinished) {
    let mut output = io::stderr().lock();
    if record.reason == BatchEndReason::HardTimeout {
        let _ = writeln!(
            output,
            "core-e2e-run: batch {} reached its hard timeout",
            record.batch_id
        );
    }
    for detail in [&record.process_error, &record.cleanup_error]
        .into_iter()
        .flatten()
    {
        let _ = writeln!(output, "core-e2e-run: {detail}");
    }
}

fn exit_code(record: &BatchFinished) -> ExitCode {
    if record.reason == BatchEndReason::HardTimeout {
        return ExitCode::from(124);
    }
    if record.reason != BatchEndReason::ProcessExit
        || record.process_error.is_some()
        || record.cleanup_error.is_some()
    {
        return ExitCode::FAILURE;
    }
    ExitCode::from(
        record
            .exit_code
            .and_then(|code| u8::try_from(code).ok())
            .unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_metadata_is_complete_and_preserves_previous_records() -> RunResult<()> {
        let directory = tempfile::tempdir()?;
        let record = BatchMetadata {
            batch_id: "batch".into(),
            test_args: vec!["--ignored".into()],
            started_unix_ms: 9,
            timeout_secs: 30,
        };
        publish(directory.path(), "batch.json", &record)?;
        assert!(publish(directory.path(), "batch.json", &record).is_err());
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        let bytes = fs::read(directory.path().join("batch.json"))?;
        assert!(bytes.ends_with(b"\n"));
        assert_eq!(
            serde_json::from_slice::<BatchMetadata>(&bytes)?.batch_id,
            "batch"
        );
        Ok(())
    }
}
