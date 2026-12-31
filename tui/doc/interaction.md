**English** | [中文](interaction.zh.md)

# Vela TUI Main Workspace UI Design and Interaction Specification

> **Scope**: `vela-tui` main conversation and collaboration workspace (entered after transitioning from the [Initial Welcome Screen](./welcome_screen.md))  
> **Related Baselines**: [Vela Manifesto](../../doc/manifesto.md), [TUI Architecture](./architecture.md), [Initial Welcome Screen Design](./welcome_screen.md), [Inline Shell Design](./inline_shell.md), [Public Protocol Contract](../../core/doc/foundation/protocol.md), [Policy & Approval Module](../../core/doc/modules/policy.md)

---

## 1. Design Principles

The main workspace continues the minimalist geometric language of the initial welcome screen: **no heavy chrome, high signal-to-noise ratio, and restrained micro-animations**. Visual order and polish are established through three core rules:

1. **Zero Heavy Chrome & Semantic Line Order**: Never slice the canvas with `┌─┐` closed boxes; use only minimal horizontal rules, single-side thin vertical bars (`│` / `▌`), status dots (`●`), and deliberate whitespace to separate hierarchy.
2. **Single Rhythm Source**: At any moment, **only one periodic animated focus may exist on screen**—when idle for input, the cursor blinks and the divider is static; when the system or model is actively streaming/executing, the divider breathes and the cursor stays still, eliminating visual noise from competing animations.
3. **Progressive Disclosure**: Thinking collapses automatically; tool calls and `!` shell runs default to single-line summaries. Edit diffs expand inline in the timeline, and long command outputs open in a detail overlay.

---

## 2. Main Workspace Spatial Layout

### 2.1 Panorama Diagrams

#### State A: Default Clean Workspace (Left Session Timeline Hidden)

```text
                                                                   Vela (v0.0.1)  ← Row 0 dedicated top line

     ▌ You
       Help me check the state machine transitions in handler.rs

     ▌ vela
       ✦ thinking · scrolling last 2–3 lines in dim gray...                       ← Rolling 2–3 line preview while thinking; collapses on finish
       Sure, I located the dispatch branch in `PendingTurnQueue`.

       ● read  tui/src/state/handler.rs                                    0.02s  ← Single-line tool summary (dot on left; click/Enter to expand)
       ● edit  tui/src/state/handler.rs  (+14 / -3)                [Expand diff]

                                                    ⏳ #1 · !cargo test · up next  ← Queue Pill (docked above divider only when queued)
────────────────────────────────────────────────────────────────────────────────  ← Input divider
                                       │                                          ← Input bar (blinking cursor only; static when Busy)
 workspace auto                                  anthropic · claude-sonnet-4 · high (· 18k/200k)
   ↑ Bottom-left: policy mode                      ↑ Bottom-right: provider · model · thinking effort (+ context if enabled)
```

#### State B: Left Session Timeline (Push-Split) + Docked `/` Command Menu

```text
  Sessions              × │                                         Vela (v0.0.1)
                          │
  ▏   Inline cmd refactor │       Refactoring complete and verified.
      Welcome starfield   │
                          │     │ /model     Switch provider and model
                          │     │ /session   Create or switch session
                          ╵     │ /new       New session or return to welcome

                              ──────────────────────────────────────────────────
                                                    /│
 ~/code/Vela   n new · t trash · del delete · ctrl+b close             interactive · anthropic · claude-sonnet-4 · high
```

### 2.2 Spatial Partition Specification

| Region | Position & Sizing Rules | Default Visibility | Core Role & Visual Style |
|---|---|---|---|
| **Row 0 Top Line** | Always reserves viewport row `0` | **Persistent** | Displays low-contrast `Vela (v0.0.1)` in the top-right; when the left Session sidebar is open, aligns the sidebar title on the left |
| **Left Session Timeline** | Left viewport panel (toggled by shortcut), **push-splitting** the main content area | **Hidden by default** | Lists sessions for the current workspace flatly. Its right vertical border terminates early with `╵`, leaving one blank row above the input divider |
| **Main Timeline Reading Area** | Main workspace body; vertically scrollable via wheel/keyboard | **Persistent** | Renders conversation, thinking preview/collapsed summary, tool summaries, Inline `!` Shell Cards, and approval summaries. Default max reading width is `88` columns (configurable) |
| **Docked Layer Above Divider** | Positioned directly above the input divider, following the reading column | **On demand** | Hosts the **Queue Pill** and inline **`/` / `$` / `@` / Shell Tab** completion lists (`OpenFile` overlay centers in the timeline) |
| **Input Divider** | Spans full terminal width when sidebar is collapsed; shrinks to main reading area when expanded | **Persistent** | Separates reading area and input area. Middle segment animates with a breathing pulse while tasks run |
| **Minimal Input Bar** | Below the divider; starts at 1 line and grows with newlines | **Persistent** | No box borders—only the blinking cursor (mutually exclusive with divider animation); temporarily taken over as a single-key confirmation bar during approval |
| **Bottom Footer Badges** | Left and right edges of the bottommost viewport row | **Persistent** | **Bottom-left**: workspace path and Git branch;<br/>**Bottom-right**: `policy_mode · provider · model · thinking_effort` (`—` placeholder if no thinking effort); appends context usage on the right when enabled |

