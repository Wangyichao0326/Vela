#!/bin/sh
# Vela 一键构建、打包、安装（Linux / macOS）。
#
#   ./scripts/install.sh                  # 构建并装到 ~/.local/bin/vela，全程不需要 root
#   ./scripts/install.sh --system         # 装到 /usr/local/bin/vela，需要 sudo
#   ./scripts/install.sh --mirror rsproxy # 指定下载源，默认 auto（自动挑最快的）
#   ./scripts/install.sh --uninstall      # 卸载
#
# 常见拦路石都由脚本兜底：Rust 没装、Rust 版本太低、下载慢或断流、缺 C 编译器、
# 磁盘/内存吃紧、没有 Cargo.lock、想离线构建。
#
# 源码是 Rust，但依赖里有 C（rusqlite 内置的 SQLite、rustls 用的 aws-lc），所以需要
# C 编译器：Linux 上是 cc，macOS 上由 Xcode 命令行工具提供（装它要过系统弹窗，
# 脚本只提示不代劳）。cmake / make 只有 aws-lc-sys 走 cmake 回退路径时才用得到，
# 缺了只提醒、不拦路。
#
# 凡是会改动系统或用户环境的动作（sudo 装包、安装 rustup、写 shell 配置、覆盖已有
# 可执行文件）都会先说明后果并征求同意；加 --yes 可预先授权，供无人值守场景一次跑完。
#
# 界面语言跟随系统 locale：中文环境输出中文，其余一律英文。

set -eu

cd "$(dirname "$0")/.."

PKG=vela-tui        # Cargo 包名，也是构建产物的二进制名
APP=vela            # 安装后的命令名
MIN_RUST=1.89.0     # edition 2024 需 1.85；rusqlite 0.43、uuid 1.29、serde-saphyr 3.1 需 1.89
MIN_DISK_GB=6       # release 构建（依赖 + 链接产物）的经验下界

LANG_ZH=0

PREFIX=""
SYSTEM=0
MIRROR=auto
ASSUME_YES=0
PACKAGE=1
OFFLINE=0
JOBS=""
DO_UNINSTALL=0

PLATFORM=""         # linux | macos
ARCH=""
CRATES_MIRROR=""
TMP=""
TARBALL=""
INSTALLED=""

# ---------------------------------------------------------------- 语言

# 系统语言是中文就用中文，其余一律英文。
detect_language() {
    loc=""
    for var in LC_ALL LC_MESSAGES LANG LANGUAGE; do
        eval "value=\${$var:-}"
        if [ -n "$value" ]; then
            loc=$value
            break
        fi
    done
    case "$loc" in
        zh* | *_zh* | *_ZH*) LANG_ZH=1 ;;
        *) LANG_ZH=0 ;;
    esac
}

# m <中文> <English>：按当前语言挑一条文案。
m() {
    if [ "$LANG_ZH" -eq 1 ]; then
        printf '%s' "$1"
    else
        printf '%s' "$2"
    fi
}

# ---------------------------------------------------------------- 输出与交互

step() { printf '\n\033[1;36m==> %s\033[0m\n' "$*"; }
info() { printf '    %s\n' "$*"; }
ok()   { printf '\033[32m  ✓\033[0m %s\n' "$*"; }
warn() { printf '\033[33m  !\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[31m  ✗ %s\033[0m\n' "$*" >&2; exit 1; }

usage() {
    if [ "$LANG_ZH" -eq 1 ]; then
        cat <<'EOF'
用法: ./scripts/install.sh [选项]

选项:
  --prefix <目录>   安装前缀，可执行文件落在 <前缀>/bin，默认 ~/.local
  --system          安装到 /usr/local（等于 --prefix /usr/local 且使用 sudo）
  --mirror <源>     auto（默认）| official | rsproxy | ustc | tuna | off
                    仅在本次构建替换 crates.io 与 rustup 下载源，不改 ~/.cargo/config.toml
  --jobs <N>        并行编译任务数，默认按 CPU 与内存自动决定
  --offline         不联网，只用本地已缓存的依赖与工具链
  --no-package      跳过打包，只构建并安装
  --yes             预授权全部确认（无人值守）；不加时每个破坏性操作都会先询问
  --uninstall       卸载已安装的 vela
  -h, --help        显示本说明
EOF
    else
        cat <<'EOF'
Usage: ./scripts/install.sh [options]

Options:
  --prefix <dir>    install prefix; the binary goes to <dir>/bin, default ~/.local
  --system          install into /usr/local (same as --prefix /usr/local with sudo)
  --mirror <name>   auto (default) | official | rsproxy | ustc | tuna | off
                    replaces crates.io and rustup download sources for this build only;
                    ~/.cargo/config.toml is never modified
  --jobs <N>        parallel compile jobs; defaults to what CPU and memory allow
  --offline         no network; use only cached dependencies and toolchains
  --no-package      skip packaging, only build and install
  --yes             pre-approve every prompt (unattended); without it every
                    destructive action asks first
  --uninstall       remove the installed vela
  -h, --help        show this help
EOF
    fi
}

