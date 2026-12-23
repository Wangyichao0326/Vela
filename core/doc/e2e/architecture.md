**English** | [中文](architecture.zh.md)

# Vela Core End-to-End Integration Testing Architecture

> This document defines the test boundaries, module responsibilities, core workflows, and system invariants for end-to-end integration testing (`core-e2e`). The current directory contains the design documents. [Vela Core Overall Architecture](../../doc/architecture.md) · [Repository Dependencies and Testing Conventions](../../../doc/coding_standards.md#21-workspace-dependency-boundaries-and-file-size)

---

## 1. Goals and Design Principles

`core-e2e` runs as a standalone test crate. A launcher supervises a Cargo integration test process, with each test process corresponding to one report batch. Test cases boot a real Core via `VelaCore::boot` and obtain an in-process `VelaClient` via `VelaCore::open_client`. Test scenarios cover multi-turn streaming conversations, tool approval and execution, file reading and range slicing, streaming disconnect retries, server error convergence, streaming cancellation and recovery, post-restart SQLite history reload, and multi-session concurrency isolation. [Entry Points and Batches](./modules/runner.md#33-directory-layout-and-organization)

The design follows four principles:

1. **Run the real Core, mock only external model providers**: `vela-core` assembles the real modules. Tests use a local HTTP server to mock external LLM providers, while the real `vela-model` handles request encoding, SSE stream parsing, retries, and cancellation.
2. **Per-case resource isolation**: Each test case exclusively owns a temporary workspace, SQLite database, local model HTTP endpoint, and a `VelaCore` instance for its lifetime. Cores in the same process use an exclusive slot, while local resource setup and teardown across cases can overlap.
3. **Event-driven progression and bounded waiting**: Scenarios advance based on strongly typed replies, events, and model HTTP observations, governed by a case deadline and a separate cleanup budget. The launcher enforces a hard timeout on the entire test process.
4. **Case verdicts and read-only observation**: The runner determines `Passed` or `Failed` from Run terminal states, model expectations, history, and side effects. The viewer marks started cases missing a terminal state as `Interrupted` based on the batch completion record and provides read-only inspection.

---

## 2. Overall Topology and Module Breakdown

The system is divided into three layers: **Test Harness and Mock Boundary**, **Real Vela Core Under Test**, and **Event Recording and Read-Only Viewer**. The runner, client, and mock submit progress events to the same in-process batch queue. The launcher records process-level outcomes separately.

```mermaid
flowchart TB
    subgraph TestHarness["Test Harness Driver Layer"]
        Launcher["Launcher (Batch & Process Supervision)"]
        Scenario["Scenario Script (Scenario)"]
        Runner["Test Runner (Runner)"]
        Client["Test Client (wraps VelaClient)"]
    end

    subgraph RealCore["Real Vela Core Under Test (Isolated Instance per Case)"]
        Entry["vela-core Public Entry (VelaCore)"]
        GW["Gateway"]
        Bus["Bus (Dual-Channel Routing Backbone)"]
        Passive["Passive Layer: Config · Session (SQLite)"]
        Active["Active Layer: Tool · Model · Policy · Context · Orchestrator"]

        Entry <-->|"In-process connection"| GW
        GW <-->|"Cmd / Reply / Evt"| Bus
        Bus <--> Passive
        Bus <--> Active
    end

    subgraph ExternalBoundary["External Mock & Observation Layer"]
        Mock["Model Mock (Local HTTP / SSE)"]
        Report["Event Recording (Append-only Batch Store)"]
        Viewer["Read-Only Terminal Viewer (core-e2e-view CLI)"]
    end

    Scenario -->|"Declares config overrides / model expectations / steps & assertions"| Runner
    Launcher -->|"Launches & supervises e2e test process"| Runner
    Runner -->|"boot / open_client / shutdown"| Entry
    Runner -->|"Registers expectations & verifies unmatched/extra requests"| Mock
    Scenario -->|"Drives operations & waits for events by condition"| Client
    Client <-->|"VelaClient calls / VelaInbound"| Entry
    Active <-->|"POST /v1/chat/completions (HTTP & SSE)"| Mock

    Runner -.->|"Case status · assertions · errors"| Report
    Client -.->|"Outbound requests · inbound replies & events"| Report
    Mock -.->|"Request summaries · match results · SSE/diffs"| Report
    Launcher -.->|"Batch start & finish metadata"| Report
    Report -.->|"Terminal summary / offline replay"| Viewer
```

### Module Responsibilities

| Module | Core Responsibilities | Exclusive State | Detailed Design |
| --- | --- | --- | --- |
| **Test Runner** | Allocates isolated resources, boots/shuts down Core via `VelaCore`, drives Rust test case DSL scenarios, finalizes timeouts, assertions, cleanup, and terminal verdicts | Case lifecycle, temp directory/DB handles, and test verdict | [Test Suites and Case Definition](./modules/case-dsl.md) · [Test Runner](./modules/runner.md) |
| **Test Client** | Wraps `VelaClient`, sends strongly typed requests, correlates replies by `request_id`, buffers events, and wakes waiters on condition | In-flight request map, received event stream, and observation cursor | [Test Client](./modules/gateway-client.md) |
| **Model Mock** | Starts a local HTTP server, matches request JSON against case script order/rules, emits controlled SSE or error responses, and records diffs | Case model expectation queue, received request ledger, and diff reports | [Model Mock](./modules/model-mock.md) |
| **Event Recording & Viewer** | Appends complete runtime events; terminal-only viewer and launcher summary display test results and performance metrics | Batch directory, sequence-numbered stream, and read-only terminal view | [Event Recording & Viewer](./modules/reporting.md) |

---

## 3. Core Workflows and Flowcharts

### 3.1 Single-Case Full Lifecycle (Setup → Execute → Verify → Teardown)

A normal case transitions through four phases: setup, execution, verification, and teardown. Failures, deadlines, or unwindable panics during setup, execution, and verification all go through unified cleanup. When the process hard deadline is exceeded, the launcher reaps the test process and publishes the batch finish record.

```mermaid
flowchart TD
    Start(["Start single case"]) --> SetupCase

    subgraph Setup["Phase 1: Resource Setup & Core Boot"]
        SetupCase["Submit case_started (status: Running)"] --> AllocRes["Allocate TempDir workspace / SQLite path / random-port mock"]
        AllocRes --> LoadCfg["Prepare VelaOptions & test config (Provider base_url -> local mock)"]
        LoadCfg --> RegMock["Register expected requests & response scripts for this case"]
        RegMock --> BootCore["Call VelaCore::boot to start Core"]
        BootCore --> OpenClient["Call VelaCore::open_client to obtain VelaClient"]
    end

    OpenClient --> ExecLoop
    Setup -.->|"Setup failed or expired"| FailFast

    subgraph Execute["Phase 2: Scenario Execution & Event Coordination"]
        ExecLoop["Scenario creates session, sends messages, approves, or cancels via VelaClient"] --> WaitCond{"Wait for reply / event / terminal state\n(with timeout)"}
        WaitCond -->|"Condition met, scenario continues"| ExecLoop
        WaitCond -->|"Run terminal state received & interactions done"| EnterVerify["Enter post-terminal verification"]
        WaitCond -->|"Timeout / error reply / connection closed"| FailFast["Record original error & failure context"]
    end

    subgraph Verify["Phase 3: Side Effects, History & Model Verification"]
        EnterVerify --> CheckSide["Verify workspace file side effects & tool results"]
        CheckSide --> CheckHistory["Reload committed history / active Run / pending approvals; Scenario A reloads after restart"]
        CheckHistory --> CheckMock["Initial check of model requests & script outcomes"]
        CheckSide -.->|"Check failed"| FailFast
        CheckHistory -.->|"Check failed"| FailFast
        CheckMock -.->|"Expectation mismatch or missing"| FailFast
    end

    CheckMock -->|"All passed"| MarkPass["Stage verdict: Passed"]
    FailFast --> MarkFail["Stage verdict: Failed (preserve original reason)"]

    MarkPass --> CloseClient
    MarkFail --> CloseClient

    subgraph Teardown["Phase 4: Core Shutdown & Resource Cleanup"]
        CloseClient["Call VelaClient::close"] --> ShutdownCore["Call VelaCore::shutdown & check ShutdownReport"]
        ShutdownCore --> CleanRes["Stop mock & finalize request check, clean temp workspace & SQLite"]
        CleanRes --> CheckCleanErr{"Cleanup/shutdown error?"}
        CheckCleanErr -->|"No"| WriteFinal["Write assertion summary & case terminal event"]
        CheckCleanErr -->|"Yes"| MergeErr["Mark Failed & preserve original failure + cleanup diagnostics"]
        MergeErr --> WriteFinal
    end

    WriteFinal --> End(["Case finished"])
    Teardown -.->|"Resources still held, process hard timeout triggered"| Interrupted["Launcher reaps process; viewer shows Interrupted"]
```

The runner passes the case's workspace, test config, and SQLite path via `VelaOptions`. `vela-core` handles module assembly, boot-failure rollback, and two-phase shutdown. The runner inspects `ShutdownReport` and cleans up dependent resources after shutdown. Synchronous boot/shutdown may still be waiting on underlying threads, so the launcher owns the process hard deadline and cleanup of remaining temporary directories. [Boot, Shutdown, and Cleanup Budget](./modules/runner.md#4-case-lifecycle-and-result-finalization) · [VelaCore Lifecycle API](../../crates/vela-core/src/runtime/mod.rs)

---

### 3.2 Event Coordination Between Test Client and Model Mock

In `core-e2e`, events received by `VelaClient` occur concurrently with model HTTP requests. The client buffers events first, and the scenario matches them after obtaining the `run_id` from the reply:

```mermaid
flowchart LR
    StepAction["Scenario initiates action\n(records current event cursor)"] -->|"Calls VelaClient method"| Client["Test Client"]
    Client -->|"Correlates reply by request_id"| ReplyWait["Wait for ack reply (e.g. run_id)"]

    CoreEvents["VelaClient::recv continuously receives VelaInbound::Event"] -->|"Appends to event buffer first"| EventBuf["Ordered per-connection event sequence"]
    CoreEvents -.->|"Non-blocking submit"| Reporting["Batch recording queue"]
    ReplyWait -->|"Obtains run_id"| MatchEvents["Scan EventBuf from cursor\nmatch by run_id + event kind"]
    EventBuf --> MatchEvents

    MatchEvents -->|"Target event matched before timeout"| NextStep["Wake scenario to advance\n(update cursor / submit approval / cancel)"]
    MatchEvents -->|"Timeout or error/channel closed"| ErrOut["Return timeout/error with wait condition to Runner"]
```

- **Record first, match later**: Even if `RunStarted` or the first `ModelTextDelta` arrives before the `send_message` reply, the scenario can still find the buffered events starting from its initial cursor once it receives `run_id`.
- **Cursor advancement**: For multi-turn scenarios or when waiting for "new events after an action", the client uses the observation position captured before the action as the new cursor starting point, avoiding false matches against events from earlier turns.

---

### 3.3 Core Scenario Interaction Workflows (Examples)

#### Scenario A: Two-Turn Streaming Conversation (Context History Continuity)

```mermaid
sequenceDiagram
    autonumber
    participant Scn as Scenario & Runner
    participant Client as Test Client (VelaClient)
    participant Core as Real Vela Core
    participant Mock as Model Mock

    Scn->>Mock: Register 2 turns of expected requests & streaming text responses
    Scn->>Client: create_session
    Client->>Core: Create session
    Core-->>Client: Reply(SessionCreated: session_id)

    rect rgb(240, 248, 255)
        Note over Scn,Mock: Turn 1
        Scn->>Client: send_message(session_id, Turn 1 user input)
        Client->>Core: Start Run
        Core-->>Client: Reply(RunStarted: run_id_1)
        Core->>Mock: POST /v1/chat/completions (includes system prompt & Turn 1 user input)
        Mock->>Mock: Match Turn 1 input by role & content, consume expectation #1
        Mock-->>Core: Stream SSE text deltas
        Core-->>Client: Evt(ModelTextDelta*) + Evt(RunFinished)
        Client->>Scn: Verify text deltas & successful terminal state
    end

    rect rgb(245, 250, 245)
        Note over Scn,Mock: Turn 2
        Scn->>Client: send_message(session_id, Turn 2 user input)
        Client->>Core: Start Run
        Core-->>Client: Reply(RunStarted: run_id_2)
        Core->>Mock: POST /v1/chat/completions (includes Turn 1 full history + Turn 2 input)
        Mock->>Mock: Verify Turn 1 history is present & consume expectation #2
        Mock-->>Core: Stream Turn 2 SSE text deltas
        Core-->>Client: Evt(ModelTextDelta*) + Evt(RunFinished)
        Client->>Scn: Verify Turn 2 text deltas & successful terminal state
    end

    Scn->>Client: load_session(session_id)
    Client->>Core: Query session
    Core-->>Client: Reply(SessionLoaded)
    Scn->>Scn: Verify user inputs, Complete Steps & assistant text by run_id
    Scn->>Core: Close client & Core, boot new Core on same SQLite path
    Scn->>Client: load_session(session_id) via new connection
    Client->>Core: Query same session
    Core-->>Client: Reply(SessionLoaded)
    Scn->>Scn: Re-verify committed history for both turns
```

#### Scenario B: Tool Approval and Result Round-Trip

```mermaid
sequenceDiagram
    autonumber
    participant Scn as Scenario & Runner
    participant Client as Test Client (VelaClient)
    participant Core as Real Vela Core
    participant Mock as Model Mock

    Note over Scn,Core: Uses interactive policy; profile exposes edit tool to model
    Scn->>Mock: Register expectation #1 (return edit tool_calls) & #2 (verify tool_call_id, return final text)
    Scn->>Client: create_session + send_message(request writing target file)
    Core->>Mock: POST /v1/chat/completions (1st inference)
    Mock-->>Core: SSE returns tool_calls(edit, call_id)

    Core-->>Client: Evt(ApprovalRequired: approval_id, edit)
    Client->>Scn: Match ApprovalRequired event
    Scn->>Scn: Assert target file does not yet exist in temp workspace before approval

    Scn->>Client: submit_approval(approval_id, AllowOnce)
    Client->>Core: Submit approval
    Core-->>Client: Reply(ApprovalSubmitted)
    Note over Core: Policy allows, Tool executes edit & emits execution events
    Core-->>Client: Evt(ToolStarted) + Evt(ToolFinished)
    Note over Core: After single tool finishes, commit Complete Step; start next step after commit ack

    Core->>Mock: POST /v1/chat/completions (carries tool_calls & matching tool_call_id tool result)
    Mock->>Mock: Verify matching tool_call_id & success result in messages
    Mock-->>Core: SSE returns final answer text
    Core-->>Client: Evt(ModelTextDelta*) + Evt(RunFinished)

    Scn->>Scn: Assert target file exists in temp workspace with expected content
    Scn->>Client: load_session(session_id) verify Complete tool Step, call ID & success outcome
    Scn->>Mock: Verify all expectations satisfied
```

#### Scenario C: Mid-Stream Cancellation and Session Recovery

```mermaid
sequenceDiagram
    autonumber
    participant Scn as Scenario & Runner
    participant Client as Test Client (VelaClient)
    participant Core as Real Vela Core
    participant Mock as Model Mock

    Scn->>Mock: Register expectation #1 (pause after first SSE chunk) & #2 (normal recovery text response)
    Scn->>Client: create_session + send_message(Turn 1 input)
    Core->>Mock: POST /v1/chat/completions (Turn 1)
    Mock-->>Core: Write 1st SSE chunk then keep connection open
    Core-->>Client: Evt(ModelTextDelta: first text chunk)

    Client->>Scn: Match first ModelTextDelta, trigger cancellation immediately
    Scn->>Client: cancel_run(run_id_1)
    Client->>Core: Request Run cancellation
    Core-->>Client: Reply(RunCancelled: accepted = true)
    Core-->>Client: Evt(RunCancelled: run_id_1)
    Core-->>Mock: Terminate 1st HTTP response stream
    Mock-->>Scn: Observe 1st stream closed by peer

    Note over Scn,Mock: Start recovery turn after cancel ack, Run terminal state & peer-close signals arrive (any order)
    Scn->>Client: send_message(session_id, next turn input)
    Core->>Mock: POST /v1/chat/completions (recovery turn)
    Mock-->>Core: Stream complete text normally
    Core-->>Client: Evt(ModelTextDelta*) + Evt(RunFinished: run_id_2)
    Scn->>Client: load_session(session_id) verify history by Run
    Scn->>Scn: Cancelled turn saves only user input; recovery turn saves full input & assistant Step
    Scn->>Mock: Verify exactly 2 model requests
```

---

### 3.4 Event Recording and Terminal Viewer Workflow

Event recording is decoupled from the terminal viewer: `core-e2e-run` automatically prints a terminal summary after finishing, and `core-e2e-view` can inspect local batches and CI archives at any time.

```mermaid
flowchart LR
    subgraph Producers["Event Producers (Real-Time Runtime Append)"]
        P1["Test Runner\n(batch/case status · assertions · shutdown & cleanup errors)"]
        P2["Test Client\n(requests · replies · model/tool/approval/Run events)"]
        P3["Model Mock\n(HTTP request summaries · match results · SSE/diffs)"]
        Launcher["Launcher\n(batch start & test process exit result)"]
    end

    Writer["Bounded Queue & Batch Writer Thread"]
    Store["Batch Directory\n(events.jsonl & batch metadata)"]

    subgraph ViewerProc["Terminal Report Rendering (core-e2e-run / core-e2e-view)"]
        CLI["Status Summary · Perf Metrics · Model Output · Event Timeline"]
    end

    P1 -->|"Submit case events"| Writer
    P2 -->|"Non-blocking submit"| Writer
    P3 -->|"Non-blocking submit"| Writer
    Writer -->|"Append by seq"| Store
    Launcher -->|"Write batch metadata"| Store
    Store -->|"Read complete records & render to terminal"| CLI
```

1. The batch writer thread appends JSONL sequentially. Readers only consume complete newline-terminated records. Queue-full or write failures are reported to the runner via an out-of-band status while the client and model mock continue handling protocol traffic.
2. `case_finished` records the `Passed` or `Failed` verdict determined by the runner after verification and cleanup. After the launcher publishes the batch finish record, the viewer marks started cases without a terminal event as `Interrupted`. [Recording and State Contracts](./modules/reporting.md#3-event-storage-and-state-contracts)

---

## 4. System Invariants and Evolution

1. **Per-case resource isolation**: Each case owns an isolated `VelaCore` lifecycle, temporary workspace, SQLite database, random-port model mock, and expectation queue. Under bounded concurrency, one Core runs per process at a time. [Suite Concurrency Boundaries](./modules/runner.md#34-suite-scheduling-and-concurrency-boundaries)
2. **Observable-behavior progression and bounded waiting**: Every scenario wait has a deadline and a wait condition. Scenarios advance on client replies, events, and model observations, asserting only the ordering required by external contracts. A process hard timeout covers cases where boot or shutdown does not return.
3. **Case verdict and error fidelity**: The runner determines case outcomes from assertions and cleanup results, preserving the first failure alongside any additional errors. The launcher records test process exit or timeout, and the viewer reconstructs these states read-only.
4. **Evolution along capability boundaries**:
   - Adding a standard case only requires declaring model expectations, `VelaClient` steps, and pass criteria, reusing the runner's lifecycle management and event recording.
   - Default test launch parameters are provided uniformly by the runner; scenarios override only the configuration items relevant to their verification target.
   - Adding a model protocol (e.g., `/v1/responses`): reuse the local HTTP server, request matcher, and event recording pipeline, extending only protocol-specific request parsing and response encoding.
   - Adding visualization dimensions: read from the existing batch event store and extend the read-only viewer without intruding on the runner or Core.
