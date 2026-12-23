**English** | [中文](reporting.zh.md)

# Event Recording and Viewer Module Design

> This document accompanies the [Vela Core End-to-End Integration Testing Architecture](../architecture.md), defining the batch event format, append-only writing, incremental reading, and viewer state reconstruction.

---

## 1. Module Role and Design Principles

Event recording aggregates scenario actions, assertions, client replies and events, as well as model requests, responses, and match diffs. The launcher prints a terminal summary after a batch finishes, and the standalone terminal viewer `core-e2e-view` reads records read-only from the batch directory for local replay and CI artifact inspection.

### Responsibility Boundaries

| Component | Responsibility |
| --- | --- |
| Launcher | Records filter arguments, hard deadline, and test process exit outcome |
| [Test Runner](./runner.md) | Records case status, assertions, and shutdown/cleanup outcomes; provides final case verdict |
| [Test Client](./gateway-client.md) | Records calls, replies, and received `VelaEvent`s |
| [Model Mock](./model-mock.md) | Records HTTP request/response summaries, match results, and stream endings |
| Batch writer | Assigns per-batch sequence numbers, serially appends complete events, and reports write errors to the runner |
| Viewer | Provides read-only terminal querying and rendering, reconstructing state from records |

### Core Design Guidelines

1. Batch records are append-only, and readers only consume complete events. Launcher summaries and offline replay use the same records.
2. Case terminal states are written by the runner. Core Run terminal states, model matches, and individual assertions can all be displayed on the timeline.
3. The viewer query path is independent of the test control path; interaction is limited to CLI filtering by batch, case, and output detail, while approvals and cancellations are initiated by scenarios.

---

## 2. Internal Architecture and Data Flow

```mermaid
flowchart LR
    Runner["Runner"] --> Writer["Writer Thread in Test Process"]
    Client["Test Client"] --> Writer
    Mock["Model Mock"] --> Writer
    Writer -->|"Append complete records by seq"| Store["Batch Dir / events.jsonl"]
    Launcher["Launcher"] -->|"Record batch & process outcomes"| Meta["Batch Dir / batch.json, batch_finished.json"]
    Store -->|"Read complete lines"| Reader["ReportReader + Terminal State Reconstruction"]
    Meta --> Reader
    Reader --> CLI["Terminal Report Output (core-e2e-run / core-e2e-view)"]
```

Each `e2e` test process launched by the launcher corresponds to one batch. All cases in the process share a single writer thread and sequence counter. The thread is independent of each case's Tokio runtime, serially assigning `seq` and appending records. The batch directory is separate from per-case temporary workspace directories, and records from concurrent cases are grouped into their own timelines by `case_id`. [Launcher and Directories](./runner.md#33-directory-layout-and-organization)

---

## 3. Event Storage and State Contracts

### 3.1 Event Format

Batch events are recorded as UTF-8 JSON Lines, one complete event per line. Written records are used for both live reading and offline replay. An incomplete trailing line at EOF is left for the next read.

| Field | Semantics |
| --- | --- |
| `batch_id` | Unique identifier for this test execution, matching the batch directory |
| `case_id` | Case identifier within the batch, spanning all events of that case |
| `seq` | Monotonically increasing per-batch integer starting at `1` assigned by the writer; used as the read cursor and stable display order |
| `elapsed_ms` | Monotonic-clock elapsed milliseconds relative to batch writer initialization at event capture. If concurrent submission causes a timestamp earlier than the previous record, the previous record's value is carried forward. Timeline ordering uses `seq` |
| `observed_us` | Monotonic-clock microseconds relative to batch writer initialization at event capture, preserving the raw capture time for latency calculations. Older batches may omit this field |
| `kind` | Event category |
| `data` | Event details, providing IDs, summaries, assertion values, or error info by category |

| Event Category | Key Details |
| --- | --- |
| `case_started` / `case_finished` | `case_started` includes `suite_id`, title, tags, case budget, and optional `config` diagnostics (recording loggable suite overrides, case overrides, and effective values). `case_finished` includes final status, assertion summary, original failure, and additional errors |
| `phase_changed` / `assertion` | Lifecycle phase, assertion name, expected value, actual value, and assertion result |
| `core_memory` | Test process resident memory in bytes before each Core boot and when ready; `null` if the OS cannot provide a sample |
| `concurrent_sessions` | Count of sessions on the same Core that have received their first text chunk and have not yet released the round gate, round number, and test process resident bytes |
| `client_request` / `client_response` | Operation, `request_id`, reply type, and error summary. Start-Run replies include the assigned `run_id`. Replies arriving after the waiter timed out are marked `late` |
| `core_event` | Event kind, available trace fields (`session_id`, `run_id`, `step_index`, etc.), and payload such as text deltas, reset info, approval ID, tool result, or Run terminal state |
| `model_request` / `model_response` | Per-case request sequence number, match result, necessary field diffs, and response or stream status summary |
| `error` | Error source, phase, correlated IDs, and raw diagnostics |

### 3.2 Writing and Case Terminal States

Before creating Core and the client, the runner submits `case_started` and awaits confirmation, transitioning the case to `Running`. Producers send progress events to a bounded queue, where the writer thread serializes and appends them. The writer thread flushes the file buffer before acknowledging, and readers treat trailing newlines as the visibility boundary. If an abnormal exit leaves an incomplete trailing line, all preceding complete lines are preserved.

