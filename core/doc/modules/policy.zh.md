[English](policy.md) | **中文**

# Policy 模块详细设计

> 本文档是 [整体架构设计](../architecture.zh.md) 与 [公共消息契约与领域协议](../foundation/protocol.zh.md) 的配套模块详设，定义 Vela 权限校验与人工审批门控模块（`Policy`）的职责边界、四层裁决漏斗、批量排队审批流、跨模式的 `shell` 风险分析、作用域收敛及热重载机制。

`AuthorizeFilesystem` 逐项检查 Profile 和声明目标，拒绝优先，只允许单次确认。许可携带目标身份、动态路径检查和撤销信号。

续读按原目标重新授权。shell 续读按原始命令复核风险，确认仅针对读取已捕获的输出。

底层操作统一向 `Tool` 注册元数据，风险等级以协议/注册表为唯一真源。`files` 与 `edit` 按各自工具名与固定风险等级逐路径校验 StaticRules 与工作目录边界，其中 `edit` 以 Mutating 风险聚合单次审批。版本标记不授予执行权限。

---

## 1. 模块定位与设计原则

`Policy` 是 Vela 内核中负责**工具执行前权限裁决与人工审批挂起**的门控模块。它作为对等业务模块挂载于 `Bus` 之上，充当阻止模型误操作（越界读写、危险命令、未经确认的副作用）的**护栏（Guardrail）**。

### 职责边界

- **负责**：
  1. **批量前置裁决**：接收 `Orchestrator` 发来的整批 `tool_calls`，依据静态规则、会话临时授权与运行模式给出每项的 `Allow` / `Deny` 最终结论。
  2. **人工审批挂起、流转与查询**：对需要确认的操作发布 `ApprovalRequired` 事件，按批内顺序逐个等待前端 `ApprovalSubmit`，并提供轻量 `PolicyListPending` 接口供重连拉取待审批项，全程不阻塞主循环。
  3. **智能 `shell` 安全识别**：三种模式共享同一套命令分段、参数分类与路径检查，按操作等级决定是否请求审批。
  4. **会话临时授权管理**：以 `root_session_id` 为键维护 `AllowForSession` 授权缓存，使子 Agent 自然继承父会话临时授权。
  5. **规则与元数据同步**：启动时加载静态规则与工具风险表；运行期按需异步刷新 `ToolList`，并响应 `ConfigUpdated` 实时热更新静态规则。
- **不负责**：
  - 不提供 OS 级沙箱、容器或进程权限降级隔离（属于执行环境层能力）；
  - 不校验 JSON Schema 语法或实际执行工具（归 `Tool`）；
  - 不持久化配置源文件（归 `Config`）或对话历史（归 `Session`）。

### 核心设计准则

1. **护栏而非猜想，不确定即确认**：对无法明确归入安全画像的命令或越界路径绝不猜测放行，一律走 `AskUser` 交由人工把关。
2. **主循环绝对非阻塞**：等待 `ApprovalSubmit`、等待 `ToolList` 刷新或拉取 `ConfigGetPolicyRules` 时，主循环仅登记异步状态并立即返回，确保优先通道的 `RunCancelNotice` 与 `ShutdownSignal` 毫秒级响应。
3. **默认行为直观可预测**：裁决顺序严格遵循四层漏斗，`PolicyMode` 与 `ToolRiskLevel` 的默认行为清晰透明，拒绝操作统一转为 Tier 1 `PolicyDenied` 交回模型自纠。
4. **纯确定性零延迟判断**：所有裁决均基于纯内存规则与轻量词法/结构分析完成，不依赖大模型二次语义复核。

---

## 2. 内部架构与非阻塞模型

遵循 [bus.zh.md](../foundation/bus.zh.md) 规范，`Policy` 独占一个 OS 线程与双通道邮箱，配合后台单线程 `PolicyWorker`（`vela-policy-worker`）卸载批量策略评估与会话作用域校验，主循环以非阻塞状态机驱动：

