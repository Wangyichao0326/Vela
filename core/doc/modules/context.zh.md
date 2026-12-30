[English](context.md) | **中文**

# Context 模块详细设计

Context 按模型能力和会话角色选择工具。`files` 与 `shell` 作为固定内置入口始终保留，子会话仍隐藏 `edit` 和嵌套委托。

> 本文档是 [整体架构设计](../architecture.zh.md) 与 [公共消息契约与领域协议](../foundation/protocol.zh.md) 的配套模块详设，定义 Vela 上下文组装与内存管理模块（`Context`）的职责边界、缓存优先编排策略、工具与扩展能力渐进式披露、定点批遮罩与兜底摘要机制、分支折叠协同及非阻塞消息契约。

Context 将扣除输出预留和已组装输入后的剩余 Token 估计交给 Orchestrator。`files` 的 `ops` 与 `resume` 互斥。

Linux、macOS 和 Windows 主会话提供 `files` 和 `edit`。`files` 与 `shell` 不受工具白名单裁剪，`edit` 仍按 Profile 和策略授权。

---

## 1. 模块定位与设计原则

`Context` 是 Vela 内核中负责**组装大模型输入与管理上下文窗口预算**的对等业务模块。它像操作系统管理工作内存一样调度上下文：以尽量高的 KV-Cache 命中率，将“当前步完成任务所需的最小且最准确的信息”打包交给 `Model`。

### 职责边界

- **负责**：
  1. **缓存优先输入组装**：将系统提示词、历史对话、工具定义与外部进度重注入信息组装为合法的 `ModelInput`，并通过稳定前缀与 `CacheHints` 最大化前缀缓存命中率。
  2. **本地历史缓存（Cache-Aside）**：按 `session_id` 在本地维护轻量有序的历史与锚点缓存，初次加载或失效/序号不连续时才向 `Session` 发起 `SessionLoad`，常规连续步零 `SessionLoad` 开销。
  3. **工具与扩展能力渐进式披露**。固定原生工具，按需在历史中追加扩展定义和技能正文。
  4. **分级智能减负**：以真实 `TokenUsage` 校准窗口水位，主线采用**定点批处理遮罩（Observation Masking）**，仅在逼近硬上限时触发**缓存友好型 LLM 摘要（Compaction）**兜底。
  5. **分支折叠与重注入协同**。配合 `SubAgent` 隔离探索过程，在摘要后恢复受保护定义和运行期技能。
  6. **历史清洗与协议合法性兜底**：转译 `Compaction` 锚点，将历史中的 `ToolArguments::Malformed` 整理为合法 JSON 结构防止上游拒收（`400`），严守完整 `Step` 配对边界。
- **不负责**：
  - 不更新或持久化任务进度卡 `WorkingState`（由 `Orchestrator` 维护并在请求时传入）；
  - 不持久化对话历史或锚点数据（归 `Session`，`Context` 通过指令读写）；
  - 不维护外部或普通工具注册表、不自行硬编码工具 Schema，也不执行 `discover_tools`（均归 `Tool`），仅负责从 `ToolList` 消费描述符并按会话角色、`tool_allowlist` 与模型能力筛选可见工具；
  - 不直接发起外部 HTTP 请求（归 `Model`）或做权限裁决（归 `Policy`）。

### 核心设计准则

1. **缓存命中优先于逐轮省 Token**：绝不在推进过程中每步微调前序历史；平时严格保持前缀 **Append-Only（只追加不改写）**，只在触及水位线时按批定点清理并固化锚点，使后续步重新持续命中热缓存。
2. **观测遮罩为主，LLM 摘要兜底**：频繁让 LLM 总结不仅耗时耗费，还容易粉饰报错信号引发“死胡同循环”；日常减负优先用确定性批遮罩保留调用骨架与成败信号，仅在硬上限前才触发结构化摘要。
3. **渐进披露**。扩展定义仅在发现或已加载版本发生变化时追加到历史。
4. **主循环绝对非阻塞**：纯内存裁剪拼装微秒级完成；涉及 `Session`、`Tool`、`Model` 的异步协同全部走状态机挂起等待回信，确保 `RunCancel` 与 `Shutdown` 毫秒级响应。

