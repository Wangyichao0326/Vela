[English](mcp.md) | **中文**

# MCP 模块详细设计

> 本文档是 [整体架构设计](../architecture.zh.md) 与 [公共消息契约与领域协议](../foundation/protocol.zh.md) 的配套模块详设，定义 Vela 的 MCP 桥接模块（`plugin.mcp`，crate `vela-mcp`）的职责边界、每服务连接状态机、工具目录同步、Mode B 调用链路、本地内容浏览及错误与诊断语义。

---

## 1. 模块定位与设计原则

`MCP` 是 Vela 内核中把**外部 MCP 服务的能力映射进统一工具注册表**的 Mode B 一等插件模块（`ModuleId = "plugin.mcp"`）。它常驻挂载（零配置也挂载），首次添加服务无需重启；对外通过 `Bus` 完成配置同步、工具注册与调用，自身独占一条 Tokio 运行时承担连接与协议 I/O。

### 职责边界

- **负责**：
  1. **连接生命周期**：按配置为每个服务维护独立的连接任务与状态，处理协商、断线重连与手动启停。
  2. **工具目录同步**：把服务端工具清单按命名规则映射为本地工具名，通过 `ToolDelta` 整体发布、通过 `ToolUnregister` 回收，保证注册表与服务端目录一致。
  3. **Mode B 调用**：监听动态 Opcode `plugin.mcp.invoke`，按 `dispatch_id` 精确回信，并把 MCP 结果转换为统一的 `ToolOutcome`。
  4. **内容浏览**：为前端提供资源与提示模板的目录、内容与草稿展开能力（`McpBrowse`），并为资源服务注册两个可被模型调用的虚拟工具。
  5. **状态与诊断**：对外暴露不含启动参数、环境变量与令牌的状态快照。
- **不负责**：
  - 不裁决权限（归 `Policy`；`mcp__*` 调用一律进入人工审批）、不执行 Schema 校验与超时收口（归 `Tool`）；
  - 不加载、校验或合并配置（归 `Config`），也不持久化任何配置变更；
  - 不把工具注入提示词或决定渐进披露（归 `Context`）；
  - 不解析 `mcp:` 策略规则（归 `Policy` 的静态规则），不实现子会话能力裁剪（归 `Context` / `Orchestrator`）。

### 核心设计准则

1. **一服务一 supervisor + 代次守卫**：每个服务独立任务、独立状态与独立控制代次，旧任务在任何情况下都不能覆盖新控制状态。
2. **目录全量对齐、全有或全无**：`ToolDelta` 按所有者整体校验，任一条目不属于该所有者即整体拒绝，绝不出现部分注册。
3. **未确认即重连**：注册回执丢失时无法判断注册表真实版本，直接断开重连重建，不做乐观假设。
4. **最小暴露面**：stdio 子进程清空环境后只回填固定白名单，`stderr` 丢弃，子进程随任务析构退出；HTTP 禁止重定向并限制单帧体积。
5. **草稿只是数据**：提示模板展开结果永不自动执行，仅作为可编辑草稿交给前端。

---

## 2. 内部架构与非阻塞模型

遵循 [bus.md](../foundation/bus.zh.md) 规范，`plugin.mcp` 独占一个 OS 线程与双通道邮箱（`MailboxConfig::default()`），所有连接与协议 I/O 跑在模块私有的 Tokio 运行时上，主循环只做派发与回信：

```mermaid
flowchart LR
    Bus["Bus 双通道邮箱"] -->|"普通通道: McpBrowse / plugin.mcp.invoke"| Loop["plugin.mcp 主循环线程 (无阻塞)"]

    Loop -->|"派发"| Pool["私有 Tokio 运行时 (2 工作线程, vela-mcp)"]

    Pool -->|"每服务一个 supervisor"| Sup["Supervisor: Connecting -> Online -> Offline"]
    Sup -->|"stdio / Streamable HTTP"| Server["外部 MCP 服务"]

    Sup -->|"发布目录"| Delta["ToolDelta (3s) / ToolUnregister (2s)"]
    Delta --> BusOut["BusHandle -> Tool"]

    Pool -->|"McpBrowse 处理 (10s)"| Browse["资源/提示 目录与展开"]
    Pool -->|"ToolInvoke 处理"| Invoke["按前缀路由到连接"]
    Browse --> BusOut2["回信调用方"]
    Invoke --> BusOut2
```

