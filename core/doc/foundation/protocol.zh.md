[English](protocol.md) | **中文**

# Vela 公共消息契约与领域协议

> 本文档定义跨模块共享的通信原语、消息信封、双层错误分类与核心领域数据类型，是 [整体架构设计](../architecture.zh.md) 的协议底座。
> 各能力的专属 `Command` 与 `Event` 契约按能力微切片独立定义，在文档层面按“谁处理谁说明 Command，谁发出谁说明 Event”归入对应 `core/doc/modules/*.md`。

---

## 1. 协议设计约束

1. **开放式契约，无中心大枚举**：`Bus` 仅约束基础 Trait，不维护全系统 `enum AllCommands` / `enum AllEvents`。新模块或插件可在外部独立定义消息类型并向 `Bus` 注册，核心层无需改动。
2. **微契约与实现分离**：本文件仅承载跨全系统共享的基础原语；具体能力的 `Command` / `Event` 在实现上应作为独立轻量的能力契约切片（Contract），调用方只依赖目标能力契约而不依赖其实现模块。
3. **纯进程内强类型**：核心协议面向进程内 Rust 类型系统设计，允许直接传递所有权、`Arc` 共享只读大对象及运行时取消句柄（如 `CancellationToken`），**不强制核心类型实现跨进程序列化**。
4. **边缘翻译与通用收口**：跨进程边界（如 CLI/GUI RPC、WebSocket 或外部 MCP）由边缘模块映射为独立 DTO；各类工具与插件扩展优先复用通用自描述协议（如 `ToolExecute` + `ToolSchema`），减少私有协议碎片化。
5. **不变式内嵌**：协议结构尽量通过类型本身消除非法状态（例如区分业务失败与系统错误、约束 Step 原子结构）。

### 1.1 模型与供应商契约命名规范

命令使用 `<处理模块><动词><对象>`。读取一个快照用 `Get`，枚举条目用 `List`，事务编辑用 `Edit`。目标已由模块名明确时可省略对象，如 `ModelList`。事件使用 `<发布模块><已发生的变化>`，如 `ConfigUpdated`。命令和事件放在所属能力的 `contracts/<module>.rs` 中。

| 查询目的 | 命令 | 成功返回值 |
| --- | --- | --- |
| 读取已配置模型、供应商、Profile、候选模板和同步状态 | `ConfigGetModels` | `ConfiguredModels` |
| 联网刷新模型预设 | `ConfigRefreshPresets` | `PresetSyncStatus` |
| 重读本地配置与预设缓存 | `ConfigReload` | `ConfigReloadReply` |
| 读取推理所需的供应商配置 | `ConfigGetProviders` | `ProviderSnapshot` |
| 原子编辑用户模型配置 | `ConfigEditModels` | `ConfiguredModels` |
| 读取解析后的混合委派路由（`manager` / `worker`） | `ConfigGetHybrid` | `HybridSnapshot` |
| 查看推理网关当前可路由的模型 | `ModelList` | `Vec<ModelDescriptor>` |

领域类型按用途命名。模板使用 `Preset`，实际实例配置使用 `Config`，同一版本的只读视图可用 `Snapshot`，路由描述使用 `Descriptor`。`ConfiguredModels.revision` 标识运行配置，`presets.revision` 标识模板内容，`sync_status.revision` 用于识别过期的状态通知。三者分别比较。

---

## 2. 标识与追踪信封（Identity & Envelope）

### 2.1 核心标识类型

