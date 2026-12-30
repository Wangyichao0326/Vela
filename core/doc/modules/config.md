**English** | [中文](config.zh.md)

# Config Module Detailed Design

`files` and `shell` are fixed built-in entry points and are not pruned via Profile switches. A Profile's `tool_allowlist` controls optional tools.

> This document is the companion module design to [Overall Architecture Design](../architecture.md) and [Common Message Contracts and Domain Protocol](../foundation/protocol.md). It defines the responsibilities, layered merge and security constraints, data structures, message contracts, and atomic hot-reload mechanism of Vela's configuration and profile repository (`Config`).

---

## 1. Module Role and Design Principles

`Config` is the **Single Source of Truth** in the Vela core for global runtime parameters, Provider definitions, and named Agent Profiles. Mounted as a peer module on `Bus`, it provides strongly typed, validated configuration snapshots and change notifications.

### Responsibilities

- **In Scope**:
  1. **Layered Loading and Merging**: Loads built-in defaults, user global config, project workspace config, and environment variables / CLI flags in fixed priority order.
  2. **Validation and Security Tightening**: Performs strict validation on syntax, field references, and project-level permission boundaries at startup and during hot reload.
  3. **Credential Resolution and Sanitization**: Resolves environment-variable API keys (e.g. `api_key_env`), providing real credentials only to authorized consumers while masking them in all other queries and logs.
  4. **Profile Snapshot Service**: Responds to `Orchestrator`'s `ConfigGetProfile` requests, returning a `ProfileSnapshot` frozen for a single `Run`.
  5. **Atomic Hot Reload**: Handles `ConfigReload` commands with validation, atomic swapping, rollback protection, and lightweight `Bus` change broadcasts.
- **Out of Scope**:
  - Storing conversation history or session state (owned by `Session`);
  - Recording per-session temporary runtime grants such as `AllowForSession` (owned by `Policy`);
  - Maintaining HTTP connection pools or initiating network probes (owned by `Model`);
  - Handling external frontend frame encoding/decoding (owned by `Gateway`);
  - Built-in filesystem watching (hot reload is triggered explicitly via `ConfigReload`).

### Core Design Principles

1. **Predictable Default Behavior**: Config precedence is clear and unambiguous; if an explicitly specified `ProfileId` does not exist, `ProfileNotFound` is returned immediately without silently falling back.
2. **Project Isolation (Tighten Only, Never Relax)**: Project-level configs in untrusted repositories cannot declare or modify `providers` (preventing `base_url` tampering or credential theft), nor can they relax user-global security policies or tool scopes.
3. **Strict Startup Rejection, Safe Runtime Rollback**: Invalid config at startup fails fast with a clear error and exits; during runtime hot reload, if the new config fails validation, the switch is rejected and the previous valid snapshot is preserved.
4. **Sensitive Data Boundary Isolation**: `ConfigUpdated` events broadcast only a lightweight summary (changed sections and revision) without sensitive fields like API keys; modules needing full config pull it directly via point-to-point `Command`s.

---

## 2. Layered Loading and Security Merge Model

Vela uses **TOML** uniformly as its configuration format, merging **4 priority layers (lowest to highest, later overrides earlier)**:

```mermaid
flowchart LR
    L1["1. Built-in Defaults<br/>(Compile-time Fallbacks)"] --> L2["2. User Global Config<br/>OS Default Path / VELA_CORE_CONFIG"]
    L2 --> L3["3. Project Workspace Config<br/>&lt;workspace&gt;/.vela/core.toml"]
    L3 --> L4["4. CLI Flags & Env Vars<br/>CLI Flags / VELA_* / Secret Env"]
    L4 --> Validate{"Strict Validation + Security Boundary Check"}
    Validate -->|"Pass"| Snapshot["Build Immutable ConfigState (Arc + revision)"]
    Validate -->|"Fail"| Reject["Startup Error Exit / Keep Old Snapshot on Reload"]
```

### 2.1 Layer Roles

| Layer | Default Location / Source | Typical Purpose |
|---|---|---|
| **1. Built-in Defaults** | Compile-time defaults | Provides `max_steps`, default timeouts, log level, and a baseline `default` Profile fallback |
| **2. User Global Config** | Resolved by OS convention (overridable via `VELA_CORE_CONFIG`):<br/>• Linux/Unix: `$XDG_CONFIG_HOME/vela/core.toml` → `~/.config/vela/core.toml`<br/>• macOS: `$XDG_CONFIG_HOME/vela/core.toml` → `~/Library/Application Support/vela/core.toml`<br/>• Windows: `%APPDATA%\vela\core.toml` | Personal preferences, accounts, candidate presets, and last selections, split into files per the table below |
| **3. Project Workspace Config** | `<workspace>/.vela/core.toml` (optional) | Customizes project prompts, default model, tool pruning, or tighter permissions for the current repo |
| **4. CLI Flags & Env Vars** | CLI startup flags / environment variables | Temporarily specifies `--profile`, workspace path, or injects secret env vars |

#### User Config Directory

Run `vela --show-paths` to inspect actual paths for all files. Only user global config reads companion files; project config still reads only `.vela/core.toml`.

| File | Contents | How Written |
|---|---|---|
| `core.toml` | `[core]`, personal `[profiles.*]`, policy rules, search, hybrid delegation routing (`[hybrid]`), tools, session, and `[models]` auto-update options | Edited manually or updated via `/policy` for global policy mode. When deleting a provider or adding a same-named model, Vela updates affected model references as needed |
| `providers.toml` | `[providers.<instance>]`, including enabled models and credential sources | Edited manually or managed via `/provider` |
| `presets.toml` | `[[models.presets]]` candidate presets | Created manually only when customizing the candidate catalog; cannot set secrets |
| `state.toml` | Last selected model, per-model thinking effort, hybrid role overrides, Vela-generated Profiles and their routes | Maintained automatically by Vela; never stores provider secrets |
| `cache/models.dev.json` or `cache/providers-*.json` | Remote metadata, check timestamps, and optional signed presets | Auto-updated or manually refreshed |