各内部组件职责：

| 组件 | 定位与职责 | 并发与线程边界 |
|---|---|---|
| **主循环线程** | 消费邮箱；把 `McpBrowse` 与 `plugin.mcp.invoke` 派发到私有运行时；回信 | 独占 `Bus` 邮箱消费端，绝不阻塞在连接或协议 I/O 上 |
| **私有 Tokio 运行时** | 2 个工作线程（线程名 `vela-mcp`），承载全部连接、supervisor、浏览与调用任务；本身是模块状态 | 随模块挂载创建、随模块卸载释放 |
| **`McpHandle`** | 控制面句柄：`apply`（配置差分量）、`change`（启停/重试）、`states`/`diagnostics` 快照 | 由 `vela-core` 持有；`apply` 由异步互斥串行化 |
| **`Slots`** | `BTreeMap<服务名, Slot{settings, status(watch), task}>`；`status` 是状态的唯一权威来源 | 每次配置变更只替换差异项 |
| **`Servers` / `Connection`** | 在线连接表：`prefix`（本地工具名前缀）、客户端 peer、该服务的路由表 | 读锁只在取用时短暂持有，等待注册期间不持锁 |
| **`Routes`** | 本地工具名 → `Target`（远端工具名与其 `outputSchema` 校验器 / 资源列表 / 资源读取） | 每服务独立写锁，仅在注册成功后整体替换 |
| **`Bridge`** | `BusHandle` + 动态 Opcode + 连接表，供调用与注册共用 | 只读共享 |

---

## 3. 消息契约（Command 与 Event）

### 3.1 入站 Command

#### `McpBrowse`（本地内容浏览）

由 `VelaCore::browse_mcp` 在解析 Profile 后发送，用于前端浏览资源与提示模板，不参与对话推理。

```text
McpBrowse (Command)
├── request: Browse
│   ├── Resources                                // 资源目录
│   ├── Prompts                                  // 提示模板目录
│   └── Render { server, name, arguments }       // 展开指定模板
└── filter: ToolFilter                           // Profile 允许范围，用于能力闸门
```

**回信（`Result<Page, &'static str>`）**：

```text
Page
├── items: Vec<Item>            // Item { server, key, description, arguments: 名称 -> 是否必填 }
├── failed: Vec<String>         // 本次列举失败的服务名（不影响其它服务）
└── draft: Option<String>       // 展开后的可编辑草稿，永不自动执行
```

处理侧有 10 s 预算，超时回 `request timed out`；`vela-core` 侧请求预算为 12 s。

#### `plugin.mcp.invoke`（Mode B 工具调用，动态 Opcode）

所有 MCP 工具共享同一个动态指令 Opcode，由 `Tool` 按注册时登记的 `target_opcode` 投递：

```text
ToolInvoke (Command)
├── dispatch_id: u64             // 回信匹配主键
├── tool_call_id: ToolCallId
├── tool_name: String
├── arguments: JsonValue
├── timeout_ms: u64
└── cancellation: CancellationToken
```

**回信（`ToolInvokeReply`）**：原样带回 `dispatch_id` 与 `outcome`（`Success | Error`）。非 `ToolInvoke` 载荷直接忽略，不产生回信。

### 3.2 对外协同 Command

| 交互方向 | 消息 | 目标模块 | 用途与预算 |
|---|---|---|---|
| **发起 Command** | `ToolDelta` | `Tool` | 目录增量：`owner_id`、`removed`、`added`（`ToolRegister` 列表），等待 3 s |
| **发起 Command** | `ToolUnregister` | `Tool` | 断线/停用/配置变更后按所有者批量摘除（`ByOwner("mcp.<服务名>")`），等待 2 s |
| **接收 Command** | `ConfigGetMcpServers` | `Config` | 由 `vela-core` 在重载链路中发起，返回 `(revision, servers)` |

