[English](gateway.md) | **中文**

# Gateway 模块详细设计

> 本文档是 [整体架构设计](../architecture.zh.md) 与 [公共消息契约与领域协议](../foundation/protocol.zh.md) 的配套模块详设，定义 Vela 边缘接入与协议翻译网关（`Gateway`）的职责边界、三层内部架构、传输接入方案、外部协议契约及无状态路由机制。

---

## 1. 模块定位与设计原则

`Gateway` 是 Vela 单进程内核的**边缘接入与协议翻译网关**。它作为对等模块挂载于 `Bus` 之上，对外承接本地 CLI 与本地桌面 GUI（并预留远程接入扩展），对内将外部请求翻译为 `Bus` 强类型消息，再把内核广播与回信精准推回前端。

### 职责边界

- **负责**：
  1. **多前端接入（Transport 管理）**：以统一框架按配置挂载不同接入通道，支持**同进程本地 CLI** 与**本地回环 WebSocket**。
  2. **边界协议翻译（Codec）**：维护带版本号的外部 DTO（如 `v1` 全双工 JSON 帧），完成外部格式与内部 `Command` / `Event` 的双向映射。
  3. **连接与订阅路由**：维护前端连接状态与 `session_id` 订阅关系，依据 `TraceContext` 中的 `root_session_id` 实现主/子 Agent 事件的无状态树状转发。
  4. **在途请求匹配**：维护异步请求与外部 `request_id` 的绑定关系，将 `Bus` 异步 `Reply` 写回对应连接。
  5. **入口防线与优雅停机**：处理本地接入鉴权、畸形载荷拦截，并在系统停机时第一时间停止受理新请求。
- **不负责**：
  - 不持久化对话历史（归 `Session`）；
  - 不缓存未落盘的半截流式文本（采用**极简无缓冲**策略）；
  - 不推进执行状态机或做工具审批裁决（归 `Orchestrator` 与 `Policy`）。

### 核心设计准则

1. **单框架多 Transport**：不拆分多个独立网关模块重复实现翻译逻辑，而是在一个 `Gateway` 框架内按启动模式按需装配 CLI、WebSocket 等多个可插拔 `Transport`。
2. **主循环绝对非阻塞，单连接隔离**：`Gateway` 独占一个遵守 [bus.md](../foundation/bus.zh.md) 规范的主循环线程，绝不直接做网络或终端阻塞 IO；每个外部连接配备独立的有界异步发送队列，单连接拥塞只影响自身，绝不反压主循环。
3. **极简无缓冲与无状态树路由**：不维护半截流式缓存，也不维护复杂的多层 `run_id` 归属表；依托公共信封中的 `root_session_id` 直接把整棵主/子 Agent 事件树如实推送给订阅方。
4. **核心闭环与同进程通道**：聚焦会话创建/拉取、启动/取消运行、人工审批与权限模式切换闭环。

---

## 2. 内部架构与分层拓扑

`Gateway` 内部划分为**核心调度主循环**、**协议翻译层（Codec）**与**可插拔异步传输层（Transport Pool）**三层：

```mermaid
flowchart LR
    CLI["本地 CLI (同进程直连)"] <-->|"内存 Channel (零序列化)"| T_CLI["In-Process CLI Transport"]
    GUI["本地桌面 GUI (ws://127.0.0.1)"] <-->|"v1 全双工 JSON 帧"| T_WS["WebSocket Transport (异步 IO 池)"]

    subgraph GW["Gateway 模块"]
        direction LR
        T_CLI <-->|"内部指令 / 视图消息"| Codec["Codec 协议翻译层 (v1 DTO <-> 内核类型)"]
        T_WS <-->|"有界发送队列 / 读协程"| Codec
        Codec <-->|"非阻塞内部消息"| Loop["Gateway 主循环线程 (连接表 · 订阅表 · 请求映射表)"]
    end

    Loop <-->|"Cmd / Reply / Evt (优先通道响应 Shutdown)"| Bus["Bus 双通道邮箱"]
```

各内部组件职责：