The main file specified by `--core-config` or `VELA_CORE_CONFIG` must exist. When named `core.toml`, companion files use the same-directory paths in the table above. Custom filenames preserve the full prefix—for example, `work.toml` maps to `work.toml.providers.toml`, `work.toml.presets.toml`, and `work.toml.state.toml`. Companion files are all optional. `--ignore-config` skips these TOML files at startup.

Global policy mode is saved only in `[core]` of `core.toml`. Switching mode via `/policy` updates `policy_mode` directly; re-selecting the already saved value does not write the file. If no global mode is set, each Profile's policy mode is used.

Model selection persists across restarts. After manually changing `core.default_model` or `core.default_profile`, previously saved model selections based on other defaults no longer apply. Project config, env vars, and CLI flags still merge by layer as before. Removing `state.toml` and restarting resets model selection, thinking effort, and auto-generated Profiles while keeping the global policy mode unchanged. Saved hybrid role overrides follow the same baseline rule: each records the `[hybrid]` entry in `core.toml` it was made against, so changing or removing that entry drops the override.

Each file accepts only the sections listed in the table above. Run `vela --check-config` to validate fields and file locations. When validation fails, Vela does not modify any files.

`vela --rebuild-config` backs up and resets all four global config files, including provider accounts and saved selections. Backups may contain plaintext secrets—store them securely.

### 2.2 Project-Level Config Security Boundaries (Tighten Only, Never Relax)

To prevent a malicious `.vela/core.toml` in a third-party repo from escalating privileges or stealing credentials, merging Layer 3 enforces three mandatory rules—**any violation immediately fails config validation with an error (including the field path) rather than being silently ignored**:

1. **Providers, Global Policy, and Extensions Are User-Managed**: Project config is forbidden from defining `[providers]` (belongs solely to user global `providers.toml`), `[models]`, `[web_search]`, `[hybrid]`, `core.policy_mode`, `extensions.skill_dirs`, and `extensions.mcp_servers`. It may select an existing model via `core.default_model`.
2. **`PolicyMode` Can Only Tighten, Never Relax**:
   - Strictness order: `Interactive` (strictest) > `WorkspaceAuto` > `FullAuto` (most permissive).
   - If project config specifies a `PolicyMode` for a Profile (or global default) that is more permissive than the effective user-global value (e.g. global is `Interactive`, project sets `FullAuto`), validation rejects it.
3. **`ToolFilter` Tightens via Intersection**:
   - When both global and project configs restrict available tools, the merge takes the stricter intersection: project config may append `Deny` items or further narrow a global `Allow` set, but cannot re-enable tools disabled globally or outside the global `Allow` allowlist.

### 2.3 Sensitive Credential Resolution and Sanitization

- **Recommended Env Var Reference**: `providers` should declare keys via `api_key_env = "OPENAI_API_KEY"` (or `api_key = "env:OPENAI_API_KEY"`), resolving the actual value from the process environment when building the in-memory snapshot.
- **Local Plaintext Fallback**: Personal global config allows inline `api_key` during debugging, but upon loading it is wrapped in a non-printable secret type (`SecretString`) in memory.
- **End-to-End Redaction**: In any read-only diagnostic query (for `Gateway` or logging), all secret fields are redacted to `"***"` (or status prefixes like `"env:OPENAI_API_KEY (loaded)"`).

### 2.4 Inter-Layer Field-Level Merge Rules

Merging the 4 layers from lowest to highest follows explicit semantics to avoid ambiguity with arrays or same-named tables:

1. **Struct / TOML Table (e.g. `[core]`, `[context]`, `profiles.<id>`)**: **Recursive field-level deep merge**. A same-named `Profile` at the project layer overrides only explicitly declared fields (e.g. changing only `model_id` or `max_steps`), while undeclared fields continue inheriting from the user global layer.
2. **Regular Arrays (e.g. `providers.<name>.models`, `model_options.stop_sequences`)**: Higher layers **replace the entire array** from lower layers without implicit deduplicating concatenation.
3. **Security Constraint Arrays & Filters**:
   - `policy.deny` (static deny rules): Merging Layer 3 project config with Layer 2 global config performs **union append**, ensuring project config can only tighten the denylist;
   - `ProfileConfig.tool_allowlist`: Performs **tighten-only intersection** per Section 2.2 (project layer appends `Deny` items or narrows within the global `Allow` set).
4. **`system_prompt` and `system_prompt_file` Composition Rules**:
   - If only one is set in the same layer or after merging, use that text directly;
   - If both are present, concatenate as **`<system_prompt_file content> + "\n\n" + <system_prompt>`** (file content as base system prompt, inline field as supplemental instructions);
   - If a higher-priority layer explicitly sets `system_prompt` or `system_prompt_file`, override the corresponding field from lower layers first, then apply the composition above.
   - When the merged prompt has non-whitespace content, it completely replaces the built-in default prompt. If neither is set, or the merged text is empty/whitespace-only, the built-in default prompt is used.

---

## 3. Configuration Structure and Data Model

The internal configuration store `ConfigState` is split into orthogonal sections by consumer module; undeclared optional sections fall back to safe defaults:

