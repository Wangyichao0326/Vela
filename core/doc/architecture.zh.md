[English](architecture.md) | **中文**

# Vela 整体架构设计

> 本文档是 Vela Core 的架构总纲，依据 [设计宣言](../../doc/manifesto.zh.md) 制定，定义全局拓扑、模块边界、核心工作流与系统不变式。
> 跨模块共享的消息契约、错误码与领域数据类型见 [protocol.md](./foundation/protocol.zh.md)；各模块的详细设计与消息接口见 `core/doc/modules/`。

---

## 1. 设计线路与核心原则

Vela 采用**完全解耦、消息驱动**的单进程模块化内核，遵循三条工程准则：

1. **模块彻底解耦，消息驱动协作**：业务模块之间不直接持有引用、不互相调用函数，所有交互均通过进程内消息总线（`Bus`）完成。
2. **显式编排，行为可预测**：采用轻量 `Orchestrator` 显式推进单层 Step 状态机，而不依赖纯事件连锁反应。步数上限、并发控制、原子落盘与中途取消都有唯一清晰的归属。
3. **核心纯粹，边界隔离**：核心 `Bus` 只传递进程内强类型 Rust 消息，不背负跨进程序列化包袱；外部前端协议与进程外插件桥接统一收口在边缘模块。

---

## 2. 整体拓扑与模块划分

系统由 **1 个消息底座 + 7 个核心业务模块 + 1 个接入模块 + 2 个独立扩展模块**（`Skill`、`MCP`）组成：

```mermaid
flowchart TB
    External["外部前端与协议 - CLI / GUI / RPC"]
    Gateway["Gateway - 边缘接入与协议翻译"]
    Bus["Bus - 纯进程内共享路由底座: 动态 Opcode · 路由 · 广播 · 生命周期"]

    subgraph Peers["对等业务与扩展模块 (均直接挂载于 Bus，零横向依赖)"]
        direction LR
        Config["Config - 配置、模型预设与 Profile"]
        Orchestrator["Orchestrator - Step 状态机"]
        Session["Session - Step 持久化"]
        Context["Context - 上下文组装"]
        Model["Model - LLM 流式网关"]
        Policy["Policy - 权限与审批"]
        Tool["Tool - 工具分发门面"]
        Skill["Skill - 技能索引与激活"]
        MCP["MCP - 外部 MCP 工具桥接"]
    end

    External <-->|"外部 JSON / RPC"| Gateway
    Gateway <-->|"Cmd / Evt"| Bus
    Bus <--> Config
    Bus <--> Orchestrator
    Bus <--> Session
    Bus <--> Context
    Bus <--> Model
    Bus <--> Policy
    Bus <--> Tool
    Bus <--> Skill
    Bus <--> MCP
```

`vela-skill` 与 `vela-mcp` 都是独立挂载于 `Bus` 的扩展模块：前者负责技能元数据索引与显式激活（[技能模块](modules/skill.zh.md)），后者把外部 MCP 服务映射为 Mode B 工具（[MCP 模块](modules/mcp.zh.md)）。两者均以独立模块（`mount_plugin`）装配，与业务模块处于同一层级，不参与核心状态归属。

> 注：所有业务模块与扩展模块在架构上处于完全对等的同一层级，统一挂载于 `Bus` 之上，模块之间不存在从属关系或直接引用；`Gateway` 负责在边缘处完成外部协议翻译，`Tool` 对 Mode B 工具（如 `MCP`、`Browser`）的调度同样经由 `Bus` 转发；`SubAgent` 作为 `Orchestrator` 原生支持的单层子会话运行原语，不经过 `Tool` 模块。

### 模块职责清单

