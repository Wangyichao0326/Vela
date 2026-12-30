[English](config.md) | **中文**

# Config 模块详细设计

`files` 和 `shell` 是固定内置入口，不通过 Profile 开关裁剪。Profile 的 `tool_allowlist` 用于控制可选工具。

> 本文档是 [整体架构设计](../architecture.zh.md) 与 [公共消息契约与领域协议](../foundation/protocol.zh.md) 的配套模块详设，定义 Vela 配置与画像仓库（`Config`）的职责边界、分层合并与安全约束、数据结构、消息契约及原子热重载机制。

---

## 1. 模块定位与设计原则

`Config` 是 Vela 内核中管理全局运行参数、Provider 定义与命名 Agent Profile 的**唯一配置真相源（Single Source of Truth）**。它作为对等业务模块挂载于 `Bus` 之上，对外提供强类型、已校验的配置快照与变更通知。

### 职责边界

- **负责**：
  1. **分层加载与合并**：按固定优先级加载内置默认值、用户全局配置、项目工作区配置与环境变量/启动参数。
  2. **合法性校验与安全收紧**：在启动期与热重载时对语法、字段引用及项目级配置权限边界执行严格校验。
  3. **凭据解析与脱敏**：解析环境变量形式的 API Key（如 `api_key_env`），仅向授权消费方提供真实凭据，对其余查询与日志一律脱敏。
  4. **Profile 快照服务**：响应 `Orchestrator` 的 `ConfigGetProfile` 请求，返回供单轮 `Run` 冻结使用的 `ProfileSnapshot`。
  5. **原子热重载**：响应 `ConfigReload` 指令完成校验、原子切换与回滚保护，并向 `Bus` 广播轻量变更事件。
- **不负责**：
  - 不保存对话历史或会话态数据（归 `Session`）；
  - 不记录单会话运行时临时授权，如 `AllowForSession`（归 `Policy`）；
  - 不维护 HTTP 连接池或主动发起网络探测（归 `Model`）；
  - 不处理外部前端帧编解码（归 `Gateway`）；
  - 不内置文件系统自动监听（热更新通过 `ConfigReload` 指令触发）。

### 核心设计准则

1. **默认行为易懂、可预测**：配置优先级单一明确，显式指定的 `ProfileId` 若不存在直接返回 `ProfileNotFound`，绝不静默降级覆盖用户意图。
2. **项目隔离，只能收紧不能放宽**：不可信仓库中的项目级配置不得声明或修改 `providers`（防止篡改 `base_url` 或窃取凭据），也不得放宽用户全局设定的安全策略或工具范围。
3. **启动严格拦截，运行期安全回滚**：启动阶段配置不合法直接明确报错退出；运行期热重载若新配置校验失败，拒绝切换并保留上一版合法快照。
4. **敏感信息边界隔离**：`ConfigUpdated` 事件仅广播轻量的变更摘要（变更分区与版本号），不在公共事件流中夹带 API Key 等敏感字段，由需要完整配置的模块通过点对点 `Command` 定向拉取。

---

## 2. 分层加载与安全合并模型

Vela 统一采用 **TOML** 作为配置文件格式，按以下 **4 层优先级（从低到高，后者覆盖前者）** 完成合并：

```mermaid
flowchart LR
    L1["1. 内置默认值<br/>(代码兜底参数)"] --> L2["2. 用户全局配置<br/>跨平台默认路径 / VELA_CORE_CONFIG"]
    L2 --> L3["3. 项目工作区配置<br/>&lt;workspace&gt;/.vela/core.toml"]
    L3 --> L4["4. 启动参数与环境变量<br/>CLI Flags / VELA_* / 密钥 Env"]
    L4 --> Validate{"严格校验 + 安全边界检查"}
    Validate -->|"通过"| Snapshot["生成不可变 ConfigState (Arc + revision)"]
    Validate -->|"失败"| Reject["启动期报错退出 / 热重载保持旧快照"]
```

### 2.1 各层级定位

| 层级 | 默认位置 / 来源 | 典型用途 |
|---|---|---|
| **1. 内置默认值** | 编译期默认构造 | 提供 `max_steps`、默认超时、日志级别与基础 `default` Profile 兜底 |
| **2. 用户全局配置** | 按 OS 规范解析（支持 `VELA_CORE_CONFIG` 覆盖）：<br/>• Linux/Unix：`$XDG_CONFIG_HOME/vela/core.toml` → `~/.config/vela/core.toml`<br/>• macOS：`$XDG_CONFIG_HOME/vela/core.toml` → `~/Library/Application Support/vela/core.toml`<br/>• Windows：`%APPDATA%\vela\core.toml` | 个人偏好、账号、候选模板与上次选择，按下表分文件存放 |
| **3. 项目工作区配置** | `<workspace>/.vela/core.toml`（可选） | 针对当前仓库定制项目提示词、默认模型、裁剪可用工具或收紧权限 |
| **4. 启动参数与环境变量** | CLI 启动参数 / 环境变量 | 临时指定 `--profile`、工作区路径或注入环境变量密钥 |

#### 用户配置目录

运行 `vela --show-paths` 可以查看所有文件的实际路径。只有用户全局配置会读取配套文件，项目配置仍然只读 `.vela/core.toml`。

| 文件 | 内容 | 写入方式 |
|---|---|---|
| `core.toml` | `[core]`、个人 `[profiles.*]`、权限规则、搜索、混合委派路由（`[hybrid]`）、工具、会话和 `[models]` 的自动更新选项 | 手动编辑或用 `/policy` 修改全局权限模式。删除供应商或新增同名模型时，Vela 会按需修正受影响的模型引用 |
| `providers.toml` | `[providers.<实例名>]`，包括启用的模型和凭据来源 | 手动编辑或通过 `/provider` 管理 |
| `presets.toml` | `[[models.presets]]` 候选模板 | 仅在定制候选目录时手动创建，不能设置密钥 |
| `state.toml` | 上次选择的模型、逐模型思考强度、混合角色覆盖、Vela 生成的 Profile 及其路由 | Vela 自动维护。文件中不保存供应商密钥 |
| `cache/models.dev.json` 或 `cache/providers-*.json` | 远端元数据、检查时间和可选的签名预设 | 自动更新或手动刷新 |

