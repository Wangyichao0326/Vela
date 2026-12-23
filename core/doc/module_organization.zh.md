[English](module_organization.md) | **中文**

# Vela Core 模块代码组织范式

> 本文档总结 `core/crates/` 下 Vela 单进程内核各 Crate 的代码组织范式、依赖隔离边界、四层内部骨架及运行期协作模式。
> 整体架构与模块边界见 [architecture.md](./architecture.zh.md)；工程编码与质量硬指标见 [coding_standards.md](../../doc/coding_standards.zh.md)。

---

## 1. Crate 角色分类与依赖拓扑

`core/crates/` 下共包含 **13 个 Crate**，在 Cargo Workspace 层面通过单向依赖 DAG 强制落地“**禁止业务模块横向直接引用**”的架构不变式：

```mermaid
flowchart TB
    Proto["1. 共享契约层: vela-protocol<br/>(零内部 vela-* 依赖)"]
    Bus["2. 消息底座层: vela-bus<br/>(仅依赖 vela-protocol)"]

    subgraph Peers["3. 对等业务与扩展模块层 (仅依赖 vela-bus + vela-protocol，彼此零横向依赖)"]
        direction LR
        CoreMods["核心业务模块 (7 个)<br/>config · session · tool<br/>model · policy · context · orchestrator"]
        EdgeMod["边缘接入模块 (1 个)<br/>gateway"]
        ExtMods["独立扩展插件 (2 个)<br/>skill · mcp"]
    end

    Core["4. 顶层装配门面: vela-core<br/>(纯库装配器，唯一汇总依赖全部业务与扩展 Crate)"]

    Bus --> Proto
    Peers --> Bus
    Peers --> Proto
    Core --> Peers
    Core --> Bus
    Core --> Proto
```

| 角色分类 | 包含 Crate | Bus 挂载方式 | 内部 `vela-*` 依赖边界 |
|---|---|---|---|
| **共享契约层** | `vela-protocol` | 无（纯类型与 Trait 定义） | 无任何 `vela-*` 依赖 |
| **消息路由底座** | `vela-bus` | 本身即运行时宿主 (`BusRuntime`) | 仅 `vela-protocol` |
| **核心业务模块** | `vela-config`、`vela-session`、`vela-tool`、`vela-model`、`vela-policy`、`vela-context`、`vela-orchestrator` | `BusRuntime::spawn_module`（指定 `ShutdownPhase::Passive` 或 `Active`） | 仅 `vela-bus`、`vela-protocol` |
| **边缘接入模块** | `vela-gateway` | `BusRuntime::spawn_module`（`ShutdownPhase::Active`） | 仅 `vela-bus`、`vela-protocol` |
| **独立扩展模块** | `vela-skill`、`vela-mcp` | `BusRuntime::mount_plugin`（等价于 `ShutdownPhase::Active` 挂载） | 仅 `vela-bus`、`vela-protocol` |
| **顶层装配器** | `vela-core` | 无（装配并托管 `BusRuntime`） | 汇总全部业务/扩展 Crate、`vela-bus`、`vela-protocol` |

> **关键约束**：`tui`、`core/e2e` 与外部集成测试只允许面向 `vela-core` 和 `vela-protocol` 编程，不得穿透到具体业务模块内部。

---

## 2. 统一四层骨架（Handler 驱动范式）

所有挂载于 `Bus` 的核心业务模块、边缘接入模块与独立扩展模块（全部 10 个对等模块）**不设例外**，统一遵循 **“OS 线程独占状态 + `handlers/` 消息分发 + `worker.rs` 异步卸载 + `<domain>/` 纯领域实现”** 的四层代码组织范式：

```text
core/crates/vela-<mod>/
├── Cargo.toml                  # 仅依赖 vela-bus、vela-protocol 及本域第三方库；[lints] workspace = true
├── src/
│   ├── lib.rs                  # 【第 1 层：门面收口】Crate 文档、私有 mod 声明、最小 pub use 导出
│   │
│   ├── service.rs              # 【第 2 层：运行时外壳】<MOD>_MODULE_ID、<Mod>ServiceState、spawn_<mod>_module
│   ├── handle.rs               #   <Mod>Handle（封装 MailboxSender 与 Arc<Metrics>，隔离内部状态）
│   ├── config.rs               #   <Mod>ModuleConfig 与 DEFAULT_* 常量（vela-config 使用 loader/state）
│   ├── metrics.rs              #   <Mod>Metrics（原子/线程安全指标）与 <Mod>MetricsSnapshot
│   ├── worker.rs               #   后台执行器（专用线程 / Tokio 池 / 定时器）及高优先级自投回调 Command
│   │
│   ├── handlers/               # 【第 3 层：消息处理器核心】
│   │   ├── mod.rs              #   统一 register_handlers(...) 汇总挂载各子组
│   │   ├── <group>.rs          #   按业务能力切片：register(...) + handle_* + 内联 #[cfg(test)] 单测
│   │   ├── config_sync.rs      #   （按需）订阅 ConfigUpdated / 启动预热 / config_revision 对账
│   │   └── control.rs          #   控制面与收口：ShutdownSignal + 内部 worker 完成回调（高优先级通道）
│   │
│   └── <domain>/               # 【第 4 层：纯领域逻辑与可插拔后端】
│       ├── mod.rs              #   Port Trait、子域门面与内部重导出（≥ 2 个关联文件必须成目录）
│       └── *.rs                #   纯状态机、规则漏斗、存储引擎、HTTP/SSE 传输、MCP 桥接、编解码器等
│
└── tests/
    └── *_tests.rs              # 黑盒集成测试（仅使用 lib.rs 公开导出 API + BusRuntime）
```

