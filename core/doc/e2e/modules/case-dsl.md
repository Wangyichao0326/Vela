**English** | [中文](case-dsl.zh.md)

# Test Suite and Case DSL Design

> This document defines how `core-e2e` test suites, test cases, model interaction scripts, and Rust scenarios are declared. It accompanies the [End-to-End Integration Testing Architecture](../architecture.md) and [Test Runner Module Design](./runner.md). Rust code blocks in this document are compiled with `cargo test -p core-e2e --doc`. For runnable examples, see [Runner Self-Test](../../../e2e/src/harness/runner/tests/lifecycle.rs).

---

## 1. Goals and Design Trade-offs

The goal of the DSL is to let new test cases declare their test objective, model responses, scenario actions, and acceptance criteria in one place. Test authors can see at a glance what the model receives, what the case does, and what constitutes a pass. The test runner handles instance isolation, Core boot/shutdown, timeout management, final verification, and event recording.

Case metadata and model provider response scripts are described using a **strongly typed Rust DSL**, while scenarios that require runtime state are implemented as async Rust functions. The DSL uses plain structs, builder methods, and closure-based matchers rather than implementing a standalone parser or interpreter. Model output data can be organized declaratively, while branching, approval IDs, cancellation timing, assertions, and workspace checks are expressed in Rust code.

A case consists of three kinds of inputs:

1. **Test specification**: ID, title, tags, timeout, and configuration overrides.
2. **Model script**: expected request conditions and the text, tool calls, HTTP errors, or controlled streams to return for this case.
3. **Scenario**: driving the real Core via `ScenarioContext`, awaiting events and requests, and inspecting persisted history and workspace state.

The runner executes and isolates each case independently. A suite can provide inheritable default config, timeout, and tags, but cannot share Core instances, databases, HTTP mocks, request queues, or scenario runtime state.

---

## 2. User-Facing Entry Points and Case Definitions

### 2.1 Suite Definition

A suite is a catalog of cases with a stable ID used for maintaining defaults and grouping reports. Test modules declare suites using Rust functions. A test process validates suite and case IDs against a read-only case catalog, while libtest handles execution filtering.

```rust
# use std::time::Duration;
# use core_e2e::{SuiteDefaults, Tag, TestCase, TestConfig, TestSuite};
# fn history_is_preserved_case() -> TestCase {
#     TestCase::new("conversation.history-is-preserved", "Conversation history reload")
# }
fn conversation_suite() -> TestSuite {
    TestSuite::new("conversation")
        .defaults(SuiteDefaults {
            timeout: Duration::from_secs(30),
            config: TestConfig::default(),
            tags: vec![Tag::new("core-e2e")],
        })
        .case(history_is_preserved_case())
}
```

Suite default configuration applies to its member cases. Each selected test entry invokes the runner separately, which creates the per-case context and external resources.

### 2.2 Case Definition

```rust
# use std::time::Duration;
# use core_e2e::{MessageMatcher, ModelExchange, ModelResponse, RequestMatcher};
# use core_e2e::{TestCase, TestConfigOverride};
# mod scenario {
#     use core_e2e::{ScenarioContext, ScenarioFuture};
#     pub fn history_is_preserved<'a>(_: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
#         Box::pin(async { Ok(()) })
#     }
# }
fn history_is_preserved_case() -> TestCase {
    TestCase::new(
        "conversation.history-is-preserved",
        "Subsequent turns include previously committed conversation history",
    )
    .tags(["conversation", "history", "streaming"])
    .config(TestConfigOverride::profile("assistant"))
    .model_script([
        ModelExchange::new("first-answer", ModelResponse::text_sse(["hello", " there"]))
            .request(RequestMatcher::user_text("hello")),
        ModelExchange::new("second-answer", ModelResponse::text_sse(["history received"]))
            .request(RequestMatcher::messages_include_all([
                MessageMatcher::user_text("hello"),
                MessageMatcher::assistant_text("hello there"),
                MessageMatcher::user_text("continue"),
            ])),
    ])
    .timeout(Duration::from_secs(20))
    .scenario(scenario::history_is_preserved)
}
```

