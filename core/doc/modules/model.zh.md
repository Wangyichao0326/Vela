[English](model.md) | **中文**

# Model 模块详细设计

当前工作区搜索是 `files` 的子操作，不占用顶层 `search` 名称。DeepSeek 托管搜索适配器继续对历史中的顶层本地 `search` 调用做 `workspace_search` 别名映射，避免和提供商冲突。该映射不注册或启用任何工具。

> 本文档是 [整体架构设计](../architecture.zh.md) 与 [公共消息契约与领域协议](../foundation/protocol.zh.md) 的配套模块详设，定义 Vela 的 LLM 流式网关（`Model`）的职责边界、对外消息契约、内部异步执行模型、Provider 路由与容错重试机制。

---

## 1. 模块定位与设计原则

`Model` 是 Vela 内核中负责与各类大语言模型服务通信的**纯流式网关模块**。它作为对等业务模块挂载于 `Bus` 之上，对上屏蔽不同 LLM Provider 的接口差异，对下不触碰对话历史与工具执行逻辑。

### 职责边界

- **负责**：
  1. **协议适配**：将内部统一的 `ConversationMessage` 与 `ToolSchema` 转换为各家 Provider 的 API 格式，并把响应解析回内部结构。
  2. **流式直出**：解析 SSE 流式响应，在 `UserFacing` 模式下实时向 `Bus` 广播文本、思考过程与工具调用增量事件。
  3. **连接与配置管理**：维护 Provider HTTP 连接池与鉴权配置，支持运行期配置热重载。
  4. **容错与重试**：处理瞬态网络/限流重试、流式中断重置通知、畸形工具参数容错传递以及请求级即时取消。
  5. **用量统计**：汇总每次模型调用的 `TokenUsage`。
- **不负责**：
  - 不存储对话历史（归 `Session`）；
  - 不做提示词模板拼装、上下文裁剪或摘要（归 `Context`）；
  - 不审批或执行工具（归 `Policy` 与 `Tool`）。

### 核心设计准则

1. **单模块内嵌异步协程池**：不额外拆分独立的 `Bus` 网络模块，避免 SSE 碎片走两遍总线、撕裂重试与取消状态。`Model` 独占一个遵守 `Bus` 规范的主循环线程，耗时网络 IO 全部派发到模块内部轻量的异步执行池（协程）中执行。
2. **如实广播，交给上层消费**：`Model` 对模型的流式输出做全面且轻量的事实广播（正文、思考、工具调用参数增量、流重置等），具体如何渲染或忽略由 `Gateway` 等订阅方决定。
3. **非阻塞与热切换隔离**：主循环线程绝不阻塞等待 HTTP 请求；配置热重载采用原子快照替换，保证新请求立即用新配置，已在途的请求按旧配置平稳跑完。

---

## 2. 内部架构与流转拓扑

`Model` 内部拆分为**主循环调度层**、**异步 HTTP 协程池**与**纯逻辑 Provider 适配层**：

```mermaid
flowchart LR
    Bus["Bus 双通道邮箱"] -->|"优先通道: RunCancelNotice / ShutdownSignal"| Loop["Model 主循环线程 (无阻塞调度)"]
    Bus -->|"普通通道: ModelGenerate / ConfigUpdated"| Loop

    Loop -->|"查询/触发取消"| Active["活跃请求表: RunId -> CancellationToken"]
    Loop -->|"读取原子快照"| Cfg["Provider 配置与连接池快照 (Arc)"]
    Loop -->|"派发异步任务"| Pool["内部异步 HTTP 协程池 (1~2 工作线程)"]

    subgraph AsyncTask["单次请求的异步协程任务"]
        direction TB
        Adapter["ProviderAdapter (纯协议编解码，无网络 IO)"]
        Transport["HttpTransport (复用连接池 / SSE 读取 / 退避重试)"]
        Transport <-->|"组装请求 / 解析行流"| Adapter
    end

    Pool --> AsyncTask
    AsyncTask -->|"UserFacing 实时广播 Delta / Reset"| BusOut["BusHandle (广播 Event)"]
    AsyncTask -->|"完成或失败时一次性回信"| Reply["ReplyHandle (回传 Command Reply)"]
```