| 模块 | 核心职责 | 独占状态 | 详细文档 |
|---|---|---|---|
| **Bus** | 模块生命周期管理、动静 `Opcode` 路由、发布-订阅与背压协调 | `Opcode` 注册表、路由表、订阅表 | [foundation/bus.md](./foundation/bus.zh.md) |
| **Config** | 管理全局配置、供应商、模型预设与命名 Agent Profile | 运行配置、预设快照与同步状态 | [modules/config.md](./modules/config.zh.md) |
| **Orchestrator** | 推进单轮执行的 Step 状态机，调度推理、审批、工具与取消 | 活跃 `run_id`、会话锁、取消句柄 | [modules/orchestrator.md](./modules/orchestrator.zh.md) |
| **Session** | 管理会话生命周期与 Step 级增量持久化，保证历史结构合法 | 已提交的会话与历史记录 | [modules/session.md](./modules/session.zh.md) |
| **Context** | 组装模型输入（Profile + 历史 + 工具渐进披露 + 进度规则重注入），执行批遮罩与兜底摘要 | 上下文组装策略、Token 校准态、扩展说明目录 | [modules/context.md](./modules/context.zh.md) |
| **Model** | 屏蔽各 LLM Provider 差异，处理流式增量输出、工具调用解析与断线重试 | Provider 客户端、路由快照与鉴权配置 | [modules/model.md](./modules/model.zh.md) |
| **Tool** | 统一工具注册表与派发外观，同时承载本地函数与独立 Bus 模块两类工具 | 工具 Schema 与派发路由表 | [modules/tool.md](./modules/tool.zh.md) |
| **Policy** | 对高危操作执行规则校验，并在需要时挂起流程等待人工审批 | 权限规则集、待审批状态 | [modules/policy.md](./modules/policy.zh.md) |
| **Gateway** | 适配 CLI、GUI 等前端，在边界处完成外部协议序列化翻译与连接路由 | 前端连接状态与订阅视图（无流式缓存） | [modules/gateway.md](./modules/gateway.zh.md) |
| **Skill** | 索引 Agent Skills 元数据，按 `$名称` 或模型请求在单轮内受控激活并注入正文 | 索引快照、启停与项目信任设置、挂起激活表 | [modules/skill.md](./modules/skill.zh.md) |
| **MCP** | 桥接外部 MCP 服务：连接生命周期、工具目录同步、Mode B 调用与本地内容浏览 | 各服务连接与状态、路由表与已注册目录版本 | [modules/mcp.md](./modules/mcp.zh.md) |

### 依赖与解耦规则

- **契约与实现分离（微契约切片）**：每个能力的 `Command` / `Event` 定义属于纯接口契约（Port），与具体实现模块（Impl）分离，并按能力拆分为独立微契约。调用方仅依赖所需能力的极薄契约，不依赖对方实现；各实现模块之间彼此隔离，也不感知无关能力的契约。
- **开放式 `Opcode` 与表驱动路由**：`Bus` 基于统一的轻量 `Opcode` 进行两级查表分发（`Bus` 查全局路由表，模块查本地处理函数表），不在核心层或公共包维护集中式消息大枚举。静态消息通过编译器 `TypeId` 自动映射唯一 `Opcode`，动态插件支持在运行期按需生成、注册与去注册 `Opcode`，无需修改 `Bus` 或公共协议。
- **通用自描述协议收敛**：可归纳为统一能力的外部扩展（如本地工具、MCP、Browser）统一复用自描述契约（`ToolExecute` + `ToolSchema`），旁路通知优先复用通用观测事件；确实存在异构语义对接时，通过边缘桥接订阅器做翻译，避免核心模块互相认识。
- **禁止横向实现依赖**：任意两个业务实现模块之间不得在源码层面相互引用，仅允许依赖公共基础原语、所需能力契约与 `Bus` 抽象。
- **状态归属单一**：已提交的对话事实只归 `Session`；运行中的临时控制态只归 `Orchestrator`；配置与画像只归 `Config`。

---

## 3. 通信模型与错误语义概览

### 3.1 两类消息原语

