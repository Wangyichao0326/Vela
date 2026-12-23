[English](architecture.md) | **中文**

# Vela Core 全流程集成测试整体架构设计

> 本文定义全流程集成测试（`core-e2e`）的测试边界、模块职责、核心工作流和系统不变式。当前目录包含设计文档。[Vela Core 整体架构设计](../../doc/architecture.zh.md) · [仓库依赖和测试约定](../../../doc/coding_standards.zh.md#21-workspace-依赖边界与文件规模)

---

## 1. 目标与设计原则

`core-e2e` 作为独立测试包运行。启动器监督一个 Cargo 集成测试进程，每个测试进程对应一个报告批次。用例通过 `VelaCore::boot` 启动真实 Core，并通过 `VelaCore::open_client` 获取进程内 `VelaClient`。测试场景覆盖多轮流式对话、工具审批与执行、文件读取与范围分片、流式断线重试、服务端报错收敛、流式取消恢复、重启后 SQLite 历史回读以及多会话并发隔离。[运行入口与批次](./modules/runner.zh.md#33-目录与组织方式)

设计遵循以下四条原则：

1. **运行真实内核，仅模拟外部模型供应商**：`vela-core` 负责装配真实模块。测试用本地 HTTP 服务模拟外部 LLM Provider，真实 `vela-model` 负责请求编码、SSE 流式解析、重试与取消。
2. **用例资源隔离**。每个测试用例独占临时工作区、SQLite 数据库、本地模型 HTTP 端点和生命周期内的 `VelaCore`。同一进程的 Core 使用独占槽位，各用例的本地资源准备和清理可以重叠。
3. **基于事件推进和限时收口**。场景依据强类型应答、事件与模型 HTTP 观测推进，使用用例截止时间和独立清理预算。启动器对整个测试进程实施硬超时。
4. **用例结果和只读观测**。执行器结合 Run 终态、模型预期、历史和副作用确定 `Passed` 或 `Failed`。查看器根据批次结束记录标记缺少用例终态的 `Interrupted`，并提供只读浏览。

---

## 2. 整体拓扑与模块划分

系统划分为**测试驱动与模拟边界**、**被测真实 Vela Core**、**事件记录与只读查看器**三个层次。执行器、客户端和模拟器向进程内的同一个批次队列提交过程事件。启动器单独记录进程结果。

```mermaid
flowchart TB
    subgraph TestHarness["测试工程驱动层"]
        Launcher["启动器（批次与进程监督）"]
        Scenario["场景脚本 (Scenario)"]
        Runner["测试执行器 (Runner)"]
        Client["测试客户端 (封装 VelaClient)"]
    end

    subgraph RealCore["被测真实 Vela Core (每个用例独立实例)"]
        Entry["vela-core 公开入口 (VelaCore)"]
        GW["Gateway"]
        Bus["Bus (双通道路由底座)"]
        Passive["Passive 层: Config · Session (SQLite)"]
        Active["Active 层: Tool · Model · Policy · Context · Orchestrator"]

        Entry <-->|"进程内连接"| GW
        GW <-->|"Cmd / Reply / Evt"| Bus
        Bus <--> Passive
        Bus <--> Active
    end

    subgraph ExternalBoundary["外部模拟与观测层"]
        Mock["模型模拟器 (本地 HTTP / SSE)"]
        Report["事件记录 (Append-only 批次存储)"]
        Viewer["终端只读查看器 (core-e2e-view CLI)"]
    end

    Scenario -->|"声明配置覆盖 / 模型预期 / 步骤与断言"| Runner
    Launcher -->|"启动并监督 e2e 测试进程"| Runner
    Runner -->|"boot / open_client / shutdown"| Entry
    Runner -->|"登记预期 & 核对未匹配/多余请求"| Mock
    Scenario -->|"驱动操作 & 按条件等待事件"| Client
    Client <-->|"VelaClient 调用 / VelaInbound"| Entry
    Active <-->|"POST /v1/chat/completions (HTTP & SSE)"| Mock

    Runner -.->|"用例状态 · 断言 · 错误"| Report
    Client -.->|"上行请求 · 下行应答与事件"| Report
    Mock -.->|"请求摘要 · 匹配结果 · SSE/差异"| Report
    Launcher -.->|"批次开始与结束元数据"| Report
    Report -.->|"终端汇总 / 离线回看"| Viewer
```

### 模块职责清单

| 模块 | 核心职责 | 独占状态 | 详细设计 |
| --- | --- | --- | --- |
| **测试执行器** | 分配隔离资源，通过 `VelaCore` 启停 Core，驱动 Rust 测试用例 DSL 场景，收口超时、断言、清理与终态判定 | 用例生命周期、临时目录/DB 句柄与测试结论 | [测试集与用例定义](./modules/case-dsl.zh.md) · [用例执行器](./modules/runner.zh.md) |
| **测试客户端** | 封装 `VelaClient`，发送强类型请求，按 `request_id` 关联应答，缓存事件并按条件唤醒等待 | 在途请求映射、已接收事件流与观察游标 | [测试客户端](./modules/gateway-client.zh.md) |
| **模型模拟器** | 启动本地 HTTP 服务，按用例脚本顺序/规则匹配请求 JSON，输出可控 SSE 或错误响应并记录差异 | 用例模型预期队列、已收到请求记录与差异报告 | [模型模拟器](./modules/model-mock.zh.md) |
| **事件记录与查看器** | 追加记录运行过程完整事件；纯终端查看器与启动器汇总展示测试结果与性能指标 | 批次目录、顺序号流与终端只读视图 | [事件记录与查看器](./modules/reporting.zh.md) |

---

## 3. 核心工作流与流程图

### 3.1 单用例完整生命周期（Setup → Execute → Verify → Teardown）

正常用例按准备、执行、核对和清理四个阶段流转。准备、执行和核对期间的失败、到期或可展开 panic 都走统一清理。超出进程硬期限时，由启动器回收测试进程并发布批次结束记录。

```mermaid
flowchart TD
    Start(["开始执行单个用例"]) --> SetupCase

    subgraph Setup["阶段 1：资源准备与 Core 启动"]
        SetupCase["提交 case_started (状态: Running)"] --> AllocRes["分配临时工作区 TempDir / SQLite 路径 / 随机端口模拟器"]
        AllocRes --> LoadCfg["准备 VelaOptions 和测试配置 (Provider base_url 指向本地模拟器)"]
        LoadCfg --> RegMock["登记本用例预期请求与响应脚本"]
        RegMock --> BootCore["调用 VelaCore::boot 启动 Core"]
        BootCore --> OpenClient["调用 VelaCore::open_client 获取 VelaClient"]
    end

    OpenClient --> ExecLoop
    Setup -.->|"准备失败或到期"| FailFast

    subgraph Execute["阶段 2：场景驱动与事件协同"]
        ExecLoop["场景通过 VelaClient 创建会话、发送消息、审批或取消"] --> WaitCond{"等待应答 / 事件 / 终态\n(带超时限制)"}
        WaitCond -->|"条件满足，场景未结束"| ExecLoop
        WaitCond -->|"收到 Run 终态且交互完成"| EnterVerify["进入终态后核对"]
        WaitCond -->|"超时 / 错误应答 / 连接关闭"| FailFast["记录原始错误与失败上下文"]
    end

    subgraph Verify["阶段 3：副作用、历史与模型核对"]
        EnterVerify --> CheckSide["校验工作区文件副作用与工具结果"]
        CheckSide --> CheckHistory["回读已提交历史 / 活跃 Run / 待审批；场景 A 重启后再回读"]
        CheckHistory --> CheckMock["初步核对模型请求和脚本结果"]
        CheckSide -.->|"校验失败"| FailFast
        CheckHistory -.->|"校验失败"| FailFast
        CheckMock -.->|"预期不符或遗漏"| FailFast
    end

    CheckMock -->|"全部通过"| MarkPass["暂存结论: Passed"]
    FailFast --> MarkFail["暂存结论: Failed (保留原始原因)"]

    MarkPass --> CloseClient
    MarkFail --> CloseClient

    subgraph Teardown["阶段 4：Core 停机与资源清理"]
        CloseClient["调用 VelaClient::close"] --> ShutdownCore["调用 VelaCore::shutdown 并检查 ShutdownReport"]
        ShutdownCore --> CleanRes["停止模拟器并最终核对请求，清理临时工作区与 SQLite"]
        CleanRes --> CheckCleanErr{"清理/停机是否出错?"}
        CheckCleanErr -->|"否"| WriteFinal["写入断言摘要与用例终态事件"]
        CheckCleanErr -->|"是"| MergeErr["判定失败并保留原始失败与清理诊断"]
        MergeErr --> WriteFinal
    end

    WriteFinal --> End(["用例结束"])
    Teardown -.->|"资源仍占用，触发进程硬超时"| Interrupted["启动器回收进程，查看器显示 Interrupted"]
```

执行器通过 `VelaOptions` 传入用例的工作区、测试配置和 SQLite 路径。`vela-core` 负责装配、启动失败回滚和两阶段停机。执行器检查 `ShutdownReport`，停机后再清理依赖资源。同步启停可能仍在等待底层线程，启动器持有进程硬期限和剩余临时目录的回收职责。[启停与清理预算](./modules/runner.zh.md#4-用例生命周期与结果收口) · [VelaCore 生命周期 API](../../crates/vela-core/src/runtime/mod.rs)

---

### 3.2 测试客户端与模型模拟器的事件协同机制

`core-e2e` 中，`VelaClient` 收到的事件与模型 HTTP 请求并发发生。客户端先缓冲事件，场景拿到应答中的 `run_id` 后再匹配：

```mermaid
flowchart LR
    StepAction["场景脚本发起动作\n(记录当前事件游标 cursor)"] -->|"调用 VelaClient 方法"| Client["测试客户端"]
    Client -->|"按 request_id 关联应答"| ReplyWait["等待受理应答 (如 run_id)"]

    CoreEvents["VelaClient::recv 持续收到 VelaInbound::Event"] -->|"先追加到事件缓冲"| EventBuf["有序连接内事件序列"]
    CoreEvents -.->|"非阻塞提交"| Reporting["批次记录队列"]
    ReplyWait -->|"获得 run_id"| MatchEvents["从 cursor 起扫描 EventBuf\n按 run_id + 事件类型匹配"]
    EventBuf --> MatchEvents

    MatchEvents -->|"超时前命中目标事件"| NextStep["唤醒场景推进下一步\n(更新 cursor / 提交审批 / 发起取消)"]
    MatchEvents -->|"超时或收到错误/通道关闭"| ErrOut["返回带等待条件的超时/错误给执行器"]
```

- **先记录、后匹配**：即便 `RunStarted` 事件或首个 `ModelTextDelta` 先于 `send_message` 的应答到达，场景在收到 `run_id` 后仍可从起始游标检索到已缓冲的事件。
- **游标推进**：对于多轮或等待“操作之后的新事件”场景，客户端以动作开始前的观察位置作为新游标起点，避免误命中上一轮的历史事件。

---

### 3.3 核心场景交互工作流（示例）

#### 场景 A：两轮流式对话（上下文历史连续性）

```mermaid
sequenceDiagram
    autonumber
    participant Scn as 场景脚本 & Runner
    participant Client as 测试客户端 (VelaClient)
    participant Core as 真实 Vela Core
    participant Mock as 模型模拟器

    Scn->>Mock: 登记 2 轮预期请求与流式文本响应
    Scn->>Client: create_session
    Client->>Core: 创建会话
    Core-->>Client: Reply(SessionCreated: session_id)

    rect rgb(240, 248, 255)
        Note over Scn,Mock: 第 1 轮对话
        Scn->>Client: send_message(session_id, 第 1 轮用户输入)
        Client->>Core: 启动 Run
        Core-->>Client: Reply(RunStarted: run_id_1)
        Core->>Mock: POST /v1/chat/completions (含 system 提示词和第 1 轮用户输入)
        Mock->>Mock: 按 role 和内容匹配第 1 轮输入，消费预期 #1
        Mock-->>Core: 流式返回 SSE 文本增量
        Core-->>Client: Evt(ModelTextDelta*) + Evt(RunFinished)
        Client->>Scn: 校验收到文本增量与成功终态
    end

    rect rgb(245, 250, 245)
        Note over Scn,Mock: 第 2 轮对话
        Scn->>Client: send_message(session_id, 第 2 轮用户输入)
        Client->>Core: 启动 Run
        Core-->>Client: Reply(RunStarted: run_id_2)
        Core->>Mock: POST /v1/chat/completions (包含第 1 轮完整对话历史 + 第 2 轮输入)
        Mock->>Mock: 校验请求包含第 1 轮历史并消费预期 #2
        Mock-->>Core: 流式返回第 2 轮 SSE 文本增量
        Core-->>Client: Evt(ModelTextDelta*) + Evt(RunFinished)
        Client->>Scn: 校验第 2 轮文本增量与成功终态
    end

    Scn->>Client: load_session(session_id)
    Client->>Core: 查询会话
    Core-->>Client: Reply(SessionLoaded)
    Scn->>Scn: 按 run_id 核对用户输入、Complete Step 和助手文本
    Scn->>Core: 关闭客户端及 Core，在原 SQLite 路径启动新 Core
    Scn->>Client: 通过新连接 load_session(session_id)
    Client->>Core: 查询同一会话
    Core-->>Client: Reply(SessionLoaded)
    Scn->>Scn: 再次核对两轮已提交历史
```

#### 场景 B：工具审批与结果回传闭环

```mermaid
sequenceDiagram
    autonumber
    participant Scn as 场景脚本 & Runner
    participant Client as 测试客户端 (VelaClient)
    participant Core as 真实 Vela Core
    participant Mock as 模型模拟器

    Note over Scn,Core: 使用 interactive 策略，允许画像向模型提供 edit
    Scn->>Mock: 登记预期 #1 (返回 edit tool_calls) 与预期 #2 (校验 tool_call_id 后返回最终文本)
    Scn->>Client: create_session + send_message(要求写目标文件)
    Core->>Mock: POST /v1/chat/completions (第 1 次推理)
    Mock-->>Core: SSE 返回 tool_calls(edit, call_id)

    Core-->>Client: Evt(ApprovalRequired: approval_id, edit)
    Client->>Scn: 命中 ApprovalRequired 事件
    Scn->>Scn: 断言审批前临时工作区中目标文件尚不存在

    Scn->>Client: submit_approval(approval_id, AllowOnce)
    Client->>Core: 提交审批
    Core-->>Client: Reply(ApprovalSubmitted)
    Note over Core: Policy 放行，Tool 执行 edit 并发出执行事件
    Core-->>Client: Evt(ToolStarted) + Evt(ToolFinished)
    Note over Core: 单个工具完成后提交 Complete Step，收到提交应答后开始下一步

    Core->>Mock: POST /v1/chat/completions (携带 tool_calls 与对应的 tool_call_id 工具结果)
    Mock->>Mock: 校验消息列表中存在匹配的 tool_call_id 与成功结果
    Mock-->>Core: SSE 返回最终回答文本
    Core-->>Client: Evt(ModelTextDelta*) + Evt(RunFinished)

    Scn->>Scn: 断言临时工作区目标文件已生成且内容符合预期
    Scn->>Client: load_session(session_id) 核对 Complete 工具 Step、调用 ID 和成功结果
    Scn->>Mock: 核对全部预期满足
```

#### 场景 C：流式中途取消与会话恢复

```mermaid
sequenceDiagram
    autonumber
    participant Scn as 场景脚本 & Runner
    participant Client as 测试客户端 (VelaClient)
    participant Core as 真实 Vela Core
    participant Mock as 模型模拟器

    Scn->>Mock: 登记预期 #1 (写出首段 SSE 后暂停挂起) 与预期 #2 (恢复轮正常文本响应)
    Scn->>Client: create_session + send_message(第 1 轮输入)
    Core->>Mock: POST /v1/chat/completions (第 1 轮)
    Mock-->>Core: 写出第 1 段 SSE chunk 后保持连接挂起
    Core-->>Client: Evt(ModelTextDelta: 首段文本)

    Client->>Scn: 命中首个 ModelTextDelta，立即触发取消
    Scn->>Client: cancel_run(run_id_1)
    Client->>Core: 请求取消 Run
    Core-->>Client: Reply(RunCancelled: accepted = true)
    Core-->>Client: Evt(RunCancelled: run_id_1)
    Core-->>Mock: 终止第一条 HTTP 响应流
    Mock-->>Scn: 观测到第一条流被对端关闭

    Note over Scn,Mock: 取消应答、Run 终态和对端关闭信号到齐后再发起恢复轮，三者允许交错
    Scn->>Client: send_message(session_id, 下一轮输入)
    Core->>Mock: POST /v1/chat/completions (恢复轮)
    Mock-->>Core: 正常流式返回完整文本
    Core-->>Client: Evt(ModelTextDelta*) + Evt(RunFinished: run_id_2)
    Scn->>Client: load_session(session_id) 按 Run 核对历史
    Scn->>Scn: 取消轮仅保存用户输入，恢复轮保存完整输入和助手 Step
    Scn->>Mock: 核对恰好两条模型请求
```

---

### 3.4 观测记录与终端查看器工作流

事件记录和终端查看器解耦，`core-e2e-run` 运行结束后自动打印终端汇总，`core-e2e-view` 支持随时查询本地批次和 CI 归档。

```mermaid
flowchart LR
    subgraph Producers["事件产生端 (运行期实时追加)"]
        P1["测试执行器\n(批次/用例状态 · 断言 · 停机与清理错误)"]
        P2["测试客户端\n(请求 · 应答 · 模型/工具/审批/Run 事件)"]
        P3["模型模拟器\n(HTTP 请求摘要 · 匹配结果 · SSE/差异)"]
        Launcher["启动器\n(批次开始与测试进程退出结果)"]
    end

    Writer["有界队列与批次写入线程"]
    Store["批次目录\n(events.jsonl 与批次元数据)"]

    subgraph ViewerProc["终端报告渲染 (core-e2e-run / core-e2e-view)"]
        CLI["状态汇总 · 性能指标 · 模型输出 · 事件时间线"]


    end

    P1 -->|"提交用例事件"| Writer
    P2 -->|"非阻塞提交"| Writer
    P3 -->|"非阻塞提交"| Writer
    Writer -->|"按 seq 追加"| Store
    Launcher -->|"写入批次元数据"| Store
    Store -->|"只读读取完整记录并输出到终端"| CLI
```

1. 批次写入线程按序追加 JSONL。读取端只读取以换行结束的完整记录。队列满或写入失败通过独立状态通知执行器，客户端与模型模拟器继续处理协议流量。
2. `case_finished` 记录执行器在核对和清理后判定的 `Passed` 或 `Failed`。启动器发布批次结束记录后，查看器将缺少用例终态的已启动用例标为 `Interrupted`。[记录与状态契约](./modules/reporting.zh.md#3-事件存储与状态契约)

---

## 4. 系统不变式与演进

1. **用例资源隔离**。各用例拥有独立的 `VelaCore` 生命周期、临时工作区、SQLite 数据库、随机端口模型模拟器与预期队列。有界并发时，同一进程同时运行一个 Core。 [Suite 并发边界](./modules/runner.zh.md#34-suite-调度与并发边界)
2. **按可观察行为推进与有限等待**。每个场景等待带有截止时间与等待条件。场景依靠客户端应答、事件与模型观测推进，仅断言对外契约要求的顺序。进程硬超时覆盖启停无法返回的情况。
3. **用例结论与错误保真**。执行器根据断言与清理结果判定用例，保留首个失败和附加错误。启动器记录测试进程的退出或超时，查看器只读重建这些状态。
4. **沿能力边界演进**：
   - 新增常规用例只需声明模型预期、`VelaClient` 操作步骤与通过条件，复用执行器的生命周期管理与事件记录。
   - 测试启动参数的默认值由执行器统一提供，场景仅覆盖与自身验证目标相关的配置项。
   - 新增模型协议（如 `/v1/responses`）：复用本地 HTTP 服务、请求匹配器与事件记录管线，仅扩展协议对应的请求解析与响应编码。
   - 新增可视化维度：基于既有的批次事件存储读取并扩展只读查看器视图，不反向侵入执行器或 Core。
