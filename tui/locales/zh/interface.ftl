sessions-tab = 会话
session-trash-tab = 回收站
session-sidebar-new = 新建
session-sidebar-tips = 提示：
composer-clear = 清空输入
session-sidebar-delete = 删除
session-sidebar-purge = 彻底删除
session-sidebar-close = 关闭
session-age-seconds = { $count }秒
session-age-minutes = { $count }分
session-age-hours = { $count }时
session-age-days = { $count }天
session-trash-loading = 正在加载回收站…
session-trash-empty = 回收站为空
session-trash-unavailable = 加载失败，点击重试
session-trash-just-now = 刚刚
session-trash-minutes = { $count } 分钟前
session-trash-hours = { $count } 小时前
session-trash-days = { $count } 天前
session-restore-action = 恢复
session-purge-action = 彻底删除
session-purge-warning = 此会话及全部历史将永久删除。
session-empty-trash-button = 清空…
session-empty-trash = 清空回收站
session-empty-trash-count = 将删除 { $count } 个会话。
session-empty-trash-warning = 会话及其历史将被永久删除。
session-action-cancel = 取消
session-action-help = ↑↓ 选择 · Enter 确认 · Esc 取消
session-action-warning-short = 无法撤销
session-draft-discard = 丢弃会话
session-draft-warning = 此会话尚未保存，丢弃后无法恢复。
session-select-after-trash = 请选择会话

sessions-empty = 当前工作区暂无会话

mode-interactive = 交互模式

mode-workspace-auto = 工作区自动

mode-full-auto = 全自动

policy-picker-title = 权限模式

effort-off = 关闭

effort-minimal = 最低

effort-low = 低

effort-medium = 中

effort-high = 高
effort-xhigh = 超高

effort-max = 最高

model-required = 输入 /model 添加模型
provider-required = 输入 /provider 添加供应商

model-switch-tab = 切换模型
model-providers-tab = 管理供应商
model-search-models = 搜索模型或供应商
model-search-providers = 搜索供应商
model-providers-configured = 已配置 { $count } 家
model-providers-empty = 尚未配置供应商
model-providers-no-matches = 没有匹配的供应商

model-config-add = 用 /provider 添加供应商和模型，或编辑 providers.toml

model-config-reload = 执行 /reload 后，用 /model 选择模型

