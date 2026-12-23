**English** | [中文](architecture.zh.md)

# Vela TUI Architecture

> **Scope**: This document is the architectural overview for `vela-tui`. Derived from the [Manifesto](../../doc/manifesto.md), [Development & Coding Standards](../../doc/coding_standards.md), [vela-core Top-Level Design](../../core/doc/foundation/core.md), and [vela-protocol Contract](../../core/doc/foundation/protocol.md), it defines technology choices, module boundaries, core workflows, and engineering invariants.  
> For inline `!` commands and symmetric queuing, see [inline_shell.md](./inline_shell.md).

---

## 1. Overall Approach and Technical Stack

`vela-tui` follows a unidirectional data-flow architecture: **Input Listener (`input`) → State Hub (`state`) → Read-Only Polling Renderer (`ui`)**, built on **`ratatui` + `crossterm` (`event-stream`) + `tokio`**. The interactive UI runs in a full-screen workspace (`AlternateScreen`), alongside a non-interactive single-turn mode (`-p/--prompt`, `app/headless.rs`) and configuration/path inspection subcommands (`--check-config`, `--show-paths`).

The core idea is straightforward:

1. **Input only collects and translates (`input`)**: Listens for keyboard, mouse, paste, and terminal resize events, converting them into unified internal events (`InputEvent`) that drive the state module.
2. **State is the single hub (`state`)**:
   - Receives events from `input`, updates local UI state, or sends requests to `vela-core`;
   - **Directly listens to `vela-core`'s downstream event stream** (as well as local command / PTY terminal output), writing all changes into the local **state store (`Store`)**;
   - Exposes a **read-only reference** to `Store` for `ui`.
3. **UI is read-only and polls at display refresh rate (`ui`)**: Holds a read-only reference to `Store`, polls at the display refresh cadence (e.g., 60Hz), and invokes `ratatui` to draw only when state changes or animations are active; it never mutates state or touches I/O or `vela-core`.
4. **Strict kernel boundary**: `vela-tui` interacts only with `VelaCore`, `VelaClient`, and public types in `vela-protocol` exposed by [vela-core](../../core/doc/foundation/core.md). Direct dependencies on internal implementation modules in `core/crates/` are strictly forbidden.

---

## 2. Overall Architecture and Module Breakdown

The system consists of **3 core business modules (each with submodules) + 1 thin assembly shell (`app`)**:

```mermaid
flowchart LR
    TermIn(["Keyboard / Mouse / Paste / Resize"]) --> Input

    subgraph Input["1. Input Listener Module (input)"]
        direction TB
        Listener["listener · Collect raw terminal events"]
        Mapper["keymap / mouse · Translate with focus into internal events"]
        Listener --> Mapper
    end

    Input -->|"InputEvent"| Handler

    subgraph State["2. State Module (state) · Single State R/W Hub"]
        direction TB
        Handler["handler · Event dispatch / focus / symmetric queue state machine"]
        CoreClient["core_client · Holds VelaClient for bidirectional I/O"]
        LocalExec["local_exec · Inline ! subprocesses"]
        Store[("store · Authoritative local state store<br/>(session / composer / activity / ui_view)")]

        Handler -->|"Write changes"| Store
        Handler -->|"Send requests"| CoreClient
        Handler -->|"Execute / switch"| LocalExec
        CoreClient -->|"Listen downstream events, write changes"| Store
        LocalExec -->|"Inline ! output, write changes"| Store
    end

    Core[("vela-core Kernel<br/>(VelaCore · VelaClient)")] <-->|"Send commands / listen event stream"| CoreClient

    Store -.->|"Expose read-only ref (&AppStore)"| RenderLoop

    subgraph UI["3. UI Render Module (ui) · Pure Read-Only Consumer"]
        direction TB
        RenderLoop["render_loop · Poll at refresh-rate cadence"]
        Layout["layout · Workspace / overlay stack"]
        Widgets["widgets & theme · Component drawing / cache / effects"]
        RenderLoop --> Layout --> Widgets
    end

    UI --> Screen(["Terminal Screen (ratatui)"])
```

### 2.1 Core Modules and Submodule Responsibilities

