//! Safety validation, workspace file resolution, and desktop launching for local paths.

use std::path::{Path, PathBuf};

use crate::contracts::selection::PathLink;
use crate::state::config_sync::working_directory_walk;

use super::literal;

pub(crate) fn is_ssh() -> bool {
    ["SSH_CLIENT", "SSH_CONNECTION", "SSH_TTY"]
        .iter()
        .any(|key| std::env::var_os(key).is_some())
}

/// Failure reported after a user explicitly activates a local path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathOpenError {
    /// No accessible target was found.
    Unavailable,
    /// The target is not eligible for a desktop launch.
    Restricted,
    /// The desktop could not open the validated path.
    Launcher,
}

fn restricted_file(extension: &str) -> bool {
    const BLOCKED: &[&str] = &[
        "exe",
        "com",
        "cmd",
        "bat",
        "msi",
        "msp",
        "mst",
        "scr",
        "cpl",
        "dll",
        "lnk",
        "url",
        "pif",
        "hta",
        "vbs",
        "vbe",
        "wsf",
        "wsh",
        "jse",
        "ps1",
        "psm1",
        "reg",
        "msc",
        "scf",
        "application",
        "gadget",
        "jar",
        "command",
        "scpt",
        "applescript",
        "desktop",
        "sh",
        "bash",
        "zsh",
        "fish",
        "appimage",
        "pkg",
        "dmg",
    ];
    BLOCKED.contains(&extension)
        || (cfg!(windows) && matches!(extension, "js" | "py" | "pyw" | "pl" | "rb" | "ahk"))
}

/// Resolve and check the actual target just before handing it to the desktop.
/// In particular a symlink named like a document must not launch a program.
fn checked_target(path: &Path) -> Result<PathBuf, PathOpenError> {
    use PathOpenError::{Restricted, Unavailable};
    // The session directory supplied to `vela -w` can itself be relative.
    // Always hand the resulting absolute path to the desktop.
    let target = dunce::canonicalize(path).map_err(|_| Unavailable)?;
    literal(target.to_str().ok_or(Restricted)?).ok_or(Restricted)?;
    let meta = target.metadata().map_err(|_| Unavailable)?;
    let extension = target
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    if matches!(
        extension.as_str(),
        "app" | "workflow" | "action" | "service" | "prefpane" | "bundle"
    ) {
        return Err(Restricted);
    }
    if meta.is_dir() {
        return Ok(target);
    }
    if !meta.is_file() || restricted_file(&extension) {
        return Err(Restricted);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            return Err(Restricted);
        }
    }
    Ok(target)
}

#[derive(Debug, PartialEq, Eq)]
enum Resolution {
    Target(PathBuf),
    Choose(FileChoices),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FileChoices {
    pub root: PathBuf,
    pub paths: Vec<String>,
}

fn resolve(link: &PathLink) -> Result<Resolution, PathOpenError> {
    // A broken symlink, permission error or restricted target must not redirect
    // a click to a different file with the same name.
    if let PathLink::WorkspaceFile(path) = link
        && let Err(error) = path.symlink_metadata()
        && error.kind() == std::io::ErrorKind::NotFound
    {
        return workspace_files(path);
    }
    checked_target(link.path()).map(Resolution::Target)
}

fn workspace_files(path: &Path) -> Result<Resolution, PathOpenError> {
    use PathOpenError::{Restricted, Unavailable};
    let root = dunce::canonicalize(path.parent().ok_or(Unavailable)?).map_err(|_| Unavailable)?;
    let name = path.file_name().ok_or(Unavailable)?;
    // The @ index may be stale or truncated. Keep only exact filename matches.
    let mut paths = Vec::new();
    for entry in working_directory_walk(&root).flatten() {
        if !entry.file_type().is_some_and(|ty| ty.is_file())
            || !(entry.file_name() == name
                || (cfg!(windows) && entry.file_name().eq_ignore_ascii_case(name)))
        {
            continue;
        }
        let relative = entry.path().strip_prefix(&root).map_err(|_| Restricted)?;
        let relative = relative.to_str().ok_or(Restricted)?;
        if relative.chars().any(char::is_control) {
            return Err(Restricted);
        }
        paths.push(relative.replace(std::path::MAIN_SEPARATOR, "/"));
    }
    let relative = match paths.as_slice() {
        [] => return Err(Unavailable),
        [only] => only,
        _ => {
            paths.sort_unstable();
            return Ok(Resolution::Choose(FileChoices { root, paths }));
        }
    };
    let target = checked_target(&root.join(relative))?;
    if !target.starts_with(&root) || !target.is_file() {
        return Err(Restricted);
    }
    Ok(Resolution::Target(target))
}

pub(crate) fn open(link: &PathLink) -> Result<Option<FileChoices>, PathOpenError> {
    match resolve(link)? {
        Resolution::Choose(choices) => Ok(Some(choices)),
        Resolution::Target(target) => {
            launch_desktop_target(&target)?;
            Ok(None)
        }
    }
}

fn launch_desktop_target(target: &Path) -> Result<(), PathOpenError> {
    #[cfg(all(unix, not(target_os = "macos")))]
    if !is_wsl()
        && let Ok(handle) = tokio::runtime::Handle::try_current()
    {
        match spawn_detached_xdg_open(target, &handle) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(PathOpenError::Launcher),
        }
    }
    opener::open(target).map_err(|_| PathOpenError::Launcher)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn is_wsl() -> bool {
    std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some()
}

/// Launch `xdg-open` in its own session so terminal-based desktop handlers
/// cannot inherit or hijack Vela's controlling `/dev/tty`.
#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_detached_xdg_open(target: &Path, handle: &tokio::runtime::Handle) -> std::io::Result<()> {
    spawn_detached_command(
        std::ffi::OsStr::new("xdg-open"),
        &[target.as_os_str()],
        handle,
    )
}