- **Command（点对点请求-异步回信，1 对 1）**：向特定能力契约请求动作并获取结果（如调用模型、执行工具、提交 Step）。发起方发出请求后**不阻塞线程等待**，而是立即回到自身消息循环；处理方完成后通过回信 `Opcode` 将结果投回发起方队列，触发其对应的回信处理函数。替换某个模块实现，只需在 `Bus` 上替换该 Command 契约的注册处理者。
- **Event（广播发布-订阅，1 对 N）**：按事件 `Opcode` 广播已发生的事实（如文本流增量、工具执行状态、运行终态），采用非阻塞投递，用于 UI 实时渲染与审计、指标、记忆提取等旁路订阅。队列满时**仅允许丢弃高频流式增量事件**，关键状态跃迁事件通过缓冲区水位预留保证不轻易丢失，配合可查询的运行终态摘要与配置 `revision` 对账机制保障系统最终收敛。

所有消息信封统一携带追踪标识（`session_id`、`root_session_id`、`run_id` 及可选的 `parent_run_id`），用于无状态订阅路由、链路聚合、UI 树状展示与级联取消。

### 3.2 双层错误分类

协议层严格区分“喂回模型继续推理”和“立即终止运行”两类错误，避免协调器靠猜测处理异常：

| 错误层级 | 典型场景 | 系统行为 |
|---|---|---|
| **Tier 1：业务/执行错误（Model-Facing）** | 工具参数校验失败、文件不存在、命令非零退出、工具未找到、策略/用户拒绝执行 | **不中断 Run**。封装为带错误标记的 `ToolResult` 写入当前 Step，交回 `Model` 自主纠偏或向用户说明 |
| **Tier 2：系统错误（Fatal / System）** | 模型 Provider 鉴权失败或限流耗尽、上下文压缩后仍超限、存储 IO 损坏、Bus 路由失败、超出 `max_steps` | **立即终止 Run**。保证 `Session` 停在合法 Step 边界后释放会话锁，并发布 `RunFailed` 事件 |

---

## 4. 核心工作流

### 4.1 主工作流：一轮对话与 Step 循环

```mermaid
sequenceDiagram
    autonumber
    participant GW as Gateway
    participant ORC as Orchestrator
    participant CFG as Config
    participant SES as Session
    participant CTX as Context
    participant MOD as Model
    participant POL as Policy
    participant TL as Tool

    GW->>ORC: Cmd RunStart (session_id, input)
    ORC->>SES: Cmd SessionLoad (校验会话与工作区)
    SES-->>ORC: SessionMeta
    ORC->>CFG: Cmd ConfigGetProfile (三层优先级解析)
    CFG-->>ORC: ProfileSnapshot
    ORC-->>GW: Reply run_id + Evt RunStarted
    ORC->>SES: Cmd SessionAppendUserMessage
    SES-->>ORC: Ack (seq)

    loop Step 循环 - 受 max_steps 约束
        ORC->>CTX: Cmd ContextAssemble (session_id + Profile + WorkingState + 本步增量 + 上步 TokenUsage)
        opt 仅在本地缓存未命中或失效时
            CTX->>SES: Cmd SessionLoad (Effective)
            SES-->>CTX: 有效历史 + Mask/Compaction 锚点
        end
        CTX-->>ORC: ModelInput (含过滤/渐进披露后的工具与逻辑缓存断点)

        ORC->>MOD: Cmd ModelGenerate
        MOD-->>GW: Evt ModelTextDelta / ModelToolCallDelta (流式直出)
        MOD-->>ORC: Reply (文本与有序 tool_calls)

        alt 无 tool_calls
            ORC->>SES: Cmd SessionCommitStep (Assistant 文本)
            SES-->>ORC: Ack
            Note over ORC: 跳出循环并释放会话锁
        else 有 tool_calls
            opt 包含普通工具调用
                ORC->>POL: Cmd PolicyCheck (普通工具批次)
                opt 需要人工确认
                    POL-->>GW: Evt ApprovalRequired
                    GW->>POL: Cmd ApprovalSubmit
                end
                POL-->>ORC: 放行与拒绝清单
            end

            loop 执行本步工具 (普通工具按序串行; SubAgent 调用可直接并行派生子 Run)
                alt 普通工具
                    ORC->>TL: Cmd ToolExecute (单个工具)
                    TL-->>ORC: ToolResult (含 Tier 1 业务错误)
                else SubAgent 委托 (仅主会话允许, 免 Policy/Tool 转发)
                    ORC->>SES: Cmd SessionCreate (child_session_id)
                    Note over ORC: 并发推进各子 Run，任一结束即在内存唤醒父 Run
                end
                ORC->>SES: Cmd SessionCommitStep (按 step_index 原地更新, InProgress -> Complete)
                SES-->>ORC: Ack
            end
        end
    end

    ORC-->>GW: Evt RunFinished / RunFailed / RunCancelled
```

