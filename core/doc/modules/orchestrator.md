**English** | [中文](orchestrator.zh.md)

# Orchestrator Module Detailed Design

The orchestrator excludes hidden or removed entries before normal approval, preserving the original order for errors. Sub-sessions may use `files` and `shell`; their prompt requires read-only `shell` usage and forbids editing or further delegation.

> This document is a companion module design to [Architecture Overview](../architecture.md) and [Common Message Contracts and Domain Protocol](../foundation/protocol.md). It defines the responsibility boundaries, non-blocking Step state machine, message contracts, session serial lock, side-effect-bounded cancellation finalization, and lightweight `WorkingState` maintenance mechanism of Vela's single-layer execution coordinator (`Orchestrator`).

`files` and normal tools are queued in their original invocation order. The orchestrator preserves the original plan, chaining Tool compilation, Policy adjudication, and restricted Tool execution. The internal `PreflightFilesystem` only validates permissions.

The orchestrator checks remaining Step capacity before approval and allocates body budgets per call. The current Run holds an exclusive single-use resume handle, retained across steps and invalidated upon mode switching or Run completion.

`edit` and similar operations are dispatched after the current step's `InProgress` record is written. Upon cancellation or mode switching, it waits for the actual outcome of in-flight edits and preserves partial commit information. Mode switching resets version markers.

---

## 1. Module Positioning and Design Principles

`Orchestrator` is the **single-layer Step state machine master controller** in the Vela kernel that drives single-turn conversation execution. Mounted on `Bus` as a peer business module, it does not directly handle persistence, context assembly, model requests, permission checks, or tool execution; instead, it coordinates peer modules through standard `Command / Reply` messages to advance each step at a predictable pace while uniformly enforcing concurrency locks, step limits, and mid-run cancellation.

### Responsibility Boundaries

- **Responsible for**:
  1. **Session serial gating**: Maintaining the active session lock table to ensure at most one active `Run` executes per `session_id` at any time, while different sessions run concurrently by default.
  2. **Explicit Step state machine progression**: Driving the single-turn loop through "input persistence → context assembly → model inference → (if tools exist) branching (ordinary tools batch-approved then executed serially; read-only `worker` / `delegate_task` delegations, fresh or resumed, bypass approval and `Tool` to spawn child Runs in parallel, while `worker` with `mode = "write"` enters the serial queue) → atomic Step commit".
  3. **Run-level config freezing and priority resolution**: Resolving and freezing `ProfileSnapshot` at startup in the order `RunStart.profile_id` > `SessionMeta.default_profile_id` > `Config.core.default_profile`.
  4. **Step limits**. Every run respects `ProfileSnapshot.max_steps`. Hybrid read-only workers also check investigation budgets between steps and reserve a final step for reporting.
  5. **Mid-run cancellation and history validity finalization**: Prioritizing `RunCancel` / `Shutdown`, deciding based on the "whether tool side effects have occurred" boundary whether to discard the half-step or pad and persist a cancelled `StepRecord`, cascading cancellation to all in-flight child Runs, and then releasing the session lock.
  6. **Lightweight task progress card maintenance**: Maintaining a lightweight `WorkingState` in memory keyed by `run_id`, updating it with each step's results and passing it into the next `ContextAssemble`.
- **Not responsible for**:
  - Persisting conversation history (owned by `Session`);
  - Assembling prompts, observation masking, or summary compaction (owned by `Context`);
  - Caching or forwarding partial streaming text (streamed directly from `Model` to `Gateway`);
  - Evaluating permission rules or suspending for approval (owned by `Policy`);
  - Directly executing normal tools or recursively nesting its own state machine (single-layer `SubAgent` collaboration creates child sessions directly and drives them as ordinary child `RunState`s; child Runs are forbidden from spawning further delegations).

### Core Design Principles

1. **Explicit state machine, not pure event chaining**: The main flow advances unidirectionally after `Orchestrator` receives explicit `Reply` messages for module `Command`s, ensuring strict control over step boundaries, persistence ordering, and lock release.
2. **Fully non-blocking main loop**: `Orchestrator` owns a dedicated OS thread and dual-lane mailbox, returning immediately after dispatching async commands to consume the next message; `RunCancel` and `Shutdown` travel on the priority lane to preempt at any time.
3. **Validate before issuing Run IDs to avoid spin-lock disorder**: `RunStart` first intercepts concurrent requests with an in-memory placeholder lock, and only allocates a formal `run_id` after `SessionLoad` and `ConfigGetProfile` succeed. A root Run waits for `SessionAppendUserMessage` to acquire write ownership and persist the input before replying and broadcasting `RunStarted`.
4. **Side-effect-bounded cancellation finalization**: Cancellations before entering tool execution discard the unfinished draft directly; once any `ToolExecute` has been dispatched, `Orchestrator` waits for in-flight tools to cancel and return, then pads and persists a complete `StepRecord`—never leaving dangling `tool_call`s.

---

## 2. Internal Architecture and Non-Blocking Model

Following the [bus.md](../foundation/bus.md) specification, `Orchestrator` owns a dedicated OS thread and dual-lane mailbox, managing multiple concurrent `Run`s across different sessions via in-memory state tables:

