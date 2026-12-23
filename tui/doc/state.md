**English** | [中文](state.zh.md)

# Vela TUI State Hub Module (`state`) Detailed Design

> **Status**: Finalized (implementation baseline for the `vela-tui` `state` subsystem)  
> **Scope**: `vela-tui` state storage, event reduction, kernel communication, local execution, and config synchronization  
> **Related Baselines**: [TUI Architecture](./architecture.md), [Input Module Design](./input.md), [Main Workspace UI Design & Interaction Spec](./interaction.md), [Initial Welcome Screen Design](./welcome_screen.md), [Inline Shell Design](./inline_shell.md), [Development & Coding Standards](../../doc/coding_standards.md), [vela-core Design](../../core/doc/foundation/core.md), [Public Protocol Contract](../../core/doc/foundation/protocol.md)

---

## 1. Module Role and Design Principles

In `vela-tui`'s **`input` → `state` → `ui(&AppStore)`** unidirectional data flow, `state` is the **only module permitted to mutate state** and the **only module permitted to touch the async kernel and subprocess I/O**, adhering to these core principles:

1. **Functional Core, Imperative Shell (FCIS)**:
   - `handler` is a pure in-memory synchronous state machine: it receives events, mutates `AppStore`, and returns structured side-effect instructions `Vec<StateEffect>` in microseconds—never `.await`ing or blocking on I/O inside the transition path;
   - `core_client`, `local_exec`, and `config_sync` execute side effects asynchronously and feed results and downstream events back into `handler`.
2. **Read-Only Exposure & Lock-Free Dirty Checking**:
   - Exposes only `&AppStore` read-only references to `ui`, and provides `InputContext` to `input` via projection methods;
   - `AppStore` maintains a monotonically increasing `revision: u64` (incremented on every mutation), which `ui::render_loop` compares locally against `last_rendered_revision` to decide whether to redraw, completely eliminating any need for `ui` to write back to `Store`.
