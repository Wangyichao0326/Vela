**English** | [中文](policy.zh.md)

# Policy Module Detailed Design

> This document is a companion module design to [Architecture Overview](../architecture.md) and [Common Message Contracts and Domain Protocol](../foundation/protocol.md). It defines the responsibility boundaries, four-tier adjudication funnel, batched queued approval flow, cross-mode `shell` risk analysis, scope convergence, and hot-reload mechanism of Vela's permission validation and human approval gating module (`Policy`).

`AuthorizeFilesystem` checks the Profile and declared targets item by item; denials take precedence, and only one-time confirmation is allowed. Grants carry target identity, dynamic path checks, and a revocation signal.

Resumed reads are re-authorized against the original target. Shell resumed reads re-evaluate risk against the original command, and confirmation applies only to reading already-captured output.

Low-level operations uniformly register metadata with `Tool`, and risk levels use the protocol/registry as the single source of truth. `files` and `edit` validate `StaticRules` and working-directory boundaries path by path under their respective tool names and fixed risk levels, with `edit` aggregating a single approval at `Mutating` risk. Version tags do not grant execution permission.

---

## 1. Module Positioning and Design Principles

`Policy` is the gating module in the Vela kernel responsible for **pre-execution tool permission adjudication and human approval suspension**. Mounted on `Bus` as a peer business module, it acts as a **Guardrail** preventing model misoperations (out-of-bounds reads/writes, dangerous commands, unconfirmed side effects).

### Responsibility Boundaries

- **Responsible for**:
  1. **Batched pre-execution adjudication**: Receiving full `tool_calls` batches from `Orchestrator` and producing final `Allow` / `Deny` verdicts per item based on static rules, session temporary grants, and running mode.
  2. **Human approval suspension, progression, and querying**: Publishing `ApprovalRequired` events for operations requiring confirmation, waiting sequentially for frontend `ApprovalSubmit` within a batch, and providing a lightweight `PolicyListPending` interface for reconnects to fetch pending approvals—never blocking the main loop.
  3. **Smart `shell` safety recognition**: All three modes share the same command segmentation, argument classification, and path checking, deciding whether to request approval based on operation level.
  4. **Session temporary grant management**: Maintaining an `AllowForSession` grant cache keyed by `root_session_id`, allowing child Agents to naturally inherit parent session temporary grants.
  5. **Rule and metadata synchronization**: Loading static rules and the tool risk table at startup; asynchronously refreshing `ToolList` on demand at runtime, and hot-reloading static rules in real time on `ConfigUpdated`.
- **Not responsible for**:
  - Providing OS-level sandboxes, containers, or process privilege-drop isolation (belongs to the execution environment layer);
  - Validating JSON Schema syntax or actually executing tools (owned by `Tool`);
  - Persisting configuration source files (owned by `Config`) or conversation history (owned by `Session`).

### Core Design Principles

1. **Guardrails over guesswork—confirm when uncertain**: Commands that cannot be clearly matched to a safe profile or out-of-bounds paths are never guessed as allowed; they always go through `AskUser` for human oversight.
2. **Strictly non-blocking main loop**: While waiting for `ApprovalSubmit`, `ToolList` refresh, or `ConfigGetPolicyRules`, the main loop only registers async state and returns immediately, ensuring millisecond-level response to `RunCancelNotice` and `ShutdownSignal` on the priority lane.
3. **Intuitive and predictable default behavior**: Adjudication order strictly follows the four-tier funnel, default behaviors of `PolicyMode` and `ToolRiskLevel` are transparent, and denied operations uniformly convert to Tier 1 `PolicyDenied` returned to the model for self-correction.
4. **Purely deterministic zero-latency judgment**: All adjudications rely on in-memory rules and lightweight lexical/structural analysis without secondary semantic LLM review.

---

## 2. Internal Architecture and Non-Blocking Model

Following the [bus.md](../foundation/bus.md) specification, `Policy` owns a dedicated OS thread and dual-lane mailbox, paired with a background single-threaded `PolicyWorker` (`vela-policy-worker`) to offload batched policy evaluation and session scope validation, driven by a non-blocking state machine on the main loop:

```mermaid
flowchart LR
    Bus["Bus Dual-Lane Mailbox"] -->|"Priority lane: RunCancelNotice / ShutdownSignal / Worker Callbacks"| Loop["Policy Main Loop Thread (Non-Blocking State Machine)"]
    Bus -->|"Normal lane: PolicyCheck / AuthorizeFilesystem / ApprovalSubmit / ConfigUpdated"| Loop

    Loop -->|"1. Lookup static rules & safe profiles"| Static["StaticRules (Arc Shared Snapshot + Hot Reload)"]
    Loop -->|"2. Lookup session grant cache (key: root_session_id)"| Grants["SessionGrantCache"]
    Loop -->|"3. Lookup tool risk level cache"| RiskCache["ToolRiskCache (tool_name -> ToolRiskLevel)"]
    Loop <-->|"Batch evaluation (BatchEvaluated) / Scope validation (ScopeValidated)"| Worker["PolicyWorker (vela-policy-worker)"]

    Loop -->|"Register & async query on cache miss"| MetaWait["PendingMetadata (Waiting for ToolList Reply)"]
    MetaWait -->|"Send ToolList"| BusOut["BusHandle"]

    Loop -->|"Register item-by-item when human confirmation needed"| AppWait["PendingApprovals (BatchQueue + ReplyHandle)"]
    AppWait -->|"Broadcast ApprovalRequired one by one"| BusOut
    AppWait -->|"Reply to Orchestrator once full batch concludes"| BusOut
```

Responsibilities of internal components:

| Component | Positioning and Responsibilities | Concurrency and Thread Boundaries |
|---|---|---|
| **Main loop thread** | Consumes priority/normal lane messages; drives metadata wait and batched approval state machines; receives `PolicyWorker` callbacks | Exclusive consumer of the `Bus` mailbox; blocking is strictly forbidden |
| **`PolicyWorker`** | Dedicated background worker thread executing expensive batch policy evaluation (`BatchEvaluated`) and `AllowForSession` scope validation (`ScopeValidated`) | Processes task queue serially; calls back main loop via priority lane upon completion |
| **`StaticRules`** | Stores static `Deny` / `Allow` rules, built-in high-risk protections, and smart command profiles; supports immediate hot-reload replacement | Shared read-only with `PolicyWorker` via `Arc` |
| **`SessionGrantCache`** | Stores approved `ApprovalScope` lists keyed by `root_session_id` (with per-session entry cap eviction) | Exclusive read/write on the main loop thread |
| **`ToolRiskCache`** | Caches `ToolRiskLevel` of registered tools; fetched at startup and refreshed asynchronously via `ToolList` on unknown tools | Read by `PolicyWorker` via `Arc` snapshot |
| **`PendingMetadata`** | Holds `PolicyCheck` contexts waiting on `ToolList` replies due to missing tool risk metadata | Exclusively maintained by the main loop thread |
| **`PendingApprovals`** | Manages batch queues awaiting human confirmation, the currently active `ApprovalId`, and corresponding `ReplyHandle`s | Exclusively maintained by the main loop thread |

---

## 3. Message Contracts (Command and Event)

Following the capability micro-contract principles in [protocol.md](../foundation/protocol.md), this section defines inbound `Command`s handled by `Policy`, outbound collaborative queries, and broadcast outbound `Event`s.

### 3.1 Inbound Commands

#### `PolicyCheck` (Batched Tool Call Policy Check)

Initiated by `Orchestrator` in a single batch per step after the model returns `tool_calls`, carrying the current `policy_mode` and workspace root path.

```text
PolicyCheck (Command)
├── policy_mode: PolicyMode              // Runtime permission mode at check time
├── expected_config_revision: u64        // Source ConfigState revision for proactive reconciliation if local rules lag
├── working_directory: PathBuf           // Canonicalized workspace root path associated with the session
├── tool_calls: Vec<ToolCall>            // Ordered list of tool calls requested by the model in this Step
└── cancellation: CancellationToken      // Cancellation token bound to the corresponding Run
```

**Reply (`Result<PolicyCheckReply, SystemError>`)**:

```text
ToolCallVerdict
├── Allow { matched_rule: Option<String> }
└── Deny  { reason: String }             // Converted by Orchestrator to Tier 1 PolicyDenied

PolicyCheckReply
└── verdicts: Vec<ToolCallVerdict>       // Length and order strictly match input tool_calls 1-to-1
```

