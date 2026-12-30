**English** | [中文](model.zh.md)

# Model Module Detailed Design

Workspace search is currently a sub-operation of `files` and does not occupy the top-level `search` name. The DeepSeek hosted search adapter continues to alias historical top-level local `search` calls to `workspace_search` to avoid conflicts with the provider. This mapping does not register or enable any tool.

> This document is the companion module design to [Overall Architecture Design](../architecture.md) and [Common Message Contracts and Domain Protocol](../foundation/protocol.md). It defines the responsibilities, outbound message contracts, internal async execution model, provider routing, and fault-tolerance/retry mechanisms of Vela's LLM streaming gateway (`Model`).

---

## 1. Module Role and Design Principles

`Model` is the **pure streaming gateway module** in the Vela core responsible for communicating with LLM services. Mounted as a peer module on `Bus`, it abstracts away API differences across LLM providers while staying completely decoupled from conversation history and tool execution logic.

### Responsibilities

- **In Scope**:
  1. **Protocol Adaptation**: Converts internal unified `ConversationMessage` and `ToolSchema` types into each provider's API format and parses responses back into internal structures.
  2. **Direct Streaming Output**: Parses SSE streaming responses and broadcasts text, thinking, and tool call delta events to `Bus` in real time under `UserFacing` mode.
  3. **Connection and Config Management**: Maintains provider HTTP connection pools and authentication configs, supporting runtime hot reload.
  4. **Fault Tolerance and Retries**: Handles transient network/rate-limit retries, mid-stream reset notifications, fault-tolerant pass-through of malformed tool arguments, and immediate per-request cancellation.
  5. **Usage Accounting**: Aggregates `TokenUsage` for each model invocation.
- **Out of Scope**:
  - Storing conversation history (owned by `Session`);
  - Prompt template assembly, context trimming, or compaction (owned by `Context`);
  - Approving or executing tools (owned by `Policy` and `Tool`).

### Core Design Principles

1. **Embedded Async Task Pool in a Single Module**: Avoids splitting out a separate `Bus` network module, which would send SSE fragments across the bus twice and fracture retry/cancellation state. `Model` owns a dedicated main loop thread following `Bus` rules, dispatching all blocking network I/O to an internal lightweight async worker pool.
2. **Faithful Broadcast, Upper-Layer Consumption**: `Model` broadcasts comprehensive, lightweight facts for model stream output (body text, thinking, tool call argument deltas, stream resets, etc.), leaving rendering or filtering decisions to subscribers like `Gateway`.
3. **Non-Blocking and Hot-Reload Isolation**: The main loop thread never blocks waiting on HTTP requests. Config hot reload uses atomic snapshot replacement so new requests immediately use the new config while in-flight requests finish smoothly on the old snapshot.

---

## 2. Internal Architecture and Data Flow

Internally, `Model` is split into a **main loop dispatch layer**, an **async HTTP task pool**, and a **pure-logic provider adapter layer**:

```mermaid
flowchart LR
    Bus["Bus Dual-Channel Mailbox"] -->|"Priority Channel: RunCancelNotice / ShutdownSignal"| Loop["Model Main Loop Thread (Non-Blocking Dispatch)"]
    Bus -->|"Normal Channel: ModelGenerate / ConfigUpdated"| Loop

    Loop -->|"Query / Trigger Cancel"| Active["Active Request Map: RunId -> CancellationToken"]
    Loop -->|"Read Atomic Snapshot"| Cfg["Provider Config & Connection Pool Snapshot (Arc)"]
    Loop -->|"Dispatch Async Task"| Pool["Internal Async HTTP Pool (1-2 Worker Threads)"]

    subgraph AsyncTask["Per-Request Async Task"]
        direction TB
        Adapter["ProviderAdapter (Pure Protocol Codec, No Network I/O)"]
        Transport["HttpTransport (Pooled Connections / SSE Reader / Backoff Retry)"]
        Transport <-->|"Build Request / Parse Line Stream"| Adapter
    end

    Pool --> AsyncTask
    AsyncTask -->|"UserFacing Real-Time Delta / Reset"| BusOut["BusHandle (Broadcast Event)"]
    AsyncTask -->|"Single Reply on Completion or Failure"| Reply["ReplyHandle (Return Command Reply)"]
```

Component responsibilities:

