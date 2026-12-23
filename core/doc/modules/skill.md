**English** | [中文](skill.zh.md)

# Skill Module Detailed Design

Skill activation still requires `read_skill_page` permission. Each page is pre-checked by `Policy`, then read from the discovered `SKILL.md` via the private `ReadSkillPage`. Out-of-workspace skills also go through the approval policy.

> This document is a companion module design to [Architecture Overview](../architecture.md) and [Common Message Contracts and Domain Protocol](../foundation/protocol.md). It defines the responsibility boundaries, scanning and indexing model, single-turn activation state machine, permission and trust rules, budget constraints, and error attribution of Vela's skill indexing and activation module (`Skill`, crate `vela-skill`).

---

## 1. Module Positioning and Design Principles

`Skill` is an independent Bus extension module (`ModuleId = "skill"`) in the Vela kernel responsible for **Agent Skills metadata indexing and single-turn activation**. Upward, it provides the `PrepareSkills` single-turn preparation entry to `Orchestrator` and index/toggle queries to the frontend; downward, it reuses `Policy` approvals and `Tool`'s `ReadSkillPage` to read skill bodies—neither adjudicating permissions itself nor opening skill files to read their contents.

### Responsibility Boundaries

- **Responsible for**:
  1. **Indexing**: Scanning user directories, additional directories, and project directories at startup, parsing only bounded YAML frontmatter to produce an immutable `SkillCatalog` (name, description, absolute path, optional metadata, and local diagnostics).
  2. **Index service**: Responding to `SkillList` / `SkillControl` / `SkillReload`, maintaining in-process enable/disable and project trust settings, and performing rescans and atomic swaps on a dedicated scanner thread.
  3. **Single-turn preparation**: Resolving explicit user mentions (`$name`) and model `activate_skill` requests into the turn's `RunSkills` (visible catalog + activated bodies + accumulated byte count).
  4. **Controlled body reading**: Issuing `PolicyCheck` → `ReadSkillPage` page by page, reconstructing the body and re-validating frontmatter, bounded by a 128 KiB total budget.
  5. **Local diagnostics**: Keeping invalid entries, shadowed entries, and out-of-bounds roots as `SkillDiagnostic`s, never sending them to the model.
