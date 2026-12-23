**English** | [中文](ui.zh.md)

# Vela TUI Render Module (`ui`) Detailed Design

> **Status**: Finalized (implementation baseline for the `vela-tui` `ui` subsystem)  
> **Scope**: `vela-tui` read-only render pipeline, layout composition, widget rendering, and theme animations  
> **Related Baselines**: [TUI Architecture](./architecture.md), [Initial Welcome Screen Design](./welcome_screen.md), [Main Workspace UI Design & Interaction Spec](./interaction.md), [Input Module Design](./input.md), [State Hub Design](./state.md), [Development & Coding Standards](../../doc/coding_standards.md)

---

## 1. Module Role and Core Principles

In `vela-tui`'s **`input` → `state` → `ui(&AppStore)`** unidirectional data flow, `ui` is a pure read-only consumer and the terminal drawing endpoint, strictly adhering to these principles:

1. **Strictly read-only `&AppStore`**: `ui` never holds `&mut AppStore` and never triggers file/network I/O, subprocesses, or `vela-core` calls.
2. **Complete separation of visual transients from business state**: Starfield particles and phases, divider breathing waveforms, cursor blink cycles, `tachyonfx` transition/dimming state, and Markdown wrapping / syntax-highlighting caches all belong inside `ui`'s `VisualRuntime` and `RenderCache`, never written back to `AppStore`.
3. **Side-effect-free geometry return (`HitMap`)**: After drawing each frame, `ui` returns a lightweight read-only geometry snapshot `HitMap` for the `app` main loop to stash and pass to `input` on the next frame for mouse hit-testing, keeping the architecture unidirectional and acyclic.
4. **On-demand power-saving rendering**: When idle and no animations are active, `terminal.draw` is skipped directly, avoiding wasted CPU and remote terminal bandwidth at 60Hz.

---

## 2. Internal Architecture and Submodule Breakdown

Internally, `ui` forms a four-layer read-only pipeline: **Tick & Dirty Check → Spatial Layout & `HitMap` Collection → Widget Rendering & Incremental Cache → Theme & Single-Focus Animation Composition**:

```mermaid
flowchart TB
    Store(["&AppStore (Read-Only Ref)"]) --> Gate
    Tick(["Ticker (Default 60Hz)"]) --> Gate

    subgraph UI["ui Module Internal Architecture"]
        direction TB
        Gate["1. render_loop (Scheduling & Power-Saving Gate)<br/>Compare Store.revision · Check animation/cursor phase/Toast expiry · Suspend control"]
        Visual[("VisualRuntime & RenderCache<br/>Starfield particles · Breathing phase · tachyonfx · Markdown/highlight cache")]
        Layout["2. layout (Spatial Layout & Overlay Composition)<br/>Welcome / Workspace · Sidebar push-split · Docked completion · Centered overlays & HitMap"]
        Widgets["3. widgets (Stateless View Components & Markdown Adapter)<br/>Starfield · Timeline · Divider · Composer · ApprovalBar · Overlays · Toast"]
        Theme["4. theme (Semantic Palette & Single-Focus Animation Law)<br/>Color/Style tokens · Color-depth fallback · Single-focus breathing arbitration"]

        Gate -->|"Trigger draw"| Layout
        Visual <-->|"Step / reuse cache"| Layout
        Layout --> Widgets
        Theme -.->|"Provide semantic styles & animation intensity"| Widgets
    end

    UI -->|"Frame draw"| Screen(["ratatui::Terminal"])
    Layout -->|"Return read-only HitMap"| App(["app Main Loop"])
```

### 2.1 Submodule Responsibilities and Boundaries