| Component | Role & Responsibilities | Concurrency & Thread Boundary |
|---|---|---|
| **Main Loop Thread** | Consumes messages from the dual-channel mailbox; registers/unregisters active `RunId`s; triggers corresponding cancellation tokens on `RunCancelNotice` / `ShutdownSignal`; builds new snapshots on config updates | Exclusive consumer of the `Bus` mailbox; each callback returns in microseconds |
| **Async HTTP Task Pool** | Handles HTTP connection setup, SSE stream reading, per-provider concurrency semaphore queuing, exponential backoff timers, and cancellation listening | Internally fixed at `1-2` worker threads, multiplexing many concurrent tasks |
| **`HttpTransport`** | Manages long-lived HTTP clients reused per provider, provider-level concurrency throttling (`Semaphore`), timeout control, and retry loops | Pure async I/O inside tasks; strictly no sync blocking or holding locks across `.await` |
| **`ProviderAdapter`** | Performs stateless bidirectional translation by protocol family (OpenAI Chat/Responses, Anthropic Messages, Gemini, etc.) | Pure in-memory data transformation; easy to unit test independently |

---

## 3. Message Contracts (Command and Event)

Following the capability micro-contract principle in [protocol.md](../foundation/protocol.md), this section defines inbound `Command`s owned by `Model` and outbound `Event`s broadcast by `Model`.

### 3.1 Inbound Commands

#### `ModelGenerate` (Core Inference Command)

Issues a single-step generation request to the specified model.

```text
ModelGenerate (Command)
├── model_id: String                   // Canonical model name, or explicit "model_name:provider_name"
├── expected_config_revision: u64      // Source ConfigState revision for proactive reconciliation if local snapshot lags
├── system_prompt: Option<String>      // Top-level system prompt (mapped to top-level field or first message by adapters)
├── messages: Vec<ConversationMessage> // Valid conversation stream assembled by Context (User / Assistant / Tool)
├── tools: Vec<ToolSchema>             // Local tool definitions available in the current step
├── allow_hosted_web_search: bool      // Whether this request allows hosted web search
├── cache_hints: Option<CacheHints>    // Logical cache breakpoint hints (mapped to cache_control by Anthropic adapter, etc.)
├── visibility: ModelVisibility        // UserFacing (broadcast stream events) | InternalSilent | ConnectivityProbe | SearchTool
├── options: ModelOptions              // Optional params (temperature, max_tokens, top_p, stop_sequences, thinking_effort)
└── cancellation: CancellationToken    // Cancellation token bound to the corresponding Run
```

**Reply (`Result<ModelGenerateReply, SystemError>`)**:

```text
ModelGenerateReply
├── assistant_message: ConversationMessage // Full Text / Thinking (with signature) and ordered tool_calls
├── usage: TokenUsage                      // Usage stats for this call (including cache and reasoning breakdown)
├── finish_reason: FinishReason            // Stop | PauseTurn | ToolCalls | Length | ContentFilter | Other(String)
├── resolved_provider: String              // Actual matched provider name (for auditing)
└── response_id: Option<String>            // Upstream response ID (for log debugging and chained protocols)
```

> On failure, returns `SystemError::ModelProviderError` (terminating the `Run` via the caller or `Orchestrator`). If aborted by `CancellationToken`, it likewise stops immediately and returns the cancelled state/signal without further retries.

#### `ModelList` (Auxiliary Query Command)

Used by `Gateway` or config checks to query currently available providers and models, returning mounted provider status along with each model's spec and `ModelCapabilities` (streaming, tool calling, thinking capability and supported effort levels, input/output modality support, context window, etc.).

#### Control-Plane Message Handling

- **`ConfigUpdated` (Config change event from `Config`)**: Triggers `Model` to rebuild config and connection pool snapshots for changed providers and swap them atomically **without affecting in-flight inference requests**.
- **`RunCancelNotice` / `ShutdownSignal` (Priority Channel)**: Dequeued with priority by the main loop, immediately triggering the `CancellationToken` for the corresponding `run_id` (or all active tasks).

---

### 3.2 Outbound Events

**Broadcast only when `visibility == ModelVisibility::UserFacing`**; `ModelVisibility::InternalSilent` (such as `Context` auto-compaction) must never broadcast any of the delta or status events below. All events are broadcast non-blockingly over `Bus` for subscribers to consume as needed.

