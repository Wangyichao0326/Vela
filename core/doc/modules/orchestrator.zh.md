[English](orchestrator.md) | **中文**

# Orchestrator 模块详细设计

编排器在普通审批前排除隐藏或已移除的入口，错误保留原次序。子会话可使用 `files` 和 `shell`，提示词要求 shell 只读使用，禁止编辑和再次委托。

> 本文档是 [整体架构设计](../architecture.zh.md) 与 [公共消息契约与领域协议](../foundation/protocol.zh.md) 的配套模块详设，定义 Vela 单层执行协调器（`Orchestrator`）的职责边界、非阻塞 Step 状态机、消息契约、会话串行锁、副作用边界取消收口及 `WorkingState` 轻量化维护机制。

`files` 与普通工具按原调用顺序排队。编排器保留原计划，串联 Tool 编译、Policy 裁决和 Tool 受限执行。内部 `PreflightFilesystem` 只验证许可。

编排器在审批前检查 Step 剩余空间，按调用分配正文预算。当前 Run 独占单次续读句柄，跨步保留，切换模式或结束 Run 后失效。

`edit` 等本步 InProgress 记录写入成功后派发。取消或模式切换时等待在途编辑的真实结果，保留部分提交信息。切换模式重置版本标记。

---

## 1. 模块定位与设计原则

`Orchestrator` 是 Vela 内核中推进单轮对话执行的**单层 Step 状态机总控模块**。它作为对等业务模块挂载于 `Bus` 之上，不亲自处理持久化、上下文拼装、模型请求、权限判断或工具执行，而是通过标准 `Command / Reply` 协调各对等模块按可预测的节奏完成每一步，并统一兜底并发锁、步数上限与中途取消。

### 职责边界

- **负责**：
  1. **会话串行门禁**：维护活跃会话锁表，确保同一 `session_id` 在同一时刻最多运行一个活跃 `Run`，不同会话天然并发。
  2. **显式 Step 状态机推进**：按“输入落盘 → 上下文组装 → 模型推理 →（若有工具）分流（普通工具整批审批后串行执行；只读 `worker` / `delegate_task` 委托（全新或续聊）免审免 `Tool` 直接并行派生子 Run，带 `mode = "write"` 的 `worker` 进入串行队列）→ 原子提交 Step”推进单轮循环。
  3. **Run 级配置冻结与优先级解析**：在启动阶段按 `RunStart.profile_id` > `SessionMeta.default_profile_id` > `Config.core.default_profile` 顺序解析并冻结 `ProfileSnapshot`。
  4. **步数上限**。所有 Run 受 `ProfileSnapshot.max_steps` 约束。混合模式的只读 Worker 还会在步与步之间检查调查预算，预留最后一步返回报告。
  5. **中途取消与历史合法性收口**：优先响应 `RunCancel` / `Shutdown`，按“是否已产生工具副作用”边界决定丢弃半步或补齐取消态 `StepRecord` 落盘，并向并行在途的所有子 Run 级联取消，随后释放会话锁。
  6. **轻量任务进度卡维护**：按 `run_id` 在内存中维护轻量化 `WorkingState`，随每步结果更新后传入下一步 `ContextAssemble`。
- **不负责**：
  - 不持久化对话历史（归 `Session`）；
  - 不组装 Prompt、不做观测遮罩或摘要压缩（归 `Context`）；
  - 不缓存或转发半截流式文本（由 `Model` 直出给 `Gateway`）；
  - 不做权限规则裁决或挂起审批（归 `Policy`）；
  - 不直接执行普通工具，也不递归嵌套调起自身状态机（单层 `SubAgent` 协作由自身直接创建子会话并以普通子 `RunState` 推进，子 Run 内部禁止再次派生）。

### 核心设计准则

1. **显式状态机，不依赖纯事件连锁**：主流程由 `Orchestrator` 收到各模块 `Command` 的明确 `Reply` 后单向推进，保证步数边界、落盘顺序与锁释放绝对可控。
2. **主循环全程非阻塞**：`Orchestrator` 独占一个 OS 线程与双通道邮箱，发完异步指令立即返回消费下一条消息；`RunCancel` 与 `Shutdown` 走优先通道随时插队生效。
3. **先验证后领号，避免空转锁乱序**：`RunStart` 先通过内存占位锁拦截并发请求，待 `SessionLoad` 与 `ConfigGetProfile` 校验通过后分配正式 `run_id`。根 Run 等待 `SessionAppendUserMessage` 取得写入权并持久化输入后才回信并广播 `RunStarted`。
4. **取消收口以副作用为界**：未进入工具执行阶段前取消直接丢弃未完成草稿；一旦发出过任意 `ToolExecute`，则等待在途工具取消返回并补齐完整 `StepRecord` 落盘，绝不留悬空 `tool_call`。

---

## 2. 内部架构与非阻塞模型

遵循 [bus.zh.md](../foundation/bus.zh.md) 规范，`Orchestrator` 独占一个 OS 线程与双通道邮箱，通过内存状态表同时并发管理多个不同会话的 `Run`：

```mermaid
flowchart LR
    Bus["Bus 双通道邮箱"] -->|"优先通道: RunCancel / Shutdown"| Loop["Orchestrator 主循环线程 (纯内存状态机)"]
    Bus -->|"普通通道: RunStart / 各模块异步 Reply / 内部超时回调"| Loop

    Loop -->|"互斥门禁: session_id -> SessionLockState"| Locks["SessionLocks (PendingInit / Active)"]
    Loop -->|"状态追踪: run_id -> RunState"| Runs["ActiveRuns (Step 状态机 · WorkingState · CancellationToken)"]
    Loop <-->|"登记 / 触发 RunStart 初始化锁超时"| Timer["轻量 InitTimeout 调度器 (独立计时线程)"]
    Loop -->|"派发异步 Command / 广播 Run* & Step* Event"| BusOut["BusHandle"]
```

