[English](session.md) | **中文**

# Session 模块详细设计

> 本文档是 [整体架构设计](../architecture.zh.md) 与 [公共消息契约与领域协议](../foundation/protocol.zh.md) 的配套模块详设，定义 Vela 会话管理与持久化模块（`Session`）的职责边界、文件管理器式目录分组、两级回收站删除、历史条目模型、消息契约及 SQLite 落盘机制。

SQLite 启动恢复时，尚未收到提交报告的 `edit` 占位项改为 `ToolInterrupted`，明确所有操作状态未知，禁止自动重放。

---

## 1. 模块定位与设计原则

`SessionSavePrompt` 以会话 ID 和最新历史序号为条件保存固定提示词、目录指纹、已发现定义和后续增量。SQLite 使用独立的 `session_prompts` 表，随会话永久删除。写入不递增会话序号。旧会话首次组装时建立快照。

`Session` 是 Vela 内核中管理**会话元数据、文件夹分组与已提交对话历史**的唯一真相源（Single Source of Truth）。它像本地文件管理器一样管理用户的会话与文件夹，并在底层以只追加（Append-Only）的方式保障对话历史的结构合法性。

### 职责边界

- **负责**：
  1. **文件管理器式目录与会话管理**：支持嵌套文件夹（`SessionFolder`）、会话重命名与跨目录移动、以及基于“回收站”的两级删除（软删除 → 彻底物理清除）。
  2. **统一追加的历史持久化**：将每轮用户输入（`UserMessage`）、步骤记录（`StepRecord`，支持同一步内按工具执行进度原地更新）、遮罩基线锚点（`ObservationMask`）与上下文摘要锚点（`Compaction`）按序落盘。
  3. **历史结构合法性把关**：写入 `StepRecord` 前强制校验 `tool_calls` 与 `tool_results` 的数量、顺序与 ID 配对，绝不允许不合法的历史进入存储。
  4. **主/子会话树管理**：支持 `Orchestrator` 派生单层 `SubAgent` 子会话，自动继承根会话 `root_session_id` 与工作区 `working_directory`。
  5. **非阻塞持久化引擎**：默认采用 `SQLite`（WAL 模式）实现事务原子落盘，同时保留内存实现供单元测试使用。
- **不负责**：
  - 进程内的初始化、运行和取消由 `Orchestrator` 调度。跨进程独占写入由 `Session` 在 SQLite 事务中校验。
  - 不决定何时压缩上下文或生成摘要内容（策略与计算归 `Context`，`Session` 只负责存结果）；
  - 不缓存未提交的半截流式输出（归 `Gateway` / `Model`）；
  - 不管理 `Profile` 配置或权限规则（归 `Config` 与 `Policy`）。

### 核心设计准则

1. **内部只认 ID，显示名随便改**：无论会话重命名、文件夹改名还是跨文件夹移动，全链路只使用不可变的 `session_id` 与 `folder_id`，绝不影响正在运行或后续恢复的对话。
2. **历史只追加、整步原地收口**：历史一旦提交不再支持单条消息删除；工具调用步执行期间，按 `(run_id, step_index)` 原地更新同一条 `StepRecord`（保证不重复追加 `Assistant` 消息，也不留下悬空 `tool_call`）。
3. **两级保险防误删**：删除会话或文件夹时，先软删除进入回收站；只有处于回收站中的对象，才允许在 `SQLite` 中执行物理删除。
4. **先落盘提交，再回信确认**：`Session` 主循环线程不直接碰磁盘 IO，而是通过内部工作通道异步落盘；必须等存储事务真正 `COMMIT` 成功后才向发起方回信 `Ack`。

---

## 2. 内部架构与非阻塞模型

遵循 [bus.zh.md](../foundation/bus.zh.md) 规范，`Session` 独占一个 OS 线程与双通道邮箱，把阻塞的数据库读写隔离到内部存储执行器中：

```mermaid
flowchart LR
    Bus["Bus 双通道邮箱"] -->|"优先通道: Shutdown"| Loop["Session 主循环线程 (纯内存校验与调度)"]
    Bus -->|"普通通道: Create / Load / CommitStep / Folder* ..."| Loop

    Loop -->|"写前合法性校验 (Step 配对 / 目录防环 / 回收站门禁)"| Check["Protocol & Invariant Guard"]
    Check -->|"投递读写任务"| Queue["IO 任务队列"]

    subgraph Store["SessionStore (内部轻量 IO 工作池)"]
        direction TB
        SQLite["SqliteStore (默认: WAL 模式, 单写者串行事务 + 并发读)"]
        Memory["InMemoryStore (测试专用)"]
    end

    Queue --> Store
    Store -->|"事务 COMMIT 成功后回传主循环 / ReplyHandle"| BusOut["BusHandle (回信 Ack + 广播轻量 Event)"]
```

