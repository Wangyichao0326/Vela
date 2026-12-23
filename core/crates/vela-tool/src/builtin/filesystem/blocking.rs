//! Bound filesystem I/O and wait for in-flight writes to report their actual outcome.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio_util::sync::CancellationToken;
use vela_protocol::{ModelFacingError, ToolOutcome};

use crate::registry::ModeAToolContext;

pub(super) async fn run_read_blocking<F>(
    ctx: &ModeAToolContext,
    tool_name: &'static str,
    task: F,
) -> ToolOutcome
where
    F: FnOnce(CancellationToken) -> ToolOutcome + Send + 'static,
{
    if ctx.cancellation.is_cancelled() {
        return ModelFacingError::tool_cancelled(format!("{tool_name} cancelled")).into();
    }
    let exec_token = ctx.cancellation.child_token();
    let worker_token = exec_token.clone();
    let mut handle = tokio::task::spawn_blocking(move || task(worker_token));
    let timeout_fut = tokio::time::sleep(ctx.timeout);
    tokio::pin!(timeout_fut);

    tokio::select! {
        res = &mut handle => unwrap_join(tool_name, res),
        () = &mut timeout_fut => {
            exec_token.cancel();
            let _ = handle.await;
            ModelFacingError::tool_timed_out(format!(
                "{tool_name} timed out after {}ms",
                ctx.timeout.as_millis()
            )).into()
        }
        () = ctx.cancellation.cancelled() => {
            exec_token.cancel();
            let _ = handle.await;
            ModelFacingError::tool_cancelled(format!("{tool_name} cancelled")).into()
        }
    }
}

pub(super) async fn run_write_blocking<F>(
    ctx: &ModeAToolContext,
    tool_name: &'static str,
    task: F,
) -> ToolOutcome
where
    F: FnOnce(CancellationToken, Arc<AtomicBool>) -> ToolOutcome + Send + 'static,
{
    if ctx.cancellation.is_cancelled() {
        return ModelFacingError::tool_cancelled(format!("{tool_name} cancelled")).into();
    }
    let exec_token = ctx.cancellation.child_token();
    let timed_out = Arc::new(AtomicBool::new(false));
    let worker_token = exec_token.clone();
    let worker_timed_out = Arc::clone(&timed_out);
    let mut handle = tokio::task::spawn_blocking(move || task(worker_token, worker_timed_out));
    let timeout_fut = tokio::time::sleep(ctx.timeout);
    tokio::pin!(timeout_fut);

    tokio::select! {
        res = &mut handle => unwrap_join(tool_name, res),
        () = &mut timeout_fut => {
            timed_out.store(true, Ordering::Release);
            exec_token.cancel();
            unwrap_join(tool_name, handle.await)
        }
        () = ctx.cancellation.cancelled() => {
            exec_token.cancel();
            unwrap_join(tool_name, handle.await)
        }
    }
}

fn unwrap_join(
    tool_name: &'static str,
    res: Result<ToolOutcome, tokio::task::JoinError>,
) -> ToolOutcome {
    match res {
        Ok(outcome) => outcome,
        Err(_) if tool_name == "edit" => {
            ModelFacingError::tool_interrupted(vela_protocol::contracts::filesystem::EDIT_UNKNOWN)
                .into()
        }
        Err(err) => ModelFacingError::tool_exec_failed(
            format!("{tool_name} blocking task failed: {err}"),
            false,
        )
        .into(),
    }
}