各内部组件职责：

| 组件 | 定位与职责 | 并发与线程边界 |
|---|---|---|
| **主循环线程** | 消费优先/普通通道消息；推进所有在途 `RunState` 状态机；处理初始化、取消与优雅停机 | 独占 `Bus` 邮箱消费端，单次回调纯内存微秒级完成 |
| **`SessionLocks`** | 维护 `session_id -> SessionLockState`（`PendingInit` 启动校验占位、`Active(run_id)` 或 `Deleting` 删除排他门禁） | 主循环线程独占读写，无锁并发隔离 |
| **`ActiveRuns`** | 按 `run_id` 存储本轮冻结配置、累积用量、取消令牌、轻量 `WorkingState` 与当前步在途上下文（受全局 `max_active_runs` 上限约束） | 主循环线程独占维护，终态收口时立即清理 |
| **轻量 `InitTimeout` 调度器** | 仅守护 `RunStart` 的 `PendingInit` 锁获取超时（`core.init_timeout_secs`），到期向 `Orchestrator` 优先通道投递 `InitTimeoutTick { session_id, generation }`；不参与 Run 执行时长控制 | 独立轻量计时线程，与主循环解耦，仅做定时唤醒 |

---

## 3. 消息契约（Command 与 Event）

按照 [protocol.zh.md](../foundation/protocol.zh.md) 的能力微契约原则，本节定义由 `Orchestrator` 处理的入站 `Command`、对外发起的协同指令，以及广播的出站 `Event`。

### 3.1 入站 Command

#### `RunStart`（启动单轮执行）

由 `Gateway` 发送，请求在目标会话上启动一轮新的 Agent 执行（单层 `SubAgent` 子 Run 由 `Orchestrator` 在内部直接派生创建，不经 `Bus` 绕行 `RunStart`）。

```text
RunStart (Command)
├── session_id: SessionId                // 目标会话 ID
├── input: ConversationMessage           // 用户输入（role 必须为 User）
├── profile_id: Option<ProfileId>        // 本轮可选指定的 Profile（优先级最高）
├── policy_mode: Option<PolicyMode>      // 可选，覆盖所选 Profile 在本轮使用的权限模式
├── root_session_id: Option<SessionId>   // 显式透传根会话 ID；缺省则取 SessionMeta.root_session_id
└── parent_run_id: Option<ParentRunId>   // 可选父运行标识（仅预留；SubAgent 由 Orchestrator 内部直接注入）
```

**回信（`Result<RunStartReply, SystemError>`）**：

```text
RunStartReply
├── run_id: RunId                        // 正式分配的本轮唯一运行标识
├── session_id: SessionId
├── root_session_id: SessionId
└── resolved_profile_id: ProfileId       // 三层优先级解析后最终生效的 ProfileId
```

> **受理与校验顺序**：收到 `RunStart` 后先同步检查 `SessionLocks`（命中直接返回 `SystemError::SessionBusy`）；通过后写入 `PendingInit` 占位锁并异步查询 `SessionLoad` 与 `ConfigGetProfile`。全部校验通过后再分配 `run_id`、将正式 `RunState` 写入 `ActiveRuns`。根 Run 成功提交首条输入后再回信 `RunStartReply` 并广播 `RunStarted`；若任意前置校验失败（如 `SessionNotFound`、`ProfileNotFound`、`BusError`），立即摘除占位锁并直接向 `RunStart` 回信对应 `SystemError`。

#### `SetPolicyMode`（动态调整权限模式）

命令接收 `policy_mode` 和可选的 `session_id`。指定会话时，更新该会话中正在启动或运行的任务。省略会话时，保存用户级 `[core].policy_mode` 并用所选模式更新所有活跃运行。等待中的工具审批会重新评估。

新一轮启动时按 `RunStart.policy_mode`、全局模式、Profile 模式的顺序取值；三者都未设置时取 `WorkspaceAuto`（`PolicyMode::default()`）。子代理继续受父运行和已配置的子代理 Profile 约束；混合模式下的 `Worker` 使用独立系统提示词，沿用父会话的权限模式和步数上限。模型路由、可选的 `thinking_effort` 和工具权限按本次委派确定。

#### `RunCancel`（取消指定运行）

由 `Gateway`（或内部停机/级联管理）发送，**走 `Orchestrator` 优先通道**确保高负载下仍能即时送达（父对子的级联取消由 `Orchestrator` 在主循环内存直接触发）。

```text
RunCancel (Command，优先通道)
├── run_id: RunId
└── reason: CancelReason                 // UserRequested | ParentCancelled | Timeout | SystemShutdown | SystemError
```

**回信（`Result<RunCancelAck, SystemError>`）**：
- 若目标 `run_id` 处于活跃状态（或正处于即将启动的初始化收口期）：立即触发对应 `CancellationToken`，标记取消状态并返回 `Ok(RunCancelAck { accepted: true })`（实际终态以异步收口后广播的 `RunCancelled` 事件为准）。
- 若 `run_id` 已结束或不存在：幂等返回 `Ok(RunCancelAck { accepted: false })`，不视作系统异常。

#### `RunListActive`（查询当前活跃 Run）

由 `Gateway` 在客户端断线重连（`session.get`）时调用，返回指定 `root_session_id`（或 `session_id`）下当前正在执行的活跃 `run_id`、所处 `StepPhase`、`step_index`、`policy_mode` 及 `parent_run_id` 列表；无活跃 Run 时返回空列表。

#### `PreflightFilesystem`

由 `Gateway` 或控制面发起的工作区计划预检指令，校验并编译当前操作计划。

#### `SessionTrash` / `FolderTrash`（受锁保护的删除门禁）

