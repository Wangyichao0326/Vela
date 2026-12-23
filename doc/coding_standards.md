**English** | [中文](coding_standards.zh.md)

# Vela Development & Coding Standards

> This document defines the Rust development and code quality standards for the Vela project. Aligned with the Core [Overall Architecture Design](../core/doc/architecture.md) and [Common Message Contracts & Domain Protocol](../core/doc/foundation/protocol.md), it fully adheres to the **official Rust Style Guide, Rust API Guidelines, and Clippy best practices**, and imposes hard limits on function size, line width, complexity, and single responsibility.

---

## 1. Toolchain & Version Baseline

- **Rust Version**: Use the latest stable release (as of 2026-12-03, the latest official stable release is **`1.100.1`**; if your local version is older, upgrade with `rustup update stable`).
- **Rust Edition**: Uniformly use **`2024` Edition**.
- **MSRV & Toolchain Pinning**: Provide `rust-toolchain.toml` at the workspace root so local environments and CI use the same `stable` toolchain along with `rustfmt` and `clippy`:

```toml
[toolchain]
channel = "stable"
components = ["rustfmt", "clippy"]
```

---

## 2. Physical Layout, Dependency Boundaries & Module Code Organization

### 2.1 Workspace Dependency Boundaries & File Size

To enforce at compile time the architectural invariant in [core/doc/architecture.md](../core/doc/architecture.md) — **"no direct lateral references between business modules"**:

1. **Cargo Workspace Multi-Crate Isolation**:
   - Base contracts and routing infrastructure live in dedicated crates: `vela-protocol` (layered into `core/`, `domain/`, `contracts/`) and `vela-bus` (pure in-process routing and runtime foundation).
   - Each business module (`config`, `session`, `tool`, `model`, `policy`, `context`, `orchestrator`, `gateway`) is its own crate, **strictly forbidden from depending on one another in `Cargo.toml`**. Only the top-level assembler crate (`vela-core`) wires them together and exposes `vela-protocol` interfaces to the in-process frontend.
   - **Subsystem Domain Isolation**: `core/` (`core/crates/vela-*`, `core/doc/`, `core/e2e/`) and `tui/` (`vela-tui` and `tui/doc/`) sit side by side at the repository root. `tui` and `core-e2e` may only depend on the public facades of `vela-core` and `vela-protocol`, and must never reach into internal `core` implementation modules.
2. **File & Test Size Constraints**:
   - **Production code** in a single `.rs` source file (everything outside `#[cfg(test)]`) is recommended to be **≤ 400 lines**. Split by sub-responsibility when exceeded; thousand-line monoliths are forbidden.
   - **Test lines do not count toward this budget**: Inline `#[cfg(test)] mod tests` and files under `tests/` are measured separately (see `scripts/line_split.sh`). This keeps the 400-line meaning consistent—a single read-through covers the entire implementation of the file.
   - Inline test modules themselves are recommended to be **≤ 200 lines**. When exceeded, first judge whether the file has too many responsibilities or whether the tests should move down to integration tests, rather than moving unit tests out of the main file. **Unit tests are always inlined at the bottom of the file in `#[cfg(test)] mod tests` as the sole convention across the repository**; black-box integration tests go in each crate's `tests/` directory and may only test through the crate root's public API.

### 2.2 Standard Four-Layer Skeleton for Business Crates (Handler-Driven Paradigm)

Per [core/doc/architecture.md](../core/doc/architecture.md) and `core/doc/modules/`, all core business and edge modules mounted on `Bus` follow a unified four-layer skeleton **centered on `handlers/` with `handle.rs` exposed externally**:

