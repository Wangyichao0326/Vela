**English** | [中文](architecture.zh.md)

# Vela Overall Architecture Design

> This document serves as the architectural blueprint for Vela Core, formulated in accordance with the [Manifesto](../../doc/manifesto.md). It defines the global topology, module boundaries, core workflows, and system invariants.
> For cross-module shared message contracts, error codes, and domain data types, see [protocol.md](./foundation/protocol.md). For detailed module designs and message interfaces, see `core/doc/modules/`.

---

## 1. Design Approach and Core Principles

Vela adopts a **fully decoupled, message-driven**, single-process modular kernel guided by three engineering principles:

1. **Complete Module Decoupling, Message-Driven Collaboration**: Business modules hold no direct references to one another and never invoke each other's functions directly. All interactions occur through the in-process message bus (`Bus`).
2. **Explicit Orchestration, Predictable Behavior**: A lightweight `Orchestrator` explicitly advances a single-layer Step state machine instead of relying on pure event chain reactions. Step limits, concurrency control, atomic persistence, and mid-run cancellation each have a single, clear owner.
3. **Pure Core, Isolated Boundaries**: The core `Bus` passes only strongly typed in-process Rust messages without carrying cross-process serialization overhead. External frontend protocols and out-of-process plugin bridging are consolidated in edge modules.

---

## 2. Overall Topology and Module Breakdown

The system consists of **1 message foundation + 7 core business modules + 1 access module + 2 standalone extension modules** (`Skill`, `MCP`):

```mermaid
flowchart TB
    External["External Frontends & Protocols - CLI / GUI / RPC"]
    Gateway["Gateway - Edge Access & Protocol Translation"]
    Bus["Bus - Pure In-Process Shared Routing Foundation: Dynamic Opcode · Routing · Broadcast · Lifecycle"]

    subgraph Peers["Peer Business & Extension Modules (All Mounted Directly on Bus, Zero Lateral Dependencies)"]
        direction LR
        Config["Config - Configuration, Model Presets & Profiles"]
        Orchestrator["Orchestrator - Step State Machine"]
        Session["Session - Step Persistence"]
        Context["Context - Context Assembly"]
        Model["Model - LLM Streaming Gateway"]
        Policy["Policy - Permissions & Approvals"]
        Tool["Tool - Tool Dispatch Facade"]
        Skill["Skill - Skill Indexing & Activation"]
        MCP["MCP - External MCP Tool Bridge"]
    end

    External <-->|"External JSON / RPC"| Gateway
    Gateway <-->|"Cmd / Evt"| Bus
    Bus <--> Config
    Bus <--> Orchestrator
    Bus <--> Session
    Bus <--> Context
    Bus <--> Model
    Bus <--> Policy
    Bus <--> Tool
    Bus <--> Skill
    Bus <--> MCP
```

Both `vela-skill` and `vela-mcp` are standalone extension modules mounted on `Bus`: the former handles skill metadata indexing and explicit activation ([Skill Module](modules/skill.md)), while the latter maps external MCP servers as Mode B tools ([MCP Module](modules/mcp.md)). Both are assembled as independent modules (`mount_plugin`) at the same tier as business modules, without owning core state.

> Note: All business and extension modules sit on a completely equal architectural tier, uniformly mounted on `Bus` with no hierarchy or direct references between modules. `Gateway` handles external protocol translation at the edge, and `Tool` dispatches Mode B tools (such as `MCP` and `Browser`) via `Bus` forwarding as well. `SubAgent` is a single-layer sub-session execution primitive natively supported by `Orchestrator` and does not pass through the `Tool` module.

### Module Responsibilities

