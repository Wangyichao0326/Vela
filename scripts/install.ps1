<#
.SYNOPSIS
    Vela 一键构建、打包、安装脚本（Windows）。

.DESCRIPTION
    在 Windows 上完成 Vela 的源码构建、打包、安装、自检与卸载：
      .\scripts\install.ps1                  # 构建并装到 %LOCALAPPDATA%\Vela\bin\vela.exe，无需管理员权限
      .\scripts\install.ps1 -System          # 装到 %ProgramFiles%\Vela\bin\vela.exe，需要管理员权限
      .\scripts\install.ps1 -Mirror rsproxy  # 指定下载源，默认 auto（自动挑最快的）
      .\scripts\install.ps1 -Uninstall       # 卸载

    常见拦路石由脚本兜底：MSVC 构建工具检测、PowerShell 7 提醒、Rust 缺失或版本过低、
    下载慢或断流、磁盘/内存检查、没有 Cargo.lock、离线构建、以及正在运行时的文件占用。

    凡是会改动系统或用户环境的动作（winget 装依赖、安装 rustup、修改 PATH、覆盖已有
    可执行文件）都会先说明后果并征求同意；加 -Yes 可预先授权，供无人值守场景一次跑完。

    界面语言跟随系统区域设置：中文环境输出中文，其余一律英文。
#>

[CmdletBinding()]
param(
    [string]$Prefix = "",
    [switch]$System,
    [ValidateSet("auto", "official", "rsproxy", "ustc", "tuna", "off")]
    [string]$Mirror = "auto",
    [int]$Jobs = 0,
    [switch]$Offline,
    [switch]$NoPackage,
    [Alias("y")]
    [switch]$Yes,
    [switch]$Uninstall,
    [Alias("h")]
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# 切换到仓库根目录（scripts 的上一级）
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Set-Location $RepoRoot

$Pkg = "vela-tui"
$App = "vela"
$AppExe = "vela.exe"
$MinRust = [version]"1.89.0"
$MinDiskGb = 6

$script:LangZh = $false
$script:Arch = ""
$script:CratesMirror = ""
$script:TempDir = ""
$script:ZipPath = ""
$script:InstalledPath = ""

# ---------------------------------------------------------------- 语言

function Detect-Language {
    $culture = [System.Globalization.CultureInfo]::CurrentUICulture.Name
    if ([string]::IsNullOrWhiteSpace($culture)) {
        $culture = (Get-Culture).Name
    }
    $script:LangZh = ($culture -like "zh*")
}

function M {
    param([string]$Zh, [string]$En)
    if ($script:LangZh) { return $Zh }
    return $En
}

# ---------------------------------------------------------------- 输出与交互

function Write-Step {
    param([string]$Message)
    Write-Host ""
    Write-Host "==> $Message" -ForegroundColor Cyan
}

function Write-Info {
    param([string]$Message)
    Write-Host "    $Message"
}

function Write-Ok {
    param([string]$Message)
    Write-Host "  [OK] " -ForegroundColor Green -NoNewline
    Write-Host $Message
}

function Write-Warn {
    param([string]$Message)
    Write-Host "  [!] " -ForegroundColor Yellow -NoNewline
    Write-Host $Message
}

function Stop-WithError {
    param([string]$Message)
    Write-Host "  [X] " -ForegroundColor Red -NoNewline
    Write-Host $Message
    exit 1
}

function Show-Usage {
    if ($script:LangZh) {
        @"
用法: .\scripts\install.ps1 [选项]

选项:
  -Prefix <目录>    安装前缀，可执行文件落在 <前缀>\bin\vela.exe，
                    默认 %LOCALAPPDATA%\Vela
  -System           安装到 %ProgramFiles%\Vela（需要以管理员身份运行）
  -Mirror <源>      auto（默认）| official | rsproxy | ustc | tuna | off
                    仅在本次构建替换 crates.io 与 rustup 下载源，不改 ~/.cargo/config.toml
  -Jobs <N>         并行编译任务数，默认按 CPU 与内存自动决定
  -Offline          不联网，只用本地已缓存的依赖与工具链
  -NoPackage        跳过打包，只构建并安装
  -Yes, -y          预授权全部确认（无人值守）；不加时每个破坏性操作都会先询问
  -Uninstall        卸载已安装的 vela.exe
  -Help, -h         显示本说明
"@
    } else {
        @"
Usage: .\scripts\install.ps1 [options]

Options:
  -Prefix <dir>     install prefix; binary goes to <dir>\bin\vela.exe,
                    default %LOCALAPPDATA%\Vela
  -System           install into %ProgramFiles%\Vela (requires Administrator)
  -Mirror <name>    auto (default) | official | rsproxy | ustc | tuna | off
                    replaces crates.io and rustup download sources for this build only;
                    ~/.cargo/config.toml is never modified
  -Jobs <N>         parallel compile jobs; defaults to what CPU and memory allow
  -Offline          no network; use only cached dependencies and toolchains
  -NoPackage        skip packaging, only build and install
  -Yes, -y          pre-approve every prompt (unattended); without it every
                    destructive action asks first
  -Uninstall        remove the installed vela.exe
  -Help, -h         show this help
"@
    }
}

function Confirm-Action {
    param([string]$Prompt)
    if ($Yes) {
        Write-Info (M "-Yes 已预授权：$Prompt" "-Yes pre-approved: $Prompt")
        return $true
    }
    if (-not [Environment]::UserInteractive -or [Console]::IsInputRedirected) {
        Write-Warn (M "当前不是交互式终端，无法确认「$Prompt」。确认无误后加 -Yes 重跑。" `
            "Not an interactive terminal, so '$Prompt' cannot be confirmed. Rerun with -Yes once you are sure.")
        return $false
    }
    $ans = Read-Host "    $Prompt [y/N]"
    return ($ans -match '^(y|yes)$')
}

function Show-PermissionHeader {
    param([string]$What, [string]$Command)
    Write-Host ""
    if ($script:LangZh) {
        Write-Host "  需要你点头" -ForegroundColor Yellow -NoNewline
        Write-Host "：$What"
        Write-Host "  将执行：$Command"
    } else {
        Write-Host "  Approval needed" -ForegroundColor Yellow -NoNewline
        Write-Host ": $What"
        Write-Host "  Command: $Command"
    }
}

function Request-Permission {
    param(
        [string]$What,
        [string]$CommandDesc,
        [scriptblock]$Action
    )
    Show-PermissionHeader $What $CommandDesc
    if (-not (Confirm-Action (M "允许执行？" "Allow?"))) {
        Stop-WithError (M "已取消：$What" "Cancelled: $What")
    }
    & $Action
}

function Request-OptionalPermission {
    param(
        [string]$What,
        [string]$CommandDesc,
        [scriptblock]$Action
    )
    Show-PermissionHeader $What $CommandDesc
    if (-not (Confirm-Action (M "允许执行？" "Allow?"))) {
        Write-Warn (M "已跳过：$What" "Skipped: $What")
        return $false
    }
    & $Action
    return $true
}

function Test-IsAdmin {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Cleanup-Temp {
    if ($script:TempDir -and (Test-Path $script:TempDir)) {
        Remove-Item -Path $script:TempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

# ---------------------------------------------------------------- 小工具

function Get-MemoryGb {
    try {
        $bytes = (Get-CimInstance -ClassName Win32_ComputerSystem).TotalPhysicalMemory
        return [int][math]::Floor($bytes / 1GB)
    } catch {
        return 0
    }
}

function Invoke-WithRetry {
    param(
        [int]$MaxAttempts,
        [scriptblock]$Action
    )
    for ($i = 1; $i -le $MaxAttempts; $i++) {
        & $Action
        if ($LASTEXITCODE -eq 0) { return $true }
        if ($i -ge $MaxAttempts) { return $false }
        $left = $MaxAttempts - $i
        Write-Warn (M "第 $i 次失败，2 秒后重试（还剩 $left 次）" `
            "Attempt $i failed; retrying in 2s ($left left)")
        Start-Sleep -Seconds 2
    }
    return $false
}

function Measure-UrlSeconds {
    param([string]$Url)
    try {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        $req = [System.Net.HttpWebRequest]::Create($Url)
        $req.Method = "HEAD"
        $req.Timeout = 4000
        $req.ReadWriteTimeout = 4000
        $req.UserAgent = "vela-installer"
        $resp = $req.GetResponse()
        $resp.Close()
        $sw.Stop()
        return [math]::Round($sw.Elapsed.TotalSeconds, 3)
    } catch {
        # 部分镜像不支持 HEAD，回退用 curl.exe 探测
        if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
            try {
                $t = & curl.exe -sS -o NUL --connect-timeout 4 --max-time 6 -w "%{time_total}" $Url 2>$null
                if ($LASTEXITCODE -eq 0 -and $t) {
                    return [double]$t
                }
            } catch {
                return $null
            }
        }
        return $null
    }
}