> 注：为保持时序清晰，图中省略了 `Bus` 中转节点，所有模块间的 `Cmd` 与 `Evt` 实际均经由 `Bus` 路由投递。

1. **非阻塞受理**：`Gateway` 发送 `RunStart` 后立即拿回 `run_id`，后续完全通过订阅绑定该 `run_id` 的 Event 流来驱动界面渲染。
2. **流式直出**：`Model` 在推理期间直接向 `Bus` 广播文本/思考/工具调用增量等事件，不经过 `Orchestrator` 中转；完整响应与有序 `tool_calls` 通过 Command Reply 返回给 `Orchestrator`。
3. **批量策略门控与分级执行**：当一次返回多个工具调用时，`Orchestrator` 分流将普通工具统一请求 `PolicyCheck` 后按序串行执行；若包含多个 `SubAgent` 委托调用，则由 `Orchestrator` 直接并行派生多个单层子 `Run`（免 `PolicyCheck` 与 `Tool` 转发），底层 LLM 并发度由 `Model` 按 Provider 限流统一管控。

### 4.2 状态提交粒度与断点恢复

Vela 以 **单个完整 Step** 作为写入 `Session` 的最小原子单元：

- **纯文本回复 Step**：`[Assistant(text)]`
- **工具调用 Step**：`[Assistant(tool_calls), ToolResult_1, ..., ToolResult_n]`

主流 LLM API 均要求带 `tool_calls` 的助手消息后必须紧跟完整对应的工具结果。每完成一个工具即按 `(run_id, step_index)` 原地更新同一条完整配对的 `StepRecord`（未执行完项暂填占位结果，`status = InProgress -> Complete | Cancelled`），可确保：
- 运行途中若进程崩溃，已完成工具的真实结果已落盘且对话历史保持配对结构合法；**启动恢复时 `Session` 会扫描残留的 `InProgress` 记录，将其统一收敛为 `status = Interrupted` 并把未落盘占位项重映射为 `ToolInterrupted`**（提示外部副作用状态未知，**单机工具执行与数据库落盘之间无法承诺“恰好执行一次”**，不自动重跑未完成工具，交由模型或用户核查现场后再继续）；
- 每次 Step 定稿落盘后，`Context` 在下一步开始时即可基于最新历史执行动态裁剪或摘要压缩。

### 4.3 非阻塞调度与级联取消

为防止长耗时请求或业务洪峰堵死队列导致取消指令无法送达：

1. **独立线程 + 双通道非阻塞消息驱动**：每个模块独占独立 OS 线程与“**优先通道 + 普通通道**”双层有界邮箱，`Bus` 本身不设中心转发线程。任何模块（包括 `Orchestrator`）发完消息后都不阻塞等待回信，收到回信后再推进状态机；`Model`、`Tool` 等耗时外部 IO 在模块内部工作池或异步执行器中执行并绑定对应 `run_id` 的 `CancellationToken`，主循环即刻返回继续消费后续消息。`RunCancel`、停机与插件卸载等控制面信号一律走优先通道插队，确保可被即时响应。
2. **协作式取消与收口等待**：`Gateway` 发送 `RunCancel { run_id }` 后，`Orchestrator` 触发取消信号，中断正在等待的模型推理、人工审批或工具任务；对在途 `ToolExecute`，`Tool` 必须通过进程组强杀加回收、协作式 `spawn_blocking` 令牌退出并**等待工作线程/原子落盘收口完成后再回信**（已原子写盘的工具如实回报成功），对未执行工具补齐 `ToolCancelled` 并落盘为 `StepRecord(Cancelled)`（若尚未执行任何工具则直接丢弃草稿），确保所有后台实际工作真正收口后才释放会话锁并发布 `RunCancelled`。
3. **子 Run 级联**：若父 Run 正在等待一个或多个并发子 Agent 完成，取消信号会直接级联到所有活跃子 `run_id`，待各子 Run 安全收口后再补齐父 Step 并释放锁，避免产生孤儿任务。

