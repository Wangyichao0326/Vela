[English](ui.md) | **中文**

# Vela TUI 渲染模块（`ui`）详细设计

> **状态**：已定稿（作为 `vela-tui` `ui` 子系统实现基线）  
> **适用范围**：`vela-tui` 只读渲染管线、布局合成、组件渲染与主题动效  
> **相关基线**：[TUI 架构设计](./architecture.zh.md)、[初始欢迎页设计](./welcome_screen.zh.md)、[主工作区界面设计与交互规范](./interaction.zh.md)、[输入模块设计](./input.zh.md)、[状态中枢设计](./state.zh.md)、[开发与代码规范](../../doc/coding_standards.zh.md)

---

## 1. 模块定位与核心原则

在 `vela-tui` 的 **`input` → `state` → `ui(&AppStore)`** 单向数据流中，`ui` 是纯只读消费者与终端绘制终端点，严格遵守以下原则：

1. **严格只读 `&AppStore`**：`ui` 绝不持有 `&mut AppStore`，绝不触发文件/网络 IO、子进程或 `vela-core` 调用。
2. **视觉瞬态与业务状态彻底分离**：像素星河粒子与相位、分界线呼吸波形、光标闪烁周期、`tachyonfx` 转场/压暗状态、以及 Markdown 折行与语法高亮缓存，全部归属 `ui` 内部 `VisualRuntime` 与 `RenderCache`，绝不回写进 `AppStore`。
3. **无副作用几何回传（`HitMap`）**：`ui` 每帧绘制完成后返回一个轻量只读几何快照 `HitMap` 交由 `app` 主循环暂存，供下一帧 `input` 进行鼠标坐标命中裁决，保证架构拓扑单向无环。
4. **按需节能渲染**：静止空闲且无活跃动效时直接跳过 `terminal.draw`，避免 60Hz 空转消耗 CPU 与远程终端带宽。

---

## 2. 内部架构与子模块划分

`ui` 内部构建 **“节拍与脏检查 → 空间布局与 `HitMap` 收集 → 组件渲染与增量缓存 → 主题与单焦点动效合成”** 的四层只读管线：

```mermaid
flowchart TB
    Store(["&AppStore (只读引用)"]) --> Gate
    Tick(["节拍器 (默认 60Hz)"]) --> Gate

    subgraph UI["ui 模块内部架构"]
        direction TB
        Gate["1. render_loop (调度与节能网关)<br/>比对 Store.revision · 检查动效/光标相位/Toast 过期 · Suspend 控制"]
        Visual[("VisualRuntime & RenderCache<br/>星河粒子 · 呼吸相位 · tachyonfx · Markdown/高亮缓存")]
        Layout["2. layout (空间布局与叠层合成)<br/>Welcome / Workspace · Sidebar 推挤 · 贴边补全 · 居中浮层 & HitMap 生成"]
        Widgets["3. widgets (无状态视图组件 & Markdown 适配层)<br/>Starfield · Timeline · Divider · Composer · ApprovalBar · Overlays · Toast"]
        Theme["4. theme (语义配色与单焦点动效律)<br/>Color/Style Token · 色深降级 · 单焦点呼吸仲裁"]

        Gate -->|"触发绘制"| Layout
        Visual <-->|"步进 / 复用缓存"| Layout
        Layout --> Widgets
        Theme -.->|"提供语义样式与动效强度"| Widgets
    end

    UI -->|"Frame 绘制"| Screen(["ratatui::Terminal"])
    Layout -->|"返回只读 HitMap"| App(["app 主循环"])
```

### 2.1 子模块职责与边界