注册内容中，每个工具都以 `ToolRiskLevel::Mutating` 登记，`target_opcode` 为 `plugin.mcp.invoke`，`default_timeout_ms` 取服务配置的 `timeout_ms`（缺省时由 `Tool` 的默认工具超时兜底并按硬上限收敛）。

### 3.3 出站 Event

**`plugin.mcp` 不发布也不订阅任何 Event。** 工具目录变化的通知由 `Tool` 在注册成功后统一广播（`ToolRegistryChanged`），由 `Context` 与 `Policy` 消费；MCP 自身的健康度只通过查询面暴露（见 5.3）。

---

## 4. 核心机制详设

### 4.1 每服务状态机与代次守卫

状态取值：`Disabled`（配置或操作者停用）、`Connecting`（启动或协商中）、`Online`（注册完成）、`Offline`（等待重试）。

```text
Status
├── state: ServerState
├── failure: Option<&'static str>     // 最近一次失败阶段
├── failures: u32                     // 连续短命失败次数
├── retry_at: Option<Instant>         // 下次重试时间
└── generation: u64                   // 控制代次（仅内部可见）
```

规则：

- **只有 `Connecting` 才开工**：supervisor 阻塞等待状态变为 `Connecting`；`Disabled` 永不拉起进程、永不发起连接。
- **代次守卫**：所有状态写入都要求当前 `generation` 与任务启动时捕获的一致，否则写入被丢弃；控制信号在新旧代次间切换时，旧任务的等待被 `biased` 优先中断，其持有的连接与子进程随后析构。
- **失败退避**：连接或协商失败进入 `Offline`，退避序列为 2、4、8、16、32、60、60… 秒；一次持续 ≥60 s 的连接在再次失败后从 2 s 重新开始。
- **刷新失败不等于断线**：目录刷新被拒绝时服务可停留在 `Online`，仅记录失败阶段与重试时间；只有连接断开、订阅结束或注册结果不可确认才真正转 `Offline` 并重连。
- **启停与重试**：`set_running(name, enabled)` 在目标状态与当前一致时是空操作；`retry(name)` 仅在 `Offline` 时有效；两者都会清空失败计数与重试时间并推进代次。运行期覆盖不持久化，直到该服务的配置发生变化或进程退出。
- **收口顺序**：任务结束先摘除在线连接（幂等，未命中即返回），再按所有者注销工具，因此不会出现“工具还在、连接已无”的悬挂状态。

### 4.2 配置重载：差分、单调版本与手动覆盖保留

`McpHandle::apply(revision, servers)` 是唯一入口，由异步互斥串行化：

1. **单调守卫**：`revision <= 已应用版本` 直接忽略，不回滚、不重放；
2. **差异淘汰**：配置结构比较不等或已删除的服务，其旧任务被移出并逐个 `await` 结束（连同子进程），确保替换任务启动时旧连接已彻底释放；
3. **保留未变项**：未变配置复用原槽位（`or_insert_with`），因此连接与手动启停/重试覆盖继续有效；
4. **推进版本**：全部成功后记录新版本；任务 `JoinError` 归一为邮箱关闭错误上抛。

`vela-core` 的重载链路是 `ConfigReload` → `ConfigGetMcpServers` → `apply` → 技能重扫；直接使用底层 `ConfigReload` 的调用方不会触达 MCP 连接层。

### 4.3 连接、传输与协商