由 `Gateway` 在响应 `session.delete` / `folder.delete` 时发送给 `Orchestrator`（不再先查 `RunListActive` 再直调 `Session`）：
- **`SessionTrash { session_id }`**：在主循环内原子检查目标会话及其派生子会话的 `SessionLocks`——若任一存在 `PendingInit` / `Active` / `Deleting`，直接返回 `SystemError::SessionBusy`；否则写入 `SessionLocks[session_id] = Deleting` 占位锁，转发 `SessionDelete` 给 `Session` 完成软删落盘后移除占位锁。
- **`FolderTrash { folder_id }`**：先查询该目录下活跃会话集合并校验对应 `SessionLocks` 均无运行中任务（同时短暂阻塞新 `RunStart` 穿透），全部加 `Deleting` 占位锁后转发 `FolderDelete` 给 `Session`，落盘后统一释放占位锁。

#### 控制面消息响应

- **`Shutdown`（优先通道，两阶段第一阶段）**：由 `BusRuntime` 下发。停止受理新的 `RunStart`（直接返回 `BusError` / 停机拒绝），对当前所有 `ActiveRuns` 统一触发 `CancelReason::SystemShutdown` 并走安全收口流程；待全部在途 `Run` 完成当前 Step 合法清理、拿到最后一次 `SessionCommitStep` 提交确认并释放锁后，关闭计时器并退出主循环（随后第二阶段才关闭 `Session` 等被动模块）。

---

### 3.2 对外协同 Command

`Orchestrator` 通过点对点异步 `Command` 协调下列模块，并订阅 `Config` 广播的 `GlobalPolicyMode`（全局策略模式变更）与 `ConfigUpdated`（用于通过 `ConfigGetHybrid` 刷新混合路由）事件：

| 目标模块 | 发起的 `Command` | 调用时机与消费要点 |
|---|---|---|
| `Session` | `SessionCreate` | 父 Run 触发 `SubAgent` 委托时，直接申请创建继承 `root_session_id` 与 `working_directory` 的独立子会话 |
| `Session` | `SessionLoad` | 启动阶段加载 `SessionMeta` 校验会话与工作区 |
| `Config` | `ConfigGetProfile` | 启动阶段（含派生子 Run 初始化）按三层优先级解析 `ProfileId`，拉取并冻结本轮 `ProfileSnapshot` |
| `Config` | `ConfigGetHybrid` | 收到 `ConfigUpdated` 且涉及 `Hybrid` / `Core` / `Providers` 时拉取；较新的 `HybridSnapshot` 决定后续新启动 Run 的 `SessionRole` 与子角色路由 |
| `Config` | `ConfigSetPolicyMode` | 响应全局 `SetPolicyMode` 时持久化/同步更新 `core.policy_mode` |
| `Skill` | `PrepareSkills` / `SkillUpdateModes` | 开局或模型调用 `activate_skill` 时准备/激活本轮技能；模式变更时通知 `Skill` 重算挂起激活 |
| `Session` | `SessionAppendUserMessage` | 正式开始 Step 循环前将本轮 `input`（或子 Run 的任务指令）落盘，拿到当前会话基线 `seq` |
| `Context` | `ContextAssemble` | 每步开始时传入 `session_id`、冻结 `ProfileSnapshot`（含 `config_revision`）、`expected_seq`、本步刚提交的 `committed_delta`、当前 `WorkingState`、`last_usage`、`last_usage_seq`、`is_final_step`、本 Run 的 `role` 与 `allow_write`、以及 `CancellationToken` |
| `Model` | `ModelGenerate` | 以 `ModelVisibility::UserFacing` 发起推理，透传 `config_revision` 与 `model_input.allow_hosted_web_search`，Model 再按搜索配置与模型能力决定是否注入原生搜索。成功的 `web_search` 调用将内部模型用量计入 Run 总量，主模型上下文统计保持独立。返回 `assistant_message`、`usage`、`finish_reason` |
| `Policy` | `PolicyCheck` / `AuthorizeFilesystem` / `PolicyUpdateModes` | 当模型返回包含普通工具调用或工作区计划时送审；策略模式变更时通知 `Policy` 重算挂起审批 |
| `Tool` | `ToolExecute` / `CompileFilesystem` / `AdmitFilesystem` / `ExecuteFilesystem` | 对放行的普通工具串行执行，或按编排流水线驱动 `files` / `edit` 计划的编译、准入与执行（所有委派工具均由 `Orchestrator` 自行处理） |
| `Session` | `SessionCommitStep` | 纯文本回复、**普通工具执行完或并行子 Run 结束收口时（按 `(run_id, step_index)` 原地更新）**、或有副作用的中途取消后落盘 `StepRecord`，最终全部完成时刷新 `last_usage_seq` |
| `Session` | `SessionFinishRun` | 任意 `Run` 抵达终态（`Completed` / `Failed` / `Cancelled`）且历史提交完毕、准备释放锁之前调用，持久化本轮 `RunOutcome` 摘要供断线重连查询 |
| `Session` | `FolderList` / `SessionList` / `SessionDelete` / `FolderDelete` | `FolderTrash` 门禁先枚举目录下活跃会话并加锁，确认无活跃任务后再安全转发软删命令 |

> **取消广播联动**：当 `Orchestrator` 收到 `RunCancel` 并触发 `CancellationToken` 后，除依靠共享令牌直接中断下游异步执行器外，亦按约定通过优先通道向 `Context`、`Model`、`Policy`、`Tool` 等持有挂起状态的模块广播/转发对应 `run_id` 的取消通知，确保任何等待状态（如人工审批挂起）被第一时间清理。

---

### 3.3 出站 Event

通过 `Bus` 非阻塞广播，供 `Gateway` 实时推送界面及审计、计费等旁路模块消费：

