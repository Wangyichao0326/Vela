**English** | [中文](runner.zh.md)

# Test Runner Module Design

> This document accompanies the [Vela Core End-to-End Integration Testing Architecture](../architecture.md), defining the case contract, resource isolation, execution flow, and verdict determination. For the Core entry point, see [vela-core Design](../../foundation/core.md).

---

## 1. Module Role and Design Principles

The launcher manages the test process and batches, while the in-process test runner manages the per-case lifecycle. Each case uses an isolated workspace, SQLite database, model mock, and `VelaCore` instance. `vela-core` handles Core module assembly and shutdown, and the runner manages instances through its public API.

### Responsibility Boundaries

| Collaborator | Responsibility |
| --- | --- |
| Launcher | Spawns a test process, enforces batch hard timeout, reaps the process and batch temp directories, and writes the batch finish record |
| Scenario | Declares config overrides, model expectations, operation steps, and pass criteria |
| Runner | Creates resources, invokes Core, collects assertions, performs unified cleanup, and writes the case terminal event |
| [Test Client](./gateway-client.md) | Wraps `VelaClient`, correlates requests and replies, and waits on events by condition |
| [Model Mock](./model-mock.md) | Provides the local provider endpoint, executes model scripts, and returns match results |
| [Event Recording](./reporting.md) | Appends per-batch records for independent reading by the viewer |

### Core Design Guidelines

1. **Per-case resource isolation**: Cases exclusively own their Core and local resources; records in the same batch are distinguished by `case_id`. Single-case and concurrent runs share the same lifecycle.
2. **Verdicts from observable behavior**: Scenarios gather assertion evidence from client replies, events, session snapshots, file side effects, and model requests.
3. **Unified failure finalization**: Acquired resources are registered starting from setup. On failure, the original error and existing records are preserved before cleaning up in dependency order.

---

## 2. Internal Architecture and Execution Topology

```mermaid
flowchart LR
    Launcher["Launcher / Process Hard Timeout"] --> Runner["Test Runner"]
    Case["Case Declaration"] --> Runner
    Runner --> Resources["Case Resources (Workspace, Config, SQLite, Local Endpoint)"]
    Runner -->|"boot / open_client / shutdown"| Core["VelaCore"]
    Core -->|"VelaClient"| Client["Test Client"]
    Runner -->|"Execute & verify"| Scenario["Scenario Steps"]
    Scenario --> Client
    Scenario -->|"Await requests / inspect side effects"| Resources
    Runner -->|"Status, assertions & errors"| Reporting["Batch Event Recording"]
    Launcher -->|"Batch metadata & process outcomes"| Reporting
```

| State | Owner | Lifecycle |
| --- | --- | --- |
| `batch_id`, batch directory, hard deadline | Launcher | From before child process launch through process exit, leftover temp cleanup, and batch result writing |
| Log queue and `seq` | Test process | Single in-process writer thread independent of per-case Tokio runtimes; confirms record writes per case |
| Temp directory, local mock, `VelaCore`, test client | Single-case execution | Registered as each item is prepared; released item by item during teardown |
| Session/Run/approval IDs and event cursor | Current scenario | Obtained from the originating reply or event and passed explicitly to subsequent steps |
| Assertions, first failing error, additional errors | Single-case execution | Collected during execution and used after cleanup to produce the final verdict |

---

## 3. Case Contract and Test Configuration

| Scenario Declaration | Semantics Provided by Runner |
| --- | --- |
| Case ID and title | `case_id` is unique within the batch for event correlation and case filtering |
| Config overrides | Overrides only the profile, policy, timeout, or other fields under test on top of default test config |
| Model expectations | Registered before the first scenario action; executed against request and response scripts |
| Operation steps | Drives sessions via the test client, awaits model requests as needed, and inspects the temp workspace |
| Pass criteria | Compares expected terminal state, model requests, committed history, and required side effects; records actual outcome |

### 3.1 How Cases and Suites Are Defined

A **test case** is the smallest unit that runs and reports independently, with its own configuration, model expectations, scenario, assertions, and deadline. A **test suite** is a group of related cases and default settings for convenient execution, filtering, and reporting. Suites provide defaults that cases can selectively override. The runner creates an isolated Core, session, endpoint, and database for each case. Because Core is a single-instance-per-process runtime, the runner acquires an in-process lock before boot and releases it after Core shuts down. Single-case and sequential suite runs count lock waiting against the case budget, whereas bounded-concurrency suites time it separately.