# 征求同意。默认拒绝；--yes 视为预授权；没有可交互终端时同样拒绝。
confirm() {
    if [ "$ASSUME_YES" -eq 1 ]; then
        info "$(m "--yes 已预授权：$1" "--yes pre-approved: $1")"
        return 0
    fi
    # 只在真终端里提问：stdin 不是终端时（脚本被管道、定时任务、CI 或工具壳调用）
    # 读 /dev/tty 会永远阻塞在等一个不会有人敲的回答上。
    if [ ! -t 0 ] || [ ! -r /dev/tty ]; then
        warn "$(m "当前不是交互式终端，无法确认「$1」。确认无误后加 --yes 重跑。" \
            "Not an interactive terminal, so '$1' cannot be confirmed. Rerun with --yes once you are sure.")"
        return 1
    fi
    printf '    %s [y/N] ' "$1"
    read -r answer </dev/tty || answer=
    case "$answer" in
        [yY] | [yY][eE][sS]) return 0 ;;
        *) return 1 ;;
    esac
}

# 破坏性操作前的统一说明：要做什么、将执行什么命令。
permission_header() {
    if [ "$LANG_ZH" -eq 1 ]; then
        printf '\n  \033[1;33m需要你点头\033[0m：%s\n  将执行：%s\n' "$1" "$2"
    else
        printf '\n  \033[1;33mApproval needed\033[0m: %s\n  Command: %s\n' "$1" "$2"
    fi
}

# 必需动作：拒绝即中止。
require_permission() {
    what=$1
    shift
    permission_header "$what" "$*"
    confirm "$(m "允许执行？" "Allow?")" || die "$(m "已取消：$what" "Cancelled: $what")"
    "$@"
}

# 可选动作：拒绝后由调用方决定如何兜底。
optional_permission() {
    what=$1
    shift
    permission_header "$what" "$*"
    confirm "$(m "允许执行？" "Allow?")" || {
        warn "$(m "已跳过：$what" "Skipped: $what")"
        return 1
    }
    "$@"
}

# 需要 root 的命令统一走这里；sudo 密码会由 sudo 自己在终端里询问。
as_root() {
    if [ "$(id -u)" -eq 0 ]; then
        "$@"
    elif command -v sudo >/dev/null 2>&1; then
        sudo "$@"
    elif command -v doas >/dev/null 2>&1; then
        doas "$@"
    else
        die "$(m "需要 root 权限，但既没有 sudo 也没有 doas：请以 root 手动执行 $*" \
            "Root privileges required, but neither sudo nor doas is available; run as root: $*")"
    fi
}

cleanup() {
    if [ -n "$TMP" ] && [ -d "$TMP" ]; then rm -rf "$TMP"; fi
}
trap cleanup EXIT HUP INT TERM

# ---------------------------------------------------------------- 小工具

# $1 >= $2 时返回 0。
version_ge() {
    awk -v a="$1" -v b="$2" 'BEGIN {
        n = split(a, x, "."); m = split(b, y, ".");
        k = (n > m ? n : m);
        for (i = 1; i <= k; i++) {
            if (x[i] + 0 > y[i] + 0) exit 0;
            if (x[i] + 0 < y[i] + 0) exit 1;
        }
        exit 0;
    }'
}

# 物理内存（GiB），取不到时输出 0。
memory_gb() {
    if [ -r /proc/meminfo ]; then
        awk '/^MemTotal:/ { print int($2 / 1048576) }' /proc/meminfo
    elif [ "$PLATFORM" = macos ]; then
        awk -v bytes="$(sysctl -n hw.memsize 2>/dev/null || printf 0)" \
            'BEGIN { print int(bytes / 1073741824) }'
    else
        printf '0'
    fi
}

# 失败重试：retry 次数 命令...
retry() {
    n=$1
    shift
    i=1
    while :; do
        if "$@"; then return 0; fi
        [ "$i" -ge "$n" ] && return 1
        warn "$(m "第 $i 次失败，2 秒后重试（还剩 $((n - i)) 次）" \
            "Attempt $i failed; retrying in 2s ($((n - i)) left)")"
        sleep 2
        i=$((i + 1))
    done
}

probe_seconds() {  # 打印探测耗时（秒），不可达时返回非 0
    t=$(curl -sS -o /dev/null --connect-timeout 4 --max-time 6 -w '%{time_total}' "$1" 2>/dev/null) || return 1
    [ -n "$t" ] || return 1
    printf '%s' "$t"
}

mirror_index() {
    case "$1" in
        rsproxy) printf '%s' 'sparse+https://rsproxy.cn/index/' ;;
        ustc) printf '%s' 'sparse+https://mirrors.ustc.edu.cn/crates.io-index/' ;;
        tuna) printf '%s' 'sparse+https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/' ;;
    esac
}

mirror_dist() {
    case "$1" in
        rsproxy) printf '%s' 'https://rsproxy.cn' ;;
        ustc) printf '%s' 'https://mirrors.ustc.edu.cn/rust-static' ;;
        tuna) printf '%s' 'https://mirrors.tuna.tsinghua.edu.cn/rustup' ;;
    esac
}

mirror_root() {
    case "$1" in
        rsproxy) printf '%s' 'https://rsproxy.cn/rustup' ;;
        ustc) printf '%s' 'https://mirrors.ustc.edu.cn/rust-static/rustup' ;;
        tuna) printf '%s' 'https://mirrors.tuna.tsinghua.edu.cn/rustup/rustup' ;;
    esac
}

