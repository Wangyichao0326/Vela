**English** | [中文](gateway.zh.md)

# Gateway Module Detailed Design

> This document is the companion module design to [Overall Architecture Design](../architecture.md) and [Common Message Contracts and Domain Protocol](../foundation/protocol.md). It defines the responsibilities, three-layer internal architecture, transport access model, external protocol contracts, and stateless routing mechanism of Vela's edge access and protocol translation gateway (`Gateway`).

---

## 1. Module Role and Design Principles

`Gateway` is the **edge access and protocol translation gateway** of Vela's single-process core. Mounted as a peer module on `Bus`, it serves the local CLI and local desktop GUI (with extension hooks for remote access), translating external requests into strongly typed `Bus` messages and routing core broadcasts and replies back to frontends.

### Responsibilities

- **In Scope**:
  1. **Multi-Frontend Access (Transport Management)**: Mounts different access channels under a unified framework by configuration, supporting both **in-process local CLI** and **local loopback WebSocket**.
  2. **Boundary Protocol Translation (Codec)**: Maintains versioned external DTOs (such as `v1` full-duplex JSON frames) and performs bidirectional mapping between external formats and internal `Command` / `Event` types.
  3. **Connection and Subscription Routing**: Maintains frontend connection state and `session_id` subscriptions, and performs stateless tree-structured forwarding of main and sub-agent events using `root_session_id` in `TraceContext`.
  4. **In-Flight Request Matching**: Tracks bindings between async requests and external `request_id`s, writing async `Bus` `Reply` messages back to the corresponding connection.
  5. **Ingress Guard and Graceful Shutdown**: Handles local access authentication, malformed payload rejection, and immediate rejection of new requests during shutdown.
- **Out of Scope**:
  - Persisting conversation history (owned by `Session`);
  - Buffering uncommitted partial streaming text (adopts a **minimalist bufferless** strategy);
  - Advancing the execution state machine or making tool approval decisions (owned by `Orchestrator` and `Policy`).

### Core Design Principles

1. **Single Framework, Multiple Transports**: Instead of splitting translation logic across multiple independent gateway modules, `Gateway` assembles pluggable `Transport` implementations (CLI, WebSocket, etc.) inside a single framework based on startup mode.
2. **Strictly Non-Blocking Main Loop with Per-Connection Isolation**: `Gateway` owns a dedicated main loop thread following [bus.md](../foundation/bus.md) and never performs blocking network or terminal I/O directly. Each external connection has an independent bounded async send queue so slow-client congestion affects only that connection and never back-pressures the main loop.
3. **Minimalist Bufferless Design and Stateless Tree Routing**: Avoids maintaining partial streaming buffers or complex multi-level `run_id` ownership tables; relies on `root_session_id` in the common envelope to push the entire main/sub-agent event tree to subscribers as-is.
4. **Core Loop and In-Process Channel**: Focuses on the closed loop of session creation/loading, run start/cancel, human approval, and policy mode switching.

---

## 2. Internal Architecture and Layered Topology

Internally, `Gateway` is divided into three layers: the **core dispatch main loop**, the **protocol translation layer (Codec)**, and the **pluggable async transport pool (Transport Pool)**:

```mermaid
flowchart LR
    CLI["Local CLI (In-Process Direct)"] <-->|"In-Memory Channel (Zero Serialization)"| T_CLI["In-Process CLI Transport"]
    GUI["Local Desktop GUI (ws://127.0.0.1)"] <-->|"v1 Full-Duplex JSON Frames"| T_WS["WebSocket Transport (Async IO Pool)"]

    subgraph GW["Gateway Module"]
        direction LR
        T_CLI <-->|"Internal Commands / View Messages"| Codec["Codec Translation Layer (v1 DTO <-> Core Types)"]
        T_WS <-->|"Bounded Send Queue / Read Task"| Codec
        Codec <-->|"Non-Blocking Internal Messages"| Loop["Gateway Main Loop Thread (Connections · Subscriptions · Request Map)"]
    end

    Loop <-->|"Cmd / Reply / Evt (Priority Channel for Shutdown)"| Bus["Bus Dual-Channel Mailbox"]
```