| Event Name | Key Fields | Trigger & Semantics |
|---|---|---|
| **`ModelTextDelta`** | `delta: String`, `attempt: u32` | Broadcast in real time as the model streams body text delta chunks |
| **`ModelThinkingDelta`** | `delta: String`, `attempt: u32` | Broadcast in real time as the model streams reasoning/thinking delta chunks |
| **`ModelCitations`** | `citations: Vec<WebCitation>`, `attempt: u32` | Broadcast once with the full source list before the model reply when a user request succeeds with citations |
| **`ModelWebSearch`** | `call: WebSearchCall`, `attempt: u32` | Broadcast when the provider reports web search, page open, or in-page find. Updates state by call ID within the same attempt; final snapshot is saved with the assistant message without triggering local tool execution |
| **`ModelToolCallDelta`** | `index: usize`, `tool_call_id: Option<ToolCallId>`, `tool_name: Option<String>`, `arguments_delta: String`, `attempt: u32` | Broadcast in real time as the model streams tool call names or long JSON arguments to report progress |
| **`ModelStreamReset`** | `failed_attempt: u32`, `next_attempt: u32`, `reason: String` | Broadcast when a stream disconnects mid-way after output has begun and a retry is scheduled, instructing `Gateway`/frontends to clear buffered partial content for this step |
| **`ModelRequestStarted`** | `model_id: String`, `provider: String`, `attempt: u32` | Broadcast right before each request (including retries) is sent, for status bar display or audit observability |
| **`ModelRequestFinished`** | `model_id: String`, `provider: String`, `usage: Option<TokenUsage>`, `timing: Option<ModelRequestTiming>`, `cost_micros: Option<u64>`, `success: bool` | Broadcast when a request succeeds or finally fails, for billing and latency observability. `cost_micros` is the request cost in micro-USD estimated from the routed model's `pricing`, or `null` when the model declares no pricing |

---

## 4. Core Mechanisms

### 4.1 Canonical Model Routing and Suffix Disambiguation

`Model` does not introduce a custom alias layer; callers pass the **canonical model name** directly (such as `gpt-4o`, `claude-sonnet-4-5`, `qwen2.5:7b`).

When multiple providers (such as official direct API, self-hosted gateway, or local Ollama) expose models with colliding names, an optional explicit suffix **`model_name:provider_name`** is supported. Resolution rules:

1. Inspect the last `:` in `model_id`;
2. If the suffix to the right of `:` exactly matches a configured `provider_name`, treat that suffix as the explicit target provider, **strip `:provider_name`**, and send only the left-hand `model_name` to the remote API;
3. If the suffix does not match any configured provider (e.g., `7b` in `qwen2.5:7b`), or the string contains no `:`, treat the **entire `model_id`** as the canonical model name and match against the enabled provider routing table;
4. If no available provider matches, return `SystemError::ModelProviderError` directly (non-retryable).

### 4.2 Unified Mid-Stream Disconnect Retries and `ModelStreamReset`

To recover automatically from network jitter without corrupting frontend streaming output:

1. **Unified Retry Conditions**: Retries apply only to recoverable transient failures—connect timeouts, TCP/TLS resets, `429` rate limits, `5xx` server errors, and **mid-stream disconnects / read timeouts**. Auth failures (`401`/`403`), protocol request errors (`400`), or missing models (`404`) are not retried and fail immediately.
2. **Bounded Exponential Backoff**: Each call configures a max retry count (e.g., `max_retries = 2` or `3`) and async exponential backoff (honoring server `Retry-After` headers with random jitter).
3. **Stream Reset Protocol**:
   - If the disconnect occurs **before the first byte or first valid delta is emitted**: retry silently;
   - If the disconnect occurs **after `ModelTextDelta` / `ModelThinkingDelta` / `ModelWebSearch` / `ModelToolCallDelta` has already been broadcast**: before starting the next retry, `ModelStreamReset` must be broadcast so frontends discard partial content from the previous attempt and receive the new stream from scratch with an incremented `attempt`.
4. **Immediate Cancellation Response**: At any stage—connecting, reading the stream, or sleeping in backoff—triggering `CancellationToken` immediately exits the retry loop and drops the underlying socket, ensuring millisecond-level cancellation latency.

### 4.3 Malformed `tool_calls` Fault Tolerance and Tier 1 Self-Correction

When streaming tool calls, LLMs occasionally produce truncated or syntactically invalid JSON arguments. To avoid wasting the entire conversation turn, `Model` and downstream modules coordinate as follows:

1. **Faithful Pass-Through in `Model`**: When `ProviderAdapter` finishes assembling a `tool_call`'s argument string and fails to parse it as `JsonValue`, it **does not raise a Tier 2 system error**. Instead, it constructs `ToolArguments::Malformed { raw, error }` inside that `ToolCall` and returns it normally in `ModelGenerateReply` (`ModelToolCallDelta` still streams deltas faithfully during streaming).
2. **Downstream Error Reporting & Feedback**:
   - Upon receiving `ToolArguments::Malformed`, `Tool` skips execution and returns `ModelFacingError::InvalidToolArgs`;
   - After `Orchestrator` commits the step and enters the next turn, `Context` sanitizes the malformed `ToolCall` and `InvalidToolArgs` result into a valid request structure acceptable to upstream APIs (preventing `400` errors from bad JSON in history) before `Orchestrator` asks `Model` to self-correct.

### 4.4 Config Loading and Runtime Hot Reload

- **Startup Injection**: During assembly, configs for all enabled providers (`provider_name`, protocol adapter type, Base URL, auth credentials, model list and corresponding `ModelCapabilities`, timeouts, and retry policies) are read from the config source, reusable async HTTP client pools are initialized per provider, and then `Model` is started.
- **Pre-Flight Capability Validation**: Before encoding a `ModelGenerate` request, request features are validated against the matched model's `ModelCapabilities`, including thinking effort and input modalities. When the current message or conversation history contains images, the model must declare `Image` input support. Adapters encode text and images in their original order.
- **Hot Reload and Revision Reconciliation Fallback**: When runtime config changes and `Config` broadcasts an update notice, `Model` pulls the latest provider config from `Config`, builds a new config map and new HTTP clients for affected providers locally, and swaps the snapshot atomically via an atomic pointer (such as `ArcSwap`). Meanwhile, if `ModelGenerate` arrives with `expected_config_revision > local_snapshot.revision`, even if a prior `ConfigUpdated` event was lost, `Model` asynchronously pulls `ConfigGetProviders` once to reconcile before dispatching:
  - **Newly arriving `ModelGenerate`**: Immediately reads the latest snapshot;
  - **In-flight `ModelGenerate`**: Continues holding the `Arc` snapshot acquired at start to complete its inference and retries without interference.

### 4.5 Internal Async Pool Performance, Provider Concurrency Limits, and Resource Constraints

To support concurrent inference scenarios such as parallel `SubAgent`s without overwhelming an upstream provider's concurrency quota or blocking `Model`'s main loop, the implementation enforces these hard constraints:

1. **Per-Provider Async Concurrency Throttling and Bounded Wait Queue**: Each provider snapshot embeds an independent async concurrency semaphore (`tokio::sync::Semaphore`, capacity from `ProviderConfig.max_concurrent_requests` with a safe default cap) and a **bounded queue counter (`ProviderConfig.max_queued_requests`, e.g. default `64`)**. When parallel `SubAgent`s issue multiple `ModelGenerate` requests simultaneously, as long as in-flight + queued requests are within limits, tasks wait asynchronously via `tokio::select!` for a permit and `CancellationToken` (cancelling immediately frees the slot without blocking other providers or the main loop). **If the wait queue is full, fail fast immediately with `SystemError::ModelProviderError`** to prevent unbounded task buildup.
2. **Fixed Small Thread Pool**: The internal `Tokio` runtime is fixed at `1-2` worker threads, dedicated solely to network I/O and lightweight SSE JSON parsing rather than spawning idle threads per CPU core.
3. **Connection Reuse**: Long-lived HTTP/TLS connection pools are reused per provider; creating/destroying clients per request is prohibited.
4. **Strictly Non-Blocking**: Tasks must never invoke synchronous file I/O, synchronous `std::thread::sleep`, or hold mutexes across `.await`.
5. **Buffer Pre-Allocation**: Full response text and tool argument strings are appended in place incrementally to avoid repeated large string copies; high-frequency delta broadcasts rely on `Bus`'s non-blocking publish path to isolate slow subscribers.

### 4.6 Mainstream Provider Protocol Mapping Highlights

Add providers in the TUI `/model` menu or configure `providers.<name>.default_protocol` in user config. Models can select a `protocol` within the provider's supported list; see [Provider Protocols and Model Routing](config.md#provider-protocols-and-model-routing). Representative built-in presets are summarized below (see `core/crates/vela-config/presets/models.toml` for the full catalog):

