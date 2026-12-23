model-choose = 请使用 /model 添加或选择模型

model-profile-required = 请在 core.toml 中为此模型配置 Profile，再执行 /reload

model-switched = 已切换模型：{ $provider } · { $model }

command-busy = 当前任务运行中，请先按 Esc / Ctrl+C 中断后再操作

policy-invalid = 请选择 interactive、workspace auto 或 full auto

session-no-match = 未找到匹配会话「{ $query }」

background-queue-start = 后台会话「{ $session }」已开始执行排队指令

language-unknown = 未知语言「{ $language }」，可选 zh / en

language-selected = 界面语言：中文（zh）

language-config = 已恢复使用 tui.toml 的界面语言

mouse-invalid = 无效参数「{ $value }」，可选 on / off

mouse-enabled = 已开启终端鼠标捕获

mouse-disabled = 已关闭终端鼠标捕获（可直接划词复制）

command-unknown = 未知命令 /{ $name }，输入 /help 查看可用命令

load-sessions-failed = 加载会话列表失败：{ $error }

load-presets-failed = 加载供应商预设失败，{ $error }
load-models-failed = 加载模型或 Profile 失败：{ $error }

core-reloaded = 内核配置已重载 (rev { $revision })

core-reload-failed = 内核配置重载失败：{ $error }

session-delete-failed = 删除会话失败：{ $error }
session-peer-active = 此会话正在另一个终端运行，当前只读。任务结束后可继续，或用 /new 开始新会话。
session-trash-busy = 会话正在运行，结束后可移入回收站
session-trashed = 已移入回收站，可在回收站恢复
session-restored = 会话已恢复
session-restored-to-root = 原文件夹不可用，会话已恢复到根目录
session-purged = 会话已彻底删除
session-draft-discarded = 已移除未保存的会话
session-action-pending = 正在处理此会话，请稍候
session-trash-load-failed = 加载回收站失败：{ $error }
session-restore-failed = 恢复会话失败：{ $error }
session-purge-failed = 彻底删除会话失败：{ $error }
session-trash-cleared = 已彻底删除 { $count } 个会话。
session-trash-clear-partial = 成功 { $count } 个，失败 { $failed } 个。{ $error }

command-start-failed = 命令启动失败：{ $error }

config-warning = 配置告警：{ $error }

tui-reloaded-with-warning = tui.toml 已重载（{ $error }）

tui-reloaded = tui.toml 已热重载

tui-reload-failed = tui.toml 重载失败，已保留原配置：{ $error }

run-failed = 运行失败

run-failed-detail = 运行失败：{ $error }

run-interrupted = 本轮运行已中断

context-summary = 上下文压缩摘要：{ $summary }

request-failed = 请求失败：{ $error }

request-invalid = 请求无效：{ $error }

request-shutdown = Vela 正在关闭：{ $error }

request-session-busy = 会话正在执行任务：{ $error }

request-session-missing = 找不到会话：{ $error }

request-profile-missing = 找不到 Profile：{ $error }

request-approval-missing = 审批已不可用：{ $error }

request-approval-scope = 审批范围无效：{ $error }
selection-copy = 复制
selection-copied = 已复制 { $count } 个字符
selection-sent = 已向终端发送复制请求
path-unavailable = 文件或目录不存在，或没有访问权限
path-restricted = Vela 不允许直接打开此类文件或目录
path-open-failed = 系统无法打开此路径，请检查默认应用
selection-failed = 复制失败，请尝试 Shift + 拖选或 /mouse off
paste-failed = 无法读取本机剪贴板，请检查剪贴板内容或使用终端粘贴文本
paste-invalid-file = 无法读取所选文件或图片格式无效，未插入附件
paste-image-too-large = 每张图片最多 5 MiB、3200 万像素，每条消息图片合计最多 10 MiB
paste-image-model = 当前模型未启用图片输入，请切换模型或配置 input_modalities
paste-prompt-only = 请在普通消息中粘贴图片或文件
session-resume-empty = 当前工作区没有可恢复的历史会话。