| 事件名称 | 核心字段 | 触发时机与语义 |
|---|---|---|
| **`RunStarted`** | `session_id`, `root_session_id`, `run_id`, `parent_run_id`, `parent_tool_call_id`, `profile_id` | 子 Run 的 `parent_tool_call_id` 指向发起委派的父工具调用，普通 Run 留空 |
| **`ToolStarted` / `ToolFinished`** | `tool_call_id`, `tool_name`, 参数或结果摘要 | 每个委派调用（`delegate_task` / `worker`）在父 Step 进入工具执行阶段时广播开始事件，结果确定时单独广播结束事件。工作区调用在审批通过、进入执行时广播开始事件，调度器在最终结果确定后广播结束事件。预检拒绝和未派发的取消只广播结束事件 |
| **`StepStarted`** | `step_index: u32`, `max_steps: u32` | 每步发起 `ContextAssemble` 前广播，便于前端展示步数进度（如 `第 3/20 步`）。`max_steps` 为当前生效上限：只读 worker 取 `profile.max_steps` 与调查预算的较小值，达到调查预算后可能缩小，空报告补报时可能加一 |
| **`StepFinished`** | `step_index: u32`, `has_tool_calls: bool`, `usage: TokenUsage`, `status: Complete \| Cancelled` | 当前 `StepRecord` 最终定稿（`Complete` / `Cancelled`）落盘成功后广播（`InProgress` 不广播） |
| **`RunFinished`** | `outcome: RunOutcome::Completed { total_steps, total_usage, finish_reason, truncated }` | 模型返回合法结束文本且提交 `Session` 及 `SessionFinishRun` 成功后广播（`truncated = true` 表示因 `FinishReason::Length` 截断收尾；若为子 Run，同时在 `Orchestrator` 内存直接将最终文本写回父 Run 并唤醒推进） |
| **`RunFailed`** | `outcome: RunOutcome::Failed { error: SystemError, total_steps }` | 遭遇任意 Tier 2 `SystemError`（含 `MaxStepsExceeded`）并安全释放锁后广播 |
| **`RunCancelled`** | `outcome: RunOutcome::Cancelled { reason: CancelReason, total_steps }` | 取消收口完成、历史保证合法且会话锁释放后广播 |