model-no-matches = 暂无匹配模型
model-empty = 尚未配置模型
model-picker-help = ↑↓ 浏览 · Space 角色 · Enter/Esc 关闭
model-picker-effort-help = ↑↓ 浏览 · Space 角色 · → 思考强度 · Enter/Esc 关闭
model-picker-empty-help = → 配置模型 · Enter/Esc 关闭
model-picker-close-help = Enter/Esc 关闭
model-role-title = 模型 / 选择角色
model-role-manager = 🧠 设为 Manager
model-role-worker = ✋ 设为 Worker
model-role-clear-worker = ✋ 取消 Worker
model-role-unset = 未选择
model-role-off = 未启用
model-role-effort-auto = 自动
model-role-effort-auto-hint = Worker 思考强度由 Manager 调用时自主决定
model-role-manager-required = 请至少保留一个 Manager（主模型）
model-role-tool-calling-required = { $model } 不支持工具调用，不能设为 { $role }
model-hybrid-saved = 已更新 Worker，下一轮对话生效
model-providers-help = ↑↓ 选择 · → 打开 · Del 移除 · ← 返回
model-providers-busy-help = ↑↓ 选择 · ← 返回
picker-help = ↑↓ 选择 · → 确认 · ← 返回
model-choice-help = ↑↓ 选择 · Enter/→ 确认 · Esc/← 返回
model-form-help = Tab 切换字段 · ←→ 光标 · Esc 返回
model-multiselect-help = ↑↓ 选择 · Space 勾选 · Ctrl+A 全选 · → 确认 · ← 返回
model-multiselect-selected-help = ↑↓ 选择 · Space 勾选 · Ctrl+A 全选 · → 确认保存 ({ $count }) · ← 返回
model-pending-help = 测试中 · ← 取消测试
model-manage-title = 模型 / 管理供应商和模型
model-provider-manage-title = 模型 / 供应商
model-provider-one = 1 个模型
model-provider-count = { $count } 个模型
model-provider-title = 模型 / 管理 / 添加供应商
model-add-title = 模型 / 管理 / 添加模型
model-probe-title = 模型 / 管理 / 测试连通性
model-remove-title = 模型 / 管理 / 移除供应商
model-thinking-title = 模型 / 思考强度
model-saved-title = 模型 / 已保存
model-discard-title = 放弃未保存的修改？
model-add-provider = + 添加供应商
model-add-models = 添加模型
model-test = 测试连通性
model-remove = 移除供应商
model-no-test-models = 请先为该供应商添加模型
model-custom-provider = 自定义供应商…
model-adapter-unavailable = 适配器暂不可用
model-provider-name = 供应商名称
model-protocol-auto = 自动 ({ $protocol })
model-protocol = 接口类型
model-base-url = Base URL
model-auth = 认证方式
model-auth-none = 无
model-auth-env = 环境变量
model-auth-inline = 直接输入 API Key
model-auth-oauth = 浏览器登录（OAuth）
model-presets-oauth-section = OAuth 登录
model-presets-api-section = API 接入
model-oauth-preset-openai = OpenAI · ChatGPT 订阅
model-oauth-preset-openrouter = OpenRouter · 浏览器登录
model-oauth-preset-xai = xAI · Grok 订阅（设备码）
model-oauth-preset-kimi-cn = Kimi Code · 国内版订阅（设备码）
model-oauth-preset-kimi-global = Kimi Code · 国际版订阅（设备码）
model-oauth-preset-copilot = GitHub Copilot · 订阅（设备码）
model-oauth-account = 账号槽位
model-oauth-start = 打开浏览器登录
model-oauth-reauth = 重新登录
model-oauth-status-connected = ✓ 已登录（{ $account }）
model-oauth-storage-openai = 凭据将保存到同级 auth.toml（权限 0600），并自动刷新。
model-oauth-storage-openrouter = 浏览器授权后会回填生成的 API Key 到当前表单，保存后生效。
model-oauth-storage-device = 令牌将保存到同级 auth.toml（权限 0600），并自动刷新。
model-oauth-storage-copilot = GitHub 与 Copilot 会话令牌将保存到同级 auth.toml（权限 0600），并自动换取刷新。
model-oauth-unofficial-notice = 提示：此登录属于社区/非官方合作方式，内置公开 CLI/扩展 client_id。
model-oauth-client-id-env = 可通过环境变量覆盖 client_id：{ $env }
model-oauth-title = 浏览器登录
model-oauth-starting = 正在启动 OAuth 登录…
model-oauth-waiting-browser = 已打开浏览器，完成授权后将自动返回。
model-oauth-listening = 正在监听 { $uri }
model-oauth-waiting-tip = 若浏览器停留在错误页或未自动跳转，可复制链接或改用手动粘贴回调 URL。
model-oauth-waiting-manual = 请在浏览器打开登录链接完成授权，再将完整回调 URL 粘贴到下方。
model-oauth-device-opened = 已打开浏览器，请在页面中确认以下授权码。
model-oauth-device-manual = 请在浏览器打开验证链接，并输入以下授权码。
model-oauth-device-code = 授权码：{ $code }
model-oauth-device-url = 验证链接：{ $url }
model-oauth-device-waiting = 正在等待授权（约 { $minutes } 分钟后过期）…
model-oauth-copy-code = 复制授权码
model-oauth-code-copied = 已将授权码复制到剪贴板。
model-oauth-callback = 回调 URL
model-oauth-callback-detected = 已检测到授权码，按 Enter 立即提交。
model-oauth-callback-error-detected = 回调 URL 中包含授权错误，按 Enter 查看详情。
model-oauth-open-browser = 重新打开浏览器
model-oauth-copy-url = 复制登录链接
model-oauth-manual-mode = 手动粘贴回调 URL…
model-oauth-reopened = 已尝试在浏览器重新打开登录链接。
model-oauth-copied = 已将登录链接复制到剪贴板。
model-oauth-submit-callback = 提交回调 URL
model-oauth-cancel = 取消登录
model-oauth-cancelled = 已取消登录。
model-oauth-callback-required = 请粘贴授权完成后的完整回调 URL。
model-oauth-help = o 打开浏览器 · c 复制链接 · p 手动粘贴 · Esc 取消
model-oauth-device-help = o 打开浏览器 · c 复制授权码 · u 复制链接 · Esc 取消
model-oauth-callback-help = Enter 提交 · Tab 切换字段 · ←→ 移动光标 · Esc 取消
model-oauth-connected = ✓ 已登录账号（{ $account }），保存供应商即可完成配置。
model-oauth-openrouter-ready = ✓ 已获取 OpenRouter API Key，保存供应商即可完成配置。
model-oauth-openrouter-base-url = OpenRouter 浏览器登录仅允许使用基础地址 https://openrouter.ai/api/v1。
model-oauth-required = 请先完成浏览器登录，再保存供应商。
model-oauth-failed = 登录失败：{ $error }
model-env-name = 环境变量名
model-key = API Key
model-key-storage = 保存时会将 API Key 写入用户配置文件（明文）。
model-key-required = 请输入 API Key。
model-save-provider-and-models = 保存并选择模型
model-save-provider = 保存供应商
model-back = 返回
model-custom-model = 自定义模型…
model-select-all = [{ $mark }] 全选 ({ $count })
model-provider-selected = { $provider } · 已选 { $count } 个
model-select-required = 请先勾选至少一个模型（Space 勾选，Ctrl+A 全选）。
model-already-added = 已添加
model-save-selected = 添加所选模型（{ $count }）
model-id = 模型 ID
model-display-name = 显示名称（可选）
model-context-window = 上下文窗口（可选）
model-tool-calling = 支持工具调用
model-image-input = 图片输入
model-thinking-support = 支持思考
model-yes = 是
model-no = 否
model-save-model = 保存模型
model-effort-default = 默认
model-effort-provider-default = 默认（跟随服务商）
picker-current = 当前
model-start-test = 开始测试
model-retry = 重试
model-pick-replacement = 选择替代模型
model-replacement-required = 请先选择替代模型
model-confirm-remove = 确认移除
model-return-picker = 返回模型选择
model-select-added = 选择已添加模型
model-add-more = 继续添加模型
model-continue-editing = 继续编辑
model-discard = 放弃修改
model-probe-cost = 将向该模型发送简短请求，可能产生 API 费用。
model-remove-summary-one = 移除 { $provider } · 1 个模型
model-remove-summary = 移除 { $provider } · { $models } 个模型
model-remove-impact = 移除 { $provider } · { $models } 个模型 · { $profiles } 个受影响 Profile
model-removes-current = 当前模型：{ $model }
model-saving = 正在保存配置…
model-testing = 正在测试连通性…
model-test-cancelled = 已取消测试
model-config-unavailable = 模型配置尚未加载，请稍后重试。
model-catalog-update = 更新供应商和模型预设
model-catalog-updated = 模型目录已更新。
model-catalog-title = 预设目录
model-catalog-counts = { $providers } 家供应商 · { $models } 个模型
model-catalog-updating = 正在检查预设更新…
model-catalog-error = 已保留可用预设。{ $error }
model-catalog-local = 当前使用本地预设
model-catalog-just-checked = 刚刚检查过
model-catalog-checked = { $minutes } 分钟前检查过
model-catalog-builtin = 内置
model-catalog-published = 已签名
model-catalog-remote = models.dev
model-catalog-user = 用户预设
model-catalog-deprecated = 已弃用
model-catalog-unavailable = 模型目录尚未加载，请稍后重试。
model-invalid-context = 上下文窗口必须是正整数。
model-save-error = 保存配置失败：{ $error }
model-thinking-saved = 已更新思考强度
model-test-success = 连通成功（{ $ms } 毫秒）
model-test-auth-error = 认证失败，请检查凭据。
model-test-not-found = 未找到接口或模型。
model-test-rate-limit = 已达到供应商请求频率限制。
model-test-timeout = 连接超时。
model-test-request-error = 请求失败，请检查接口地址、模型和供应商状态。