function Get-MirrorIndex {
    param([string]$Name)
    switch ($Name) {
        "rsproxy" { return "sparse+https://rsproxy.cn/index/" }
        "ustc"    { return "sparse+https://mirrors.ustc.edu.cn/crates.io-index/" }
        "tuna"    { return "sparse+https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/" }
    }
}

function Get-MirrorDist {
    param([string]$Name)
    switch ($Name) {
        "rsproxy" { return "https://rsproxy.cn" }
        "ustc"    { return "https://mirrors.ustc.edu.cn/rust-static" }
        "tuna"    { return "https://mirrors.tuna.tsinghua.edu.cn/rustup" }
    }
}

function Get-MirrorRoot {
    param([string]$Name)
    switch ($Name) {
        "rsproxy" { return "https://rsproxy.cn/rustup" }
        "ustc"    { return "https://mirrors.ustc.edu.cn/rust-static/rustup" }
        "tuna"    { return "https://mirrors.tuna.tsinghua.edu.cn/rustup/rustup" }
    }
}

function Measure-CratesMirror {
    param([string]$Name)
    switch ($Name) {
        "official" { $url = "https://index.crates.io/config.json" }
        "rsproxy"  { $url = "https://rsproxy.cn/index/config.json" }
        "ustc"     { $url = "https://mirrors.ustc.edu.cn/crates.io-index/config.json" }
        "tuna"     { $url = "https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/config.json" }
    }
    return Measure-UrlSeconds $url
}

# ---------------------------------------------------------------- 环境探测

