**English** | [中文](module_organization.zh.md)

# Vela Core Module Code Organization Paradigm

> This document summarizes the code organization paradigm, dependency isolation boundaries, 4-layer internal skeleton, and runtime collaboration patterns across all crates of Vela's single-process kernel under `core/crates/`.
> For overall architecture and module boundaries, see [architecture.md](./architecture.md); for engineering coding and quality standards, see [coding_standards.md](../../doc/coding_standards.md).

---

## 1. Crate Role Classification and Dependency Topology

`core/crates/` contains **13 crates** in total. At the Cargo workspace level, a unidirectional dependency DAG enforces the architectural invariant that **direct lateral references between business modules are forbidden**:

```mermaid
flowchart TB
    Proto["1. Shared Contract Layer: vela-protocol<br/>(Zero internal vela-* dependencies)"]
    Bus["2. Message Foundation Layer: vela-bus<br/>(Depends only on vela-protocol)"]

    subgraph Peers["3. Peer Business & Extension Modules Layer (Depends only on vela-bus + vela-protocol, zero lateral dependencies)"]
        direction LR
        CoreMods["Core Business Modules (7)<br/>config · session · tool<br/>model · policy · context · orchestrator"]
        EdgeMod["Edge Access Module (1)<br/>gateway"]
        ExtMods["Standalone Extension Plugins (2)<br/>skill · mcp"]
    end

    Core["4. Top-Level Assembly Facade: vela-core<br/>(Library-only assembler, sole crate aggregating all business & extension crates)"]

    Bus --> Proto
    Peers --> Bus
    Peers --> Proto
    Core --> Peers
    Core --> Bus
    Core --> Proto
```

| Role | Crates | Bus Mounting | Internal `vela-*` Dependency Boundary |
|---|---|---|---|
| **Shared Contract Layer** | `vela-protocol` | None (pure type & trait definitions) | Zero `vela-*` dependencies |
| **Message Routing Foundation** | `vela-bus` | Runtime host itself (`BusRuntime`) | `vela-protocol` only |
| **Core Business Modules** | `vela-config`, `vela-session`, `vela-tool`, `vela-model`, `vela-policy`, `vela-context`, `vela-orchestrator` | `BusRuntime::spawn_module` (with `ShutdownPhase::Passive` or `Active`) | `vela-bus`, `vela-protocol` only |
| **Edge Access Module** | `vela-gateway` | `BusRuntime::spawn_module` (`ShutdownPhase::Active`) | `vela-bus`, `vela-protocol` only |
| **Standalone Extension Modules** | `vela-skill`, `vela-mcp` | `BusRuntime::mount_plugin` (equivalent to `ShutdownPhase::Active`) | `vela-bus`, `vela-protocol` only |
| **Top-Level Assembler** | `vela-core` | None (assembles and hosts `BusRuntime`) | Aggregates all business/extension crates, `vela-bus`, `vela-protocol` |

> **Key Constraint**: `tui`, `core/e2e`, and external integration tests may only program against `vela-core` and `vela-protocol`—never reaching into internal business module crates.

---

## 2. Unified 4-Layer Skeleton (Handler-Driven Paradigm)

Without exception, all core business modules, edge access modules, and standalone extension modules mounted on `Bus` (all 10 peer modules) follow a unified 4-layer code organization paradigm: **"OS-thread-exclusive state + `handlers/` message dispatch + `worker.rs` async offload + `<domain>/` pure domain implementation"**:

```text
core/crates/vela-<mod>/
├── Cargo.toml                  # Depends only on vela-bus, vela-protocol, and domain-specific third-party crates; [lints] workspace = true
├── src/
│   ├── lib.rs                  # [Layer 1: Facade] Crate docs, private mod declarations, minimal pub use re-exports
│   │
│   ├── service.rs              # [Layer 2: Runtime Shell] <MOD>_MODULE_ID, <Mod>ServiceState, spawn_<mod>_module
│   ├── handle.rs               #   <Mod>Handle (wraps MailboxSender & Arc<Metrics>, isolating internal state)
│   ├── config.rs               #   <Mod>ModuleConfig & DEFAULT_* constants (vela-config uses loader/state)
│   ├── metrics.rs              #   <Mod>Metrics (atomic/thread-safe metrics) & <Mod>MetricsSnapshot
│   ├── worker.rs               #   Background executor (dedicated thread / Tokio pool / timer) & high-priority self-callback Commands
│   │
│   ├── handlers/               # [Layer 3: Message Handler Core]
│   │   ├── mod.rs              #   Unified register_handlers(...) aggregating subgroups
│   │   ├── <group>.rs          #   Sliced by capability: register(...) + handle_* + inline #[cfg(test)] unit tests
│   │   ├── config_sync.rs      #   (As needed) ConfigUpdated subscription / startup warmup / config_revision reconciliation
│   │   └── control.rs          #   Control plane & settlement: ShutdownSignal + internal worker completion callbacks (High Lane)
│   │
│   └── <domain>/               # [Layer 4: Pure Domain Logic & Pluggable Backends]
│       ├── mod.rs              #   Port traits, subdomain facade & internal re-exports (>= 2 related files must form a directory)
│       └── *.rs                #   Pure state machines, rule funnels, storage engines, HTTP/SSE transports, MCP bridges, codecs, etc.
│
└── tests/
    └── *_tests.rs              # Black-box integration tests (using only lib.rs public API + BusRuntime)
```

