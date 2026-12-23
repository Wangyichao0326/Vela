//! Inspect saved Core E2E batch reports directly in the terminal.

use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use core_e2e::{
    ReadError, ReportReader, TerminalReportOptions, render_batch_list, render_batch_report,
};

const USAGE: &str = "Usage: core-e2e-view [--reports-dir PATH] [--list] [--batch ID] [--case ID] [--streams] [--timeline] [--all]";

enum Action {
    Help,
    List,
    Report(TerminalReportOptions),
}

struct Options {
    reports_dir: PathBuf,
    batch_id: Option<String>,
    action: Action,
}

impl Options {
    fn parse(args: impl IntoIterator<Item = OsString>) -> io::Result<Self> {
        let mut args = args.into_iter();
        let mut reports_dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/core-e2e-runs");
        let mut batch_id = None;
        let mut list = false;
        let mut report = TerminalReportOptions {
            max_message_rows: Some(20),
            ..TerminalReportOptions::default()
        };

        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("-h" | "--help") => {
                    return Ok(Self {
                        reports_dir,
                        batch_id: None,
                        action: Action::Help,
                    });
                }
                Some("--list") => list = true,
                Some("--streams") => report.show_streams = true,
                Some("--timeline") => {
                    report.show_timeline = true;
                    report.max_message_rows = None;
                }
                Some("--all") => {
                    report.show_streams = true;
                    report.show_timeline = true;
                    report.max_message_rows = None;
                }
                Some("--reports-dir") => {
                    reports_dir = next_path(&mut args, "--reports-dir")?.into();
                }
                Some("--batch") => batch_id = Some(next_string(&mut args, "--batch")?),
                Some("--case") => report.case_id = Some(next_string(&mut args, "--case")?),
                _ => return Err(invalid(format!("unknown argument {}", arg.display()))),
            }
        }

        let action = if list {
            Action::List
        } else {
            Action::Report(report)
        };
        Ok(Self {
            reports_dir,
            batch_id,
            action,
        })
    }
}

fn next_path(args: &mut impl Iterator<Item = OsString>, flag: &str) -> io::Result<OsString> {
    args.next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid(format!("{flag} requires a value")))
}

fn next_string(args: &mut impl Iterator<Item = OsString>, flag: &str) -> io::Result<String> {
    next_path(args, flag)?
        .into_string()
        .map_err(|_| invalid(format!("{flag} value must be valid UTF-8")))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn main() -> ExitCode {
    match run(env::args_os().skip(1), &mut io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "core-e2e-view: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(
    args: impl IntoIterator<Item = OsString>,
    out: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let options = Options::parse(args)?;
    let reader = ReportReader::new(&options.reports_dir);
    match options.action {
        Action::Help => {
            writeln!(out, "{USAGE}")?;
            Ok(())
        }
        Action::List => {
            let batches = reader.batches()?;
            render_batch_list(&batches, out)?;
            Ok(())
        }
        Action::Report(report) => {
            let batches = reader.batches()?;
            let summary = if let Some(id) = options.batch_id {
                batches
                    .into_iter()
                    .find(|batch| batch.batch_id == id)
                    .ok_or(ReadError::BatchNotFound(id))?
            } else if let Some(batch) = batches.into_iter().next() {
                batch
            } else {
                writeln!(
                    out,
                    "No batches found in {}.",
                    options.reports_dir.display()
                )?;
                return Ok(());
            };
            let events = reader.events(&summary.batch_id, 0, None)?;
            render_batch_report(&summary, &events, &report, out)?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::*;

    type TestResult = Result<(), Box<dyn Error>>;

    #[test]
    fn renders_latest_batch_and_lists_batches_in_terminal() -> TestResult {
        let root = tempfile::tempdir()?;
        let batch = root.path().join("sample");
        fs::create_dir(&batch)?;
        fs::write(
            batch.join("batch.json"),
            json!({
                "batch_id": "sample",
                "test_args": ["--ignored"],
                "started_unix_ms": 10,
                "timeout_secs": 30
            })
            .to_string(),
        )?;
        let mut journal = fs::File::create(batch.join("events.jsonl"))?;
        writeln!(
            journal,
            "{}",
            json!({
                "batch_id": "sample",
                "case_id": "case-a",
                "seq": 1,
                "elapsed_ms": 5,
                "kind": "case_started",
                "data": {
                    "suite_id": "suite",
                    "title": "Sample Case",
                    "tags": [],
                    "timeout_ms": 1000
                }
            })
        )?;
        writeln!(
            journal,
            "{}",
            json!({
                "batch_id": "sample",
                "case_id": "case-a",
                "seq": 2,
                "elapsed_ms": 10,
                "kind": "case_finished",
                "data": {
                    "status": "Passed",
                    "assertions": { "passed": 1, "failed": 0 },
                    "error": null,
                    "cleanup_errors": []
                }
            })
        )?;

        let mut list_out = Vec::new();
        run(
            ["--reports-dir".into(), root.path().into(), "--list".into()],
            &mut list_out,
        )?;
        assert!(String::from_utf8(list_out)?.contains("sample"));

        let mut report_out = Vec::new();
        run(
            ["--reports-dir".into(), root.path().into(), "--all".into()],
            &mut report_out,
        )?;
        let report_text = String::from_utf8(report_out)?;
        assert!(report_text.contains("[PASS] Sample Case (case-a)"));
        assert!(report_text.contains("#1 +5ms case_started: Sample Case"));
        Ok(())
    }

    #[test]
    fn rejects_unknown_flags_and_missing_values() {
        assert!(Options::parse(["--port".into(), "8787".into()]).is_err());
        assert!(Options::parse(["--batch".into()]).is_err());
    }
}