各内部组件职责：

| 组件 | 定位与职责 | 并发与线程边界 |
|---|---|---|
| **主循环线程** | 消费双通道消息；维护轻量热缓存与排队防乱序；执行 `StepRecord` 配对校验、目录防成环与回收站门禁校验；派发 IO 任务 | 独占 `Bus` 邮箱消费端，严禁在主循环内直接执行 SQLite/磁盘 IO |
| **`SessionStore` 抽象层** | 屏蔽存储实现差异的极薄同步/异步存储接口 | 提供 `SqliteStore`（生产默认）与 `InMemoryStore`（单元测试） |
| **SQLite IO 工作池** | 运行独立的单写者事务线程（保证严格串行落盘）及轻量只读连接，执行 `COMMIT` 与优雅关库 | 独立 IO 线程；收到 `Shutdown` 后等在途写事务全部提交再退出 |

---

## 3. 核心数据模型

### 3.1 文件夹（`SessionFolder`）

```text
SessionFolder
├── folder_id: FolderId                  // 全局唯一内部 ID（不可变）
├── name: String                         // 显示名称（同父目录下活跃文件夹名建议唯一）
├── parent_folder_id: Option<FolderId>   // None 表示根目录；支持多层嵌套目录
├── created_at: Timestamp
├── updated_at: Timestamp
├── deleted_at: Option<Timestamp>        // 非空表示在回收站中
└── trash_batch_id: Option<TrashBatchId> // 标记随父目录联动进回收站的批次，用于精确还原
```

### 3.2 会话元数据（`SessionMeta`）

```text
SessionMeta
├── session_id: SessionId                // 全局唯一内部 ID（不可变）
├── title: Option<String>                // 会话显示名（仅用于展示，可随时 rename）
├── folder_id: Option<FolderId>          // 所在文件夹；None 表示根目录（子会话固定为 None）
├── root_session_id: SessionId           // 顶层根会话 ID（主会话等于自身；子会话继承顶层）
├── parent_session_id: Option<SessionId> // 若由 SubAgent 派生，指向父会话
├── parent_run_id: Option<RunId>         // 若由 SubAgent 派生，记录触发它的父 RunId
├── working_directory: PathBuf              // 绑定的工作区根路径（供 Policy 校验，子会话自动继承）
├── default_profile_id: Option<ProfileId>// 默认使用的 Agent Profile
├── next_seq: u64                        // 下一条历史条目的单调递增序号（从 1 开始）
├── created_at: Timestamp
├── updated_at: Timestamp
├── deleted_at: Option<Timestamp>        // 非空表示在回收站中
├── trash_batch_id: Option<TrashBatchId> // 区分“单独删除”与“随文件夹联动删除”
└── busy_elsewhere: bool                 // 仅用于展示：当前是否正被其他进程实例持有写入权
```

### 3.3 统一历史条目（`HistoryEntry` / `HistoryItem`）

会话内所有对话事实统一按 `seq` 单调递增存储（不支持单条历史条目删除）：

```text
HistoryEntry
├── seq: u64                             // 会话内唯一递增序号
└── item: HistoryItem

HistoryItem
├── UserMessage
│   ├── run_id: RunId                    // 触发本次输入的 RunId
│   ├── message: ConversationMessage     // role 必须为 User
│   └── created_at: Timestamp
├── Step(StepRecord)                     // 完整原子 Step（Assistant + 配对 ToolResults）
├── ObservationMask
│   ├── masked_until_seq: u64            // 本次批遮罩基线覆盖至此 seq（含），用于稳定缓存前缀
│   └── created_at: Timestamp
└── Compaction
    ├── compacted_until_seq: u64         // 本次摘要覆盖至此 seq（含）
    ├── summary: String                  // 由 Context 生成的摘要文本
    └── created_at: Timestamp
```

---

## 4. 消息契约（Command 与 Event）

按照 [protocol.zh.md](../foundation/protocol.zh.md) 的微契约原则，本节定义 `Session` 处理的入站 `Command` 与出站 `Event`。

### 4.1 会话管理 Command

