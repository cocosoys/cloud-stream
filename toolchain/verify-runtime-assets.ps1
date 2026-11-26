<#
.SYNOPSIS
  核对一台机器上的 cloud-stream 运行件是否齐全、是否是"发出去的那份"。

.DESCRIPTION
  背景：串流能不能跑，不只取决于 stream-server.exe 本身 —— selkies 前端 bundle、
  证书、agent、JRE、游戏目录、config.toml 的键，少一样都表现成"页面打开了但黑屏"
  或"插件说机器在线却起不来游戏"。这些文件以前谁也没入库，换台机器全靠人肉复制。

  本脚本按 toolchain/runtime-assets.json 逐项核对：
    - 存在性 / 类型（文件、目录）
    - 大小下限（防 0 字节占位）
    - 数量下限（通配路径，如 selkies-web/jsdb/**/*.json）
    - 固定哈希（只对"发行产物"：selkies bundle、agent 源码）
    - config.toml 的键集合（不查值：fps/令牌/证书路径按机器不同）
    - index.html 里引用的 ./assets/* 是否都在
  config.toml 里的令牌只打印"已设置/未设置"，不回显内容。

.PARAMETER Root
  部署根目录，默认 %ProgramFiles%\cloud-stream；自定义安装目录时显式传 -Root。

.PARAMETER Manifest
  清单路径，默认 <repo>\toolchain\runtime-assets.json。

.OUTPUTS
  退出码 0 = 全部通过；1 = 有 FAIL。WARN 不影响退出码。

.EXAMPLE
  pwsh -File toolchain\verify-runtime-assets.ps1 -Root 'C:\Program Files\cloud-stream'
  pwsh -File toolchain\verify-runtime-assets.ps1 -Root \\192.168.59.128\cloud-stream
#>
[CmdletBinding()]
param(
    [string]$Root = (Join-Path $env:ProgramFiles 'cloud-stream'),
    [string]$Manifest = ''
)

$ErrorActionPreference = 'Stop'

if ([string]::IsNullOrWhiteSpace($Manifest)) {
    $Manifest = Join-Path $PSScriptRoot 'runtime-assets.json'
}
if (-not (Test-Path -LiteralPath $Manifest)) {
    throw "清单不存在：$Manifest"
}
if (-not (Test-Path -LiteralPath $Root)) {
    throw "部署目录不存在：$Root"
}

$spec = Get-Content -LiteralPath $Manifest -Raw -Encoding UTF8 | ConvertFrom-Json
$fails = 0
$warns = 0
$rows = New-Object System.Collections.Generic.List[object]

function Add-Row([string]$state, [string]$item, [string]$detail) {
    $rows.Add([pscustomobject]@{ State = $state; Item = $item; Detail = $detail }) | Out-Null
}

function Resolve-Items([string]$rel) {
    $p = Join-Path $Root $rel
    if ($rel -match '[\*\?]') {
        # 通配：按最后一个 / 切成"目录 + 文件名模式"，目录里递归找（兼容 a/**/*.json 与 a/b-*.js）
        $pattern = $rel -replace '\\', '/'
        $slash = $pattern.LastIndexOf('/')
        $baseRel = if ($slash -ge 0) { $pattern.Substring(0, $slash) } else { '' }
        $baseRel = ($baseRel -replace '\*\*', '') -replace '\*', ''
        $baseRel = $baseRel.Trim('/')
        $base = if ($baseRel) { Join-Path $Root ($baseRel -replace '/', '\') } else { $Root }
        if (-not (Test-Path -LiteralPath $base)) { return @() }
        $leaf = $pattern.Substring($slash + 1)
        return @(Get-ChildItem -LiteralPath $base -Recurse -File -Force -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -like $leaf })
    }
    if (Test-Path -LiteralPath $p) { return @(Get-Item -LiteralPath $p -Force) }
    return @()
}

