[English](core.md) | **中文**

# Vela 顶层装配器与同进程内核宿主设计（`vela-core`）

> 本文档是 [整体架构设计](../architecture.zh.md) 与 [公共消息契约与领域协议](./protocol.zh.md) 的配套顶层设计，定义 Vela 单进程内核装配器 Crate（`vela-core`）的职责边界、依赖隔离、启动装配顺序、配置映射与跨平台默认路径规则、面向同进程 TUI/GUI 前端的 `vela-protocol` 接口以及两阶段优雅停机机制。

---

## 1. 定位与核心设计原则

`vela-core` 是整个 Vela 单进程内核的**纯库形态顶层装配器（Library-Only Assembler）**，本身**不是**挂载于 `Bus` 之上的对等业务模块，也不包含具体的 UI 渲染、CLI 交互循环或跨进程网络服务器。

### 职责边界

- **负责**：
  1. **配置预加载与校验驱动**：在拉起 `BusRuntime` 之前同步执行 `ConfigLoader::load()`，完成 4 层 TOML 合并、安全边界检查与凭据解析。
  2. **跨平台默认路径与模块配置映射**：将宿主选项与 `ConfigState` 映射为各业务模块专属的 `*ModuleConfig`，并按 OS 常识解析 `SQLite` 默认持久化路径，防止静默退化为内存库。
  3. **按依赖与预热时序装配内核**：依次挂载 `Skill` 扩展以及 `Passive` → `Active（基础能力）` → `Active（决策与接入）` 共 10 个内核与扩展模块；任一步失败时立即执行已启动模块的清理回滚。
  4. **向同进程前端暴露直接的 `vela-protocol` 接口**：隐藏 `vela-gateway`、`BusRuntime` 与各内部模块句柄，让同进程 TUI / GUI / 集成测试仅依赖 `vela-core` + `vela-protocol` 即可驱动会话对话、流式事件、人工审批与管理控制。
  5. **统一观测汇总与两阶段优雅停机**：聚合全局只读指标快照，并通过先 `Active` 后 `Passive` 的两阶段停机保障最后落盘与资源回收。
- **不负责**：
  - 不实现终端 UI、键盘事件处理或桌面窗口逻辑（归上层 `vela-tui` / `vela-gui` 宿主）；
  - 不开放跨进程 WebSocket / HTTP 服务（当前内部仅以同进程零序列化通道运行）；
  - 不直接处理任何模型请求、工具执行、权限裁决或对话存储逻辑（均归对应对等模块）。

### 核心设计准则

1. **内部细节彻底隐藏**：`vela-gateway`、`BusRuntime` 以及各模块的 `<Mod>Handle`、`*ModuleConfig` 全部封装在 `vela-core` 内部；同进程前端只面向 `VelaCore`、`VelaClient` 与 `vela-protocol` 原生类型编程（并通过 `vela_core::prelude::*` 一次性引入常用类型），完全不感知 `v1` JSON DTO 或底层邮箱路由。
2. **零端口、零序列化**：`vela-core` 内部固定以 `GatewayModuleConfig::cli_only()`（`enable_ws = false`）挂载 `Gateway`，复用其 `Syncing` 无漏事件重连、`root_session_id` 树状事件路由与单连接背压隔离能力，全程走内存通道、零 JSON 编解码、不占用任何本地网络端口。
3. **先配置、后挂载、失败即回滚**：只有同步配置加载与跨字段校验通过后才创建 `BusRuntime` 与模块 OS 线程；挂载链中途失败必须显式回滚停机，绝不留下孤儿线程或未关闭的数据库连接。
4. **跨平台常识一致，绝不静默丢数据**：`SQLite` 为默认持久化后端时，遵循 Linux / macOS / Windows 各自的常规数据目录规范解析默认库路径；若无法确定存储路径且未显式切换 `InMemory`，启动直接失败报错，绝不静默退化为内存 SQLite。

---

## 2. 整体拓扑与组件职责

```mermaid
flowchart TB
    Frontend["同进程前端 / 测试宿主<br/>(TUI · GUI · core-e2e)"]

    subgraph Core["vela-core (纯库装配器，隐藏内部实现)"]
        direction TB
        Facade["VelaCore · VelaClient · prelude<br/>(直接暴露 vela-protocol 强类型接口)"]
        Boot["装配编排 · 配置映射 · 生命周期停机"]
        GW["Gateway (cli_only 模式，零序列化内存桥接)"]
        Bus["BusRuntime (两阶段生命周期)"]
        Peers["Config · Session · Tool · MCP · Model · Policy · Context · Orchestrator · Skill"]

        Facade --> GW
        Facade -->|"request / request_async"| Bus
        GW <-->|"Cmd / Evt"| Bus
        Bus <--> Peers
    end

    Frontend -->|"仅依赖 vela-core + vela-protocol"| Facade
```

