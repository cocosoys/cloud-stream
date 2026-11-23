<#
.SYNOPSIS
  编译被控端会话代理 cloud-session-agent.exe（.NET Framework 4.x，单文件、无依赖）。

.DESCRIPTION
  这个 exe 是 WebGame 插件与 cloud-stream 之间的"手"：插件通过它在云机上
  起 JVM、传 --username、读进服日志、按需锁/解锁桌面。它以前只存在于云机的
  工作区里（丢一次就没人能重建），现在源码在 tools/cloud-session-agent.cs，
  用这个脚本产出。

  编译用系统自带的 csc（.NET Framework 4.0 的 C# 5 编译器），不引第三方包，
  所以断网、干净机器都能重建。

.PARAMETER Out
  输出路径，默认 <repo>\target\cloud-session-agent.exe。

.PARAMETER Clean
  先删旧产物再编。

.EXAMPLE
  pwsh -File toolchain\build-cloud-session-agent.ps1
#>
[CmdletBinding()]
param(
    [string]$Out = "",
    [switch]$Clean
)

$ErrorActionPreference = 'Stop'

$repo = Split-Path -Parent $PSScriptRoot
$src = Join-Path $repo 'tools\cloud-session-agent.cs'
if (-not (Test-Path -LiteralPath $src)) {
    throw "源码不存在：$src"
}
if ([string]::IsNullOrWhiteSpace($Out)) {
    $Out = Join-Path $repo 'target\cloud-session-agent.exe'
}
$outDir = Split-Path -Parent $Out
if (-not (Test-Path -LiteralPath $outDir)) {
    New-Item -ItemType Directory -Force -Path $outDir | Out-Null
}
if ($Clean -and (Test-Path -LiteralPath $Out)) {
    Remove-Item -LiteralPath $Out -Force
}

$csc = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
if (-not (Test-Path -LiteralPath $csc)) {
    $csc = Join-Path $env:WINDIR 'Microsoft.NET\Framework\v4.0.30319\csc.exe'
}
if (-not (Test-Path -LiteralPath $csc)) {
    throw '找不到 csc.exe（需要 .NET Framework 4.x）'
}

& $csc /nologo /target:exe /platform:anycpu /optimize+ /warn:4 `
    /r:System.IO.Compression.dll `
    /r:System.IO.Compression.FileSystem.dll `
    /out:"$Out" "$src"
if ($LASTEXITCODE -ne 0) {
    throw "csc 退出码 $LASTEXITCODE"
}
$item = Get-Item -LiteralPath $Out
$sha = (Get-FileHash -LiteralPath $Out -Algorithm SHA256).Hash
Write-Host ("built {0} ({1:N0} B) sha256={2}" -f $item.FullName, $item.Length, $sha)