probe_crates() {
    case "$1" in
        official) url='https://index.crates.io/config.json' ;;
        rsproxy) url='https://rsproxy.cn/index/config.json' ;;
        ustc) url='https://mirrors.ustc.edu.cn/crates.io-index/config.json' ;;
        tuna) url='https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/config.json' ;;
    esac
    probe_seconds "$url"
}

# ---------------------------------------------------------------- 环境探测

detect_platform() {
    step "$(m "平台" "Platform")"
    case "$(uname -s)" in
        Linux) PLATFORM=linux ;;
        Darwin) PLATFORM=macos ;;
        *)
            die "$(m "本脚本只支持 Linux 与 macOS（当前：$(uname -s)）。" \
                "This script only supports Linux and macOS (found: $(uname -s)).")"
            ;;
    esac
    case "$(uname -m)" in
        x86_64 | amd64) ARCH=x86_64 ;;
        aarch64 | arm64) ARCH=aarch64 ;;
        armv7l) ARCH=armv7 ;;
        *)
            ARCH=$(uname -m)
            warn "$(m "架构 $ARCH 未经验证，构建可能失败。" "Architecture $ARCH is untested; the build may fail.")"
            ;;
    esac
    if [ "$PLATFORM" = macos ]; then
        info "macOS $(sw_vers -productVersion 2>/dev/null || printf '?'); $ARCH"
    elif [ -r /etc/os-release ]; then
        # shellcheck disable=SC1091
        . /etc/os-release
        info "${PRETTY_NAME:-Linux}; $ARCH"
    else
        info "Linux; $ARCH"
    fi
}

detect_pkg_manager() {
    for pm in apt-get dnf yum pacman zypper apk; do
        if command -v "$pm" >/dev/null 2>&1; then
            printf '%s' "$pm"
            return 0
        fi
    done
    return 1
}

check_resources() {
    step "$(m "磁盘与内存" "Disk and memory")"
    avail_kb=$(df -Pk . | awk 'NR == 2 { print $4 }')
    avail_gb=$((avail_kb / 1024 / 1024))
    if [ "$avail_gb" -lt "$MIN_DISK_GB" ]; then
        die "$(m "磁盘只剩 ${avail_gb} GiB，release 构建至少要 ${MIN_DISK_GB} GiB。清理空间，或用 CARGO_TARGET_DIR 指到更大的分区。" \
            "Only ${avail_gb} GiB free; a release build needs at least ${MIN_DISK_GB} GiB. Free up space or point CARGO_TARGET_DIR at a larger partition.")"
    fi
    info "$(m "可用磁盘 ${avail_gb} GiB" "Free disk: ${avail_gb} GiB")"
    if [ "$avail_gb" -lt $((MIN_DISK_GB * 2)) ]; then
        warn "$(m "余量偏紧，依赖编译产物可能超过 ${MIN_DISK_GB} GiB。" \
            "Space is tight; compiled artifacts may exceed ${MIN_DISK_GB} GiB.")"
    fi
    mem_gb=$(memory_gb)
    if [ "$mem_gb" -gt 0 ]; then
        info "$(m "物理内存 ${mem_gb} GiB" "Physical memory: ${mem_gb} GiB")"
        if [ "$mem_gb" -lt 4 ]; then
            warn "$(m "内存偏小，并行任务数会自动压低；链接阶段若被 OOM 杀掉，用 --jobs 2 重试。" \
                "Memory is small; parallelism will be capped. If linking is OOM-killed, retry with --jobs 2.")"
        fi
    fi
}

# cmake / make 只在 aws-lc-sys 走 cmake 回退路径时才用得到，缺了提醒一句就够，不该拦路。
check_optional_build_tools() {
    optional=""
    for tool in cmake make; do
        command -v "$tool" >/dev/null 2>&1 || optional="$optional $tool"
    done
    if [ -z "$optional" ]; then
        return 0
    fi
    warn "$(m "没有${optional}：默认构建用不到（aws-lc-sys 优先用 cc 直接编译它的 C 代码），只有构建日志抱怨 cmake 时才需要补上。" \
        "Missing${optional}: the default build does not need it (aws-lc-sys compiles its C code with cc first); install it only if the build log complains about cmake.")"
}

# macOS：cc 来自 Xcode 命令行工具（安装时要过系统弹窗，脚本无法代劳）。
ensure_macos_build_tools() {
    # 没装命令行工具时 /usr/bin/cc 这个壳子依然存在，一跑就报错，所以以 xcode-select -p 为准。
    if ! xcode-select -p >/dev/null 2>&1 || ! command -v cc >/dev/null 2>&1; then
        die "$(m "缺少 Xcode 命令行工具（cc 与系统头文件都由它提供）。请先执行 xcode-select --install，装完重跑本脚本。" \
            "Xcode Command Line Tools (which provide cc and the system headers) are missing. Run xcode-select --install, then rerun this script.")"
    fi
    ok "$(m "cc 就位" "cc present")"
    check_optional_build_tools
}

