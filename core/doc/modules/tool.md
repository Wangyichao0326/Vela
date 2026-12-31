**English** | [中文](tool.zh.md)

# Tool Module Detailed Design

File access tools provide read-only operations via `files` and policy-controlled modifications via `edit`.

File operations are centralized in [`builtin/filesystem/`](../../crates/vela-tool/src/builtin/filesystem/). `Context` provides the definitions of `files` and `edit` to the model. Normal `ToolList` lists only registry entries, and normal `ToolExecute` does not execute plans. `Orchestrator` invokes filesystem compilation commands, and after `Policy` authorization, `PlanHandler` executes them on the worker pool. `access.rs` pins file descriptors and checks dynamic access and revocation; `blocking.rs` handles timeouts and cancellation.

## 1. Module Positioning and Design Principles

`Tool` is the **unified registry and dispatch facade** for all tool capabilities in the Vela kernel. Mounted on `Bus` as a peer business module, it exposes consistent tool metadata queries and single-step execution entrypoints upward to `Context`, `Policy`, and `Orchestrator`, while hiding execution differences between "local functions (Mode A)" and "independent Bus modules (Mode B)" downward.

### Responsibility Boundaries

- **Responsible for**:
  1. **Unified registry**: Maintaining `ToolSchema`, `ToolRiskLevel`, default timeouts, and dispatch routes for all mounted tools; **duplicate names are rejected with an error**, forbidding silent overwrites.
  2. **Pre-execution gating**: Uniformly validating tool existence, whether it matches the current Profile's `ToolFilter`, and whether arguments conform to the JSON Schema before execution.
  3. **Dual-mode async dispatch**: Dispatching lightweight local tools (Mode A) to the internal `Tokio` worker pool; forwarding plugin module tools (Mode B) over a unified sub-protocol to dynamic `Bus` `Opcode`s.
  4. **Timeouts, cancellation, and fault tolerance**: Uniformly managing per-call timeouts and `CancellationToken` cascade cancellation; converging business execution errors and plugin disconnects into **Tier 1 errors** returned to the model for self-correction.
  5. **Status broadcasting**: Broadcasting `ToolStarted` / `ToolFinished` events for real-time frontend display and auditing.
  6. **Built-in tools**: Uniformly registering built-in descriptors (`files`, `edit`, `shell`, `discover_tools`, `invoke_tool`, `delegate_task`, `worker`, `discover_skills`, `activate_skill`, and `InternalOnly` `read_skill_page`), and registering `web_search` as `ProviderHosted` or `Core`/`ModeB` per configuration. Workspace plans and orchestrator built-in tools still use their respective authorization and execution channels, while their metadata (Schema, description, risk level, exposure category) is uniformly managed by `Tool`.
- **Not responsible for**:
  - Configuring tool allowlist policies (owned by `Config`; `Context` filters prompt lists and `Tool` performs runtime fallback checks);
  - Executing permission rule adjudication or suspending for human approval (owned by `Policy`);
  - Managing Mode B plugin private state (such as Browser pages, MCP connections, etc., owned by each plugin module);
  - Hosting or forwarding single-layer `SubAgent` delegations (`SubAgent` is spawned and scheduled directly by `Orchestrator` as an ordinary child `Run`).

### Core Design Principles

1. **Single-tool serial contract**: `ToolExecute` executes only **1 `ToolCall`** at a time (initiated sequentially by `Orchestrator`), simplifying cancellation finalization and breakpoint validity guarantees.
2. **Unified entry validation, business-focused tools**: Malformed JSON (`ToolArguments::Malformed`) and Schema validation are intercepted uniformly at the `Tool` entry, returning `InvalidToolArgs` so individual tool implementations do not repeat basic parameter structure checks.
3. **Fully unified Mode B protocol**: All independent `Bus` tool modules (MCP, Browser, etc.) integrate via the same standard sub-protocol; `Tool` writes no custom adapter code for specific plugins.
4. **Plugin failures degrade to Tier 1**: When a Mode B plugin unloads or crashes at runtime causing `Bus` delivery failure, it is converted into a model-visible business error rather than crashing the entire `Run`.

