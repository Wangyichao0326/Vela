**English** | [中文](mcp.zh.md)

# MCP Module Detailed Design

> This document is the companion module design to [Overall Architecture Design](../architecture.md) and [Common Message Contracts and Domain Protocol](../foundation/protocol.md). It defines the responsibilities, per-server connection state machine, tool catalog synchronization, Mode B invocation pipeline, local content browsing, and error/diagnostic semantics of Vela's MCP bridge module (`plugin.mcp`, crate `vela-mcp`).

---

## 1. Module Role and Design Principles

`MCP` is a first-class Mode B plugin module (`ModuleId = "plugin.mcp"`) in the Vela core that **maps capabilities from external MCP servers into the unified tool registry**. It is always mounted (even with zero configuration) so adding a server for the first time requires no restart. Externally, it performs config synchronization, tool registration, and invocation over `Bus`; internally, it owns a dedicated Tokio runtime for connections and protocol I/O.

### Responsibilities

- **In Scope**:
  1. **Connection Lifecycle**: Maintains an independent connection task and state per configured server, handling negotiation, reconnects, and manual start/stop.
  2. **Tool Catalog Synchronization**: Maps server tool lists to local tool names according to naming rules, publishing atomically via `ToolDelta` and reclaiming via `ToolUnregister` to keep the registry consistent with server catalogs.
  3. **Mode B Invocation**: Listens on the dynamic opcode `plugin.mcp.invoke`, replies accurately by `dispatch_id`, and converts MCP results into unified `ToolOutcome`.
  4. **Content Browsing**: Provides frontend browsing of resource and prompt template catalogs, contents, and draft expansion (`McpBrowse`), and registers two virtual tools for resource-capable servers so models can invoke them.
  5. **Status and Diagnostics**: Exposes status snapshots stripped of startup arguments, environment variables, and tokens.
- **Out of Scope**:
  - Permission decisions (owned by `Policy`; all `mcp__*` calls require human approval), schema validation, and timeout enforcement (owned by `Tool`);
  - Loading, validating, or merging config (owned by `Config`), or persisting any config changes;
  - Injecting tools into prompts or deciding progressive disclosure (owned by `Context`);
  - Parsing `mcp:` policy rules (owned by `Policy` static rules) or implementing sub-session capability pruning (owned by `Context` / `Orchestrator`).

### Core Design Principles

1. **One Supervisor per Server + Generation Guard**: Each server has an independent task, state, and control generation; old tasks can never overwrite newer control state.
2. **All-or-Nothing Catalog Alignment**: `ToolDelta` is validated wholesale by owner; if any entry does not belong to that owner, the entire batch is rejected so partial registration never occurs.
3. **Reconnect on Unconfirmed Registration**: When a registration acknowledgment is lost, the true registry version cannot be determined, so the connection is closed and rebuilt rather than making optimistic assumptions.
4. **Minimal Exposure Surface**: `stdio` child processes clear their environment and repopulate only a fixed allowlist, discard `stderr`, and terminate when the task drops; HTTP forbids redirects and caps per-frame size.
5. **Drafts Are Data Only**: Prompt template expansions are never executed automatically; they are handed to the frontend strictly as editable drafts.

---

## 2. Internal Architecture and Non-Blocking Model

Following [bus.md](../foundation/bus.md), `plugin.mcp` owns a dedicated OS thread and dual-channel mailbox (`MailboxConfig::default()`). All connections and protocol I/O run on a module-private Tokio runtime while the main loop only dispatches and replies:

```mermaid
flowchart LR
    Bus["Bus Dual-Channel Mailbox"] -->|"Normal Channel: McpBrowse / plugin.mcp.invoke"| Loop["plugin.mcp Main Loop Thread (Non-Blocking)"]

    Loop -->|"Dispatch"| Pool["Private Tokio Runtime (2 Worker Threads, vela-mcp)"]

    Pool -->|"One supervisor per server"| Sup["Supervisor: Connecting -> Online -> Offline"]
    Sup -->|"stdio / Streamable HTTP"| Server["External MCP Server"]

    Sup -->|"Publish Catalog"| Delta["ToolDelta (3s) / ToolUnregister (2s)"]
    Delta --> BusOut["BusHandle -> Tool"]

    Pool -->|"McpBrowse Handling (10s)"| Browse["Resource/Prompt Catalog & Expansion"]
    Pool -->|"ToolInvoke Handling"| Invoke["Route by Prefix to Connection"]
    Browse --> BusOut2["Reply to Caller"]
    Invoke --> BusOut2
```