---

## 2. 内部架构与非阻塞模型

遵循 [bus.md](../foundation/bus.zh.md) 规范，`Context` 独占一个 OS 线程与双通道邮箱，配合后台计算线程 `ContextWorker`（`vela-context-worker`）卸载耗时的组装、遮罩与压缩规划：

```mermaid
flowchart LR
    Bus["Bus 双通道邮箱"] -->|"优先通道: RunCancelNotice / ShutdownSignal / Worker 回调"| Loop["Context 主循环线程 (非阻塞状态机)"]
    Bus -->|"普通通道: ContextAssemble / ConfigUpdated / SessionTrashChanged / 异步回信"| Loop

    Loop -->|"读预算与阈值配置"| Cfg["ContextConfig 快照"]
    Loop -->|"命中本地缓存 O(1) 追加 / Miss 时拉取"| HistCache["SessionHistoryCache (LRU 有界会话缓存)"]
    Loop -->|"读/刷工具与模型能力缓存"| MetaCache["MetadataCache (ToolList + ModelCapabilities)"]
    Loop -->|"Token 水位校准"| Cal["TokenCalibrator (真实 input_tokens 校准)"]

    Loop -->|"挂起与状态推进"| Pending["PendingAssembles (run_id -> 组装状态机 + ReplyHandle)"]
    Loop <-->|"卸载组装与遮罩规划 (AssemblyComputed)"| Worker["ContextWorker (vela-context-worker)"]
    Pending -->|"Miss 时 SessionLoad / SaveMask / SaveCompaction / SavePrompt"| BusOut["BusHandle"]
    Pending -->|"ModelList / ModelGenerate(InternalSilent) / ToolList"| BusOut
    Pending -->|"组装完成回信 ModelInput + 广播轻量 Event"| BusOut
```

各内部组件职责：

| 组件 | 定位与职责 | 并发与线程边界 |
|---|---|---|
| **主循环线程** | 消费双通道邮箱；驱动 `PendingAssembles` 状态机；接收 `ContextWorker` 回调 | 独占 `Bus` 邮箱消费端，严禁阻塞等待外部回信 |
| **`ContextWorker`** | 独立后台工作线程，执行历史清洗、遮罩规划与 `ModelInput` 拼装（`PromptAssembler`） | 串行处理计算任务，完成后通过优先通道 `AssemblyComputed` 回调主循环 |
| **`PendingAssembles`** | 按 `run_id` 管理正在进行中的 `ContextAssemble` 请求上下文、当前步历史与原 `ReplyHandle` | 主循环线程独占维护，收到 `RunCancel` 立即销毁并收口 |
| **`SessionHistoryCache`** | 按 `session_id` 缓存 `SessionMeta`、有效历史、`Compaction` / `ObservationMask` 锚点及 `latest_seq`（带 LRU 上限） | 主循环线程独占读写；仅在 Miss、失效或序号跳变时请求 `SessionLoad` |
| **`MetadataCache`** | 缓存全量 `ToolDescriptorSummary` 与 `ModelCapabilities`；遇未知模型或配置变更时异步刷新 | 主循环线程独占读写 |
| **`TokenCalibrator`** | 按 `session_id` 记录上一步真实 `TokenUsage.input_tokens` 基准与对应 `seq`，用于高精度增量估算 | 主循环线程独占读写（内存轻量映射，带 LRU 上限） |
| **`PromptAssembler`** | 纯内存无副作用拼装器：负责工具筛选/渐进还原、分层拼装、批遮罩替换、畸形参数修复与 `CacheHints` 标记 | 纯函数逻辑，易于单元测试 |

---

## 3. 消息契约（Command、协同请求与 Event）

按照 [protocol.md](../foundation/protocol.zh.md) 的能力微契约原则，本节定义 `Context` 处理的入站 `Command`、对外发起的协同指令以及出站 `Event`。

### 3.1 入站 Command

#### `ContextAssemble`（核心组装指令）

