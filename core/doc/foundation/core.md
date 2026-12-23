**English** | [中文](core.zh.md)

# Vela Top-Level Assembler and In-Process Kernel Host Design (`vela-core`)

> This document is the top-level design companion to [Overall Architecture Design](../architecture.md) and [Shared Message Contracts and Domain Protocol](./protocol.md). It defines the responsibilities, dependency isolation, startup assembly order, configuration mapping, cross-platform default path rules, in-process `vela-protocol` API for TUI/GUI frontends, and two-phase graceful shutdown of Vela's single-process kernel assembler crate (`vela-core`).

---

## 1. Role and Core Design Principles

`vela-core` is the **library-only top-level assembler** for Vela's single-process kernel. It is **not** a peer business module mounted on `Bus`, nor does it contain UI rendering, CLI interaction loops, or cross-process network servers.

### Responsibility Boundaries

- **Responsible for**:
  1. **Config Preloading & Validation**: Synchronously executes `ConfigLoader::load()` before starting `BusRuntime`, completing 4-layer TOML merging, security boundary checks, and credential resolution.
  2. **Cross-Platform Default Paths & Module Config Mapping**: Maps host options and `ConfigState` into module-specific `*ModuleConfig`s, and resolves the default `SQLite` persistence path according to OS conventions, preventing silent fallback to an in-memory database.
  3. **Dependency-Ordered Kernel Assembly**: Sequentially mounts the `Skill` extension followed by `Passive` -> `Active (Foundation)` -> `Active (Decision & Access)`—10 kernel and extension modules in total—immediately rolling back started modules if any step fails.
  4. **Direct `vela-protocol` API for In-Process Frontends**: Hides `vela-gateway`, `BusRuntime`, and internal module handles so in-process TUI / GUI / integration tests need only depend on `vela-core` + `vela-protocol` to drive conversations, streaming events, human approvals, and management controls.
  5. **Unified Observability & Two-Phase Graceful Shutdown**: Aggregates global read-only metrics snapshots and guarantees final persistence and resource reclamation via an `Active`-then-`Passive` two-phase shutdown.
- **Not responsible for**:
  - Implementing terminal UI, keyboard event handling, or desktop window logic (owned by upper `vela-tui` / `vela-gui` hosts);
  - Exposing cross-process WebSocket / HTTP servers (currently runs internally over zero-serialization in-process channels only);
  - Directly handling any model requests, tool execution, policy verdicts, or conversation storage logic (all owned by their respective peer modules).

### Core Design Rules

1. **Internal Details Completely Hidden**: `vela-gateway`, `BusRuntime`, and each module's `<Mod>Handle` and `*ModuleConfig` are fully encapsulated inside `vela-core`. In-process frontends program exclusively against `VelaCore`, `VelaClient`, and native `vela-protocol` types (imported conveniently via `vela_core::prelude::*`), completely unaware of `v1` JSON DTOs or underlying mailbox routing.
2. **Zero Ports, Zero Serialization**: Internally, `vela-core` always mounts `Gateway` with `GatewayModuleConfig::cli_only()` (`enable_ws = false`), reusing its lossless `Syncing` event reconnection, `root_session_id` tree event routing, and per-connection backpressure isolation—running entirely over in-memory channels with zero JSON encoding/decoding and no local network ports occupied.
3. **Config First, Mount Second, Rollback on Failure**: `BusRuntime` and module OS threads are created only after synchronous config loading and cross-field validation succeed. Any mid-chain mount failure must explicitly roll back and shut down, never leaving orphaned threads or unclosed database connections.
4. **Consistent Cross-Platform Conventions, Never Lose Data Silently**: When `SQLite` is the default persistence backend, the default DB path follows standard Linux / macOS / Windows data directory conventions. If no storage path can be determined and `InMemory` was not explicitly selected, startup fails immediately with an error—never silently degrading to in-memory SQLite.

---

## 2. Overall Topology and Component Responsibilities