### 2.1 Layer Responsibilities and Isolation Rules

1. **Layer 1: `lib.rs` (Tightly Encapsulated Facade)**
   - Internal submodules default to private `mod` (avoiding `pub mod` to expose internal file paths).
   - Only stable facade items are re-exported via `pub use`: `<MOD>_MODULE_ID`, `spawn_<mod>_module`, `<Mod>Handle`, `<Mod>ModuleConfig` (and `DEFAULT_*`), `<Mod>MetricsSnapshot`, plus a few required extension traits (e.g., `ProviderAdapter`, `ModeAToolHandler`, `EnvSource`) or lightweight helpers (e.g., `vela_skill::mentions`).
2. **Layer 2: Runtime Shell (`service.rs` / `handle.rs` / `config.rs` / `metrics.rs` / `worker.rs`)**
   - **`service.rs`**: Defines the module's unique ID constant `<MOD>_MODULE_ID` and main-loop-exclusive state `<Mod>ServiceState`. `spawn_<mod>_module` constructs the background `Worker` and calls `runtime.spawn_module` (core/edge modules) or `runtime.mount_plugin` (extension plugins like `vela-skill` and `vela-mcp`), completing endpoint binding, state initialization, route registration, and optional startup warmup (e.g., `Policy`, `Context`) inside the init closure.
   - **`handle.rs`**: Exposes a lightweight, cloneable control handle `<Mod>Handle` providing `.mailbox()` and `.metrics()` to external callers or `vela-core` (`vela-config` provides `watch_preset_changes()` to notify frontends to re-query model views; `vela-mcp` wraps connection lifecycle control methods; `vela-skill` additionally provides read-only `catalog()` snapshot access).
   - **`config.rs` & `metrics.rs`**: Keep pure configuration structs and pure observability metrics respectively, without back-dependencies on `service.rs` or business logic.
   - **`worker.rs`**: Offloads blocking disk IO, SQLite transactions, HTTP streaming requests, external MCP connections, subprocess execution, CPU-intensive assembly, or timers out of the module's main loop. Four standard Worker patterns have emerged:

| Worker Pattern | Use Cases | Typical Modules | Key Implementation Traits |
|---|---|---|---|
| **Dedicated OS Thread + `mpsc` Task Queue** | Serial disk R/W, CPU-intensive rule/prompt computation, SQLite R/W separation | `vela-policy`, `vela-context`, `vela-session`, `vela-skill` | Binds endpoints via `OnceLock` or startup args; `Drop` closes `tx` and calls `join()`; `SessionWorker` splits further into single-writer + concurrent reader threads |
| **Dedicated OS Thread + Single-Threaded Tokio** | Serial config R/W, preset refresh, and cache management | `vela-config` | `ConfigWorker` still handles local R/W and shutdown while awaiting HTTP, cancelling transfers when the task channel closes |
| **Embedded Multi-Threaded Tokio Runtime Pool** | High-concurrency external network IO, MCP server supervision, multi-connection transport, concurrent tool execution | `vela-model`, `vela-tool`, `vela-gateway`, `vela-mcp` | Owns a `tokio::runtime::Runtime` (e.g., `ModelWorker`, `ToolWorker`, `GatewayWorker`, `McpWorker`), calling `shutdown_timeout` on `Drop` |
| **Lightweight Timer Wakeup Thread** | Precise timeout notifications such as lock-wait timeouts | `vela-orchestrator` | `InitTimeoutWorker` uses `Mutex` + `Condvar` + `BTreeSet<(Instant, SessionId)>` to post High-Lane callbacks |