各内部组件职责：

| 组件 | 定位与职责 | 并发与线程边界 |
|---|---|---|
| **主循环线程** | 从双通道邮箱取消息；登记/注销活跃 `RunId`；收到 `RunCancelNotice` / `ShutdownSignal` 立即触发对应取消令牌；收到配置变更时生成新快照 | 独占 `Bus` 邮箱消费端，单次回调微秒级返回 |
| **异步 HTTP 协程池** | 执行 HTTP 建连、SSE 流读取、按 Provider 并发信号量排队、指数退避定时与取消监听 | 内部固定 `1~2` 个工作线程，多路复用大量并发协程 |
| **`HttpTransport`** | 管理按 Provider 复用的长连接客户端、Provider 级并发限流（`Semaphore`）、超时控制与重试循环 | 协程内纯异步 IO，严禁同步阻塞或跨 `.await` 持锁 |
| **`ProviderAdapter`** | 按协议族（OpenAI Chat/Responses、Anthropic Messages、Gemini 等）完成无状态双向翻译 | 纯内存数据转换，易于独立单元测试 |

---

## 3. 消息契约（Command 与 Event）

按照 [protocol.md](../foundation/protocol.zh.md) 的能力微契约原则，本节定义由 `Model` 拥有并处理的入站 `Command`，以及由 `Model` 广播的出站 `Event`。

### 3.1 入站 Command

#### `ModelGenerate`（核心推理指令）

向指定模型发起一次单步生成请求。

```text
ModelGenerate (Command)
├── model_id: String                   // 模型本名，或显式指定 "model_name:provider_name"
├── expected_config_revision: u64      // 来源 ConfigState 版本号，供本地快照落后时主动对账刷新
├── system_prompt: Option<String>      // 顶层系统提示词（由各适配器映射到对应顶级字段或首条消息）
├── messages: Vec<ConversationMessage> // 经 Context 组装后的合法对话流（User / Assistant / Tool）
├── tools: Vec<ToolSchema>             // 当前 Step 可用的本地工具定义
├── allow_hosted_web_search: bool      // 本次请求是否允许托管搜索
├── cache_hints: Option<CacheHints>    // 逻辑缓存断点提示（供 Anthropic 等适配器映射 cache_control）
├── visibility: ModelVisibility        // UserFacing（广播流式事件）| InternalSilent（静默）| ConnectivityProbe（连通性测试）| SearchTool（工具内部搜索）
├── options: ModelOptions              // 可选参数（temperature, max_tokens, top_p, stop_sequences, thinking_effort）
└── cancellation: CancellationToken    // 绑定对应 Run 的取消令牌
```

**回信（`Result<ModelGenerateReply, SystemError>`）**：

```text
ModelGenerateReply
├── assistant_message: ConversationMessage // 包含完整 Text / Thinking(含 signature) 与有序 tool_calls
├── usage: TokenUsage                      // 本次调用消耗统计（含缓存与思考细分）
├── finish_reason: FinishReason            // Stop | PauseTurn | ToolCalls | Length | ContentFilter | Other(String)
├── resolved_provider: String              // 实际命中的 Provider 名称（便于审计）
└── response_id: Option<String>            // 上游响应 ID（用于日志排查与链式协议定位）
```

> 失败时返回 `SystemError::ModelProviderError`（由调用方或 `Orchestrator` 终止 `Run`）；若因 `CancellationToken` 触发而中止，同样立即结束并返回取消态/对应终止信号，不继续重试。

#### `ModelList`（辅助查询指令）

