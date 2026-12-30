**English** | [中文](context.zh.md)

# Context Module Detailed Design

Context selects tools based on model capabilities and session role. `files` and `shell` are always retained as fixed built-in entry points, while sub-sessions continue to hide `edit` and nested delegation.

> This document is the companion module design to [Overall Architecture Design](../architecture.md) and [Common Message Contracts and Domain Protocol](../foundation/protocol.md). It defines the responsibilities, cache-first assembly strategy, progressive disclosure of tools and extensions, targeted batch observation masking and fallback compaction mechanisms, branch folding coordination, and non-blocking message contracts of Vela's context assembly and memory management module (`Context`).

Context passes the estimated remaining tokens—after subtracting the output reserve and assembled input—to `Orchestrator`. `files` `ops` and `resume` are mutually exclusive.

Linux, macOS, and Windows main sessions provide `files` and `edit`. `files` and `shell` are not pruned by tool allowlists, while `edit` remains governed by Profile and policy authorization.

---

## 1. Module Role and Design Principles

`Context` is the peer module in the Vela core responsible for **assembling LLM inputs and managing context window budgets**. It schedules context much like an OS manages working memory: packing "the minimal, most accurate information needed for the current step" for `Model` with the highest possible KV-Cache hit rate.

### Responsibilities

- **In Scope**:
  1. **Cache-First Input Assembly**: Assembles system prompts, conversation history, tool definitions, and external progress rehydration into a valid `ModelInput`, maximizing prefix cache hit rates via a stable prefix and `CacheHints`.
  2. **Local History Cache (Cache-Aside)**: Maintains lightweight, ordered per-`session_id` history and anchor caches locally, issuing `SessionLoad` to `Session` only on initial load, invalidation, or sequence gaps—achieving zero `SessionLoad` overhead on normal consecutive steps.
  3. **Progressive Disclosure of Tools and Extensions**: Keeps native tools fixed and appends extension definitions and skill bodies to history on demand.
  4. **Tiered Intelligent Offloading**: Calibrates window occupancy using real `TokenUsage`, using **targeted batch Observation Masking** as the primary path and **cache-friendly LLM Compaction** only as a fallback near the hard limit.
  5. **Branch Folding and Rehydration Coordination**: Coordinates with `SubAgent` to isolate exploration noise and restores protected definitions and runtime skills after compaction.
  6. **History Sanitization and Protocol Compliance**: Translates `Compaction` anchors, wraps historical `ToolArguments::Malformed` into valid JSON structures to prevent upstream `400` rejections, and strictly preserves complete `Step` pairing boundaries.
- **Out of Scope**:
  - Updating or persisting the task progress card `WorkingState` (maintained by `Orchestrator` and passed on request);
  - Persisting conversation history or anchor data (owned by `Session`; `Context` reads/writes via commands);
  - Maintaining external or regular tool registries, hardcoding tool schemas, or executing `discover_tools` (all owned by `Tool`); `Context` only consumes descriptors from `ToolList` and filters visible tools by session role, `tool_allowlist`, and model capabilities;
  - Making external HTTP requests directly (owned by `Model`) or making permission decisions (owned by `Policy`).

### Core Design Principles

1. **Cache Hit Rate Over Per-Turn Token Micro-Savings**: Never tweak earlier history on every step. Keep the prefix strictly **Append-Only** during normal progress, performing targeted batch cleanup and pinning anchors only when watermarks are crossed so subsequent steps continue hitting the hot cache.
2. **Observation Masking First, LLM Compaction as Fallback**: Frequent LLM summarization is slow, costly, and prone to glossing over error signals (causing dead-end loops). Routine offloading uses deterministic batch masking to preserve call skeletons and success/failure signals, triggering structured compaction only before the hard limit.
3. **Progressive Disclosure**: Extension definitions are appended to history only when discovered or when the loaded version changes.
4. **Strictly Non-Blocking Main Loop**: Pure in-memory trimming and assembly complete in microseconds; all async coordination with `Session`, `Tool`, and `Model` suspends in a state machine waiting for replies, ensuring millisecond-level response to `RunCancel` and `Shutdown`.

