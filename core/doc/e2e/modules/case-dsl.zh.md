[English](case-dsl.md) | **中文**

# 测试集与用例 DSL 设计

> 本文定义 `core-e2e` 测试集、测试用例、模型交互脚本和 Rust 场景的声明方式。它是 [全流程集成测试架构](../architecture.zh.md) 与 [测试执行器模块设计](./runner.zh.md) 的配套设计文档。本文的 Rust 代码块随 `cargo test -p core-e2e --doc` 编译。可运行示例见 [Runner 自检](../../../e2e/src/harness/runner/tests/lifecycle.rs)。

---

## 1. 目标与设计取舍

DSL 的目标是让新增测试用例集中描述测试目的、模型响应、场景操作与验收条件。测试作者能从一个声明看清模型收到什么、用例做了什么、什么结果算通过。测试执行器负责实例隔离、Core 启停、超时管理、最终校验和事件记录。

用 **Rust 强类型 DSL** 描述用例元数据和模型 Provider 响应脚本，用 Rust 异步函数实现需要运行时状态的场景。DSL 采用普通结构体、builder 方法和闭包式匹配器，不实现独立语法解析器或解释器。模型输出数据可以声明式组织，分支、审批 ID、取消时机、断言和工作区检查由 Rust 代码表达。

用例包含三类输入。

1. **测试规格**，标识、标题、标签、超时和配置覆盖。
2. **模型脚本**，本用例预期收到的请求条件与返回的文本、工具调用、HTTP 错误或受控流。
3. **场景**，通过 `ScenarioContext` 操作真实 Core、等待事件和请求、检查持久化历史与工作区。

执行器独立运行并隔离每个 case。Suite 可以提供可继承的默认配置、超时和标签，不能共享 Core、数据库、HTTP 模拟器、请求队列或场景运行状态。

---

## 2. 用户侧入口与用例定义

### 2.1 suite 定义

Suite 是有稳定 ID 的用例目录，用于维护默认值和报告分组。测试模块使用 Rust 函数声明 suite。一个测试进程通过只读用例目录校验 suite 和 case ID，libtest 负责运行筛选。

```rust
# use std::time::Duration;
# use core_e2e::{SuiteDefaults, Tag, TestCase, TestConfig, TestSuite};
# fn history_is_preserved_case() -> TestCase {
#     TestCase::new("conversation.history-is-preserved", "对话历史回读")
# }
fn conversation_suite() -> TestSuite {
    TestSuite::new("conversation")
        .defaults(SuiteDefaults {
            timeout: Duration::from_secs(30),
            config: TestConfig::default(),
            tags: vec![Tag::new("core-e2e")],
        })
        .case(history_is_preserved_case())
}
```

Suite 默认配置应用于所属用例。每个选中的测试入口分别调用 Runner，由 Runner 创建用例上下文和外部资源。

### 2.2 case 定义

```rust
# use std::time::Duration;
# use core_e2e::{MessageMatcher, ModelExchange, ModelResponse, RequestMatcher};
# use core_e2e::{TestCase, TestConfigOverride};
# mod scenario {
#     use core_e2e::{ScenarioContext, ScenarioFuture};
#     pub fn history_is_preserved<'a>(_: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
#         Box::pin(async { Ok(()) })
#     }
# }
fn history_is_preserved_case() -> TestCase {
    TestCase::new(
        "conversation.history-is-preserved",
        "后续轮次包含此前已提交的对话历史",
    )
    .tags(["conversation", "history", "streaming"])
    .config(TestConfigOverride::profile("assistant"))
    .model_script([
        ModelExchange::new("first-answer", ModelResponse::text_sse(["hello", " there"]))
            .request(RequestMatcher::user_text("hello")),
        ModelExchange::new("second-answer", ModelResponse::text_sse(["history received"]))
            .request(RequestMatcher::messages_include_all([
                MessageMatcher::user_text("hello"),
                MessageMatcher::assistant_text("hello there"),
                MessageMatcher::user_text("continue"),
            ])),
    ])
    .timeout(Duration::from_secs(20))
    .scenario(scenario::history_is_preserved)
}
```

