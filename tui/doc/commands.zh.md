[English](commands.md) | **中文**

# Vela TUI 斜杠命令与命令面板设计（`commands`）

> **适用范围**：`vela-tui` 内置斜杠命令清单、触发与防误伤规则、忙碌态权限矩阵及 `CommandRegistry` 设计  
> **相关基线**：[TUI 架构设计](./architecture.zh.md)、[输入模块设计](./input.zh.md)、[状态中枢设计](./state.zh.md)、[渲染模块设计](./ui.zh.md)、[主工作区界面设计](./interaction.zh.md)、[初始欢迎页设计](./welcome_screen.zh.md)

---

## 1. 设计目标与统一注册表（`CommandRegistry`）

为避免 `/` 补全、`/` 命令执行与 `Ctrl+K` 全局命令面板各自维护一套列表导致文案或行为漂移，三者统一由唯一元数据中心 **`CommandRegistry`** 驱动：

1. **单一数据源（`CommandSpec`）**：每条内置命令只声明一次元数据：
   - `id`（强类型命令标识 `CommandId`）
   - `name`（主命令名，如 `model`）与 `aliases`（别名，如 `m`）
   - `description_key` 指向 `tui/locales/<语言>/commands.ftl`。斜杠补全、命令面板和 `/help` 共用这条说明。
   - `args_hint`（用于选中命令后决定是否在命令名后保留输入空格）
   - `shortcut_hint`（可选等价快捷键展示，如 `Shift+Tab`、`Ctrl+C`）
   - `availability`（在 `Welcome` / `Idle` / `Busy` / `WaitingApproval` 下的可执行策略）
2. **与 `input` / `state` / `ui` 的职责边界**：
   - `input` 不解析命令名，仅将 `/` 与字符送入 `Composer`，或把 `Ctrl+K` 翻译为 `GlobalEvent::OpenCommandPalette`；
   - `state` 持有 `CommandRegistry`，负责 `/` 实时前缀匹配、贴边补全列表生成、命令参数解析与执行调度；
   - `ui` 仅只读渲染 `Store.composer.completion` 与 `CommandPalette` 浮层列表。

---

## 2. 内置命令清单

内置以下 **12 条核心控制命令**（`CommandSource::Builtin`）：

| 命令 | 别名 | 参数与交互形式 | 行为说明 |
|---|---|---|---|
| `/model` | `/m` | 无参：打开模型选择与管理菜单<br/>有参：按名称/ID 模糊唯一匹配直切 | 选择模型（保存为用户全局默认模型并在重启后保持）、管理供应商和模型、测试连通性并调整思考强度；欢迎页下原地刷新右下角角标 |
| `/provider` | — | 无参 | 直接打开供应商管理页，可添加供应商、添加模型、测试连通性或移除供应商 |
| `/session` | `/s` | 无参打开左侧会话列表。有参按名称或 ID 查找 | 浏览和切换当前工作区的会话。运行中的会话可继续在后台执行 |
| `/new` | `/n` | 可选标题 `[title]` | 回到欢迎页，保留已有会话。首条聊天消息写入后保存新会话及其标题。只执行 `!cmd` 的会话保留在内存中。侧边栏聚焦时也可按 `n` 直接执行无参数的 `/new`。 |
| `/policy` | — | 无参打开权限模式选择框。有参直接设置 `interactive`、`workspace auto` 或 `full auto`（支持 `workspace`/`workspace_auto`/`workspace-auto`、`full`/`full_auto`/`full-auto` 等别名） | 在选择框中按 `↑` / `↓` 移动，`→` 或 `Enter` 确认，`←` 或 `Esc` 返回。`Shift+Tab` 和 `Alt+m` 直接循环切换。所选模式保存到用户级 `core.toml` 的 `core.policy_mode`，更新运行中的会话，并在重启后继续使用。默认模式为 `workspace auto`。 |
| `/skills` | `/skill` | 无参或 `[search\|info\|enable\|disable\|trust\|untrust\|reload\|doctor]` | 打开技能扩展管理页，或通过子命令搜索、查看详情、启停指定技能、信任当前项目技能、重载索引与查看诊断 |
| `/mcp` | — | 无参或 `[tools\|resources\|prompts\|prompt\|doctor\|start\|stop\|retry\|reload]` | 打开 MCP 服务管理页，或浏览工具/资源/提示词、查看连接诊断以及执行启停、重连与重载 |
| `/reload` | — | 无参 | 并行热重载内核配置及其配套文件与本地 `tui.toml`，动态同步 `fps`、`mouse_enabled` 与 `CompiledKeymap` |
| `/language` | `/lang`, `/i18n` | 无参时中英切换，也可指定 `zh`、`en` 或 `config` | 立即更新界面语言。命令选择在当前进程生效，`config` 恢复使用配置文件中的语言。 |
| `/mouse` | — | 无参：翻转开关<br/>有参：`on`/`off`（及 `true`/`false`/`enable`/`disable`） | 运行期快捷开启或关闭终端鼠标捕获（方便临时纯鼠标划词复制） |
| `/help` | `/?` | 无参 | 打开只读速查浮层，展示全部 `/` 命令与当前生效快捷键 |
| `/quit` | `/exit`, `/q` | 无参 | 触发优雅退出闭环（回收子进程 → 还原终端 → 两阶段 `VelaCore::shutdown()`） |

