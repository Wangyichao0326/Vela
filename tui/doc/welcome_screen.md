**English** | [中文](welcome_screen.zh.md)

# Vela TUI Initial Welcome Screen Design Specification

> **Scope**: `vela-tui` initial startup or creating a new session via `/new`  
> **Related Baselines**: [Vela Manifesto](../../doc/manifesto.md), [TUI Architecture](./architecture.md), [Inline Shell Design](./inline_shell.md)

---

## 1. Design Philosophy and Visual Composition

The initial welcome screen is Vela's first visual impression: **extreme restraint, zero chrome, and polish achieved through light, shadow, and pixel scale**.

The entire welcome screen contains strictly **3 visual elements**—no logo, title wall, menu bar, or shortcut cheat sheet:

```text
   ·        ∙               ·               ·
                 ∙                   ·               ∙
       ·                  ∙                    ·
                                 │  ← ② Centered blinking cursor (single-line centered / long left-aligned)
            ∙
   ·                 ·       ·                      ·
                                                       ∙
 ~/code/Vela (main)            workspace auto · anthropic · claude-sonnet-4 · high  ← ③ Footer badges
```

| Element | Region | Role | Constraints |
|---|---|---|---|
| **① Drifting Starfield** | Full-screen background | Composed of `·`, `∙`, and Braille dust, slowly drifting and twinkling | Automatically forms a dim vignette / safety zone around the central input area; never interferes with reading or typing |
| **② Central Input & Cursor** | Visual center of screen | Handles initial input, dynamic single-line centering vs. long-text left alignment, and in-place `/`, `$`, `@`, and `!` triggers | Zero input shows only the blinking cursor with no input box borders |
| **③ Footer Badges** | Bottommost viewport row | Bottom-left shows workspace path and Git branch; bottom-right shows `policy_mode · provider · model · thinking_effort` (prompts `Type /provider to add a provider` when unconfigured, or `Type /model to select a model` when models exist but none is selected) | Low-contrast small text only; no boxes, never steals focus |

---

## 2. Element 1: Dot Starfield on a Pure Black Canvas

### 2.1 Star Tiers and Character Rendering

The starfield is drawn on a pure black background to avoid the harshness of block characters. Fixed background stars use `∙`, while the drifting river uses `·` and Braille dust; star brightness is tiered, with a few dim Braille dots forming subtle halos. The largest stars remain fixed in position to avoid distracting drift.

### 2.2 Density, Brightness, and Motion

Star counts scale with viewport dimensions. Fixed background stars use dim `·`, and fixed bright stars use `∙` across multiple brightness tiers. The drifting river consists of `·` and Braille dust, with a few brighter stars carrying dim halos. Largest stars stay fixed while dust drifts slowly along a curved stellar band.

### 2.3 Central Safety Zone and Pure Black Canvas

The welcome starfield is rendered on an RGB `0, 0, 0` canvas. A smoothly attenuated safety-zone mask surrounds the central input area to protect text and cursor contrast. On very narrow viewports, the safety-zone radius shrinks with the input area width to avoid boundary calculation anomalies.

---

## 3. Element 2: Centered Blinking Cursor and Dynamic Input Interaction

### 3.1 Visual Placement and Cursor Form

* **Anchor position**: Strictly centered horizontally; positioned vertically at **roughly `45%` of viewport height** (slightly above geometric center for comfortable sustained viewing).
* **Zero-input resting state**: No borders, background bars, or placeholder text—only a softly blinking/breathing cursor.

### 3.2 Dynamic Single-Line Centering → Left-Aligned When Long

To balance initial symmetry with stability during long-text or multi-line editing, the input area uses **bimodal alignment**:

1. **Single-line short text**:
   - While input is single-line and its rendered width `≤ safety_column_limit` (e.g., `min(68 cols, viewport_width × 75%)`), the entire line **remains horizontally centered in real time as you type** (with the cursor adjusting symmetrically on both sides).
2. **Long / multi-line switch**:
   - Once input width exceeds the safety-column limit and wraps, or the user inserts a newline (`Shift+Enter` / `Alt+Enter` / `Ctrl+J`), the input area smoothly switches to **left-aligned layout inside a centered fixed-width safety column (max `68` cols)**, stopping horizontal cursor drift so multi-line editing and large pastes stay visually steady.
3. **Reversible fallback**:
   - If the user backspaces so the content once again fits "single-line and width `≤ safety_column_limit`", it automatically switches back to full-line centering.