```mermaid
flowchart TB
    Frontend["In-Process Frontend / Test Host<br/>(TUI · GUI · core-e2e)"]

    subgraph Core["vela-core (Library-Only Assembler, Hiding Internal Implementation)"]
        direction TB
        Facade["VelaCore · VelaClient · prelude<br/>(Exposes strongly typed vela-protocol API directly)"]
        Boot["Assembly Orchestration · Config Mapping · Lifecycle Shutdown"]
        GW["Gateway (cli_only mode, zero-serialization memory bridge)"]
        Bus["BusRuntime (Two-phase lifecycle)"]
        Peers["Config · Session · Tool · MCP · Model · Policy · Context · Orchestrator · Skill"]

        Facade --> GW
        Facade -->|"request / request_async"| Bus
        GW <-->|"Cmd / Evt"| Bus
        Bus <--> Peers
    end

    Frontend -->|"Depends only on vela-core + vela-protocol"| Facade
```

### Internal Component Responsibilities

| Component | Role and Responsibilities | Dependency & Isolation Boundary |
|---|---|---|
| **Config Mapping & Path Resolver** | Resolves workspace and cross-platform default persistence paths; maps `CoreOptions` and `ConfigState` into module-specific configs | Depends only on `Config` snapshot structs and env abstractions |
| **Assembler & Rollback Manager** | Creates `BusRuntime` and mounts all 10 modules in dependency order; immediately rolls back started modules on any failure | Holds module constructors and internal handles; never exposed externally |
| **Frontend Interaction Facade** | Provides `VelaCore`, `VelaClient`, and `prelude`, wrapping internal `Gateway` zero-serialization channels and `Bus` commands into a pure `vela-protocol` API | Completely hides `vela-gateway` and `Bus` routing details from frontends |
| **Observability & Shutdown Coordinator** | Aggregates read-only metrics snapshots from `Bus` and modules; executes two-phase graceful shutdown and `Drop` fallback reclamation | Guarantees idempotent shutdown and never blocks async contexts directly |

---

## 3. Startup Assembly Order and Dependency Constraints

Although business modules have zero lateral source dependencies, strict ordering is required for startup warmup and lifecycle shutdown. `VelaCore::boot` proceeds strictly as follows:

```mermaid
flowchart TD
    S0["Phase 0: Resolve working_directory, run ConfigLoader::load()<br/>4-layer TOML merge, security boundary & cross-field validation"]
    SK["Pre-Plugin: Create BusRuntime & mount Skill module"]
    S1["Phase 1 (Passive): Mount Config -> Session<br/>(Open SQLite WAL & run InProgress crash reconciliation)"]
    S2["Phase 2 (Active Foundation): Mount Tool -> MCP -> Model<br/>Register built-in tools & MCP bridge, init Provider HTTP pool & routes"]
    S3["Phase 3 (Active Decision & Access): Mount Policy -> Context -> Orchestrator -> Gateway(cli_only)<br/>Policy/Context run startup warmup against ready Tool/Model"]
    OK(["Assembly Complete: Return VelaCore"])
    RB["Failure Rollback: Immediately call BusRuntime::shutdown_graceful<br/>Drain & reclaim mounted modules, then return VelaError"]

    S0 -->|"Success"| SK
    SK -->|"Success"| S1
    S1 -->|"Success"| S2
    S2 -->|"Success"| S3
    S3 -->|"Success"| OK
    SK -.->|"Failure"| RB
    S1 -.->|"Failure"| RB
    S2 -.->|"Failure"| RB
    S3 -.->|"Failure"| RB
```

### Ordering Constraints

1. **Config First**: Static loading and validation of `Config` must complete synchronously before creating `BusRuntime` so consistent initial snapshots can be injected into `Session`, `Model`, `Policy`, `Context`, `Orchestrator`, and `Gateway`.
2. **`Tool` and `Model` Must Mount Before `Policy` and `Context`**:
   - When `Policy` starts with `warmup_tool_cache_on_start`, it immediately sends `ToolList` to `Bus` during initialization;
   - When `Context` starts with `warmup_metadata_on_start`, it immediately sends `ToolList` and `ModelList` to `Bus` during initialization;
   - Because `BusRuntime::spawn_module` blocks until the target module thread finishes route registration (`ready.wait()`), mounting `Tool` and `Model` first guarantees zero `NoHandler` races for upstream warmup requests at both compile time and runtime.
3. **`Gateway` Mounts Last**: `Gateway` (with `enable_ws = false`) is mounted only after all core business modules are ready, ensuring frontends can use the connection as soon as it opens.
4. **Failure Rollback**: If any phase returns an error after `BusRuntime` has partially mounted modules, the assembler does not rely on `BusRuntime::Drop`'s `200ms` default fallback; instead it explicitly calls `shutdown_graceful` to release threads, close SQLite, and shut down internal Tokio pools before returning a structured `VelaError`.