`TestCase::new` 的 ID 在所有已发现用例中唯一，供事件记录和报告筛选使用。标题供测试报告显示。标签允许在报告中按能力、模块和测试类型组合筛选。配置覆盖只表达本用例实际需要改变的字段。

DSL builder 返回完整的 `TestCase` 值。case 建立后不再做隐式全局修改。Rust 类型约束模型响应类型和请求匹配器类型，缺少模型步骤、错误的响应结构或场景签名在编译或 case 验证阶段明确报错。

---

## 3. DSL 数据模型与配置解析

### 3.1 概念类型

| 类型 | 必需字段或能力 | 职责 |
| --- | --- | --- |
| `TestSuite` | `suite_id`、`defaults`、`Vec<TestCase>` | 提供目录与默认值，维护 case 发现顺序 |
| `SuiteDefaults` | 测试配置默认值、默认超时、默认标签 | 为所属用例补充默认项 |
| `TestCase` | `case_id`、`title`、覆盖配置、标签、模型脚本、超时、`ScenarioFn` | 描述一个独立可运行、可报告的测试 |
| `TestConfig` | Core 配置 TOML 和 `VelaOptions` 可表达的启动参数 | 生成隔离用的用户配置与 Core 选项 |
| `TestConfigOverride` | 对 TOML 路径和值的显式局部变更 | 覆盖指定 suite 或仓库默认字段 |
| `ModelExchange` | `step_id`、`RequestMatcher`、`ModelResponse` | 描述单次预期 HTTP 请求和 Provider 响应 |
| `ScenarioFn` | 接受 `&mut ScenarioContext` 并返回 `ScenarioFuture<'_>` 的函数指针 | 驱动 Core，执行断言，返回结构化场景错误 |
| `ScenarioContext` | 当前 case 的 client、mock 控制器、工作区断言及 deadline | 提供场景专用的类型化操作与等待方法 |
| `RunObservation` | `run_id` 与发送 `RunStart` 前记录的事件游标 | 用于定位早于应答到达的事件，并限定后续等待所属的 Run |

以上类型通过 Builder 模式声明用例与测试集，保持统一的声明语法与生命周期安全。

### 3.2 配置优先级

构造有效测试配置时依序应用以下层次。

| 优先级 | 来源 | 说明 |
| --- | --- | --- |
| 最低 | 仓库级测试默认值 | 本地 HTTP Provider、默认模型、助手画像与测试隔离存储参数 |
| 中 | `SuiteDefaults.config` | 同一测试主题共用的 Provider、策略或画像默认值 |
| 最高 | `TestCase.config` | 该 case 针对自身测试目标的局部差异 |

合并以 TOML 字段路径为粒度，未覆盖字段保留低优先级值。`TestConfig::with_overrides` 构造 Suite 层，`TestConfigOverride::from_toml` 解析局部覆盖。报告保存各层允许记录的字段与最终值，运行凭据保留在用例配置边界内。Core 文件配置由执行器写在该 case 专属目录，工作区和数据库路径由执行器写入 `VelaOptions`。

`timeout` 和 `tags` 合并规则明确区分。

- case timeout 覆盖 suite 默认 timeout，缺省时使用仓库默认值。它覆盖准备、场景和核对阶段，清理预算与进程硬截止时间由执行器和启动器单独管理。
- 标签集合按名称去重合并，case 可以增加标签，不能从继承层删除基础标签。
- 配置中的 Provider 服务地址由当前 case 的本地随机端口生成，不从 suite 或 case fixture 手动复用。

---

## 4. 模型请求匹配与响应脚本

### 4.1 `ModelExchange`

每个 `ModelExchange` 由诊断用 ID、请求匹配条件、Provider 响应和单步响应超时组成。请求匹配成功后消费脚本条目，再运行响应。匹配失败、预期未消费和额外请求由 Runner 在最终收口时作为测试失败。消息 matcher 按 `role` 和内容匹配，允许 Core 添加系统提示词或其他与该断言无关的消息。