| Module | Submodules | Core Responsibilities | Constraints & Boundaries |
|---|---|---|---|
| **`input`**<br/>External Input Listener | `listener` · `normalize`<br/>`keymap` · `mouse`<br/>`translator` · `engine` | Four-stage input pipeline: async collection and protocol/suspend lifecycle, physical input normalization and transient gestures, scoped compile-time keymap tables and priority routing, and geometric hit-testing translation (see [input.md](./input.md)) | Read-only consumer of `InputContext` and `HitMap`; produces strongly typed `InputEvent`; never mutates `Store` |
| **`state`**<br/>State & Interaction Hub | `store` · `engine` | Domain-sliced in-memory state store: `sessions` (timeline / stream buffers / session activity / FIFO queue), `composer` (input / draft stash / completion), `ui_view` (focus / scroll / overlays / Toast), `config` (`TuiConfig` and catalog caches), and read-only `revision` (see [state.md](./state.md)) | **Single write entry point**; exposes only read-only references externally; no dependency on Tokio or terminal rendering |
| | `core_client` | Holds `VelaCore` and `VelaClient`: sends conversation, approval, cancellation, and session-management requests upstream; continuously listens to `VelaClient::recv()` downstream and translates kernel events into state updates | Async requests go through `VelaCore::request_async` without blocking the main loop |
| | `local_exec` | Executes `!cmd` async PTY subprocesses when `Idle` (`process-wrap` isolated process groups) and writes back to in-memory Shell Cards (no timeout; supports `Ctrl+C` cancellation, stdin takeover, `!cd`, and Tab completion) | Commands requiring foreground auth or `sudo -A` askpass are coordinated by `app` |
| | `handler` · `commands`<br/>`effect` · `events` | Pure in-memory state reduction engine: uniformly handles `input`, `core_client`, `local_exec`, `config_sync`, and built-in commands (12 `/` commands); performs state transitions, symmetric queue scheduling, and emits `StateEffect` while incrementing `revision` | Pure in-memory state transitions; completes in microseconds; never performs blocking I/O |
| | `config_sync` · `fuzzy` · `repo` | Loads and merges cross-platform `tui.toml` (with project-level security filtering), `/reload` local config hot-validation, `ignore::WalkBuilder` + `nucleo-matcher` `@` fuzzy file scanning, and Git repository status queries | On config error, retains old config and shows a top-left Toast without blocking the main flow |
| **`ui`**<br/>Read-Only Polling Renderer | `render_loop` · `engine` | Compares `Store.revision`, active animations, and cursor/Toast phases at display refresh cadence (default 60Hz, configurable or auto-detected) to trigger draws on demand (see [ui.md](./ui.md)) | Skips redundant redraws when idle to prevent wasting CPU |
| | `layout` | Partitions Welcome screen and Main Workspace (top line, Sidebar push-split, timeline, docked layer, dynamic divider, input area, footer badges), composites centered modal overlays, and collects a read-only `HitMap` | Borrows `&AppStore` read-only; returns `HitMap` for the next frame's `input` |
| | `widgets` · `runtime` | Stateless view components and render cache: pixel starfield, `pulldown-cmark` + lazy `syntect` timeline rendering (`RenderCache` incremental cache), Thinking/Tool/Shell summaries, dynamic divider, approval bar, and soft-cursor composer | Holds no business truth; never initiates commands or I/O |
| | `theme` | Single dark semantic tokens (pure black canvas + 256-color fallback), single-focus animation law arbitration, and `tachyonfx` fade-out / Dim Scrim effects | Decoupled from interaction semantics; visual transients stay inside `ui` |

### 2.2 Top-Level Shell and Dependency Boundaries

