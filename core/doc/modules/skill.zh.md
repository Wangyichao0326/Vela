[English](skill.md) | **中文**

# Skill 模块详细设计

Skill 激活仍要求 `read_skill_page` 权限。每页由 Policy 预检，再通过私有 `ReadSkillPage` 读取已发现的 `SKILL.md`。工作区外技能也须经过审批策略。

> 本文档是 [整体架构设计](../architecture.zh.md) 与 [公共消息契约与领域协议](../foundation/protocol.zh.md) 的配套模块详设，定义 Vela 技能索引与激活模块（`Skill`，crate `vela-skill`）的职责边界、扫描与索引模型、单轮激活状态机、权限与信任规则、预算约束及错误归属。

---

## 1. 模块定位与设计原则

`Skill` 是 Vela 内核中负责 **Agent Skills 元数据索引与单轮激活** 的独立 Bus 扩展模块（`ModuleId = "skill"`）。它对上为 `Orchestrator` 提供 `PrepareSkills` 单轮准备入口、为前端提供索引与开关查询，对下复用 `Policy` 的审批与 `Tool` 的 `ReadSkillPage` 完成正文读取——自身既不裁决权限，也不打开技能文件读取正文。

### 职责边界

- **负责**：
  1. **索引**：启动时扫描用户目录、附加目录与项目目录，只解析有界 YAML 文件头，产出不可变的 `SkillCatalog`（名称、描述、绝对路径、可选元数据与本地诊断）。
  2. **索引服务**：响应 `SkillList` / `SkillControl` / `SkillReload`，维护进程内的启停与项目信任设置，并在专用扫描线程完成重扫与原子替换。
  3. **单轮准备**：把用户显式提及（`$名称`）与模型 `activate_skill` 请求解析为本轮 `RunSkills`（可见目录 + 已激活正文 + 累计字节数）。
  4. **受控正文读取**：按页发起 `PolicyCheck` → `ReadSkillPage`，逐页还原正文并重新校验文件头，累计受 128 KiB 预算约束。
  5. **本地诊断**：把无效条目、被同名遮蔽条目、越界根等问题保留为 `SkillDiagnostic`，绝不发送给模型。
- **不负责**：
  - 不做权限裁决与人工审批（归 `Policy`；`Skill` 只发起 `PolicyCheck`）；
  - 不实现文件读取（归 `Tool` 的 `ReadSkillPage`），不在两次请求之间持有文件句柄；
  - 不持久化任何技能状态：`RunSkills` 只存在于本轮 `WorkingState`，不写入 `Session`；
  - 不决定目录是否注入提示词、如何分页披露（归 `Context`），也不决定模型能否看到 `activate_skill` / `discover_skills`；
  - 不执行技能声明的脚本或预加载资源（仍走常规工具与 `Policy` 流程）。

### 核心设计准则

1. **元数据有界、正文逐页授权**。索引阶段只读取每个 `SKILL.md` 的前 16 KiB 头部，激活时每页重新裁决读取权限。
2. **索引快照不可变**：`SkillCatalog` 由 `ArcSwap` 持有，重扫成功才整体替换，读者始终看到自洽快照，扫盘期间的 IO 不阻塞任何读者。
3. **单轮生效、绝不落库**：`RunSkills` 是临时上下文，正文只在当轮以用户级补充消息参与组装，不进入原始消息，也不进入内部摘要请求。
4. **串行、可取消的分页激活**：同一轮内多个技能按提及顺序逐个激活，每次只读一页；挂起中的激活登记在本地 `pending` 表按 `MessageId` 关联回信，等待期间主循环不被阻塞。
5. **只收紧不放宽**：可用范围取 Profile `ToolFilter` 中 `read_skill_page`、`skill:<名称>`、`activate_skill`、`discover_skills` 的交集；技能自身声明的元数据（如 `allowed-tools`）永远不作为授权依据。

---

## 2. 内部架构与非阻塞模型

遵循 [bus.zh.md](../foundation/bus.zh.md) 规范，`Skill` 独占一个 OS 线程与双通道邮箱，重扫交给一条专用扫描线程，主循环只做查表、状态推进与非阻塞派发：