---

## 4. Config Mapping and Cross-Platform Default Path Rules

### 4.1 Cross-Platform User Path Conventions (Aligned with `vela-config`)

To ensure config file and default persistence database locations match each OS's conventions while keeping `EnvSource` testable (without pulling in heavy system-directory crates), **`vela-config` and `vela-core` uniformly apply the following cross-platform path rules**:

| Platform | Global Config Path (`vela-config`) | Default SQLite Path (`vela-core`) | Design Notes |
|---|---|---|---|
| **Linux / Other Unix** | 1. `$XDG_CONFIG_HOME/vela/core.toml`<br>2. `$HOME/.config/vela/core.toml` | 1. `$XDG_DATA_HOME/vela/sessions.db`<br>2. `$HOME/.local/share/vela/sessions.db` | Follows XDG Base Directory specification |
| **macOS** | 1. `$XDG_CONFIG_HOME/vela/core.toml` (if set)<br>2. `$HOME/Library/Application Support/vela/core.toml` | 1. `$XDG_DATA_HOME/vela/sessions.db` (if set)<br>2. `$HOME/Library/Application Support/vela/sessions.db` | Matches macOS Application Support conventions |
| **Windows** | `%APPDATA%\vela\core.toml` | 1. `%LOCALAPPDATA%\vela\sessions.db`<br>2. Fallback `%APPDATA%\vela\sessions.db` or `%USERPROFILE%\.vela\sessions.db` | Config in `Roaming`; **SQLite and `-wal`/`-shm` in `LocalAppData`** to avoid roaming-sync locks or DB corruption |

> **Explicit Overrides Always Win**: `VelaOptions.user_config_path` / `VELA_CORE_CONFIG` overrides the platform default config path; `VelaOptions.session_db_path` / `ConfigState.session.data_dir` / `VELA_SESSION_DIR` overrides the platform default SQLite path.

### 4.2 `Session` Storage Path Anti-Silent-Fallback Rule

`vela-session`'s `SessionModuleConfig` falls back to in-memory SQLite when `backend == Sqlite` and `db_path == None` (intended for low-level unit-test isolation). At the `vela-core` assembly layer, this must be explicitly constrained:

1. If `ConfigState.session.backend == SessionBackend::InMemory`: construct `SessionModuleConfig::in_memory(working_directory)`;
2. If `ConfigState.session.backend == SessionBackend::Sqlite`: resolve `db_path` in order of `VelaOptions.session_db_path` -> `ConfigState.session.data_dir` -> platform default directory above (with `sessions.db` appended automatically by `SessionModuleConfig::resolved_sqlite_path()`);
3. In a minimal isolated environment lacking `HOME`/`USERPROFILE`/`LOCALAPPDATA` with no explicit path provided, `VelaCore::boot` **returns `VelaError::Startup` directly** and never silently falls back to in-memory mode.

### 4.3 `ConfigState` -> Module Config Mapping

| Target Module | Constructed Config Type | Source & Mapping Logic |
|---|---|---|
| `Config` | `ConfigLoader` + `ConfigState` | `VelaOptions` constructs `ConfigOverrides` and `EnvSource` (default `ProcessEnv`), preloading `ConfigState` |
| `Session` | `SessionModuleConfig` | Maps `session.backend`, `session.sqlite_synchronous`, resolved `db_path`, and `working_directory` |
| `Tool` | `ToolModuleConfig` | Initialized with `working_directory`; maps `extensions.default_tool_timeout_ms` / `max_tool_timeout_ms` |
| `Model` | `ModelModuleConfig` + `ProviderSnapshot` | Injects `initial_state.provider_snapshot()` and default concurrency/backoff settings |
| `Policy` | `PolicyModuleConfig` + `PolicyStaticConfig` | Injects `initial_state.policy.clone()`, enables `warmup_tool_cache_on_start` |
| `Context` | `ContextModuleConfig` + `ContextConfig` | Injects `initial_state.context.clone()`, enables `warmup_metadata_on_start` |
| `Orchestrator` | `OrchestratorModuleConfig` | Maps `core.max_concurrent_subagents_per_step`, `max_active_runs`, `subagent_profile`, `prepare_skills` (always enabled), and `global_policy_mode` |
| `Skill` | `SkillModuleConfig` | Maps `home`, `working_directory`, and `extensions.skill_dirs` |
| `MCP` | `McpModuleConfig` | Maps `extensions.mcp_servers` |
| `Gateway` | `GatewayModuleConfig` | Always uses `GatewayModuleConfig::cli_only()` (`enable_ws = false`); maps `gateway.max_frame_bytes` and `gateway.connection_queue_capacity` |

