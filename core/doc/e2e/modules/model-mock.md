**English** | [中文](model-mock.zh.md)

# Model Mock Module Design

> This document accompanies the [Vela Core End-to-End Integration Testing Architecture](../architecture.md), defining the local provider's request contract, expectation matching, controllable streaming responses, and outcome verification. [Core Model Module Design](../../../doc/modules/model.md) · [Existing SSE Test Server](../../../crates/vela-model/tests/streaming_retry_tests.rs)

---

## 1. Module Role and Design Principles

The model mock receives requests sent by the real `vela-model` at the local HTTP boundary and returns SSE streams or HTTP errors according to the current case's script. It currently supports `POST /v1/chat/completions`, while the real Model module handles request encoding, stream parsing, retries, and cancellation.

### Responsibility Boundaries

- **HTTP Ingestion**: Each case listens on a dedicated loopback address with an OS-assigned port. Once listening starts, the provider `base_url` is handed to the [Test Runner](./runner.md).
- **Expectation Matching**: Validates the path, request body, and script-declared fields; records received, matched, missing, and extra requests.
- **Script Execution**: Emits responses based on match results, supporting text deltas, tool calls, pausing, and error injection.

### Core Design Guidelines

1. Match protocol fields the case cares about, expressing assertions on message order or content explicitly.
2. Script pausing and resumption are driven by scenario signals, connection close, or shutdown; active HTTP streams can be cancelled independently.
3. Record script-injected protocol errors, match failures, and server-internal errors separately so the runner can accurately judge test outcomes.

---

## 2. Internal Architecture and Request Flow

```mermaid
flowchart LR
    Runner["Runner / Scenario"] -->|"Registers expectations & scripts"| Queue["Case Expectation Queue"]
    Model["Real vela-model"] -->|"POST /v1/chat/completions"| Http["Loopback HTTP Server"]
    Http --> Match["JSON Request Matcher"]
    Match <--> Queue
    Match -->|"Pops script on hit"| Script["HTTP / SSE Response Task"]
    Script --> Model
    Match -->|"Request summary & match diff"| Ledger["Case Request Ledger"]
    Script -->|"Response & stream status"| Ledger
    Ledger -->|"Await request / final verification"| Runner
    Ledger -.-> Report["Batch Event Recording"]
```

The expectation queue, request sequence numbers, and match results belong exclusively to the current case. Matching and consuming the head expectation happen in the same synchronized critical section. Once the response task acquires its script, it releases the queue lock and writes the response asynchronously. While one connection is paused mid-SSE, other connections can still accept and record new requests.

---

## 3. HTTP Contract and Case Scripts

| Contract Item | Protocol and Implementation Convention |
| --- | --- |
| Listen address | `127.0.0.1:0`; once bound, formatted as `http://127.0.0.1:<port>/v1` |
| Request | `POST /v1/chat/completions`; parses JSON and checks `model`, `stream`, `messages`, `tools`, or other relevant fields per expectation |
| Script entry | Provides a diagnostic name, request match condition, and response script; consumed in registration order |
| Text SSE | Returns `text/event-stream`, writing `data:` frames per script; normal completion includes the corresponding `finish_reason` and `[DONE]` |
| Tool-call SSE | Sends index, call ID, tool name, and argument fragments via `delta.tool_calls`, ending with `finish_reason: "tool_calls"` |
| Non-success response | Returns the script-specified HTTP status, response body, and any headers needed by the scenario to test failure or retry paths |

| Scenario | Request Matching | Response Action |
| --- | --- | --- |
| Two-turn conversation | Compares messages by role across two turns, allowing extra `system` messages; checks that turn 2 includes turn 1 user/assistant messages plus turn 2 input | Pushes text deltas and normal end frames from two script entries |
| Tool round-trip | Checks that the target tool is available on the first request; next request must carry the assistant's call, matching `tool_call_id`, and tool result | Returns `edit` call first, then final text |
| Mid-stream cancel & recovery | Verifies turn 1 and recovery turn inputs, stream states before/after cancel, and actual request count | Turn 1 writes the first text delta then keeps the stream open until Core closes the HTTP response stream; recovery turn returns a complete response |
| Disconnect retry & server error | Verifies actual request count and history integrity after reconnect or error | Triggers streaming reconnect via `Disconnect` and error convergence via `HttpError` |
| File tools & concurrent sessions | Verifies multi-turn tool calls or concurrent request match ledger | Works with `files` / `edit` scenarios and multi-wave `PausedStream` to verify concurrency isolation |

