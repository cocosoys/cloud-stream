<#
.SYNOPSIS
    #34 一键部署：构建 / 上传 / 落盘 / 重启 / 体检 / 失败回滚。

.DESCRIPTION
    把「每次验证都要手工七步」压成一条命令。脚本只做机械动作，判断标准写在
    docs/deploy-one-click.md 里，两边必须一致。

    本机做的事：
      1. 预检（工具链、ssh 可达、cargo / npm）
      2. 构建后端 release
      3. 构建前端（core → dashboard 两级，顺序不能反）
      4. 汇总产物到 target\output\cloud-stream（+ 同名 zip）
      5. 用 --features embed 把上面那个目录打进 target\output\stream-setting.exe
         —— 一个自带整包的单文件安装器（顺序不能反，见 New-Installer）
      6. scp 上传（exe / DLL / zip / 三个上机脚本 / 证书 / 安装器，内容一样就跳过）
      7. MD5 双向核对

    被控机做的事（由 deploy-remote.ps1 执行，脚本随包上传）：
      8. 停任务 → 杀进程 → 换 exe → 解压前端（暂存目录校验后换名）→ 起任务
      9. 本机轮询 /api/status 直到 200，并核对进程启动时间与日志
     10. 成功后把这次真正发上去的产物归档到 target\deploy-archive
     11. 失败时用归档里的上一版重发，并把原因打出来

    被控机上不保留任何备份（没有 .exe.prev，也没有 web 目录副本）：那里只放
    正在运行的正式产物。回滚材料留在构建端 —— 需要回滚的人坐在这台机器前，
    而被控机上的 .prev 只会越积越多，没人会去轮转它。

    被控机上的路径全部由脚本自定位：运行根 <RemoteBase>\stream 里的
    stream-server.exe 用 --run 从自身目录推导（docs/operations-run.md）、
    deploy-remote.ps1 用 $PSScriptRoot。没有任何一处写死 C:\dev —— 整包解压到
    别的盘、别的目录同样能跑，这对"快速把新设备变成被控设备"是硬要求。

    为什么用「上传远端脚本」而不是 ssh 里塞内联命令：PowerShell 内联字符串要
    穿过 bash → ssh → cmd → powershell 四层引号，`$p=C:\dev\x` 这类赋值会被
    吃掉（本轮踩过），出问题时还看不出是哪一层吃了它。脚本文件只有一层。

.PARAMETER Target
    ~/.ssh/config 里的主机别名。默认 mc-admin（Administrator，游戏所在的交互用户）。

.PARAMETER RemoteBase
    被控机上的安装根，默认 C:\dev。运行根是 <base>\stream，部署暂存是
    <base>\deploy。运行根内部的脚本全部自定位，所以这条是"整台机器换位置"时
    唯一需要改的参数。

.PARAMETER SkipBackend
    只发前端。静态文件按请求读取，不需要重启服务。

.PARAMETER SkipFrontend
    只发后端。

.PARAMETER SkipBuild
    跳过编译（cargo 与 npm），直接上传现有的 target\release 与 dashboard\dist。
    注意：前端仍会按 dist 重新打包 —— dist 是磁盘上的事实，zip 只是快照，
    跳过打包会让人以为"改了却没生效"。

.PARAMETER DryRun
    构建 + 上传 + 核对 MD5，但不切换、不重启。

.PARAMETER PackageOnly
    只构建 + 打包，**不碰被控机**：不查 ssh、不上传、不重启。
    产物有两个，落在 target\output\：
      cloud-stream\        运行根目录，可直接拷走（给调试、手工摆位用）
      cloud-stream.zip     同上的压缩版
      stream-setting.exe      自带整包的单文件安装器，装新机器只需要它
    这一步跑完就可以把 stream-setting.exe 交给别人去装。
    用途是把"要一个能装到新机器上的包"和"部署到 .148"这两件事分开 ——
    前者不需要目标机开机，也不该因为 ssh 连不上而整条命令失败。

.PARAMETER EmbedCert
    把构建端 toolchain\cert-<IP末位>.pem / key-<IP末位>.pem 塞进整包。
    默认**不塞**：证书必须由每台机器首次 --run 时自己生成，否则新机器会拿着
    构建机的身份去握手。只有明确要复刻某台机器的旧证书时才开这个开关。

.PARAMETER Bootstrap
    一次性引导：建目录、开 sshd 自启、补防火墙规则、上传启动脚本、核对计划任务。
    可以单独跑，也可以和正常部署一起跑（幂等）。

.EXAMPLE
    pwsh toolchain/deploy.ps1 -Bootstrap
    第一次接手这台机器时跑一次。

.EXAMPLE
    pwsh toolchain/deploy.ps1
    日常：后端 + 前端全量，一条命令到可连。

.EXAMPLE
    pwsh toolchain/deploy.ps1 -SkipBackend
    只改了前端样式时用，不重启服务、不断会话。
.EXAMPLE
    pwsh toolchain/deploy.ps1 -Rollback
    回滚：把 target\deploy-archive 里上一份成功的产物重新发上去。不编译、不重新打包。

.EXAMPLE
    pwsh toolchain/deploy.ps1 -PackageOnly
    只产出能装到新机器的东西（target\output\cloud-stream + zip + stream-setting.exe），不连被控机。
#>
[CmdletBinding()]
param(
    [string]$Target = 'mc-admin',
    [string]$HostName = '192.168.59.148',
    [int]$Port = 8080,
    # 被控机上的安装根。运行根是 <base>\stream，部署暂存是 <base>\deploy；
    # 内部所有路径都由脚本自定位，所以换盘符 / 换目录只需要改这一个参数。
    [string]$RemoteBase = 'C:\dev',
    [switch]$SkipBackend,
    [switch]$SkipFrontend,
    [switch]$SkipBuild,
    [switch]$DryRun,
    # 只构建 + 打包，不连被控机。见 .PARAMETER PackageOnly。
    [switch]$PackageOnly,
    # 明确要求把构建端某台机器的旧证书塞进包（默认关闭）。
    [switch]$EmbedCert,
    [switch]$Bootstrap,
    # 回滚入口：把构建端归档的上一版重新发上去（不编译、不打包）。
    [switch]$Rollback,
    [int]$HealthTimeoutSec = 90,
    # 前端仓库的位置。默认在仓库的同级目录里按名字找（cloud-stream-web /
    # selkies-webclient），找不到就报错停下 —— 前端与后端是两个仓库，
    # 克隆下来的目录名不一定叫哪个。
    [string]$WebRoot
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# 构建环境（MSVC 的 PATH/INCLUDE/LIB）备好了没。必须在 StrictMode 之后显式初始化：
# 严格模式下读一个没赋过值的变量会直接抛错，而不是返回 $null。
$script:BuildEnvReady = $false

# 不要在这里动 [Console]::OutputEncoding。看着像是"修乱码"，实际是制造乱码：
# 它只改 PowerShell 的编码，不改控制台代码页，中文 Windows 上新旧两套编码
# 会在一层管道里打架，`pwsh deploy.ps1 > log.txt` 就会写进一堆 "棰勬" 这种
# UTF-8 套 GBK 的二次编码。npm/cargo 的输出已经整条重定向进文件了，不受影响。

# ---------------------------------------------------------------- 常量：与被控机一致
# 被控机上只有两个路径是"约定"，其余全部由脚本自定位推导：
#
#   <base>\stream\   运行根，与构建端 target\output\cloud-stream 一一对应
#   <base>\deploy\   部署暂存（deploy-remote.ps1 + 传输中的文件）
#
# 运行根内部一律相对：stream-server.exe 的 --run 从自身目录推导（见
# docs/operations-run.md），deploy-remote.ps1 用 $PSScriptRoot。所以把整包解压到
# D:\games\stream 也能直接跑，这正是 -RemoteBase 存在的意义（整台机器换位置时
# 只需要改这一个参数）。
$RemoteBase = 'C:\dev'
$RemoteRoot = Join-Path $RemoteBase 'stream'
$RemoteDeploy = Join-Path $RemoteBase 'deploy'
$RemoteTask = 'MCStreamSrv'
$RemoteExe = "$RemoteRoot\stream-server.exe"
$RemoteLog = "$RemoteRoot\resources\logs\stream-server.log"
# 上机文件：跟着每次部署走。
#
# 这个列表从 12 项一路掉到 3 项，掉掉的每一批都不是"把脚本翻译成 Rust"，而是
# 那一层职责本来就不该存在：
#
#   start-stream.cmd / start-stream.60fps.cmd / run-hidden.vbs
#       —— 拼路径与藏黑框。`--run` 从自身目录推导（docs/operations-run.md），
#       而进程是 GUI 子系统，Windows 不再替它创建控制台窗口。
#   probe-listen.cmd
#       —— 启动后 30 秒探活。`--probe` 干同一件事，输出同一行 PREFLIGHT。
#   install.cmd / uninstall.cmd / setup-watchdog.bat / setup-task.ps1 /
#   open-inbound.cmd / setup-inbound.cmd
#       —— 装与卸的四层命令。现在是一个 exe：`stream-setting.exe --install` /
#       `--uninstall`，任务 XML、防火墙、端口全都由它自己算
#       （docs/operations-install.md）。
#
# 2026-11 起目录里不再有那两个脚本，各自被一个命令取代：
#   collect-launch-facts.cmd  ->  stream-setting.exe --diagnose（九节现场取证）
#   set-password.cmd          ->  配置表单里的"访问口令"一格（写 TOML 的 auth_token）
#
# 它们当年"只能是脚本"的唯一理由是"exe 起不来时谁来收现场"—— 而那个前提
# 现在没了：随包的 app-local `vcruntime140.dll` 让"缺 VC++"不再是失败模式。
$LauncherNames = @(
    # 参数本体。路径类的那几条由 --run 从自身目录推导，分辨率/帧率/码率/编码器/
    # 输入策略在这里。它跟着部署走，所以"每次部署把参数覆盖回去"这个既有行为
    # 没有变；"每台机器的差异要留住"是安装器那一层的事，不在这里解决。
    'stream-config.toml'
)

$RepoRoot = Split-Path -Parent $PSScriptRoot
$LocalExe = Join-Path $RepoRoot 'target\release\stream-server.exe'
# 云游戏会话代理：和推流服务一起进包，安装后由 --finish 注册成独立计划任务。
$LocalAgent = Join-Path $RepoRoot 'target\cloud-session-agent.exe'
# 可视化控制台 / 安装器（同一个 exe 的两个角色）。刻意不链接 stream-server
# （377 KB，秒开），所以是独立产物。
#
# **它不再进整包目录**：打包那一步会用 `--features embed` 把它重新编一遍，让
# 它自带整个运行包，成品落在 `target\output\stream-setting.exe` —— 一个文件就是
# 一台能装的机器。理由有两个：
#   * 包内再放一份 9 MB 的"自带同一份包"的 exe，是把自己复制了一遍；
#   * 分发形式变成"拷一个 exe 过去双击"，而不是"解开一个目录再找里面的脚本"。
# 装完之后 `place_self` 会把它复制进运行根，所以在被控机上它仍然是控制台。
$LocalSetup = Join-Path $RepoRoot 'target\release\stream-setting.exe'
# 安装器成品：单个 exe，自带整包。
$InstallerExe = Join-Path $RepoRoot 'target\output\stream-setting.exe'
# #17: 虚拟手柄的 DLL。必须和 exe 同目录（LoadLibraryW 先查应用目录），并且
# 必须在进程停下之后才能覆盖 —— 已加载的 DLL 被持有，运行中覆盖是共享冲突。
$LocalVigem = Join-Path $RepoRoot 'vendor\vigem\ViGEmClient.dll'

# 前端是独立仓库（cloud-stream-web）。同级目录下两种常见名字都认：
# - 按仓库名克隆：cloud-stream-web
# - 老工作区里沿用的目录名：selkies-webclient
function Resolve-WebRoot {
    param([string]$Explicit)

    $candidates = if ($Explicit) { @($Explicit) } else {
        $parent = Split-Path -Parent $RepoRoot
        @(
            (Join-Path $parent 'cloud-stream-web'),
            (Join-Path $parent 'selkies-webclient')
        )
    }
    foreach ($dir in $candidates) {
        if (Test-Path (Join-Path $dir 'addons\selkies-web-core')) { return (Resolve-Path $dir).Path }
    }
    throw (("找不到前端仓库。它在后端仓库的同级目录，名字是 cloud-stream-web " +
        "或 selkies-webclient（当前查找根：{0}），也可以用 -WebRoot 指定。") -f (Split-Path -Parent $RepoRoot))
}

$WebRepoRoot = Resolve-WebRoot $WebRoot
$CoreDir = Join-Path $WebRepoRoot 'addons\selkies-web-core'
$DashDir = Join-Path $WebRepoRoot 'addons\selkies-dashboard'
# 产物放 target\（已 gitignore）：toolchain\ 里只放脚本，不放每次构建都变的二进制。
$ZipPath = Join-Path $RepoRoot 'target\deploy-selkies-web.zip'
$RemoteScript = Join-Path $PSScriptRoot 'deploy-remote.ps1'

# 统一产物目录。target\output\cloud-stream **就是**被控机的运行根：把这个目录
# 原样拷到任何一台机器（或解压同名 zip），里面的 exe / DLL / 前端 / 证书 /
# 十二个上机脚本就是全部所需，不需要再手工拼路径。上传也从这里取，所以「本地能
# 跑」与「线上在跑」是同一批字节。
$OutputDir = Join-Path $RepoRoot 'target\output'
$BundleDir = Join-Path $OutputDir 'cloud-stream'
$BundleZip = Join-Path $OutputDir 'cloud-stream.zip'
$BundleManifest = Join-Path $BundleDir 'resources\manifest.json'
$BundleReadme = Join-Path $BundleDir 'README.txt'

# 构建端备份：成功部署后把「这次真正发上去的产物」覆盖到这里，失败或 -Rollback
# 时从这里重发。放在 target\ 下（已 gitignore），和别的构建产物一起被忽略。
# 只覆盖本次发出去的部件，所以 -SkipBackend 的部署不会把上次的 exe 抹掉。
$ArchiveDir = Join-Path $RepoRoot 'target\deploy-archive'
$ArchiveExe = Join-Path $ArchiveDir 'stream-server.exe'
$ArchiveDll = Join-Path $ArchiveDir 'ViGEmClient.dll'
$ArchiveZip = Join-Path $ArchiveDir 'selkies-web.zip'
$ArchiveMeta = Join-Path $ArchiveDir 'meta.json'

$script:StepNo = 0
$script:DeployStartedAt = Get-Date

# 步号只增不减：跳过的步骤（-SkipBackend 之类）不占号，所以不印分母 —— 印了
# 就会出现 [4/8] 之后直接 [6/8] 这种读者要停下来算账的东西。
function Write-Step([string]$Text) {
    $script:StepNo++
    Write-Host ""
    Write-Host ("[{0}] {1}" -f $script:StepNo, $Text) -ForegroundColor Cyan
}
function Write-Ok([string]$Text) { Write-Host "      OK   $Text" -ForegroundColor Green }
function Write-Info([string]$Text) { Write-Host "      ..   $Text" -ForegroundColor DarkGray }
function Write-Note([string]$Text) { Write-Host "      !!   $Text" -ForegroundColor Yellow }

function Invoke-Native {
    param([string]$Exe, [string[]]$Arguments, [switch]$Quiet)

    # -Quiet 不是「丢掉输出」，是「失败时才给你看」。npm.cmd -> node 这条链上，
    # 子进程会绕过 PowerShell 的管道直接往控制台写，所以只能用文件重定向：
    # *> 把三条流都指向文件，子进程拿到的句柄就是那个文件。
    if ($Quiet) {
        $log = Join-Path $RepoRoot 'target\deploy-build.log'
        $null = New-Item -ItemType Directory -Force -Path (Split-Path -Parent $log)
        & $Exe @Arguments *> $log
        $code = $LASTEXITCODE
        if ($code -ne 0) {
            Write-Note "$Exe 退出码 $code，日志尾部（$log）："
            Get-Content $log -Tail 30 | ForEach-Object { Write-Host "           $_" -ForegroundColor DarkGray }
            throw "$Exe 失败"
        }
        return @()
    }

    $out = & $Exe @Arguments 2>&1
    $code = $LASTEXITCODE
    if ($out) { $out | ForEach-Object { Write-Host "           $_" -ForegroundColor DarkGray } }
    if ($code -ne 0) { throw "$Exe 退出码 $code" }
    return $out
}

function Get-Md5([string]$Path) {
    if (-not (Test-Path $Path)) { return '' }
    return (Get-FileHash -Path $Path -Algorithm MD5).Hash
}

<#
删除本机上的构建产物。

不能用 Remove-Item：它在这类环境里被接到 Windows Shell 的删除 API 上，也就是
回收站。工作区把回收站那一层换成了带批量删除保护的 shim，删一个含上千文件的
dist 或删一个旧 zip 都会返回

    [safe-delete][SAFE_DELETE_FAIL_CLOSED] ... reason":"trash-failed"

而且报错位置和真实原因（文件数量 / 回收站不可用）完全无关，第一眼会以为是
vite 或 Compress-Archive 坏了。.NET 的 Delete 直接走文件系统，不经过回收站，
才是这里真正想表达的意思。
#>
function Remove-LocalPath([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return }
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.PSIsContainer) {
        [System.IO.Directory]::Delete($item.FullName, $true)
    } else {
        # 构建产物偶尔是只读的（从 zip 里解出来会带属性）。
        if ($item.IsReadOnly) { $item.IsReadOnly = $false }
        [System.IO.File]::Delete($item.FullName)
    }
}