---

## 2. Internal Architecture and Non-Blocking Model

Following [bus.md](../foundation/bus.md), `Context` owns a dedicated OS thread and dual-channel mailbox, paired with a background compute thread `ContextWorker` (`vela-context-worker`) to offload expensive assembly, masking, and compaction planning:

```mermaid
flowchart LR
    Bus["Bus Dual-Channel Mailbox"] -->|"Priority Channel: RunCancelNotice / ShutdownSignal / Worker Callbacks"| Loop["Context Main Loop Thread (Non-Blocking State Machine)"]
    Bus -->|"Normal Channel: ContextAssemble / ConfigUpdated / SessionTrashChanged / Async Replies"| Loop

    Loop -->|"Read Budget & Threshold Config"| Cfg["ContextConfig Snapshot"]
    Loop -->|"Local Cache Hit O(1) Append / Fetch on Miss"| HistCache["SessionHistoryCache (LRU Bounded Session Cache)"]
    Loop -->|"Read/Refresh Tool & Model Capability Cache"| MetaCache["MetadataCache (ToolList + ModelCapabilities)"]
    Loop -->|"Token Watermark Calibration"| Cal["TokenCalibrator (Real input_tokens Calibration)"]

    Loop -->|"Suspend & Advance State"| Pending["PendingAssembles (run_id -> Assembly State Machine + ReplyHandle)"]
    Loop <-->|"Offload Assembly & Mask Planning (AssemblyComputed)"| Worker["ContextWorker (vela-context-worker)"]
    Pending -->|"On Miss: SessionLoad / SaveMask / SaveCompaction / SavePrompt"| BusOut["BusHandle"]
    Pending -->|"ModelList / ModelGenerate(InternalSilent) / ToolList"| BusOut
    Pending -->|"Reply ModelInput + Broadcast Lightweight Events"| BusOut
```

Component responsibilities:

| Component | Role & Responsibilities | Concurrency & Thread Boundary |
|---|---|---|
| **Main Loop Thread** | Consumes the dual-channel mailbox; drives the `PendingAssembles` state machine; handles `ContextWorker` callbacks | Exclusive consumer of the `Bus` mailbox; strictly prohibited from blocking on external replies |
| **`ContextWorker`** | Dedicated background worker thread performing history sanitization, mask planning, and `ModelInput` assembly (`PromptAssembler`) | Processes compute tasks serially; notifies main loop via priority channel `AssemblyComputed` callback |
| **`PendingAssembles`** | Tracks in-flight `ContextAssemble` request contexts, current step history, and original `ReplyHandle` keyed by `run_id` | Owned exclusively by main loop thread; immediately destroyed and settled on `RunCancel` |
| **`SessionHistoryCache`** | Caches `SessionMeta`, effective history, `Compaction` / `ObservationMask` anchors, and `latest_seq` per `session_id` (with LRU cap) | Read/written exclusively by main loop thread; requests `SessionLoad` only on miss, invalidation, or seq jump |
| **`MetadataCache`** | Caches full `ToolDescriptorSummary` and `ModelCapabilities`; refreshes asynchronously on unknown models or config changes | Read/written exclusively by main loop thread |
| **`TokenCalibrator`** | Records the previous step's real `TokenUsage.input_tokens` baseline and corresponding `seq` per `session_id` for high-accuracy delta estimation | Read/written exclusively by main loop thread (lightweight in-memory map with LRU cap) |
| **`PromptAssembler`** | Pure in-memory, side-effect-free assembler: handles tool filtering/progressive restoration, layered assembly, batch mask replacement, malformed arg repair, and `CacheHints` tagging | Pure functional logic; easy to unit test |

---

## 3. Message Contracts (Command, Coordinated Requests, and Event)