---

## 5. External In-Process API Design (Pure `vela-protocol` + `prelude`)

In-process frontends (TUI / GUI / integration tests) interact with the kernel solely through `VelaCore` and `VelaClient`. Common facades and high-frequency `vela-protocol` types can be imported in one line via `use vela_core::prelude::*;`, while all underlying contracts are accessible via `vela_core::protocol` (or an explicit `vela-protocol` dependency).

At most one `VelaCore` instance may exist per process at a time. Calling `boot()` while Core is starting, running, or shutting down returns `VelaError::CoreAlreadyRunning`. After a failed startup finishes rolling back, or after Core finishes shutting down, `boot()` may be called again.

### 5.1 `VelaCore` Core Methods

| Method | Role and Semantics |
|---|---|
| `VelaCore::boot(options: VelaOptions) -> Result<Self, VelaError>` | Synchronously validates config and assembles all modules, returning the kernel handle when ready |
| `open_client(&self) -> Result<VelaClient, VelaError>` | Opens an independent in-process memory session connection (multiple connections allowed for main UI or multi-pane subscriptions) |
| `list_profiles(&self) / list_sessions(&self) / trash_session(id) / reload_config(&self)` | Async management shortcuts with built-in default timeouts (session deletion strictly passes through the `Orchestrator::SessionTrash` gate) |
| `resolve_paths / check_config / watch_preset_changes` | Path resolution, config pre-check, and model preset change subscription |
| `reload_skills / extension_catalog` | Reloads local skill directories and queries discovered extension catalog |
| `browse_mcp / mcp_servers / mcp_diagnostics / set_mcp_running / retry_mcp` | Browses MCP server content, queries server status/diagnostics, and controls start/stop/reconnect |
| `request<C: Command>(&self, cmd: C, timeout: Duration) -> Result<C::Reply, VelaError>` | Sends any `vela-protocol` point-to-point `Command` to `Bus` and waits synchronously for its reply (for sync hosts or tests) |
| `request_async<C: Command>(&self, cmd: C, timeout: Duration) -> Result<C::Reply, VelaError>` | Async version using `tokio::task::spawn_blocking` internally so async TUI/GUI worker threads never stall |
| `metrics(&self) -> VelaMetricsSnapshot` | Collects a read-only runtime metrics snapshot from `Bus` and the 8 core/access modules |
| `shutdown(self) -> ShutdownReport` | Executes two-phase graceful shutdown with configured default grace periods and reclaims all threads |
| `shutdown_with_grace(self, active: Duration, passive: Duration) -> ShutdownReport` | Executes two-phase graceful shutdown with custom grace periods |

> **Safe Deletion Convention**: When a frontend deletes a session or folder via `request` / `request_async`, it must send `Orchestrator`'s `SessionTrash` / `FolderTrash` (which goes through the exclusive run-lock gate). **Bypassing `Orchestrator` to send `SessionDelete` / `FolderDelete` directly to `Session` is forbidden**, as it would race with in-flight `RunStart`s.

### 5.2 `VelaClient` Session Streaming Channel

`VelaClient` delegates internally to `Gateway`'s zero-serialization memory channel, keeping all external types within `vela-core` and `vela-protocol`. It provides both **high-frequency shortcuts with auto-assigned `request_id`** and **full `*_with` entrypoints with custom `request_id`**:

1. **High-Frequency Shortcuts (auto-generate monotonic `request_id` and return `Result<String, VelaError>`)**:
   - `create_session(&self, title: Option<&str>) -> Result<String, VelaError>`
   - `load_session(&self, session_id: SessionId) -> Result<String, VelaError>` (atomically enters `Syncing` buffered subscription and aggregates history, active Run, and pending approvals)
   - `send_message(&self, session_id: SessionId, text: impl Into<String>) -> Result<String, VelaError>`
   - `cancel_run(&self, run_id: RunId) -> Result<String, VelaError>` (defaults to `CancelReason::UserRequested`)
   - `submit_approval(&self, approval_id: ApprovalId, decision: ApprovalDecision) -> Result<String, VelaError>`
