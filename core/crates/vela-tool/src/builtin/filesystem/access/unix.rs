//! All child lookups and publication stay relative to pinned directories.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::{self, AtFlags, Dir, Mode, OFlags, RenameFlags};
use rustix::io::Errno;

use super::{Fault, FileStamp, Node, Result};

pub(super) struct Handle {
    pub file: File,
}

fn fault(err: Errno) -> Fault {
    match err {
        Errno::NOENT => Fault::Missing,
        Errno::LOOP | Errno::XDEV => Fault::Filtered,
        _ => Fault::Unavailable,
    }
}

#[cfg(target_os = "linux")]
impl Handle {
    pub fn root(path: &Path) -> Result<Self> {
        let fd = fs::openat2(
            fs::CWD,
            path,
            OFlags::PATH | OFlags::CLOEXEC | OFlags::DIRECTORY,
            Mode::empty(),
            fs::ResolveFlags::NO_SYMLINKS,
        )
        .map_err(|_| Fault::Stale)?;
        Ok(Self { file: fd.into() })
    }

    pub fn resolve(&self, _: &Path, tail: &Path) -> Result<Self> {
        use fs::ResolveFlags;
        let tail = if tail.as_os_str().is_empty() {
            Path::new(".")
        } else {
            tail
        };
        let fd = fs::openat2(
            &self.file,
            tail,
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )
        .map_err(fault)?;
        Ok(Self { file: fd.into() })
    }

    fn descriptor(&self) -> String {
        use std::os::fd::AsRawFd;
        format!("/proc/self/fd/{}", self.file.as_raw_fd())
    }

    pub fn bound_to(&self, path: &Path, _: &FileStamp) -> bool {
        std::fs::read_link(self.descriptor()).is_ok_and(|name| name == path)
    }

    pub fn open(&self, _: &Path) -> Result<File> {
        File::open(self.descriptor()).map_err(|_| Fault::Unavailable)
    }
}

#[cfg(target_os = "macos")]
impl Handle {
    pub fn root(path: &Path) -> Result<Self> {
        let fd = fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW_ANY,
            Mode::empty(),
        )
        .map_err(|_| Fault::Stale)?;
        Ok(Self { file: fd.into() })
    }

    pub fn resolve(&self, _: &Path, tail: &Path) -> Result<Self> {
        let mut file = self.open(Path::new("."))?;
        let device = file.metadata().map_err(|_| Fault::Stale)?.dev();
        for name in tail {
            let stat = fs::statat(&file, name, AtFlags::SYMLINK_NOFOLLOW).map_err(fault)?;
            if !matches!(
                fs::FileType::from_raw_mode(stat.st_mode),
                fs::FileType::RegularFile | fs::FileType::Directory
            ) {
                return Err(Fault::Filtered);
            }
            // NOFOLLOW applies to every component. NONBLOCK also covers a concurrent FIFO swap.
            file = fs::openat(
                &file,
                name,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(fault)?
            .into();
            if file.metadata().map_err(|_| Fault::Stale)?.dev() != device {
                return Err(Fault::Filtered);
            }
        }
        Ok(Self { file })
    }

    pub fn bound_to(&self, path: &Path, expected: &FileStamp) -> bool {
        use std::os::unix::ffi::OsStrExt;
        fs::getpath(&self.file).is_ok_and(|p| p.as_bytes() == path.as_os_str().as_bytes())
            && FileStamp::at(path).is_ok_and(|named| named == *expected)
    }

    pub fn open(&self, _: &Path) -> Result<File> {
        self.file.try_clone().map_err(|_| Fault::Unavailable)
    }
}

impl Handle {
    pub fn mkdir(&self, _: &Path, name: &OsStr) -> Result<()> {
        match fs::mkdirat(&self.file, name, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => Ok(()),
            Err(_) => Err(Fault::Unavailable),
        }
    }
}

pub(super) fn entries(file: File, _: &Path) -> Result<impl Iterator<Item = Result<String>>> {
    let dir = Dir::read_from(file).map_err(|_| Fault::Unavailable)?;
    Ok(dir.filter_map(|entry| match entry {
        Ok(e) => match e.file_name().to_str() {
            Ok("." | "..") | Err(_) => None,
            Ok(s) => Some(Ok(s.to_owned())),
        },
        Err(_) => Some(Err(Fault::Unavailable)),
    }))
}

fn same_device(stat: &fs::Stat, expected: u64) -> bool {
    #[cfg(target_os = "linux")]
    return stat.st_dev == expected;
    #[cfg(target_os = "macos")]
    return u64::from(stat.st_dev.cast_unsigned()) == expected;
}

pub(super) struct Sibling {
    parent: File,
    name: String,
    pub file: File,
    published: bool,
}

impl Sibling {
    pub fn new(parent: &Node, name: String) -> io::Result<Self> {
        let parent = parent.handle.file.try_clone()?;
        let file = fs::openat(
            &parent,
            name.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )?
        .into();
        Ok(Self {
            parent,
            name,
            file,
            published: false,
        })
    }

    pub fn same_owner(&self, old: &Node) -> bool {
        self.file
            .metadata()
            .is_ok_and(|m| m.uid() == old.meta.uid() && m.gid() == old.meta.gid())
    }

    pub fn named(&self, stamp: &FileStamp) -> bool {
        fs::statat(&self.parent, self.name.as_str(), AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|st| {
            st.st_ino == stamp.identity[1]
                && same_device(&st, stamp.identity[0])
                && fs::FileType::from_raw_mode(st.st_mode) == fs::FileType::RegularFile
        })
    }

    pub fn publish(mut self, path: &Path, overwrite: bool) -> io::Result<()> {
        let target = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let name = self.name.as_str();
        if overwrite {
            fs::renameat(&self.parent, name, &self.parent, target)?;
        } else {
            fs::renameat_with(
                &self.parent,
                name,
                &self.parent,
                target,
                RenameFlags::NOREPLACE,
            )?;
        }
        self.published = true;
        Ok(())
    }
}

impl Drop for Sibling {
    fn drop(&mut self) {
        if !self.published && FileStamp::from_file(&self.file).is_ok_and(|s| self.named(&s)) {
            let _ = fs::unlinkat(&self.parent, self.name.as_str(), AtFlags::empty());
        }
    }
}
