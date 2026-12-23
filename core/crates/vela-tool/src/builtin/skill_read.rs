//! Read one approved skill page. The model never supplies this request.
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use vela_protocol::SystemError;
use vela_protocol::contracts::skill::{ReadSkillPage, SkillPage};

use crate::config::ToolLimits;

const MAX_BYTES: usize = 128 * 1024;

#[cfg(target_os = "linux")]
fn open(path: &Path) -> std::io::Result<File> {
    use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
    Ok(openat2(
        CWD,
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?
    .into())
}

#[cfg(not(target_os = "linux"))]
fn open(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

pub(crate) fn read(req: &ReadSkillPage, limits: ToolLimits) -> Result<SkillPage, SystemError> {
    let path = &req.skill.path;
    let error =
        |reason: &str| SystemError::SkillActivation(format!("${}: {reason}", req.skill.name));
    let unavailable = |_| error("skill file unavailable");
    if !path.is_absolute()
        || path.file_name() != Some(std::ffi::OsStr::new("SKILL.md"))
        || req.start == 0
        || std::fs::canonicalize(path).as_ref().ok() != Some(path)
    {
        return Err(error("invalid skill path"));
    }
    let file = open(path).map_err(unavailable)?;
    let meta = file.metadata().map_err(unavailable)?;
    if !meta.is_file() {
        return Err(error("invalid skill file"));
    }
    if meta.len() > MAX_BYTES as u64 {
        return Err(error("combined instructions exceed 128 KiB"));
    }
    // Bound rescanning even when the file grows after the metadata check.
    let mut reader = BufReader::new(file.take(MAX_BYTES as u64 + 1));
    let mut text = String::new();
    let mut line = String::new();
    for n in 1.. {
        if req.cancellation.is_cancelled() {
            return Err(error("cancelled"));
        }
        line.clear();
        if reader.read_line(&mut line).map_err(unavailable)? == 0 {
            if n < req.start || reader.get_ref().limit() == 0 {
                return Err(error("skill changed while reading"));
            }
            break;
        }
        if n < req.start {
            continue;
        }
        if line.contains('\0') {
            return Err(error("non-text skill file"));
        }
        if n - req.start >= limits.read_max_lines || text.len() + line.len() > limits.read_max_bytes
        {
            if text.is_empty() {
                return Err(error("skill line exceeds page limit"));
            }
            return Ok(SkillPage {
                text,
                next_start: Some(n),
            });
        }
        text.push_str(&line);
    }
    Ok(SkillPage {
        text,
        next_start: None,
    })
}
