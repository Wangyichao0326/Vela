# Vela 工程快捷命令。
#
# 门禁逻辑全部落在 scripts/ 下，本文件只做薄封装，
# 以保证「本机 just check」与钩子执行的是同一条命令、同一套阈值。

# 列出所有命令
default:
    @just --list

# 首次 clone 后执行一次：让 git 使用仓库内的 .githooks/（pre-commit + pre-push）
hooks:
    git config --local core.hooksPath .githooks
    @echo "已启用 .githooks/pre-commit（约 1 秒）与 pre-push（含全量测试）"

# 原地格式化
fmt:
    cargo fmt --all

# 全量门禁：格式 + 静态检查 + 文档 + 测试
check:
    ./scripts/check.sh

# 快速门禁：跳过测试，只跑静态检查（pre-commit 默认用它）
check-fast:
    ./scripts/check.sh --fast

# 格式校验（不允许任何 diff）
fmt-check:
    cargo fmt --all --check

# 静态检查（warning 视为错误）
clippy:
    cargo clippy --workspace --all-targets --quiet -- -D warnings

# 文档构建（missing_docs 与断链视为错误）
doc:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps

# 全量测试（单元 + 集成 + e2e）
test:
    cargo test --workspace --no-fail-fast

# 质量债务快照（只读、不阻断，用于看趋势）
metrics:
    ./scripts/metrics.sh

# 构建、打包并安装到 ~/.local/bin/vela（加 --system 则装到 /usr/local）
install *ARGS:
    ./scripts/install.sh {{ARGS}}

# 用 Docker 构建 Linux musl 静态二进制（不依赖宿主 glibc 版本）并放入 npm 暂存目录
build-musl *ARGS:
    ./scripts/build-linux-musl.sh {{ARGS}}

# 生成 @vela-ai-agent/vela 的 npm 包（平台子包 + 主包）；加 --pack 产出 tgz
npm-pack *ARGS:
    node scripts/package-npm.mjs {{ARGS}}

# 一键发版：更新 Cargo.toml 与 Cargo.lock 版本，提交并打 vX.Y.Z 标签（支持 --dry-run / --push）
release *ARGS:
    ./scripts/release.sh {{ARGS}}