```mermaid
flowchart LR
    Bus["Bus 双通道邮箱"] -->|"普通通道: PrepareSkills / SkillList / SkillControl / SkillReload / SkillUpdateModes"| Loop["Skill 主循环线程 (无阻塞)"]

    Loop -->|"读取当前快照"| Catalog["SkillCatalog (ArcSwap, 不可变快照)"]
    Loop -->|"登记挂起激活"| Pending["pending: MessageId -> Activation"]
    Loop -->|"登记回信关联"| Pending
    Loop -->|"重扫请求"| Scanner["Scanner 线程 vela-skill-scan (队列深度 4)"]

    Scanner -->|"ConfigGetSkillDirs (2s)"| Out["BusHandle"]
    Scanner -->|"扫描成功后原子替换"| Catalog

    Loop -->|"PolicyCheck (每页一次)"| Out
    Loop -->|"ReadSkillPage"| Out
```

各内部组件职责：

| 组件 | 定位与职责 | 并发与线程边界 |
|---|---|---|
| **主循环线程** | 消费双通道邮箱；响应查询类命令；推进激活分页状态机；匹配 `PolicyCheck` / `ReadSkillPage` 回信 | 独占 `Bus` 邮箱消费端，单次处理纯内存微秒级完成 |
| **`SkillCatalog`** | 不可变快照：`skills: Arc<[SkillSummary]>`（按名称有序）、`metadata: BTreeMap<String, SkillMetadata>`、`diagnostics: Vec<SkillDiagnostic>` | `ArcSwap` 共享读，仅扫描线程整体替换 |
| **`Scanner`** | 后台串行重扫：先向 `Config` 取当前附加目录（2 s 预算），再扫盘并 `store` 新快照 | 独占 `vela-skill-scan` 线程；`SyncSender` 队列深度 4，满则回 `BackpressureTimeout`；`Drop` 关闭队列并 `join` |
| **`SkillSettings`** | 进程内的 `disabled: BTreeSet<String>` 与 `trust_project: bool` | 主循环线程独占读写，不落盘，进程退出即重置 |
| **`pending`** | `MessageId -> Activation`：保存原始请求、`TraceContext`、回信句柄、待激活队列与分页缓冲 | 主循环线程独占维护 |

---

## 3. 消息契约（Command 与 Event）

按照 [protocol.zh.md](../foundation/protocol.zh.md) 的能力微契约原则，`Skill` 的能力契约定义在 `contracts::skill`，全部命令以 `DeliveryLane::Normal` 注册。

### 3.1 入站 Command

#### `PrepareSkills`（单轮技能准备）

由 `Orchestrator` 在写入原始用户消息之后、发起推理之前发送；模型请求 `activate_skill` 时再以 `Activate` 形式重发一次。

```text
PrepareSkills (Command)
├── selection: SkillSelection
│   ├── Initial(Option<String>)                 // 首步：原始用户输入文本；子 Run 为 None
│   └── Activate { name, snapshot }             // 模型请求：精确名称 + 本轮既有 RunSkills 快照
├── filter: ToolFilter                          // Profile 允许范围（正文读取与目录披露的唯一授权来源）
├── policy_mode: PolicyMode                     // 每页 PolicyCheck 使用的权限模式
├── revision: u64                               // Profile 的 config_revision，供 Policy 对账
├── workspace: PathBuf                          // 会话工作区根路径
└── cancellation: CancellationToken             // 绑定对应 Run 的取消令牌
```

**回信（`Result<RunSkills, SystemError>`）**：

```text
RunSkills
├── catalog: Arc<[SkillSummary]>                // 本轮对模型可见的目录（已按 filter/信任/启停过滤）
├── loaded_bytes: usize                         // 累计正文字节数（含每行 +1），受 128 KiB 预算约束
└── active: Vec<(SkillSummary, Arc<str>)>       // 已激活技能及其正文，按激活顺序
```

失败统一为 `SystemError::SkillActivation(String)`（如 `$<名称>: <原因>`，或 `Activate` 未命中索引时直接返回 `"unknown skill"`）。

#### `SkillList` / `SkillControl` / `SkillReload`

