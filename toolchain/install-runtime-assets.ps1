<#
.SYNOPSIS
  在一台新机器上铺 cloud-stream 运行件（目前是 selkies 前端 bundle），并校验来源哈希。

.DESCRIPTION
  selkies 前端不是我们写的：它是 selkies 发行版的构建产物（index.html + 一个 700 KB 的
  index-*.js + 536 KB 的 selkies-core-*.js + 1996 个 jsdb 键鼠映射）。这些文件以前只在
  C:\Program Files\cloud-stream\selkies-web 存在，换机器就只能"从旧机器拷"，拷错了没人知道。

  现在仓库里放了一份 zip（res/runtime-pkg/selkies-web.zip），哈希钉在
  toolchain/runtime-assets.json 的 bundles 段。本脚本：
    1) 校验 zip 的 sha256（对不上直接停，不铺）；
    2) 已有 selkies-web 时先改名备份为 selkies-web.bak-<yyyyMMddHHmm>，不直接删；
    3) 解包到 <Root>\selkies-web；
    4) 打印铺完后的关键文件大小，方便和清单对照。

  注意：本脚本<b>不</b>碰 stream-server.exe / config.toml / 证书 / games。
  那些是"跟着机器走"的东西（见 docs/runtime-assets.md）。

.PARAMETER Root
  部署根目录，默认 %ProgramFiles%\cloud-stream；自定义安装目录时显式传 -Root。

.PARAMETER Force
  已有 selkies-web 时也覆盖（默认会先备份再覆盖；不加 -Force 时若已存在会停下来问）。

.EXAMPLE
  pwsh -File toolchain\install-runtime-assets.ps1 -Root 'C:\Program Files\cloud-stream' -Force
#>
[CmdletBinding()]
param(
    [string]$Root = (Join-Path $env:ProgramFiles 'cloud-stream'),
    [switch]$Force
)

$ErrorActionPreference = 'Stop'

$repo = Split-Path -Parent $PSScriptRoot
$manifestPath = Join-Path $PSScriptRoot 'runtime-assets.json'
$spec = Get-Content -LiteralPath $manifestPath -Raw -Encoding UTF8 | ConvertFrom-Json

if (-not (Test-Path -LiteralPath $Root)) {
    throw "部署目录不存在：$Root"
}

foreach ($b in $spec.bundles) {
    $zip = Join-Path $repo $b.path
    if (-not (Test-Path -LiteralPath $zip)) {
        throw "仓库里没有 bundle：$zip"
    }
    $h = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash
    if ($h -ne $b.sha256.ToUpperInvariant()) {
        throw "bundle 哈希不符（拒绝铺开）：$zip`n  期望 $($b.sha256)`n  实际 $h"
    }
    $destName = $b.extractTo
    $dest = Join-Path $Root $destName
    if (Test-Path -LiteralPath $dest) {
        if (-not $Force) {
            throw "目标已存在：$dest（确认要覆盖请加 -Force，脚本会先备份）"
        }
        $bak = "$dest.bak-" + (Get-Date -Format 'yyyyMMddHHmm')
        Move-Item -LiteralPath $dest -Destination $bak
        Write-Host "已备份旧目录 -> $bak"
    }
    Expand-Archive -LiteralPath $zip -DestinationPath $Root -Force
    Write-Host ("已铺开 {0} -> {1}" -f $b.path, $dest)
    $idx = Join-Path $dest 'index.html'
    if (Test-Path -LiteralPath $idx) {
        $item = Get-Item -LiteralPath $idx
        Write-Host ("  index.html {0:N0} B sha256={1}" -f $item.Length, (Get-FileHash -LiteralPath $idx -Algorithm SHA256).Hash)
    }
}

Write-Host ""
Write-Host "下一步：pwsh -File toolchain\verify-runtime-assets.ps1 -Root $Root" -ForegroundColor Cyan