```text
core/crates/vela-<mod>/
├── Cargo.toml
├── src/
│   ├── lib.rs              # [Layer 1: Facade Exports] Crate docs, internal module declarations, unified minimal pub use API
│   │
│   ├── handle.rs           # [Layer 2: Module Runtime Shell] <Mod>Handle (may expand to handle/ dir if complex)
│   ├── config.rs           #   <Mod>ModuleConfig and DEFAULT_* constants (vela-config itself uses loader/state)
│   ├── metrics.rs          #   <Mod>MetricsSnapshot and thread-safe <Mod>Metrics
│   ├── service.rs          #   <MOD>_MODULE_ID, spawn_<mod>_module, <Mod>ServiceState (state & lifecycle only)
│   ├── worker.rs           #   (Optional) Background threads / Tokio pool / timers & internal callback Command (IO/timer modules only)
│   │
│   ├── handlers/           # [Layer 3: Core Message Handlers] Modules are built around handlers/, the primary extension point
│   │   ├── mod.rs          #   Provides unified register_handlers(...), mounting sub-handlers by group
│   │   ├── <group_a>.rs    #   A cohesive group of messages (contains register + handle_* + unit tests)
│   │   ├── <group_b>.rs    #   ...
│   │   └── control.rs      #   Control-plane & lifecycle messages (ShutdownSignal / RunCancelNotice, etc.)
│   │
│   └── <domain>/           # [Layer 4: Pure Domain & Backend Impl] Pure logic/storage/adapters/state machines called by handlers
│       ├── mod.rs          #   Port trait definitions and internal re-exports (e.g., SessionStore, ProviderAdapter)
│       └── *.rs
│
└── tests/
    └── *_tests.rs          # Black-box integration tests (depends only on crate root public API + BusRuntime)
```

Fixed responsibilities and hard boundaries per layer:

| Location | Sole Responsibility | Forbidden |
|---|---|---|
| `lib.rs` | Module declarations (`mod` / `pub(crate)` by default) and top-level `pub use` re-exports | No business logic; never expose internal implementation paths via `pub mod` |
| `handle.rs` | Define `<Mod>Handle` (wrapping `mailbox`, `metrics`, and strongly typed convenience methods); may evolve into `handle/` when multiple handles are needed | Must not be embedded inside `service.rs` or `metrics.rs` |
| `config.rs` | Define `<Mod>ModuleConfig`, default constants, and basic parameter validation | Must not mix in extension traits (e.g., Handler/Store traits) or mutable runtime state |
| `metrics.rs` | Define `<Mod>MetricsSnapshot` and thread-safe `<Mod>Metrics` | Must not hold `<Mod>Handle`, business logic, or reverse-depend on `service.rs` |
| `service.rs` | Define `<MOD>_MODULE_ID`, `spawn_<mod>_module`, `<Mod>ServiceState`, and init/`Drop` cleanup | Must not accumulate `handle_*` message logic or route registration boilerplate |
| `worker.rs` | (As needed) Encapsulate internal background threads / Tokio pools / timers and private callback `Command` | The main loop must never block waiting on it; pure non-IO/non-timer state-machine modules should omit this file |
| `handlers/` | Module business core: each sub-file is self-contained with `register(...)` + `handle_*` + unit tests for one message group; `mod.rs` wires them up | Must not pile low-level storage/HTTP/parsing details into handlers; pure computation and low-level IO belong in `<domain>/` |
| `<domain>/` | Pure domain logic, state tables, port traits, and pluggable implementations (e.g., `Store`, `Adapter`, `Transport`) | Must not directly operate `BusRuntime` start/stop lifecycle |

### 2.3 Directory Consolidation & Visibility Rules

1. **Strict Crate-Root Encapsulation**: Internal submodules of a business crate stay private by default (`mod` or `pub(crate)`). Only `lib.rs` re-exports the stable facade via `pub use` (`<MOD>_MODULE_ID`, `spawn_<mod>_module`, `<Mod>Handle`, `<Mod>ModuleConfig`, `<Mod>MetricsSnapshot`, plus necessary extension traits and config/diagnostic types), isolating callers and integration tests from internal file reorganization.
2. **Same-Domain Directory Rule (No Flat Root Clutter)**: Aside from the standard shell files (`lib`, `handle`, `config`, `metrics`, `service`, `worker`), whenever a subdomain splits into **≥ 2** related `.rs` files, they **must be consolidated into a subdirectory `<domain>/mod.rs`**. A single file in `src/` root is only permitted when the orthogonal sub-responsibility is one file **≤ 250 lines**.
3. **Interface & Configuration Separation**: Extension contract traits (such as `ModeAToolHandler`, `SessionStore`, `ProviderAdapter`, `GatewayTransport`) must live in their corresponding domain module (e.g., `registry.rs` or `<domain>/mod.rs`), never inside `config.rs`.
4. **Ownership of Internal Self-Dispatched Callbacks**: Private `Command` types sent back by a module's async worker to its own mailbox (such as `ApplyReloadResult`, `ModeACompleted`, `InitTimeoutTick`) are defined in `worker.rs` (`pub(crate)`) when `worker.rs` exists, or in `service.rs` otherwise, and registered in `handlers/` on the `DeliveryLane::High` priority lane.
5. **Incremental Extension Principle**: When adding external protocols or internal capabilities to an existing module, prefer adding (or extending) a submodule under `handlers/` and registering it in `handlers/mod.rs` to minimize changes to existing code.