| 维度 | 规则 |
|---|---|
| 传输选择 | 配置了 `url` 走 Streamable HTTP，否则走 stdio 子进程；两者字段互斥 |
| 协议版本 | 优先 `2026-07-28`，回落到 `2025-11-25`；协商失败记为 `protocol negotiation` |
| 工具变更订阅 | 仅现代协议且服务声明 `tools.listChanged` 时订阅；传统协议走通知回调唤醒刷新 |
| 连接预算 | 连接 + 协商共 15 s，超时记为 `startup timeout` |
| 工具清单 | `tools/list` 15 s 预算，最多 64 页 |
| stdio 子进程 | 清空环境后仅回填 `PATH`、`HOME`、`USERPROFILE`、`SYSTEMROOT`、`TEMP`、`TMP`、`TMPDIR`、`APPDATA`、`LOCALAPPDATA`、`PATHEXT`，再叠加配置声明的 `env`；`stderr` 丢弃；随任务析构终止；单行上限 4 MiB |
| HTTP | 仅 HTTPS，或 `localhost`/回环地址上的 HTTP；禁止重定向；连接超时 10 s；JSON 响应与 SSE 单帧各 4 MiB |
| 鉴权 | `bearer_token_env` 只保存**环境变量名**，连接时读取其值；缺失或空白记为 `missing bearer token`；令牌不进入配置状态、诊断或日志 |
| 调用取消 | 取消与超时优先于服务端回信（`biased` 选择），先到者决定结果 |

### 4.4 工具目录同步与命名规则

**命名**（前缀长度以字节计）：

- 服务名 ≤ 36 字节：`mcp__<服务>__`；超过 36 字节：`mcp____<摘要>__`，摘要取 SHA-256 十六进制串的前 16 个字符（64 位）。
- 远端工具名在满足「整名 ≤ 64 字节、不以 `vmap_` 开头、不是 `vela_read_resource` / `vela_list_resources` / `vela_get_prompt`、且只含 ASCII 字母数字与 `_`/`-`」时直接拼接；否则改用 `<前缀>vmap_<摘要>`。
- 本地注册保留远端原名用于实际调用；显示名被改写为别名时，描述前缀补 `[<远端名，截断 128 字符>]`，原始描述截断 1024 字符；远端名为空则跳过该工具。

**同步**：

1. 刷新取得完整目录后，先按服务独立的写锁构建路由表；若新旧目录相同则不发布，避免打断未变工具的在途调用。
2. 有变化才发 `ToolDelta`：`removed` 为新旧不一致或缺失的名称，`added` 为新增或变更项；`Tool` 侧按所有者整体校验，任一条目所有者不符即以 `tool owner mismatch` 整体拒绝，注册表保持原样。
3. 注册确认后才整体替换路由表，因此路由表永不指向注册表中不存在的工具；被替换或摘除的工具，其在途调用立即以「已注销」错误收口。
4. 失败语义：同一服务内两个远端名映射到同一显示名 → 整次刷新失败（`duplicate tool`）；声明的 `outputSchema` 无法编译 → 整次刷新失败（`invalid outputSchema`）；注册被拒 → 保留上次有效目录并记 `tool registration`；注册回执超时（3 s）→ 视为结果不可确认，直接重连。
5. 断线、停用、配置变更与停机统一收敛为「摘除连接 + 按所有者注销」，注销预算 2 s。

### 4.5 调用与结果转换

- **路由**：按本地名称前缀定位服务连接（读锁在等待前释放），未命中回 `MCP server unavailable`；命中连接但名称不在路由表回 `MCP tool unavailable`；参数非对象回 `MCP arguments must be an object`。
- **超时与取消**：按调用携带的 `timeout_ms` 与 `CancellationToken` 竞争，分别映射 `MCP call timed out`（`ToolTimedOut`）与 `MCP call cancelled`（`ToolCancelled`）；仅客户端侧取消，不向服务端补发取消通知。
- **结构化输出校验**：服务声明 `outputSchema` 时，非错误回信必须携带符合声明的 `structuredContent`，否则整次调用按 `MCP structuredContent missing or inconsistent with outputSchema` 失败；服务自己声明 `isError: true` 时跳过校验并原样透传其消息。
- **结果归一**：
  - 只保留文本分段，非文本分段整体折叠为 `[non-text MCP content omitted]`；
  - `structuredContent` 序列化后 ≤ 32 KiB 时放入工具结果元数据，并在文本中不存在时追加一份；
  - 合并文本超过 32 KiB 时按 UTF-8 边界截断并追加 `[truncated]`；
  - 服务声明错误 → `ToolExecFailed`；传输/协议失败 → `MCP request failed`。

### 4.6 内容浏览（资源与提示）