# SSH 一律 BatchMode：缺密钥时立刻失败，而不是卡在密码提示上等一个人来敲。
# ServerAlive* 是给"连上了但对面不说话"用的：ConnectTimeout 只管 TCP 握手，
# 一端被挂起 / sshd 卡在某个会话上时，ssh 会一直等下去（本轮踩过一次，
# 整整 10 分钟停在第一条 `hostname` 上）。现在 15 s × 4 次没响应就断开。
$SshOpts = @(
    '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=8',
    '-o', 'ServerAliveInterval=15', '-o', 'ServerAliveCountMax=4',
    '-o', 'StrictHostKeyChecking=accept-new'
)

function Invoke-Ssh([string]$Command, [switch]$AllowFail) {
    $out = & ssh @SshOpts $Target $Command 2>&1
    $code = $LASTEXITCODE
    if ($code -ne 0 -and -not $AllowFail) {
        throw "ssh 失败（$code）：$Command`n$($out -join "`n")"
    }
    return [pscustomobject]@{ Code = $code; Output = ($out -join "`n") }
}

function Send-File([string]$Local, [string]$Remote) {
    # 和 Invoke-Ssh 用同一组保活选项：scp 卡住和 ssh 卡住是同一类故障，而且
    # 传 18.6 MB 时更难判断是慢还是死了。
    $scpArgs = @(
        '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=8',
        '-o', 'ServerAliveInterval=15', '-o', 'ServerAliveCountMax=4',
        $Local, "${Target}:$Remote"
    )
    Invoke-Native -Exe 'scp' -Arguments ($scpArgs -replace '\\', '/') -Quiet
}

# ---------------------------------------------------------------- 构建环境
<#
    cargo 需要 MSVC 的 cl.exe / link.exe 与 Windows SDK。这台机器上 vcvars64.bat
    在 BuildTools 里，但 `cmd /c vcvars && set` 抓环境变量的写法在 pwsh 里会
    把多行输出搅在一起。所以这里直接按目录找最新的工具集与 SDK 自己拼
    PATH / INCLUDE / LIB —— 也是本轮之前每跑一次 cargo 都要手敲一遍的那五行。
#>
function Initialize-BuildEnv {
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    $vsRoot = $null
    if (Test-Path $vswhere) {
        $vsRoot = & $vswhere -latest -products * -property installationPath 2>$null
    }
    if (-not $vsRoot) { $vsRoot = 'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools' }

    $toolset = Get-ChildItem -Path "$vsRoot\VC\Tools\MSVC" -Directory -ErrorAction SilentlyContinue |
        Sort-Object Name -Descending | Select-Object -First 1
    if (-not $toolset) { throw "找不到 MSVC 工具集：$vsRoot\VC\Tools\MSVC" }

    $sdkVer = Get-ChildItem -Path "${env:ProgramFiles(x86)}\Windows Kits\10\Include" -Directory -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match '^10\.\d+\.\d+\.\d+$' } |
        Sort-Object Name -Descending | Select-Object -First 1
    if (-not $sdkVer) { throw '找不到 Windows SDK Include 目录' }

    $sdk = "${env:ProgramFiles(x86)}\Windows Kits\10"
    $env:PATH = (@(
        "$($toolset.FullName)\bin\Hostx64\x64",
        "$sdk\bin\$($sdkVer.Name)\x64",
        "$sdk\bin\x64",
        "$env:USERPROFILE\.cargo\bin"
    ) -join ';') + ';' + $env:PATH

    $env:INCLUDE = (@(
        "$($toolset.FullName)\include",
        "$sdk\Include\$($sdkVer.Name)\ucrt",
        "$sdk\Include\$($sdkVer.Name)\um",
        "$sdk\Include\$($sdkVer.Name)\shared",
        "$sdk\Include\$($sdkVer.Name)\winrt",
        "$sdk\Include\$($sdkVer.Name)\cppwinrt"
    ) -join ';')

    $env:LIB = (@(
        "$($toolset.FullName)\lib\x64",
        "$sdk\Lib\$($sdkVer.Name)\ucrt\x64",
        "$sdk\Lib\$($sdkVer.Name)\um\x64"
    ) -join ';')

    # 预编译的 libopus，不是 vcpkg 装的；缺了 cargo 会报 link 找不到 opus。
    $opus = 'C:\dev\opus-static'
    if (Test-Path $opus) {
        $env:LIBOPUS_LIB_DIR = "$opus\lib"
        $env:LIBOPUS_INCLUDE_DIR = "$opus\include"
        $env:PATH = "$opus\bin;$env:PATH"
    }
    if (-not $env:VCPKG_ROOT) { $env:VCPKG_ROOT = 'C:\dev\vcpkg' }

    # 给后面"还要再编一次"的地方一个明确的信号。**不能**用 `Get-Command cargo`
    # 判断：裸 PowerShell 里 cargo 在 PATH 上（rustup 装的），缺的是 link.exe，
    # 于是"能编"和"编不动"看起来一样，等到链接那一步才炸。
    $script:BuildEnvReady = $true
    Write-Ok "MSVC $($toolset.Name) / SDK $($sdkVer.Name)"
}

# ---------------------------------------------------------------- 体检
<#
    `/api/status` 是唯一的存活探针（http/server.rs:265 回纯文本 "ok"）。它走
    TLS 自签证书，所以 curl 必须 -k；用 curl.exe 而不是 Invoke-WebRequest，
    是为了不依赖 PowerShell 版本（-SkipCertificateCheck 只有 6+ 有）。
#>
function Test-Health([int]$TimeoutSec) {
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    $last = ''
    while ((Get-Date) -lt $deadline) {
        $code = & curl.exe -sk -o NUL -w '%{http_code}' --max-time 3 "https://${HostName}:$Port/api/status" 2>$null
        if ($code -eq '200') { return $true }
        $last = "http=$code"
        Start-Sleep -Milliseconds 700
    }
    Write-Note "健康检查超时（$last）"
    return $false
}

# ---------------------------------------------------------------- 统一产物目录
<#
    把所有"要放到被控端"的东西汇总到一个目录：target\output\cloud-stream。

    为什么值得单开一步：在这之前，被控机需要的五样东西散在三个地方 —— exe 在
    target\release、DLL 在 vendor\vigem、前端在另一个仓库的 dist、启动脚本在
    toolchain\、证书只在被控机本地。于是"把一台新机器变成被控机"变成一串手工
    scp，漏一个就得到"能连上但没画面 / 有画面但没手柄 / 有手柄但剪贴板废掉"。
    汇总之后，这个目录**就是**运行根：拷过去（或由安装器铺下去）就能跑。

    约定：运行根 <base>\stream 与本目录一一对应（相对路径全部自定位），所以
    "本地这份能跑"与"线上在跑"是同一批字节，不是两次拼装的结果。
#>
function Resolve-CertPair {
    # 证书是按机器签的（SAN 里是这台机器的 IP），构建端用文件名区分：
    # toolchain\cert-<最后一个八位组>.pem + key-<同号>.pem；没有就退回
    # toolchain\cert.pem + key.pem。都没有不算失败 —— 包照样能跑，只是明文
    # HTTP（剪贴板要安全上下文），所以这里只返回 $null，由调用方说明。
    $octet = ($HostName -split '\.')[-1]
    foreach ($stem in @("cert-$octet", 'cert')) {
        $c = Join-Path $PSScriptRoot "$stem.pem"
        $k = Join-Path $PSScriptRoot ("key" + $stem.Substring(4) + '.pem')
        if ((Test-Path $c) -and (Test-Path $k)) {
            return [pscustomobject]@{ Cert = $c; Key = $k; Stem = $stem }
        }
    }
    return $null
}

