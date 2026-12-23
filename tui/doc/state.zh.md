[English](state.md) | **中文**

# Vela TUI 状态中枢模块（`state`）详细设计

> **状态**：已定稿（作为 `vela-tui` `state` 子系统实现基线）  
> **适用范围**：`vela-tui` 状态存储、事件归约、内核通信、本地执行与配置同步  
> **相关基线**：[TUI 架构设计](./architecture.zh.md)、[输入模块设计](./input.zh.md)、[主工作区界面设计与交互规范](./interaction.zh.md)、[初始欢迎页设计](./welcome_screen.zh.md)、[行内命令设计](./inline_shell.zh.md)、[开发与代码规范](../../doc/coding_standards.zh.md)、[vela-core 设计](../../core/doc/foundation/core.zh.md)、[公共协议契约](../../core/doc/foundation/protocol.zh.md)

---

## 1. 模块定位与设计原则

在 `vela-tui` 的 **`input` → `state` → `ui(&AppStore)`** 单向数据流中，`state` 是**唯一允许写状态**且**唯一允许接触异步内核与子进程 IO** 的中枢模块，遵循以下核心原则：

1. **纯状态迁移与副作用分离（FCIS）**：
   - `handler` 是纯内存同步状态机：接收事件后修改 `AppStore` 并返回结构化副作用指令 `Vec<StateEffect>`，微秒级返回，严禁在迁移路径内 `.await` 或阻塞等待 IO；
   - `core_client`、`local_exec` 与 `config_sync` 负责异步执行副作用，并将执行回执与下行事件重新封装投递给 `handler`。
2. **只读暴露与无锁脏检查**：
   - 对 `ui` 仅暴露 `&AppStore` 只读引用；对 `input` 仅通过投影方法提供 `InputContext`；
   - `AppStore` 维护单调递增的 `revision: u64`（每次写变更递增），由 `ui::render_loop` 本地比对 `last_rendered_revision` 判定是否重绘，彻底消除 `ui` 对 `Store` 的任何反向写需求。