```mermaid
flowchart LR
    Bus["Bus 双通道邮箱"] -->|"优先通道: RunCancelNotice / ShutdownSignal / Worker 回调"| Loop["Policy 主循环线程 (非阻塞状态机)"]
    Bus -->|"普通通道: PolicyCheck / AuthorizeFilesystem / ApprovalSubmit / ConfigUpdated"| Loop

    Loop -->|"1. 查静态规则与安全画像"| Static["StaticRules (Arc 共享快照 + 热重载)"]
    Loop -->|"2. 查会话授权缓存 (key: root_session_id)"| Grants["SessionGrantCache"]
    Loop -->|"3. 查工具风险等级缓存"| RiskCache["ToolRiskCache (tool_name -> ToolRiskLevel)"]
    Loop <-->|"批量评估 (BatchEvaluated) / 作用域校验 (ScopeValidated)"| Worker["PolicyWorker (vela-policy-worker)"]

    Loop -->|"缓存未命中时登记并异步查询"| MetaWait["PendingMetadata (等待 ToolList 回信)"]
    MetaWait -->|"发 ToolList"| BusOut["BusHandle"]

    Loop -->|"需人工确认时逐项登记"| AppWait["PendingApprovals (BatchQueue + ReplyHandle)"]
    AppWait -->|"逐个广播 ApprovalRequired"| BusOut
    AppWait -->|"收齐整批结论后回信 Orchestrator"| BusOut
```

各内部组件职责：

| 组件 | 定位与职责 | 并发与线程边界 |
|---|---|---|
| **主循环线程** | 消费优先/普通通道消息；推进元数据等待与批量审批状态机；接收 `PolicyWorker` 回调 | 独占 `Bus` 邮箱消费端，严禁阻塞 |
| **`PolicyWorker`** | 独立后台工作线程，执行耗时批量策略评估（`BatchEvaluated`）与 `AllowForSession` 作用域校验（`ScopeValidated`） | 串行处理任务队列，完成后通过优先通道回调主循环 |
| **`StaticRules`** | 保存静态 `Deny` / `Allow` 规则、内置高危保护与智能命令画像；支持热重载立即替换 | 通过 `Arc` 与 `PolicyWorker` 只读共享 |
| **`SessionGrantCache`** | 按 `root_session_id` 存储已批准的 `ApprovalScope` 列表（带单会话条目上限淘汰） | 主循环线程独占读写 |
| **`ToolRiskCache`** | 缓存已注册工具的 `ToolRiskLevel`；启动期拉取，遇未知工具时异步发 `ToolList` 刷新 | 通过 `Arc` 快照供 `PolicyWorker` 读取 |
| **`PendingMetadata`** | 暂存因缺少工具风险元数据而等待 `ToolList` 回信的 `PolicyCheck` 上下文 | 主循环线程独占维护 |
| **`PendingApprovals`** | 管理正在等待人工确认的批次队列、当前在途 `ApprovalId` 及对应的 `ReplyHandle` | 主循环线程独占维护 |

---

## 3. 消息契约（Command 与 Event）

按照 [protocol.zh.md](../foundation/protocol.zh.md) 的能力微契约原则，本节定义 `Policy` 处理的入站 `Command`、向其他能力发起的协同查询，以及广播的出站 `Event`。

### 3.1 入站 Command

#### `PolicyCheck`（整批工具调用策略检查）

由 `Orchestrator` 在模型返回 `tool_calls` 后按单步整批发起，携带当前运行的 `policy_mode` 与工作区根路径。

```text
PolicyCheck (Command)
├── policy_mode: PolicyMode              // 发起检查时的运行权限模式
├── expected_config_revision: u64        // 来源 ConfigState 版本号，供本地规则落后时主动对账刷新
├── working_directory: PathBuf              // 当前会话关联的工作区规范化根路径
├── tool_calls: Vec<ToolCall>            // 本 Step 模型请求的有序工具调用列表
└── cancellation: CancellationToken      // 绑定对应 Run 的取消令牌
```

**回信（`Result<PolicyCheckReply, SystemError>`）**：

```text
ToolCallVerdict
├── Allow { matched_rule: Option<String> }
└── Deny  { reason: String }             // 由 Orchestrator 转为 Tier 1 PolicyDenied

PolicyCheckReply
└── verdicts: Vec<ToolCallVerdict>       // 长度与顺序严格与入参 tool_calls 一一对应
```