```mermaid
flowchart LR
    Bus["Bus Dual-Lane Mailbox"] -->|"Priority lane: RunCancel / Shutdown"| Loop["Orchestrator Main Loop Thread (In-Memory State Machine)"]
    Bus -->|"Normal lane: RunStart / Module Async Replies / Internal Timeout Callbacks"| Loop

    Loop -->|"Mutex gate: session_id -> SessionLockState"| Locks["SessionLocks (PendingInit / Active)"]
    Loop -->|"State tracking: run_id -> RunState"| Runs["ActiveRuns (Step State Machine · WorkingState · CancellationToken)"]
    Loop <-->|"Register / Trigger RunStart init lock timeout"| Timer["Lightweight InitTimeout Scheduler (Dedicated Timer Thread)"]
    Loop -->|"Dispatch async Command / Broadcast Run* & Step* Events"| BusOut["BusHandle"]
```

Responsibilities of internal components:

| Component | Positioning and Responsibilities | Concurrency and Thread Boundaries |
|---|---|---|
| **Main loop thread** | Consumes priority/normal lane messages; drives all in-flight `RunState` state machines; handles initialization, cancellation, and graceful shutdown | Exclusive consumer of the `Bus` mailbox; each callback completes in microseconds in memory |
| **`SessionLocks`** | Maintains `session_id -> SessionLockState` (`PendingInit` startup validation placeholder, `Active(run_id)`, or `Deleting` exclusive deletion gate) | Exclusive read/write on the main loop thread; lock-free concurrency isolation |
| **`ActiveRuns`** | Stores frozen config, accumulated usage, cancellation token, lightweight `WorkingState`, and current step in-flight context per `run_id` (bounded by global `max_active_runs`) | Exclusively maintained by the main loop thread; cleaned up immediately upon terminal finalization |
| **Lightweight `InitTimeout` scheduler** | Guards only `RunStart` `PendingInit` lock acquisition timeout (`core.init_timeout_secs`), posting `InitTimeoutTick { session_id, generation }` to `Orchestrator`'s priority lane upon expiry; does not govern Run execution duration | Independent lightweight timer thread decoupled from the main loop, used solely for timed wakeups |

---

## 3. Message Contracts (Command and Event)

Following the capability micro-contract principles in [protocol.md](../foundation/protocol.md), this section defines inbound `Command`s handled by `Orchestrator`, outbound collaborative `Command`s, and broadcast outbound `Event`s.

### 3.1 Inbound Commands

#### `RunStart` (Start a Single-Turn Execution)

Sent by `Gateway` to request starting a new Agent execution on the target session (single-layer `SubAgent` child Runs are spawned directly inside `Orchestrator` without going through `Bus` via `RunStart`).

```text
RunStart (Command)
├── session_id: SessionId                // Target session ID
├── input: ConversationMessage           // User input (role must be User)
├── profile_id: Option<ProfileId>        // Optional Profile for this turn (highest priority)
├── policy_mode: Option<PolicyMode>      // Optional override for the selected Profile's permission mode this turn
├── root_session_id: Option<SessionId>   // Explicit root session ID; defaults to SessionMeta.root_session_id
└── parent_run_id: Option<ParentRunId>   // Optional parent run ID (reserved; SubAgent is injected directly by Orchestrator)
```

**Reply (`Result<RunStartReply, SystemError>`)**:

```text
RunStartReply
├── run_id: RunId                        // Formally allocated unique run identifier for this turn
├── session_id: SessionId
├── root_session_id: SessionId
└── resolved_profile_id: ProfileId       // Effective ProfileId after three-tier priority resolution
```

> **Acceptance and validation order**: Upon receiving `RunStart`, `Orchestrator` synchronously checks `SessionLocks` (returning `SystemError::SessionBusy` immediately if hit); on pass, it writes a `PendingInit` placeholder lock and asynchronously queries `SessionLoad` and `ConfigGetProfile`. Once all validations pass, it allocates `run_id` and inserts the formal `RunState` into `ActiveRuns`. A root Run replies `RunStartReply` and broadcasts `RunStarted` only after successfully committing the initial input; if any pre-check fails (e.g., `SessionNotFound`, `ProfileNotFound`, `BusError`), it immediately removes the placeholder lock and replies with the corresponding `SystemError`.

#### `SetPolicyMode` (Dynamically Adjust Permission Mode)

This command takes `policy_mode` and an optional `session_id`. When a session is specified, it updates the task currently starting or running in that session. When omitted, it persists user-level `[core].policy_mode` and updates all active runs with the selected mode. Pending tool approvals are re-evaluated.

When a new turn starts, the mode is resolved in the order `RunStart.policy_mode`, global mode, Profile mode; if none are set, it defaults to `WorkspaceAuto` (`PolicyMode::default()`). Sub-agents remain constrained by the parent run and the configured sub-agent Profile; hybrid `Worker` children use their own system prompt and retain the parent policy mode and step limit. The model route, optional `thinking_effort`, and tool permissions are resolved for each delegation.

#### `RunCancel` (Cancel a Specified Run)

Sent by `Gateway` (or internal shutdown/cascade management) **via `Orchestrator`'s priority lane** to ensure immediate delivery even under high load (parent-to-child cascade cancellation is triggered directly in memory by `Orchestrator`'s main loop).

```text
RunCancel (Command, priority lane)
├── run_id: RunId
└── reason: CancelReason                 // UserRequested | ParentCancelled | Timeout | SystemShutdown | SystemError
```

**Reply (`Result<RunCancelAck, SystemError>`)**:
- If the target `run_id` is active (or in the startup initialization finalization window): immediately triggers its `CancellationToken`, marks cancellation state, and returns `Ok(RunCancelAck { accepted: true })` (the actual terminal state is determined by the `RunCancelled` event broadcast after async finalization).
- If `run_id` has already finished or does not exist: idempotently returns `Ok(RunCancelAck { accepted: false })`, not treated as a system error.

#### `RunListActive` (Query Currently Active Runs)