ensure_build_tools() {
    step "$(m "系统构建工具" "System build tools")"
    if [ "$PLATFORM" = macos ]; then
        ensure_macos_build_tools
        return
    fi
    if command -v cc >/dev/null 2>&1; then
        ok "$(m "cc 就位" "cc present")"
        check_optional_build_tools
        return
    fi
    warn "$(m "缺少 cc（内置 SQLite 与 aws-lc 的 C 代码要靠它编译）" \
        "Missing cc (needed to compile the C code in bundled SQLite and aws-lc)")"
    pm=$(detect_pkg_manager || true)
    [ -n "$pm" ] || die "$(m "没有可用的包管理器，请手动安装 C 编译器（cc）后重跑" \
        "No package manager found; please install a C compiler (cc) and rerun")"
    case "$pm" in
        apt-get) pkgs='install -y build-essential' ;;
        dnf | yum) pkgs='install -y gcc gcc-c++ make' ;;
        pacman) pkgs='install --needed --noconfirm base-devel' ;;
        zypper) pkgs='install -y gcc gcc-c++ make' ;;
        apk) pkgs='add --no-cache build-base' ;;
    esac
    # 这里需要按空格拆分参数，故不加引号。
    # shellcheck disable=SC2086
    optional_permission "$(m "用 $pm 安装构建依赖（需要 sudo）" "Install build dependencies with $pm (needs sudo)")" \
        as_root "$pm" $pkgs ||
        die "$(m "缺少 cc，请手动安装后重跑。Debian/Ubuntu 常见原因：先执行 sudo apt-get update。" \
            "cc is still missing. Install it and rerun. On Debian/Ubuntu, run sudo apt-get update first.")"
    command -v cc >/dev/null 2>&1 || die "$(m "安装后仍找不到 cc" "cc is still missing after install")"
    ok "$(m "构建工具已补齐" "Build tools installed")"
    check_optional_build_tools
}

# ---------------------------------------------------------------- 下载源

pick_mirror_automatically() {
    official_t=$(probe_crates official) || official_t=""
    if [ -n "$official_t" ] && awk -v t="$official_t" 'BEGIN { exit !(t <= 1.5) }'; then
        MIRROR=official
        info "$(m "官方源响应 ${official_t}s，够快，不替换源" "Official source responds in ${official_t}s; fast enough, no mirror needed")"
        return
    fi
    if [ -z "$official_t" ]; then
        warn "$(m "官方源探测失败（被墙或断网）" "Official source unreachable (blocked or offline)")"
    else
        warn "$(m "官方源响应 ${official_t}s，偏慢，换更快的镜像" "Official source responds in ${official_t}s; looking for a faster mirror")"
    fi
    best=""
    best_t=""
    for m in rsproxy ustc tuna; do
        t=$(probe_crates "$m") || continue
        if [ -z "$best_t" ] || awk -v a="$t" -v b="$best_t" 'BEGIN { exit !(a < b) }'; then
            best=$m
            best_t=$t
        fi
    done
    if [ -n "$best" ]; then
        MIRROR=$best
        info "$(m "选中镜像 ${best}（${best_t}s）" "Picked mirror $best (${best_t}s)")"
    else
        MIRROR=official
        warn "$(m "镜像都不可达，先用官方源；若构建失败，联网后重跑即可" \
            "No mirror reachable, keeping the official source; rerun once the network is up if the build fails")"
    fi
}

configure_network() {
    step "$(m "网络与下载源" "Network and download sources")"
    if [ "$OFFLINE" -eq 1 ]; then
        info "$(m "离线模式：不探测、不替换任何源" "Offline mode: no probing, no source replacement")"
        return
    fi
    if ! command -v curl >/dev/null 2>&1; then
        warn "$(m "没有 curl，跳过测速，沿用官方源；下载慢时可装好 curl 后加 --mirror rsproxy 重跑" \
            "curl not found, skipping the speed test and keeping the official source; if downloads are slow, install curl and rerun with --mirror rsproxy")"
        return
    fi
    if [ "$MIRROR" = auto ]; then
        pick_mirror_automatically
    fi
    case "$MIRROR" in
        official | off)
            info "$(m "使用官方源：crates.io 与 static.rust-lang.org" "Using official sources: crates.io and static.rust-lang.org")"
            ;;
        rsproxy | ustc | tuna)
            CRATES_MIRROR=$MIRROR
            RUSTUP_DIST_SERVER=$(mirror_dist "$MIRROR")
            RUSTUP_UPDATE_ROOT=$(mirror_root "$MIRROR")
            export RUSTUP_DIST_SERVER RUSTUP_UPDATE_ROOT
            info "$(m "crates 索引：$(mirror_index "$MIRROR")" "crates index: $(mirror_index "$MIRROR")")"
            info "$(m "rustup 下载源：$RUSTUP_DIST_SERVER" "rustup download server: $RUSTUP_DIST_SERVER")"
            info "$(m "只对本次构建生效，不改 ~/.cargo/config.toml" "Applies to this build only; ~/.cargo/config.toml stays untouched")"
            ;;
        *) die "$(m "未知镜像：${MIRROR}（可选 auto|official|rsproxy|ustc|tuna|off）" "Unknown mirror: $MIRROR (choose auto|official|rsproxy|ustc|tuna|off)")" ;;
    esac
}

# ---------------------------------------------------------------- Rust 环境