#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_detached_command(
    program: &std::ffi::OsStr,
    args: &[&std::ffi::OsStr],
    handle: &tokio::runtime::Handle,
) -> std::io::Result<()> {
    use process_wrap::tokio::{CommandWrap, ProcessSession};
    use std::process::Stdio;

    let _guard = handle.enter();
    let mut wrap = CommandWrap::with_new(program, |command| {
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    });
    wrap.wrap(ProcessSession);
    let mut child = wrap.spawn()?;
    handle.spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::{inline, markdown};
    use super::*;

    #[test]
    fn bare_names_resolve_only_unique_workspace_files_and_prefer_the_root() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dunce::canonicalize(dir.path())?;
        let direct = root.join("models.toml");
        let link = PathLink::WorkspaceFile(direct.clone());
        fs::write(root.join(".gitignore"), "ignored/\n")?;
        for sub in ["ignored", ".git"] {
            fs::create_dir(root.join(sub))?;
            fs::write(root.join(sub).join("models.toml"), "")?;
        }
        fs::create_dir_all(root.join("docs/models.toml"))?;
        fs::write(root.join("docs/example-models.toml"), "")?;
        assert_eq!(resolve(&link), Err(PathOpenError::Unavailable));

        let presets = root.join("core/crates/vela-config/presets");
        fs::create_dir_all(&presets)?;
        let nested = presets.join("models.toml");
        fs::write(&nested, "")?;
        assert_eq!(resolve(&link), Ok(Resolution::Target(nested)));
        assert_eq!(
            resolve(&PathLink::Exact(direct.clone())),
            Err(PathOpenError::Unavailable)
        );
        fs::write(root.join("core/models.toml"), "")?;
        assert_eq!(
            resolve(&link),
            Ok(Resolution::Choose(FileChoices {
                root: root.clone(),
                paths: vec![
                    "core/crates/vela-config/presets/models.toml".into(),
                    "core/models.toml".into(),
                ],
            }))
        );
        fs::write(&direct, "")?;
        assert_eq!(resolve(&link), Ok(Resolution::Target(direct)));
        Ok(())
    }

    #[test]
    fn workspace_matches_still_pass_through_launch_restrictions() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::create_dir(root.join("scripts"))?;
        fs::write(root.join("scripts/start.cmd"), "")?;
        let link = PathLink::WorkspaceFile(root.join("start.cmd"));
        assert_eq!(resolve(&link), Err(PathOpenError::Restricted));
        Ok(())
    }

    #[test]
    fn accepts_native_paths_and_file_urls_without_a_desktop() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dunce::canonicalize(dir.path())?;
        let file = root.join("测试 & 100%.txt");
        std::fs::write(&file, "example")?;
        let url =
            url::Url::from_file_path(&file).map_err(|()| std::io::Error::other("file URL"))?;
        assert_eq!(markdown(url.as_str()).as_deref(), Some(file.as_path()));
        assert_eq!(
            inline(&format!("{}:11", file.display())).as_deref(),
            Some(file.as_path())
        );
        assert_eq!(checked_target(&root), Ok(root.clone()));
        assert_eq!(checked_target(&file), Ok(file));
        assert_eq!(
            checked_target(&root.join("gone.txt")),
            Err(PathOpenError::Unavailable)
        );
        assert!(checked_target(Path::new("Cargo.toml")).is_ok_and(|path| path.is_absolute()));
        for name in [
            "file.txt.EXE",
            "start.cmd",
            "open.LNK",
            "script.sh",
            "open.desktop",
        ] {
            let unsafe_file = root.join(name);
            std::fs::write(&unsafe_file, "")?;
            assert_eq!(
                checked_target(&unsafe_file),
                Err(PathOpenError::Restricted),
                "{name}"
            );
        }
        let app = root.join("Program.app");
        std::fs::create_dir(&app)?;
        assert_eq!(checked_target(&app), Err(PathOpenError::Restricted));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_executable_files_and_symlinks_to_programs() -> std::io::Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir()?;
        let script = dir.path().join("script");
        std::fs::write(&script, "")?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let link = dir.path().join("report.txt");
        symlink(&script, &link)?;
        assert_eq!(checked_target(&link), Err(PathOpenError::Restricted));
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn detached_launcher_has_no_controlling_tty() -> std::io::Result<()> {
        use std::ffi::OsStr;
        use std::time::Duration;

        let dir = tempfile::tempdir()?;
        let marker = dir.path().join("tty-check");
        // In a new session without a controlling terminal, opening /dev/tty must fail.
        let script = format!(
            "if (: < /dev/tty) 2>/dev/null; then echo has_tty > \"{}\"; else echo no_tty > \"{}\"; fi",
            marker.display(),
            marker.display()
        );
        spawn_detached_command(
            OsStr::new("sh"),
            &[OsStr::new("-c"), OsStr::new(&script)],
            &tokio::runtime::Handle::current(),
        )?;

        for _ in 0..100 {
            if let Ok(content) = std::fs::read_to_string(&marker) {
                assert_eq!(content.trim(), "no_tty");
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "detached child did not write marker",
        ))
    }
}