---

## 4. Detailed Core Mechanisms

### 4.1 Request Matching and Verification

1. The HTTP server parses the method, path, and request body. Once parsed or explicitly rejected, within a single thread-safe critical section, it assigns a request sequence number, validates, and consumes the head expectation. In-flight request body reads can proceed concurrently.
2. Compares against the head expectation. On match, consumes the entry and hands it to the corresponding response task. On field mismatch, keeps the head entry and records the JSON path, expected value, and actual value. If the queue is empty, records an extra request. Mismatched or extra requests return a deterministic error response so the real Core can fail fast.
3. Scenarios can wait for a request to be observed or matched. Queries scan existing request records first and wait for subsequent records until deadline or server shutdown.
4. The runner checks for unconsumed entries, all mismatches, and extra requests. Requests that successfully returned a mock response are still counted in final verification; explicitly expected retries are registered one entry per actual HTTP request.

### 4.2 Flow Control and Cancellation

Scripts write and flush SSE deltas frame by frame. Paused scripts in cancellation scenarios keep the response stream open after the first text delta without sending `finish_reason` or `[DONE]`. After receiving `ModelTextDelta`, the client initiates Run cancellation. For each matched request, the server continuously monitors peer disconnect or response-body consumer close while also listening for script gate release and shutdown signals. Peer close must be observable even when the script is paused with no further writes.

The request ledger records stream termination sources by request sequence number and script ID, distinguishing peer close, gate release, script-initiated disconnect, response timeout, and mock shutdown. Cancellation scenarios wait for the peer-close event on the first request before shutting down, keeping the gate closed and setting provider read timeout, Core Run timeout, and script timeout beyond the cancellation assertion deadline. The recovery request is sent only after close evidence arrives, and final verification asserts exactly two model requests. When testing retries, error-injection scripts actively disconnect before emitting the normal end frame.

On shutdown, the mock stops accepting new connections, signals all response tasks to exit, and joins them. Final verification uses all requests and script outcomes recorded before shutdown. Each SSE delta waits for the socket write before advancing the script. On normal completion, `[DONE]` is written together with the HTTP terminating chunk. `Disconnect` closes the connection after writing its prefix.

The public interface provides `ModelMock::start`, `base_url`, `wait_for_model_call`, `wait_for_stream_end`, `wait_for_model_peer_close`, `release_gate`, and `shutdown`. `verification` reads the live ledger, and `shutdown` joins connection tasks before returning the final ledger. `is_clean` verifies that all scripts were consumed, all requests matched, responses finished as scripted, and no server errors occurred. [Model Mock Implementation](../../../e2e/src/adapters/model/mock/mod.rs)

### 4.3 Protocol Extensions

When adding `/v1/responses`, reuse the HTTP server, expectation consumption, and event recording mechanisms, handling message formats via protocol-specific request parsing and response encoding. Scenarios continue to select the protocol through the runner's provider configuration and verify tool-calling round-trips.

---

## 5. Error Attribution and Observability

| Condition | Recording and Outcome Semantics |
| --- | --- |
| HTTP parse or field match failure | Records request sequence, matched entry, diff, and diagnostic response; fails case verification |
| Unconsumed expectations or extra requests | Lists remaining entries or request summaries; fails case verification |
| Script-returned error or disconnect | Records script action; scenario asserts real Core retry or failure behavior |
| Held stream termination | Records request sequence, script ID, termination reason, and timing; cancellation acceptance reads pre-shutdown peer-close record |
| Script or server error | Records original error and associated request; handed to runner for case verdict |

Matching and stream states update the case request ledger first, then perform a non-blocking submit to the report queue. Queue errors notify the runner via out-of-band status while HTTP response tasks continue. Reports retain sanitized field summaries, match diffs, and stream termination reasons. [Event Recording and Viewer](./reporting.md)