| Command | 核心入参 | 核心语义与回信 |
|---|---|---|
| **`SessionCreate`** | `title?`, `folder_id?`, `working_directory?`, `default_profile_id?`, `parent_session_id?`, `parent_run_id?` | 在内存中创建草稿并返回 `SessionMeta`。单层子会话继承父会话的 `root_session_id` 与 `working_directory`，其 `folder_id` 为 `None`。 |
| **`SessionLoad`** | `session_id`, `view: LoadView`, `include_trashed?: bool` | 默认仅加载未进回收站的会话（进回收站后常规查询返回 `SessionNotFound`）。按 `view` 返回 `SessionMeta`、最新 `seq`、**最近已登记 `RunSummary`（含终态与错误摘要）**、`prompt: Option<Arc<SessionPrompt>>` 及对应历史列表（见 5.2 节）。 |
| **`SessionList`** | `folder_id?: FolderFilter`, `scope: Active \| Trashed`, `include_sub_sessions?: bool`, `limit`, `offset` | 按 `updated_at` 倒序分页列出已保存的会话。`FolderFilter` 支持 `RootOnly`、`InFolder(FolderId)`、`All`。 |
| **`SessionRename`** | `session_id`, `title: String` | 仅修改显示名 `title` 与 `updated_at`，不改变 `session_id` 与历史内容。 |
| **`SessionMove`** | `session_id`, `target_folder_id: Option<FolderId>` | 将根会话移入目标活跃文件夹（`None` 移回根目录）；拒绝移动子会话或移入已进回收站的目录。 |
| **`SessionDelete`** | `session_id` | **一级软删除（须由 `Orchestrator` 排他门禁转发）**：打上 `deleted_at` 移入回收站（若存在派生子会话一并标记隐藏）。禁止前端绕过 `Orchestrator` 仅凭列表查询后直删，消除启动与删除竞态。 |
| **`SessionRestore`** | `session_id` | 从回收站恢复会话。若原 `folder_id` 已被删除或仍在回收站中，自动回落到根目录（`folder_id = None`）。 |
| **`SessionPurge`** | `session_id` | **二级物理删除**：前置校验目标必须已在回收站中（否则拒绝）；在 SQLite 事务中级联清除该会话（含子会话）及全部历史记录。 |

### 4.2 历史追加与 Step 更新 Command

| Command | 核心入参 | 核心语义与回信 |
|---|---|---|
| **`SessionAppendUserMessage`** | `session_id`, `run_id`, `parent_run_id?`, `message: ConversationMessage` | 校验用户消息包含非空白文本且会话有效。草稿的会话元数据、初始 run 摘要与首条消息在同一个事务中写入。已有会话在同一个事务中追加消息并更新序列号和时间，回信返回分配的 `seq`。 |
| **`SessionCommitStep`** | `session_id`, `step: StepRecord` | 校验 `StepRecord` 配对合法性（见 5.1 节）及会话未进回收站后按 `(session_id, run_id, step_index)` 落盘：首次提交分配新 `seq` 写入，同一 `step_index` 后续执行完单个工具再次提交时**原地更新该行**（`InProgress -> Complete / Cancelled`），`COMMIT` 后回信返回该步 `seq`。 |
| **`SessionFinishRun`** | `session_id`, `run_id`, `outcome: RunOutcome` | 在 `Run` 抵达终态并释放锁前调用，原子更新 `runs` 表对应 `run_id` 的最终状态（`Completed` / `Failed` / `Cancelled`）、`outcome_json` 与 `finished_at`，供前端断线重连后查询最近已结束 Run 的终态与报错详情。 |
| **`SessionSaveMask`** | `session_id`, `masked_until_seq: u64` | 追加一条 `ObservationMask` 遮罩基线锚点，供 `Context` 在 `Effective` 视图中无状态还原批遮罩边界，回信返回分配的 `seq`。 |
| **`SessionSaveCompaction`** | `session_id`, `compacted_until_seq: u64`, `summary: String` | 追加一条 `Compaction` 摘要锚点，供后续 `Effective` 视图快速裁剪起读，回信返回分配的 `seq`。 |
| **`SessionSavePrompt`** | `session_id`, `run_id`, `prompt: SessionPrompt` | 持久化最近一次 `Run` 组装后的系统提示词快照，供 `SessionLoad` 一并还原。 |

### 4.3 文件夹管理 Command（类文件管理器）