> Note: `AskUser` is an internal suspended intermediate state in `Policy`; only after obtaining user confirmation and converging to `Allow` or `Deny` is the final `PolicyCheckReply` returned to `Orchestrator`.

#### `AuthorizeFilesystem` and `PolicyUpdateModes`

- **`AuthorizeFilesystem`**: Receives filesystem plans (`files` / `edit`) forwarded by `Orchestrator`, adjudicates paths and write permissions item-by-item or in batch, suspends for approval, and replies upon finalization; coordinates with `FilesystemCancelled` control signals to clean up cancelled in-flight authorizations.
- **`PolicyUpdateModes`**: Updates the mode for in-progress checks. Batches awaiting approval are re-evaluated under the new mode, while already-submitted human decisions and static deny rules remain in effect.

#### `ApprovalSubmit` (Submit Human Approval Decision)

Dispatched to `Policy` by `Gateway` upon receiving frontend `approval.submit`, paired with a previously broadcast `ApprovalRequired` via `approval_id`.

```text
ApprovalSubmit (Command)
├── approval_id: ApprovalId
└── decision: ApprovalDecision           // AllowOnce | AllowForSession { scope } | Deny { reason }
```

**Reply (`Result<ApprovalSubmitAck, ApprovalSubmitError>`)**:
- If it matches a valid pending item and `scope` passes validation (e.g., not attempting to grant whole-tool permission to `shell`): advances the batch state machine and returns an acknowledgment.
- If `approval_id` does not exist / has expired (e.g., the Run was cancelled) or `scope` is invalid: returns a structured error prompt without affecting the main flow.

#### `PolicyListPending` (Query Pending Human Approvals)

Sent by `Gateway` when a client reconnects or opens a session (`session.get`), returning the list of approvals currently awaiting user confirmation.

```text
PolicyListPending (Command)
└── root_session_id: SessionId           // Root session ID (includes pending items spawned by child sessions)
```

**Reply (`Result<Vec<PendingApprovalItem>, SystemError>`)**: Returns full rendering fields for currently pending items (`approval_id`, `session_id`, `run_id`, `tool_call_id`, `tool_name`, `risk_level`, `reason`, `args_summary`, `suggested_scopes`), or an empty list if none are pending.

#### Control-Plane Message Handling

- **`RunCancelNotice` / `FilesystemCancelled` / `ShutdownSignal` (Priority lane)**: Dequeued first by the main loop to immediately clear pending batches and items in `PendingMetadata` and `PendingApprovals` for the corresponding `run_id` (or all active tasks), finalizing safely and releasing resources per the cancellation contract.

---

### 3.2 Outbound Collaborative Requests and Event Subscriptions

| Direction | Message Name | Target / Source Module | Purpose and Trigger Timing |
|---|---|---|---|
| **Outbound Command** | `ToolList` | `Tool` | Fetched at module startup to initialize `ToolRiskCache`; refreshed asynchronously on uncached tool names |
| **Outbound Command** | `ConfigGetPolicyRules` | `Config` | Asynchronously fetches latest static rules upon receiving `ConfigUpdated` containing `ConfigSection::Policy` |
| **Subscribed Event** | `ConfigUpdated` | `Config` | Listens for policy config changes to trigger non-blocking rule hot-reloads |

---

### 3.3 Outbound Events

Broadcast non-blockingly via `Bus`, routed by `Gateway` to frontend connections subscribed to the `root_session_id` in the envelope:

| Event Name | Core Fields | Trigger Timing and Semantics |
|---|---|---|
| **`ApprovalRequired`** | `approval_id: ApprovalId`, `tool_call_id: ToolCallId`, `tool_name: String`, `risk_level: ToolRiskLevel`, `reason: String`, `args_summary: String`, `suggested_scopes: Vec<ApprovalScope>` | Broadcast when a tool call is adjudicated as requiring human confirmation so the frontend pops up an approval UI; multiple pending items in the same batch are broadcast one by one in order |
| **`ApprovalWithdrawn`** | `approval_id: ApprovalId` | Broadcast when a pending approval is withdrawn due to `PolicyUpdateModes` re-evaluation, cancellation, or timeout, instructing the frontend to close the corresponding approval card |

