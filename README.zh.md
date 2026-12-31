[English](README.md) | **中文**

# Vela

`Vela` 是一个用 Rust 构建的 AI Agent，追求简约与优雅。

[![Rust](https://img.shields.io/badge/rust-2024%20edition-orange.svg)](https://www.rust-lang.org/)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![LINUX DO](https://img.shields.io/badge/Community-LINUX%20DO-1C1C1C.svg)](https://linux.do/)

<p align="center">
  <img src="doc/assets/demo.gif" alt="Vela 演示：Pro（Manager）让 Flash（Worker）复现并修复用券后免邮失效的问题，再核对门槛上下的运费和 5 项测试结果" width="840" title="模型回复由本地脚本模拟，委派、改文件与跑测试均由 Vela 真实执行（见 scripts/demo.tape）。" />
</p>

---

## Vela 有什么不一样

* **Vela 不是工具**：`Vela` 是一位可靠的搭档，而不是只会听话办事的工具。 `Vela` 的核心理念就是赋予 LLM 更多的人味，让 LLM 驱动 Agent 像一位可靠的伙伴一样与你协同工作，它认真负责有耐心，这使得 `Vela` 不追求极致的 Token 效率，而是更高质量更负责任的交付。
* **Manager 与 Worker**：你可以让一个能力强、价格也高些的模型做 Manager，和你讨论方案、把关最后的结果，读代码、改文件、跑测试这些活儿则交给便宜些的 Worker。这样一来，账单和交付质量之间就有了更多取舍的余地。哪怕是同一个模型自己指挥自己，两个角色的上下文也是分开的，提示词也分别做了优化。Worker 读了再多代码、跑了再多测试，Manager 也不容易忘了你一开始提的要求。
* **简约的架构**：`Vela` 的架构十分简洁且合理，理解起来几乎没有任何门槛，同时也很容易拓展，你可以让 `Vela` 为自己新增各种功能，打造独属于你的 `Vela`。
* **交互体验**：`Vela` 追求自然的交互体验，让信息流自然的占据你的注意力，`Vela` 没有刻意的创新，你在其它工具上的经验不需要成本即可迁移到 `Vela`；`Vela` 不会隐藏 LLM 工作的轨迹，LLM 的所有工作过程你都一览无余。
* **审美风格**：无论是内在还是外在，`Vela` 每一处都在追求一种克制、有质感的审美效果，每一处 UI 和动画效果都经过精心打磨，令人赏心悦目。

---

## 快速开始

### 终端与平台要求

* **推荐使用现代终端（TrueColor）**：为了获得完整的视觉效果（平滑羽化的呼吸线渐变、深空星野层次以及连续的制表符线条），建议使用支持 24-bit TrueColor 的现代终端，如 **Ghostty**、**iTerm2**、**WezTerm**、**Kitty**、**Alacritty** 或 **Windows Terminal**。macOS 自带的 **Terminal.app** 等仅支持 256 色的传统终端会自动退化为 256 色模式（渐变层次会变粗），且受限于其自身的字形间距与图层合成机制，呼吸线可能出现细微断隙或背景渲染伪影。
* **Windows 平台仅支持 PowerShell 7**：在 Windows 下，Vela 内置的 `shell` 工具**仅支持 PowerShell 7（`pwsh.exe`）**，不支持系统自带的旧版 Windows PowerShell 5.1（`powershell.exe`）。使用前请先安装 PowerShell 7，并确保 `pwsh.exe` 已加入 `PATH`。

### 安装

**通过 npm 安装（推荐，直接装预编译二进制，无需 Rust 环境）：**

```sh
npm install -g @vela-ai-agent/vela
```

支持 macOS（arm64 / x64）、Linux（x64 / arm64，使用静态 musl 链接，老版本 glibc 发行版也能运行）和 Windows（x64）。升级与卸载：

```sh
npm update -g @vela-ai-agent/vela
npm uninstall -g @vela-ai-agent/vela
```

**从源码安装（适合开发调试）：**

克隆仓库后，按平台运行自带的一键构建与安装脚本即可：

* **Linux / macOS**（默认安装到 `~/.local/bin/vela`，无需 root；macOS 需先安装 Xcode 命令行工具 `xcode-select --install`）：

```sh
git clone https://github.com/Wangyichao0326/Vela.git
cd Vela
./scripts/install.sh
```

> 常用选项：`--system` 安装到 `/usr/local/bin/vela`，`--mirror rsproxy` 指定国内镜像源，`--uninstall` 卸载。

* **Windows**（默认安装到 `%LOCALAPPDATA%\Vela\bin\vela.exe`，无需管理员权限；编译需要 MSVC C++ 构建工具，缺失时脚本会征求同意后通过 `winget` 安装）：

```powershell
git clone https://github.com/Wangyichao0326/Vela.git
cd Vela
.\scripts\install.cmd
```

> 若 PowerShell 已允许执行本地脚本，也可直接运行 `.\scripts\install.ps1`。常用选项：`-System` 安装到 `%ProgramFiles%\Vela\bin\vela.exe`（需管理员权限），`-Mirror rsproxy` 指定国内镜像源，`-Uninstall` 卸载。

仓库内开发也可直接运行 `just install` 或 `cargo run -p vela-tui`。

### 第一次使用

1. 启动 `vela`，在欢迎页输入 `/provider` 添加供应商账号（连本地 LM Studio、vLLM、llama.cpp 默认无需密钥）。
2. 输入 `/model`，找到模型后按 `Space` 打开角色菜单，选择“设为 Manager”，再按 `Enter` 或 `→` 生效。也可顺手把另一个模型（或同一个模型）设为 Worker 来开启委派；选“取消 Worker”即可关闭。按 `→` 可调整思考强度，按 `Esc` 关闭列表。
3. 按 `Shift+Tab` 或输入 `/policy` 选择权限模式（默认 `workspace auto`）。

### 常用启动方式

```sh
vela                  # 启动交互界面（默认继承当前终端目录）
vela -c               # 恢复当前目录的最近一次会话
vela -r <SESSION_ID>  # 恢复指定会话
vela -p "解释这个报错"  # 非交互单轮模式，输出结果后退出
vela --ephemeral      # 临时会话，不写入持久化数据库
vela --show-paths     # 查看配置文件、数据目录与会话库路径
vela --check-config   # 校验配置文件语法与跨字段约束
```

---

## 日常交互速查

### 快捷键与输入触发

| 按键 / 前缀 | 作用 |
|---|---|
| `/` · `$` · `@` · `!` | 触发斜杠命令、`$` 技能补全、`@` 文件引用、行内 `!cmd` |
| `Ctrl+V` | 粘贴剪贴板图片（显示为 `[Image]`）或文件（插入 `@路径`） |
| `Ctrl+左键`（macOS `Shift+左键`） | 点击助手回复或工具卡片中的本地路径，用系统默认应用打开 |
| `Ctrl+B` | 展开 / 收起左侧会话栏（支持会话预览、回收站与彻底删除） |
| `Ctrl+K` | 打开全局命令面板 |
| `Shift+Tab` / `Alt+m` | 循环切换权限模式 |
| `Ctrl+U` / `Esc` / `Ctrl+C` | 清空草稿 / 中断当前任务（或关闭浮层）/ 复制选区或退出 |

> macOS 上按 `Cmd` 悬停时看到的下划线是 iTerm2 自己的语义历史（把到空白为止的整串当作路径），不是 Vela 的链接；Vela 的链接用 `Shift+左键` 触发，可用 `tui.toml` 的 `[input] path_link_modifier` 改为 `ctrl` / `alt` / `off`。

### 内置斜杠命令

| 命令 | 别名 | 说明 |
|---|---|---|
| `/model` | `/m` | 设置 Manager / Worker 角色、切换模型、调整思考强度或打开模型管理 |
| `/provider` | — | 添加、测试连通性或移除供应商，同步模型预设目录 |
| `/policy` | — | 切换权限模式（`interactive` / `workspace auto` / `full auto`） |
| `/session` | `/s` | 浏览并切换当前工作区的历史会话 |
| `/new` | `/n` | 回到欢迎页新建会话（可选传入标题） |
| `/skills` | `/skill` | 搜索、启停、信任当前项目技能或查看诊断（`doctor`） |
| `/mcp` | — | 查看 MCP 服务状态、工具/资源/提示词，启停或重试连接 |
| `/reload` | — | 热重载内核配置与本地 `tui.toml` |
| `/language` | `/lang`, `/i18n` | 切换界面语言（`zh` / `en` / `config`） |
| `/mouse` | — | 开关终端鼠标捕获（方便纯鼠标划词复制） |
| `/help` | `/?` | 查看全部命令与当前生效快捷键 |
| `/quit` | `/exit`, `/q` | 回收子进程并优雅退出 |

---

## 配置与扩展

运行 `vela --show-paths` 可以看到当前系统的实际配置路径（Linux 默认在 `~/.config/vela/`，Windows 在 `%APPDATA%\vela\`）。

* **`core.toml`**：默认模型、Manager 与 Worker（`[hybrid]`）、全局权限模式、自定义 Profile、工具超时与搜索配置。
* **`providers.toml`**：已启用供应商、密钥（推荐通过 `api_key_env` 引用环境变量）与模型列表。
* **`presets.toml` / `state.toml`**：候选模板覆盖，以及界面自动保存的模型、Worker 与思考强度选择。
* **`tui.toml`**：帧率、阅读列宽（默认 88 列）、语言、动效与自定义快捷键。

<details>
<summary>进阶用法：多终端并行、Skill（SKILL.md）与 MCP 配置示例</summary>

### 多终端并行
在同一台机器开多个终端分别运行 `vela`，默认共享 `sessions.db`（SQLite WAL + 实例锁）。侧栏中的 `◉` 表示另一个终端正在处理该会话；如需独立库可用 `--session-db <文件.db>`。

### Agent Skills
将技能放到 `~/.agents/skills/<name>/SKILL.md`（用户级）或 `.agents/skills/<name>/SKILL.md`（项目级），在消息中用 `$技能名` 显式激活，或通过 `/skills trust` 允许模型按需发现与激活：

```markdown
---
name: code-review
description: 审查代码变更，找出可能的回归和缺失的测试。
---

先查看当前变更，再按风险高低列出问题和对应文件。
```

### MCP 服务
在用户级 `core.toml` 中配置本地 `stdio` 或远程 Streamable HTTP 服务（项目级 `.vela/core.toml` 禁止声明 MCP 服务以防越权）：

```toml
[extensions.mcp_servers.docs]
command = "/usr/local/bin/docs-mcp"
args = ["--stdio"]
timeout_ms = 30000

[extensions.mcp_servers.team]
url = "https://example.org/mcp"
bearer_token_env = "TEAM_MCP_TOKEN"
```

更多配置与策略细节见 [配置模块](core/doc/modules/config.zh.md)、[Skill 模块](core/doc/modules/skill.zh.md) 与 [MCP 模块](core/doc/modules/mcp.zh.md)。

</details>

---

## 架构与文档

Vela 由相互隔离的内核与前端两部分组成，完整设计文档保存在各自 `doc/` 目录下：

* **内核（`core/`）**：基于进程内消息总线（`vela-bus`）的纯 Rust 单进程内核，13 个 Crate 之间零横向源码依赖，由 `vela-core` 统一装配并向同进程前端暴露强类型接口。详见 [Core 架构设计](core/doc/architecture.zh.md) 与 [E2E 测试架构](core/doc/e2e/architecture.zh.md)。
* **终端界面（`tui/`）**：采用 `input -> state -> ui(&AppStore)` 单向数据流，逻辑与终端渲染分离，支持离线确定性快照测试。详见 [TUI 架构设计](tui/doc/architecture.zh.md) 与 [文档目录](tui/doc/README.zh.md)。
* **仓库规范**：见 [设计宣言](doc/manifesto.zh.md) 与 [开发与代码规范](doc/coding_standards.zh.md)。

---

## 开发与测试

```sh
just hooks      # 启用仓库内 Git pre-commit / pre-push 钩子
just check      # 全量门禁：fmt + clippy + doc + workspace test
just test       # 运行全部单元、集成与 core-e2e 测试
just doc        # 构建全仓文档（warnings 视为错误）
```

---

## 社区认可

本项目认可并感谢 [LINUX DO](https://linux.do/) 社区的真诚、友善、团结、专业精神以及开源分享氛围。

---

## License

基于 [MIT License](LICENSE) 开源。