### 2.4 Standard Module Layout Reference

> For the complete module code organization paradigm distilled from all 13 `core/crates/` implementations (including `worker.rs` variants, lightweight plugin variants, and runtime collaboration patterns), see [core/doc/module_organization.md](../core/doc/module_organization.md).

| Crate | `handlers/` Split | `<domain>/` & Support Layer | `worker.rs` |
|---|---|---|---|
| `vela-config` | `query.rs`, `reload.rs`, `models.rs`, `control.rs` | `pipeline/`, `validate/`, `model_edit/`, `loader.rs`, `state.rs`, `diagnostics.rs`, `models_dev.rs`, `remote.rs`, `cache.rs` | Shared single-threaded Tokio for config I/O & preset updates |
| `vela-tool` | `execute.rs`, `registry.rs`, `mode_a.rs`, `mode_b.rs`, `control.rs` | `registry.rs`, `dispatch/`, `builtin/` | Tokio worker pool |
| `vela-session` | `session.rs`, `history.rs`, `folder.rs`, `control.rs` | `store/` (`guard.rs`, `memory/`, `sqlite/`) | SQLite single-writer multi-reader thread |
| `vela-model` | `generate.rs`, `model_list.rs`, `config_sync.rs`, `control.rs` | `router.rs`, `transport/`, `adapter/` | Async HTTP Tokio pool |
| `vela-policy` | `check.rs`, `approval.rs`, `config_sync.rs`, `control.rs` | `rules/`, `approval/`, `cache.rs` | Dedicated compute thread (`mpsc`) |
| `vela-context` | `assemble.rs`, `reduction.rs`, `invalidate.rs`, `config_sync.rs`, `control.rs` | `cache/`, `assembler/`, `pending.rs` | Dedicated assembly thread (`mpsc`) |
| `vela-orchestrator` | `run_start.rs`, `step.rs`, `tool_exec.rs`, `subagent.rs`, `skills.rs`, `settlement.rs`, `trash_gate.rs`, `control.rs` | `locks.rs`, `run/` | `InitTimeout` timer thread |
| `vela-gateway` | `inbound.rs`, `outbound.rs`, `connection.rs`, `control.rs` | `routing.rs`, `codec/`, `transport/` | Transport Tokio pool |
| `vela-skill` | `catalog.rs`, `activate.rs`, `control.rs` | `discovery.rs`, `activation.rs` | Scan thread (bounded `sync_channel`) |
| `vela-mcp` | `browse.rs`, `invoke.rs` (dynamic Opcode), `control.rs` | `bridge/` (`lifecycle`, `supervisor`, `client`, `tools`, `content`) | Tokio worker pool |
| `vela-core` | — (Top-level pure library assembler, not a Bus business module) | `lib.rs`, `error.rs`, `metrics.rs`, `prelude.rs`, `config/`, `runtime/`, `client/` | — |

---

## 3. Code Formatting & Column Limit (`rustfmt`)

Strictly follow the official **Rust Style Guide**. All formatting is arbitrated automatically by `cargo fmt`, and CI enforces `cargo fmt --all -- --check`:

- **Hard Column (Line Width) Limit**: **Maximum `100` columns** (`max_width = 100`, including comments and method chains).
- **Indentation & Line Endings**: 4 spaces (no tabs), Unix `LF` line endings throughout.
- **Imports & Layout**: Use standard stable formatting options via `rustfmt.toml` at the repository root:

```toml
edition = "2024"
max_width = 100
tab_spaces = 4
newline_style = "Unix"
use_small_heuristics = "Default"
```

---

## 4. Naming Conventions (Aligned with `RFC 430` & `Rust API Guidelines`)