`--core-config` 和 `VELA_CORE_CONFIG` 指定的主文件必须存在。若名称为 `core.toml`，配套文件采用上表的同目录路径。自定义文件名会保留完整前缀，例如 `work.toml` 对应 `work.toml.providers.toml`、`work.toml.presets.toml` 和 `work.toml.state.toml`。配套文件均可缺省。`--ignore-config` 启动时跳过这些 TOML 文件。

全局权限模式只保存在 `core.toml` 的 `[core]` 表中。用 `/policy` 切换模式会直接更新 `policy_mode`，重复选择已保存的值不会写文件。若未设置全局模式，则使用各 Profile 的权限模式。

模型选择在重启后保留。手动改变 `core.default_model` 或 `core.default_profile` 后，先前基于其他默认值保存的模型选择不再生效。项目配置、环境变量和启动参数仍按原层级合并。移走 `state.toml` 后重启会重置模型选择、思考强度和自动生成的 Profile，全局权限模式保持不变。保存的混合角色覆盖遵守同样的基准规则：每条覆盖都记录它保存时的 `core.toml` `[hybrid]` 取值，改动或删除该取值后覆盖随之失效。

每个文件只接受上表中列出的配置。运行 `vela --check-config` 可检查字段和文件位置。校验失败时，Vela 不会改写文件。

`vela --rebuild-config` 会备份并重置全部四个全局配置文件，包括供应商账号和已保存的选择。备份可能包含明文密钥，请妥善保管。

### 2.2 项目级配置安全边界（只收紧、不放宽）

为避免打开第三方代码仓库时被恶意 `.vela/core.toml` 越权提权或盗取凭据，合并第 3 层时强制执行以下三条校验规则——**任一违反均直接判定为配置校验失败并报错（附带字段路径），不静默忽略**：

1. **供应商、全局策略与扩展由用户管理**。项目配置禁止定义 `[providers]`（该节仅属于用户全局 `providers.toml`）、`[models]`、`[web_search]`、`[hybrid]`、`core.policy_mode`、`extensions.skill_dirs` 及 `extensions.mcp_servers`，可通过 `core.default_model` 选择已有模型。
2. **`PolicyMode` 只能收紧，不能放宽**：
   - 严格度排序为：`Interactive`（最严） > `WorkspaceAuto` > `FullAuto`（最宽）。
   - 若项目级配置为某 Profile（或全局默认策略）指定的 `PolicyMode` 宽松于用户全局有效值（如全局为 `Interactive`，项目写为 `FullAuto`），直接校验拒绝。
3. **`ToolFilter` 只做收紧合并**：
   - 当全局配置与项目级配置同时限制可用工具时，合并结果取更严格交集：项目级可追加 `Deny` 项，或在全局 `Allow` 集合内进一步缩小子集；禁止通过项目级配置重新放开全局已被禁用或未在全局 `Allow` 白名单内的工具。

### 2.3 敏感凭据解析与脱敏

- **推荐环境变量引用**：`providers` 优先通过 `api_key_env = "OPENAI_API_KEY"`（或 `api_key = "env:OPENAI_API_KEY"`）声明密钥，在内存构建快照时从进程环境读取真实值。
- **支持本地明文兜底**：允许个人全局配置在调试时直接填写 `api_key`，但配置加载后在内存结构中将其包装为不可直接打印的密文类型（`SecretString`）。
- **全链路脱敏**：任何只读诊断查询（面向 `Gateway` 或日志打印）中，所有密钥字段统一脱敏展示为 `"***"`（或仅保留前缀状态标识如 `"env:OPENAI_API_KEY (loaded)"`）。

### 2.4 层间字段级合并规则

4 层配置从低到高合并时遵循以下明确语义，避免数组或同名表覆盖产生歧义：

1. **Struct / TOML Table（如 `[core]`、`[context]`、`profiles.<id>`）**：按**字段级递归深合并**。同名 `Profile` 在项目层只覆盖显式声明的字段（如仅改 `model_id` 或 `max_steps`），未声明字段继续继承用户全局层定义。
2. **常规数组（如 `providers.<name>.models`、`model_options.stop_sequences`）**：高层直接**整表替换**低层同名数组，不做隐式去重拼接。
3. **安全约束数组与过滤器**：
   - `policy.deny`（静态禁止规则）：第 3 层项目配置与第 2 层全局配置合并时执行**并集追加（Append）**，确保项目级只能收紧黑名单；
   - `ProfileConfig.tool_allowlist`：按 2.2 节执行**只收紧交集**（项目层追加 `Deny` 项，或在全局 `Allow` 集合内收窄）。
4. **`system_prompt` 与 `system_prompt_file` 组合规则**：
   - 若同层或合并后仅设置其一，直接使用对应文本；
   - 若两者同时存在，统一按 **`<system_prompt_file 内容> + "\n\n" + <system_prompt>`** 拼接（文件内容作为基础系统提示词，内联字段作为补充指令）；
   - 若更高优先级层显式配置了 `system_prompt` 或 `system_prompt_file`，按字段覆盖低层对应字段后再执行上述组合。
   - 合并后的提示词有内容时，完整替换内置默认提示词。两项均未设置，或合并后的文本为空或仅含空白时，使用内置默认提示词。

---

## 3. 配置结构与数据模型