### 内部组件职责

| 组件 | 定位与职责 | 依赖与隔离边界 |
|---|---|---|
| **配置映射与路径解析** | 解析工作区与跨平台默认持久化路径，将 `CoreOptions` 与 `ConfigState` 映射为各模块专属配置 | 仅依赖 `Config` 快照结构与环境变量抽象 |
| **装配与回滚器** | 创建 `BusRuntime`，按依赖顺序挂载全部 10 个模块；任一步失败立即回滚已启动模块 | 持有各模块启动构造与内部句柄，不对外暴露 |
| **前端交互门面** | 提供 `VelaCore`、`VelaClient` 与 `prelude`，把内部 `Gateway` 零序列化通道与 `Bus` 通用命令封装为纯 `vela-protocol` 接口 | 对前端完全隐藏 `vela-gateway` 与 `Bus` 路由细节 |
| **观测与停机协调器** | 汇总 `Bus` 及各模块只读指标快照；统一执行两阶段优雅停机及 `Drop` 兜底回收 | 保证停机动作幂等且不在异步上下文直接阻塞线程 |

---

## 3. 启动装配顺序与依赖约束

各业务模块虽然在源码层面零横向引用，但在启动预热与生命周期停机上存在严格顺序要求。`VelaCore::boot` 严格按以下流程推进：

```mermaid
flowchart TD
    S0["阶段 0：解析 working_directory，执行 ConfigLoader::load()<br/>完成 4 层 TOML 合并、安全边界与跨字段校验"]
    SK["前置插件：创建 BusRuntime 并挂载 Skill 模块"]
    S1["阶段 1 (Passive)：挂载 Config → Session<br/>(打开 SQLite WAL 并执行 InProgress 崩溃对账)"]
    S2["阶段 2 (Active 基础能力)：挂载 Tool → MCP → Model<br/>注册内置工具与 MCP 桥接、初始化 Provider HTTP 连接池与路由"]
    S3["阶段 3 (Active 决策与接入)：挂载 Policy → Context → Orchestrator → Gateway(cli_only)<br/>Policy/Context 发起启动预热，直击已就绪的 Tool/Model"]
    OK(["装配完成：返回 VelaCore"])
    RB["失败回滚：立即调用 BusRuntime::shutdown_graceful<br/>排空并回收已挂载模块后返回 VelaError"]

    S0 -->|"成功"| SK
    SK -->|"成功"| S1
    S1 -->|"成功"| S2
    S2 -->|"成功"| S3
    S3 -->|"成功"| OK
    SK -.->|"失败"| RB
    S1 -.->|"失败"| RB
    S2 -.->|"失败"| RB
    S3 -.->|"失败"| RB
```

### 顺序约束说明

1. **配置先行**：`Config` 的静态加载与校验必须在创建 `BusRuntime` 之前同步完成，以向 `Session`、`Model`、`Policy`、`Context`、`Orchestrator` 与 `Gateway` 注入一致的初始快照。
2. **`Tool` 与 `Model` 必须先于 `Policy` 与 `Context` 挂载**：
   - `Policy` 启动若开启 `warmup_tool_cache_on_start`，会在初始化阶段立即向 `Bus` 发送 `ToolList`；
   - `Context` 启动若开启 `warmup_metadata_on_start`，会在初始化阶段立即向 `Bus` 发送 `ToolList` 与 `ModelList`；
   - 由于 `BusRuntime::spawn_module` 会阻塞等待目标模块线程完成路由注册（`ready.wait()`）才返回，先挂载 `Tool` 和 `Model` 可保证上游预热请求在编译期和运行期均零 `NoHandler` 竞态。
3. **`Gateway` 最后挂载**：仅当全部内核业务模块就绪后才挂载 `Gateway`（且 `enable_ws = false`），保证前端打开连接即可用。
4. **失败回滚**：任一阶段返回错误时，若 `BusRuntime` 已挂载部分模块，装配器不依赖 `BusRuntime::Drop` 仅 `200ms` 的默认兜底，而是显式调用 `shutdown_graceful` 释放线程、关停 SQLite 与内部 Tokio 池，再返回结构化 `VelaError`。

