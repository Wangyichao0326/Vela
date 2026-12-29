//! Shared harness for the built-in Mode A tool integration tests.
//!
//! Not every test binary touches every helper here, so dead-code warnings are allowed.
#![allow(dead_code)]

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use vela_bus::{BusHandle, BusRuntime, ModuleId, ModuleSpec};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::tool::{ToolExecute, ToolFinished, ToolStarted};
use vela_protocol::{
    CancellationToken, Envelope, ToolArguments, ToolCall, ToolCallId, ToolFilter, ToolOutcome,
    TraceContext,
};
use vela_tool::{ToolHandle, ToolModuleConfig, spawn_tool_module};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vela-tool-test-{prefix}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write_bytes(&self, rel: &str, bytes: &[u8]) -> Result<PathBuf, Box<dyn Error>> {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&full, bytes)?;
        Ok(full)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub struct ToolHarness {
    pub bus: BusHandle,
    pub runtime: BusRuntime,
    pub handle: ToolHandle,
    pub started_events: Arc<Mutex<Vec<ToolStarted>>>,
    pub finished_events: mpsc::Receiver<ToolFinished>,
}

pub fn start_tool_harness(cfg: ToolModuleConfig) -> Result<ToolHarness, Box<dyn Error>> {
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let handle = spawn_tool_module(&mut runtime, cfg, Vec::new())?;

    let started_events = Arc::new(Mutex::new(Vec::new()));
    let (finished_tx, finished_events) = mpsc::channel();
    let started_ref = Arc::clone(&started_events);

    let obs_id = ModuleId::new("tool-observer")?;
    runtime.spawn_module(
        ModuleSpec::new(obs_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table| {
            let op_start = bus.subscribe_event::<ToolStarted>(&obs_id, mailbox.clone());
            table.on_event::<ToolStarted>(op_start, move |_ctx, env| {
                if let Ok(mut g) = started_ref.lock() {
                    g.push(env.payload);
                }
            });
            let op_fin = bus.subscribe_event::<ToolFinished>(&obs_id, mailbox.clone());
            table.on_event::<ToolFinished>(op_fin, move |_ctx, env| {
                let _ = finished_tx.send(env.payload);
            });
        },
    )?;

    Ok(ToolHarness {
        bus,
        runtime,
        handle,
        started_events,
        finished_events,
    })
}

pub fn exec_cmd(
    bus: &BusHandle,
    name: &str,
    arguments: ToolArguments,
    allowlist: ToolFilter,
    ctrl: (Option<u64>, CancellationToken),
) -> Result<ToolOutcome, Box<dyn Error>> {
    let (timeout_override_ms, cancellation) = ctrl;
    let res = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            ToolExecute {
                expected_extension: None,
                caller_model_id: None,
                tool_call: ToolCall {
                    id: ToolCallId::new("call-1")?,
                    name: name.to_owned(),
                    arguments,
                },
                tool_allowlist: allowlist,
                timeout_override_ms,
                cancellation,
            },
        ),
        Duration::from_secs(5),
    )??;
    Ok(res.outcome)
}

/// Exercise the production plan compiler, permit consumption, worker and event path.
/// The fixture stands in for Policy. Real permission decisions are covered by vela-core.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub fn plan(
    bus: &BusHandle,
    root: &Path,
    name: &str,
    ops: serde_json::Value,
) -> Result<ToolOutcome, Box<dyn Error>> {
    use vela_protocol::contracts::filesystem::{
        AdmitFilesystem, CompileFilesystem, ExecuteFilesystem, FileStamp, FilesystemPage,
        FilesystemPermit, FilesystemResources, FilesystemScope,
    };
    use vela_protocol::{PolicyMode, RunId, SessionId, StepIndex};
    let trace = TraceContext::new()
        .with_run_id(RunId::new("plan")?)
        .with_session_id(SessionId::new("session")?)
        .with_step_index(StepIndex::FIRST);
    let scope = FilesystemScope {
        working_directory: root.to_owned(),
        workspace_roots: vela_protocol::contracts::filesystem::WorkspaceRoots::single(
            root.to_owned(),
        ),
        filter: ToolFilter::All,
        mode: PolicyMode::Interactive,
        expected_revision: 1,
    };
    let call = ToolCall {
        id: ToolCallId::new("test")?,
        name: name.into(),
        arguments: ToolArguments::Valid(serde_json::Value::Object(
            [("ops".into(), ops)].into_iter().collect(),
        )),
    };
    let req = CompileFilesystem {
        call,
        scope: scope.clone(),
        cancellation: CancellationToken::new(),
    };
    let wait = Duration::from_secs(30);
    let plan = match bus.send_command_wait(Envelope::new(trace.clone(), req), wait)?? {
        Ok(plan) => plan,
        Err(error) => return Ok(error.into()),
    };
    let targets = (0..plan.steps().len())
        .map(|i| {
            if plan.issue(i).is_some() {
                None
            } else {
                FileStamp::at(&root.join(plan.access(i)?.path)).ok()
            }
        })
        .collect();
    let permit = FilesystemPermit::issue(
        plan.clone(),
        1,
        CancellationToken::new(),
        FilesystemResources {
            root: Some(FileStamp::at(root)?),
            workspace_roots: [("workspace".into(), FileStamp::at(root)?)]
                .into_iter()
                .collect(),
            targets,
            allows_path: Box::new(|_| true),
        },
    );
    let page = Arc::new(FilesystemPage {
        version_salt: [3; 16],
        limit: 32768,
        remainder: std::sync::OnceLock::new(),
    });
    let command = ExecuteFilesystem(
        AdmitFilesystem {
            scope,
            permit,
            plan,
        },
        page,
    );
    Ok(bus
        .send_command_wait(Envelope::new(trace, command), wait)??
        .outcome)
}

#[cfg(unix)]
pub fn mode_of(path: &Path) -> Result<u32, Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt;
    Ok(std::fs::metadata(path)?.permissions().mode() & 0o777)
}