Component responsibilities:

| Component | Role & Responsibilities | Concurrency & Thread Boundary |
|---|---|---|
| **Main Loop Thread** | Consumes mailbox; dispatches `McpBrowse` and `plugin.mcp.invoke` to the private runtime; sends replies | Exclusive consumer of the `Bus` mailbox; never blocks on connection or protocol I/O |
| **Private Tokio Runtime** | 2 worker threads (named `vela-mcp`), hosting all connection, supervisor, browse, and invoke tasks; owned as module state | Created on module mount, released on module unmount |
| **`McpHandle`** | Control-plane handle: `apply` (config delta), `change` (start/stop/retry), `states`/`diagnostics` snapshots | Held by `vela-core`; `apply` is serialized by an async mutex |
| **`Slots`** | `BTreeMap<ServerName, Slot{settings, status(watch), task}>`; `status` is the single source of truth for state | Only changed entries are replaced on each config update |
| **`Servers` / `Connection`** | Online connection map: `prefix` (local tool name prefix), client peer, per-server route table | Read lock held briefly only on lookup; never held while waiting on registration |
| **`Routes`** | Local tool name → `Target` (remote tool name and its `outputSchema` validator / resource list / resource read) | Per-server write lock; replaced atomically only after registration succeeds |
| **`Bridge`** | `BusHandle` + dynamic opcode + connection map, shared by invocation and registration | Read-only shared |

---

## 3. Message Contracts (Command and Event)

### 3.1 Inbound Commands

#### `McpBrowse` (Local Content Browsing)

Sent by `VelaCore::browse_mcp` after resolving the Profile, allowing frontends to browse resources and prompt templates without participating in model inference.

```text
McpBrowse (Command)
├── request: Browse
│   ├── Resources                                // Resource catalog
│   ├── Prompts                                  // Prompt template catalog
│   └── Render { server, name, arguments }       // Expand specified template
└── filter: ToolFilter                           // Profile allowlist scope for capability gating
```

**Reply (`Result<Page, &'static str>`)**:

```text
Page
├── items: Vec<Item>            // Item { server, key, description, arguments: name -> required }
├── failed: Vec<String>         // Server names that failed during this listing (does not affect others)
└── draft: Option<String>       // Expanded editable draft, never auto-executed
```

The handler has a 10 s budget and returns `request timed out` on timeout; the `vela-core` caller budget is 12 s.

#### `plugin.mcp.invoke` (Mode B Tool Invocation, Dynamic Opcode)

All MCP tools share this single dynamic command opcode, dispatched by `Tool` according to the `target_opcode` registered with each tool:

```text
ToolInvoke (Command)
├── dispatch_id: u64             // Reply correlation key
├── tool_call_id: ToolCallId
├── tool_name: String
├── arguments: JsonValue
├── timeout_ms: u64
└── cancellation: CancellationToken
```

**Reply (`ToolInvokeReply`)**: Returns `dispatch_id` unchanged along with `outcome` (`Success | Error`). Non-`ToolInvoke` payloads are ignored with no reply.

### 3.2 Outbound Coordinated Commands

| Direction | Message | Target Module | Purpose & Budget |
|---|---|---|---|
| **Outbound Command** | `ToolDelta` | `Tool` | Catalog delta: `owner_id`, `removed`, `added` (`ToolRegister` list); 3 s timeout |
| **Outbound Command** | `ToolUnregister` | `Tool` | Bulk removal by owner on disconnect/disable/config change (`ByOwner("mcp.<server_name>")`); 2 s timeout |
| **Inbound Command** | `ConfigGetMcpServers` | `Config` | Issued by `vela-core` during the reload pipeline; returns `(revision, servers)` |