---

## 4. 配置映射与跨平台默认路径规则

### 4.1 跨平台用户路径常识（与 `vela-config` 对齐）

为保证配置文件位置与默认持久化数据库位置符合各操作系统习惯，同时保持 `EnvSource` 可测试性（不额外引入重型系统目录库），**`vela-config` 与 `vela-core` 统一采用以下跨平台路径规则**：

| 平台 | 全局配置路径（`vela-config`） | 默认 SQLite 路径（`vela-core`） | 设计说明 |
|---|---|---|---|
| **Linux / 其他 Unix** | 1. `$XDG_CONFIG_HOME/vela/core.toml`<br>2. `$HOME/.config/vela/core.toml` | 1. `$XDG_DATA_HOME/vela/sessions.db`<br>2. `$HOME/.local/share/vela/sessions.db` | 遵循 XDG Base Directory 规范 |
| **macOS** | 1. `$XDG_CONFIG_HOME/vela/core.toml`（若设置）<br>2. `$HOME/Library/Application Support/vela/core.toml` | 1. `$XDG_DATA_HOME/vela/sessions.db`（若设置）<br>2. `$HOME/Library/Application Support/vela/sessions.db` | 贴合 macOS 应用数据目录规范 |
| **Windows** | `%APPDATA%\vela\core.toml` | 1. `%LOCALAPPDATA%\vela\sessions.db`<br>2. 缺失时回退 `%APPDATA%\vela\sessions.db` 或 `%USERPROFILE%\.vela\sessions.db` | 配置走 `Roaming`，**SQLite 与 `-wal`/`-shm` 放 `LocalAppData`**，避免漫游同步锁死或损坏数据库 |

> **显式覆盖优先级始终最高**：`VelaOptions.user_config_path` / `VELA_CORE_CONFIG` 优先于平台默认配置路径；`VelaOptions.session_db_path` / `ConfigState.session.data_dir` / `VELA_SESSION_DIR` 优先于平台默认 SQLite 路径。

### 4.2 `Session` 存储路径防静默退化规则

`vela-session` 的 `SessionModuleConfig` 在 `backend == Sqlite` 且 `db_path == None` 时会退化为内存 SQLite（用于底层单测隔离）。在 `vela-core` 装配层必须显式收口该语义：

1. 若 `ConfigState.session.backend == SessionBackend::InMemory`：构造 `SessionModuleConfig::in_memory(working_directory)`；
2. 若 `ConfigState.session.backend == SessionBackend::Sqlite`：按 `VelaOptions.session_db_path` → `ConfigState.session.data_dir` → 上表平台默认目录依次解析 `db_path`（目录由 `SessionModuleConfig::resolved_sqlite_path()` 自动补齐 `sessions.db`）；
3. 若处于无 `HOME`/`USERPROFILE`/`LOCALAPPDATA` 的极简隔离环境且未提供任何显式路径，`VelaCore::boot` **直接返回 `VelaError::Startup`**，严禁静默落入内存模式。

### 4.3 `ConfigState` → 各模块配置映射表

| 目标模块 | 构造配置类型 | 核心来源与映射逻辑 |
|---|---|---|
| `Config` | `ConfigLoader` + `ConfigState` | `VelaOptions` 构造 `ConfigOverrides` 与 `EnvSource`（缺省 `ProcessEnv`），预加载得到 `ConfigState` |
| `Session` | `SessionModuleConfig` | 映射 `session.backend`、`session.sqlite_synchronous`、解析后的 `db_path` 与 `working_directory` |
| `Tool` | `ToolModuleConfig` | 以 `working_directory` 初始化，映射 `extensions.default_tool_timeout_ms` / `max_tool_timeout_ms` |
| `Model` | `ModelModuleConfig` + `ProviderSnapshot` | 注入 `initial_state.provider_snapshot()` 与默认并发/退避配置 |
| `Policy` | `PolicyModuleConfig` + `PolicyStaticConfig` | 注入 `initial_state.policy.clone()`，开启 `warmup_tool_cache_on_start` |
| `Context` | `ContextModuleConfig` + `ContextConfig` | 注入 `initial_state.context.clone()`，开启 `warmup_metadata_on_start` |
| `Orchestrator` | `OrchestratorModuleConfig` | 映射 `core.max_concurrent_subagents_per_step`、`max_active_runs`、`subagent_profile`、`prepare_skills`（固定开启）与 `global_policy_mode` |
| `Skill` | `SkillModuleConfig` | 映射 `home`、`working_directory` 与 `extensions.skill_dirs` |
| `MCP` | `McpModuleConfig` | 映射 `extensions.mcp_servers` |
| `Gateway` | `GatewayModuleConfig` | 固定使用 `GatewayModuleConfig::cli_only()`（`enable_ws = false`），并映射 `gateway.max_frame_bytes` 与 `gateway.connection_queue_capacity` |