由 `Orchestrator` 在每个 Step 发起 `ModelGenerate` 之前调用（`Orchestrator` 不再亲自拉取历史）。

```text
WorkingStateItem
├── title: String
└── status: Pending | InProgress | Done | Blocked

WorkingState                           // 由 Orchestrator 维护并传入的任务进度卡
├── goal: String                       // 本轮/当前任务核心目标
├── goal_seq: u64                      // 目标更新序号
├── items: Vec<WorkingStateItem>       // 阶段性 TODO / 进展清单
├── constraints: Vec<String>           // 用户明确提出的关键约束（可选）
├── active_files: Vec<String>          // 当前重点关注或修改的文件路径
├── skill_positions: BTreeMap<String, u64> // 已注入技能在历史中的位置序号
└── skills: RunSkills                  // 当前 Run 已激活的技能正文与分页状态

ContextAssemble (Command)
├── session_id: SessionId              // 目标会话 ID
├── profile: ProfileSnapshot           // 本轮 Run 冻结的配置快照（含 config_revision）
├── expected_seq: u64                  // 当前会话已提交的最新 seq（用于本地缓存连续性校验）
├── committed_delta: Option<HistoryEntry> // 本步刚提交的单条增量（UserMessage 或 Step），供缓存命中时直接追加
├── working_state: Option<WorkingState>// 由 Orchestrator 传入的最新任务进度卡
├── last_usage: Option<TokenUsage>     // 本会话上一次 ModelGenerate 返回的真实用量（用于校准）
├── last_usage_seq: Option<u64>        // 上一次统计所对应的最新历史 seq
├── is_final_step: bool                // 实际末步在尾部附加收尾提示，保留原生工具列表
├── role: SessionRole                  // Standard | Manager | Worker（决定工具可见性与提示词引导）
├── allow_write: bool                    // 仅控制运行期扩展资格（mcp__* 与非只读扩展）；不进入 PromptKey，保证 read_only <-> write 不破坏前缀缓存
└── cancellation: CancellationToken    // 绑定对应 Run 的取消令牌
```

**回信（`Result<ModelInput, SystemError>`）**：

```text
ModelInput
├── model_id: String                   // 目标模型标识
├── system_prompt: String              // 分层组装完成、含静态目录与必要规则的顶层提示词
├── messages: Vec<ConversationMessage> // 经锚点转译、遮罩、清洗与重注入后的合法对话流
├── tools: Vec<ToolSchema>             // 会话冻结的原生工具
├── allow_hosted_web_search: bool      // 是否允许本步模型请求使用供应商托管搜索
├── extensions: ExtensionRoutes        // 允许发现的名称和已加载的有效绑定
├── cache_hints: CacheHints            // 逻辑缓存断点提示（见 protocol.md）
├── options: ModelOptions              // 透传自 ProfileSnapshot
├── estimated_input_tokens: u64        // 本次拼装后的预估输入 Token 数
├── remaining_input_tokens: u64        // 预留模型输出后可供后续输入使用的估计余量
└── stats: AssembleStats               // 是否触发了本次 Mask / Compaction 及对应 seq
```

> 失败语义：正常情况下均返回合法 `ModelInput`；仅当经过遮罩与摘要后仍超过目标模型 `context_window` 时返回 `SystemError::ContextOverflow`，或当会话不存在/存储与底层模型不可用时透传对应 `Tier 2 SystemError`。

#### 控制面消息响应

- **`RunCancelNotice` / `ShutdownSignal`（优先通道）**：主循环优先出队，立刻清理对应 `run_id`（或全部在途）的 `PendingAssembles` 状态并触发内部挂起 `ModelGenerate(InternalSilent)` 的取消令牌。

---

### 3.2 对外协同 Command 与订阅 Event

