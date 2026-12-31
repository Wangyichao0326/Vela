[English](tool.md) | **中文**

# Tool 模块详细设计

文件访问工具由 `files` 提供只读操作，由 `edit` 提供受策略控制的修改操作。

文件操作集中在 [`builtin/filesystem/`](../../crates/vela-tool/src/builtin/filesystem/)。Context 向模型提供 `files` 和 `edit` 的定义。普通 `ToolList` 只列注册表条目，普通 `ToolExecute` 不执行计划。Orchestrator 调用 filesystem 编译命令，经 Policy 授权后由 `PlanHandler` 在工作池执行。`access.rs` 固定文件描述符并检查动态访问和撤销，`blocking.rs` 处理超时与取消。

## 1. 模块定位与设计原则

`Tool` 是 Vela 内核中所有工具能力的**统一注册表与派发门面**。它作为对等业务模块挂载于 `Bus` 之上，对上为 `Context`、`Policy` 与 `Orchestrator` 提供一致的工具元数据查询与单步执行入口，对下屏蔽“本地函数（Mode A）”与“独立 Bus 模块（Mode B）”两类工具的执行差异。

### 职责边界

- **负责**：
  1. **统一注册表**：维护全部已挂载工具的 `ToolSchema`、`ToolRiskLevel`、默认超时与派发路由，**重名直接报错拒绝**，禁止静默覆盖。
  2. **前置把关**：执行前统一校验工具是否存在、是否命中当前 Profile 的 `ToolFilter`、以及入参是否符合 JSON Schema。
  3. **双模异步派发**：将本地轻量工具（Mode A）派发至内部 `Tokio` 工作池执行；将插件模块工具（Mode B）通过统一子协议转发至 `Bus` 动态 `Opcode`。
  4. **超时、取消与容错**：统一管控单次调用超时与 `CancellationToken` 级联取消；将业务执行异常与插件掉线统一收口为 **Tier 1 错误**交回模型纠偏。
  5. **状态广播**：向外广播 `ToolStarted` / `ToolFinished` 事件供前端实时展示与审计。
  6. **内置工具**。统一注册内置描述符（`files`、`edit`、`shell`、`discover_tools`、`invoke_tool`、`delegate_task`、`worker`、`discover_skills`、`activate_skill` 以及 `InternalOnly` 的 `read_skill_page`），并按配置将 `web_search` 注册为 `ProviderHosted` 或 `Core`/`ModeB`。工作区计划与编排内建工具仍走各自的授权与执行通道，但元数据（Schema、描述、风险等级、可见性类别）统一由 `Tool` 管理。
- **不负责**：
  - 不配置工具白名单策略（归 `Config`，由 `Context` 过滤提示词列表、`Tool` 做执行期兜底复核）；
  - 不执行权限规则裁决或人工审批挂起（归 `Policy`）；
  - 不管理 Mode B 插件的私有状态（如 Browser 页面、MCP 连接等，均归各插件模块自身）；
  - 不承载或转发单层 `SubAgent` 委托（`SubAgent` 由 `Orchestrator` 直接作为普通子 `Run` 派生调度）。

### 核心设计准则

1. **单工具串行契约**：`ToolExecute` 每次只执行 **1 个 `ToolCall`**（由 `Orchestrator` 按序逐个发起），简化取消收口与断点合法性保障。
2. **入口统一校验，工具专注业务**：畸形 JSON（`ToolArguments::Malformed`）与 Schema 校验统一在 `Tool` 入口拦截，返回 `InvalidToolArgs`，各工具实现无需重复校验基础参数结构。
3. **Mode B 协议完全统一**：所有独立 `Bus` 工具模块（MCP、Browser 等）复用同一套标准子协议接入，`Tool` 不为特定插件写定制适配代码。
4. **插件异常降级为 Tier 1**：运行期 Mode B 插件卸载或崩溃导致 `Bus` 投递失败时，转化为模型可见的业务错误，不直接炸毁整轮 `Run`。

---

## 2. 内部架构与执行拓扑