| Submodule | Core Responsibilities | Constraints & Boundaries |
|---|---|---|
| **`render_loop`** | • **Tick & on-demand wakeup**: Driven by `[ui].fps` (default 60Hz); checks `Store.revision`, active animations, cursor blink phase, and `Toast.expires_at` to decide whether to redraw;<br/>• **Lifecycle interface**: Provides `pause()` / `resume_force_redraw()` (pauses drawing and forces full redraws);<br/>• **Pure offline render entry**: Exposes `render_frame(frame, &store, &mut visual_rt, now) -> HitMap` for direct `TestBackend` calls | Holds mutable state only for `VisualRuntime` and `RenderCache`; never mutates `AppStore` |
| **`layout`** | Orchestrates `Welcome` and `Workspace` scenes, allocating space for `Sidebar`, reading-column divider, and input area. Mounts instant completion, Queue Pill, centered modal overlays, and top-left `Toast` on demand, recording interactive regions, cards, and session rows as `Rect`s in `HitMap` | Geometric calculation and clipping only |
| **`widgets`** | Encapsulates all stateless components and typography renderers:<br/>• `StarfieldWidget`, `TimelineWidget` (with lightweight `pulldown-cmark` adapter), `DividerWidget`, `ComposerWidget`, `ApprovalBarWidget`, `SidebarWidget`, `OverlayWidgets`, `PopupWidgets`, `StatusBar & Toast` | Consumes state slices and `ThemePalette` read-only; reuses archived lines via `RenderCache`; performs zero I/O |
| **`theme`** | • **Semantic token system**: Defines foreground, muted text, dividers, `●` dots, 8 divider state colors, and Shell semantic colors;<br/>• **Terminal color-depth adaptation**: Built-in single dark palette (pure black canvas) with automatic 256-color fallback; no theme switching;<br/>• **Single-focus animation & effects**: Arbitrates cursor/divider breathing mutual exclusion and wraps `tachyonfx` fade transitions and Dim Scrim | Contains no widget layout logic |

---

## 3. Core Rendering Mechanisms

### 3.1 `render_loop` Power-Saving Scheduling and Time Injection

`render_loop` explicitly injects the current timestamp `now: Instant` into the render entry point, balancing smooth 60Hz animation, zero-power idle, and test determinism. It calls `terminal.draw` only when any of the following holds:

1. **`store.revision != last_rendered_revision`**: `AppStore` had a substantive state update;
2. **Continuous animation active**:
   - `SceneState::Welcome` (with starfield and animations enabled) or `SceneState::Transitioning` (250–350ms fade transition);
   - Active task phase (`AgentRunning` / `InlineShellRunning` / `WaitingApproval` divider breathing continuously, or `Error` / `RunCancelled` transition pulse still active);
3. **Idle cursor step**: In `Idle`, steps every `100ms` (`WORKSPACE_CURSOR_STEP_MS`) to drive soft cursor breathing, sleeping between steps;
4. **`Toast` expiration reached**: When a `toast` exists and crosses `expires_at` for the first time, triggers one frame redraw to clear it.

### 3.2 Markdown Renderer and `RenderCache` Incremental Caching

1. **Parsing & adaptation**: Uses **`pulldown-cmark` + a custom lightweight `ratatui` adapter + `unicode-width` exact wrapping**:
   - **Borderless typography & pure black canvas**: Headings, lists, blockquotes (`▌`/`│`), and code blocks (minimal left guide line `│`) use only foreground colors and semantic character hierarchy on a unified `palette.bg` canvas (RGB `0, 0, 0`, auto-quantized in 256-color terminals);
   - **88-column CJK-accurate wrapping & centered reading column**: Splits mixed CJK/Latin text by actual terminal column width via `unicode-width` (default max `88` columns, default `center`-aligned; width and `left`/`center` alignment configurable in `tui.toml`), preventing wide-character overflow at line ends and aligning the left spine with the `86`-column centered input area below;
   - **Smooth preview for unclosed streaming code blocks**: While the model is streaming an unclosed ```` ``` ```` fence, the trailing unclosed block is previewed with code guide lines and finalized with syntax highlighting once closed, eliminating format flicker during streaming;
   - **Code syntax highlighting (lazy `syntect`)**: Code blocks and diff preview overlays connect to `syntect` via a dedicated highlighting adapter (extracting foreground tokens only, keeping background transparent, with 256-color mapping). `syntect` syntax sets are lazily initialized on a background thread / `OnceLock` so the welcome screen opens instantaneously.
2. **Incremental line cache (`RenderCache`)**:
   - **Archived item cache**: Caches laid-out `Vec<Line<'static>>` keyed by `(TimelineItemId, render_width)`; rebuilds locally on `Resize` width changes or card expand/collapse;
   - **Viewport clipping**: The main timeline writes only lines within the visible viewport to the terminal buffer, keeping single-frame time `< 1ms` even in 10,000-line sessions.