| Command | 核心入参 | 核心语义与回信 |
|---|---|---|
| **`FolderCreate`** | `name: String`, `parent_folder_id: Option<FolderId>` | 创建活跃文件夹，校验父目录存在且活跃，以及同父目录下不重名。 |
| **`FolderRename`** | `folder_id`, `name: String` | 修改目录显示名 `name`（同父目录下不重名），不影响内部 `folder_id` 与所属会话。 |
| **`FolderMove`** | `folder_id`, `new_parent_id: Option<FolderId>` | 移动目录位置；强制防成环检查（禁止将目录移入自身或其任意子孙目录）。 |
| **`FolderList`** | `parent_folder_id?: FolderFilter`, `scope: Active \| Trashed` | 列出活跃目录或回收站中的目录列表。 |
| **`FolderDelete`** | `folder_id` | **方案 B 一级软删除（须由 `Orchestrator` 排他门禁转发）**：生成同一 `trash_batch_id`，将该目录、其下所有活跃子目录及活跃会话一并标记 `deleted_at` 移入回收站，回信 `Result<TrashBatchId, SessionOpError>`。禁止绕过 `Orchestrator` 锁校验直接落盘，消除启动与删除竞态。 |
| **`FolderRestore`** | `folder_id` | 从回收站恢复目录（若原父目录已不存在/仍在回收站，则自动落回根目录），并一并恢复同一 `trash_batch_id` 联动移入的子目录与会话。 |
| **`FolderPurge`** | `folder_id` | **二级物理删除**：前置校验目录必须在回收站中；事务级联物理清除该目录、子目录及其内部的全部会话和历史。 |

### 4.4 控制面响应与出站 Event

- **控制面响应（优先通道）**：遵循 [bus.zh.md](../foundation/bus.zh.md) 两阶段停机顺序——`Session` 作为被动服务模块，仅在第一阶段 `Orchestrator` 全部排空落盘后的第二阶段才会收到 `Shutdown`；收到后不再受理新写请求，等待内部 IO 写线程把当前队列中已受理的事务全部 `COMMIT` 落盘并安全关闭数据库连接后，退出主循环。
- **出站 Event（轻量事实通知，不含正文载荷）**：

| 事件名称 | 核心字段 | 触发时机与语义 |
|---|---|---|
| **`SessionCreated`** | `session_id`, `root_session_id`, `folder_id` | 在内存中分配草稿后广播 |
| **`SessionMetaUpdated`** | `session_id`, `title`, `folder_id` | 会话重命名或移动目录后广播 |
| **`SessionTrashChanged`** | `session_id`, `action: Trashed \| Restored \| Purged` | 会话进回收站、还原或彻底清除后广播 |
| **`SessionStepCommitted`** | `session_id`, `run_id`, `step_index`, `seq`, `status` | 仅当 `StepRecord` 最终定稿（`status` 为 `Complete` 或 `Cancelled`）落盘提交后广播，供统计或旁路订阅使用（`InProgress` 过程更新不广播，避免重复计费） |
| **`FolderChanged`** | `folder_id`, `action: Created \| Renamed \| Moved \| Trashed \| Restored \| Purged` | 文件夹状态变更后广播，供前端目录树同步刷新 |

---

## 5. 核心机制详设

### 5.1 写前结构合法性校验（历史合法性防线）

`SessionCommitStep` 在把 `StepRecord` 写入存储前，在主循环同步执行以下轻量校验，任一不满足直接拒绝并返回 `StorageError`（不触碰磁盘）：

1. **角色与非空校验**：`step.assistant_message.role` 必须为 `MessageRole::Assistant`。
2. **工具配对校验**：
   - 若 `assistant_message.tool_calls` 为空：`step.tool_results` 必须也为空；
   - 若 `assistant_message.tool_calls` 非空：`step.tool_results` 的**长度、排列顺序以及每项的 `tool_call_id`** 必须与 `tool_calls` 严格一一对应（中途取消的 Step 由 `Orchestrator` 补齐取消态 `ToolResult` 后再提交）。
3. **归属校验**：目标会话必须存在且未进回收站。

### 5.2 三种加载视图（`LoadView`）

为兼顾 `Context` 拼装上下文、前端展示与审计排查，`SessionLoad` 提供三种清晰视图：