| Module | Core Responsibilities | Exclusive State | Detailed Doc |
|---|---|---|---|
| **Bus** | Module lifecycle management, static/dynamic `Opcode` routing, pub-sub, and backpressure coordination | `Opcode` registry, routing table, subscription table | [foundation/bus.md](./foundation/bus.md) |
| **Config** | Global configuration, providers, model presets, and named Agent Profiles | Runtime configuration, preset snapshots, and sync status | [modules/config.md](./modules/config.md) |
| **Orchestrator** | Advances the single-turn Step state machine; coordinates inference, approvals, tools, and cancellation | Active `run_id`s, session locks, cancellation handles | [modules/orchestrator.md](./modules/orchestrator.md) |
| **Session** | Session lifecycle and Step-level incremental persistence, ensuring valid conversation history structure | Committed sessions and history records | [modules/session.md](./modules/session.md) |
| **Context** | Assembles model input (Profile + history + progressive tool disclosure + progress rule re-injection); performs batch masking and fallback compaction | Context assembly policy, token calibration state, extension catalog | [modules/context.md](./modules/context.md) |
| **Model** | Abstracts LLM Provider differences; handles streaming deltas, tool-call parsing, and disconnect retries | Provider clients, routing snapshots, and auth config | [modules/model.md](./modules/model.md) |
| **Tool** | Unified tool registry and dispatch facade, hosting both local functions and standalone Bus module tools | Tool schemas and dispatch routing table | [modules/tool.md](./modules/tool.md) |
| **Policy** | Enforces rule checks on high-risk operations and suspends execution for human approval when needed | Permission rulesets and pending approval state | [modules/policy.md](./modules/policy.md) |
| **Gateway** | Adapts CLI, GUI, and other frontends; performs external protocol serialization translation and connection routing at the boundary | Frontend connection state and subscription views (no stream buffering) | [modules/gateway.md](./modules/gateway.md) |
| **Skill** | Indexes Agent Skills metadata; performs controlled single-turn activation and body injection via `$name` or model request | Index snapshot, enable/disable and project trust settings, pending activation table | [modules/skill.md](./modules/skill.md) |
| **MCP** | Bridges external MCP servers: connection lifecycle, tool catalog sync, Mode B invocation, and local content browsing | Per-server connections & state, routing table, and registered catalog versions | [modules/mcp.md](./modules/mcp.md) |

### Dependency and Decoupling Rules

- **Contract/Implementation Separation (Micro-Contract Slices)**: Each capability's `Command` / `Event` definitions are pure interface contracts (Ports), separated from their concrete implementation modules (Impl) and sliced into independent micro-contracts by capability. Callers depend only on the thin contract of the required capability, never on its implementation; implementation modules remain isolated from one another and unaware of unrelated contracts.
- **Open `Opcode` & Table-Driven Routing**: `Bus` performs two-level table-lookup dispatch based on a unified lightweight `Opcode` (`Bus` looks up the global routing table; each module looks up its local handler table), avoiding any centralized mega-enum in the core layer or shared crate. Static messages automatically map to a unique `Opcode` via compiler `TypeId`, while dynamic plugins can generate, register, and unregister `Opcode`s at runtime without modifying `Bus` or the shared protocol.
- **Convergence on Generic Self-Describing Protocols**: External extensions that map to a unified capability (such as local tools, MCP, and Browser) reuse self-describing contracts (`ToolExecute` + `ToolSchema`), and side-channel notifications reuse generic observation events whenever possible. When heterogeneous semantics must be bridged, edge bridge subscribers perform translation so core modules never need to know about each other.
- **No Lateral Implementation Dependencies**: No two business implementation modules may reference each other in source code. They may depend only on shared foundation primitives, required capability contracts, and `Bus` abstractions.
- **Single State Ownership**: Committed conversation facts belong solely to `Session`; transient runtime control state belongs solely to `Orchestrator`; configuration and profiles belong solely to `Config`.

---

## 3. Communication Model and Error Semantics Overview

### 3.1 Two Message Primitives