遵循 [bus.zh.md](../foundation/bus.zh.md) 规范，`Tool` 独占一个 OS 线程与双通道邮箱，主循环只做微秒级查表、校验与派发，耗时磁盘与进程 IO 全部交给内部固定 `1~2` 线程的轻量 `Tokio` 运行时处理：

```mermaid
flowchart LR
    Bus["Bus 双通道邮箱"] -->|"优先通道: RunCancel / Shutdown"| Loop["Tool 主循环线程 (无阻塞)"]
    Bus -->|"普通通道: ToolExecute / ToolList / ToolRegister / Mode B 回信"| Loop

    Loop -->|"查表 + 白名单 + 预编译 Schema 校验"| Reg["ToolRegistry (Schema · RiskLevel · Mode A/B 路由)"]

    Loop -->|"Mode A: 派发内置/本地工具"| Pool["内部 Tokio 池 (1~2 工作线程 + spawn_blocking)"]
    Pool -->|"受限文件访问 / 子进程 / 超时与取消"| ModeAExec["files / edit / shell"]

    Loop -->|"Mode B: 登记在途映射并转发"| InFlight["Mode B 在途映射表 (dispatch_id -> ReplyHandle)"]
    Loop -->|"通过动态 Opcode 发往 Bus (ToolInvoke)"| BusMod["BusHandle -> MCP / Browser / 外部扩展"]
    BusMod -->|"异步回信 / BusError 收敛"| Loop

    Pool -->|"ToolFinished + ReplyHandle"| BusOut["BusHandle"]
    Loop -->|"ToolStarted / ToolFinished + ReplyHandle"| BusOut
```

各内部组件职责：

| 组件 | 定位与职责 | 并发与线程边界 |
|---|---|---|
| **主循环线程** | 消费双通道邮箱；响应 `RunCancel` / `Shutdown`；执行入口校验、派发任务并维护 `Mode B` 在途映射与 `active_runs` 取消令牌 | 独占 `Bus` 邮箱消费端，严禁阻塞在磁盘/进程 IO 上 |
| **`ToolRegistry`** | 存储工具描述、预编译好的 `JsonSchema` 校验器与 Mode A/B 处理器路由 | 仅主循环线程读写，天然无锁 |
| **内部 `Tokio` 池** | 执行 Mode A 工具与超时监听：异步子进程直接跑在协程上，同步磁盘遍历/读写通过 `spawn_blocking` 隔离 | 固定 `1~2` 工作线程，避免阻塞异步调度器 |
| **Mode B 在途映射表** | 按 `Tool` 内部全局递增 `dispatch_id` 记录发往独立 `Bus` 模块的请求上下文、启动时间戳与原始 `ReplyHandle`，用于无冲突异步匹配回信与超时清理 | 主循环线程独占维护 |

---

## 3. 消息契约（Command 与 Event）

按照 [protocol.zh.md](../foundation/protocol.zh.md) 的微契约原则，本节定义由 `Tool` 处理的入站 `Command`、面向 Mode B 插件的统一子协议，以及 `Tool` 广播的出站 `Event`。

### 3.1 入站 Command

#### `ToolExecute`（执行单个工具调用）

由 `Orchestrator` 在 `PolicyCheck` 放行后按 `tool_calls` 顺序逐个发送。

```text
ToolExecute (Command)
├── tool_call: ToolCall                // 包含 id, name, arguments (Valid | Malformed)
├── tool_allowlist: ToolFilter         // 当前 Profile 允许的工具范围（执行期兜底复核）
├── timeout_override_ms: Option<u64>   // 可选超时覆盖（不超过全局硬上限）
├── expected_extension: Option<Box<ToolDescriptorSummary>> // 审批依据的扩展描述符快照
└── cancellation: CancellationToken    // 绑定对应 Run 的取消令牌
```

**回信（`Result<ToolResult, SystemError>`）**：
- 正常执行完成、参数错误、工具未找到、超时或 Mode B 插件不可用等均封装在 `ToolResult`（Tier 1 `ModelFacingError`）中正常回信，**不返回 `SystemError`**；
- 仅当 `Tool` 自身遭遇不可恢复基础设施异常时返回 `SystemError`。

#### `ToolList`（查询工具元数据清单）

