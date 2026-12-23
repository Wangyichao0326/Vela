**English** | [中文](README.zh.md)

# Vela TUI Documentation

> This directory contains the architecture, module designs, and interaction specifications for the Vela TUI frontend.

- **Repository-level standards**: See [Manifesto](../../doc/manifesto.md) and [Development & Coding Standards](../../doc/coding_standards.md).
- **Kernel interface boundary**: `vela-tui` communicates with the kernel solely through the public types exposed by [vela-core](../../core/doc/foundation/core.md) and [vela-protocol](../../core/doc/foundation/protocol.md), without directly depending on internal implementation modules in `core/crates/`.

## Documentation Index

| Document | Description |
|---|---|
| [architecture.md](./architecture.md) | Overall `vela-tui` architecture, unidirectional data flow, engineering boundaries, and configuration system |
| [input.md](./input.md) | `input` module: four-stage input pipeline, scoped keymap routing, and mouse hit-testing |
| [state.md](./state.md) | `state` module: `AppStore` slices, reduction engine, kernel bridge, and local execution |
| [ui.md](./ui.md) | `ui` module: read-only render pipeline, Markdown/highlighting adapter, incremental cache, and snapshot testing |
| [welcome_screen.md](./welcome_screen.md) | Welcome screen visual specification: starfield background, input positioning, footer badges, and transition |
| [interaction.md](./interaction.md) | Main workspace layout, divider states, approval confirmation bar, and keybinding interaction specification |
| [inline_shell.md](./inline_shell.md) | Inline `!` command execution: PTY/stdin takeover, `!cd`, Tab completion, and `sudo` prompts |
| [commands.md](./commands.md) | `/` slash commands and `Ctrl+K` command palette registry and built-in command list |
