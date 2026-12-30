**English** | [中文](commands.zh.md)

# Vela TUI Slash Commands and Command Palette (`commands`)

> **Scope**: `vela-tui` built-in slash command list, trigger and path-safety rules, busy-state permission matrix, and `CommandRegistry` design  
> **Related Baselines**: [TUI Architecture](./architecture.md), [Input Module Design](./input.md), [State Hub Design](./state.md), [UI Render Module Design](./ui.md), [Main Workspace UI Design](./interaction.md), [Initial Welcome Screen Design](./welcome_screen.md)

---

## 1. Design Goals and Unified Registry (`CommandRegistry`)

To prevent text or behavior drift between `/` completion, `/` command execution, and the `Ctrl+K` global command palette, all three are driven by a single metadata center, **`CommandRegistry`**:

1. **Single source of truth (`CommandSpec`)**: Each built-in command declares its metadata once:
   - `id` (strongly typed command identifier `CommandId`)
   - `name` (primary command name, e.g., `model`) and `aliases` (e.g., `m`)
   - `description_key` pointing to `tui/locales/<lang>/commands.ftl`. Slash completion, the command palette, and `/help` share this description.
   - `args_hint` (determines whether a trailing space is kept after the command name upon selection)
   - `shortcut_hint` (optional equivalent shortcut display, e.g., `Shift+Tab`, `Ctrl+C`)
   - `availability` (execution policy under `Welcome` / `Idle` / `Busy` / `WaitingApproval`)
2. **Responsibility boundaries with `input` / `state` / `ui`**:
   - `input` does not parse command names; it simply forwards `/` and characters into `Composer`, or translates `Ctrl+K` into `GlobalEvent::OpenCommandPalette`;
   - `state` owns `CommandRegistry` and handles live `/` prefix matching, docked completion list generation, argument parsing, and execution dispatch;
   - `ui` only renders `Store.composer.completion` and the `CommandPalette` overlay list read-only.

---

## 2. Built-in Command List

The following **12 core control commands** (`CommandSource::Builtin`) are built in:

| Command | Aliases | Arguments & Interaction | Behavior |
|---|---|---|---|
| `/model` | `/m` | No args: open model picker and management menu<br/>With args: fuzzy unique match by name/ID to switch directly | Select a model (saved as the user's global default and persisted across restarts), manage providers and models, test connectivity, and adjust thinking effort; refreshes the bottom-right badge in place on the welcome screen |
| `/provider` | — | No args | Opens the provider management page directly to add providers, add models, test connectivity, or remove providers |
| `/session` | `/s` | No args: open left session list. With args: search by name or ID | Browse and switch sessions in the current workspace. Running sessions continue executing in the background |
| `/new` | `/n` | Optional title `[title]` | Returns to the welcome screen while keeping existing sessions. Saves the new session and its title once the first chat message is written. Sessions that only ran `!cmd` stay in memory. When the sidebar is focused, pressing `n` also runs `/new` with no arguments. |
| `/policy` | — | No args: open policy mode picker. With args: directly set `interactive`, `workspace auto`, or `full auto` (supports aliases like `workspace`/`workspace_auto`/`workspace-auto`, `full`/`full_auto`/`full-auto`) | In the picker, use `↑` / `↓` to move, `→` or `Enter` to confirm, and `←` or `Esc` to go back. `Shift+Tab` and `Alt+m` cycle modes directly. The chosen mode is saved to `core.policy_mode` in user-level `core.toml`, updates the running session, and persists across restarts. Default mode is `workspace auto`. |
| `/skills` | `/skill` | No args or `[search\|info\|enable\|disable\|trust\|untrust\|reload\|doctor]` | Opens the skill extensions management page, or uses subcommands to search, inspect details, enable/disable skills, trust current project skills, reload the index, and view diagnostics |
| `/mcp` | — | No args or `[tools\|resources\|prompts\|prompt\|doctor\|start\|stop\|retry\|reload]` | Opens the MCP server management page, or browses tools/resources/prompts, inspects connection diagnostics, and starts/stops/retries/reloads servers |
| `/reload` | — | No args | Hot-reloads kernel config (and its companion files) alongside local `tui.toml` in parallel, dynamically syncing `fps`, `mouse_enabled`, and `CompiledKeymap` |
| `/language` | `/lang`, `/i18n` | No args: toggle English/Chinese; or specify `zh`, `en`, or `config` | Updates the UI language immediately. Command selection applies to the current process; `config` restores the language from the config file. |
| `/mouse` | — | No args: toggle<br/>With args: `on`/`off` (and `true`/`false`/`enable`/`disable`) | Toggles terminal mouse capture at runtime (handy for temporary native mouse text selection) |
| `/help` | `/?` | No args | Opens a read-only quick-reference overlay showing all `/` commands and currently active keybindings |
| `/quit` | `/exit`, `/q` | No args | Triggers the graceful shutdown loop (reclaim subprocesses → restore terminal → two-phase `VelaCore::shutdown()`) |

`/provider` and "Manage Providers" inside `/model` open the same management page. You can add providers from built-in, remote, user presets, or custom configs, and batch-add preset models or custom models for a provider. Provider presets requiring authentication jump directly to the API Key input field and save the key as `api_key` in user-level `providers.toml`. You can switch authentication mode to environment variable or no auth.

The top of the management page lists configured providers, indicating which provider owns the current model and the model count for each. Typing a name filters configured providers. Even when there are no matches, "Add Provider" remains selectable.

After clearing search, "Preset Catalog" shows the count of available providers and models. Selecting "Update Provider and Model Presets" immediately checks `models.dev` and deployer-configured signed sources. `/reload` re-reads local configs. Automatic checks are configured under `[models]` in `core.toml`. Custom candidate templates are written under `[[models.presets]]` in `presets.toml`; see [Model Configuration and Capability Inheritance](../../core/doc/modules/config.md#model-configuration-and-capability-inheritance).

Refreshing only writes to the cache. Already enabled models automatically inherit updates, while explicit user overrides remain intact. Newly added models must be checked in the management page to be enabled. If a "Deprecated" badge appears, use `/model` to choose a replacement.

The picker groups models by provider. Type a model name, ID, or provider name to filter, then browse with `↑` and `↓`. The header shows the current 🧠 Manager (main model) and ✋ Worker. Moving the cursor leaves both roles unchanged.

- Press `Space` to open the role menu, including while filtering. The first option sets the Manager. The second assigns or removes the Worker.
- Press `→` to adjust thinking effort where supported. The Manager chooses the effort for a model used only as a Worker.
- In either submenu, press `Enter` or `→` to apply the change immediately and return to the same search results. Press `Esc` or `←` to cancel. Changing effort keeps the current Manager.
- In the main list, `Enter`, `Esc`, and `←` simply close the picker. Press `Tab` to manage providers. If no models are configured, `→` also opens provider management.

In management menus, `→` or `Enter` confirms, and `←` or `Esc` goes back. When editing fields, `←` and `→` move the cursor. In the model preset list, press `Space` to toggle selection. Testing connectivity sends a brief model request and may incur API charges. When removing a provider, you can choose a replacement model; existing user profile references are migrated after validation. The current model, auto-generated profiles, and per-model thinking effort are saved in `state.toml`. Built-in provider and model lists are maintained in `core/crates/vela-config/presets/models.toml`; presets using unimplemented adapters or protocol features are disabled in the menu.

---

## 3. Triggering, Parsing, and Path-Safety Rules

### 3.1 Completion Activation and Dismissal

- When `Composer` is single-line and its first character is `/`, `CompletionState` opens, displaying a docked completion list above the reading-column divider—except for multi-segment paths brought in by an external `Paste`.
- **Filtering and acceptance**:
  - As the user continues typing (e.g., `/mo`), candidates are filtered in real time by `name` / `aliases` prefix (plus substring fallback);
  - Press `→`, `Enter`, or `Tab` to execute the highlighted command, or click a candidate;
  - When arguments are needed, type the full command and arguments and press `Enter`, e.g., `/session project-name`;
  - Press `←` or `Esc` to dismiss the completion list while keeping the input text; backspacing over `/` also closes it.

### 3.2 Path Safety and Unknown Command Handling

To prevent Unix absolute paths starting with `/` (e.g., `/etc/hosts`, `/usr/local/bin/vela`) from being mistakenly intercepted when sent to the model:

1. **Path patterns pass through to the LLM**:
   - Text pasted in bulk via `ComposerEvent::Paste` **does not** activate slash command mode even if it starts with `/`; it is treated as plain text ready to send;
   - Input containing newlines (multi-line) exits command recognition and is treated as a normal prompt;
   - Single-line manual input where a **second `/`** appears within the first word (e.g., `/etc/hosts`, `/var/log/syslog`, and the first segment does not exactly match a known command followed by arguments) is treated as a filesystem path, automatically dismissing command completion and passing through as a normal prompt to the LLM.
2. **Unknown slash words**:
   - If single-line text looks like `/foo` (only a leading `/` and matches no `CommandSpec` name or alias), pressing `Enter` **does not send it to the LLM**; the input text is preserved for editing, and a brief `Toast` appears in the top-left: `Unknown command /foo, type /help for available commands`.

---

## 4. State Constraint Matrix (`Idle` / `Busy` / `WaitingApproval`)

Slash commands belong to the frontend control plane and **never enter `PendingTurnQueue`**. Their execution boundaries across session activity states are:

| Session State | Commands Allowed Immediately | Disallowed Commands & Feedback |
|---|---|---|
| **`Welcome` / `Idle`** | All 12 commands can execute directly | None |
| **`AgentRunning` / `InlineShellRunning`** (Busy) | `/policy`, `/skills`, `/mcp`, `/reload`, `/mouse`, `/language`, `/help`, `/session` (switches to another session while the original continues in the background), `/new` (opens a new screen while the original continues in the background), `/quit` (clean shutdown) | **`/model`, `/provider`**: execution rejected, input preserved, top-left `Toast` hint (localized `command-busy`) |
| **`WaitingApproval`** (Approval-locked) | `Alt+m` cycles policy mode and re-evaluates the pending call; `Ctrl+C` interrupts | Input area is taken over by the approval bar; `Shift+Tab` moves focus |

---

## 5. `Ctrl+K` Global Command Palette Integration

Press `Ctrl+K` to open the command palette. In the workspace it docks above the input divider along the reading column; on the welcome screen it is centered. It shares the same `CommandRegistry` as `/`.

- By default, displays commands available in the current state (disabled items are dimmed with a reason label or sorted to the end);
- Supports real-time fuzzy filtering by keyword across command name, aliases, and English/Chinese descriptions;
- Selecting and pressing `Enter` follows the **exact same** execution path as typing the corresponding `/` command and pressing `Enter` (handled by the same `handler` command dispatcher), ensuring 100% behavioral equivalence.