**能力与授权双闸**：浏览前既要求服务声明对应能力，也要求 Profile 允许相应前缀标识——资源需 `<前缀>vela_list_resources` 与 `<前缀>vela_read_resource` 同时允许，提示需 `<前缀>vela_get_prompt` 允许。

**资源工具**：仅当服务声明 `resources` 时注册两个虚拟工具（`List` / `Read` 两个目标），参数 Schema 固定；`Read` 缺少 `uri` 回 `missing resource URI`，非文本资源标记 `[binary resource omitted]`，文本超过 32 KiB 截断。

**列举**：`JoinSet` 并发查询各服务，单服务预算 8 s；单个服务失败或超时只进入 `failed` 列表，不影响其它服务；整体任务异常回 `MCP listing failed`；结果按 `(服务, key)` 排序。资源与提示各最多 32 页。

**模板展开**：

1. 取完整模板目录（32 页上限），按名称精确匹配，缺失回 `unknown prompt`；
2. 按服务声明的参数规格校验：必填项缺失或空白、出现未声明参数，均回 `missing required or unexpected prompt argument`；
3. 仅接受文本消息，非文本回 `only text prompts are supported`；
4. 角色渲染为 `User` / `Assistant`，消息以空行连接，除 `\n`、`\t` 外的控制字符被剔除；
5. 展开结果为空或超过 32 KiB 分别回 `empty prompt` / `expanded prompt exceeds 32 KiB`；
6. 成功时返回 `draft`，前端只把它插入输入框，从不自动发送。

### 4.7 与 Policy / Context / Orchestrator 的边界

| 层 | 行为 |
|---|---|
| `Policy` 风险识别 | 未注册工具的 `mcp__` 前缀一律按 `Mutating` 兜底，避免绕过未知工具豁免 |
| `Policy` 裁决 | 每个 `mcp__*` 调用都进入人工审批（`external MCP tool requires approval`），与运行模式无关 |
| `Policy` 静态规则 | `mcp:<服务>` 编译为对应前缀匹配，可与工具级 `deny` 叠加 |
| `Context` | 子会话工具列表剔除一切 `Mutating` 工具，因此 MCP 工具不会出现在子会话提示词中 |
| `Orchestrator` | 子 Run 内若仍出现 `mcp__*` 调用，直接以 `MCP tools are unavailable in read-only sub-sessions` 拒绝 |

---

## 5. 错误归属与观测指标

### 5.1 错误归属

| 场景 | 错误归属 | 处理方式 |
|---|---|---|
| 工具不存在、服务不可用、资源操作非法 | Tier 1 `ToolNotFound` | 封装进 `ToolResult` 交回模型 |
| 参数非对象、缺少资源 URI | Tier 1 `InvalidToolArgs` | 同上 |
| 服务返回 `isError`、传输失败、结构化输出不合规 | Tier 1 `ToolExecFailed` | 同上，消息保留服务原文或明确的校验原因 |
| 调用超时 / 调用被取消 | Tier 1 `ToolTimedOut` / `ToolCancelled` | 同上 |
| 目录注册被拒（重名、Schema 非法、所有者不符） | 注册错误（`DuplicateTool` / `InvalidSchema` / 所有者不匹配） | 保留上次有效目录，记录失败阶段并按退避重试 |
| 注册回执丢失 | 视为不可确认 | 断开重连，重建注册表 |
| 浏览请求超时或服务端列举失败 | `McpBrowse` 的结构化原因字符串 | 前端展示为告警，不影响对话 |
| 模块/运行时不可用 | `BusError::MailboxClosed { target: "plugin.mcp" }` | 调用方按总线错误处理 |

### 5.2 失败阶段与诊断

失败阶段以静态字符串记录在 `Status.failure` 中，覆盖：`missing bearer token`、`HTTP client`、`spawn`、`protocol negotiation`、`subscriptions/listen`、`startup timeout`、`tools/list timeout`、`tools/list`、`invalid outputSchema`、`duplicate tool`、`tool registration`、`tool registration unconfirmed`、`subscription closed`、`disconnected`。