| 子模块 | 核心职责 | 约束与边界 |
|---|---|---|
| **`render_loop`** | • **节拍与按需唤醒**：按 `[ui].fps`（默认 60Hz）驱动，结合 `Store.revision`、活跃动效、光标闪烁相位及 `Toast.expires_at` 判定本拍是否重绘；<br/>• **生命周期接口**：提供 `pause()` / `resume_force_redraw()`（控制暂停绘制与强制全量重绘）；<br/>• **纯渲染离线入口**：暴露 `render_frame(frame, &store, &mut visual_rt, now) -> HitMap` 供 `TestBackend` 直接调用 | 仅持有 `VisualRuntime` 与 `RenderCache` 可变状态；不修改 `AppStore` |
| **`layout`** | 编排 `Welcome` 和 `Workspace` 场景，分配 `Sidebar`、阅读列分界线及输入区的空间。按需挂载即时补全、Queue Pill、居中模态浮层及左上角 `Toast`，并将可交互区域与卡片、会话行的 `Rect` 记录在 `HitMap` 中 | 几何计算与裁剪 |
| **`widgets`** | 封装全部无状态组件与排版渲染器：<br/>• `StarfieldWidget`、`TimelineWidget`（含 `pulldown-cmark` 轻量适配层）、`DividerWidget`、`ComposerWidget`、`ApprovalBarWidget`、`SidebarWidget`、`OverlayWidgets`、`PopupWidgets`、`StatusBar & Toast` | 只读消费状态切片与 `ThemePalette`；通过 `RenderCache` 复用已归档行，不发起 IO |
| **`theme`** | • **语义 Token 体系**：定义前景、次要信息、分割线、`●` 原点、分界线 8 种状态色及 Shell 语义色；<br/>• **终端色深适配**：内置单一深色 Token（纯黑画布）与 256 色自动降级，不提供主题切换；<br/>• **单焦点动效与特效**：执行光标/分界线呼吸互斥仲裁，并封装 `tachyonfx` 淡出转场与 Dim Scrim | 不含任何组件布局逻辑 |

---

## 3. 核心渲染机制设计

### 3.1 `render_loop` 节能调度与时间注入

`render_loop` 将当前时间戳 `now: Instant` 显式注入渲染入口，兼顾“60Hz 动画流畅”、“空闲零功耗”与“测试确定性”，仅在以下任一条件成立时执行 `terminal.draw`：

1. **`store.revision != last_rendered_revision`**：`AppStore` 发生实质状态更新；
2. **连续动画活跃**：
   - `SceneState::Welcome`（开启星河且允许动效）或 `SceneState::Transitioning`（250~350ms 淡出转场）；
   - 活跃任务期（`AgentRunning` / `InlineShellRunning` / `WaitingApproval` 分界线持续呼吸，`Error` / `RunCancelled` 过渡脉冲未结束）；
3. **待机光标翻转点**：`Idle` 态按 `100ms` 步进（`WORKSPACE_CURSOR_STEP_MS`）驱动光标柔和呼吸绘制，其余间隔休眠；
4. **`Toast` 到期时刻到达**：当 `toast` 存在且首次越过 `expires_at` 时触发一帧重绘以消除提示。

### 3.2 Markdown 渲染器与 `RenderCache` 增量缓存

1. **解析与适配方案**：采用 **`pulldown-cmark` + 自研轻量 `ratatui` 适配层 + `unicode-width` 精确折行**：
   - **去框线排版与纯黑画布**：标题、列表、引用（`▌`/`│`）与代码块（极简左侧引导线 `│`）仅使用前景色与语义字符层次，画布底色统一为 `palette.bg`（RGB `0, 0, 0`，256 色环境自动降级）；
   - **88 列 CJK 精准折行与居中阅读栏**：结合 `unicode-width` 按终端实际列宽切分中英文混排文本（默认最大 `88` 列、默认 `center` 居中对齐，支持 `tui.toml` 调整宽度及 `left`/`center` 对齐倾向），避免宽字符行尾溢出截断并与底部 `86` 列居中输入区对齐左脊线；
   - **流式未闭合代码块平滑预览**：模型正在流式吐字且代码块尚未闭合 ```` ``` ```` 时，直接对尾部未闭合块按代码引导线预览，待闭合归档后再定型高亮，消除吐字期间的格式跳变；
   - **代码语法高亮（惰性 `syntect`）**：代码块与 Diff 预览浮层通过独立高亮适配器接入 `syntect`（仅提取前景色 token，保留背景透明，并支持 256 色映射）。`syntect` 语法集在后台线程 / `OnceLock` 惰性初始化，确保首屏欢迎页零等待秒开。
2. **增量行缓存（`RenderCache`）**：
   - **已归档条目缓存**：按 `(TimelineItemId, render_width)` 缓存排版后的 `Vec<Line<'static>>`；窗口 `Resize` 改变宽度或展开/折叠卡片时局部重建；
   - **视口裁剪**：主时间线仅向终端缓冲区写入当前可见视口范围内的行，确保万行长会话下单帧耗时 `< 1ms`。