> 注：以上所有事件信封的 `TraceContext` 均由 `Orchestrator` 完整填充 `session_id`、`root_session_id`、`run_id`、`parent_run_id` 及当前 `step_index`（Run 级首尾事件可按阶段填入），保证 [gateway.zh.md](./gateway.zh.md#L150-L163) 的无状态树状路由零额外状态即可精准投递。

---

## 4. 核心机制详设

### 4.1 启动校验、三层 `ProfileId` 解析与占位锁

为同时保证“并发请求不穿透”与“无效会话/配置不生成脏 `run_id`”，`RunStart` 的初始化分为 4 个确定性阶段：

1. **入口预检、全局并发上限与占位锁（带初始化超时）**：
   - 校验 `input.role == MessageRole::User`、输入包含有效文本或图片（`has_text() || has_image()`），且当前无 `FolderTrash` 门禁占用；
   - 检查 `ActiveRuns.len() + pending_inits >= core.max_active_runs`：超出全局活跃 Run 上限直接回信 `Err(SystemError::SessionBusy)`；
   - 查询 `SessionLocks`：若目标 `session_id` 已存在 `PendingInit`、`Active(_)` 或 `Deleting`，立即向 `RunStart` 回信 `Err(SystemError::SessionBusy)`；否则登记 `SessionLocks[session_id] = PendingInit` 并为初始化阶段设置兜底超时（如 `10s`），防止异常丢信导致占位锁永久残留。
2. **加载会话与确定配置优先级**：
   - 发送 `SessionLoad { session_id, view: LoadView::Effective }`（只需轻量拉取 `SessionMeta` 校验存在性与工作区信息；若目标会话不存在或已进回收站，返回 `SessionNotFound`）；
   - 按以下 **3 层优先级（从高到低）** 确定请求的 `ProfileId`：
     1. `RunStart.profile_id`（用户/调用方本轮显式指定）；
     2. `SessionMeta.default_profile_id`（会话自身绑定的默认配置）；
     3. `None`（交由 `ConfigGetProfile` 回落到 `Config.core.default_profile`）。
   - 发送 `ConfigGetProfile { profile_id }` 获取并冻结 `ProfileSnapshot`。
3. **落盘开局用户输入并正式领号**：
   - 若前两步任一失败，立即移除 `PendingInit` 锁并回信对应的 `SystemError`（`SessionNotFound` / `ProfileNotFound` / `BusError`）。
   - 全校验通过后，分配全局唯一 `RunId`，将 `SessionLocks[session_id]` 升级为 `Active(run_id)`，在 `ActiveRuns` 创建 `RunState`（初始 `step_index = 1`，构造轻量初始 `WorkingState`），暂存调用方的回信句柄。
   - 随后发送 `SessionAppendUserMessage` 将本轮用户输入落盘并记录返回的 `seq`，收到 `SessionBusy` 或写入失败时释放本地锁，直接向调用方返回错误。成功后回复 `Ok(RunStartReply)` 并广播 `RunStarted`，携带 `expected_seq = seq` 与该条增量 `committed_delta` 正式进入第 1 步 `ContextAssemble`。

> **极端竞态保护**：若 `RunStart` 已进入 `PendingInit` 阶段但尚未回信时收到系统 `Shutdown`，`Orchestrator` 直接向挂起的 `RunStart` 回信停机错误并摘除占位锁。

---

### 4.2 单步状态机、工具与 SubAgent 混合调度及 `max_steps` 边界

`RunState` 内部的推进阶段（`StepPhase`）严格按单向状态流转：

```text
StepPhase
├── AppendingUserInput                     // 等待 SessionAppendUserMessage 回信
├── PreparingSkills                        // 等待 Skill 模块完成本轮技能准备
├── AssemblingContext                      // 等待 ContextAssemble 回信
├── GeneratingModel                        // 等待 ModelGenerate 回信
├── CheckingPolicy { assistant_msg, usage } // 等待普通工具批次的 PolicyCheck 回信（无普通工具时跳过）
├── ExecutingTools {                       // 分组调度 tool_calls[0..N]：普通工具、工作区计划与带 `mode = "write"` 的 `worker` 进串行队列；只读委派（全新或续聊）按并发上限分批并行派生
│       assistant_msg, usage,
│       verdicts,                          // 仅覆盖普通工具索引（不含 `files`/`edit` 与委派）
│       results: Vec<Option<ToolResult>>,  // 按原始 tool_calls 索引填槽
│       pending_normal: VecDeque<PendingNormalTool>, // 按调用顺序的串行队列：Ordinary(verdict) | Filesystem | WorkerSerial
│       in_flight_normal: Option<usize>,   // 当前在途串行槽位索引
│       pending_children: VecDeque<PendingSubAgent>, // 受单步并行上限排队的只读委派槽位（全新或续聊）
│       commit_in_flight: bool,            // 防止多次并行完成触发重叠 SessionCommitStep
│       active_children: HashMap<u64, ChildTaskState>, // 在途子任务 (Spawning { slot_idx, task, mode, resume, thinking_effort, role, child_session_id } | Running { mode, child_session_id })
│       active_child_runs: HashMap<RunId, u64>         // 子 RunId -> 任务标识映射
│   }
├── CommittingStep {                       // 等待最终 StepRecord(Complete) 的 SessionCommitStep 回信
│       step_record, intent: CommitOutcomeIntent
│   }
└── FinishingRun                           // 等待 SessionFinishRun 落盘确认并收口释放锁
```

关键流转规则：
1. **步数上限（`max_steps`）与 `FinishReason` 终态判定**：
   - `StepIndex` 从 `1` 开始。每轮 `Run` 最多执行 `profile.max_steps` 步。进入实际末步时向 `ContextAssemble` 传入 `is_final_step = true`。末步保留原生工具列表以复用缓存，但不会执行新的工具调用。
   - 混合模式的只读 `worker` 每次新建或 `resume` 都有独立的调查预算。默认最多调查 12 步、90 秒或累计输出 12,288 token。Manager 明确请求 `high`、`xhigh` 或 `max` 时，预算增至 24 步、180 秒或 24,576 token。档位取自请求值，模型实际推理档位仍按能力调整。任一阈值达到后，下一步只汇报已核实的证据和遗漏范围。父 Profile 设置了更小上限时，在该上限内预留汇报步。时间和 token 在步间检查，包含推理 token，正在运行的模型请求和工具可以完成，汇报另需时间。写模式和旧版 `delegate_task` 沿用原步数上限。
   - 混合 Worker 返回空白正文（包括仅有推理内容的 `Stop` 或 `Length`）时，若 `profile.max_steps` 还有余量，提交该步后只再请求一次纯文本报告。补报请求不携带工具定义，已保存的静态前缀保持不变。无剩余步数或补报仍无正文时，返回带 `agent_id` 的 `SubAgentFailed`。写模式 Worker 的该消息还会提醒改动可能已经生效，重试前应先检查工作区。预算触发、补报或截断的报告会提醒 Manager 核对覆盖范围，必要时用同一 `agent_id` 针对遗漏点续查。
   - 收到 `ModelGenerateReply` 后，先累加 `total_usage` 并记录本步 `usage`，再按 **`finish_reason` × `tool_calls`** 分派：
     - **`FinishReason::PauseTurn`（无 `tool_calls`）** 表示托管工具需要续跑。提交当前助手消息和原生回放内容，再进入下一步，不触发本地工具。续跑计入 `max_steps`，最终步骤关闭托管搜索。
     - **`FinishReason::Stop`（无 `tool_calls`）**：构造纯文本 `StepRecord(Complete)`，进入 `CommittingStep { is_final: true, truncated: false }`，落盘并调 `SessionFinishRun` 后发布 `StepFinished` 与 `RunFinished` 并释放锁。
     - **`FinishReason::Length`（无 `tool_calls`）**：表示输出被长度上限截断但已无待执行工具。**不丢弃已生成的半截文本**，将其落盘为 `StepRecord(Complete)` 并以 **`RunOutcome::Completed { truncated: true, finish_reason: Length, .. }` 正常收口发布 `RunFinished`**，由前端明确提示“回复因达到长度上限已截断，可输入继续”。
     - **`FinishReason::ContentFilter` 或 `FinishReason::Other(_)`（无可用正常工具调用）**：**绝不记为完成**，丢弃未落盘的半截草稿（保留上一合法 Step 边界），直接按 `SystemError::ModelProviderError` 终止、调 `SessionFinishRun` 并释放锁发布 `RunFailed`。
     - **`FinishReason::ToolCalls` 但 `tool_calls` 为空**：视为上游协议异常，按 `SystemError::ModelProviderError` 终止发布 `RunFailed`。
     - **存在 `tool_calls`（`ToolCalls` / `Stop` / `Length` 截断参数）** 时检查当前步是否已达实际步数上限。
       - **已达上限**：**不再送审也不执行这批工具**，避免产生无法交回模型收尾的半截副作用，直接以 `SystemError::MaxStepsExceeded` 终止本轮（保留上一完整合法 Step 边界），调 `SessionFinishRun`、释放锁并发布 `RunFailed`。
       - **未达上限**：将 `tool_calls` 中的**普通工具**（经 `PolicyCheck` 整批审批）、**工作区计划调用**（`files` / `edit`，由文件系统预检流水线授权）与**内建委派调用**（只读 `worker`（全新或续聊）/ `delegate_task` 并行，带 `mode = "write"` 的 `worker` 串行）分流：
         - 若存在普通工具：进入 `CheckingPolicy`（允许人工无限等待审批），仅携带普通工具子集向 `Policy` 发送整批 `PolicyCheck`；
         - 若不存在普通工具：跳过 `CheckingPolicy` 直接进入 `ExecutingTools`。
2. **串行队列与按角色的委派调度**：
   - 进入 `ExecutingTools` 后，按原始 `tool_calls` 顺序将所有串行项（普通工具、`files` / `edit` 工作区计划、`mode = "write"` 的 `worker` 调用）放入 `pending_normal`（每次仅取队首 1 项执行），同时将只读委派调用（`mode = "read_only"` 或省略的 `worker`，包括 `resume`，或 `Standard` 会话的 `delegate_task`）作为一组**并行派生**（结果各自按原始 `slot_idx` 写回 `results`，天然保留原序）：
     - **串行队列（按调用顺序逐个执行）**：
       - 若 `verdict` 为 `Deny { reason }`：不调用 `Tool`，直接将 `PolicyDenied` 写入 `results[idx]` 并取下一项；
       - 若 `verdict` 为 `Allow`（普通工具）：标记 `in_flight_normal = Some(idx)`，向 `Tool` 发送单条 `ToolExecute`（透传 `profile.tool_allowlist` 与本轮 `CancellationToken`），收到回信后写入 `results[idx]` 再推进下一项；
       - `files` / `edit` 项走工作区预检、授权与执行流水线（子会话不得新增工作区根：`parent_run_id.is_some()` 时 `workspace_add` 直接以 `PolicyDenied` 拒结）；
       - `WorkerSerial` 项先校验调用（单层守卫、已配置 `hybrid.worker`、白名单），再在 `Orchestrator` 内直接拉起 **`Worker` 子 Run**（`allow_write = (mode == Write)`）。若串行调用传入 `resume`，同样执行加载、归属与忙碌检查。每次需要修改文件时都要显式传入 `mode = "write"`，包括后续修复。即使上一轮可写，本轮省略 `mode` 也默认为 `read_only`。省略 `resume` 即创建新 Worker；`null` 与占位字符串（`none`、`initial`、`null`，不区分大小写、忽略首尾空白）同样按省略处理，其余显式传入的 `resume` 必须是非空、无首尾空白的精确 `agent_id` 字符串。未知（`SessionNotFound`）或不属于本会话的 agent_id 会返回 `InvalidToolArgs`（模型可通过改传正确 agent_id 或省略 `resume` 恢复）且不启动任何 worker，会话忙/锁冲突则返回可重试的 `SubAgentFailed`（消息说明未启动 worker）。省略 `mode` 默认为 `read_only`、省略 `thinking_effort` 走默认（两者的 `null` 也按省略处理）；`thinking_effort` 在新建和续聊时均生效。`WorkerSerial` 调用与其他串行工具一样占用 `in_flight_normal`，因此写模式 Worker 不会与其他串行工具或彼此重叠，但可与同一 step 在途的只读子 Run 重叠。命中全局 `core.max_active_runs` 上限时直接返回可重试的 `SubAgentFailed` 而不排队；
      - **只读委派组（只读 `worker`（全新或续聊）/ `delegate_task`，全部合法项并行派生，不经过 `Tool`）**：
       1. **单层与白名单守卫**：若当前 Run 本身已是子 Run（`parent_run_id.is_some()`），或父 `profile.tool_allowlist` 未允许委派（混合 `Manager` 会话为 `worker`；`Standard` 会话为 `delegate_task`），不创建子会话，直接写入 Tier 1 `ToolNotFound`；
       2. **本地参数校验**：校验任务指令入参（以及 `worker` 的可选 `mode`、`resume`、`thinking_effort`），不合法直接写入 Tier 1 `InvalidToolArgs`；
       3. **子 Profile 合成**：混合运行将 `Worker` 子会话路由到 `hybrid.worker`，按 `ThinkingCapability` 校验/收敛 Manager 传入的可选 `thinking_effort`（省略时走供应商自动档 `None`），沿用父 Profile 的运行设置并排除 `system_prompt`（`read_only` 与 `write` 轮次保持相同的 `tool_allowlist` 以在 `resume` 时命中前缀缓存，并在每条任务消息首行附加 `[mode=read_only]` / `[mode=write]`）；`Standard` 运行仍走 `core.subagent_profile` 路径，`policy_mode = max_strict(parent.policy_mode, child.policy_mode)`，并继续通过 `tool_allowlist` 去掉 `edit`。无论哪种路径，基础 `files` 和 `shell` 始终可用，`allow_write == false` 时 `Orchestrator` 在运行期以 `PolicyDenied` 硬拒 `edit` 与 `mcp__*`，**所有子会话都禁止任何委派工具**，其余可选工具取“角色基线 ∩ 父 `tool_allowlist` ∩ 子 `tool_allowlist`”交集（配置了 `subagent_profile` 时再取交集）；
       4. **有界并行创建并拉起子 Run**：对组内全部合法全新只读项并发向 `Session` 发送 `SessionCreate`，对合法续聊只读项先获取待定会话锁并发送 `SessionLoad`（校验 `meta.parent_session_id == Some(parent.session_id)` 与 `meta.root_session_id == parent.root_session_id`，会话忙则快速失败），均按 `core.max_concurrent_subagents_per_step` 上限（如默认 `4`）并发（同时受全局 `core.max_active_runs` 约束，超出部分（含续聊只读项）暂存于 `pending_children` 随子 Run 完成滚动补位）→ 继承 `root_session_id` 与 `working_directory`，写入 `parent_session_id`、`parent_run_id` → 合成上述子 `ProfileSnapshot` → 在 `Orchestrator` 内直接分配 `child_run_id`、登记 `SessionLocks` 与 `ActiveRuns[child_run_id]`（标记 `parent_link = Some((parent_run_id, slot_idx))`、`role = Worker | Standard`、`allow_write`，仅根 Run 携带新的 `HybridSnapshot`）→ 广播子 Run 的 `RunStarted` 并落盘任务输入。底层 LLM 请求并发与排队上限由 `Model` 按 Provider 透明管控；
       5. **有界并行，无总超时预算调整**：启动该批并行子 Run 时不调整父 Run 的任何计时参数；子 Run 各自独立推进，父 Run 仅在内存中等待子 Run 收口（无墙钟总超时，长任务可自然持续）。
       6. **内存直连收口**：任一子 Run 在 `Orchestrator` 内部走到最终 `SessionCommitStep` `Ack`、完成 `SessionFinishRun` 并释放自身锁后，直接按 `parent_link` 在内存中向父 `RunState.results[slot_idx]` 写入结果——成功时直接取内存中的子 Run 最终 `assistant_message` 文本构造 `ToolOutcome::Success`（`worker` 调用在首行附加 `[agent_id=<child_session_id>]` 供 `Manager` 后续 `resume`）；启动或执行失败返回 `SubAgentFailed`，取消返回不可重试的 `ToolCancelled` 并在消息中保留原因——凡已存在子会话的 `worker` 调用同样在首行附加 `[agent_id=<child_session_id>]`，以便主 Agent 恢复续聊。
   - **合并式 `SessionCommitStep` 原地更新**：每当一个普通工具完成或一个并发子 Run 收口，若此时 `commit_in_flight == false`，立即发起 `SessionCommitStep`（未完成槽位暂填未完成占位结果且 `status = InProgress`——注意不填 `ToolCancelled`，若期间发生进程崩溃，重启时由 `Session` 统一将未完成占位转为 `ToolInterrupted` 与 `StepStatus::Interrupted`）；若期间已有落盘在途，先更新内存 `results[idx]`，待上次 `Ack` 返回后合并提交最新状态。
   - **全部项无一放行（如普通工具全被拒绝）时**：收集完所有 `PolicyDenied` 结果提交 `StepRecord(Complete)` 并进入下一步，让模型看到全部被拒原因以调整策略或向用户解释。
3. **步末定稿与推进下一步**：
   - 当 `results` 所有槽位均已有明确终态且全部子任务收敛时，最终一次 `SessionCommitStep` 将状态正式定稿为 `status = Complete`。
   - 收到最终 `SessionCommitStep` 返回的 `seq` 后，更新 `last_usage = Some(step_usage)` 与 `last_usage_seq = Some(seq)`，广播 `StepFinished`，将 `step_index += 1` 并携带 `expected_seq = seq` 与刚提交的增量 `committed_delta` 发起下一步 `ContextAssemble`（使 `Context` 本地缓存可直接命中追加，无需再发 `SessionLoad`）。

---

> **混合路由生命周期**：`Orchestrator` 订阅 `ConfigUpdated`；当变更包含 `Hybrid`、`Core` 或 `Providers` 时拉取 `ConfigGetHybrid`，将较新版本写入缓存的 `hybrid` 快照。混合模式激活期间启动的根 `Run` 获得 `role = Manager` 与各自一份快照副本；子 Run 获得 `Worker`（`allow_write` 由 `mode` 决定）。已在途的 Run 保留启动时的快照，因此路由变更只影响之后新启动的 Run。

`invoke_tool` 只接受当前会话已发现且仍获授权的扩展。`PolicyCheck` 和 `ToolExecute` 使用相同的真实名称、参数与调用 ID。持久化时保留原始 `invoke_tool` 调用和对应结果。无效目标、嵌套调用和直接调用扩展名均在执行前拒绝。

### 4.3 轻量化 `WorkingState` 维护机制

按照 [context.zh.md](./context.zh.md#L76-L97) 约定，`WorkingState` 作为防上下文遗忘的轻量进度卡，采用**零额外模块依赖、纯内存按步演进**的方式由 `Orchestrator` 维护：

1. **开局初始化**：在 `RunState` 创建时，按 `run_id` 在内存初始化基础 `WorkingState`：
   - `goal`：从本轮用户 `input` 提取首段精简文本摘要（按字符上限截断，如不超过 `240` 字符）；
   - `items` / `constraints` / `active_files`：初始为空列表。
2. **步末增量刷新**：每次工具执行完毕、准备 `SessionCommitStep` 并推进到下一步之前，主循环根据本步执行成功的工具结果顺手刷新内存中的 `WorkingState`：
   - **活跃文件追踪（`active_files`）**：从工作区报告读取路径，仅状态为 ok 的 files.read 和 edit 确认提交项更新路径。忽略搜索根、续读、失败、未提交与未知项。去重追加进 `active_files`（按最近访问保留上限，如最近 `16` 个文件），确保即便长对话中途触发 `Compaction`，模型仍清晰掌握当前工作集；
   - **进度条目稳定性**：`items` 与 `constraints` 仅作为结构化槽位保留，当不存在有效内容变更时，保持 `WorkingState` 稳定不变，避免频繁改动导致 [context.zh.md](./context.zh.md#L230) 的提示词尾部缓存抖动。
3. **随 `ContextAssemble` 透传**：每步开始调用 `ContextAssemble` 时直接传入当前 `WorkingState` 快照，待 `SessionCommitStep` 回信确认后再携新状态开启下一步。

---

### 4.4 中途取消收口（副作用边界原则）

无论触发源是用户主动发送的 `RunCancel`、父 Run 级联取消，还是 `Shutdown`，统一收口为同一套安全的原子清理流程——唯一差异仅在于终态事件（正常取消发布 `RunCancelled`，内部故障发布 `RunFailed`）：

```mermaid
flowchart TD
    Trig["收到 RunCancel / Shutdown"] --> TriggerToken["立即触发 CancellationToken.cancel()"]
    TriggerToken --> CheckPhase{"检查当前所处 StepPhase"}

    CheckPhase -->|"AppendingUserInput"| WaitAppend["等待当前存储落盘收尾 -> 直接释放锁"]
    CheckPhase -->|"AssemblingContext / GeneratingModel / CheckingPolicy<br/>(尚未执行任何工具，零工具副作用)"| Discard["丢弃当前未完成 Step 草稿<br/>(不写 StepRecord，保留已落盘历史)"]
    CheckPhase -->|"ExecutingTools<br/>(已发出 >= 1 次 ToolExecute 或已派生子 Run)"| WaitInFlight["等待当前在途 ToolExecute 与活跃子 Run 彻底收口返回<br/>(等待进程组强杀回收 / spawn_blocking 协作退出 / 原子写收尾)"]
    WaitInFlight --> Pad["保留已完成(或已原子落盘)的真实 results + 为剩余未跑项<br/>统一补齐取消态 ToolCancelled 结果"]
    Pad --> CommitCancel["提交 SessionCommitStep(status = Cancelled)"]
    CheckPhase -->|"CommittingStep"| WaitCommit["等待本次原子落盘 COMMIT 完成"]

    WaitAppend --> Finish
    Discard --> Finish
    CommitCancel --> Finish
    WaitCommit --> Finish

    Finish["提交 SessionFinishRun · 清理 ActiveRuns · 释放 SessionLocks · 广播 RunCancelled / RunFailed"]
```

收口关键约束：
1. **为什么 `CheckingPolicy` 阶段取消不落盘**：该阶段工具尚未开始执行，没有任何外部副作用；直接丢弃未执行的 `assistant_message(tool_calls)` 可避免在历史中留下多余的“半截取消步”，用户重新输入时对话更清爽。
2. **为什么 `ExecutingTools` 一旦开始就必须等待在途工作彻底收口再落盘**：即使第 1 个工具正在执行尚未返回，它也可能已经写入了文件或运行在 `spawn_blocking`/子进程中；**`Orchestrator` 必须等待 `Tool` 完成协作式取消或原子落盘收尾并收到真实 `ToolResult`（若取消信号到达前 `edit` 已完成原子落盘，须按真实 `Success` 记录而非伪造取消；`Tool` 保证每次执行有且仅回信一次）**，再把剩余未启动的 `tool_calls` 补齐 `ToolCancelled` 结果一并提交 `StepRecord { status: Cancelled }`，从而确保在 `RunCancelled` 广播及会话锁释放前，后台不再有残留写入或进程仍在修改工作区。
3. **取消的互斥防重入**：一旦某个 `Run` 进入收口态（`cancelling_or_failing = true`），后续重复到达的 `RunCancel` 自动幂等忽略，确保每个 `RunId` 有且仅发送一次终态事件（`RunFinished` / `RunFailed` / `RunCancelled`）并释放一次锁。
4. **并行子 Run 级联取消**。排队和创建中的委派立即记录取消结果，已启动的子 Run 接收同一个原因，按自身副作用边界收口。父 Run 等待全部子 Run 和在途工具结束后提交 `StepRecord(Cancelled)`。用户取消和系统关闭分别保留 `UserRequested` 和 `SystemShutdown`。父 Run 超时以 `RunTimeout` 失败，子任务以 `Timeout` 取消。工具发生 Tier 2 错误时父 Run 保留原始错误，其他在途工作收到 `SystemError`。

---

## 5. 错误归属与可观测性

### 5.1 错误归属

| 场景 | 错误归属 | 处理方式 |
|---|---|---|
| 目标会话已有活跃 `Run`、处于 `PendingInit` / `Deleting` 或超出 `max_active_runs` | Tier 2 `SystemError::SessionBusy` | 直接拒绝 `RunStart` 回信，不干扰正在运行的原 `Run` |
| 会话不存在 / Profile 不存在 | Tier 2 `SystemError::SessionNotFound` / `ProfileNotFound` | 在 `RunStart` 校验阶段摘除占位锁并直接回信错误 |
| `ContextOverflow` / `ModelProviderError` / `StorageError` / `BusError`（含 `ContentFilter` 与未预期 `Other`） | Tier 2 `SystemError` | 立即终止当前 `Run`，保证停在合法 Step 边界、写完 `SessionFinishRun` 后释放锁并广播 `RunFailed` |
| 单轮步数达到 `profile.max_steps` 且仍请求工具调用 | Tier 2 `SystemError::MaxStepsExceeded` | 不再执行该批工具，保持上一个合法 Step 边界、写完 `SessionFinishRun` 后释放锁并广播 `RunFailed` |
| `PolicyDenied` / `InvalidToolArgs` / `ToolNotFound` / `ToolExecFailed` / `ToolTimedOut` / `SubAgentFailed` | Tier 1 `ModelFacingError` | **不中断 Run**；收集进 `StepRecord.tool_results` 提交 `Session` 并进入下一步交回模型自纠 |
| `RunCancel`（用户取消 / 父级取消 / 停机取消） | 非故障（正常取消流程） | 按 4.4 节按副作用边界安全收口后释放锁并广播 `RunCancelled` |

### 5.2 运行时观测指标

- **并发与吞吐**：当前 `ActiveRuns` 数量、`PendingInit` 数量、累计 `RunStart` 受理数与 `SessionBusy` 拒收数；
- **执行结构与终态分布**：按 `Completed` / `Failed`（按 `SystemError` 子类分组）/ `Cancelled`（按 `CancelReason` 分组）统计 Run 数量、单轮平均 Step 数与 P50/P95 总耗时；
- **边界与熔断**：`MaxStepsExceeded` 触发次数、因工具副作用触发取消补齐落盘的次数。