- **Command (Point-to-Point Request–Async Reply, 1-to-1)**: Requests an action from a specific capability contract and retrieves a result (e.g., invoking a model, executing a tool, committing a Step). After sending a request, the caller **never blocks its thread waiting**—it immediately returns to its own message loop. Upon completion, the handler delivers the result back to the caller's queue via the reply `Opcode`, triggering its reply handler. Replacing a module implementation only requires swapping the registered handler for that Command contract on `Bus`.
- **Event (Broadcast Pub-Sub, 1-to-N)**: Broadcasts occurred facts by event `Opcode` (e.g., text stream deltas, tool execution status, run terminal states) using non-blocking delivery for real-time UI rendering and side-channel subscribers (auditing, metrics, memory extraction). When a queue fills up, **only high-frequency streaming delta events may be dropped**; critical state-transition events are protected by buffer watermark reservations and backed by queryable run terminal summaries and `config_revision` reconciliation to ensure eventual convergence.

All message envelopes uniformly carry tracking identifiers (`session_id`, `root_session_id`, `run_id`, and optional `parent_run_id`) for stateless subscription routing, trace aggregation, UI tree rendering, and cascading cancellation.

### 3.2 Two-Tier Error Classification

The protocol strictly distinguishes between errors "fed back to the model for continued reasoning" and errors that "terminate the run immediately", preventing the coordinator from guessing how to handle failures:

| Error Tier | Typical Scenarios | System Behavior |
|---|---|---|
| **Tier 1: Business/Execution Errors (Model-Facing)** | Tool argument validation failure, file not found, non-zero command exit, tool not found, policy/user denial | **Does not abort the Run**. Wrapped as a `ToolResult` with an error flag, written to the current Step, and handed back to `Model` to self-correct or explain to the user |
| **Tier 2: System Errors (Fatal / System)** | Model Provider auth failure or exhausted rate limits, context still exceeding window after compaction, storage IO corruption, Bus routing failure, `max_steps` exceeded | **Aborts the Run immediately**. Ensures `Session` stops at a valid Step boundary, releases the session lock, and publishes a `RunFailed` event |

---

## 4. Core Workflows

### 4.1 Main Workflow: Single Turn and Step Loop

```mermaid
sequenceDiagram
    autonumber
    participant GW as Gateway
    participant ORC as Orchestrator
    participant CFG as Config
    participant SES as Session
    participant CTX as Context
    participant MOD as Model
    participant POL as Policy
    participant TL as Tool

    GW->>ORC: Cmd RunStart (session_id, input)
    ORC->>SES: Cmd SessionLoad (validate session & workspace)
    SES-->>ORC: SessionMeta
    ORC->>CFG: Cmd ConfigGetProfile (3-tier priority resolution)
    CFG-->>ORC: ProfileSnapshot
    ORC-->>GW: Reply run_id + Evt RunStarted
    ORC->>SES: Cmd SessionAppendUserMessage
    SES-->>ORC: Ack (seq)

    loop Step Loop - bounded by max_steps
        ORC->>CTX: Cmd ContextAssemble (session_id + Profile + WorkingState + step delta + prev TokenUsage)
        opt Only on local cache miss or invalidation
            CTX->>SES: Cmd SessionLoad (Effective)
            SES-->>CTX: Effective history + Mask/Compaction anchors
        end
        CTX-->>ORC: ModelInput (filtered/progressively disclosed tools & cache hints)

        ORC->>MOD: Cmd ModelGenerate
        MOD-->>GW: Evt ModelTextDelta / ModelToolCallDelta (direct stream)
        MOD-->>ORC: Reply (text & ordered tool_calls)

        alt No tool_calls
            ORC->>SES: Cmd SessionCommitStep (Assistant text)
            SES-->>ORC: Ack
            Note over ORC: Exit loop and release session lock
        else Has tool_calls
            opt Contains regular tool calls
                ORC->>POL: Cmd PolicyCheck (regular tool batch)
                opt Human confirmation required
                    POL-->>GW: Evt ApprovalRequired
                    GW->>POL: Cmd ApprovalSubmit
                end
                POL-->>ORC: Allow & deny lists
            end

            loop Execute step tools (regular tools sequential; SubAgent calls spawn parallel child Runs)
                alt Regular tool
                    ORC->>TL: Cmd ToolExecute (single tool)
                    TL-->>ORC: ToolResult (incl. Tier 1 business errors)
                else SubAgent delegation (main session only, bypasses Policy/Tool)
                    ORC->>SES: Cmd SessionCreate (child_session_id)
                    Note over ORC: Advance child Runs concurrently; wake parent Run in memory as each finishes
                end
                ORC->>SES: Cmd SessionCommitStep (in-place update by step_index, InProgress -> Complete)
                SES-->>ORC: Ack
            end
        end
    end

    ORC-->>GW: Evt RunFinished / RunFailed / RunCancelled
```