### 3.3 Spatial Layout Details and Boundary Rules

1. **Row 0 Top Line & Top-Left `Toast` Coexistence**:
   - Normal (`Sidebar` hidden): Row 0 renders low-contrast `Vela (v0.0.1)` on the right, while the top-left hosts brief `Toast`s;
   - `Sidebar` open: Row 0 of the left sidebar displays clickable Sessions and Trash tabs; any `Toast` triggered then is temporarily placed at the **top-left of Row 0 in the main content area** (immediately right of the vertical separator `│`), never obscuring the sidebar title, and disappears after 2.5s.
2. **Main Timeline Scrolling & Viewport Locking**:
   - Scrolling up disables bottom-pinning (`pinned_to_bottom = false`) and locks the viewport at the current reading position **without rendering any extra "Jump to bottom" badge or floating button**, keeping the canvas clean. Bottom-pinning resumes automatically when scrolling back to the bottom or submitting a new command.
3. **Adaptive Input Height & Overflow Scrolling**:
   - The welcome screen's centered input maintains a `min(68, cols * 75%)` safety column and reversible single-line centered ↔ multi-line left-aligned switching ([welcome_screen.md §3.2](./welcome_screen.md#L94-L103)); the workspace preserves a safety-masked starfield afterglow in empty sessions and outside the reading column;
   - The main workspace input bar starts at 1 line and grows with newlines up to **`min(10 lines, viewport_height × 30%)`**, scrolling internally to follow the cursor beyond that cap so large code pastes never crush the main timeline; docked completion supports `/` commands, `$` skills, `@` files, and `!` Shell Tab completion;
   - During `WaitingApproval`, the input bar switches in place to a minimal single-key confirmation bar (`[y] Allow` · `[n] Deny` · `[r] Reason` · `[a] Allow for session` · `[d] Details`).
   - See [interaction.md](./interaction.md) for detailed spatial layout and card interaction rules.
4. **Single-Focus Animation Arbitration (`theme`)**:
   - `Idle`: Divider is completely static; input cursor breathes/blinks softly;
   - `Thinking` / `Streaming` / `ToolExecuting` / `InlineShellRunning` / `WaitingApproval`: Divider activates center-symmetric shrink/stretch breathing (or pulse) in its state color, while the **input cursor is forced static** (moves with queued typing without blinking).

### 3.4 Terminal Color-Depth Fallback

- Uses a single built-in dark palette (pure black canvas, cool gray-white foreground, indigo/amber accents), with **no theme switching and no theme configuration options**.
- **Automatic color-depth adaptation**: Probes truecolor support at runtime (`COLORTERM=truecolor`/`24bit`); in non-truecolor environments (e.g., some SSH sessions or older multiplexers), RGB tokens are automatically quantized to the 256-color palette, preserving grayscale depth and readable, non-glaring starfield dots.

---

## 4. Offline Deterministic Snapshot Testing

Built on `render_frame(frame, &store, &mut visual_rt, now) -> HitMap` and `ratatui::backend::TestBackend`, all visual and layout logic is tested without a real terminal:

1. **Welcome screen baseline snapshots**: Inject a fixed random seed and `now` to verify starfield characters (`·`, `∙`, and Braille dust), four viewport density tiers, reversible single-line centered ↔ 68-column left-aligned switching, central safety-zone dimming, and bottom-right model/unconfigured prompts.
2. **Workspace states**: Construct `AppStore` in `Idle` / `Thinking` / `Streaming` / `WaitingApproval` / `Error` states to verify mutual exclusion between divider and cursor animations, early termination of the sidebar vertical rule, alignment of sidebar hints with the first input row, `Toast` top-left offset in the main area when the sidebar is open, and the `min(10, 30%)` input height cap.
3. **Markdown & `HitMap` consistency tests**: Verify CJK 88-column wrapping in the `pulldown-cmark` adapter, borderless code blocks, jitter-free unclosed streaming code blocks, and exact coordinate alignment between `HitMap` regions and `TestBackend` output.