function Detect-Platform {
    Write-Step (M "平台" "Platform")
    $archRaw = $env:PROCESSOR_ARCHITEW6432
    if ([string]::IsNullOrWhiteSpace($archRaw)) {
        $archRaw = $env:PROCESSOR_ARCHITECTURE
    }
    switch ($archRaw) {
        "AMD64" { $script:Arch = "x86_64" }
        "ARM64" { $script:Arch = "aarch64" }
        default {
            $script:Arch = $archRaw
            Write-Warn (M "架构 $($script:Arch) 未经验证，构建可能失败。" `
                "Architecture $($script:Arch) is untested; the build may fail.")
        }
    }
    $osCaption = "Windows"
    try {
        $osInfo = Get-CimInstance -ClassName Win32_OperatingSystem
        $osCaption = "$($osInfo.Caption) ($($osInfo.Version))"
    } catch { }
    Write-Info "$osCaption; $($script:Arch)"
}

function Check-Resources {
    Write-Step (M "磁盘与内存" "Disk and memory")
    $targetCheckPath = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { $RepoRoot }
    $qualifier = Split-Path -Path $targetCheckPath -Qualifier
    $driveName = $qualifier.TrimEnd(':')
    $drive = Get-PSDrive -Name $driveName -ErrorAction SilentlyContinue
    if ($drive -and $null -ne $drive.Free) {
        $availGb = [int][math]::Floor($drive.Free / 1GB)
        if ($availGb -lt $MinDiskGb) {
            Stop-WithError (M "磁盘 ${driveName}: 只剩 ${availGb} GiB，release 构建至少要 ${MinDiskGb} GiB。清理空间，或用 `$env:CARGO_TARGET_DIR 指到更大的分区。" `
                "Only ${availGb} GiB free on ${driveName}:; a release build needs at least ${MinDiskGb} GiB. Free up space or set CARGO_TARGET_DIR to a larger drive.")
        }
        Write-Info (M "可用磁盘（${driveName}:）${availGb} GiB" "Free disk (${driveName}:): ${availGb} GiB")
        if ($availGb -lt ($MinDiskGb * 2)) {
            Write-Warn (M "余量偏紧，依赖编译产物可能超过 ${MinDiskGb} GiB。" `
                "Space is tight; compiled artifacts may exceed ${MinDiskGb} GiB.")
        }
    }
    $memGb = Get-MemoryGb
    if ($memGb -gt 0) {
        Write-Info (M "物理内存 ${memGb} GiB" "Physical memory: ${memGb} GiB")
        if ($memGb -lt 4) {
            Write-Warn (M "内存偏小，并行任务数会自动压低；链接阶段若内存不足，用 -Jobs 2 重试。" `
                "Memory is small; parallelism will be capped. If linking runs out of memory, retry with -Jobs 2.")
        }
    }
}

function Find-MsvcTools {
    if (Get-Command cl.exe -ErrorAction SilentlyContinue) {
        return $true
    }
    $pf86 = ${env:ProgramFiles(x86)}
    if (-not $pf86) { $pf86 = $env:ProgramFiles }
    $vswhere = Join-Path $pf86 "Microsoft Visual Studio\Installer\vswhere.exe"
    if (Test-Path $vswhere) {
        $comp = if ($script:Arch -eq "aarch64") {
            "Microsoft.VisualStudio.Component.VC.Tools.ARM64"
        } else {
            "Microsoft.VisualStudio.Component.VC.Tools.x86.x64"
        }
        $vsPath = & $vswhere -latest -products * -requires $comp -property installationPath 2>$null
        if ($vsPath) {
            return $true
        }
    }
    return $false
}

function Check-OptionalBuildTools {
    $missing = @()
    foreach ($tool in @("cmake", "nasm")) {
        if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
            $missing += $tool
        }
    }
    if ($missing.Count -gt 0) {
        $list = $missing -join " "
        Write-Warn (M "没有 ${list}：默认构建一般用不到，只有 aws-lc-sys 构建日志抱怨 cmake/nasm 时才需要补上。" `
            "Missing ${list}: usually not needed for the default build; install only if aws-lc-sys complains about cmake or nasm.")
    }

    if (-not (Get-Command pwsh -ErrorAction SilentlyContinue)) {
        Write-Warn (M "未检测到 PowerShell 7（pwsh.exe）：Vela 在 Windows 下内置的 shell 工具仅支持 PowerShell 7（不支持旧版 Windows PowerShell 5.1）。" `
            "PowerShell 7 (pwsh.exe) not found: Vela's built-in shell tool requires PowerShell 7 on Windows (Windows PowerShell 5.1 is not supported).")
        if (-not $Offline -and (Get-Command winget -ErrorAction SilentlyContinue)) {
            $null = Request-OptionalPermission `
                (M "用 winget 安装 PowerShell 7（Microsoft.PowerShell）" "Install PowerShell 7 via winget (Microsoft.PowerShell)") `
                "winget install --id Microsoft.PowerShell -e --accept-package-agreements --accept-source-agreements" {
                & winget install --id Microsoft.PowerShell -e --accept-package-agreements --accept-source-agreements
                if ($LASTEXITCODE -eq 0) {
                    Write-Ok (M "PowerShell 7 已安装" "PowerShell 7 installed")
                } else {
                    Write-Warn (M "PowerShell 7 安装未完成，可稍后手动执行：winget install Microsoft.PowerShell" `
                        "PowerShell 7 install did not complete; run manually later: winget install Microsoft.PowerShell")
                }
            }
        } else {
            Write-Info (M "可稍后执行：winget install Microsoft.PowerShell" "Install later with: winget install Microsoft.PowerShell")
        }
    } else {
        Write-Ok (M "PowerShell 7 (pwsh) 就位" "PowerShell 7 (pwsh) present")
    }
}

function Ensure-BuildTools {
    Write-Step (M "系统构建工具" "System build tools")
    if (Find-MsvcTools) {
        Write-Ok (M "MSVC C++ 构建工具就位" "MSVC C++ build tools present")
        Check-OptionalBuildTools
        return
    }

    Write-Warn (M "缺少 MSVC C++ 构建工具（内置 SQLite 与 aws-lc 编译及最终链接需要 cl.exe / link.exe 与 Windows SDK）" `
        "Missing MSVC C++ Build Tools (cl.exe, link.exe, and Windows SDK are needed for bundled SQLite, aws-lc, and linking)")

    if ($Offline) {
        Stop-WithError (M "离线模式无法安装 MSVC 构建工具，请先安装 Visual Studio Build Tools（勾选「使用 C++ 的桌面开发」）后重跑。" `
            "Cannot install MSVC Build Tools offline; install Visual Studio Build Tools (Desktop development with C++) and rerun.")
    }

    if (-not (Get-Command winget -ErrorAction SilentlyContinue)) {
        Stop-WithError (M "未找到 winget。请手动下载安装 Visual Studio Build Tools（勾选「使用 C++ 的桌面开发」工作负载）后重跑：https://visualstudio.microsoft.com/visual-cpp-build-tools/" `
            "winget not found. Install Visual Studio Build Tools with the 'Desktop development with C++' workload and rerun: https://visualstudio.microsoft.com/visual-cpp-build-tools/")
    }

    $wingetArgs = @(
        "install", "--id", "Microsoft.VisualStudio.2022.BuildTools", "-e",
        "--accept-package-agreements", "--accept-source-agreements",
        "--override", "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
    )
    $installed = Request-OptionalPermission `
        (M "用 winget 安装 Visual Studio 2022 Build Tools（C++ 桌面开发，体积约数 GB）" `
            "Install Visual Studio 2022 Build Tools (Desktop development with C++, several GB) via winget") `
        ("winget " + ($wingetArgs -join " ")) {
        & winget @wingetArgs
        if ($LASTEXITCODE -ne 0) {
            Stop-WithError (M "MSVC 构建工具安装失败（退出码 $LASTEXITCODE）。请手动安装后重跑。" `
                "MSVC Build Tools installation failed (exit code $LASTEXITCODE). Install manually and rerun.")
        }
    }

    if (-not $installed -or -not (Find-MsvcTools)) {
        Stop-WithError (M "仍未检测到 MSVC 构建工具，请安装完成后重跑。" `
            "MSVC Build Tools still not detected; finish installation and rerun.")
    }
    Write-Ok (M "MSVC C++ 构建工具已补齐" "MSVC C++ Build Tools installed")
    Check-OptionalBuildTools
}

# ---------------------------------------------------------------- 下载源

function Pick-MirrorAutomatically {
    $officialT = Measure-CratesMirror "official"
    if ($null -ne $officialT -and $officialT -le 1.5) {
        $script:Mirror = "official"
        Write-Info (M "官方源响应 ${officialT}s，够快，不替换源" "Official source responds in ${officialT}s; fast enough, no mirror needed")
        return
    }
    if ($null -eq $officialT) {
        Write-Warn (M "官方源探测失败（被墙或断网）" "Official source unreachable (blocked or offline)")
    } else {
        Write-Warn (M "官方源响应 ${officialT}s，偏慢，换更快的镜像" "Official source responds in ${officialT}s; looking for a faster mirror")
    }

    $best = $null
    $bestT = $null
    foreach ($mName in @("rsproxy", "ustc", "tuna")) {
        $t = Measure-CratesMirror $mName
        if ($null -eq $t) { continue }
        if ($null -eq $bestT -or $t -lt $bestT) {
            $best = $mName
            $bestT = $t
        }
    }
    if ($best) {
        $script:Mirror = $best
        Write-Info (M "选中镜像 ${best}（${bestT}s）" "Picked mirror $best (${bestT}s)")
    } else {
        $script:Mirror = "official"
        Write-Warn (M "镜像都不可达，先用官方源；若构建失败，联网后重跑即可" `
            "No mirror reachable, keeping the official source; rerun once the network is up if the build fails")
    }
}