### 4.4 扩展机制与单层 SubAgent 协作

系统通过三条标准路径实现能力扩展与多 Agent 协作，均无需引入独立编排引擎：

1. **工具插件双模式（统一收口于 `Tool`）**：
   - **Mode A（轻量函数型）**：向 `Tool` 注册 `Schema + 异步处理器`，零额外邮箱开销，适合无状态或单次调用工具。
   - **Mode B（独立模块型）**：插件自身作为一等模块挂载到 `Bus`（拥有独立线程、双通道邮箱、私有持久状态及事件订阅能力，如 Browser 控制器、MCP 桥接器），支持在运行期动态生成、注册与去注册 `Opcode`，并向 `Tool` 注册路由地址即可被统一调度。
2. **旁路观察与能力替换**：
   - **旁路观察**：日志、审计、Token 计费、异步长期记忆提取等模块只需向 `Bus` 订阅相应 Event。
   - **实现替换**：启动装配时将能力名称绑定到自定义模块（如将内存 `Session` 替换为 SQLite 实现，将交互式 `Policy` 替换为全自动策略）。
3. **单层只读 SubAgent 作为 `Orchestrator` 原生编排原语（不经过 `Tool`）**：
   - 对 LLM 而言，SubAgent 仍表现为标准工具调用形式（如 `delegate_task`，仅向模型传递具体调研任务指令），由 `Context` **仅在主会话（`parent_session_id == None` 且受 `tool_allowlist` 允许时）** 注入工具列表；**子会话不暴露该工具**，`Orchestrator` 亦禁止子 Run 再次派生（强制单层、无嵌套）。
   - **只读任务约束与工具基线**：SubAgent 的提示词要求只读调研，提供 `files` 和 `shell`；`edit` 与再次委托始终禁用。子 Run 的 `policy_mode` 取父 Run 与子配置中更严格者，其他可选工具取两者 allowlist 与只读基线交集，随后恢复基础 `files` / `shell` 工具。
   - 父 Run 调用时，`Orchestrator` 直接拦截该调用并跳过 `PolicyCheck` 与 `ToolExecute`，自行向 `Session` 申请子 `session_id` 并以普通 `RunState` 拉起子 Run（受单步并行上限 `max_concurrent_subagents_per_step` 与全局 `max_active_runs` 约束，同一步超限项在步内排队分批派生），父 Run 在内存中等待子 Run 收口；子 Run 内部的工具调用仍正常走 `PolicyCheck`（按 `root_session_id` 继承临时授权）与 `Tool`。
   - 子 Run 在 `Orchestrator` 内部抵达终态并落盘后，**直接在内存唤醒父 `RunState`** 填入 `ToolResult`（`Success`、`SubAgentFailed` 或 `ToolCancelled`）并触发 `SessionCommitStep`，既不依赖 `Bus` 事件回流也不经过 `Tool` 中转。
   - 对 `Orchestrator` 而言，子 Agent 只是一次跑在独立子会话上的常规只读运行，彻底保持协调器单层状态机的简洁性与确定性。

---

## 5. 全局不变式（Invariants）

