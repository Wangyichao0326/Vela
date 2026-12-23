//! Assertions on files within the isolated workspace.

use std::io;
use std::path::{Component, Path, PathBuf};

use tokio::fs;
use tokio::time::timeout_at;

use super::assertions::Comparison;
use super::{ScenarioContext, ScenarioError};

impl ScenarioContext<'_> {
    /// Checks that a relative workspace file contains the expected bytes.
    ///
    /// # Errors
    ///
    /// Returns an assertion or a step error if the file is missing or cannot be read safely.
    pub async fn expect_file(
        &mut self,
        step_id: &str,
        path: impl AsRef<Path>,
        content: impl AsRef<[u8]>,
    ) -> Result<(), ScenarioError> {
        let path = path.as_ref();
        let deadline = self.step(step_id);
        let root = self.working_directory(step_id)?;
        let actual = timeout_at(deadline, read_file(root, path))
            .await
            .map_err(|error| ScenarioError::step(step_id, error))?
            .map_err(|error| ScenarioError::step(step_id, error))?;
        let expected = content.as_ref();
        let passed = actual.as_deref() == Some(expected);
        let summary = actual
            .as_ref()
            .map_or_else(|| "missing file".into(), |bytes| bytes_summary(bytes));
        self.record_assertion(
            step_id,
            &format!("file {}", path.display()),
            Comparison {
                actual: summary,
                expected: bytes_summary(expected),
                passed,
            },
        )
    }

    /// Checks that the given path does not exist within the isolated workspace.
    ///
    /// # Errors
    ///
    /// Returns an assertion error if the path exists, or a step error on invalid path or I/O.
    pub async fn expect_file_absent(
        &mut self,
        step_id: &str,
        path: impl AsRef<Path>,
    ) -> Result<(), ScenarioError> {
        let path = path.as_ref();
        let deadline = self.step(step_id);
        let root = self.working_directory(step_id)?;
        let exists = timeout_at(deadline, contained_path(root, path))
            .await
            .map_err(|error| ScenarioError::step(step_id, error))?
            .map_err(|error| ScenarioError::step(step_id, error))?
            .is_some();
        self.assert_that(
            step_id,
            &format!("path exists {}", path.display()),
            &exists,
            &false,
        )
    }
}

async fn read_file(root: &Path, path: &Path) -> io::Result<Option<Vec<u8>>> {
    let Some(path) = contained_path(root, path).await? else {
        return Ok(None);
    };
    fs::read(path).await.map(Some)
}

async fn contained_path(root: &Path, path: &Path) -> io::Result<Option<PathBuf>> {
    if path.as_os_str().is_empty()
        || !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a relative workspace path",
        ));
    }
    let mut full = root.to_owned();
    for part in path.components() {
        full.push(part.as_os_str());
        match fs::symlink_metadata(&full).await {
            Ok(metadata) if metadata.is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "symbolic link in workspace path",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    Ok(Some(full))
}

fn bytes_summary(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => format!("{text:?}"),
        Err(_) => format!("<{} non-UTF-8 bytes>", bytes.len()),
    }
}