function Configure-Network {
    Write-Step (M "网络与下载源" "Network and download sources")
    if ($Offline) {
        Write-Info (M "离线模式：不探测、不替换任何源" "Offline mode: no probing, no source replacement")
        return
    }
    if ($Mirror -eq "auto") {
        Pick-MirrorAutomatically
    }
    switch ($Mirror) {
        { $_ -in @("official", "off") } {
            Write-Info (M "使用官方源：crates.io 与 static.rust-lang.org" "Using official sources: crates.io and static.rust-lang.org")
        }
        { $_ -in @("rsproxy", "ustc", "tuna") } {
            $script:CratesMirror = $Mirror
            $env:RUSTUP_DIST_SERVER = Get-MirrorDist $Mirror
            $env:RUSTUP_UPDATE_ROOT = Get-MirrorRoot $Mirror
            Write-Info (M "crates 索引：$(Get-MirrorIndex $Mirror)" "crates index: $(Get-MirrorIndex $Mirror)")
            Write-Info (M "rustup 下载源：$($env:RUSTUP_DIST_SERVER)" "rustup download server: $($env:RUSTUP_DIST_SERVER)")
            Write-Info (M "只对本次构建生效，不改 ~/.cargo/config.toml" "Applies to this build only; ~/.cargo/config.toml stays untouched")
        }
    }
}

# ---------------------------------------------------------------- Rust 环境

function Setup-CargoPath {
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
    $cargoBin = Join-Path $cargoHome "bin"
    if (Test-Path $cargoBin) {
        $parts = $env:PATH -split ';'
        if ($parts -notcontains $cargoBin) {
            $env:PATH = "$cargoBin;$($env:PATH)"
            Write-Info (M "本次运行临时把 $cargoBin 放到 PATH 前面" "Prepending $cargoBin to PATH for this run")
        }
    }
}