> 说明：`AskUser` 是 `Policy` 内部的挂起中间态，在获得用户确认并收敛出 `Allow` 或 `Deny` 后，才向 `Orchestrator` 返回最终 `PolicyCheckReply`。

#### `AuthorizeFilesystem` 与 `PolicyUpdateModes`

- **`AuthorizeFilesystem`**：接收 `Orchestrator` 转发的文件系统计划（`files` / `edit`），逐项或整批执行路径与写权限裁决，挂起审批并在收口后回信；配合 `FilesystemCancelled` 控制信号清理被取消的在途授权。
- **`PolicyUpdateModes`**：更新进行中的检查模式。等待审批的整批调用用新模式重新评估，已提交的人工决定与静态拒绝规则继续生效。

#### `ApprovalSubmit`（提交人工审批决策）

由 `Gateway` 接收前端 `approval.submit` 后投递至 `Policy`，与先前广播的 `ApprovalRequired` 通过 `approval_id` 配对。

```text
ApprovalSubmit (Command)
├── approval_id: ApprovalId
└── decision: ApprovalDecision           // AllowOnce | AllowForSession { scope } | Deny { reason }
```

**回信（`Result<ApprovalSubmitAck, ApprovalSubmitError>`）**：
- 若命中有效挂起项且 `scope` 校验合法（如未试图对 `shell` 授予整工具权限）：推进该批次状态机并返回确认回信。
- 若 `approval_id` 不存在/已过期（例如该 Run 已被取消）或 `scope` 非法：返回结构化错误提示（不影响主流程）。

#### `PolicyListPending`（查询挂起中的人工审批）

由 `Gateway` 在客户端断线重连或打开会话（`session.get`）时发送，返回当前正在等待用户确认的审批列表。

```text
PolicyListPending (Command)
└── root_session_id: SessionId           // 根会话 ID（含子会话派生出的待审批项）
```

**回信（`Result<Vec<PendingApprovalItem>, SystemError>`）**：返回当前挂起条目的完整渲染字段（`approval_id`、`session_id`、`run_id`、`tool_call_id`、`tool_name`、`risk_level`、`reason`、`args_summary`、`suggested_scopes`），无挂起项时返回空列表。

#### 控制面消息响应

- **`RunCancelNotice` / `FilesystemCancelled` / `ShutdownSignal`（优先通道）**：主循环优先出队，立刻清理该 `run_id`（或全部活跃任务）在 `PendingMetadata` 与 `PendingApprovals` 中挂起的批次与待审条目，按取消契约安全收口并释放资源。

---

### 3.2 对外联动请求与事件订阅

| 交互方向 | 消息名称 | 目标 / 来源模块 | 用途与触发时机 |
|---|---|---|---|
| **发起 Command** | `ToolList` | `Tool` | 模块启动时拉取初始化 `ToolRiskCache`；遇未缓存工具名时异步刷新 |
| **发起 Command** | `ConfigGetPolicyRules` | `Config` | 收到含 `ConfigSection::Policy` 的 `ConfigUpdated` 后异步拉取最新静态规则 |
| **订阅 Event** | `ConfigUpdated` | `Config` | 监听策略配置变更，触发无阻塞规则热更新 |

---

### 3.3 出站 Event

通过 `Bus` 非阻塞广播，由 `Gateway` 依据信封中的 `root_session_id` 路由推往订阅了根会话的前端连接：

| 事件名称 | 核心字段 | 触发时机与语义 |
|---|---|---|
| **`ApprovalRequired`** | `approval_id: ApprovalId`, `tool_call_id: ToolCallId`, `tool_name: String`, `risk_level: ToolRiskLevel`, `reason: String`, `args_summary: String`, `suggested_scopes: Vec<ApprovalScope>` | 当某一项工具调用裁决为需要人工确认时广播，前端据此弹出确认界面；同批多个待审项按序逐一广播 |
| **`ApprovalWithdrawn`** | `approval_id: ApprovalId` | 当等待中的审批因 `PolicyUpdateModes` 重算、取消或超时被撤回时广播，通知前端关闭对应审批卡片 |

---

## 4. 核心机制详设

### 4.1 前置分流与四层裁决漏斗