---

## 2. Internal Architecture and Execution Topology

Following the [bus.md](../foundation/bus.md) specification, `Tool` owns a dedicated OS thread and dual-lane mailbox; the main loop performs only microsecond-level lookups, validation, and dispatch, offloading blocking disk and process IO to a lightweight internal `Tokio` runtime with a fixed `1~2` threads:

```mermaid
flowchart LR
    Bus["Bus Dual-Lane Mailbox"] -->|"Priority lane: RunCancel / Shutdown"| Loop["Tool Main Loop Thread (Non-Blocking)"]
    Bus -->|"Normal lane: ToolExecute / ToolList / ToolRegister / Mode B Replies"| Loop

    Loop -->|"Lookup + Allowlist + Pre-compiled Schema check"| Reg["ToolRegistry (Schema · RiskLevel · Mode A/B Routing)"]

    Loop -->|"Mode A: Dispatch built-in/local tools"| Pool["Internal Tokio Pool (1~2 worker threads + spawn_blocking)"]
    Pool -->|"Restricted file access / Subprocess / Timeout & Cancellation"| ModeAExec["files / edit / shell"]

    Loop -->|"Mode B: Register in-flight map & forward"| InFlight["Mode B In-Flight Map (dispatch_id -> ReplyHandle)"]
    Loop -->|"Send via dynamic Opcode to Bus (ToolInvoke)"| BusMod["BusHandle -> MCP / Browser / External Extensions"]
    BusMod -->|"Async reply / BusError convergence"| Loop

    Pool -->|"ToolFinished + ReplyHandle"| BusOut["BusHandle"]
    Loop -->|"ToolStarted / ToolFinished + ReplyHandle"| BusOut
```

Responsibilities of internal components:

| Component | Positioning and Responsibilities | Concurrency and Thread Boundaries |
|---|---|---|
| **Main loop thread** | Consumes dual-lane mailbox; handles `RunCancel` / `Shutdown`; performs entry validation, task dispatch, and maintains `Mode B` in-flight map and `active_runs` cancellation tokens | Exclusive consumer of the `Bus` mailbox; strictly forbidden from blocking on disk/process IO |
| **`ToolRegistry`** | Stores tool descriptors, pre-compiled `JsonSchema` validators, and Mode A/B handler routes | Read/written only by the main loop thread; naturally lock-free |
| **Internal `Tokio` pool** | Executes Mode A tools and timeout monitoring: async subprocesses run directly as tasks, while synchronous disk traversal/IO is isolated via `spawn_blocking` | Fixed `1~2` worker threads to avoid blocking the async scheduler |
| **Mode B in-flight map** | Records request context, start timestamp, and original `ReplyHandle` for requests sent to independent `Bus` modules, keyed by a monotonically increasing `dispatch_id` for conflict-free async reply matching and timeout cleanup | Exclusively maintained by the main loop thread |

---

## 3. Message Contracts (Command and Event)

Following the micro-contract principles in [protocol.md](../foundation/protocol.md), this section defines inbound `Command`s handled by `Tool`, the unified sub-protocol for Mode B plugins, and outbound `Event`s broadcast by `Tool`.

### 3.1 Inbound Commands

#### `ToolExecute` (Execute a Single Tool Call)

Sent sequentially by `Orchestrator` in `tool_calls` order after `PolicyCheck` approval.

```text
ToolExecute (Command)
├── tool_call: ToolCall                // Contains id, name, arguments (Valid | Malformed)
├── tool_allowlist: ToolFilter         // Tool scope allowed by current Profile (runtime fallback check)
├── timeout_override_ms: Option<u64>   // Optional timeout override (capped by global hard limit)
├── expected_extension: Option<Box<ToolDescriptorSummary>> // Extension descriptor snapshot relied upon during approval
└── cancellation: CancellationToken    // Cancellation token bound to the corresponding Run
```