function Install-Rustup {
    if ($Offline) {
        Stop-WithError (M "离线模式无法安装 rustup，请联网后重跑" "Cannot install rustup offline; rerun with network access")
    }
    $installer = Join-Path $script:TempDir "rustup-init.exe"
    $archWin = if ($script:Arch -eq "aarch64") { "aarch64" } else { "x86_64" }
    $officialUrl = "https://win.rustup.rs/$archWin"
    $mirrorUrl = "https://rsproxy.cn/rustup/dist/${archWin}-pc-windows-msvc/rustup-init.exe"

    Write-Info (M "下载 rustup-init.exe" "Downloading rustup-init.exe")
    $downloaded = $false
    try {
        Invoke-WebRequest -Uri $officialUrl -OutFile $installer -UseBasicParsing -TimeoutSec 60
        $downloaded = $true
    } catch {
        Write-Warn (M "win.rustup.rs 不可达，改用 rsproxy 下载" "win.rustup.rs unreachable, falling back to rsproxy")
        try {
            Invoke-WebRequest -Uri $mirrorUrl -OutFile $installer -UseBasicParsing -TimeoutSec 60
            $downloaded = $true
        } catch {
            $downloaded = $false
        }
    }
    if (-not $downloaded -or -not (Test-Path $installer)) {
        Stop-WithError (M "rustup-init.exe 下载失败，请检查网络" "Could not download rustup-init.exe; check your network")
    }

    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
    $rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE ".rustup" }

    Request-Permission `
        (M "安装 rustup 到 $cargoHome 与 $rustupHome（只写用户目录，不动系统设置）" `
            "Install rustup into $cargoHome and $rustupHome (user directory only)") `
        "$installer -y --profile default --default-toolchain stable --no-modify-path" {
        & $installer -y --profile default --default-toolchain stable --no-modify-path
        if ($LASTEXITCODE -ne 0) {
            Stop-WithError (M "rustup 安装失败（退出码 $LASTEXITCODE）" "rustup installation failed (exit code $LASTEXITCODE)")
        }
    }
    Setup-CargoPath
    Write-Ok (M "rustup 已安装" "rustup installed")
}

function Install-Toolchain {
    if ($Offline) {
        Stop-WithError (M "离线模式无法安装工具链，请联网后重跑" "Cannot install a toolchain offline; rerun with network access")
    }
    $list = & rustup toolchain list 2>$null
    if ($list -match '^stable') {
        Request-Permission `
            (M "更新 Rust stable 工具链" "Update the Rust stable toolchain") `
            "rustup update stable" {
            & rustup update stable
            if ($LASTEXITCODE -ne 0) { Stop-WithError (M "rustup update 失败" "rustup update failed") }
        }
    } else {
        Request-Permission `
            (M "安装 Rust stable 工具链" "Install the Rust stable toolchain") `
            "rustup toolchain install stable --profile default" {
            & rustup toolchain install stable --profile default
            if ($LASTEXITCODE -ne 0) { Stop-WithError (M "工具链安装失败" "Toolchain install failed") }
        }
    }
}

function Get-RustcVersion {
    $prevAuto = $env:RUSTUP_AUTO_INSTALL
    $env:RUSTUP_AUTO_INSTALL = "0"
    try {
        $verOut = & rustc --version 2>$null
        if ($LASTEXITCODE -eq 0 -and $verOut -match 'rustc\s+(\d+\.\d+\.\d+)') {
            return [version]$Matches[1]
        }
    } catch { }
    finally {
        $env:RUSTUP_AUTO_INSTALL = $prevAuto
    }
    return $null
}

function Ensure-Rust {
    Write-Step (M "Rust 工具链" "Rust toolchain")
    Setup-CargoPath
    $cur = Get-RustcVersion
    if (-not $cur) {
        if (Get-Command rustup -ErrorAction SilentlyContinue) {
            Write-Warn (M "rustup 在，但 stable 工具链还没装（或没下载完）" `
                "rustup is present but the stable toolchain is not installed (or incomplete)")
            Install-Toolchain
        } else {
            Write-Warn (M "没有找到 rustc / rustup" "No rustc / rustup found")
            Install-Rustup
        }
        $cur = Get-RustcVersion
    }
    if (-not $cur) {
        Stop-WithError (M "Rust 仍不可用，请检查 %USERPROFILE%\.cargo\bin 是否在 PATH 中" `
            "Rust is still unavailable; check that %USERPROFILE%\.cargo\bin is on PATH")
    }
    if ($cur -lt $MinRust) {
        Write-Warn (M "当前 rustc $cur 低于所需的 $MinRust" "Current rustc $cur is older than the required $MinRust")
        if (Get-Command rustup -ErrorAction SilentlyContinue) {
            Install-Toolchain
        } else {
            Install-Rustup
        }
        $cur = Get-RustcVersion
        if (-not $cur -or $cur -lt $MinRust) {
            $curTextZh = if ($cur) { "$cur" } else { "未知" }
            $curTextEn = if ($cur) { "$cur" } else { "unknown" }
            Stop-WithError (M "rustc 仍是 $curTextZh，低于 $MinRust" "rustc is still $curTextEn, below $MinRust")
        }
    }
    $cargoVer = (& cargo --version 2>$null) -replace '^cargo\s+(\S+).*', '$1'
    Write-Ok (M "rustc $cur（>= $MinRust），cargo $cargoVer" "rustc $cur (>= $MinRust), cargo $cargoVer")
    if ($env:RUSTUP_TOOLCHAIN) {
        Write-Info (M "注意：环境变量 RUSTUP_TOOLCHAIN=$($env:RUSTUP_TOOLCHAIN) 会压过 rust-toolchain.toml" `
            "Note: RUSTUP_TOOLCHAIN=$($env:RUSTUP_TOOLCHAIN) overrides rust-toolchain.toml")
    }
}

# ---------------------------------------------------------------- 构建