---

## 5. 对外同进程接口设计（纯 `vela-protocol` + `prelude`）

同进程前端（TUI / GUI / 集成测试）只通过 `VelaCore` 与 `VelaClient` 两个入口与内核交互，支持通过 `use vela_core::prelude::*;` 一次性导入常用门面与高频 `vela-protocol` 类型，也通过 `vela_core::protocol`（或显式依赖 `vela-protocol`）访问全部底层契约。

同一进程同时只允许一个 `VelaCore`。Core 启动、运行或停机期间，再次调用 `boot()` 会返回 `VelaError::CoreAlreadyRunning`。启动失败且完成回滚后，或 Core 完成停机后，可以重新调用 `boot()`。

### 5.1 `VelaCore` 核心方法

| 方法 | 定位与语义 |
|---|---|
| `VelaCore::boot(options: VelaOptions) -> Result<Self, VelaError>` | 同步完成配置校验与全模块装配，就绪后返回内核句柄 |
| `open_client(&self) -> Result<VelaClient, VelaError>` | 建立一条独立的同进程内存会话连接（可多连接，供主界面或多窗口订阅使用） |
| `list_profiles(&self) / list_sessions(&self) / trash_session(id) / reload_config(&self)` | 高频管理面异步快捷方法（内置默认请求超时，其中删除会话严格经 `Orchestrator::SessionTrash` 门禁） |
| `resolve_paths / check_config / watch_preset_changes` | 路径解析、配置预检与模型预设变更订阅接口 |
| `reload_skills / extension_catalog` | 重载本地技能目录与查询已发现扩展目录 |
| `browse_mcp / mcp_servers / mcp_diagnostics / set_mcp_running / retry_mcp` | 浏览 MCP 服务内容、查询服务状态/诊断以及启停与重连控制 |
| `request<C: Command>(&self, cmd: C, timeout: Duration) -> Result<C::Reply, VelaError>` | 向 `Bus` 发起任意 `vela-protocol` 点对点 `Command` 并同步等待回信（适合同步宿主或测试） |
| `request_async<C: Command>(&self, cmd: C, timeout: Duration) -> Result<C::Reply, VelaError>` | 异步版本，内部通过 `tokio::task::spawn_blocking` 隔离阻塞等待，防止卡死异步 TUI/GUI 的工作线程 |
| `metrics(&self) -> VelaMetricsSnapshot` | 采集当前时刻 `Bus` 与 8 个核心/接入模块的只读运行指标快照 |
| `shutdown(self) -> ShutdownReport` | 使用配置的默认宽限期执行两阶段优雅停机并回收全部线程 |
| `shutdown_with_grace(self, active: Duration, passive: Duration) -> ShutdownReport` | 使用自定义宽限期执行两阶段优雅停机 |

> **安全删除约定**：当前端通过 `request` / `request_async` 删除会话或文件夹时，必须发送 `Orchestrator` 的 `SessionTrash` / `FolderTrash`（走排他运行锁门禁），**禁止绕过 `Orchestrator` 直接向 `Session` 发送 `SessionDelete` / `FolderDelete`**，避免与在途 `RunStart` 产生竞态。

### 5.2 `VelaClient` 会话流式通道

`VelaClient` 内部委托 `Gateway` 的零序列化内存通道，但对外类型全部收口在 `vela-core` 与 `vela-protocol` 域内，并提供**自动分配 `request_id` 的高频快捷方法**与**保留自定义 `request_id` 的 `*_with` 完整入口**：

1. **高频快捷方法（自动生成单调递增 `request_id` 并通过 `Result<String, VelaError>` 返回）**：
   - `create_session(&self, title: Option<&str>) -> Result<String, VelaError>`
   - `load_session(&self, session_id: SessionId) -> Result<String, VelaError>`（原子置入 `Syncing` 缓冲订阅并聚合历史、活跃 Run 与待审批项）
   - `send_message(&self, session_id: SessionId, text: impl Into<String>) -> Result<String, VelaError>`
   - `cancel_run(&self, run_id: RunId) -> Result<String, VelaError>`（默认 `CancelReason::UserRequested`）
   - `submit_approval(&self, approval_id: ApprovalId, decision: ApprovalDecision) -> Result<String, VelaError>`