**Reply (`Result<ToolResult, SystemError>`)**:
- Normal completion, argument errors, tool not found, timeouts, or Mode B plugin unavailability are all wrapped in `ToolResult` (Tier 1 `ModelFacingError`) and returned normally—**never returning `SystemError`**;
- `SystemError` is returned only when `Tool` itself encounters an unrecoverable infrastructure failure.

#### `ToolList` (Query Tool Metadata Catalog)

Used by `Context` to filter and assemble `Vec<ToolSchema>` for the model, and by `Policy` to look up each tool's `ToolRiskLevel`.

```text
ToolList (Command)
└── filter: Option<ToolFilter>         // Optional allowlist/denylist filter; None returns all registered tools
```

**Reply (`Result<Vec<ToolDescriptorSummary>, SystemError>`)**: Each entry contains `registration_id: u64`, `schema: ToolSchema`, `risk_level: ToolRiskLevel`, `exposure: ToolExposure` (`Core` / `Extension` / `ProviderHosted` / `InternalOnly`), `main_session_only: bool`, and `mode: ToolExecutionMode` (`ModeA` / `ModeB` / `FilesystemPlan` / `OrchestratorBuiltin` / `SessionWebSearch` / `ProviderHosted` / `Internal`).

#### `ToolRegister` / `ToolUnregister` (Dynamic Runtime Registration and Unregistration)

Used by Mode B plugin modules (such as MCP bridges, Browser, etc.) to register or unregister tools during mounting or hot-unloading.

```text
ToolRegister (Command)
├── owner_id: String                   // Plugin/module owner identifier (for batch unregistration)
├── schema: ToolSchema                 // Tool name, description, and JSON Schema
├── risk_level: ToolRiskLevel          // ReadOnly | Mutating | Destructive
├── target_opcode: Opcode              // Command Opcode where this tool receives ToolInvoke on Bus
└── default_timeout_ms: Option<u64>    // Default execution timeout
```