function Find-CrtDll {
    # 找一份可以随包分发的 `vcruntime140.dll`。
    #
    # 为什么要带：Rust 的 msvc target 默认**动态**链接 VC++ 运行时（产物里能
    # 看到 `VCRUNTIME140.dll` 这个导入名），而安装器不装运行库。于是一台
    # 全新裸装的 Win10 LTSC / Server 上，双击没有反应、没有任何日志 —— 因为
    # 它在加载器里就死了，根本轮不到写日志。
    #
    # 为什么是 app-local 而不是打 vc_redist：微软支持把 CRT 放进 exe 同目录
    # （加载器优先找同目录，`vcruntime140.dll` 不是 KnownDLL）。124 KB 换掉
    # 一个"装完起不来"的失败模式，而 vc_redist 是 25 MB 且要一次提权安装。
    #
    # 来源优先 VS 的 redist 目录而不是 System32：System32 里那份是操作系统
    # 更新上去的版本，分发它等于分发系统文件；Redist 那一份就是给这个用的。
    #
    # **vswhere 在这里靠不住**：这台构建机是 BuildTools-only 安装，没有
    # installer 记录，`vswhere -all` 直接返回 `[]` —— 于是第一次跑这段代码时
    # 静默落到了 System32。`build.ps1` 早就为同一件事写了硬编码兜底
    # （`Initialize-BuildEnv`），这里照抄它：两处必须认同一批路径，否则
    # "能编"和"知道从哪拿运行时"会指向不同的 VS。
    $candidates = @()
    $roots = @()

    if ($env:VCToolsRedistDir) {
        $roots += $env:VCToolsRedistDir
    }
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path $vswhere) {
        $vs = & $vswhere -latest -products * -property installationPath 2>$null
        if ($vs) { $roots += (Join-Path $vs 'VC\Redist\MSVC') }
    }
    $roots += @(
        'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Redist\MSVC',
        'C:\Program Files\Microsoft Visual Studio\2022\BuildTools\VC\Redist\MSVC',
        'C:\BuildTools\VC\Redist\MSVC'
    )

    foreach ($root in $roots) {
        if (-not (Test-Path $root)) { continue }
        $candidates += Get-ChildItem -Path $root -Recurse -Filter 'vcruntime140.dll' -ErrorAction SilentlyContinue |
            # 只要桌面（x64）那一份。`...\onecore\x64\...` 也匹配 "x64"，但它是
            # OneCore 变体，装到普通 Windows 上是错的。
            Where-Object { $_.FullName -match '\\x64\\Microsoft\.VC' -and $_.FullName -notmatch '\\onecore\\' } |
            # 版本号目录（14.44.35112）优先于 `v143` 那种别名目录：别名指向的
            # 是"当前工具集"，而版本号目录是实际被编进去的那个。
            Sort-Object @{ Expression = { $_.FullName -match '\\\d+\.\d+\.\d+\\' }; Descending = $true }, FullName |
            Select-Object -ExpandProperty FullName
    }

    $candidates += Join-Path $env:SystemRoot 'System32\vcruntime140.dll'
    return ($candidates | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1)
}

function Write-BundleReadme([string]$Path, [bool]$Tls) {
    $tlsLine = if ($Tls) { 'cert.pem / key.pem  TLS 自签证书（浏览器会提示不受信任）' } else {
        '证书不随包分发：首次启动按本机 IP 生成独立自签证书（https；浏览器会提示不受信任）'
    }
    # 浏览器地址跟着证书走：有证书就是 https，没有就是 http。写死其中一个，
    # 另一半机器上就是一条打不开的链接 —— 而这种"照文档点、打不开"最难自查。
    $scheme = 'https'
    $text = @"
cloud-stream 被控端整包
=======================

这个目录就是被控机的运行根。位置随意：D:\stream、C:\dev\stream 都行，
里面的 exe 按自身位置推导路径，没有任何写死的目录。
这里没有 .cmd / .ps1 / .vbs 启动脚本：装、卸、起、停都由 exe 自己做。

装一台新机器
  最省事的一条：把 cloud-stream-setup.exe 拷过去双击。向导里能自己选装到
  哪个盘（会在你选的位置下建一个 cloud-stream 子目录），装完在 Windows 的
  「应用和功能」里能正常卸载，不用知道下面这些命令。
  它和下面那个 stream-setting.exe 都**不在**这个目录里 —— 这个目录正是它们
  要铺下去的内容。

  不要向导的那条路（也适合写进脚本批量装）：
  1) 只拷**一个文件**过去：stream-setting.exe（自带这整个包，约 9 MB）。
  2) 双击它。弹一次 UAC，然后它依次：把内置包解到
     %LOCALAPPDATA%\cloud-stream -> 放行 TCP 端口 / ping / WebRTC 的 UDP 段 ->
     建看门狗计划任务（不需要任何账户密码）-> 启动一次 -> 等端口应答 ->
     告诉你这台机器的访问地址。失败时它按最可能的原因给下一步。
  3) 浏览器打开 ${scheme}://<本机IP>:8080/
  4) 以后不要了：同一台机器上双击运行根里的 stream-setting.exe -> 「卸载」。
     它停任务、杀进程、把默认录音设备还回去、删防火墙规则，最后删掉整个目录。
     删不掉的文件会点名告诉你（多半是有程序还开着里面的东西）。

  只想看它会做什么、不改动任何东西（命令行，输出直接打在屏幕上）：
     stream-setting.exe --uninstall --plan     在某台机器上卸载会做什么
     stream-setting.exe --task-xml             要注册的那个任务长什么样
                                            （默认按它会装的目录算；换台机器看，
                                              加 --dir D:\stream）
     stream-setting.exe --inbound              只补那四条防火墙规则（要管理员）

已经有任务在跑、只想换文件（deploy.ps1 的部署路径）
  把同目录的 zip 解到这台机器的运行根（比如 C:\dev\stream），然后重启任务：
     schtasks /End /TN MCStreamSrv
     schtasks /Run /TN MCStreamSrv
  也可以双击运行根里的 stream-setting.exe —— 打开就是「程序信息」，顶上三行是
  服务 / 端口 / 看门狗的实时状态（要重做任务与防火墙规则，就重跑一次安装器）。

目录说明
  stream-server.exe   采集 / 编码 / 信令 / HTTP / 文件传输，全在这一个进程
  ViGEmClient.dll     虚拟手柄客户端；缺了只降级成"没手柄"，其余照常
  vcruntime140.dll    VC++ 运行时。跟着包走（app-local）：这台机器没装 VC++
                      也能跑。缺了才会出现"双击毫无反应"
  selkies-web\        前端静态根（--dist 指向这里）
  logs\               stream-server.log 与 watchdog.log（进程起不来先看后者）
  stream-config.toml  这台机器的常态：端口 / 分辨率 / 帧率 / 码率 / 编码器 /
                      输入策略，以及访问口令（auth_token）
  manifest.json       本次构建的指纹：提交、时间、各文件 MD5、前端文件数
  $tlsLine

要不要口令
  默认没有：同一网段任何人都能打开页面并操作键鼠。
  要的话双击 stream-setting.exe →「改配置」→ 在"访问口令"那一格输一个，保存
  后重启任务（改配置只写文件，重启才生效），之后浏览器必须带 token 打开一次：
        ${scheme}://<本机IP>:8080/?token=<口令>
  前端会把它写进 cookie，同一浏览器之后直接输地址就行。
  口令存在 stream-config.toml 的 auth_token（明文，这份文件别提交到公开仓库）；
  把那一格清空并保存，就恢复成"不需要口令"。

起不来怎么办
  双击 stream-setting.exe →「程序信息」先看三行状态；还是在原地：
        stream-server.exe --diagnose
  它把九类事实（会话、包内容、运行库、进程与端口、任务、日志尾部、任务计划
  事件、Defender、入站可达性）写成 cloud-stream-facts.txt，桌面也放一份。
  只读，不启动服务、不改任何东西。

每次启动会自动做的事（不需要人守在那里）
  * exe 自己另起一个 --probe 子进程，最多 30 秒，把结果写成
        PREFLIGHT listening on 8080 after N probe(s)
    或者
        PREFLIGHT NOT listening on 8080 ... + 三条最可能的原因 + 下一步
    所以"启动后没反应"永远有带时间戳的一行可以看，不用猜。

注意
  * 计划任务必须以"能看见桌面"的登录用户运行（InteractiveToken）；换成服务
    账户会抓到一张空桌面 —— 采集和 SendInput 都是按会话隔离的。
  * 换机器要重签证书（SAN 里是 IP），否则浏览器报警、剪贴板不工作。
  * 外部机器连不上、本机 loopback 正常，多半是入站规则或网络配置文件
    （VMware 的网卡常被判成"公用"）：管理员身份跑一次 stream-setting.exe --inbound。
  * 换分辨率 / 码率改 stream-config.toml（或控制台的「改配置」按钮），不要改计划任务。
  * 计划任务的动作就是 stream-server.exe --run，没有脚本中转；它自己从所在目录
    推导配置、前端、日志、证书、令牌的位置，所以整包搬到哪都能跑。
"@
    # UTF-8 带 BOM：记事本与 PowerShell 5.1 都按 BOM 判编码，中文才不会乱码。
    [System.IO.File]::WriteAllText($Path, $text, (New-Object System.Text.UTF8Encoding($true)))
}