```text
ConfigState
├── revision: u64                              // Incremented whenever runtime config changes
├── model_settings: ModelSettings              // User-level presets and auto-update settings
├── core: CoreConfig
│   ├── default_profile: ProfileId             // Used when profile_id is omitted; defaults to "default"
│   ├── subagent_profile: Option<ProfileId>    // Base Profile for single-level read-only SubAgent (defaults to parent settings except `system_prompt`. Only a distinct Profile adds child instructions)
│   ├── max_concurrent_subagents_per_step: u32 // Max active SubAgents per step (default 4; excess queued and rolled in-step)
│   ├── max_active_runs: u32                   // Global max concurrent active Runs in Orchestrator (default 32)
│   ├── policy_mode: Option<PolicyMode>        // User-level policy mode: interactive, workspace_auto, full_auto; falls back to Profile mode (built-in default workspace_auto)
│   └── log_level: String
├── providers: HashMap<String, ProviderConfig> // Used by Model
│   └── ProviderConfig
│       ├── protocols: ProviderProtocols       // Default protocol, supported range, dialect, model rules
│       ├── base_url: String
│       ├── api_key: Option<SecretString>      // Resolved from api_key_env or inline config
│       ├── models: Vec<ModelSpec>             // Model specs and capabilities declared by this Provider
│       │   └── ModelSpec
│       │       ├── id: String                 // Canonical model name (e.g. "claude-sonnet-4-5")
│       │       ├── display_name: Option<String>
│       │       ├── protocol: ModelProtocol      // Resolved model protocol
│       │       └── capabilities: ModelCapabilities // Streaming/tools/thinking effort/modalities/context window
│       ├── timeout_secs: u64
│       ├── max_retries: u32
│       ├── max_concurrent_requests: Option<u32> // Max in-flight concurrent inference requests per Provider (prevents parallel SubAgents from exhausting upstream quota)
│       └── max_queued_requests: Option<u32>     // Bounded wait queue cap per Provider (default 64; fails fast when full)
├── profiles: HashMap<ProfileId, ProfileConfig>
│   └── ProfileConfig
│       ├── system_prompt: String              // Merged inline system prompt
│       ├── system_prompt_file: Option<PathBuf>// External Markdown/text prompt file path (exclusive or concatenated with inline)
│       ├── model_id: String                   // Canonical model name or "model_name:provider_name"
│       ├── tool_allowlist: ToolFilter         // All | Allow(Vec<String>) | Deny(Vec<String>)
│       ├── policy_mode: PolicyMode            // Interactive | WorkspaceAuto | FullAuto
│       ├── max_steps: u32                     // Max model inference steps per turn (default 256)
│       └── model_options: ModelOptions        // temperature, max_tokens, top_p, stop_sequences, thinking_effort
├── policy: PolicyStaticConfig                 // Used by Policy (static Allow/Deny rules, workspace boundaries)
├── context: ContextConfig                     // Used by Context (context budget, compaction thresholds, etc.)
├── session: SessionConfig                     // Used by Session (storage backend type, directory path, etc.)
├── gateway: GatewayConfig                     // Used by Gateway (listen address, max frame size, etc.)
├── web_search: WebSearchConfig                // Used by Tool/Model (hosted/tool search mode and routing)
├── hybrid: HybridSnapshot                     // Used by Orchestrator (resolved manager/worker routes and capability metadata)
└── extensions: ExtensionsConfig               // Skill dirs (skill_dirs), MCP server declarations, and tool timeout (default 30_000ms / max 7_200_000ms)
```