During registration, every tool is registered with `ToolRiskLevel::Mutating`, `target_opcode = "plugin.mcp.invoke"`, and `default_timeout_ms` taken from the server config's `timeout_ms` (falling back to `Tool`'s default tool timeout when omitted and clamped to the hard cap).

### 3.3 Outbound Events

**`plugin.mcp` neither publishes nor subscribes to any `Event`.** Catalog change notifications are broadcast uniformly by `Tool` after registration succeeds (`ToolRegistryChanged`) and consumed by `Context` and `Policy`; MCP's own health is exposed solely through query surfaces (see Section 5.3).

---

## 4. Core Mechanisms

### 4.1 Per-Server State Machine and Generation Guard

State values: `Disabled` (disabled by config or operator), `Connecting` (starting or negotiating), `Online` (registration complete), `Offline` (waiting for retry).

```text
Status
├── state: ServerState
├── failure: Option<&'static str>     // Most recent failure stage
├── failures: u32                     // Consecutive short-lived failure count
├── retry_at: Option<Instant>         // Next retry timestamp
└── generation: u64                   // Control generation (internal only)
```

Rules:

- **Only `Connecting` Starts Work**: The supervisor blocks until state becomes `Connecting`; `Disabled` never spawns processes or opens connections.
- **Generation Guard**: All state writes require the current `generation` to match the generation captured when the task started; otherwise the write is discarded. When control signals advance across generations, the old task's wait is preempted via `biased` selection, and its connection and child process are dropped.
- **Failure Backoff**: Connection or negotiation failures transition to `Offline` with backoff sequence 2, 4, 8, 16, 32, 60, 60… seconds. A connection that stayed up for ≥60 s resets backoff to 2 s on its next failure.
- **Refresh Failure ≠ Disconnect**: When a catalog refresh is rejected, the server may remain `Online` while recording the failure stage and retry time. Only connection loss, subscription termination, or unconfirmable registration transitions to `Offline` and reconnects.
- **Start/Stop and Retry**: `set_running(name, enabled)` is a no-op if the target state matches current state; `retry(name)` is effective only in `Offline`. Both clear failure count and retry timestamp and increment generation. Runtime overrides are not persisted and last until the server's config changes or the process exits.
- **Teardown Order**: On task exit, the online connection is removed first (idempotent, returns immediately if absent), followed by unregistering tools by owner, preventing a dangling state where tools remain registered after the connection is gone.

### 4.2 Config Reload: Diffing, Monotonic Revisions, and Manual Override Preservation

`McpHandle::apply(revision, servers)` is the single entry point, serialized by an async mutex:

1. **Monotonic Guard**: Revisions `<= applied_revision` are ignored with no rollback or replay;
2. **Diff Eviction**: For servers whose config structurally changed or was removed, the old task is removed and awaited to completion (including child process exit) so old connections are fully released before replacement tasks start;
3. **Preserve Unchanged Slots**: Unchanged configs reuse existing slots (`or_insert_with`), keeping connections and manual start/stop/retry overrides intact;
4. **Advance Revision**: Records the new revision once all updates succeed; task `JoinError`s are normalized to mailbox-closed errors.

`vela-core`'s reload chain is `ConfigReload` → `ConfigGetMcpServers` → `apply` → skill rescan; callers invoking low-level `ConfigReload` directly do not reach the MCP connection layer.

### 4.3 Connections, Transports, and Negotiation

