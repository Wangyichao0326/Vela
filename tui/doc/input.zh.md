[English](input.md) | **中文**

# Vela TUI 输入模块（`input`）详细设计

> **适用范围**：`vela-tui` 输入子系统（键盘、鼠标、粘贴、窗口尺寸与终端焦点采集及语义翻译）  
> **相关基线**：[TUI 架构设计](./architecture.zh.md)、[主工作区界面设计与交互规范](./interaction.zh.md)、[初始欢迎页设计](./welcome_screen.zh.md)、[行内命令设计](./inline_shell.zh.md)、[开发与代码规范](../../doc/coding_standards.zh.md)

---

## 1. 模块定位与架构边界

在 `vela-tui` 的 **`input` → `state` → `ui(&AppStore)`** 单向数据流中，`input` 承担“**终端事件采集、物理输入清洗与上下文语义翻译**”职责，严格遵守以下边界：

1. **只采不写（Zero Store Mutation）**：`input` 不持有、不修改 `Store`；所有业务与视图状态读取仅通过跨模块共享的只读投影 `InputContext`（与上一帧只读几何快照 `HitMap`）完成；配置仅只读消费独立 `config` 模块中的 `InputConfig`。
2. **门面强收口与协议隔离（`crossterm` 边界止步于 `input`）**：`input` 内部实现对外保持私有，仅通过统一门面暴露 `InputEngine`、`InputTranslator`、`RawInput`、`InputError`、`KeymapScope`、`KeyChord`、`KeyCode`、`KeyModifiers`、`ChordParseError` 与 `KeymapDiagnostic`；`state` 与 `ui` 不直接依赖 `input`，外部模块也不直接处理 `crossterm::event::Event`，统一消费共享领域事件 `InputEvent`。
3. **无直接跨模块调用**：`input` 与 `ui`、`vela-core` 均不直接调用；不窥探 `Composer` 内部字符串内容（`/` 与 `!` 的语义识别由 `state/handler` 基于输入缓冲区首字符状态完成）。
4. **物理瞬态内聚**：双击计时、拖拽起点、协议增强状态、编译期键位索引属于输入驱动层自身状态，由 `input` 内部维护并在 `suspend` 时安全复位，不污染 `Store`。
5. **代码规模约束**：遵循 [coding_standards.zh.md](../../doc/coding_standards.zh.md#L27-L84) 的“同域成目录”与单 `.rs` 文件 `≤ 400` 行约束，`unsafe_code = "forbid"`，生产代码禁止 `unwrap`/`expect`/`panic`。

---

## 2. 内部四段式流水线架构

`input` 内部划分为 **“采集与协议驱动 → 物理清洗与瞬态手势 → 分区路由与命中翻译 → 语义事件输出”** 四段式流水线：

```mermaid
flowchart LR
    Term(["终端 stdin / TTY"]) --> Listener

    subgraph Input["input 模块内部架构"]
        direction TB
        Listener["1. listener (IO 驱动与协议层)<br/>EventStream · 协议开关 · Suspend 控制"]
        Norm["2. 清洗与物理瞬态<br/>事件清洗 (Release 过滤/Paste 归一化)<br/>手势追踪 (双击计时/拖拽起点)"]
        Router["3. 上下文路由与映射<br/>keymap 路由与编译期查表<br/>mouse 坐标命中翻译"]
        Out["4. 契约输出<br/>InputEvent"]

        Listener -->|"Raw crossterm::Event"| Norm
        Norm -->|"NormalizedInput"| Router
        Router --> Out
    end

    Ctx(["InputContext (&Store 只读投影)"]) -.->|"只读注入"| Router
    Hit(["HitMap (ui 产出的纯几何快照)"]) -.->|"只读注入"| Router
    Out -->|"InputEvent"| State(["state/handler"])
```

### 2.1 运行时总控与离线纯测双通道

- **在线运行通道（`InputEngine`）**：由 `app` 主循环持有，内部组合 `InputListener`（异步 IO）与 `InputTranslator`（纯内存翻译），通过“异步等待原始事件 `next_raw` → 构建 `InputContext` → 同步翻译 `translate`”两步接口避免主循环跨 `.await` 借用 `Store`，同时提供 `suspend/resume` 与配置热更新能力。
- **离线确定性通道（`InputTranslator`）**：完全剥离 `listener` 与真实终端设备，仅组合事件清洗、`keymap` 与 `mouse`。测试可直接向 `InputTranslator::translate(raw_event, &ctx)` 喂入构造的原始事件与 `InputContext`/`HitMap`，实现 100% 确定性单测。

---

## 3. 子模块划分与职责

`input` 模块围绕“**对外契约编排 + 4 个内聚子模块（`listener`、`normalize`、`keymap`、`mouse`）**”组织，各部分职责与约束如下：

| 子模块 / 单元 | 核心职责 | 约束与边界 |
|---|---|---|
| **模块门面与运行时编排**<br/>（`InputEngine`、`InputTranslator`、`RawInput`） | 暴露统一门面：提供在线异步采集与翻译编排（`InputEngine`）、离线同步翻译入口（`InputTranslator`）及键位编译告警 | 对外完全屏蔽 `crossterm` 类型与内部子模块；不持有可写业务状态，不持有共享契约定义，不直接依赖 `ui`、`state` 与 `vela-core` |
| **`listener`**<br/>终端采集与协议层 | • **事件流采集**：封装 `crossterm::EventStream` 异步读取与取消收口<br/>• **协议生命周期**：管理 `MouseCapture`、`BracketedPaste`、`Kitty` 键盘增强协议的探测与幂等开关，响应 `/reload` 与前台认证时的暂停和恢复 | 唯一直接接触终端 `stdin` IO 的子模块；`suspend` 时必须彻底释放 `EventStream`，绝不与子 Shell 抢占输入 |
| **`normalize`**<br/>物理清洗与归一 | • 过滤 `KeyEventKind::Release`、归一化 `BackTab`/修饰键、规范化粘贴换行与控制符，产出 `NormalizedInput` | 纯内存无状态清洗 |
| **`keymap`**<br/>键位编译与分层路由 | • **键位规格与默认表**：定义 `KeyChord` 解析/格式化及 8 个作用域默认绑定与无冲突备用键<br/>• **编译与诊断**：合并 `tui.toml` `[input.keymap.<scope>]` 为只读 `CompiledKeymap` 并输出冲突/语法告警<br/>• **优先级路由与绑定**：按固定裁决栈结合 `InputContext` 将按键映射为语义 `InputEvent` | 纯内存无 IO；不窥探 `Composer` 文本缓冲区内容；编译异常只告警回退，不阻断运行 |
| **`mouse`**<br/>几何命中与手势翻译 | • **命中模型**：定义 `HitMap` 与 `HitTarget` 索引结构，结合上一帧布局定位光标所属区域与元素<br/>• **手势追踪**：维护物理瞬态计时与状态（单/双击判定、拖拽起点追踪与滚轮合并），翻译为滚动、点击展开、关闭遮罩等事件 | 不反向修改 `Store`；物理瞬态仅留在模块内部并在 `suspend` 时复位 |

---

## 4. 核心契约设计：`InputContext` 与 `InputEvent`

### 4.1 只读上下文投影（`InputContext`）

`app` 主循环在每轮事件翻译前从 `&AppStore` 与上一帧 `HitMap` 构建极薄的借用视图 `InputContext`：

| 字段 | 类型（示例） | 作用说明 |
|---|---|---|
| `scene` | `SceneMode`（`Welcome` / `Workspace`） | 区分初始欢迎页与主工作区 |
| `has_selection` | `bool` | 当前是否存在文本选区（决定 `Ctrl+C` 复制与 `Esc` 清除） |
| `sidebar_open` | `bool` | 左侧 Session 侧栏是否处于打开状态（决定 `Esc` 先关闭侧栏还是取消/中断） |
| `focus` | `FocusArea`（`Composer` / `Sidebar` / `Timeline`） | 决定非浮层下的默认键盘目标区域 |
| `active_overlay` | `OverlayKind`（`None` / `CommandPalette` / `ModelPicker` / `ModelManager` / `PolicyPicker` / `ApprovalDetail` / `SessionActions` / `DetailPreview` / `Help`） | 控制模态浮层拦截与筛选/滚动语义 |
| `completion` | `Option<CompletionKind>`（`Slash` / `Skill` / `AtFile` / `Shell` / `OpenFile`） | 当前展开的命令、技能、文件或 Shell 补全 |
| `approval` | `ApprovalContext` | 审批接管态（`Pending { has_scopes }` / `EditingNote` / `None`） |
| `activity` | `ActivityContext` | 当前会话活动态（含 `busy` 与是否等待暂停队列恢复） |
| `composer_empty` | `bool` | 输入框内容是否为空（控制 `queue_paused` 单键是否响应） |
| `shell_stdin_active` | `bool` | 当前是否处于 `!cmd` PTY 交互式 stdin 接管模式 |
| `hit_map` | `&'a HitMap` | 上一帧 `ui` 渲染返回的纯几何点击/滚动区域索引 |

### 4.2 强类型语义事件（`InputEvent`）

`InputEvent` 按交互域拆分，彻底屏蔽底层键码细节：

- `System(SystemEvent)`：`Resize { cols: u16, rows: u16 }`、`FocusGained`、`FocusLost`
- `Global(GlobalEvent)`：`Quit`、`InterruptTask`、`CancelOrDismiss`、`ToggleSidebar`、`OpenCommandPalette`、`CyclePolicyMode`
- `OpenPath(PathLink)` / `Selection(SelectionEvent)`：点击打开路径链接与鼠标文本选区/复制事件
- `Overlay(OverlayEvent)`：`Close`、`ScrollLines(i16)`、`PageUp`、`PageDown`、`SelectPrev`、`SelectNext`、`SelectAll`、`Confirm`、`OpenModelEffort`、`FilterChar(char)`、`FilterBackspace`、`Paste(SecretString)`、`Tab`、`Cursor`/`Edge`/`Delete`/`ClearField`、`SessionChoice`/`EmptyTrashChoice`
- `Approval(ApprovalEvent)`：`AllowOnce`、`Deny`、`AllowForSession`、`InspectDetail`、`SelectPrev`、`SelectNext`、`ConfirmSelected` 及拒绝理由编辑事件（`BeginDenyNote`/`Note*`/`SubmitDenyNote`/`CancelDenyNote`）
- `Completion(CompletionEvent)`：`SelectPrev`、`SelectNext`、`ScrollLines(i16)`、`Accept`、`AcceptIndex(usize)`、`Dismiss`
- `Queue(QueueEvent)`：`ResumePaused`、`ClearPaused`
- `Sidebar(SidebarEvent)`：`SelectPrev`、`SelectNext`、`OpenSelected`、`Close`、`FocusComposer`、`ScrollLines(i16)`、`SelectById(SessionId)`、`SelectTrashedById(SessionId)`、`ToggleTab`、`SelectTab`、`DeleteSelected`、`RestoreSelected`、`RequestEmptyTrash`、`NewSession`
  - 会话页的 `SelectPrev` / `SelectNext` 为**预览式游标移动**：光标落到哪个会话，主阅读区立即渲染该会话（未同步时补发一次加载请求），焦点仍留在 `Sidebar`，列表按最小幅度滚动以保持光标行可见；`OpenSelected`（`Enter`）才确认会话、**收起侧边栏**并把焦点交还 `Composer`。存在 `/new <title>` 待提交草稿时，游标移动不改变当前工作区，避免覆盖草稿。
- `Timeline(TimelineEvent)`：`ScrollLines(i16)`、`PageUp`、`PageDown`、`ToggleOrInspectSelected`、`FocusComposer`、`ToggleCard(TimelineItemId)`、`ToggleCardAt(TimelineItemId)`
  - 侧边栏聚焦时，`t` 切换会话和回收站。会话页的 `Delete` 移入回收站。回收站里上下键移动选中行，`r` 恢复，`Delete` 打开彻底删除确认。`n` 在任何一页都等于执行一次 `/new`（回到空白欢迎页，保留已有会话）。
  - 侧边栏打开时，`Esc`（`CancelOrDismiss`）先关闭侧边栏；侧边栏关闭后再次按下才回到取消/中断路径（焦点在输入框时中断正在运行的 Session）。回收站里 `Tab` 返回会话页，`Esc` 同样先关闭侧边栏。审批待确认时若侧边栏打开，`Esc` 也先关闭侧边栏，不直接中断 Run。
- `Composer(ComposerEvent)`：`InsertChar(char)`、`InsertNewline`、`Paste(String)`、`PasteClipboard`、`Attach(Vec<ClipboardItem>)`、`Backspace`、`Delete`、`DeleteWordBack`、`Clear`、`MoveLeft`、`MoveRight`、`MoveUp`、`MoveDown`、`MoveWordLeft`、`MoveWordRight`、`MoveLineStart`、`MoveLineEnd`、`PlaceCursor { byte, first_row }`、`ScrollLines(i16)`、`CompleteShell`、`SendShellEof`、`Submit`、`FocusComposer`
  - 在普通消息输入栏按 `Ctrl+V` 时，Runner 读取系统剪贴板，依次尝试文件列表、截图和文本。图片以可整体删除的 `[Image]` 显示，普通文件插入已确认的 `@路径`。终端的 Bracketed Paste 始终按文本处理。SSH 下的 `auto` 和 `osc52` 不读取剪贴板。
  - 输入栏聚焦时，按 `Ctrl+U` 清空整份草稿，包括光标前后和屏幕外的所有行，并收起补全列表。清空不会发送请求、写入输入历史或中断当前任务。输入栏为空时按键无效。
  - 草稿超过 100 个字符时，底栏中央显示清空输入的快捷键。会话侧栏的提示优先。禁用清空快捷键或底栏空间不足时隐藏该提示。
  - `MoveUp` / `MoveDown` 双职责：**输入框为空**（或正在回溯尚未编辑的历史条目）时翻越输入历史，命中最新条目后再按 `Down` 恢复原草稿；**输入框有内容**时只在草稿内移动光标——多行草稿按行上下移动，到达首/末行即为空操作；**仅一行内容**时 `Up` 回到行首、`Down` 去到行尾，绝不覆盖正在编辑的文字。召回的历史条目一经编辑即退出回溯态，之后上下键回到光标移动语义。

---

## 5. 分层键盘路由与冲突消解（`keymap`）

### 5.1 严格优先级裁决链（`keymap` 路由器）

当收到一次归一化后的键盘或粘贴事件时，路由器按**自顶向下短路**原则依次裁决，绝不在多个作用域之间产生二义性：

| 优先级 | 裁决层 / 作用域 | 激活条件 | 拦截与穿透规则 |
|---|---|---|---|
| **1** | `System`（窗口/粘贴） | 始终 | 处理 `Resize`、`FocusGained/Lost`；`Paste` 仅在允许文本输入时（`Composer` 或可筛选 `Overlay`）转发 |
| **2** | `Global` 硬拦截 | 始终 | 有文本选区时，`Ctrl+C` 复制，`Esc` 清除。无选区时，默认 `Ctrl+C` 在忙碌时中断任务，空闲时退出。 |
| **3** | `Overlay`（模态浮层） | `active_overlay != None` | 命令面板、帮助和详情预览可按 `←` 或 `Esc` 关闭。详情与帮助支持 `Up`/`k`/`Down`/`j` 滚动。命令面板与模型选择页支持上下浏览与输入筛选。`Enter` 执行命令或关闭模型主列表。模型选择页按 `Space` 选角色，按 `→` 调整思考强度，子菜单按 `Enter` 确认 |
| **4** | `Approval`（审批接管） | `approval.is_active()` | **单键锁定（含附言编辑）**：响应 `y`（`AllowOnce`）、`n`（`Deny`）、`r`（`BeginDenyNote`）、`a`（`AllowForSession`，仅 `has_scopes` 为真时）、左右选择与 `Enter` 确认、详情键（`d`）；非 `EditingNote` 时允许未冲突的 `CyclePolicyMode` 穿透；`EditingNote` 态支持输入拒绝理由、`Enter` 提交、`Esc` 取消；`Esc` 直接映射为 `InterruptTask` 中断整轮 Run |
| **5** | `Global` 面板热键 | 未被层 3~4 拦截时 | 响应 `Ctrl+K`（命令面板）、`Ctrl+B`（Session Sidebar）、`Shift+Tab` / `Alt+m`（切换 `PolicyMode`）；全局 `Esc`（`CancelOrDismiss`）优先级低于层 6 补全收起与层 8 焦点返回，作为兜底取消动作；侧边栏打开时 `Esc` 先关闭侧边栏，关闭后才作为兜底取消/中断 |
| **6** | `Completion`（贴边补全） | 补全展开且焦点位于侧边栏之外 | `Up`/`Down`/`Ctrl+P`/`Ctrl+N` 移动选择，`Tab`/`Enter` 采纳，`Esc` 收起。`/` 命令补全中，`→` 执行命令，`←` 收起候选。可打印字符和 `Backspace` 交给 `Composer` 以便边输入边筛选 |
| **7** | `QueuePaused`（暂停队列） | `queue_paused && composer_empty && focus != Sidebar` | **仅空输入框时激活**：`Enter` → `ResumePaused`，`x` → `ClearPaused`；一旦用户输入字符使 `composer_empty == false`，自动退让给 `Composer`，确保正常打字与提交不受影响 |
| **8** | `Sidebar` / `Timeline` | `focus != FocusArea::Composer` | 对应面板导航、折叠、展开卡片。侧边栏的 `Esc` 关闭侧边栏，回收站的 `Tab` 返回会话页 |
| **9** | `Composer`（默认） | 兜底默认层 | Welcome 中央输入与 Workspace 底部输入栏共享编辑、换行、光标移动与 `Submit`。在工作区，输入框未绑定的 `PageUp` / `PageDown` 可按时间线配置翻阅对话，焦点和草稿保持不变 |

> **关于 `/` 与 `!` 的职责切分**：在 Welcome 页或 Workspace 输入框中键入 `/` 或 `!` 时，`input` 只产出 `ComposerEvent::InsertChar('/')` 或 `InsertChar('!')`；是否呼出 `/` 补全栏或切换 `run shell: ` 行内命令提示，由 `state/handler` 结合光标与缓冲区状态决定，保持 `input` 完全无业务状态。

---

## 6. 终端采集与生命周期管理（`listener`）

### 6.1 行内命令的前台输入

行内命令需要前台认证时，`InputEngine` 将 `stdin` 交给该命令。

1. **`suspend()`**：
   - 关闭 `crossterm::EventStream`，停止轮询终端输入；
   - 通过 `listener` 协议控制单元幂等关闭 `MouseCapture`、`BracketedPaste` 与已开启的 `Kitty Keyboard Enhancement` 标记；
   - 清空 `mouse` 手势追踪器中的瞬态计时与拖拽状态。
2. **`resume()`**：
   - 前台命令结束且 `TerminalGuard` 已恢复 Raw Mode 后调用；
   - 按当前 `InputConfig` 重新开启终端输入协议并重建 `EventStream`。

### 6.2 协议兼容与输入清洗

| 能力 | 策略与兜底 |
|---|---|
| **Kitty 键盘增强** | 默认 `auto`：启动时探测终端支持情况（`DISAMBIGUATE_ESCAPE_CODES`），支持则开启以精确区分 `Shift+Enter` 与 `Enter`；不支持时不报错，依赖内置兜底键 `Alt+Enter` / `Ctrl+j` 换行 |
| **按键阶段过滤** | 丢弃 `KeyEventKind::Release`；`Press` 与 `Repeat` 正常进入路由，避免在支持报告释放事件的终端上发生双敲 |
| **修饰键归一化** | 统一将不同终端下 `BackTab + SHIFT` / `BackTab + NONE` 归一为 `Shift+Tab`；对于 `?`、`!`、`/` 等标点字符输入，放宽由键盘布局带来的隐式 `SHIFT` 修饰位匹配 |
| **Bracketed Paste** | 默认开启 `EnableBracketedPaste`；在事件清洗单元中将 `\r\n` / `\r` 统一转为 `\n`，剥离除 `\n`、`\t` 外的危险控制字符，防止粘贴多行文本意外连发多条消息 |
| **逐键粘贴兼容** | 部分终端将粘贴拆成普通按键。输入框先等待 8 毫秒判断是否有连续输入，连续输入中允许 20 毫秒的间隔。识别到的文本整段插入草稿，首尾回车和空行都保留。单独按 Enter 仍按原有快捷键处理。缺少粘贴标记时，单个回车与手动提交无法可靠区分。 |
| **热重载动态同步** | `/reload` 变更 `mouse_enabled` 时，`ListenerController::apply_config` 实时执行 `EnableMouseCapture` 或 `DisableMouseCapture`，无需重启 TUI |

---

## 7. 鼠标命中测试与手势（`mouse`）

为严格遵守 **`ui` 只读 `&AppStore`、不反向写 `Store`** 的不变式，鼠标坐标命中采用“**主循环传递只读几何快照 `HitMap`**”方案：

1. **几何产出与传递**。每帧的 `HitMap` 包含控件区域和 `TextMap`。后者把可见行的终端列映射到逻辑文本的字节范围，和排版缓存共享文本。主循环把上一帧的快照传给 `InputContext`。
2. **滚轮就地响应**：滚轮事件根据光标所在 `HitTarget` 区域直接生成目标区域的 `ScrollLines(delta)`（步长由 `wheel_scroll_lines` 配置，默认 `3` 行），无需先点击切换焦点。
   - 在欢迎页或对话页，鼠标悬停在输入栏上滚动，可按自动折行后的显示行浏览长草稿。滚动会保留光标和选区，到达边界时不会带动对话记录。继续编辑、粘贴或移动光标时，输入栏会重新跟随光标。
3. **点击与双击**：
   - 在欢迎页和对话页，单击输入栏即可定位光标。点击文字左右的留白会定位到该显示行的开头或末尾，点击空行会定位到该行。点击双列字符的左、右半格分别定位到字符前、后。滚动后点击会保持当前画面，拖选时保留原来的编辑位置。
   - `ClickTracker` 记录上次左键按下的时间与坐标，在 `double_click_ms`（默认 `350ms`）且同坐标阈值内识别双击；
   - 点击 `ModalBackdrop` 直接触发 `OverlayEvent::Close`；单击工具摘要或 Shell Card 触发 `TimelineEvent::ToggleCard`（展开/折叠）；点击 `Sidebar` 会话行触发 `SidebarEvent::SelectById`；点击 `Composer` 恢复输入焦点；点击审批确认条或暂停队列按钮触发对应 `ApprovalEvent`/`QueueEvent`。
4. **选择与复制**。在阅读区或输入框按住左键拖选，松开后保留高亮，默认自动复制。拖到阅读区上下边缘可跨屏选择。拖选卡片文字不会展开或折叠卡片。双击正文选词，三击选逻辑行。点击代码块标题右侧的「复制」可复制整段代码，包括屏幕外的部分。
5. **选区范围**。复制保留代码缩进、Tab 和真实换行，忽略软折行、代码框线、续行标记和角色标签。输入框与阅读区各自独立。密码、Shell 标准输入、审批和模态窗口不参与拖选。
6. **剪贴板**。`auto` 在本地优先写系统剪贴板，在 SSH 中或本地写入失败时使用 OSC 52。可指定 `system` 或 `osc52`。终端和 tmux 需要允许 OSC 52，发送请求后无法确认终端是否接受。也可尝试终端原生的 `Shift + 拖选` 或用 `/mouse off` 暂时关闭鼠标捕获。

---

## 8. `tui.toml` `[input]` 分区配置与编译校验

### 8.1 配置结构（按作用域分区）

```toml
[input]
mouse_enabled = true
copy_on_select = true              # 关闭后用 Ctrl+C 复制选区
clipboard_backend = "auto"         # "auto" | "system" | "osc52"
double_click_ms = 350
wheel_scroll_lines = 3
kitty_keyboard_protocol = "auto"   # "auto" | "enable" | "disable"
path_link_modifier = "ctrl"        # 点击打开文件路径的修饰键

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
select_prev = ["up", "k"]      # 移动游标即预览上一会话（焦点留在 Sidebar）
select_next = ["down", "j"]    # 移动游标即预览下一会话（焦点留在 Sidebar）
open_session = ["enter", "right"]  # 确认当前预览会话，收起侧边栏并把焦点交还 Composer
close = ["left", "esc"]                # 收起侧边栏并把焦点交还 Composer
focus_composer = ["tab"]           # 侧边栏保持打开，仅把焦点交还 Composer
toggle_tab = ["t"]
delete_selected = ["delete"]
restore_selected = ["r"]
empty_trash = ["shift+delete"] # 在回收站打开清空确认框
new_session = ["n"]           # 等于在输入框执行 `/new`：回到空白欢迎页

[input.keymap.timeline]
scroll_up = ["up", "k"]
scroll_down = ["down", "j"]
page_up = ["pageup", "ctrl+u"]
page_down = ["pagedown", "ctrl+d"]
toggle_or_inspect = ["enter", "space"]
focus_composer = ["esc", "tab"]
```

### 8.2 编译期校验规则

启动加载与 `/reload` 时，由 `keymap` 编译器统一将配置编译为 `CompiledKeymap`：

1. **安全禁止项**：禁止 `[input.keymap.global]` 绑定无修饰符的可打印单字符（如 `"a"`、`"/"`、`"-"`），命中时拒绝该绑定、保留默认全局表并输出诊断警告，防止主输入能力被误锁死。
2. **语法错误容错**：单条非法按键字符串（如拼写错误 `"ctlr+k"`）不阻断启动或热重载，跳过该条目、保留该动作默认绑定并附带警告信息供状态栏 Toast 展示。
3. **同域冲突覆写**：同一作用域内若两个动作绑定了相同的 `KeyChord`，后者覆盖前者，并生成结构化冲突警告（注明被覆盖的动作名与键位）。

---

## 9. 工程不变式与测试矩阵

### 9.1 模块不变式

1. **主循环无阻塞**：`listener` 异步任务严禁同步阻塞；`InputTranslator::translate` 为纯内存计算，微秒级返回。
2. **`stdin` 独占互斥**：进入外部原生 Shell 前必须先等待 `listener` 释放 `EventStream`；恢复前禁止重建 `EventStream`。
3. **跨作用域无泄漏**：处于 `Approval` 锁定或 `Overlay` 模态态时，除明确放行的全局紧急键（`Ctrl+C`）外，任何文本与编辑键不得穿透至 `Composer`。

### 9.2 离线单测重点

- **协议与清洗**：验证 `KeyEventKind::Release` 丢弃、`BackTab` 归一化、`Paste` `\r\n` 与控制符清理。
- **路由优先级栈**：验证 `Overlay` > `Approval` > `Completion` > `QueuePaused(composer_empty)` > `Composer` 链路；重点覆盖 `Ctrl+C` 在 `busy` 与 `Idle`（含浮层打开时）的双态切换、`QueuePaused` 在输入框非空时的自动退让、`Approval` 锁定禁止切回输入。
- **配置编译器**：验证合法按键解析、备用键并存、`global` 单字符拦截、非法字符串回退与同域冲突告警。
- **鼠标命中与手势**：构造模拟 `HitMap`，验证滚轮就地分派、遮罩点击关闭、双击阈值内/外判定与 `suspend` 后状态清空。