> **Prompt Loading Note**: When `ProfileConfig` specifies `system_prompt_file` (relative paths resolve against the containing config file's directory, with path-traversal outside allowed paths forbidden), `Config` reads the file during validation and `ConfigState` construction, combining it with `system_prompt` per Section 2.4 into the final `system_prompt: String`. Thus `Orchestrator` receives a pure in-memory `ProfileSnapshot` with no runtime disk I/O.
>
> **Model Capabilities Note**:
> - [`ModelCapabilities`](../foundation/protocol.md#54-model-call-visibility-and-config-snapshots) uniformly declares streaming output, tools, structured output, thinking, modalities, token limits, and hosted search. Input must include at least text; output supports text only. Both context window and output limit must be positive, and output limit cannot exceed context window.
> - `[thinking_efforts.<name>]` in `state.toml` is keyed by model ID and overrides the corresponding Profile's requested effort. `"default"` uses the upstream default, and `"off"` explicitly disables thinking.
> - DeepSeek uses `dialect = "deepseek"`. Requests with tools replay historical reasoning content, and observation masking preserves it. Configurable efforts are `low`, `high`, and `max`.

### Model Configuration and Capability Inheritance

Add an account and enable models in `providers.toml`:

```toml
# providers.toml
[providers.work]
preset = "openai"
api_key_env = "OPENAI_API_KEY"
models = ["gpt-6.3-astra"]
```

To pin startup defaults or disable preset auto-updates, edit `core.toml`:

```toml
[core]
default_model = "work/gpt-6.3-astra"

[models]
auto_update = false
```

- `work` is the instance name. `preset` populates protocols and URLs from [built-in presets](../../crates/vela-config/presets/models.toml). Custom providers must specify at least `default_protocol` and `base_url`. API keys or env var references are always configured by the user.
- `models` lists the actually enabled models. String and table entries share the same resolution pipeline. When matching a built-in preset, protocol policy, and exact model ID, a model inherits the template's display name, protocol, and capabilities, with explicit user settings applied last.
- `messages`, `generate_content`, and the `deepseek` dialect preserve historical reasoning by default (disable via `capabilities.preserve_thinking = false`). Nested tables merge field-by-field; arrays replace wholesale. `thinking.supported = false` clears inherited efforts and default effort.
- When adding a preset model via the selector, the model ID and user deltas relative to the current preset are saved. At runtime, merging runs in order: built-in presets → models.dev metadata → verified release overrides → explicit `providers.toml` fields (last wins). `presets.toml` customizes only the selector, saving corresponding custom deltas when selected.
- `core.default_model` splits instance and model on the first `/` only (e.g. `router/anthropic/claude:latest`). An explicit `model_id` on a Profile takes precedence; otherwise it inherits the default model. If `default_model` is omitted, the built-in default Profile falls back to the first available model. When adding provider models from the menu would alter ordering, Vela records the previous default route in `state.toml`. Profiles specify model routing using `model_name:provider_name`.

#### Provider Protocols and Model Routing

`default_protocol` may be `chat_completions`, `responses`, `messages`, or `generate_content`. When `supported_protocols` is omitted, only the default protocol is allowed; an explicit list must include the default protocol with no duplicates. `dialect` defaults to `standard`, and `deepseek` applies only to Chat Completions and Responses. Explicitly setting `default_protocol` establishes a full new policy; omitting it allows overriding only the inherited protocol list, dialect, or rules.

The same model ID can use different protocols on different gateways. The two instances below share a model name while using separate credentials and connection pools:

```toml
# providers.toml
[providers.go]
preset = "opencode-go"
api_key_env = "OPENCODE_API_KEY"
models = ["claude-haiku-5-5"]

[providers.cc]
preset = "commandcode"
api_key_env = "CMD_API_KEY"
models = ["claude-haiku-5-5", "gpt-6.1-terra"]
```

OpenCode Go (`opencode-go`) uses Chat Completions. OpenCode Zen (`opencode`) uses a separate [OpenAI-compatible endpoint](https://opencode.ai/docs/console/api/inference/) where `gpt-` and `grok-` prefixes use Responses and other built-in models use Chat Completions. Zen lists only curated models suitable for that endpoint, avoiding importing dedicated-client or other-endpoint models from mixed catalogs.

Command Code matches `claude-` prefixes to Messages and defaults other models to Chat Completions. Hand-written config, built-in presets, and newly added remote candidates all follow this order:

1. A model's explicit `protocol` takes precedence, followed by the preset model protocol matching the exact ID.
2. Within the provider's `model_rules`, match case-sensitively by exact ID and pick the longest matching `id_prefix`. Prefixes must be non-empty and unique.
3. If unmatched, use `default_protocol`. Protocols specified by rules or models must be in the supported list.
4. Initialize capabilities from the final protocol and dialect. Switching protocols recalculates thinking preservation and effort ranges, and clears the previous protocol's hosted search defaults. models.dev only supplements model metadata; explicit user capability overrides apply last.

Vela's thinking effort range is determined by the selected protocol's encoder: standard Chat Completions and Responses support `minimal`, `low`, `medium`, `high`, `xhigh`, `max`; Messages supports `low`, `medium`, `high`, `xhigh`, `max`; GenerateContent supports `minimal`, `low`, `medium`, `high`, `xhigh`, `max` (`xhigh` and `max` encode as `XHIGH`); DeepSeek dialect supports `low`, `high`, `max`. Declaring efforts outside this range is rejected at load time; whether a gateway accepts a given level still depends on upstream capabilities.

`capabilities.thinking_mode` controls reasoning parameter encoding. `default` uses the protocol's default effort or level; `budget` makes Messages or GenerateContent use a token budget; `interleaved_budget` makes Messages additionally request interleaved thinking when tools are present. Prefix rules may also specify `thinking_mode`; if a model explicitly switches to another protocol, that rule's encoding mode no longer applies.

#### Disabling Thinking

Add `"off"` to `capabilities.thinking.supported_efforts` only when both the model and provider allow disabling thinking. Models that only offer a toggle can specify `["off"]`. Select "Off" in the `/model` menu or set `model_options.thinking_effort = "off"` in a Profile to use it. Setting `thinking.supported = false` indicates the model has no thinking capability, hiding the menu entirely.

Built-in presets and models.dev `reasoning_options` jointly determine whether thinking can be disabled. Catalog entries with `toggle` or effort values `none` / `off` enable this option; having only `minimal`, budget, or `reasoning = true` is insufficient. When remote explicitly declares `reasoning = false`, all options are cleared, though explicit user overrides still take precedence.

A provider's `default_thinking_mode` applies only to its default protocol. Prefix rules or individual models can override the encoding via `thinking_mode`. The encoding mode itself does not add the `off` option.

| Interface | Parameters Sent When Thinking Is Disabled |
| --- | --- |
| Standard Chat Completions | `reasoning_effort = "none"` |
| DeepSeek Chat or `thinking_type` | `thinking.type = "disabled"` |
| Chat `enable_thinking` / `reasoning_enabled` | Sends `enable_thinking = false` / `reasoning.enabled = false` respectively |
| Responses | `reasoning.effort = "none"` |
| Messages | `thinking.type = "disabled"` |
| GenerateContent | `thinkingBudget = 0`; Gemma 4 `binary_level` uses `thinkingLevel = "MINIMAL"` |

#### Hosted Web Search

`capabilities.hosted_web_search` is a boolean defaulting to `false`. Currently supported on OpenAI and DeepSeek Responses, DeepSeek Chat Completions, Anthropic Messages, and Gemini GenerateContent. Built-in Anthropic and Gemini official model presets enable this capability by default. Custom Gemini models must support using Google Search together with local functions. Declaring search capability on an unsupported protocol fails config validation. In the example below, `deepseek-v4-pro` disables search while still inheriting the preset's Responses protocol:

```toml
# providers.toml
[providers.search]
preset = "deepseek"
api_key_env = "DEEPSEEK_API_KEY"
models = [
  { id = "future-chat", capabilities = { hosted_web_search = true } },
  { id = "future-responses", protocol = "responses", capabilities = { hosted_web_search = true } },
  { id = "deepseek-v4-pro", capabilities = { hosted_web_search = false } },
]

[providers.work]
preset = "openai"
api_key_env = "OPENAI_API_KEY"
models = ["gpt-5.4-mini"]
```

Hosted search is available only for user requests or authorized search-tool requests sent to the corresponding official HTTPS endpoints (`api.anthropic.com` for Anthropic, `generativelanguage.googleapis.com` for Gemini). Proxies or unsupported paths trigger a warning, preserving the configured host and protocol while omitting the search tool. When enabled, the model decides whether and how to search. Remote data from models.dev cannot alter protocols or search capabilities.

#### Model Pricing

`capabilities.pricing` is optional per-million-token pricing in USD, used to estimate request cost: `input` and `output` are required, `cache_read` and `cache_write` are optional and fall back to the `input` rate. Models served by models.dev inherit its `cost` metadata; a malformed remote record only drops the pricing, never the model. Write the table explicitly for local or gateway models that publish no directory entry. Pricing is one atomic record: a local `pricing` table replaces any inherited rates wholesale, so unreferenced cache rates cannot leak in from remote metadata. Costs are estimates for observability only and never affect routing or billing.

```toml
# providers.toml
[providers.local]
default_protocol = "chat_completions"
base_url = "http://localhost:8080/v1"
models = [
  { id = "local:7b", capabilities = { pricing = { input = 0.2, output = 0.8, cache_read = 0.02 } } },
]
```

#### Using Web Search as a Tool

Configure `[web_search]` in user global `core.toml`; project config cannot modify search routing. The example below uses a DeepSeek provider named `cloud`; if you already have a provider, enter its `model_id:provider_name` in `model`:

```toml
# providers.toml
[providers.cloud]
preset = "deepseek"
api_key_env = "DEEPSEEK_API_KEY"
models = ["deepseek-flash"]
```

```toml
# core.toml
[web_search]
mode = "tool"
model = "deepseek-flash:cloud"
timeout_ms = 60000
```

| Mode | Search Capability Available to Main Model |
|---|---|
| `tool` (default) | Main model invokes `web_search` in an isolated search request and disables native search on the main request. When `model` is omitted, it uses the active session's model only if that model declares `hosted_web_search = true` on an official endpoint (never forwards to another provider). Main model must support function calling and allowlist must permit `web_search` |
| `hosted` | Preserves the main model's native hosted search (gated by `web_search` in `tool_allowlist`) |
| `off` | Disables both the built-in search function and native hosted search without affecting other network tools |

In `tool` mode, `model` is optional: omit it to follow the active session's model when eligible, or explicitly specify a configured `model:provider` that declares `hosted_web_search = true`. If an explicit route fails official endpoint validation, the tool is not registered and Vela does not fall back to another provider. `timeout_ms` is optional (default 60 s), must be > 0, and cannot exceed `extensions.max_tool_timeout_ms`. After config reload, `Model` updates available backends and `Tool` refreshes the tool list.

Each tool invocation sends the query to the search model, incurring a separate model request and cost. Under default policy, `Interactive` and `WorkspaceAuto` prompt for confirmation, while `FullAuto` executes automatically. Explicit allow or deny rules can be set via `tool:web_search`. When switching back to `hosted` or `off`, only the `mode` field needs to be kept.

#### Hybrid Multi-Model Delegation

`[hybrid]` lives in user global `core.toml`; project config defining it fails validation. Hybrid mode has no separate toggle—it activates as soon as `worker` is set:

```toml
# core.toml
[hybrid]
manager = "work/gpt-6.3-astra"  # optional main-session model
worker = "cloud/deepseek-flash" # optional delegated worker (worker tool)
```

| Field | Role | Notes |
|---|---|---|
| `manager` | Main session model (`Manager`) | Optional. Outranks `core.default_model` unless the default model was chosen explicitly by a higher-priority source: CLI `--model`, the saved picker selection, or a workspace `.vela/core.toml` `core.default_model` |
| `worker` | Delegated worker (`worker` tool) | Supports `mode: "read_only" \| "write"`, optional `resume: "<agent_id>"` to continue an earlier child session, and optional per-call `thinking_effort`. Read-only calls (fresh or resumed, including omitted `mode`) run in parallel; `write` calls run serially relative to the parent's serial tools (see [orchestrator.md](orchestrator.md)) |

- Values are `provider/model` and must resolve to a configured model with `tool_calling = true`; an invalid or missing route fails validation with the offending field path (`hybrid.manager` or `hybrid.worker`).
- `Manager` inherits its model's saved reasoning effort from `state.toml` `[thinking_efforts]`. `Worker` defaults to provider auto (`None`) when `thinking_effort` is omitted by Manager; when Manager passes `thinking_effort`, Orchestrator validates it against `ThinkingCapability` and clamps narrower tiers to the nearest advertised level (tie-break lower).
- Role edits saved from the model menu (`ModelConfigEdit::SetHybridRoles { manager, worker }`) update `core.default_model` for `manager` and store the `worker` override in `state.toml` (`configured_worker` baseline tracking). Editing that baseline, clearing the role, or removing the provider either drops or rebinds the override; an override pointing at a model that no longer exists falls back to the `core.toml` value. Assigning the route that `core.toml` already declares writes no override.
- `ConfigState.hybrid` holds the resolved routes (`HybridSnapshot`); `ConfigGetHybrid` and `ConfiguredModels.hybrid` expose the same information as non-sensitive `provider/model` strings.

#### Custom Candidate Presets

`[[models.presets]]` added in `presets.toml` affects only candidates when adding models. Matched by provider ID and exact model ID, user fields take precedence over remote metadata and built-in values. Arrays replace wholesale, and `hidden = true` hides the entry. Changing the protocol policy stops inheriting the built-in model list and resolves remote candidates under the new local policy.

```toml
[[models.presets]]
id = "openai"
models = [
  { id = "gpt-6.3-astra", capabilities = { context_window = 900000 } },
  { id = "gpt-5.4-mini", hidden = true },
]

[[models.presets]]
id = "my-local"
name = "Local server"
default_protocol = "chat_completions"
base_url = "http://localhost:8080/v1"
models = [{ id = "local:7b", capabilities = { tool_calling = false } }]

[[models.presets]]
id = "my-gateway"
remote_id = "my-directory-id"
name = "My Gateway"
base_url = "https://example.org/v1"
default_protocol = "chat_completions"
supported_protocols = ["chat_completions", "messages"]
model_rules = [{ id_prefix = "family/", protocol = "messages" }]
models = [{ id = "family/exception", protocol = "chat_completions" }]
```

Custom presets require a default protocol and an HTTP(S) URL. When adding a provider in `/model`, the selector writes the custom protocol policy into the instance. Custom providers' URLs and protocols are saved in the accounts file. If the cache is deleted, instances relying on built-in presets use built-in defaults on next startup. Presets may suggest `api_key_env`, but must never store secrets or URLs containing credentials; changing the URL clears inherited env var suggestions.

When manually adding a model, multi-protocol providers display protocol options. Keeping "Auto" uses built-in model declarations, prefix rules, and the default protocol, or you can pick any protocol supported by the provider directly. Switching protocols clears thinking efforts unsupported by the new protocol.

#### Auto-Check and Caching

At startup, built-in presets, user config, and preset caches in the user config directory are read without waiting on the network. Checks run every 24 hours by default (configurable from 1 to 8760 hours). Missing or expired caches trigger a check ~5 seconds after startup, retrying after ~1 hour on failure. Without a config directory, only manual updates are supported and results stay in memory.

`remote.rs` sends conditional GETs to models.dev using ETag and Last-Modified without sending provider credentials or following redirects. Connect, read-idle, and total timeouts are 5, 10, and 90 seconds respectively, with a 32 MiB decompressed cap. `models_dev.rs` maps model metadata by `remote_id` in built-in and user presets. Adding a new catalog ID not covered by the cache re-downloads the catalog on next refresh. models.dev cannot alter protocols, endpoints, search permissions, or auth env vars. New models must support tool calling, text input/output, provide a context length, and not be deprecated.

Users can trigger an immediate check via "Update providers and model presets" in `/provider`. New models are not enabled automatically. Existing accounts update only fields not explicitly overridden. If an enabled model that appeared in the previous catalog disappears from the remote catalog, its last known model info is retained and marked deprecated; this marker does not guarantee upstream availability, and Vela never switches to another billed model automatically.

Refresh re-resolves only loaded accounts without re-reading workspace config. If an update conflicts with saved thinking effort or search config, the previous valid snapshot and cache are preserved. Once validated, the cache is replaced atomically, and `ConfigUpdated` is broadcast only if active providers changed. Refresh never writes any user TOML files. The default cache is `cache/models.dev.json`; when a signed source is enabled, `cache/providers-*.json` is keyed by URL and public key. Offline startup re-verifies signatures. If the cache is corrupted, built-in presets are used first, and uncached remote models may lack capability info.

#### Deploying Signed Provider Updates

Deployers simply host a static HTTPS JSON file. Each release is a complete set of overrides relative to the current built-in catalog, using a monotonically increasing `revision`. The same revision may only republish identical content. To retract an override, publish a higher revision without it; to clear all overrides, set `providers = []` at the top level.

1. Generate an Ed25519 signing key once on the release machine. Replace the path below with a path outside the repository accessible only to the publisher. The command prints only the Base64 public key while keeping the private key on the release machine:

   ```sh
   cargo run -p vela-config --example preset_release -- keygen /secure/vela.pk8
   ```

2. Prepare `release.toml`. The example below updates paths and routing rules for two existing providers. `model_rules` replaces wholesale, so list all rules to retain. Models are patched by exact ID, where `hidden = true` marks a model deprecated in the signed file:

   ```toml
   version = 1
   revision = 1

   [[providers]]
   id = "opencode-go"
   base_url = "https://opencode.ai/inference/go/openai/v1"

   [[providers]]
   id = "commandcode"
   model_rules = [{ id_prefix = "claude-", protocol = "messages" }]
   ```

3. Validate, sign, and publish the generated JSON to a fixed URL. The tool refuses to overwrite existing output files; specify a new output filename each time while keeping the server path unchanged:

   ```sh
   cargo run -p vela-config --example preset_release -- sign /secure/vela.pk8 release.toml providers-1.json
   ```

4. Set `VELA_PRESET_URL` and `VELA_PRESET_PUBLIC_KEY` in the Vela deployment environment to the HTTPS file URL and the public key printed in Step 1. These two variables are read at process startup; neither user nor project TOML can specify a trust source. When unset, only models.dev is synced. Setting only one variable or using an invalid format reports a config error.

The client verifies the signature over the JSON `payload` string as raw UTF-8 bytes, with `signature` standard Base64-encoded. Response size is capped at 1 MiB and downloads do not follow redirects. The client rejects releases with a revision lower than the locally verified cache. When checking both sources, if one network request fails, the other can reuse the failed source's last valid data while the UI reports the error and schedules a retry.

Signed files can only patch existing, usable built-in providers: paths within the original HTTPS site, supported protocols, model routing rules, and capabilities. They cannot change domains, ports, auth env vars, model discovery sources, or load new code. Changing domains requires establishing separate trust, and new protocols require implementing an adapter. Published overrides never contain secrets.

---

## 4. Internal Architecture and Non-Blocking Model

Following [bus.md](../foundation/bus.md), `Config` owns a dedicated OS thread and dual-channel mailbox; the main loop must never block on disk I/O:

```mermaid
flowchart LR
    Bus["Bus Dual-Channel Mailbox"] -->|"Priority Channel: Shutdown"| Loop["Config Main Loop Thread"]
    Bus -->|"Normal Channel: ConfigGetProfile / ConfigReload / ..."| Loop

    Loop -->|"Read-Only Query (Microsecond Memory Read)"| Snap["Current Valid Snapshot: Arc&lt;ConfigState&gt;"]
    Loop -->|"On ConfigReload: Dispatch Async/Background Task"| Loader["Background Loader & Validator (File Read + TOML Parse + Security Check)"]
    Loop -->|"Swap Snapshot on Runtime Config Change"| Snap
    Loader -->|"Notify Main Loop via Internal Result Channel"| Loop
    Loop -->|"Reply + Broadcast ConfigUpdated"| BusOut["BusHandle"]
```

Component responsibilities:

| Component | Role & Responsibilities | Concurrency & Thread Boundary |
|---|---|---|
| **Main Loop Thread** | Consumes `Bus` messages; serves read-only `Command`s in microseconds from in-memory `Arc<ConfigState>`; coordinates reload tasks and publishes `ConfigUpdated` on success | Exclusive consumer of the `Bus` mailbox; each handler returns in microseconds |
| **`ConfigState` Snapshot** | Holds immutable full config after layered merge, env var resolution, and external prompt loading | Immutable struct swapped via `Arc`; lock-free reads |
| **`ConfigWorker`** | Serially executes local reloads and transactional writes, coalesces concurrent preset refresh requests, and manages remote caches | Dedicated thread running single-threaded Tokio; continues serving local transactions and shutdown while awaiting HTTP |
| **`Arc<ModelPresets>` and `PresetSyncStatus`** | Stores candidate presets and sync progress | Updated by the Config main loop from results; notifies frontends to re-query via `watch_preset_changes()` |

---

## 5. Message Contracts (Command and Event)

Following the capability micro-contract principle in [protocol.md](../foundation/protocol.md), this section defines inbound `Command`s owned by `Config` and outbound `Event`s.

### 5.1 Inbound Commands

#### `ConfigGetProfile` (Fetch Runtime Profile Snapshot)

Called by `Orchestrator` at `RunStart` to freeze the `ProfileSnapshot` for the current turn.

```text
ConfigGetProfile (Command)
└── profile_id: Option<ProfileId>   // Resolves to core.default_profile when None
```

**Reply (`Result<ProfileSnapshot, SystemError>`)**:
- On hit, returns the constructed `ProfileSnapshot` (containing `profile_id`, `config_revision`, `system_prompt`, `model_id`, `tool_allowlist`, `policy_mode`, `max_steps`, `model_options`).
- When the explicitly passed `profile_id` is unregistered (or `default_profile` does not exist), returns `SystemError::ProfileNotFound`.

#### `ConfigGetProviders` (Fetch Provider Config Snapshot)

Called by `Model` after receiving `ConfigUpdated` (containing a `Providers` section change) to pull the latest provider config map with valid auth credentials on demand.

```text
ConfigGetProviders (Command)
└── (no parameters)
```

**Reply (`Result<ProviderSnapshot, SystemError>`)**: Returns `HashMap<String, ProviderConfig>` with `revision` and unredacted runtime credentials (for internal core capability contracts only).

#### `ConfigGetModels`, `ConfigEditModels`, and `ConfigRefreshPresets`

`ConfigGetModels` returns `ConfiguredModels` without credentials, including provider instances, preset associations, model routes, Profiles, global policy mode, candidate presets, and sync status. The TUI subscribes to `VelaCore::watch_preset_changes()` for change signals and reads data uniformly via this command.

`ConfigEditModels` carries `ConfiguredModels.revision` and `ModelConfigEdit`. When only toggling the global policy mode, an already-open model menu can still save. If providers, Profiles, or the default Profile changed, Config rejects edits based on the stale revision; the TUI auto-refreshes the model list and waits for user confirmation before resubmitting. `SetHybridRoles` atomically updates `manager` and assigns or clears `worker`, rejecting models without tool calling. When adding preset models, `AddPresetModels` also carries the preset content revision and selected model IDs. Config checks the revision, resolves specs, validates the full candidate config, and checks whether disk files changed. Only modified files are replaced, each atomically via a same-directory temporary file. If a multi-file save fails mid-way, Config attempts to roll back already-replaced files that were not modified by another process. On success, it returns the updated model view.

`ConfigRefreshPresets` immediately checks the network and returns `PresetSyncStatus`. `ConfigReload` re-reads local config and caches. `ModelPresets.revision` increments only when candidate preset content changes; when only candidates or check status change, the runtime config revision stays unchanged. If an enabled model's capabilities, protocol, or URL change, the runtime config revision increments and `ConfigUpdated` is broadcast.

#### `ConfigListProfiles` (List Available Profile Summaries)

Allows `Gateway` or frontends to display the list of available `Profile`s and basic metadata (without sensitive credentials).

```text
ConfigListProfiles (Command)
└── (no parameters)
```

**Reply (`Result<Vec<ProfileSummary>, SystemError>`)**: Returns each registered `Profile`'s ID, bound `model_id`, `policy_mode`, `thinking_effort`, and default flag.

#### `ConfigReload` (Trigger Config Hot Reload)

Initiated by the control plane (e.g. CLI command or admin interface) to re-read local config files and run full validation.

```text
ConfigReload (Command)
└── (no parameters)
```

**Reply (`Result<ConfigReloadReply, ConfigReloadError>`)**:
- Success: Returns the new `revision` and list of `changed_sections`.
- Failure: Returns a readable validation/IO error reason **while guaranteeing the live in-memory config snapshot remains on the previous valid version**.

#### Section Read-Only Pulls and Runtime Policy Switching

- **Section Read-Only Pulls**: `ConfigGetPolicyRules`, `ConfigGetContextConfig`, `ConfigGetHybrid`, `ConfigGetSkillDirs`, and `ConfigGetMcpServers` allow `Policy`, `Context`, `Orchestrator`, `Skill`, and `MCP` respectively to pull their required section snapshots on demand when receiving `ConfigUpdated` or detecting a stale `config_revision`, without coupling to one another. `ConfigGetHybrid` returns the `HybridSnapshot` used to assign `Manager` / `Worker` roles when a new `Run` starts.
- **`ConfigSetPolicyMode`**: Initiated by the control plane / orchestrator to hot-update user-level `core.policy_mode` and broadcast `GlobalPolicyMode`.

#### Control-Plane Message Handling

- **`ShutdownSignal` (Priority Channel)**: Dispatched by `BusRuntime`; waits for any in-progress background reload task to finish, shuts down worker threads, and exits the main loop cleanly.

---

### 5.2 Outbound Events

| Event Name | Key Fields | Trigger & Semantics |
|---|---|---|
| **`ConfigUpdated`** | `revision: u64`, `changed_sections: Vec<ConfigSection>` | Broadcast after `ConfigReload` passes validation and atomically swaps the new snapshot, notifying relevant modules to pull new config on demand |
| **`GlobalPolicyMode`** | `mode: Option<PolicyMode>` | Broadcast when `core.policy_mode` changes via config reload or runtime switch |

`ConfigSection` covers:
`Core` | `Providers` | `Profiles` | `Policy` | `Context` | `Gateway` | `Extensions` | `Hybrid`

> **Hot-Reload Semantic Boundary & `revision` Self-Healing Reconciliation**: In-flight `Run`s keep the `ProfileSnapshot` acquired at start unchanged per [architecture.md](../architecture.md#L199); newly started `Run`s immediately use the latest config. In addition to subscribing to `ConfigUpdated`, `Model`, `Policy`, and `Context` compare the `config_revision` carried on `ProfileSnapshot` when receiving a new `Run` command—if their locally cached `revision` lags (even if a prior `ConfigUpdated` event was lost), they immediately trigger an on-demand pull to converge to the latest version.

---

## 6. Core Mechanisms

### 6.1 Startup Assembly and Strict Validation

Before `BusRuntime` is built at process startup (or as the first assembly step), `Config`'s loading pipeline is invoked synchronously to construct the initial state:

1. **File Path Resolution**: Locates the global config and companion files via `user_config_path` → `VELA_CORE_CONFIG` → OS native user config directory, plus the optional current workspace `<workspace>/.vela/core.toml`.
2. **Structural & Layered Validation**: Merges the 4 layers in order and enforces Section 2.2's "forbid `providers`, tighten-only" checks on project-level config.
3. **Cross-Field Reference & Capability Validation**:
   - `core.default_profile` must exist in `profiles`;
   - Each `Profile`'s `model_id` (if suffixed with `:provider_name`) must refer to a Provider and model defined in `providers`, catching typos at startup rather than at chat time;
   - If a `Profile` explicitly sets `model_options.thinking_effort`, the target model must support thinking, and when `supported_efforts` is non-empty it must include that level (`off` always requires explicit inclusion in the list);
   - Any `Profile` specifying `system_prompt_file` must successfully read valid UTF-8 text;
   - Each `[hybrid]` route (`manager` / `worker`) must resolve to a configured model with `tool_calling = true`. `manager` alone only redirects the default model; hybrid delegation activates when `worker` is set.
4. **Initial Snapshot Injection**: Injects the validated initial config directly into constructors of `Model`, `Policy`, `Session`, `Gateway`, etc., ensuring the system starts in a consistent state.

### 6.2 `ProfileId` Resolution and Default Fallback Rules

1. **Unspecified `profile_id` (`None`)**: Uses `core.default_profile` (if no custom Profile is defined in global config, a built-in `"default"` Profile with safe `WorkspaceAuto` and baseline limits is provided as fallback).
2. **Explicit `profile_id` (`Some(id)`)**: Exact lookup in `profiles[id]`; if not found, **strictly returns `SystemError::ProfileNotFound`**, never silently falling back to the default config.

### 6.3 Atomic Hot-Reload Swap and Change Diffing

When executing `ConfigReload`:
1. The background loader re-runs the full 4-layer merge, env var resolution, and all validation rules (including project-level security boundaries).
2. If a reload task is already running, concurrent requests are coalesced or queued to prevent out-of-order overwrites from rapid consecutive triggers.
3. Once the new snapshot is built, it is diffed section-by-section against the active `ConfigState` to produce `changed_sections`.
4. If validation fails, the partial result is discarded immediately and failure details are returned to the caller **without modifying the in-memory snapshot or sending `ConfigUpdated`**.
5. If validation passes and changes exist, the main loop thread atomically swaps `Arc<ConfigState>`, increments `revision`, and broadcasts `ConfigUpdated` to `Bus`.

---

## 7. Error Attribution and Observability Metrics

### 7.1 Error Attribution

| Scenario | Error Attribution | Handling |
|---|---|---|
| Explicitly requested `ProfileId` does not exist | Tier 2 `SystemError::ProfileNotFound` | Returned to `Orchestrator` to terminate the current `Run` and forwarded to the user by `Gateway` |
| Startup file syntax error, missing required field, invalid reference, or project-level privilege escalation | Fatal Startup Error | Prints exact location and reason during startup assembly and aborts startup |
| Runtime `ConfigReload` read or validation failure | Local management operation failure (`ConfigReloadError`) | Returns error details in reply while keeping the previous valid `ConfigState` active |

### 7.2 Runtime Observability Metrics

- **State & Revision**: Current active `revision`, loaded `Profile` count, enabled `Provider` count;
- **Loads & Changes**: Cumulative `ConfigReload` success/failure counts, timestamp of last successful reload, per-section change broadcast counts;
- **Query Performance**: `ConfigGetProfile` request count and main-loop handling latency statistics.