ToolUnregister (Command)
└── target: ByName(String) | ByOwner(String)
```

**Reply**: If `ToolRegister` finds `schema.name` is already taken (or `parameters_schema` is not a valid JSON Schema), it immediately returns a registration conflict/validation error and **refuses to overwrite**; `ToolUnregister` returns `Result<usize, SystemError>`, removes the target tool from the registry, and immediately finalizes any waiting Mode B in-flight requests for that tool as Tier 1 errors.

#### `ToolDelta`, `ReadSkillPage`, and Workspace Plan Commands (`CompileFilesystem` / `AdmitFilesystem` / `ExecuteFilesystem`)

- **`ToolDelta`**: Incrementally queries `ToolDescriptorSummary` for specified `names`, used for on-demand extension disclosure.
- **`CompileFilesystem` / `AdmitFilesystem` / `ExecuteFilesystem`**: Three-stage internal commands for compiling, admitting, and executing `files` and `edit` plans, driven by `Orchestrator` in coordination with `Policy`.
- **`ReadSkillPage`**: Used for paginated reading of activated skill bodies; not directly callable by the model.

#### `WebSearchBackends` (Model Search Backend Updates)

`Tool` reserves the `web_search` name and maintains a unified definition: in `Hosted` mode, it is registered as `ToolExposure::ProviderHosted` / `ToolExecutionMode::ProviderHosted` (governed uniformly by `tool_allowlist`, bypassing local execution channels); in `Tool` mode with an explicit `model`, it is registered as `Core` / `ModeB` once `Model` submits an available route; in `Tool` mode without `model` (default), it is registered as `Core` / `SessionWebSearch` whenever at least one official-endpoint search route exists, and routed strictly to the calling session's model when eligible; when `Off` or routes are unavailable, it is removed.

- `ToolRegistryChanged` is broadcast when adding, removing, or changing the execution mode (`ModeB` vs `SessionWebSearch`) of `web_search`, notifying `Context` and `Policy` to refresh the tool list. When disabled or routes become unavailable, `Tool` removes the tool and in-flight requests return `ToolNotFound`.
- When switching model routes or Mode B targets, `Tool` retains the tool definition, cancels in-flight requests to the old backend, and returns `ToolCancelled` noting that the backend changed.
- When only modifying the default timeout, the new budget takes effect on the next call.

Externally, it accepts only `{"query":"Rust docs"}`; the query must contain non-whitespace characters and be at most 2048 characters. `Orchestrator` runs `Policy` checks first. `Tool` validates the allowlist and arguments, attaches the selected model, and sends `ToolInvoke` to `Model`. The model cannot specify another backend via function arguments.

On normal completion, `ToolOutcome::Success.content` contains the summary and available source links. `metadata` stores `WebSearchMetadata`, including the model route, deduplicated sources, cumulative token usage, and `truncated` flag. When the model hits the length limit with valid citations available, `truncated` is `true` and the body contains only the truncation notice and source links. If truncated with no valid citations, the tool returns an error. Sources do not carry byte offsets into the internal answer. The main model can use these links to compose its answer. Tool mode emits standard `ToolStarted` and `ToolFinished` events.

#### Control-Plane Message Handling

- **`RunCancelNotice` / `ShutdownSignal` (Priority lane)**: Dequeued first by the main loop to immediately trigger the `CancellationToken` for the corresponding `run_id` (or all active tasks), aborting Mode A execution and cleaning up Mode B in-flight waits.

---

### 3.2 Unified Mode B Forwarding Sub-Protocol (`ToolInvoke`)

All Mode B plugins listen on their registered `target_opcode` and handle the same `ToolInvoke` command structure:

```text
ToolInvoke (Command, sent to plugin's registered target_opcode)
├── dispatch_id: u64                   // Globally unique dispatch ID generated inside Tool (concurrency matching key, preventing cross-session call_id collisions)
├── tool_call_id: ToolCallId
├── tool_name: String
├── arguments: JsonValue               // Valid JSON arguments already validated at Tool entry
├── timeout_ms: u64
└── cancellation: CancellationToken
```

**Reply (`ToolInvokeReply`)**:

```text
ToolInvokeReply
├── dispatch_id: u64                   // Echoed dispatch_id from the request so Tool can index in_flight accurately
└── outcome: ToolOutcome               // Success | Error
```

---

### 3.3 Outbound Events

Broadcast non-blockingly via `Bus` for real-time UI push by `Gateway` and side-channel audit subscriptions:

| Event Name | Core Fields | Trigger Timing and Semantics |
|---|---|---|
| **`ToolStarted`** | `tool_call_id: ToolCallId`, `tool_name: String`, `risk_level: ToolRiskLevel`, `args_summary: String`, `command: Option<String>`, `task: Option<String>` | Broadcast after entry validation passes and just before entering execution (`args_summary` is a redacted truncated summary; `command` carries the full command only on validated built-in `shell` calls; `task` carries the full verbatim task text on delegation calls (`worker` / `delegate_task`)) |
| **`ToolFinished`** | `tool_call_id`, `tool_name`, `success`, `output_summary`, `report`, `error_code` | Workspace results are published by `Orchestrator` after authorization review, including preflight failures. Normal tools are published by `Tool`. Tool execution duration is recorded in run metrics. TUI times locally from live events. |
| **`ToolRegistryChanged`** | `reason`, `added`, `removed`, `updated` | Broadcast on dynamic tool registration, unregistration, or `web_search` backend status changes, notifying `Context` and `Policy` to refresh tool catalogs |
| **`ToolException`** | `tool_call_id`, `tool_name`, `reason` | Broadcast on abnormal execution alerts such as long-hang watchdog warnings (e.g., `shell` producing no output for > 90s) |

---

## 4. Core Mechanisms Detailed Design

### 4.1 Four-Step Entry Validation and Fast Fail

Upon receiving `ToolExecute`, `Tool`'s main loop immediately performs four checks without touching the worker pool; if any fails, it constructs and replies with a Tier 1 `ToolResult` directly (without broadcasting `ToolStarted` or skipping execution):

1. **Existence check**: Looks up `tool_call.name` in `ToolRegistry`; returns `ModelFacingError::ToolNotFound` on miss.
2. **Allowlist re-check**: Re-validates the tool name against `tool_allowlist`; denials also return `ToolNotFound`, preventing hallucinated unauthorized tool calls.
3. **Argument syntax check**: If `tool_call.arguments` is `ToolArguments::Malformed { raw, error }`, immediately returns `ModelFacingError::InvalidToolArgs` (with parse error and raw snippet to help the model self-correct).
4. **Pre-compiled Schema validation**: Validates `JsonValue` (required fields, types, enum values, etc.) using the validator pre-compiled at registration; invalid inputs return `InvalidToolArgs` with readable field paths.

### 4.2 Mode A and Mode B Async Dispatch

- **Mode A dispatch**: Immediately broadcasts `ToolStarted` after validation, dispatching arguments, `CancellationToken`, and timeout to the internal `Tokio` pool; once the task completes, the async task directly broadcasts `ToolFinished` and replies to `Orchestrator` via `ReplyHandle`.
- **Mode B dispatch and Bus failure degradation**:
  1. Broadcasts `ToolStarted`, generates a globally increasing `dispatch_id`, registers the call in `in_flight[dispatch_id]`, and non-blockingly dispatches `ToolInvoke` via `BusHandle` to the plugin's `target_opcode` (while attaching a timeout timer and cancellation listener on the `Tokio` pool).
  2. If `Bus` delivery or async reply returns `SystemError::BusError` (e.g., `NoHandler`, `MailboxClosed`, `ReplyDropped`, `BackpressureTimeout`), indicating the plugin was unloaded or faulted, `Tool` **converts it into a Tier 1 error** (`NoHandler` → `ToolNotFound`, others → `ToolExecFailed`), broadcasts `ToolFinished`, and replies so the main conversation does not break.

### 4.3 Timeouts, Cancellation, and Cooperative Atomic Finalization

A `spawn_blocking` closure already running in Tokio cannot be interrupted merely by dropping its `JoinHandle`; if `ToolCancelled` were returned early while a background thread was still writing files or traversing disk, `Orchestrator` would release the session lock and report `RunCancelled` while background work continued mutating the workspace. Therefore, all tool execution strictly follows the **"cooperative cancellation + wait for finalization before replying"** principle:

1. **`shell` (async subprocess in an isolated session)**:
   - Uses `tokio::select!` in a `Tokio` task to concurrently monitor child exit, timeout timer, and `CancellationToken`;
   - Upon timeout or cancellation, immediately sends a termination signal to the session's process group and **must `.await` child process exit reaping (`child.wait().await`)**, broadcasting `ToolFinished` and replying `ToolTimedOut` / `ToolCancelled` only after confirming the entire process group has terminated.
2. **Read-only blocking operations (`files`)**:
   - Injects `CancellationToken` (or shared `AtomicBool`) into `spawn_blocking`, frequently checking `is_cancelled()` in directory traversal batches and line-reading loops to return early;
   - Upon timeout or cancellation, the outer task **must `.await` `JoinHandle` until the blocking closure actually exits** before replying `ToolTimedOut` / `ToolCancelled`.
3. **File commits (`edit`)**:
   - Checks `CancellationToken` inside `spawn_blocking` before creating temporary files and performing atomic rename (`persist`): if cancelled before writing to disk, exits immediately and returns `ToolCancelled`;
   - **Once inside the atomic write/rename phase, must wait for `spawn_blocking` to finish** and truthfully return `Success` (or storage error) based on the actual outcome—never faking cancellation or letting a background thread persist after lock release.
4. **Mode B external plugin tools (`ToolInvoke`)**:
   - On timeout or cancellation, notifies the plugin via `CancellationToken` and waits a short grace window (e.g., `3s`) to receive an orderly shutdown reply; only if the plugin remains unresponsive past the grace period does it forcibly remove the entry from `in_flight`, return `ToolTimedOut` / `ToolCancelled`, and log an orphan-call warning.
5. **Duplicate reply prevention**: Whether completing normally, timing out, cancelling, or unloading a Mode B plugin, ownership transfer on `in_flight` guarantees **exactly one reply** per `ToolExecute`.

---

## 5. Built-in Tool Inventory and Constraints

| Entry | Risk and Execution Mode | Primary Capabilities |
| --- | --- | --- |
| `files` | Read-only plan, item-by-item authorization | `list`, `search`, `context`, and `read` can be mixed; `workspace={action:"add", id, path, description}` adds a named workspace root; `resume` takes an exclusive single-use call re-authorized against the original resource |
| `edit` | Mutating plan, batched approval | Create, overwrite, line ranges, snippets, sequential edits, and verbatim anchors. Existing files require a version; content-only create forms can only write new paths, and hitting an existing target errors with a hint to use versioned overwrite or anchor forms. Dry-runs the full batch, commits file by file, and reports interruption status in original order |
| `shell` | Standalone command, policy-adjudicated | Supports `action: run \| wait \| interrupt` (with `execution_id`, `wait_ms`); no stdin, no controlling terminal, interactive prompts fail immediately; 90s no-output watchdog triggers `ToolException`, default idle abort threshold `240_000ms`; captured output can be viewed via `files.resume` when available |
| `web_search` | Read-only (`Hosted` / `ModeB`) | Accepts only `{"query": "..."}`; routes to provider-hosted search or Mode B model retrieval per `WebSearchBackends` config |
| `discover_tools` | Read-only | Searches by keyword and `offset`, returning up to 8 full Schemas per page, `next_offset`, and loaded names |
| `invoke_tool` | Determined by target | Orchestrator resolves `name` and `arguments`, validates the discovered extension, and submits the real name and arguments for adjudication |
| `delegate_task` | Read-only (handled by `Orchestrator`) | Standard-mode read-only delegation; spawns single-layer read-only `SubAgent`s for parallel research (hidden in hybrid `Manager` sessions) |
| `worker` | `ReadOnly` / `Mutating` (handled by `Orchestrator`) | Hybrid delegation tool routed to `[hybrid].worker`; accepts `task`, optional `mode` (`"read_only"` \| `"write"`), optional `resume` (`agent_id` to continue an existing child session and upgrade a survey directly into edits), and optional `thinking_effort`. Read-only calls (fresh or resumed) run in parallel; `write` calls run serially. Hidden outside `Manager` sessions |
| `discover_skills` | Read-only (handled by `Skill`) | Paginated discovery of locally available Agent Skills metadata |
| `activate_skill` | Handled by `Skill` (requires approval) | Activates the specified skill and injects its body into the current Run |

`files` allows at most 16 items per batch. Paths are relative to the working directory, with casing matching the names shown by `list`. Compile-time errors attributable to a single item report zero-based `ops[i]` and preserve syntactically valid `id`s. Over-limit batches flag the first item exceeding the limit.

- `search` filters paths with `glob` and searches content with `query`. Listing Markdown files can use `{"id":"docs","op":"search","glob":"*.md"}`. Adding `"query":"TODO","output":"files"` returns only Markdown files whose content contains TODO.
- Omitting `query` defaults to outputting filenames. Providing `query` defaults to outputting `matches`. `count` tallies content hits and requires `query`. Non-zero `context_before` and `context_after` are supported only for `matches`. When a search completes with zero hits, the result header indicates zero hits and `count` shows `total: 0`.
- Multiple ranges of the same file can be read in one `read`, e.g., `"ranges":[[1,3],[9,9]]`. Line numbers are 1-based and inclusive, with at most 64 ranges total per batch. Each call is independently authorized and read without reusing file bodies across calls.
- `read`'s `max_bytes` includes the version header, path, line numbers, and newlines. The `[version=…]` header on hit lines or search results is the `version` needed by `edit`. On `capture_limit`, follow the prompt to resume with `start_line` from the first incomplete line. If the first selected line does not fit, follow the prompt to increase `max_bytes` and retry that item alone. Each item captures at most 512 KiB; lines exceeding this cap show only a preview. `resume` can only page through already-captured content.
- A `[version=…]` tag is content-addressed within one session: rewriting identical bytes (a `touch`, or an editor saving through a new inode) keeps the tag valid, while any byte change fails it as `stale_version`. A tag survives across turns of the same session and expires when the policy mode changes, the session is deleted, or the process restarts. When `stale_version` comes back with nothing committed, re-read and retry.
- A committed `edit` reports the new `[version=…]` of every file it wrote in the same `[version=…]` form a read uses, so consecutive edits to the same file chain directly instead of re-reading. Because the tag is content-addressed, any change after the commit still fails as `stale_version`.
- A snippet miss stays a Tier 1 error with nothing committed and names the line worth checking when the block is present: `snippet_not_found (whitespace differs at line N)` when only per-line whitespace differs, and `snippet_not_found (first line at N, rest differs)` when the first line is present verbatim. Neither hint echoes file content.

`ToolExecute.expected_extension` carries the descriptor relied upon during approval. Before execution, the current registry entry's registration ID, exposure, Schema, risk, and execution mode are re-checked, rejecting execution if any differ.

`ReadSkillPage` is exclusively for paginated reading of approved skill bodies and cannot be called directly by the model.

## 6. Reference Implementation Choices (Tokio Ecosystem)

This section lists recommended high-performance Rust implementation choices as coding references (without locking external contracts):

| Capability Area | Recommended Crates | Rationale |
|---|---|---|
| **Internal async pool & channels** | `tokio` (`worker_threads = 1~2`), `tokio-util` | Lightweight async scheduling, `tokio::sync::{mpsc, oneshot}`, `CancellationToken`, `spawn_blocking`, and precise timeouts |
| **Schema pre-compilation & generation** | `jsonschema`, `schemars`, `serde_json` | Pre-compile `JsonSchema` at registration for microsecond validation; auto-generate Schemas from Rust structs for built-in tools via `schemars` |
| `files.list`, `files.search` | `ignore`, `regex`, `globset` | Shared traversal, filtering, and multi-query matching over authorized files |
| `files.read`, `files.context` | `rustix`, `memchr` | Read and verify versions via restricted file descriptors and locate line ranges |
| `edit` | `tempfile`, `similar` | Same-directory staging, exclusive creation or atomic replacement, and bounded diff generation |
| **`shell` (execution)** | `tokio::process::Command` + `process-wrap` (or `nix`/`libc`) | Async pipe reading with millisecond `tokio::select!` cancellation; isolated session (`setsid`, no controlling terminal) + process-group kill on Unix, Job Object on Windows |

---

## 7. Error Attribution and Observability Metrics

### 7.1 Error Attribution

Entry argument errors use Schema locations and constraint info, reporting at most four items. Parse failures list the vocabulary the schema accepts without echoing raw JSON or the rejected values. Extra-field hints apply only to known core tool parameter names, hiding arbitrary unknown keys and values. Workspace file I/O errors do not echo absolute paths or system exceptions. This constraint applies to error messages; original call arguments still follow the respective storage rules of sessions and events.

| Scenario | Error Attribution | Handling |
|---|---|---|
| Unregistered tool, not in Profile allowlist, Mode B `NoHandler` | Tier 1 `ModelFacingError::ToolNotFound` | Wrapped in `ToolResult` and returned to model |
| Malformed JSON arguments or `JsonSchema` mismatch | Tier 1 `ModelFacingError::InvalidToolArgs` | Intercepted at entry, wrapped in `ToolResult` for model self-correction |
| File not found, replacement text mismatch, non-zero Shell exit, Mode B disconnect | Tier 1 `ModelFacingError::ToolExecFailed` | Wrapped in `ToolResult` (with clear error details) and returned to model |
| Tool execution exceeds time limit | Tier 1 `ModelFacingError::ToolTimedOut` | Force-kills task/process, then wraps in `ToolResult` and returns to model |
| `Tool` internal worker pool crash or severe infrastructure failure | Tier 2 `SystemError` | Returned to `Orchestrator` to terminate the current `Run` |

### 7.2 Runtime Observability Metrics

- **Registration and load**: Total registered Mode A / Mode B tools, current in-flight executions (Mode A tasks / Mode B pending count);
- **Execution and stability**: Call count, Tier 1 failure rate, timeout count, cancellation count, and per-call latency distribution (P50 / P95) grouped by `tool_name`.