| `LoadView` 枚举 | 适用调用方 | 过滤与折叠规则 |
|---|---|---|
| **`Effective`** | `Context`（主用） | 同时读取独立的 `SessionPrompt` 快照。 定位最后一个 `Compaction` 锚点：返回该摘要内容、`seq > compacted_until_seq` 之后的 `UserMessage` 与 `Step`，以及位于该摘要之后的最新 `ObservationMask.masked_until_seq` 锚点（供 `Context` 稳定还原遮罩前缀） |
| **`Full`** | `Gateway` / 前端展示 | 忽略内部 `ObservationMask` 节点，按 `seq` 返回所有 `UserMessage` 与 `Step` 原文（可选保留 `Compaction` 分割标识） |
| **`AuditRaw`** | 内部审计 / 调试工具 | 返回原始全部 `HistoryEntry`，完整还原追加轨迹 |

### 5.3 回收站两级删除与目录联动规则（方案 B）

1. **一级软删与批次隔离（`trash_batch_id`）**：
   - 假如会话 `A` 昨天被用户单独软删进了回收站，今天用户又把包含会话 `B` 的目录 `D` 删进了回收站。
   - `FolderDelete` 会为本次操作生成唯一的 `trash_batch_id`，**只标记当前仍处于活跃状态的**子目录和会话 `B`（不覆写早就单独在回收站里的 `A`）。
   - 后续执行 `FolderRestore(D)` 时，只联动还原拥有相同 `trash_batch_id` 的子目录与会话 `B`，不会把用户昨天单独删除的 `A` 误恢复出来。
2. **孤儿还原自动回落根目录**：
   - 用户在回收站单独还原某个会话（或还原一个嵌套子目录）时，若其原本所在的 `folder_id` / `parent_folder_id` 已经被彻底清除或仍在回收站中，系统自动将它的父目录设为 `None`（直接落回根目录），保证界面上立即可见、不会“还原后找不到”。
3. **二级物理删除严格门禁**：
   - `SessionPurge` 与 `FolderPurge` 仅允许作用在 `deleted_at.is_some()` 的对象上；对未进回收站的活跃会话或目录直接调用 Purge 会被明确拒绝。

### 5.4 SQLite 存储 Schema 与并发策略

会话默认存储在 `sessions.db` 中。启动时在一个事务中初始化表和索引。

`history_items.kind = 'step'` 的 `payload_json` 记录 `run_id`、`step_index`、`status`、`usage`、`parts`、按需保存的搜索活动、引用和供应商回放数据，以及按原顺序排列的 `executions`。每项只有 `call` 和 `outcome`，调用 ID 和名称只存一次。读写时校验工具名称、操作数量、路径、依赖索引、成功与失败状态、提交文件和差异预算。进程内还原为模型接口需要的消息和结果。

`ToolPending` 只能出现在 `InProgress` 步骤。SQLite 用状态索引定位待恢复记录，进程异常退出后只改写待定槽位。失去结果的 `edit` 记作 `Unknown`，已确认的提交仍保留。模型可见正文、参数和已提交的差异可能包含敏感内容，数据库、WAL 和备份均应按工作区数据保护。

生产默认后端 `SqliteStore` 在初始化时开启以下关键 PRAGMA：
- `PRAGMA journal_mode = WAL;`（支持读写并发不互锁）
- `PRAGMA foreign_keys = ON;`（保证级联物理删除一致）
- `PRAGMA synchronous = NORMAL;`（或按 `SessionConfig` 配置为 `FULL` 以换取最高掉电安全）

核心表结构映射如下：