| 标识 | 含义 | 归属与生命周期 |
|---|---|---|
| `SessionId` | 会话唯一标识 | 由 `Session` 创建，跨多轮 `Run` 持久存在 |
| `FolderId` | 会话目录唯一标识 | 由 `Session` 创建，用于会话目录树分组 |
| `TrashBatchId` | 回收站批次唯一标识 | 由 `Session` 在删除会话/目录时生成，用于整批恢复与清理 |
| `RunId` | 单轮执行唯一标识 | 由 `Orchestrator` 在 `RunStart` 时分配，覆盖一次完整用户输入到终态 |
| `ParentRunId` | 父运行标识（可选） | 由 `Orchestrator` 派生单层子 Run 时注入，用于 UI 树状聚合、单层防嵌套守卫与级联取消 |
| `StepIndex` | 步序号（从 `1` 开始递增） | 单轮 `Run` 内每次“模型推理 +（可选）工具批处理”递增 |
| `ToolCallId` | 单次工具调用标识 | 由 `Model` 解析自 LLM 响应，贯穿审批、执行与 `ToolResult` 配对 |
| `ApprovalId` | 审批请求标识 | 由 `Policy` 在需要人工确认时生成，与前端 `ApprovalSubmit` 配对 |
| `ProfileId` | Agent 配置画像标识 | 由 `Config` 管理（如 `default`、`researcher`） |
| `MessageId` | 单条总线消息唯一标识 | 随 `MessageMeta` 自动生成，用于日志去重、链路追踪与 `correlation_id` 关联 |
| `SecretString` | 敏感凭据包装类型 | `Debug`/`Display` 自动脱敏，防止 API Key 等凭据泄露到日志与快照 |

### 2.2 消息信封（`Envelope<T>`）

每条经由 `Bus` 投递的 Command 和 Event 都携带统一的追踪元数据 `TraceContext`：

```text
Envelope<T>
├── meta: MessageMeta
│   ├── message_id: MessageId                // 本条消息唯一 ID（日志去重与链路追踪）
│   ├── correlation_id: Option<MessageId>    // 关联上游消息 ID（如回信关联请求）
│   ├── trace: TraceContext
│   │   ├── session_id: Option<SessionId>
│   │   ├── root_session_id: Option<SessionId> // 顶层根会话标识（派生单层子会话时透传，用于 Gateway 无状态路由、Policy 授权继承与整树聚合）
│   │   ├── run_id: Option<RunId>
│   │   ├── parent_run_id: Option<ParentRunId>
│   │   └── step_index: Option<StepIndex>
│   └── timestamp: Instant / SystemTime
└── payload: T                       // 具体的 Command 或 Event
```

---

## 3. 消息原语（Primitives）

`Bus` 只提供两类正交原语，以开放式 Trait 形式约束（`Bus` 内部通过 `TypeId` 路由，不感知具体业务类型）：

```rust
pub trait Command: Send + Sync + 'static {
    type Reply: Send + Sync + 'static;
}

pub trait Event: Clone + Send + Sync + 'static {
    fn delivery_class(&self) -> EventDeliveryClass;
}
```

| 原语 | 通信模式 | 路由方式 | 典型用途 | 核心语义要求 |
|---|---|---|---|---|
| **Command** | 1 对 1 请求-应答 | 按 `TypeId` / 能力地址路由 | `RunStart`、`ModelGenerate`、`ToolExecute`、`SessionCommitStep` | 每个 Command 在同一 `Bus` 实例上**有且仅有一个注册处理者**；调用方显式获得 `Reply` 或 `SystemError`；支持携带 `CancellationToken` |
| **Event** | 1 对 N 广播订阅 | 按 `TypeId` 事件主题发布 | `RunStarted`、`ModelTextDelta`、`ToolFinished`、`RunFinished` | 发布者不感知订阅者数量与存在；分为**可丢弃流式增量**与**高优先级关键状态事件**，慢订阅者滞后不得反向阻塞发布者或主调度链路 |

---

## 4. 双层错误模型（Two-Tier Error Model）

协议在类型层面严格区分 **“可喂回模型的业务错误”** 与 **“中断执行的系统错误”**，避免 `Orchestrator` 依赖字符串猜测下一步动作。

```mermaid
flowchart LR
    Exec["模块执行结果"] --> Check{"错误性质分类"}
    Check -->|"Tier 1: ModelFacingError"| T1["封装为 ToolResult(is_error = true)"]
    T1 --> Step["随本 Step 提交 Session 并交回 Model"]
    Step --> Continue["继续下一 Step 自主纠偏"]

    Check -->|"Tier 2: SystemError"| T2["终止当前 Run 循环"]
    T2 --> Safe["清理未完成 Step 保持历史合法"]
    Safe --> FailEvt["释放会话锁并发布 Evt RunFailed"]
```

