[English](architecture.md) | **中文**

# Vela TUI 架构设计

> **定位**：本文档是 `vela-tui` 的架构总纲，依据 [设计宣言](../../doc/manifesto.zh.md)、[开发与代码规范](../../doc/coding_standards.zh.md)、[vela-core 顶层设计](../../core/doc/foundation/core.zh.md) 与 [vela-protocol 契约](../../core/doc/foundation/protocol.zh.md) 制定，定义技术选型、模块划分、核心工作流与工程边界。  
> 行内 `!` 命令与对称排队的设计见 [inline_shell.zh.md](./inline_shell.zh.md)。

---

## 1. 总体思路与技术底座

`vela-tui` 采用 **“输入监听（`input`）→ 状态中枢（`state`）→ 只读轮询渲染（`ui`）”** 的单向数据流架构，技术底座为 **`ratatui` + `crossterm`（`event-stream`）+ `tokio`**。交互界面运行于全屏工作区（Alternate Screen），同时提供非交互单轮模式（`-p/--prompt`，`app/headless.rs`）与配置检查/路径查看子命令（`--check-config`、`--show-paths`）。

核心思想非常直观：

1. **输入只管采集与翻译（`input`）**：监听键盘、鼠标、粘贴与窗口尺寸变化，将其转化为统一的内部事件（`InputEvent`），驱动状态模块。
2. **状态模块是唯一中枢（`state`）**：
   - 接收 `input` 发来的事件，更新本地 UI 状态或向 `vela-core` 发送请求；
   - **直接监听 `vela-core` 的下行事件流**（以及本地命令 / PTY 终端的输出），将所有变化统一写入本地**状态存储（`Store`）**；
   - 对 `ui` 暴露 `Store` 的**只读引用**。
3. **UI 只读并按刷新率轮询绘制（`ui`）**：持有状态存储的只读引用，按系统显示刷新率节拍（如 60Hz）轮询检查状态，有变化或动画活跃时调用 `ratatui` 完成绘制；绝不反向修改状态，也不接触 IO 或 `vela-core`。
4. **严格内核边界**：`vela-tui` 仅通过 [vela-core](../../core/doc/foundation/core.zh.md) 暴露的 `VelaCore`、`VelaClient` 与 `vela-protocol` 公开类型交互，严禁依赖 `core/crates/` 内部实现模块。

---

## 2. 整体架构图与模块划分

系统由 **3 个核心业务模块（各含子模块）+ 1 个极薄的装配外壳（`app`）** 组成：

```mermaid
flowchart LR
    TermIn(["键盘 / 鼠标 / 粘贴 / Resize"]) --> Input

    subgraph Input["1. 输入监听模块 (input)"]
        direction TB
        Listener["listener · 采集终端原始事件"]
        Mapper["keymap / mouse · 结合焦点转为内部事件"]
        Listener --> Mapper
    end

    Input -->|"InputEvent"| Handler

    subgraph State["2. 状态模块 (state) · 唯一状态读写中枢"]
        direction TB
        Handler["handler · 事件分发 / 焦点 / 对称排队状态机"]
        CoreClient["core_client · 持有 VelaClient 双向收发"]
        LocalExec["local_exec · Inline ! 子进程"]
        Store[("store · 本地权威状态存储<br/>(session / composer / activity / ui_view)")]

        Handler -->|"写入变更"| Store
        Handler -->|"发请求"| CoreClient
        Handler -->|"执行 / 切换"| LocalExec
        CoreClient -->|"监听下行事件，写入变更"| Store
        LocalExec -->|"Inline ! 输出，写入变更"| Store
    end

    Core[("vela-core 内核<br/>(VelaCore · VelaClient)")] <-->|"发送指令 / 监听事件流"| CoreClient

    Store -.->|"暴露只读引用 (&AppStore)"| RenderLoop

    subgraph UI["3. UI 渲染模块 (ui) · 纯只读消费"]
        direction TB
        RenderLoop["render_loop · 按刷新率节拍轮询检查"]
        Layout["layout · 工作区 / 弹窗叠层"]
        Widgets["widgets & theme · 组件绘制 / 缓存 / 动效"]
        RenderLoop --> Layout --> Widgets
    end

    UI --> Screen(["终端屏幕 (ratatui)"])
```

### 2.1 三大核心模块与子模块职责