| 组件 | 定位与职责 | 并发与线程边界 |
|---|---|---|
| **主循环线程** | 消费 `Bus` 优先/普通通道消息；管理连接注册与 `session_id` 订阅表；维护 `in_flight` 请求映射并触发优雅停机 | 独占 `Bus` 邮箱消费端，严禁执行网络/终端阻塞 IO |
| **Codec 翻译层** | 定义版本化外部 DTO（`v1`），实现外部 JSON 帧与内核 `Command` / `Event` 的无状态双向转换（同进程 CLI 可直通跳过 JSON 编解码） | 纯内存转换，无共享可变状态 |
| **Transport 传输池** | 管理外部连接生命周期（如局部 Tokio 协程池驱动的 WebSocket 服务、或 CLI 交互通道），以及每连接独立的异步写队列 | 异步非阻塞 IO，与主循环通过轻量内部通道交互 |

---

## 3. 传输接入与外部协议（v1）

### 3.1 传输通道选型

为同时兼顾**本地极致性能**与**向远程服务平滑演进**，按前端部署形态支持两种 `Transport`：

| Transport | 适用场景 | 通信方式与性能特点 | 远程扩展性 |
|---|---|---|---|
| **`InProcessCliTransport`** | 本地单进程直接运行 `vela` CLI | 同进程内存 Channel 直连，**零 JSON 序列化、零端口占用、微秒级延迟** | 若未来 CLI 需连接后台守护进程，可直接复用下方的 WebSocket 客户端 |
| **`LocalWebSocketTransport`** | 本地桌面 GUI（及本地多窗口接入） | 绑定 `127.0.0.1` 随机端口 + 启动握手 Token；全双工通信走内核回环内存拷贝，亚毫秒级延迟远超 LLM 吐字速率 | **平滑迁移**：将来开放远程服务时，协议帧与前端逻辑零改动，只需切换监听地址并开启 TLS（`wss://`）与正式鉴权 |

> **可扩展设计**：由于 `Transport` 与 `Codec` 解耦，需要 Unix Domain Socket / Named Pipe 或 HTTP+SSE 时，只需新增对应 `Transport` 实现并复用同一套内部路由与协议语义即可。

### 3.2 全双工消息帧格式（v1）

Agent 交互兼具“高频流式下行”与“随时双向插话（取消、审批）”特征，跨进程通道统一采用**版本化全双工 JSON 帧**，在单条长连接上复用请求、应答与事件推送：

1. **上行请求帧（Client → Gateway）**：
   ```text
   ClientRequest (v1)
   ├── version: "1"               // 协议版本（或于连接握手阶段约定）
   ├── id: String                 // 客户端生成，用于与 Response 精确配对
   ├── method: String             // 如 "session.create" / "run.start" / "run.cancel" / "approval.submit"
   └── params: JsonValue          // 对应方法的参数载荷
   ```

2. **下行应答帧（Gateway → Client）**：
   ```text
   ServerResponse (v1)
   ├── id: String                 // 原样回传对应的 ClientRequest.id
   ├── ok: bool
   ├── result: Option<JsonValue>  // ok = true 时存在
   └── error: Option<GatewayError>// ok = false 时存在（code / message / retryable）
   ```

3. **下行事件帧（Gateway → Client）**：
   ```text
   ServerEvent (v1)
   ├── topic: String              // 如 "run.started" / "model.text_delta" / "approval.required"
   ├── trace: ExternalTrace       // { session_id, root_session_id, run_id, parent_run_id, step_index }
   └── payload: JsonValue         // 事件业务数据
   ```

---

## 4. 消息契约与接口映射