function Select-Jobs {
    if ($script:Jobs -gt 0) { return }
    $cpus = [int]($env:NUMBER_OF_PROCESSORS)
    if ($cpus -lt 1) { $cpus = 1 }
    $memGb = Get-MemoryGb
    if ($memGb -le 0) { $memGb = 8 }
    $byMem = if ($memGb -gt 2) { $memGb - 1 } else { 1 }
    $j = $cpus
    if ($j -gt 16) { $j = 16 }
    if ($j -gt $byMem) { $j = $byMem }
    if ($j -lt 1) { $j = 1 }
    $script:Jobs = $j
    Write-Info (M "并行任务数 $j（CPU $cpus，内存 ${memGb} GiB）" `
        "Parallel jobs: $j (CPUs: $cpus, memory: ${memGb} GiB)")
}

function Invoke-Cargo {
    param([string[]]$CargoArgs)
    $prevRetry = $env:CARGO_NET_RETRY
    $prevTimeout = $env:CARGO_HTTP_TIMEOUT
    $prevMux = $env:CARGO_HTTP_MULTIPLEXING
    try {
        $env:CARGO_NET_RETRY = "5"
        $env:CARGO_HTTP_TIMEOUT = "60"
        if ($script:CratesMirror) {
            $env:CARGO_HTTP_MULTIPLEXING = "false"
            $idx = Get-MirrorIndex $script:CratesMirror
            $cfgArgs = @(
                "--config", "source.crates-io.replace-with=`"$($script:CratesMirror)`"",
                "--config", "source.$($script:CratesMirror).registry=`"$idx`""
            ) + $CargoArgs
            & cargo @cfgArgs
        } else {
            & cargo @CargoArgs
        }
    } finally {
        $env:CARGO_NET_RETRY = $prevRetry
        $env:CARGO_HTTP_TIMEOUT = $prevTimeout
        $env:CARGO_HTTP_MULTIPLEXING = $prevMux
    }
}

function Invoke-Build {
    Write-Step (M "构建 $Pkg（release）" "Building $Pkg (release)")
    $commonFlags = @()
    if (Test-Path "Cargo.lock") {
        $commonFlags += "--locked"
    } else {
        Write-Warn (M "仓库里没有 Cargo.lock，本次不锁定依赖版本" "No Cargo.lock in the repo; dependency versions are not pinned this time")
    }
    if ($Offline) {
        $commonFlags += "--offline"
    }

    Write-Info (M "先拉依赖（失败自动重试 3 次，避免编译到一半断流）" `
        "Fetching dependencies first (up to 3 attempts, so a flaky network does not fail mid-build)")
    $hostTarget = ((& rustc -vV) | Where-Object { $_ -match '^host:\s*(.+)$' }) -replace '^host:\s*', ''
    $fetchArgs = @("fetch") + $commonFlags + @("--target", $hostTarget.Trim())
    $fetched = Invoke-WithRetry 3 { Invoke-Cargo $fetchArgs }
    if (-not $fetched) {
        Stop-WithError (M "依赖下载失败。可换源重试：.\scripts\install.ps1 -Mirror rsproxy；或用 -Offline 复用本地缓存。" `
            "Dependency download failed. Retry with another source: .\scripts\install.ps1 -Mirror rsproxy; or reuse local cache with -Offline.")
    }

    Write-Info (M "开始编译，首次构建要编译全部依赖，耗时数分钟" `
        "Compiling; the first build compiles every dependency and takes a few minutes")
    $hintJobs = if ($script:Jobs -gt 2) { [int][math]::Floor($script:Jobs / 2) } else { 1 }
    $buildArgs = @("build", "--release", "-p", $Pkg, "--bin", $Pkg, "--jobs", "$($script:Jobs)") + $commonFlags
    Invoke-Cargo $buildArgs
    if ($LASTEXITCODE -ne 0) {
        Stop-WithError (M "构建失败。若内存不足，用 -Jobs $hintJobs 重试；若提到 cmake/nasm，补齐后重试；若是网络错误，换源后重试。" `
            "Build failed. If out of memory, retry with -Jobs $hintJobs; if it mentions cmake/nasm, install them and retry; for network errors, switch mirrors.")
    }

    $artifact = Join-Path "target\release" "$Pkg.exe"
    if (-not (Test-Path $artifact)) {
        Stop-WithError (M "构建结束但没有 $artifact" "Build finished but $artifact is missing")
    }
    Write-Ok (M "产物：$artifact" "Artifact: $artifact")
}

function Get-WorkspaceVersion {
    $inPkg = $false
    foreach ($line in (Get-Content "Cargo.toml")) {
        if ($line -match '^\[workspace\.package\]') { $inPkg = $true; continue }
        if ($inPkg -and $line -match '^\[') { break }
        if ($inPkg -and $line -match '^version\s*=\s*"([^"]+)"') {
            return $Matches[1]
        }
    }
    return "0.0.0"
}

function Get-Sha256Hex {
    param([string]$Path)

    $filePath = (Resolve-Path -LiteralPath $Path).ProviderPath
    $sha256 = [System.Security.Cryptography.SHA256]::Create()
    try {
        $stream = [System.IO.File]::OpenRead($filePath)
        try {
            $hash = $sha256.ComputeHash($stream)
            return [System.BitConverter]::ToString($hash).Replace("-", "").ToLowerInvariant()
        } finally {
            $stream.Dispose()
        }
    } finally {
        $sha256.Dispose()
    }
}

# ---------------------------------------------------------------- 打包

function Invoke-Package {
    Write-Step (M "打包" "Packaging")
    $version = Get-WorkspaceVersion
    $commit = "unknown"
    if (Get-Command git -ErrorAction SilentlyContinue) {
        $c = & git rev-parse --short HEAD 2>$null
        if ($LASTEXITCODE -eq 0 -and $c) { $commit = $c.Trim() }
    }
    $name = "vela-$version-$($script:Arch)-windows"
    $stage = Join-Path $script:TempDir $name
    $stageBin = Join-Path $stage "bin"
    New-Item -ItemType Directory -Path $stageBin -Force | Out-Null
    New-Item -ItemType Directory -Path "dist" -Force | Out-Null

    Copy-Item "target\release\$Pkg.exe" (Join-Path $stageBin $AppExe) -Force
    if (Test-Path "LICENSE") { Copy-Item "LICENSE" $stage -Force }
    if (Test-Path "README.md") { Copy-Item "README.md" $stage -Force }

    $rustcVer = (& rustc --version)
    $builtAt = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
    @"
version: $version
commit: $commit
arch: $($script:Arch)
rustc: $rustcVer
built: $builtAt
"@ | Set-Content -Path (Join-Path $stage "BUILD-INFO") -Encoding UTF8

    $zipFile = Join-Path "dist" "$name.zip"
    if (Test-Path $zipFile) { Remove-Item $zipFile -Force }
    Compress-Archive -Path $stage -DestinationPath $zipFile -CompressionLevel Optimal
    $hash = Get-Sha256Hex $zipFile
    "$hash  $name.zip" | Set-Content -Path "$zipFile.sha256" -Encoding Ascii

    $sizeMb = [math]::Round((Get-Item $zipFile).Length / 1MB, 2)
    $script:ZipPath = $zipFile
    Write-Ok (M "打包完成：$zipFile（${sizeMb} MiB）" "Packaged: $zipFile (${sizeMb} MiB)")
}

# ---------------------------------------------------------------- 安装

function Test-SameFile {
    param([string]$PathA, [string]$PathB)
    if (-not (Test-Path -LiteralPath $PathA) -or -not (Test-Path -LiteralPath $PathB)) { return $false }
    $hA = Get-Sha256Hex $PathA
    $hB = Get-Sha256Hex $PathB
    return ($hA -eq $hB)
}

function Install-BinaryFile {
    param([string]$Src, [string]$Dest)
    $dir = Split-Path -Path $Dest -Parent
    if (-not (Test-Path $dir)) {
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
    }
    $oldBackup = "$Dest.old"
    if (Test-Path $oldBackup) {
        Remove-Item -Path $oldBackup -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path $Dest) {
        try {
            Copy-Item -Path $Src -Destination $Dest -Force -ErrorAction Stop
            return
        } catch {
            # Windows 不允许覆盖正在运行的 exe，但允许重命名后再拷入新文件
            try {
                Move-Item -Path $Dest -Destination $oldBackup -Force -ErrorAction Stop
                Copy-Item -Path $Src -Destination $Dest -Force -ErrorAction Stop
                Remove-Item -Path $oldBackup -Force -ErrorAction SilentlyContinue
                return
            } catch {
                Stop-WithError (M "无法替换 $Dest（可能正在运行中）。请关闭所有 vela 进程后重试。" `
                    "Cannot replace $Dest (it may be in use). Close any running vela process and retry.")
            }
        }
    } else {
        Copy-Item -Path $Src -Destination $Dest -Force
    }
}