The ID passed to `TestCase::new` must be unique across all discovered cases and is used for event recording and report filtering. The title is displayed in test reports. Tags allow filtering in reports by capability, module, and test type. Config overrides express only the fields this case actually needs to change.

The DSL builder returns a complete `TestCase` value; no implicit global mutations occur after a case is built. Rust types constrain model response types and request matcher types, so missing model steps, invalid response structures, or mismatched scenario signatures fail explicitly at compile time or during case validation.

---

## 3. DSL Data Model and Configuration Resolution

### 3.1 Conceptual Types

| Type | Required Fields or Capabilities | Responsibility |
| --- | --- | --- |
| `TestSuite` | `suite_id`, `defaults`, `Vec<TestCase>` | Provides catalog and defaults; preserves case discovery order |
| `SuiteDefaults` | Default test config, default timeout, default tags | Supplies default settings for member cases |
| `TestCase` | `case_id`, `title`, override config, tags, model script, timeout, `ScenarioFn` | Describes an independently runnable and reportable test |
| `TestConfig` | Startup parameters expressible by Core config TOML and `VelaOptions` | Generates isolated user config and Core options |
| `TestConfigOverride` | Explicit partial changes to TOML paths and values | Overrides specific suite or repository default fields |
| `ModelExchange` | `step_id`, `RequestMatcher`, `ModelResponse` | Describes a single expected HTTP request and provider response |
| `ScenarioFn` | Function pointer taking `&mut ScenarioContext` and returning `ScenarioFuture<'_>` | Drives Core, runs assertions, and returns structured scenario errors |
| `ScenarioContext` | Current case's client, mock controller, workspace assertions, and deadline | Provides typed scenario operations and wait methods |
| `RunObservation` | `run_id` and the event cursor recorded before sending `RunStart` | Locates events arriving before the reply and scopes subsequent waits to that Run |

These types declare cases and suites via the builder pattern, maintaining uniform declaration syntax and lifetime safety.

### 3.2 Configuration Precedence

When constructing the effective test configuration, layers are applied in the following order:

| Priority | Source | Description |
| --- | --- | --- |
| Lowest | Repository test defaults | Local HTTP provider, default model, assistant profile, and isolated test storage settings |
| Middle | `SuiteDefaults.config` | Shared provider, policy, or profile defaults for a test topic |
| Highest | `TestCase.config` | Local differences specific to this case's verification target |

Merging operates at the granularity of TOML field paths; unoverridden fields retain lower-priority values. `TestConfig::with_overrides` builds the suite layer, and `TestConfigOverride::from_toml` parses local overrides. Reports record the loggable fields and effective values of each layer while keeping runtime credentials inside the case config boundary. Core config files are written by the runner into the case's dedicated directory, and workspace/database paths are passed via `VelaOptions`.

`timeout` and `tags` follow distinct merge rules:

- Case `timeout` overrides suite default `timeout`, falling back to the repository default when omitted. It covers setup, scenario execution, and verification; the cleanup budget and process hard deadline are managed separately by the runner and launcher.
- Tag sets are merged and deduplicated by name; a case can add tags but cannot remove base tags inherited from higher layers.
- The provider service URL in the config is generated from the case's local ephemeral port and is never manually reused from suite or case fixtures.

---

## 4. Model Request Matching and Response Scripts

### 4.1 `ModelExchange`

Each `ModelExchange` consists of a diagnostic ID, a request matching condition, a provider response, and a per-step response timeout. Once a request matches, the script entry is consumed and the response runs. Match failures, unconsumed expectations, and extra requests are reported as test failures by the runner during finalization. Message matchers match by `role` and content, allowing Core to include system prompts or other messages unrelated to the assertion.