Following the capability micro-contract principle in [protocol.md](../foundation/protocol.md), this section defines inbound `Command`s handled by `Context`, outbound coordinated commands, and outbound `Event`s.

### 3.1 Inbound Commands

#### `ContextAssemble` (Core Assembly Command)

Invoked by `Orchestrator` before `ModelGenerate` on every step (`Orchestrator` no longer fetches history directly).

```text
WorkingStateItem
├── title: String
└── status: Pending | InProgress | Done | Blocked

WorkingState                           // Task progress card maintained and passed by Orchestrator
├── goal: String                       // Core goal for this turn/current task
├── goal_seq: u64                      // Goal update sequence number
├── items: Vec<WorkingStateItem>       // Staged TODO / progress items
├── constraints: Vec<String>           // Explicit key constraints from the user (optional)
├── active_files: Vec<String>          // File paths currently focused on or modified
├── skill_positions: BTreeMap<String, u64> // Sequence positions of injected skills in history
└── skills: RunSkills                  // Activated skill bodies and pagination state for current Run

ContextAssemble (Command)
├── session_id: SessionId              // Target session ID
├── profile: ProfileSnapshot           // Config snapshot frozen for this Run (with config_revision)
├── expected_seq: u64                  // Latest committed seq of current session (for local cache continuity check)
├── committed_delta: Option<HistoryEntry> // Single delta just committed this step (UserMessage or Step) for direct append on cache hit
├── working_state: Option<WorkingState>// Latest task progress card passed from Orchestrator
├── last_usage: Option<TokenUsage>     // Real usage returned by previous ModelGenerate in this session (for calibration)
├── last_usage_seq: Option<u64>        // Latest history seq corresponding to last_usage
├── is_final_step: bool                // The effective final step appends a wrap-up notice and retains native tools
├── role: SessionRole                  // Standard | Manager | Worker (selects tool exposure and prompt guidance)
├── allow_write: bool                    // Gates runtime extension eligibility (mcp__* / mutating extensions); excluded from PromptKey so read_only <-> write keeps the prompt cache
└── cancellation: CancellationToken    // Cancellation token bound to the corresponding Run
```

**Reply (`Result<ModelInput, SystemError>`)**:

```text
ModelInput
├── model_id: String                   // Target model identifier
├── system_prompt: String              // Layered top-level prompt with static catalog and required rules
├── messages: Vec<ConversationMessage> // Valid conversation stream after anchor translation, masking, sanitization, and rehydration
├── tools: Vec<ToolSchema>             // Native tools frozen for the session
├── allow_hosted_web_search: bool      // Whether this step allows the model to request provider-hosted search
├── extensions: ExtensionRoutes        // Discoverable names and currently loaded valid bindings
├── cache_hints: CacheHints            // Logical cache breakpoint hints (see protocol.md)
├── options: ModelOptions              // Forwarded from ProfileSnapshot
├── estimated_input_tokens: u64        // Estimated input tokens after this assembly
├── remaining_input_tokens: u64        // Estimated remaining input budget after reserving model output
└── stats: AssembleStats               // Whether Mask / Compaction triggered and corresponding seq
```

> Failure semantics: Normally returns a valid `ModelInput`; returns `SystemError::ContextOverflow` only if the input still exceeds the target model's `context_window` after masking and compaction, or forwards the corresponding `Tier 2 SystemError` if the session is missing or storage/underlying model is unavailable.

#### Control-Plane Message Handling

- **`RunCancelNotice` / `ShutdownSignal` (Priority Channel)**: Dequeued with priority by the main loop, immediately clearing `PendingAssembles` state for the corresponding `run_id` (or all in-flight runs) and triggering the cancellation token for any suspended internal `ModelGenerate(InternalSilent)`.

---

### 3.2 Outbound Coordinated Commands and Subscribed Events