### 4.1 Tier 1：业务/执行错误（`ModelFacingError`）

属于单步执行中的合理失败，**不中断当前 Run**，由模型在下一步决策中自行修正、重试或向用户解释：

| 错误码 | 含义 | 常见来源 |
|---|---|---|
| `ToolNotFound` | 模型调用了未注册或不在当前 Profile 白名单内的工具 | `Tool` / `Context` |
| `InvalidToolArgs` | 参数格式损坏（如畸形 JSON）、不符合 JSON Schema 或语义校验失败 | `Tool`（由 `Model` 容错透传） |
| `ToolExecFailed` | 工具执行返回非零状态、目标文件不存在、外部接口业务报错 | `Tool` |
| `ToolTimedOut` | 单次工具调用超过执行时限 | `Tool` |
| `ToolCancelled` | 工具执行被用户、父 Run 或系统主动取消 | `Tool` / `Orchestrator` |
| `ToolPending` | 仅用于记录执行中未收口的槽位，不发送给模型 | `Orchestrator` |
| `ToolInterrupted` | 进程意外崩溃导致工具结果未完成落盘（启动恢复时由占位改写，提示外部副作用状态未知） | `Session`（启动恢复） |
| `PolicyDenied` | 静态规则禁止或用户在审批环节拒绝本次操作 | `Policy` |
| `SubAgentFailed` | 子 Agent 启动或执行失败。取消使用 `ToolCancelled`，参数不合法使用 `InvalidToolArgs` | `Orchestrator` |

### 4.2 Tier 2：系统错误（`SystemError`）

属于基础设施失效、协议破坏或资源硬上限触达，**立即终止当前 Run**，保证 `Session` 停在合法 Step 边界并发布 `RunFailed`：

| 错误码 | 含义 | 常见来源 |
|---|---|---|
| `SessionBusy` | 目标 `SessionId` 已有活跃 `Run`、`PendingInit`、处于删除门禁 `Deleting`，或全局活跃 `Run` 达到上限 | `Orchestrator` |
| `SessionNotFound` | 目标会话不存在 | `Session` |
| `ProfileNotFound` | 指定的 `ProfileId` 未在 `Config` 中注册 | `Config` |
| `ModelProviderError` | LLM API 鉴权失败、配额耗尽、等待队列满、内容安全拦截（`ContentFilter`）或重试耗尽后的网络/服务端故障 | `Model` / `Orchestrator` |
| `ContextOverflow` | 经过裁剪与摘要压缩后，上下文仍超出模型最大窗口 | `Context` |
| `StorageError` | 会话持久化读写失败或数据损坏 | `Session` |
| `BusError` | 路由无处理者、目标邮箱已关闭、队列满背压超时或投递超时 | `Bus` |
| `MaxStepsExceeded` | 单轮循环步数达到 Profile 规定的安全上限 | `Orchestrator` |
| `RunTimeout` | `RunStart` 初始化（`PendingInit` 锁获取）超时 | `Orchestrator` |
| `SkillActivation` | 技能激活或正文读取阶段发生不可恢复的系统错误 | `Skill` |

> **关于取消（Cancellation）**：用户或父 Run 主动发起 `RunCancel` 不视为系统故障，终态独立表达为 `RunOutcome::Cancelled` 并发布 `RunCancelled` 事件。

---

## 5. 核心领域数据类型

### 5.1 对话消息与内容片段

