**English** | [中文](session.zh.md)

# Session Module Detailed Design

> This document is a companion module design to [Architecture Overview](../architecture.md) and [Common Message Contracts and Domain Protocol](../foundation/protocol.md). It defines the responsibility boundaries, file-manager-style folder grouping, two-stage trash deletion, history entry model, message contracts, and SQLite persistence mechanism of Vela's session management and persistence module (`Session`).

During SQLite startup recovery, `edit` placeholder items that have not yet received a commit report are changed to `ToolInterrupted`, explicitly marking all operation states as unknown and forbidding automatic replay.

---

## 1. Module Positioning and Design Principles

`SessionSavePrompt` saves the fixed prompt, directory fingerprint, discovered definitions, and subsequent deltas conditioned on session ID and latest history sequence number. SQLite uses a separate `session_prompts` table that is permanently deleted with the session. Writing does not increment the session sequence number. Legacy sessions create a snapshot on first assembly.

`Session` is the **Single Source of Truth** in the Vela kernel for managing **session metadata, folder grouping, and committed conversation history**. It manages user sessions and folders like a local file manager and enforces structural validity of conversation history in an append-only manner underneath.

### Responsibility Boundaries

- **Responsible for**:
  1. **File-manager-style folder and session management**: Supporting nested folders (`SessionFolder`), session renaming and cross-folder moves, and two-stage "trash"-based deletion (soft delete → permanent physical purge).
  2. **Unified append-only history persistence**: Sequentially persisting each turn's `UserMessage`, `StepRecord` (supporting in-place updates within the same step as tools progress), observation mask baseline anchors (`ObservationMask`), and context summary anchors (`Compaction`).
  3. **History structural validity enforcement**: Strictly validating the count, order, and ID pairing of `tool_calls` and `tool_results` before writing `StepRecord`, never allowing invalid history into storage.
  4. **Main/sub-session tree management**: Supporting `Orchestrator` in spawning single-layer `SubAgent` child sessions that automatically inherit the root session's `root_session_id` and `working_directory`.
  5. **Non-blocking persistence engine**: Using `SQLite` (WAL mode) by default for atomic transactional persistence, while retaining an in-memory implementation for unit testing.
- **Not responsible for**:
  - In-process initialization, execution, and cancellation are scheduled by `Orchestrator`. Cross-process exclusive writes are validated by `Session` within SQLite transactions.
  - Deciding when to compact context or generate summary text (policy and computation belong to `Context`; `Session` only stores results);
  - Caching uncommitted partial streaming output (owned by `Gateway` / `Model`);
  - Managing `Profile` configs or permission rules (owned by `Config` and `Policy`).

### Core Design Principles

1. **ID-only internally, freely mutable display names**: Across session renames, folder renames, and cross-folder moves, the entire pipeline uses immutable `session_id` and `folder_id`, never affecting running or subsequently resumed conversations.
2. **Append-only history, in-place whole-step finalization**: Once committed, individual history messages cannot be deleted; while a tool-call step executes, the same `StepRecord` is updated in place by `(run_id, step_index)` (preventing duplicate `Assistant` messages or dangling `tool_call`s).
3. **Two-stage safety against accidental deletion**: Deleting a session or folder first soft-deletes it into the trash; only objects in the trash are eligible for physical deletion in `SQLite`.
4. **Persist and commit before acknowledging**: `Session`'s main loop thread never touches disk IO directly, instead persisting asynchronously via an internal worker channel; it replies `Ack` to the caller only after the storage transaction truly `COMMIT`s.

---

## 2. Internal Architecture and Non-Blocking Model

Following the [bus.md](../foundation/bus.md) specification, `Session` owns a dedicated OS thread and dual-lane mailbox, isolating blocking database reads and writes into an internal storage executor:

```mermaid
flowchart LR
    Bus["Bus Dual-Lane Mailbox"] -->|"Priority lane: Shutdown"| Loop["Session Main Loop Thread (In-Memory Validation & Scheduling)"]
    Bus -->|"Normal lane: Create / Load / CommitStep / Folder* ..."| Loop

    Loop -->|"Pre-write validation (Step pairing / Folder cycle check / Trash gate)"| Check["Protocol & Invariant Guard"]
    Check -->|"Dispatch read/write task"| Queue["IO Task Queue"]

    subgraph Store["SessionStore (Internal Lightweight IO Pool)"]
        direction TB
        SQLite["SqliteStore (Default: WAL mode, single-writer serial tx + concurrent reads)"]
        Memory["InMemoryStore (Test only)"]
    end

    Queue --> Store
    Store -->|"Return to main loop / ReplyHandle after COMMIT"| BusOut["BusHandle (Reply Ack + Broadcast Lightweight Events)"]
```