| 交互方向 | 消息名称 | 目标 / 来源模块 | 用途与触发时机 |
|---|---|---|---|
| **发起 Command** | `SessionLoad` | `Session` | **仅在 `SessionHistoryCache` 未命中、失效或 `seq` 不连续时**调用 `LoadView::Effective` 拉取 `SessionMeta`、锚点与有效条目重建缓存 |
| **发起 Command** | `SessionSaveMask` | `Session` | 触发批处理遮罩后，持久化最新的 `masked_until_seq` 基线锚点，并同步更新本地缓存 `latest_seq` |
| **发起 Command** | `SessionSaveCompaction` | `Session` | 触发兜底结构化摘要后，持久化 `compacted_until_seq` 与 `summary`，并同步更新本地缓存 |
| **发起 Command** | `SessionSavePrompt` | `Session` | 持久化组装后的系统提示词快照，供断线或重开会话时还原 |
| **发起 Command** | `ToolList` | `Tool` | 启动时及运行期按需拉取全量工具元数据（含 `exposure: ToolExposure`、`main_session_only` 与 `mode`） |
| **发起 Command** | `ModelList` | `Model` | 查询目标模型的 `ModelCapabilities`（`context_window`、`max_output_tokens`、`tool_calling` 等） |
| **发起 Command** | `ConfigGetContextConfig` | `Config` | 收到 `ConfigUpdated` 或检测到 `profile.config_revision > local_revision` 时拉取最新 `ContextConfig` |
| **发起 Command** | `ModelGenerate` | `Model` | 仅在触发兜底摘要时以 `ModelVisibility::InternalSilent` 调用 |
| **订阅 Event** | `ConfigUpdated` | `Config` | 含 `ConfigSection::Context` 时刷新 `ContextConfig` 预算与水位线阈值 |
| **订阅 Event** | `SessionTrashChanged` | `Session` | 收到会话进回收站或清除通知时，立即淘汰对应 `session_id` 的本地缓存 |

---

### 3.3 出站 Event

通过 `Bus` 非阻塞广播轻量观测事件，供 `Gateway` 界面提示（如“正在整理上下文”）与审计监控使用：

| 事件名称 | 核心字段 | 触发时机与语义 |
|---|---|---|
| **`ContextMasked`** | `session_id`, `masked_until_seq`, `masked_tool_outputs: usize`, `saved_tokens_est: u64` | 执行一次批处理观测遮罩并落盘基线后广播 |
| **`ContextCompacting`** | `session_id`, `target_until_seq` | 即将调用模型生成兜底摘要前广播，便于前端展示轻量等待态 |
| **`ContextCompacted`** | `session_id`, `compacted_until_seq`, `summary_tokens_est: u64` | 摘要生成并写入 `Session` 成功后广播 |

---

## 4. 核心机制详设

### 4.1 缓存优先的层级拼装与 `CacheHints`

主流 LLM 的 KV-Cache 均要求“从首个 Token 起的连续前缀完全一致”。`Context` 严格按**变化频率由低到高**分层排布，绝不把每秒抖动的时间或随机 ID 插进头部：

```text
[1. Tools 定义区]        冻结的原生工具及完整 Schema
[2. System 静态区]       Profile 指令和固定工具使用指引
                         ▲ cache_static_prefix = true
[3. 历史稳定基线区]      摘要、受保护的定义和遮罩历史
                         ▲ history_anchor_msg_index
[4. 活跃历史区]          按序追加的用户消息、完整步骤、工具变更与运行期技能
[5. 末步附注区]          达到运行上限或 Worker 需要汇报时提示模型总结
```