| Built-in Preset | Default Protocol | Other Optional Protocols | `dialect` |
| --- | --- | --- | --- |
| `openai` | Responses | Chat Completions | `standard` |
| `deepseek` | Chat Completions | Responses | `deepseek` |
| `anthropic` | Messages | — | `standard` |
| `gemini` | GenerateContent | — | `standard` |
| `opencode-go` | Chat Completions | — | `standard` |
| `commandcode` | Chat Completions | Messages | `standard` |

Models under the same instance share connection pools, credentials, and concurrency limits. Adapters construct paths, auth headers, and request bodies according to the active protocol. Multi-protocol gateways should configure a shared `base_url` across protocols, such as `https://example.org/v1`. Native history replay requires matching protocol, provider instance name, and model ID.

Anthropic and Gemini presets read `ANTHROPIC_API_KEY` and `GEMINI_API_KEY` respectively. The OpenCode Go endpoint (`https://opencode.ai/inference/go/...`) attaches `User-Agent` and the current session's `x-opencode-session` header (sessionless connectivity probes fall back to a per-request unique ID). Models use SSE by default; setting `capabilities.streaming = false` switches to plain JSON responses.

Routing first selects the adapter by `ModelSpec.protocol`. Only when the model declares `hosted_web_search = true` and `tool_calling = true`, the request allows search, visibility is `UserFacing` or `SearchTool`, and official endpoint validation passes does the adapter attach the hosted search tool. Compaction and connectivity probes disable search. User requests at the step limit keep the same tool definitions and search config, with a trailing prompt instructing the model to summarize directly. `hosted` mode is also gated by `"web_search"` in the Profile's `tool_allowlist` (`Tool` and `Context` jointly determine `ModelInput.allow_hosted_web_search`); when disabled, the original protocol and target host are preserved.