The client and mock use non-blocking submission after updating their own event buffers or request ledgers. When the queue is full, an out-of-band status notifies the runner, recording the first affected event kind and correlated IDs. Serialization failures notify that case's runner. On file write failure, the writer thread stops appending and notifies all in-flight cases, preserving complete lines and any partial trailing line. The runner finalizes the case with the report error while frame receiving and HTTP responses continue.

After the client and mock stop producing events for the case, the runner submits the sole `case_finished` within the cleanup budget along the same queue as queued progress events. `case_finished.data.status` is `Passed` or `Failed`. The runner then waits for writer acknowledgment, bounded ultimately by the process hard deadline. If the report explicitly returns a write failure, the runner prints diagnostics to stderr and fails the test process. If the process hard deadline is reached, the launcher records the timeout and the viewer recovers case states from complete records in the file.

`BatchReporter::start` exclusively creates `events.jsonl`. Producers for the same case share clones of `CaseReporter`, submitting progress events via `try_record` and observing the out-of-band failure state via `wait_for_failure`. The runner submits case start and finish events via `submit`, obtaining a `WriteReceipt` to await file sync independently. `flush_case` syncs previously queued records and checks report errors for that case. `shutdown` closes the queue receiver, drains accepted records, and performs a final sync.

### 3.3 Batch Metadata and Interruption

Before launching the test process, the launcher writes `batch.json` recording `batch_id`, test filter arguments, start time, and hard timeout. After the test process exits or is terminated and reaped, the launcher writes `batch_finished.json` containing the finish reason (`process_exit`, `hard_timeout`, `start_failed`, or `supervision_failed`), available exit status, and temp-directory cleanup errors. The launcher writes to a temporary file first and renames it atomically within the same directory. Both metadata files are written by the launcher; the test process only appends to `events.jsonl`.

The viewer reads complete `case_finished` records first. Once a batch has finished, cases with only `case_started` are shown as `Interrupted`, along with the batch finish reason and saved event statistics. If an archive directory lacks `batch_finished.json`, the terminal report marks the batch finish status as unknown.

---

## 4. Terminal Reading and Display

### 4.1 Terminal View Commands

Running `core-e2e-run` from the repository root automatically prints a terminal summary for the current batch after tests finish. Use `core-e2e-view` to query historical batches at any time (defaults to reading `target/core-e2e-runs`).

```sh
# View the terminal report for the most recent batch
cargo run -p core-e2e --bin core-e2e-view
# List all batches
cargo run -p core-e2e --bin core-e2e-view -- --list
# Specify archive directory, batch, and case, printing model streams and full event timeline
cargo run -p core-e2e --bin core-e2e-view -- --reports-dir <archive-path> --batch <batch_id> --case <case_id> --all
```

Flags include `--reports-dir` (batch root or single batch archive), `--list` (list all batches), `--batch` and `--case` (filter batch and case), `--streams` (print aggregated model text), `--timeline` (print full event timeline), and `--all` (enable both).

### 4.2 Terminal State Reconstruction and Metrics

When opening a batch, records are replayed from the beginning in order, deduplicated by `(batch_id, seq)`, to reconstruct each case's authoritative status (`Passed`, `Failed`, `Interrupted`, `Running`, `Unknown`), assertion counts, error diagnostics, and performance metrics. Text is aggregated by Run and Step (`ModelStreamReset` clears the previous attempt's text for that Step), while the timeline preserves raw received events. After CI archives the batch directory, `core-e2e-view` can read the exact same records directly.

The case performance section displays process resident memory (working set on Windows, RSS on Linux and macOS) before each Core boot and once ready, along with the delta.

Message latency is measured from when the test client dispatches `start_run`, recording elapsed times to the start reply, first non-empty text delta, and Run terminal state. Terminal replay matches these observations using `request_id` and the reply-assigned `run_id`, handling cases where the first text delta arrives before the start reply as well as Runs that terminate without emitting text. Terminal states may be finished, failed, or cancelled, and latency includes scenario approvals, mock waits, and retries.

Multi-session load tests summarize dispatched, completed, and failed Runs, per-round confirmed concurrency and resident memory, and P50 / P95 / P99 latency percentiles for completed Runs.

---

## 5. Error Attribution and Observability

| Condition | Handling Semantics |
| --- | --- |
| Queue full, write failure, or serialization failure | Propagated to the runner via out-of-band status to begin finalization. Runner includes the error in the case failure; uses stderr if writing the terminal event fails. Previously complete records remain readable |
| Partial trailing record at EOF | Reader reads up to the last complete line and skips the unclosed trailing line |
| Corrupted complete record | `ReportReader` returns an error containing the 1-based line number and 0-based byte offset |
| Terminal report read failure | Prints diagnostics to stderr; `core-e2e-run` preserves the test process's own exit code |

Event payloads accept only fields and summaries needed for diagnostics. Producers pass literal values of known credentials when creating case handles; before serializing to disk, the writer inspects nested summaries and replaces matches against credential literals, auth labels, or environment variable assignments with redacted placeholders. Raw HTTP headers, full model requests, and environment snapshots remain within their respective runtime boundaries. Viewer query or rendering errors affect only observation and never alter verdicts already determined by the runner.