| 命令 | 用途 | 回信 |
|---|---|---|
| `SkillList` | 在同一时间点读取索引快照与启停/信任设置 | `(Arc<SkillCatalog>, SkillSettings)` |
| `SkillControl::Enabled(name, bool)` | 启停指定名称；名称不在索引中时返回 `SkillActivation("unknown skill")` | `Result<(), SystemError>` |
| `SkillControl::TrustProject(bool)` | 允许/撤销当前项目技能参与模型自动选择 | `Result<(), SystemError>` |
| `SkillReload` | 重新向 `Config` 取附加目录并重扫，成功后原子替换索引 | `Result<Arc<SkillCatalog>, SystemError>` |

`SkillReload` 由扫描线程串行执行：队列满时立即回 `BusError::BackpressureTimeout { target: "skill scanner" }`，不排队阻塞主循环。

#### 控制面消息响应

- `Skill` **不注册**优先通道处理器，也不订阅任何 Event：取消通过请求携带的 `CancellationToken` 协作式感知（每次发送前检查，已取消则回 `SkillActivation("cancelled")`）。
- **`SkillUpdateModes(PolicyUpdateModes)`**：把新权限模式写入所有挂起激活（按 `run_id` 匹配），随后把同一更新转发给 `Policy` 以重新评估待审批操作；`Policy` 的回信被登记为无操作处理器吸收。

### 3.2 对外协同 Command

| 交互方向 | 消息 | 目标模块 | 用途与触发时机 |
|---|---|---|---|
| **发起 Command** | `PolicyCheck` | `Policy` | 每页正文读取前发起，携带 `policy_mode`、`expected_config_revision`、`working_directory`、单个 `read_skill_page` 调用与取消令牌 |
| **发起 Command** | `ReadSkillPage` | `Tool` | 检查通过后传递技能描述、起始行与取消令牌，返回 `SkillPage` |
| **发起 Command** | `ConfigGetSkillDirs` | `Config` | 重扫前读取当前附加目录，预算 2 s |
| **发起 Command** | `PolicyUpdateModes` | `Policy` | 收到 `SkillUpdateModes` 后转发，触发待审批操作重新评估 |
| **处理回信** | `PolicyCheck` / `ReadSkillPage` | — | 按 `correlation_id` 从 `pending` 取回对应激活任务并推进状态机 |

### 3.3 出站 Event

**`Skill` 不发布任何 Event。** 索引与激活进度属于本地状态，对外只提供查询面：

- 前端通过 `VelaCore::extension_catalog` 获取受 Profile 限制的技能视图（详见 4.5）；
- 会话内可见性由 `Context` 通过提示词与工具列表体现，不经过事件流。

---

## 4. 核心机制详设

### 4.1 扫描顺序、根约束与优先级

索引根按固定顺序扫描，先到先得：

1. 用户目录 `~/.agents/skills`（来源标记为 `user`）；
2. 配置项 `extensions.skill_dirs` 中的每个附加目录（`user`）；
3. 工作区 `<workspace>/.agents/skills`（来源标记为 `project`）。

约束规则：

- 每层根先 `canonicalize`；带边界的**用户目录与项目目录**不存在时静默跳过（`NotFound`），**附加目录**不存在及其它错误记为诊断；附加目录不带边界，项目根与用户根带边界，符号链接根若逃出所属基准目录则报 `skill root escapes its source` 并整根跳过；
- 规范化后重复的根只扫描一次；
- 每个子目录必须包含 `SKILL.md`，其规范化路径必须落在当前根内、是常规文件且为合法 UTF-8，否则记诊断；
- 同名技能只有**第一个**有效条目生效，后续条目记为 `shadowed by <赢家路径>` 诊断；
- 目录以 `BTreeMap` 归并后输出为有序 `Arc<[SkillSummary]>`，因此运行期按名称二分查找即可；
- 诊断按路径排序，只供本地展示，绝不进入模型上下文。

### 4.2 有界文件头与命名规则

索引阶段只读文件头，正文一律不读：

| 约束 | 规则 |
|---|---|
| 读取上限 | 头部最多读取 16 KiB（`take(16 * 1024)`），超出报 `missing delimiter or header exceeds 16 KiB` |
| 头部定界 | 首行允许 BOM，去除后必须为 `---`；直到下一个 `---` 结束；YAML 解析失败报 `invalid YAML or missing name/description` |
| 名称 | 1–64 字符，仅允许 `-` 与“非大写的字母数字”，不得以 `-` 开头/结尾、不得包含 `--` |
| 名称一致性 | `name` 必须与所在目录名完全相同，否则报 `invalid name or directory mismatch` |
| 描述 | 1–1024 字符，多行折叠为单行空白分隔 |
| 兼容性 | `compatibility` 可选，若存在须为 1–500 字符 |
| 其它字段 | `license`、`metadata`（键值表）、`allowed-tools` 原样保留在本地元数据中，**不参与任何授权判断** |