> Note: To keep the sequence diagram clear, the `Bus` relay node is omitted; all `Cmd` and `Evt` messages between modules are actually routed through `Bus`.

1. **Non-Blocking Acceptance**: `Gateway` receives `run_id` immediately after sending `RunStart`, and drives UI rendering solely by subscribing to the `Event` stream bound to that `run_id`.
2. **Direct Streaming**: During inference, `Model` broadcasts text/thinking/tool-call delta events directly to `Bus` without going through `Orchestrator`. The complete response and ordered `tool_calls` are returned to `Orchestrator` via Command Reply.
3. **Batched Policy Gating & Tiered Execution**: When multiple tool calls are returned in one step, `Orchestrator` routes regular tools as a batch to `PolicyCheck` and executes them sequentially. If multiple `SubAgent` delegation calls are present, `Orchestrator` directly spawns multiple single-layer child `Run`s in parallel (bypassing `PolicyCheck` and `Tool` forwarding), while underlying LLM concurrency is governed uniformly by `Model` per-provider rate limits.

### 4.2 State Commit Granularity and Crash Recovery

Vela uses a **single complete Step** as the minimum atomic unit written to `Session`:

- **Text-Only Reply Step**: `[Assistant(text)]`
- **Tool-Call Step**: `[Assistant(tool_calls), ToolResult_1, ..., ToolResult_n]`

Mainstream LLM APIs require that an assistant message with `tool_calls` be immediately followed by the complete set of corresponding tool results. As each tool completes, the same paired `StepRecord` is updated in place by `(run_id, step_index)` (unfinished items temporarily hold placeholder results, `status = InProgress -> Complete | Cancelled`), ensuring:
- If the process crashes mid-run, results of completed tools are already persisted and conversation history remains structurally valid. **During startup recovery, `Session` scans residual `InProgress` records, converges them to `status = Interrupted`, and rewrites unpersisted placeholders to `ToolInterrupted`** (indicating unknown external side-effect state; **single-machine tool execution and database persistence cannot guarantee "exactly-once execution"**, so incomplete tools are not automatically re-run and are left for the model or user to inspect before continuing).
- Once each Step is finalized and persisted, `Context` can perform dynamic pruning or compaction on the latest history at the start of the next Step.

### 4.3 Non-Blocking Scheduling and Cascading Cancellation

To prevent long-running requests or traffic bursts from clogging queues and blocking cancellation commands:

1. **Dedicated Thread + Dual-Lane Non-Blocking Messaging**: Each module owns an OS thread and a dual-lane bounded mailbox (**High Lane + Normal Lane**); `Bus` itself has no central forwarding thread. No module (including `Orchestrator`) blocks waiting for a reply after sending a message—it advances its state machine upon receiving the reply. Long-running external IO in `Model`, `Tool`, etc. runs inside internal worker pools or async executors bound to the corresponding `run_id`'s `CancellationToken`, while the main loop immediately returns to consume subsequent messages. Control-plane signals such as `RunCancel`, shutdown, and plugin unload always take the High Lane to ensure immediate response.
2. **Cooperative Cancellation & Drain Wait**: After `Gateway` sends `RunCancel { run_id }`, `Orchestrator` triggers the cancellation signal to interrupt pending model inference, human approvals, or tool tasks. For in-flight `ToolExecute`, `Tool` must terminate and reap process groups, exit cooperative `spawn_blocking` tokens, and **wait for worker threads/atomic persistence to finish draining before replying** (tools that already wrote atomically report success). Unexecuted tools are filled with `ToolCancelled` and committed as `StepRecord(Cancelled)` (or the draft is discarded if no tool has executed yet), ensuring all background work is genuinely settled before releasing the session lock and publishing `RunCancelled`.
3. **Child Run Cascading**: If a parent Run is waiting on one or more concurrent SubAgents, the cancellation signal cascades directly to all active child `run_id`s. Only after all child Runs settle safely does the parent complete its Step and release its lock, preventing orphaned tasks.

