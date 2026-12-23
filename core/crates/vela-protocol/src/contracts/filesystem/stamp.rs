//! Immutable, handle-derived identity shared by Policy, execution and continuation pages.

use std::fs::File;
use std::io;
use std::path::Path;

/// Identity and change indicators for one file or directory. No open handles survive in pages.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct FileStamp {
    /// Device or volume serial number, then inode or file index.
    pub identity: [u64; 2],
    /// Unix change time or Windows creation and last-write times.
    pub times: [u64; 2],
    /// Reject multiply linked regular files.
    pub links: u64,
    size: u64,
    attributes: u32,
}

impl FileStamp {
    /// Take a preflight snapshot without following a final symlink.
    ///
    /// # Errors
    /// Returns an error if the entry or its identity is unavailable.
    pub fn at(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        return Ok(Self::unix(&std::fs::symlink_metadata(path)?));

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            };
            let file = File::options()
                .access_mode(FILE_READ_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)?;
            Self::from_file(&file)
        }
        #[cfg(not(any(unix, windows)))]
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Recheck the open object, independently of the directory entry naming it.
    ///
    /// # Errors
    /// Returns an error if the handle does not identify an ordinary filesystem entry.
    pub fn from_file(file: &File) -> io::Result<Self> {
        #[cfg(unix)]
        return Ok(Self::unix(&file.metadata()?));

        #[cfg(windows)]
        {
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
            let info = winapi_util::file::information(file)?;
            let attributes = u32::try_from(info.file_attributes()).map_err(io::Error::other)?;
            if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            Ok(Self {
                identity: [info.volume_serial_number(), info.file_index()],
                times: [
                    info.creation_time().unwrap_or(0),
                    info.last_write_time().unwrap_or(0),
                ],
                links: info.number_of_links(),
                size: info.file_size(),
                attributes,
            })
        }
        #[cfg(not(any(unix, windows)))]
        Err(io::ErrorKind::Unsupported.into())
    }

    #[cfg(unix)]
    fn unix(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            identity: [meta.dev(), meta.ino()],
            times: [
                meta.ctime().cast_unsigned(),
                meta.ctime_nsec().cast_unsigned(),
            ],
            links: meta.nlink(),
            size: meta.len(),
            attributes: meta.mode(),
        }
    }
}