按照 [protocol.md](../foundation/protocol.zh.md#L239-L245) 的微契约归属原则，下游 `Command` 的完整定义归属各目标模块文档；本节明确 `Gateway` 在边界处承担的**外部方法 ↔ 内部消息**映射契约。

### 4.1 客户端上行方法

| 外部方法 | 核心入参摘要 | 映射的内核 `Command` | 目标模块 | 应答内容摘要 |
|---|---|---|---|---|
| **`session.create`** | `profile_id?`, `title?`, `working_directory?` | `SessionCreate` | `Session` | 新建的 `session_id`（并自动将该连接绑定订阅至该会话） |
| **`session.get`** | `session_id` | `SessionLoad` + `RunListActive` + `PolicyListPending` | `Session` / `Orchestrator` / `Policy` | 先原子绑定连接订阅（缓冲同步期事件），再返回会话元数据、最新 `seq`、已提交历史 `StepRecord`、**最近 Run 终态摘要**、**当前活跃 `run_id` 列表及挂起待审批项列表** |
| **`run.start`** | `session_id`, `input`, `profile_id?` | `RunStart` | `Orchestrator` | 立即返回受理分配的 `run_id`（非阻塞，后续通过事件流驱动界面） |
| **`run.cancel`** | `run_id`, `reason?` | `RunCancel` | `Orchestrator` | 取消指令受理确认（实际终态以 `run.cancelled` 事件为准，走目标优先通道） |
| **`approval.submit`** | `approval_id`, `decision` | `ApprovalSubmit` | `Policy` | 审批提交确认（`AllowOnce` / `AllowForSession` / `Deny`） |

> 注：连接打开一个已存在会话（`session.get`）或新建会话（`session.create`）时，默认将该连接加入对应 `session_id` 的订阅集合；同进程 CLI 通道还额外支持内部 `SetPolicyMode` 请求（不暴露为 v1 JSON 方法）。

### 4.2 内核下行订阅与事件转发

`Gateway` 在启动装配时向 `Bus` 订阅用户可见事件，收到后按根会话路由并翻译为 `ServerEvent` 推送给对应连接：

| 内核 `Event` | 来源模块 | 外部 `topic` | 语义与前端动作 |
|---|---|---|---|
| `RunStarted` | `Orchestrator` | `run.started` | 标记本轮开始执行。子 Run 通过可选的 `parent_tool_call_id` 关联父会话中的委派卡片 |
| `StepStarted` | `Orchestrator` | `step.started` | 展示当前推进步数进度（`step_index` / `max_steps`） |
| `StepFinished` | `Orchestrator` | `step.finished` | 标记本步已原子落盘，附带单步用量与状态 |
| `RunFinished` | `Orchestrator` | `run.finished` | 展示本轮完成态与 `total_steps` / `total_usage` |
| `RunFailed` | `Orchestrator` | `run.failed` | 展示 `SystemError` 失败提示与错误码 |
| `RunCancelled` | `Orchestrator` | `run.cancelled` | 展示取消收口状态 |
| `ModelTextDelta` | `Model` | `model.text_delta` | 增量追加正文输出（仅 `UserFacing`） |
| `ModelThinkingDelta` | `Model` | `model.thinking_delta` | 增量追加推理思考过程（仅 `UserFacing`） |
| `ModelCitations` | `Model` | `model.citations` | 成功尝试的完整引用列表，包含 `attempt` 和 `citations`。每条引用包含 URL、可选标题和可选正文区间 |
| `ModelWebSearch` | `Model` | `model.web_search` | 供应商托管的网页操作快照，按当前步骤、尝试编号和调用 ID 更新 |
| `ModelToolCallDelta` | `Model` | `model.tool_call_delta` | 实时反馈工具名称与较长参数生成进度 |
| `ModelStreamReset` | `Model` | `model.stream_reset` | 通知前端清空当前 Step 上次重试前的半截缓冲内容 |
| `ModelRequestFinished` | `Model` | `model.request_finished` | 通知单次模型请求完成及用量/耗时摘要 |
| `ApprovalRequired` | `Policy` | `approval.required` | 弹出人工确认界面，携带 `approval_id`、风险说明与建议授权范围 |
| `ApprovalWithdrawn` | `Policy` | `approval.withdrawn` | 撤回已过期或重算后的审批卡片 |
| `ToolStarted` / `ToolFinished` | `Tool` 或处理工作区计划及 `delegate_task` 的 `Orchestrator` | `tool.started` / `tool.finished` | 展示工具调用开始与结果摘要。`tool.finished` 携带可选的 `report`，其中已提交文件的差异位于 `files[].diff`。事件没有单次调用耗时 |
| `ToolException` | `Tool` | `tool.exception` | 推送工具执行异常告警（如看门狗超时无输出提示） |

### 4.3 控制面信号响应

- **`Shutdown`（优先通道）**：由 `BusRuntime` 下发，触发 `Gateway` 执行优雅停机入口关闭（详见 5.5 节）。

---

## 5. 核心机制详设

### 5.1 基于 `root_session_id` 的无状态树状路由

在 Vela 架构中，父 Run 触发 `SubAgent` 委托时，`Orchestrator` 会直接申请一个**全新的单层子 `session_id`** 运行。若仅按当前 `session_id` 匹配，订阅了父会话的前端将丢失子 Agent 过程事件。

依托 [protocol.md](../foundation/protocol.zh.md#L37-L48) 中 `TraceContext` 携带的 `root_session_id`：

1. **顶层运行**：主 Run 启动时，`root_session_id` 为其自身的 `session_id`（未显式设置时退回取 `session_id`）。
2. **单层子 Agent 透传**：`Orchestrator` 派生单层子 Run 时原样继承透传顶层的 `root_session_id`，同时各自保有独立的 `session_id`、`run_id` 与直属 `parent_run_id`（`SubAgent` 仅限一层、不嵌套，并行派发的多个子 Run 通过各自 `run_id` 区分）。
3. **Gateway 路由规则**：
   - 收到任意待转发 `Event` 时，计算归属会话键：`route_key = trace.root_session_id.or(trace.session_id)`；
   - 查询本地 `subscriptions[route_key]`，直接向命中的所有前端连接投递；
   - 外部帧**原样带上 `run_id` 与 `parent_run_id`**，不设服务端过滤开关，由前端按树形结构如实呈现主/子 Agent 全部动态。

该设计让 `Gateway` **完全不需要维护活跃 `run_id` 父子映射表**，消除并发乱序与状态泄漏风险。

### 5.2 每连接独立发送队列与慢客户端隔离

为防止单个缓慢或异常的前端连接阻塞 `Gateway` 主循环，进而拖满 `Gateway` 的 `Bus` 邮箱导致其它正常前端或关键事件被 [bus.md](../foundation/bus.zh.md#L126-L129) 的慢订阅保护丢弃：

1. **独立有界队列与消息分级**：每个已建立的外部连接在 `Transport` 层独占一个有界异步发送队列（如容量 `256`）。流式增量（`model.text_delta` / `model.thinking_delta` / `model.tool_call_delta`）允许在连接局部拥塞时丢弃或合并以自保；
2. **非阻塞转交**：`Gateway` 主循环线程仅执行 `try_send` 将消息放入目标连接队列，随后立即返回消费下一条 `Bus` 消息；
3. **关键状态帧满队列强断连收敛**：若发送队列满且待发消息为**关键状态跃迁帧**（`run.started` / `run.finished` / `run.failed` / `run.cancelled` / `step.finished` / `approval.required`），**严禁静默丢弃并假装连接正常**，必须立即断开该异常连接并清理订阅，促使客户端重连走 `session.get` 全量对账；绝不影响主循环与其余健康连接。

### 5.3 极简无缓冲与断线重连收敛机制

为保持 `Gateway` 状态极简与内存可控，同时避免重连窗口丢事件或遗漏断线期间结束的 Run 终态：

- `Gateway` **不在内存中缓存未落盘的半截流式文本（`ModelTextDelta` 等）**。
- 当 GUI 或客户端打开会话或断线重连调用 `session.get` 时，按以下无竞态顺序执行：
  1. **先订阅（同步缓冲期）**：`Gateway` 主循环**先将该连接注册进 `subscriptions[session_id]` 并置为 `Syncing` 缓冲模式**（暂存查询期间到达的实时事件），再并发发出 `SessionLoad`、`RunListActive` 与 `PolicyListPending`；
  2. **返回完整快照与最近终态**：返回已落盘历史 `StepRecord`（含当前 `latest_seq`）、**最近已结束的 `RunSummary`（确保断线期间发生的 `RunFinished` / `RunFailed` / `RunCancelled` 及报错原因可完整恢复）**、当前活跃 `run_id` 列表与挂起中的审批列表；
  3. **冲刷并幂等合并**：随后将 `Syncing` 期间暂存的实时事件按序冲刷给该连接并切回直通模式；前端依据 `seq` 与 `(run_id, step_index, status)` 做幂等合并，从而彻底消除快照与订阅切换之间的漏事件窗口，并在存在待审批项时立即补弹确认框。

> 注：删除会话或目录必须路由至 `Orchestrator` 的 `SessionTrash` / `FolderTrash` 排他门禁（`Deleting` 锁）串行化处理，禁止仅在 `Gateway` 查完 `RunListActive` 后直接调 `SessionDelete`（避免与并发 `RunStart` 产生竞态）。

### 5.4 在途请求映射与连接清理

- **请求-应答关联**：客户端发来 `ClientRequest(id)` 后，`Gateway` 分配内部关联标识（或利用回信上下文）登记 `pending_requests: corr_id -> (conn_id, external_req_id)`，随后向 `Bus` 发出非阻塞 `Command`。
- **回信匹配**：`Bus` 回信到达主循环后，从 `pending_requests` 取出对应 `(conn_id, external_req_id)`，编码为 `ServerResponse` 投入该连接发送队列。
- **断线清理**：当某个连接断开时，立即从订阅表移除该 `conn_id`；若后续仍有该连接的在途 `Bus` 回信到达，因找不到存活连接而安全丢弃，不产生悬空资源。

### 5.5 本地接入安全与优雅停机

1. **本地安全边界**：
   - `InProcessCliTransport` 位于同进程边界内，默认可信。
   - `LocalWebSocketTransport` 仅监听回环地址 `127.0.0.1`（禁止默认暴露 `0.0.0.0`），并在启动时生成随机一次性/会话级握手 Token 注入给本地 GUI；未通过 Token 校验或超出单帧大小上限的报文直接在 `Transport` 边界拒绝。
2. **优雅停机（第一道关口）**：
   - 收到 `Bus` 优先通道投递的 `Shutdown` 后，`Gateway` 立即停止接收新的外部连接，并对新到达的 `run.start` 直接返回停机错误码；
   - 在核心模块收口期间，保持现有连接发送协程工作，将取消收口与最终落盘事件（如 `run.cancelled` / `run.finished`）尽可能送达前端；
   - 收到全局停机完结通知或达到宽限期后，关闭所有连接与监听端口并退出主循环线程。

---

## 6. 错误映射与可观测性

### 6.1 外部错误分类（`GatewayError`）

`Gateway` 在边界处将本地校验错误与内核 `SystemError` 统一映射为清晰的外部错误响应：

| 错误码类别 | 触发来源 | 典型场景 |
|---|---|---|
| `Unauthorized` | `Gateway` 边界 | WebSocket 握手 Token 缺失或无效 |
| `InvalidRequest` | `Gateway` Codec | 非法 JSON、协议版本号不支持、缺少必填字段或未知 `method` |
| `ShuttingDown` | `Gateway` 控制面 | 系统正在优雅停机，拒绝新的 `run.start` |
| `SessionBusy` / `SessionNotFound` / `ProfileNotFound` | 内核 `SystemError` | 会话已有活跃 Run、目标会话或 Profile 不存在（原样透传语义） |
| `ApprovalNotFound` / `InvalidApprovalScope` | `Policy` 审批错误 | 目标审批 ID 不存在/已过期，或提交的 `ApprovalScope` 不合法 |
| `InternalError` | 内核 `SystemError` | `BusError`、`StorageError` 等底层基础设施故障（脱敏后提示用户） |

### 6.2 运行时观测指标

- **连接与视图**：当前各 `Transport` 活跃连接数、订阅会话数、在途等待回信请求数；
- **队列与异常**：单连接发送队列满触发的丢弃/断连次数、外部协议解析失败次数、鉴权拒绝次数。