Responsibilities of internal components:

| Component | Positioning and Responsibilities | Concurrency and Thread Boundaries |
|---|---|---|
| **Main loop thread** | Consumes dual-lane messages; maintains lightweight hot cache and ordering queue; executes `StepRecord` pairing checks, folder cycle checks, and trash gate checks; dispatches IO tasks | Exclusive consumer of the `Bus` mailbox; strictly forbidden from executing SQLite/disk IO directly |
| **`SessionStore` abstraction** | Thin sync/async storage interface hiding storage implementation differences | Provides `SqliteStore` (production default) and `InMemoryStore` (unit tests) |
| **SQLite IO worker pool** | Runs a dedicated single-writer transaction thread (guaranteeing strictly serial writes) and lightweight read-only connections for `COMMIT` and graceful shutdown | Dedicated IO thread; upon `Shutdown`, waits for all in-flight write transactions to commit before exiting |

---

## 3. Core Data Models

### 3.1 Folder (`SessionFolder`)

```text
SessionFolder
├── folder_id: FolderId                  // Globally unique internal ID (immutable)
├── name: String                         // Display name (recommended unique among active folders under same parent)
├── parent_folder_id: Option<FolderId>   // None indicates root directory; supports multi-level nesting
├── created_at: Timestamp
├── updated_at: Timestamp
├── deleted_at: Option<Timestamp>        // Non-empty indicates in trash
└── trash_batch_id: Option<TrashBatchId> // Marks batch trashed together with parent folder for exact restore
```

### 3.2 Session Metadata (`SessionMeta`)

```text
SessionMeta
├── session_id: SessionId                // Globally unique internal ID (immutable)
├── title: Option<String>                // Session display name (display only, freely renameable)
├── folder_id: Option<FolderId>          // Containing folder; None indicates root (always None for child sessions)
├── root_session_id: SessionId           // Top-level root session ID (self for main session; inherited for child)
├── parent_session_id: Option<SessionId> // Points to parent session if spawned by SubAgent
├── parent_run_id: Option<RunId>         // Records triggering parent RunId if spawned by SubAgent
├── working_directory: PathBuf           // Bound workspace root path (for Policy checks, inherited by child sessions)
├── default_profile_id: Option<ProfileId>// Default Agent Profile
├── next_seq: u64                        // Monotonically increasing sequence number for next history entry (starts at 1)
├── created_at: Timestamp
├── updated_at: Timestamp
├── deleted_at: Option<Timestamp>        // Non-empty indicates in trash
├── trash_batch_id: Option<TrashBatchId> // Distinguishes "individual delete" from "folder cascade delete"
└── busy_elsewhere: bool                 // Display only: whether another process instance currently holds write ownership
```

### 3.3 Unified History Entry (`HistoryEntry` / `HistoryItem`)

All conversation facts within a session are stored uniformly in monotonically increasing `seq` order (individual history entry deletion is not supported):

```text
HistoryEntry
├── seq: u64                             // Unique increasing sequence number within session
└── item: HistoryItem

HistoryItem
├── UserMessage
│   ├── run_id: RunId                    // RunId that triggered this input
│   ├── message: ConversationMessage     // role must be User
│   └── created_at: Timestamp
├── Step(StepRecord)                     // Complete atomic Step (Assistant + paired ToolResults)
├── ObservationMask
│   ├── masked_until_seq: u64            // Batch mask baseline covers up to this seq (inclusive) for stable cache prefix
│   └── created_at: Timestamp
└── Compaction
    ├── compacted_until_seq: u64         // Summary covers up to this seq (inclusive)
    ├── summary: String                  // Summary text generated by Context
    └── created_at: Timestamp
```

---

## 4. Message Contracts (Command and Event)

Following the micro-contract principles in [protocol.md](../foundation/protocol.md), this section defines inbound `Command`s handled by `Session` and outbound `Event`s.