```text
MessageRole = User | Assistant | Tool
// system_prompt 独立置于 ProfileSnapshot / ModelGenerate 顶层，不混入对话消息流

ContentPart
├── Text(String)
├── Image(ImageInput)  // 用户图片，含 media_type、标准 Base64 数据 data、像素宽高 width 和 height
└── Thinking { text: String, signature: Option<String> }
    // signature 用于 Anthropic / Gemini 等多轮带工具调用时的思考块验签透传

ConversationMessage
├── role: MessageRole
├── parts: Vec<ContentPart>
├── tool_calls: Vec<ToolCall>        // 仅 Assistant 可携带
├── tool_results: Vec<ToolResult>    // 仅 Tool 角色携带
├── web_searches: Vec<WebSearchCall> // 托管网页操作的展示记录，按首次出现顺序排列
├── citations: Vec<WebCitation>      // 按首次出现顺序去重的网页引用
└── provider_replay: Option<Box<ProviderReplay>> // 同一模型后续请求所需的原生数据

WebCitation
├── url: String                     // 归一化的 HTTP(S) 来源地址
├── title: Option<String>           // 供应商提供的标题
└── spans: Vec<Range<usize>>        // plain_text() 中的 UTF-8 字节区间 [start, end)，未知时为空
```

### 5.2 工具契约与调用结构

```text
ToolRiskLevel = ReadOnly | Mutating | Destructive
// 未显式声明风险等级的工具，默认按 Mutating 保守对待

ToolSchema
├── name: String
├── description: String
└── parameters_schema: JsonSchema

ToolArguments
├── Valid(JsonValue)
└── Malformed { raw: String, error: String }   // 供 Tool 判为 Tier 1 InvalidToolArgs

ToolCall
├── id: ToolCallId
├── name: String
└── arguments: ToolArguments

ToolOutcome
├── Success         { content: String, metadata: Option<JsonValue>, report: Option<Arc<FilesystemReport>> }
└── Error           { code: ModelErrorCode, message: String, retryable: bool, report: Option<Arc<FilesystemReport>> }

ToolResult
├── tool_call_id: ToolCallId
├── tool_name: String
└── outcome: ToolOutcome
```

> 普通工具调用在单步内按 `tool_calls` 顺序通过 `Tool` **串行执行**；由 `Orchestrator` 原生接管的委派调用按模式分流：全新只读 `worker` 调用（及 `Standard` 会话中的 `delegate_task`）可**并行派生**子 Run，带 `mode = "write"` 或 `resume` 的 `worker` 调用留在串行队列中。结果始终按原始 `tool_calls` 顺序填回 `StepRecord.tool_results`。

```text
SessionRole = Standard | Manager | Worker   // Run 级编排角色，缺省为 Standard
// Standard: 单模型根 Run；Manager: 混合模式根 Run；Worker: 子 Run（read_only 或 write）
```

### 5.3 Step 原子提交单元

为确保任意时刻持久化在 `Session` 中的历史均符合 LLM 对话协议（不存在无结果配对的悬空 `tool_call`），持久化以 `StepRecord` 为最小原子单元：

```text
StepRecord
├── run_id: RunId
├── step_index: StepIndex                  // 从 1 开始递增
├── assistant_message: ConversationMessage   // 本步模型产出（纯文本或带 tool_calls）
├── tool_results: Vec<ToolResult>            // 若包含 tool_calls，长度与顺序必须匹配；InProgress 期间未跑完项暂填未完成占位结果
├── usage: TokenUsage
└── status: InProgress | Complete | Cancelled | Interrupted
    // 执行中每完成一个工具原地更新，正常/取消收口定稿为 Complete / Cancelled；
    // 若进程崩溃残留 InProgress，启动对账时统一转为 Interrupted（未完成占位转为 ToolInterrupted）
```

上图为内存结构。会话序列化时将助手消息的内容、搜索活动、引用、原生回放与 `executions: [{call, outcome}]` 写在同一层。单次调用没有耗时字段。`FilesystemReport` 可为 `Inspect`、`Resume`、`Edit`、`Failed` 或 `Unknown`。模型适配层只发送成功正文或错误码、说明和可重试标记。报告和差异不进入模型请求。

### 5.4 模型调用可见性与配置快照