供 `Gateway` 或配置检查查询当前可用 Provider 与模型列表，返回已挂载 Provider 的状态及每个模型的规格与 `ModelCapabilities`（流式、工具调用、思考能力与支持的思考强度档位、输入/输出多模态支持、上下文窗口等）。

#### 控制面消息响应

- **`ConfigUpdated`（来自 `Config` 的配置变更事件）**：触发 `Model` 重建变更 Provider 的配置与连接池快照并原子替换，**不影响已在途中的推理请求**。
- **`RunCancelNotice` / `ShutdownSignal`（优先通道）**：主循环优先出队，立刻触发对应 `run_id`（或全部活跃任务）的 `CancellationToken`。

---

### 3.2 出站 Event

**仅当 `visibility == ModelVisibility::UserFacing` 时广播**；`ModelVisibility::InternalSilent`（如 `Context` 自动摘要）严禁广播以下任何增量或状态事件。所有事件均通过 `Bus` 非阻塞广播，由订阅方按需消费。

| 事件名称 | 核心字段 | 触发时机与语义 |
|---|---|---|
| **`ModelTextDelta`** | `delta: String`, `attempt: u32` | 模型输出正文文本增量切片时实时广播 |
| **`ModelThinkingDelta`** | `delta: String`, `attempt: u32` | 模型输出推理/思考过程增量切片时实时广播 |
| **`ModelCitations`** | `citations: Vec<WebCitation>`, `attempt: u32` | 用户请求成功且存在引用时，在模型回复前广播一次完整来源列表 |
| **`ModelWebSearch`** | `call: WebSearchCall`, `attempt: u32` | 供应商报告联网搜索、打开网页或页内查找时广播。同一尝试中按调用 ID 更新状态，最终快照随助手消息保存，不触发本地工具执行 |
| **`ModelToolCallDelta`** | `index: usize`, `tool_call_id: Option<ToolCallId>`, `tool_name: Option<String>`, `arguments_delta: String`, `attempt: u32` | 模型流式生成工具调用名称或较长 JSON 参数时实时广播，如实反馈进度 |
| **`ModelStreamReset`** | `failed_attempt: u32`, `next_attempt: u32`, `reason: String` | 已开始流式输出后中途断线、且决定执行重试时广播，通知 `Gateway`/前端清空本 Step 已缓冲的流式内容 |
| **`ModelRequestStarted`** | `model_id: String`, `provider: String`, `attempt: u32` | 单次请求（含重试）正式发出前广播，供状态栏展示或审计观测 |
| **`ModelRequestFinished`** | `model_id: String`, `provider: String`, `usage: Option<TokenUsage>`, `timing: Option<ModelRequestTiming>`, `cost_micros: Option<u64>`, `success: bool` | 请求成功完成或最终失败时广播，供计费与耗时观测。`cost_micros` 是按路由模型 `pricing` 估算的本次花费（micro-USD），模型未声明定价时为 `null` |

---

## 4. 核心机制详设

### 4.1 模型本名路由与后缀消歧

`Model` 不引入自定义别名层，调用方直接传入**模型本名**（如 `gpt-4o`、`claude-sonnet-4-5`、`qwen2.5:7b`）。

当接入多个 Provider（如官方直连、自建网关或本地 Ollama）存在同名模型冲突时，支持可选显式后缀 **`model_name:provider_name`**。解析规则如下：

1. 检查 `model_id` 中最后一个 `:`；
2. 若 `:` 右侧的后缀精确命中已配置的某个 `provider_name`，则将该后缀视为显式目标 Provider，并**剥离 `:provider_name`**，仅将左侧的 `model_name` 发往远端 API；
3. 若后缀未命中任何已配置 Provider（例如 `qwen2.5:7b` 中的 `7b`），或字符串不含 `:`，则将**完整 `model_id`** 作为模型本名，在已启用的 Provider 路由表中匹配归属 Provider；
4. 若未匹配到任何可用 Provider，直接返回 `SystemError::ModelProviderError`（不可重试）。