| matcher | 验证范围 | 使用场景 |
| --- | --- | --- |
| `RequestMatcher::user_text(text)` | 请求包含指定用户内容 | 单轮回复与基础错误行为 |
| `RequestMatcher::messages_include_all(items)` | 对话包含按顺序排列的指定历史消息 | 多轮历史连续性 |
| `RequestMatcher::tool_result(call_id, text)` | 消息包含匹配 `tool_call_id` 与预期文本的工具结果 | 工具审批执行闭环 |
| `RequestMatcher::tool_available(name)` | 工具清单包含指定名称 | 工具调用准备检查 |
| `RequestMatcher::json(name, predicate)` | 调用 Rust 闭包匹配自定义请求 JSON | 内置 matcher 无法描述的专用断言 |

Matcher 负责判断 HTTP 请求，写入包含 `step_id`、JSON 路径和可见预期值与实际值的诊断。不自动记录鉴权请求头。不默认固定易变字段，例如 provider 顺序、非断言目标的温度参数和非必要的 token 统计。

`json(name, predicate)` 使用具名 Rust 闭包检查 `serde_json::Value`。匹配失败时返回含 JSON 路径、预期值和实际值摘要的 `FieldDifference`。

### 4.2 `ModelResponse`

| 变体 | 场景操作 | 生成结果 |
| --- | --- | --- |
| `TextSse { chunks, finish_reason }` | `text_sse(chunks)` | 依序发送可断言的文本增量和正常结束帧 |
| `ToolCallsSse { calls }` | `tool_calls(calls)` | 发送工具名、参数和稳定 `tool_call_id` 的 SSE 调用 |
| `HttpError { status, body, headers }` | `http_error(status, body)` | 返回显式的 HTTP 失败响应 |
| `Disconnect { after_chunks }` | `disconnect_after(n)` | 写出指定增量后断开连接，用于测试重试和流重置 |
| `PausedStream { initial_chunks, gate_id }` | `pause_after(chunks, gate_id)` | 发送前缀后保持 HTTP 流，分别记录对端关闭、门控释放和模拟器停机产生的结束结果 |

文本 SSE fixture 生成器保证帧边界和结束事件格式有效。工具调用 fixture 保证片段能够拼接成有效 JSON 参数。测试畸形响应时，使用显式命名的原始响应或不完整帧构造器，并要求 matcher 和测试名描述期望的真实 Core 行为。

所有响应都是用例专属。Suite 允许抽取可重用的纯数据工厂，例如 `assistant_text(...)`，不持有可变脚本游标或请求次数状态。

---

## 5. 场景函数与运行上下文

### 5.1 ScenarioFn

场景是返回结构化结果的异步 Rust 函数。

```rust
# use std::{future::Future, pin::Pin};
# use core_e2e::{ScenarioContext, ScenarioError};
type ScenarioFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(), ScenarioError>> + Send + 'a>>;

type ScenarioFn =
    for<'a, 'case> fn(&'a mut ScenarioContext<'case>) -> ScenarioFuture<'a>;
```

每个场景以一个返回 `ScenarioFuture<'_>` 的适配函数登记，在该函数中用 `Box::pin` 包装实际的 `async fn`。步骤名在等待和断言 API 调用时传入，用于超时错误和报告定位。

### 5.2 `ScenarioContext`