### 3.3 Activating `/` and Inline `!` Commands in Place on the Welcome Screen

Users can access core capabilities without leaving the welcome screen:

* **Slash commands (e.g., `/model`)**:
  - Typing `/` on the welcome screen opens a minimal command/model picker overlay directly below (or above, depending on remaining space) the central input line;
  - While the overlay is open, `tachyonfx` applies a subtle Dim Scrim over the background starfield to establish clear spatial depth;
  - Confirming a choice in a `/model` submenu returns to the list and **refreshes the bottom-right badge in place**. Press `Enter` or `Esc` in the list to close the overlay.
* **Inline `!` commands**:
  - Per [inline_shell.md](./inline_shell.md), typing `!` on the welcome screen smoothly lights up a subtle terminal semantic indicator to the left of the cursor (e.g., an amber `!` marker), signaling direct local shell execution with zero token cost;
  - Submitting `!cmd` with `Enter` triggers the same transition into the main workspace timeline as a first prompt, rendering the corresponding Shell Card.

---

## 4. Element 3: Minimal Footer Badges

Located on the left and right edges of the bottommost viewport row in low-saturation `Dim` text, never using borders or pill backgrounds:

1. **When a usable model is configured**:
   - Bottom-left displays the current workspace path and Git branch; bottom-right joins the active policy mode, `provider_name`, `model_id`, and `ThinkingEffort` with middle dots `·` (field semantics aligned with [protocol.md](../../core/doc/foundation/protocol.md) and [config.md](../../core/doc/modules/config.md)):
     - Model supports and enables thinking effort: `workspace auto · anthropic · claude-sonnet-4 · high`
     - Model does not support thinking or effort is unset—third segment uses **`—`** as placeholder: `workspace auto · openai · gpt-4o · —`
2. **When no model is configured or selected**:
   - If no usable models exist: **`Type /provider to add a provider`**; if models exist but none is selected: **`Type /model to select a model`**, with the command name in ice-blue accent.

---

## 5. Transition Animation: From Starfield to Clean Main Canvas

When the user presses `Enter` on the welcome screen to send the **first Prompt** or **first `!cmd`**, the welcome screen completes its role and runs a one-shot transition:

1. **Starfield fade-out and afterglow**: Transitions into the main workspace via `tachyonfx` in roughly **`250ms ~ 350ms`**; the workspace retains a safety-masked starfield afterglow in empty sessions and outside the reading column without affecting the clarity of central prose or code diffs.
2. **Workspace reveal**: The top status/divider bar, first timeline message (or Shell Card), and bottom workspace input bar emerge naturally as the fade settles (see [interaction.md](./interaction.md) for layout details).
3. **Returning to the welcome screen**: Running `/new` switches back from the workspace to the starfield welcome screen while keeping existing sessions.

---

## 6. Architectural Placement and Engineering Boundaries (Aligned with `architecture.md`)

This welcome screen strictly follows the **`input` → `state` → `ui(&AppStore)`** unidirectional data flow and invariants defined in [architecture.md](./architecture.md):

1. **State & read-only boundaries**:
   - Welcome screen active state (e.g., `Scene::Welcome`), starfield toggle, active model summary (`provider` / `model_id` / `thinking_effort`), and transition-active flag are held by `state::store`;
   - Starfield particle arrays and physics stepping exist purely as visual render state or deterministic time functions (never polluting business `Store`, and rendering never performs kernel or disk I/O).
2. **Tick control & power saving**:
   - `ui::render_loop` drives continuous refresh-rate draws (e.g., 60Hz) only while in the `Welcome` scene or during an active transition;
   - Once the fade completes into the main workspace with no active streaming/animations, idle redraw-skipping resumes immediately to avoid wasting CPU.
3. **Configurability (`tui.toml` `[ui]`)**:
   - Exposes visual preference toggles (`animations`, `starfield`). When animations are disabled or in minimal terminals without truecolor support, the welcome screen gracefully degrades to static faint stars or a plain blank background + centered cursor + bottom-right badge, leaving core input unaffected.
4. **Testability**:
   - `ui` paired with `ratatui::TestBackend` enables deterministic snapshot assertions for the welcome screen layout under a fixed random seed and timestamp (single-line centering, long-text left-aligned switching, safety-zone masking, and configured vs. unconfigured bottom-right badges).
