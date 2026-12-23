[English](runner.md) | **中文**

# 测试执行器模块详细设计

> 本文是 [Core 全流程集成测试架构](../architecture.zh.md) 的配套设计，定义用例契约、资源隔离、执行流程与结果判定。Core 入口见 [vela-core 设计](../../foundation/core.zh.md)。

---

## 1. 模块定位与设计原则

启动器管理测试进程与批次，进程内的测试执行器管理用例生命周期。每个用例使用独立的工作区、SQLite 数据库、模型模拟器和 `VelaCore` 实例。`vela-core` 负责 Core 的模块装配和停机，执行器通过其公开 API 管理实例。

### 职责边界

| 协作方 | 职责 |
| --- | --- |
| 启动器 | 启动一个测试进程，监督批次硬超时，回收进程和批次临时目录，写入批次结束记录 |
| 场景 | 声明配置覆盖、模型预期、操作步骤和通过条件 |
| 执行器 | 创建资源，调用 Core，收集断言，统一清理并写入用例终态 |
| [测试客户端](./gateway-client.zh.md) | 封装 `VelaClient`，关联请求与应答，按条件等待事件 |
| [模型模拟器](./model-mock.zh.md) | 提供本地 Provider 端点，执行模型脚本，返回匹配结果 |
| [事件记录](./reporting.zh.md) | 按批次追加记录，供查看器独立读取 |

### 核心设计准则

1. **用例资源隔离**。用例独占 Core 和本地资源，同批次通过 `case_id` 区分记录。单独执行用例和并发执行时使用同一套生命周期。
2. **通过公开行为判定**。场景从客户端应答、事件、会话快照、文件副作用和模型请求取得断言证据。
3. **失败统一收口**。从准备阶段开始登记已获得的资源。失败时保留原始错误和已有记录，再按依赖顺序清理。

---

## 2. 内部架构与执行拓扑

```mermaid
flowchart LR
    Launcher["启动器 / 进程硬超时"] --> Runner["测试执行器"]
    Case["用例声明"] --> Runner
    Runner --> Resources["用例资源（工作区、配置、SQLite、本地端点）"]
    Runner -->|"boot / open_client / shutdown"| Core["VelaCore"]
    Core -->|"VelaClient"| Client["测试客户端"]
    Runner -->|"执行与验证"| Scenario["场景步骤"]
    Scenario --> Client
    Scenario -->|"等待请求 / 检查副作用"| Resources
    Runner -->|"状态、断言和错误"| Reporting["批次事件记录"]
    Launcher -->|"批次元数据和进程结果"| Reporting
```

| 状态 | 所有者 | 生命周期 |
| --- | --- | --- |
| `batch_id`、批次目录、硬截止时间 | 启动器 | 从子进程启动前到子进程退出、残留临时资源清理与批次结果写入 |
| 日志队列和 `seq` | 测试进程 | 进程内唯一的写入线程独立于各用例的 Tokio 运行时，逐例确认记录写入 |
| 临时目录、本地模拟器、`VelaCore`、测试客户端 | 单用例执行 | 准备成功一项即登记，清理时逐项释放 |
| 会话、Run 和审批标识及事件游标 | 当前场景 | 从产生标识的应答或事件获取，在后续步骤显式传递 |
| 断言、首个导致失败的错误、附加错误 | 单用例执行 | 执行中收集，清理后用于生成最终结果 |

---

## 3. 用例契约与测试配置

| 场景声明 | 执行器提供的语义 |
| --- | --- |
| 用例标识与名称 | `case_id` 在批次内唯一，供事件关联和用例筛选 |
| 配置覆盖 | 在测试默认配置上，仅覆盖本用例要验证的画像、策略或超时等字段 |
| 模型预期 | 在首个场景操作前完成登记，按请求与响应脚本运行 |
| 操作步骤 | 通过测试客户端操作会话，按需等待模型请求，检查临时工作区 |
| 通过条件 | 比对预期终态、模型请求、已提交历史与所需副作用，记录实际结果 |

### 3.1 用例与测试集的定义方式

一个 **test case** 是独立运行与报告的最小单元，拥有自己的配置、模型预期、场景、断言和截止时间。一个 **test suite** 是一组相关用例和默认参数，用于方便地运行、筛选和查看报告。Suite 提供默认值，用例可以选择性覆盖。Runner 为每个用例创建独立的 Core、会话、端点和数据库。受 Core 的进程内单实例约束，Runner 在启动前取得进程内锁，在 Core 停机后释放。单例与顺序 Suite 将锁等待计入用例总预算，有界并发 Suite 为它单独计时。