### 4.4 Extension Mechanisms and Single-Layer SubAgent Collaboration

The system provides three standard extension and multi-agent collaboration paths without introducing a separate orchestration engine:

1. **Dual-Mode Tool Plugins (Unified under `Tool`)**:
   - **Mode A (Lightweight Function)**: Registers `Schema + async handler` with `Tool` with zero extra mailbox overhead, ideal for stateless or single-shot tools.
   - **Mode B (Standalone Module)**: The plugin mounts directly onto `Bus` as a first-class module (with its own thread, dual-lane mailbox, private persistent state, and event subscriptions—e.g., Browser controller, MCP bridge). It supports dynamic `Opcode` generation, registration, and unregistration at runtime, and registers its routing address with `Tool` for unified dispatch.
2. **Side-Channel Observation & Capability Swapping**:
   - **Side-Channel Observation**: Logging, auditing, token billing, and async long-term memory extraction modules simply subscribe to relevant `Event`s on `Bus`.
   - **Implementation Swapping**: At startup assembly, capability names can be bound to custom modules (e.g., swapping in-memory `Session` for SQLite, or interactive `Policy` for full-auto).
3. **Single-Layer Read-Only SubAgent as an `Orchestrator` Native Primitive (Bypassing `Tool`)**:
   - To the LLM, SubAgent still appears as a standard tool call (e.g., `delegate_task`, passing only the concrete research task instruction), injected into the tool list by `Context` **only in the main session (`parent_session_id == None` and permitted by `tool_allowlist`)**. **Child sessions do not expose this tool**, and `Orchestrator` forbids child Runs from spawning further children (enforcing a strict single-layer, non-nested topology).
   - **Read-Only Task Constraints & Tool Baseline**: The SubAgent prompt mandates read-only investigation and provides `files` and `shell`; `edit` and re-delegation are always disabled. The child Run's `policy_mode` takes the stricter of the parent Run and child config; other optional tools take the intersection of both allowlists and the read-only baseline, then restore base `files` / `shell` tools.
   - When invoked by a parent Run, `Orchestrator` intercepts the call directly, skips `PolicyCheck` and `ToolExecute`, requests a child `session_id` from `Session`, and launches a child Run using standard `RunState` (subject to per-step concurrency limit `max_concurrent_subagents_per_step` and global `max_active_runs`, with excess calls queued in batches within the step). The parent Run waits in memory for child Runs to settle; tool calls inside the child Run still go through `PolicyCheck` (inheriting temporary grants via `root_session_id`) and `Tool`.
   - Once a child Run reaches a terminal state inside `Orchestrator` and is persisted, it **directly wakes the parent `RunState` in memory**, populates `ToolResult` (`Success`, `SubAgentFailed`, or `ToolCancelled`), and triggers `SessionCommitStep`—without relying on `Bus` event round-trips or `Tool` forwarding.
   - To `Orchestrator`, a SubAgent is simply a normal read-only run executing on an independent child session, keeping the coordinator's single-layer state machine clean and deterministic.

---

## 5. Global Invariants