---

### 2.3 Sidebar Session Management

The sidebar lists sessions in the current workspace flatly. When an independent inline `!cd` enters another directory, the session list and footer path switch together, opening a blank workspace session for the target directory; the session record is created on first submission, and the original session remains accessible from the original workspace. Session titles are left-aligned, with duplicate titles showing relative update times on the right. The active session is marked with an ice-blue thin bar.

The sidebar header displays the current tab title and `×`. The bottom status bar shows shortcut hints between the path and model info, omitting the whole hint if space is tight. Clicking "Trash" or "Sessions" in the hint switches tabs, or pressing `t` while the sidebar is focused. Cursor movement previews immediately; `Enter` or `→` confirms the session and collapses the sidebar, while `←` collapses it directly. Trash lists sessions in the current workspace in reverse order of deletion; browsing Trash keeps the current session in the main reading area.

| Action | Entry | Feedback |
|---|---|---|
| Move to Trash | Press `Delete` on a selected session in Sessions | Selects an adjacent session on success. If the active session was moved, the main reading area prompts to pick a session while preserving the input draft. Running sessions can be trashed after they finish |
| Restore | Press `r` on a selected session in Trash | Restores to its original folder (or root if unavailable); sidebar remains in Trash |
| Delete Permanently | Press `Delete` on a selected session in Trash | Confirmation bar above the input area lists the session name and workspace, warning that all history will be permanently deleted. Defaults to "Cancel"; `Esc` closes it |
| Empty Trash | Click "Empty…" at the top of Trash, or press `Shift+Delete` per footer hint | Confirmation bar defaults to "Cancel". After verifying the workspace and session count, press `↓` to select "Empty Trash" and `Enter` to permanently delete those sessions and their history |

While awaiting Core acknowledgment, the target row shows a pending indicator. On failure, the item and cursor position are preserved. Sessions that only ran local `!` commands without saved history use a discard confirmation and are removed from the sidebar upon confirmation.

## 3. Input Divider and Cursor Animation

### 3.1 Single Rhythm Source (Core Visual Harmony Constraint)

To avoid visual split caused by the input cursor and divider blinking/pulsing simultaneously, the system enforces **mutually exclusive breathing**:
* In **idle input focus (`Idle`)**, the input cursor blinks periodically and the divider is static.
* In **active task states (`AgentRunning` / `ToolExecuting` / `InlineShellRunning` / `WaitingApproval`)**, the center of the divider breathes while the cursor moves with input without blinking.

### 3.2 Divider State Semantics and Animation Table

Both ends of the divider remain low-contrast. The active color expands and contracts symmetrically in the center, covering at most `34%` of the divider's width.

| Run State | Trigger Source | Divider Color Semantics | Animation Form | Cursor State |
|---|---|---|---|---|
| **`Idle`** | No active task | Subtle neutral silver-gray | **Static** | **Blinking / breathing** |
| **`Thinking`** | Receiving `ModelThinkingDelta` | Soft cool slate-blue / light indigo | Slow, subtle **center shrink ↔ stretch** (deep breath) | Static |
| **`Streaming`** | Receiving `ModelTextDelta` | Primary foreground (`palette.fg_primary`) | Smooth medium-speed **center shrink ↔ stretch** (steady pulse) | Static |
| **`ToolExecuting`** | Kernel tool execution phase | Theme accent (`palette.accent_primary`) | Brisk, steady breathing pulse | Static |
| **`InlineShellRunning`** | Inline `!cmd` subprocess running | Inline shell accent (amber / cyan-green) | Compact, tight pulse—distinct from LLM execution at a glance | Static |
| **`WaitingApproval`** | Received `ApprovalRequired` | **Warm amber-orange** | Slow high-visibility breathing to signal human decision needed | Static |
| **`Error`** | `RunFailed`, model gateway error, non-zero `!cmd` exit, config load error | **Soft alert red** | Brief **1–2 pulses then holds solid red** until new user input or recovery | Resumes blinking on new input |
| **`RunCancelled`** | User pressed `Esc` to interrupt | Dim gray | Quick inward contraction to center, then smoothly settles into static `Idle` line | Resumes blinking |

---

## 4. Main Timeline Component Typography

### 4.1 Conversation Body and Code Blocks (Borderless + Max Reading Width)