诊断快照**只**包含状态、失败阶段、连续失败次数与下次重试时间；启动参数、环境变量、URL 与令牌一律不出现。刷新被拒时状态可为 `Online` 且同时带失败阶段，用于区分“服务仍在线但目录未更新”。

### 5.3 运行时观测指标

- **指标与健康度查询**：`McpMetrics` / `McpMetricsSnapshot` 统计 `browse_requests`、`invoke_requests`、`invoke_errors` 与 `config_reloads`；服务健康度通过 `mcp_servers()`（服务名 → 状态）与 `mcp_diagnostics()`（完整 `Status`）查询，前端 `/mcp doctor` 渲染为「失败阶段 ×次数 · 剩余秒数」。
- **工具侧指标**：注册与调用计数、超时与取消次数由 `Tool` 模块统一统计。
- **前端视图**：`VelaCore::extension_catalog` 只列出名称以 `mcp__` 开头的工具 Schema，并附带各服务当前状态。

---

## 6. 配置与校验约束

```text
McpServerConfig
├── url: Option<String>                 // 配置即走 Streamable HTTP；与 stdio 字段互斥
├── bearer_token_env: Option<String>    // 环境变量名（非令牌本身），仅 HTTP
├── command: String                     // stdio 可执行文件
├── args: Vec<String>
├── env: BTreeMap<String, String>       // 叠加在固定白名单之上
├── timeout_ms: Option<u64>             // 单次调用默认超时，须在 1..=max_tool_timeout_ms
└── enabled: bool                       // 缺省 true
```

校验规则：

- **服务名**：非空、≤ 56 字节、不得包含 `__`、不得以 `_` 结尾、只允许 ASCII 字母数字与 `_`/`-`（保证不会吞掉工具名的分隔符）。
- **HTTP 形态**：必须是合法 URL 且 scheme 为 `https`（仅 `localhost` 或回环地址允许 `http`），必须有主机、不得含用户名/密码/片段，且不得同时声明 `command`/`args`/`env`；`bearer_token_env` 须匹配 `[A-Za-z0-9_]+`。
- **stdio 形态**：`command` 去空白后非空，且不得声明 `bearer_token_env`。
- **超时**：`timeout_ms` 存在时必须落在 `1..=max_tool_timeout_ms` 内（默认上限 2 h）。
- **层级限制**：MCP 服务声明只允许来自用户配置，项目级配置直接拒绝（`MCP commands require user configuration`）。
- **合并语义**：`url`/`bearer_token_env` 整体覆盖（缺失即清空），`command`/`args`/`timeout_ms`/`enabled` 仅在给出时覆盖，`env` 按键合并。

---

## 7. 测试与验证

| 用例 | 覆盖范围 |
|---|---|
| `cargo test -p vela-core --test mcp_stdio` | 自带 stdio 模拟服务与回环 HTTP 夹具：工具发现、远端错误与非法参数、超时与取消后的进程号不变（证明连接复用）、别名与 `outputSchema` 校验、刷新被拒时保留旧目录并自愈、资源与提示浏览、手动重试、配置重载（含手动停用保留、非法配置回滚）、512 工具的大目录反复增删并并发调用另一服务、现代协议 HTTP 协商与非法 URL 拒绝 |
| `cargo test -p vela-core --test mcp_stdio -- --everything` | 官方 `@modelcontextprotocol/server-everything`：核心工具集合与无别名、结构化输出、非文本内容标记、长任务取消与超时后连接复用、环境变量白名单、资源与提示渲染、通知容忍、客户端未实现的反向请求快速失败 |
| `cargo test -p vela-core --test mcp_stdio -- --interop` | 由脚本驱动的跨 SDK 联调：stdio 文件服务 + 带 Bearer 的 HTTP Python 服务，逐轮并发读文件、调用工具与重载配置，每 100 轮停用/重载/启用一次文件服务 |

跨 SDK 与参考服务联调都需要额外依赖（Python `mcp` 包、Node 提供的文件系统服务、首次运行的网络访问），常规 Cargo 测试不依赖这些外部条件。