内部配置仓库 `ConfigState` 按消费模块拆分为正交区块，外部未声明的可选区块均回落到安全默认值：

```text
ConfigState
├── revision: u64                              // 运行配置发生变化时递增
├── model_settings: ModelSettings             // 用户级预设与自动更新设置
├── core: CoreConfig
│   ├── default_profile: ProfileId             // 未显式传 profile_id 时使用，默认 "default"
│   ├── subagent_profile: Option<ProfileId>    // 单层只读 SubAgent 的基础 Profile（缺省沿用父会话设置，排除 `system_prompt`。只有独立的 Profile 可追加子会话指令）
│   ├── max_concurrent_subagents_per_step: u32 // 单步内允许同时活跃的 SubAgent 上限（默认 4，超出在步内队列滚动拉起）
│   ├── max_active_runs: u32                   // Orchestrator 全局同时活跃 Run 总上限（默认 32）
│   ├── policy_mode: Option<PolicyMode>        // 用户级权限模式，支持 interactive、workspace_auto、full_auto；未配置时回落到 Profile 模式（内置默认 workspace_auto）
│   └── log_level: String
├── providers: HashMap<String, ProviderConfig> // 供 Model 使用
│   └── ProviderConfig
│       ├── protocols: ProviderProtocols       // 默认协议、支持范围、协议变体、模型规则
│       ├── base_url: String
│       ├── api_key: Option<SecretString>      // 由 api_key_env 或内联配置解析得到
│       ├── models: Vec<ModelSpec>             // 该 Provider 声明的模型规格与能力清单
│       │   └── ModelSpec
│       │       ├── id: String                 // 模型本名（如 "claude-sonnet-4-5"）
│       │       ├── display_name: Option<String>
│       │       ├── protocol: ModelProtocol      // 解析后的模型协议
│       │       └── capabilities: ModelCapabilities // 流式/工具/思考强度/多模态/上下文窗口
│       ├── timeout_secs: u64
│       ├── max_retries: u32
│       ├── max_concurrent_requests: Option<u32> // 单 Provider 最大在途并发推理请求数（防止并行 SubAgent 压垮上游配额）
│       └── max_queued_requests: Option<u32>     // 单 Provider 有界等待队列上限（默认 64；队列满时快速失败）
├── profiles: HashMap<ProfileId, ProfileConfig>
│   └── ProfileConfig
│       ├── system_prompt: String              // 合并后的内联系统提示词
│       ├── system_prompt_file: Option<PathBuf>// 外部 Markdown/文本提示词文件路径（与内联二选一或拼接）
│       ├── model_id: String                   // 模型本名或 "model_name:provider_name"
│       ├── tool_allowlist: ToolFilter         // All | Allow(Vec<String>) | Deny(Vec<String>)
│       ├── policy_mode: PolicyMode            // Interactive | WorkspaceAuto | FullAuto
│       ├── max_steps: u32                     // 单轮最大模型推理步数（默认 256）
│       └── model_options: ModelOptions        // temperature, max_tokens, top_p, stop_sequences, thinking_effort
├── policy: PolicyStaticConfig                 // 供 Policy 使用（静态 Allow/Deny 规则表、工作区边界）
├── context: ContextConfig                     // 供 Context 使用（上下文预算、触发摘要阈值等）
├── session: SessionConfig                     // 供 Session 使用（存储后端类型、目录路径等）
├── gateway: GatewayConfig                     // 供 Gateway 使用（监听地址、单帧上限等）
├── web_search: WebSearchConfig                // 供 Tool/Model 使用（托管/工具搜索模式与路由）
├── hybrid: HybridSnapshot                     // 供 Orchestrator 使用（解析后的 manager/worker 路由与能力元数据）
└── extensions: ExtensionsConfig               // 技能目录（skill_dirs）、MCP 服务声明与工具超时（default 30_000ms / max 7_200_000ms）
```

