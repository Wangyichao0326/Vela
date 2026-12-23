#!/bin/sh
# Vela 工程质量门禁：本机与 CI 共用的唯一入口。
#
#   ./scripts/check.sh          # 全部门禁：格式 / 静态检查 / 文档 / 测试
#   ./scripts/check.sh --fast   # 只跑静态门禁，跳过测试
#
# 任一环节失败立即以非零码退出，避免后续环节掩盖首个失败原因。

set -eu

cd "$(dirname "$0")/.."

fast=0
for arg in "$@"; do
    case "$arg" in
        --fast) fast=1 ;;
        *) echo "未知参数: $arg" >&2; exit 2 ;;
    esac
done

step() {
    echo
    echo "== $1 =="
}

step "fmt: cargo fmt --all --check"
cargo fmt --all --check

step "clippy: cargo clippy --workspace --all-targets -- -D warnings"
cargo clippy --workspace --all-targets --quiet -- -D warnings

step "doc: cargo doc --workspace --no-deps (RUSTDOCFLAGS=-D warnings)"
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --quiet

if [ "$fast" -eq 0 ]; then
    step "test: cargo test --workspace --no-fail-fast"
    cargo test --workspace --no-fail-fast
fi

echo
echo "ALL GATES PASSED"