| Entity | Style | Notes & Examples |
|---|---|---|
| Crate / Module / Function / Method / Variable / Field | `snake_case` | `session_id`, `commit_step`, `http_transport` |
| Struct / Enum / Enum Variant / Trait / Type Parameter | `UpperCamelCase` | `StepRecord`, `ModelFacingError`, `SessionStore` |
| Constant / Static | `SCREAMING_SNAKE_CASE` | `DEFAULT_MAX_STEPS`, `HIGH_WATERMARK_RATIO` |
| **Acronyms** | Treat as regular words; capitalize first letter only | Use `HttpTransport`, `JsonSchema`, `Uuid`; forbid `HTTPTransport`, `UUID` |
| **Ownership / Cost Prefixes** | `as_` / `to_` / `into_` | `as_str(&self)` (zero-copy borrow), `to_summary(&self)` (allocating conversion), `into_inner(self)` (consumes ownership) |
| **Getter / Setter** | No `get_` prefix on getters | Use `fn session_id(&self) -> &SessionId`, not `get_session_id`; use `set_*` for setters |
| **Iterator Methods** | `iter` / `iter_mut` / `into_iter` | Follow standard collection conventions |

---

## 5. Function Constraints: Length, Complexity & Single Responsibility

To keep code readable, testable, and easy to review, explicit upper bounds are enforced on functions:

### 5.1 Hard Metrics for Function Size & Complexity

| Metric | Target | Hard Limit | Enforcement |
|---|---|---|---|
| **Lines per function** | ≤ 50 lines | **≤ 80 lines** | `clippy::too_many_lines` (`too-many-lines-threshold = 80`) |
| **Max line width** | ≤ 100 cols | **≤ 100 cols** | `rustfmt` (`max_width = 100`) |
| **Cognitive complexity** | ≤ 10 | **≤ 15** | `clippy::cognitive_complexity` (`cognitive-complexity-threshold = 15`) |
| **Cyclomatic complexity (branch paths)** | ≤ 8 | **≤ 10** | Manual review & static metric rule; split branches if exceeded |
| **Max nesting depth** | ≤ 3 levels | **≤ 3 levels** | Flatten control flow with early returns, `?`, and `let ... else` |
| **Function arguments** | ≤ 4 args | **≤ 5 args** | `clippy::too_many_arguments` (`too-many-arguments-threshold = 5`); wrap in a parameter struct if exceeded |

> Note: Rust Clippy's built-in metric is **cognitive complexity (`cognitive_complexity`)**, which penalizes deep nesting on top of cyclomatic complexity. Combined with the review rule of "≤ 10 independent branch paths", both prevent logic bloat. Test functions constructing large fixtures may locally use `#[allow(clippy::too_many_lines)]` as needed; production code is **strictly exempt from waivers**.

### 5.2 Single Responsibility Principle (SRP) for Functions

1. **One Function, One Job**: Each function handles a single level of abstraction—split "parameter validation", "pure in-memory state computation/transformation", and "message dispatch or I/O execution" into separate functions. Never mix complex parsing, state mutation, and external calls in one function.
2. **No Boolean Mode Flags**: Do not use `fn process(dry_run: bool, force: bool)` to multiplex mutually exclusive behaviors; split into explicit functions or dispatch via a semantic `enum`.
3. **Extract Repeated Logic Promptly**: When similar logic appears in two or more places (e.g., cross-provider protocol adaptation, batch tool result assembly), extract a shared private helper or drive it with a data lookup table.

---

## 6. Single Responsibility for Types & Modules ("Classes")

In Rust, OOP "class" responsibilities map to **`struct` + `impl`, `trait`, and submodules**, and must follow these design constraints:

1. **No God Structs**:
   - Each `struct` encapsulates one cohesive set of state and its direct operations.
   - **Field Count Control**: A core state struct should have **≤ 8 fields**. If it keeps growing, split it by orthogonal sub-responsibilities (as done across modules: e.g., `Model` splits into scheduling loop + `HttpTransport` + `ProviderAdapter`; `Context` splits into `SessionHistoryCache` + `TokenCalibrator` + `PromptAssembler`).
2. **Enums Over Multiple Booleans for State Machines**:
   - `clippy::struct_excessive_bools` is enabled; stacking `is_init: bool`, `is_running: bool`, `is_cancelled: bool` in a struct is forbidden.
   - Use an `enum` (such as `SessionLockState`, `StepPhase`, `ToolArguments`) so **illegal states are unrepresentable at compile time**.
3. **Interface Segregation (ISP) for Traits**:
   - Each `trait` defines a single orthogonal capability (e.g., `SessionStore`, `ProviderAdapter`, `Transport`), never a kitchen-sink interface with unrelated methods.
4. **Private Fields + Constructors Guarding Invariants**:
   - Structs with business constraints or validation rules must keep all fields private and construct via `new(...) -> Result<Self, ...>` or a type-safe Builder, exposing read-only access through methods.

---

## 7. Rust API Design & Error Handling Best Practices

