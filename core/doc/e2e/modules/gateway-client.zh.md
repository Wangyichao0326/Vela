[English](gateway-client.md) | **中文**

# 测试客户端模块详细设计

> 本文是 [Core 全流程集成测试架构](../architecture.zh.md) 的配套设计，定义进程内客户端的请求关联、事件缓冲、条件等待和连接收口。[VelaClient 公开 API](../../../crates/vela-core/src/client/mod.rs) · [客户端应答和事件类型](../../../crates/vela-core/src/client/types.rs)

---

## 1. 模块定位与设计原则

测试客户端封装 `VelaCore::open_client` 返回的 `VelaClient`。场景通过同一条进程内连接操作会话和 Run，并从 `VelaInbound` 获取类型化应答和事件。客户端处理应答与事件的交错到达，场景根据公开行为作断言。

### 职责边界

- **请求**。调用 `VelaClient` 方法，按 `request_id` 将应答交给对应操作。
- **事件**。保留用例期间收到的事件和接收顺序，提供可带游标的条件等待。
- **连接**。持续读取入站帧，关闭时唤醒在途请求和事件等待，并记录观测数据。

### 核心设计准则

1. 每条连接只有一个接收循环，生命周期归当前用例所有。
2. 请求应答和 Run 事件分别关联。事件等待可重读已有缓冲，因此应答到达前收到的事件仍可匹配。
3. 使用入站帧和截止时间驱动等待。日志写入和查看器读取通过 [事件记录](./reporting.zh.md) 边界处理。

---

## 2. 内部架构与并发边界

```mermaid
flowchart LR
    Scenario["场景操作与等待条件"] --> Owner["连接任务（独占 VelaClient）"]
    Owner <-->|"调用公开方法 / recv"| Core["真实 Core"]
    Owner -->|"Response"| Pending["在途请求表"]
    Owner -->|"Event"| Buffer["用例事件缓冲"]
    Pending -->|"按 request_id 回信"| Scenario
    Buffer -->|"游标之后的匹配事件"| Scenario
    Owner -.-> Report["批次事件记录"]
```

| 状态 | 用途 |
| --- | --- |
| 在途请求表 | 用 `request_id` 关联操作、等待者和截止时间 |
| 事件缓冲 | 按连接接收顺序保存 `VelaEvent`，供同一用例重复检索 |
| 事件游标 | 表示场景已观察到的连接内位置，每次等待可从明确的位置开始 |
| 连接关闭原因 | 供在途请求、事件等待和执行器统一报告 |

事件游标由客户端管理，批次 `seq` 由记录写入端分配。用例可凭事件游标推进，即使同一批次还有其他用例写入记录。

---

## 3. 进程内接口与应答契约

| 操作 | `VelaClient` 方法 | 成功应答及后续证据 |
| --- | --- | --- |
| 创建会话 | `create_session` / `create_session_with` | `VelaReply::SessionCreated` 提供会话标识并建立根会话订阅 |
| 启动 Run | `send_message` / `start_run_with` | `VelaReply::RunStarted` 提供 `run_id`，文本增量和终态通过后续事件观察 |
| 读取会话 | `load_session` / `load_session_with` | `VelaReply::SessionLoaded` 携带 `VelaSessionSnapshot`，包括已提交历史、活跃 Run 和待审批项 |
| 提交审批 | `submit_approval` / `submit_approval_with` | `VelaReply::ApprovalSubmitted` 确认受理，工具执行及副作用另行验证 |
| 请求取消 | `cancel_run` / `cancel_run_with` | `VelaReply::RunCancelled` 携带 `RunCancelAck.accepted`，取消完成由对应 Run 的终态事件确认 |
| 游标与等待 | `beginning` / `cursor` / `wait_for_event` / `collect_output_from` | 定位事件起始或当前游标，按过滤条件等待事件或收集指定 Run 文本与终态 |

底层 `VelaClient` 通过 `recv()` 区分 `VelaInbound::Response { request_id, outcome }` 与 `VelaInbound::Event`，其中 `outcome` 为 `Result<VelaReply, VelaCallError>`。测试执行器将 `VelaCore::open_client()` 返回的连接和用例报告句柄交给 `TestClient::start`。`TestClient` 的快捷方法生成请求 ID，并返回带协议载荷、请求 ID 和投递前游标的 `ClientReply<T>`。全参数 `*_with` 方法使用调用方提供的唯一 ID。 [测试客户端实现](../../../e2e/src/adapters/core/client/mod.rs)

---

## 4. 核心机制详设

### 4.1 请求发送与应答关联

连接任务串行处理发送和收帧。快捷方法和 `*_with` 方法共用投递路径，在调用底层公开接口前登记 `request_id`。同步投递失败时清除登记并返回原始 `VelaError`。收到应答后按 ID 完成等待。请求超时后移除在途项，已发送 ID 在同一连接内保留操作信息，迟到应答带 `late` 标志写入报告。

### 4.2 事件缓冲与条件等待

1. 场景发起操作前记录当前游标，发送请求并等待目标应答。
2. 接收循环持续把事件追加到用例缓冲。收到 `run_id` 后，场景从起始游标向后匹配 `VelaEvent.kind` 和 `trace.run_id`，必要时限定 `trace.session_id` 或 `trace.step_index`。
3. 已有缓冲中无匹配项时，等待新版本并从见过的位置继续扫描。读取缓冲时标记已见版本，检查与异步等待之间到达的事件也会触发检查。
4. 命中后返回事件和位置，供下一步等待使用。按到达顺序断言的场景从命中位置继续，判断某个动作之后才发生的事件时在该动作前重新取得游标。

`RunStarted` 应答与首个增量可能交错到达。启动 Run 的辅助方法返回 `run_id` 和发送前的游标。文本收集从该游标扫描，只处理目标 Run 的事件，收到 `ModelStreamReset` 时清空对应 Core Step 的上次尝试内容，在首个目标 Run 终态事件到达后一起返回已收集文本和终态。缓冲中的事件仍可供断言重读，新连接使用自己的事件缓冲与游标。[Model 流重置语义](../../../doc/modules/model.zh.md#42-流式断线统一重试与-modelstreamreset)

### 4.3 超时与连接关闭

客户端接收绝对截止时间，请求入队、应答和事件等待共享调用方给定的时间预算。`recv()` 返回 `None` 或执行器调用 `TestClient::close` 时，通知所有等待者。主动关闭会等待连接任务退出，执行器随后可关闭 Core。等待事件时先检查已经发布的缓冲，再报告连接结束。

---

## 5. 错误归属与可观测性

| 情况 | 返回与事件记录 |
| --- | --- |
| 请求投递失败 | 保留 `VelaError`、操作名称和已分配的请求标识 |
| 收到错误应答 | 保留 `VelaCallError` 及对应 `request_id`，由场景判断是否符合预期 |
| 条件等待超时 | 记录等待对象、起始游标、目标标识、已观察到的相关事件和超时条件 |
| 连接提前结束 | 记录关闭原因，为仍在等待的操作返回连接关闭错误 |

客户端先推进应答关联和事件缓冲，再向报告队列做非阻塞提交。队列已满或写入端异常时，通过独立状态通知执行器，由其结束用例。收帧任务继续消费 Gateway 出站队列，避免报告写入延迟触发 Gateway 丢弃增量或断开连接。验收覆盖应答与事件逆序到达、跨 Run 事件隔离、游标后续读取、连接关闭和报告队列已满。[报告队列与用例终态](./reporting.zh.md#32-写入与用例终态) · [Gateway 出站队列满处理](../../../crates/vela-gateway/src/routing.rs#L253)