setup_path() {
    cargo_bin="${CARGO_HOME:-$HOME/.cargo}/bin"
    case ":${PATH}:" in
        *":$cargo_bin:"*) ;;
        *)
            if [ -d "$cargo_bin" ]; then
                PATH="$cargo_bin:$PATH"
                export PATH
                info "$(m "本次运行临时把 $cargo_bin 放到 PATH 前面" "Prepending $cargo_bin to PATH for this run")"
            fi
            ;;
    esac
}

install_rustup() {
    [ "$OFFLINE" -eq 1 ] && die "$(m "离线模式无法安装 rustup，请联网后重跑" "Cannot install rustup offline; rerun with network access")"
    command -v curl >/dev/null 2>&1 || die "$(m "安装 rustup 需要 curl，请先安装 curl" "Installing rustup needs curl; please install curl first")"
    installer="$TMP/rustup-init.sh"
    info "$(m "下载 rustup 安装脚本" "Downloading the rustup installer")"
    if ! curl --proto '=https' --tlsv1.2 -sSf --max-time 60 https://sh.rustup.rs -o "$installer"; then
        warn "$(m "sh.rustup.rs 不可达，改用 rsproxy 的安装脚本" "sh.rustup.rs unreachable, falling back to the rsproxy installer")"
        curl -sSf --max-time 60 https://rsproxy.cn/rustup-init.sh -o "$installer" ||
            die "$(m "rustup 安装脚本下载失败，请检查网络" "Could not download the rustup installer; check your network")"
    fi
    info "$(m "脚本落在 ${installer}，可用 less 查看" "Installer saved to $installer; inspect it with less if you like")"
    require_permission "$(m "安装 rustup 到 $HOME/.cargo 与 $HOME/.rustup（只写用户目录，不动系统包）" \
        "Install rustup into $HOME/.cargo and $HOME/.rustup (user directory only, no system packages touched)")" \
        sh "$installer" -y --profile default --default-toolchain stable --no-modify-path
    setup_path
    ok "$(m "rustup 已安装" "rustup installed")"
}

install_toolchain() {
    [ "$OFFLINE" -eq 1 ] && die "$(m "离线模式无法安装工具链，请联网后重跑" "Cannot install a toolchain offline; rerun with network access")"
    if rustup toolchain list 2>/dev/null | grep -q '^stable'; then
        require_permission "$(m "更新 Rust stable 工具链（写入 ~/.rustup）" "Update the Rust stable toolchain (writes to ~/.rustup)")" \
            rustup update stable
    else
        require_permission "$(m "安装 Rust stable 工具链到 ~/.rustup" "Install the Rust stable toolchain into ~/.rustup")" \
            rustup toolchain install stable --profile default
    fi
}

ensure_rust() {
    step "$(m "Rust 工具链" "Rust toolchain")"
    setup_path
    cur=$(RUSTUP_AUTO_INSTALL=0 rustc --version 2>/dev/null | awk '{ print $2 }' || true)
    if [ -z "$cur" ]; then
        if command -v rustup >/dev/null 2>&1; then
            warn "$(m "rustup 在，但 stable 工具链还没装（或没下载完）" \
                "rustup is present but the stable toolchain is not installed (or incomplete)")"
            install_toolchain
        else
            warn "$(m "没有找到 rustc / rustup" "No rustc / rustup found")"
            install_rustup
        fi
        cur=$(RUSTUP_AUTO_INSTALL=0 rustc --version 2>/dev/null | awk '{ print $2 }' || true)
    fi
    [ -n "$cur" ] || die "$(m "Rust 仍不可用，请检查 ~/.cargo/bin 是否在 PATH 中" \
        "Rust is still unavailable; check that ~/.cargo/bin is on PATH")"
    if ! version_ge "$cur" "$MIN_RUST"; then
        warn "$(m "当前 rustc $cur 低于所需的 $MIN_RUST" "Current rustc $cur is older than the required $MIN_RUST")"
        if command -v rustup >/dev/null 2>&1; then
            install_toolchain
        else
            warn "$(m "这是发行版自带的 rustc，跟不上 edition 2024 的依赖；改装 rustup 管理的工具链（不动系统包）" \
                "This rustc comes from the distro and is too old for the edition 2024 dependencies; installing a rustup-managed toolchain instead (system packages untouched)")"
            install_rustup
        fi
        cur=$(RUSTUP_AUTO_INSTALL=0 rustc --version 2>/dev/null | awk '{ print $2 }' || true)
        version_ge "$cur" "$MIN_RUST" ||
            die "$(m "rustc 仍是 ${cur:-未知}，低于 $MIN_RUST" "rustc is still ${cur:-unknown}, below $MIN_RUST")"
    fi
    ok "$(m "rustc ${cur}（≥ ${MIN_RUST}），cargo $(cargo --version | awk '{ print $2 }')" \
        "rustc $cur (>= $MIN_RUST), cargo $(cargo --version | awk '{ print $2 }')")"
    if [ -n "${RUSTUP_TOOLCHAIN:-}" ]; then
        info "$(m "注意：环境变量 RUSTUP_TOOLCHAIN=$RUSTUP_TOOLCHAIN 会压过 rust-toolchain.toml" \
            "Note: RUSTUP_TOOLCHAIN=$RUSTUP_TOOLCHAIN overrides rust-toolchain.toml")"
    fi
}

# ---------------------------------------------------------------- 构建

