//! Apply a hard deadline to the directly spawned test process.

use std::process::ExitStatus;
use std::time::Duration;

use core_e2e::BatchEndReason;
use tokio::process::{Child, Command};
use tokio::time::timeout;

const REAP_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct ProcessResult {
    pub(super) reason: BatchEndReason,
    pub(super) status: Option<ExitStatus>,
    pub(super) error: Option<String>,
    pub(super) reaped: bool,
}

pub(super) async fn supervise(mut command: Command, limit: Duration) -> ProcessResult {
    let mut child = match command.kill_on_drop(true).spawn() {
        Ok(child) => child,
        Err(error) => {
            return ProcessResult {
                reason: BatchEndReason::StartFailed,
                status: None,
                error: Some(format!("cannot start test process: {error}")),
                reaped: true,
            };
        }
    };
    match timeout(limit, child.wait()).await {
        Ok(Ok(status)) => ProcessResult {
            reason: BatchEndReason::ProcessExit,
            status: Some(status),
            error: None,
            reaped: true,
        },
        Ok(Err(error)) => {
            stop(
                &mut child,
                BatchEndReason::SupervisionFailed,
                Some(format!("test wait failed: {error}")),
            )
            .await
        }
        Err(_) => stop(&mut child, BatchEndReason::HardTimeout, None).await,
    }
}

async fn stop(
    child: &mut Child,
    reason: BatchEndReason,
    mut diagnostic: Option<String>,
) -> ProcessResult {
    let status = match child.start_kill() {
        Ok(()) => match timeout(REAP_TIMEOUT, child.wait()).await {
            Ok(Ok(status)) => Some(status),
            Ok(Err(error)) => {
                add_error(
                    &mut diagnostic,
                    &format!("cannot reap test process: {error}"),
                );
                None
            }
            Err(_) => {
                add_error(
                    &mut diagnostic,
                    "test process did not exit after termination was requested",
                );
                None
            }
        },
        Err(error) => match child.try_wait() {
            Ok(Some(status)) => Some(status),
            other => {
                add_error(
                    &mut diagnostic,
                    &format!("cannot terminate test process: {error}"),
                );
                if let Err(wait_error) = other {
                    add_error(
                        &mut diagnostic,
                        &format!("cannot confirm test process exit: {wait_error}"),
                    );
                }
                None
            }
        },
    };
    ProcessResult {
        reason,
        status,
        error: diagnostic,
        reaped: status.is_some(),
    }
}

fn add_error(diagnostic: &mut Option<String>, error: &str) {
    if let Some(diagnostic) = diagnostic {
        diagnostic.push_str(", ");
        diagnostic.push_str(error);
    } else {
        *diagnostic = Some(error.into());
    }
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::io::{self, Write};
    use std::process::Stdio;

    use super::*;
    use crate::RunResult;

    #[tokio::test]
    async fn hard_timeout_terminates_and_reaps_the_direct_child() -> RunResult<()> {
        let mut child = Command::new(env::current_exe()?);
        child
            .args(["--ignored", "--exact", "process::tests::wait_for_watchdog"])
            .env("VELA_CORE_E2E_WATCHDOG_FIXTURE", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let result = supervise(child, Duration::from_millis(500)).await;
        assert_eq!(result.reason, BatchEndReason::HardTimeout);
        assert!(result.reaped);
        assert!(result.status.is_some_and(|status| !status.success()));
        assert!(result.error.is_none());
        Ok(())
    }

    #[test]
    #[ignore = "child process fixture for the watchdog"]
    fn wait_for_watchdog() {
        if env::var_os("VELA_CORE_E2E_WATCHDOG_FIXTURE").is_some() {
            let _ = writeln!(io::stdout(), "running child fixture");
            std::thread::sleep(Duration::from_mins(1));
        }
    }

    #[tokio::test]
    async fn missing_executable_reports_start_failure() -> RunResult<()> {
        let dir = tempfile::tempdir()?;
        let child = Command::new(dir.path().join("does-not-exist"));
        let result = supervise(child, Duration::from_secs(1)).await;
        assert_eq!(result.reason, BatchEndReason::StartFailed);
        assert!(result.reaped);
        assert!(result.status.is_none());
        assert!(result.error.is_some());
        Ok(())
    }
}