| 操作类别 | 方法 | 返回或行为 |
| --- | --- | --- |
| 会话 | `create_session(step_id, title)` | 等待创建应答，返回强类型 `SessionId` |
| Run | `send_message(step_id, session_id, text)` | 等待 Run 启动应答，返回 `RunObservation` |
| 事件 | `wait_for_event(step_id, cursor, &filter)` | 按本用例游标等待匹配事件并返回事件与新游标 |
| 文本 | `collect_run_output(step_id, &RunObservation)` | 从发送前的游标收集目标 Run 文本，按 Core Step 处理 `ModelStreamReset`，收到 `RunFinished`、`RunFailed` 或 `RunCancelled` 时返回文本和对应终态 |
| 审批 | `approve(step_id, approval_id, decision)` | 等待审批应答，保留工具执行事件与 Run 结果供后续断言 |
| 取消 | `cancel_run(step_id, run_id)` | 发送取消并等待可分别断言的受理应答和终态事件 |
| 会话历史 | `load_session(step_id, session_id)` | 返回已提交历史、活跃 Run 和待审批项 |
| 持久化验收 | `reopen_core(step_id)` | 由执行器关闭当前客户端与 Core，使用同一 SQLite 路径重新启动 Core 并获取新客户端 |
| 模型观察 | `wait_for_model_call(step_id, exchange_id)` | 等待请求匹配成功，返回请求摘要及匹配诊断 |
| 模型流关闭 | `wait_for_model_peer_close(step_id, exchange_id)` | 等待指定模型请求的 HTTP 响应流被对端关闭，返回流状态记录 |
| 工作区 | `expect_file(step_id, path, content)` / `expect_file_absent(step_id, path)` | 相对隔离工作区检查副作用 |
| 失败断言 | `assert_that(step_id, name, actual, expected)` | 写入结构化断言事件，失败时返回 `ScenarioError` |
| 步骤截止 | `set_step_timeout` / `deadline_with` | 限制当前等待，始终受 case 总截止时间限制 |
| 游标与并发 | `cursor` / `record_concurrency_sample` | 读取当前游标、向批次报告写入并发采样点 |
| 门控与收口 | `release_model_gate` / `flush_report` / `working_directory` | 释放模型流门控、刷新用例报告与查询隔离工作区路径 |

客户端快捷方法在现有 Rust API 中返回请求 ID 并通过 `recv` 接收结果。ScenarioContext 将这段关联逻辑封装成返回领域 ID 的异步辅助方法，统一执行超时和结构化错误转换。通过 `ctx.client(step_id)` 可调用带显式请求 ID 的 `*_with` 方法。使用 `ctx.step(step_id)` 获取同一步的绝对截止时间。

操作方法只对 case 当前资源有效。场景显式保存和传递会话、Run 和审批标识。`collect_run_output` 在同一次调用中返回文本和终态。对于顺序断言，其他事件等待可以从命中位置继续扫描。Core 重启后从新连接的游标继续，旧 Run ID 仍可用于核对持久化历史。

### 5.3 可读的场景示例

```rust
# mod scenario {
# use core_e2e::{ExpectedTurn, ScenarioContext, ScenarioError, ScenarioFuture};
pub(super) fn history_is_preserved<'a>(ctx: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(history_is_preserved_impl(ctx))
}

async fn history_is_preserved_impl(ctx: &mut ScenarioContext<'_>) -> Result<(), ScenarioError> {
    let session = ctx.create_session("create-session", "history").await?;

    let first = ctx
        .send_message("first-run", &session, "hello")
        .await?;
    let first_output = ctx.collect_run_output("first-answer", &first).await?;
    ctx.assert_finished_text("first-answer", &first_output, "hello there")?;

    let second = ctx
        .send_message("second-run", &session, "continue")
        .await?;
    let second_output = ctx.collect_run_output("second-answer", &second).await?;
    ctx.assert_finished_text("second-answer", &second_output, "history received")?;

    let turns = [
        ExpectedTurn::complete(&first.run_id, "hello", "hello there"),
        ExpectedTurn::complete(&second.run_id, "continue", "history received"),
    ];
    let history = ctx.load_session("check-history", &session).await?;
    ctx.assert_committed_turns("check-history", &history, &turns)?;

    ctx.reopen_core("reopen-sqlite").await?;
    let history = ctx.load_session("reload-history", &session).await?;
    ctx.assert_committed_turns("reload-history", &history, &turns)
}
# }
```

`assert_finished_text` 同时检查 `RunFinished` 和文本。`assert_committed_turns` 按 `run_id` 查找 `HistoryItem::UserMessage` 和 `HistoryItem::Step`，核对顺序、角色、文本与 `StepStatus::Complete`。同一组断言用于当前快照和重启后的快照。工具用例再核对被保存的调用和成功结果。

---

## 6. 测试发现、运行与报告关联

### 6.1 Rust 集成测试入口