2. **完整契约入口（自定义 `request_id` 并直传 `vela-protocol` 原生结构体）**：
   - `create_session_with(&self, request_id: impl Into<String>, req: SessionCreate) -> Result<(), VelaError>`
   - `load_session_with(&self, request_id: impl Into<String>, session_id: SessionId) -> Result<(), VelaError>`
   - `start_run_with(&self, request_id: impl Into<String>, req: RunStart) -> Result<(), VelaError>`
   - `cancel_run_with(&self, request_id: impl Into<String>, req: RunCancel) -> Result<(), VelaError>`
   - `submit_approval_with(&self, request_id: impl Into<String>, req: ApprovalSubmit) -> Result<(), VelaError>`
   - `set_policy_mode_with(&self, request_id: impl Into<String>, mode: Option<GlobalPolicyMode>) -> Result<(), VelaError>`
3. **下行接收**：
   - `async fn recv(&mut self) -> Option<VelaInbound>`
   - `fn try_recv(&mut self) -> Result<VelaInbound, TryRecvError>`
   - `fn close(self)`（丢弃时同样自动向内核注销连接订阅）
4. **下行载荷模型（完全对齐 `vela-protocol`）**：
   - `VelaInbound::Response { request_id: String, outcome: Result<VelaReply, VelaCallError> }`
     - `VelaReply` 变体：`SessionCreated(SessionMeta)`、`SessionLoaded(Box<VelaSessionSnapshot>)`、`RunStarted(RunStartReply)`、`RunCancelled(RunCancelAck)`、`ApprovalSubmitted(ApprovalSubmitAck)`、`PolicyModeSet(Option<GlobalPolicyMode>)`
   - `VelaInbound::Event(VelaEvent)`
     - 携带 `delivery_class: EventDeliveryClass`、`trace: TraceContext` 与 `kind: VelaEventKind`
     - `VelaEventKind` 直接透传 `RunStarted`、`StepStarted`、`StepFinished`、`RunFinished`、`RunFailed`、`RunCancelled`、`ModelTextDelta`、`ModelThinkingDelta`、`ModelWebSearch`、`ModelCitations`、`ModelToolCallDelta`、`ModelStreamReset`、`ModelRequestFinished`、`ApprovalRequired`、`ApprovalWithdrawn`、`ToolStarted`、`ToolFinished`、`ToolException`

---

## 6. 优雅停机与错误模型

### 6.1 两阶段优雅停机

1. **默认宽限期设置**：
   - `active_grace` 默认 **`5s`**：覆盖 `Tool` Mode B 取消宽限（默认 3s）、`Shell` 进程组强杀回收、`Orchestrator` 最后一次 `SessionCommitStep` 收口以及 `Gateway` 终态事件冲刷；
   - `passive_grace` 默认 **`3s`**：供 `Session` 排空写队列、提交 SQLite WAL 事务并关闭连接，以及 `Config` 回收后台重载线程。
2. **异步宿主防阻塞**：`BusRuntime::shutdown_graceful` 内部执行 `Condvar` 等待与 `JoinHandle::join`。异步 TUI/GUI 宿主应在退出 async 主循环后回到同步上下文调用 `core.shutdown()`，或在 Tokio 中通过 `spawn_blocking` 调用。
3. **`Drop` 兜底**：`VelaCore` 实现幂等停机标记；若宿主未显式调用 `shutdown()` 而直接丢弃 `VelaCore`，`Drop` 会自动触发两阶段停机，避免后台线程泄漏。

### 6.2 错误分类

| 错误类型 | 定位 | 典型来源 |
|---|---|---|
| **`VelaError`** | 内核装配、连接或通用命令调用错误 | `ConfigReloadError`（启动/重载校验失败）、`BusError`（路由/邮箱异常）、`SystemError`（Session 初始化 IO/Schema 错）、`SessionTrashError` / `SessionOpError`、`Mcp`（MCP 服务操作错误）、数据目录无法解析、工作区解析失败 |
| **`VelaCallError`** | `VelaClient` 异步请求回信中的强类型业务/边界错误 | 承载错误分类枚举 `VelaCallErrorCode`（`InvalidRequest` / `ShuttingDown` / `SessionBusy` / `SessionNotFound` / `ProfileNotFound` / `ApprovalNotFound` / `InvalidApprovalScope` / `InternalError`）、可读信息 `message` 与重试提示 `retryable` |
