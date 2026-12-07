# 用带时间戳/commit 的方式重编 stream-server（让 /api/v1/version 说真话）。
# 起因：build.rs 只在 build.rs / .git/HEAD / Cargo.toml 变化时重跑，只改 src 时
# CS_BUILT_AT 会沿用上一次构建的值 —— 上一版就是这样把 11-25 的时间戳带到了今天的产物里。
$ErrorActionPreference = 'Stop'
$repo = 'C:\Users\user\Desktop\cloud-stream'
Set-Location $repo

# ---- MSVC 环境（等价于 toolchain\deploy.ps1 的 Initialize-BuildEnv）----
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vsRoot = if (Test-Path $vswhere) { & $vswhere -latest -products * -property installationPath 2>$null } else { $null }
if (-not $vsRoot) { $vsRoot = 'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools' }
$toolset = Get-ChildItem "$vsRoot\VC\Tools\MSVC" -Directory | Sort-Object Name -Descending | Select-Object -First 1
$sdkVer  = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\Include" -Directory |
    Where-Object { $_.Name -match '^10\.\d+\.\d+\.\d+$' } | Sort-Object Name -Descending | Select-Object -First 1
$sdk = "${env:ProgramFiles(x86)}\Windows Kits\10"
$env:PATH = (@("$($toolset.FullName)\bin\Hostx64\x64", "$sdk\bin\$($sdkVer.Name)\x64", "$sdk\bin\x64", "$env:USERPROFILE\.cargo\bin") -join ';') + ';' + $env:PATH
$env:INCLUDE = (@("$($toolset.FullName)\include", "$sdk\Include\$($sdkVer.Name)\ucrt", "$sdk\Include\$($sdkVer.Name)\um", "$sdk\Include\$($sdkVer.Name)\shared", "$sdk\Include\$($sdkVer.Name)\winrt", "$sdk\Include\$($sdkVer.Name)\cppwinrt") -join ';')
$env:LIB = (@("$($toolset.FullName)\lib\x64", "$sdk\Lib\$($sdkVer.Name)\ucrt\x64", "$sdk\Lib\$($sdkVer.Name)\um\x64") -join ';')
$env:LIBOPUS_LIB_DIR = 'C:\dev\opus-static\lib'
$env:LIBOPUS_INCLUDE_DIR = 'C:\dev\opus-static\include'
$env:VCPKG_ROOT = 'C:\dev\vcpkg'
"MSVC $($toolset.Name) / SDK $($sdkVer.Name)"

# ---- 给 build.rs 明确的输入（同时触发 rerun）----
$env:CS_GIT_COMMIT = (& git rev-parse --short HEAD).Trim()
$env:CS_BUILT_AT   = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds().ToString()
$env:CS_GIT_DIRTY  = if ((& git status --porcelain --untracked-files=no) -match '\S') { 'true' } else { 'false' }
"stamp: commit=$($env:CS_GIT_COMMIT) dirty=$($env:CS_GIT_DIRTY) built_at=$($env:CS_BUILT_AT)"

& cargo build --release -p stream-server --offline 2>&1 | Select-Object -Last 15
if ($LASTEXITCODE -ne 0) { throw "cargo build 失败：$LASTEXITCODE" }

$exe = Join-Path $repo 'target\release\stream-server.exe'
$i = Get-Item $exe
"built: $($i.Length) B  $($i.LastWriteTime)"
"sha256: " + (Get-FileHash $exe -Algorithm SHA256).Hash
