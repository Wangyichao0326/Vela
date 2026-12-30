//! Stage sibling files, revalidate identities and record each rename in operation order.

use std::path::PathBuf;

use super::{CommitState, Prepared, Result, reason};
use crate::builtin::filesystem::access::{Access, Stage};
use crate::builtin::filesystem::limits::MAX_FILE_BYTES;

static COMMIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl Prepared<'_> {
    fn stage(&mut self, fs: &Access<'_>) -> Result<()> {
        let i = self.indices[0];
        if self.file.is_none() {
            fs.ensure_parent(&mut self.parent, &self.path)
                .map_err(|e| (i, reason(e)))?;
        }
        fs.revalidate(&self.parent, &self.path, self.file.as_ref())
            .map_err(|e| (i, reason(e)))?;
        self.temp = Some(
            Stage::new(&self.parent, self.body.as_bytes(), self.file.as_ref())
                .map_err(|reason| (i, reason))?,
        );
        self.new_version = fs.version_at(&self.version_path(), &self.body);
        self.body = String::new();
        Ok(())
    }

    /// Normalized target path a later `files read` resolves to, so the reported tag matches.
    fn version_path(&self) -> PathBuf {
        if let Some(file) = &self.file {
            return file.path.clone();
        }
        // `stage` resolved `parent` to the immediate directory, so joining the file name gives
        // the same normalized path a later read resolves.
        self.path
            .file_name()
            .map_or_else(|| self.path.clone(), |name| self.parent.path.join(name))
    }

    fn verify(&self, fs: &Access<'_>) -> Result<()> {
        let i = self.indices[0];
        let fail = |fault| (i, reason(fault));
        if let Some(file) = &self.file {
            let mut remaining = MAX_FILE_BYTES;
            let current = fs
                .text(file, &mut remaining, MAX_FILE_BYTES)
                .map_err(fail)?;
            let current_version = fs.version(file, &current);
            if let Some(sent_version) = self.sent_version
                && current_version != sent_version
            {
                return Err((i, "stale_version").into());
            }
        }
        let stale = (i, "stage_changed");
        if !self.temp.as_ref().is_some_and(Stage::unchanged) {
            return Err(stale.into());
        }
        fs.revalidate(&self.parent, &self.path, self.file.as_ref())
            .map_err(|e| fail(e).into())
    }

    fn mark(&self, states: &mut [CommitState], state: CommitState) {
        for &i in &self.indices {
            states[i] = state;
        }
    }
}

pub(super) fn commit(
    fs: &Access<'_>,
    files: &mut [Prepared<'_>],
    states: &mut [CommitState],
) -> Result<usize> {
    for file in files.iter_mut() {
        file.stage(fs)?;
    }
    let _guard = COMMIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Recheck the whole batch after staging, then each target just before its rename.
    for file in files.iter() {
        file.verify(fs)?;
    }
    for file in files.iter_mut() {
        let i = file.indices[0];
        file.verify(fs)?;
        // Pin and lock the original file across the last identity check and
        // rename. A concurrent Vela either sees a busy file or a stale identity.
        // Creation already uses a no-clobber publish.
        let _lock = if let Some(node) = &file.file {
            let handle = fs.open(node).map_err(|e| (i, reason(e)))?;
            handle
                .try_lock()
                .map_err(|_| (i, "edit_conflict: reload the file and retry"))?;
            fs.revalidate(&file.parent, &file.path, Some(node))
                .map_err(|e| (i, reason(e)))?;
            Some(handle)
        } else {
            None
        };
        let temp = file.temp.take().ok_or((i, "stage_failed"))?;
        temp.prepare_publish().map_err(|_| (i, "stage_failed"))?;
        fs.check().map_err(|e| (i, reason(e)))?;
        file.mark(states, CommitState::Unknown);
        temp.publish(&file.path).map_err(|_| (i, "rename_failed"))?;
        file.mark(states, CommitState::Committed);
    }
    Ok(files.len())
}
