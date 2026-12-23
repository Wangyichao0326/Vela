[English](inline_shell.md) | **中文**

# Vela TUI 行内 Shell 命令设计

> **适用范围**：`vela-tui`（全屏工作区 / Alternate Screen）  
> **相关基线**：[Vela 设计宣言](../../doc/manifesto.zh.md)、[开发与代码规范](../../doc/coding_standards.zh.md)、[vela-core 设计](../../core/doc/foundation/core.zh.md)

---

## 1. 设计目标与边界

在全屏工作区（`ratatui` + `crossterm` `AlternateScreen`）下，用户既需要沉浸式的 AI 协作体验，也经常需要亲自执行终端指令（如 `git status`、`cargo test`、切目录看日志、交互式排查）。

在输入框提交 `!git diff` 或 `!cargo check` 等行内命令会在当前会话中执行，输出通过 Shell Card 写入时间线。忙碌时按会话队列顺序执行。

---

## 2. Inline `!` 与对称排队

### 2.1 核心不变式：严格串行，零并发踩踏

Inline `!` 命令会直接写入当前 Session 的时间线视图，且通常会读写工作区文件。为防止“LLM 一边输出/执行工具，用户一边在时间线里并发插队跑命令”导致的因果混乱与工作区竞态：

1. **执行门禁**：Inline `!` 仅允许在当前 Session 处于 **`Idle`** 状态时立即执行。
2. **对称排队（Symmetric Queuing）**：
   - 当 Agent 正在推理/工具执行/等待审批时，用户输入 `!cmd` 回车 $\rightarrow$ **进入该 Session 的待执行队列**，等待本轮 Run 结束回归 `Idle` 后自动执行。
   - **对称地**，当 Inline `!cmd` 正在执行（`InlineShellRunning`）时，用户输入普通文本发给 LLM 回车（或再输入另一个 `!cmd`）$\rightarrow$ **同样进入同一 FIFO 队列**，等待当前 `!cmd` 结束回归 `Idle` 后自动发出 `VelaClient::send_message` 或执行下一条指令。
3. **前端本地隔离**：排队队列与 Shell Card 属于 `vela-tui` 的交互编排层能力，只消费 [VelaClient](../../core/crates/vela-core/src/client/mod.rs) 暴露的公开事件流（`RunFinished` / `RunFailed` / `RunCancelled` / `ApprovalRequired`），无需修改 `vela-core`。

### 2.2 Session 活动状态机与统一 FIFO 队列

每个根会话（`SessionId`）在 TUI 侧维护独立的状态机：

```mermaid
stateDiagram-v2
    [*] --> Idle

    Idle --> AgentRunning: 提交 UserPrompt\n(调用 VelaClient::send_message)
    Idle --> InlineShellRunning: 提交 !cmd\n(拉起异步子进程)

    AgentRunning --> WaitingApproval: 收到 ApprovalRequired
    WaitingApproval --> AgentRunning: 提交 ApprovalSubmit
    AgentRunning --> Idle: 收到 RunFinished / RunFailed / RunCancelled\n且队列为空
    AgentRunning --> DrainingNext: 收到 Run 终态且队列非空

    InlineShellRunning --> Idle: 进程退出或用户取消\n且队列为空
    InlineShellRunning --> DrainingNext: 进程退出或用户取消\n且队列非空

    DrainingNext --> AgentRunning: 队头为 UserPrompt
    DrainingNext --> InlineShellRunning: 队头为 !cmd
```

> 注：处于 `AgentRunning`、`WaitingApproval` 或 `InlineShellRunning` 期间，任何新提交的 `UserPrompt` 或 `!cmd` 均按顺序压入该 Session 的 `PendingTurnQueue`（FIFO）。

### 2.3 Inline `!` 的交互与执行机制

* **输入识别**：在 Composer 中以 `!` 开头输入时，输入框左侧提示符切换为 **`run shell: `**，以极克制的视觉提示告知用户当前不会唤醒 LLM、零 Token 消耗。
* **PTY 与交互式 stdin**：行内命令通过 PTY（`process-wrap` 隔离进程组）异步执行；检测到需要交互输入时，输入区提示符切换为 **`stdin › `** 接管标准输入，支持 `Ctrl+D` 发送 EOF。
* **Shell Tab 补全**：在 `!cmd` 模式下按 `Tab` 触发路径与命令补全。
* **`!cd` 目录切换联动**：执行 `!cd <dir>` 成功时，同步更新当前会话工作目录、侧边栏会话列表与 Git 分支状态。
* **`sudo` 识别与密码提示**：通过 `sudo -A` askpass 机制与内联密码框安全接收密码，不回显明文。
* 忙碌时提交命令或消息后，阅读列分界线上方的 **Queue Pill** 显示排队序号和摘要（如 `⏳ #1 · !cargo test · 即将执行`）。可通过快捷键清空队列。
* **取消机制**：
  * 执行中的 Inline `!cmd` 支持 `Ctrl+C` / `Esc` 中止子进程，并在 Shell Card 中标明 `Cancelled`。
  * 若在 `AgentRunning` 或 `InlineShellRunning` 期间按 `Esc` 取消当前任务，**已排队的队列自动暂停并等待用户二次确认**（详见 [interaction.zh.md](./interaction.zh.md#52-queue-pill-与-esc-中断暂停机制)）。
* **Shell Card 视图边界**：`ShellCard` 仅保存在 TUI 内存中（不写入 `vela-session` 持久化历史），默认收拢为简洁摘要行（命令、退出码、耗时、首尾行预览），可在详情浮层展开完整输出或拖选复制；不设执行超时，保留行数上限由 `[shell].shell_card_max_lines` 控制。

---

## 3. 后台会话队列通知

当用户在查看 Session B 时，后台 Session A 的排队指令触发执行，TUI 会在左上角生成短暂 `Toast` 提醒，同时在侧边栏标出 Session A 的活跃状态点。