Component responsibilities:

| Component | Role & Responsibilities | Concurrency & Thread Boundary |
|---|---|---|
| **Main Loop Thread** | Consumes `Bus` priority/normal channel messages; manages connection registration and `session_id` subscription tables; maintains `in_flight` request mappings and triggers graceful shutdown | Exclusive consumer of the `Bus` mailbox; strictly prohibited from blocking network/terminal I/O |
| **Codec Layer** | Defines versioned external DTOs (`v1`) and performs stateless bidirectional conversion between external JSON frames and core `Command` / `Event` types (in-process CLI can bypass JSON encoding/decoding directly) | Pure in-memory conversion with no shared mutable state |
| **Transport Pool** | Manages external connection lifecycles (e.g., WebSocket server driven by a local Tokio task pool, or CLI interactive channel) and per-connection async write queues | Async non-blocking I/O; interacts with the main loop over lightweight internal channels |

---

## 3. Transport Access and External Protocol (v1)

### 3.1 Transport Channel Selection

To balance **maximum local performance** with **smooth evolution toward remote services**, two `Transport` implementations are supported depending on frontend deployment:

| Transport | Use Case | Communication & Performance | Remote Extensibility |
|---|---|---|---|
| **`InProcessCliTransport`** | Running the `vela` CLI directly in a local single process | Direct in-process memory channel: **zero JSON serialization, zero port usage, microsecond latency** | If the CLI later needs to connect to a background daemon, it can reuse the WebSocket client below |
| **`LocalWebSocketTransport`** | Local desktop GUI (and multi-window local access) | Binds a random port on `127.0.0.1` + startup handshake token; full-duplex traffic uses kernel loopback memory copies with sub-millisecond latency far faster than LLM token output | **Smooth migration**: when opening up remote services in the future, protocol frames and frontend logic require zero changes—just switch the listen address and enable TLS (`wss://`) with full authentication |

> **Extensible Design**: Because `Transport` is decoupled from `Codec`, adding Unix Domain Sockets, Named Pipes, or HTTP+SSE only requires implementing a new `Transport` while reusing the exact same internal routing and protocol semantics.

### 3.2 Full-Duplex Message Frame Format (v1)

Agent interactions combine high-frequency downstream streaming with anytime bidirectional interruption (cancellation, approvals). Cross-process channels uniformly use **versioned full-duplex JSON frames** to multiplex requests, responses, and event pushes over a single long-lived connection:

1. **Upstream Request Frame (Client → Gateway)**:
   ```text
   ClientRequest (v1)
   ├── version: "1"               // Protocol version (or negotiated at connection handshake)
   ├── id: String                 // Client-generated, for exact pairing with Response
   ├── method: String             // e.g. "session.create" / "run.start" / "run.cancel" / "approval.submit"
   └── params: JsonValue          // Method parameter payload
   ```

2. **Downstream Response Frame (Gateway → Client)**:
   ```text
   ServerResponse (v1)
   ├── id: String                 // Echoes the corresponding ClientRequest.id
   ├── ok: bool
   ├── result: Option<JsonValue>  // Present when ok = true
   └── error: Option<GatewayError>// Present when ok = false (code / message / retryable)
   ```

3. **Downstream Event Frame (Gateway → Client)**:
   ```text
   ServerEvent (v1)
   ├── topic: String              // e.g. "run.started" / "model.text_delta" / "approval.required"
   ├── trace: ExternalTrace       // { session_id, root_session_id, run_id, parent_run_id, step_index }
   └── payload: JsonValue         // Event business payload
   ```

---

## 4. Message Contracts and Interface Mapping