### 2.1 各层职责与隔离规则

1. **第 1 层：`lib.rs`（强收口门面）**
   - 内部子模块一律默认 `mod` 私有（原则上不使用 `pub mod` 暴露内部文件路径）。
   - 仅通过 `pub use` 对外重导出稳定门面：`<MOD>_MODULE_ID`、`spawn_<mod>_module`、`<Mod>Handle`、`<Mod>ModuleConfig`（及 `DEFAULT_*`）、`<Mod>MetricsSnapshot`，以及少数必需的扩展 Trait（如 `ProviderAdapter`、`ModeAToolHandler`、`EnvSource`）或轻量辅助函数（如 `vela_skill::mentions`）。
2. **第 2 层：运行时外壳（`service.rs` / `handle.rs` / `config.rs` / `metrics.rs` / `worker.rs`）**
   - **`service.rs`**：定义模块唯一标识常量 `<MOD>_MODULE_ID` 与主循环独占状态 `<Mod>ServiceState`；`spawn_<mod>_module` 构建后台 `Worker` 后调用 `runtime.spawn_module`（核心/边缘模块）或 `runtime.mount_plugin`（扩展插件，如 `vela-skill`、`vela-mcp`），在初始化闭包内完成端点绑定、状态初始化、路由注册与可选的启动预热（如 `Policy`、`Context`）。
   - **`handle.rs`**：对外提供轻量可克隆的控制句柄 `<Mod>Handle`，向外部或 `vela-core` 暴露 `.mailbox()` 与 `.metrics()`（`vela-config` 通过 `watch_preset_changes()` 提示前端重新查询模型视图；`vela-mcp` 封装连接生命周期控制方法；`vela-skill` 额外提供只读 `catalog()` 快照访问）。
   - **`config.rs` & `metrics.rs`**：分别保持纯配置结构与纯观测指标，不反向依赖 `service.rs` 或业务逻辑。
   - **`worker.rs`**：把阻塞磁盘 IO、SQLite 事务、HTTP 流式请求、MCP 外部连接、子进程执行、CPU 密集组装或定时任务移出模块主循环。实践中演化出四种标准 Worker 形态：

| Worker 形态 | 适用场景 | 典型模块 | 关键实现特征 |
|---|---|---|---|
| **专用 OS 线程 + `mpsc` 任务队列** | 串行磁盘读写、CPU 密集规则/提示词计算、SQLite 读写分离 | `vela-policy`、`vela-context`、`vela-session`、`vela-skill` | `OnceLock` 或启动参数绑定端点；`Drop` 时关闭 `tx` 并 `join()` 线程；`SessionWorker` 进一步拆为单写者 + 并发读者线程 |
| **专用 OS 线程 + 单线程 Tokio** | 串行配置读写、预设刷新与缓存管理 | `vela-config` | `ConfigWorker` 在等待 HTTP 时仍可处理本地读写和停机，关闭任务通道时取消传输 |
| **内嵌多线程 Tokio 运行时池** | 高并发外部网络 IO、MCP 服务监督、多连接传输、并发工具执行 | `vela-model`、`vela-tool`、`vela-gateway`、`vela-mcp` | 持有 `tokio::runtime::Runtime`（如 `ModelWorker`、`ToolWorker`、`GatewayWorker`、`McpWorker`），`Drop` 时执行 `shutdown_timeout` |
| **轻量级定时唤醒线程** | 锁等待超时等精确超时提醒 | `vela-orchestrator` | `InitTimeoutWorker` 基于 `Mutex` + `Condvar` + `BTreeSet<(Instant, SessionId)>` 投递优先通道回调 |