Called by `Gateway` on client reconnect (`session.get`), returning the list of currently executing active `run_id`s, their `StepPhase`, `step_index`, `policy_mode`, and `parent_run_id` under the specified `root_session_id` (or `session_id`); returns an empty list if no Runs are active.

#### `PreflightFilesystem`

A workspace plan preflight command initiated by `Gateway` or the control plane to validate and compile the current operation plan.

#### `SessionTrash` / `FolderTrash` (Lock-Protected Deletion Gate)

Sent by `Gateway` to `Orchestrator` when handling `session.delete` / `folder.delete` (no longer querying `RunListActive` first and calling `Session` directly):
- **`SessionTrash { session_id }`**: Atomically checks `SessionLocks` for the target session and its derived child sessions inside the main loop—if any has `PendingInit` / `Active` / `Deleting`, returns `SystemError::SessionBusy` immediately; otherwise sets `SessionLocks[session_id] = Deleting`, forwards `SessionDelete` to `Session` to persist the soft delete, and removes the placeholder lock afterward.
- **`FolderTrash { folder_id }`**: First queries the set of active sessions under the folder and verifies none of their `SessionLocks` have running tasks (while briefly blocking new `RunStart`s from slipping through), places `Deleting` placeholder locks on all of them, forwards `FolderDelete` to `Session`, and releases all placeholder locks after persistence.

#### Control-Plane Message Handling

- **`Shutdown` (Priority lane, Phase 1 of two-phase shutdown)**: Dispatched by `BusRuntime`. Stops accepting new `RunStart` requests (returning `BusError` / shutdown rejection directly), triggers `CancelReason::SystemShutdown` across all `ActiveRuns` for safe finalization; once all in-flight `Run`s complete legal cleanup of their current Step, receive their final `SessionCommitStep` confirmation, and release their locks, it stops the timer and exits the main loop (passive modules like `Session` are shut down in Phase 2).

---

### 3.2 Outbound Collaborative Commands

`Orchestrator` coordinates the following modules via point-to-point async `Command`s, and subscribes to `GlobalPolicyMode` events (global policy mode changes) and `ConfigUpdated` events (to refresh hybrid routing via `ConfigGetHybrid`) broadcast by `Config`:

| Target Module | Outbound `Command` | Invocation Timing and Consumption Notes |
|---|---|---|
| `Session` | `SessionCreate` | When a parent Run triggers `SubAgent` delegation, directly requests creating an independent child session inheriting `root_session_id` and `working_directory` |
| `Session` | `SessionLoad` | Loads `SessionMeta` at startup to validate session existence and workspace |
| `Config` | `ConfigGetProfile` | Resolves `ProfileId` via three-tier priority at startup (including child Run initialization), fetching and freezing `ProfileSnapshot` for the turn |
| `Config` | `ConfigGetHybrid` | Pulled after `ConfigUpdated` reports a `Hybrid` / `Core` / `Providers` change; the newer `HybridSnapshot` decides the `SessionRole` and child routes of Runs started afterwards |
| `Config` | `ConfigSetPolicyMode` | Persists/synchronizes `core.policy_mode` in response to global `SetPolicyMode` |
| `Skill` | `PrepareSkills` / `SkillUpdateModes` | Prepares/activates skills for the turn at startup or when the model calls `activate_skill`; notifies `Skill` to recalculate pending activations on mode change |
| `Session` | `SessionAppendUserMessage` | Persists the turn's `input` (or child Run's task instruction) before entering the Step loop, obtaining the baseline `seq` |
| `Context` | `ContextAssemble` | Passed at the start of each step with `session_id`, frozen `ProfileSnapshot` (including `config_revision`), `expected_seq`, just-committed `committed_delta`, current `WorkingState`, `last_usage`, `last_usage_seq`, `is_final_step`, the run's `role` and `allow_write`, and `CancellationToken` |
| `Model` | `ModelGenerate` | Initiates inference with `ModelVisibility::UserFacing`, passing through `config_revision` and `model_input.allow_hosted_web_search`; `Model` decides whether to inject native search based on search config and model capabilities. Successful `web_search` calls count internal model usage toward Run totals while keeping main model context stats separate. Returns `assistant_message`, `usage`, `finish_reason` |
| `Policy` | `PolicyCheck` / `AuthorizeFilesystem` / `PolicyUpdateModes` | Submits normal tool calls or workspace plans returned by the model for adjudication; notifies `Policy` to re-evaluate pending approvals on policy mode changes |
| `Tool` | `ToolExecute` / `CompileFilesystem` / `AdmitFilesystem` / `ExecuteFilesystem` | Serially executes approved ordinary tools, or drives the compilation, admission, and execution pipeline for `files` / `edit` plans (all delegation tools are handled by `Orchestrator`) |
| `Session` | `SessionCommitStep` | Persists `StepRecord` for text-only replies, **upon completion of normal tools or parallel child Run finalization (in-place update by `(run_id, step_index)`)**, or after mid-run cancellation with side effects; refreshes `last_usage_seq` upon final completion |
| `Session` | `SessionFinishRun` | Called when any `Run` reaches a terminal state (`Completed` / `Failed` / `Cancelled`) after history is committed and before releasing the lock, persisting the turn's `RunOutcome` summary for reconnect queries |
| `Session` | `FolderList` / `SessionList` / `SessionDelete` / `FolderDelete` | `FolderTrash` gate enumerates and locks active sessions under the folder before safely forwarding soft-delete commands |

> **Cancellation broadcast coordination**: When `Orchestrator` receives `RunCancel` and triggers `CancellationToken`, in addition to interrupting downstream async executors via the shared token, it also broadcasts/forwards cancellation notices for the corresponding `run_id` over the priority lane to modules holding pending state (`Context`, `Model`, `Policy`, `Tool`), ensuring any waiting state (such as suspended human approvals) is cleared immediately.

