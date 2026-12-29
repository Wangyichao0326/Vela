#!/bin/sh
# Vela 一键发版脚本：
#   1. 校验工作区干净、版本号合法、tag 不存在
#   2. 更新根目录 Cargo.toml 中 [workspace.package] 的 version
#   3. 同步更新 Cargo.lock（确保 CI 的 cargo build --locked 通过）
#   4. 提交 chore(release): vX.Y.Z 并创建附注标签 vX.Y.Z
#   5. 默认不推送（打印推送命令）；传 --push 时自动推送分支与 tag
#
# 用法：
#   ./scripts/release.sh 0.2.0                 # 改版本 + 更新 Cargo.lock + commit + tag
#   ./scripts/release.sh v0.2.0 --dry-run      # 仅演练，不改动仓库
#   ./scripts/release.sh 0.2.0 --push          # 完成并推送（优先 remote github，否则 origin）
#   ./scripts/release.sh 0.2.0 --push --remote origin

set -eu

cd "$(dirname "$0")/.."

usage() {
    echo "用法: $0 <version> [--dry-run] [--push] [--remote <name>]" >&2
    exit 2
}

raw_version=""
dry_run=0
do_push=0
remote=""

while [ "$#" -gt 0 ]; do
    case "$1" in
        --dry-run)
            dry_run=1
            shift
            ;;
        --push)
            do_push=1
            shift
            ;;
        --remote)
            if [ "$#" -lt 2 ]; then
                echo "错误: --remote 缺少参数" >&2
                usage
            fi
            remote="$2"
            shift 2
            ;;
        --remote=*)
            remote="${1#--remote=}"
            shift
            ;;
        -h|--help)
            usage
            ;;
        -*)
            echo "错误: 未知参数: $1" >&2
            usage
            ;;
        *)
            if [ -n "$raw_version" ]; then
                echo "错误: 多余参数: $1" >&2
                usage
            fi
            raw_version="$1"
            shift
            ;;
    esac
done

[ -n "$raw_version" ] || usage

# 允许传入 0.2.0 或 v0.2.0，统一去掉 v 前缀
version="${raw_version#v}"
case "$version" in
    *[!0-9A-Za-z.+-]*|"")
        echo "错误: 非法 semver 版本号: $raw_version" >&2
        exit 1
        ;;
esac
if ! printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$'; then
    echo "错误: 非法 semver 版本号: $raw_version（期望如 0.2.0 或 0.2.0-beta.1）" >&2
    exit 1
fi

tag="v${version}"

if [ -z "$remote" ]; then
    if git remote get-url github >/dev/null 2>&1; then
        remote="github"
    else
        remote="origin"
    fi
fi

# 读取 Cargo.toml 中 [workspace.package] 的当前版本
current_version="$(awk '
    /^\[workspace\.package\]/ { in_sec=1; next }
    /^\[/ { in_sec=0 }
    in_sec && /^version[[:space:]]*=/ {
        val=$0
        sub(/^[^"]*"/, "", val)
        sub(/".*$/, "", val)
        print val
        exit
    }
' Cargo.toml)"

if [ -z "$current_version" ]; then
    echo "错误: 无法在 Cargo.toml 的 [workspace.package] 中读取 version" >&2
    exit 1
fi

if [ "$current_version" = "$version" ]; then
    echo "错误: 当前版本已经是 $version" >&2
    exit 1
fi

if git rev-parse -q --verify "refs/tags/${tag}" >/dev/null 2>&1; then
    echo "错误: 标签 ${tag} 已存在" >&2
    exit 1
fi

branch="$(git rev-parse --abbrev-ref HEAD)"
if [ "$branch" = "HEAD" ]; then
    echo "错误: 当前处于 detached HEAD 状态，请先切换到目标分支" >&2
    exit 1
fi

# 只要求已跟踪文件与暂存区干净；未跟踪文件仅提示，不阻断
if ! git diff --quiet || ! git diff --cached --quiet; then
    echo "错误: 工作区存在未提交的修改，请先提交或暂存（git status 查看）" >&2
    exit 1
fi

echo "准备发版: ${current_version} -> ${version} (分支: ${branch}, 标签: ${tag}, 远端: ${remote})"

if [ "$dry_run" -eq 1 ]; then
    echo "[dry-run] 将更新 Cargo.toml [workspace.package] version = \"${version}\""
    echo "[dry-run] 将执行 cargo update --offline --workspace 同步 Cargo.lock"
    echo "[dry-run] 将执行 git add Cargo.toml Cargo.lock && git commit -m \"chore(release): ${tag}\""
    echo "[dry-run] 将执行 git tag -a \"${tag}\" -m \"${tag}\""
    if [ "$do_push" -eq 1 ]; then
        echo "[dry-run] 将执行 git push \"${remote}\" \"${branch}\" \"${tag}\""
    else
        echo "[dry-run] 完成后可运行: git push ${remote} ${branch} ${tag}"
    fi
    exit 0
fi

# 仅替换 [workspace.package] 段内的 version 行，避免误改依赖版本
tmp_toml="$(mktemp "${TMPDIR:-/tmp}/vela-cargo-toml.XXXXXX")"
trap 'rm -f "$tmp_toml"' EXIT

awk -v new_ver="$version" '
    /^\[workspace\.package\]/ { in_sec=1; print; next }
    /^\[/ { in_sec=0; print; next }
    in_sec && !done && /^version[[:space:]]*=/ {
        print "version = \"" new_ver "\""
        done=1
        next
    }
    { print }
    END { if (!done) exit 3 }
' Cargo.toml > "$tmp_toml"

mv "$tmp_toml" Cargo.toml

# 离线同步 Cargo.lock 中各 workspace crate 版本，保证 CI 的 --locked 构建通过
cargo update --offline --workspace

# 校验 Cargo.lock 确实已同步到新版本
if ! git diff -- Cargo.lock | grep -q "^+version = \"${version}\""; then
    echo "错误: Cargo.lock 未更新到 ${version}，请检查 cargo update 输出" >&2
    exit 1
fi

git add Cargo.toml Cargo.lock
git commit -m "chore(release): ${tag}"
git tag -a "${tag}" -m "${tag}"

echo
echo "已完成发版准备: ${tag}"
if [ "$do_push" -eq 1 ]; then
    echo "正在推送到 ${remote} ..."
    git push "${remote}" "${branch}" "${tag}"
    echo "已推送 ${branch} 和 ${tag} 到 ${remote}。"
else
    echo "下一步推送（触发 GitHub Actions Release npm）："
    echo "  git push ${remote} ${branch} ${tag}"
fi