The top-level entry point (`app/`: `cli.rs`, `files.rs`, `headless.rs`, `logging.rs`, `runner/`, `sudo_prompt.rs`, `terminal.rs`) and shared foundation modules (`contracts/`, `config/`, `i18n/` + `locales/{en,zh}/`, `path_link.rs`) remain ultra-thin with the following responsibilities:
1. Parse CLI arguments and redirect `tracing` logs to daily-rotating files (never polluting `stdout`); cold-start Welcome screen and `/new` inherit the current terminal `cwd` as `working_directory`;
2. `TerminalGuard` (enters/exits `AlternateScreen` and Raw Mode, registers a Panic Hook to restore the terminal) and `SoftCursorBackend` (uniformly draws the soft vertical-bar cursor `│` to avoid conflicts with transparent backgrounds and hardware cursor blinking);
3. Load and merge `tui.toml` into `TuiConfig`, while invoking `VelaCore::boot` to start the kernel (loading `core.toml` and its companion files); version labels `TUI_VERSION` / `APP_VERSION_LABEL` are derived uniformly from `CARGO_PKG_VERSION`;
4. Wire together the `input`, `state`, and `ui` main loop, and on exit perform cleanup followed by two-phase `VelaCore::shutdown()`.

**Dependency rules (unidirectional acyclic)**:
- **Independent shared base**: Cross-module data contracts (`InputEvent`, `InputContext`, `HitMap`) and the full config model (`TuiConfig`, split into `ui` / `input` / `shell`) live in an independent base layer shared acyclically by the three business modules. **`TuiConfig` and `InputConfig` must never be placed inside the `input` module**;
- `ui` depends read-only on `state::store` and shared contracts, with no direct dependency on `input`;
- `input` exposes only a minimal facade (`InputEngine` / `InputTranslator`) to `app` and tests, consumes shared contracts and `InputConfig` read-only, and never writes to `Store`;
- `state` has exclusive write access to `Store`, does not depend on the `input` runtime, and is the only module permitted to interface with `vela-core` and `tokio::process`;
- `input` and `ui` never call each other directly; no module may penetrate internal crates under `core/crates/`.

---

## 3. Core Workflows

### 3.1 Main Loop Scheduling and Refresh-Rate Polling

The main loop runs in a single-threaded async context (`tokio::select!`), coordinating three input sources and a frame-rate ticker:

```mermaid
sequenceDiagram
    autonumber
    participant In as input (Listener)
    participant St as state (Hub & Store)
    participant Core as vela-core (VelaClient)
    participant UI as ui (Refresh Polling)

    par Event-driven writes to Store
        In->>St: InputEvent (Key / Mouse / Resize)
        St->>St: handler updates Store, increments revision
        St->>Core: Send request when needed (e.g. send_message)
    and Continuous kernel & local output listening
        Core-->>St: VelaEvent (TextDelta / ApprovalRequired / RunFinished...)
        St->>St: handler writes Store, increments revision
    end

    loop At system display refresh cadence (e.g. 60Hz / ~16.6ms)
        UI->>St: Poll Store read-only ref (revision changed or animation active?)
        alt Redraw needed
            UI->>UI: ratatui::Terminal::draw(|f| layout::render(f, &store))
            Note over St,UI: High-frequency streaming deltas coalesce within the frame interval; drawn once per frame
            UI->>UI: Update local last_revision
        else Idle & static
            Note over UI: Skip terminal.draw to avoid wasted terminal I/O and CPU wakeups
        end
    end
```

**Why "single-loop `&AppStore` read-only reference + refresh-rate polling"?**
1. **Automatic coalescing of high-frequency streaming deltas**: During LLM token streaming, dozens of updates may arrive within 16ms; `state` writes them to memory and increments `revision`, while `ui` renders one unified frame at the refresh cadence, keeping keyboard and mouse input responsive.
2. **Lock-free and borrow-safe**: Within a single loop, `state` finishes mutating `Store` before `ui` borrows `&AppStore` to draw (cell-grid rendering typically takes `< 1ms`), eliminating cross-thread locking or full-tree deep clones. If future UI complexity warrants moving rendering to a dedicated thread, `state` can simply publish a lightweight double buffer / snapshot (such as `watch` or `ArcSwap`) for the `ui` thread to read, leaving the three-module topology intact.
3. **Refresh rate detection and fallback**: Reads the configured FPS or attempts to probe the system display refresh rate on startup; in environments where physical refresh rate cannot be probed (such as SSH or tmux), it automatically falls back to **60Hz** (configurable by the user).

### 3.2 Conversation and Local `!` Symmetric Queuing Workflow