command-palette = 命令面板

completion-empty = (无匹配项)
completion-open-file = 打开文件

help-title = 命令与快捷键

close-overlay = ← / Esc 关闭

detail-approval = 待审批参数详情

detail-approval-title = 审批详情 · { $tool }

detail-approval-body = 风险等级：{ $risk }
    原因：{ $reason }
    会话放行范围：{ $scope }
    参数摘要：
    { $args }

approval-allow = 允许

approval-deny = 拒绝

approval-session = 本会话: { $scope }

approval-session-short = 本会话

approval-note = 附言

approval-details = 详情

approval-note-prompt = 拒绝原因：

approval-note-hint = Enter 提交  ·  Esc 返回

approval-modal-close = ← / Esc 返回

queue-next = ⏳ #{ $count } · { $preview } · 即将执行

queue-paused = ⏸ 已暂停 #{ $count } · { $preview }

queue-resume = [Enter] 继续

queue-clear = [x] 清空

timeline-user = 你

timeline-truncated = (输出因达到长度上限而截断)

timeline-run-duration = 用时 { $duration }
timeline-run-tps = { $tps } tok/s
timeline-run-cost-split = { $total } (主 { $main } + 子 { $child })
timeline-run-cache = 缓存 { $rate }%
timeline-run-cache-write = 写缓存 { $tokens }
timeline-run-reasoning = 思考 { $tokens } ({ $rate }%)
timeline-run-reasoning-no-ratio = 思考 { $tokens }