- **逻辑断点解耦**：`Context` 仅在 `ModelInput.cache_hints` 中标出上述逻辑边界（`cache_static_prefix` 与 `history_anchor_msg_index`），不感知底层 API 协议；由 [model.md](./model.zh.md#L187) 的 Anthropic 适配器按需映射为 `cache_control`，OpenAI 与 Gemini 适配器自然匹配前缀即可。
- **真实用量校准**：相比纯按字符估算全量 Token，`TokenCalibrator` 以上一轮返回的真实 `TokenUsage.input_tokens` 为基准线，只增量计算新增 `Step` 与状态变更的 Token 增量（中文与非 ASCII 字符按保守高权重系数估算，并叠加安全余量），既快又准。

---

### 4.2 固定原生工具与渐进式发现

同一会话首次组装时，`Context` 将 `system_prompt`、排序去重的原生 `tools` 和托管搜索开关冻结到 `SessionPrompt.prefix`。键包含平台、契约版本、子会话标记、会话角色、模型及工具能力、Profile 标识、系统指令、工具过滤器和搜索绑定。无关配置修订、扩展数量、技能目录、`allow_write` 模式切换、历史遮罩和压缩不触发重建。

- Linux、macOS 和 Windows 上支持工具调用的模型常驻 `files` 和 `shell`。`edit`、委派（标准会话为 `delegate_task`，混合 `Manager` 会话为 `worker`）、技能和搜索入口按权限、会话角色和模型能力选择。`InternalOnly` 始终隐藏。
- **按角色暴露工具**：`Standard` 会话可见 `delegate_task`；`Manager` 会话可见 `worker`（隐藏 `delegate_task`）；混合 `Worker` 子会话在 `read_only` 与 `write` 轮次共享完全一致的静态原生工具列表（包含 `edit`，隐藏全部委派工具），使 `resume` 命中前缀缓存。扩展资格仍按 `allow_write` 过滤（`allow_write = false` 时排除 `mcp__*` 与非 `ReadOnly` 扩展，不改动 `StaticPrompt`），`Orchestrator` 在运行期硬拒只读轮次的 `edit` 与 `mcp__*`。旧版 `delegate_task` 子会话仍通过 `tool_allowlist` 去掉 `edit`。
- **混合模式提示**：`Manager` 会话在 `files`、`edit`、`shell` 的描述后追加委派引导；系统提示鼓励在范围明确时直接用 `mode = "write"` 派发，或先并行 `read_only` 调研后再用 `resume = "<agent_id>"` 升级为 `mode = "write"`。
- `discover_tools` 和 `invoke_tool` 作为一对原生入口按权限提供。扩展工具统一通过这两个入口发现和调用。`ModelInput.extensions` 只供编排器校验，模型请求不含该路由表。
- 成功的发现结果原位携带完整 Schema。注册表新增、修改、删除以有序元数据记录追加到当前完整步骤之后。已加载工具更新时追加新版定义，撤销后立即停止路由。相同版本重复发现只返回已加载名称。
- `SessionSavePrompt` 在首次组装和状态变化时保存快照，写入成功后才能启动压缩。遮罩跳过受保护结果。压缩只合并覆盖范围内的更新，在摘要后按名称恢复每个有效工具的最新定义。未覆盖的发现保留原始调用和结果，避免重复和孤立的工具消息。
- [技能](skill.zh.md) 目录通过 `discover_skills` 查询。运行期正文按首次激活的序号固定插入，压缩跨过该位置后从内存恢复到摘要之后。会话存储和摘要请求均不含正文。

---

### 4.3 减负主线：定点批遮罩（Observation Masking）+ 兜底蹭缓存摘要

```mermaid
flowchart TD
    Calc["用真实 input_tokens 校准当前窗口占用率"] --> Check1{"超过遮罩水位线?<br/>(如可用预算 65%)"}
    Check1 -->|"否"| Keep["Append-Only 原样组装 (最优缓存命中)"]
    Check1 -->|"是"| Mask["执行定点批遮罩: 保护最近 K 步,<br/>替换旧工具输出正文为占位符"]
    Mask --> SaveMask["SessionSaveMask 持久化 masked_until_seq"]
    SaveMask --> Check2{"遮罩后仍超摘要水位线?<br/>(如可用预算 82%)"}
    Check2 -->|"否"| Done["恢复 Append-Only 稳态并返回 ModelInput"]
    Check2 -->|"是"| Compact["沿用热缓存前缀 + 尾部追加模板,<br/>调 ModelGenerate(InternalSilent) 生成交接摘要"]
    Compact --> SaveComp["SessionSaveCompaction 落盘并恢复受保护记录"]
    SaveComp --> CheckHard{"仍超出模型硬上限?"}
    CheckHard -->|"是"| Err["返回 Tier 2 ContextOverflow"]
    CheckHard -->|"否"| Done
```

1. **控制输出大小**。普通工具沿用单步预算和分页规则。`discover_tools` 按完整定义分页。连一个定义都放不下时返回明确的 `output_limit` 错误。组装后仍超过扣除输出预留的输入预算，则返回 `ContextOverflow`。
2. **第一主力 — 定点批遮罩（不调 LLM）**：
   - **只遮正文、不改骨架**：保留全部 `UserMessage`、`Assistant` 文本/工具调用意图、参数以及 `ToolResult` 的成功/失败与错误码，仅将 `seq <= masked_until_seq`（且保护最近 `K` 步原文不被遮罩）中冗余的工具输出正文与旧 `Thinking` 块替换为统一轻量占位符（如 `[observation masked: files.read src/foo.rs (1-400 lines, ~14 KiB)]`）。
   - **不粉饰失败，防死胡同循环**：工具报错的错误码与关键首行摘要予以保留，避免模型因“看不到失败事实”而重复踩坑。
   - **基线持久化保缓存**：通过 `SessionSaveMask` 固化 `masked_until_seq`；在下次触及水位线之前，无论后续再跑多少步，**`seq <= masked_until_seq` 的前缀永远保持一致**，进程重启恢复也能精准命中缓存。
3. **兜底防线 — 蹭缓存结构化摘要（Compaction）**：
   - 仅当批遮罩已无法压低水位、逼近硬上限（如 `82%`）时触发。
   - **选定完整 Step 边界**：划定 `compacted_until_seq`，强制保留最近 `M` 步完整工作集原文不被压缩。
   - **摘要输入**。`InternalSilent` 请求复用系统提示词与本地原生工具，关闭托管搜索。只发送上次摘要与本次覆盖范围内的历史。已加载定义所在的发现结果用简短占位保留调用配对，注册表增量、运行期技能正文和受保护的近期步骤全部留在摘要输入之外。
   - **结构化交接模板**：强制输出四个固定小节——`1. 用户原始目标与核心约束`、`2. 已完成事项与关键技术决策`、`3. 关键文件路径与重要符号`、`4. 当前报错卡点与下一步待办`。

---

### 4.4 `SubAgent` 分支折叠与状态/规则重注入（Rehydration）

1. **单层子代理分支折叠与混合角色（Context Folding）**：
   - `Context` 根据 `SessionMeta.parent_session_id`、`ContextAssemble.role` 与 `ContextAssemble.allow_write` 推导有效角色：子会话为 `Worker`（`allow_write = false` 为只读，`allow_write = true` 为可写）；根会话在混合模式下为 `Manager`，否则为 `Standard`。子代理严格只有一层且无嵌套：
     - **主会话（`Standard`）**：在 `tool_allowlist` 允许时注入 `delegate_task` 工具并在系统提示中引导模型——遇到跨多文件大范围排查、多路并行独立调研或高噪音检索子任务时，优先通过 `delegate_task`（支持单步并发）下发**自包含的完整任务指令**（附明目标路径、约束与期望结论格式）给只读子 Run，主会话只接收结构化结论，从源头隔离探索噪音；
     - **混合 Manager（`Manager`）**：暴露 `worker`（隐藏 `delegate_task`）。提示词将其定位为规划/编排/评审者（`Manager -> Worker`），引导在范围清晰时直接派发 `mode = "write"`，或并行 `read_only` 调研后通过 `resume = "<agent_id>"` 无缝升级为 `mode = "write"`，避免重复读文件；
   - **Worker 系统提示词**来自 `vela-context/prompts/worker.md`，后接统一的 `## Worker Modes` 说明与可用工具引导，不随 `allow_write` 变化。每次委派的任务消息首行附加 `[mode=read_only]` 或 `[mode=write]` 约束当前轮次，确保 `resume` 跨模式续聊时 `tools`、`system_prompt` 与历史消息字节级一致。只读轮次由 `Orchestrator` 运行期硬拦截（`edit` 和 `mcp__*` 返回 `PolicyDenied`，非 `ReadOnly` 扩展不具资格）。只有旧版 `delegate_task` 可以通过独立的 `core.subagent_profile` 追加专用指令（并继续通过 `tool_allowlist` 去掉 `edit`）。
2. **压缩后的恢复**。当摘要覆盖本轮用户请求时，从 `WorkingState.goal` 恢复目标。对于混合模式的 Worker，`Context` 根据本轮的 `allow_write` 在 `[Current task]` 下重新生成模式标记，即使目标文本为空也会保留该标记。按原有位置还原未被摘要覆盖的技能和工具定义。普通工具循环以实际结果收尾，不追加临时进度卡。

---

### 4.5 历史协议清洗与模型能力适配

1. **畸形 `ToolCall` 安全清洗**：按 [model.md](./model.zh.md#L159) 约定，若历史 `StepRecord` 中存在 `ToolArguments::Malformed { raw, error }`，组装 `messages` 时自动将其参数字段包装为合法 JSON 对象（如 `{"_malformed_raw": "...", "_parse_error": "..."}`），并配合后随的 `InvalidToolArgs` 工具结果交给模型自纠，杜绝上游 API 返回 `400`。
2. **`Compaction` 锚点转译**：将 `Session` 返回的 `Compaction.summary` 转译为模型可理解的合法前情上下文消息（如带明确标签的前导 `User` 摘要块），保证消息角色交替与工具配对合法。
3. **能力边界与末步汇报**。若 `tool_calling == false`，清空 `tools`。当 `is_final_step == true` 时，保留原生工具定义，在对话尾部提示模型总结。混合 Worker 末步关闭托管搜索，要求返回可见的证据、覆盖范围和待查事项。只读 Worker 在模型明确支持 `low` 时，仅将显式高于 `low` 的末步推理降至该档，未设置、`off`、`minimal` 保持不变。对于声明上下文窗口至少 65,536 token 且最大输出超过 16,384 token 的模型，只读 Worker 单次生成最多请求 16,384 token，保留更小的 Profile 上限。Anthropic 的 Budget 模式请求也会限制 thinking 预算，至少保留少量输出余量（最多 4,096，或 `max_tokens` 的四分之一）。用户消息保留图片块，每个 32 × 32 像素的图块按一个 token 估算，宽高分别向上取整。

---

### 4.6 本地历史缓存与一致性机制（Cache-Aside）

为避免每个 Step 都向 `Session` 发起全量 `SessionLoad` 导致无谓的总线与 SQLite 查询开销，`Context` 在主循环内维护一份有界的 `SessionHistoryCache`（按最近活跃会话做 LRU 淘汰）：

1. **初次加载或未命中时拉取（Load on Miss）**：
   - 仅当出现以下任一情况时，才向 `Session` 发送 `SessionLoad(Effective)` 全量重建该会话本地缓存：
     1. 该 `session_id` 首次访问或已被 LRU 淘汰；
     2. 本地缓存被 `SessionTrashChanged` 失效事件标记为脏；
     3. 校验 `expected_seq` 不连续（即 `committed_delta` 不满足 `seq == cached.latest_seq + 1`，或无增量时 `expected_seq != cached.latest_seq`）。
2. **常规连续步零 `SessionLoad` 命中**：
   - 同一会话推进过程中，本地缓存已就绪且 `committed_delta.seq == cached.latest_seq + 1` 时，直接在内存中将这条新增的 `UserMessage` 或 `Step` 追加到缓存尾部并推进 `latest_seq`，**无需任何跨模块读取请求**。
   - 当 `Context` 自身触发 `SessionSaveMask` 或 `SessionSaveCompaction` 并拿到 `Session` 回信分配的新 `seq` 时，同步更新本地缓存中的 `masked_until_seq` / `Compaction` 锚点（并裁剪掉已摘要条目）及 `latest_seq`，确保下一步继续命中本地缓存。
3. **会话进回收站主动淘汰与一次性子会话缓存隔离**：
   - 订阅 `SessionTrashChanged` 事件；一旦会话移入回收站或彻底清除，立刻淘汰该会话的本地缓存，杜绝读取陈旧历史。
   - **子会话旁路隔离（防 LRU 刷洗）**：单层 `SubAgent` 子会话（`SessionMeta.parent_session_id.is_some()`）生命周期仅有一轮 `Run`，`Context` 将其放入极小容量的独立子会话临时槽位（不进入主 `SessionHistoryCache` 与 `TokenCalibrator` 的主 LRU 队列），避免一次并行派生多个子 Run 把热门主会话挤出热缓存。

---

## 5. `ContextAssemble` 状态机流程

```mermaid
stateDiagram-v2
    [*] --> CacheLookup: 收到 ContextAssemble
    CacheLookup --> Evaluating: 本地缓存命中 (O(1) 追加 committed_delta) 且元数据就绪
    CacheLookup --> LoadData: 缓存未命中 / seq 不连续 / 缺元数据
    LoadData --> Evaluating: 拉齐 SessionLoad(Effective) + 缺失的 ToolList / ModelCapabilities
    Evaluating --> AssembleReady: 未超遮罩水位线 (Append-Only)
    Evaluating --> SaveMask: 超过遮罩水位线 -> 计算批遮罩方案
    SaveMask --> CheckingAfterMask: SessionSaveMask 落盘并更新本地缓存
    CheckingAfterMask --> AssembleReady: 遮罩后未超摘要水位线
    CheckingAfterMask --> RunCompact: 仍超摘要水位线 -> 蹭缓存调 ModelGenerate(InternalSilent)
    RunCompact --> SaveCompact: 收到结构化摘要 -> SessionSaveCompaction 落盘并更新本地缓存
    SaveCompact --> AssembleReady: 恢复受保护的工具定义、运行期技能与任务目标，检查输入预算
    SaveCompact --> OverflowError: 仍超模型 context_window
    LoadData --> Cancelled: 优先通道 RunCancelNotice
    SaveMask --> Cancelled: 优先通道 RunCancelNotice
    RunCompact --> Cancelled: 优先通道 RunCancelNotice
    SaveCompact --> Cancelled: 优先通道 RunCancelNotice
    AssembleReady --> [*]: 回信 ModelInput
    OverflowError --> [*]: 回信 SystemError::ContextOverflow
    Cancelled --> [*]: 中止在途调用并收口
```

---

## 6. 错误归属与观测指标

### 6.1 错误归属

| 场景 | 错误归属 | 处理方式 |
|---|---|---|
| 经批遮罩与兜底摘要压缩后，仍超出模型最大上下文窗口 | Tier 2 `SystemError::ContextOverflow` | 返回给 `Orchestrator` 终止当前 `Run` 并明确提示用户 |
| `SessionLoad` / `SessionSaveMask` / `SessionSaveCompaction` 失败 | Tier 2 `SystemError::SessionNotFound` / `StorageError` | 立即中止组装并上抛终止当前 `Run` |
| 兜底摘要调用 `ModelGenerate` 遭遇鉴权或服务不可用 | Tier 2 `SystemError::ModelProviderError` | 中止当前 `Run` 并保持 `Session` 停在上一合法锚点 |
| 上游请求缺少或不存在指定的 `Profile` / 路由模型 | Tier 2 `SystemError::ProfileNotFound` / `ModelProviderError` | 提前拦截返回，不发起无效推理 |
| 收到 `RunCancel` / `CancellationToken` 触发 | 非故障（正常取消流程） | 立即中断挂起等待与内部摘要生成，交由 `Orchestrator` 收口 |

### 6.2 运行时观测指标

- **缓存友好度与组装延迟**：`SessionHistoryCache` 命中率与 Miss 重载次数、静态前缀变更率、平均历史前缀复用长度、`ContextAssemble` P50/P95 耗时；
- **减负与压缩效果**：批遮罩（`ObservationMask`）触发次数与平均释放 Token 数、兜底摘要（`Compaction`）触发次数与耗时、`ContextOverflow` 触发次数；
- **渐进披露与校准精度**。统计启用扩展发现的步数，以及估算 Token 与下步真实 `TokenUsage.input_tokens` 的误差。