### 4.2 流式断线统一重试与 `ModelStreamReset`

为保证网络抖动时既能自动恢复，又不污染前端流式输出：

1. **统一重试条件**：仅对可恢复的瞬态故障重试——包括建连超时、TCP/TLS 重置、`429` 限流、`5xx` 服务端故障，以及**流式传输半途断线 / 读超时**。鉴权失败（`401`/`403`）、请求体协议错误（`400`）或模型不存在（`404`）不重试，直接失败。
2. **有上限指数退避**：每次调用设定最大重试次数（如 `max_retries = 2` 或 `3`）与异步指数退避（尊重服务端 `Retry-After` 响应头，且带随机抖动）。
3. **流重置协议**：
   - 若断线发生在**首字节或首条有效增量发出之前**：静默重试即可；
   - 若断线发生在**已经广播过 `ModelTextDelta` / `ModelThinkingDelta` / `ModelWebSearch` / `ModelToolCallDelta` 之后**：在发起下一次重试前，必须先广播 `ModelStreamReset`，通知前端丢弃本 Step 上一次尝试的半截内容，随后以递增的 `attempt` 编号从头接收新一遍流式输出。
4. **即时取消响应**：在建连、读流或退避睡眠的任意阶段，只要 `CancellationToken` 被触发，协程立即退出重试循环并释放底层 socket，确保取消延迟为毫秒级。

### 4.3 畸形 `tool_calls` 容错与 Tier 1 纠偏协同

大模型在流式生成工具调用时，偶尔会出现 JSON 参数截断或语法不合法的情况。为避免直接浪费整轮对话，`Model` 与下游模块按如下链路协同处理：

1. **Model 如实保真透传**：当 `ProviderAdapter` 拼完一个 `tool_call` 的参数字符串并尝试解析为 `JsonValue` 时，若解析失败，**不触发 Tier 2 系统错误**，而是构造 `ToolArguments::Malformed { raw, error }` 放入该 `ToolCall`，随 `ModelGenerateReply` 正常返回给 `Orchestrator`（`ModelToolCallDelta` 在流式期间照常如实吐出增量）。
2. **下游判错与回传纠偏**：
   - `Tool` 收到 `ToolArguments::Malformed` 时不执行工具，直接返回 `ModelFacingError::InvalidToolArgs`；
   - `Orchestrator` 提交该 Step 后进入下一轮，`Context` 在组装下一次请求时，负责把这条畸形 `ToolCall` 与 `InvalidToolArgs` 结果整理成上游 API 可接受的合法请求结构（避免历史中残留坏 JSON 导致上游返回 `400`），再交给 `Orchestrator` 请求 `Model` 自我纠偏。

### 4.4 配置加载与运行时热重载

- **启动注入**：装配阶段从配置源读取所有已启用 Provider 的配置（`provider_name`、协议适配器类型、Base URL、鉴权凭据、模型清单及对应的 `ModelCapabilities`、超时与重试策略），为每个 Provider 初始化好可复用的异步 HTTP 客户端池，再启动 `Model` 模块。
- **能力前置校验**：发起 `ModelGenerate` 请求编码前，按命中模型的 `ModelCapabilities` 校验请求特征，包括思考强度和输入模态。当前消息或对话历史中有图片时，模型必须声明支持 `Image` 输入。适配器按原顺序编码文字和图片。
- **热重载与版本对账兜底**：当运行期配置发生修改并由 `Config` 广播变更通知时，`Model` 向 `Config` 拉取最新 Provider 配置，在本地构建新的配置映射与受影响 Provider 的新 HTTP 客户端，通过原子指针（如 `ArcSwap`）整体切换快照。同时，收到 `ModelGenerate` 时若发现 `expected_config_revision > local_snapshot.revision`，即使此前丢失了 `ConfigUpdated` 事件，也先异步拉取一次 `ConfigGetProviders` 对账刷新后再派发请求：
  - **新到达的 `ModelGenerate`**：立即读取最新快照；
  - **已在途中的 `ModelGenerate`**：继续持有启动时拿到的 `Arc` 快照完成本次推理与重试，互不干扰。