timeline-thought = 思考

timeline-web-search = 联网搜索
timeline-web-open = 打开网页
timeline-web-find = 页内查找
timeline-web-running = 进行中
timeline-web-sources = 引用来源
timeline-web-done = 已完成
timeline-web-failed = 失败
timeline-web-incomplete = 未完成
timeline-web-more = 另有 { $count } 项
timeline-thinking = 思考中

timeline-tool = 工具

timeline-tool-preparing = { $tool }（准备参数…）

timeline-running = 运行中

timeline-delegate-waiting = 等待启动
timeline-delegate-step = 第 { $step } 步 · { $phase }
timeline-delegate-writing = 生成中

timeline-worker-repeat = { $label } ×{ $count }
timeline-worker-task = 任务
timeline-worker-group-summary = 并行任务  已结束 { $finished }/{ $total }
timeline-worker-step = 第 { $step } 步
timeline-worker-tools = { $count } 次工具
timeline-worker-tokens = { $tokens } token
timeline-worker-active-more = 另有 { $count } 个进行中
timeline-worker-failed = 子任务失败
timeline-worker-op-read = 读取
timeline-worker-op-search = 搜索
timeline-worker-op-list = 列出
timeline-worker-op-context = 上下文
timeline-worker-op-edit = 编辑
timeline-worker-op-workspace = 工作区
timeline-worker-op-page = 分页

timeline-tool-cancelled = 已取消

timeline-tool-done = 已完成
timeline-tool-partial = 部分完成
timeline-tool-ops = 项操作
timeline-tool-committed = 已提交
timeline-tool-uncommitted = 未提交
timeline-tool-unknown = 状态未知
timeline-tool-verify = 重试前请先检查文件
timeline-tool-entries = 项
timeline-tool-files = 个文件
timeline-tool-hits = 处匹配
timeline-tool-lines = 行
timeline-tool-incomplete = 扫描未完成
timeline-tool-skipped = 已跳过
timeline-tool-binary = 非文本
timeline-tool-unavailable = 不可用
timeline-tool-continued = 有续页
timeline-tool-limit = 达到采集上限
timeline-tool-preview = 预览受限
timeline-tool-failed = 失败
timeline-tool-next = 下一行
timeline-tool-error = 失败
timeline-tool-advisory = 提示

timeline-tool-command = 命令
timeline-tool-output = 输出
timeline-tool-expand = 查看详情
timeline-tool-collapse = 收起详情

timeline-diff-empty = 内容未变更
timeline-diff-expand = 展开差异
timeline-diff-collapse = 收起差异

shell-password-prompt = sudo 密码：

timeline-shell-exit = 退出 { $code } · { $duration }

timeline-shell-signal = 信号

timeline-shell-cancelled = 已取消 · { $duration }

timeline-shell-failed = 启动失败：{ $error }

timeline-shell-omitted = … 省略较早 { $count } 行（双击展开浮层）
