//! Read-only discovery and incremental queries for batch journals.

mod journal;

#[cfg(test)]
mod tests;

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

use crate::{BatchEvent, BatchFinished, BatchMetadata};

const START: &str = "batch.json";
const FINISH: &str = "batch_finished.json";
const EVENTS: &str = "events.jsonl";

/// Metadata-file snapshot for a discovered batch.
#[derive(Debug, Serialize)]
pub struct BatchSummary {
    /// Identifier used for event queries.
    pub batch_id: String,
    /// Start metadata, if available.
    pub started: Option<BatchMetadata>,
    /// Finish metadata, if available.
    pub finished: Option<BatchFinished>,
    /// Problems reading optional metadata files.
    pub metadata_errors: Vec<String>,
}

/// Error while opening or replaying a batch journal.
#[derive(Debug, Error)]
pub enum ReadError {
    /// A requested batch does not exist in the report root.
    #[error("batch {0:?} not found")]
    BatchNotFound(String),
    /// A requested batch ID is not supported.
    #[error("invalid batch id")]
    InvalidBatchId,
    /// A report path could not be opened or read.
    #[error("cannot read {}: {source}", .path.display())]
    Io {
        /// Path at which the read failed.
        path: PathBuf,
        /// Underlying read error.
        #[source]
        source: io::Error,
    },
    /// A complete line was invalid JSON or violated the journal contract.
    #[error("invalid journal line {line} (byte {offset}): {message}")]
    CorruptLine {
        /// One-based line number.
        line: u64,
        /// Zero-based byte offset at the beginning of the line.
        offset: u64,
        /// Explanation of the corruption.
        message: String,
    },
}

/// Source of journals under a directory or in a single archived batch.
#[derive(Debug, Clone)]
pub struct ReportReader {
    root: PathBuf,
}

impl ReportReader {
    /// Creates a reader for a report root or single archived batch directory.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Lists reports, with the newest known start time first.
    ///
    /// # Errors
    ///
    /// Returns an error when the report root cannot be read.
    pub fn batches(&self) -> Result<Vec<BatchSummary>, ReadError> {
        let Some(root) = self.root()? else {
            return Ok(Vec::new());
        };
        if is_batch(&root) {
            return Ok(archive_summary(&root).into_iter().collect());
        }
        let mut batches = Vec::new();
        for entry in fs::read_dir(&root).map_err(|source| io_error(&root, source))? {
            let entry = entry.map_err(|source| io_error(&root, source))?;
            let name = entry.file_name();
            let Some(id) = name.to_str().filter(|id| valid_id(id)) else {
                continue;
            };
            if let Some(path) = child_batch(&root, id)? {
                batches.push(summary(&path, id.to_owned()));
            }
        }
        batches.sort_by(|left, right| {
            let time =
                |batch: &BatchSummary| batch.started.as_ref().map(|start| start.started_unix_ms);
            time(right)
                .cmp(&time(left))
                .then_with(|| left.batch_id.cmp(&right.batch_id))
        });
        Ok(batches)
    }

    /// Reads only complete events after a batch sequence cursor.
    ///
    /// The optional case filter selects a subset of the ordered journal.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid batch, a read failure, or a complete corrupt line.
    pub fn events(
        &self,
        batch_id: &str,
        after_seq: u64,
        case_id: Option<&str>,
    ) -> Result<Vec<BatchEvent>, ReadError> {
        if !valid_id(batch_id) {
            return Err(ReadError::InvalidBatchId);
        }
        let directory = self.find(batch_id)?;
        if let Some(file) = open_report(&directory, EVENTS)? {
            journal::events(
                io::BufReader::new(file),
                &directory.join(EVENTS),
                batch_id,
                after_seq,
                case_id,
            )
        } else {
            // The launcher publishes metadata before the test process creates the journal.
            Ok(Vec::new())
        }
    }