- **模型调用可见性（`ModelVisibility`）**：
  - `UserFacing`：`Model` 在推理期间实时向 `Bus` 广播 `ModelTextDelta` / `ModelThinkingDelta` / `ModelWebSearch` / `ModelCitations` / `ModelToolCallDelta` / `ModelStreamReset` 等事件，供 `Gateway` 渲染。
  - `SearchTool` 用于 Mode B 搜索请求，允许供应商托管搜索，结果仅通过工具回信返回。
  - `ConnectivityProbe`：用于模型连通性与可用性探测，仅返回最终 Command Reply，不向聊天界面广播流式增量事件。
  - `InternalSilent`：仅用于内部辅助推理（如 `Context` 自动摘要压缩），**禁止向聊天界面广播流式增量事件**，只返回最终 Command Reply。

- **逻辑缓存断点提示（`CacheHints`）**：
  由 `Context` 在组装模型输入时附带，用于向支持显式前缀缓存的适配器传递“稳定区域边界”，实现跨 Provider 解耦（如 Anthropic 适配器将其映射为 `cache_control` 断点，OpenAI / Gemini 适配器自动依赖前缀一致即可忽略）：

```text
CacheHints
├── cache_static_prefix: bool                // 是否对静态 tools + system_prompt 前缀建立缓存断点
└── history_anchor_msg_index: Option<usize>  // 稳定历史前缀结束位置（在 messages 中的索引），供长历史二次断点使用
```

- **Run 级配置快照（`ProfileSnapshot`、`ModelOptions` 与 `ModelCapabilities`）**：
  `ProfileSnapshot` 在 `RunStart` 时由 `Orchestrator` 向 `Config` 获取并冻结，本轮生命周期内保持不变；`ModelCapabilities` 用于统一表达模型的能力边界、思考强度档位与多模态支持情况：

```text
Modality = Text | Image
// 图片仅用于用户输入。输出仍为文本。

FinishReason = Stop | PauseTurn | ToolCalls | Length | ContentFilter | Other(String)

ThinkingEffort = Off | Minimal | Low | Medium | High | Max  // Off 显式关闭，None 跟随服务商
ModelProtocol = ChatCompletions | Responses | Messages | GenerateContent  // ModelSpec.protocol
ProtocolDialect = Standard | DeepSeek
ThinkingMode = Default | Budget | InterleavedBudget | EnableThinking | ThinkingType | ReasoningEnabled | BinaryLevel
ProviderProtocols
├── default_protocol: ModelProtocol
├── supported_protocols: Vec<ModelProtocol>
├── dialect: ProtocolDialect
├── default_thinking_mode: ThinkingMode    // 仅用于 default_protocol
└── model_rules: Vec<ModelRule>            // id_prefix、protocol、可选 thinking_mode

ThinkingCapability
├── supported: bool                        // 是否支持思考/推理模式
├── supported_efforts: Vec<ThinkingEffort> // 支持的选项，只有包含 Off 才能显式关闭思考
└── default_effort: Option<ThinkingEffort> // 模型默认思考强度（可选）

ModelCapabilities
├── streaming: bool                        // 是否支持流式输出（默认 true）
├── tool_calling: bool                     // 是否支持工具调用（默认 true）
├── structured_output: bool                // 是否支持结构化 JSON 输出（默认 false）
├── thinking: ThinkingCapability           // 思考能力及支持的强度档位
├── thinking_mode: ThinkingMode             // 思考参数的编码方式
├── preserve_thinking: bool               // 历史遮罩时保留推理内容
├── hosted_web_search: bool               // 模型支持托管搜索（默认 false）
├── input_modalities: Vec<Modality>        // 支持的输入模态（默认 [Text]）
├── output_modalities: Vec<Modality>       // 支持的输出模态（默认 [Text]）
├── context_window: Option<u32>            // 最大上下文窗口 Token 数（可选）
├── max_output_tokens: Option<u32>         // 单次最大输出 Token 数（可选）
└── pricing: Option<ModelPricing>          // 每百万 Token 定价，用于花费估算（可选）

ModelPricing
├── input_per_mtok_micros: u64               // 未命中缓存的输入单价，单位 micro-USD / 1M tokens
├── output_per_mtok_micros: u64              // 输出（含推理）单价，单位 micro-USD / 1M tokens
├── cache_read_per_mtok_micros: Option<u64>  // 缓存读取单价，缺省时回退到输入单价
└── cache_write_per_mtok_micros: Option<u64> // 缓存写入单价，缺省时回退到输入单价
// 序列化为 USD / 1M tokens：{ input, output, cache_read?, cache_write? }

ModelOptions
├── temperature: Option<f32>
├── max_tokens: Option<u32>
├── top_p: Option<f32>
├── stop_sequences: Vec<String>
└── thinking_effort: Option<ThinkingEffort>

ProfileSnapshot
├── profile_id: ProfileId
├── config_revision: u64             // 来源 ConfigState 版本号，供下游模块对账自愈
├── system_prompt: String
├── model_id: String                 // 模型本名，或可选后缀 "model_name:provider_name"
├── tool_allowlist: ToolFilter       // All | Allow(Vec<String>) | Deny(Vec<String>)
├── policy_mode: PolicyMode
├── max_steps: u32                   // 单轮允许的最大模型推理步数（1..=max_steps）
└── model_options: ModelOptions      // 可选采样与推理控制参数（缺省采用默认值）
```