---

### 3.3 Outbound Events

Broadcast non-blockingly via `Bus` for real-time UI push by `Gateway` and consumption by side-channel modules such as auditing and billing:

| Event Name | Core Fields | Trigger Timing and Semantics |
|---|---|---|
| **`RunStarted`** | `session_id`, `root_session_id`, `run_id`, `parent_run_id`, `parent_tool_call_id`, `profile_id` | For child Runs, `parent_tool_call_id` points to the delegating parent tool call; left empty for normal Runs |
| **`ToolStarted` / `ToolFinished`** | `tool_call_id`, `tool_name`, argument or result summary | Each delegation call (`delegate_task` / `worker`) broadcasts a start event when the parent Step enters tool execution, and a separate finish event when its result is finalized. Workspace calls broadcast a start event upon approval when entering execution, and the scheduler broadcasts a finish event once the final result is determined. Preflight rejections and un-dispatched cancellations broadcast only the finish event |
| **`StepStarted`** | `step_index: u32`, `max_steps: u32` | Broadcast before initiating `ContextAssemble` for each step, enabling the frontend to display step progress (e.g., `Step 3/20`). `max_steps` is the effective current ceiling: for read-only workers it is `min(profile.max_steps, budget)`, so it can shrink once the investigation budget is reached and increase by one for an empty-report recovery step |
| **`StepFinished`** | `step_index: u32`, `has_tool_calls: bool`, `usage: TokenUsage`, `status: Complete \| Cancelled` | Broadcast after the final `StepRecord` (`Complete` / `Cancelled`) is successfully persisted (`InProgress` is not broadcast) |
| **`RunFinished`** | `outcome: RunOutcome::Completed { total_steps, total_usage, finish_reason, truncated }` | Broadcast after the model returns valid closing text and both `Session` commit and `SessionFinishRun` succeed (`truncated = true` indicates truncation due to `FinishReason::Length`; for child Runs, also writes the final text back to the parent Run in `Orchestrator` memory and wakes it) |
| **`RunFailed`** | `outcome: RunOutcome::Failed { error: SystemError, total_steps }` | Broadcast upon encountering any Tier 2 `SystemError` (including `MaxStepsExceeded`) and safely releasing the lock |
| **`RunCancelled`** | `outcome: RunOutcome::Cancelled { reason: CancelReason, total_steps }` | Broadcast after cancellation finalization completes, history validity is guaranteed, and the session lock is released |