正文在激活阶段由 `ReadSkillPage` 取得后再走同一套头部解析，把头部之后的内容作为正文返回；正文为空时报 `SKILL.md has no instructions`。

### 4.3 显式提及解析（`$名称`）

`Orchestrator` 传入的原始用户文本由 `Skill` 解析为提及列表：

- 跳过代码围栏块（` ``` ` / `~~~`，成对开关）内的全部内容；
- 跳过行内反引号包裹的片段（按 `` ` `` 切分后取偶数段）；
- 只识别以 `$` 开头、且通过 `valid_name` 校验的 token；
- 去除 token 尾部的全角/半角标点（`，。！？：、,.!?:;；`）；
- 未匹配到索引的提及**静默忽略**，不产生诊断也不保留原文；同一名称按首次出现去重。

### 4.4 单轮激活状态机

激活是一次“队列 + 分页读 + 审批”的串行流程，同一轮内多个技能顺序处理：

1. **构造快照**：`Initial` 以完整索引初始化 `RunSkills.catalog`；`Activate` 直接接管模型请求携带的本轮快照（`std::mem::take`），因此已激活正文与累计字节数在多次调用间连续累积。
2. **解析队列**：按提及顺序（或 `Activate` 的单一名称）在快照目录中二分查找；不存在的名称在必需场景报 `unknown skill`，非必需场景跳过；随后过滤已禁用、越权（缺 `read_skill_page` 或 `skill:<名称>`）的条目。
3. **目录收敛**：仅 `Initial` 执行自动发现过滤（见 4.5），避免用过滤后的目录反查显式提及。
4. **取下一页**：为队首技能构造 `read_skill_page` 调用，`tool_call_id` 形如 `skill-<MessageId>-<名称>`，参数为 `{"path": <绝对路径>, "start_line": <下一页起点>}`，随后发出 `PolicyCheck`。
5. **审批裁决**：必须恰好收到一个 verdict；`Allow` 继续，`Deny { reason }` 转为 `$<名称>: <reason>`，其它形态报 `invalid policy reply`。
6. **执行读取**。发出 `ReadSkillPage`，返回完整 UTF-8 行及可选的下页起始行。
7. **校验分页**。按原始文本字节数累加 `loaded_bytes`，累计超过 128 KiB 立即终止。
8. **翻页或收尾**。有后续页时校验行号连续性，回到第 4 步。读完后弹出队首，重新解析头部并将正文写入 `active`，清空缓冲并复位起点。
9. **提交**：队列清空后回信 `RunSkills`；任何一步失败都以 `SystemError::SkillActivation` 结束本次准备。

> 说明：整个过程 `Skill` 只通过 `Bus` 收发消息，等待审批或读取期间主循环继续服务其它请求；挂起任务按 `MessageId` 精确关联，不会串扰。

### 4.5 权限、信任与渐进披露

**逐名称准入（显式激活）**要求同时满足：

- `filter` 允许 `read_skill_page`，否则报 `$<名称>: disabled by profile`；
- `filter` 允许 `skill:<名称>`；
- 该名称未被操作者禁用（显式激活时禁用会报 `$<名称>: disabled`）。

**自动目录（`Initial` 的模型可见目录）**在逐名称规则之外还要求：

- `filter` 允许 `activate_skill`；
- 技能未被禁用；
- 技能来自用户目录，或当前项目已被信任（`trust_project`）。

项目技能默认不进入自动目录，用户可用 `$名称` 显式激活，也可通过 `/skills trust` 让当前项目参与自动发现。

**`Context` 侧的披露策略**：

- 系统提示词只包含固定的发现与激活指引。目录是否为空不影响原生工具列表。
- `activate_skill` 要求同时允许 `activate_skill` 与 `read_skill_page`。`discover_skills` 还要求允许 `discover_skills`。
- `Orchestrator` 在本轮目录里按 `query` 和 `offset` 搜索。每页最多返回五组名称与描述，以及 `next_offset`，不返回路径。
- `WorkingState.skill_positions` 记录每个技能首次激活的位置。本轮后续请求在该位置保留完整正文和相对路径解析信息。压缩覆盖其位置后，正文从内存恢复到摘要之后。
- 正文属于本轮运行态：组装时从 `WorkingState` 重新附加，不写入原始消息；构造内部摘要请求前会被剔除，避免正文被压缩进会话摘要锚点。