### 5.5 策略模式与审批决策

```text
PolicyMode = Interactive | WorkspaceAuto | FullAuto   // 未配置或未指定时取 WorkspaceAuto（默认值）

PolicyDecision
├── Allow { matched_rule: Option<String> }
├── AskUser { reason: String, suggested_scopes: Vec<ApprovalScope> }
└── Deny { reason: String }          // 转为 Tier 1 PolicyDenied

ApprovalDecision
├── AllowOnce
├── AllowForSession { scope: ApprovalScope }   // 例如：本工具 / 命令前缀 / 工作区子路径
└── Deny { reason: Option<String> }
```

### 5.6 运行终态与用量统计

```text
TokenUsage
├── input_tokens: u64
├── output_tokens: u64
├── cached_tokens: Option<u64>
├── cache_write_tokens: Option<u64>  // 提示词缓存写入用量（如 Anthropic）
└── reasoning_tokens: Option<u64>    // 思考推理消耗细分（可选）

RunOutcome
├── Completed { total_steps: u32, total_usage: TokenUsage, finish_reason: FinishReason, truncated: bool }
│   // truncated = true 表示模型因 FinishReason::Length 在未调用工具情况下截断收尾，已保留生成文本并提示用户可继续
├── Failed    { error: SystemError, total_steps: u32 }
└── Cancelled { reason: CancelReason, total_steps: u32 }

RunSummary
├── run_id: RunId
├── session_id: SessionId
├── parent_run_id: Option<ParentRunId>
├── status: Running | Completed | Failed | Cancelled
├── outcome: Option<RunOutcome>
├── started_at: Timestamp
└── finished_at: Option<Timestamp>
```

---

## 6. 契约归属、解耦与演进规则

1. **契约独立于实现**：`core/doc/modules/<name>.md` 中列出的入站 `Command` 与出站 `Event` 代表该能力的**独立契约切片（Contract）**，用于明确能力边界；代码落盘时，调用方仅依赖目标能力的纯消息契约，绝不引入其实现模块。
2. **公共层保持最小化**：本文件仅维护被全局普遍共享的标识、信封、双层错误模型与核心领域结构；新增独立能力的私有消息不回灌进本文件。
3. **优先复用自描述协议**：新增本地或外部工具、MCP 扩展优先通过 `ToolSchema` + `ToolExecute` 等通用自描述契约接入；旁路插件向前端或审计输出信息优先使用标准通用事件，跨异构模块的事件转换通过独立桥接订阅器完成。
4. **向后兼容**：向现有结构新增配置项或可选追踪字段时，优先采用带默认值的扩展字段，避免破坏已有模块之间的消息契约。
5. **跨进程边界隔离**：当外部前端或进程外插件需要版本化协议（如 JSON-RPC 2.0 / SSE）时，应在 `Gateway` 或桥接模块中显式声明版本号并做映射，不将外部协议字段渗透进内部契约。