* **Max reading width & centered column**: Conversation prose and code blocks are capped at **`88` columns** (default `center`-aligned, sharing the same left text spine as the `86`-column workspace input bar below; width and `left` / `center` alignment are configurable in `tui.toml`), preventing hard-to-scan ultra-wide lines.
* **Role indicators**: No speech-bubble borders—just a `1`-column narrow semantic color bar `▌` on the left with a light label (e.g., `You` / `vela`), using whitespace to separate turns naturally.
* **Code blocks**: No four-sided boxes; delimited by a subtle background tint or minimal left guide line with syntax highlighting.

### 4.2 Thinking

* **While streaming**: Rolling preview shows only the **last 2–3 lines in low-saturation gray**, conveying reasoning direction without crowding the conversation;
* **After thinking finishes**: The thinking block **auto-collapses** into a single-line summary (e.g., `✦ thought · 3.2s ▸`). Users can open a preview overlay above the input area via mouse or keyboard to read the full reasoning.

### 4.2.1 Web Search

When the model invokes hosted web search, the timeline displays search queries, opened URLs, or in-page find queries between the thinking preview and the answer. Each action shows its individual status (in progress, completed, failed, or incomplete). Streaming requests update the same line by call ID; non-streaming requests display results once the response arrives. Retries clear records from the previous attempt.

Up to three recent items are shown by default; once the step finishes, clicking the record expands all actions and truncated long text. Reopening a session restores records from the assistant message's `web_searches`. Sub-tasks show web search status only on their delegation card.

### 4.3 Tool Calls and Diff Previews

* Tool card dots and labels indicate running, completed, partially completed, failed, cancelled, or unknown status. Live cards start a timer when tool execution begins and retain the duration afterward. Reloaded sessions or calls without a start event show status only.
* Multi-step plans show a summary by default; clicking the title expands/collapses in place. Single edits preview the first 5 lines with longer diffs expandable; a single call containing multiple edits expands by default, showing each path and diff individually rather than just an `n/n` count. Drag-selecting text does not collapse cards.
* The UI shows "running" only after authorization succeeds. Calls that fail preflight or are cancelled while queued show their final status directly.

### 4.4 Inline `!` Shell Card

* Uses the same borderless style with a dedicated terminal color bar, collapsing by default to a concise summary (command, exit code, duration, and head/tail output preview);
* Full output can be inspected in the preview overlay above the input area via mouse or keyboard, and an output summary can be inserted into the next prompt as context via shortcut. See [Inline Shell](./inline_shell.md).

### 4.5 Worker Delegation Cards

* `delegate_task` and `worker` cards reuse the normal tool header and expand/collapse interaction. They stay collapsed to one compact line by default, during the first 3 seconds of a run, and whenever multiple workers share the same parent run and step.
* A single worker running for at least 3 seconds reveals a restrained preview under a faint vertical bar: up to two recent completed tool/web-search activities with static `✓`/`×` marks, a current line such as `› search · 3s` or `› thinking · 4s`, and a footer with step, tool-call count, and settled tokens when available. While the body is visible the header drops duplicate phase text and keeps the status dot, task, total duration, and disclosure. Long activity rows truncate instead of growing the card on narrow screens.
* Clicking the card or using the existing timeline toggle expands the full recent activity history and the parent output result; collapsing explicitly suppresses the automatic preview. Manual expansion survives successful completion; otherwise a completed worker returns to its single-line card.
* A failed worker keeps a short safe error code or localized hint plus the most recent failed tool name while collapsed. Raw parent `output_summary` is only shown after expanding, like ordinary tool details. Cancelled workers are labelled distinctly from failures.
* Parallel workers remain compact without a separate dashboard. When two or more worker cards share a parent run and step and at least one is still active, a faint group heading (`Workers  1/2 finished` / `并行任务  已结束 1/2`) precedes the first card; failed or cancelled workers count as finished rather than successful, and the heading disappears once all finish. A lone survivor resumes automatic preview. Worker previews refresh once per second while ordinary tool timers keep their faster live cadence. See `tui/src/ui/widgets/timeline/cards/worker.rs`.

---

## 5. Overlay System, Instant Completion, and Human Approval Takeover

### 5.1 Two Overlay Forms

| Interaction Type | Trigger | Spatial Placement & Form | Background Treatment |
|---|---|---|---|
| **Docked Instant Completion** | Typing `/` command, `$` skill, `@` file ref, or pressing `Tab` in `!cmd` | Expands above the input divider centered along the reading column, with a left vertical bar `│` and highlighted selection band | Preserves background brightness |
| **Modal Overlay** | Pickers, command palette, detail preview, confirmations, and `OpenFile` path picker | Command/model overlays dock above the divider in the workspace and center on the welcome screen; `OpenFile` centers in the timeline | `tachyonfx` applies a **subtle Dim Scrim** |