| Matcher | Verification Scope | Use Case |
| --- | --- | --- |
| `RequestMatcher::user_text(text)` | Request contains the specified user content | Single-turn replies and basic error behavior |
| `RequestMatcher::messages_include_all(items)` | Conversation contains the specified history messages in order | Multi-turn history continuity |
| `RequestMatcher::tool_result(call_id, text)` | Messages contain a tool result matching `tool_call_id` and expected text | Tool approval and execution round-trip |
| `RequestMatcher::tool_available(name)` | Tool list includes the specified tool name | Tool-calling readiness check |
| `RequestMatcher::json(name, predicate)` | Invokes a Rust closure to match custom request JSON | Specialized assertions not covered by built-in matchers |

Matchers evaluate HTTP requests and record diagnostics containing `step_id`, JSON path, and visible expected vs. actual values. Authorization headers are not automatically logged. Volatile fields such as provider ordering, unasserted temperature parameters, and non-essential token counts are not pinned by default.

`json(name, predicate)` uses a named Rust closure to inspect `serde_json::Value`. On mismatch, it returns a `FieldDifference` with the JSON path, expected value, and actual value summary.

### 4.2 `ModelResponse`

| Variant | Scenario Helper | Generated Outcome |
| --- | --- | --- |
| `TextSse { chunks, finish_reason }` | `text_sse(chunks)` | Emits assertable text deltas in order followed by a normal finish frame |
| `ToolCallsSse { calls }` | `tool_calls(calls)` | Emits SSE tool calls with tool name, arguments, and stable `tool_call_id` |
| `HttpError { status, body, headers }` | `http_error(status, body)` | Returns an explicit HTTP failure response |
| `Disconnect { after_chunks }` | `disconnect_after(n)` | Writes the specified number of deltas then closes the connection to test retries and stream resets |
| `PausedStream { initial_chunks, gate_id }` | `pause_after(chunks, gate_id)` | Writes a prefix then holds the HTTP stream open, separately recording endings from peer close, gate release, or mock shutdown |

Text SSE fixture generators guarantee valid frame boundaries and end-of-stream events. Tool-call fixtures guarantee that fragments concatenate into valid JSON arguments. When testing malformed responses, use explicitly named raw-response or incomplete-frame builders, with matchers and test names describing the expected real Core behavior.

All responses are case-exclusive. Suites may extract reusable pure data factories such as `assistant_text(...)`, but must not hold mutable script cursors or request-count state.

---

## 5. Scenario Functions and Runtime Context

### 5.1 `ScenarioFn`

A scenario is an async Rust function returning a structured result:

```rust
# use std::{future::Future, pin::Pin};
# use core_e2e::{ScenarioContext, ScenarioError};
type ScenarioFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(), ScenarioError>> + Send + 'a>>;

type ScenarioFn =
    for<'a, 'case> fn(&'a mut ScenarioContext<'case>) -> ScenarioFuture<'a>;
```

Each scenario is registered as an adapter function returning `ScenarioFuture<'_>`, wrapping the actual `async fn` with `Box::pin`. Step names are passed to wait and assertion APIs for timeout error reporting and report navigation.

### 5.2 `ScenarioContext`