Fully aligned with the official **Rust API Guidelines**:

1. **Complete Common Traits**:
   - All public data types derive or implement `Debug` by default; types holding secrets/credentials (such as `SecretString`) must manually implement `Debug` with redacted output (e.g., `"***"`).
   - Value-semantic and config types implement `Clone`, `PartialEq`, `Eq`, and `Default` as appropriate.
2. **Borrowing & Slice Generalization**:
   - Prefer `&str` (over `&String`), `&[T]` (over `&Vec<T>`), and `&Path` or `impl AsRef<Path>` (over `&PathBuf`) for read-only parameters.
3. **Prevent Ignored Return Values**:
   - Annotate handles, state guards, or critical return values that are easy to overlook with `#[must_use]`.
4. **Two-Tier Error Handling Iron Law**:
   - **Core & Contract Layers**: Use strongly typed error enums (e.g., `thiserror` deriving `Error`), strictly distinguishing Tier 1 `ModelFacingError` from Tier 2 `SystemError` per [core/doc/foundation/protocol.md](../core/doc/foundation/protocol.md). Error messages **start lowercase with no trailing period**. **Never use `anyhow::Error` in core library code to erase structured error codes** (except when assembling errors at edge CLI startup entry points).
   - **Zero `panic!` in Production Code**: Non-test code must never use `.unwrap()`, `.expect()`, `panic!()`, `todo!()`, or `dbg!()`. All fallible paths must propagate via `?` or return structured errors.
5. **Documentation Comments**:
   - Document all `pub` modules with `//!`, and all `pub` structs/enums/functions/trait methods with concise `///` comments.
   - Include an `# Errors` section when a function can return specific errors or has special preconditions; if local `unsafe` is ever enabled, include `# Safety` and an in-block `// SAFETY: ...` comment.

---

## 8. Concurrency, Non-Blocking & Safety Red Lines (Vela Architecture)

1. **`unsafe` Ban**: The workspace enables `unsafe_code = "forbid"` by default. Low-level system capabilities (such as killing `shell` process groups) should use audited, mature safe crates (e.g., `process-wrap`). Any local exception requires dedicated review and complete `// SAFETY:` proofs.
2. **Never Block the Main Loop Thread**:
   - Inside any `Bus`-mounted module's main loop handler, **never** call `std::fs`, `std::thread::sleep`, synchronous HTTP clients (e.g., `reqwest::blocking`), or blocking channel/lock waits. Offload slow work to the module's internal worker pool or `spawn_blocking`.
3. **Async Lock Discipline**:
   - Never hold a standard library `std::sync::MutexGuard` / `RwLockGuard` across an `.await` point (enforced by `clippy::await_holding_lock`), and keep lock scopes as small as possible.
4. **Unified `Tracing` Observability**:
   - Never use `println!` / `eprintln!` for runtime logging (except CLI stdout rendering channels). Always use structured `tracing` logs correlated with `session_id`, `run_id`, and `step_index`.

---

## 9. Ready-to-Use Project Configuration Templates

### 9.1 `clippy.toml` (Thresholds)

```toml
too-many-lines-threshold = 80
cognitive-complexity-threshold = 15
too-many-arguments-threshold = 5
```

### 9.2 `[workspace.lints]` in Root `Cargo.toml`

```toml
[workspace.lints.rust]
unsafe_code = "forbid"
rust_2018_idioms = { level = "warn", priority = -1 }
missing_docs = "warn"

[workspace.lints.clippy]
# Base and strictness groups
all = { level = "warn", priority = -1 }
pedantic = { level = "warn", priority = -1 }

# Size and complexity constraints (paired with clippy.toml)
too_many_lines = "warn"
cognitive_complexity = "warn"
too_many_arguments = "warn"
struct_excessive_bools = "warn"

# Production reliability and non-blocking safety
unwrap_used = "deny"
expect_used = "deny"
panic = "deny"
todo = "deny"
dbg_macro = "deny"
await_holding_lock = "deny"
await_holding_refcell_ref = "deny"
undocumented_unsafe_blocks = "deny"

# Pedantic noise items exempted per project style
module_name_repetitions = "allow"
```

> Every sub-crate's `Cargo.toml` adds `[lints] workspace = true` to inherit all rules, and CI runs:
> 1. `cargo fmt --all -- --check`
> 2. `cargo clippy --workspace --all-targets -- -D warnings`
> 3. `cargo test --workspace`