### 4.1 Session Management Commands

| Command | Core Arguments | Core Semantics and Reply |
|---|---|---|
| **`SessionCreate`** | `title?`, `folder_id?`, `working_directory?`, `default_profile_id?`, `parent_session_id?`, `parent_run_id?` | Creates a draft in memory and returns `SessionMeta`. Single-layer child sessions inherit parent's `root_session_id` and `working_directory`, with `folder_id = None`. |
| **`SessionLoad`** | `session_id`, `view: LoadView`, `include_trashed?: bool` | Loads only non-trashed sessions by default (normal queries return `SessionNotFound` once trashed). Returns `SessionMeta`, latest `seq`, **latest registered `RunSummary` (with terminal state and error summary)**, `prompt: Option<Arc<SessionPrompt>>`, and corresponding history list per `view` (see Section 5.2). |
| **`SessionList`** | `folder_id?: FolderFilter`, `scope: Active \| Trashed`, `include_sub_sessions?: bool`, `limit`, `offset` | Lists saved sessions paginated in descending `updated_at` order. `FolderFilter` supports `RootOnly`, `InFolder(FolderId)`, `All`. |
| **`SessionRename`** | `session_id`, `title: String` | Updates only display `title` and `updated_at`, leaving `session_id` and history untouched. |
| **`SessionMove`** | `session_id`, `target_folder_id: Option<FolderId>` | Moves a root session into an active target folder (`None` moves back to root); rejects moving child sessions or moving into trashed folders. |
| **`SessionDelete`** | `session_id` | **Stage 1 soft delete (must be forwarded by `Orchestrator`'s exclusive gate)**: Sets `deleted_at` and moves to trash (also hides any derived child sessions). Frontends are forbidden from bypassing `Orchestrator` to delete directly after listing, eliminating start-vs-delete races. |
| **`SessionRestore`** | `session_id` | Restores a session from trash. If the original `folder_id` was purged or is still in trash, automatically falls back to root (`folder_id = None`). |
| **`SessionPurge`** | `session_id` | **Stage 2 physical delete**: Pre-validates that the target is already in trash (otherwise rejects); cascades deletion of the session (including child sessions) and all history in a SQLite transaction. |

### 4.2 History Append and Step Update Commands

| Command | Core Arguments | Core Semantics and Reply |
|---|---|---|
| **`SessionAppendUserMessage`** | `session_id`, `run_id`, `parent_run_id?`, `message: ConversationMessage` | Validates the user message contains non-whitespace text and the session is valid. Draft session metadata, initial run summary, and first message are written in the same transaction. Existing sessions append the message and update sequence number and timestamp in one transaction, returning the assigned `seq`. |
| **`SessionCommitStep`** | `session_id`, `step: StepRecord` | Validates `StepRecord` pairing validity (see Section 5.1) and that the session is not trashed, then persists by `(session_id, run_id, step_index)`: first commit allocates a new `seq`; subsequent commits for the same `step_index` as individual tools finish **update that row in place** (`InProgress -> Complete / Cancelled`), returning the step's `seq` after `COMMIT`. |
| **`SessionFinishRun`** | `session_id`, `run_id`, `outcome: RunOutcome` | Called when a `Run` reaches a terminal state before releasing the lock; atomically updates the `runs` table row for `run_id` with final status (`Completed` / `Failed` / `Cancelled`), `outcome_json`, and `finished_at`, allowing reconnecting frontends to query the latest finished Run's outcome and error details. |
| **`SessionSaveMask`** | `session_id`, `masked_until_seq: u64` | Appends an `ObservationMask` baseline anchor so `Context` can statelessly restore batch mask boundaries in the `Effective` view; returns the assigned `seq`. |
| **`SessionSaveCompaction`** | `session_id`, `compacted_until_seq: u64`, `summary: String` | Appends a `Compaction` summary anchor for fast trimming in subsequent `Effective` views; returns the assigned `seq`. |
| **`SessionSavePrompt`** | `session_id`, `run_id`, `prompt: SessionPrompt` | Persists the latest `Run`'s assembled system prompt snapshot for restoration via `SessionLoad`. |

### 4.3 Folder Management Commands (File-Manager Style)

| Command | Core Arguments | Core Semantics and Reply |
|---|---|---|
| **`FolderCreate`** | `name: String`, `parent_folder_id: Option<FolderId>` | Creates an active folder, validating that the parent exists and is active and that no sibling shares the same name. |
| **`FolderRename`** | `folder_id`, `name: String` | Updates folder display `name` (unique under same parent) without affecting internal `folder_id` or contained sessions. |
| **`FolderMove`** | `folder_id`, `new_parent_id: Option<FolderId>` | Moves folder position; enforces cycle detection (forbids moving a folder into itself or any descendant). |
| **`FolderList`** | `parent_folder_id?: FolderFilter`, `scope: Active \| Trashed` | Lists active or trashed folders. |
| **`FolderDelete`** | `folder_id` | **Plan B Stage 1 soft delete (must be forwarded by `Orchestrator`'s exclusive gate)**: Generates a single `trash_batch_id`, marks the folder, all active subfolders, and all active sessions within as `deleted_at` and moves them to trash, replying `Result<TrashBatchId, SessionOpError>`. Bypassing `Orchestrator` lock checks is forbidden, eliminating start-vs-delete races. |
| **`FolderRestore`** | `folder_id` | Restores a folder from trash (falling back to root if original parent no longer exists or is still trashed), and jointly restores subfolders and sessions moved in the same `trash_batch_id`. |
| **`FolderPurge`** | `folder_id` | **Stage 2 physical delete**: Pre-validates that the folder is in trash; transactionally cascades physical deletion of the folder, subfolders, and all sessions and history inside. |

### 4.4 Control-Plane Responses and Outbound Events

- **Control-plane response (priority lane)**: Follows the two-phase shutdown sequence in [bus.md](../foundation/bus.md)—as a passive service module, `Session` receives `Shutdown` only in Phase 2 after `Orchestrator` has drained and persisted everything in Phase 1; upon receipt, it stops accepting new write requests, waits for the internal IO write thread to `COMMIT` all accepted transactions in the queue and cleanly close the database connection, then exits the main loop.
- **Outbound Events (lightweight fact notifications, no body payload)**:

| Event Name | Core Fields | Trigger Timing and Semantics |
|---|---|---|
| **`SessionCreated`** | `session_id`, `root_session_id`, `folder_id` | Broadcast after allocating a draft in memory |
| **`SessionMetaUpdated`** | `session_id`, `title`, `folder_id` | Broadcast after session rename or folder move |
| **`SessionTrashChanged`** | `session_id`, `action: Trashed \| Restored \| Purged` | Broadcast after session is trashed, restored, or purged |
| **`SessionStepCommitted`** | `session_id`, `run_id`, `step_index`, `seq`, `status` | Broadcast only after `StepRecord` is finalized (`status` is `Complete` or `Cancelled`) and committed to disk, for stats or side-channel subscribers (`InProgress` updates are not broadcast to avoid duplicate billing) |
| **`FolderChanged`** | `folder_id`, `action: Created \| Renamed \| Moved \| Trashed \| Restored \| Purged` | Broadcast after folder state changes so frontend directory trees stay in sync |

---

## 5. Core Mechanisms Detailed Design

### 5.1 Pre-Write Structural Validity Check (History Integrity Guard)

Before writing a `StepRecord` to storage, `SessionCommitStep` synchronously runs the following lightweight checks on the main loop, rejecting immediately with `StorageError` (without touching disk) if any fails:

1. **Role and non-empty check**: `step.assistant_message.role` must be `MessageRole::Assistant`.
2. **Tool pairing check**:
   - If `assistant_message.tool_calls` is empty: `step.tool_results` must also be empty;
   - If `assistant_message.tool_calls` is non-empty: the **length, order, and `tool_call_id` of each item** in `step.tool_results` must strictly match `tool_calls` 1-to-1 (for mid-run cancelled Steps, `Orchestrator` pads cancelled `ToolResult`s before committing).
3. **Ownership check**: Target session must exist and not be in trash.

### 5.2 Three Load Views (`LoadView`)

To serve `Context` assembly, frontend display, and audit inspection, `SessionLoad` provides three distinct views:

| `LoadView` Enum | Intended Caller | Filtering and Folding Rules |
|---|---|---|
| **`Effective`** | `Context` (primary) | Also reads the separate `SessionPrompt` snapshot. Locates the last `Compaction` anchor: returns that summary's content, `UserMessage`s and `Step`s with `seq > compacted_until_seq`, and the latest `ObservationMask.masked_until_seq` anchor after that summary (for `Context` to stably restore masked prefixes) |
| **`Full`** | `Gateway` / frontend display | Ignores internal `ObservationMask` nodes and returns all raw `UserMessage`s and `Step`s ordered by `seq` (optionally keeping `Compaction` divider markers) |
| **`AuditRaw`** | Internal audit / debug tools | Returns all raw `HistoryEntry` records, reconstructing the full append trail |

### 5.3 Two-Stage Trash Deletion and Folder Linkage Rules (Plan B)

1. **Stage 1 soft delete and batch isolation (`trash_batch_id`)**:
   - Suppose session `A` was individually soft-deleted to trash yesterday, and today the user deletes folder `D` containing session `B`.
   - `FolderDelete` generates a unique `trash_batch_id` for this operation and **marks only currently active** subfolders and session `B` (without overwriting `A`, which was already individually in trash).
   - Later, `FolderRestore(D)` restores only subfolders and session `B` sharing the same `trash_batch_id`, without accidentally restoring `A`.
2. **Orphan restore automatic fallback to root**:
   - When a user restores an individual session (or nested subfolder) from trash, if its original `folder_id` / `parent_folder_id` has been purged or is still in trash, the system automatically sets its parent to `None` (root), ensuring it is immediately visible in the UI rather than "vanishing after restore".
3. **Strict Stage 2 physical purge gate**:
   - `SessionPurge` and `FolderPurge` only operate on objects with `deleted_at.is_some()`; calling Purge directly on active sessions or folders is explicitly rejected.

### 5.4 SQLite Storage Schema and Concurrency Strategy

Sessions are stored by default in `sessions.db`. Tables and indexes are initialized in a single transaction at startup.

`payload_json` for `history_items.kind = 'step'` records `run_id`, `step_index`, `status`, `usage`, `parts`, on-demand search activity, citations, and provider replay data, plus `executions` in their original order. Each item has only `call` and `outcome`, storing call ID and name only once. Reads and writes validate tool name, operation count, paths, dependency indices, success/failure status, committed files, and diff budgets. In-process, these are restored into the messages and results required by the model interface.

`ToolPending` may appear only in `InProgress` steps. SQLite uses a status index to locate records needing recovery, rewriting only pending slots after an abnormal process exit. `edit` operations whose results were lost are recorded as `Unknown`, while confirmed commits are preserved. Model-visible bodies, arguments, and committed diffs may contain sensitive content; databases, WAL files, and backups should all be protected as workspace data.

The production default backend `SqliteStore` enables the following key PRAGMAs at initialization:
- `PRAGMA journal_mode = WAL;` (concurrent reads and writes without mutual blocking)
- `PRAGMA foreign_keys = ON;` (consistent cascading physical deletion)
- `PRAGMA synchronous = NORMAL;` (or configurable to `FULL` via `SessionConfig` for maximum power-loss safety)

Core table schema mapping:

| Table | Core Columns | Key Indexes and Cascade Constraints |
|---|---|---|
| **`folders`** | `folder_id (PK)`, `name`, `parent_folder_id (FK -> folders)`, `created_at_ns`, `updated_at_ns`, `deleted_at_ns`, `trash_batch_id` | Partial unique indexes for active root and child folders (`idx_folders_active_root_name`, `idx_folders_active_child_name`); `ON DELETE CASCADE` |
| **`sessions`** | `session_id (PK)`, `title`, `folder_id (FK -> folders)`, `root_session_id`, `parent_session_id (FK -> sessions)`, `parent_run_id`, `working_directory`, `default_profile_id`, `next_seq`, `created_at_ns`, `updated_at_ns`, `deleted_at_ns`, `trash_batch_id` | `(deleted_at_ns, folder_id, updated_at_ns DESC)` listing index; `parent_session_id` `ON DELETE CASCADE`; `folder_id` `ON DELETE CASCADE` (triggered only on folder `Purge`) |
| **`runs`** | `run_id (PK)`, `session_id (FK -> sessions)`, `parent_run_id`, `status`, `outcome_json`, `started_at_ns`, `finished_at_ns` | `(session_id, started_at_ns DESC)` index for fast lookup of latest Run terminal state; `ON DELETE CASCADE` on session purge |
| **`history_items`** | `session_id (FK -> sessions)`, `seq`, `kind`, `run_id`, `step_index`, `payload_json`, `created_at_ns` | Composite PK `(session_id, seq)`; unique index `(session_id, run_id, step_index)`; partial index `idx_history_unfinished`; `ON DELETE CASCADE` |
| **`session_prompts`** | `session_id (PK, FK -> sessions)`, `run_id`, `prompt_json`, `updated_at_ns` | Stores latest assembled system prompt snapshot; `ON DELETE CASCADE` on session purge |
| **`session_owners`** | `session_id (PK)`, `run_id (UNIQUE)`, `instance_id`, `slot`, `pid` | Foreign keys on active sessions and Runs restrict deletion. Soft-delete triggers reject the entire transaction if it touches active sessions, including folder and child-session cascades. |

### 5.5 Cross-Process Writes and Crash Recovery

Each SQLite writer thread generates an instance UUID at startup and holds an exclusive `<db>.owner.<slot>.lock` file beside the database until the writer thread exits. Slots are reusable. PID is used for diagnostics; liveness checks rely solely on OS-held locks. Lock files must never be deleted or replaced at runtime. Sharing is scoped to the local filesystem on the same machine.

- **Acquiring write ownership**: `SessionAppendUserMessage` creates the Run, registers the owner, appends input, and updates the sequence number inside a `BEGIN IMMEDIATE` transaction. Concurrent attempts on the same session allow only one to succeed; the other receives `SessionBusy` and rolls back the entire transaction. No database write transaction is held during inference, tool execution, or approval waits.
- **Committing and releasing**: Writing steps and terminal states verifies session, instance UUID, and Run ID in the same transaction. Run-scoped context writes perform the same check. `SessionFinishRun` persists the terminal state and releases ownership. When loading a session, metadata, summary, history, and prompt come from the same read snapshot. `SessionMeta.busy_elsewhere` is for display; actual writes still pass transaction checks.
- **Detecting exits**: Other instances are checked at startup, when attempting to append input, and roughly every 3 seconds by the writer thread. Checks use non-blocking attempts to acquire the other slot's lock. If the peer still holds the lock, its records are preserved; if the check errors, it rolls back. An instance reusing a slot cleans up leftover ownership records from the previous UUID in its startup transaction.
- **Recovering history**: Only ownerless records are recovered. Unfinished steps are marked `Interrupted`, confirmed tool results are preserved, and unfinished slots are marked `ToolInterrupted`. Corresponding `Running` summaries are updated to `Failed` with a completion timestamp. Recovery never replays tools.
- **Upgrades**: Legacy databases add the ownership table and delete-protection triggers in the startup transaction. Legacy versions did not record ownership; all legacy instances should be closed before upgrading to avoid old and new versions operating on the same database simultaneously.

> **Test backend `InMemoryStore`**: Implements identical `SessionStore` trait semantics (including `trash_batch_id` linkage, cycle detection, and `LoadView` filtering) for zero-disk-overhead unit and integration tests.

---

## 6. Error Attribution and Observability Metrics

### 6.1 Error Attribution

| Scenario | Error Attribution | Handling |
|---|---|---|
| Target session does not exist, or default query hits a trashed session | Tier 2 `SystemError::SessionNotFound` | Returned to `Orchestrator` or forwarded by `Gateway` to the frontend |
| SQLite IO read/write failure, corrupted deserialization, or `StepRecord` validation failure | Tier 2 `SystemError::StorageError` | Rejects persistence and aborts the abnormal write, keeping existing history intact and valid |
| Direct `Purge` on active object, cyclic folder `Move`, or duplicate folder name under same parent | Local management operation error (`SessionOpError`) | Replies with explicit error code and message to `Gateway` without affecting other healthy sessions |

### 6.2 Runtime Observability Metrics

- **Scale statistics**: Active session count, trashed session count, active folder count, cumulative `HistoryItem` entries written;
- **IO and latency**: Average and P95 latency for `SessionLoad` / `SessionCommitStep` / `SessionPurge`, current write task queue depth, SQLite WAL file size.