| Direction | Message Name | Target / Source Module | Purpose & Trigger |
|---|---|---|---|
| **Outbound Command** | `SessionLoad` | `Session` | **Only on `SessionHistoryCache` miss, invalidation, or `seq` discontinuity**, calls `LoadView::Effective` to fetch `SessionMeta`, anchors, and effective entries to rebuild cache |
| **Outbound Command** | `SessionSaveMask` | `Session` | After batch masking triggers, persists the latest `masked_until_seq` baseline anchor and updates local cache `latest_seq` |
| **Outbound Command** | `SessionSaveCompaction` | `Session` | After fallback structured compaction triggers, persists `compacted_until_seq` and `summary` and updates local cache |
| **Outbound Command** | `SessionSavePrompt` | `Session` | Persists assembled system prompt snapshot for restoration on disconnect or session reopen |
| **Outbound Command** | `ToolList` | `Tool` | Fetches full tool metadata at startup and on demand at runtime (including `exposure: ToolExposure`, `main_session_only`, and `mode`) |
| **Outbound Command** | `ModelList` | `Model` | Queries target model's `ModelCapabilities` (`context_window`, `max_output_tokens`, `tool_calling`, etc.) |
| **Outbound Command** | `ConfigGetContextConfig` | `Config` | Fetches latest `ContextConfig` upon `ConfigUpdated` or when `profile.config_revision > local_revision` is detected |
| **Outbound Command** | `ModelGenerate` | `Model` | Invoked with `ModelVisibility::InternalSilent` only when fallback compaction is triggered |
| **Subscribed Event** | `ConfigUpdated` | `Config` | Refreshes `ContextConfig` budgets and watermark thresholds when `ConfigSection::Context` is included |
| **Subscribed Event** | `SessionTrashChanged` | `Session` | Immediately evicts the corresponding `session_id` from local cache when a session is trashed or purged |

---

### 3.3 Outbound Events

Lightweight observability events broadcast non-blockingly over `Bus` for `Gateway` UI hints (e.g. "Organizing context") and audit monitoring:

| Event Name | Key Fields | Trigger & Semantics |
|---|---|---|
| **`ContextMasked`** | `session_id`, `masked_until_seq`, `masked_tool_outputs: usize`, `saved_tokens_est: u64` | Broadcast after executing batch observation masking and persisting the baseline |
| **`ContextCompacting`** | `session_id`, `target_until_seq` | Broadcast right before calling the model to generate fallback compaction, allowing frontends to show a lightweight waiting state |
| **`ContextCompacted`** | `session_id`, `compacted_until_seq`, `summary_tokens_est: u64` | Broadcast after compaction summary is generated and written to `Session` |

---

## 4. Core Mechanisms

### 4.1 Cache-First Layered Assembly and `CacheHints`

Mainstream LLM KV-Caches require an identical contiguous prefix starting from the first token. `Context` orders sections strictly **from lowest to highest change frequency**, never injecting per-second timestamps or random IDs into the head:

```text
[1. Tools Definition Zone]       Frozen native tools and full schemas
[2. System Static Zone]          Profile instructions and fixed tool usage guidelines
                                 ▲ cache_static_prefix = true
[3. Stable History Baseline]     Compaction summary, protected definitions, and masked history
                                 ▲ history_anchor_msg_index
[4. Active History Zone]         Ordered user messages, complete steps, tool deltas, and runtime skills
[5. Final-Step Notice Zone]      Requests a summary at the run limit or when a worker must report
```