choose_jobs() {
    if [ -n "$JOBS" ]; then
        return 0
    fi
    cpus=$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || printf 1)
    mem_gb=$(memory_gb)
    [ "$mem_gb" -gt 0 ] || mem_gb=8
    by_mem=$((mem_gb > 2 ? mem_gb - 1 : 1))
    JOBS=$cpus
    [ "$JOBS" -gt 16 ] && JOBS=16
    [ "$JOBS" -gt "$by_mem" ] && JOBS=$by_mem
    [ "$JOBS" -lt 1 ] && JOBS=1
    info "$(m "并行任务数 ${JOBS}（CPU ${cpus}，内存 ${mem_gb} GiB）" \
        "Parallel jobs: $JOBS (CPUs: $cpus, memory: ${mem_gb} GiB)")"
}

# 统一入口：按需注入镜像配置，不落盘任何 cargo 配置。
cargo_run() {
    if [ -n "$CRATES_MIRROR" ]; then
        CARGO_NET_RETRY=5 CARGO_HTTP_TIMEOUT=60 CARGO_HTTP_MULTIPLEXING=false \
            cargo --config "source.crates-io.replace-with=\"$CRATES_MIRROR\"" \
            --config "source.$CRATES_MIRROR.registry=\"$(mirror_index "$CRATES_MIRROR")\"" "$@"
    else
        CARGO_NET_RETRY=5 CARGO_HTTP_TIMEOUT=60 cargo "$@"
    fi
}

do_build() {
    step "$(m "构建 ${PKG}（release）" "Building $PKG (release)")"
    locked=""
    off=""
    if [ -f Cargo.lock ]; then
        locked=--locked
    else
        warn "$(m "仓库里没有 Cargo.lock，本次不锁定依赖版本" "No Cargo.lock in the repo; dependency versions are not pinned this time")"
    fi
    [ "$OFFLINE" -eq 1 ] && off=--offline
    info "$(m "先拉依赖（失败自动重试 3 次，避免编译到一半断流）" \
        "Fetching dependencies first (up to 3 attempts, so a flaky network does not fail mid-build)")"
    # 只拉当前宿主目标：cargo fetch 默认把 windows / wasm 专用包也一并下载，慢，而且会让 --offline 失效。
    host_target=$(rustc -vV | awk '/^host:/ { print $2 }')
    # shellcheck disable=SC2086
    retry 3 cargo_run fetch $locked $off --target "$host_target" ||
        die "$(m "依赖下载失败。可换源重试：./scripts/install.sh --mirror rsproxy；或检查网络后用 --offline 复用本地缓存。" \
            "Dependency download failed. Retry with another source: ./scripts/install.sh --mirror rsproxy; or reuse the local cache with --offline.")"
    info "$(m "开始编译，首次构建要编译全部依赖，耗时数分钟" \
        "Compiling; the first build compiles every dependency and takes a few minutes")"
    hint_jobs=$((JOBS > 2 ? JOBS / 2 : 1))
    # shellcheck disable=SC2086
    cargo_run build --release -p "$PKG" --bin "$PKG" --jobs "$JOBS" $locked $off ||
        die "$(m "构建失败。若日志里有 'signal: 9' 或 'out of memory'，用 --jobs $hint_jobs 重试；若提到 cmake，装上 cmake 后重试；若是网络错误，换源后重试。" \
            "Build failed. If the log mentions 'signal: 9' or 'out of memory', retry with --jobs $hint_jobs; if it mentions cmake, install cmake and retry; for network errors, switch mirrors and retry.")"
    [ -x "target/release/$PKG" ] ||
        die "$(m "构建结束但没有 target/release/$PKG" "Build finished but target/release/$PKG is missing")"
    ok "$(m "产物：target/release/$PKG" "Artifact: target/release/$PKG")"
}

workspace_version() {
    awk -F'"' '/^\[workspace.package\]/ { f = 1 } f && /^version *=/ { print $2; exit }' Cargo.toml
}

# ---------------------------------------------------------------- 打包

do_package() {
    step "$(m "打包" "Packaging")"
    version=$(workspace_version)
    [ -n "$version" ] || version=0.0.0
    commit=$(git rev-parse --short HEAD 2>/dev/null || printf unknown)
    name="vela-$version-$ARCH-$PLATFORM"
    stage="$TMP/$name"
    mkdir -p "$stage/bin" dist
    cp "target/release/$PKG" "$stage/bin/$APP"
    chmod 755 "$stage/bin/$APP"
    [ -f LICENSE ] && cp LICENSE "$stage/"
    [ -f README.md ] && cp README.md "$stage/"
    cat >"$stage/BUILD-INFO" <<EOF
version: $version
commit: $commit
arch: $ARCH
rustc: $(rustc --version)
built: $(date -u +%Y-%m-%dT%H:%M:%SZ)
EOF
    TARBALL="dist/$name.tar.gz"
    tar -C "$TMP" -czf "$TARBALL" "$name"
    if command -v sha256sum >/dev/null 2>&1; then
        (cd dist && sha256sum "$name.tar.gz" >"$name.tar.gz.sha256")
    elif command -v shasum >/dev/null 2>&1; then
        # macOS 自带 shasum，输出格式与 sha256sum 一致。
        (cd dist && shasum -a 256 "$name.tar.gz" >"$name.tar.gz.sha256")
    fi
    ok "$(m "打包完成：${TARBALL}（$(du -h "$TARBALL" | awk '{ print $1 }')）" \
        "Packaged: $TARBALL ($(du -h "$TARBALL" | awk '{ print $1 }'))")"
}