3. **Layer 3: `handlers/` (Message Routing & Protocol Adaptation)**
   - `handlers/mod.rs` only aggregates subgroup registrations; concrete messages are split into cohesive files by capability (e.g., `session.rs`, `history.rs`, `folder.rs`; `catalog.rs` and `activate.rs` in `vela-skill`; `browse.rs` and `invoke.rs` in `vela-mcp`).
   - Runtime Opcode registration for dynamic plugins is also consolidated in `handlers/`: e.g., `handlers/invoke.rs` in `vela-mcp` handles `plugin.mcp.invoke` via `bus.register_dynamic_command` + `table.on_dynamic_command`, accessing `worker`, `peers`, and `metrics` from `ModuleContext<McpServiceState>` just like static command handlers.
   - `handlers/control.rs` uniformly handles High-Lane (`DeliveryLane::High`) control messages:
     - `ShutdownSignal` (registered via `table.on_control`): sets `shutting_down`, notifies `worker` to stop accepting or clean up pending requests, and calls `ctx.request_stop()` once in-flight tasks drain;
     - Worker self-callback completions (e.g., `IoTaskCompleted`, `ApplyReloadResult`, `BatchEvaluated`, `AssemblyComputed`, `GenerateCompleted`, `ModeACompleted`): clears `in_flight` tracking and triggers `request_stop()` once shutdown draining finishes.
4. **Layer 4: `<domain>/` (Pure Domain & Backend Implementation)**
   - Follows the **"same-domain directory, anti-bloat single-file"** rule: 2 or more related files are grouped into a `<domain>/mod.rs` subdirectory (e.g., `store/`, `adapter/`, `transport/`, `rules/`, `assembler/`, `run/`, `codec/`, `bridge/`); orthogonal single-file responsibilities <= 250 lines may live directly under `src/` (e.g., `router.rs`, `locks.rs`, `registry.rs`, `routing.rs`, `discovery.rs`, `activation.rs`).

---

## 3. Organization of Non-Bus Foundations and Top-Level Assembler

The three infrastructure crates not mounted as Bus peer business modules are each layered by architectural responsibility:

| Crate | Directory & File Layout | Core Organization Logic |
|---|---|---|
| **`vela-protocol`** | `core/` (`id.rs`, `envelope.rs`, `opcode.rs`, `error.rs`)<br/>`domain/` (`conversation.rs`, `execution.rs`, `model.rs`, `tool.rs`)<br/>`contracts/` (micro-contracts sliced by module, with `config/` and `tool/` further nested) | **Zero business implementation, micro-contract slicing**; `lib.rs` re-exports high-frequency core types, while `contracts` evolve independently per capability |
| **`vela-bus`** | `opcode.rs`, `mailbox/` (`lane.rs`, `inner.rs`, `handles.rs`), `dispatch.rs`, `reply.rs`, `bus.rs`, `runtime.rs` | **Orthogonal split by bus component**; `lib.rs` exposes full bus primitives and `BusRuntime` host capabilities |
| **`vela-core`** | `lib.rs`, `prelude.rs`, `error.rs`, `metrics.rs`<br/>`config/` (`paths.rs`, `mapping.rs`)<br/>`runtime/` (`mod.rs`, `bootstrap.rs`, `shutdown.rs`)<br/>`client/` (`mod.rs`, `types.rs`) | **Library-only assembly & facade layer**: hides `BusRuntime`, `Gateway`, and all `<Mod>Handle`s, exposing only `VelaCore`, `VelaClient`, and `prelude` |

---

## 4. Source Layout Overview Across All Modules

