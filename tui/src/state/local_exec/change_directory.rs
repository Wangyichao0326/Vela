//! Detects a standalone shell `cd` and captures the resulting directory.

use std::path::PathBuf;

use super::completion::read_word_with_escape;
use super::shell::Shell;

pub(super) fn capture_command(command: &str, shell: &Shell) -> Option<String> {
    let read_word = |text: &str| read_word_with_escape(text, shell.word_escape());
    let mut rest = command.trim();
    let (end, name) = read_word(rest);
    if name != "cd" && !(cfg!(windows) && name.eq_ignore_ascii_case("cd")) {
        return None;
    }
    rest = &rest[end..];
    let arguments = rest;
    loop {
        rest = rest.trim_start_matches([' ', '\t']);
        if rest.is_empty() || (!cfg!(windows) && rest.starts_with('#')) {
            break;
        }
        let (end, _) = read_word(rest);
        if end == 0 {
            return None;
        }
        rest = &rest[end..];
    }

    #[cfg(windows)]
    if matches!(shell, Shell::PowerShell(_)) {
        // Frame the UTF-8 provider path so cd output cannot be mistaken for the directory.
        return Some(format!(
            "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)\n\
             {command}\n\
             if (-not $?) {{ exit 1 }}\n\
             [Console]::Write([char]0)\n\
             [Console]::Write($PWD.ProviderPath)\n\
             [Console]::Write([char]0)"
        ));
    }
    if cfg!(windows) {
        // /D also changes the active drive when the destination is on another drive.
        let arguments = arguments.trim_start();
        let (_, first_arg) = read_word(arguments);
        let flag = if first_arg.eq_ignore_ascii_case("/d") {
            ""
        } else {
            " /D"
        };
        Some(format!("cd{flag} {arguments} && cd"))
    } else {
        // A standalone cd may print via CDPATH. Frame PWD separately from that output.
        Some(format!(
            "{command}\nstatus=$?\n[ \"$status\" -eq 0 ] || exit \"$status\"\nprintf '\\000%s\\000' \"$PWD\""
        ))
    }
}

#[cfg(unix)]
pub(super) fn read_captured_path(output: &[u8], _shell: &Shell) -> Option<PathBuf> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let output = output.strip_suffix(b"\0")?;
    let marker = output.iter().rposition(|&byte| byte == 0)?;
    let path = &output[marker + 1..];
    let path = PathBuf::from(OsStr::from_bytes(path));
    path.is_absolute().then_some(path)
}

#[cfg(windows)]
pub(super) fn read_captured_path(output: &[u8], shell: &Shell) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    if matches!(shell, Shell::PowerShell(_)) {
        let output = output.strip_suffix(b"\0")?;
        let marker = output.iter().rposition(|&byte| byte == 0)?;
        let path = PathBuf::from(std::str::from_utf8(&output[marker + 1..]).ok()?);
        return path.is_absolute().then_some(path);
    }

    let (pairs, _) = output.as_chunks::<2>();
    let mut wide: Vec<u16> = pairs.iter().copied().map(u16::from_le_bytes).collect();
    while matches!(wide.last(), Some(10 | 13)) {
        wide.pop();
    }
    let last_line = wide.rsplit(|&unit| unit == 10).next()?;
    let path = PathBuf::from(OsString::from_wide(last_line));
    path.is_absolute().then_some(path)
}