| 模块 | 子模块 | 核心职责 | 约束与边界 |
|---|---|---|---|
| **`input`**<br/>外部输入监听 | `listener` · `normalize`<br/>`keymap` · `mouse`<br/>`translator` · `engine` | 四段式输入流水线：异步采集与协议/Suspend 生命周期管理、物理输入清洗与瞬态手势、分区编译期键位表与优先级路由、几何命中翻译（详见 [input.zh.md](./input.zh.md)） | 只读消费 `InputContext` 与 `HitMap`，产出强类型 `InputEvent`，不修改 `Store` |
| **`state`**<br/>状态与交互中枢 | `store` · `engine` | 按域分片的纯内存状态存储：`sessions`（时间线/流式缓冲/会话活动态/FIFO 排队）、`composer`（输入/草稿暂存/补全）、`ui_view`（焦点/滚动/浮层/Toast）、`config`（`TuiConfig` 与目录缓存）及只读 `revision`（详见 [state.zh.md](./state.zh.md)） | **唯一可写入口**；对外仅暴露只读引用；不依赖 Tokio 或终端渲染 |
| | `core_client` | 持有 `VelaCore` 与 `VelaClient`：向上发送对话、审批、取消、会话管理请求；向下持续监听 `VelaClient::recv()` 并将内核事件转化为状态更新 | 异步请求走 `VelaCore::request_async`，不阻塞主循环 |
| | `local_exec` | 在 `Idle` 时执行 `!cmd` 异步 PTY 子进程（`process-wrap` 隔离进程组）并回写内存 Shell Card（不设超时，支持 `Ctrl+C` 取消、stdin 接管、`!cd` 与 Tab 补全） | 需要前台认证的命令或 `sudo -A` askpass 由 `app` 协调 |
| | `handler` · `commands`<br/>`effect` · `events` | 纯内存状态归约引擎：统一处理 `input`、`core_client`、`local_exec`、`config_sync` 与内置命令（12 条 `/` 命令），执行状态迁移、对称排队调度并产出 `StateEffect`，递增 `revision` | 纯内存状态迁移，微秒级完成，绝不做阻塞 IO |
| | `config_sync` · `fuzzy` · `repo` | 加载合并跨平台 `tui.toml`（含项目级安全过滤）、`/reload` 本地配置热校验、`ignore::WalkBuilder` + `nucleo-matcher` `@` 文件模糊扫描及 Git 仓库状态查询 | 配置出错保留旧配置并在左上角 Toast 提示，不阻断主流程 |
| **`ui`**<br/>只读轮询渲染 | `render_loop` · `engine` | 按系统显示刷新率节拍（默认 60Hz，支持探测或配置）比对 `Store.revision`、活跃动效与光标/Toast 相位按需触发绘制（详见 [ui.zh.md](./ui.zh.md)） | 空闲静止时跳过无效重绘，防止空烧 CPU |
| | `layout` | 切分欢迎页与主工作区（顶行、Sidebar 推挤、时间线、贴边层、动态分界线、输入区、底角标），合成居中模态浮层并同步采集只读 `HitMap` | 只读借用 `&AppStore`；返回 `HitMap` 供下帧 `input` 使用 |
| | `widgets` · `runtime` | 无状态视图组件与渲染缓存：像素星河、`pulldown-cmark` + 惰性 `syntect` 时间线渲染（`RenderCache` 增量缓存）、Thinking/Tool/Shell 摘要、动态分界线、审批条与软光标输入框 | 不持有业务真相，不直接发起命令或 IO |
| | `theme` | 单一深色语义 Token（纯黑画布 + 256 色降级）、单焦点动效律仲裁与 `tachyonfx` 淡出/Dim Scrim 特效 | 与交互语义解耦，视觉瞬态留在 `ui` 内部 |

### 2.2 顶层外壳与依赖边界