| Category | Method | Return Value or Behavior |
| --- | --- | --- |
| Session | `create_session(step_id, title)` | Awaits creation reply and returns strongly typed `SessionId` |
| Run | `send_message(step_id, session_id, text)` | Awaits Run start reply and returns `RunObservation` |
| Event | `wait_for_event(step_id, cursor, &filter)` | Awaits a matching event from the case cursor and returns the event with an updated cursor |
| Text | `collect_run_output(step_id, &RunObservation)` | Collects target Run text from the pre-send cursor, handling `ModelStreamReset` per Core Step, and returns text plus terminal state on `RunFinished`, `RunFailed`, or `RunCancelled` |
| Approval | `approve(step_id, approval_id, decision)` | Awaits approval reply while leaving tool execution events and Run outcome for subsequent assertions |
| Cancellation | `cancel_run(step_id, run_id)` | Sends cancellation and awaits independently assertable ack reply and terminal event |
| Session History | `load_session(step_id, session_id)` | Returns committed history, active Run, and pending approvals |
| Persistence | `reopen_core(step_id)` | Closes current client and Core, reboots Core on the same SQLite path, and opens a new client |
| Model Observation | `wait_for_model_call(step_id, exchange_id)` | Awaits successful request match and returns request summary and match diagnostics |
| Model Stream Close | `wait_for_model_peer_close(step_id, exchange_id)` | Awaits peer close on the specified model request's HTTP response stream and returns the stream status record |
| Workspace | `expect_file(step_id, path, content)` / `expect_file_absent(step_id, path)` | Verifies side effects relative to the isolated workspace |
| Assertion | `assert_that(step_id, name, actual, expected)` | Emits a structured assertion event and returns `ScenarioError` on failure |
| Step Deadline | `set_step_timeout` / `deadline_with` | Bounds the current wait, always capped by the remaining case deadline |
| Cursor & Concurrency | `cursor` / `record_concurrency_sample` | Reads current cursor; writes a concurrency sample to the batch report |
| Gates & Flush | `release_model_gate` / `flush_report` / `working_directory` | Releases a model stream gate, flushes the case report, and queries the isolated workspace path |

In the underlying Rust API, client methods return a request ID and deliver results via `recv`. `ScenarioContext` wraps this correlation into async helpers returning domain IDs, with unified timeout enforcement and structured error conversion. `ctx.client(step_id)` exposes `*_with` methods accepting an explicit request ID, and `ctx.step(step_id)` returns the absolute deadline for that step.

Methods operate exclusively on the current case's resources. Scenarios explicitly store and pass session, Run, and approval IDs. `collect_run_output` returns both text and terminal state in one call. For ordering assertions, subsequent event waits can continue scanning from the matched cursor. After a Core restart, waiting resumes on the new connection's cursor while old Run IDs remain valid for verifying persisted history.

### 5.3 Readable Scenario Example

```rust
# mod scenario {
# use core_e2e::{ExpectedTurn, ScenarioContext, ScenarioError, ScenarioFuture};
pub(super) fn history_is_preserved<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(history_is_preserved_impl(ctx))
}

async fn history_is_preserved_impl(ctx: &mut ScenarioContext<'_>) -> Result<(), ScenarioError> {
    let session = ctx.create_session("create-session", "history").await?;

    let first = ctx
        .send_message("first-run", &session, "hello")
        .await?;
    let first_output = ctx.collect_run_output("first-answer", &first).await?;
    ctx.assert_finished_text("first-answer", &first_output, "hello there")?;

    let second = ctx
        .send_message("second-run", &session, "continue")
        .await?;
    let second_output = ctx.collect_run_output("second-answer", &second).await?;
    ctx.assert_finished_text("second-answer", &second_output, "history received")?;

    let turns = [
        ExpectedTurn::complete(&first.run_id, "hello", "hello there"),
        ExpectedTurn::complete(&second.run_id, "continue", "history received"),
    ];
    let history = ctx.load_session("check-history", &session).await?;
    ctx.assert_committed_turns("check-history", &history, &turns)?;

    ctx.reopen_core("reopen-sqlite").await?;
    let history = ctx.load_session("reload-history", &session).await?;
    ctx.assert_committed_turns("reload-history", &history, &turns)
}
# }
```

`assert_finished_text` checks both `RunFinished` and text. `assert_committed_turns` looks up `HistoryItem::UserMessage` and `HistoryItem::Step` by `run_id`, verifying ordering, role, text, and `StepStatus::Complete`. The same assertions apply to both the live snapshot and the post-restart snapshot. Tool cases additionally verify persisted tool calls and success outcomes.

---

## 6. Test Discovery, Execution, and Report Correlation

### 6.1 Rust Integration Test Entry Point

