**English** | [中文](inline_shell.zh.md)

# Vela TUI Inline Shell Command Design

> **Scope**: `vela-tui` (Full-screen workspace / Alternate Screen)  
> **Related Baselines**: [Vela Manifesto](../../doc/manifesto.md), [Development & Coding Standards](../../doc/coding_standards.md), [vela-core Design](../../core/doc/foundation/core.md)

---

## 1. Design Goals and Boundaries

In the full-screen workspace (`ratatui` + `crossterm` `AlternateScreen`), users need both an immersive AI collaboration experience and frequent direct execution of terminal commands (such as `git status`, `cargo test`, changing directories to inspect logs, or interactive debugging).

Submitting inline commands such as `!git diff` or `!cargo check` in the input box executes them within the current session and writes their output to the timeline via a Shell Card. When busy, they execute sequentially in the session's queue.

---

## 2. Inline `!` and Symmetric Queuing

### 2.1 Core Invariant: Strict Serialization, Zero Concurrent Races

Inline `!` commands write directly to the current Session's timeline view and often read or write workspace files. To prevent causal confusion and workspace race conditions caused by "the LLM streaming output/running tools while the user concurrently cuts in with shell commands":

1. **Execution gate**: Inline `!` executes immediately only when the current Session is in the **`Idle`** state.
2. **Symmetric queuing**:
   - When the Agent is reasoning, executing tools, or waiting for approval, entering `!cmd` and pressing Enter $\rightarrow$ **enters that Session's pending queue**, waiting until the current run finishes and returns to `Idle` before executing automatically.
   - **Symmetrically**, while an Inline `!cmd` is running (`InlineShellRunning`), entering plain text for the LLM and pressing Enter (or entering another `!cmd`) $\rightarrow$ **enters the same FIFO queue**, waiting until the current `!cmd` exits and returns to `Idle` before automatically calling `VelaClient::send_message` or executing the next command.
3. **Frontend-local isolation**: The pending queue and Shell Card belong to `vela-tui`'s interaction orchestration layer, consuming only the public event stream exposed by [VelaClient](../../core/crates/vela-core/src/client/mod.rs) (`RunFinished` / `RunFailed` / `RunCancelled` / `ApprovalRequired`) without modifying `vela-core`.

### 2.2 Session Activity State Machine and Unified FIFO Queue

Each root session (`SessionId`) maintains an independent state machine on the TUI side:

```mermaid
stateDiagram-v2
    [*] --> Idle

    Idle --> AgentRunning: Submit UserPrompt\n(call VelaClient::send_message)
    Idle --> InlineShellRunning: Submit !cmd\n(spawn async subprocess)

    AgentRunning --> WaitingApproval: Receive ApprovalRequired
    WaitingApproval --> AgentRunning: Submit ApprovalSubmit
    AgentRunning --> Idle: Receive RunFinished / RunFailed / RunCancelled\nand queue is empty
    AgentRunning --> DrainingNext: Receive terminal Run event and queue non-empty

    InlineShellRunning --> Idle: Process exited or user cancelled\nand queue is empty
    InlineShellRunning --> DrainingNext: Process exited or user cancelled and queue non-empty

    DrainingNext --> AgentRunning: Queue head is UserPrompt
    DrainingNext --> InlineShellRunning: Queue head is !cmd
```

> Note: While in `AgentRunning`, `WaitingApproval`, or `InlineShellRunning`, any newly submitted `UserPrompt` or `!cmd` is pushed in order onto that Session's `PendingTurnQueue` (FIFO).

### 2.3 Inline `!` Interaction and Execution Mechanics

* **Input recognition**: When typing starts with `!` in the Composer, the prompt on the left of the input box switches to **`run shell: `**, a restrained visual cue indicating that no LLM will be invoked and zero tokens will be consumed.
* **PTY and interactive stdin**: Inline commands execute asynchronously via PTY (`process-wrap` isolated process group). When interactive input is detected, the input area prompt switches to **`stdin › `** to take over standard input, supporting `Ctrl+D` to send EOF.
* **Shell Tab completion**: Pressing `Tab` in `!cmd` mode triggers path and command completion.
* **`!cd` directory switching**: When `!cd <dir>` succeeds, the current session's working directory, sidebar session list, and Git branch status are updated in sync.
* **`sudo` detection and password prompt**: Uses the `sudo -A` askpass mechanism with an inline password field to securely receive passwords without echoing plaintext.
* Submitting commands or messages while busy displays a **Queue Pill** above the reading-column divider showing the queue index and summary (e.g., `⏳ #1 · !cargo test · up next`). The queue can be cleared via shortcut.
* **Cancellation**:
  * A running Inline `!cmd` can be aborted with `Ctrl+C` / `Esc`, marking the Shell Card as `Cancelled`.
  * Pressing `Esc` to cancel the active task during `AgentRunning` or `InlineShellRunning` **automatically pauses any queued items and awaits user confirmation** (see [interaction.md](./interaction.md#52-queue-pill-and-esc-interrupt-pause-mechanism)).
* **Shell Card view boundary**: `ShellCard` lives only in TUI memory (not written to `vela-session` persistent history), collapses by default to a concise summary line (command, exit code, duration, head/tail preview), and can be expanded in a detail overlay for full output or drag-to-copy. There is no execution timeout; retained lines are capped by `[shell].shell_card_max_lines`.

---

## 3. Background Session Queue Notification

When the user is viewing Session B and a queued command in background Session A starts executing, the TUI shows a brief `Toast` notification in the top-left corner and marks Session A with an active status dot in the sidebar.
