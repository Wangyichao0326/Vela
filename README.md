**English** | [中文](README.zh.md)

# Vela

`Vela` is an AI Agent built with Rust, pursuing simplicity and elegance.

[![Rust](https://img.shields.io/badge/rust-2024%20edition-orange.svg)](https://www.rust-lang.org/)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![LINUX DO](https://img.shields.io/badge/Community-LINUX%20DO-1C1C1C.svg)](https://linux.do/)

<p align="center">
  <img src="doc/assets/demo.gif" alt="Vela demo: Flash (Worker) fixes a bug that cancels free shipping when a coupon is applied. Pro (Manager) checks the $50 cutoff and verifies that all five tests pass." width="840" title="Model responses are scripted by a local mock; Vela's delegation, file edits, and test runs are real (see scripts/demo.tape)." />
</p>

---

## What Makes Vela Different

* **Vela Is Not Just a Tool**: `Vela` is a reliable partner, not a tool that merely follows orders. `Vela`'s core philosophy is to give the LLM a more human touch, letting the LLM-driven Agent collaborate with you like a dependable teammate—diligent, responsible, and patient. Rather than chasing extreme token efficiency, `Vela` prioritizes higher-quality, more accountable delivery.
* **Manager and Worker**: You can put a stronger, pricier model in the Manager seat to talk through plans with you and check the final result, while a cheaper Worker handles reading code, editing files, and running tests. That gives you more room to balance cost against delivery quality. Even when one model directs itself, Manager and Worker keep separate contexts and prompts—no matter how much code Worker reads or how many tests it runs, Manager is less likely to lose track of what you asked for in the first place.
* **Simple Architecture**: `Vela`'s architecture is clean and well-structured, with virtually no barrier to understanding and easy extensibility. You can have `Vela` add new capabilities for yourself and craft a `Vela` tailored to your workflow.
* **Interaction Experience**: `Vela` aims for a natural interaction flow that guides your attention effortlessly. Without forced novelty, your habits from other tools transfer to `Vela` at zero cost; `Vela` never hides the LLM's execution trace, keeping its entire working process transparent to you.
* **Aesthetic Craft**: Inside and out, every part of `Vela` strives for a restrained, tactile aesthetic, with every UI detail and animation carefully polished.

---

## Quick Start

### Terminal & Platform Requirements

* **Recommended Terminals (TrueColor)**: For the full visual experience—smooth feathered breathing divider gradients, pixel starfield depth, and continuous box-drawing lines—use a modern terminal with 24-bit TrueColor support such as **Ghostty**, **iTerm2**, **WezTerm**, **Kitty**, **Alacritty**, or **Windows Terminal**. Legacy 256-color terminals like macOS built-in **Terminal.app** automatically fall back to 256-color mode with coarser gradients and may show glyph gaps or background artifacts due to `Terminal.app`'s own rendering.
* **Windows (PowerShell 7 Only)**: On Windows, Vela's agent `shell` tool **only supports PowerShell 7 (`pwsh.exe`)** and does **not** support legacy Windows PowerShell 5.1 (`powershell.exe`). Please install PowerShell 7 and ensure `pwsh.exe` is in your `PATH` before running Vela on Windows.

### Installation

**Via npm (recommended, prebuilt binary, no Rust toolchain required):**

```sh
npm install -g @vela-ai-agent/vela
```

Supports macOS (arm64 / x64), Linux (x64 / arm64, static musl binary compatible with older glibc distros), and Windows (x64). Upgrading and uninstalling:

```sh
npm update -g @vela-ai-agent/vela
npm uninstall -g @vela-ai-agent/vela
```

**From source (for development):**

Clone the repository and run the one-click build and install script for your platform:

* **Linux / macOS** (installs to `~/.local/bin/vela`, no root required; macOS requires Xcode Command Line Tools via `xcode-select --install` first):

```sh
git clone https://github.com/Wangyichao0326/Vela.git
cd Vela
./scripts/install.sh
```

> Common options: `--system` installs to `/usr/local/bin/vela`, `--mirror rsproxy` selects a mirror, `--uninstall` removes the binary.

* **Windows** (installs to `%LOCALAPPDATA%\Vela\bin\vela.exe`, no Administrator required; requires MSVC C++ Build Tools, which the script can install via `winget` with your approval):

```powershell
git clone https://github.com/Wangyichao0326/Vela.git
cd Vela
.\scripts\install.cmd
```

> You can also run `.\scripts\install.ps1` directly in PowerShell if your execution policy allows local scripts. Common options: `-System` installs to `%ProgramFiles%\Vela\bin\vela.exe` (requires Administrator), `-Mirror rsproxy` selects a mirror, `-Uninstall` removes the binary.

During local development in the repo, you can also run `just install` or `cargo run -p vela-tui`.

### First-Time Setup

1. Launch `vela` and type `/provider` on the welcome screen to add a provider account (connecting to local LM Studio, vLLM, or llama.cpp requires no API key by default).
2. Type `/model`, highlight a model, and press `Space` to open the role menu. Choose Set as Manager and press `Enter` (or `→`) to apply. Optional: do the same on another model (or the same one) to set a Worker and turn on delegation; choose Remove Worker to turn it off. Press `→` to adjust thinking effort or `Esc` to close.
3. Press `Shift+Tab` or type `/policy` to choose a permission mode (default: `workspace auto`).

### Common Launch Modes

```sh
vela                        # Launch interactive UI (inherits current terminal directory by default)
vela -c                     # Resume the most recent session in the current directory
vela -r <SESSION_ID>        # Resume a specific session
vela -p "Explain this error" # Non-interactive single-turn mode; prints output and exits
vela --ephemeral            # Ephemeral session; not written to persistent database
vela --show-paths           # Show config file, data directory, and session database paths
vela --check-config         # Validate config file syntax and cross-field constraints
```

---

## Daily Interaction Cheatsheet

### Keybindings & Input Triggers

| Key / Prefix | Action |
|---|---|
| `/` · `$` · `@` · `!` | Trigger slash commands, `$` skill completion, `@` file references, inline `!cmd` |
| `Ctrl+V` | Paste clipboard image (shown as `[Image]`) or file (inserts `@path`) |
| `Ctrl+Click` (macOS `Shift+Click`) | Click a local path in an assistant reply or tool card to open with the system default app |
| `Ctrl+B` | Expand / collapse the left session sidebar (supports session preview, trash, and permanent deletion) |
| `Ctrl+K` | Open the global command palette |
| `Shift+Tab` / `Alt+m` | Cycle through permission modes |
| `Ctrl+U` / `Esc` / `Ctrl+C` | Clear draft / interrupt current task (or close overlay) / copy selection or exit |

> On macOS the underline you see while ⌘-hovering is iTerm2's own semantic history (it treats everything up to whitespace as one path), not a Vela link; Vela's links are triggered with `Shift+Click`, and `[input] path_link_modifier` in `tui.toml` switches it to `ctrl` / `alt` / `off`.

### Built-in Slash Commands

| Command | Alias | Description |
|---|---|---|
| `/model` | `/m` | Set Manager/Worker roles, switch model, adjust reasoning effort, or open model management |
| `/provider` | — | Add, test connectivity, or remove providers, and sync model preset catalogs |
| `/policy` | — | Switch permission mode (`interactive` / `workspace auto` / `full auto`) |
| `/session` | `/s` | Browse and switch historical sessions in the current workspace |
| `/new` | `/n` | Return to the welcome screen to start a new session (optional title argument) |
| `/skills` | `/skill` | Search, enable/disable, trust project skills, or run diagnostics (`doctor`) |
| `/mcp` | — | Inspect MCP server status, tools/resources/prompts, start/stop, or retry connections |
| `/reload` | — | Hot-reload core configuration and local `tui.toml` |
| `/language` | `/lang`, `/i18n` | Switch UI language (`zh` / `en` / `config`) |
| `/mouse` | — | Toggle terminal mouse capture (handy for plain mouse drag-to-copy) |
| `/help` | `/?` | View all commands and currently active keybindings |
| `/quit` | `/exit`, `/q` | Clean up child processes and exit gracefully |

---

## Configuration & Extensions

Run `vela --show-paths` to inspect the actual configuration paths on your system (defaults to `~/.config/vela/` on Linux and `%APPDATA%\vela\` on Windows).

* **`core.toml`**: Default model, Manager and Worker (`[hybrid]`), global permission mode, custom profiles, tool timeouts, and search settings.
* **`providers.toml`**: Enabled providers, credentials (referencing environment variables via `api_key_env` is recommended), and model lists.
* **`presets.toml` / `state.toml`**: Candidate template overrides, plus model, Worker, and reasoning effort selections auto-saved by the UI.
* **`tui.toml`**: Frame rate, reading column width (default 88 columns), language, animations, and custom keybindings.

<details>
<summary>Advanced Usage: Multi-Terminal Parallelism, Skills (SKILL.md) & MCP Configuration Examples</summary>

### Multi-Terminal Parallelism
Running `vela` across multiple terminals on the same machine shares `sessions.db` by default (SQLite WAL + instance lock). `◉` in the sidebar indicates another terminal is actively handling that session; use `--session-db <file.db>` if you need an isolated database.

### Agent Skills
Place skills in `~/.agents/skills/<name>/SKILL.md` (user-level) or `.agents/skills/<name>/SKILL.md` (project-level). Activate them explicitly in a message with `$<skill-name>`, or run `/skills trust` to let the model discover and activate them on demand:

```markdown
---
name: code-review
description: Review code changes to identify potential regressions and missing tests.
---

Inspect the current changes first, then list issues by risk level along with the corresponding files.
```

### MCP Servers
Configure local `stdio` or remote Streamable HTTP servers in user-level `core.toml` (project-level `.vela/core.toml` is forbidden from declaring MCP servers to prevent privilege escalation):

```toml
[extensions.mcp_servers.docs]
command = "/usr/local/bin/docs-mcp"
args = ["--stdio"]
timeout_ms = 30000

[extensions.mcp_servers.team]
url = "https://example.org/mcp"
bearer_token_env = "TEAM_MCP_TOKEN"
```

For more configuration and policy details, see the [Config Module](core/doc/modules/config.md), [Skill Module](core/doc/modules/skill.md), and [MCP Module](core/doc/modules/mcp.md).

</details>

---

## Architecture & Documentation

Vela consists of an isolated core and frontend, with full design documentation stored under their respective `doc/` directories:

* **Core (`core/`)**: A pure-Rust single-process kernel built on an in-process message bus (`vela-bus`), with zero lateral source dependencies across its 13 crates. `vela-core` assembles everything and exposes strongly typed interfaces to the in-process frontend. See [Core Architecture](core/doc/architecture.md) and [E2E Test Architecture](core/doc/e2e/architecture.md).
* **Terminal UI (`tui/`)**: Follows a unidirectional `input -> state -> ui(&AppStore)` data flow, decoupling logic from terminal rendering and supporting offline deterministic snapshot tests. See [TUI Architecture](tui/doc/architecture.md) and [Documentation Index](tui/doc/README.md).
* **Repository Standards**: See [Manifesto](doc/manifesto.md) and [Development & Coding Standards](doc/coding_standards.md).

---

## Development & Testing

```sh
just hooks      # Enable repository Git pre-commit / pre-push hooks
just check      # Full gate: fmt + clippy + doc + workspace test
just test       # Run all unit, integration, and core-e2e tests
just doc        # Build workspace docs (warnings treated as errors)
```

---

## Community

This project acknowledges and supports the [LINUX DO](https://linux.do/) community and its spirit of sincerity, friendliness, solidarity, professionalism, and open-source sharing.

---

## License

Open-sourced under the [MIT License](LICENSE).