| Dimension | Rule |
|---|---|
| Transport Selection | Streamable HTTP if `url` is configured, otherwise `stdio` child process; fields are mutually exclusive |
| Protocol Version | Prefers `2026-07-28`, falls back to `2025-11-25`; negotiation failure is recorded as `protocol negotiation` |
| Tool Change Subscription | Subscribed only on modern protocol when server advertises `tools.listChanged`; legacy protocol uses notification callbacks to wake refresh |
| Connection Budget | 15 s total for connect + negotiation; timeout recorded as `startup timeout` |
| Tool Listing | `tools/list` has a 15 s budget, up to 64 pages |
| `stdio` Child Process | Clears environment then repopulates only `PATH`, `HOME`, `USERPROFILE`, `SYSTEMROOT`, `TEMP`, `TMP`, `TMPDIR`, `APPDATA`, `LOCALAPPDATA`, `PATHEXT`, plus configured `env`; discards `stderr`; terminates on task drop; 4 MiB per-line limit |
| HTTP | HTTPS only, or HTTP on `localhost`/loopback; redirects forbidden; 10 s connect timeout; 4 MiB cap each for JSON responses and SSE frames |
| Authentication | `bearer_token_env` stores only the **environment variable name**, read at connection time; missing or blank values record `missing bearer token`; tokens never appear in config state, diagnostics, or logs |
| Call Cancellation | Cancellation and timeout take priority over server replies (`biased` select); whichever arrives first determines the outcome |

### 4.4 Tool Catalog Synchronization and Naming Rules

**Naming** (prefix lengths measured in bytes):

- Server name ≤ 36 bytes: `mcp__<server>__`; > 36 bytes: `mcp____<digest>__`, where digest is the first 16 hex chars (64 bits) of SHA-256.
- Remote tool names are concatenated directly if they satisfy: total name ≤ 64 bytes, does not start with `vmap_`, is not `vela_read_resource` / `vela_list_resources` / `vela_get_prompt`, and contains only ASCII alphanumerics plus `_` / `-`. Otherwise `<prefix>vmap_<digest>` is used.
- Local registration retains the original remote name for actual invocation; when a display name is aliased, the description is prefixed with `[<remote_name, truncated to 128 chars>]` and the original description is truncated to 1024 chars. Empty remote names are skipped.

**Synchronization**:

1. After fetching the full catalog on refresh, build the route table under the server's independent write lock; if identical to the previous catalog, skip publishing so in-flight calls to unchanged tools are not disrupted.
2. Send `ToolDelta` only on changes: `removed` contains mismatched or deleted names, `added` contains new or updated items. `Tool` validates ownership wholesale; if any item's owner mismatches, the entire delta fails with `tool owner mismatch` and the registry remains unchanged.
3. Replace the route table atomically only after registration is confirmed, ensuring routes never point to nonexistent tools. In-flight calls to replaced or removed tools immediately settle with an unregistered error.
4. Failure semantics: two remote names in the same server mapping to the same display name → entire refresh fails (`duplicate tool`); uncompilable `outputSchema` → entire refresh fails (`invalid outputSchema`); registration rejected → keep previous valid catalog and record `tool registration`; registration ack timeout (3 s) → treated as unconfirmable, triggering immediate reconnect.
5. Disconnection, disabling, config change, and shutdown all converge on "remove connection + unregister by owner" with a 2 s unregister budget.

### 4.5 Invocation and Result Conversion

- **Routing**: Locate server connection by local name prefix (read lock released before awaiting): miss returns `MCP server unavailable`; connection found but name absent from route table returns `MCP tool unavailable`; non-object arguments return `MCP arguments must be an object`.
- **Timeout & Cancellation**: Races the call's `timeout_ms` against `CancellationToken`, mapping to `MCP call timed out` (`ToolTimedOut`) and `MCP call cancelled` (`ToolCancelled`) respectively. Client-side cancellation only; no cancellation notification is sent to the server.
- **Structured Output Validation**: When the server declares `outputSchema`, non-error replies must include a conforming `structuredContent`, otherwise the call fails with `MCP structuredContent missing or inconsistent with outputSchema`. When the server itself returns `isError: true`, schema validation is skipped and its message is forwarded as-is.
- **Result Normalization**:
  - Only text segments are kept; non-text segments collapse to `[non-text MCP content omitted]`;
  - Serialized `structuredContent` ≤ 32 KiB is attached to tool result metadata and appended if not already present in text;
  - Combined text exceeding 32 KiB is truncated on a UTF-8 boundary with `[truncated]` appended;
  - Server-declared error → `ToolExecFailed`; transport/protocol failure → `MCP request failed`.