foreach ($req in $spec.required) {
    $items = @(Resolve-Items $req.path)
    $label = $req.path
    if ($items.Count -eq 0) {
        Add-Row 'FAIL' $label '不存在'
        $fails++
        continue
    }
    if ($req.type -eq 'dir') {
        if (-not ($items[0].PSIsContainer)) {
            Add-Row 'FAIL' $label '应为目录'
            $fails++
        } else {
            Add-Row 'OK' $label '目录存在'
        }
        continue
    }
    # 通配命中多份时逐份校验；其它情况只有一份
    if ($req.minCount -and $items.Count -lt [int]$req.minCount) {
        Add-Row 'FAIL' $label ("命中 {0} 个，少于要求的 {1}" -f $items.Count, $req.minCount)
        $fails++
        continue
    }
    $bad = 0
    foreach ($it in $items) {
        if ($it.PSIsContainer) {
            Add-Row 'FAIL' $label '应为文件'
            $bad++; continue
        }
        if ($req.minBytes -and $it.Length -lt [long]$req.minBytes) {
            Add-Row 'FAIL' $label ("{0} 只有 {1:N0} B，少于 {2:N0} B" -f $it.Name, $it.Length, $req.minBytes)
            $bad++; continue
        }
        if ($req.sha256) {
            $h = (Get-FileHash -LiteralPath $it.FullName -Algorithm SHA256).Hash
            if ($h -ne $req.sha256.ToUpperInvariant()) {
                Add-Row 'FAIL' $label ("{0} 哈希不符：{1}" -f $it.Name, $h)
                $bad++; continue
            }
        }
    }
    if ($bad -eq 0) {
        $detail = if ($req.sha256) { "大小/哈希通过（{0} 个）" -f $items.Count } else { "存在且大小达标（{0} 个）" -f $items.Count }
        Add-Row 'OK' $label $detail
    } else {
        $fails += $bad
    }
}

# ---- config.toml 键集合（不查值）----
$cfgPath = Join-Path $Root 'config.toml'
if (Test-Path -LiteralPath $cfgPath) {
    $cfg = Get-Content -LiteralPath $cfgPath -Raw -Encoding UTF8
    $present = @{}
    foreach ($m in [regex]::Matches($cfg, '(?m)^\s*([A-Za-z0-9_]+)\s*=')) {
        $present[$m.Groups[1].Value] = $true
    }
    $missing = @()
    foreach ($k in $spec.configKeys) { if (-not $present.ContainsKey($k)) { $missing += $k } }
    if ($missing.Count -gt 0) {
        Add-Row 'FAIL' 'config.toml 键' ('缺：' + ($missing -join ', '))
        $fails++
    } else {
        Add-Row 'OK' 'config.toml 键' ("{0} 个关键项齐全" -f $spec.configKeys.Count)
    }
    if ($present.ContainsKey('auth_token')) {
        if ($cfg -match '(?m)^\s*auth_token\s*=\s*["'']\s*["'']') {
            Add-Row 'WARN' 'config.toml auth_token' '为空（等于不鉴权）'
            $warns++
        } else {
            Add-Row 'OK' 'config.toml auth_token' '已设置（不回显）'
        }
    } else {
        Add-Row 'WARN' 'config.toml auth_token' '未设置（等于不鉴权；受控端与插件必须同值）'
        $warns++
    }
    if ($cfg -match '(?m)^\s*fps\s*=\s*(\d+)') {
        Add-Row 'INFO' 'config.toml fps' ("fps = {0}" -f $Matches[1])
    }
} else {
    Add-Row 'FAIL' 'config.toml' '不存在，无法核对键集合'
    $fails++
}

# ---- index.html 引用的 assets 是否都在 ----
$idx = Join-Path $Root 'selkies-web\index.html'
if (Test-Path -LiteralPath $idx) {
    $html = Get-Content -LiteralPath $idx -Raw -Encoding UTF8
    $refs = [regex]::Matches($html, '(?:src|href)="\./([^"]+)"') | ForEach-Object { $_.Groups[1].Value } |
        Where-Object { $_ -match '^assets/' }
    $miss = @()
    foreach ($r in $refs) {
        $p = Join-Path $Root ('selkies-web\' + ($r -replace '/', '\'))
        if (-not (Test-Path -LiteralPath $p)) { $miss += $r }
    }
    if ($miss.Count -gt 0) {
        Add-Row 'FAIL' 'index.html 引用' ('缺：' + ($miss -join ', '))
        $fails++
    } else {
        Add-Row 'OK' 'index.html 引用' ("{0} 个 assets 全部就位" -f @($refs).Count)
    }
} else {
    Add-Row 'WARN' 'index.html' '不存在，跳过 assets 引用检查'
    $warns++
}

Write-Host ""
Write-Host ("cloud-stream 运行件核对：{0}" -f $Root) -ForegroundColor Cyan
$rows | Format-Table -AutoSize -Wrap | Out-String -Width 200 | Write-Host

$failCount = @($rows | Where-Object { $_.State -eq 'FAIL' }).Count
$warnCount = @($rows | Where-Object { $_.State -eq 'WARN' }).Count
Write-Host ("结果：{0} 项通过，{1} 项失败，{2} 项警告" -f (@($rows | Where-Object { $_.State -eq 'OK' }).Count), $failCount, $warnCount)
if ($failCount -gt 0) { exit 1 }
exit 0