`state/handler` maintains an independent state machine (`Idle` / `AgentRunning` / `WaitingApproval` / `InlineShellRunning`) and a FIFO `PendingTurnQueue` per session:
- **Immediate execution when idle**: In `Idle`, plain text sends `send_message` via `core_client`; commands starting with `!` spawn an async subprocess via `local_exec` and write results to a Shell Card in the timeline.
- **Symmetric queuing when busy**: Whenever the session is not `Idle`, both new Agent prompts and new `!cmd` commands are pushed onto the same FIFO queue in submission order. Once the active run reaches a terminal state (`RunFinished`/`RunFailed`/`RunCancelled`) or the subprocess exits back to `Idle`, the head of the queue is popped and executed sequentially, preventing concurrent workspace modifications.

### 3.3 Foreground Authentication for Inline Commands

`!cmd` commands that require a foreground terminal are coordinated by `app`. After releasing `EventStream`, `TerminalGuard` exits Raw Mode while preserving the current canvas. Once the command finishes, terminal input and rendering are restored. Commands authenticating via `sudo` askpass can receive the password directly in the input area.

### 3.4 Configuration System: `tui.toml` Location, Loading, and Hot Reload

`vela-core` loads and validates `core.toml`, `providers.toml`, `presets.toml`, and `state.toml`. The [User Config Directory](../../core/doc/modules/config.md#user-config-directory) explains the role of each file. `vela-tui` loads `tui.toml` separately.

1. **Paths and merge precedence** (aligned with cross-platform directory conventions; later overrides earlier):
   - **Built-in defaults** → **User global config** (reads `tui.toml` from the same [system default directory](../../core/doc/modules/config.md#21-layer-roles) as `core.toml`) → **Project workspace config** (`<workspace>/.vela/tui.toml`, optional) → **Environment variable / CLI override** (`VELA_TUI_CONFIG` / `--tui-config`).
   - **Project-level config boundary**: Workspace `.vela/tui.toml` may override visual and interaction preferences (`[ui]`, `[input]`). `[shell]` settings come only from the user-level or explicitly passed config file.
2. **Structural layering (by consumer module)**:
   - `[ui]`: `fps` (default 60), UI language `language`, `animations`, `starfield`, `show_context_usage`, `max_reading_width`, `reading_alignment`, Shell Card collapse line threshold, etc. (no theme switcher; uses a single dark theme);
   - `[input]` & `[input.keymap]`: `mouse_enabled`, `kitty_keyboard_protocol`, submit/newline bindings, `path_link_modifier`, `copy_on_select`, `clipboard_backend`, `double_click_ms`, `wheel_scroll_lines`, and keybinding overrides;
   - `[shell]`: `shell_card_max_lines`, the in-memory line retention cap for `ShellCard`.
3. **Loading, fault tolerance, and consumption**:
   - The standalone config model `TuiConfig` (`ui` / `input` / `shell`) holds only pure data structures and defaults; cross-platform path discovery, layered merging, and security filtering are handled by `state::config_sync`, which writes the result to `Store.config` on startup (syntax errors in `tui.toml` **never block TUI startup**; instead, safe defaults are used with a Toast diagnostic in the status bar);
   - `ui` reads `store.config.ui` directly via `&AppStore`, `input` queries `store.config.input` read-only, and `local_exec` reads `store.config.shell`, with zero extra config channels.
4. **Runtime hot reload (`/reload`)**:
   - When `/reload` is triggered, `state` asynchronously calls `vela_core.reload_config().await` to reload the kernel config and its companion files, while locally reloading and validating `tui.toml`: if valid, it replaces `Store.config` and increments `revision` (synchronizing frame cadence or terminal mouse capture if `fps` or `mouse_enabled` changed); if invalid, it retains the old config and reports the error.

### 3.5 Graceful Shutdown Loop

Upon receiving a quit request or OS signal, shutdown proceeds in the following irreversible order:
1. Stop `input` collection and the `ui` render loop, and clean up any `!` subprocesses still running in `local_exec`;
2. Trigger `TerminalGuard` to exit `AlternateScreen` and Raw Mode;
3. Exit the Tokio async loop, return to synchronous context, and invoke `VelaCore::shutdown()` to execute the two-phase (`Active` then `Passive`) graceful shutdown, ensuring SQLite WAL is safely flushed to disk.

---

## 4. Error Handling and Degradation Strategy

| Error Layer | Typical Scenarios | Handling & UI Feedback |
|---|---|---|
| **Business / Interaction Rejection (Recoverable)** | `VelaCallError` (e.g., `SessionBusy`, `ApprovalNotFound`), non-zero `!cmd` exit code or timeout | **Session continues uninterrupted**. `!cmd` faithfully renders its exit code in the Shell Card; business errors roll back local optimistic state and show a restrained hint in the status bar |
| **Local Capability Partial Failure (Isolatable)** | Inline command launch failure, or syntax error when reloading `tui.toml` / `core.toml` (`VelaError::Config`) | Inline command launch errors are displayed in the Shell Card. Failed config reloads keep the active valid config and show a diagnostic hint |
| **Host Fatal Error (Must Exit)** | `VelaCore::boot` failure, terminal device disconnected, `VelaClient` channel permanently closed | Restore terminal raw mode and screen first, then run `VelaCore::shutdown()` to flush state, print diagnostics to `stderr`, and exit |

---

## 5. Core Engineering Invariants

1. **Single writer for state, UI always read-only**: Any mutation to `Store` may occur only inside `state`; `ui` borrows `&AppStore` read-only and must never perform I/O, mutate business state, or call `vela-core` directly on the render path.
2. **Main loop never blocks**: `state/handler` must never perform synchronous file/network I/O, block on subprocesses, or hold locks across `.await`; external async commands run in separate tasks, and `VelaCore` queries use `request_async`.
3. **Strict per-session serialization**: A given `SessionId` is in at most one active state at any time; prompts and `!cmd` submitted while not `Idle` are strictly FIFO-queued and never interleave concurrently.
4. **Exclusive foreground auth input**: Release `EventStream` before handing the terminal to an inline command; restore input protocols and redraw the canvas once the command finishes.
5. **Terminal restoration and kernel shutdown guaranteed**: Both normal exit and panics must restore the terminal first and complete `VelaCore::shutdown()` before process exit.
6. **Coding red lines**: Strictly enforce repository-wide `unsafe_code = "forbid"` and `unwrap_used/expect_used/panic = "deny"`, keep individual `.rs` files compact (recommended `≤ 400` lines), and group multi-file domains into subdirectory modules.

---

## 6. Offline Deterministic Testing

Thanks to the unidirectional `input -> state -> ui(&Store)` topology, tests can feed constructed `InputEvent` and kernel event sequences directly into `state/handler` to verify state transitions, then pass the read-only `&AppStore` to `ui` + `ratatui::TestBackend` for cell-grid snapshot assertions—completely decoupled from real terminals and LLM networks.

---

## 7. Companion Documentation Index

| Document | Role |
|---|---|
| [doc/manifesto.md](../../doc/manifesto.md) | Design manifesto and core values |
| [doc/coding_standards.md](../../doc/coding_standards.md) | Rust development standards, file size limits, and static analysis baseline |
| [core/doc/foundation/core.md](../../core/doc/foundation/core.md) | `vela-core` in-process host interface and two-phase shutdown specification |
| `tui/doc/architecture.md` | This document: overall Vela TUI architecture and workflows |
| [tui/doc/welcome_screen.md](./welcome_screen.md) | Initial welcome screen spec (starfield background, input positioning, footer badges, transition) |
| [tui/doc/inline_shell.md](./inline_shell.md) | Inline `!` command execution (PTY/stdin, `!cd`, Tab completion, `sudo` prompts) |
| [tui/doc/interaction.md](./interaction.md) | Main workspace UI, borderless typography, dynamic divider, and interaction spec |
| [tui/doc/input.md](./input.md) | `input` module (four-stage pipeline, scoped routing, protocol lifecycle, mouse hit-testing, config) |
| [tui/doc/state.md](./state.md) | `state` module (FCIS state reduction, `AppStore` slices, dual kernel channels, local execution) |
| [tui/doc/ui.md](./ui.md) | `ui` module (read-only render pipeline, `pulldown-cmark` adapter, incremental cache, snapshot tests) |
| [tui/doc/commands.md](./commands.md) | `/` slash commands and `Ctrl+K` command palette (unified registry, built-in commands, state constraints) |