### 5.2 Queue Pill and `Esc` Interrupt-Pause Mechanism

* Prompts or `!cmd` submitted during `AgentRunning`, `WaitingApproval`, or `InlineShellRunning` enter `PendingTurnQueue`, displaying a Queue Pill above the input divider (e.g., `⏳ #1 · !cargo test · up next`).
* **Pause for confirmation after interrupt**: When the user presses `Esc` to actively cancel a running task, **queued items do not auto-execute**; instead, the queue switches to **paused-for-confirmation** (e.g., `⏸ Paused #1 · !cargo test · [Enter] Resume / [x] Clear`), preventing accidental execution of follow-up commands that depended on the cancelled run's output.

### 5.3 Human Approval Takeover (Aligned with `PolicyMode`)

When a tool call hits an `AskUser` gate under `Interactive` or `WorkspaceAuto`:

1. The divider's center breathes warm amber-orange, and the bottom of the timeline displays the pending tool name, arguments, and reason. Pressing the detail key opens the diff or full arguments above the input area.
2. **Temporary input bar takeover**: Below the divider, the input bar temporarily switches to a single-key confirmation bar (also supporting left/right arrow selection + Enter), strictly mapping to `ApprovalDecision` in [protocol.md](../../core/doc/foundation/protocol.md#L263-L266):
   * **`[y]` Allow**: `ApprovalDecision::AllowOnce`;
   * **`[n]` Deny**: `ApprovalDecision::Deny`;
   * **`[r]` Reason**: Enters inline deny-reason editing mode to submit `ApprovalDecision::Deny` with a note;
   * **`[a]` Allow for session**: `ApprovalDecision::AllowForSession { scope }` (shown only when `suggested_scopes` from the kernel is non-empty);
   * **`[d]` Details**: Opens the full arguments/diff preview overlay for the pending operation;
3. **Lossless draft preservation**: If the user had already typed a partial queued message in the input bar when approval triggered, `Store.composer` stashes that draft during takeover and restores it losslessly once the approval decision is submitted.

---

## 6. Status Badges, Configurability, and Keybinding Baseline

### 6.1 Footer Status Badges

* **Bottom-left · Workspace Path & Git Branch**: Shows `effective_working_directory()`. Inside a Git worktree, the branch name appears after the path in primary white, `detached HEAD` displays as `(short HEAD)`, and uncommitted changes append a warm `*`. When space is tight, the path and branch are shortened, and the branch badge is hidden if too narrow. Git status is re-probed in the background on session switch, inline `!cd`, `!cmd` exit, host shell return, agent run completion, and terminal focus regain.
* **Bottom-right · Policy Mode & Model**:
  * Policy status reflects the active session's `PolicyMode` in real time:
    * `Interactive` → `interactive`
    * `WorkspaceAuto` → `workspace auto`
    * `FullAuto` → `full auto` (subtle warm tint indicating elevated auto-approval)
  * Default display: `provider · model · thinking_effort` (`—` placeholder when no thinking effort, e.g., `openai · gpt-4o · —`);
  * When context usage is enabled in `tui.toml`, appends usage to the right of thinking effort (based on `TokenUsage` and `context_window`), e.g., `anthropic · claude-sonnet-4 · high · 18.4k/200k`.

### 6.2 `tui.toml` Configurability and Default Keybindings (Overridable)

* **`[ui]` configurable boundaries**: Includes UI `language` (`en` or `zh`, default `en`), text decorations, max reading width (default `88`), alignment (default `center`), context usage display, animations, and starfield. At startup, `--lang` overrides `tui.toml`. At runtime, `/lang en` or `/lang zh` switches immediately and persists across `/reload`; `/lang config` restores the config-file language. Themes are not configurable—the color scheme is fixed to the built-in dark palette.
* **Default keybinding baseline (all overridable via `[input.keymap]`)**:

| Default Keybinding | Action | Description |
|---|---|---|
| `Ctrl+C` | Interrupt current run / Quit | Copies if text is selected; interrupts task when busy, quits when idle |
| `Ctrl+B` | Toggle left Session Timeline | Push-splits the main workspace open or closed |
| `Ctrl+K` | Open global command palette | Centered dimmed overlay |
| `Ctrl+V` | Paste from system clipboard | Inserts images, file references, or text in the normal message input bar |
| `Ctrl+U` | Clear entire input draft | Active only when input bar is focused; preserves submitted input history |
| `Shift+Tab` / `Alt+m` | Cycle `PolicyMode` | Cycles between `interactive` / `workspace auto` / `full auto` |
| `Esc` | Interrupt run / Close overlay | Closes overlays first if open; when running, interrupts task and pauses queued items |
| `/` · `$` · `@` · `!` | Activate command / skill / file / Inline Shell | Triggers completion or switches to inline command execution |