In [`tool` mode](config.md#using-web-search-as-a-tool), `Model` receives only search requests forwarded by `Tool` via Mode B. Internal requests use `SearchTool`, carrying only the query and a dedicated prompt, exposing no local functions, and broadcasting no text, search progress, citations, or retry events to the main session. Normal `ModelGenerate` calls cannot specify this visibility. Search requests reuse model routing, connection pools, concurrency limits, and retry logic.

After the initial generation of a search, `PauseTurn` can be continued at most twice (`MAX_SEARCH_CONTINUATIONS = 2`), for at most three generations total. HTTP retries per generation are bounded independently by the provider's `max_retries`. All rounds and retries share the same tool timeout budget. Continuations replay the provider's native content blocks, and success returns cumulative token usage across rounds. If the third round still pauses, a non-retryable continuation-limit error is returned.

A normal completion must be backed by at least one completed search action or valid web citation. If truncated by length (`FinishReason::Length`), only valid citations collected across rounds are returned with a truncation notice, and the incomplete summary is discarded. Truncation with no valid citations fails the search. Pending local tool calls or content filtering also return an error.

OpenAI and DeepSeek Responses share `web_search` encoding and `web_search_call` decoding. DeepSeek Chat uses `deepseek_web_search` and `server_tool_event`. The DeepSeek adapter handles the local `search` alias and native multi-turn replay.

Hosted search is executed by the provider; the local function list shows only tools executed by Vela. For troubleshooting, enable `vela_model=debug`, inspect `hosted_search` and local tool counts in `selecting model tools`, and check `web_actions`, `citations`, and `local_calls` in `decoded model response`. Enabling search only indicates the request permits the capability; if no search events arrive, the local function list alone cannot determine whether the provider supports search.

With `DEEPSEEK_API_KEY` set, run `cargo test -p vela-tui --test ui_tests hosted_search::deepseek_web_search_with_files_and_shell -- --exact --ignored --nocapture` to verify search progress, citations, and session recovery. This test incurs API costs and is skipped by default. It declares both search and local tools in a temporary workspace while blocking local tool execution via policy; if the model selects a local tool, the test reports that choice and stops.

Anthropic Messages uses `web_search_20250305`, concatenating `server_tool_use` query arguments by content block index and correlating search results by `tool_use_id`. When a search returns an error, that action is marked failed while continuing to receive the model's answer. `pause_turn` maps to `PauseTurn`; `hosted` mode continues in the orchestration layer within remaining steps, while `tool` mode continues inside `Model` up to the limit above.

Gemini GenerateContent uses `googleSearch` and requests server-side invocation records via `includeServerSideToolInvocations`. The adapter distinguishes `toolCall`, `toolResponse`, and local `functionCall`. If only `groundingMetadata` is present, the UI displays completed searches upon receiving the metadata. Citations link `groundingSupports` to web pages in `groundingChunks`, preserving original indices and skipping invalid sources.

Across all paths above, the model decides when to search, how to query, and whether to continue; Vela does not prefetch. In `hosted` mode, search actions are merged by call ID, broadcast via `ModelWebSearch`, and saved in `ConversationMessage.web_searches`. Each retry creates fresh decoding state.

Citations are uniformly stored in `ConversationMessage.citations`, deduplicated by HTTP(S) URL with valid spans merged. Spans are measured in UTF-8 bytes of the assistant's plain text, with exclusive end offsets. Missing or out-of-bounds spans do not prevent source display. The TUI adds numbering and a source list on display, while `ModelTextDelta` and subsequent turns' plain text preserve the model's original text. Signatures and encrypted content are retained only in native replay.

1. **`system_prompt` Mapping**: OpenAI Chat sends it as the first `system` message; Anthropic, Gemini, and OpenAI Responses write directly to their respective top-level fields (`system` / `systemInstruction` / `instructions`).
2. **Thinking Signature Replay**: Anthropic and Gemini store signatures and their containing content blocks in `ConversationMessage.provider_replay`. Subsequent requests matching the same protocol, provider name, and model replay them in original order. When switching routes, history is reconstructed from plain text and tool call records.
3. **`ToolResult` Message Granularity Adaptation**: Internally, a single `MessageRole::Tool` message can carry multiple `ToolResult`s—mapped to OpenAI by splitting into multiple independent `role: tool` messages, and mapped to Anthropic/Gemini by merging into multiple result blocks inside a single `user` message.
4. **Missing `ToolCallId` Fallback**: For APIs like Gemini that may omit call IDs, the adapter **generates synthetic IDs using a per-request monotonically increasing index (e.g. `gemini_call_<request_seq>_<index>`)** when parsing responses to prevent collisions across concurrent sessions and guarantee unique downstream `StepRecord` pairing; on replay, they map back to `functionResponse` by `tool_name`.
5. **`CacheHints` Logical Cache Breakpoint Translation**: When `ModelGenerate` carries `cache_hints`, the Anthropic adapter injects `cache_control` markers at the corresponding system prompt / tool definition boundary and history breakpoint message; OpenAI and Gemini adapters rely on prefix consistency for automatic cache hits and simply ignore the logical hint.
6. **`FinishReason` Normalized Mapping**: Adapters must accurately map normal upstream completion reasons to `Stop` / `ToolCalls`, output length limits to `Length`, safety/moderation filters to `ContentFilter`, and preserve any unrecognized reasons verbatim as `Other(raw)` for strict terminal state evaluation by `Orchestrator`.

---

## 5. Error Classification and Observability Metrics

### 5.1 Error Attribution

| Scenario | Error Attribution | Handling |
|---|---|---|
| Auth failure, quota exhausted, unroutable model, `400` protocol rejection | Tier 2 `SystemError::ModelProviderError` | Immediately returned to `Orchestrator` to terminate the current `Run` |
| Transient network failure / `429` / `5xx` / mid-stream disconnect | Bounded internal retries first; converts to `SystemError::ModelProviderError` once exhausted | Broadcasts `ModelStreamReset` before retry if applicable; terminates `Run` once exhausted |
| `tool_calls` JSON argument syntax corruption | Not an error (converted to `ToolArguments::Malformed`) | Handed to `Tool` to report Tier 1 `InvalidToolArgs` and feed back to the model for self-correction |
| External `RunCancel` / `CancellationToken` triggered | Non-fault (normal cancellation flow) | Immediately aborts request and backoff; `Orchestrator` settles `RunCancelled` |

### 5.2 Runtime Observability Metrics

- **Requests & Latency**: Current in-flight request count, Time To First Token (TTFT), total per-generation latency;
- **Stability**: Transient retry count per provider, `ModelStreamReset` trigger count, failure counts categorized by error reason;
- **Resources & Usage**: `input_tokens`, `output_tokens`, `cached_tokens`, `cache_write_tokens`, and `reasoning_tokens` aggregated by model/provider.