唯一的集成测试目标 `e2e` 按能力组织 Rust 模块。每个 `#[tokio::test]` 运行一个选中的 case。用例标记 `#[ignore]`，由带进程监控的启动器传入 `--ignored` 显式执行。场景进程初始化一次用例目录和批次写入器。[运行与归档命令](./runner.zh.md#33-目录与组织方式)

```rust
# use core_e2e::{BatchReporter, CaseRunError, TestSuite, run_case, validate_catalog};
# fn conversation_suite() -> TestSuite { TestSuite::new("conversation") }
async fn run_history(batch: &BatchReporter) -> Result<(), CaseRunError> {
    let suite = conversation_suite();
    validate_catalog(std::slice::from_ref(&suite))?;
    run_case(batch, &suite, "conversation.history-is-preserved").await
}
```

libtest 使用完整测试名 `scenarios::conversation::history_is_preserved` 精确筛选，`case_id` 供 Runner、查看器和 JSONL 报告定位。测试运行输出具体 `case_id`、失败断言和执行批次 ID。

### 6.2 Suite 批量执行

程序化调用 `run_suite` 会按声明顺序逐例完成四阶段生命周期，并按同样顺序返回 `SuiteResult.cases`。单例定义或执行错误保留在对应项中，后续用例继续运行。`passed()` 和 `failed()` 可用于汇总。Suite 或 Case ID 无效或重复时，整个调用在启动任何用例前返回定义错误。

```rust
# use std::{num::NonZeroUsize, time::Duration};
# use core_e2e::{BatchReporter, CaseDefinitionError, CaseRunner, SuiteResult, TestSuite, run_suite};
async fn sequential(batch: &BatchReporter, suite: &TestSuite)
    -> Result<SuiteResult, CaseDefinitionError>
{
    run_suite(batch, suite).await
}

async fn bounded(batch: &BatchReporter, suite: &TestSuite)
    -> Result<SuiteResult, CaseDefinitionError>
{
    let max_in_flight = NonZeroUsize::MIN.saturating_add(2);
    CaseRunner::new(batch)
        .run_suite_concurrent(suite, max_in_flight, Duration::from_secs(30))
        .await
}
```

有界并发允许工作区和模拟器准备、资源清理与报告写入重叠。每个进程同时运行一个 Core，用例独占槽位直到 Core 关闭。并发入口给槽位等待单独计时，进入 Core 阶段后继续使用剩余的用例预算。各用例仍使用独立数据库和模型脚本，并向同一个批次写入器提交事件。通过 libtest 筛选运行时仍可用 `--test-threads=1` 顺序复现。 [并发边界和验证命令](./runner.zh.md#34-suite-调度与并发边界)

---

## 7. 静态校验、运行错误与失败位置

执行器在调用 `VelaCore::boot` 前验证定义完整性。

| 检查项 | 失败时的诊断 |
| --- | --- |
| suite、case ID 非空且在发现范围内唯一 | suite ID、重复 case ID 和所属测试模块 |
| 标题非空，标签符合小写 kebab-case（默认自动附加 `"core-e2e"` 标签） | case ID 和无效字段 |
| 超时大于零（运行期单步等待按 case 剩余时间截断） | step ID 与配置时间 |
| 每个模型预期有稳定 step ID，匹配器与响应脚本完整 | case ID、模型 step ID 和缺失字段 |
| 配置能生成唯一的本地 Provider 与默认画像 | TOML 配置路径和字段 |
| 至少存在模型响应预期，或声明 `no_model_requests()` | case ID 和模型预期列表 |

错误使用 `CaseDefinitionError`、`ScenarioError` 与 `CaseExecutionError` 区分。定义错误在 Core 启动前发生，场景错误包含命名步骤和断言上下文，执行错误包含生命周期阶段、原始错误及清理阶段的附加错误。报告按 `batch_id`、`suite_id`、`case_id`、`step_id`、`request_id`、`run_id` 关联信息。

每个场景等待使用 case deadline，可额外设置更短的 step timeout。测试主体失败时，执行器在独立清理预算内停机、核对已收到的额外请求并保存已写记录。取消用例在 teardown 前观察对端关闭，模拟器主动收尾单独记录。