收到 `PolicyCheck` 后，先对整批中的特殊项做前置分流，再对其余有效调用依次经过四层裁决漏斗：

1. **前置分流（免去无效弹窗）**：
   - **畸形参数旁路**：若 `tool_call.arguments` 为 `ToolArguments::Malformed`，直接判定 `Allow` 透传给 `Tool`——由 [tool.zh.md](./tool.zh.md#L160) 入口校验拦截并返回 `InvalidToolArgs` 交回模型自纠，避免让用户审批一段残缺 JSON。
   - **未注册工具旁路**：若工具名不在 `ToolRiskCache` 中，先挂起本批并异步发送 `ToolList` 刷新缓存；若刷新后依然不存在，同样直接判定 `Allow` 透传给 `Tool` 返回 `ToolNotFound`，避免模型幻觉出假工具名时触发无意义弹窗。
   - `mcp__` 前缀的外部工具不走未注册工具旁路。若刷新后仍未找到，只有显式静态授权可以免去本次确认。

2. **四层裁决顺序**

   1. 检查静态拒绝和受保护路径，分析本次操作的等级。命中禁止规则立即拒绝。
   2. 匹配静态放行规则。重大风险操作保留单次确认。
   3. 按当前模式的自动执行上限判断。已满足条件的调用无需读取临时授权。
   4. 对尚需审批的调用，检查根会话内与当前操作匹配的授权。没有匹配项时提交审批队列。

#### 默认审批矩阵

`ToolRiskLevel` 继续表示注册工具的声明等级。内部 `Level` 表示具体调用的操作等级，`Risk` 同时提供原因。默认模式为 `WorkspaceAuto`。

| 操作等级 | 示例 | Interactive | WorkspaceAuto | FullAuto |
|---|---|---|---|---|
| L0 SafeRead | 工作区内读取、Git 查询、只读管道、已知文档站点的简单查询 | 自动 | 自动 | 自动 |
| L1 Workspace | 编辑、少量普通文件删除、本地提交 | 审批 | 自动 | 自动 |
| L2 Development | 构建、测试、项目程序、依赖下载、普通 HTTP 下载 | 审批 | 自动 | 自动 |
| L3 Elevated | 普通越界读写、丢弃修改、远程推送、动态脚本、全局工具安装 | 审批 | 审批 | 自动 |
| L4 Critical | 强制推送、发布、系统包管理、删除整个工作区 | 单次审批 | 单次审批 | 单次审批 |
| L5 Forbidden | 命中静态拒绝、受保护路径、内置灾难性命令 | 拒绝 | 拒绝 | 拒绝 |

已注册 MCP 工具使用本地工具清单中的声明。只读工具按 L0 处理，变更工具按 L3 处理，破坏性工具按 L4 处理。当前 MCP 模块统一注册为 `Mutating`，无法仅靠工具名称区分生产发布、普通写入和只读查询。配置中的 `mcp:` 和 `tool:` 可以明确授权或拒绝。

---

### 4.2 批处理逐个排队审批与同批联动

当单步 `PolicyCheck` 经四层漏斗初筛后，若**没有任何 `AskUser` 项**，主循环立即回信 `Orchestrator`；若存在 1 个或多个 `AskUser` 项，按以下状态机逐个排队推进：

```mermaid
stateDiagram-v2
    [*] --> Evaluating: 收到 PolicyCheck
    Evaluating --> WaitMetadata: 存在未缓存工具 -> 异步发 ToolList
    WaitMetadata --> Evaluating: 收到 ToolList 回信并刷新缓存
    Evaluating --> ReplyReady: 无 AskUser 项
    Evaluating --> WaitApproval: 取出第 1 个 AskUser 项并广播 ApprovalRequired
    WaitApproval --> ReEvaluateBatch: 收到 ApprovalSubmit
    ReEvaluateBatch --> WaitApproval: 队列仍有 AskUser 项 -> 广播下一项
    ReEvaluateBatch --> ReplyReady: 队列已清空
    WaitMetadata --> Cancelled: 优先通道 RunCancelNotice
    WaitApproval --> Cancelled: 优先通道 RunCancelNotice
    ReplyReady --> [*]: 回信 PolicyCheckReply
    Cancelled --> [*]: 清理挂起状态
```

批内处理三条核心行为约定：
1. **逐个排队弹窗**：同批多个待确认项不同时轰炸前端，每次只发出 1 个 `ApprovalRequired`，收到对应的 `ApprovalSubmit` 后再推进下一项。
2. **授权同批即时复用**：若用户对当前项选择了 `AllowForSession { scope }`，写入 `root_session_id` 缓存后，**立即用新授权重算本批队列中尚未弹出确认的剩余项**——命中的项直接转为 `Allow`，无需让用户重复确认同类操作。
3. **单项拒绝不连坐、人工审批无限等待**：若某一项被用户 `Deny`，仅将该项标记为 `Deny`，继续审完本批剩余项；等待用户人工确认**不设超时限制**（持续挂起直至用户提交或收到 `RunCancelNotice` / `ShutdownSignal`）。

---

### 4.3 Shell 命令分析

- `shell_lexer.rs` 提取命令段、重定向和动态语法。`shell_profiles.rs` 根据命令及参数分类。`shell.rs` 跟踪工作目录、检查路径并取各段的最高风险。任一段命中禁止规则时整条命令拒绝。
- `git status && git diff --stat` 为 L0，重定向写入项目文件至少为 L1。`git fetch` 为 L2，普通推送为 L3，强制推送为 L4。含命令替换、无法确定作用范围的脚本至少为 L3。
- 文件工具与命令路径都展开已有符号链接并规范化路径。工作区外的只读例外包括特定系统头文件、工具链源码、依赖缓存和当前进程的 Shell 输出文件。写入不享受只读例外。
- `files` 和 `edit` 要求声明路径与规范化后的路径一致。大小写或链接等导致两者不一致时，返回 `access_denied` 和 `noncanonical_path`，提示按 `list` 所示的大小写使用直接路径。其他路径策略拒绝标为 `path_policy`。两类提示均只给出操作索引、类别和建议，不回显路径或规则。
- 清理构建目录时检查项目文件及产物标记。例如 `target` 需要同级 `Cargo.toml` 和目录内的缓存标记或 Rust 编译器信息。单靠目录名无法获得清理权限。
- `WorkspaceAuto` 假设用户信任项目、构建脚本和本地程序。静态分析只覆盖命令文本和检查时可见的路径。Shell 以宿主用户身份运行，程序内部的网络和文件操作没有运行时隔离。

---

### 4.4 `ApprovalScope` 收敛与防绕过约束

为兼顾易用性与安全护栏，`ApprovalScope` 收敛为以下 **3 种精确范围**：

```text
ApprovalScope
├── Tool { tool_name: String }                        // 授权整工具（严禁用于 Destructive / shell）
├── PathPrefix { tool_name: String, root_path: PathBuf } // 授权文件类工具操作指定规范化目录子树
└── CommandPrefix { tokens: Vec<String> }             // 授权 shell 执行特定词法前缀的简单命令
```

防绕过与建议策略规则：

1. **禁止 `shell` 整工具授权**：凡 `ToolRiskLevel::Destructive`（含 `shell`）的工具，**绝不生成也不接受 `ApprovalScope::Tool`**。
2. **路径前缀防穿越**：生成与校验 `PathPrefix` 时统一规范化为真实绝对路径（`canonicalize`），并确保不得覆盖系统敏感黑名单路径。
3. **命令前缀的词法匹配与安全门禁**：
   - 采用**分词后完整 Token 前缀匹配**（`cmd_tokens.starts_with(&prefix.tokens)`），杜绝 `"ls"` 误放行 `"lsof"` 等字符串前缀漏洞。
   - **拒绝生成或匹配 `CommandPrefix` 的情况**（仅允许 `AllowOnce`）：
     - 含复合连接符/重定向/命令替换的命令（含 `;`、`&&`、`||`、`|`、`>`、`$(`、`` ` `` 等，豁免 `2>&1` 与 `>/dev/null`）；
     - 解释器与包装命令：`sh`、`dash`、`bash`、`zsh`、`fish`、`python`/`python3`、`node`、`ruby`、`perl`、`eval`、`env`、`xargs`、`sudo`、`su`、`doas`、`exec`；
     - 高危动词：`rm`、`rmdir`、`mv`、`chmod`、`chown`、`dd`、`mkfs`、`kill`、`pkill`、`curl`、`wget`。
   - **多子命令工具最小粒度建议**：生成 `suggested_scopes` 时，针对 `cargo`、`git`、`npm`、`pnpm`、`yarn`、`docker`、`kubectl` 等工具，至少提取前 **2 个词**（如 `["cargo", "test"]`）。`npm run` 还需指定脚本名。普通推送仅为明确给出远程名和分支的简单调用提供授权（如 `git push origin feature`）。

---

### 4.5 会话授权继承、工具缓存与热重载

提交的授权范围必须是当前审批提供的选项，并匹配本次调用。批内复用和后续命中都要求模式、规范化工作区、工作目录与操作风险一致。高影响操作、丢弃修改和动态脚本不提供会话授权。工作区外的文件授权仅限路径范围。

1. **子 Agent 授权继承（`root_session_id`）**：
   - `SessionGrantCache` 统一使用信封 `TraceContext` 中的 `root_session_id`（若为空则退回 `session_id`）作为索引键。
   - `SubAgent` 委托调用自身无需经过 `PolicyCheck`；当主会话批准了某项 `AllowForSession` 后，由该主会话派生的所有并行单层子会话在执行普通工具时自动继承同一套临时授权，避免子 Agent 重复打断用户；单根会话设置条目上限（如 `256` 条，超出按 LRU 淘汰）。
2. **工具元数据懒刷新**：
   - 模块启动时先向 `Tool` 发送一次 `ToolList` 构建初始 `ToolRiskCache`。
   - 运行期若有 Mode B 插件（如 MCP 工具）新挂载，`Policy` 首次遇到该未缓存工具名时，暂存当前 `PolicyCheck` 至 `PendingMetadata` 并异步拉取 `ToolList` 刷新缓存后继续裁决。
3. **配置热重载即时生效与版本对账**：
   - 启动装配阶段由 `Config` 注入初始 `PolicyStaticConfig`（含初始 `revision`）。
   - 运行期收到含 `ConfigSection::Policy` 的 `ConfigUpdated` 事件后，异步向 `Config` 发送 `ConfigGetPolicyRules` 拉取最新静态规则表并原子替换；此外，收到 `PolicyCheck` 时若发现 `expected_config_revision > local_revision`（即使先前事件被丢弃），也会主动先拉取最新规则再裁决。新规则**立即对后续所有新到达的 `PolicyCheck` 生效**（正在挂起等待用户点击的旧审批保持稳定不被强行打断，运行中显式切换模式会重新评估待审批项）。

---

## 5. 错误归属与观测指标

### 5.1 错误归属

| 场景 | 错误归属 | 处理方式 |
|---|---|---|
| 命中 `Static Deny` 或用户在审批环节点击 `Deny` | Tier 1 `ModelFacingError::PolicyDenied` | 自动拒绝统一返回 `access_denied` 提示，避免将受保护路径或规则文本转入模型历史。人工拒绝保留用户反馈 |
| 畸形参数或未注册的假工具名 | 交由 `Tool` 判为 Tier 1 错误 | `Policy` 直接放行透传，`Tool` 入口分别返回 `InvalidToolArgs` / `ToolNotFound` |
| `ApprovalSubmit` 传入无效/已过期 `approval_id` 或非法 `scope` | 局部管理操作错误 | 返回明确的拒绝原因给 `Gateway`，不影响运行中的健康审批 |
| `ToolList` / `ConfigGetPolicyRules` 遭遇 `BusError` 等基础设施故障 | Tier 2 `SystemError` | 返回给 `Orchestrator` 终止当前 `Run` 并安全收口 |

### 5.2 运行时观测指标

- **裁决统计**。按模式和操作等级统计待审批项。`asked_user` 统计初筛项，`prompts_sent` 统计实际发布的审批事件。同批授权复用可减少后者。调试日志记录工具名、模式、等级、原因和裁决，不记录命令参数。
- **审批与延迟**：当前 `PendingApprovals` / `PendingMetadata` 挂起数量、人工审批平均等待时长、因 `RunCancel` 撤销的挂起审批数量、规则热重载更新次数。