顶层入口（`app/`：`cli.rs`、`files.rs`、`headless.rs`、`logging.rs`、`runner/`、`sudo_prompt.rs`、`terminal.rs`）与底层共享模块（`contracts/`、`config/`、`i18n/` + `locales/{en,zh}/`、`path_link.rs`）保持极薄，核心职责如下：
1. 解析 CLI 参数并重定向 `tracing` 日志到每日轮转文件（严禁污染 `stdout`）；冷启动欢迎页与 `/new` 默认继承当前终端 `cwd` 作为 `working_directory`；
2. `TerminalGuard`（进入/退出 `AlternateScreen` 与 Raw Mode，注册 Panic Hook 兜底恢复终端）及 `SoftCursorBackend`（统一绘制软竖线光标 `│`，避免与透明背景及硬件光标闪烁冲突）；
3. 加载并合并 `tui.toml` 到 `TuiConfig`，同时调用 `VelaCore::boot` 启动内核（加载 `core.toml` 及其配套文件）；版本号 `TUI_VERSION` / `APP_VERSION_LABEL` 统一派生自 `CARGO_PKG_VERSION`；
4. 串联 `input`、`state`、`ui` 主循环，退出时执行回收与两阶段 `VelaCore::shutdown()`。

**依赖规则（单向无环）**：
- **共享底座独立**：跨模块数据契约（`InputEvent`、`InputContext`、`HitMap`）与完整配置模型（`TuiConfig`，独立拆分为 `ui` / `input` / `shell` 三块）抽离在独立底座层，供三大业务模块无环共享，**严禁将 `TuiConfig` 或 `InputConfig` 归属到 `input` 模块内**；
- `ui` 仅只读依赖 `state::store` 与共享契约，不直接依赖 `input`；
- `input` 只对外暴露极简门面（`InputEngine` / `InputTranslator`）给 `app` 与测试，只读消费共享契约与 `InputConfig`，不写 `Store`；
- `state` 独占对 `Store` 的写入，不依赖 `input` 运行时，并是唯一允许对接 `vela-core` 与 `tokio::process` 的模块；
- `input`、`ui` 之间不直接相互调用；所有模块严禁穿透 `core/crates/` 内部 Crate。

---

## 3. 核心工作流

### 3.1 主循环调度与刷新率轮询机制

主循环运行在单线程异步上下文中（`tokio::select!`），同时协调三类输入源与一个帧率节拍器：

```mermaid
sequenceDiagram
    autonumber
    participant In as input (监听)
    participant St as state (中枢 & Store)
    participant Core as vela-core (VelaClient)
    participant UI as ui (刷新率轮询)

    par 事件驱动写入 Store
        In->>St: InputEvent (按键/鼠标/Resize)
        St->>St: handler 更新 Store，递增 revision
        St->>Core: 需要时发送请求 (如 send_message)
    and 持续监听内核与本地输出
        Core-->>St: VelaEvent (TextDelta / ApprovalRequired / RunFinished...)
        St->>St: handler 写入 Store，递增 revision
    end

    loop 按系统显示刷新率节拍 (如 60Hz / ~16.6ms)
        UI->>St: 轮询检查 Store 只读引用 (revision 变化或动效活跃?)
        alt 需要重绘
            UI->>UI: ratatui::Terminal::draw(|f| layout::render(f, &store))
            Note over St,UI: 高频流式 Delta 在帧间隔内自动合并，每帧只画一次
            UI->>UI: 更新本地 last_revision
        else 静止空闲
            Note over UI: 跳过 terminal.draw，避免无效终端 IO 与 CPU 唤醒
        end
    end
```

**为什么采用“单循环 `&AppStore` 只读引用 + 刷新率节拍轮询”？**
1. **自动合并高频流式 Delta**：LLM 流式吐字时，16ms 内可能到达数十条变更；`state` 写入内存并递增 `revision`，`ui` 按刷新率节拍统一绘一帧，保持键盘与鼠标响应及时。
2. **零锁且借用安全**：在单循环内，`state` 改完 `Store` 后才轮到 `ui` 持 `&AppStore` 绘制（字符网格绘制通常 < 1ms），完全无需跨线程持锁或整树深拷贝；若未来画面复杂度上升需要把渲染移至独立线程，只需让 `state` 在写入后发布轻量的双缓冲/快照（如 `watch` / `ArcSwap`）供 `ui` 线程只读即可，外部三模块拓扑保持不变。
3. **刷新率获取与降级**：启动时读取配置帧率或尝试探测系统显示刷新率；在 SSH、tmux 等无法探测物理刷新率的终端环境下自动回退至 **60Hz**（支持用户配置调整）。

### 3.2 对话与本地 `!` 对称排队工作流