供 `Context` 过滤组装发往模型的 `Vec<ToolSchema>`，也供 `Policy` 查询各工具的 `ToolRiskLevel`。

```text
ToolList (Command)
└── filter: Option<ToolFilter>         // 可选按白名单/黑名单过滤；None 时返回全部已注册工具
```

**回信（`Result<Vec<ToolDescriptorSummary>, SystemError>`）**：每项包含 `registration_id: u64`、`schema: ToolSchema`、`risk_level: ToolRiskLevel`、`exposure: ToolExposure`（`Core` / `Extension` / `ProviderHosted` / `InternalOnly`）、`main_session_only: bool` 与 `mode: ToolExecutionMode`（`ModeA` / `ModeB` / `FilesystemPlan` / `OrchestratorBuiltin` / `SessionWebSearch` / `ProviderHosted` / `Internal`）。

#### `ToolRegister` / `ToolUnregister`（运行期动态挂接与卸载）

供 Mode B 插件模块（如 MCP 桥接器、Browser 等）在挂载或热卸载时向 `Tool` 注册或注销工具。

```text
ToolRegister (Command)
├── owner_id: String                   // 插件/模块归属标识（用于批量卸载）
├── schema: ToolSchema                 // 工具名称、描述与 JSON Schema
├── risk_level: ToolRiskLevel          // ReadOnly | Mutating | Destructive
├── target_opcode: Opcode              // 该工具在 Bus 上接收 ToolInvoke 的指令 Opcode
└── default_timeout_ms: Option<u64>    // 默认执行超时
```