### 4.6 子 Run、取消与热重载

- **子 Run**：子会话不携带用户输入，`Orchestrator` 以 `Initial(None)` 发起准备，因此队列为空、不会激活任何技能；目录仍按子 Run 的（更严格的）`filter` 过滤，正文需在子 Run 内显式 `activate_skill`。
- **取消**：`Skill` 在每次发送 `PolicyCheck` / `ReadSkillPage` 前检查令牌，已取消即以 `SkillActivation("cancelled")` 结束；`Policy` 侧对已取消请求短路回 `MailboxClosed { target: "policy-cancelled" }`。
- **热重载**：`VelaCore::reload_config` 成功应用配置后调用 `reload_skills`，后者向 `Skill` 发 `SkillReload`（5 s 预算）；直接使用底层 `ConfigReload` 的调用方不会触发重扫，需自行补发 `SkillReload`。重扫复用同一扫描线程，期间旧快照继续服务。

### 4.7 预算与限额一览

| 项目 | 限额 | 说明 |
|---|---|---|
| 单个 `SKILL.md` 头部 | 16 KiB | 索引阶段读取上限，超出即判无效 |
| 名称 / 描述 / 兼容性 | 64 / 1024 / 500 字符 | 名称还需与目录名一致 |
| 单轮正文总量 | 128 KiB | 含每行附加的换行计数，超出中止本轮准备 |
| 扫描队列 | 4 | 满则 `BackpressureTimeout`，不排队 |
| `ConfigGetSkillDirs` | 2 s | 扫描线程等待预算 |
| `SkillReload`（Core 侧） | 5 s | 前端重载链路的请求预算 |
| 目录提示词预算 | `(窗口/4).clamp(512, 16384)` 字节 | 每行额外预留 100 字节 |
| `discover_skills` 分页 | 5 项/页，`query` ≤ 128 字符 | 只回名称与描述 |

---

## 5. 错误归属与观测指标

### 5.1 错误归属

| 场景 | 错误归属 | 处理方式 |
|---|---|---|
| 显式激活（`Initial`）解析或读取失败 | Tier 2 `SystemError::SkillActivation` | 本轮在调用模型前 `fail_run` 终止，`Session` 停在合法 Step 边界 |
| 模型发起 `activate_skill` 且返回 `SkillActivation` | Tier 1 `ModelFacingError::ToolExecFailed`（`retryable = false`） | 作为 `ToolResult` 交回模型，已激活技能不受影响 |
| 模型发起激活时的其它错误（Bus/存储等） | Tier 2 `SystemError` | 整轮失败 |
| 重扫队列满 | `BusError::BackpressureTimeout { target: "skill scanner" }` | 通过 `SkillReload` 回信结构化错误 |
| 扫描线程创建失败 / 模块未挂载 | `BusError::MailboxClosed { target: "skill scanner: …" / "skill" }` | 启动装配失败或命令回信错误 |

`SkillActivation` 在 Gateway 边界映射为 `Internal` 错误（`retryable = false`），并可经 SQLite 终态编解码持久化，重启后仍可还原。

### 5.2 运行时观测指标

- **指标计数器**：`Skill` 自身无事件发布，运行指标通过 `SkillMetrics` / `SkillMetricsSnapshot` 统计 `scans_completed`、`activations_started`、`activations_completed`、`activations_failed`、`pending_activations` 与 `discovered_skills`。
- **`SkillList`**：返回当前索引快照与启停/信任设置，可用于判断“索引里有什么、哪些被关闭”。
- **`SkillCatalog.diagnostics`**：本地问题清单（无效条目、越界根、被遮蔽条目），供前端展示。
- **`VelaCore::extension_catalog`**：按 Profile 过滤的技能视图，每行附带 `项目|用户 · disabled|auto|explicit` 的模式串与可选的 `compatibility=` / `allowed-tools=` 后缀；未被 `read_skill_page` 允许时整个技能区为空。