function Update-UserOrMachinePath {
    param([string]$BinDir)
    $sessionParts = ($env:PATH -split ';') | Where-Object { $_ }
    $normBin = $BinDir.TrimEnd('\').ToLowerInvariant()
    $inSession = $false
    foreach ($p in $sessionParts) {
        if ($p.TrimEnd('\').ToLowerInvariant() -eq $normBin) {
            $inSession = $true
            break
        }
    }
    if ($inSession) {
        Write-Ok (M "$BinDir 已在 PATH 中" "$BinDir is already on PATH")
        return
    }

    Write-Warn (M "$BinDir 不在 PATH 中，新终端里还不能直接敲 $App" `
        "$BinDir is not on PATH, so $App is not available in new terminals yet")

    $scope = if ($System) { "Machine" } else { "User" }
    $scopeLabel = if ($System) { M "系统环境变量 PATH" "Machine PATH" } else { M "用户环境变量 PATH" "User PATH" }
    $curEnvPath = [Environment]::GetEnvironmentVariable("Path", $scope)
    if ($null -eq $curEnvPath) { $curEnvPath = "" }
    $envParts = ($curEnvPath -split ';') | Where-Object { $_ }
    $alreadyPersisted = $false
    foreach ($p in $envParts) {
        if ($p.TrimEnd('\').ToLowerInvariant() -eq $normBin) {
            $alreadyPersisted = $true
            break
        }
    }
    if ($alreadyPersisted) {
        $env:PATH = "$BinDir;$($env:PATH)"
        Write-Info (M "$scopeLabel 里已经配置过 ${BinDir}，重开终端即可" `
            "$BinDir is already in $scopeLabel; open a new terminal")
        return
    }

    $added = Request-OptionalPermission `
        (M "把 $BinDir 追加到 $scopeLabel" "Append $BinDir to $scopeLabel") `
        "[Environment]::SetEnvironmentVariable('Path', ..., '$scope')" {
        $newPath = if ([string]::IsNullOrWhiteSpace($curEnvPath)) {
            $BinDir
        } elseif ($curEnvPath.EndsWith(';')) {
            "$curEnvPath$BinDir"
        } else {
            "$curEnvPath;$BinDir"
        }
        [Environment]::SetEnvironmentVariable("Path", $newPath, $scope)
        $env:PATH = "$BinDir;$($env:PATH)"
    }
    if ($added) {
        Write-Ok (M "已更新 $scopeLabel，重开终端生效" "Updated $scopeLabel; open a new terminal to use it")
    } else {
        Write-Info (M "手动生效：把 $BinDir 加到 PATH" "Enable manually: add $BinDir to PATH")
    }
}

function Invoke-Install {
    Write-Step (M "安装 $App" "Installing $App")
    if ($System -and -not (Test-IsAdmin)) {
        Stop-WithError (M "-System 安装到 $Prefix 需要管理员权限，请以管理员身份运行 PowerShell 后重试。" `
            "-System install to $Prefix requires Administrator privileges. Run PowerShell as Administrator and retry.")
    }

    $src = Join-Path "target\release" "$Pkg.exe"
    if (-not (Test-Path $src)) {
        Stop-WithError (M "没找到构建产物 $src" "Build artifact $src not found")
    }
    $binDir = Join-Path $Prefix "bin"
    $dest = Join-Path $binDir $AppExe

    $otherCmd = Get-Command $App -ErrorAction SilentlyContinue
    if ($otherCmd -and $otherCmd.Source -and ($otherCmd.Source.ToLowerInvariant() -ne $dest.ToLowerInvariant())) {
        if (-not (Test-SameFile $src $otherCmd.Source)) {
            Write-Warn (M "PATH 里已经有另一个 ${App}：$($otherCmd.Source)" `
                "Another $App is already on PATH: $($otherCmd.Source)")
            Write-Info (M "它和这次要装的文件不同；装完敲 $App 走哪个，取决于 PATH 顺序。" `
                "It differs from the one being installed; which one wins depends on PATH order.")
            if (-not (Confirm-Action (M "继续把 $App 装到 ${dest}？" "Continue installing $App to $dest?"))) {
                Stop-WithError (M "已取消。可换 -Prefix 或先移除 $($otherCmd.Source) 后重试。" `
                    "Cancelled. Use another -Prefix or remove $($otherCmd.Source) and retry.")
            }
        }
    }

    if (Test-Path $dest) {
        if (Test-SameFile $src $dest) {
            Write-Ok (M "$dest 已是最新，无需覆盖" "$dest is already up to date; nothing to overwrite")
        } else {
            Write-Warn (M "$dest 已存在且版本不同，将被覆盖" "$dest exists with different content and will be overwritten")
            Request-Permission (M "覆盖 $dest" "Overwrite $dest") "Copy-Item $src -> $dest" {
                Install-BinaryFile $src $dest
            }
        }
    } else {
        Install-BinaryFile $src $dest
    }

    $script:InstalledPath = $dest
    Write-Ok (M "已安装：$dest" "Installed: $dest")
    Update-UserOrMachinePath $binDir

    $resolved = Get-Command $App -ErrorAction SilentlyContinue
    if ($resolved -and $resolved.Source -and ($resolved.Source.ToLowerInvariant() -ne $dest.ToLowerInvariant())) {
        if (-not (Test-SameFile $dest $resolved.Source)) {
            Write-Warn (M "照当前 PATH 敲 $App 会执行 $($resolved.Source)，不是刚装好的 $dest" `
                "With the current PATH, $App resolves to $($resolved.Source), not the freshly installed $dest")
            Write-Info (M "把 $binDir 放到 PATH 前面，或移除 $($resolved.Source) 后重试" `
                "Put $binDir earlier in PATH, or remove $($resolved.Source)")
        }
    }
}