3. **Make Illegal States Unrepresentable at Compile Time**: Following [coding_standards.md §6](../../doc/coding_standards.md#L166-L168), session activity states, scene transitions, and overlay stacks are modeled with mutually exclusive `enum`s rather than bags of boolean flags.
4. **Cross-Session State Isolation**: Each root session (`SessionId`) owns an independent `SessionState` (timeline, stream buffer, activity state machine, and symmetric pending queue); switching sessions never interrupts background runs or queue progression.
5. **Strict Kernel Boundary**: Interacts only with `vela_core::{VelaCore, VelaClient, VelaInbound, VelaEventKind, VelaCallError}` and public `vela_protocol` types, never referencing internal implementations under `core/crates/`.

---

## 2. Internal Architecture and Submodule Breakdown

`state` consists of **pure state reduction (`handler` + `commands`) + authoritative store (`store`) + async side-effect executors (`core_client`, `local_exec`, `config_sync`, `fuzzy`, `repo`)**. `StateEngine` orchestrates the async boundary, while `StateEvent` and `StateEffect` encapsulate inputs and side effects respectively:

```mermaid
flowchart TB
    In(["input: InputEvent"]) --> Handler
    CoreIn(["core_client: StateEvent"]) --> Handler
    ExecIn(["local_exec: LocalExecEvent"]) --> Handler
    CfgIn(["config_sync: ConfigSyncEvent"]) --> Handler

    subgraph State["state Module Internal Architecture"]
        direction TB
        Handler["1. handler (Pure Sync Reduction Engine)<br/>Event dispatch · Symmetric queuing · Focus/Overlay transitions · Emit effects"]
        Store[("2. store (Authoritative In-Memory Store)<br/>config · sessions · composer · ui_view · repo · revision")]
        Effects["StateEffect (Structured Side-Effect Instructions)"]

        Handler -->|"Exclusive R/W + revision++"| Store
        Handler -->|"Return instructions"| Effects

        CoreClient["3. core_client<br/>VelaClient session stream & VelaCore RPC"]
        LocalExec["4. local_exec<br/>inline_shell (!cmd)"]
        ConfigMgr["5. config_sync<br/>tui.toml load/merge · /reload validation"]
        RepoProbe["6. repo<br/>git branch/workspace status probe"]

        Effects --> CoreClient
        Effects --> LocalExec
        Effects --> ConfigMgr
        Engine["StateEngine (Async Boundary)"] -->|"Probe on demand after reduction"| RepoProbe
    end

    CoreClient <-->|"VelaCore / VelaClient"| Kernel[("vela-core Kernel")]
    Effects -->|"RunInlineWithTerminal / Quit / ApplyInputConfig"| App(["app Main Loop Shell"])
    Store -.->|"Read-only ref (&AppStore) & InputContext"| UI(["ui / input"])
```

### 2.1 Submodule Responsibilities and Boundaries

| Submodule | Core Responsibilities | Constraints & Boundaries |
|---|---|---|
| **`store`** | Holds `AppStore` (organized into five orthogonal slices: `config`, `sessions`, `composer`, `ui_view`, `repo`) and global `revision: u64`; provides safe incremental write methods (delta accumulation, stream reset, draft stash/restore) and read-only projection `to_input_context(&HitMap)` | Passive data model; events are reduced by `handler` and probe requests recorded by `StateEngine`. Never touches Tokio, terminal, or network |
| **`handler` · `commands`** | Uniformly processes `InputEvent` and `StateEvent` variants (`CoreResponse`, `CoreEvent`, `Management`, `LocalExec`, `ConfigSync`, `RepoStatus`, `Clipboard`, `PathChoices`, `Timer`, etc.), performing state transitions, symmetric queue scheduling, `/` and `!` prefix detection, 12 built-in command routes, and optimistic state rollback, producing `Vec<StateEffect>` | Pure in-memory synchronous computation completing in microseconds; can be driven directly in offline tests without an async runtime |
| **`core_client`** | Encapsulates dual-channel `vela-core` communication:<br/>• **Session stream channel (`VelaClient`)**: `create_session`, `load_session`, `send_message`/`start_run_with`, `cancel_run`, `submit_approval`, `set_policy_mode`, plus continuous `recv()` for downstream events and replies;<br/>• **Management RPC channel (`VelaCore::request_async`)**: `list_sessions`, `list_profiles`, `ModelList`, `ConfigGetModels`, `ConfigEditModels`, `ConfigRefreshPresets`, `reload_config`, `trash_session`, Trash, and MCP/Skill management APIs | Maintains a `request_id -> PendingRequest` correlation table so failures pass exact context back to `handler` for local rollback |
| **`local_exec`** | Includes `pty/`, `shell/`, `completion/`, `change_directory.rs`, `terminal_command.rs` (askpass): spawns `!cmd` PTY subprocesses asynchronously under `working_directory`, streams stdout/stderr line-by-line into `ShellCard`, and supports interactive stdin takeover, `!cd` directory switching, `Tab` completion, and `CancellationToken` cancellation (**no execution timeout**) | Never touches `TerminalGuard` or `input` directly; cleans up handles and stream-reader tasks on subprocess exit |
| **`config_sync` · `fuzzy`** | `config_sync` handles cross-platform `tui.toml` path discovery, layered merging, security filtering, and `/reload` hot validation; `fuzzy` runs `@` fuzzy file scanning via `ignore::WalkBuilder` + `nucleo-matcher` | Syntax or validation errors never overwrite the active valid config; retains old config and emits a top-left Toast diagnostic |
| **`repo`** | Runs `git status --porcelain=v2 --branch` in the background (with fsmonitor and optional locks disabled, 5s timeout), parsing current branch, short `HEAD`, and dirty file count for the footer branch badge | Scheduled on demand by `StateEngine` after each reduction; cache validates results against workspace path and request ID. Never blocks the main loop |

---

## 3. `AppStore` Slice Design

`AppStore` is owned exclusively by the single-threaded main loop and exposed to `ui` and `input` solely via immutable borrow `&AppStore`:

```text
AppStore
├── revision: u64                  # Monotonically incremented on valid state changes; ui compares to skip idle frames
├── config: ConfigSlice            # Frontend config and kernel model/profile catalog snapshots
├── sessions: SessionRegistrySlice # Multi-session metadata, active workspace state machines, stream buffers, and queues
├── composer: ComposerSlice        # Multi-line text editor, approval draft stash, docked completion, and input history
├── ui_view: UiViewSlice           # Scene transitions, focus, sidebar/timeline scroll, modal overlays, and top-left Toast
└── repo: RepoStatusSlice          # Footer git branch/workspace status cache (keyed by directory)
```

### 3.1 `ConfigSlice` (Configuration & Catalog Slice)

- `tui_config: TuiConfig`: Effective merged configuration across `[ui]`, `[input]`, and `[shell]`, plus `language_override: Option<UiLanguage>` and `core_config_revision: Option<u64>`.
- `profiles: Vec<ProfileSummary>`, `models: Vec<ModelDescriptor>`, `providers`, `presets`, and `extensions`: Read-only catalog and config snapshots from `VelaCore` for `/model`, `/provider`, `/skills`, `/mcp`, and status badges.
- `active_override: LocalModelOverride`:
  - `active_profile_id: Option<ProfileId>`, `selected_model: Option<SelectedModel>`, `policy_mode: PolicyMode`.
- `global_policy_mode: Option<PolicyMode>`: Records the global policy mode read from or saved to the kernel. The TUI sends `SetPolicyMode { session_id: None, .. }` to persist user config. When no global mode is set, the TUI displays the selected Profile's mode.

### 3.2 `SessionRegistrySlice` (Multi-Session & Workspace Slice)

- `summaries: Vec<SessionMeta>`: Sorted by most recently updated. The sidebar filters sessions by the current workspace path.
- `active_session_id: Option<SessionId>`: `None` represents the cold-start welcome screen or the blank pending-creation state after `/new`.
- `session_states: HashMap<SessionId, SessionState>`: Each loaded or background-active root session owns an isolated `SessionState` (including `meta`, `shell_cwd`, `sync_status`, `unsaved`, `queued_approvals`, `active_run_metrics`, `divider_notice`, etc.):
  - `timeline: Vec<TimelineItem>`: Timeline render items (`UserMessage`, `AssistantTurn`, `ThinkingBlock`, `WebSearch`, `ToolCallCard`, `ShellCard`), each with a unique `TimelineItemId` and collapse/expand state.
    - **`ShellCard` boundary**: `ShellCard`s produced by `!cmd` **exist only in current TUI session memory** and are not written to `vela-session` persistent history (not replayed after TUI restart). Each card retains a bounded number of lines (dropping oldest lines / keeping head-tail preview beyond threshold to bound memory), **has no execution timeout**, and responds only to user `Ctrl+C` / `Esc` cancellation or natural process exit.
  - `stream: Option<ActiveStreamBuffer>`: Temporary buffer for an in-progress run (`run_id`, `attempt: u32`, `thinking_text`, `assistant_text`, `tool_calls_in_flight`). On `ModelStreamReset`, only the current `attempt` buffer is reset and `attempt` incremented; committed historical steps are unaffected.
  - `activity: SessionActivity` (strongly typed activity state machine):
    - `Idle`
    - `AgentRunning { run_id, step_index: Option<StepIndex>, max_steps: Option<u32>, phase: AgentPhase }` (`AgentPhase` ∈ `Thinking` | `Streaming` | `ToolExecuting`)
    - `WaitingApproval { run_id, step_index, approval: PendingApprovalItem }`
    - `InlineShellRunning { exec_id, item_id, command, started_at }`
  - `queue: TurnQueueState`:
    - `pending: VecDeque<QueuedTurn>` (`Prompt { input: ConversationMessage }` | `InlineShell { command }`, strict FIFO)
    - `paused: bool` (set to `true` when the user interrupts a task with `Esc`/`Ctrl+C`; resumes dequeuing only after user confirmation via `QueueEvent::ResumePaused`)
  - `usage: ContextUsage`: Cumulative/latest `TokenUsage` (from `StepFinished`) and context window percentage.

### 3.3 `ComposerSlice` (Input & Completion Slice)

- `buffer: TextBuffer`: Current multi-line content, cursor position, and read-only mode classification (`Normal` / `SlashCommand` / `InlineShell`).
- `stashed_draft: Option<TextBuffer>`: Losslessly stashes the current input draft upon entering `WaitingApproval`; automatically restores it after approval submission or run cancellation.
- `completion: Option<CompletionState>`: Docked `/` or `@` completion state (`Trigger::Slash` | `Trigger::AtFile`, filter prefix, candidate list, highlighted selection index).
- `file_index: WorkingDirectoryFileIndex`: Workspace file index cache for `@` completion (`root` + full-tree entries `Arc<Vec<_>>` + last scan timestamp + in-flight flag). Keystrokes perform fuzzy scoring and truncation purely in memory, dispatching a background `ScanWorkingDirectoryFiles` rescan only on cache miss or when `FILE_INDEX_TTL` expires. Entries are validated against `root` so switching workspaces never leaks paths from another project.
- `history: InputHistory`: Local circular input history queue and navigation cursor.

### 3.4 `UiViewSlice` (View Control & Notification Slice)

- `scene: SceneState`: `Welcome` | `Transitioning { started_at: Instant }` | `Workspace`.
- `focus: FocusArea`: `Composer` | `Sidebar` | `Timeline`.
- `sidebar: SidebarViewState`: Stores open/closed state, cursor index for the current workspace list, scroll offset, and visible row count. `SidebarViewState::rows` generates session rows for the current workspace. The reducer handles cursor preview and scrolling, while `ui` reports viewport height back via `ScrollExtents.sidebar_visible_rows`. A successful foreground `!cd` switching workspaces resets the old list's cursor, scroll position, and Trash cache.
- `timeline_scroll: ScrollState`: Follows the latest output by default. After scrolling up, `timeline_reading` records the top visible line (and if that line is inside a streaming reply, the reply ID and intra-block line number). When new content wraps or a thinking preview collapses, the offset from the bottom is recalculated from the reading position. Following resumes upon scrolling back to the bottom, submitting a new message, or switching sessions.
- `overlay: Option<ActiveOverlay>`: Single exclusive slot for centered modal overlays (`CommandPalette` | `ModelPicker` | `ModelManager` | `PolicyPicker` | `Extensions` | `SessionActions` | `DetailPreview` | `Help`).
- Additional view/interaction states: `selection`, `composer_scroll`, `viewport`, `terminal_focused`, `shell_password_prompt`, `shell_stdin_exec`, `approval_prompt`, etc.
- `toast: Option<ToastNotification>`: Restrained brief notification in the **top-left corner of the viewport** (`level: Info | Warn | Error`, `message`, `expires_at: Instant`, auto-expiring after `2.5s` by default), used for config warnings, non-fatal `VelaCallError`s, and background session queue-wakeup notices.

---

## 4. `StateEffect` Side-Effect Instructions and Core Workflows

### 4.1 Side-Effect Instructions (`StateEffect`)

After reducing an event, `handler` returns only structured instructions consumed asynchronously by the corresponding executor:

| Target Executor | Instruction Examples | Description |
|---|---|---|
| **`core_client`** | `CreateSession`, `LoadSession`, `StartRun`, `CancelRun`, `SubmitApproval`, `SetPolicyMode`, `EditModelConfig`, `ProbeModel`, `CancelModelProbe`, `RefreshExtensions`, `refresh_management`, `ReloadCoreConfig` | Fully async, non-blocking execution; replies and downstream streams convert back into `StateEvent` |
| **`local_exec`** | `SpawnInlineShell { session_id, exec_id, command, cwd }`, `KillInlineShell(exec_id)`, `SendShellStdin`, `ScanShellCompletions` | Starts/cancels inline commands, sends interactive stdin, and runs Shell Tab completion |
| **`config_sync`** | `ReloadTuiConfig`, `ScanWorkingDirectoryFiles { working_directory }` | Async file scanning/reading without blocking the main loop |
| **`app` Shell** | `ApplyInputConfig(InputConfig)`, `UpdateRenderFps(u16)`, `RunInlineWithTerminal(InlineShellSpec)`, `ReadClipboard`, `CopyText`, `OpenPath`, `ScheduleTimer { kind, at }`, `RequestQuit` | Coordinates terminal modes, clipboard, path opening, frame cadence, Toast expiration wakeups, and two-phase shutdown |

### 4.2 Key State-Transition Loops

1. **Welcome Screen Cold Start & First-Turn Transition**:
   - At startup, first subscribe to `watch_preset_changes`, then call `refresh_management` to read `ConfigGetModels` and `SessionList` in parallel. On preset change notifications, re-query the model view while preserving the current model selection if the runtime config revision is unchanged. Until the user initiates a session, `active_session_id = None` and `SceneState::Welcome` are maintained.
   - On the first Prompt or `!cmd` submission, `CreateSession` allocates an in-memory draft in Core. Upon receiving `VelaReply::SessionCreated`, `SessionState` is initialized and the Prompt or `!cmd` is dispatched. Core persists the session when the first user message is written; drafts that only ran `!cmd` disappear when the process exits.
2. **Symmetric Queuing & Background Session Wakeup Notice**:
   - For any session not `Idle` or with `queue.paused == true`, newly submitted Prompts and `!cmd` are pushed onto that session's `queue.pending` in submission order.
   - Whenever any session naturally returns to `Idle` with `queue.paused == false`, if the queue is non-empty, its head is immediately popped and dispatched.
   - **Background session light notice**: If the popped `SessionId != active_session_id` (the user is viewing another session), `handler` generates a brief top-left Toast in `ui_view.toast` (e.g., `Background session "…" started queued command`), and the left Session sidebar marks that session with an active indicator dot.
3. **Interruption, Pausing, and Approval Locking**:
   - User presses `Esc` / `Ctrl+C` to interrupt: in `AgentRunning`/`WaitingApproval`, emits `CancelRun`; in `InlineShellRunning`, emits `KillInlineShell`; if `queue.pending` is non-empty, sets `queue.paused = true` (and in `WaitingApproval`, losslessly restores `stashed_draft`).
   - On `ApprovalRequired`: switches `activity` to `WaitingApproval` and moves `composer.buffer` into `stashed_draft`; restores the draft immediately after approval submission.
4. **Local Optimistic State Rollback**:
   - If `send_message` / `submit_approval` fails with `VelaCallError` (e.g., `SessionBusy`, `ApprovalNotFound`), `core_client` passes the associated `request_id` context to `handler` to roll back optimistic state (e.g., restoring `Idle` or retracting uncommitted items) and shows a restrained error Toast in the top-left corner.

---

## 5. Engineering Invariants and Offline Testing Strategy

### 5.1 Key Invariants

1. **Strict per-session serialization**: A `SessionState` has at most one `SessionActivity` at any time; `PendingTurnQueue` dequeues only when returning to `Idle` on `RunFinished`/`RunFailed`/`RunCancelled` or `InlineShellExited` with `!paused`.
2. **Microsecond main-loop responsiveness**: `handler` must never perform file I/O, wait on subprocesses, or call synchronous `VelaCore::request`; all time-consuming work goes through async `StateEffect` channels.
3. **Zero-leak read-only projection**: `AppStore` is mutable only inside `handler`; every change that increments `revision` must correspond to a real state update to prevent wasted redraws.

### 5.2 Offline Deterministic Test Matrix

Enabled by FCIS, the full `handler + store` test suite runs without a real terminal or LLM:

- **Symmetric queuing & interrupt-pause**: Construct `AgentRunning` / `InlineShellRunning` sequences to verify strict FIFO execution of mixed Prompts and `!cmd`, automatic dequeue on natural completion, and `paused = true` + `[Enter]`/`[x]` confirmation flow after `Esc`/`Ctrl+C` interruption.
- **Multi-session background isolation**: Interleave events for Session A and Session B to verify Session A's background completion and queue trigger do not cross-contaminate state and properly emit a top-left Toast.
- **Stream reset & approval draft**: Verify `ModelStreamReset` discards only the failed `attempt` buffer while preserving committed steps, and verify `stashed_draft` stashing during `WaitingApproval` and lossless restoration after submission.
- **Error rollback & config hot reload**: Simulate `VelaCallError` and invalid `tui.toml` hot reloads to verify optimistic rollback and lossless retention of the previous valid config.