### 4.5 内部异步池性能、Provider 并发限流与资源约束

为支持上层并行 `SubAgent` 等并发推理场景，同时避免压垮单一上游 Provider 并发配额或阻塞 `Model` 主循环，实现时遵循以下硬约束：

1. **按 Provider 异步并发限流与有界等待队列**：每个 Provider 快照内建独立的异步并发信号量（`tokio::sync::Semaphore`，容量取自 `ProviderConfig.max_concurrent_requests`，缺省可配置安全并发上限）以及**有界排队计数器（`ProviderConfig.max_queued_requests`，如默认 `64`）**。当并行 `SubAgent` 同时发起多个 `ModelGenerate` 时，在途与排队总数未超限时于协程内通过 `tokio::select!` 异步排队等待许可与 `CancellationToken`（排队期间若触发取消可立即释放，不阻塞其他 Provider 也不阻塞主循环）；**若等待队列已满，立即快速失败返回 `SystemError::ModelProviderError`**，防止无限堆积等待任务。
2. **固定小线程池**：内部 `Tokio` 运行时固定配置 `1~2` 个工作线程，仅服务网络 IO 与轻量 SSE JSON 解析，避免按 CPU 核数创建过多空闲线程。
3. **连接复用**：长生命周期复用每个 Provider 的 HTTP/TLS 连接池，禁止按请求创建/销毁客户端。
4. **绝对无阻塞**：协程内部严禁调用同步文件 IO、同步 `std::thread::sleep` 或跨 `.await` 持有互斥锁。
5. **缓冲预分配**：拼装完整响应文本与工具参数字符串时按增量原地追加，避免反复拷贝大字符串；高频增量广播依赖 `Bus` 的非阻塞发布机制隔离慢订阅者。

### 4.6 主流 Provider 协议映射要点