function Invoke-SelfCheck {
    Write-Step (M "自检" "Self-check")
    try {
        $out = (& $script:InstalledPath --version 2>&1 | Select-Object -First 1)
        if ($out) {
            Write-Ok "$out"
        } else {
            Write-Warn (M "$($script:InstalledPath) --version 没有输出，请手动确认" `
                "$($script:InstalledPath) --version printed nothing; please verify manually")
        }
    } catch {
        Write-Warn (M "自检执行失败，请手动运行 $($script:InstalledPath) --version 确认" `
            "Self-check failed; please run $($script:InstalledPath) --version manually")
    }
}

function Invoke-Uninstall {
    Write-Step (M "卸载 $App" "Uninstalling $App")
    if ($System -and -not (Test-IsAdmin)) {
        Stop-WithError (M "卸载系统目录里的 $AppExe 需要管理员权限，请以管理员身份运行 PowerShell。" `
            "Removing $AppExe from the system directory requires Administrator privileges.")
    }
    $dest = Join-Path (Join-Path $Prefix "bin") $AppExe
    if (-not (Test-Path $dest)) {
        Stop-WithError (M "没有找到 $dest" "$dest not found")
    }
    Request-Permission (M "删除 $dest" "Remove $dest") "Remove-Item $dest" {
        Remove-Item -Path $dest -Force
    }
    Write-Ok (M "已删除 $dest" "Removed $dest")
    $cfgDir = Join-Path $env:APPDATA "vela"
    $logDir = Join-Path $env:LOCALAPPDATA "vela"
    Write-Info (M "配置与日志数据没动：$cfgDir、$logDir 和各工作区的 sessions.db 需要手动清理" `
        "Config and log data are untouched: $cfgDir, $logDir, and each workspace's sessions.db must be cleaned up manually")
}

# ---------------------------------------------------------------- 主流程

function Initialize-Prefix {
    if ([string]::IsNullOrWhiteSpace($script:Prefix)) {
        if ($System) {
            $script:Prefix = Join-Path $env:ProgramFiles "Vela"
        } elseif ($env:VELA_PREFIX) {
            $script:Prefix = $env:VELA_PREFIX
        } else {
            $script:Prefix = Join-Path $env:LOCALAPPDATA "Vela"
        }
    }
    if (-not [System.IO.Path]::IsPathRooted($script:Prefix)) {
        $script:Prefix = Join-Path $RepoRoot $script:Prefix
    }
}

function Main {
    Detect-Language
    if ($Help) {
        Show-Usage
        exit 0
    }
    if ($Jobs -lt 0) {
        Stop-WithError (M "-Jobs 需要正整数：$Jobs" "-Jobs needs a positive integer: $Jobs")
    }
    Initialize-Prefix
    Detect-Platform

    if ($Uninstall) {
        Invoke-Uninstall
        return
    }

    $script:TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("vela-install-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $script:TempDir -Force | Out-Null

    try {
        Check-Resources
        Ensure-BuildTools
        Configure-Network
        Ensure-Rust
        Select-Jobs
        Invoke-Build
        if (-not $NoPackage) {
            Invoke-Package
        }
        Invoke-Install
        Invoke-SelfCheck

        Write-Step (M "完成" "Done")
        Write-Info (M "命令：$($script:InstalledPath)" "Command: $($script:InstalledPath)")
        if ($script:ZipPath) {
            Write-Info (M "安装包：$($script:ZipPath)" "Package: $($script:ZipPath)")
        }
        Write-Info (M "在项目目录里运行 $App 开始使用；$App --help 看参数。" `
            "Run $App inside the project directory to start; $App --help lists the options.")
    } finally {
        Cleanup-Temp
    }
}

Main
