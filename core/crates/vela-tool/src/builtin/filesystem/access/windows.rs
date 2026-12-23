//! Keep every directory in the lookup open without delete sharing. Reject reparse
//! points at each component and verify the file ID again when using a named entry.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use super::{Fault, FileStamp, Node, Result};

#[derive(Clone)]
pub(super) struct Handle {
    pub file: Arc<File>,
    ancestors: Vec<Arc<File>>,
}

impl From<io::Error> for Fault {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::Missing,
            _ => Self::Unavailable,
        }
    }
}

impl Handle {
    pub fn root(path: &Path) -> Result<Self> {
        let mut ancestors = Vec::new();
        let mut parts: Vec<_> = path.ancestors().skip(1).filter(|p| p.has_root()).collect();
        parts.reverse();
        for dir in parts {
            ancestors.push(Self::pin(dir, true)?);
        }
        Ok(Self {
            file: Self::pin(path, true)?,
            ancestors,
        })
    }

    fn pin(path: &Path, directory: bool) -> Result<Arc<File>> {
        let mut options = File::options();
        options
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
        if directory {
            // Renaming a child needs write sharing on its parent. Never share DELETE.
            options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
        }
        let file = options.open(path)?;
        let meta = file.metadata()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || meta.is_dir() != directory
        {
            return Err(Fault::Filtered);
        }
        Ok(Arc::new(file))
    }

    pub fn resolve(&self, base: &Path, tail: &Path) -> Result<Self> {
        let mut current = self.clone();
        let mut path = base.to_owned();
        for name in tail {
            if name
                .to_str()
                .is_none_or(super::super::compile::invalid_windows_name)
            {
                return Err(Fault::Filtered);
            }
            path.push(name);
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(Fault::Filtered);
            }
            let file = Self::pin(&path, meta.is_dir())?;
            if fs::canonicalize(&path)? != path {
                return Err(Fault::Filtered);
            }
            current.ancestors.push(current.file);
            current.file = file;
        }
        Ok(current)
    }

    pub fn bound_to(&self, path: &Path, expected: &FileStamp) -> bool {
        FileStamp::at(path).is_ok_and(|stamp| stamp == *expected)
            && self.ancestors.iter().all(|dir| {
                dir.metadata()
                    .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
            })
    }

    pub fn mkdir(&self, base: &Path, name: &OsStr) -> Result<()> {
        let stamp = FileStamp::from_file(&self.file).map_err(|_| Fault::Stale)?;
        if !self.bound_to(base, &stamp) {
            return Err(Fault::Stale);
        }
        match fs::create_dir(base.join(name)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn open(&self, _: &Path) -> Result<File> {
        self.file.try_clone().map_err(Into::into)
    }
}

pub(super) fn entries(_file: File, path: &Path) -> Result<impl Iterator<Item = Result<String>>> {
    let entries = fs::read_dir(path)?;
    Ok(entries.filter_map(|entry| match entry {
        Ok(e) => e.file_name().into_string().ok().map(Ok),
        Err(e) => Some(Err(e.into())),
    }))
}

pub(super) struct Sibling {
    pub file: File,
    cleanup: Cleanup,
}

struct Cleanup {
    path: PathBuf,
    identity: [u64; 2],
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if FileStamp::at(&self.path).is_ok_and(|s| s.identity == self.identity) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Sibling {
    pub fn new(parent: &Node, name: String) -> io::Result<Self> {
        let path = parent.path.join(name);
        let file = File::options()
            .create_new(true)
            .write(true)
            .read(true)
            // Withhold content access until publication. Identity queries need attributes only.
            .share_mode(0)
            .open(&path)?;
        let identity = match FileStamp::from_file(&file) {
            Ok(stamp) => stamp.identity,
            Err(error) => {
                drop(file);
                let _ = fs::remove_file(&path);
                return Err(error);
            }
        };
        Ok(Self {
            file,
            cleanup: Cleanup { path, identity },
        })
    }

    pub fn named(&self, stamp: &FileStamp) -> bool {
        FileStamp::at(&self.cleanup.path).is_ok_and(|s| s == *stamp)
    }

    pub fn publish(self, target: &Path, overwrite: bool) -> io::Result<()> {
        let target = target.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        let source = self
            .cleanup
            .path
            .to_str()
            .ok_or(io::ErrorKind::InvalidInput)?;
        // ReplaceFile merges the target DACL and attributes. Never ignore merge errors or
        // fall back to unconditional replacement. MoveFile fails if a new target now exists.
        drop(self.file);
        if overwrite {
            winsafe::ReplaceFile(target, source, None, winsafe::co::REPLACEFILE::default())
        } else {
            winsafe::MoveFile(source, target)
        }
        .map_err(io::Error::other)
    }
}
