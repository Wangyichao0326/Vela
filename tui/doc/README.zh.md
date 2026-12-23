[English](README.md) | **中文**

# Vela TUI 文档目录

> 本目录存放 Vela TUI 前端的架构、模块设计与交互规范。

- **仓库级规范**：见 [设计宣言](../../doc/manifesto.zh.md) 与 [开发与代码规范](../../doc/coding_standards.zh.md)。
- **内核接口边界**：`vela-tui` 仅通过 [vela-core](../../core/doc/foundation/core.zh.md) 与 [vela-protocol](../../core/doc/foundation/protocol.zh.md) 暴露的公开类型与内核通信，不直接依赖 `core/crates/` 中的内部实现模块。

## 文档索引

| 文档 | 说明 |
|---|---|
| [architecture.zh.md](./architecture.zh.md) | `vela-tui` 整体架构、单向数据流、工程边界与配置体系 |
| [input.zh.md](./input.zh.md) | `input` 模块：四段式输入流水线、分区键位路由与鼠标命中 |
| [state.zh.md](./state.zh.md) | `state` 模块：`AppStore` 分片、归约引擎、内核桥接与本地执行 |
| [ui.zh.md](./ui.zh.md) | `ui` 模块：只读渲染管线、Markdown/高亮适配、增量缓存与快照测试 |
| [welcome_screen.zh.md](./welcome_screen.zh.md) | 欢迎页视觉规范：星河背景、输入框定位、底栏角标与转场 |
| [interaction.zh.md](./interaction.zh.md) | 主工作区排版、分界线状态、审批确认条与快捷键交互规范 |
| [inline_shell.zh.md](./inline_shell.zh.md) | 行内 `!` 命令执行：PTY/stdin 接管、`!cd`、Tab 补全与 `sudo` 提示 |
| [commands.zh.md](./commands.zh.md) | `/` 斜杠命令与 `Ctrl+K` 命令面板注册表及内置命令清单 |