- **Logical Breakpoint Decoupling**: `Context` only marks these logical boundaries (`cache_static_prefix` and `history_anchor_msg_index`) in `ModelInput.cache_hints` without knowing underlying API protocols; the Anthropic adapter in [model.md](./model.md#L187) maps them to `cache_control` as needed, while OpenAI and Gemini adapters match prefixes naturally.
- **Real-Usage Calibration**: Rather than estimating total tokens purely by character count, `TokenCalibrator` uses the real `TokenUsage.input_tokens` from the previous turn as a baseline and computes only incremental token deltas for newly added `Step`s and state changes (applying conservative high weights for CJK/non-ASCII characters plus a safety margin)—both fast and accurate.

---

### 4.2 Fixed Native Tools and Progressive Discovery

On the first assembly of a session, `Context` freezes `system_prompt`, sorted/deduplicated native `tools`, and the hosted search toggle into `SessionPrompt.prefix`. The key includes platform, contract version, sub-session flag, session role, model and tool capabilities, Profile ID, system instructions, tool filter, and search binding. Unrelated config revisions, extension counts, skill directories, `allow_write` mode switches, history masking, and compaction do not trigger a rebuild.

- On Linux, macOS, and Windows, tool-calling models always keep `files` and `shell`. `edit`, delegation (`delegate_task` in standard sessions; `worker` in hybrid `Manager` sessions), skill, and search entry points are selected by permissions, session role, and model capabilities. `InternalOnly` is always hidden.
- **Role-based tool exposure**: `Standard` sessions may see `delegate_task`; `Manager` sessions see `worker` (hiding `delegate_task`); hybrid `Worker` sub-sessions share one static native tool list (including `edit`, hiding all delegation tools) across `read_only` and `write` turns so resuming preserves the prompt cache. Extension eligibility still follows `allow_write` (`mcp__*` and non-`ReadOnly` extensions stay excluded when `allow_write = false` without changing `StaticPrompt`), and `Orchestrator` hard-blocks `edit` and `mcp__*` at runtime on read-only runs. Legacy `delegate_task` children still strip `edit` via `tool_allowlist`.
- **Hybrid hints**: `Manager` sessions append a delegation hint to the `files`, `edit`, and `shell` descriptions, and the system prompt encourages dispatching clear edits directly with `mode = "write"` or running parallel `read_only` surveys followed by `resume = "<agent_id>"` in `mode = "write"`.
- `discover_tools` and `invoke_tool` are provided as a native pair according to permissions. Extension tools are uniformly discovered and invoked through these two entry points. `ModelInput.extensions` is used only by `Orchestrator` for validation and is omitted from model requests.
- Successful discovery results carry full schemas inline. Registry additions, updates, and removals are appended as ordered metadata records after the current complete step. When a loaded tool updates, a new definition is appended; once revoked, routing stops immediately. Repeated discovery of the same version returns only the loaded names.
- `SessionSavePrompt` persists snapshots on first assembly and state changes; compaction cannot start until the write succeeds. Masking skips protected results. Compaction merges only updates within the compacted range and restores the latest definition of each valid tool by name after the summary. Uncovered discoveries keep their original calls and results to avoid duplicate or orphaned tool messages.
- The [Skill](skill.md) catalog is queried via `discover_skills`. Runtime bodies are inserted at the sequence position of first activation and restored from memory after the summary once compaction crosses that position. Neither session storage nor compaction requests include skill bodies.

---

### 4.3 Primary Offloading: Targeted Batch Observation Masking + Cache-Friendly Fallback Compaction

```mermaid
flowchart TD
    Calc["Calibrate current window occupancy with real input_tokens"] --> Check1{"Exceeds mask watermark?<br/>(e.g. 65% of available budget)"}
    Check1 -->|"No"| Keep["Append-Only Assembly (Optimal Cache Hit)"]
    Check1 -->|"Yes"| Mask["Run Targeted Batch Masking: protect recent K steps,<br/>replace old tool output bodies with placeholders"]
    Mask --> SaveMask["SessionSaveMask persists masked_until_seq"]
    SaveMask --> Check2{"Still exceeds compaction watermark?<br/>(e.g. 82% of available budget)"}
    Check2 -->|"No"| Done["Return to Append-Only steady state & return ModelInput"]
    Check2 -->|"Yes"| Compact["Reuse hot cache prefix + append template,<br/>call ModelGenerate(InternalSilent) for handoff summary"]
    Compact --> SaveComp["SessionSaveCompaction persists & restores protected records"]
    SaveComp --> CheckHard{"Still exceeds model hard cap?"}
    CheckHard -->|"Yes"| Err["Return Tier 2 ContextOverflow"]
    CheckHard -->|"No"| Done
```

1. **Output Size Control**: Regular tools follow per-step budgets and pagination rules. `discover_tools` paginates by full definition; if not even one definition fits, it returns an explicit `output_limit` error. If the assembled input still exceeds the input budget (after output reserve), `ContextOverflow` is returned.
2. **Primary Line — Targeted Batch Observation Masking (No LLM Call)**:
   - **Mask Bodies Only, Preserve Skeleton**: Retains all `UserMessage`s, `Assistant` text/tool-call intents, arguments, and `ToolResult` success/failure status and error codes; replaces only redundant tool output bodies and old `Thinking` blocks at `seq <= masked_until_seq` (protecting the most recent `K` steps verbatim) with a lightweight placeholder (e.g. `[observation masked: files.read src/foo.rs (1-400 lines, ~14 KiB)]`).
   - **Never Gloss Over Failures (Prevent Dead-End Loops)**: Tool error codes and key first-line summaries are preserved so the model does not repeat the same mistakes due to missing failure facts.
   - **Baseline Persistence for Cache**: `SessionSaveMask` pins `masked_until_seq`. Until the next watermark is reached, **the prefix for `seq <= masked_until_seq` remains identical** across any number of subsequent steps, hitting the cache accurately even after process restart.
3. **Fallback Line — Cache-Friendly Structured Compaction**:
   - Triggered only when batch masking can no longer keep occupancy below the threshold near the hard cap (e.g. `82%`).
   - **Select Complete Step Boundary**: Sets `compacted_until_seq`, forcibly preserving the most recent `M` complete steps verbatim.
   - **Compaction Input**: The `InternalSilent` request reuses the system prompt and local native tools while disabling hosted search. Only the previous summary and history within the compacted range are sent. Discovery results containing loaded definitions use brief placeholders to preserve call pairing; registry deltas, runtime skill bodies, and protected recent steps are all excluded from compaction input.
   - **Structured Handoff Template**: Enforces four fixed sections—`1. Original User Goal & Core Constraints`, `2. Completed Work & Key Technical Decisions`, `3. Key File Paths & Important Symbols`, `4. Current Errors/Blockers & Next Steps`.

---

### 4.4 `SubAgent` Branch Folding and State/Rule Rehydration

1. **Single-Level Sub-Agent Branch Folding and Hybrid Roles (Context Folding)**:
   - `Context` derives the effective role from `SessionMeta.parent_session_id`, `ContextAssemble.role`, and `ContextAssemble.allow_write`: a child session is `Worker` (`read_only` when `allow_write = false`, `write` when `allow_write = true`); a root session is `Manager` in hybrid mode and `Standard` otherwise. Sub-agents are always single-level and non-nested:
     - **Main Session (`Standard`)**: Injects `delegate_task` when allowed by `tool_allowlist` and guides the model in the system prompt—when facing broad multi-file investigation, parallel independent research, or high-noise retrieval subtasks, delegate **self-contained complete task instructions** (specifying target paths, constraints, and expected output format) to read-only child runs via `delegate_task` (supporting per-step concurrency), keeping only structured conclusions in the main session;
     - **Hybrid Manager (`Manager`)**: Exposes `worker` (hiding `delegate_task`). Prompt guidance frames the session as planner/orchestrator/reviewer (`Manager -> Worker`), encouraging direct `mode = "write"` calls when scope is clear or parallel `read_only` surveys upgraded via `resume = "<agent_id>"` into `mode = "write"` without re-reading files;
   - **Worker instructions** come from `vela-context/prompts/worker.md`, followed by a single unified `## Worker Modes` section and available tool guidance—never varying by `allow_write`. Each delegated task message starts with `[mode=read_only]` or `[mode=write]` to govern that turn, keeping `tools`, `system_prompt`, and prior history byte-for-byte identical across mode transitions on `resume`. Runtime checks in `Orchestrator` enforce read-only turns (`edit` and `mcp__*` return `PolicyDenied`, and non-`ReadOnly` extensions stay ineligible). Only legacy `delegate_task` can add instructions from a distinct `core.subagent_profile` (and still strips `edit` via `tool_allowlist`).
2. **Post-Compaction Restoration**: When compaction covers the current turn's user request, the goal is restored from `WorkingState.goal`. For hybrid Workers, `Context` regenerates the mode tag from this run’s `allow_write` under `[Current task]`, even when goal text is disabled. Skills and tool definitions not covered by compaction are restored at their original positions. Normal tool loops conclude with actual results without appending temporary progress cards.

---

### 4.5 Historical Protocol Sanitization and Model Capability Adaptation

1. **Malformed `ToolCall` Safe Sanitization**: Per [model.md](./model.md#L159), if a historical `StepRecord` contains `ToolArguments::Malformed { raw, error }`, `Context` automatically wraps its arguments field into a valid JSON object (e.g. `{"_malformed_raw": "...", "_parse_error": "..."}`) when assembling `messages`, paired with the subsequent `InvalidToolArgs` tool result for model self-correction—eliminating upstream `400` errors.
2. **`Compaction` Anchor Translation**: Translates `Compaction.summary` returned by `Session` into a valid prior-context message understood by the model (such as a leading `User` summary block with an explicit tag), preserving valid role alternation and tool pairing.
3. **Capabilities and final reports**. Clear `tools` when `tool_calling == false`. When `is_final_step == true`, retain native tool definitions and append a wrap-up notice. Hybrid workers disable hosted search on this step and request a visible report with evidence, coverage and gaps. Read-only workers lower only an explicitly requested effort above `low` to `low` for reporting when explicitly supported, leaving unset, `off`, and `minimal` settings unchanged. For models declaring a context window of at least 65,536 tokens and an output limit above 16,384 tokens, read-only workers request at most 16,384 tokens per generation and respect smaller profile limits. Budget-mode Anthropic requests also preserve output headroom by capping thinking budgets to leave at least a small output reserve (up to 4,096, or a quarter of `max_tokens`). User messages retain image blocks, estimated at one token per 32 × 32 pixel tile (width and height rounded up separately).

---

### 4.6 Local History Cache and Consistency (Cache-Aside)

To avoid issuing a full `SessionLoad` to `Session` on every step and incurring unnecessary bus and SQLite query overhead, `Context` maintains a bounded `SessionHistoryCache` in the main loop (LRU eviction by recently active sessions):

1. **Load on Miss**:
   - Sends `SessionLoad(Effective)` to `Session` to rebuild the session's local cache only when any of the following occurs:
     1. The `session_id` is accessed for the first time or was evicted by LRU;
     2. The local cache was marked dirty by a `SessionTrashChanged` invalidation event;
     3. `expected_seq` continuity check fails (i.e. `committed_delta` does not satisfy `seq == cached.latest_seq + 1`, or `expected_seq != cached.latest_seq` when there is no delta).
2. **Zero-`SessionLoad` Hit on Normal Consecutive Steps**:
   - As a session progresses, when the local cache is ready and `committed_delta.seq == cached.latest_seq + 1`, the new `UserMessage` or `Step` is appended directly in memory to the cache tail and `latest_seq` is advanced—**requiring zero cross-module read requests**.
   - When `Context` itself triggers `SessionSaveMask` or `SessionSaveCompaction` and receives the new `seq` assigned by `Session`, it updates `masked_until_seq` / `Compaction` anchor (pruning compacted entries) and `latest_seq` in the local cache so the next step continues to hit locally.
3. **Active Eviction on Trash and Ephemeral Sub-Session Isolation**:
   - Subscribes to `SessionTrashChanged` events; as soon as a session is moved to trash or purged, its local cache is evicted immediately to prevent reading stale history.
   - **Sub-Session Bypass Isolation (Anti-LRU-Thrashing)**: Single-level `SubAgent` child sessions (`SessionMeta.parent_session_id.is_some()`) live for only one `Run`. `Context` places them in a tiny separate temporary slot rather than the main `SessionHistoryCache` and `TokenCalibrator` LRU queues, preventing parallel child runs from evicting hot main sessions.

---

## 5. `ContextAssemble` State Machine Flow

```mermaid
stateDiagram-v2
    [*] --> CacheLookup: Receive ContextAssemble
    CacheLookup --> Evaluating: Local cache hit (O(1) append committed_delta) & metadata ready
    CacheLookup --> LoadData: Cache miss / seq gap / missing metadata
    LoadData --> Evaluating: Fetch SessionLoad(Effective) + missing ToolList / ModelCapabilities
    Evaluating --> AssembleReady: Below mask watermark (Append-Only)
    Evaluating --> SaveMask: Exceeds mask watermark -> compute batch mask plan
    SaveMask --> CheckingAfterMask: SessionSaveMask persisted & local cache updated
    CheckingAfterMask --> AssembleReady: Below compaction watermark after masking
    CheckingAfterMask --> RunCompact: Still exceeds compaction watermark -> cache-friendly ModelGenerate(InternalSilent)
    RunCompact --> SaveCompact: Receive structured summary -> SessionSaveCompaction persisted & local cache updated
    SaveCompact --> AssembleReady: Restore protected tool defs, runtime skills & goal; check input budget
    SaveCompact --> OverflowError: Still exceeds model context_window
    LoadData --> Cancelled: Priority channel RunCancelNotice
    SaveMask --> Cancelled: Priority channel RunCancelNotice
    RunCompact --> Cancelled: Priority channel RunCancelNotice
    SaveCompact --> Cancelled: Priority channel RunCancelNotice
    AssembleReady --> [*]: Reply ModelInput
    OverflowError --> [*]: Reply SystemError::ContextOverflow
    Cancelled --> [*]: Abort in-flight calls & settle
```

---

## 6. Error Attribution and Observability Metrics

### 6.1 Error Attribution

| Scenario | Error Attribution | Handling |
|---|---|---|
| Still exceeds model max context window after batch masking and fallback compaction | Tier 2 `SystemError::ContextOverflow` | Returned to `Orchestrator` to terminate the current `Run` with a clear prompt to the user |
| `SessionLoad` / `SessionSaveMask` / `SessionSaveCompaction` failure | Tier 2 `SystemError::SessionNotFound` / `StorageError` | Immediately aborts assembly and propagates up to terminate the current `Run` |
| Fallback compaction `ModelGenerate` hits auth failure or service unavailability | Tier 2 `SystemError::ModelProviderError` | Aborts the current `Run` while keeping `Session` at the previous valid anchor |
| Upstream request missing or referencing nonexistent `Profile` / routed model | Tier 2 `SystemError::ProfileNotFound` / `ModelProviderError` | Intercepted and returned early without issuing wasted inference |
| `RunCancel` / `CancellationToken` triggered | Non-fault (normal cancellation flow) | Immediately interrupts pending waits and internal compaction generation; `Orchestrator` settles |

### 6.2 Runtime Observability Metrics

- **Cache Friendliness & Assembly Latency**: `SessionHistoryCache` hit rate and miss reload count, static prefix change rate, average reused history prefix length, `ContextAssemble` P50/P95 latency;
- **Offloading & Compaction Effectiveness**: Batch masking (`ObservationMask`) trigger count and average tokens freed, fallback compaction (`Compaction`) trigger count and latency, `ContextOverflow` count;
- **Progressive Disclosure & Calibration Accuracy**: Count of steps with extension discovery enabled, and delta between estimated tokens and the next step's real `TokenUsage.input_tokens`.