### 4.6 Content Browsing (Resources and Prompts)

**Capability & Authorization Dual Gate**: Browsing requires both the server to advertise the corresponding capability and the Profile to allow the matching prefixed names—resources require both `<prefix>vela_list_resources` and `<prefix>vela_read_resource`; prompts require `<prefix>vela_get_prompt`.

**Resource Tools**: Registered only when the server advertises `resources`, exposing two virtual tools (`List` / `Read` targets) with fixed argument schemas. `Read` missing `uri` returns `missing resource URI`; non-text resources are marked `[binary resource omitted]`; text exceeding 32 KiB is truncated.

**Listing**: Uses `JoinSet` to query servers concurrently with an 8 s per-server budget. Individual server failures or timeouts are recorded in `failed` without affecting other servers; overall task failure returns `MCP listing failed`. Results are sorted by `(server, key)`. Resources and prompts each allow up to 32 pages.

**Template Expansion**:

1. Fetches the full template catalog (32-page cap) and matches by exact name; missing returns `unknown prompt`;
2. Validates against server-declared argument specs: missing/blank required arguments or undeclared arguments return `missing required or unexpected prompt argument`;
3. Accepts text messages only; non-text returns `only text prompts are supported`;
4. Renders roles as `User` / `Assistant`, joins messages with blank lines, and strips control characters other than `\n` and `\t`;
5. Empty result or result exceeding 32 KiB returns `empty prompt` / `expanded prompt exceeds 32 KiB`;
6. On success, returns `draft`; frontends only insert it into the input box and never auto-send.

### 4.7 Boundaries with Policy / Context / Orchestrator

| Layer | Behavior |
|---|---|
| `Policy` Risk Classification | Unregistered tools with `mcp__` prefix default to `Mutating` to prevent bypassing unknown-tool exemptions |
| `Policy` Arbitration | Every `mcp__*` call goes to human approval (`external MCP tool requires approval`), regardless of policy mode |
| `Policy` Static Rules | `mcp:<server>` compiles to a corresponding prefix match and can combine with tool-level `deny` |
| `Context` | Sub-session tool lists strip all `Mutating` tools, so MCP tools never appear in sub-session prompts |
| `Orchestrator` | If an `mcp__*` call still occurs inside a child run, it is rejected directly with `MCP tools are unavailable in read-only sub-sessions` |

---

## 5. Error Attribution and Observability Metrics

### 5.1 Error Attribution

| Scenario | Error Attribution | Handling |
|---|---|---|
| Missing tool, unavailable server, illegal resource operation | Tier 1 `ToolNotFound` | Wrapped in `ToolResult` and returned to the model |
| Non-object arguments, missing resource URI | Tier 1 `InvalidToolArgs` | Same as above |
| Server `isError`, transport failure, invalid structured output | Tier 1 `ToolExecFailed` | Same as above, preserving server text or clear validation reason |
| Call timed out / cancelled | Tier 1 `ToolTimedOut` / `ToolCancelled` | Same as above |
| Catalog registration rejected (duplicate, invalid schema, owner mismatch) | Registration error (`DuplicateTool` / `InvalidSchema` / owner mismatch) | Keeps previous valid catalog, records failure stage, retries with backoff |
| Registration ack lost | Unconfirmable | Disconnects, reconnects, and rebuilds registry |
| Browse request timeout or server listing failure | Structured reason string in `McpBrowse` | Displayed as warning in frontend; does not affect conversation |
| Module/runtime unavailable | `BusError::MailboxClosed { target: "plugin.mcp" }` | Caller handles as bus error |

### 5.2 Failure Stages and Diagnostics

Failure stages are recorded as static strings in `Status.failure`, covering: `missing bearer token`, `HTTP client`, `spawn`, `protocol negotiation`, `subscriptions/listen`, `startup timeout`, `tools/list timeout`, `tools/list`, `invalid outputSchema`, `duplicate tool`, `tool registration`, `tool registration unconfirmed`, `subscription closed`, `disconnected`.

