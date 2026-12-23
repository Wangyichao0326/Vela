use super::*;
use crate::state::events::{ExecId, LocalExecEvent, StateEvent};
use crate::state::local_exec::change_directory::{capture_command, read_captured_path};
use crate::state::local_exec::inline_shell::InlineShellSpec;
use crate::state::local_exec::pty::{PtyRunCtx, run_pty_shell};
use std::error::Error;
use std::path::Path;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use vela_protocol::SessionId;

#[test]
fn selects_the_first_installed_powershell_or_falls_back_to_cmd() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let directory = temp.path().join("directory.exe");
    std::fs::create_dir(&directory)?;
    let executable = temp.path().join("pwsh.exe");
    std::fs::write(&executable, [])?;
    let shell = Shell::from_candidates([directory.clone(), executable.clone()]);
    assert_eq!(shell.program(), executable.as_os_str());
    assert!(matches!(Shell::from_candidates([directory]), Shell::Cmd));
    Ok(())
}

async fn run_pty(
    shell: &Shell,
    command: &str,
    cwd: &Path,
) -> Result<(String, Option<i32>), Box<dyn Error>> {
    let spec = InlineShellSpec {
        session_id: SessionId::new("windows-shell-test")?,
        exec_id: ExecId::next(),
        command: command.to_owned(),
        cwd: cwd.to_path_buf(),
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (stdin_tx, stdin_rx) = mpsc::unbounded_channel();
    let cancellation = CancellationToken::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        run_pty_shell(
            PtyRunCtx {
                spec: &spec,
                extra_env: &[],
                tx,
                stdin_rx,
                cancellation: cancellation.clone(),
            },
            shell,
        ),
    )
    .await;
    cancellation.cancel();
    drop(stdin_tx);
    let (exit_code, cancelled) = outcome??;
    assert!(!cancelled);
    let mut output = String::new();
    while let Ok(StateEvent::LocalExec(event)) = rx.try_recv() {
        if let LocalExecEvent::InlineOutput { line, .. }
        | LocalExecEvent::InlinePartialOutput { line, .. } = event
        {
            output.push_str(&line);
            output.push('\n');
        }
    }
    Ok((output, exit_code))
}

#[tokio::test]
async fn powershell_pty_supports_aliases_quotes_unicode_and_exit_codes()
-> Result<(), Box<dyn Error>> {
    let shell = Shell::detect();
    if !matches!(shell, Shell::PowerShell(_)) {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("你好 file.txt"), [])?;
    let (output, exit_code) = run_pty(
        &shell,
        "ls -Name; Write-Output 'literal $value and \"quotes\"'; exit 7",
        temp.path(),
    )
    .await?;
    assert!(output.contains("你好 file.txt"), "{output}");
    assert!(output.contains("literal $value and \"quotes\""), "{output}");
    assert_eq!(exit_code, Some(7));
    Ok(())
}

#[tokio::test]
async fn cmd_fallback_still_streams_output_and_exit_codes() -> Result<(), Box<dyn Error>> {
    let shell = Shell::from_candidates([]);
    let (output, exit_code) = run_pty(
        &shell,
        "echo fallback-output & exit /b 7",
        &std::env::current_dir()?,
    )
    .await?;
    assert!(output.contains("fallback-output"));
    assert_eq!(exit_code, Some(7));
    Ok(())
}

#[tokio::test]
async fn cd_capture_preserves_paths_with_spaces_and_unicode() -> Result<(), Box<dyn Error>> {
    let temp = tempfile::tempdir()?;
    let directory = temp.path().join("子目录 with spaces");
    std::fs::create_dir(&directory)?;
    let mut shells = vec![Shell::Cmd];
    if let shell @ Shell::PowerShell(_) = Shell::detect() {
        shells.push(shell);
    }
    for shell in shells {
        for (command, succeeds) in [
            (r#"cd "子目录 with spaces""#, true),
            ("cd missing-directory", false),
        ] {
            let capture = capture_command(command, &shell).ok_or("cd was not recognized")?;
            let output =
                super::super::inline_shell::shell_command(&capture, temp.path(), true, &shell)
                    .output()
                    .await?;
            assert_eq!(output.status.success(), succeeds, "{output:?}");
            if succeeds {
                assert_eq!(
                    read_captured_path(&output.stdout, &shell),
                    Some(directory.clone())
                );
            }
        }
        assert!(capture_command("cd .. && echo compound-command", &shell).is_none());
        if matches!(shell, Shell::PowerShell(_)) {
            let capture = capture_command("cd '子目录 with spaces'", &shell)
                .ok_or("single-quoted cd was not recognized")?;
            let output =
                super::super::inline_shell::shell_command(&capture, temp.path(), true, &shell)
                    .output()
                    .await?;
            assert!(output.status.success());
            assert_eq!(
                read_captured_path(&output.stdout, &shell),
                Some(directory.clone())
            );
        }
    }
    Ok(())
}