| Crate | Shell & Facade | `handlers/` Routing | `<domain>/` & Domain Support | Background `worker` Pattern |
|---|---|---|---|---|
| `vela-config` | `lib`, `service`, `handle`, `metrics`, `worker` | `query`, `reload`, `models`, `control` | `loader`, `state`, `diagnostics`, `pipeline/`, `validate/`, `model_edit/`, `models_dev`, `remote`, `cache` | `ConfigWorker` (OS thread + single-threaded Tokio) |
| `vela-session` | `lib`, `service`, `handle`, `config`, `metrics`, `worker` | `session`, `history`, `folder`, `control` | `store/` (`guard`, `memory/`, `sqlite/`) | `SessionWorker` (single-writer + concurrent reader threads) |
| `vela-tool` | `lib`, `service`, `handle`, `config`, `metrics`, `worker` | `execute`, `filesystem`, `registry`, `mode_a`, `mode_b`, `control` | `registry`, `dispatch/`, `builtin/` (`workspace/`, `shell/`, `discover_tools.rs`, `web_search.rs`) | `ToolWorker` (multi-threaded Tokio pool) |
| `vela-model` | `lib`, `service`, `handle`, `config`, `metrics`, `worker` | `generate`, `model_list`, `config_sync`, `control` | `router`, `adapter/`, `transport/` | `ModelWorker` (multi-threaded Tokio pool) |
| `vela-policy` | `lib`, `service`, `handle`, `config`, `metrics`, `worker` | `check`, `approval`, `config_sync`, `control` | `cache`, `approval/`, `rules/` (incl. `shell_profiles/`) | `PolicyWorker` (OS thread + `mpsc`) |
| `vela-context` | `lib`, `service`, `handle`, `config`, `metrics`, `worker` | `assemble`, `reduction`, `invalidate`, `config_sync`, `control` | `pending`, `cache/`, `assembler/` | `ContextWorker` (OS thread + `mpsc`) |
| `vela-orchestrator` | `lib`, `service`, `handle`, `config`, `metrics`, `worker` | `run_start`, `step`, `tool_exec`, `subagent`, `skills`, `settlement`, `trash_gate`, `control` | `locks`, `run/` (`state`, `phase`, `settlement`, `subagent`, `working_state`) | `InitTimeoutWorker` (`Condvar` timer thread) |
| `vela-gateway` | `lib`, `service`, `handle`, `config`, `metrics`, `worker` | `connection`, `inbound`, `outbound`, `control` | `routing`, `codec/`, `transport/` (`cli`, `ws`) | `GatewayWorker` (multi-threaded Tokio pool) |
| `vela-skill` | `lib`, `service`, `handle`, `config`, `metrics`, `worker` | `catalog`, `activate`, `control` | `discovery`, `activation` | `Scanner` (OS thread + bounded `sync_channel`) |
| `vela-mcp` | `lib`, `service`, `handle`, `config`, `metrics`, `worker` | `browse`, `invoke` (dynamic Opcode), `control` | `bridge/` (`lifecycle`, `supervisor`, `client`, `tools`, `content`) | `McpWorker` (multi-threaded Tokio pool) |

---

## 5. Cross-Module Runtime Collaboration Patterns

Inspecting the source across all Core modules reveals 5 recurring engineering collaboration patterns:

1. **Main-Loop Exclusive State & Lock-Free Advancement**:
   - `BusRuntime` assigns an independent OS thread to each module, encapsulating `<Mod>ServiceState` inside `ModuleContext<S>` so the main loop has exclusive `&mut S` access. All state transitions and routing lookups execute in a lock-free single thread, avoiding lock contention on the main loop.
2. **Worker High-Priority Self-Callback (`Self-Callback Command`)**:
   - When dispatching a heavy task to `worker.rs`, the main loop assigns a monotonically increasing `dispatch_id` / `job_id` and records it in `in_flight`. Upon completion, the Worker constructs a `pub(crate)` private `Command` defined in `worker.rs` (e.g., `IoTaskCompleted`, `BatchEvaluated`, `AssemblyComputed`, `GenerateCompleted`) and posts it back to its own High Lane via `bus.send_command_to_self` / `DeliveryLane::High`, ensuring settlement notifications are never blocked by normal business queues.
3. **Cross-Module Async Continuation Table (`Continuation / Pending Table`)**:
   - When a module sends a `Command` to another module and must wait for a reply before advancing state, it never blocks the main loop. Instead, it stores the suspended context in a local index table (e.g., `Orchestrator`'s `PendingInit` / `ReplyTargetRoute`, `Gateway`'s `PendingRequest` / `PendingSessionGet`, `Skill`'s `pending: HashMap<MessageId, Activation>`, `Context`'s `PendingAssembles`) and resumes it by `correlation_id` (`MessageId`) or `dispatch_id` when `on_reply` arrives.
4. **Lock-Free Read/Write Isolation via Immutable Snapshots (`ArcSwap` / `watch`)**:
   - Read-heavy, write-rare state uses atomic replacement of immutable snapshots—such as `vela-model`'s `Arc<ArcSwap<ProviderRegistrySnapshot>>`, `vela-skill`'s `Arc<ArcSwap<SkillCatalog>>`, and `vela-config`'s `Arc<ModelPresets>`—ensuring zero blocking for readers during background reloads or rescans.
5. **Two-Phase Shutdown & `in_flight` Drain Loop**:
   - `vela-core` sends `ShutdownSignal` in order from `ShutdownPhase::Active` (policy, tool, model, context, orchestrator, gateway, and plugins) to `ShutdownPhase::Passive` (`Config`, `Session`). Each module sets `shutting_down = true` in `handlers/control.rs`, stops accepting new work, and calls `ctx.request_stop()` to exit its main loop once `in_flight` reaches zero, after which `Worker::drop` reclaims background threads or Tokio runtimes.