Cases are defined in Rust integration tests using a small, strongly typed **Rust Case DSL** with builders for name, tags, config overrides, model response scripts, and timeouts, paired with Rust scenario functions for stateful operations. Case definitions specify *what* to check; scenario functions specify *how* to drive it. Model provider streams are defined as small response scripts since they are HTTP response data, while Approval IDs, Run IDs, assertions, and conditional branches remain controlled by runtime Rust values. [DSL Interfaces, Types, and Scenario Examples](./case-dsl.md)

We intentionally avoid inventing or interpreting a general-purpose YAML, JSON, or JavaScript test language. Scenarios must capture asynchronously generated IDs, inspect events before approving or cancelling, read workspace side effects, and dynamically choose next steps—capabilities that naturally rely on type information and Rust conditionals. A generic interpreter would add syntax, scoping, error-location, and debugging overhead; repetitive HTTP deltas and simple responses can still be built with Rust structs or fixtures.

### 3.2 Configuration and Expectation Inheritance

Test configuration is resolved with explicit precedence: repository-wide test defaults apply first, suite defaults override repository defaults, and case config applies last. The runner validates that the **effective configuration** has a required provider, model, and profile before generating local TOML for Core boot. Model expectations are registered per case in full. Reports record sanitized override fields and values. Approval cases pin `policy_mode = "interactive"` at the case layer, add `files` and `edit` to the effective profile's allowed tools, and use workspace-relative paths with `content` arguments. The effective policy must preserve the approval path rather than statically allowing or denying the call.

```mermaid
flowchart LR
    Repo["Repository Test Defaults"] --> Suite["Suite Default Config & Tags"]
    Suite --> Case["Case Config Overrides"]
    Case --> Validate["Validate Effective Config"]
    Validate --> Config["Case TOML + VelaOptions"]
    Case --> Expectations["Case Model Expectations"]
    Case --> Scenario["Case Rust Scenario Fn"]
    Expectations --> Runner["Isolated Case Execution"]
    Scenario --> Runner
    Config --> Runner
```

### 3.3 Directory Layout and Organization

`core/e2e/` is the `core-e2e` crate in the workspace. Test harness support code lives under `src/`, and black-box scenarios are registered in `tests/e2e.rs`.

`e2e.rs` mounts scenarios, suite concurrency audits, and batch support modules. Each scenario calls `run_case` and is marked `#[ignore]` to be run explicitly by the supervised launcher. One scenario test process corresponds to one `batch_id` and one writer thread shared by concurrent cases. libtest filters by test name, while `suite_id` and tags are used for report grouping and filtering. Concurrency audits run under normal `cargo test` using a separate temporary report directory.

Locally and in CI, `core-e2e-run` executes supervised batches. The launcher locates the `e2e` test binary from Cargo's JSON output. Internal builds use `target/core-e2e-build` so a running launcher on Windows does not collide with Cargo test builds. The launcher passes `--ignored` and caller filter arguments to libtest, defaulting to `--test-threads=1`. The batch directory and hard deadline are initialized after compilation succeeds. Output defaults to `target/core-e2e-runs/<batch_id>`, which CI can archive on both success and failure.

```sh
# Full run
cargo run -p core-e2e --bin core-e2e-run
# Exact single-case run
cargo run -p core-e2e --bin core-e2e-run -- --exact scenarios::conversation::history_is_preserved
# Direct Cargo filtered single-case run
cargo test -p core-e2e --test e2e scenarios::conversation::history_is_preserved -- --ignored --exact
# CI archive step (always runs; batch_id taken from launcher output)
tar -czf core-e2e-report.tar.gz -C target/core-e2e-runs "$batch_id"
```

When run directly via Cargo, the test process writes `events.jsonl` to `target/core-e2e-direct/<batch_id>`. Supervised batches pass `batch_id`, the report directory, and the batch temp root via environment variables. The launcher owns the temp root, and cases create their own temp directories underneath it. The hard timeout defaults to 300 seconds and can be overridden with `--batch-timeout-secs`; remaining arguments are forwarded to libtest. On timeout, the launcher terminates and reaps the direct test process, cleans up leftover temp directories, writes the batch result, and exits non-zero. CI job timeouts should exceed compilation + batch hard timeout + launcher finalization time.

#### Multi-Session Load Test on a Single Core

`scenarios::concurrency::multiple_sessions_run_concurrently` defaults to running 8 independent sessions on a single Core. Each round dispatches requests to the local model mock and holds streams open after the first text chunk. The test releases the gate only after receiving the first text chunk from every Run in that round, then verifies event attribution, outputs, and SQLite history for each Run. Configuration applies only to this case, scaling Core's active Run limit, mock provider concurrency, and Gateway/report queue capacities with the load.

Running the following PowerShell commands from the repository root executes a two-round, 8,192-session load test requiring 4,096 concurrent streaming sessions per round:

```powershell
$env:VELA_E2E_LOAD_CONCURRENCY = '4096'
$env:VELA_E2E_LOAD_SESSIONS = '8192'
$env:VELA_E2E_LOAD_TIMEOUT_SECS = '240'
cargo run -p core-e2e --bin core-e2e-run -- --batch-timeout-secs 300 --exact scenarios::concurrency::multiple_sessions_run_concurrently
```

`VELA_E2E_LOAD_CONCURRENCY` takes an integer of at least 2. `VELA_E2E_LOAD_SESSIONS` defaults to the concurrency level and can be set higher to run multiple rounds, each reaching up to the target concurrency. `VELA_E2E_LOAD_TIMEOUT_SECS` controls the case budget (defaulting to 30s for 8 or fewer sessions and 240s for larger loads). The batch hard timeout must also cover case teardown. The case exits non-zero if target concurrency, Run completion, or history verification fails, while preserving generated reports. [Report Metrics](./reporting.md#42-terminal-state-reconstruction-and-metrics)

### 3.4 Suite Scheduling and Concurrency Boundaries

`run_suite` executes cases sequentially in declaration order through terminal confirmation and collects each case's result. `CaseRunner::run_suite_concurrent` takes an explicit concurrency limit and Core-slot wait timeout. Summary results always follow declaration order, while JSONL records are ordered by batch `seq` assigned upon actual enqueueing. For programmatic entry points, the caller holds `BatchReporter` and calls `shutdown()` after all cases finish to confirm the batch file is drained.

The concurrency limit covers the full lifecycle of scheduled cases. Cases can concurrently start ephemeral-port mocks, prepare workspaces and configs, and clean up resources after Core shuts down. The Core slot is held from before boot until after shutdown, including intra-case restarts. Cases still in the suite scheduling queue have not started their timers. Once in the lifecycle, bounded-concurrency mode pauses the case budget only while waiting for the Core slot, which has its own timeout. After releasing the slot, the next case can boot Core while the previous case finishes reclaiming its mock and files.

```sh
# Run scenarios concurrently via libtest, with launcher managing reports and process hard timeout
cargo run -p core-e2e --bin core-e2e-run -- --test-threads=4
# Audit bounded-concurrency suite, SQLite WAL, and batch journal with 3 in-flight cases
cargo test -p core-e2e --test e2e suite_audit::bounded_suite_isolates_workspaces_sqlite_and_journal
```

### 3.5 Case Definition Validation

The case catalog validates uniqueness of `suite_id` and `case_id` within the test process. Before booting Core, the runner checks that IDs and titles are non-empty, tags follow naming conventions, the model script is non-empty (or `no_model_requests()` is declared), the endpoint and required provider config can be generated, and timeouts are greater than zero. Validation failures return a definition error with the config path or script entry index.

Model expectations match requests in order. Each expectation provides a name and path-scoped matchers; unconstrained dynamic fields are allowed to vary so snapshots do not become brittle. Each `case_id`, case timeout, effective config overrides, model script entry index, scenario step name, and failing matcher are recorded in the event log so replay can pinpoint the exact declaration.

The runner binds `127.0.0.1:0` first to obtain the model endpoint, then generates the case TOML. Test scenarios use a provider with `default_protocol = "chat_completions"` and `base_url` pointing to `http://127.0.0.1:<port>/v1`. Test config specifies the provider, model, and default profile, while `vela-model` constructs the actual request path. [Config Example in Core Lifecycle Tests](../../../crates/vela-core/tests/core_lifecycle_tests.rs)

The runner explicitly sets `working_directory`, `user_config_path`, and `session_db_path` via `VelaOptions` and selects `SessionBackend::Sqlite`. Config lookups default to a case-exclusive `MapEnv`. Session and Tool share the case's workspace, and the database and config files live inside the case's temp directory. Event logs are stored in the separate batch directory so they remain inspectable after case cleanup. [VelaOptions](../../../crates/vela-core/src/config/mod.rs)

---

## 4. Case Lifecycle and Result Finalization

### 4.1 Setup and Execution

1. `run_case(&batch, &suite, case_id)` validates the declaration and submits `case_started`. After starting the local endpoint and registering model scripts, the runner generates and validates exclusive `core.toml` and `providers.toml`, then calls `VelaCore::boot(options)` on a blocking task. Setup errors enter unified cleanup as well. `CaseRunner` can be configured with a batch temp root and cleanup budget.
2. Calls `VelaCore::open_client()`, starts the frame-receive loop, and executes the scenario. The runner catches unwindable panics at async boundaries of the scenario and its assertions, records the phase, step, and panic info, and runs cleanup using resources still held by the runner. Process-level aborts are handled by the launcher.
3. Case `timeout` covers setup, scenario, and verification, starting upon entering `run_case`. Waits use the earlier of the step deadline and remaining case time. Synchronous `boot` and `shutdown` run on blocking tasks whose handles are retained by the runner. On timeout, execution transitions to cleanup and continues awaiting already-started tasks within the cleanup budget. If a late `boot` succeeds, its returned Core must still be shut down explicitly.

Calls already started in `spawn_blocking` continue running. Bus still calls `join()` on module threads after the shutdown grace period expires. Case completion has an independent cleanup budget, while the process-level hard deadline is enforced externally by the launcher. [Boot Readiness Wait](../../../crates/vela-bus/src/runtime.rs#L244) · [Shutdown Thread Join](../../../crates/vela-bus/src/runtime.rs#L392)

### 4.2 Verification and Verdict

| Scenario | Pass Criteria |
| --- | --- |
| Two-turn streaming conversation | Both turns receive expected text and success terminal state; turn 2 model request includes turn 1 history. `load_session` verifies `UserMessage`, `Complete` Step, and text by `run_id`. Old Core shuts down, a new Core boots on the same SQLite path, and the same reload assertions pass on the same session |
| Tool approval & round-trip | Target Run emits matching `ApprovalRequired`; target file does not exist before approval. After `AllowOnce`, file content matches expectations and subsequent inference carries matching `tool_call_id` and success text. Session history contains a `Complete` tool Step for the same Run with matching call ID and `ToolOutcome::Success` |
| Streaming cancel & recovery | First text delta triggers cancel; scenario awaits ack, `RunCancelled` for target Run, and peer close observed by mock on the first HTTP response stream. Recovery turn starts after these signals arrive. History reload by Run confirms cancelled turn kept user input without a partial assistant Step, recovery turn has complete input and assistant Step, and total model requests match the script |
| File reading & range slicing | Verifies `files` batch reads, multi-line range slicing, and `WorkingState.active_files` tracking |
| Disconnect retry & server error | Verifies reconnect recovery after `ModelStreamReset` on stream disconnect, and `RunFailed` convergence on HTTP error status codes |
| Multi-session concurrency isolation | Verifies complete isolation of workspaces, event streams, and results across concurrent sessions in the same process |

All scenarios must verify that every model script entry was consumed and that the mock recorded no extra requests, field diffs, or script execution errors. A Run terminal state only proves that the Run converged; the runner must still complete scenario assertions and cleanup before determining the case verdict.

### 4.3 Shutdown and Cleanup Order

The cleanup budget starts upon leaving setup, execution, or verification (default 15 seconds). Waiting on blocking tasks, releasing resources, and submitting the case terminal event share this budget. Write confirmation after terminal submission is bounded by the process hard deadline. When Scenario A restarts Core during verification, it closes the client, checks the old Core's shutdown report, and boots a new Core within the case deadline reusing the config, database, and mock. Final cleanup operates on all registered resources.

1. Conclude scenario operations and event waits, then call `TestClient::close`. The connection task calls `VelaClient::close` and exits; the runner awaits task completion.
2. Reap any expired boot task and shut down its returned Core, or call `VelaCore::shutdown` on the active Core, checking `ShutdownReport.timed_out`. The local provider remains available during this window.
3. Stop the mock, join HTTP connections and script tasks, aggregate any extra requests recorded during shutdown, then explicitly clean up temp directories and check cleanup results.
4. Wait for the case's report producers to finish, then append the final `Passed` or `Failed` event and await write confirmation. If the main body already failed, preserve the original cause and attach any shutdown, cleanup, or report errors. If main assertions passed but cleanup or reporting failed, the final verdict is `Failed`.

When the cleanup budget is exhausted, the known root cause and timed-out phase are written to the log and stderr on a best-effort basis. If active tasks may still access dependent resources, the runner retains the cleanup tasks and resource handles and keeps awaiting reclamation, leaving `case_finished` unwritten and relying on the launcher's process hard deadline. After reaping the process, the launcher deletes leftover temp directories. Based on the batch finish record, the viewer marks cases missing `case_finished` as `Interrupted` while preserving existing diagnostics.

---

## 5. Error Attribution and Observability

| Error | Recorded Details |
| --- | --- |
| Config, endpoint, or Core boot failure | Case phase, failing operation, and original error |
| Client call failure or wait timeout | Operation, request or Run ID, wait condition, and original error |
| Assertion or model expectation failure | Assertion name, expected vs. actual, and associated request or file path |
| Shutdown or resource cleanup failure | Timed-out module or failing resource, and relationship to the original error |
| Batch record write failure | Returns the write error to the runner entry point and reclaims case resources normally |