在 TUI 的 `/model` 菜单添加供应商，或在用户配置中设置 `providers.<name>.default_protocol`。模型可以在供应商声明的协议范围内选择 `protocol`，详见[供应商协议与模型路由](config.zh.md#供应商协议与模型路由)。下表列出代表性内置预设的协议映射要点（完整内置预设见 `core/crates/vela-config/presets/models.toml`）：

| 内置预设 | 默认协议 | 其他可选协议 | `dialect` |
| --- | --- | --- | --- |
| `openai` | Responses | Chat Completions | `standard` |
| `deepseek` | Chat Completions | Responses | `deepseek` |
| `anthropic` | Messages | — | `standard` |
| `gemini` | GenerateContent | — | `standard` |
| `opencode-go` | Chat Completions | — | `standard` |
| `commandcode` | Chat Completions | Messages | `standard` |

同一实例下的模型共享连接池、凭据和并发限制。适配器根据实际协议构造路径、鉴权头和请求体。多协议网关应配置各协议共用的 `base_url`，例如 `https://example.org/v1`。原生历史回放要求协议、供应商实例名和模型 ID 均匹配。

Anthropic 和 Gemini 预设分别读取 `ANTHROPIC_API_KEY` 与 `GEMINI_API_KEY`。OpenCode Go 端点（`https://opencode.ai/inference/go/...`）会在请求头附带 `User-Agent` 与当前会话的 `x-opencode-session`（无会话的连通性探测回退为每次请求唯一标识）。模型默认使用 SSE。将模型的 `capabilities.streaming` 设为 `false` 可切换到普通 JSON 响应。

路由先按 `ModelSpec.protocol` 选择适配器。仅当模型声明 `hosted_web_search = true` 与 `tool_calling = true`、本次请求允许搜索、可见性为 `UserFacing` 或 `SearchTool` 且官方端点校验通过时，适配器才会附加托管工具。上下文压缩和连通性测试关闭搜索。达到步数上限的用户请求保留相同的工具定义和搜索配置，尾部提示模型直接总结。`hosted` 模式同样受 Profile `tool_allowlist` 中的 `"web_search"` 门禁控制（由 `Tool` 与 `Context` 联合决定 `ModelInput.allow_hosted_web_search`），关闭时保留原协议和目标主机。

在 [`tool` 模式](config.zh.md#将联网搜索作为工具使用) 下，Model 仅接收 Tool 通过 Mode B 转发的搜索请求。内部请求使用 `SearchTool`，仅携带查询词和专用提示词，不暴露本地函数，不向主会话广播文本、搜索进度、引用或重试事件。普通 `ModelGenerate` 不能指定此可见性。搜索请求复用模型路由、连接池、并发上限和重试机制。

每次搜索首次生成后，遇到 `PauseTurn` 最多续写两次（`MAX_SEARCH_CONTINUATIONS = 2`），合计最多三轮生成。每轮 HTTP 重试次数由供应商的 `max_retries` 单独限制。所有轮次和重试共享同一个工具超时预算。续写时回放供应商的原生内容块，成功时返回各轮累计的 Token 用量。第三轮仍暂停则返回不可重试的续写超限错误。

正常结束的结果必须有已完成的搜索动作或有效网页引用作为依据。若因长度限制而截断（`FinishReason::Length`），仅返回各轮已取得的有效引用并标注截断，丢弃不完整的摘要。截断且没有有效引用时，搜索失败。出现待执行的本地工具调用或内容过滤时也返回错误。

OpenAI 和 DeepSeek 的 Responses 共用 `web_search` 编码及 `web_search_call` 解码。DeepSeek Chat 使用 `deepseek_web_search` 和 `server_tool_event`。DeepSeek 适配层负责本地 `search` 别名与原生多轮回放。

托管搜索由供应商执行，本地函数列表只显示交给 Vela 执行的工具。排查时开启 `vela_model=debug`，在 `selecting model tools` 中查看 `hosted_search` 和本地工具数量，再检查 `decoded model response` 中的 `web_actions`、`citations` 和 `local_calls`。启用搜索仅代表请求允许使用该能力。若没有收到搜索事件，无法仅凭本地函数列表判断供应商是否支持搜索。

设置 `DEEPSEEK_API_KEY` 后，可运行 `cargo test -p vela-tui --test ui_tests hosted_search::deepseek_web_search_with_files_and_shell -- --exact --ignored --nocapture` 验证搜索进度、引用和会话恢复。此测试会产生 API 费用，默认跳过。它在临时工作区向模型同时声明搜索和本地工具，并通过策略禁止执行本地工具。模型若选择本地工具，测试会报告该选择并停止。

Anthropic Messages 使用 `web_search_20250305`。按内容块索引拼接 `server_tool_use` 的查询参数，按 `tool_use_id` 关联搜索结果。搜索返回错误时标记该动作失败，继续接收模型回答。`pause_turn` 映射为 `PauseTurn`。`hosted` 模式由编排层在剩余步骤内续跑，`tool` 模式由 Model 按上述上限续写。

Gemini GenerateContent 使用 `googleSearch`，并通过 `includeServerSideToolInvocations` 请求服务端调用记录。适配器区分 `toolCall`、`toolResponse` 与本地 `functionCall`。若只有 `groundingMetadata`，界面在收到元数据时显示已完成的搜索。引用通过 `groundingSupports` 关联 `groundingChunks` 中的网页，保留原始索引，跳过无效来源。

以上路径均由模型决定何时搜索、如何查询和是否继续。Vela 不预取。在 `hosted` 模式中，搜索动作按调用 ID 合并后通过 `ModelWebSearch` 广播，并存入 `ConversationMessage.web_searches`。每次重试都会创建新的解码状态。

引用统一保存在 `ConversationMessage.citations`，按 HTTP(S) URL 去重并合并有效区间。区间以助手纯文本的 UTF-8 字节为单位，终点不包含在内。缺失或越界的区间不影响来源展示。TUI 在显示时加入编号和来源列表，`ModelTextDelta` 和下一轮的纯文本均保留模型原文。签名和加密内容只在原生回放中保留。

1. **`system_prompt` 映射**：OpenAI Chat 作为首条 `system` 消息发送；Anthropic、Gemini 与 OpenAI Responses 直接写入对应的顶层字段（`system` / `systemInstruction` / `instructions`）。
2. **思考签名回传**。Anthropic 与 Gemini 将签名及其所在的内容块存入 `ConversationMessage.provider_replay`。后续请求命中相同协议、Provider 名称和模型时按原顺序回传。切换路由时，使用普通文本和工具调用记录重建历史。
3. **`ToolResult` 消息粒度适配**：内部一条 `MessageRole::Tool` 消息可携带多个 `ToolResult`——映射到 OpenAI 时自动拆分为多条独立的 `role: tool` 消息，映射到 Anthropic/Gemini 时合并为一条 `user` 消息内的多个结果块。
4. **缺失 `ToolCallId` 兜底**：针对 Gemini 等部分接口可能不返回调用 ID 的情况，适配器在解析响应时**带上单次请求的唯一递增编号生成合成 ID（如 `gemini_call_<request_seq>_<index>`）**，避免并发会话撞号，保证下游 `StepRecord` 配对唯一；回传时按对应 `tool_name` 映射回 `functionResponse`。
5. **`CacheHints` 逻辑缓存断点翻译**：当 `ModelGenerate` 携带 `cache_hints` 时，Anthropic 适配器负责在对应的系统提示词/工具定义边界及历史断点消息处注入 `cache_control` 标记；OpenAI 与 Gemini 适配器依赖前缀一致自动命中缓存，忽略该逻辑提示即可。
6. **`FinishReason` 归一化映射**：各适配器必须将上游正常结束原因准确映射为 `Stop` / `ToolCalls`，将输出长度触顶映射为 `Length`，将安全/风控过滤映射为 `ContentFilter`，其余未识别结束原因如实保留为 `Other(raw)`，由 `Orchestrator` 严格执行终态判定。

---

## 5. 错误分类与观测指标

### 5.1 错误归属

| 场景 | 错误归属 | 处理方式 |
|---|---|---|
| 鉴权失败、配额耗尽、路由不到模型、`400` 协议拒收 | Tier 2 `SystemError::ModelProviderError` | 立即返回给 `Orchestrator`，终止当前 `Run` |
| 瞬态网络故障 / `429` / `5xx` / 流式半途断线 | 先在内部有限重试；耗尽后转 `SystemError::ModelProviderError` | 重试前视情况发 `ModelStreamReset`，耗尽后终止 `Run` |
| `tool_calls` 参数 JSON 语法损坏 | 不报错（转为 `ToolArguments::Malformed`） | 交由 `Tool` 报 Tier 1 `InvalidToolArgs`，喂回模型纠偏 |
| 外部触发 `RunCancel` / `CancellationToken` | 非故障（正常取消流程） | 立即中断请求与退避，交由 `Orchestrator` 收口 `RunCancelled` |

### 5.2 运行时观测指标

- **请求与延迟**：当前在途请求数、首字延迟（TTFT）、单次生成总耗时；
- **稳定性**：各 Provider 的瞬态重试次数、`ModelStreamReset` 触发次数、按错误原因分类的失败计数；
- **资源与用量**：按模型/Provider 聚合的 `input_tokens`、`output_tokens`、`cached_tokens`、`cache_write_tokens`、`reasoning_tokens`。