3. **第 3 层：`handlers/`（消息路由与协议适配）**
   - `handlers/mod.rs` 只做子组聚合注册，具体消息按能力高内聚拆分为独立文件（如 `session.rs`、`history.rs`、`folder.rs`；`vela-skill` 的 `catalog.rs`、`activate.rs`；`vela-mcp` 的 `browse.rs`、`invoke.rs`）。
   - 动态插件的运行期 Opcode 注册同样收口在 `handlers/` 内：如 `vela-mcp` 的 `handlers/invoke.rs` 通过 `bus.register_dynamic_command` + `table.on_dynamic_command` 承接 `plugin.mcp.invoke`，与其他静态命令处理器一样从 `ModuleContext<McpServiceState>` 访问 `worker`、`peers` 和 `metrics`。
   - `handlers/control.rs` 统一接管优先通道（`DeliveryLane::High`）控制消息：
     - `ShutdownSignal`（通过 `table.on_control` 注册）：置位 `shutting_down`，通知 `worker` 停止接收或清理挂起请求，并在在途任务清空时调用 `ctx.request_stop()`；
     - Worker 完成自投回调（如 `IoTaskCompleted`、`ApplyReloadResult`、`BatchEvaluated`、`AssemblyComputed`、`GenerateCompleted`、`ModeACompleted`）：清理 `in_flight` 追踪并在停机排水完成后触发 `request_stop()`。
4. **第 4 层：`<domain>/`（纯领域与后端实现）**
   - 遵循“**同域成目录、单文件防膨胀**”原则：关联文件 ≥ 2 个时收拢为 `<domain>/mod.rs` 子目录（如 `store/`、`adapter/`、`transport/`、`rules/`、`assembler/`、`run/`、`codec/`、`bridge/`）；正交单文件职责且 ≤ 250 行允许直接放在 `src/` 根下（如 `router.rs`、`locks.rs`、`registry.rs`、`routing.rs`、`discovery.rs`、`activation.rs`）。

---

## 3. 非 Bus 底座与顶层装配器的组织方式

三个不作为 Bus 对等业务模块挂载的基础设施 Crate，各自按架构职责分层：

| Crate | 目录与文件组织 | 核心组织逻辑 |
|---|---|---|
| **`vela-protocol`** | `core/`（`id.rs`、`envelope.rs`、`opcode.rs`、`error.rs`）<br/>`domain/`（`conversation.rs`、`execution.rs`、`model.rs`、`tool.rs`）<br/>`contracts/`（按模块切片的微契约，`config/` 与 `tool/` 进一步下沉子目录） | **零业务实现、微契约切片**；`lib.rs` 统一重导出高频核心类型，`contracts` 按能力独立演进 |
| **`vela-bus`** | `opcode.rs`、`mailbox/`（`lane.rs`、`inner.rs`、`handles.rs`）、`dispatch.rs`、`reply.rs`、`bus.rs`、`runtime.rs` | **按总线组件正交拆分**；`lib.rs` 暴露完整总线原语与 `BusRuntime` 宿主能力 |
| **`vela-core`** | `lib.rs`、`prelude.rs`、`error.rs`、`metrics.rs`<br/>`config/`（`paths.rs`、`mapping.rs`）<br/>`runtime/`（`mod.rs`、`bootstrap.rs`、`shutdown.rs`）<br/>`client/`（`mod.rs`、`types.rs`） | **纯库装配与外观层**：隐藏 `BusRuntime`、`Gateway` 与全部 `<Mod>Handle`，仅暴露 `VelaCore`、`VelaClient` 与 `prelude` |

---

## 4. 全模块源码布局一览