3. **非法状态编译期不可表达**：遵循 [coding_standards.zh.md §6](../../doc/coding_standards.zh.md#L166-L168)，会话活动态、场景转场、浮层叠层均使用互斥 `enum` 建模，禁止堆砌多布尔标志。
4. **跨会话状态隔离**：每个根会话（`SessionId`）拥有独立的 `SessionState`（时间线、流式缓冲、活动状态机与对称排队队列），切换会话不打断后台 Run 或队列推进。
5. **严格内核边界**：仅通过 `vela_core::{VelaCore, VelaClient, VelaInbound, VelaEventKind, VelaCallError}` 与 `vela_protocol` 公开类型交互，禁止引用 `core/crates/` 内部实现。

---

## 2. 内部架构与子模块划分

`state` 由 **“纯状态归约（`handler` + `commands`）+ 权威存储（`store`）+ 异步副作用执行器（`core_client`、`local_exec`、`config_sync`、`fuzzy`、`repo`）”** 组成，`StateEngine` 统一编排异步边界，`StateEvent` 与 `StateEffect` 分别收口输入与副作用：

```mermaid
flowchart TB
    In(["input: InputEvent"]) --> Handler
    CoreIn(["core_client: StateEvent"]) --> Handler
    ExecIn(["local_exec: LocalExecEvent"]) --> Handler
    CfgIn(["config_sync: ConfigSyncEvent"]) --> Handler

    subgraph State["state 模块内部架构"]
        direction TB
        Handler["1. handler (纯同步归约引擎)<br/>事件分发 · 对称排队 · 焦点/浮层流转 · 产出副作用"]
        Store[("2. store (权威内存存储)<br/>config · sessions · composer · ui_view · repo · revision")]
        Effects["StateEffect (结构化副作用指令)"]

        Handler -->|"独占读写 + revision++"| Store
        Handler -->|"返回指令"| Effects

        CoreClient["3. core_client<br/>VelaClient 会话流 & VelaCore RPC"]
        LocalExec["4. local_exec<br/>inline_shell (!cmd)"]
        ConfigMgr["5. config_sync<br/>tui.toml 加载合并 · /reload 校验"]
        RepoProbe["6. repo<br/>git 分支/工作区状态探测"]

        Effects --> CoreClient
        Effects --> LocalExec
        Effects --> ConfigMgr
        Engine["StateEngine（异步边界）"] -->|"每次归约后按需探测"| RepoProbe
    end

    CoreClient <-->|"VelaCore / VelaClient"| Kernel[("vela-core 内核")]
    Effects -->|"RunInlineWithTerminal / Quit / ApplyInputConfig"| App(["app 主循环外壳"])
    Store -.->|"只读引用 (&AppStore) & InputContext"| UI(["ui / input"])
```

### 2.1 子模块职责与边界

| 子模块 | 核心职责 | 约束与边界 |
|---|---|---|
| **`store`** | 持有 `AppStore`（按 `config`、`sessions`、`composer`、`ui_view`、`repo` 五个正交分片组织）及全局 `revision: u64`；提供安全的增量写入方法（Delta 累加、流重置、草稿暂存/恢复）与只读投影 `to_input_context(&HitMap)` | 被动数据模型，由 `handler` 归约事件，`StateEngine` 记录探测请求。不接触 Tokio、终端或网络 |
| **`handler` · `commands`** | 统一处理 `InputEvent` 与各类 `StateEvent`（`CoreResponse`、`CoreEvent`、`Management`、`LocalExec`、`ConfigSync`、`RepoStatus`、`Clipboard`、`PathChoices`、`Timer` 等），完成状态迁移、对称排队调度、`/` 与 `!` 前缀识别、12 条内置命令路由及乐观状态回滚，产出 `Vec<StateEffect>` | 纯内存同步计算，微秒级完成；可在离线测试中脱离异步运行时直接驱动验证 |
| **`core_client`** | 封装 `vela-core` 双通道交互：<br/>• **会话流通道（`VelaClient`）**：`create_session`、`load_session`、`send_message`/`start_run_with`、`cancel_run`、`submit_approval`、`set_policy_mode`，并持续 `recv()` 下行事件与应答；<br/>• **管理 RPC 通道（`VelaCore::request_async`）**：`list_sessions`、`list_profiles`、`ModelList`、`ConfigGetModels`、`ConfigEditModels`、`ConfigRefreshPresets`、`reload_config`、`trash_session`、回收站及 MCP/Skill 管理接口 | 维护 `request_id -> PendingRequest` 关联表，确保请求失败时能向 `handler` 准确回传上下文以回滚局部状态 |
| **`local_exec`** | 包含 `pty/`、`shell/`、`completion/`、`change_directory.rs`、`terminal_command.rs`（askpass）：在工作区 `working_directory` 下异步启动 `!cmd` PTY 子进程，按行流式转发 stdout/stderr 至 `ShellCard`，支持交互式 stdin 接管、`!cd` 目录切换、`Tab` 补全与 `CancellationToken` 取消（**不设执行超时**） | 不直接操作 `TerminalGuard` 或 `input`；子进程退出后清理句柄与流读取任务 |
| **`config_sync` · `fuzzy`** | `config_sync` 负责 `tui.toml` 跨平台路径发现、分层合并与安全过滤及 `/reload` 配置热校验；`fuzzy` 基于 `ignore::WalkBuilder` + `nucleo-matcher` 执行 `@` 文件模糊扫描 | 语法或校验出错时不覆盖当前可用配置，保留旧配置并产生左上角 Toast 诊断提示 |
| **`repo`** | 后台执行 `git status --porcelain=v2 --branch`（禁用 fsmonitor 和可选锁，5 秒超时），解析当前分支、短 `HEAD` 与脏文件数，供页脚分支徽标使用 | `StateEngine` 在每次归约后按需调度，缓存用工作区路径和请求 ID 验证返回结果。不阻塞主循环 |

---

## 3. `AppStore` 分片设计

`AppStore` 为单线程主循环独占所有权的结构体，对外（`ui`、`input`）仅暴露不可变借用 `&AppStore`：

```text
AppStore
├── revision: u64                  # 每次有效状态变更单调递增；ui 比对以跳过空闲帧重绘
├── config: ConfigSlice            # 前端配置与内核模型/Profile 目录快照
├── sessions: SessionRegistrySlice # 多会话元信息、活动工作区状态机、流式缓冲与队列
├── composer: ComposerSlice        # 多行文本编辑区、审批草稿暂存、贴边补全与输入历史
├── ui_view: UiViewSlice           # 场景转场、焦点、Sidebar/时间线滚动、模态浮层与左上角 Toast
└── repo: RepoStatusSlice          # 页脚 git 分支/工作区状态缓存（按目录键控）
```

### 3.1 `ConfigSlice`（配置与目录分片）

- `tui_config: TuiConfig`：包含 `[ui]`、`[input]`、`[shell]` 三层合并后的生效配置；另有 `language_override: Option<UiLanguage>` 与 `core_config_revision: Option<u64>`。
- `profiles: Vec<ProfileSummary>`、`models: Vec<ModelDescriptor>`、`providers`、`presets` 与 `extensions`：来自 `VelaCore` 的只读目录与配置快照，供 `/model`、`/provider`、`/skills`、`/mcp` 与状态角标展示。
- `active_override: LocalModelOverride`：
  - `active_profile_id: Option<ProfileId>`、`selected_model: Option<SelectedModel>`、`policy_mode: PolicyMode`。
- `global_policy_mode: Option<PolicyMode>` 记录从内核读取或保存成功的全局权限模式。TUI 发送 `SetPolicyMode { session_id: None, .. }` 以保存用户配置。尚未设置全局模式时，TUI 显示所选 Profile 的模式。

### 3.2 `SessionRegistrySlice`（多会话与工作区分片）

- `summaries: Vec<SessionMeta>` 按最近更新时间排序。侧栏按当前工作区路径筛选会话。
- `active_session_id: Option<SessionId>`：`None` 表示冷启动欢迎页或 `/new` 后的空白待创建态。
- `session_states: HashMap<SessionId, SessionState>`：每个已加载或后台活跃的根会话独占一份 `SessionState`（含 `meta`、`shell_cwd`、`sync_status`、`unsaved`、`queued_approvals`、`active_run_metrics`、`divider_notice` 等）：
  - `timeline: Vec<TimelineItem>`：时间线渲染项集合（`UserMessage`、`AssistantTurn`、`ThinkingBlock`、`WebSearch`、`ToolCallCard`、`ShellCard`），每项含唯一 `TimelineItemId` 与折叠/展开态。
    - **`ShellCard` 边界**：`!cmd` 产生的 `ShellCard` **仅存在于当前 TUI 会话内存中**，不写入 `vela-session` 持久化历史（重启 TUI 后不回放）；单张卡片保留有界行数（超出阈值自动丢弃最早行/截断保留首尾预览以控制内存），**不设执行超时**，仅响应用户主动 `Ctrl+C` / `Esc` 取消或进程自然退出。
  - `stream: Option<ActiveStreamBuffer>`：当前进行中的 Run 临时缓冲（`run_id`、`attempt: u32`、`thinking_text`、`assistant_text`、`tool_calls_in_flight`）。收到 `ModelStreamReset` 时仅重置当前 `attempt` 缓冲并递增 `attempt`，已提交的历史 Step 不受影响。
  - `activity: SessionActivity`（强类型活动状态机）：
    - `Idle`
    - `AgentRunning { run_id, step_index: Option<StepIndex>, max_steps: Option<u32>, phase: AgentPhase }`（`AgentPhase` ∈ `Thinking` | `Streaming` | `ToolExecuting`）
    - `WaitingApproval { run_id, step_index, approval: PendingApprovalItem }`
    - `InlineShellRunning { exec_id, item_id, command, started_at }`
  - `queue: TurnQueueState`：
    - `pending: VecDeque<QueuedTurn>`（`Prompt { input: ConversationMessage }` | `InlineShell { command }`，严格 FIFO）
    - `paused: bool`（由用户按 `Esc`/`Ctrl+C` 中断任务时置 `true`，仅在用户通过 `QueueEvent::ResumePaused` 确认后恢复出队）
  - `usage: ContextUsage`：累计/最近 `TokenUsage`（来自 `StepFinished`）与窗口占比。

### 3.3 `ComposerSlice`（输入与补全分片）

- `buffer: TextBuffer`：当前多行内容、光标位置及只读模式判定（`Normal` / `SlashCommand` / `InlineShell`）。
- `stashed_draft: Option<TextBuffer>`：进入 `WaitingApproval` 时无损暂存当前输入框草稿；审批提交或 Run 取消退出审批态后自动还原。
- `completion: Option<CompletionState>`：`/` 或 `@` 贴边补全栏状态（`Trigger::Slash` | `Trigger::AtFile`、过滤前缀、候选项列表、高亮选中索引）。
- `file_index: WorkingDirectoryFileIndex`：`@` 补全的 workspace 文件索引缓存（`root` + 整树条目 `Arc<Vec<_>>` + 上次扫描时刻 + 在途标记）。按键只在内存中做模糊打分与截断，仅在缓存未命中或超过 `FILE_INDEX_TTL` 时才派发 `ScanWorkingDirectoryFiles` 后台重扫；条目按 root 校验，切换工作区不会泄漏另一项目的路径。
- `history: InputHistory`：本机输入历史循环队列与回溯游标。

### 3.4 `UiViewSlice`（视图控制与通知分片）

- `scene: SceneState`：`Welcome` | `Transitioning { started_at: Instant }` | `Workspace`。
- `focus: FocusArea`：`Composer` | `Sidebar` | `Timeline`。
- `sidebar: SidebarViewState` 存储展开状态、当前工作区列表的光标索引、滚动偏移和可视行数。`SidebarViewState::rows` 生成当前工作区的会话行。Reducer 负责光标预览和滚动，`ui` 通过 `ScrollExtents.sidebar_visible_rows` 回传视口高度。前台 `!cd` 成功切换工作区时会重置旧列表的光标、滚动位置和回收站缓存。
- `timeline_scroll: ScrollState`：默认跟随最新输出。上翻后，`timeline_reading` 记录视口首行，若首行位于流式回复中，还记录回复 ID 和块内行号。新内容换行或思考预览折叠后，按阅读位置重新计算距底部的偏移。滚回底部、提交新消息或切换会话时恢复跟随。
- `overlay: Option<ActiveOverlay>`：居中模态浮层唯一占位（`CommandPalette` | `ModelPicker` | `ModelManager` | `PolicyPicker` | `Extensions` | `SessionActions` | `DetailPreview` | `Help`）。
- 另有 `selection`、`composer_scroll`、`viewport`、`terminal_focused`、`shell_password_prompt`、`shell_stdin_exec`、`approval_prompt` 等视图与交互状态。
- `toast: Option<ToastNotification>`：位于**视口左上角**的克制短提示（`level: Info | Warn | Error`、`message`、`expires_at: Instant`，默认 `2.5s` 后自动失效消失），用于配置告警、非致命 `VelaCallError`、以及后台会话排队唤醒提醒。

---

## 4. `StateEffect` 副作用指令集与核心工作流

### 4.1 副作用指令（`StateEffect`）

`handler` 归约完成后只返回以下结构化指令，由对应执行器异步消费：

| 目标执行器 | 指令示例 | 说明 |
|---|---|---|
| **`core_client`** | `CreateSession`、`LoadSession`、`StartRun`、`CancelRun`、`SubmitApproval`、`SetPolicyMode`、`EditModelConfig`、`ProbeModel`、`CancelModelProbe`、`RefreshExtensions`、`refresh_management`、`ReloadCoreConfig` | 全异步非阻塞执行，回执与下行流统一转回 `StateEvent` |
| **`local_exec`** | `SpawnInlineShell { session_id, exec_id, command, cwd }`、`KillInlineShell(exec_id)`、`SendShellStdin`、`ScanShellCompletions` | 启动、取消行内命令，发送交互 stdin 与 Shell Tab 补全 |
| **`config_sync`** | `ReloadTuiConfig`、`ScanWorkingDirectoryFiles { working_directory }` | 异步文件扫描/读取，不阻塞主循环 |
| **`app` 外壳** | `ApplyInputConfig(InputConfig)`、`UpdateRenderFps(u16)`、`RunInlineWithTerminal(InlineShellSpec)`、`ReadClipboard`、`CopyText`、`OpenPath`、`ScheduleTimer { kind, at }`、`RequestQuit` | 协调终端模式、剪贴板、路径打开、帧率节拍、Toast 过期唤醒与两阶段停机 |

### 4.2 关键流转闭环

1. **欢迎页冷启动与首轮转场**：
   - 启动阶段先订阅 `watch_preset_changes`，再调用 `refresh_management` 并行读取 `ConfigGetModels` 和 `SessionList`。收到预设变化通知后重新查询模型视图，运行配置版本未变时保留当前模型选择。在用户尚未发起会话前保持 `active_session_id = None` 与 `SceneState::Welcome`。
   - 首次提交 Prompt 或 `!cmd` 时，通过 `CreateSession` 向 Core 分配内存草稿。收到 `VelaReply::SessionCreated` 后初始化 `SessionState`，再派发 Prompt 或执行 `!cmd`。Core 在首条用户消息写入时保存会话。只执行 `!cmd` 的草稿随当前进程退出而消失。
2. **对称排队与后台会话唤醒提示**：
   - 任何处于非 `Idle` 或 `queue.paused == true` 状态的会话，新提交的 Prompt 与 `!cmd` 均按提交顺序压入该会话的 `queue.pending`。
   - 当任意会话自然回到 `Idle` 且 `queue.paused == false` 时，若队列非空，立即弹出队头派发执行。
   - **后台会话轻提醒**：若弹出执行的 `SessionId != active_session_id`（用户正在浏览其他会话），`handler` 同步在 `ui_view.toast` 生成左上角短暂提示（如 `后台会话「…」已开始执行排队指令`），同时该会话在左侧 Session 栏呈现活跃状态点。
3. **中断、暂停与审批锁定**：
   - 用户按 `Esc` / `Ctrl+C` 触发中断：若在 `AgentRunning`/`WaitingApproval` 下，发出 `CancelRun`；若在 `InlineShellRunning` 下，发出 `KillInlineShell`；同时若 `queue.pending` 非空，置 `queue.paused = true`（若在 `WaitingApproval` 下同时无损还原 `stashed_draft`）。
   - 收到 `ApprovalRequired`：切换 `activity` 为 `WaitingApproval` 并将当前 `composer.buffer` 移入 `stashed_draft`；审批提交后立即恢复草稿。
4. **局部乐观状态回滚**：
   - 发送 `send_message` / `submit_approval` 失败收到 `VelaCallError`（如 `SessionBusy`、`ApprovalNotFound`）时，`core_client` 携带关联的 `request_id` 上下文通知 `handler`，回滚乐观置位（如恢复 `Idle` 或撤回未落库条目）并在左上角 Toast 展示克制错误提示。

---

## 5. 工程不变式与离线测试方案

### 5.1 关键不变式

1. **严格单会话串行**：同一 `SessionState` 任意时刻只存在一种 `SessionActivity`；`PendingTurnQueue` 仅在收到 `RunFinished`/`RunFailed`/`RunCancelled` 或 `InlineShellExited` 回归 `Idle` 且 `!paused` 时出队。
2. **主循环微秒级响应**：`handler` 内严禁出现文件读写、子进程等待或同步总线 `VelaCore::request`；所有耗时操作一律走 `StateEffect` 异步通道。
3. **只读投影零泄漏**：`AppStore` 只在 `handler` 内部可变；所有递增 `revision` 的变更必须伴随明确的状态更新，防止无效空刷。

### 5.2 离线确定性测试矩阵

基于 FCIS 架构，`handler + store` 的全套测试无需连接真实终端与 LLM：

- **对称排队与取消暂停**：构造 `AgentRunning` / `InlineShellRunning` 序列，验证混排 Prompt 与 `!cmd` 严格 FIFO 执行、自然终态自动出队、以及 `Esc`/`Ctrl+C` 中断后 `paused = true` 与 `[Enter]`/`[x]` 确认流转。
- **多会话后台并发隔离**：构造 Session A 与 Session B 交替事件流，验证 Session A 后台完成并触发排队时状态不串线且生成左上角 Toast。
- **流式重构与审批草稿**：验证 `ModelStreamReset` 正确丢弃失败 `attempt` 缓冲、保留历史 Step；验证 `WaitingApproval` 期间 `stashed_draft` 暂存与审批提交后无损还原。
- **错误回滚与配置热重载**：模拟 `VelaCallError` 与非法 `tui.toml` 热重载，验证乐观状态回滚及旧配置无损保留。