The single integration test target `e2e` organizes Rust modules by capability. Each `#[tokio::test]` runs one selected case. Cases are marked `#[ignore]` and executed explicitly via `--ignored` by the supervised launcher. The test process initializes the case catalog and batch writer once. [Run and Archive Commands](./runner.md#33-directory-layout-and-organization)

```rust
# use core_e2e::{BatchReporter, CaseRunError, TestSuite, run_case, validate_catalog};
# fn conversation_suite() -> TestSuite { TestSuite::new("conversation") }
async fn run_history(batch: &BatchReporter) -> Result<(), CaseRunError> {
    let suite = conversation_suite();
    validate_catalog(std::slice::from_ref(&suite))?;
    run_case(batch, &suite, "conversation.history-is-preserved").await
}
```

libtest filters using the full test name `scenarios::conversation::history_is_preserved`, while `case_id` is used by the runner, viewer, and JSONL report. Test runs output the specific `case_id`, failed assertions, and batch ID.

### 6.2 Suite Batch Execution

Programmatic `run_suite` executes cases sequentially in declaration order through the four-phase lifecycle and returns `SuiteResult.cases` in the same order. Single-case definition or execution errors are preserved on their respective items while subsequent cases continue running. `passed()` and `failed()` summarize outcomes. If a suite or case ID is invalid or duplicated, the call returns a definition error before starting any case.

```rust
# use std::{num::NonZeroUsize, time::Duration};
# use core_e2e::{BatchReporter, CaseDefinitionError, CaseRunner, SuiteResult, TestSuite, run_suite};
async fn sequential(batch: &BatchReporter, suite: &TestSuite)
    -> Result<SuiteResult, CaseDefinitionError>
{
    run_suite(batch, suite).await
}

async fn bounded(batch: &BatchReporter, suite: &TestSuite)
    -> Result<SuiteResult, CaseDefinitionError>
{
    let max_in_flight = NonZeroUsize::MIN.saturating_add(2);
    CaseRunner::new(batch)
        .run_suite_concurrent(suite, max_in_flight, Duration::from_secs(30))
        .await
}
```

Bounded concurrency allows workspace and mock preparation, resource cleanup, and report writing to overlap. Only one Core runs per process at a time; each case holds the Core slot exclusively until Core shuts down. The concurrent entry times slot waiting separately and resumes using the remaining case budget once entering the Core phase. Each case still uses its own database and model script and submits events to the same batch writer. When running via libtest filters, `--test-threads=1` reproduces sequential execution. [Concurrency Boundaries and Verification Commands](./runner.md#34-suite-scheduling-and-concurrency-boundaries)

---

## 7. Static Validation, Runtime Errors, and Failure Attribution

The runner validates definition completeness before calling `VelaCore::boot`:

| Check | Diagnostics on Failure |
| --- | --- |
| Suite and case IDs are non-empty and unique within discovery scope | Suite ID, duplicate case ID, and owning test module |
| Title is non-empty; tags follow lowercase kebab-case (`"core-e2e"` is attached automatically by default) | Case ID and invalid field |
| Timeouts are greater than zero (runtime per-step waits are capped by remaining case time) | Step ID and configured duration |
| Every model expectation has a stable step ID, complete matcher, and response script | Case ID, model step ID, and missing field |
| Config produces a unique local provider and default profile | TOML config path and field |
| At least one model response expectation exists, or `no_model_requests()` is declared | Case ID and model expectation list |

Errors are distinguished using `CaseDefinitionError`, `ScenarioError`, and `CaseExecutionError`. Definition errors occur before Core boots; scenario errors carry the named step and assertion context; execution errors carry the lifecycle phase, original error, and any additional errors from cleanup. Reports correlate records by `batch_id`, `suite_id`, `case_id`, `step_id`, `request_id`, and `run_id`.

Every scenario wait uses the case deadline and may additionally specify a shorter step timeout. When the test body fails, the runner shuts down Core within a separate cleanup budget, checks for extra received requests, and flushes recorded events. Cancellation cases observe peer close before teardown, and mock-initiated closings are recorded separately.