Following the micro-contract ownership principle in [protocol.md](../foundation/protocol.md#L239-L245), full definitions of downstream `Command`s belong to their respective target module docs. This section specifies the boundary mapping contract between **external methods and internal messages** handled by `Gateway`.

### 4.1 Client Upstream Methods

| External Method | Key Parameters Summary | Mapped Core `Command` | Target Module | Response Summary |
|---|---|---|---|---|
| **`session.create`** | `profile_id?`, `title?`, `working_directory?` | `SessionCreate` | `Session` | Newly created `session_id` (and automatically subscribes the connection to this session) |
| **`session.get`** | `session_id` | `SessionLoad` + `RunListActive` + `PolicyListPending` | `Session` / `Orchestrator` / `Policy` | Atomically binds connection subscription first (buffering events during sync), then returns session metadata, latest `seq`, committed historical `StepRecord`s, **latest Run terminal summary**, **currently active `run_id` list, and pending approval items** |
| **`run.start`** | `session_id`, `input`, `profile_id?` | `RunStart` | `Orchestrator` | Immediately returns the assigned `run_id` (non-blocking; UI is driven by subsequent event stream) |
| **`run.cancel`** | `run_id`, `reason?` | `RunCancel` | `Orchestrator` | Cancellation acceptance confirmation (actual terminal state is indicated by `run.cancelled` event; routed via target priority channel) |
| **`approval.submit`** | `approval_id`, `decision` | `ApprovalSubmit` | `Policy` | Approval submission confirmation (`AllowOnce` / `AllowForSession` / `Deny`) |

> Note: When a connection opens an existing session (`session.get`) or creates a new one (`session.create`), it is added to the subscription set for that `session_id` by default. The in-process CLI channel also supports an internal `SetPolicyMode` request (not exposed as a v1 JSON method).

### 4.2 Core Downstream Subscriptions and Event Forwarding

At startup assembly, `Gateway` subscribes to user-visible events on `Bus`, routes them by root session, translates them into `ServerEvent`s, and pushes them to the matching connections:

| Core `Event` | Source Module | External `topic` | Semantics & Frontend Action |
|---|---|---|---|
| `RunStarted` | `Orchestrator` | `run.started` | Marks the start of a run. Child runs link to the parent session's delegation card via optional `parent_tool_call_id` |
| `StepStarted` | `Orchestrator` | `step.started` | Displays current step progress (`step_index` / `max_steps`) |
| `StepFinished` | `Orchestrator` | `step.finished` | Marks the step atomically persisted, with per-step usage and status |
| `RunFinished` | `Orchestrator` | `run.finished` | Displays completion state with `total_steps` / `total_usage` |
| `RunFailed` | `Orchestrator` | `run.failed` | Displays `SystemError` failure notice and error code |
| `RunCancelled` | `Orchestrator` | `run.cancelled` | Displays cancelled terminal state |
| `ModelTextDelta` | `Model` | `model.text_delta` | Appends incremental body text output (`UserFacing` only) |
| `ModelThinkingDelta` | `Model` | `model.thinking_delta` | Appends incremental reasoning/thinking output (`UserFacing` only) |
| `ModelCitations` | `Model` | `model.citations` | Full citation list for a successful attempt, including `attempt` and `citations`. Each citation includes URL, optional title, and optional text span |
| `ModelWebSearch` | `Model` | `model.web_search` | Snapshot of provider-hosted web operations, updated by current step, attempt number, and call ID |
| `ModelToolCallDelta` | `Model` | `model.tool_call_delta` | Real-time feedback on tool name and long argument generation progress |
| `ModelStreamReset` | `Model` | `model.stream_reset` | Instructs the frontend to clear partial buffered content from the previous retry attempt in the current step |
| `ModelRequestFinished` | `Model` | `model.request_finished` | Notifies completion of a single model request along with usage/timing summary |
| `ApprovalRequired` | `Policy` | `approval.required` | Pops up human confirmation UI with `approval_id`, risk description, and suggested authorization scope |
| `ApprovalWithdrawn` | `Policy` | `approval.withdrawn` | Withdraws an expired or recalculated approval card |
| `ToolStarted` / `ToolFinished` | `Tool` or `Orchestrator` (for workspace plan and `delegate_task`) | `tool.started` / `tool.finished` | Displays tool call start and result summary. `tool.finished` carries an optional `report` where committed file diffs are in `files[].diff`. Events do not include per-call duration |
| `ToolException` | `Tool` | `tool.exception` | Pushes tool execution exception alerts (such as watchdog no-output timeout warnings) |

### 4.3 Control-Plane Signal Handling

- **`Shutdown` (Priority Channel)**: Dispatched by `BusRuntime`, triggering `Gateway` to close ingress for graceful shutdown (see Section 5.5).

---

## 5. Core Mechanisms

### 5.1 Stateless Tree Routing Based on `root_session_id`

In Vela's architecture, when a parent run triggers `SubAgent` delegation, `Orchestrator` allocates a **brand-new single-level child `session_id`**. Matching solely on `session_id` would cause frontends subscribed to the parent session to miss sub-agent progress events.

Relying on `root_session_id` carried by `TraceContext` in [protocol.md](../foundation/protocol.md#L37-L48):

1. **Top-Level Run**: When a main run starts, `root_session_id` is its own `session_id` (falling back to `session_id` if unset).
2. **Single-Level Sub-Agent Pass-Through**: When `Orchestrator` spawns a single-level child run, it inherits and forwards the top-level `root_session_id` unchanged while maintaining its own `session_id`, `run_id`, and direct `parent_run_id` (`SubAgent` is strictly one level deep with no nesting; multiple parallel child runs are distinguished by their respective `run_id`s).
3. **Gateway Routing Rules**:
   - Upon receiving any `Event` to forward, compute the owning session key: `route_key = trace.root_session_id.or(trace.session_id)`;
   - Look up local `subscriptions[route_key]` and deliver directly to all matching frontend connections;
   - External frames **preserve `run_id` and `parent_run_id` as-is** with no server-side filter toggle, allowing the frontend to render all main/sub-agent activity in a tree structure.

This design eliminates any need for `Gateway` to **maintain an active `run_id` parent-child mapping table**, removing risks of concurrent out-of-order updates and state leaks.

### 5.2 Per-Connection Send Queues and Slow-Client Isolation

To prevent a single slow or misbehaving frontend connection from blocking `Gateway`'s main loop and filling up `Gateway`'s `Bus` mailbox—which would cause [bus.md](../foundation/bus.md#L126-L129) slow-subscriber protection to drop events for other healthy clients or critical state transitions:

1. **Independent Bounded Queues and Message Classification**: Each established external connection owns a bounded async send queue in the `Transport` layer (e.g., capacity `256`). Streaming deltas (`model.text_delta` / `model.thinking_delta` / `model.tool_call_delta`) may be dropped or coalesced during local connection congestion for self-protection;
2. **Non-Blocking Handoff**: `Gateway`'s main loop thread only calls `try_send` to enqueue messages into the target connection's queue and immediately returns to consume the next `Bus` message;
3. **Forced Disconnect on Full Queue for Critical State Frames**: If a send queue is full and the pending message is a **critical state transition frame** (`run.started` / `run.finished` / `run.failed` / `run.cancelled` / `step.finished` / `approval.required`), it must **never be silently dropped while pretending the connection is healthy**. The faulty connection must be disconnected immediately and its subscriptions cleaned up, prompting the client to reconnect and reconcile via `session.get` without affecting the main loop or other healthy connections.

### 5.3 Minimalist Bufferless Design and Reconnect Reconciliation

To keep `Gateway` state minimal and memory bounded while preventing missed events during reconnection windows or lost terminal states of runs that finished while disconnected:

- `Gateway` **does not cache uncommitted partial streaming text (`ModelTextDelta`, etc.) in memory**.
- When a GUI or client opens a session or reconnects via `session.get`, the following race-free sequence executes:
  1. **Subscribe First (Sync Buffering Phase)**: `Gateway`'s main loop **first registers the connection in `subscriptions[session_id]` in `Syncing` buffer mode** (staging real-time events arriving during the query), then concurrently issues `SessionLoad`, `RunListActive`, and `PolicyListPending`;
  2. **Return Full Snapshot and Latest Terminal State**: Returns persisted `StepRecord` history (including current `latest_seq`), **the most recently finished `RunSummary` (ensuring `RunFinished` / `RunFailed` / `RunCancelled` and error details that occurred while offline are fully recovered)**, the currently active `run_id` list, and pending approvals;
  3. **Flush and Idempotent Merge**: Next, real-time events staged during `Syncing` are flushed in order to the connection before switching back to direct pass-through mode. The frontend performs idempotent merging by `seq` and `(run_id, step_index, status)`, completely eliminating any gap between snapshot and subscription handoff and immediately re-popping confirmation dialogs if approvals are pending.

> Note: Deleting a session or folder must be routed through `Orchestrator`'s `SessionTrash` / `FolderTrash` exclusive gate (`Deleting` lock) for serialized processing. Calling `SessionDelete` directly after checking `RunListActive` in `Gateway` is prohibited to avoid races with concurrent `RunStart`.

### 5.4 In-Flight Request Mapping and Connection Cleanup

- **Request-Response Correlation**: When a client sends `ClientRequest(id)`, `Gateway` assigns an internal correlation ID (or uses reply context), records `pending_requests: corr_id -> (conn_id, external_req_id)`, and dispatches a non-blocking `Command` to `Bus`.
- **Reply Matching**: When the `Bus` reply reaches the main loop, `Gateway` pops the matching `(conn_id, external_req_id)` from `pending_requests`, encodes a `ServerResponse`, and pushes it to that connection's send queue.
- **Disconnect Cleanup**: When a connection closes, its `conn_id` is immediately removed from the subscription table. Any in-flight `Bus` replies that arrive later for that connection are safely dropped upon finding no live connection, leaving no dangling resources.

### 5.5 Local Access Security and Graceful Shutdown

1. **Local Security Boundary**:
   - `InProcessCliTransport` operates inside the same process boundary and is trusted by default.
   - `LocalWebSocketTransport` binds only to loopback `127.0.0.1` (never `0.0.0.0` by default) and generates a random one-time/session handshake token at startup injected into the local GUI. Packets failing token validation or exceeding the max frame size are rejected at the `Transport` boundary.
2. **Graceful Shutdown (First Line of Defense)**:
   - Upon receiving `Shutdown` via the `Bus` priority channel, `Gateway` immediately stops accepting new external connections and rejects any newly arriving `run.start` with a shutdown error code;
   - While core modules drain, existing connection send tasks remain active to deliver cancellation cleanup and final persisted events (such as `run.cancelled` / `run.finished`) to frontends whenever possible;
   - After receiving the global shutdown completion notice or reaching the grace period, all connections and listening sockets are closed and the main loop thread exits.

---

## 6. Error Mapping and Observability

### 6.1 External Error Classification (`GatewayError`)

At the boundary, `Gateway` uniformly maps local validation errors and core `SystemError` variants into clear external error responses:

| Error Code Category | Trigger Source | Typical Scenarios |
|---|---|---|
| `Unauthorized` | `Gateway` boundary | Missing or invalid WebSocket handshake token |
| `InvalidRequest` | `Gateway` Codec | Invalid JSON, unsupported protocol version, missing required fields, or unknown `method` |
| `ShuttingDown` | `Gateway` control plane | System is gracefully shutting down; new `run.start` rejected |
| `SessionBusy` / `SessionNotFound` / `ProfileNotFound` | Core `SystemError` | Session already has an active Run, or target session/profile does not exist (semantics forwarded as-is) |
| `ApprovalNotFound` / `InvalidApprovalScope` | `Policy` approval errors | Target approval ID does not exist/expired, or submitted `ApprovalScope` is invalid |
| `InternalError` | Core `SystemError` | Underlying infrastructure failures such as `BusError` or `StorageError` (sanitized before presenting to user) |

### 6.2 Runtime Observability Metrics

- **Connections & Views**: Active connections per `Transport`, subscribed sessions count, in-flight requests awaiting replies;
- **Queues & Anomalies**: Drop/disconnect counts triggered by full per-connection send queues, external protocol parse failures, authentication rejections.