# ---------------------------------------------------------------- 安装

install_binary() {
    src=$1
    dest=$2
    dir=$(dirname "$dest")
    tmp="$dest.tmp.$$"
    runner=""
    [ "$SYSTEM" -eq 1 ] && runner="as_root"
    # 先写同目录临时文件再 mv 原子替换，避免覆盖正在运行的二进制时触发 ETXTBSY（文本文件忙）。
    $runner mkdir -p "$dir"
    $runner cp "$src" "$tmp" || { $runner rm -f "$tmp"; return 1; }
    $runner chmod 755 "$tmp" || { $runner rm -f "$tmp"; return 1; }
    $runner mv -f "$tmp" "$dest" || { $runner rm -f "$tmp"; return 1; }
}

append_path_line() {
    rc=$1
    line=$2
    if [ -f "$rc" ]; then
        cp "$rc" "$rc.bak-$(date +%Y%m%d%H%M%S)"
    fi
    printf '\n# 由 Vela 的 install.sh 添加\n%s\n' "$line" >>"$rc"
}

maybe_fix_path() {
    bindir=$1
    case ":${PATH}:" in
        *":$bindir:"*)
            ok "$(m "$bindir 已在 PATH 中" "$bindir is already on PATH")"
            return
            ;;
    esac
    warn "$(m "$bindir 不在 PATH 中，新终端里还不能直接敲 $APP" \
        "$bindir is not on PATH, so $APP is not available in new terminals yet")"
    case "${SHELL:-}" in
        *zsh) rc=$HOME/.zshrc ;;
        *bash) rc=$HOME/.bashrc ;;
        *) rc=$HOME/.profile ;;
    esac
    line="export PATH=\"$bindir:\$PATH\""
    if [ -f "$rc" ] && grep -qF "$bindir" "$rc"; then
        info "$(m "$rc 里已经配置过 ${bindir}，重开终端即可" "$rc already mentions $bindir; open a new terminal")"
        return
    fi
    if optional_permission "$(m "把 $bindir 追加到 ${rc}（原文件先备份）" "Append $bindir to $rc (the file is backed up first)")" \
        append_path_line "$rc" "$line"; then
        ok "$(m "已更新 ${rc}，重开终端或执行 . $rc 生效" "Updated $rc; open a new terminal or run . $rc")"
    else
        info "$(m "手动生效：把 $bindir 加到 PATH" "Enable it manually: add $bindir to PATH")"
    fi
}