---

## 4. Core Mechanisms Detailed Design

### 4.1 Pre-Routing and Four-Tier Adjudication Funnel

Upon receiving `PolicyCheck`, special items in the batch are pre-routed first, and remaining valid calls pass sequentially through the four-tier adjudication funnel:

1. **Pre-routing (eliminating meaningless prompts)**:
   - **Malformed arguments bypass**: If `tool_call.arguments` is `ToolArguments::Malformed`, immediately judge `Allow` and pass through to `Tool`—where [tool.md](./tool.md#L160) entry validation intercepts it and returns `InvalidToolArgs` for model self-correction, avoiding asking the user to approve broken JSON.
   - **Unregistered tool bypass**: If the tool name is absent from `ToolRiskCache`, suspend the batch and asynchronously send `ToolList` to refresh the cache; if still absent after refresh, likewise judge `Allow` and pass through to `Tool` to return `ToolNotFound`, avoiding meaningless prompts when the model hallucinates fake tool names.
   - External tools prefixed with `mcp__` do not use the unregistered tool bypass. If still not found after refresh, only an explicit static grant can waive confirmation.

2. **Four-tier adjudication order**

   1. Check static denies and protected paths, and analyze the operation level. Hits on forbidden rules are denied immediately.
   2. Match static allow rules. Critical-risk operations still retain one-time confirmation.
   3. Evaluate against the current mode's auto-execution ceiling. Calls already meeting the threshold do not consult temporary grants.
   4. For calls still requiring approval, check grants matching the current operation within the root session. If none match, submit to the approval queue.

#### Default Approval Matrix

`ToolRiskLevel` continues to represent the declared level of a registered tool. Internal `Level` represents the operation level of a specific call, and `Risk` also provides the reason. The default mode is `WorkspaceAuto`.

| Operation Level | Examples | Interactive | WorkspaceAuto | FullAuto |
|---|---|---|---|---|
| L0 SafeRead | In-workspace reads, Git queries, read-only pipes, simple queries to known doc sites | Auto | Auto | Auto |
| L1 Workspace | Edits, small ordinary file deletions, local commits | Approve | Auto | Auto |
| L2 Development | Builds, tests, project binaries, dependency downloads, ordinary HTTP downloads | Approve | Auto | Auto |
| L3 Elevated | Ordinary out-of-bounds read/write, discarding changes, remote push, dynamic scripts, global tool installs | Approve | Approve | Auto |
| L4 Critical | Force push, publishing, system package management, deleting entire workspace | One-time Approve | One-time Approve | One-time Approve |
| L5 Forbidden | Static deny hits, protected paths, built-in catastrophic commands | Deny | Deny | Deny |

Registered MCP tools use the declaration in the local tool manifest. Read-only tools are treated as L0, mutating tools as L3, and destructive tools as L4. Currently, the MCP module registers uniformly as `Mutating` and cannot distinguish production releases, ordinary writes, and read-only queries by tool name alone. `mcp:` and `tool:` in configuration can explicitly allow or deny them.

---

### 4.2 Batched Sequential Approval Queue and Intra-Batch Reuse

After initial screening of a single-step `PolicyCheck` through the four-tier funnel, if **no `AskUser` items exist**, the main loop immediately replies to `Orchestrator`; if 1 or more `AskUser` items exist, they advance sequentially through the following state machine:

```mermaid
stateDiagram-v2
    [*] --> Evaluating: Receive PolicyCheck
    Evaluating --> WaitMetadata: Uncached tools present -> Async ToolList
    WaitMetadata --> Evaluating: Receive ToolList reply & refresh cache
    Evaluating --> ReplyReady: No AskUser items
    Evaluating --> WaitApproval: Pop 1st AskUser item & broadcast ApprovalRequired
    WaitApproval --> ReEvaluateBatch: Receive ApprovalSubmit
    ReEvaluateBatch --> WaitApproval: Queue still has AskUser items -> Broadcast next
    ReEvaluateBatch --> ReplyReady: Queue empty
    WaitMetadata --> Cancelled: Priority lane RunCancelNotice
    WaitApproval --> Cancelled: Priority lane RunCancelNotice
    ReplyReady --> [*]: Reply PolicyCheckReply
    Cancelled --> [*]: Clean up pending state
```

Three core intra-batch behavioral contracts:
1. **Sequential popup prompts**: Multiple pending items in the same batch do not flood the frontend simultaneously; only 1 `ApprovalRequired` is emitted at a time, advancing to the next only after receiving its `ApprovalSubmit`.
2. **Immediate intra-batch grant reuse**: When the user chooses `AllowForSession { scope }` for the current item, after writing to the `root_session_id` cache, **immediately re-evaluate remaining unprompted items in the batch queue using the new grant**—matching items convert directly to `Allow` without repeatedly prompting the user for similar operations.
3. **Isolated single-item denial and indefinite human wait**: If an item is `Deny`ed by the user, only that item is marked `Deny` while the rest of the batch continues; waiting for human confirmation **has no timeout limit** (remains suspended until user submission or `RunCancelNotice` / `ShutdownSignal`).

---

### 4.3 Shell Command Analysis

- `shell_lexer.rs` extracts command segments, redirections, and dynamic syntax. `shell_profiles.rs` classifies commands and their arguments. `shell.rs` tracks the working directory, checks paths, and takes the highest risk across segments. If any segment hits a forbidden rule, the entire command is denied.
- `git status && git diff --stat` is L0, while redirection writing to project files is at least L1. `git fetch` is L2, normal push is L3, and force push is L4. Scripts containing command substitution or indeterminable scope are at least L3.
- Both file tools and command paths expand existing symlinks and canonicalize paths. Read-only exceptions outside the workspace include specific system headers, toolchain sources, dependency caches, and the current process's Shell output files. Writes do not receive read-only exceptions.
- `files` and `edit` require declared paths to match canonicalized paths. When case differences or symlinks cause a mismatch, `access_denied` and `noncanonical_path` are returned, prompting to use the direct path with the casing shown by `list`. Other path policy denials are tagged `path_policy`. Both prompt types report only the operation index, category, and suggestion without echoing paths or rules.
- Cleaning build directories checks project files and artifact markers. For example, `target` requires a sibling `Cargo.toml` and cache markers or Rust compiler info inside the directory. Directory name alone does not grant cleanup permission.
- `WorkspaceAuto` assumes the user trusts the project, build scripts, and local binaries. Static analysis covers only the command text and paths visible at check time. Shell runs as the host user; network and file operations inside programs have no runtime isolation.

---

### 4.4 `ApprovalScope` Convergence and Anti-Bypass Constraints

To balance usability with safety guardrails, `ApprovalScope` converges to **3 exact scopes**:

```text
ApprovalScope
├── Tool { tool_name: String }                           // Grant entire tool (strictly forbidden for Destructive / shell)
├── PathPrefix { tool_name: String, root_path: PathBuf } // Grant file tools access to a specified canonicalized directory subtree
└── CommandPrefix { tokens: Vec<String> }                // Grant shell execution of simple commands with a specific lexical token prefix
```

Anti-bypass and suggestion policy rules:

1. **Forbid whole-tool grants for `shell`**: Tools with `ToolRiskLevel::Destructive` (including `shell`) **never generate and never accept `ApprovalScope::Tool`**.
2. **Path prefix traversal protection**: When generating and validating `PathPrefix`, paths are uniformly canonicalized to real absolute paths (`canonicalize`) and verified not to cover sensitive system blacklist paths.
3. **Lexical matching and safety gates for command prefixes**:
   - Uses **full tokenized prefix matching** (`cmd_tokens.starts_with(&prefix.tokens)`), preventing string-prefix vulnerabilities like `"ls"` accidentally allowing `"lsof"`.
   - **Cases where generating or matching `CommandPrefix` is refused** (only `AllowOnce` allowed):
     - Commands containing compound connectors, redirections, or command substitutions (`;`, `&&`, `||`, `|`, `>`, `$(`, `` ` ``, etc.; exempting `2>&1` and `>/dev/null`);
     - Interpreters and wrapper commands: `sh`, `dash`, `bash`, `zsh`, `fish`, `python`/`python3`, `node`, `ruby`, `perl`, `eval`, `env`, `xargs`, `sudo`, `su`, `doas`, `exec`;
     - High-risk verbs: `rm`, `rmdir`, `mv`, `chmod`, `chown`, `dd`, `mkfs`, `kill`, `pkill`, `curl`, `wget`.
   - **Minimum granularity suggestions for multi-subcommand tools**: When generating `suggested_scopes` for tools like `cargo`, `git`, `npm`, `pnpm`, `yarn`, `docker`, `kubectl`, at least the first **2 tokens** are extracted (e.g., `["cargo", "test"]`). `npm run` also requires specifying the script name. Normal pushes only offer session grants for simple calls that explicitly specify remote name and branch (e.g., `git push origin feature`).

---

### 4.5 Session Grant Inheritance, Tool Cache, and Hot Reload

Submitted grant scopes must be options provided by the current approval and match the current call. Both intra-batch reuse and subsequent hits require matching mode, canonicalized workspace, working directory, and operation risk. High-impact operations, discarding changes, and dynamic scripts do not offer session grants. Out-of-workspace file grants are limited to path scopes.

1. **Sub-Agent grant inheritance (`root_session_id`)**:
   - `SessionGrantCache` uniformly keys on `root_session_id` from envelope `TraceContext` (falling back to `session_id` if empty).
   - `SubAgent` delegation calls themselves bypass `PolicyCheck`; once the main session approves an `AllowForSession`, all parallel single-layer child sessions spawned from that main session automatically inherit the same temporary grants when executing normal tools, avoiding repeated user interruptions; each root session enforces an entry cap (e.g., `256` entries, evicted via LRU).
2. **Lazy tool metadata refresh**:
   - At module startup, sends a `ToolList` to `Tool` to build the initial `ToolRiskCache`.
   - At runtime, if a new Mode B plugin (e.g., MCP tool) mounts, the first time `Policy` encounters the uncached tool name it parks the current `PolicyCheck` in `PendingMetadata`, asynchronously fetches `ToolList` to refresh the cache, and then resumes adjudication.
3. **Immediate hot-reload effect and revision reconciliation**:
   - During startup assembly, `Config` injects the initial `PolicyStaticConfig` (with initial `revision`).
   - At runtime, upon receiving a `ConfigUpdated` event containing `ConfigSection::Policy`, `Policy` asynchronously sends `ConfigGetPolicyRules` to `Config` to fetch the latest static rules table and atomically swaps it in; additionally, if `PolicyCheck` arrives with `expected_config_revision > local_revision` (even if a prior event was dropped), it proactively fetches the latest rules before adjudicating. New rules **take effect immediately for all subsequent `PolicyCheck`s** (older approvals currently waiting for user clicks remain stable and are not forcibly interrupted; explicit runtime mode switching re-evaluates pending approvals).

---

## 5. Error Attribution and Observability Metrics

### 5.1 Error Attribution

| Scenario | Error Attribution | Handling |
|---|---|---|
| Hit `Static Deny` or user clicks `Deny` during approval | Tier 1 `ModelFacingError::PolicyDenied` | Auto-denials uniformly return an `access_denied` prompt to avoid leaking protected paths or rule text into model history; human denials preserve user feedback |
| Malformed arguments or unregistered fake tool name | Delegated to `Tool` as Tier 1 error | `Policy` passes through directly; `Tool` entry returns `InvalidToolArgs` / `ToolNotFound` respectively |
| Invalid/expired `approval_id` or illegal `scope` in `ApprovalSubmit` | Local management operation error | Returns a clear rejection reason to `Gateway` without affecting healthy running approvals |
| Infrastructure failures such as `BusError` on `ToolList` / `ConfigGetPolicyRules` | Tier 2 `SystemError` | Returned to `Orchestrator` to terminate the current `Run` and finalize safely |

### 5.2 Runtime Observability Metrics

- **Adjudication statistics**: Counts of items pending approval grouped by mode and operation level. `asked_user` counts initially screened items, while `prompts_sent` counts actually published approval events; intra-batch grant reuse reduces the latter. Debug logs record tool name, mode, level, reason, and verdict, without recording command arguments.
- **Approvals and latency**: Current `PendingApprovals` / `PendingMetadata` queue sizes, average human approval wait duration, count of pending approvals withdrawn due to `RunCancel`, and rule hot-reload update count.