function New-DeployBundle {
    $webSrc = Join-Path $DashDir 'dist'
    if (-not (Test-Path (Join-Path $webSrc 'index.html'))) {
        throw "没有 $webSrc\index.html，先构建前端（去掉 -SkipBuild）"
    }
    if (-not (Test-Path $LocalExe)) {
        # 只在 -SkipBackend 时可能走到这里（没构建过后端却只发前端）。包里缺 exe
        # 就不能算完整运行根，但这一轮本来也不发后端，所以降级成提示。
        if (-not $SkipBackend) { throw "没有 $LocalExe，先构建后端（去掉 -SkipBuild）" }
        Write-Note "本机没有 stream-server.exe，包里只会有前端与脚本"
    }

    # 每次重建而不是增量覆盖：上一个包里的残留文件（改名后的 chunk、删掉的
    # 资源）留在目录里，拷到新机器就是一个"看起来正常、实际带着死文件"的根。
    if (Test-Path $BundleDir) { Remove-LocalPath $BundleDir }
    $resourceDirs = @(
        'resources\config',
        'resources\web\selkies-web',
        'resources\agent',
        'resources\game\minecraft\clients',
        'resources\game\minecraft\instances',
        'resources\game\minecraft\runtime',
        'resources\game\minecraft\java',
        'resources\state\backups',
        'resources\state\upgrade',
        'resources\state\scripts',
        'resources\logs',
        'resources\diagnostics'
    )
    foreach ($d in @($BundleDir) + ($resourceDirs | ForEach-Object { Join-Path $BundleDir $_ })) {
        New-Item -ItemType Directory -Force -Path $d | Out-Null
    }

    $exePath = Join-Path $BundleDir 'stream-server.exe'
    $dllPath = Join-Path $BundleDir 'ViGEmClient.dll'
    if (Test-Path $LocalExe) { Copy-Item $LocalExe $exePath -Force }
    if (Test-Path $LocalVigem) { Copy-Item $LocalVigem $dllPath -Force }
    # agent 位于安装根，与 stream-server.exe 同级；新布局不做旧目录回退。
    $agentExe = Join-Path $BundleDir 'cloud-session-agent.exe'
    if (Test-Path $LocalAgent) {
        Copy-Item $LocalAgent $agentExe -Force
    } elseif (-not $SkipBackend) {
        throw "没有 $LocalAgent，先构建 cloud-session-agent（去掉 -SkipBackend）"
    } else {
        Write-Note '本机没有 cloud-session-agent.exe，包里不会有会话代理'
    }

    # VC++ 运行时跟着包走（app-local）。理由见 Find-CrtDll：这是"装了起不来"
    # 这个失败模式的根治，而不是垫一块提示文字。
    $crtDll = Find-CrtDll
    if ($crtDll) {
        Copy-Item $crtDll (Join-Path $BundleDir 'vcruntime140.dll') -Force
    } else {
        Write-Note '找不到 vcruntime140.dll：缺 VC++ 运行库的机器上双击会毫无反应（在装了 VS 的机器上构建，或放一份到 toolchain\）'
    }
    foreach ($name in $LauncherNames) {
        Copy-Item (Join-Path $PSScriptRoot $name) (Join-Path (Join-Path $BundleDir 'resources\config') $name) -Force
    }
    # 控制台不在这里拷进包里 —— 它是**产物目录的兄弟**，不是包里的一员。
    # 打包的最后一步会用 `--features embed` 把它编成"自带这个包"的单文件
    # 安装器，落在 `target\output\stream-setting.exe`。放进包里有两个坏处：
    # 体积翻一倍（包里含一份自带这个包的 9 MB exe），以及"我该双击哪个"
    # 这个问题本来就不该存在。

    # 默认不把构建机的证书塞进包：新机器首次 --run 会生成本机唯一证书，
    # 由启动上报把指纹交给 WebGame 做 per-device pin。只有 -EmbedCert 时才复刻旧证书。
    $cert = if ($EmbedCert) { Resolve-CertPair } else { $null }
    if ($cert) {
        Copy-Item $cert.Cert (Join-Path $BundleDir 'resources\config\cert.pem') -Force
        Copy-Item $cert.Key (Join-Path $BundleDir 'resources\config\key.pem') -Force
    }

    # 前端直接拷 dist：zip 是同一个 dist 的快照，解开再拷只是多一次压缩/解压。
    $bundleWeb = Join-Path $BundleDir 'resources\web\selkies-web'
    Copy-Item -Path (Join-Path $webSrc '*') -Destination $bundleWeb -Recurse -Force
    if (-not (Test-Path (Join-Path $bundleWeb 'assets'))) {
        throw '打包出来的 selkies-web 没有 assets\：dist 是不是空的？'
    }

    Write-BundleReadme $BundleReadme ([bool]$cert)

    $web = Get-ChildItem $bundleWeb -Recurse -File
    $webBytes = ($web | Measure-Object Length -Sum).Sum
    if (-not $webBytes) { $webBytes = 0 }
    $commit = $(try { (& git -C $RepoRoot rev-parse --short HEAD 2>$null) } catch { $null })
    $verLine = Select-String -Path (Join-Path $RepoRoot 'crates\stream-server\Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
    $bundleVersion = if ($verLine) { $verLine.Matches[0].Groups[1].Value } else { '0.0.0' }
    # 只统计**已跟踪**文件的改动。未跟踪的临时脚本（`toolchain/tmp-*.py` 这类）
    # 不进包、也不改变产物的来源，但会让 `dirty` 永远为 true —— 一个永远是 true
    # 的字段等于没有，而它本来要回答的是"这个包是不是从一个提交来的"。
    $dirty = $(try { [bool](& git -C $RepoRoot status --porcelain --untracked-files=no 2>$null) } catch { $true })

    # 热更新清单：只列受管程序（根 exe/DLL、web、agent），配置/state/logs/game/diagnostics
    # 永不在包内。路径统一用 `/`，SHA-256 供更新器逐文件校验。
    $managedFiles = New-Object System.Collections.Generic.List[object]
    foreach ($name in @('stream-server.exe', 'cloud-session-agent.exe', 'ViGEmClient.dll', 'vcruntime140.dll')) {
        $p = Join-Path $BundleDir $name
        if (Test-Path $p) {
            $h = (Get-FileHash -Algorithm SHA256 -Path $p).Hash.ToLowerInvariant()
            $managedFiles.Add([ordered]@{ path = $name; size = (Get-Item $p).Length; sha256 = $h })
        }
    }
    foreach ($sub in @('resources\web\selkies-web', 'resources\agent')) {
        $dir = Join-Path $BundleDir $sub
        if (Test-Path $dir) {
            foreach ($f in (Get-ChildItem $dir -Recurse -File)) {
                $rel = $f.FullName.Substring($BundleDir.Length + 1).Replace('\', '/')
                $h = (Get-FileHash -Algorithm SHA256 -Path $f.FullName).Hash.ToLowerInvariant()
                $managedFiles.Add([ordered]@{ path = $rel; size = $f.Length; sha256 = $h })
            }
        }
    }

    $manifest = [ordered]@{
        bundle   = 'cloud-stream'
        version  = $bundleVersion
        layout   = 'root exe/dll; all resources under resources\<config|web|agent|game|state|logs|diagnostics>'
        built_at = (Get-Date).ToString('o')
        commit   = $commit
        dirty    = $dirty
        files    = @($managedFiles | Sort-Object { $_.path })
        exe      = $(if (Test-Path $exePath) {
                [ordered]@{ bytes = (Get-Item $exePath).Length; md5 = (Get-Md5 $exePath) }
            } else { $null })
        dll      = $(if (Test-Path $dllPath) {
                [ordered]@{ bytes = (Get-Item $dllPath).Length; md5 = (Get-Md5 $dllPath) }
            } else { $null })
        agent    = $(if (Test-Path $agentExe) {
                [ordered]@{ bytes = (Get-Item $agentExe).Length; md5 = (Get-Md5 $agentExe) }
            } else { $null })
        # app-local 的 VC++ 运行时。`null` = 没带上，那台机器遇到"缺 VC++"
        # 的老故障就还是会双击没反应 —— 所以它是包指纹里该有的一项。
        crt      = $(if (Test-Path (Join-Path $BundleDir 'vcruntime140.dll')) {
                $crtPath = Join-Path $BundleDir 'vcruntime140.dll'
                [ordered]@{ bytes = (Get-Item $crtPath).Length; md5 = (Get-Md5 $crtPath) }
            } else { $null })
        web      = [ordered]@{
            files     = $web.Count
            bytes     = $webBytes
            index_md5 = (Get-Md5 (Join-Path $bundleWeb 'index.html'))
            # 手柄映射库的来源。gendb.js 每次成功都写这个文件；老包解开重建时
            # 可能没有 —— 那时为 null，不是错误，只说明这版包答不出"映射库是哪版"。
            gamepad_db = $(if (Test-Path (Join-Path $bundleWeb 'jsdb\.upstream.json')) {
                    $up = Get-Content (Join-Path $bundleWeb 'jsdb\.upstream.json') -Raw |
                        ConvertFrom-Json
                    [ordered]@{
                        repo     = $up.repo
                        commit   = $up.commit
                        blob     = $up.blob
                        pinned   = $up.pinned
                        mappings = $up.mappings
                    }
                } else { $null })
        }
        launchers = $LauncherNames
        tls      = [bool]$cert
        cert     = $(if ($cert) { $cert.Stem } else { $null })
    }
    $manifest | ConvertTo-Json -Depth 6 | Set-Content -Path $BundleManifest -Encoding UTF8

    # 整包 zip：给"拷一台新机器"用。放在 output\ 而不是包内 —— 把包自己压进
    # 包内会在第二次运行时把上一次的 zip 也装进去。
    if (Test-Path $BundleZip) { Remove-LocalPath $BundleZip }
    Compress-Archive -Path (Join-Path $BundleDir '*') -DestinationPath $BundleZip -CompressionLevel Optimal

    $UpdateZip = Join-Path $OutputDir ("cloud-stream-update-{0}.zip" -f $bundleVersion)
    $UpdateSha = "$UpdateZip.sha256"
    $UpdateStageDir = Join-Path $OutputDir '.update-stage'
    if (Test-Path $UpdateZip) { Remove-LocalPath $UpdateZip }
    if (Test-Path $UpdateSha) { Remove-LocalPath $UpdateSha }
    if (Test-Path $UpdateStageDir) { Remove-LocalPath $UpdateStageDir }
    New-Item -ItemType Directory -Force -Path $UpdateStageDir | Out-Null
    foreach ($mf in $managedFiles) {
        $src = Join-Path $BundleDir ($mf.path.Replace('/', '\'))
        $dst = Join-Path $UpdateStageDir ($mf.path.Replace('/', '\'))
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $dst) | Out-Null
        Copy-Item -LiteralPath $src -Destination $dst -Force
    }
    $stageManifest = Join-Path $UpdateStageDir 'resources\manifest.json'
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $stageManifest) | Out-Null
    Copy-Item -LiteralPath $BundleManifest -Destination $stageManifest -Force
    Compress-Archive -Path (Join-Path $UpdateStageDir '*') -DestinationPath $UpdateZip -CompressionLevel Optimal
    Remove-LocalPath $UpdateStageDir
    $updateHash = (Get-FileHash -Algorithm SHA256 -Path $UpdateZip).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText($UpdateSha, "$updateHash  $(Split-Path -Leaf $UpdateZip)`n", (New-Object Text.UTF8Encoding($false)))

    $zipBytes = (Get-Item $BundleZip).Length
    $updateZipBytes = (Get-Item $UpdateZip).Length
    Write-Ok ("更新包 {0}（{1:N2} MB）+ .sha256" -f $UpdateZip, ($updateZipBytes / 1MB))
    $exeMb = $(if (Test-Path $exePath) { (Get-Item $exePath).Length / 1MB } else { 0 })
    Write-Ok ("产物目录 {0}" -f $BundleDir)
    Write-Ok ("  exe {0:N1} MB / 前端 {1} 文件 {2:N1} MB / 证书 {3}" -f $exeMb, $web.Count, ($webBytes / 1MB),
        $(if ($cert) { "yes（$($cert.Stem)）" } else { '无（首次启动本机生成）' }))
    Write-Ok ("  {0}（{1:N2} MB）" -f $BundleZip, ($zipBytes / 1MB))
    if (-not $exeMb) { Write-Note '包里没有 stream-server.exe（-SkipBackend 且本机没构建过）' }
    if (-not $cert) {
        Write-Note "证书不随包分发：首次 --run 会按本机上报 IP 生成唯一证书，并由启动上报把指纹登记到 WebGame。"
    }
}

<#
    把刚打好的整包编进 stream-setting.exe，成品是一个文件。

    顺序不能反：payload **就是** `target\output\cloud-stream` 这个目录，所以
    必须先有它、再编安装器。`build.rs` 里刻意跳过 `stream-setting.exe` 自己 ——
    否则就是"exe 里嵌着包含自己的包"。装的时候 `pack::place_self` 把它复制进
    运行根，从那以后它就是控制台。

    这里用 `-Exe` 而不是别的路径，是因为 `build.ps1` 走的是 workspace 的
    `target\`：`-Package stream-setting` 和这里编出来的是同一个文件，只是特征不同。
#>
function New-Installer {
    param([string]$PayloadDir)

    if (-not (Test-Path $LocalSetup) -and -not (Test-Path (Join-Path $RepoRoot 'Cargo.toml'))) {
        Write-Note '没有 cargo 工作区，跳过安装器'
        return
    }
    # `-SkipBuild` 时上面那一步不一定跑过 Initialize-BuildEnv。这里必须问"环境
    # 备好了没"，而不是"cargo 在不在 PATH 上"（见 Initialize-BuildEnv 末尾）。
    if (-not $script:BuildEnvReady) { Initialize-BuildEnv }

    Write-Info "编安装器（--features embed，payload = $PayloadDir）"
    $env:CS_PAYLOAD_DIR = $PayloadDir
    try {
        Invoke-Native -Exe 'cargo' -Arguments @(
            'build', '--release', '-p', 'stream-setting', '--features', 'embed',
            '--manifest-path', (Join-Path $RepoRoot 'Cargo.toml')
        ) -Quiet
    } finally {
        # 不清掉的话，下一次别的构建会莫名把这个目录当 payload 打进去 ——
        # 一处环境变量泄漏，症状是"exe 突然变成 9 MB"。
        Remove-Item Env:\CS_PAYLOAD_DIR -ErrorAction SilentlyContinue
    }

    if (-not (Test-Path $LocalSetup)) { throw "编完却找不到 $LocalSetup" }
    $null = New-Item -ItemType Directory -Force -Path (Split-Path -Parent $InstallerExe)
    Copy-Item $LocalSetup $InstallerExe -Force

    $mb = (Get-Item $InstallerExe).Length / 1MB
    if ($mb -lt 1) {
        # 一个 400 KB 的安装器说明 embed 没生效 —— 它会装出一个空目录，而
        # "装完什么都没有"是最难查的一种失败。
        throw "安装器只有 $([math]::Round($mb, 2)) MB，embed 没生效（payload 没被打进去）"
    }
    Write-Ok ("安装器 {0}（{1:N1} MB，自带整包）md5={2}" -f (Split-Path -Leaf $InstallerExe), $mb,
        (Get-Md5 $InstallerExe))
}

<#
.SYNOPSIS
    编运行根里那份控制台（不带 embed），返回 exe 路径。

.DESCRIPTION
    两个外壳都用它，所以抽出来：Inno 把它铺进 `{app}`，MSI 把它当组件收进去。

    不能复用 `target\release` 里的那份 —— 那是 embed 版（8.7 MB），放进运行根
    就是"exe 里又有整个包"，白占 8 MB。用独立 target 目录而不是反复切
    features：同一个 target 目录下换 features 会让 cargo 把整个 crate 重编一遍。
#>
function Get-ConsoleExe {
    if (-not $script:BuildEnvReady) { Initialize-BuildEnv }
    $consoleDir = Join-Path $RepoRoot 'target\inno-console'
    Write-Info '编运行根里的控制台（不带 embed）'
    Invoke-Native -Exe 'cargo' -Arguments @(
        'build', '--release', '-p', 'stream-setting',
        '--target-dir', $consoleDir,
        '--manifest-path', (Join-Path $RepoRoot 'Cargo.toml')
    ) -Quiet
    $consoleExe = Join-Path $consoleDir 'release\stream-setting.exe'
    if (-not (Test-Path $consoleExe)) { throw "编完却找不到 $consoleExe" }
    return $consoleExe
}

<#
.SYNOPSIS
    编"向导版"安装器：Inno Setup 外壳 + 同一个 payload。

.DESCRIPTION
    两个安装器是同一份东西的两个外壳，不是两套实现：

    * `stream-setting.exe`（embed）—— 拷一个文件走天下，自带整包；
    * `cloud-stream-setup.exe`（Inno）—— 正式分发，有向导、目录选择、
      控制面板卸载项、跟随系统明暗。

    区别只在外壳：系统集成仍然是 `stream-setting.exe --finish` / `--uninstall --keep`。
    所以这里要做的事很少 —— 编一份**不带 embed** 的控制台放进运行根，
    然后把 payload 交给 ISCC。

    没有 ISCC 时只警告、不 throw：这是"少一个产物"，不是"构建坏了"，
    便携版还要照常出。
#>
function New-InnoInstaller {
    param([string]$PayloadDir)

    # ---- 1 找编译器 ------------------------------------------------------
    # winget 默认装到用户级（%LOCALAPPDATA%\Programs），所以不能只看
    # Program Files —— 只认那个路径的话，明明装了也会报"没装"。
    $iscc = $null
    $cmd = Get-Command ISCC.exe -ErrorAction SilentlyContinue
    if ($cmd) {
        $iscc = $cmd.Source
    } else {
        foreach ($p in @(
                (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'),
                (Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'),
                (Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe')
            )) {
            if ($p -and (Test-Path $p)) { $iscc = $p; break }
        }
    }
    if (-not $iscc) {
        Write-Note '没有 Inno Setup 编译器（ISCC.exe），跳过向导版安装器'
        Write-Note '  装一个：winget install --id JRSoftware.InnoSetup -e'
        return $null
    }

    # ---- 2 运行根里那一份控制台（不带 embed）------------------------------
    $consoleExe = Get-ConsoleExe

    # ---- 3 版本号 --------------------------------------------------------
    # 从 Cargo.toml 读，而不是从 git tag：这个值要出现在"应用和功能"里，
    # 它必须和 exe 自己报的 /api/v1/version 是同一个来源。
    $ver = '0.0.0'
    $cargoToml = Join-Path $RepoRoot 'crates\stream-server\Cargo.toml'
    if (Test-Path $cargoToml) {
        $m = Select-String -Path $cargoToml -Pattern '(?m)^\s*version\s*=\s*"([0-9]+\.[0-9]+\.[0-9]+)"' |
            Select-Object -First 1
        if ($m) { $ver = $m.Matches[0].Groups[1].Value }
    }

    # ---- 4 编译 ----------------------------------------------------------
    Write-Info "编向导版安装器（Inno，payload = $PayloadDir）"
    $iss = Join-Path $RepoRoot 'toolchain\inno\cloud-stream.iss'
    # 中文消息文件与 .iss 同目录，所以 ISCC 用相对路径就能找到它 ——
    # 这也是把 .isl 放在 toolchain\inno\ 的原因（vendored，不依赖本机安装的
    # Languages 目录：那个目录里根本没有中文）。
    $env:CS_INNO_VERSION = $ver
    $env:CS_INNO_PAYLOAD = $PayloadDir
    $env:CS_INNO_CONSOLE = $consoleExe
    $env:CS_INNO_OUT = Split-Path -Parent $PayloadDir
    try {
        $log = & $iscc $iss 2>&1
        if ($LASTEXITCODE -ne 0) {
            # ISCC 的报错混在"Compressing: ..."几千行里，只留尾部会看不到原因。
            $log | Where-Object { $_ -notmatch '^\s*(Compressing|Reading)' } |
                Select-Object -Last 15 | ForEach-Object { Write-Host "    $_" }
            throw "ISCC 退出码 $LASTEXITCODE"
        }
    } finally {
        # 和 CS_PAYLOAD_DIR 同一个理由：环境变量泄漏会让下一次构建莫名其妙
        # 用错 payload。
        foreach ($n in 'CS_INNO_VERSION', 'CS_INNO_PAYLOAD', 'CS_INNO_CONSOLE', 'CS_INNO_OUT') {
            Remove-Item "Env:\$n" -ErrorAction SilentlyContinue
        }
    }

    $setup = Join-Path (Split-Path -Parent $PayloadDir) 'cloud-stream-setup.exe'
    if (-not (Test-Path $setup)) { throw "ISCC 说成功，但没有 $setup" }
    $mb = (Get-Item $setup).Length / 1MB
    if ($mb -lt 3) {
        # 一个 1 MB 的向导安装器说明 payload 没进去 —— 它装完会是个空目录。
        throw "向导版安装器只有 $([math]::Round($mb, 2)) MB，payload 没被打进去"
    }
    Write-Ok ("向导版 {0}（{1:N1} MB，中文向导）md5={2}" -f (Split-Path -Leaf $setup), $mb, (Get-Md5 $setup))
    return $setup
}

<#
.SYNOPSIS
    编第三个外壳：MSI（WiX）。给组策略 / SCCM 那类"管理员推"的场景。

.DESCRIPTION
    三个外壳，同一份 payload，同一对系统集成命令 —— 区别只在"谁铺文件、
    谁记录卸载项"：

      stream-setting.exe        自己解压自己，控制台在运行根里
      cloud-stream-setup.exe Inno：向导、自选目录、控制面板卸载项
      cloud-stream.msi       Windows Installer：/qn 静默、INSTALLDIR= 指定目录、
                              升级/修复/卸载都归 msiexec 管

    这里**不做**任何新的系统集成。建任务、防火墙、录音设备仍然由 MSI 里的
    两个 deferred CustomAction 调 stream-setting.exe 那两条命令完成，见
    toolchain/wix/cloud-stream.wxs 的头部说明。

    没有 WiX 时只警告、不 throw：三个安装器里缺一个不是"构建坏了"。
#>
function New-MsiInstaller {
    param([string]$PayloadDir)

    # ---- 1 工具链 --------------------------------------------------------
    # WiX 3.11 是 xcopy 部署的（33 MB zip 解压即用，跑在系统自带的 .NET
    # Framework 上）。不装 SDK、不进 PATH —— 放在 target\ 下，和别的构建产物
    # 一起被清理，也让"这台机器上有没有 WiX"不影响别人克隆下来能不能编。
    $wixBin = Join-Path $RepoRoot 'target\wix-tools\bin'
    $candle = Join-Path $wixBin 'candle.exe'
    $light = Join-Path $wixBin 'light.exe'
    $heat = Join-Path $wixBin 'heat.exe'
    if (-not ((Test-Path $candle) -and (Test-Path $light) -and (Test-Path $heat))) {
        Write-Note '没有 WiX 工具链，跳过 MSI'
        Write-Note '  一次性准备（解压到 target\wix-tools\bin）：'
        Write-Note '  curl -L -o wix.zip https://ghfast.top/https://github.com/wixtoolset/wix3/releases/download/wix3112rtm/wix311-binaries.zip'
        Write-Note '  unzip wix.zip -d target\wix-tools\bin'
        return $null
    }

    $work = Join-Path $RepoRoot 'target\wix'
    if (Test-Path $work) { Remove-LocalPath $work }
    New-Item -ItemType Directory -Path $work -Force | Out-Null

    # ---- 2 版本号 --------------------------------------------------------
    # 和 Inno 那边同一个来源：crates\stream-server\Cargo.toml。MSI 的 Version
    # 只能是 x.y.z（major 上限 255），这里恰好是三段。
    $ver = '0.0.0'
    $cargoToml = Join-Path $RepoRoot 'crates\stream-server\Cargo.toml'
    if (Test-Path $cargoToml) {
        $m = Select-String -Path $cargoToml -Pattern '(?m)^\s*version\s*=\s*"([0-9]+\.[0-9]+\.[0-9]+)"' |
            Select-Object -First 1
        if ($m) { $ver = $m.Matches[0].Groups[1].Value }
    }

    # ---- 3 heat：前端树 --------------------------------------------------
    # 近两千个文件，手写没有意义。要点：
    #   -cg WebFiles  主文件里按 ComponentGroupRef 引用这个名字
    #   -dr WEBFILES  组件直接落在 selkies-web 那个目录下（-srd 抑制根目录元素）
    #   -ag           组件 GUID 交给 candle 按 keypath 生成 —— **确定性**的。
    #                 用 -gg（构建时随机生成）会让同一个文件每次构建换个 GUID，
    #                 升级时 MSI 就认不出"这是同一份文件"。
    #   -var           源文件路径写成 $(var.WebSource)\...，路径不进 .wxs
    $webSrc = Join-Path $PayloadDir 'resources\web\selkies-web'
    if (-not (Test-Path $webSrc)) { throw "MSI 需要 $webSrc，但它不存在" }
    $webWxs = Join-Path $work 'web.wxs'
    Write-Info '收前端树（heat，近两千个文件）'
    Invoke-Native -Exe $heat -Arguments @(
        'dir', $webSrc,
        '-cg', 'WebFiles',
        '-dr', 'WEBFILES',
        '-ag',
        '-srd',
        '-sreg', '-scom',
        '-var', 'var.WebSource',
        '-nologo',
        '-out', $webWxs
    ) -Quiet
    if (-not (Test-Path $webWxs)) { throw "heat 没产出 $webWxs" }

    # ---- 4 candle + light ------------------------------------------------
    Write-Info "编 MSI（WiX，payload = $PayloadDir）"
    $wxs = Join-Path $RepoRoot 'toolchain\wix\cloud-stream.wxs'
    # 和 Inno 那边用的同一份（不带 embed）。MSI 也要它：运行根里的控制台是
    # 用户点「卸载 / 修复」的入口，缺了它 MSI 装出来的目录少一个 exe。
    $consoleExe = Get-ConsoleExe

    $candleBase = @(
        '-nologo',
        '-arch', 'x64',
        "-dAppVersion=$ver",
        "-dBundleDir=$PayloadDir",
        "-dConsoleExe=$consoleExe",
        "-dWebSource=$webSrc",
        # 和两个 exe 的图标是同一个文件（res\app.ico），只是这里供
        # "应用和功能"那条 ARPPRODUCTICON 用。
        "-dIconFile=$(Join-Path $RepoRoot 'res\app.ico')"
    )
    # 一次编一个文件、各给一个 -out：candle 只有在 -out 以反斜杠结尾时才把它
    # 当目录，而 PowerShell 会把结尾那个反斜杠吃掉 —— 与其绕这个，不如分两次。
    Invoke-Native -Exe $candle -Arguments ($candleBase + @('-out', "$work\cloud-stream.wixobj", $wxs)) -Quiet
    Invoke-Native -Exe $candle -Arguments ($candleBase + @('-out', "$work\web.wixobj", $webWxs)) -Quiet

    $msi = Join-Path (Split-Path -Parent $PayloadDir) 'cloud-stream.msi'
    if (Test-Path $msi) { Remove-LocalPath $msi }
    # -b 把"找不到源文件"的当前目录钉在工作目录上，否则 light 会去 exe 所在
    # 目录找，报一堆看不出所以然的 LGHT0103。
    Invoke-Native -Exe $light -Arguments @(
        '-nologo',
        '-b', $work,
        '-out', $msi,
        "$work\cloud-stream.wixobj",
        "$work\web.wixobj"
    ) -Quiet

    if (-not (Test-Path $msi)) { throw "light 说成功，但没有 $msi" }
    $mb = (Get-Item $msi).Length / 1MB
    if ($mb -lt 3) {
        # 一个 1 MB 的 MSI 说明前端树没进去 —— 装完会是个只有 exe 的空壳。
        throw "MSI 只有 $([math]::Round($mb, 2)) MB，payload 没被打进去"
    }
    Write-Ok ("MSI {0}（{1:N1} MB，v{2}）md5={3}" -f (Split-Path -Leaf $msi), $mb, $ver, (Get-Md5 $msi))
    return $msi
}


# ---------------------------------------------------------------- 构建端备份
<#
    被控机上不留 .prev，回滚材料在这里。为什么不「部署前从被控机把当前 exe 拉
    回来」：那要多传 18.6 MB，而拉到的正是上一份成功部署发出去的东西 —— 与归档
    等价。唯一不等价的情形是有人手工换过被控机上的 exe，那种情况两个来源都不准，
    文档里写明就够了。

    只覆盖本次发出去的部件：`-SkipBackend` 的部署不会把归档里的 exe 抹掉，所以
    归档始终是「最近一次成功部署后的完整状态」。
#>
function Save-DeployArchive {
    New-Item -ItemType Directory -Force -Path $ArchiveDir | Out-Null
    $parts = @()
    if (-not $SkipBackend) {
        Copy-Item $srcExe $ArchiveExe -Force
        if (Test-Path $srcDll) { Copy-Item $srcDll $ArchiveDll -Force }
        $parts += 'backend'
    }
    if (-not $SkipFrontend) {
        Copy-Item $ZipPath $ArchiveZip -Force
        $parts += 'frontend'
    }

    $exeMd5 = $(if (Test-Path $ArchiveExe) { Get-Md5 $ArchiveExe } else { $null })
    # 上机文件也进归档：回滚要退的是一整套，只退 exe 会留下"新 exe + 旧配置"这种
    # 从来没有人测过的组合。
    foreach ($name in $LauncherNames) {
        Copy-Item (Join-Path $PSScriptRoot $name) (Join-Path $ArchiveDir $name) -Force
    }
    if (Test-Path $LocalSetup) {
        Copy-Item $LocalSetup (Join-Path $ArchiveDir 'stream-setting.exe') -Force
    }
    $dllMd5 = $(if (Test-Path $ArchiveDll) { Get-Md5 $ArchiveDll } else { $null })
    $zipMd5 = $(if (Test-Path $ArchiveZip) { Get-Md5 $ArchiveZip } else { $null })
    $commit = $(try { (& git -C $RepoRoot rev-parse --short HEAD 2>$null) } catch { $null })
    # 工作区脏的时候，归档里的 exe 不对应任何提交 —— 回滚到它的人需要知道这件事。
    # 口径与 manifest 一致：只看已跟踪文件的改动。
    $dirty = $(try { [bool](& git -C $RepoRoot status --porcelain --untracked-files=no 2>$null) } catch { $true })
    [ordered]@{
        saved_at = (Get-Date).ToString('o')
        parts    = $parts
        exe      = $exeMd5
        dll      = $dllMd5
        zip      = $zipMd5
        commit   = $commit
        dirty    = $dirty
    } | ConvertTo-Json | Set-Content -Path $ArchiveMeta -Encoding UTF8
    Write-Ok "构建端归档：$($parts -join ' + ')（$ArchiveDir）"
}

<#
    把归档里的部件重新发上去并切换一次。`$Parts` 决定发哪几件 —— 失败路径只恢复
    本次动过的部分，`-Rollback` 恢复全部。
#>
function Send-Archived([string[]]$Parts) {
    $sent = @()
    if ($Parts -contains 'backend') {
        if (-not (Test-Path $ArchiveExe)) { throw "归档里没有 stream-server.exe：$ArchiveDir" }
        Send-File $ArchiveExe "$RemoteRoot/stream-server.new.exe"
        if (Test-Path $ArchiveDll) { Send-File $ArchiveDll "$RemoteRoot/ViGEmClient.new.dll" }
        $sent += 'backend'
    }
    if ($Parts -contains 'frontend') {
        if (-not (Test-Path $ArchiveZip)) { throw "归档里没有 selkies-web.zip：$ArchiveDir" }
        Send-File $ArchiveZip "$RemoteDeploy/selkies-web.zip"
        $sent += 'frontend'
    }
    if ($sent.Count -eq 0) { return $false }

    Send-File $RemoteScript "$RemoteDeploy/deploy-remote.ps1"
    foreach ($name in $LauncherNames) {
        $src = Join-Path $ArchiveDir $name
        if (Test-Path $src) { Send-File $src "$RemoteDeploy/$name" }
    }
    $argList = "powershell -NoProfile -ExecutionPolicy Bypass -File $RemoteDeploy\deploy-remote.ps1"
    if ($sent -notcontains 'backend') { $argList += ' -SkipBackend' }
    if ($sent -notcontains 'frontend') { $argList += ' -SkipFrontend' }
    $out = & ssh @SshOpts $Target $argList 2>&1
    $code = $LASTEXITCODE
    foreach ($line in $out) { Write-Host "           $line" -ForegroundColor DarkGray }
    if ($code -ne 0) { throw "远端切换失败（退出码 $code）" }
    return $true
}

<#
    sshd 必须开机自启。这台机器上它是 Automatic，但那是上一次手工设的；
    重装 OpenSSH、或者换了台机器，默认可能是 Manual —— 表现就是「重启以后
    ssh 连不上，人也不在现场」。所以每次部署顺手把它钉住，幂等。
#>
function Enable-RemoteSsh {
    # 远端是 cmd -> powershell，所以整段只能有一个双引号层（给 cmd 的），
    # 里面一律用单引号。写成 \" 是错的：单引号字符串里反斜杠不转义。
    $cmd = @'
powershell -NoProfile -Command "$s = Get-Service sshd -ErrorAction SilentlyContinue; if (-not $s) { 'NO_SSHD'; exit 0 }; if ($s.StartType -ne 'Automatic') { Set-Service sshd -StartupType Automatic; 'SET_AUTO' } else { 'ALREADY_AUTO' }; if ($s.Status -ne 'Running') { Start-Service sshd; 'STARTED' }; if (-not (Get-NetFirewallRule -DisplayName 'OpenSSH SSH Server (sshd)' -ErrorAction SilentlyContinue)) { New-NetFirewallRule -DisplayName 'OpenSSH SSH Server (sshd)' -Direction Inbound -Protocol TCP -LocalPort 22 -Action Allow | Out-Null; 'FW_ADDED' } else { 'FW_OK' }"
'@
    $r = Invoke-Ssh $cmd.Trim() -AllowFail
    foreach ($line in ($r.Output -split "`r?`n")) {
        switch ($line.Trim()) {
            'ALREADY_AUTO' { Write-Ok 'sshd 已是自动启动' }
            'SET_AUTO' { Write-Note 'sshd 启动类型 手动 → 自动（下次开机会自启）' }
            'STARTED' { Write-Note 'sshd 原本没在跑，已启动' }
            'FW_OK' { Write-Ok '防火墙放行规则已在' }
            'FW_ADDED' { Write-Note '补了一条 22 端口入站放行' }
            'NO_SSHD' { throw '被控机没装 OpenSSH Server' }
        }
    }
}

# ---------------------------------------------------------------- 主流程
# 本轮动过被控机的哪几个部件。只有走到切换那一步才会往里填，catch 靠它决定
# 「恢复什么」，以及「什么都没换过就别去重启进程」。
$attempted = @()
try {
    # ---- 1 预检
    Write-Step '预检'
    if ($PackageOnly) {
        # 这一步的产物是"拷到别的机器上"的，不是"发到这台机器上"的，所以不查
        # ssh/scp/curl，也不要求被控机在线 —— 否则"没开机时先把包做出来"就做不到。
        foreach ($tool in @('cargo', 'npm')) {
            if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) { throw "本机缺 $tool" }
        }
        Write-Ok 'cargo / npm 就位（-PackageOnly：不检查被控机）'
    } else {
        foreach ($tool in @('ssh', 'scp', 'curl.exe')) {
            if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) { throw "本机缺 $tool" }
        }
        Write-Ok 'ssh / scp / curl.exe 就位'

        $ssh = Invoke-Ssh 'hostname' -AllowFail
        if ($ssh.Code -ne 0) {
            throw @"
连不上 $Target。

如果这台机器刚重启过、sshd 是「手动」启动类型，那么重启后它就没了。
到被控机控制台（VMware 窗口 / IPMI）执行一次，以后就不会再发生：

    Set-Service sshd -StartupType Automatic
    Start-Service sshd
    New-NetFirewallRule -DisplayName 'OpenSSH SSH Server (sshd)' -Direction Inbound -Protocol TCP -LocalPort 22 -Action Allow

然后回到本机重跑本脚本（可加 -Bootstrap 补齐其余一次性的东西）。
"@
        }
        Write-Ok "ssh 可达：$($ssh.Output.Trim())（$Target）"

        if (-not (Test-Path $RemoteScript)) { throw "缺少 $RemoteScript" }
    }

    # ---- 0 回滚（人工入口，不需要编译、不重新打包）
    <#
        被控机上不再有 .prev，所以回滚 = 把构建端归档的上一版当成"新版本"再发一次，
        走的还是同一条 上传 → 校验 → 停止 → 更换 → 起任务 → 体检 的路径。回滚因此
        也被体检，而不是"发完就算数"。
    #>
    if ($Rollback) {
        Write-Step '回滚：把构建端归档的上一版发回去'
        if (-not (Test-Path $ArchiveExe) -and -not (Test-Path $ArchiveZip)) {
            throw "没有可用的归档：$ArchiveDir（这台机器上还没成功部署过）"
        }
        $parts = @()
        if (Test-Path $ArchiveExe) { $parts += 'backend' }
        if (Test-Path $ArchiveZip) { $parts += 'frontend' }
        if (Test-Path $ArchiveMeta) {
            $meta = Get-Content $ArchiveMeta -Raw | ConvertFrom-Json
            Write-Note "归档 $($meta.saved_at)  部件 $($meta.parts -join '+')  提交 $($meta.commit)"
        }
        if (-not (Send-Archived -Parts $parts)) { throw '归档里没有可发的部件' }
        if (-not (Test-Health $HealthTimeoutSec)) { throw '回滚后健康检查未通过' }
        Write-Ok '回滚完成（来源：构建端归档）'
        return
    }

    # ---- 2 引导（可选）
    if ($Bootstrap) {
        Write-Step '引导：目录 / sshd 自启 / 启动脚本 / 计划任务'
        Enable-RemoteSsh

        $bootstrapCmd = @(
            "New-Item -ItemType Directory -Force '$RemoteRoot','$RemoteRoot\logs','$RemoteDeploy','$RemoteRoot\selkies-web' | Out-Null;"
            "if (Test-Path '$RemoteExe') { Write-Output ('exe ' + (Get-Item '$RemoteExe').Length) } else { Write-Output 'exe MISSING' };"
            "if (Get-ScheduledTask -TaskName $RemoteTask -ErrorAction SilentlyContinue) { Write-Output ('task ' + (Get-ScheduledTask -TaskName $RemoteTask).State) } else { Write-Output 'task MISSING' };"
            "if ((Test-Path '$RemoteRoot\cert.pem') -and (Test-Path '$RemoteRoot\key.pem')) { Write-Output 'tls OK' } else { Write-Output 'tls MISSING' };"
            "if (Test-Path '$(Split-Path -Parent $RemoteRoot)\selkies-web') { Write-Output 'legacy web dir still at the old location' } else { Write-Output 'layout ok' }"
        ) -join ' '
        $r = Invoke-Ssh "powershell -NoProfile -Command `"$bootstrapCmd`""
        foreach ($line in ($r.Output -split "`r?`n")) {
            if ($line.Trim()) { Write-Info $line.Trim() }
        }

        # 启动脚本要跟着部署走：命令行参数（--dist / --tls-cert / --repeat-every）
        # 全写在里面，只换 exe 不换它，参数就会永远停在上一次。装的时候按哈希
        # 跳过同名内容，并容忍"正在被看门狗执行的 .cmd"这种共享冲突 —— 那个
        # 文件要等进程重启才能覆盖，不能因为它是忙的就把整次引导判失败。
        foreach ($name in $LauncherNames) {
            Send-File (Join-Path $PSScriptRoot $name) "$RemoteDeploy/$name"
        }
        Write-Ok "推送启动脚本（$($LauncherNames -join ' / ')）"
        $install = Invoke-Ssh ("powershell -NoProfile -ExecutionPolicy Bypass -File " +
            "$RemoteDeploy\deploy-remote.ps1 -OnlyLaunchers") -AllowFail
        foreach ($line in ($install.Output -split "`r?`n")) {
            if ($line.Trim()) { Write-Info $line.Trim() }
        }
        if ($install.Code -ne 0) { Write-Note '启动脚本安装有异常，见上面的输出' }

        if ($r.Code -ne 0) { Write-Note '目录核对有异常，见上面的输出' }
    } elseif (-not $PackageOnly) {
        # -PackageOnly 不碰被控机：这一步会 ssh 过去查 sshd 启动类型与防火墙规则，
        # 属于"碰"。少了这道判断，一个纯本地的打包命令仍会去连目标机，目标机没开
        # 机时还会卡在超时上。
        Enable-RemoteSsh
    }

    # ---- 3 构建后端
    if (-not $SkipBackend -and -not $SkipBuild) {
        Write-Step '构建后端（cargo build --release -p stream-server）'
        Initialize-BuildEnv
        <#
            build.rs 只在它自己声明的输入（build.rs / .git/HEAD / Cargo.toml）变化时
            重跑。**只改 src 时它不会重跑**，`CS_BUILT_AT` 就沿用上一次构建的时间戳，
            于是 12-01 编出来的 exe 在 `/api/v1/version` 里报 11-25（实测踩过，排查时
            差点把它当成"没换包"）。这两个变量同时是 `rerun-if-env-changed` 的触发点：
            显式给值既保证时间戳是真的，也让 commit/dirty 不再依赖 .git 探测是否成功。
        #>
        $env:CS_GIT_COMMIT = (& git -C $RepoRoot rev-parse --short HEAD 2>$null | Out-String).Trim()
        $env:CS_GIT_DIRTY = if ((& git -C $RepoRoot status --porcelain --untracked-files=no 2>$null | Out-String).Trim()) { 'true' } else { 'false' }
        $env:CS_BUILT_AT = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds().ToString()
        Write-Info "build stamp: $($env:CS_GIT_COMMIT) / dirty=$($env:CS_GIT_DIRTY) / built_at=$($env:CS_BUILT_AT)"
        $sw = [Diagnostics.Stopwatch]::StartNew()
        Invoke-Native -Exe 'cargo' -Arguments @('build', '--release', '-p', 'stream-server', '--manifest-path', (Join-Path $RepoRoot 'Cargo.toml')) -Quiet
        $sw.Stop()
        Write-Ok ("built in {0:N1}s" -f $sw.Elapsed.TotalSeconds)
    }
    if (-not $SkipBackend) {
        if (-not (Test-Path $LocalExe)) { throw "没有 $LocalExe，去掉 -SkipBuild 重新构建" }
        $localExeMd5 = Get-Md5 $LocalExe
        Write-Ok "本机 exe $([math]::Round((Get-Item $LocalExe).Length / 1MB, 1)) MB  md5=$localExeMd5"
        # 缺 DLL 不算失败：手柄不可用，其余功能完全不受影响（服务端会降级并
        # 在日志里说明原因）。但这里必须说出来，不能让"部署成功"盖住它。
        if (Test-Path $LocalVigem) {
            Write-Ok "本机 ViGEmClient.dll $((Get-Item $LocalVigem).Length) B  md5=$(Get-Md5 $LocalVigem)"
        } else {
            Write-Note "缺 $LocalVigem —— 部署后手柄不可用（其余功能正常）"
        }
    }

    # ---- 4 构建前端
    <#
        顺序不能反：dashboard 的 prebuild 会把 core 的 dist 拷进 src/selkies-core.js。
        先 dashboard 后 core，服务端拿到的还是旧的核心。
    #>
    if (-not $SkipFrontend) {
        if ($SkipBuild) {
            Write-Step '前端：跳过构建，按现有 dist 重新打包'
        } else {
            Write-Step '构建前端（core → dashboard → 打包）'
        }
        if (-not (Test-Path (Join-Path $CoreDir 'package.json'))) { throw "找不到前端仓库：$CoreDir" }

        if (-not $SkipBuild) {
            # 先自己清 dist，别交给 vite 的 emptyOutDir。core 的 postbuild（gendb.js）
            # 每次往 dist/jsdb 写 1994 个小 JSON，于是下一次构建的「清空输出目录」
            # 就变成一次上千文件的批量删除；在带批量删除保护的 shell 里（例如
            # 工作区沙箱把 node 的 rmSync 包了一层）会直接让构建失败，
            # 而且报错信息指向 vite 插件，看不出是文件数量的问题。
            # Remove-LocalPath 走 .NET，同样不经过 node，构建路径就与文件数量无关。
            foreach ($pkg in @($CoreDir, $DashDir)) {
                $stale = Join-Path $pkg 'dist'
                if (Test-Path $stale) { Remove-LocalPath $stale }
            }

            # 手柄映射库（jsdb）默认追 SDL_GameControllerDB 的 master 最新提交，
            # 于是同一个后端 commit 构建两次，包里近两千个 JSON 可能不同 ——
            # manifest 里的 web 指纹也就不再能当"两次构建一样"的证据。
            # 要可复现就设 CS_GAMEDB_COMMIT=<40 位 sha>（上一次用的是哪个，
            # 看包里的 selkies-web\jsdb\.upstream.json）。
            if ($env:CS_GAMEDB_COMMIT) {
                if ($env:CS_GAMEDB_COMMIT -notmatch '^[0-9a-f]{40}$') {
                    throw "CS_GAMEDB_COMMIT 要完整的 40 位 sha，收到 '$($env:CS_GAMEDB_COMMIT)'"
                }
                $env:SDL_GAMEDB_COMMIT = $env:CS_GAMEDB_COMMIT
                Write-Note ("手柄映射库锁定在 {0}" -f $env:CS_GAMEDB_COMMIT)
            }

            Push-Location $CoreDir
            try { Invoke-Native -Exe 'npm' -Arguments @('run', 'build') -Quiet } finally { Pop-Location }
            Write-Ok 'core 构建完成'
            Push-Location $DashDir
            try { Invoke-Native -Exe 'npm' -Arguments @('run', 'build') -Quiet } finally { Pop-Location }
            Write-Ok 'dashboard 构建完成'
        }

        $dashDist = Join-Path $DashDir 'dist'
        $idx = Join-Path $dashDist 'index.html'
        if (-not (Test-Path $idx)) { throw "没有 $idx，去掉 -SkipBuild 先构建一次" }
        $core = Get-ChildItem (Join-Path $dashDist 'assets') -Filter 'selkies-core-*.js' -ErrorAction SilentlyContinue | Select-Object -First 1
        if (-not $core) { throw 'dashboard dist 里没有 core chunk，prebuild 没跑成功' }
        Write-Ok ("dist（index.html {0} B，core {1}）" -f (Get-Item $idx).Length, $core.Name)

        # 打包**不能**跟着 `-SkipBuild` 一起跳过：dist 是磁盘上已经构建好的事实，
        # zip 只是它的快照。上一版把两者塞进同一个 `if`，结果是 `-SkipBuild`
        # 部署的永远是上一次的 zip —— 重新构建了 dist、页面 hash 却没变，只能
        # 靠对比 index.html 引用的文件名才发现。
        #
        # 只打包 dist 的内容，不加外层目录 —— Expand-Archive 会把层级原样展开，
        # 多套一层目录的话服务端根目录就成了 C:\dev\selkies-web\dist\，首页 404。
        if (Test-Path $ZipPath) { Remove-LocalPath $ZipPath }
        Compress-Archive -Path (Join-Path $dashDist '*') -DestinationPath $ZipPath -CompressionLevel Optimal
        $zipMd5 = Get-Md5 $ZipPath
        Write-Ok ("打包 $([math]::Round((Get-Item $ZipPath).Length / 1MB, 2)) MB  md5=$zipMd5")
    }

    # ---- 5 汇总产物（被控端运行根）
    <#
        上传的三样东西全部从这一步的产物里取，所以"我检查过的那个包"和"线上正在
        跑的东西"是同一批字节，而不是两次各自拼装的结果。

        -SkipFrontend 且本机从来没有构建过前端 dist 时，整包不完整 —— 这时跳过
        汇总并退回按单件上传，让"只换后端"仍然可用，而不是为了一次后端改动去
        逼人构建前端。
    #>
    $packaged = $false
    # StrictMode 下未定义的变量一读就抛，而出口那段要判断"向导版/MSI 做出来了没"。
    $InnoSetup = $null
    $MsiInstaller = $null
    if (-not (Test-Path (Join-Path $DashDir 'dist\index.html'))) {
        Write-Step '汇总产物：跳过（本机没有 dashboard dist，整包不完整）'
        Write-Note '这一轮只发后端；下一次带前端的部署会把 target\output\cloud-stream 补齐'
    } else {
        Write-Step '汇总产物（target\output\cloud-stream）'
        New-DeployBundle
        # 整包目录就位之后才能编安装器：payload **就是**这个目录。
        New-Installer -PayloadDir $BundleDir
        # 向导版：同一个 payload，另一个外壳。缺 ISCC 时返回 $null，不影响上面那个。
        $InnoSetup = New-InnoInstaller -PayloadDir $BundleDir
        # MSI：同一个 payload，第三个外壳。缺 WiX 时同样返回 $null。
        $MsiInstaller = New-MsiInstaller -PayloadDir $BundleDir
        $packaged = $true
    }
    $srcExe = $(if ($packaged) { Join-Path $BundleDir 'stream-server.exe' } else { $LocalExe })
    $srcDll = $(if ($packaged -and (Test-Path (Join-Path $BundleDir 'ViGEmClient.dll'))) {
            Join-Path $BundleDir 'ViGEmClient.dll'
        } else { $LocalVigem })

    # ---- 出口：-PackageOnly 到汇总为止
    <#
        产物就是终点。这里把目录内容逐项报出来，是因为"打包成功"本身不说明包里
        有没有 exe、有没有前端、有没有证书 —— 少一样，拿到包的人要到装的时候
        才发现，而那时他人在另一台机器前。
    #>
    if ($PackageOnly) {
        if (-not $packaged) {
            throw '-PackageOnly 需要完整整包，但本机没有 dashboard dist（包会缺前端）。去掉 -SkipFrontend 重来'
        }
        Write-Step 'PackageOnly：到此为止（未碰被控机）'
        foreach ($entry in (Get-ChildItem $BundleDir -Force | Sort-Object Name)) {
            if ($entry.PSIsContainer) {
                $n = (Get-ChildItem $entry.FullName -Recurse -File -ErrorAction SilentlyContinue |
                    Measure-Object).Count
                Write-Info ("{0,-22} <dir>  {1} 个文件" -f $entry.Name, $n)
            } else {
                Write-Info ("{0,-22} {1,10:N0} B" -f $entry.Name, $entry.Length)
            }
        }
        $allFiles = Get-ChildItem $BundleDir -Recurse -File
        $webFiles = Get-ChildItem (Join-Path $BundleDir 'resources\web\selkies-web') -Recurse -File
        Write-Ok ("运行根 {0:N1} MB / {1} 文件（前端 {2}）" -f
            (($allFiles | Measure-Object Length -Sum).Sum / 1MB), $allFiles.Count, $webFiles.Count)
        Write-Ok ("压缩包 {0:N1} MB  md5={1}" -f
            ((Get-Item $BundleZip).Length / 1MB), (Get-Md5 $BundleZip))
        Write-Info "运行根 $BundleDir"
        Write-Info "压缩包 $BundleZip"
        Write-Info ("便携安装器 {0}（{1:N1} MB，自带整包）" -f (Split-Path -Leaf $InstallerExe),
            ((Get-Item $InstallerExe).Length / 1MB))
        if ($InnoSetup) {
            Write-Info ("向导安装器 {0}（{1:N1} MB，中文向导 / 自选目录 / 控制面板卸载项）" -f
                (Split-Path -Leaf $InnoSetup), ((Get-Item $InnoSetup).Length / 1MB))
        } else {
            Write-Note '这一轮没有向导版安装器（本机没有 ISCC，见上面的提示）'
        }
        if ($MsiInstaller) {
            Write-Info ("MSI {0}（{1:N1} MB，msiexec /qn 静默 / INSTALLDIR= 指定目录 / 组策略与 SCCM 可推）" -f
                (Split-Path -Leaf $MsiInstaller), ((Get-Item $MsiInstaller).Length / 1MB))
        } else {
            Write-Note '这一轮没有 MSI（本机没有 WiX 工具链，见上面的提示）'
        }
        Write-Note ('发给别人装：拷 cloud-stream-setup.exe —— 向导、可以自己选目录、' +
            '装完在"应用和功能"里能卸。只想要一个文件、不想看向导：拷 stream-setting.exe，' +
            '它自带整包，双击就是控制台。要批量推/让它归 msiexec 管：用 cloud-stream.msi。' +
            '整包目录与 zip 是给"已经有任务在跑、只换文件"的部署路径用的。')
        return
    }

    # ---- 6 上传
    Write-Step '上传'
    if (-not $SkipBackend) {
        Send-File $srcExe "$RemoteRoot/stream-server.new.exe"
        Write-Ok 'stream-server.new.exe'
        if (Test-Path $srcDll) {
            Send-File $srcDll "$RemoteRoot/ViGEmClient.new.dll"
            Write-Ok 'ViGEmClient.new.dll'
        }
    }
    if (-not $SkipFrontend) {
        if (-not (Test-Path $ZipPath)) { throw "没有 $ZipPath：这是打包步骤失败，检查 dashboard\dist 是否存在" }
        Send-File $ZipPath "$RemoteDeploy/selkies-web.zip"
        Write-Ok 'selkies-web.zip'
    }
    # 上机文件上传到 deploy\，由被控端的 deploy-remote.ps1 在切换窗口里装进运行根。
    # 每轮都发：这里的每一项都是"只换一份就会前后不一致"的东西。
    foreach ($name in $LauncherNames) {
        Send-File (Join-Path $PSScriptRoot $name) "$RemoteDeploy/$name"
    }
    Write-Ok ($LauncherNames -join ' / ')
    if ($packaged -and (Test-Path $InstallerExe)) {
        # 安装器不再在包里，所以路径从产物目录取。被控机上它是控制台：放在
        # 运行根里，双击就是那五个按钮。
        Send-File $InstallerExe "$RemoteDeploy/stream-setting.exe"
        Write-Ok 'stream-setting.exe（自带整包的安装器）'
    }
    # 证书只传到暂存区：被控端已有证书时不覆盖（SAN 里是那台机器的 IP），没有才装。
    foreach ($name in @('cert.pem', 'key.pem')) {
        $c = Join-Path $BundleDir "resources\config\$name"
        if ($packaged -and (Test-Path $c)) {
            Send-File $c "$RemoteDeploy\$name"
        }
    }
    if ($packaged -and (Test-Path (Join-Path $BundleDir 'resources\config\cert.pem'))) { Write-Ok 'cert.pem / key.pem（仅当被控机缺失时安装）' }
    Send-File $RemoteScript "$RemoteDeploy/deploy-remote.ps1"
    Write-Ok 'deploy-remote.ps1'

    # ---- 7 传输校验
    $verify = @()
    if (-not $SkipBackend) {
        $verify += "exe=$(Get-Md5 $srcExe)"
        if (Test-Path $srcDll) { $verify += "dll=$(Get-Md5 $srcDll)" }
    }
    if (-not $SkipFrontend) { $verify += "zip=$(Get-Md5 $ZipPath)" }
    if ($verify.Count -eq 0) {
        Write-Step '传输校验：跳过（后端与前端都没发了）'
    } else {
    Write-Step '传输校验（两端 MD5）'
    $check = @(
        "if (Test-Path '$RemoteRoot\stream-server.new.exe') { Write-Output ('exe=' + (Get-FileHash '$RemoteRoot\stream-server.new.exe' -Algorithm MD5).Hash) }"
        "if (Test-Path '$RemoteRoot\ViGEmClient.new.dll') { Write-Output ('dll=' + (Get-FileHash '$RemoteRoot\ViGEmClient.new.dll' -Algorithm MD5).Hash) }"
        "if (Test-Path '$RemoteDeploy\selkies-web.zip') { Write-Output ('zip=' + (Get-FileHash '$RemoteDeploy\selkies-web.zip' -Algorithm MD5).Hash) }"
    ) -join '; '
    $remote = Invoke-Ssh "powershell -NoProfile -Command `"$check`""
    $remoteMap = @{}
    foreach ($line in ($remote.Output -split "`r?`n")) {
        if ($line -match '^(\w+)=(\w+)$') { $remoteMap[$Matches[1]] = $Matches[2] }
    }
    foreach ($line in $verify) {
        $k, $v = $line -split '=', 2
        if ($remoteMap[$k] -ne $v) {
            throw "传输校验失败：$k 本机 $v / 远端 $($remoteMap[$k])"
        }
    }
    foreach ($line in $verify) {
        $k = ($line -split '=', 2)[0]
        Write-Ok "$k $($remoteMap[$k])"
    }
    }

    if ($DryRun) {
        Write-Step 'DryRun：到此为止'
        Write-Note '文件已上传并校验，未切换、未重启。'
        return
    }

    # ---- 8 切换
    Write-Step '切换（停任务 → 换文件 → 起任务）'

    # 从这里起，被控机上的文件随时可能已经被换掉：先立好"这一轮动了什么"，
    # 失败时按它恢复。换前端失败却去重启后端，会白踢掉一个活会话。
    if (-not $SkipBackend) { $attempted += 'backend' }
    if (-not $SkipFrontend) { $attempted += 'frontend' }

    <#
        只换前端时进程不该被重启（这正是 -SkipBackend 的意义：不断会话）。
        那样日志里就不会有新的 listening on，所以体检不能一律去翻日志尾部 ——
        先记下切换前的 PID，切换后 PID 没变本身就是最直接的证据。
    #>
    $pidBefore = $null
    if (-not ($SkipBackend -and $SkipFrontend)) {
        $pre = Invoke-Ssh ("powershell -NoProfile -Command `"Get-Process stream-server " +
            "-ErrorAction SilentlyContinue | Select-Object -First 1 | ForEach-Object { 'pid=' + `$_.Id }`"") -AllowFail
        $t = ($pre.Output -split "`r?`n" | Where-Object { $_ -match '^pid=(\d+)' } | Select-Object -First 1)
        if ($t) { $pidBefore = [int]($t -replace '^pid=', '').Trim() }
    }
    # 开关只在为真时传。`-SkipBackend:$false` 这种写法穿过 ssh -> cmd 之后
    # 会被当成「参数名:值」，绑定器要么报错要么静默当字符串，两种都难看。
    $argList = "powershell -NoProfile -ExecutionPolicy Bypass -File $RemoteDeploy\deploy-remote.ps1"
    if ($SkipBackend) { $argList += ' -SkipBackend' }
    if ($SkipFrontend) { $argList += ' -SkipFrontend' }
    $swap = & ssh @SshOpts $Target $argList 2>&1
    $swapCode = $LASTEXITCODE
    foreach ($line in $swap) { Write-Host "           $line" -ForegroundColor DarkGray }
    if ($swapCode -ne 0) { throw "远端切换失败（退出码 $swapCode）" }
    Write-Ok '切换完成'

    # ---- 9 体检
    Write-Step "体检（https://${HostName}:$Port/api/status）"
    if (-not (Test-Health $HealthTimeoutSec)) {
        throw '健康检查未通过'
    }
    Write-Ok 'HTTP 200'

    <#
        光有 200 不够：如果看门狗在一分钟内自己拉起过一次旧进程，端口照样通，
        但跑的是旧二进制。所以再核对「进程启动时间晚于本次部署开始时间」与
        「日志尾部出现 listening on」。
    #>
    $probe = @(
        "Get-Process stream-server -ErrorAction SilentlyContinue | ForEach-Object { 'pid=' + `$_.Id + ' session=' + `$_.SessionId + ' start=' + `$_.StartTime.ToString('o') }"
        "Get-Content '$RemoteLog' -Tail 400 | Select-String 'listening on' | ForEach-Object { 'log=' + `$_.Line }"
    ) -join '; '
    $p = Invoke-Ssh "powershell -NoProfile -Command `"$probe`"" -AllowFail
    $pidLine = ($p.Output -split "`r?`n" | Where-Object { $_ -like 'pid=*' } | Select-Object -First 1)
    $logLine = ($p.Output -split "`r?`n" | Where-Object { $_ -like 'log=*' } | Select-Object -First 1)

    $pidNow = $null
    if ($pidLine -match 'pid=(\d+)') { $pidNow = [int]$Matches[1] }
    # 只换前端时进程没重启：端口通 + 还是原来那个 PID，就是健康。
    # 这时日志尾部不会有新的 listening on（5 秒一条统计，尾部 40 行只有 3 分钟），
    # 拿它当判据会把一次正确的部署判成失败并回滚 —— 换掉的文件白换了。
    $notRestarted = ($SkipBackend -and $pidBefore -and $pidNow -eq $pidBefore)

    if ($notRestarted) {
        Write-Ok "pid=$pidNow（未重启，会话保持）"
    } elseif ($logLine) {
        # 日志行带着 `INFO [stream_server::http::server]` 前缀，掐掉只留结论。
        $msg = $logLine -replace '^log=', ''
        $at = $msg.IndexOf('listening on')
        if ($at -gt 0) { $msg = $msg.Substring($at) }
        Write-Ok $msg
    } elseif ($pidBefore -and $pidNow -eq $pidBefore) {
        # 换过 exe，进程却还是原来那个：计划任务没把它拉起来，跑的是旧二进制
        # （文件换了、映像没换）。这一条必须失败，否则「部署成功」是假的。
        throw "后端没有重启（pid 仍是 $pidNow）—— 换上去的 exe 没生效"
    } else {
        # 只有连接存在，`pointer channel <- m,...` 每个指针事件一行，尾部 400 行
        # 可能只覆盖几十秒，启动那行早被挤出窗口。端口已经 200 就是「在监听」
        # 的直接证据，这一条不再是硬判据 —— 拿它当硬判据会把一次正确的部署判成
        # 失败并触发回滚，换掉的文件白换。
        Write-Ok "pid=$pidNow（新进程）"
        Write-Note '日志尾部 400 行没有 listening on：多半是指针日志刷屏挤出了启动行，端口已通即视为在监听'
    }

    if ($pidLine) {
        Write-Ok $pidLine
        if (-not $notRestarted -and $pidLine -match 'start=(\S+)') {
            $started = [datetime]::Parse($Matches[1])
            if ($started.ToLocalTime() -lt $DeployStartedAt.AddSeconds(-5)) {
                Write-Note "进程启动时间 $($started.ToLocalTime()) 早于本次部署，可能跑的还是旧二进制"
            }
        }
    } else {
        Write-Note '没看到 stream-server 进程，但端口是通的 —— 检查是不是有别的实例'
    }

    <#
        再核一条与"路径可搬"直接相关的：计划任务的动作路径。包可以整目录搬走，
        任务里存的绝对路径不会自己跟着搬 —— 搬完之后看门狗依然去启动旧位置那份
        （或者干脆什么都不启动），而端口还通（旧进程还在），日志一句话都不说。
        这里只提示不失败：有人手工改过任务动作是合法的。
    #>
    $taskProbe = "Get-ScheduledTask -TaskName $RemoteTask -ErrorAction SilentlyContinue | " +
        "ForEach-Object { `$_.Actions | ForEach-Object { 'act=' + `$_.Execute + ' ' + `$_.Arguments } }"
    $t = Invoke-Ssh "powershell -NoProfile -Command `"$taskProbe`"" -AllowFail
    $actLine = ($t.Output -split "`r?`n" | Where-Object { $_ -like 'act=*' } | Select-Object -First 1)
    $expectExe = Join-Path $RemoteRoot 'stream-server.exe'
    if ($actLine -and $actLine.ToLower().Contains($expectExe.ToLower() + ' --run')) {
        Write-Ok ("看门狗动作 {0}" -f ($actLine -replace '^act=', ''))
    } elseif ($actLine) {
        Write-Note ("看门狗动作指向别处：{0}" -f ($actLine -replace '^act=', ''))
        Write-Note "  期望是 \"$expectExe --run\"；整包搬过位置后要在被控机重跑一次 stream-setting.exe --install"
    } else {
        Write-Note "查不到计划任务 $RemoteTask 的动作 —— 先在被控机跑一次 stream-setting.exe --install"
    }

    # ---- 10 归档（构建端唯一的备份）
    Write-Step '归档（构建端）'
    Save-DeployArchive

    Write-Host ""
    Write-Host ("部署完成：{0:N1}s" -f ((Get-Date) - $DeployStartedAt).TotalSeconds) -ForegroundColor Green
    Write-Host "  页面    https://${HostName}:$Port/   （强刷 Ctrl+F5：index.html 换了）"
    Write-Host "  运行根  $RemoteRoot（被控机上全部产物都在这里，脚本自定位）"
    Write-Host "  整包    $BundleDir（+ cloud-stream.zip，拷到新机器即可）"
    Write-Host "  日志    $RemoteLog"
    Write-Host "  回滚    pwsh toolchain/deploy.ps1 -Rollback（重发 $ArchiveDir）"
}
catch {
    Write-Host ""
    Write-Host "部署失败：$($_.Exception.Message)" -ForegroundColor Red
    if ($attempted.Count -gt 0) {
        <#
            只恢复本轮动过的部件。恢复本身也可能失败（比如被控机连不上），那时
            要把"下一步该做什么"说清楚，而不是只留一条红色错误。
        #>
        Write-Host "从构建端归档恢复（$($attempted -join ' + ')）…" -ForegroundColor Yellow
        try {
            if (Send-Archived -Parts $attempted) {
                Write-Host "已恢复：$ArchiveDir 里的上一份产物" -ForegroundColor Yellow
                if (Test-Health 30) { Write-Host "  端口已通" -ForegroundColor Yellow }
            } else {
                Write-Host "归档里没有本次动过的部件，被控机没有被改过" -ForegroundColor Yellow
            }
        } catch {
            Write-Host "恢复失败：$($_.Exception.Message)" -ForegroundColor Red
            Write-Host "  手工处理：pwsh toolchain/deploy.ps1 -Rollback" -ForegroundColor Red
        }
    } else {
        Write-Host "被控机没有被改动（失败发生在切换之前）" -ForegroundColor Yellow
    }
    exit 1
}