1. **单会话串行与删除排他门禁**：同一 `session_id` 在同一时刻最多只允许一个活跃 `Run` 或一个排他删除门禁（`Deleting`）；不同 `session_id` 之间天然并发。
2. **消息循环全非阻塞**：任何模块的线程主循环既不得阻塞等待长耗时外部 IO，也不得同步阻塞等待下游回复；`RunCancel` 等控制面消息一律走优先通道，确保可被即时响应。
3. **Run 内配置快照与版本对账**：一轮 `Run` 在启动时冻结所用的 `ProfileSnapshot`（含 `config_revision`），运行期间外部配置变更不影响当前正在执行的步骤；各下游模块通过 `config_revision` 对账确保热更新最终一致。
4. **历史协议合法性与崩溃收口**：写入 `Session` 的任意历史序列必须满足完整 Step 边界，严禁出现无对应结果的悬空 `tool_call`；进程重启时 `Session` 必须将残留 `InProgress` 记录收口为 `Interrupted`。
5. **Bus 零序列化**：核心 `Bus` 仅在进程内投递强类型消息；所有 JSON/Wire 编解码必须发生在 `Gateway` 或进程外桥接模块边界。
6. **单层平铺编排**：`Orchestrator` 不递归嵌套调用自身状态机；SubAgent 固定仅限一层（禁止子 Agent 再派生），通过独立的子会话 `RunState` 与父 Run 内存协同实现。

---

## 6. 配套文档索引

| 文档 | 定位 | 状态 |
|---|---|---|
| [doc/manifesto.md](../../doc/manifesto.zh.md) | 设计宣言与核心价值观 | 已完成 |
| `core/doc/architecture.md` | 本文档，整体架构、工作流与不变式 | 已完成 |
| [core/doc/foundation/protocol.md](./foundation/protocol.zh.md) | 公共消息原语、信封、双层错误码与核心数据类型 | 已完成 |
| [core/doc/foundation/core.md](./foundation/core.zh.md) | 顶层装配器（`vela-core`）：模块装配顺序、跨平台路径映射、同进程 `vela-protocol` 接口与停机 | 已完成 |
| [core/doc/module_organization.md](./module_organization.zh.md) | Core 模块代码组织范式：Crate 角色边界、统一四层骨架与运行期协作模式 | 已完成 |
| [core/doc/foundation/bus.md](./foundation/bus.zh.md) | `Bus` 模块详设：动静 `Opcode`、双通道邮箱、表驱动分发与生命周期 | 已完成 |
| [core/doc/modules/config.md](./modules/config.zh.md) | `Config` 模块详设：分层合并、安全边界、Profile 快照与原子热重载 | 已完成 |
| [core/doc/modules/model.md](./modules/model.zh.md) | `Model` 模块详设：流式网关、异步 HTTP 协程池、路由消歧、重试重置与畸形参数容错 | 已完成 |
| [core/doc/modules/gateway.md](./modules/gateway.zh.md) | `Gateway` 模块详设：多 Transport 接入、v1 全双工协议、无状态树状路由与连接隔离 | 已完成 |
| [core/doc/modules/tool.md](./modules/tool.zh.md) | `Tool` 模块详设：双模工具注册派发、入口校验、Tokio 工作池与内置工具 | 已完成 |
| [core/doc/modules/policy.md](./modules/policy.zh.md) | `Policy` 模块详设：四层裁决漏斗、逐个排队审批、`WorkspaceAuto` 智能 `shell` 策略与热重载 | 已完成 |
| [core/doc/modules/session.md](./modules/session.zh.md) | `Session` 模块详设：目录分组、两级回收站、统一追加历史与 `SQLite` 落盘 | 已完成 |
| [core/doc/modules/context.md](./modules/context.zh.md) | `Context` 模块详设：高缓存编排、固定原生工具与渐进式扩展发现、批遮罩主线、兜底摘要与重注入 | 已完成 |
| [core/doc/modules/orchestrator.md](./modules/orchestrator.zh.md) | `Orchestrator` 模块详设：单层 Step 状态机、会话锁、副作用边界取消与 `WorkingState` 维护 | 已完成 |
| [core/doc/modules/skill.md](./modules/skill.zh.md) | `Skill` 模块详设：有界索引与优先级、单轮分页激活状态机、权限与信任、128 KiB 预算与错误归属 | 已完成 |
| [core/doc/modules/mcp.md](./modules/mcp.zh.md) | `MCP` 模块详设：每服务连接状态机与代次守卫、目录同步与别名规则、Mode B 调用、内容浏览与诊断 | 已完成 |