> Note: The `TraceContext` of all event envelopes above is populated by `Orchestrator` with `session_id`, `root_session_id`, `run_id`, `parent_run_id`, and current `step_index` (filled by phase for Run-level start/end events), ensuring stateless tree routing in [gateway.md](./gateway.md#L150-L163) delivers accurately with zero extra state.

---

## 4. Core Mechanisms Detailed Design

### 4.1 Startup Validation, Three-Tier `ProfileId` Resolution, and Placeholder Lock

To guarantee both "no concurrent request bleed-through" and "no dirty `run_id` generated for invalid sessions/configs", `RunStart` initialization is divided into 4 deterministic phases:

1. **Entry preflight, global concurrency cap, and placeholder lock (with init timeout)**:
   - Validate `input.role == MessageRole::User`, input contains valid text or image (`has_text() || has_image()`), and no `FolderTrash` gate currently holds the session;
   - Check `ActiveRuns.len() + pending_inits >= core.max_active_runs`: if exceeded, immediately reply `Err(SystemError::SessionBusy)`;
   - Query `SessionLocks`: if `session_id` already has `PendingInit`, `Active(_)`, or `Deleting`, immediately reply `Err(SystemError::SessionBusy)` to `RunStart`; otherwise register `SessionLocks[session_id] = PendingInit` and set a fallback timeout for initialization (e.g., `10s`) to prevent permanent stale locks from dropped messages.
2. **Load session and resolve config priority**:
   - Send `SessionLoad { session_id, view: LoadView::Effective }` (lightweight fetch of `SessionMeta` to validate existence and workspace info; returns `SessionNotFound` if missing or trashed);
   - Determine the requested `ProfileId` in **3-tier priority order (highest to lowest)**:
     1. `RunStart.profile_id` (explicitly specified by user/caller for this turn);
     2. `SessionMeta.default_profile_id` (default profile bound to the session itself);
     3. `None` (delegated to `ConfigGetProfile` to fall back to `Config.core.default_profile`).
   - Send `ConfigGetProfile { profile_id }` to fetch and freeze `ProfileSnapshot`.
3. **Persist initial user input and issue Run ID**:
   - If either of the previous two steps fails, immediately remove the `PendingInit` lock and reply with the corresponding `SystemError` (`SessionNotFound` / `ProfileNotFound` / `BusError`).
   - Once all validations pass, allocate a globally unique `RunId`, upgrade `SessionLocks[session_id]` to `Active(run_id)`, create `RunState` in `ActiveRuns` (initial `step_index = 1`, construct lightweight initial `WorkingState`), and hold the caller's reply handle.
   - Then send `SessionAppendUserMessage` to persist the turn's user input and record the returned `seq`; on `SessionBusy` or write failure, release local locks and return the error directly to the caller. On success, reply `Ok(RunStartReply)`, broadcast `RunStarted`, and formally enter Step 1 `ContextAssemble` with `expected_seq = seq` and `committed_delta`.

> **Extreme race protection**: If system `Shutdown` arrives while `RunStart` is in `PendingInit` before replying, `Orchestrator` immediately replies with a shutdown error to the pending `RunStart` and removes the placeholder lock.

---

### 4.2 Single-Step State Machine, Mixed Tool & SubAgent Scheduling, and `max_steps` Boundary

The progression phases (`StepPhase`) inside `RunState` follow strict unidirectional state transitions:

```text
StepPhase
├── AppendingUserInput                     // Waiting for SessionAppendUserMessage reply
├── PreparingSkills                        // Waiting for Skill module to finish turn skill preparation
├── AssemblingContext                      // Waiting for ContextAssemble reply
├── GeneratingModel                        // Waiting for ModelGenerate reply
├── CheckingPolicy { assistant_msg, usage } // Waiting for PolicyCheck reply for the ordinary tool batch (skipped when no ordinary tool exists)
├── ExecutingTools {                       // Grouped scheduling of tool_calls[0..N]: serial queue for ordinary tools, workspace plans, and `worker` with `mode = "write"`; read-only delegations (fresh or resumed) spawned in bounded parallel batches
│       assistant_msg, usage,
│       verdicts,                          // Covers ordinary tool indices only (not `files`/`edit` or delegation)
│       results: Vec<Option<ToolResult>>,  // Slotted by original tool_calls index
│       pending_normal: VecDeque<PendingNormalTool>, // Serial queue in call order: Ordinary(verdict) | Filesystem | WorkerSerial
│       in_flight_normal: Option<usize>,   // Currently in-flight serial slot index
│       pending_children: VecDeque<PendingSubAgent>, // Read-only delegation slots (fresh or resumed) queued by per-step concurrency cap
│       commit_in_flight: bool,            // Prevents overlapping SessionCommitStep calls on multiple parallel completions
│       active_children: HashMap<u64, ChildTaskState>, // In-flight child tasks (Spawning { slot_idx, task, mode, resume, thinking_effort, role, child_session_id } | Running { mode, child_session_id })
│       active_child_runs: HashMap<RunId, u64>         // Child RunId -> task ID mapping
│   }
├── CommittingStep {                       // Waiting for final StepRecord(Complete) SessionCommitStep reply
│       step_record, intent: CommitOutcomeIntent
│   }
└── FinishingRun                           // Waiting for SessionFinishRun persistence confirmation before releasing lock
```

Key transition rules:
1. **Step limit (`max_steps`) and `FinishReason` terminal determination**:
   - `StepIndex` starts at `1`. Each `Run` can use up to `profile.max_steps` model calls. The effective final step sets `is_final_step = true` on `ContextAssemble`, keeps native tool definitions for cache reuse and disallows further tool execution.
   - Each hybrid read-only `worker` call, including `resume`, starts a new investigation budget of 12 steps, 90 seconds or 12,288 cumulative output tokens. Explicit `high`, `xhigh` or `max` requests raise these thresholds to 24 steps, 180 seconds or 24,576 tokens, independent of provider effort clamping. Reaching any threshold makes the next step a report on verified evidence and gaps. A smaller profile limit still reserves the last available step for reporting. Time and output (including reasoning) are checked between steps, so in-flight calls and tools can finish and reporting takes additional time. Write calls and legacy `delegate_task` keep their original step limits.
   - When a hybrid worker returns only reasoning or blank text on `Stop` or `Length` and `profile.max_steps` leaves room, commit that step and request one text-only report. This request omits tool definitions while preserving the saved prefix. An empty retry or exhausted profile returns `SubAgentFailed` with the `agent_id`. For write-mode workers that message also cautions that changes may already have been applied and that the workspace should be inspected before retrying. Budget-limited, recovered and truncated reports flag coverage for the manager to check before resuming a specific gap.
   - Upon receiving `ModelGenerateReply`, accumulate `total_usage`, record the step's `usage`, and dispatch by **`finish_reason` × `tool_calls`**:
     - **`FinishReason::PauseTurn` (no `tool_calls`)** indicates a hosted tool needs continuation. Commit the current assistant message and native replay content, then proceed to the next step without triggering local tools. Continuations count toward `max_steps`, and hosted search is disabled on the final step.
     - **`FinishReason::Stop` (no `tool_calls`)**: Construct a text-only `StepRecord(Complete)`, enter `CommittingStep { is_final: true, truncated: false }`, persist and call `SessionFinishRun`, publish `StepFinished` and `RunFinished`, and release the lock.
     - **`FinishReason::Length` (no `tool_calls`)**: Indicates output was truncated at the length limit with no pending tools. **Do not discard the partial generated text**; persist it as `StepRecord(Complete)` and **conclude normally as `RunOutcome::Completed { truncated: true, finish_reason: Length, .. }` by publishing `RunFinished`**, so the frontend can clearly inform the user ("Response truncated due to length limit; enter to continue").
     - **`FinishReason::ContentFilter` or `FinishReason::Other(_)` (no usable normal tool calls)**: **Never mark as completed**; discard the unpersisted draft (preserving the previous valid Step boundary), terminate immediately with `SystemError::ModelProviderError`, call `SessionFinishRun`, release the lock, and publish `RunFailed`.
     - **`FinishReason::ToolCalls` with empty `tool_calls`**: Treated as an upstream protocol anomaly; terminate with `SystemError::ModelProviderError` and publish `RunFailed`.
     - **With `tool_calls` (`ToolCalls` / `Stop` / `Length`-truncated arguments)**, check whether the current step reached the effective limit.
       - **Limit reached**: **Do not submit for approval or execute this batch of tools**, preventing partial side effects that cannot be returned to the model for wrap-up; terminate immediately with `SystemError::MaxStepsExceeded` (preserving the previous complete valid Step boundary), call `SessionFinishRun`, release the lock, and publish `RunFailed`.
       - **Under limit**: Split `tool_calls` into **ordinary tools** (batch-approved through `PolicyCheck`), **workspace plan calls** (`files` / `edit`, authorized by the filesystem preflight pipeline), and **built-in delegation calls** (read-only `worker`, fresh or resumed, or `delegate_task` in parallel; `worker` with `mode = "write"` in serial):
         - If ordinary tools exist: enter `CheckingPolicy` (allowing indefinite human approval wait), sending a batch `PolicyCheck` carrying only the ordinary tool subset to `Policy`;
         - If no ordinary tool exists: skip `CheckingPolicy` and enter `ExecutingTools` directly.
2. **Serial queue and role-based delegation scheduling**:
   - Upon entering `ExecutingTools`, build `pending_normal` in original `tool_calls` order for every serial item—ordinary tools, `files` / `edit` workspace plans, and serial `worker` calls (`mode = "write"`)—while spawning read-only delegation calls (`worker` with `mode = "read_only"` or omitted, including `resume`, or `delegate_task` in `Standard` sessions) as a **parallel group** (writing results back to `results` at each call's original `slot_idx`, naturally preserving order):
     - **Serial queue (one at a time, in call order)**:
       - If `verdict` is `Deny { reason }`: skip `Tool`, write `PolicyDenied` directly into `results[idx]`, and advance to the next item;
       - If `verdict` is `Allow` (ordinary tool): set `in_flight_normal = Some(idx)`, send a single `ToolExecute` to `Tool` (forwarding `profile.tool_allowlist` and the turn's `CancellationToken`), write the reply into `results[idx]`, and advance;
       - `files` / `edit` items run the workspace preflight, authorization, and execution pipeline (a sub-session may not add workspace roots: `workspace_add` is denied with `PolicyDenied` when `parent_run_id.is_some()`);
       - `WorkerSerial` items validate the call (single-level guard, `hybrid.worker` configured, allowlist) and launch a **`Worker` child Run** (`allow_write = (mode == Write)`). If `resume` is provided on a serial call, the same load, ownership, and busy checks apply. Each call that needs edits must specify `mode = "write"`, including follow-up fixes. Omitting `mode` selects `read_only` even after a write turn. Omitting `resume` creates a new worker; `null` and placeholder strings (`none`, `initial`, `null`, case-insensitive, surrounding whitespace ignored) are treated as omitted too, while any other explicit `resume` must be a non-empty `agent_id` string with no leading/trailing whitespace. Unknown (`SessionNotFound`) or foreign agent_ids fail with `InvalidToolArgs` (recoverable by passing a correct `agent_id` or omitting `resume`) without starting a worker, and a busy session fails with retryable `SubAgentFailed` (`no worker was started`). Omitted `mode` defaults to `read_only` and omitted `thinking_effort` uses provider default (`null` also treated as omitted for both); `thinking_effort` applies on both create and resume. A `WorkerSerial` call occupies `in_flight_normal` like any other serial tool, so write-mode workers never overlap each other or serial tools, while they may overlap in-flight read-only children of the same step. At the global `core.max_active_runs` cap it fails fast with retryable `SubAgentFailed` instead of queueing;
      - **Read-only delegation group (read-only `worker`, fresh or resumed, / `delegate_task`, all valid items spawned in parallel, bypassing `Tool`)**:
       1. **Single-layer and allowlist guard**: If the current Run is already a child Run (`parent_run_id.is_some()`), or the parent's `profile.tool_allowlist` does not permit delegation (`worker` in hybrid `Manager` sessions; `delegate_task` in `Standard` sessions), do not create a child session; write Tier 1 `ToolNotFound` directly;
       2. **Local argument validation**: Validate task instruction arguments (and optional `mode`, `resume`, `thinking_effort` on `worker`); invalid calls write Tier 1 `InvalidToolArgs` directly;
       3. **Child profile synthesis**: Hybrid runs route `Worker` children to `hybrid.worker`, applying Manager's optional per-call `thinking_effort` validated/clamped against `ThinkingCapability` (defaulting to provider auto `None` when omitted), and inheriting the parent runtime settings except `system_prompt` (keeping `tool_allowlist` identical across `read_only` and `write` turns so `resume` preserves the static prompt cache, while prepending `[mode=read_only]` / `[mode=write]` to each task message); `Standard` runs keep the `core.subagent_profile` path with `policy_mode = max_strict(parent.policy_mode, child.policy_mode)` and strip `edit` via `tool_allowlist`. In every case basic `files` and `shell` stay available, `Orchestrator` hard-blocks `edit` and `mcp__*` with `PolicyDenied` whenever `allow_write == false`, **all delegation tools are denied in every child**, and other optional tools take the intersection "role baseline ∩ parent `tool_allowlist` ∩ child `tool_allowlist`" (plus `subagent_profile` when configured);
       4. **Bounded parallel creation and launch of child Runs**: Concurrently send `SessionCreate` for valid fresh read-only items, or acquire a pending session lock and send `SessionLoad` for valid resumed read-only items (verifying `meta.parent_session_id == Some(parent.session_id)` and `meta.root_session_id == parent.root_session_id`, and failing fast if the session is busy), up to `core.max_concurrent_subagents_per_step` (e.g., default `4`, also subject to global `core.max_active_runs`; excess items, including resumed read-only items, stay queued in `pending_children` and backfill as child Runs finish) → inherit `root_session_id` and `working_directory`, record `parent_session_id` and `parent_run_id` → synthesize the child `ProfileSnapshot` above → allocate `child_run_id` directly inside `Orchestrator`, register `SessionLocks` and `ActiveRuns[child_run_id]` (setting `parent_link = Some((parent_run_id, slot_idx))`, `role = Worker | Standard`, `allow_write`, and a fresh `HybridSnapshot` only on root Runs) → broadcast child `RunStarted` and persist task input. Underlying LLM request concurrency and queue limits are managed transparently per Provider by `Model`;
       5. **Bounded parallelism with no total timeout adjustment**: Launching parallel child Runs does not alter any timer parameters of the parent Run; child Runs advance independently while the parent Run waits in memory for child Run finalization (no wall-clock total timeout; long tasks can continue naturally);
       6. **In-memory direct finalization**: Once any child Run reaches its final `SessionCommitStep` `Ack`, completes `SessionFinishRun`, and releases its own lock inside `Orchestrator`, it writes the result directly in memory to the parent `RunState.results[slot_idx]` via `parent_link`—on success, constructing `ToolOutcome::Success` directly from the child Run's in-memory final `assistant_message` text (prepending `[agent_id=<child_session_id>]` for `worker` calls so `Manager` can pass it back via `resume`); startup or execution failure returns `SubAgentFailed`, and cancellation returns non-retryable `ToolCancelled` preserving the reason in the message—both also prepending `[agent_id=<child_session_id>]` for `worker` calls whenever a child session exists so `Manager` can recover and resume it.
   - **Coalesced in-place `SessionCommitStep` updates**: Whenever a normal tool finishes or a concurrent child Run finalizes, if `commit_in_flight == false`, immediately issue `SessionCommitStep` (uncompleted slots temporarily hold an incomplete placeholder result with `status = InProgress`—note: do not fill `ToolCancelled`; if a process crash occurs, `Session` converts incomplete placeholders to `ToolInterrupted` and `StepStatus::Interrupted` on restart); if a commit is already in flight, update `results[idx]` in memory and submit the latest coalesced state once the prior `Ack` returns.
   - **When zero items are allowed (e.g., all normal tools denied)**: Collect all `PolicyDenied` results, commit `StepRecord(Complete)`, and advance to the next step so the model sees all denial reasons to adjust strategy or explain to the user.
3. **End-of-step finalization and advancing to next step**:
   - Once all slots in `results` have terminal outcomes and all child tasks have converged, a final `SessionCommitStep` finalizes `status = Complete`.
   - Upon receiving the `seq` returned by the final `SessionCommitStep`, update `last_usage = Some(step_usage)` and `last_usage_seq = Some(seq)`, broadcast `StepFinished`, increment `step_index += 1`, and initiate the next `ContextAssemble` carrying `expected_seq = seq` and the just-committed `committed_delta` (allowing `Context`'s local cache to append directly without re-issuing `SessionLoad`).

---

> **Hybrid routing lifecycle**: `Orchestrator` subscribes to `ConfigUpdated`; when it reports a `Hybrid`, `Core`, or `Providers` change, `Orchestrator` pulls `ConfigGetHybrid` and applies the newer revision to its cached `hybrid` snapshot. A root `Run` started while hybrid mode is active receives `role = Manager` and its own copy of that snapshot; children receive `Worker` (with `allow_write` derived from `mode`). Runs already in flight keep the snapshot they started with, so routing changes only affect Runs started afterwards.

`invoke_tool` only accepts extensions already discovered and still authorized in the current session. `PolicyCheck` and `ToolExecute` use the same real name, arguments, and call ID. Persistence retains the original `invoke_tool` call and corresponding result. Invalid targets, nested calls, and direct calls to extension names are rejected before execution.

### 4.3 Lightweight `WorkingState` Maintenance Mechanism

Per [context.md](./context.md#L76-L97), `WorkingState` serves as a lightweight progress card against context amnesia and is maintained by `Orchestrator` **purely in memory, step-by-step, with zero extra module dependencies**:

1. **Startup initialization**: When `RunState` is created, initialize a base `WorkingState` in memory keyed by `run_id`:
   - `goal`: Extract a concise first-paragraph text summary from the turn's user `input` (truncated at a character cap, e.g., `240` chars);
   - `items` / `constraints` / `active_files`: Initialized as empty lists.
2. **End-of-step incremental refresh**: After tool execution finishes and before issuing `SessionCommitStep` to advance to the next step, the main loop updates the in-memory `WorkingState` from successful tool results in that step:
   - **Active file tracking (`active_files`)**: Read paths from workspace reports, updating paths only for `files.read` items with status `ok` and confirmed `edit` commits. Ignore search roots, resumes, failures, uncommitted items, and unknown items. Deduplicate and append to `active_files` (retaining up to a recent-access cap, e.g., the last `16` files), ensuring the model retains a clear view of the current working set even if `Compaction` triggers mid-conversation;
   - **Progress item stability**: `items` and `constraints` are retained as structured slots; when no effective content changes occur, `WorkingState` remains unchanged to avoid jittering the prompt-tail cache described in [context.md](./context.md#L230).
3. **Pass-through with `ContextAssemble`**: Each step passes the current `WorkingState` snapshot directly to `ContextAssemble`, and advances with the updated state after `SessionCommitStep` confirms.

---

### 4.4 Mid-Run Cancellation Finalization (Side-Effect Boundary Principle)

Regardless of whether triggered by a user-initiated `RunCancel`, parent Run cascade cancellation, or `Shutdown`, all paths converge on the same safe atomic cleanup flow—differing only in the terminal event (`RunCancelled` for normal cancellation, `RunFailed` for internal faults):

```mermaid
flowchart TD
    Trig["Receive RunCancel / Shutdown"] --> TriggerToken["Immediately trigger CancellationToken.cancel()"]
    TriggerToken --> CheckPhase{"Check current StepPhase"}

    CheckPhase -->|"AppendingUserInput"| WaitAppend["Wait for current storage write to finish -> Release lock directly"]
    CheckPhase -->|"AssemblingContext / GeneratingModel / CheckingPolicy<br/>(No tool executed yet, zero tool side effects)"| Discard["Discard current unfinished Step draft<br/>(Do not write StepRecord; preserve committed history)"]
    CheckPhase -->|"ExecutingTools<br/>(>= 1 ToolExecute issued or child Run spawned)"| WaitInFlight["Wait for in-flight ToolExecute & active child Runs to finalize<br/>(Wait for process group kill / spawn_blocking cooperative exit / atomic write completion)"]
    WaitInFlight --> Pad["Preserve completed (or atomically committed) real results + pad remaining<br/>unstarted items with ToolCancelled results"]
    Pad --> CommitCancel["Commit SessionCommitStep(status = Cancelled)"]
    CheckPhase -->|"CommittingStep"| WaitCommit["Wait for current atomic COMMIT to finish"]

    WaitAppend --> Finish
    Discard --> Finish
    CommitCancel --> Finish
    WaitCommit --> Finish

    Finish["Commit SessionFinishRun · Clean ActiveRuns · Release SessionLocks · Broadcast RunCancelled / RunFailed"]
```

Key finalization constraints:
1. **Why cancellation during `CheckingPolicy` does not persist**: No tools have started executing yet, so there are zero external side effects; discarding the unexecuted `assistant_message(tool_calls)` avoids leaving redundant "half-cancelled steps" in history, keeping the conversation clean when the user re-enters input.
2. **Why `ExecutingTools` must wait for in-flight work to finalize once started**: Even if the first tool has not returned yet, it may have already written to files or be running in `spawn_blocking` / a subprocess; **`Orchestrator` must wait for `Tool` to complete cooperative cancellation or atomic write finalization and receive the real `ToolResult` (if `edit` completed its atomic write before the cancel signal arrived, it must be recorded as `Success` rather than faking cancellation; `Tool` guarantees exactly one reply per execution)**, then pad the remaining unstarted `tool_calls` with `ToolCancelled` and commit `StepRecord { status: Cancelled }`, ensuring no background writes or processes are still modifying the workspace before `RunCancelled` is broadcast and the session lock is released.
3. **Mutex re-entrancy guard on cancellation**: Once a `Run` enters finalization (`cancelling_or_failing = true`), subsequent duplicate `RunCancel` commands are idempotently ignored, guaranteeing each `RunId` emits exactly one terminal event (`RunFinished` / `RunFailed` / `RunCancelled`) and releases the lock once.
4. **Parallel child Run cascade cancellation**: Queued and spawning delegations immediately record cancelled results, while already-started child Runs receive the same reason and finalize along their own side-effect boundaries. The parent Run waits for all child Runs and in-flight tools to finish before committing `StepRecord(Cancelled)`. User cancellation and system shutdown preserve `UserRequested` and `SystemShutdown` respectively. When a parent Run times out, it fails with `RunTimeout` and child tasks cancel with `Timeout`. When a tool encounters a Tier 2 error, the parent Run preserves the original error while other in-flight work receives `SystemError`.

---

## 5. Error Attribution and Observability

### 5.1 Error Attribution

| Scenario | Error Attribution | Handling |
|---|---|---|
| Target session already has an active `Run`, is in `PendingInit` / `Deleting`, or exceeds `max_active_runs` | Tier 2 `SystemError::SessionBusy` | Reject `RunStart` reply directly without disturbing the running `Run` |
| Session not found / Profile not found | Tier 2 `SystemError::SessionNotFound` / `ProfileNotFound` | Remove placeholder lock during `RunStart` validation and reply with error directly |
| `ContextOverflow` / `ModelProviderError` / `StorageError` / `BusError` (including `ContentFilter` and unexpected `Other`) | Tier 2 `SystemError` | Terminate the current `Run` immediately, ensure stopping at a valid Step boundary, write `SessionFinishRun`, release lock, and broadcast `RunFailed` |
| Single-turn step count reaches `profile.max_steps` and still requests tool calls | Tier 2 `SystemError::MaxStepsExceeded` | Do not execute that batch of tools; keep the previous valid Step boundary, write `SessionFinishRun`, release lock, and broadcast `RunFailed` |
| `PolicyDenied` / `InvalidToolArgs` / `ToolNotFound` / `ToolExecFailed` / `ToolTimedOut` / `SubAgentFailed` | Tier 1 `ModelFacingError` | **Do not abort Run**; collect into `StepRecord.tool_results`, commit to `Session`, and advance to the next step for model self-correction |
| `RunCancel` (user / parent / shutdown cancellation) | Non-fault (normal cancellation flow) | Finalize safely along the side-effect boundary per Section 4.4, release lock, and broadcast `RunCancelled` |

### 5.2 Runtime Observability Metrics

- **Concurrency and throughput**: Current `ActiveRuns` count, `PendingInit` count, cumulative `RunStart` accepted count, and `SessionBusy` rejected count;
- **Execution structure and terminal distribution**: Run counts grouped by `Completed` / `Failed` (by `SystemError` subclass) / `Cancelled` (by `CancelReason`), average Steps per turn, and P50/P95 total latency;
- **Boundaries and circuit breaking**: `MaxStepsExceeded` trigger count, count of cancellations padded and persisted due to tool side effects.