- **Not responsible for**:
  - Permission adjudication or human approval (owned by `Policy`; `Skill` only issues `PolicyCheck`);
  - Implementing file reading (owned by `Tool`'s `ReadSkillPage`), nor holding file handles between requests;
  - Persisting any skill state: `RunSkills` lives only in the turn's `WorkingState` and is never written to `Session`;
  - Deciding whether the catalog is injected into prompts or how it is paginated (owned by `Context`), nor whether the model sees `activate_skill` / `discover_skills`;
  - Executing scripts or preloading resources declared by skills (still goes through regular tools and `Policy`).

### Core Design Principles

1. **Bounded metadata, page-by-page body authorization**: Indexing reads only the first 16 KiB header of each `SKILL.md`; activation re-adjudicates read permission for every page.
2. **Immutable index snapshot**: `SkillCatalog` is held via `ArcSwap` and replaced atomically only after a successful rescan, so readers always see a consistent snapshot and scanning IO never blocks readers.
3. **Single-turn effective, never persisted**: `RunSkills` is ephemeral context; bodies participate in assembly only as user-level supplemental messages for the current turn, never entering raw messages or internal compaction requests.
4. **Serial, cancellable paginated activation**: Multiple skills in the same turn are activated one by one in mention order, reading one page at a time; pending activations are registered in a local `pending` table keyed by `MessageId` to match replies without blocking the main loop.
5. **Tighten-only permissions**: The usable scope is the intersection of `read_skill_page`, `skill:<name>`, `activate_skill`, and `discover_skills` in the Profile's `ToolFilter`; metadata declared by the skill itself (such as `allowed-tools`) is never used as an authorization basis.

---

## 2. Internal Architecture and Non-Blocking Model

Following the [bus.md](../foundation/bus.md) specification, `Skill` owns a dedicated OS thread and dual-lane mailbox, offloading rescans to a dedicated scanner thread while the main loop handles only lookups, state progression, and non-blocking dispatch:

```mermaid
flowchart LR
    Bus["Bus Dual-Lane Mailbox"] -->|"Normal lane: PrepareSkills / SkillList / SkillControl / SkillReload / SkillUpdateModes"| Loop["Skill Main Loop Thread (Non-Blocking)"]

    Loop -->|"Read current snapshot"| Catalog["SkillCatalog (ArcSwap, Immutable Snapshot)"]
    Loop -->|"Register pending activation"| Pending["pending: MessageId -> Activation"]
    Loop -->|"Correlate reply"| Pending
    Loop -->|"Rescan request"| Scanner["Scanner Thread vela-skill-scan (Queue depth 4)"]

    Scanner -->|"ConfigGetSkillDirs (2s)"| Out["BusHandle"]
    Scanner -->|"Atomic swap on scan success"| Catalog

    Loop -->|"PolicyCheck (once per page)"| Out
    Loop -->|"ReadSkillPage"| Out
```

Responsibilities of internal components:

| Component | Positioning and Responsibilities | Concurrency and Thread Boundaries |
|---|---|---|
| **Main loop thread** | Consumes dual-lane mailbox; serves query commands; drives the paginated activation state machine; matches `PolicyCheck` / `ReadSkillPage` replies | Exclusive consumer of the `Bus` mailbox; each step completes in microseconds in memory |
| **`SkillCatalog`** | Immutable snapshot: `skills: Arc<[SkillSummary]>` (sorted by name), `metadata: BTreeMap<String, SkillMetadata>`, `diagnostics: Vec<SkillDiagnostic>` | Shared read via `ArcSwap`; replaced atomically only by the scanner thread |
| **`Scanner`** | Background serial rescan: fetches current additional directories from `Config` (2 s budget), then scans disk and `store`s the new snapshot | Dedicated `vela-skill-scan` thread; `SyncSender` queue depth 4, returning `BackpressureTimeout` when full; `Drop` closes queue and `join`s |
| **`SkillSettings`** | In-process `disabled: BTreeSet<String>` and `trust_project: bool` | Exclusive read/write on the main loop thread; not persisted, reset on process exit |
| **`pending`** | `MessageId -> Activation`: stores original request, `TraceContext`, reply handle, pending activation queue, and page buffer | Exclusively maintained by the main loop thread |

---

## 3. Message Contracts (Command and Event)

Following the capability micro-contract principles in [protocol.md](../foundation/protocol.md), `Skill`'s capability contracts are defined in `contracts::skill`, with all commands registered on `DeliveryLane::Normal`.

### 3.1 Inbound Commands

#### `PrepareSkills` (Single-Turn Skill Preparation)

Sent by `Orchestrator` after persisting the raw user message and before initiating inference; re-sent as `Activate` when the model invokes `activate_skill`.

```text
PrepareSkills (Command)
├── selection: SkillSelection
│   ├── Initial(Option<String>)                 // First step: raw user input text; None for child Runs
│   └── Activate { name, snapshot }             // Model request: exact name + existing RunSkills snapshot for this turn
├── filter: ToolFilter                          // Profile allowlist (sole authorization source for body reads & catalog disclosure)
├── policy_mode: PolicyMode                     // Permission mode used for each page's PolicyCheck
├── revision: u64                               // Profile's config_revision for Policy reconciliation
├── workspace: PathBuf                          // Session workspace root path
└── cancellation: CancellationToken             // Cancellation token bound to the corresponding Run
```

**Reply (`Result<RunSkills, SystemError>`)**:

```text
RunSkills
├── catalog: Arc<[SkillSummary]>                // Catalog visible to the model this turn (filtered by filter/trust/enabled)
├── loaded_bytes: usize                         // Cumulative body byte count (+1 per line), bounded by 128 KiB
└── active: Vec<(SkillSummary, Arc<str>)>       // Activated skills and their bodies, in activation order
```

Failures uniformly return `SystemError::SkillActivation(String)` (e.g., `$<name>: <reason>`, or `"unknown skill"` when `Activate` misses the index).

#### `SkillList` / `SkillControl` / `SkillReload`

| Command | Purpose | Reply |
|---|---|---|
| `SkillList` | Reads the index snapshot and enable/trust settings at a single point in time | `(Arc<SkillCatalog>, SkillSettings)` |
| `SkillControl::Enabled(name, bool)` | Enables/disables the named skill; returns `SkillActivation("unknown skill")` if absent from index | `Result<(), SystemError>` |
| `SkillControl::TrustProject(bool)` | Allows/revokes current project skills from participating in model auto-discovery | `Result<(), SystemError>` |
| `SkillReload` | Re-fetches additional directories from `Config` and rescans, atomically swapping the index on success | `Result<Arc<SkillCatalog>, SystemError>` |

`SkillReload` executes serially on the scanner thread: if the queue is full, it immediately returns `BusError::BackpressureTimeout { target: "skill scanner" }` without queuing or blocking the main loop.

#### Control-Plane Message Handling

- `Skill` does **not** register priority-lane handlers and subscribes to no Events: cancellation is detected cooperatively via the request's `CancellationToken` (checked before each send, returning `SkillActivation("cancelled")` if cancelled).
- **`SkillUpdateModes(PolicyUpdateModes)`**: Writes the new permission mode into all pending activations (matched by `run_id`), then forwards the same update to `Policy` to re-evaluate pending approvals; `Policy`'s reply is absorbed by a no-op handler.

### 3.2 Outbound Collaborative Commands

| Direction | Message | Target Module | Purpose and Trigger Timing |
|---|---|---|---|
| **Outbound Command** | `PolicyCheck` | `Policy` | Issued before reading each body page, carrying `policy_mode`, `expected_config_revision`, `working_directory`, a single `read_skill_page` call, and cancellation token |
| **Outbound Command** | `ReadSkillPage` | `Tool` | Issued after check passes, passing skill description, start line, and cancellation token, returning `SkillPage` |
| **Outbound Command** | `ConfigGetSkillDirs` | `Config` | Reads current additional directories before rescanning, with a 2 s budget |
| **Outbound Command** | `PolicyUpdateModes` | `Policy` | Forwarded upon receiving `SkillUpdateModes` to trigger re-evaluation of pending approvals |
| **Handle Reply** | `PolicyCheck` / `ReadSkillPage` | — | Retrieves the corresponding activation task from `pending` by `correlation_id` and advances the state machine |

### 3.3 Outbound Events

**`Skill` publishes no Events.** Indexing and activation progress are local state, exposing only query surfaces:

- Frontends obtain a Profile-filtered skill view via `VelaCore::extension_catalog` (see Section 4.5);
- In-session visibility is reflected by `Context` through prompts and tool lists rather than event streams.

---

## 4. Core Mechanisms Detailed Design

### 4.1 Scan Order, Root Constraints, and Priority

Index roots are scanned in a fixed order, first-come-first-served:

1. User directory `~/.agents/skills` (source tagged `user`);
2. Each additional directory in config `extensions.skill_dirs` (`user`);
3. Workspace `<workspace>/.agents/skills` (source tagged `project`).

Constraint rules:

- Each root is `canonicalize`d first; bounded **user and project directories** are silently skipped if absent (`NotFound`), while absent **additional directories** and other errors are recorded as diagnostics. Additional directories are unbounded, whereas project and user roots are bounded—if a symlinked root escapes its base directory, `skill root escapes its source` is reported and the entire root is skipped;
- Duplicate roots after canonicalization are scanned only once;
- Each subdirectory must contain `SKILL.md`, whose canonicalized path must fall within the current root, be a regular file, and be valid UTF-8, otherwise a diagnostic is recorded;
- For duplicate skill names, only the **first** valid entry takes effect; subsequent entries are recorded as `shadowed by <winner path>` diagnostics;
- The catalog is merged via `BTreeMap` and emitted as a sorted `Arc<[SkillSummary]>`, enabling runtime binary search by name;
- Diagnostics are sorted by path, used strictly for local display, and never enter model context.

### 4.2 Bounded Frontmatter and Naming Rules

Indexing reads only the header; bodies are never read during indexing:

| Constraint | Rule |
|---|---|
| Read limit | Header reads at most 16 KiB (`take(16 * 1024)`); exceeding reports `missing delimiter or header exceeds 16 KiB` |
| Header delimiters | Optional BOM on first line, followed by `---` up to the next `---`; YAML parse failure reports `invalid YAML or missing name/description` |
| Name | 1–64 chars, allowing only `-` and lowercase alphanumeric characters; cannot start/end with `-` or contain `--` |
| Name consistency | `name` must exactly match its containing directory name, otherwise reports `invalid name or directory mismatch` |
| Description | 1–1024 chars, multi-line collapsed into single space-separated line |
| Compatibility | `compatibility` is optional; if present, must be 1–500 chars |
| Other fields | `license`, `metadata` (key-value map), and `allowed-tools` are preserved verbatim in local metadata and **never participate in any authorization decision** |

During activation, once `ReadSkillPage` retrieves the body, it runs through the same header parser and returns everything after the header as the body; an empty body reports `SKILL.md has no instructions`.

### 4.3 Explicit Mention Parsing (`$name`)

Raw user text passed by `Orchestrator` is parsed by `Skill` into a mention list:

- Skips all content inside fenced code blocks (` ``` ` / `~~~`, paired toggles);
- Skips inline backtick-wrapped segments (even-indexed segments when split by `` ` ``);
- Recognizes only tokens starting with `$` that pass `valid_name` validation;
- Strips trailing full-width/half-width punctuation (`，。！？：、,.!?:;；`) from tokens;
- Mentions not matching the index are **silently ignored** without generating diagnostics or preserving raw text; duplicate names are deduplicated by first occurrence.

### 4.4 Single-Turn Activation State Machine

Activation is a serial "queue + paginated read + approval" pipeline, processing multiple skills sequentially within the same turn:

1. **Construct snapshot**: `Initial` initializes `RunSkills.catalog` with the full index; `Activate` takes ownership (`std::mem::take`) of the turn's snapshot carried by the model request, so activated bodies and cumulative bytes accumulate across calls.
2. **Resolve queue**: Binary-searches the snapshot catalog in mention order (or the single name for `Activate`); missing names report `unknown skill` in required scenarios and are skipped otherwise; then filters out disabled or unauthorized entries (missing `read_skill_page` or `skill:<name>`).
3. **Catalog convergence**: Only `Initial` performs auto-discovery filtering (see Section 4.5), avoiding looking up explicit mentions against an already-filtered catalog.
4. **Fetch next page**: Constructs a `read_skill_page` call for the head skill with `tool_call_id` shaped like `skill-<MessageId>-<name>` and arguments `{"path": <abs_path>, "start_line": <next_start_line>}`, then issues `PolicyCheck`.
5. **Approval verdict**: Must receive exactly one verdict; `Allow` proceeds, `Deny { reason }` converts to `$<name>: <reason>`, and any other form reports `invalid policy reply`.
6. **Execute read**: Issues `ReadSkillPage`, returning complete UTF-8 lines and an optional next-page start line.
7. **Validate pagination**: Accumulates `loaded_bytes` by raw text byte count, aborting immediately if total exceeds 128 KiB.
8. **Next page or finalize**: If more pages exist, validates line-number continuity and loops back to Step 4. Once finished, pops the head skill, re-parses its header, appends its body to `active`, clears the buffer, and resets the start line.
9. **Commit**: Replies with `RunSkills` once the queue is empty; any step failure terminates preparation with `SystemError::SkillActivation`.

> Note: Throughout this process, `Skill` communicates exclusively via `Bus`; while waiting for approval or reads, the main loop continues serving other requests, and pending tasks are precisely correlated by `MessageId` without cross-talk.

### 4.5 Permissions, Trust, and Progressive Disclosure

**Per-name admission (explicit activation)** requires all of:

- `filter` allows `read_skill_page`, otherwise reports `$<name>: disabled by profile`;
- `filter` allows `skill:<name>`;
- The name is not disabled by the operator (explicit activation when disabled reports `$<name>: disabled`).

**Auto-catalog (model-visible catalog for `Initial`)** additionally requires:

- `filter` allows `activate_skill`;
- The skill is not disabled;
- The skill comes from a user directory, or the current project is trusted (`trust_project`).

Project skills are excluded from the auto-catalog by default; users can activate them explicitly via `$name`, or enable auto-discovery for the current project via `/skills trust`.

**`Context`-side disclosure policy**:

- The system prompt contains only fixed discovery and activation instructions. Whether the catalog is empty does not affect the native tool list.
- `activate_skill` requires both `activate_skill` and `read_skill_page` to be allowed. `discover_skills` additionally requires `discover_skills` to be allowed.
- `Orchestrator` searches the current turn's catalog by `query` and `offset`. Each page returns at most five `(name, description)` pairs plus `next_offset`, without returning paths.
- `WorkingState.skill_positions` records where each skill was first activated. Subsequent requests in the same turn preserve the full body and relative path resolution info at that position. If compaction overwrites that position, the body is restored from memory after the summary.
- Bodies belong to turn runtime state: they are re-attached from `WorkingState` during assembly without being written to raw messages, and stripped before constructing internal compaction requests so bodies are not compacted into session summary anchors.

### 4.6 Child Runs, Cancellation, and Hot Reload

- **Child Runs**: Child sessions carry no user input, so `Orchestrator` initiates preparation with `Initial(None)`, leaving the queue empty and activating no skills; the catalog is still filtered by the child Run's (stricter) `filter`, and bodies must be explicitly activated inside the child Run via `activate_skill`.
- **Cancellation**: `Skill` checks the token before every `PolicyCheck` / `ReadSkillPage` send and exits with `SkillActivation("cancelled")` if cancelled; `Policy` short-circuits cancelled requests with `MailboxClosed { target: "policy-cancelled" }`.
- **Hot reload**: After `VelaCore::reload_config` applies config successfully, it calls `reload_skills`, which sends `SkillReload` to `Skill` (5 s budget); callers using low-level `ConfigReload` directly do not trigger a rescan and must send `SkillReload` themselves. Rescans reuse the same scanner thread while the old snapshot continues serving.

### 4.7 Budgets and Limits Summary

| Item | Limit | Notes |
|---|---|---|
| Single `SKILL.md` header | 16 KiB | Read cap during indexing; exceeding marks invalid |
| Name / Description / Compatibility | 64 / 1024 / 500 chars | Name must also match directory name |
| Single-turn total body size | 128 KiB | Includes newline count per line; exceeding aborts turn prep |
| Scan queue | 4 | Returns `BackpressureTimeout` when full without queuing |
| `ConfigGetSkillDirs` | 2 s | Scanner thread wait budget |
| `SkillReload` (Core side) | 5 s | Request budget for frontend reload path |
| Catalog prompt budget | `(window / 4).clamp(512, 16384)` bytes | Reserves 100 extra bytes per line |
| `discover_skills` pagination | 5 items/page, `query` ≤ 128 chars | Returns only names and descriptions |

---

## 5. Error Attribution and Observability Metrics

### 5.1 Error Attribution

| Scenario | Error Attribution | Handling |
|---|---|---|
| Explicit activation (`Initial`) parse or read failure | Tier 2 `SystemError::SkillActivation` | Terminates turn via `fail_run` before calling model; `Session` stops at a valid Step boundary |
| Model-initiated `activate_skill` returns `SkillActivation` | Tier 1 `ModelFacingError::ToolExecFailed` (`retryable = false`) | Returned to model as `ToolResult`; already-activated skills remain unaffected |
| Other errors during model-initiated activation (Bus/storage, etc.) | Tier 2 `SystemError` | Fails the entire turn |
| Rescan queue full | `BusError::BackpressureTimeout { target: "skill scanner" }` | Returned as structured error via `SkillReload` reply |
| Scanner thread creation failure / module not mounted | `BusError::MailboxClosed { target: "skill scanner: …" / "skill" }` | Startup assembly failure or command reply error |

At the Gateway boundary, `SkillActivation` maps to an `Internal` error (`retryable = false`) and can be persisted via SQLite terminal state encoding/decoding, surviving restarts.

### 5.2 Runtime Observability Metrics

- **Metric counters**: `Skill` emits no events; runtime metrics track `scans_completed`, `activations_started`, `activations_completed`, `activations_failed`, `pending_activations`, and `discovered_skills` via `SkillMetrics` / `SkillMetricsSnapshot`.
- **`SkillList`**: Returns the current index snapshot and enable/trust settings, useful for inspecting what is indexed and what is disabled.
- **`SkillCatalog.diagnostics`**: Local issue list (invalid entries, out-of-bounds roots, shadowed entries) for frontend display.
- **`VelaCore::extension_catalog`**: Profile-filtered skill view, each line annotated with `project|user · disabled|auto|explicit` mode string and optional `compatibility=` / `allowed-tools=` suffixes; the entire skills section is empty if `read_skill_page` is not allowed.