    fn root(&self) -> Result<Option<PathBuf>, ReadError> {
        match self.root.canonicalize() {
            Ok(root) if root.is_dir() => Ok(Some(root)),
            Ok(root) => Err(io_error(
                &root,
                io::Error::other("expected a report directory"),
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error(&self.root, error)),
        }
    }

    fn find(&self, id: &str) -> Result<PathBuf, ReadError> {
        let Some(root) = self.root()? else {
            return Err(ReadError::BatchNotFound(id.into()));
        };
        if is_batch(&root) {
            if archive_summary(&root).is_some_and(|batch| batch.batch_id == id) {
                return Ok(root);
            }
            return Err(ReadError::BatchNotFound(id.into()));
        }
        child_batch(&root, id)?.ok_or_else(|| ReadError::BatchNotFound(id.into()))
    }
}

fn child_batch(root: &Path, id: &str) -> Result<Option<PathBuf>, ReadError> {
    let path = root.join(id);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            let resolved = path
                .canonicalize()
                .map_err(|source| io_error(&path, source))?;
            Ok((resolved == path && is_batch(&path)).then_some(path))
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(&path, error)),
    }
}

fn is_batch(directory: &Path) -> bool {
    [START, FINISH, EVENTS].iter().any(|name| {
        fs::symlink_metadata(directory.join(name))
            .is_ok_and(|metadata| metadata.file_type().is_file())
    })
}

fn archive_summary(directory: &Path) -> Option<BatchSummary> {
    let mut batch = summary(directory, String::new());
    let id = batch
        .started
        .as_ref()
        .map(|start| start.batch_id.clone())
        .or_else(|| {
            batch
                .finished
                .as_ref()
                .map(|finish| finish.batch_id.clone())
        })
        .or_else(|| first_id(directory))
        .or_else(|| directory.file_name()?.to_str().map(str::to_owned))
        .filter(|id| valid_id(id))?;
    batch.batch_id = id;
    validate_metadata(&mut batch);
    Some(batch)
}

fn first_id(directory: &Path) -> Option<String> {
    let file = open_report(directory, EVENTS).ok()??;
    journal::first_id(io::BufReader::new(file))
}

fn summary(directory: &Path, batch_id: String) -> BatchSummary {
    let mut metadata_errors = Vec::new();
    let started = metadata(directory, START, &mut metadata_errors);
    let finished = metadata(directory, FINISH, &mut metadata_errors);
    let mut batch = BatchSummary {
        batch_id,
        started,
        finished,
        metadata_errors,
    };
    if !batch.batch_id.is_empty() {
        validate_metadata(&mut batch);
    }
    batch
}

fn validate_metadata(batch: &mut BatchSummary) {
    if batch
        .started
        .as_ref()
        .is_some_and(|start| start.batch_id != batch.batch_id)
    {
        batch
            .metadata_errors
            .push("batch.json has a different batch id".into());
        batch.started = None;
    }
    if batch
        .finished
        .as_ref()
        .is_some_and(|finish| finish.batch_id != batch.batch_id)
    {
        batch
            .metadata_errors
            .push("batch_finished.json has a different batch id".into());
        batch.finished = None;
    }
}

fn metadata<T: DeserializeOwned>(
    directory: &Path,
    name: &str,
    errors: &mut Vec<String>,
) -> Option<T> {
    match open_report(directory, name) {
        Ok(Some(file)) => match serde_json::from_reader(io::BufReader::new(file)) {
            Ok(value) => Some(value),
            Err(error) => {
                errors.push(format!("{name}: {error}"));
                None
            }
        },
        Ok(None) => None,
        Err(error) => {
            errors.push(error.to_string());
            None
        }
    }
}

fn open_report(directory: &Path, name: &str) -> Result<Option<File>, ReadError> {
    let path = directory.join(name);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_file() => {
            let resolved = path
                .canonicalize()
                .map_err(|source| io_error(&path, source))?;
            if resolved != path {
                return Err(io_error(
                    &path,
                    io::Error::other("expected a regular report file"),
                ));
            }
            File::open(&path)
                .map(Some)
                .map_err(|source| io_error(&path, source))
        }
        Ok(_) => Err(io_error(
            &path,
            io::Error::other("expected a regular report file"),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(&path, error)),
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn io_error(path: &Path, source: io::Error) -> ReadError {
    ReadError::Io {
        path: path.to_owned(),
        source,
    }
}
