use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use serde_json::json;

use super::{ReadError, ReportReader};

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

fn event(id: &str, case: &str, seq: u64) -> String {
    json!({
        "batch_id": id, "case_id": case, "seq": seq, "elapsed_ms": seq,
        "kind": "phase_changed", "data": { "phase": "execute" }
    })
    .to_string()
}

fn append(path: &Path, text: &str) -> std::io::Result<()> {
    OpenOptions::new()
        .append(true)
        .open(path)?
        .write_all(text.as_bytes())
}

#[test]
fn incremental_read_ignores_partial_lines_across_case_filters() -> TestResult {
    let root = tempfile::tempdir()?;
    let batch = root.path().join("batch-1");
    fs::create_dir(&batch)?;
    let path = batch.join("events.jsonl");
    let second = event("batch-1", "second", 2);
    fs::write(&path, format!("{}\n{second}", event("batch-1", "first", 1)))?;
    let reader = ReportReader::new(root.path());
    assert_eq!(reader.batches()?[0].batch_id, "batch-1");
    let first = reader.events("batch-1", 0, None)?;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].seq, 1);
    assert_eq!(reader.events("batch-1", 1, Some("second"))?.len(), 0);
    append(&path, &format!("\n{}\n", event("batch-1", "first", 3)))?;
    let found = reader.events("batch-1", 1, Some("second"))?;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].seq, 2);
    assert_eq!(reader.events("batch-1", 2, None)?[0].seq, 3);
    Ok(())
}

#[test]
fn malformed_complete_line_fails_with_position_and_leaves_bytes_intact() -> TestResult {
    let archive = tempfile::tempdir()?;
    let first = event("batch-2", "first", 1);
    let path = archive.path().join("events.jsonl");
    let text = format!("{first}\n{{broken\n");
    fs::write(&path, &text)?;
    let reader = ReportReader::new(archive.path());
    assert_eq!(reader.batches()?[0].batch_id, "batch-2");
    assert!(matches!(reader.events("batch-2", 5, Some("other")),
        Err(ReadError::CorruptLine { line: 2, offset, .. })
            if offset == u64::try_from(first.len() + 1)?));
    assert_eq!(fs::read_to_string(&path)?, text);
    Ok(())
}

#[test]
fn rejects_duplicate_sequence_and_foreign_batch() -> TestResult {
    let root = tempfile::tempdir()?;
    let batch = root.path().join("expected");
    fs::create_dir(&batch)?;
    let path = batch.join("events.jsonl");
    let reader = ReportReader::new(root.path());
    for entry in [event("expected", "case", 1), event("foreign", "case", 2)] {
        fs::write(
            &path,
            format!("{}\n{entry}\n", event("expected", "case", 1)),
        )?;
        assert!(matches!(
            reader.events("expected", 0, None),
            Err(ReadError::CorruptLine { line: 2, .. })
        ));
    }
    assert!(matches!(
        reader.events("../expected", 0, None),
        Err(ReadError::InvalidBatchId)
    ));
    assert!(matches!(
        reader.events("absent", 0, None),
        Err(ReadError::BatchNotFound(_))
    ));
    Ok(())
}

#[test]
fn lists_pending_batches_and_reports_invalid_finish_metadata_independently() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("pending");
    let reader = ReportReader::new(&path);
    assert_eq!(reader.batches()?.len(), 0);
    fs::create_dir(&path)?;
    fs::write(
        path.join("batch.json"),
        json!({
            "batch_id": "canonical", "test_args": [], "started_unix_ms": 1, "timeout_secs": 5
        })
        .to_string(),
    )?;
    fs::write(path.join("batch_finished.json"), "{bad")?;
    let batches = reader.batches()?;
    assert_eq!(batches[0].batch_id, "canonical");
    assert!(batches[0].finished.is_none());
    assert_eq!(batches[0].metadata_errors.len(), 1);
    assert_eq!(reader.events("canonical", 0, None)?.len(), 0);
    Ok(())
}