用例在 Rust 集成测试中定义。推荐做一个小型、强类型的 **Rust 用例 DSL**，通过 builder 描述名称、标签、配置覆盖、模型响应脚本和超时，再为包含状态条件的操作提供 Rust 场景函数。用例定义负责说明“要检查什么”，场景函数负责说明“如何驱动”。模型供应商响应流可通过小型响应脚本定义，因为它是 HTTP 响应数据；Approval ID、Run ID、断言及条件分支仍由 Rust 中的运行值控制。[DSL 接口、类型和场景示例](./case-dsl.zh.md)

不单独发明或执行 YAML、JSON、JavaScript 等通用测试语言。场景需要拿到异步生成的 ID、检查事件后再审批或取消、读取工作区副作用以及动态选择后续操作。这些能力天然依赖类型信息和 Rust 条件表达式。通用解释器会再增加语法、变量作用域、错误定位及调试成本；重复的 HTTP 增量和简单响应仍可用 Rust 数据结构或 fixture 构造。

### 3.2 配置与预期继承

测试配置由显式优先级组成。仓库的通用测试默认值先应用，suite 默认值覆盖仓库默认值，再应用用例配置。执行器对**有效配置**校验必需的 Provider、模型与画像，在启动 Core 前生成本地 TOML。模型预期按用例完整登记。报告记录经过脱敏的覆盖字段和值。审批用例在用例层固定 `policy_mode = "interactive"`，将 `files` 和 `edit` 加入有效画像允许的工具范围，并使用工作区内相对路径及 `content` 参数。有效策略应保留审批路径，静态规则不得提前放行或拒绝该调用。

```mermaid
flowchart LR
    Repo["仓库测试默认值"] --> Suite["Suite 默认配置与标签"]
    Suite --> Case["用例配置覆盖"]
    Case --> Validate["校验有效配置"]
    Validate --> Config["本用例 TOML + VelaOptions"]
    Case --> Expectations["本用例完整模型预期"]
    Case --> Scenario["本用例 Rust 场景函数"]
    Expectations --> Runner["独立用例执行"]
    Scenario --> Runner
    Config --> Runner
```

### 3.3 目录与组织方式

`core/e2e/` 是 Workspace 中名为 `core-e2e` 的包。测试支撑代码位于 `src/`，黑盒场景统一通过 `tests/e2e.rs` 注册。

`e2e.rs` 挂载场景、Suite 并发审计和批次支持模块。各业务场景调用 `run_case`，通过 `#[ignore]` 由带进程监控的启动器显式运行。一次场景测试进程对应一个 `batch_id` 和一个写入线程，并发用例共用该线程。libtest 根据测试名过滤，`suite_id` 和标签供报告分组和筛选。并发审计由常规 `cargo test` 运行，并使用独立的临时报告目录。

本地和 CI 使用 `core-e2e-run` 执行受监督的批次。启动器从 Cargo 的 JSON 输出获取 `e2e` 测试可执行文件。内部构建使用 `target/core-e2e-build`，以便区分 Windows 上正在运行的启动器与 Cargo 测试构建。启动器向 libtest 传入 `--ignored` 和调用方的测试筛选参数，默认 `--test-threads=1`。批次目录和硬期限在编译成功后初始化。默认输出到 `target/core-e2e-runs/<batch_id>`，CI 在成功与失败时都可归档该批次目录。

```sh
# 整跑
cargo run -p core-e2e --bin core-e2e-run
# 精确单跑
cargo run -p core-e2e --bin core-e2e-run -- --exact scenarios::conversation::history_is_preserved
# Cargo 直接过滤单跑
cargo test -p core-e2e --test e2e scenarios::conversation::history_is_preserved -- --ignored --exact
# CI 归档步骤始终执行，batch_id 取自本次启动器输出
tar -czf core-e2e-report.tar.gz -C target/core-e2e-runs "$batch_id"
```

Cargo 直接运行时，测试进程把 `events.jsonl` 写入 `target/core-e2e-direct/<batch_id>`。受监督的批次通过环境传入 `batch_id`、报告目录和批次临时根。临时根由启动器持有，用例在根下创建自己的临时目录。硬超时默认 300 秒，可用启动器的 `--batch-timeout-secs` 选项覆盖，其余参数交给 libtest。超时后启动器终止并回收直接启动的测试进程，再清理残留临时目录，写入批次结果并返回非零退出码。CI 的任务时限应长于编译、批次硬超时与启动器收尾所需时间。

#### 同一个 Core 上的多 session 压测

`scenarios::concurrency::multiple_sessions_run_concurrently` 默认在同一个 Core 上跑 8 个独立 session。每轮向本地模型模拟器派发请求，首段文本发出后保持流打开。测试收到本轮所有 Run 的首段文本才解除门控，并核对每个 Run 的事件归属、输出和 SQLite 历史。配置只作用于该用例，其中的 Core 活跃 Run 上限、模拟 Provider 并发以及 Gateway 和报告队列容量会随负载调整。

