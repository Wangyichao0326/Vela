//! Track the open sibling and the name used to publish it until the final commit.

use std::io::{self, Write};
use std::path::Path;

use super::{FileStamp, Node, backend::Sibling};

pub(in crate::builtin::filesystem) struct Stage {
    temp: Sibling,
    stamp: FileStamp,
    original_permissions: Option<std::fs::Permissions>,
}

impl Stage {
    pub fn new(parent: &Node, bytes: &[u8], old: Option<&Node>) -> Result<Self, &'static str> {
        let name = format!(".vela-{}.tmp", uuid::Uuid::new_v4());
        let mut temp = Sibling::new(parent, name).map_err(|_| "stage_failed")?;
        #[cfg(unix)]
        if old.is_some_and(|old| !temp.same_owner(old)) {
            return Err("owner_mismatch");
        }
        temp.file.write_all(bytes).map_err(|_| "stage_failed")?;
        temp.file.sync_all().map_err(|_| "stage_failed")?;
        let stamp = FileStamp::from_file(&temp.file).map_err(|_| "stage_failed")?;
        Ok(Self {
            temp,
            stamp,
            original_permissions: old.map(|node| node.meta.permissions()),
        })
    }

    pub fn unchanged(&self) -> bool {
        self.stamp.links == 1
            && FileStamp::from_file(&self.temp.file).is_ok_and(|s| s == self.stamp)
            && self.temp.named(&self.stamp)
    }

    pub fn prepare_publish(&self) -> io::Result<()> {
        // Keep the sibling private through batch validation. Windows merges access
        // controls in ReplaceFile itself, after the exclusive staging handle closes.
        #[cfg(unix)]
        if let Some(permissions) = &self.original_permissions {
            self.temp.file.set_permissions(permissions.clone())?;
        }
        if !self.temp.named(&self.stamp) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    pub fn publish(self, path: &Path) -> io::Result<()> {
        self.temp.publish(path, self.original_permissions.is_some())
    }
}