`/provider` 与 `/model` 内的「管理供应商」打开同一管理页。支持从内置、远端、用户预设或自定义配置添加供应商，为供应商批量添加预设模型或添加自定义模型。需要认证的供应商预设会直接定位到 API Key 输入框，保存时将密钥以 `api_key` 写入用户级 `providers.toml`。可在认证方式中切换到环境变量或无认证。

管理页上方列出已配置的供应商，标明当前模型所属的供应商和各自的模型数。输入名称可筛选已配置的供应商。没有匹配项时仍可选择「添加供应商」。

清空搜索后，「预设目录」显示可用的供应商数和模型数。选择「更新供应商和模型预设」可立即检查 models.dev 和部署者配置的签名源。`/reload` 用于重读本地配置。自动检查在 `core.toml` 的 `[models]` 中设置。自定义候选模板写在 `presets.toml` 的 `[[models.presets]]` 中，详见[模型配置与能力继承](../../core/doc/modules/config.zh.md#模型配置与能力继承)。

刷新只写缓存。已启用的模型会自动继承更新，用户显式覆盖保持有效。新增模型需要在管理页勾选后才启用。若出现「已弃用」标记，请用 `/model` 选择替代模型。

模型选择页按供应商分组。输入模型名称、ID 或供应商名称即可筛选，按 `↑` / `↓` 浏览。顶部显示当前的 🧠 Manager（主模型）和 ✋ Worker。移动光标不会改变角色。

- 按 `Space` 打开角色菜单，搜索时也可使用。第一项设为 Manager，第二项设为 Worker 或取消该模型的 Worker 角色。
- 按 `→` 调整支持该选项的模型的思考强度。单独担任 Worker 的模型由 Manager 决定思考强度。
- 在子菜单按 `Enter` 或 `→` 立即应用并返回原搜索结果，按 `Esc` 或 `←` 取消本次选择。调整思考强度不切换主模型。
- 在主列表按 `Enter`、`Esc` 或 `←` 只关闭列表。按 `Tab` 进入供应商管理，尚未配置模型时也可按 `→` 进入。

管理菜单按 → 或 Enter 确认，← 或 Esc 返回。编辑字段时，← 和 → 移动光标。模型预设列表按空格勾选。测试连通性会发送一次简短模型请求，可能产生 API 费用。移除供应商时可选择替代模型，已有用户 Profile 的引用会在校验后迁移。当前模型、自动生成的 Profile 和逐模型思考强度保存在 `state.toml` 中。内置供应商和模型列表维护在 `core/crates/vela-config/presets/models.toml`，使用尚未实现适配器或协议功能的预设在菜单中禁用。

---

## 3. 触发、解析与“路径防误伤”规则

### 3.1 补全激活与退出

- `Composer` 为单行且首字符为 `/` 时，开启 `CompletionState`，在阅读列分界线上方显示贴边补全栏。外部 `Paste` 带入的多段路径除外。
- **过滤与采纳**：
  - 随用户继续输入 `/mo` 实时按 `name` / `aliases` 前缀（兼顾子串）过滤候选项；
  - 按 `→`、`Enter` 或 `Tab` 执行高亮命令，也可以单击候选项；
  - 需要带参数时，直接输入完整命令和参数，再按 `Enter`，例如 `/session 项目名称`；
  - 按 `←` 或 `Esc` 收起补全栏并保留输入框文本，退格删去 `/` 也会收起补全栏。

### 3.2 路径防误伤与未知命令策略

为避免用户向模型发送以 `/` 开头的 Unix 绝对路径（如 `/etc/hosts`、`/usr/local/bin/vela`）时被错误拦截：

1. **路径特征自动放行给 LLM**：
   - 通过 `ComposerEvent::Paste` 整段粘贴进来的文本，即使首字符是 `/`，也**不激活**斜杠命令模式，直接作为普通文本等待发送；
   - 输入内容包含换行符（多行）时，退出命令识别，按普通 Prompt 处理；
   - 单行手动输入且首词内出现**第二个 `/`**（如 `/etc/hosts`、`/var/log/syslog`，且首段未精确匹配已知命令后接参数），视为文件系统路径，自动退出命令补全并按普通 Prompt 交由 LLM 处理。
2. **未知斜杠词处理**：
   - 若单行文本形如 `/foo`（仅含首部一个 `/` 且未命中任何 `CommandSpec` 的主名或别名），按 `Enter` 时**不发送给 LLM**，保留输入框文字方便修改，并在左上角弹出短暂 `Toast` 提示：`未知命令 /foo，输入 /help 查看可用命令`。

---

## 4. 状态约束矩阵（`Idle` / `Busy` / `WaitingApproval`）

斜杠命令属于前端控制面指令，**永远不进入 `PendingTurnQueue` 排队**，在不同会话活动态下的可执行边界如下：

| 会话状态 | 允许立即执行的命令 | 禁止执行的命令与反馈 |
|---|---|---|
| **`Welcome` / `Idle`** | 全部 12 条命令均可直接执行 | 无 |
| **`AgentRunning` / `InlineShellRunning`**（忙碌期） | `/policy`、`/skills`、`/mcp`、`/reload`、`/mouse`、`/language`、`/help`、`/session`（切去其他会话，原会话后台续跑）、`/new`（切新页，原会话后台续跑）、`/quit`（清理停机） | **`/model`、`/provider`**：拒绝执行并保留输入，左上角 `Toast` 提示（本地化 `command-busy`） |
| **`WaitingApproval`**（审批锁定态） | `Alt+m` 切换模式并重新判断待审批的调用，`Ctrl+C` 中断 | 输入区由审批栏接管，`Shift+Tab` 用于移动焦点 |

---

## 5. `Ctrl+K` 全局命令面板联动

按下 `Ctrl+K` 打开命令面板。面板在工作区沿阅读列贴在输入区分界线上方，在欢迎页居中。它与 `/` 共享同一份 `CommandRegistry`。

- 默认展示当前状态下可执行命令（禁用项置灰并附原因标注，或置后排序）；
- 支持键入关键字按命令名、别名与中英文描述实时模糊筛选；
- 选中回车后的执行路径与在输入框敲入对应 `/` 命令并回车**完全一致**（通过同一套 `handler` 命令分发函数处理），保证行为 100% 等价。