> **提示词加载说明**：当 `ProfileConfig` 配置了 `system_prompt_file`（相对路径以所在配置文件目录为基准解析，并禁止逃逸到不合法路径外）时，`Config` 在校验与生成 `ConfigState` 阶段即读取文件内容，并按 2.4 节规则与 `system_prompt` 合成为最终的 `system_prompt: String`；这样 `Orchestrator` 拿到的 `ProfileSnapshot` 已是纯内存字符串，运行时无需再碰磁盘。
>
> **模型能力声明说明**：
> - [`ModelCapabilities`](../foundation/protocol.zh.md#54-模型调用可见性与配置快照) 统一声明流式输出、工具、结构化输出、思考、模态、Token 上限和托管搜索。输入至少包含文本，输出仅支持文本。窗口和输出上限都必须为正数，输出上限不能超过窗口。
> - `state.toml` 的 `[thinking_efforts.<name>]` 以模型 ID 为键，覆盖对应 Profile 的请求强度。`"default"` 使用上游默认设置，`"off"` 显式关闭思考。
> - DeepSeek 使用 `dialect = "deepseek"`。带工具的请求会回传历史推理内容，历史遮罩保留这些内容。可配置强度为 `low`、`high` 和 `max`。

### 模型配置与能力继承

在 `providers.toml` 里添加一个账号并启用模型。

```toml
# providers.toml
[providers.work]
preset = "openai"
api_key_env = "OPENAI_API_KEY"
models = ["gpt-6.3-astra"]
```

如需固定启动默认值或关闭预设自动更新，再编辑 `core.toml`。

```toml
[core]
default_model = "work/gpt-6.3-astra"

[models]
auto_update = false
```

- `work` 是实例名。`preset` 从[内置模板](../../crates/vela-config/presets/models.toml)补全协议和地址。自定义供应商至少要填写 `default_protocol` 和 `base_url`。密钥或环境变量引用始终由用户配置。
- `models` 列出实际启用的模型。字符串和表项使用相同的解析过程。匹配内置预设、协议策略和完整模型 ID 时，模型可以继承模板的显示名、协议和能力，最后应用用户的显式设置。
- `messages`、`generate_content` 以及 `deepseek` 变体默认保留历史推理，可用 `capabilities.preserve_thinking = false` 关闭。嵌套表逐字段合并，数组整体替换。`thinking.supported = false` 清除继承的档位和默认强度。
- 选择器添加预设模型时，保存模型 ID 和用户相对当前预设的差异。运行时按内置模板、models.dev 元数据、经验证的发布修正、`providers.toml` 显式字段的顺序合并。后者优先。`presets.toml` 只定制选择器，用户选择时保存相应的自定义差异。
- `core.default_model` 仅按第一个 `/` 分隔实例和模型，例如 `router/anthropic/claude:latest`。Profile 显式指定的 `model_id` 优先，未指定时继承默认模型。若省略 `default_model`，内置默认 Profile 沿用首个可用模型的规则。菜单添加供应商模型可能改变排序时，Vela 将原来的默认路由记在 `state.toml` 中。Profile 中使用 `模型名:供应商` 指定模型路由。

#### 供应商协议与模型路由

`default_protocol` 可选 `chat_completions`、`responses`、`messages` 或 `generate_content`。`supported_protocols` 省略时只允许默认协议，显式列表必须包含默认协议且不能重复。`dialect` 默认为 `standard`，`deepseek` 只适用于 Chat Completions 和 Responses。显式填写 `default_protocol` 时按新声明建立完整策略，省略该字段时可以单独覆盖继承的协议列表、变体或规则。

同一个模型 ID 可以在不同网关上使用不同协议。下面的两个实例共用模型名，各自使用独立的凭据和连接池。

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

OpenCode Go（`opencode-go`）使用 Chat Completions。OpenCode Zen（`opencode`）使用独立的 [OpenAI 兼容端点](https://opencode.ai/docs/console/api/inference/)，`gpt-` 和 `grok-` 前缀走 Responses，其他内置模型走 Chat Completions。Zen 只列出适用于该端点的精选模型，避免从混合目录导入专用客户端或其他端点的模型。

Command Code 的 `claude-` 前缀匹配 Messages，其他模型默认走 Chat Completions。手写配置、内置模板和远端新增候选都遵循以下顺序。

1. 模型显式声明的 `protocol` 优先，其次是完整 ID 匹配的预设模型协议。
2. 在当前供应商的 `model_rules` 中按完整 ID 区分大小写，选取匹配的最长 `id_prefix`。前缀必须非空且不能重复。
3. 未匹配时使用 `default_protocol`。规则和模型指定的协议都必须在支持列表中。
4. 按最终协议和变体初始化能力。切换协议会重新计算思考保留和强度范围，并清除原协议的托管搜索默认值。models.dev 只补充模型元数据，用户显式能力覆盖最后生效。

Vela 侧的思考强度范围由所选协议的编码器决定：标准 Chat Completions 与 Responses 为 `minimal`、`low`、`medium`、`high`、`xhigh`、`max`，Messages 为 `low`、`medium`、`high`、`xhigh`、`max`，GenerateContent 为 `minimal`、`low`、`medium`、`high`、`xhigh`、`max`（`xhigh` 与 `max` 均编码为 `XHIGH`），DeepSeek 变体为 `low`、`high`、`max`。声明超出该范围的档位会在加载时被拒绝；网关是否接受某一档仍取决于上游实际能力。

`capabilities.thinking_mode` 控制推理参数的编码。`default` 使用协议默认的强度或等级，`budget` 让 Messages 或 GenerateContent 使用 Token 预算，`interleaved_budget` 让 Messages 在有工具时额外请求交错思考。前缀规则也可指定 `thinking_mode`。模型显式切换到其他协议时，该规则的编码模式不再生效。

#### 关闭思考

仅在模型和服务商都允许关闭思考时，将 `"off"` 加入 `capabilities.thinking.supported_efforts`。只提供开关的模型可填 `["off"]`。在 `/model` 菜单里选择「关闭」或在 Profile 中设置 `model_options.thinking_effort = "off"` 即可使用。将 `thinking.supported` 设为 `false` 表示模型没有思考能力，界面会隐藏整个菜单。

内置模板和 models.dev 的 `reasoning_options` 共同决定能否关闭。目录中的 `toggle` 或强度值 `none`、`off` 都能启用该选项。仅有 `minimal`、预算或 `reasoning = true` 不足以启用。远端明确声明 `reasoning = false` 时清除所有选项，用户显式覆盖仍然优先。

供应商的 `default_thinking_mode` 只作用于默认协议。可以用前缀规则或单个模型的 `thinking_mode` 覆盖编码方式。编码方式本身不会添加 `off` 选项。

| 接口 | 关闭思考时发送的参数 |
| --- | --- |
| 标准 Chat Completions | `reasoning_effort = "none"` |
| DeepSeek Chat 或 `thinking_type` | `thinking.type = "disabled"` |
| Chat 的 `enable_thinking` / `reasoning_enabled` | 分别发送 `enable_thinking = false` / `reasoning.enabled = false` |
| Responses | `reasoning.effort = "none"` |
| Messages | `thinking.type = "disabled"` |
| GenerateContent | `thinkingBudget = 0`，Gemma 4 的 `binary_level` 使用 `thinkingLevel = "MINIMAL"` |

#### 托管联网搜索

`capabilities.hosted_web_search` 是布尔值，默认 `false`。当前支持 OpenAI 和 DeepSeek 的 Responses、DeepSeek 的 Chat Completions、Anthropic 的 Messages 以及 Gemini 的 GenerateContent。内置 Anthropic 和 Gemini 官方模型模板已启用该能力。自定义 Gemini 模型需支持 Google Search 与本地函数同时使用。给不支持的协议声明搜索能力会导致配置校验失败。下例中 `deepseek-v4-pro` 关闭搜索后仍继承模板的 Responses 协议。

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

只有发往对应官方 HTTPS 端点的用户请求或已授权的搜索工具请求才可使用托管搜索。Anthropic 使用 `api.anthropic.com`，Gemini 使用 `generativelanguage.googleapis.com`。代理或不受支持的路径会触发警告，保留配置的主机与协议并省略搜索工具。启用后由模型自行决定是否搜索和如何搜索。models.dev 的远端数据无权更改协议或搜索能力。

#### 模型定价

`capabilities.pricing` 是可选的每百万 Token 美元定价，用于估算请求花费：`input` 与 `output` 必填，`cache_read` 与 `cache_write` 可选，缺省时回退到 `input` 单价。models.dev 收录的模型会继承其 `cost` 元数据；远端记录格式错误时只丢弃定价，不会丢弃模型本身。本地或网关模型没有目录条目时可直接手写该表。定价是整体替换的原子记录：本地 `pricing` 表会完整替换继承的单价，不会混入远端缓存单价。花费仅为观测用的估算值，不影响路由与计费。

```toml
# providers.toml
[providers.local]
default_protocol = "chat_completions"
base_url = "http://localhost:8080/v1"
models = [
  { id = "local:7b", capabilities = { pricing = { input = 0.2, output = 0.8, cache_read = 0.02 } } },
]
```

#### 将联网搜索作为工具使用

在用户全局 `core.toml` 中设置 `[web_search]`。项目配置不能修改搜索路由。以下示例使用名为 `cloud` 的 DeepSeek 供应商，已有供应商时直接在 `model` 中填写对应的 `模型 ID:供应商名称` 即可。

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

| 模式 | 主模型可用的搜索能力 |
|---|---|
| `tool`（默认） | 主模型通过 `web_search` 发起隔离搜索子请求，并关闭主请求的原生搜索。未指定 `model` 时，仅在当前会话模型声明 `hosted_web_search = true` 且命中官方端点时使用该模型（不会跨供应商转发）。主模型需要支持函数调用，白名单需要允许 `web_search` |
| `hosted` | 保留主模型的原生托管搜索（受 `tool_allowlist` 中的 `web_search` 控制） |
| `off` | 禁用内置搜索函数和原生托管搜索，不影响其他网络工具 |

`tool` 模式下 `model` 可省略：省略时仅在当前会话模型符合条件时使用该模型；若显式指定，则要求是已配置且声明 `hosted_web_search = true` 的 `model:provider`。路由未通过官方端点校验时不会注册工具，也不会自动切换供应商。`timeout_ms` 可省略，默认 60 秒，必须大于零且不超过 `extensions.max_tool_timeout_ms`。配置重载后，Model 更新可用后端，Tool 刷新工具列表。

每次工具调用会把查询词发给搜索模型，产生独立的模型请求和费用。默认策略下，`Interactive` 和 `WorkspaceAuto` 会请求确认，`FullAuto` 可自动执行。可用 `tool:web_search` 设置显式允许或拒绝规则。切回 `hosted` 或 `off` 时只需保留 `mode` 字段。

#### 混合多模型委派

`[hybrid]` 只存在于用户全局 `core.toml`；项目配置声明它会直接校验失败。混合模式没有单独开关，只要配置了 `worker` 即激活：

```toml
# core.toml
[hybrid]
manager = "work/gpt-6.3-astra"  # 可选：主会话模型
worker = "cloud/deepseek-flash" # 可选：委派执行模型（worker 工具）
```

| 字段 | 角色 | 说明 |
|---|---|---|
| `manager` | 主会话模型（`Manager`） | 可选。优先于 `core.default_model`，除非默认模型已由更高优先级来源显式选定：CLI `--model`、选择器保存的选择，或工作区 `.vela/core.toml` 的 `core.default_model` |
| `worker` | 委派执行模型（`worker` 工具） | 支持 `mode: "read_only" \| "write"`、可选 `resume: "<agent_id>"` 续聊原调研子会话，以及可选的单次 `thinking_effort`。全新 `read_only` 调用可并行，`write` 或 `resume` 相对于父会话的串行工具逐个执行（见 [orchestrator.zh.md](orchestrator.zh.md)） |

- 取值格式为 `provider/model`，必须解析到已配置且 `tool_calling = true` 的模型；路由无效或不存在时校验失败并报出对应字段路径（`hybrid.manager` 或 `hybrid.worker`）。
- `Manager` 沿用其目标模型在 `state.toml` `[thinking_efforts]` 中保存的思考强度。`Worker` 在 Manager 未指定 `thinking_effort` 时默认走供应商自动档（`None`）；传入时由 Orchestrator 按 `ThinkingCapability` 校验，若模型档位更窄则收敛至最接近档位（平距取低）。
- 从模型菜单保存的角色编辑（`ModelConfigEdit::SetHybridRoles { manager, worker }`）会更新 `manager` 对应的 `core.default_model`，并将 `worker` 覆盖存入 `state.toml`（记录 `configured_worker` 基准值）。修改该基准值、清空角色或删除供应商时，覆盖会失效或随之重绑；指向已不存在模型的覆盖回退到 `core.toml` 取值。把角色设为 `core.toml` 已声明的同一路由时不会写入覆盖。
- `ConfigState.hybrid` 持有解析后的路由（`HybridSnapshot`）；`ConfigGetHybrid` 与 `ConfiguredModels.hybrid` 以不含凭据的 `provider/model` 字符串向前端暴露同样的信息。

#### 自定义候选模板

在 `presets.toml` 中添加的 `[[models.presets]]` 只影响添加模型时的候选项。按供应商 ID 和完整模型 ID 匹配，用户字段优先于远端元数据和内置值。数组整体替换，`hidden = true` 隐藏对应条目。更换协议策略后，内置模型列表不再继承，远端候选按本地新策略解析。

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

自定义模板需要默认协议和 HTTP(S) 地址。在 `/model` 中添加供应商时，选择器把自定义协议策略写入实例。自定义供应商的地址与协议保存在账号文件中。删除缓存后，依赖内置预设的实例在下次启动时将先使用内置默认值。模板可建议 `api_key_env`，禁止保存密钥或含凭据的 URL。改动地址会清除继承的密钥变量建议。

手动添加模型时，多协议供应商会显示协议选项。保留“自动”可使用内置模型声明、前缀规则和默认协议，也可以直接选定供应商支持的协议。切换协议会清除新协议不支持的思考档位。

#### 自动检查与缓存

启动时读取内置模板、用户配置和用户配置目录下的预设缓存，无需等待网络。默认每 24 小时检查一次，允许 1 至 8760 小时。缺失或过期的缓存约在启动 5 秒后触发检查，失败约一小时后重试。没有配置目录时仅支持手动更新，结果留在内存中。

`remote.rs` 向 models.dev 发条件 GET，使用 ETag 和 Last-Modified，不发送供应商凭据或跟随重定向。连接、读空闲和总超时分别为 5、10 和 90 秒，解压后最多 32 MiB。`models_dev.rs` 按内置和用户预设中的 `remote_id` 映射模型元数据。新增缓存未涵盖的目录 ID 后，下一次刷新会重新下载目录。models.dev 不能修改协议、端点、搜索权限或鉴权变量。新模型需要支持工具调用、文本输入输出、提供上下文长度且未弃用。

用户可以在 `/provider` 中选择「更新供应商和模型预设」立即检查。新模型不会自动启用。已有账号只更新未显式覆盖的字段。上次目录中出现过的已启用模型若从远端目录消失，会保留最近一次的模型信息并标记为已弃用。标记不代表上游仍能响应，Vela 不会自动改用另一个计费模型。

刷新只针对已加载的账号重新解析，无需重新读取工作区配置。更新与已保存的思考强度、搜索配置等冲突时，保留上次有效快照和缓存。校验通过后原子替换缓存，生效的供应商发生变化才广播 `ConfigUpdated`。刷新不会写入任何用户 TOML 文件。默认缓存为 `cache/models.dev.json`，开启签名源后按地址和公钥区分 `cache/providers-*.json`。离线启动重新验签。缓存损坏时先用内置模板，尚未缓存的远端模型可能缺少能力信息。

#### 部署供应商签名更新

部署者维护一个 HTTPS 静态 JSON 文件即可。发布内容是相对于当前内置目录的完整修正集合，每次发布使用递增的 `revision`。同一个版本号只能重复发布相同内容。需要撤回某次修正时，用更高版本号发布去掉该修正的集合。清空全部修正可在顶层使用 `providers = []`。

1. 在发布机上生成一次 Ed25519 签名密钥。将下面的路径替换为仓库之外、仅发布者可访问的路径。命令只输出 Base64 公钥，私钥留在发布机。

   ```sh
   cargo run -p vela-config --example preset_release -- keygen /secure/vela.pk8
   ```

2. 准备 `release.toml`。下例展示两个现有供应商的路径和路由规则。`model_rules` 会整体替换，需列出应保留的全部规则。模型按完整 ID 修正，`hidden = true` 在签名文件里表示弃用该模型。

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

3. 校验、签名并将生成的 JSON 发布至固定地址。工具拒绝覆盖已有输出文件。每次可指定新的输出文件名，服务端路径保持不变。

   ```sh
   cargo run -p vela-config --example preset_release -- sign /secure/vela.pk8 release.toml providers-1.json
   ```

4. 在 Vela 部署环境中设置 `VELA_PRESET_URL` 和 `VELA_PRESET_PUBLIC_KEY`，分别为 HTTPS 文件地址和第 1 步打印的公钥值。进程启动时读取这两个变量，用户和项目 TOML 均不能指定信任源。未设置时只同步 models.dev。只设置一个变量或格式错误会报告配置错误。

客户端对 JSON 的 `payload` 字符串按 UTF-8 原样验签，`signature` 使用标准 Base64 编码。响应上限为 1 MiB，下载不跟随重定向。客户端拒绝低于本地已验证缓存版本的发布。校验两个来源时，若其中一个网络请求失败，另一个可以复用失败来源的上次有效数据，界面会报告错误并安排重试。

签名文件只能修正已有且可用的内置供应商。可以更改原 HTTPS 站点内的路径、已支持的协议、模型路由规则和能力。不能改变域名、端口、鉴权变量、模型发现源或加载新代码。换域名需要另行建立信任，新协议需要实现适配器。发布修正不包含密钥。

---

## 4. 内部架构与非阻塞模型

按照 [bus.md](../foundation/bus.zh.md) 准则，`Config` 独占一个 OS 线程与双通道邮箱，主循环严禁阻塞在磁盘 IO 上：

```mermaid
flowchart LR
    Bus["Bus 双通道邮箱"] -->|"优先通道: Shutdown"| Loop["Config 主循环线程"]
    Bus -->|"普通通道: ConfigGetProfile / ConfigReload / ..."| Loop

    Loop -->|"只读查询 (微秒级内存读取)"| Snap["当前合法快照: Arc&lt;ConfigState&gt;"]
    Loop -->|"收到 ConfigReload 派发异步/后台任务"| Loader["后台加载与校验器 (文件读取 + TOML 解析 + 安全检查)"]
    Loop -->|"运行配置变化时切换快照"| Snap
    Loader -->|"通过内部结果通道通知主循环"| Loop
    Loop -->|"回信 Reply + 广播 ConfigUpdated"| BusOut["BusHandle"]
```

各内部组件职责：

| 组件 | 定位与职责 | 并发与线程边界 |
|---|---|---|
| **主循环线程** | 消费 `Bus` 消息；基于内存中的 `Arc<ConfigState>` 极速响应各类只读 `Command`；协调重载任务并在重载成功后发布 `ConfigUpdated` | 独占 `Bus` 邮箱消费端，单次处理微秒级返回 |
| **`ConfigState` 快照** | 保存已完成分层合并、环境变量解析与外部提示词读取的不可变完整配置 | 不可变结构，通过 `Arc` 切换，无锁读 |
| **`ConfigWorker`** | 串行执行本地重载与事务写入，合并并发的预设刷新请求，管理远端缓存 | 专用线程运行单线程 Tokio，在 HTTP 等待期间继续响应本地事务和关机 |
| **`Arc<ModelPresets>` 和 `PresetSyncStatus`** | 保存候选模板和同步进度 | Config 主循环按结果更新，通过 `watch_preset_changes()` 通知前端重新查询 |

---

## 5. 消息契约（Command 与 Event）

按照 [protocol.md](../foundation/protocol.zh.md) 的能力微契约原则，本节定义由 `Config` 拥有并处理的入站 `Command` 与出站 `Event`。

### 5.1 入站 Command

#### `ConfigGetProfile`（获取运行画像快照）

由 `Orchestrator` 在 `RunStart` 时调用，用于冻结本轮执行的 `ProfileSnapshot`。

```text
ConfigGetProfile (Command)
└── profile_id: Option<ProfileId>   // 为 None 时解析为 core.default_profile
```

**回信（`Result<ProfileSnapshot, SystemError>`）**：
- 命中则返回构造好的 `ProfileSnapshot`（包含 `profile_id`、`config_revision`、`system_prompt`、`model_id`、`tool_allowlist`、`policy_mode`、`max_steps`、`model_options`）。
- 当显式传入的 `profile_id` 未注册（或 `default_profile` 也不存在）时，返回 `SystemError::ProfileNotFound`。

#### `ConfigGetProviders`（获取 Provider 配置快照）

由 `Model` 在收到 `ConfigUpdated`（包含 `Providers` 分区变更）后调用，按需拉取包含有效鉴权凭据的最新 Provider 配置映射。

```text
ConfigGetProviders (Command)
└── (无入参)
```

**回信（`Result<ProviderSnapshot, SystemError>`）**：返回带 `revision` 与脱敏前真实运行凭据的 `HashMap<String, ProviderConfig>`（仅供内部核心能力契约调用）。

#### `ConfigGetModels`、`ConfigEditModels` 与 `ConfigRefreshPresets`

`ConfigGetModels` 返回不含凭据的 `ConfiguredModels`，包含供应商实例、预设关联、模型路由、Profile、全局权限模式、候选模板和同步状态。TUI 订阅 `VelaCore::watch_preset_changes()` 获取变化信号，统一通过该命令读取数据。

`ConfigEditModels` 携带 `ConfiguredModels.revision` 和 `ModelConfigEdit`。仅切换全局权限模式时，已打开的模型菜单仍可保存。供应商、Profile 或默认 Profile 发生变化后，Config 会拒绝基于旧版本的编辑。TUI 自动刷新模型列表，等待用户确认后再提交。`SetHybridRoles` 原子更新 `manager` 并分配或清除 `worker`，同时拒绝不支持工具调用的模型。添加预设模型时，`AddPresetModels` 还携带模板内容版本和所选模型 ID。Config 检查版本、解析规格、校验完整的候选配置并检查磁盘文件是否发生变化。只替换有改动的文件，每个文件通过同目录临时文件原子替换。跨文件保存中途出错时，尝试回滚已替换且未被其他进程改动的文件。保存成功后返回更新的模型视图。

`ConfigRefreshPresets` 立即联网检查并返回 `PresetSyncStatus`。`ConfigReload` 重读本地配置和缓存。只有候选模板内容变化时才递增 `ModelPresets.revision`。仅候选项或检查状态变化时，运行配置版本保持不变。若已启用的模型能力、协议或地址变化，运行配置版本递增并广播 `ConfigUpdated`。

#### `ConfigListProfiles`（列出可用画像摘要）

供 `Gateway` 或前端展示当前可用的 `Profile` 列表及基础信息（不含敏感凭据）。

```text
ConfigListProfiles (Command)
└── (无入参)
```

**回信（`Result<Vec<ProfileSummary>, SystemError>`）**：返回所有已注册 `Profile` 的标识、绑定 `model_id`、`policy_mode`、`thinking_effort` 与默认标记。

#### `ConfigReload`（触发配置热重载）

由控制面（如 CLI 命令或管理接口）发起，触发重新读取本地配置文件并执行完整校验。

```text
ConfigReload (Command)
└── (无入参)
```

**回信（`Result<ConfigReloadReply, ConfigReloadError>`）**：
- 成功：返回新版本号 `revision` 及发生变化的分区清单 `changed_sections`。
- 失败：返回可读的校验/IO 错误原因，**同时保证线上运行的配置快照保持上一合法版本不变**。

#### 分区只读拉取与运行期策略切换

- **分区只读拉取**：`ConfigGetPolicyRules`、`ConfigGetContextConfig`、`ConfigGetHybrid`、`ConfigGetSkillDirs`、`ConfigGetMcpServers` 分别供 `Policy`、`Context`、`Orchestrator`、`Skill`、`MCP` 在收到 `ConfigUpdated` 或检测到 `config_revision` 落后时按需拉取各自所需分区快照，彼此不耦合。`ConfigGetHybrid` 返回新 `Run` 启动时用来分配 `Manager` / `Worker` 角色的 `HybridSnapshot`。
- **`ConfigSetPolicyMode`**：由控制面/编排器发起，热更新用户级 `core.policy_mode` 并广播 `GlobalPolicyMode` 事件。

#### 控制面消息响应

- **`ShutdownSignal`（优先通道）**：由 `BusRuntime` 下发，等待进行中的后台重载任务收尾（若有）后，关闭工作线程并安全退出主循环。

---

### 5.2 出站 Event

| 事件名称 | 核心字段 | 触发时机与语义 |
|---|---|---|
| **`ConfigUpdated`** | `revision: u64`, `changed_sections: Vec<ConfigSection>` | `ConfigReload` 校验通过并原子切换新快照后广播，通知相关模块按需拉取新配置 |
| **`GlobalPolicyMode`** | `mode: Option<PolicyMode>` | `core.policy_mode` 通过配置变更或运行时切换后广播 |

其中 `ConfigSection` 枚举覆盖：
`Core` | `Providers` | `Profiles` | `Policy` | `Context` | `Gateway` | `Extensions` | `Hybrid`

> **热更新语义边界与 `revision` 对账自愈**：正在进行中的 `Run` 依据 [architecture.md](../architecture.zh.md#L199) 保持启动时拿到的 `ProfileSnapshot` 不变；新发起的 `Run` 立即使用最新配置。`Model`、`Policy`、`Context` 除了订阅 `ConfigUpdated` 主动拉取外，还会在收到新 `Run` 的指令时比对随 `ProfileSnapshot` 透传的 `config_revision`——若本地缓存的 `revision` 落后（即使此前 `ConfigUpdated` 事件丢失），立即触发一次按需拉取，确保最终收敛到最新版本。

---

## 6. 核心机制详设

### 6.1 启动装配与严格校验

在进程启动建立 `BusRuntime` 之前（或装配首步），同步调用 `Config` 的加载流程完成初始状态构建：

1. **文件路径解析**：按 `user_config_path` → `VELA_CORE_CONFIG` → OS 原生用户配置目录定位全局配置及其配套文件，并定位（可选）当前工作区 `<workspace>/.vela/core.toml`。
2. **结构与分层校验**：依次合并 4 层配置，对项目级配置执行 2.2 节的“禁用 `providers`、只收紧不放宽”检查。
3. **跨字段引用与能力校验**：
   - `core.default_profile` 必须存在于 `profiles` 中；
   - 每个 `Profile` 指定的 `model_id`（若含 `:provider_name` 后缀）所指向的 Provider 及对应模型必须已在 `providers` 中定义，避免等到用户发起对话时才发现配错了名字；
   - 若 `Profile` 在 `model_options.thinking_effort` 中显式指定了思考强度，目标模型必须支持思考，且当 `supported_efforts` 非空时必须包含该档位。`off` 始终要求列表中明确包含该选项。
   - 指定了 `system_prompt_file` 的 Profile 必须能成功读取到合法 UTF-8 文本；
   - `[hybrid]` 的每个路由（`manager` / `worker`）必须解析到已配置且 `tool_calling = true` 的模型。仅配置 `manager` 只改写默认模型；配置了 `worker` 才会激活混合委派。
4. **初始快照注入**：将经过校验的初始配置直接注入 `Model`、`Policy`、`Session`、`Gateway` 等模块的构造器，确保系统拉起即处于一致状态。

### 6.2 `ProfileId` 解析与默认回退规则

1. **未指定 `profile_id`（`None`）**：使用 `core.default_profile`（若全局配置未定义任何自定义 Profile，系统内置一个采用安全默认值 `WorkspaceAuto` 与基础限制的 `"default"` Profile 兜底）。
2. **显式指定 `profile_id`（`Some(id)`）**：精确匹配 `profiles[id]`；若未找到，**严格返回 `SystemError::ProfileNotFound`**，绝不隐式回退到默认配置。

### 6.3 热重载原子切换与变更扩散（Diff）

执行 `ConfigReload` 时：
1. 后台加载器重新执行完整的 4 层合并、环境变量解析与全部校验规则（包含项目级安全边界）。
2. 若存在已有加载任务正在运行，采用并发合并或排队防重入，防止短时间连续触发造成新旧覆盖乱序。
3. 新快照构建完成后，与当前运行中的 `ConfigState` 按区块比对差异（Diff），生成 `changed_sections`。
4. 若校验失败，立刻丢弃半成品并向调用方返回失败细节，**不修改内存快照，也不发送 `ConfigUpdated`**。
5. 若校验通过且存在变更，主循环线程原子替换 `Arc<ConfigState>`、递增 `revision`，并向 `Bus` 广播 `ConfigUpdated`。

---

## 7. 错误归属与观测指标

### 7.1 错误归属

| 场景 | 错误归属 | 处理方式 |
|---|---|---|
| 显式请求的 `ProfileId` 不存在 | Tier 2 `SystemError::ProfileNotFound` | 返回给 `Orchestrator` 终止本轮 `Run`，并由 `Gateway` 透传给用户 |
| 启动期文件语法错误、缺必填项、引用无效或项目级越权 | 启动致命错误（Startup Error） | 启动装配阶段直接打印明确位置与原因并中止启动 |
| 运行期 `ConfigReload` 读取或校验失败 | 本地管理操作失败（`ConfigReloadError`） | 回信返回错误详情，保留原合法 `ConfigState` 继续服务 |

### 7.2 运行时观测指标

- **状态与版本**：当前生效的 `revision` 编号、已加载 `Profile` 数量、已启用 `Provider` 数量；
- **加载与变更**：累计 `ConfigReload` 成功/失败次数、最近一次成功重载时间戳、各区块变更广播计数；
- **查询性能**：`ConfigGetProfile` 请求次数及主循环处理耗时统计。
