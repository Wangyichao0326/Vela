#!/bin/sh
# 用 Docker 构建 Linux musl 纯静态 release 二进制，放进 npm 打包暂存目录。
#
# 为什么用 musl 而不是宿主 glibc：Rust std 的 pidfd_spawnp（GLIBC_2.39）与新版 GCC 默认
# C23 编译出的 __isoc23_*（GLIBC_2.38）都会把宿主 glibc 版本烙印进动态二进制，导致老发行版
# 无法启动。musl 静态链接不依赖宿主 libc，可同时跑在 glibc 与 musl 发行版上。
#
# 用法：
#   ./scripts/build-linux-musl.sh                     # 默认 x86_64 -> @vela-ai-agent/vela-linux-x64
#   ./scripts/build-linux-musl.sh --arch arm64        # 在 arm64 宿主上构建 -> @vela-ai-agent/vela-linux-arm64
#   ./scripts/build-linux-musl.sh --rebuild-image     # 强制重建本地 builder 镜像
#
# 产物：<repo>/dist/npm-staging/linux-<arch>/vela（已 strip，权限 0755，供 package-npm.mjs 消费）

set -eu

cd "$(dirname "$0")/.."

ARCH="x86_64"
REBUILD_IMAGE=0
BASE_IMAGE="${VELA_MUSL_BASE_IMAGE:-rust:alpine}"
# 国内本机若拉 Docker Hub 慢/不通，可设置：
#   VELA_MUSL_BASE_IMAGE=docker.m.daocloud.io/library/rust:alpine VELA_APK_MIRROR=mirrors.aliyun.com ./scripts/build-linux-musl.sh
APK_MIRROR="${VELA_APK_MIRROR:-}"
IMAGE="vela-musl-builder:local"

while [ $# -gt 0 ]; do
    case "$1" in
        -h | --help)
            sed -n '2,13p' "$0"
            exit 0
            ;;
        --arch)
            [ $# -ge 2 ] || { echo "--arch 需要一个参数（x86_64 或 arm64）" >&2; exit 2; }
            ARCH="$2"
            shift 2
            ;;
        --arch=*)
            ARCH="${1#--arch=}"
            shift
            ;;
        --rebuild-image)
            REBUILD_IMAGE=1
            shift
            ;;
        x86_64 | amd64 | x64 | arm64 | aarch64)
            ARCH="$1"
            shift
            ;;
        *)
            echo "未知参数: $1" >&2
            exit 2
            ;;
    esac
done

case "$ARCH" in
    x86_64 | amd64 | x64)
        NPM_ARCH="x64"
        RUST_TARGET="x86_64-unknown-linux-musl"
        RUSTUP_TRIPLE="x86_64-unknown-linux-musl"
        ;;
    arm64 | aarch64)
        NPM_ARCH="arm64"
        RUST_TARGET="aarch64-unknown-linux-musl"
        RUSTUP_TRIPLE="aarch64-unknown-linux-musl"
        ;;
    *)
        echo "未知架构: $ARCH（支持 x86_64 / arm64）" >&2
        exit 2
        ;;
esac

if ! command -v docker >/dev/null 2>&1; then
    echo "找不到 docker：本脚本用 Docker 提供 musl C/C++ 工具链，避免污染宿主环境。" >&2
    exit 1
fi

# 仓库 rust-toolchain.toml 写的是 channel = "stable"，若让容器内 rustup 自行解析会联网更新
# 工具链（且非 root 容器内写不进 /usr/local/rustup）。显式从镜像里取出已安装的 toolchain 名。
image_toolchain() {
    docker run --rm "$IMAGE" sh -c \
        'basename "$(ls -d /usr/local/rustup/toolchains/*'"${RUSTUP_TRIPLE}"' | head -n 1)"'
}

if [ "$REBUILD_IMAGE" -eq 1 ] || ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
    echo "==> 构建本地 musl builder 镜像 ($IMAGE，基于 $BASE_IMAGE)"
    docker build -t "$IMAGE" - <<EOF
FROM $BASE_IMAGE
ARG APK_MIRROR="$APK_MIRROR"
RUN if [ -n "\$APK_MIRROR" ]; then \
        sed -i "s#dl-cdn.alpinelinux.org#\$APK_MIRROR#g" /etc/apk/repositories; \
    fi \
 && apk add --no-cache build-base perl cmake make
EOF
fi

TOOLCHAIN="$(image_toolchain)"
if [ -z "$TOOLCHAIN" ]; then
    echo "无法在镜像 $IMAGE 中找到 $RUSTUP_TRIPLE 对应的 Rust toolchain" >&2
    exit 1
fi

# 提前以当前用户创建目录：若让 Docker daemon 自动创建 bind-mount 目录，属主会变成 root。
CACHE_DIR="$PWD/dist/.cache/musl-$ARCH"
mkdir -p "$CACHE_DIR/cargo" "$CACHE_DIR/target"

LOCK_FLAG=""
[ -f Cargo.lock ] && LOCK_FLAG="--locked"

echo "==> 编译 $RUST_TARGET (toolchain: $TOOLCHAIN)"
# 源码只读挂载（:ro），增量缓存放在 dist/.cache 下，不触碰本机 target/ 与 Cargo.lock。
docker run --rm --user "$(id -u):$(id -g)" \
    -e HOME=/tmp \
    -e CARGO_HOME=/cargo \
    -e RUSTUP_HOME=/usr/local/rustup \
    -e RUSTUP_TOOLCHAIN="$TOOLCHAIN" \
    -e CARGO_TARGET_DIR=/target \
    -e CARGO_PROFILE_RELEASE_STRIP=symbols \
    -v "$PWD:/src:ro" \
    -v "$CACHE_DIR/cargo:/cargo" \
    -v "$CACHE_DIR/target:/target" \
    -w /src \
    "$IMAGE" \
    cargo build --release $LOCK_FLAG -p vela-tui --target "$RUST_TARGET"

STAGE_DIR="$PWD/dist/npm-staging/linux-$NPM_ARCH"
mkdir -p "$STAGE_DIR"
cp "$CACHE_DIR/target/$RUST_TARGET/release/vela-tui" "$STAGE_DIR/vela"
chmod 755 "$STAGE_DIR/vela"

echo "==> 完成: $STAGE_DIR/vela ($(du -h "$STAGE_DIR/vela" | cut -f1))"
# 用 readelf 校验无动态库依赖（不要用 Alpine 的 ldd 脚本，它对 static-pie 会误报 loader 路径）
if readelf -d "$STAGE_DIR/vela" 2>/dev/null | grep -q NEEDED; then
    echo "错误：产物仍包含动态链接库依赖（NEEDED），不是纯静态二进制。" >&2
    exit 1
fi
echo "    已确认 100% 静态链接（无 NEEDED 项），可直接放入 npm 包。"