`state/handler` 为每个会话维护独立的状态机（`Idle` / `AgentRunning` / `WaitingApproval` / `InlineShellRunning`）与一条 FIFO `PendingTurnQueue`：
- **空闲时立即执行**：在 `Idle` 下，普通文本通过 `core_client` 发出 `send_message`；以 `!` 开头的命令由 `local_exec` 拉起异步子进程并将结果写入时间线的 Shell Card。
- **忙碌时对称排队**：只要当前处于非 `Idle` 状态，无论是继续发给 Agent 的 Prompt，还是新的 `!cmd`，都按提交顺序压入同一个 FIFO 队列；待当前 Run 终态（`RunFinished`/`RunFailed`/`RunCancelled`）或子进程退出回到 `Idle` 后，自动弹出队头依次执行，避免并发修改工作区。

### 3.3 行内命令的前台认证

需要前台终端的 `!cmd` 由 `app` 协调。释放 `EventStream` 后，`TerminalGuard` 退出 Raw Mode 并保留当前画布。命令结束后恢复终端输入与绘制。通过 `sudo` askpass 认证的命令可在输入区接收密码。

### 3.4 配置体系：`tui.toml` 存放、读取与热重载

`vela-core` 负责加载和校验 `core.toml`、`providers.toml`、`presets.toml` 与 `state.toml`。[用户配置目录](../../core/doc/modules/config.zh.md#用户配置目录)说明了各文件的职责。`vela-tui` 单独加载 `tui.toml`。

1. **存放路径与合并优先级**（对齐跨平台目录规范，后者覆盖前者）：
   - **内置默认值** → **用户全局配置**（在与 `core.toml` 相同的[系统默认目录](../../core/doc/modules/config.zh.md#21-各层级定位)下读取 `tui.toml`）→ **项目工作区配置**（`<workspace>/.vela/tui.toml`，可选）→ **环境变量 / CLI 覆盖**（`VELA_TUI_CONFIG` / `--tui-config`）。
   - **项目级配置边界**：工作区 `.vela/tui.toml` 可覆盖界面视觉与交互偏好（`[ui]`、`[input]`）。`[shell]` 配置来自用户级或显式传入的配置文件。
2. **结构分层（按消费模块划分）**：
   - `[ui]`：`fps`（默认 60）、界面语言 `language`、动效开关 `animations`、星河开关 `starfield`、上下文用量显示 `show_context_usage`、阅读列宽 `max_reading_width`、对齐方式 `reading_alignment`、Shell Card 折叠行数阈值等（不设主题切换项，统一使用单一深色主题）；
   - `[input]` & `[input.keymap]`：`mouse_enabled`、`kitty_keyboard_protocol`、提交/换行习惯、`path_link_modifier`、`copy_on_select`、`clipboard_backend`、`double_click_ms`、`wheel_scroll_lines`、快捷键覆盖表；
   - `[shell]`：`ShellCard` 内存保留行数上限 `shell_card_max_lines`。
3. **读取、容错与消费方式**：
   - 独立配置模型 `TuiConfig`（`ui` / `input` / `shell`）只负责纯数据结构与默认值；配置文件跨平台路径发现、分层合并与安全过滤由 `state::config_sync` 承担，启动加载后写入 `Store.config`（若 `tui.toml` 语法有误，**不阻断 TUI 启动**，而是回退安全默认值并在状态栏给出 Toast 诊断提示）；
   - `ui` 通过 `&AppStore` 直接读取 `store.config.ui`，`input` 只读查询 `store.config.input`，`local_exec` 读取 `store.config.shell`，零额外配置通道。
4. **运行期热重载（`/reload`）**：
   - 触发 `/reload` 时，`state` 一方面异步调用 `vela_core.reload_config().await` 重载内核配置及其配套文件，另一方面在本地重新加载并校验 `tui.toml`：校验通过则替换 `Store.config` 并递增 `revision`（若 `fps` 或 `mouse_enabled` 变更则同步更新节拍/终端鼠标捕获）；校验失败则保留旧配置并提示错误。

### 3.5 优雅停机闭环

收到退出请求或系统信号后，按以下不可逆顺序收口：
1. 停止 `input` 采集与 `ui` 渲染循环，回收 `local_exec` 中仍在运行的 `!` 子进程；
2. 触发 `TerminalGuard` 退出 `AlternateScreen` 与 Raw Mode；
3. 退出 Tokio 异步循环，回到同步上下文调用 `VelaCore::shutdown()` 执行先 `Active` 后 `Passive` 的两阶段优雅停机，确保 SQLite WAL 安全落盘。

---

## 4. 错误处理与降级策略

| 错误层级 | 典型场景 | 处理与界面反馈 |
|---|---|---|
| **业务/交互拒收（可恢复）** | `VelaCallError`（如 `SessionBusy`、`ApprovalNotFound`）、`!cmd` 非零退出码或超时 | **不中断会话**。`!cmd` 如实渲染退出码至 Shell Card；业务错误回滚局部乐观状态并在状态栏给出克制提示 |
| **本地能力局部故障（可隔离）** | 行内命令启动失败，或 `tui.toml` / `core.toml` 配置重载语法错误（`VelaError::Config`） | 行内命令的启动错误显示在 Shell Card。配置重载失败时保留有效配置并给出诊断提示 |
| **宿主致命错误（需退出）** | `VelaCore::boot` 失败、终端设备断开、`VelaClient` 通道永久关闭 | 先还原终端原始模式与屏幕，再执行 `VelaCore::shutdown()` 落盘后向 `stderr` 输出诊断并退出 |

---

## 5. 核心工程不变式（Invariants）

1. **状态唯一写，UI 永只读**：`Store` 的任何修改只能发生在 `state` 模块内部；`ui` 只读借用 `&AppStore`，严禁在渲染路径中发起 IO、修改业务状态或直接调用 `vela-core`。
2. **主循环永不阻塞**：`state/handler` 内严禁执行同步文件/网络 IO、阻塞等待子进程或跨越 `.await` 持锁；外部异步命令走独立任务，`VelaCore` 同步查询统一走 `request_async`。
3. **单会话严格串行**：同一 `SessionId` 在任一时刻只处于一种活跃态；非 `Idle` 期间的 Prompt 与 `!cmd` 严格 FIFO 排队，绝不并发交错执行。
4. **前台认证输入独占**：把终端交给行内命令前释放 `EventStream`，命令结束后恢复输入协议并重绘画布。
5. **终端现场必恢复与内核必停机**：正常退出或 Panic 都必须先还原终端，并在进程退出前完成 `VelaCore::shutdown()`。
6. **编码红线**：严格遵守仓库级 `unsafe_code = "forbid"` 与 `unwrap_used/expect_used/panic = "deny"`，单 `.rs` 文件控制规模（建议 ≤ 400 行），同域多文件收拢为子目录模块。

---

## 6. 离线确定性测试

基于 `input -> state -> ui(&Store)` 的单向拓扑，测试可直接向 `state/handler` 喂入构造的 `InputEvent` 与内核事件序列验证状态迁移，再将只读 `&AppStore` 传入 `ui` + `ratatui::TestBackend` 做字符网格快照断言，完全脱离真实终端与 LLM 网络。

---

## 7. 配套文档索引

| 文档 | 定位 |
|---|---|
| [doc/manifesto.zh.md](../../doc/manifesto.zh.md) | 设计宣言与核心价值观 |
| [doc/coding_standards.zh.md](../../doc/coding_standards.zh.md) | Rust 开发规范、文件规模与静态检查基线 |
| [core/doc/foundation/core.zh.md](../../core/doc/foundation/core.zh.md) | `vela-core` 同进程宿主接口与两阶段停机规范 |
| `tui/doc/architecture.zh.md` | 本文档，Vela TUI 整体架构与工作流 |
| [tui/doc/welcome_screen.zh.md](./welcome_screen.zh.md) | 初始欢迎页规范（星河背景、输入框定位、底栏角标与转场） |
| [tui/doc/inline_shell.zh.md](./inline_shell.zh.md) | 行内 `!` 命令执行（PTY/stdin、`!cd`、Tab 补全与 `sudo` 提示） |
| [tui/doc/interaction.zh.md](./interaction.zh.md) | 主工作区界面、去框线排版、动态分界线与交互规范 |
| [tui/doc/input.zh.md](./input.zh.md) | `input` 模块（四段式流水线、分区路由、协议生命周期、鼠标命中与配置） |
| [tui/doc/state.zh.md](./state.zh.md) | `state` 模块（FCIS 状态归约、`AppStore` 分片、内核双通道与本地执行） |
| [tui/doc/ui.zh.md](./ui.zh.md) | `ui` 模块（只读渲染管线、`pulldown-cmark` 适配、增量缓存与快照测试） |
| [tui/doc/commands.zh.md](./commands.zh.md) | `/` 斜杠命令与 `Ctrl+K` 命令面板（统一注册表、内置命令清单与状态约束） |