| Crate | 外壳与门面 | `handlers/` 消息路由 | `<domain>/` 与领域支撑层 | 后台 `worker` 形态 |
|---|---|---|---|---|
| `vela-config` | `lib`、`service`、`handle`、`metrics`、`worker` | `query`、`reload`、`models`、`control` | `loader`、`state`、`diagnostics`、`pipeline/`、`validate/`、`model_edit/`、`models_dev`、`remote`、`cache` | `ConfigWorker`（OS 线程 + 单线程 Tokio） |
| `vela-session` | `lib`、`service`、`handle`、`config`、`metrics`、`worker` | `session`、`history`、`folder`、`control` | `store/`（`guard`、`memory/`、`sqlite/`） | `SessionWorker`（单写者 + 并发读者线程） |
| `vela-tool` | `lib`、`service`、`handle`、`config`、`metrics`、`worker` | `execute`、`filesystem`、`registry`、`mode_a`、`mode_b`、`control` | `registry`、`dispatch/`、`builtin/`（`workspace/`、`shell/`、`discover_tools.rs`、`web_search.rs`） | `ToolWorker`（多线程 Tokio 池） |
| `vela-model` | `lib`、`service`、`handle`、`config`、`metrics`、`worker` | `generate`、`model_list`、`config_sync`、`control` | `router`、`adapter/`、`transport/` | `ModelWorker`（多线程 Tokio 池） |
| `vela-policy` | `lib`、`service`、`handle`、`config`、`metrics`、`worker` | `check`、`approval`、`config_sync`、`control` | `cache`、`approval/`、`rules/`（含 `shell_profiles/`） | `PolicyWorker`（OS 线程 + `mpsc`） |
| `vela-context` | `lib`、`service`、`handle`、`config`、`metrics`、`worker` | `assemble`、`reduction`、`invalidate`、`config_sync`、`control` | `pending`、`cache/`、`assembler/` | `ContextWorker`（OS 线程 + `mpsc`） |
| `vela-orchestrator` | `lib`、`service`、`handle`、`config`、`metrics`、`worker` | `run_start`、`step`、`tool_exec`、`subagent`、`skills`、`settlement`、`trash_gate`、`control` | `locks`、`run/`（`state`、`phase`、`settlement`、`subagent`、`working_state`） | `InitTimeoutWorker`（`Condvar` 定时线程） |
| `vela-gateway` | `lib`、`service`、`handle`、`config`、`metrics`、`worker` | `connection`、`inbound`、`outbound`、`control` | `routing`、`codec/`、`transport/`（`cli`、`ws`） | `GatewayWorker`（多线程 Tokio 池） |
| `vela-skill` | `lib`、`service`、`handle`、`config`、`metrics`、`worker` | `catalog`、`activate`、`control` | `discovery`、`activation` | `Scanner`（OS 线程 + 有界 `sync_channel`） |
| `vela-mcp` | `lib`、`service`、`handle`、`config`、`metrics`、`worker` | `browse`、`invoke`（动态 Opcode）、`control` | `bridge/`（`lifecycle`、`supervisor`、`client`、`tools`、`content`） | `McpWorker`（多线程 Tokio 池） |

---

## 5. 跨模块通用的运行期代码协作模式

通过检视各模块源码，可以提炼出 5 条在所有 Core 模块中重复出现的工程协作模式：

1. **主循环状态独占与零锁推进**：
   - `BusRuntime` 为每个模块分配独立 OS 线程，将 `<Mod>ServiceState` 封装在 `ModuleContext<S>` 中由主循环独占 `&mut S` 访问。所有状态跃迁与路由查表均在无锁单线程内完成，避免主循环争抢锁。
2. **Worker 自投高优先级回调（Self-Callback Command）**：
   - 主循环将耗时任务派发至 `worker.rs` 时分配递增 `dispatch_id` / `job_id` 并登记至 `in_flight`；Worker 完成后构造定义在 `worker.rs` 中的 `pub(crate)` 私有 `Command`（如 `IoTaskCompleted`、`BatchEvaluated`、`AssemblyComputed`、`GenerateCompleted`），通过 `bus.send_command_to_self` / `DeliveryLane::High` 投回本模块优先通道，保证收口通知不被普通业务队列阻塞。
3. **跨模块异步续体表（Continuation / Pending Table）**：
   - 当模块需要向其他模块发起 `Command` 并等待回信后再推进状态时，不在主循环阻塞等待，而是将挂起上下文存入本地索引表（如 `Orchestrator` 的 `PendingInit` / `ReplyTargetRoute`、`Gateway` 的 `PendingRequest` / `PendingSessionGet`、`Skill` 的 `pending: HashMap<MessageId, Activation>`、`Context` 的 `PendingAssembles`），待 `on_reply` 到达时按 `correlation_id`（`MessageId`）或 `dispatch_id` 取出续跑。
4. **不可变快照的读写无锁隔离（`ArcSwap` / `watch`）**：
   - 高频读、低频写的状态采用不可变快照原子替换，如 `vela-model` 的 `Arc<ArcSwap<ProviderRegistrySnapshot>>`、`vela-skill` 的 `Arc<ArcSwap<SkillCatalog>>`、`vela-config` 的 `Arc<ModelPresets>`，使后台重载/重扫期间读者零阻塞。
5. **两阶段停机与 `in_flight` 排空闭环**：
   - `vela-core` 按 `ShutdownPhase::Active`（决策、工具、模型、上下文、编排、网关及插件）→ `ShutdownPhase::Passive`（`Config`、`Session`）依次发送 `ShutdownSignal`；各模块在 `handlers/control.rs` 标记 `shutting_down = true` 并停止接收新工作，待 `in_flight` 归零后调用 `ctx.request_stop()` 退出主循环，随后由 `Worker::drop` 回收后台线程或 Tokio 运行时。
