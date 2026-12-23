cli-help = 用法：vela-tui [选项] [工作区目录]
    { "\u000A" }选项：
      -w, --working-directory <DIR>            工作目录（默认当前目录）
      -c, --continue                   恢复当前工作区最近一次会话
      -r, --resume [SESSION]           按 ID/标题恢复指定会话（省略时恢复最近一次）
      -p, --prompt <TEXT>              非交互执行单条指令并将输出流式打印到标准输出
          --tui-config <FILE>          指定 tui.toml 路径
          --core-config <FILE>         指定 core.toml 路径
          --profile <ID>               指定本次启动的默认 Profile
          --model <PROVIDER/MODEL>     指定本次启动的默认模型路由
          --policy <MODE>              覆盖权限模式（interactive|workspace_auto|full_auto）
          --log-level <LEVEL>          设置日志级别（trace|debug|info|warn|error）
          --session-backend <BACKEND>  指定会话存储后端（sqlite|in_memory）
          --ephemeral                  使用纯内存临时会话（等同 --session-backend in_memory）
          --session-db <PATH>          指定 SQLite 会话数据库路径
          --log-dir <DIR>              指定日志目录
          --lang <en|zh>               设置本次运行的界面语言
          --ignore-config              无视配置文件并使用默认值强行启动
          --rebuild-config             备份全局配置及状态，恢复默认设置并启动
          --check-config               校验配置文件并输出脱敏摘要后退出
          --show-paths                 打印解析后的配置、会话库与日志路径后退出
      -h, --help                       显示帮助
      -V, --version                    显示版本

cli-unknown-argument = 未知参数：{ $argument }

cli-missing-value = { $flag } 缺少参数值

cli-invalid-language = 未知语言「{ $language }」，可选 zh / en
cli-invalid-profile = 无效的 Profile 标识「{ $profile }」
cli-invalid-model = 无效的模型路由「{ $model }」，请使用 provider/model 格式
cli-invalid-policy = 未知权限模式「{ $policy }」，可选 interactive / workspace_auto / full_auto
cli-invalid-log-level = 未知日志级别「{ $level }」，可选 trace / debug / info / warn / error
cli-invalid-session-backend = 未知会话后端「{ $backend }」，可选 sqlite / in_memory
cli-resume-not-found = 未找到可恢复的活跃会话（{ $target }）

cli-core-error = Vela Core 错误：{ $error }
cli-core-config-error = 配置文件错误（{ $error }）
    { "\u000A" }请修复无效配置，或使用 --ignore-config 以默认设置启动。--rebuild-config 会备份并重置全局设置、供应商账号、预设和状态。

cli-paths-header = 当前解析的 Vela 路径：
cli-path-exists = 存在
cli-path-missing = 不存在
cli-path-required = 必需
cli-path-unresolved = 无法解析

cli-check-ok = 配置校验通过：
cli-state-error = 状态错误：{ $error }
cli-input-error = 输入错误：{ $error }
cli-ui-error = 界面错误：{ $error }
cli-io-error = 终端或运行时 I/O 失败：{ $error }