| 表名 | 核心列 | 关键索引与级联约束 |
|---|---|---|
| **`folders`** | `folder_id (PK)`, `name`, `parent_folder_id (FK -> folders)`, `created_at_ns`, `updated_at_ns`, `deleted_at_ns`, `trash_batch_id` | 根级与子级活跃目录部分唯一索引（`idx_folders_active_root_name`、`idx_folders_active_child_name`）；`ON DELETE CASCADE` |
| **`sessions`** | `session_id (PK)`, `title`, `folder_id (FK -> folders)`, `root_session_id`, `parent_session_id (FK -> sessions)`, `parent_run_id`, `working_directory`, `default_profile_id`, `next_seq`, `created_at_ns`, `updated_at_ns`, `deleted_at_ns`, `trash_batch_id` | `(deleted_at_ns, folder_id, updated_at_ns DESC)` 列表索引；`parent_session_id` `ON DELETE CASCADE`；`folder_id` `ON DELETE CASCADE`（仅在目录 `Purge` 时触发） |
| **`runs`** | `run_id (PK)`, `session_id (FK -> sessions)`, `parent_run_id`, `status`, `outcome_json`, `started_at_ns`, `finished_at_ns` | `(session_id, started_at_ns DESC)` 索引用于快速查询最新 Run 终态；`ON DELETE CASCADE` 随会话物理清除 |
| **`history_items`** | `session_id (FK -> sessions)`, `seq`, `kind`, `run_id`, `step_index`, `payload_json`, `created_at_ns` | 复合主键 `(session_id, seq)`；`(session_id, run_id, step_index)` 唯一索引；`idx_history_unfinished` 部分索引；`ON DELETE CASCADE` |
| **`session_prompts`** | `session_id (PK, FK -> sessions)`, `run_id`, `prompt_json`, `updated_at_ns` | 保存最近一次组装的系统提示词快照；`ON DELETE CASCADE` 随会话物理清除 |
| **`session_owners`** | `session_id (PK)`、`run_id (UNIQUE)`、`instance_id`、`slot`、`pid` | 活跃会话和 Run 的外键均限制删除。软删除触发器会拒绝涉及活跃会话的整笔事务，包括文件夹和子会话级联。 |

### 5.5 跨进程写入和崩溃恢复

每个 SQLite 写线程在启动时生成实例 UUID，并在数据库旁独占一个 `<数据库>.owner.<slot>.lock` 文件，直至写线程退出。槽位可复用。PID 用于诊断，存活判定只依赖操作系统持有的锁。运行时不得删除或替换锁文件。共享范围限于同一台机器的本地文件系统。

- **申请写入权**。`SessionAppendUserMessage` 在 `BEGIN IMMEDIATE` 事务里创建 Run、登记所有者、追加输入并更新序号。并发申请同一会话只有一方能成功，另一方收到 `SessionBusy`，整笔事务回滚。推理、工具执行及等待审批期间不持有数据库写事务。
- **提交与释放**。写步骤和终态时在同一事务核验会话、实例 UUID 和 Run ID。带 Run 的上下文写入执行相同校验。`SessionFinishRun` 持久化终态并释放占用。加载会话时，元数据、摘要、历史和提示词来自同一读取快照。`SessionMeta.busy_elsewhere` 用于展示，实际写入仍需通过事务检查。
- **检测退出**。启动、尝试追加输入以及写线程每隔约 3 秒检查一次其他实例。检查时用非阻塞方式尝试获取对方槽位的锁。对方仍持锁时保留其所有记录，检查出错时回滚。成功复用槽位的实例在启动事务中清理前一个 UUID 遗留的所有权记录。
- **恢复历史**。只恢复失去所有者的记录。将未完成步骤标记为 `Interrupted`，保留已确认的工具结果，尚未完成的槽位标记为 `ToolInterrupted`。对应的 `Running` 摘要改为 `Failed` 并补全结束时间。恢复过程不会重放工具。
- **升级**。旧数据库在启动事务中补建所有权表和删除保护触发器。旧版没有记录所有权，升级前应关闭全部旧版实例，避免新旧版本同时操作同一个数据库。

> **测试后端 `InMemoryStore`**：实现完全相同的 `SessionStore` Trait 语义（包括 `trash_batch_id` 联动、成环校验与 `LoadView` 过滤），供单元测试与集成测试零磁盘开销运行。

---

## 6. 错误归属与观测指标

### 6.1 错误归属

| 场景 | 错误归属 | 处理方式 |
|---|---|---|
| 目标会话不存在，或默认查询命中了已在回收站中的会话 | Tier 2 `SystemError::SessionNotFound` | 返回给 `Orchestrator` 或 `Gateway` 透传给前端 |
| SQLite IO 读写失败、数据反序列化损坏、`StepRecord` 校验不通过 | Tier 2 `SystemError::StorageError` | 拒绝落盘并终止当前异常写入，保证已有历史保持完整合法 |
| 对活跃对象直接 `Purge`、目录 `Move` 成环、同父目录下文件夹重名 | 局部管理操作错误（`SessionOpError`） | 回信明确错误码与提示给 `Gateway`，不影响其他健康会话 |

### 6.2 运行时观测指标

- **规模统计**：活跃会话数、回收站会话数、活跃文件夹数、累计写入 `HistoryItem` 总条数；
- **IO 与延迟**：`SessionLoad` / `SessionCommitStep` / `SessionPurge` 平均及 P95 耗时、写任务队列当前积压深度、SQLite WAL 文件体积。