2. **Full Contract Entrypoints (custom `request_id` passing native `vela-protocol` structs directly)**:
   - `create_session_with(&self, request_id: impl Into<String>, req: SessionCreate) -> Result<(), VelaError>`
   - `load_session_with(&self, request_id: impl Into<String>, session_id: SessionId) -> Result<(), VelaError>`
   - `start_run_with(&self, request_id: impl Into<String>, req: RunStart) -> Result<(), VelaError>`
   - `cancel_run_with(&self, request_id: impl Into<String>, req: RunCancel) -> Result<(), VelaError>`
   - `submit_approval_with(&self, request_id: impl Into<String>, req: ApprovalSubmit) -> Result<(), VelaError>`
   - `set_policy_mode_with(&self, request_id: impl Into<String>, mode: Option<GlobalPolicyMode>) -> Result<(), VelaError>`
3. **Downstream Receive**:
   - `async fn recv(&mut self) -> Option<VelaInbound>`
   - `fn try_recv(&mut self) -> Result<VelaInbound, TryRecvError>`
   - `fn close(self)` (dropping also automatically unregisters the connection subscription from the kernel)
4. **Downstream Payload Model (Fully Aligned with `vela-protocol`)**:
   - `VelaInbound::Response { request_id: String, outcome: Result<VelaReply, VelaCallError> }`
     - `VelaReply` variants: `SessionCreated(SessionMeta)`, `SessionLoaded(Box<VelaSessionSnapshot>)`, `RunStarted(RunStartReply)`, `RunCancelled(RunCancelAck)`, `ApprovalSubmitted(ApprovalSubmitAck)`, `PolicyModeSet(Option<GlobalPolicyMode>)`
   - `VelaInbound::Event(VelaEvent)`
     - Carries `delivery_class: EventDeliveryClass`, `trace: TraceContext`, and `kind: VelaEventKind`
     - `VelaEventKind` forwards `RunStarted`, `StepStarted`, `StepFinished`, `RunFinished`, `RunFailed`, `RunCancelled`, `ModelTextDelta`, `ModelThinkingDelta`, `ModelWebSearch`, `ModelCitations`, `ModelToolCallDelta`, `ModelStreamReset`, `ModelRequestFinished`, `ApprovalRequired`, `ApprovalWithdrawn`, `ToolStarted`, `ToolFinished`, and `ToolException` directly

---

## 6. Graceful Shutdown and Error Model

### 6.1 Two-Phase Graceful Shutdown

1. **Default Grace Periods**:
   - `active_grace` defaults to **`5s`**: covers `Tool` Mode B cancel grace (default 3s), `Shell` process-group kill & reap, `Orchestrator`'s final `SessionCommitStep` settlement, and `Gateway` terminal event flushing;
   - `passive_grace` defaults to **`3s`**: allows `Session` to drain its write queue, commit SQLite WAL transactions, and close connections, and allows `Config` to reclaim its background reload thread.
2. **Async Host Anti-Blocking**: `BusRuntime::shutdown_graceful` performs `Condvar` waits and `JoinHandle::join` internally. Async TUI/GUI hosts should exit their async main loop and call `core.shutdown()` from a synchronous context, or invoke it via `spawn_blocking` in Tokio.
3. **`Drop` Fallback**: `VelaCore` tracks an idempotent shutdown flag; if a host drops `VelaCore` without explicitly calling `shutdown()`, `Drop` automatically triggers two-phase shutdown to prevent background thread leaks.

### 6.2 Error Classification

| Error Type | Role | Typical Sources |
|---|---|---|
| **`VelaError`** | Kernel assembly, connection, or generic command call errors | `ConfigReloadError` (startup/reload validation failure), `BusError` (routing/mailbox failure), `SystemError` (Session init IO/Schema error), `SessionTrashError` / `SessionOpError`, `Mcp` (MCP server operation error), unresolvable data dir, workspace resolution failure |
| **`VelaCallError`** | Strongly typed business/boundary errors in `VelaClient` async replies | Carries `VelaCallErrorCode` (`InvalidRequest` / `ShuttingDown` / `SessionBusy` / `SessionNotFound` / `ProfileNotFound` / `ApprovalNotFound` / `InvalidApprovalScope` / `InternalError`), human-readable `message`, and `retryable` hint |