Diagnostic snapshots contain **only** state, failure stage, consecutive failure count, and next retry time; startup arguments, environment variables, URLs, and tokens never appear. When a refresh is rejected, state may remain `Online` alongside a failure stage to distinguish "server still online, catalog not updated".

### 5.3 Runtime Observability Metrics

- **Metrics & Health Queries**: `McpMetrics` / `McpMetricsSnapshot` track `browse_requests`, `invoke_requests`, `invoke_errors`, and `config_reloads`. Server health is queried via `mcp_servers()` (server name → state) and `mcp_diagnostics()` (full `Status`); `/mcp doctor` renders `<failure stage> ×<count> · <remaining seconds>`.
- **Tool-Side Metrics**: Registration and call counts, timeouts, and cancellations are tracked uniformly by `Tool`.
- **Frontend View**: `VelaCore::extension_catalog` lists only tool schemas starting with `mcp__`, along with each server's current state.

---

## 6. Configuration and Validation Constraints

```text
McpServerConfig
├── url: Option<String>                 // Uses Streamable HTTP when set; mutually exclusive with stdio fields
├── bearer_token_env: Option<String>    // Env var name (not the token itself), HTTP only
├── command: String                     // stdio executable
├── args: Vec<String>
├── env: BTreeMap<String, String>       // Layered on top of the fixed allowlist
├── timeout_ms: Option<u64>             // Default per-call timeout, must be in 1..=max_tool_timeout_ms
└── enabled: bool                       // Defaults to true
```

Validation rules:

- **Server Name**: Non-empty, ≤ 56 bytes, must not contain `__`, must not end with `_`, and allows only ASCII alphanumerics plus `_` / `-` (ensuring tool name delimiters are never swallowed).
- **HTTP Form**: Must be a valid URL with `https` scheme (`http` allowed only for `localhost` or loopback addresses), must have a host, must not contain username/password/fragment, and must not declare `command`/`args`/`env`; `bearer_token_env` must match `[A-Za-z0-9_]+`.
- **`stdio` Form**: Trimmed `command` must be non-empty, and `bearer_token_env` must not be declared.
- **Timeout**: When present, `timeout_ms` must be within `1..=max_tool_timeout_ms` (default cap 2 h).
- **Layer Restriction**: MCP server declarations are allowed only in user config; project-level config is rejected (`MCP commands require user configuration`).
- **Merge Semantics**: `url`/`bearer_token_env` override wholesale (omitting clears), `command`/`args`/`timeout_ms`/`enabled` override only when provided, and `env` merges by key.

---

## 7. Testing and Verification

| Case | Coverage |
|---|---|
| `cargo test -p vela-core --test mcp_stdio` | Built-in `stdio` mock server and loopback HTTP fixture: tool discovery, remote errors and invalid args, unchanged PID after timeout and cancellation (proving connection reuse), aliases and `outputSchema` validation, keeping old catalog and self-healing when refresh is rejected, resource and prompt browsing, manual retry, config reload (including preserving manual disable and rolling back invalid config), repeated additions/removals on a 512-tool catalog while concurrently calling another server, modern protocol HTTP negotiation and invalid URL rejection |
| `cargo test -p vela-core --test mcp_stdio -- --everything` | Official `@modelcontextprotocol/server-everything`: core tool set without aliases, structured output, non-text content markers, connection reuse after long-task cancellation and timeout, env var allowlist, resource and prompt rendering, notification tolerance, fast-fail on unimplemented client reverse requests |
| `cargo test -p vela-core --test mcp_stdio -- --interop` | Script-driven cross-SDK interop: `stdio` file server + Bearer-authenticated HTTP Python server, concurrently reading files, invoking tools, and reloading config per round, disabling/reloading/re-enabling the file server every 100 rounds |

Cross-SDK and reference server interop tests require extra dependencies (Python `mcp` package, Node-based filesystem server, network access on first run); standard Cargo tests have no external dependencies.
