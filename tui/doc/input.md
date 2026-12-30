**English** | [中文](input.zh.md)

# Vela TUI Input Module (`input`) Detailed Design

> **Scope**: `vela-tui` input subsystem (keyboard, mouse, paste, terminal resize, and terminal focus collection and semantic translation)  
> **Related Baselines**: [TUI Architecture](./architecture.md), [Main Workspace UI Design & Interaction Spec](./interaction.md), [Initial Welcome Screen Design](./welcome_screen.md), [Inline Shell Design](./inline_shell.md), [Development & Coding Standards](../../doc/coding_standards.md)

---

## 1. Module Role and Architectural Boundaries

In `vela-tui`'s **`input` → `state` → `ui(&AppStore)`** unidirectional data flow, `input` is responsible for **terminal event collection, physical input normalization, and context-aware semantic translation**, strictly adhering to the following boundaries:

1. **Zero Store Mutation**: `input` neither holds nor mutates `Store`; all business and view state reads happen solely through the shared read-only projection `InputContext` (and the previous frame's read-only geometric snapshot `HitMap`). Configuration is consumed read-only from `InputConfig` in the independent `config` module.
2. **Tight Facade & Protocol Isolation (`crossterm` stops at `input`)**: `input`'s internals remain private, exposing only a unified facade: `InputEngine`, `InputTranslator`, `RawInput`, `InputError`, `KeymapScope`, `KeyChord`, `KeyCode`, `KeyModifiers`, `ChordParseError`, and `KeymapDiagnostic`. Neither `state` nor `ui` depends directly on `input`, and external modules never handle `crossterm::event::Event` directly—they consume only the shared domain event `InputEvent`.
3. **No Direct Cross-Module Calls**: `input` never calls `ui` or `vela-core` directly, and never peeks inside `Composer`'s text buffer (`/` and `!` semantic recognition is handled by `state/handler` based on the leading character of the input buffer).
4. **Cohesive Physical Transients**: Double-click timing, drag origins, protocol enhancement state, and compiled keymap indices belong to the input driver layer itself, maintained inside `input` and safely reset on `suspend` without polluting `Store`.
5. **Code Size Constraints**: Follows the "domain directory" and `≤ 400` lines per `.rs` file rules in [coding_standards.md](../../doc/coding_standards.md#L27-L84), with `unsafe_code = "forbid"` and `unwrap`/`expect`/`panic` denied in production code.

---

## 2. Internal Four-Stage Pipeline Architecture

Internally, `input` is structured as a four-stage pipeline: **Collection & Protocol Driver → Physical Normalization & Transient Gestures → Scoped Routing & Hit Translation → Semantic Event Output**:

```mermaid
flowchart LR
    Term(["Terminal stdin / TTY"]) --> Listener

    subgraph Input["input Module Internal Architecture"]
        direction TB
        Listener["1. listener (I/O Driver & Protocol Layer)<br/>EventStream · Protocol Toggles · Suspend Control"]
        Norm["2. Normalization & Physical Transients<br/>Event normalization (Release filter / Paste norm)<br/>Gesture tracking (double-click timer / drag origin)"]
        Router["3. Context Routing & Mapping<br/>keymap routing & compile-time lookup<br/>mouse coordinate hit translation"]
        Out["4. Contract Output<br/>InputEvent"]

        Listener -->|"Raw crossterm::Event"| Norm
        Norm -->|"NormalizedInput"| Router
        Router --> Out
    end

    Ctx(["InputContext (&Store read-only projection)"]) -.->|"Read-only injection"| Router
    Hit(["HitMap (pure geometry snapshot from ui)"]) -.->|"Read-only injection"| Router
    Out -->|"InputEvent"| State(["state/handler"])
```

### 2.1 Dual Channels: Runtime Controller & Offline Pure Testing

- **Online Runtime Channel (`InputEngine`)**: Held by the `app` main loop, composing `InputListener` (async I/O) and `InputTranslator` (pure in-memory translation). Using a two-step interface ("await raw event `next_raw` → build `InputContext` → synchronously `translate`") avoids borrowing `Store` across `.await` in the main loop, while also providing `suspend`/`resume` and hot config updates.
- **Offline Deterministic Channel (`InputTranslator`)**: Completely detached from `listener` and real terminal devices, combining only event normalization, `keymap`, and `mouse`. Tests can feed synthetic raw events and `InputContext`/`HitMap` directly into `InputTranslator::translate(raw_event, &ctx)` for 100% deterministic unit testing.

---

## 3. Submodule Breakdown and Responsibilities

`input` is organized around **external contract orchestration + 4 cohesive submodules (`listener`, `normalize`, `keymap`, `mouse`)**:

| Submodule / Unit | Core Responsibilities | Constraints & Boundaries |
|---|---|---|
| **Module Facade & Runtime Orchestration**<br/>(`InputEngine`, `InputTranslator`, `RawInput`) | Exposes the unified facade: online async collection & translation (`InputEngine`), offline synchronous translation (`InputTranslator`), and keymap compilation diagnostics | Completely hides `crossterm` types and internal submodules; holds no mutable business state or shared contract definitions; no direct dependency on `ui`, `state`, or `vela-core` |
| **`listener`**<br/>Terminal Collection & Protocol Layer | • **Event stream collection**: Wraps `crossterm::EventStream` async reads and cancellation<br/>• **Protocol lifecycle**: Manages probing and idempotent toggling of `MouseCapture`, `BracketedPaste`, and `Kitty` keyboard enhancement; handles pause/resume on `/reload` and foreground auth | The only submodule touching terminal `stdin` I/O; `suspend` must completely release `EventStream` so it never contends with a child shell for input |
| **`normalize`**<br/>Physical Normalization | • Filters `KeyEventKind::Release`, normalizes `BackTab`/modifiers, and sanitizes paste newlines and control characters to produce `NormalizedInput` | Pure in-memory, stateless normalization |
| **`keymap`**<br/>Keymap Compilation & Layered Routing | • **Specs & defaults**: Defines `KeyChord` parsing/formatting and default bindings + conflict-free fallbacks across 8 scopes<br/>• **Compilation & diagnostics**: Merges `tui.toml` `[input.keymap.<scope>]` into a read-only `CompiledKeymap` and emits conflict/syntax warnings<br/>• **Priority routing**: Maps keystrokes to semantic `InputEvent` using `InputContext` along a fixed precedence stack | Pure in-memory, zero I/O; never inspects `Composer` text buffer contents; compilation errors warn and fall back without blocking startup |
| **`mouse`**<br/>Geometric Hit-Testing & Gesture Translation | • **Hit model**: Defines `HitMap` and `HitTarget` index structures to locate the region/element under the cursor from the previous frame's layout<br/>• **Gesture tracking**: Maintains physical transient timers/state (single/double-click detection, drag origin tracking, scroll coalescing) and translates them into scroll, card toggle, or backdrop-close events | Never mutates `Store`; physical transients stay internal and reset on `suspend` |

---

## 4. Core Contracts: `InputContext` and `InputEvent`

### 4.1 Read-Only Context Projection (`InputContext`)

Before translating each event, the `app` main loop builds a thin borrowed view `InputContext` from `&AppStore` and the previous frame's `HitMap`:

| Field | Type (Example) | Description |
|---|---|---|
| `scene` | `SceneMode` (`Welcome` / `Workspace`) | Distinguishes the initial welcome screen from the main workspace |
| `has_selection` | `bool` | Whether a text selection currently exists (governs `Ctrl+C` copy vs. `Esc` clear) |
| `sidebar_open` | `bool` | Whether the left Session sidebar is open (determines whether `Esc` closes the sidebar first or cancels/interrupts) |
| `focus` | `FocusArea` (`Composer` / `Sidebar` / `Timeline`) | Determines the default keyboard target when no overlay is active |
| `active_overlay` | `OverlayKind` (`None` / `CommandPalette` / `ModelPicker` / `ModelManager` / `PolicyPicker` / `ApprovalDetail` / `SessionActions` / `DetailPreview` / `Help`) | Controls modal overlay interception and filtering/scrolling semantics |
| `completion` | `Option<CompletionKind>` (`Slash` / `Skill` / `AtFile` / `Shell` / `OpenFile`) | Currently open command, skill, file, or shell completion |
| `approval` | `ApprovalContext` | Approval takeover state (`Pending { has_scopes }` / `EditingNote` / `None`) |
| `activity` | `ActivityContext` | Current session activity state (including `busy` and whether a paused queue is awaiting confirmation) |
| `composer_empty` | `bool` | Whether the input box is empty (controls whether `queue_paused` single-key shortcuts are active) |
| `shell_stdin_active` | `bool` | Whether `!cmd` PTY interactive stdin takeover mode is active |
| `hit_map` | `&'a HitMap` | Pure geometric click/scroll region index returned by `ui` from the previous frame |

### 4.2 Strongly Typed Semantic Events (`InputEvent`)

`InputEvent` is partitioned by interaction domain, completely hiding low-level keycode details:

- `System(SystemEvent)`: `Resize { cols: u16, rows: u16 }`, `FocusGained`, `FocusLost`
- `Global(GlobalEvent)`: `Quit`, `InterruptTask`, `CancelOrDismiss`, `ToggleSidebar`, `OpenCommandPalette`, `CyclePolicyMode`
- `OpenPath(PathLink)` / `Selection(SelectionEvent)`: Click-to-open path links and mouse text selection/copy events
- `Overlay(OverlayEvent)`: `Close`, `ScrollLines(i16)`, `PageUp`, `PageDown`, `SelectPrev`, `SelectNext`, `SelectAll`, `Confirm`, `OpenModelEffort`, `FilterChar(char)`, `FilterBackspace`, `Paste(SecretString)`, `Tab`, `Cursor`/`Edge`/`Delete`/`ClearField`, `SessionChoice`/`EmptyTrashChoice`
- `Approval(ApprovalEvent)`: `AllowOnce`, `Deny`, `AllowForSession`, `InspectDetail`, `SelectPrev`, `SelectNext`, `ConfirmSelected`, plus deny-note editing events (`BeginDenyNote`/`Note*`/`SubmitDenyNote`/`CancelDenyNote`)
- `Completion(CompletionEvent)`: `SelectPrev`, `SelectNext`, `ScrollLines(i16)`, `Accept`, `AcceptIndex(usize)`, `Dismiss`
- `Queue(QueueEvent)`: `ResumePaused`, `ClearPaused`
- `Sidebar(SidebarEvent)`: `SelectPrev`, `SelectNext`, `OpenSelected`, `Close`, `FocusComposer`, `ScrollLines(i16)`, `SelectById(SessionId)`, `SelectTrashedById(SessionId)`, `ToggleTab`, `SelectTab`, `DeleteSelected`, `RestoreSelected`, `RequestEmptyTrash`, `NewSession`
  - `SelectPrev` / `SelectNext` on the sessions tab perform **preview cursor movement**: whichever session the cursor lands on is immediately rendered in the main reading area (issuing a load request if not yet synced), while focus stays on `Sidebar` and the list scrolls minimally to keep the cursor row visible. Only `OpenSelected` (`Enter`) confirms the session, **collapses the sidebar**, and returns focus to `Composer`. When an unsubmitted `/new <title>` draft exists, cursor movement does not alter the current workspace so the draft is not overwritten.
- `Timeline(TimelineEvent)`: `ScrollLines(i16)`, `PageUp`, `PageDown`, `ToggleOrInspectSelected`, `FocusComposer`, `ToggleCard(TimelineItemId)`, `ToggleCardAt(TimelineItemId)`
  - When the sidebar is focused, `t` toggles between Sessions and Trash. `Delete` on the Sessions tab moves the item to Trash. In Trash, up/down keys move the selection, `r` restores, and `Delete` opens permanent-delete confirmation. Pressing `n` on either tab is equivalent to running `/new` (returning to a blank welcome screen while keeping existing sessions).
  - When the sidebar is open, `Esc` (`CancelOrDismiss`) closes the sidebar first; pressing it again after the sidebar closes enters the cancel/interrupt path (interrupting a running Session when focus is in the input box). In Trash, `Tab` returns to the Sessions tab, and `Esc` likewise closes the sidebar first. Even during pending approval, if the sidebar is open, `Esc` closes the sidebar first rather than immediately interrupting the run.
- `Composer(ComposerEvent)`: `InsertChar(char)`, `InsertNewline`, `Paste(String)`, `PasteClipboard`, `Attach(Vec<ClipboardItem>)`, `Backspace`, `Delete`, `DeleteWordBack`, `Clear`, `MoveLeft`, `MoveRight`, `MoveUp`, `MoveDown`, `MoveWordLeft`, `MoveWordRight`, `MoveLineStart`, `MoveLineEnd`, `PlaceCursor { byte, first_row }`, `ScrollLines(i16)`, `CompleteShell`, `SendShellEof`, `Submit`, `FocusComposer`
  - Pressing `Ctrl+V` in the normal message input bar reads the system clipboard, trying file list, screenshot, and text in order. Images appear as an atomically deletable `[Image]` token; regular files insert a confirmed `@path`. Terminal Bracketed Paste is always handled as text. Under SSH, `auto` and `osc52` do not read the clipboard.
  - When the input bar is focused, `Ctrl+U` clears the entire draft—including all lines before/after the cursor and off-screen—and dismisses the completion list. Clearing does not send a request, record input history, or interrupt the active task. Pressing it when the input bar is empty is a no-op.
  - When the draft exceeds 100 characters, the footer center displays the shortcut to clear input. Sidebar hints take priority. The hint is hidden if the clear shortcut is disabled or footer space is insufficient.
  - `MoveUp` / `MoveDown` dual role: when the **input box is empty** (or navigating an unedited history entry), they step through input history, and pressing `Down` past the newest entry restores the original draft; when the **input box has content**, they move the cursor only within the draft—moving line-by-line in multi-line drafts (no-op at first/last line), and in a **single-line** draft `Up` jumps to line start and `Down` jumps to line end without ever overwriting text being edited. Editing a recalled history entry exits history navigation and returns up/down to cursor movement.

---

## 5. Layered Keyboard Routing and Conflict Resolution (`keymap`)

### 5.1 Strict Priority Adjudication Chain (`keymap` Router)

When a normalized keyboard or paste event arrives, the router adjudicates top-down with short-circuiting so ambiguity never arises across scopes:

| Priority | Layer / Scope | Activation Condition | Interception & Pass-Through Rules |
|---|---|---|---|
| **1** | `System` (Window / Paste) | Always | Handles `Resize` and `FocusGained/Lost`; `Paste` is forwarded only when text input is allowed (`Composer` or filterable `Overlay`) |
| **2** | `Global` Hard Intercept | Always | When a text selection exists, `Ctrl+C` copies and `Esc` clears it. Without a selection, default `Ctrl+C` interrupts a busy task or quits when idle. |
| **3** | `Overlay` (Modal) | `active_overlay != None` | Command palette, Help, and Detail Preview can be closed with `←` or `Esc`. Detail and Help support `Up`/`k`/`Down`/`j` scrolling. Both pickers support typing to filter and up/down navigation. `Enter` runs a command or closes the main model list. In the model picker, `Space` opens roles and `→` opens thinking effort. `Enter` confirms a submenu choice |
| **4** | `Approval` (Takeover) | `approval.is_active()` | **Single-key lock (with deny-note editing)**: responds to `y` (`AllowOnce`), `n` (`Deny`), `r` (`BeginDenyNote`), `a` (`AllowForSession`, only when `has_scopes` is true), left/right selection + `Enter` confirm, and detail key (`d`). When not in `EditingNote`, non-conflicting `CyclePolicyMode` passes through. In `EditingNote`, accepts deny-note text, `Enter` to submit, and `Esc` to cancel. `Esc` maps directly to `InterruptTask` to abort the entire run |
| **5** | `Global` Panel Hotkeys | Not intercepted by layers 3–4 | Handles `Ctrl+K` (command palette), `Ctrl+B` (Session Sidebar), `Shift+Tab` / `Alt+m` (cycle `PolicyMode`). Global `Esc` (`CancelOrDismiss`) has lower priority than layer 6 completion dismissal and layer 8 focus return, acting as the fallback cancel action; when the sidebar is open, `Esc` closes the sidebar first before acting as fallback cancel/interrupt |
| **6** | `Completion` (Docked) | Completion open and focus not on Sidebar | `Up`/`Down`/`Ctrl+P`/`Ctrl+N` move selection, `Tab`/`Enter` accept, `Esc` dismisses. In `/` command completion, `→` executes the command and `←` dismisses candidates. Printable characters and `Backspace` fall through to `Composer` for live filtering |
| **7** | `QueuePaused` | `queue_paused && composer_empty && focus != Sidebar` | **Active only when input box is empty**: `Enter` → `ResumePaused`, `x` → `ClearPaused`; as soon as the user types a character (`composer_empty == false`), it yields to `Composer` so normal typing and submission are unaffected |
| **8** | `Sidebar` / `Timeline` | `focus != FocusArea::Composer` | Panel navigation and card expand/collapse. `Esc` in the sidebar closes it; `Tab` in Trash returns to the Sessions tab |
| **9** | `Composer` (Default) | Fallback default layer | Welcome centered input and Workspace bottom input share editing, newline, cursor movement, and `Submit`. In the workspace, unbound `PageUp` / `PageDown` scroll the timeline per config while keeping focus and draft intact |

> **Responsibility split for `/` and `!`**: When `/` or `!` is typed in the Welcome or Workspace input box, `input` emits only `ComposerEvent::InsertChar('/')` or `InsertChar('!')`. Whether to open `/` completion or switch to the `run shell: ` prompt is decided by `state/handler` based on cursor and buffer state, keeping `input` completely free of business state.

---

## 6. Terminal Collection and Lifecycle Management (`listener`)

### 6.1 Foreground Input for Inline Commands

When an inline command requires foreground authentication, `InputEngine` hands `stdin` over to the command:

1. **`suspend()`**:
   - Closes `crossterm::EventStream` and stops polling terminal input;
   - Idempotently disables `MouseCapture`, `BracketedPaste`, and any enabled `Kitty Keyboard Enhancement` flags via the `listener` protocol controller;
   - Clears transient timers and drag state in the `mouse` gesture tracker.
2. **`resume()`**:
   - Called after the foreground command exits and `TerminalGuard` has restored Raw Mode;
   - Re-enables terminal input protocols according to current `InputConfig` and recreates `EventStream`.

### 6.2 Protocol Compatibility and Input Normalization

| Capability | Strategy & Fallback |
|---|---|
| **Kitty Keyboard Enhancement** | Default `auto`: probes terminal support (`DISAMBIGUATE_ESCAPE_CODES`) on startup and enables it if supported to distinguish `Shift+Enter` from `Enter`; fails silently if unsupported, relying on built-in fallbacks `Alt+Enter` / `Ctrl+j` for newlines |
| **Key Event Kind Filtering** | Drops `KeyEventKind::Release`; passes `Press` and `Repeat` into routing to avoid double-typing on terminals that report key releases |
| **Modifier Normalization** | Normalizes `BackTab + SHIFT` / `BackTab + NONE` across terminals to `Shift+Tab`; relaxes implicit `SHIFT` modifier matching caused by keyboard layouts for punctuation like `?`, `!`, `/` |
| **Bracketed Paste** | Enables `EnableBracketedPaste` by default; normalizes `\r\n` / `\r` to `\n` and strips dangerous control characters other than `\n` and `\t`, preventing pasted multi-line text from firing multiple messages |
| **Key-by-Key Paste Compatibility** | Some terminals split pastes into individual keystrokes. The input box waits 8 ms to detect continuous input, allowing 20 ms intervals within a burst. Recognized text is inserted as a single block, preserving leading/trailing newlines and blank lines. A standalone `Enter` still follows its normal binding. Without paste markers, a single `Enter` cannot be reliably distinguished from manual submission. |
| **Hot-Reload Sync** | When `/reload` changes `mouse_enabled`, `ListenerController::apply_config` executes `EnableMouseCapture` or `DisableMouseCapture` in real time without restarting the TUI |

---

## 7. Mouse Hit-Testing and Gestures (`mouse`)

To strictly uphold the invariant that **`ui` reads `&AppStore` and never mutates `Store`**, mouse coordinate hit-testing uses a **main-loop-passed read-only geometry snapshot (`HitMap`)**:

1. **Geometry generation & passing**: Each frame's `HitMap` contains widget regions and a `TextMap`. The `TextMap` maps terminal columns on visible lines to byte ranges in the logical text, sharing text with the layout cache. The main loop passes the previous frame's snapshot into `InputContext`.
2. **In-place wheel scrolling**: Wheel events generate `ScrollLines(delta)` directly for the `HitTarget` under the cursor (step size configured by `wheel_scroll_lines`, default `3` lines) without requiring a click to switch focus first.
   - On the welcome screen or conversation view, scrolling while hovering over the input bar scrolls a long draft by wrapped display lines. Scrolling preserves the cursor and selection and does not scroll the conversation history at boundaries. Editing, pasting, or moving the cursor resumes cursor-following.
3. **Click and double-click**:
   - On the welcome screen or conversation view, clicking the input bar positions the cursor. Clicking whitespace to the left or right of text moves to the start or end of that display line; clicking an empty line positions on that line. Clicking the left or right half of a double-width character positions before or after it. Clicking after scrolling preserves the current scroll view, and drag-selecting preserves the previous edit cursor position.
   - `ClickTracker` records the last left-button press timestamp and coordinates, recognizing a double-click within `double_click_ms` (default `350ms`) and coordinate tolerance;
   - Clicking `ModalBackdrop` triggers `OverlayEvent::Close`; clicking a tool summary or Shell Card triggers `TimelineEvent::ToggleCard` (expand/collapse); clicking a `Sidebar` session row triggers `SidebarEvent::SelectById`; clicking `Composer` restores input focus; clicking the approval bar or paused queue buttons triggers the corresponding `ApprovalEvent`/`QueueEvent`.
4. **Selection and copy**: Dragging with the left mouse button in the reading area or input box highlights text and copies automatically on release by default. Dragging to the top or bottom edge of the reading area scrolls to select across screens. Dragging over card text does not expand or collapse the card. Double-clicking body text selects a word; triple-clicking selects a logical line. Clicking "Copy" on the right of a code block header copies the entire code block, including off-screen lines.
5. **Selection scope**: Copying preserves code indentation, tabs, and real newlines, omitting soft wraps, code borders, continuation markers, and role labels. Input box and reading area selections are independent. Passwords, shell stdin, approval bars, and modal overlays do not participate in drag selection.
6. **Clipboard**: `auto` prefers writing to the system clipboard locally and falls back to OSC 52 over SSH or when local writes fail. Can be set explicitly to `system` or `osc52`. The terminal and tmux must allow OSC 52; there is no confirmation of whether the terminal accepted the sequence. Users can also use native `Shift + drag` or `/mouse off` to temporarily disable mouse capture.

---

## 8. `tui.toml` `[input]` Section and Compile-Time Validation

### 8.1 Configuration Structure (Partitioned by Scope)

```toml
[input]
mouse_enabled = true
copy_on_select = true              # When false, use Ctrl+C to copy selection
clipboard_backend = "auto"         # "auto" | "system" | "osc52"
double_click_ms = 350
wheel_scroll_lines = 3
kitty_keyboard_protocol = "auto"   # "auto" | "enable" | "disable"
path_link_modifier = "ctrl"        # Modifier key for clicking to open file paths

[input.keymap.global]
interrupt_or_quit = ["ctrl+c"]
cancel_or_dismiss = ["esc"]
toggle_sidebar = ["ctrl+b"]
open_command_palette = ["ctrl+k"]
cycle_policy_mode = ["shift+tab", "alt+m"]

[input.keymap.composer]
paste = ["ctrl+v"]
clear = ["ctrl+u"]
submit = ["enter"]
newline = ["shift+enter", "alt+enter", "ctrl+j"]
delete_word_back = ["ctrl+w", "alt+backspace"]
move_word_left = ["ctrl+left", "alt+b"]
move_word_right = ["ctrl+right", "alt+f"]
move_line_start = ["home", "ctrl+a"]
move_line_end = ["end", "ctrl+e"]

[input.keymap.completion]
select_prev = ["up", "ctrl+p"]
select_next = ["down", "ctrl+n"]
accept = ["tab", "enter"]
dismiss = ["esc"]

[input.keymap.approval]
allow_once = ["y"]
deny = ["n"]
deny_with_note = ["r"]
allow_for_session = ["a"]
inspect_detail = ["d"]
select_prev = ["left"]
select_next = ["right"]
confirm = ["enter"]

[input.keymap.queue_paused]
resume = ["enter"]
clear = ["x"]

[input.keymap.overlay]
close = ["esc"]
select_prev = ["up", "ctrl+p"]
select_next = ["down", "ctrl+n"]
scroll_up = ["up", "k"]
scroll_down = ["down", "j"]
page_up = ["pageup", "ctrl+u"]
page_down = ["pagedown", "ctrl+d"]
confirm = ["enter"]

[input.keymap.sidebar]
select_prev = ["up", "k"]          # Move cursor to preview previous session (focus stays in Sidebar)
select_next = ["down", "j"]        # Move cursor to preview next session (focus stays in Sidebar)
open_session = ["enter", "right"]  # Confirm previewed session, collapse sidebar, return focus to Composer
close = ["left", "esc"]            # Collapse sidebar and return focus to Composer
focus_composer = ["tab"]           # Keep sidebar open, return focus to Composer
toggle_tab = ["t"]
delete_selected = ["delete"]
restore_selected = ["r"]
empty_trash = ["shift+delete"]     # Open empty-trash confirmation in Trash tab
new_session = ["n"]                # Equivalent to running `/new`: return to blank welcome screen

[input.keymap.timeline]
scroll_up = ["up", "k"]
scroll_down = ["down", "j"]
page_up = ["pageup", "ctrl+u"]
page_down = ["pagedown", "ctrl+d"]
toggle_or_inspect = ["enter", "space"]
focus_composer = ["esc", "tab"]
```

### 8.2 Compile-Time Validation Rules

On startup and `/reload`, the `keymap` compiler compiles configuration into `CompiledKeymap`:

1. **Safety prohibition**: `[input.keymap.global]` is forbidden from binding unmodified printable single characters (e.g., `"a"`, `"/"`, `"-"`). Any match is rejected, the default global table is preserved, and a diagnostic warning is emitted to prevent locking out normal typing.
2. **Syntax error tolerance**: A single invalid key string (e.g., typo `"ctlr+k"`) does not block startup or hot reload; that entry is skipped, the action's default binding is retained, and a warning is surfaced via status bar Toast.
3. **Intra-scope conflict override**: If two actions in the same scope bind the same `KeyChord`, the later one overrides the earlier one and emits a structured conflict warning (naming the overridden action and chord).

---

## 9. Engineering Invariants and Test Matrix

### 9.1 Module Invariants

1. **Non-blocking main loop**: `listener` async tasks must never block synchronously; `InputTranslator::translate` is pure in-memory computation returning in microseconds.
2. **Exclusive `stdin` mutual exclusion**: Before entering an external native shell, always wait for `listener` to release `EventStream`; never recreate `EventStream` before resuming.
3. **Zero cross-scope leakage**: While locked in `Approval` or `Overlay` modal state, except for explicitly allowed global emergency keys (`Ctrl+C`), no text or editing keys may leak into `Composer`.

### 9.2 Offline Unit Test Focus

- **Protocol & normalization**: Verify `KeyEventKind::Release` dropping, `BackTab` normalization, and `Paste` `\r\n` and control-character stripping.
- **Routing priority stack**: Verify the `Overlay` > `Approval` > `Completion` > `QueuePaused(composer_empty)` > `Composer` chain; specifically cover `Ctrl+C` dual-state behavior in `busy` vs. `Idle` (including with overlays open), `QueuePaused` yielding when input is non-empty, and `Approval` locking out input switching.
- **Config compiler**: Verify valid chord parsing, coexisting fallback keys, `global` single-character rejection, invalid string fallback, and intra-scope conflict warnings.
- **Mouse hit-testing & gestures**: Construct synthetic `HitMap`s to verify in-place wheel dispatch, backdrop-click close, double-click inside/outside threshold, and state reset after `suspend`.
