**English** | [中文](gateway-client.zh.md)

# Test Client Module Design

> This document accompanies the [Vela Core End-to-End Integration Testing Architecture](../architecture.md), defining request correlation, event buffering, conditional waiting, and connection shutdown for the in-process client. [VelaClient Public API](../../../crates/vela-core/src/client/mod.rs) · [Client Reply and Event Types](../../../crates/vela-core/src/client/types.rs)

---

## 1. Module Role and Design Principles

The test client wraps the `VelaClient` returned by `VelaCore::open_client`. Scenarios operate on sessions and Runs over a single in-process connection and receive typed replies and events from `VelaInbound`. The client handles interleaved arrival of replies and events, while scenarios assert against observable public behavior.

### Responsibility Boundaries

- **Requests**: Invokes `VelaClient` methods and routes replies to their corresponding operations by `request_id`.
- **Events**: Preserves events received during the case in arrival order and provides cursor-based conditional waiting.
- **Connection**: Continuously reads inbound frames, wakes in-flight requests and event waiters on close, and records observations.

### Core Design Guidelines

1. Each connection has a single receive loop whose lifetime belongs to the current case.
2. Request replies and Run events are correlated independently. Event waits can re-read the existing buffer, so events arriving before a reply can still be matched.
3. Waits are driven by inbound frames and deadlines. Log writing and viewer reading are handled across the [Event Recording](./reporting.md) boundary.

---

## 2. Internal Architecture and Concurrency Boundaries

```mermaid
flowchart LR
    Scenario["Scenario Operations & Wait Conditions"] --> Owner["Connection Task (owns VelaClient)"]
    Owner <-->|"Public methods / recv"| Core["Real Core"]
    Owner -->|"Response"| Pending["In-Flight Request Table"]
    Owner -->|"Event"| Buffer["Per-Case Event Buffer"]
    Pending -->|"Deliver by request_id"| Scenario
    Buffer -->|"Matched events after cursor"| Scenario
    Owner -.-> Report["Batch Event Recording"]
```

| State | Purpose |
| --- | --- |
| In-flight request table | Correlates operations, waiters, and deadlines by `request_id` |
| Event buffer | Stores `VelaEvent` in connection arrival order for repeated lookup within the same case |
| Event cursor | Represents the per-connection position already observed by the scenario so each wait starts from an explicit point |
| Connection close reason | Used for unified reporting across in-flight requests, event waiters, and the runner |

The event cursor is managed by the client, whereas batch `seq` is assigned by the report writer. Cases advance using their own event cursor even while other cases write to the same batch.

---

## 3. In-Process Interface and Reply Contracts

| Operation | `VelaClient` Method | Success Reply and Subsequent Evidence |
| --- | --- | --- |
| Create session | `create_session` / `create_session_with` | `VelaReply::SessionCreated` provides the session ID and establishes the root session subscription |
| Start Run | `send_message` / `start_run_with` | `VelaReply::RunStarted` provides `run_id`; text deltas and terminal state are observed via subsequent events |
| Load session | `load_session` / `load_session_with` | `VelaReply::SessionLoaded` carries `VelaSessionSnapshot`, including committed history, active Run, and pending approvals |
| Submit approval | `submit_approval` / `submit_approval_with` | `VelaReply::ApprovalSubmitted` confirms acceptance; tool execution and side effects are verified separately |
| Request cancel | `cancel_run` / `cancel_run_with` | `VelaReply::RunCancelled` carries `RunCancelAck.accepted`; cancellation completion is confirmed by the Run's terminal event |
| Cursor & wait | `beginning` / `cursor` / `wait_for_event` / `collect_output_from` | Locates the initial or current event cursor, waits for events matching a filter, or collects text and terminal state for a Run |

The underlying `VelaClient` distinguishes `VelaInbound::Response { request_id, outcome }` from `VelaInbound::Event` via `recv()`, where `outcome` is `Result<VelaReply, VelaCallError>`. The test runner hands the connection from `VelaCore::open_client()` and the case report handle to `TestClient::start`. Convenience methods on `TestClient` generate a request ID and return `ClientReply<T>` with the protocol payload, request ID, and pre-dispatch cursor. Full-parameter `*_with` methods accept a caller-supplied unique ID. [Test Client Implementation](../../../e2e/src/adapters/core/client/mod.rs)

---

## 4. Detailed Core Mechanisms

### 4.1 Request Dispatch and Reply Correlation

The connection task serializes sending and frame receiving. Convenience methods and `*_with` methods share the dispatch path, registering `request_id` before invoking the underlying public API. If synchronous dispatch fails, the registration is removed and the original `VelaError` is returned. When a reply arrives, the waiter is completed by ID. On request timeout, the in-flight entry is removed, while the sent ID retains its operation metadata on the same connection so late replies are recorded with a `late` flag.

### 4.2 Event Buffering and Conditional Waiting

1. Before initiating an operation, the scenario records the current cursor, sends the request, and awaits the target reply.
2. The receive loop continuously appends events to the case buffer. Once `run_id` is received, the scenario scans forward from the initial cursor matching `VelaEvent.kind` and `trace.run_id`, optionally constraining `trace.session_id` or `trace.step_index`.
3. If no match exists in the current buffer, the waiter awaits a new buffer version and resumes scanning from the last seen position. Tracking the seen version during buffer reads ensures events arriving between the check and async wait also trigger re-inspection.
4. On match, both the event and its position are returned for the next wait. Scenarios asserting arrival order continue from the matched position; scenarios asserting events occurring after a specific action re-capture the cursor before that action.

The `RunStarted` reply and the first delta may arrive interleaved. The start-Run helper returns `run_id` along with the pre-send cursor. Text collection scans from that cursor, processes only events for the target Run, clears the previous attempt's text for the corresponding Core Step on `ModelStreamReset`, and returns the collected text together with the terminal state upon the first terminal event for the target Run. Buffered events remain available for re-reading by assertions; a new connection uses its own event buffer and cursor. [Model Stream Reset Semantics](../../../doc/modules/model.md#42-unified-streaming-disconnect-retry-and-modelstreamreset)

### 4.3 Timeouts and Connection Shutdown

The client accepts an absolute deadline; request enqueueing, reply waiting, and event waiting share the caller-provided time budget. When `recv()` returns `None` or the runner calls `TestClient::close`, all waiters are notified. Active shutdown waits for the connection task to exit so the runner can then shut down Core. Event waits inspect already-published buffer entries before reporting connection termination.

---

## 5. Error Attribution and Observability

| Condition | Return Value and Event Recording |
| --- | --- |
| Request dispatch failed | Preserves `VelaError`, operation name, and assigned request ID |
| Error reply received | Preserves `VelaCallError` and corresponding `request_id`; scenario determines whether it is expected |
| Conditional wait timed out | Records wait target, starting cursor, target IDs, relevant observed events, and timeout condition |
| Connection closed prematurely | Records close reason and returns connection-closed error to pending operations |

The client advances reply correlation and event buffering before performing a non-blocking submit to the report queue. If the queue is full or the writer fails, an out-of-band status notifies the runner to terminate the case. The frame-receive task continues draining the Gateway outbound queue so report-writing delays do not cause Gateway to drop deltas or disconnect. Acceptance tests cover out-of-order replies and events, cross-Run event isolation, cursor re-reads, connection close, and report-queue-full handling. [Report Queue and Case Terminal States](./reporting.md#32-writing-and-case-terminal-states) · [Gateway Outbound Queue-Full Handling](../../../crates/vela-gateway/src/routing.rs#L253)