从仓库根目录运行以下 PowerShell 命令可以执行两轮、共 8,192 个 session 的压测，每轮要求达到 4,096 个 session 同时流式响应。

```powershell
$env:VELA_E2E_LOAD_CONCURRENCY = '4096'
$env:VELA_E2E_LOAD_SESSIONS = '8192'
$env:VELA_E2E_LOAD_TIMEOUT_SECS = '240'
cargo run -p core-e2e --bin core-e2e-run -- --batch-timeout-secs 300 --exact scenarios::concurrency::multiple_sessions_run_concurrently
```

`VELA_E2E_LOAD_CONCURRENCY` 取至少 2 的整数。`VELA_E2E_LOAD_SESSIONS` 默认为并发数，可设得更大以执行多轮，每轮最多达到指定并发数。`VELA_E2E_LOAD_TIMEOUT_SECS` 控制用例预算，8 个及以下 session 默认 30 秒，更大的负载默认 240 秒。批次硬超时还要覆盖用例收尾。用例在目标并发、Run 完成或历史验证失败时退出非零，并保留已生成的报告。 [报告指标](./reporting.zh.md#42-终端状态重建与指标)

### 3.4 Suite 调度与并发边界

`run_suite` 按声明顺序逐例执行到终态确认，收集每个用例的结果。`CaseRunner::run_suite_concurrent` 显式传入并发上限和 Core 槽位等待时限。汇总结果始终沿用声明顺序，JSONL 按每条记录实际入队后的批次 `seq` 排序。程序化入口由调用方持有 `BatchReporter`，等所有用例结束后可调用 `shutdown()` 确认批次文件已排空。

并发上限涵盖已经进入调度的完整用例生命周期。各 case 可并行启动随机端口模拟器、准备工作区与配置，并在 Core 停机后清理资源。Core 槽位从启动前持有到停机后，也覆盖用例内重启。仍在 Suite 调度队列里的用例尚未开始计时。进入生命周期后，有界并发模式只在等待 Core 槽位期间暂停用例预算，等待超时由单独的时限约束。释放槽位后，下一个用例可以启动 Core，前一个用例继续回收自己的模拟器和文件。

```sh
# 通过 libtest 并发运行场景，由启动器管理报告和进程硬超时
cargo run -p core-e2e --bin core-e2e-run -- --test-threads=4
# 用 3 个在途用例审计有界并发 Suite、SQLite WAL 和批次记录
cargo test -p core-e2e --test e2e suite_audit::bounded_suite_isolates_workspaces_sqlite_and_journal
```

### 3.5 用例定义校验

用例目录在同一测试进程内校验 `suite_id` 和 `case_id` 的唯一性。执行器在启动 Core 前检查 ID 和标题非空、标签满足命名约定、模型脚本非空或显式声明无模型请求、端点与必需 Provider 配置可以生成、超时大于零。校验失败返回带配置路径或脚本条目编号的定义错误。

模型预期按顺序匹配请求。每条预期提供名称和带路径的 matcher，未声明约束的动态字段允许变化，避免把模型请求所有字段都冻结成容易碎裂的快照。各 case ID、case 超时、有效配置覆盖、模型脚本条目序号、Scenario 步骤名和失败的 matcher 均写入事件记录，回放记录时能定位到具体声明。

执行器先监听 `127.0.0.1:0` 以取得模型端点，再生成用例 TOML。测试场景使用 `default_protocol = "chat_completions"` 的 Provider，`base_url` 指向 `http://127.0.0.1:<port>/v1`。测试配置指定 Provider、模型和默认画像，实际请求路径由 `vela-model` 生成。[Core 生命周期测试中的配置示例](../../../crates/vela-core/tests/core_lifecycle_tests.rs)

执行器通过 `VelaOptions` 显式设置 `working_directory`、`user_config_path` 和 `session_db_path`，并选用 `SessionBackend::Sqlite`。配置查询默认使用用例独占的 `MapEnv`。Session 和 Tool 共享本用例的工作区，数据库和配置文件位于用例临时目录内。事件记录存放在独立的批次目录，以便用例清理后回看。[VelaOptions](../../../crates/vela-core/src/config/mod.rs)

---

## 4. 用例生命周期与结果收口

### 4.1 准备与执行

1. `run_case(&batch, &suite, case_id)` 校验声明并登记 `case_started`。启动本地端点并登记模型脚本后，执行器生成和验证独占的 `core.toml` 和 `providers.toml`，再在阻塞任务中调用 `VelaCore::boot(options)`。准备阶段的错误也进入统一清理。`CaseRunner` 可配置批次临时根和清理预算。
2. 调用 `VelaCore::open_client()`，启动收帧循环，再执行场景。执行器在场景及其断言的异步边界捕获可展开的 panic，记录阶段、步骤及 panic 信息，然后用仍由执行器持有的资源执行清理。进程级异常由启动器处理。
3. 用例 `timeout` 覆盖准备、场景和核对，从进入 `run_case` 起计时。等待取步骤截止时间与用例剩余时间的较早者。同步 `boot` 和 `shutdown` 在阻塞任务上运行，任务句柄保存在执行器中。等待超时后转入清理并在清理预算内继续等待已启动的任务。若晚到的 `boot` 成功，仍需显式关闭其返回的 Core。

`spawn_blocking` 中已开始的调用会继续运行。Bus 在停机 grace 到期后仍会 `join()` 模块线程。用例结束有独立清理预算，进程级硬期限由启动器在进程外执行。[启动就绪等待](../../../crates/vela-bus/src/runtime.rs#L244) · [停机线程回收](../../../crates/vela-bus/src/runtime.rs#L392)

### 4.2 验证与判定

| 场景 | 通过条件 |
| --- | --- |
| 两轮流式对话 | 两轮均收到预期文本和成功终态，第二轮模型请求包含第一轮历史。通过 `load_session` 按 `run_id` 核对 `UserMessage`、`Complete` Step 及文本。关闭旧 Core，复用同一 SQLite 路径启动新 Core，再对同一会话执行同样的回读断言 |
| 工具审批与回传 | 目标 Run 发出匹配的 `ApprovalRequired`，审批前目标文件未创建。`AllowOnce` 后文件内容符合预期，后续推理携带匹配的 `tool_call_id` 与成功文本。会话历史含同一 Run 的 `Complete` 工具 Step，调用 ID 和 `ToolOutcome::Success` 与场景预期一致 |
| 流式取消与恢复 | 首条文本增量触发取消，等待受理、目标 Run 的 `RunCancelled` 和模拟器观测到的第一条 HTTP 响应流对端关闭。恢复轮在这些信号到齐后发起。按 Run 回读历史，确认取消轮保留用户输入且没有提交半截助手 Step，恢复轮输入和助手 Step 完整，模型请求总数与脚本一致 |
| 文件读取与范围分片 | 核对 `files` 批处理读取、多行区间分片以及 `WorkingState.active_files` 追踪行为 |
| 断线重试与服务端报错 | 核对流式断线触发 `ModelStreamReset` 后的重连恢复，以及 HTTP 错误状态码触发 `RunFailed` 收口 |
| 多会话并发隔离 | 核对同进程多会话并发执行时的工作区、事件流与结果完全隔离 |

这些场景均需核对模型脚本全部消费，且模拟器没有记录额外请求、字段差异或脚本执行错误。Run 终态只证明该次 Run 收口，执行器仍需完成场景断言和清理才能判定用例结果。

### 4.3 停机与清理顺序

清理预算从离开准备、执行或核对阶段起算，默认 15 秒。等待阻塞任务、释放资源和提交用例终态到队列共用这份预算。终态已提交后的写入确认受进程硬期限约束。场景 A 在核对阶段重启 Core 时，关闭客户端并检查旧 Core 的停机报告，在当前用例截止时间内复用配置、数据库和模拟器启动新 Core。最终清理以已登记的资源为准。

1. 收口场景操作和事件等待，调用 `TestClient::close`。连接任务调用 `VelaClient::close` 并退出，执行器等待任务完成。
2. 收回已到期的启动任务并对它交回的 Core 停机，或对当前已启动的 Core 调用 `VelaCore::shutdown`，检查 `ShutdownReport.timed_out`。本地 Provider 在此期间保持可用。
3. 停止模拟器并回收 HTTP 连接和脚本任务，汇总停机期间记录的额外请求，再显式清理临时目录并检查清理结果。
4. 等待该用例的记录生产方收尾，再追加最终 `Passed` 或 `Failed` 并等待写入确认。主体已失败时保留原始原因，并附加停机、清理或报告错误。主体断言通过但清理或报告失败时，最终仍为 `Failed`。

清理预算耗尽时，将已知根因与超时阶段尽力写入记录和 stderr。若仍有活动任务可能访问依赖资源，执行器保留清理任务和资源句柄，继续等待资源回收。`case_finished` 留空，进程级硬期限由启动器负责。启动器在回收进程后删除剩余临时目录。查看器依据批次结束记录把缺少 `case_finished` 的用例显示为 `Interrupted`，保留已有诊断。

---

## 5. 错误归属与可观测性

| 错误 | 记录内容 |
| --- | --- |
| 配置、端点或 Core 启动失败 | 用例阶段、失败操作、原始错误 |
| 客户端调用失败或等待超时 | 操作、请求或 Run 标识、等待条件，以及原始错误 |
| 断言或模型预期失败 | 断言名称、预期与实际、关联请求或文件路径 |
| 停机或资源清理失败 | 超时模块或失败资源，以及与原始错误的关系 |
| 批次记录写入失败 | 将写入错误返回给执行入口，正常回收用例资源 |