1. **Single-Session Serialization & Exclusive Delete Gate**: At any given moment, a `session_id` allows at most one active `Run` or one exclusive delete gate (`Deleting`); different `session_id`s run concurrently by nature.
2. **Fully Non-Blocking Message Loops**: No module's main thread loop may block on long-running external IO or synchronously block waiting for downstream replies. Control-plane messages such as `RunCancel` always travel on the High Lane for immediate response.
3. **In-Run Config Snapshot & Revision Reconciliation**: A `Run` freezes its `ProfileSnapshot` (including `config_revision`) at startup; external config changes during execution do not affect in-progress steps. Downstream modules reconcile via `config_revision` to ensure eventual consistency on hot reload.
4. **History Protocol Validity & Crash Settlement**: Any history sequence written to `Session` must satisfy complete Step boundaries; dangling `tool_call`s without corresponding results are strictly forbidden. On process restart, `Session` must settle residual `InProgress` records to `Interrupted`.
5. **Zero Serialization on Bus**: The core `Bus` delivers only strongly typed in-process messages; all JSON/Wire encoding and decoding must happen at the `Gateway` or out-of-process bridge module boundary.
6. **Single-Layer Flat Orchestration**: `Orchestrator` never recursively nests its own state machine. SubAgents are fixed to a single layer (no child-of-child spawning), coordinated in memory with the parent Run via independent child-session `RunState`s.

---

## 6. Companion Documentation Index

| Document | Role | Status |
|---|---|---|
| [doc/manifesto.md](../../doc/manifesto.md) | Design manifesto and core values | Completed |
| `core/doc/architecture.md` | This document: overall architecture, workflows, and invariants | Completed |
| [core/doc/foundation/protocol.md](./foundation/protocol.md) | Shared message primitives, envelope, two-tier error codes, and core domain types | Completed |
| [core/doc/foundation/core.md](./foundation/core.md) | Top-level assembler (`vela-core`): assembly order, cross-platform path mapping, in-process `vela-protocol` API, and shutdown | Completed |
| [core/doc/module_organization.md](./module_organization.md) | Core module code organization: crate role boundaries, unified 4-layer skeleton, and runtime collaboration patterns | Completed |
| [core/doc/foundation/bus.md](./foundation/bus.md) | `Bus` detailed design: static/dynamic `Opcode`s, dual-lane mailbox, table-driven dispatch, and lifecycle | Completed |
| [core/doc/modules/config.md](./modules/config.md) | `Config` detailed design: layered merging, security boundaries, Profile snapshots, and atomic hot reload | Completed |
| [core/doc/modules/model.md](./modules/model.md) | `Model` detailed design: streaming gateway, async HTTP pool, route disambiguation, retry reset, and malformed arg tolerance | Completed |
| [core/doc/modules/gateway.md](./modules/gateway.md) | `Gateway` detailed design: multi-transport access, v1 full-duplex protocol, stateless tree routing, and connection isolation | Completed |
| [core/doc/modules/tool.md](./modules/tool.md) | `Tool` detailed design: dual-mode registration & dispatch, entry validation, Tokio worker pool, and built-in tools | Completed |
| [core/doc/modules/policy.md](./modules/policy.md) | `Policy` detailed design: 4-tier verdict funnel, serialized approval queue, `WorkspaceAuto` smart `shell` policy, and hot reload | Completed |
| [core/doc/modules/session.md](./modules/session.md) | `Session` detailed design: folder grouping, two-stage trash, unified history append, and `SQLite` persistence | Completed |
| [core/doc/modules/context.md](./modules/context.md) | `Context` detailed design: cache-friendly assembly, fixed native tools & progressive extension discovery, batch masking, fallback compaction, and re-injection | Completed |
| [core/doc/modules/orchestrator.md](./modules/orchestrator.md) | `Orchestrator` detailed design: single-layer Step state machine, session locks, side-effect boundary cancellation, and `WorkingState` | Completed |
| [core/doc/modules/skill.md](./modules/skill.md) | `Skill` detailed design: bounded indexing & priority, single-turn paged activation state machine, permissions & trust, 128 KiB budget, and error attribution | Completed |
| [core/doc/modules/mcp.md](./modules/mcp.md) | `MCP` detailed design: per-server connection state machine & generation guards, catalog sync & aliasing, Mode B invocation, content browsing, and diagnostics | Completed |