### 3.3 空间排版细节与边界规则

1. **第 0 行顶行与左上角 `Toast` 共存规则**：
   - 常态下（`Sidebar` 隐藏）：第 0 行右侧渲染低对比度 `Vela (v0.0.1)`，左上角空间承载短暂 `Toast`；
   - `Sidebar` 展开时：左侧栏第 0 行显示可点击的会话和回收站页签，此时触发的 `Toast` 临时叠放在**主内容区第 0 行左上角**（即分割竖线 `│` 右侧紧邻区域），不遮挡左侧栏标题，2.5s 到期后自动消失。
2. **主时间线滚动与视口锁定**：
   - 用户向上翻阅历史后解除自动吸底（`pinned_to_bottom = false`），视口锁定在当前阅读位置，**不额外渲染“回到底部”角标或浮层提示**，保持画布纯净；用户滚回最底端或发出新指令时自动恢复吸底。
3. **输入框自适应高度与溢出滚动**：
   - 欢迎页中央输入保持 `min(68, cols * 75%)` 安全栏与单行居中 ↔ 多行左对齐可逆切换（[welcome_screen.zh.md §3.2](./welcome_screen.zh.md#L94-L103)），工作区在空会话与阅读列外侧保留受安全区遮罩的星河余晖；
   - 主工作区输入栏单行起步随换行自动撑高，最大高度上限为 **`min(10 行, 视口高度 × 30%)`**，超出上限后输入区内部跟随光标垂直滚动，防止大段代码粘贴挤压主时间线；贴边补全支持 `/` 命令、`$` 技能、`@` 文件与 `!` Shell Tab 补全；
   - `WaitingApproval` 期间输入栏原地切换为极简单键确认条（`[y] 允许` · `[n] 拒绝` · `[r] 附言` · `[a] 本会话放行` · `[d] 详情`）。
   - 更详细的空间布局与卡片交互规则见 [interaction.zh.md](./interaction.zh.md)。
4. **单焦点动效律仲裁（`theme`）**：
   - `Idle`：分界线完全静止，输入光标柔和呼吸/跳动；
   - `Thinking` / `Streaming` / `ToolExecuting` / `InlineShellRunning` / `WaitingApproval`：分界线按对应状态色激活居中对称缩短/拉伸呼吸（或脉冲），**输入光标强制静止**（排队打字仅随文字移动不闪烁）。

### 3.4 终端色深降级

- 采用单一内置深色配色（纯黑画布、冷灰白前景、靛青/琥珀强调），**不提供主题切换，也不开放主题相关配置项**。
- **自动色深适配**：运行时探测终端真彩支持（如 `COLORTERM=truecolor`/`24bit`），不支持真彩的环境（如部分 SSH / 旧复用器）自动将 RGB Token 量化映射至 256 色调色板，保证灰度景深与星河微点可读不刺眼。

---

## 4. 离线确定性快照测试方案

基于 `render_frame(frame, &store, &mut visual_rt, now) -> HitMap` 与 `ratatui::backend::TestBackend`，所有视觉与布局逻辑完全脱离真实终端测试：

1. **欢迎页基线快照**：注入固定随机种子与 `now`，校验像素星河字符（`·`、`∙` 与 Braille 微尘）、四档视口密度、单行居中 ↔ 超长 68 列左对齐可逆切换、中央安全区星点亮度衰减、右下角模型状态/未配置提示。
2. 构造 `Idle` / `Thinking` / `Streaming` / `WaitingApproval` / `Error` 各态 `AppStore`，验证分界线与光标动效互斥、侧栏竖线提前收尾、侧栏快捷键与输入区首行对齐、`Toast` 在侧栏展开时的主区左上角偏移，以及输入框 `min(10, 30%)` 的高度上限。
3. **Markdown 与 `HitMap` 一致性测试**：验证 `pulldown-cmark` 适配层的 CJK 88 列折行、去框线代码块、流式未闭合代码块不抖动，以及 `HitMap` 返回区域与 `TestBackend` 渲染坐标完全对齐。