ToolUnregister (Command)
└── target: ByName(String) | ByOwner(String)
```

**回信**：`ToolRegister` 若发现 `schema.name` 已被占用（或 `parameters_schema` 本身非合法 JSON Schema），立即返回注册冲突/校验错误，**拒绝覆盖**；`ToolUnregister` 返回 `Result<usize, SystemError>`，从注册表摘除目标工具，并将该工具仍在等待的 Mode B 在途请求立即收口为 Tier 1 错误。

#### `ToolDelta`、`ReadSkillPage` 与工作区计划指令（`CompileFilesystem` / `AdmitFilesystem` / `ExecuteFilesystem`）

- **`ToolDelta`**：按指定 `names` 增量查询已注册工具的 `ToolDescriptorSummary`，供扩展按需披露使用。
- **`CompileFilesystem` / `AdmitFilesystem` / `ExecuteFilesystem`**：`files` 与 `edit` 的编译、授权准入与执行三段式内部指令，由 `Orchestrator` 串联 `Policy` 协同驱动。
- **`ReadSkillPage`**：供已激活的技能正文分页读取，模型不可直接调用。

#### `WebSearchBackends`（模型搜索后端更新）

Tool 保留 `web_search` 名称并维护统一的定义：`Hosted` 模式下注册为 `ToolExposure::ProviderHosted` / `ToolExecutionMode::ProviderHosted`（受 `tool_allowlist` 统一控制，不经本地执行通道）；显式指定 `model` 的 `Tool` 模式下，Model 提交可用路由后注册为 `Core` / `ModeB`；未指定 `model` 的 `Tool` 模式（默认）下，只要存在可用官方搜索路由即注册为 `Core` / `SessionWebSearch`，并在调用时严格路由到当前会话模型（仅当其符合条件）；`Off` 或路由不可用时移除。

- 在添加、移除或切换 `web_search` 执行模式（`ModeB` / `SessionWebSearch`）时广播 `ToolRegistryChanged`，通知 Context 与 Policy 刷新工具列表。关闭工具或路由不可用时，Tool 移除工具，在途请求返回 `ToolNotFound`。
- 切换模型路由或 Mode B 目标时，Tool 保留原工具定义，取消旧后端的在途请求，返回 `ToolCancelled` 并说明后端已变更。
- 仅修改默认超时时间时，新预算从下次调用起生效。

对外只接受 `{"query":"Rust 文档"}`，查询须含非空白字符，最多 2048 个字符。Orchestrator 先进行 Policy 检查。Tool 校验白名单和参数后附加已选模型，向 Model 发送 `ToolInvoke`。模型不能通过函数参数指定其他后端。

正常完成时 `ToolOutcome::Success.content` 包含摘要及可用的来源链接。`metadata` 保存 `WebSearchMetadata`，包括模型路由、去重后的来源、累计 Token 用量和截断标记 `truncated`。当模型达到长度限制且已有有效引用时，`truncated` 为 `true`，正文仅包含截断提示与来源链接。截断且没有有效引用时，工具返回错误。来源不携带内部回答的字节偏移。主模型可用这些链接撰写答案。工具模式使用常规 `ToolStarted` 和 `ToolFinished` 事件。

#### 控制面消息响应

- **`RunCancelNotice` / `ShutdownSignal`（优先通道）**：主循环优先出队，立刻触发对应 `run_id`（或全部活跃任务）的 `CancellationToken`，中止 Mode A 执行并清理 Mode B 在途等待。

---

### 3.2 Mode B 统一转发子协议（`ToolInvoke`）

所有 Mode B 插件统一监听各自注册的 `target_opcode` 并处理同一结构的 `ToolInvoke` 指令：

```text
ToolInvoke (Command, 发送至插件注册的 target_opcode)
├── dispatch_id: u64                   // Tool 内部生成的全局唯一派发 ID（并发匹配主键，防止不同会话 call_id 碰撞）
├── tool_call_id: ToolCallId
├── tool_name: String
├── arguments: JsonValue               // 已由 Tool 入口校验通过的合法 JSON 参数
├── timeout_ms: u64
└── cancellation: CancellationToken
```

**回信（`ToolInvokeReply`）**：

```text
ToolInvokeReply
├── dispatch_id: u64                   // 原样带回请求中的 dispatch_id，供 Tool 精确索引 in_flight
└── outcome: ToolOutcome               // Success | Error
```

---

### 3.3 出站 Event

通过 `Bus` 非阻塞广播，供 `Gateway` 实时推送界面与旁路审计订阅：

| 事件名称 | 核心字段 | 触发时机与语义 |
|---|---|---|
| **`ToolStarted`** | `tool_call_id: ToolCallId`, `tool_name: String`, `risk_level: ToolRiskLevel`, `args_summary: String`, `command: Option<String>`, `task: Option<String>` | 入口校验通过、即将进入执行阶段时广播（`args_summary` 为脱敏截断摘要；`command` 仅在通过校验的内置 `shell` 调用上携带完整命令；`task` 仅在委派调用（`worker` / `delegate_task`）上携带完整任务原文） |
| **`ToolFinished`** | `tool_call_id`、`tool_name`、`success`、`output_summary`、`report`、`error_code` | 工作区结果由 Orchestrator 完成授权复核后发布，包含预检失败。普通工具由 Tool 发布。工具执行耗时计入运行指标。TUI 根据实时事件在本地计时。 |
| **`ToolRegistryChanged`** | `reason`, `added`, `removed`, `updated` | 动态工具注册、注销或 `web_search` 后端状态变更时广播，通知 `Context` 与 `Policy` 刷新工具目录 |
| **`ToolException`** | `tool_call_id`, `tool_name`, `reason` | 工具执行出现长时卡顿看门狗告警（如 `shell` 超过 90s 无输出）等异常提示时广播 |

---

## 4. 核心机制详设

### 4.1 入口四步校验与快速失败

收到 `ToolExecute` 后，`Tool` 主循环在不接触工作池的情况下立刻完成四步检查，任一步不通过即直接构造 Tier 1 `ToolResult` 回信（不广播 `ToolStarted` 或直接跳过执行）：

1. **存在性检查**：按 `tool_call.name` 查询 `ToolRegistry`；未命中返回 `ModelFacingError::ToolNotFound`。
2. **白名单复核**：用入参 `tool_allowlist` 再次校验该工具名是否允许执行；被拒同样返回 `ToolNotFound`，防止模型幻觉越权调用。
3. **参数语法检查**：若 `tool_call.arguments` 为 `ToolArguments::Malformed { raw, error }`，直接返回 `ModelFacingError::InvalidToolArgs`（附带解析报错与原始片段提示模型自纠）。
4. **预编译 Schema 校验**：使用工具注册时预编译好的校验器检查 `JsonValue`（必填字段、类型、枚举值等）；不合法则返回可读字段路径的 `InvalidToolArgs`。

### 4.2 Mode A 与 Mode B 异步派发

- **Mode A 派发**：通过校验后立即广播 `ToolStarted`，将参数、`CancellationToken` 和超时时间投递给内部 `Tokio` 池；工作任务完成后直接在协程内广播 `ToolFinished` 并通过 `ReplyHandle` 回信 `Orchestrator`。
- **Mode B 派发与 Bus 故障降级**：
  1. 广播 `ToolStarted`，生成全局递增 `dispatch_id` 并在 `in_flight[dispatch_id]` 登记该次调用，再通过 `BusHandle` 将 `ToolInvoke` 非阻塞投递给插件注册的 `target_opcode`（同时在 `Tokio` 池挂接超时定时器与取消监听）。
  2. 若 `Bus` 投递或异步回信阶段返回 `SystemError::BusError`（如 `NoHandler`、`MailboxClosed`、`ReplyDropped`、`BackpressureTimeout`），说明插件已被卸载或发生异常，`Tool` **将其转换为 Tier 1 错误**（`NoHandler` 转 `ToolNotFound`，其余转 `ToolExecFailed`）并广播 `ToolFinished` 后回信，保障主对话不断裂。

### 4.3 超时、取消与协作式原子收口

Tokio 中已启动运行的 `spawn_blocking` 闭包无法仅靠丢弃 `JoinHandle` 中断；若在后台线程仍在写文件或遍历磁盘时就提前回信 `ToolCancelled`，会导致 `Orchestrator` 释放会话锁并报告 `RunCancelled` 后后台工作仍在继续修改工作区。因此所有工具执行严格遵循**“协作取消 + 等待收口完成再回信”**准则：

1. **`shell`（独立会话的异步子进程）**：
   - 在 `Tokio` 协程中通过 `tokio::select!` 同时监听子进程退出、超时定时器与 `CancellationToken`；
   - 一旦触发超时或取消，立即向该会话的进程组发送终止信号，并**必须 `.await` 子进程句柄退出回收（`child.wait().await`）**，确认整个进程组已彻底终止后，再广播 `ToolFinished` 并回信 `ToolTimedOut` / `ToolCancelled`。
2. **只读阻塞操作（`files`）**
   - 将 `CancellationToken`（或共享 `AtomicBool`）注入 `spawn_blocking` 内部，在目录遍历批次与按行读取循环中高频检查 `is_cancelled()` 主动提前返回；
   - 触发超时或取消后，外层协程**必须 `.await` `JoinHandle` 等待阻塞闭包真正退出**后，再回信 `ToolTimedOut` / `ToolCancelled`。
3. **文件提交（`edit`）**
   - 在 `spawn_blocking` 内部真正创建临时文件与执行原子重命名（`persist`）之前检查 `CancellationToken`：若在写盘前已取消，立即退出并返回 `ToolCancelled`；
   - **若已进入原子写入/重命名阶段，必须等待 `spawn_blocking` 完成**，并根据真实结果如实返回 `Success`（或存储错误），绝不伪报取消或让后台线程在锁释放后继续落盘。
4. **Mode B 外部插件工具（`ToolInvoke`）**：
   - 触发超时或取消时，通过 `CancellationToken` 通知插件并等待短宽限窗口（如 `3s`）以接收插件有序收口回信；仅当插件失联超过宽限期，才强制从 `in_flight` 摘除条目返回 `ToolTimedOut` / `ToolCancelled` 并输出孤儿调用告警日志。
5. **防重复回信**：无论是正常完成、超时、取消还是 Mode B 插件卸载，通过 `in_flight` 所有权转移确保每次 `ToolExecute` **有且仅回信一次**。

---

## 5. 内置工具清单与约束

| 入口 | 风险与执行方式 | 主要能力 |
| --- | --- | --- |
| `files` | 只读计划，逐项授权 | `list`、`search`、`context`、`read` 可混合执行；`workspace={action:"add", id, path, description}` 可添加命名工作区根目录；`resume` 独占一次调用，按原资源重新授权 |
| `edit` | 变更计划，批量审批 | 创建、覆盖、行区间、片段、顺序编辑和原文锚点。已有文件必须提供版本；仅带 `content` 的创建形式只能写入新路径，撞到已存在目标时错误提示改用带版本的覆盖或锚点形式。全批试算，逐文件提交，按原序报告中断状态 |
| `shell` | 独立命令，按策略裁决 | 支持 `action: run \| wait \| interrupt`（配合 `execution_id`、`wait_ms`）；无 stdin、无控制终端，交互提示立即失败；90s 无输出看门狗触发 `ToolException`，默认空闲中止阈值 `240_000ms`；可用时通过 `files.resume` 查看已捕获输出 |
| `web_search` | 只读（`Hosted` / `ModeB`） | 仅接受 `{"query": "..."}`，根据 `WebSearchBackends` 配置走供应商托管搜索或 Mode B 模型检索 |
| `discover_tools` | 只读 | 按关键词和 `offset` 搜索，每页至多八个完整 Schema，返回 `next_offset` 和已加载名称 |
| `invoke_tool` | 由目标决定 | 编排器解析 `name` 和 `arguments`，校验已发现的扩展后以真实名称和参数送审 |
| `delegate_task` | 只读（由 `Orchestrator` 接管） | 标准模式只读委派；派生单层只读 `SubAgent` 并行调研（在混合 `Manager` 会话中隐藏） |
| `worker` | `ReadOnly` / `Mutating`（由 `Orchestrator` 接管） | 混合模式统一委派工具，路由到 `[hybrid].worker`；支持 `task`、可选 `mode`（`"read_only"` \| `"write"`）、可选 `resume`（传 `agent_id` 续聊原调研子会话并直接升级为写模式）与可选 `thinking_effort`。只读调用（全新或续聊）可并行，`write` 调用串行执行。非 `Manager` 会话不可见 |
| `discover_skills` | 只读（由 `Skill` 接管） | 分页发现本地可用 Agent Skills 元数据 |
| `activate_skill` | 由 `Skill` 接管（需审批） | 在当前 Run 内激活指定技能并注入正文 |

`files` 每批最多 16 项。路径相对于工作目录，大小写按 `list` 显示的名称填写。编译时能定位到单项的错误会标出从零开始的 `ops[i]`，并保留格式合法的 `id`。批次超长时标出第一个超限项。

- `search` 用 `glob` 筛选路径，用 `query` 搜索正文。列出 Markdown 文件可用 `{"id":"docs","op":"search","glob":"*.md"}`。加入 `"query":"TODO","output":"files"` 后，仅返回正文含有 TODO 的 Markdown 文件。
- 省略 `query` 时默认输出文件名。有 `query` 时默认输出 `matches`。`count` 统计正文命中次数，必须提供 `query`。仅 `matches` 支持非零的 `context_before` 和 `context_after`。完成搜索且没有命中时，结果标题标明零命中，`count` 则显示 `total: 0`。
- 同一文件的多段内容可用一次 `read` 读取，例如 `"ranges":[[1,3],[9,9]]`。行号从 1 开始，包含两端，每批合计最多 64 个区间。各次调用独立授权和读取，不跨调用复用文件正文。
- `read` 的 `max_bytes` 包含版本头、路径、行号和换行符。命中行或搜索结果上的 `[version=…]` 头就是 `edit` 需要的 `version`。遇到 `capture_limit` 时，按提示用 `start_line` 从首个未读完的行继续。若本次选中的第一行就放不下，按提示增大 `max_bytes` 并单独重试该项。单项最多捕获 512 KiB，超过此上限的行只能显示预览。`resume` 只能翻阅已捕获的内容。
- `[version=…]` 标签在一次会话内按内容寻址：以相同字节重写（`touch`，或编辑器换新 inode 保存）不会使其失效，字节一旦变化就以 `stale_version` 失败。标签在同一会话的多个轮次间持续有效，在策略模式变更、会话删除或进程重启后失效。遇到 `stale_version` 且尚未提交任何改动时，重新读取后重试即可。
- 成功提交的 `edit` 会在回执中给出每个写入文件的新 `[version=…]`，格式与 `read` 一致，因此同一文件的连续编辑可以直接沿用该标签，无需重新读取。由于标签按内容寻址，提交之后文件再被修改仍会以 `stale_version` 失败。
- 锚点未命中仍是零写入的 Tier 1 错误，但会指出值得排查的行：仅行内空白不同时报 `snippet_not_found (whitespace differs at line N)`，首行存在但后续行不匹配时报 `snippet_not_found (first line at N, rest differs)`。两种提示都不会回显文件内容。

`ToolExecute.expected_extension` 携带审批所依据的描述符。执行前再次检查当前注册项的注册 ID、可见性、Schema、风险和执行方式，发现差异时拒绝执行。

`ReadSkillPage` 仅供已获批的技能正文分页，模型不可直接调用。

## 6. 参考实现选型（Tokio 生态）

本节为推荐的 Rust 高性能实现选型，用于落盘编码参考（不锁定对外契约）：

| 能力域 | 推荐 Crate | 选用理由 |
|---|---|---|
| **内部异步池与通道** | `tokio` (`worker_threads = 1~2`), `tokio-util` | 提供轻量异步调度、`tokio::sync::{mpsc, oneshot}`、`CancellationToken`、`spawn_blocking` 与精准超时 |
| **Schema 预编译与生成** | `jsonschema`, `schemars`, `serde_json` | 注册期预编译 `JsonSchema` 实现微秒级校验；内置工具用 `schemars` 从 Rust 结构体自动生成 Schema |
| `files.list`、`files.search` | `ignore`、`regex`、`globset` | 对已授权的文件执行共享遍历、过滤和多查询匹配 |
| `files.read`、`files.context` | `rustix`、`memchr` | 按受限文件描述符读取与核验版本，定位行区间 |
| `edit` | `tempfile`、`similar` | 同目录暂存、独占创建或原子替换，生成有界差异 |
| **`shell`（执行）** | `tokio::process::Command` + `process-wrap`（或 `nix`/`libc`） | 异步读取管道流并配合 `tokio::select!` 毫秒级取消；Unix 用独立会话（`setsid`，无控制终端）加进程组强杀，Windows 用 Job Object |

---

## 7. 错误归属与观测指标

### 7.1 错误归属

入口参数错误使用 Schema 位置和约束信息，最多报告四项。解析失败时只列出 schema 接受的值，不回显原始 JSON 或被拒绝的值。仅对已知核心工具参数名提示多余字段，隐藏任意未知键和值。工作区文件的 I/O 错误不回显绝对路径或系统异常。该约束适用于错误消息，原调用参数仍遵循会话与事件各自的存储规则。

| 场景 | 错误归属 | 处理方式 |
|---|---|---|
| 工具未注册、不在 Profile 白名单、Mode B `NoHandler` | Tier 1 `ModelFacingError::ToolNotFound` | 封装进 `ToolResult` 交回模型 |
| 畸形 JSON 参数或不符合 `JsonSchema` | Tier 1 `ModelFacingError::InvalidToolArgs` | 在入口直接拦截，封装进 `ToolResult` 交回模型自纠 |
| 文件不存在、替换文本不匹配、Shell 非零退出、Mode B 掉线 | Tier 1 `ModelFacingError::ToolExecFailed` | 封装进 `ToolResult`（附清晰错误细节）交回模型 |
| 工具执行超过时限 | Tier 1 `ModelFacingError::ToolTimedOut` | 强杀任务/进程后封装进 `ToolResult` 交回模型 |
| `Tool` 内部工作池崩溃或严重基础设施故障 | Tier 2 `SystemError` | 返回给 `Orchestrator` 终止当前 `Run` |

### 7.2 运行时观测指标

- **注册与负载**：已注册 Mode A / Mode B 工具总数、当前在途执行数（Mode A 协程数 / Mode B 等待数）；
- **执行与稳定性**：按 `tool_name` 统计调用次数、Tier 1 失败率、超时次数、取消次数与单次执行耗时分布（P50 / P95）。