do_install() {
    step "$(m "安装 $APP" "Installing $APP")"
    src="target/release/$PKG"
    [ -x "$src" ] || die "$(m "没找到构建产物 $src" "Build artifact $src not found")"
    bindir="$PREFIX/bin"
    dest="$bindir/$APP"
    if [ "$SYSTEM" -eq 0 ]; then
        mkdir -p "$bindir" 2>/dev/null ||
            die "$(m "无法创建 ${bindir}（权限不足）。用 --system 安装到系统目录，或用 --prefix 换个可写前缀。" \
                "Cannot create $bindir (permission denied). Use --system for a system-wide install, or a writable --prefix.")"
    fi
    # PATH 里可能早就有另一个同名命令：发行版包、别的工具，或上次装到别的前缀。
    other=$(command -v "$APP" 2>/dev/null || true)
    case "$other" in /*) ;; *) other="" ;; esac
    if [ -n "$other" ] && [ "$other" != "$dest" ] && ! cmp -s "$src" "$other"; then
        warn "$(m "PATH 里已经有另一个 ${APP}：$other" "Another $APP is already on PATH: $other")"
        info "$(m "它和这次要装的文件不同；装完敲 $APP 走哪个，取决于 PATH 顺序。" \
            "It differs from the one being installed; which one wins depends on PATH order.")"
        confirm "$(m "继续把 $APP 装到 ${dest}？" "Continue installing $APP to $dest?")" ||
            die "$(m "已取消。想避开同名命令可换 --prefix，或先移除 $other 后重试。" \
                "Cancelled. To avoid the name clash, use another --prefix or remove $other and retry.")"
    fi
    if [ "$SYSTEM" -eq 1 ] && [ "$(id -u)" -ne 0 ]; then
        command -v sudo >/dev/null 2>&1 || die "$(m "安装到 $bindir 需要 root，但没有 sudo" "Installing into $bindir needs root, but sudo is not available")"
        require_permission "$(m "把 $APP 安装到系统目录 ${bindir}（需要 sudo）" "Install $APP into the system directory $bindir (needs sudo)")" \
            install_binary "$src" "$dest"
    elif [ -e "$dest" ] && cmp -s "$src" "$dest"; then
        ok "$(m "$dest 已是最新，无需覆盖" "$dest is already up to date; nothing to overwrite")"
    elif [ -e "$dest" ]; then
        warn "$(m "$dest 已存在且版本不同，将被覆盖" "$dest exists with different content and will be overwritten")"
        require_permission "$(m "覆盖 $dest" "Overwrite $dest")" install_binary "$src" "$dest"
    else
        install_binary "$src" "$dest"
    fi
    INSTALLED=$dest
    ok "$(m "已安装：$dest" "Installed: $dest")"
    maybe_fix_path "$bindir"
    resolved=$(command -v "$APP" 2>/dev/null || true)
    case "$resolved" in /*) ;; *) resolved="" ;; esac
    if [ -n "$resolved" ] && [ "$resolved" != "$dest" ] && ! cmp -s "$dest" "$resolved"; then
        warn "$(m "照当前 PATH 敲 $APP 会执行 ${resolved}，不是刚装好的 $dest" \
            "With the current PATH, $APP resolves to $resolved, not the freshly installed $dest")"
        info "$(m "把 $bindir 放到 PATH 前面，或移除 $resolved 后重试" \
            "Put $bindir earlier in PATH, or remove $resolved")"
    fi
}

self_check() {
    step "$(m "自检" "Self-check")"
    out=$("$INSTALLED" --version 2>&1 | head -n 1 || true)
    if [ -n "$out" ]; then
        ok "$out"
    else
        warn "$(m "$INSTALLED --version 没有输出，请手动确认" "$INSTALLED --version printed nothing; please verify manually")"
    fi
}

do_uninstall() {
    step "$(m "卸载 $APP" "Uninstalling $APP")"
    dest="$PREFIX/bin/$APP"
    [ -e "$dest" ] || die "$(m "没有找到 $dest" "$dest not found")"
    if [ "$SYSTEM" -eq 1 ] && [ "$(id -u)" -ne 0 ]; then
        require_permission "$(m "删除系统目录里的 ${dest}（需要 sudo）" "Remove $dest from the system directory (needs sudo)")" \
            as_root rm -f "$dest"
    else
        require_permission "$(m "删除 $dest" "Remove $dest")" rm -f "$dest"
    fi
    ok "$(m "已删除 $dest" "Removed $dest")"
    if [ "$PLATFORM" = macos ]; then
        cfgdir="$HOME/Library/Application Support/vela"
    else
        cfgdir="${XDG_CONFIG_HOME:-$HOME/.config}/vela"
    fi
    info "$(m "配置与会话数据没动：$cfgdir 和各工作区的 sessions.db 需要手动清理" \
        "Config and session data are untouched: $cfgdir and each workspace's sessions.db must be cleaned up manually")"
}

# ---------------------------------------------------------------- 主流程

parse_args() {
    while [ $# -gt 0 ]; do
        case "$1" in
            --prefix)
                [ $# -ge 2 ] || die "$(m "--prefix 需要一个目录参数" "--prefix needs a directory argument")"
                PREFIX=$2
                shift 2
                ;;
            --prefix=*) PREFIX=${1#--prefix=}; shift ;;
            --system) SYSTEM=1; shift ;;
            --mirror)
                [ $# -ge 2 ] || die "$(m "--mirror 需要一个参数" "--mirror needs an argument")"
                MIRROR=$2
                shift 2
                ;;
            --mirror=*) MIRROR=${1#--mirror=}; shift ;;
            --jobs)
                [ $# -ge 2 ] || die "$(m "--jobs 需要一个数字" "--jobs needs a number")"
                JOBS=$2
                shift 2
                ;;
            --jobs=*) JOBS=${1#--jobs=}; shift ;;
            --offline) OFFLINE=1; shift ;;
            --no-package) PACKAGE=0; shift ;;
            --yes | -y) ASSUME_YES=1; shift ;;
            --uninstall) DO_UNINSTALL=1; shift ;;
            -h | --help) usage; exit 0 ;;
            *)
                printf "$(m '未知参数: %s\n' 'Unknown option: %s\n')" "$1" >&2
                usage >&2
                exit 2
                ;;
        esac
    done
    case "$JOBS" in
        '') ;;
        *[!0-9]*) die "$(m "--jobs 需要正整数：$JOBS" "--jobs needs a positive integer: $JOBS")" ;;
        *) [ "$JOBS" -ge 1 ] || die "$(m "--jobs 至少为 1" "--jobs must be at least 1")" ;;
    esac
    if [ -z "$PREFIX" ]; then
        if [ "$SYSTEM" -eq 1 ]; then
            PREFIX=/usr/local
        else
            PREFIX=${VELA_PREFIX:-$HOME/.local}
        fi
    fi
    case "$PREFIX" in
        /*) ;;
        *) PREFIX=$PWD/$PREFIX ;;
    esac
}

main() {
    detect_language
    parse_args "$@"
    detect_platform
    if [ "$DO_UNINSTALL" -eq 1 ]; then
        do_uninstall
        return 0
    fi
    TMP=$(mktemp -d)
    check_resources
    ensure_build_tools
    configure_network
    ensure_rust
    choose_jobs
    do_build
    if [ "$PACKAGE" -eq 1 ]; then
        do_package
    fi
    do_install
    self_check
    step "$(m "完成" "Done")"
    info "$(m "命令：$INSTALLED" "Command: $INSTALLED")"
    if [ -n "$TARBALL" ]; then
        info "$(m "安装包：$TARBALL" "Package: $TARBALL")"
    fi
    info "$(m "在项目目录里运行 $APP 开始使用；$APP --help 看参数。" \
        "Run $APP inside the project directory to start; $APP --help lists the options.")"
}

main "$@"
