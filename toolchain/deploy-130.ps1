$root  = 'C:\Program Files\cloud-stream'
$exe   = Join-Path $root 'stream-server.exe'
$stage = 'C:\Users\client002\AppData\Local\Temp\cs-stage'
$stamp = Get-Date -Format 'yyyyMMdd-HHmm'

"=== 1. 停任务（先禁用，避免失败重启策略把进程拉回来） ==="
$t = Get-ScheduledTask -TaskName 'MCStreamSrv'
"settings: restart_count=$($t.Settings.RestartCount) restart_interval=$($t.Settings.RestartInterval) multi=$($t.Settings.MultipleInstances)"
Disable-ScheduledTask -TaskName 'MCStreamSrv' | Out-Null
Stop-ScheduledTask  -TaskName 'MCStreamSrv' -ErrorAction SilentlyContinue
Start-Sleep -Seconds 1
for ($i = 0; $i -lt 10; $i++) {
    $p = Get-Process stream-server -ErrorAction SilentlyContinue
    if (-not $p) { break }
    $p | ForEach-Object { "kill pid $($_.Id)"; $_ | Stop-Process -Force }
    Start-Sleep -Seconds 1
}
"running now: " + ((Get-Process stream-server -ErrorAction SilentlyContinue | Measure-Object).Count)

"=== 2. 确认可写 ==="
$writable = $false
for ($i = 0; $i -lt 8; $i++) {
    try { $fs = [IO.File]::Open($exe, 'Open', 'ReadWrite', 'None'); $fs.Close(); $writable = $true; break } catch { Start-Sleep -Milliseconds 700 }
}
"writable = $writable"
if (-not $writable) { "ABORT: exe 仍被占用"; Enable-ScheduledTask -TaskName 'MCStreamSrv' | Out-Null; Start-ScheduledTask -TaskName 'MCStreamSrv'; exit 1 }

"=== 3. 就地替换 exe + 覆盖其余文件 ==="
if (-not (Test-Path "$exe.bak-$stamp")) { Copy-Item $exe "$exe.bak-$stamp" -Force }
Copy-Item (Join-Path $stage 'stream-server.exe') $exe -Force
"exe sha = " + (Get-FileHash $exe -Algorithm SHA256).Hash
"exe size= " + (Get-Item $exe).Length
& robocopy $stage $root /E /XF stream-config.toml stream-server.exe /NFL /NDL /NJH /NJS /R:1 /W:1 | Out-Null
"robocopy exit = $LASTEXITCODE (0-7 正常；8 及以上见下)"
if ($LASTEXITCODE -ge 8) { & robocopy $stage $root /E /XF stream-config.toml stream-server.exe /R:1 /W:1 /NP | Select-String -Pattern 'ERROR|错误' | Select-Object -First 10 }

"=== 4. 复核关键文件 ==="
"config intact = " + (Test-Path (Join-Path $root 'stream-config.toml'))
"web index     = " + (Test-Path (Join-Path $root 'selkies-web\index.html'))
"agent exe     = " + (Test-Path (Join-Path $root 'tools\agent\cloud-session-agent.exe'))

"=== 5. 恢复启动 ==="
Enable-ScheduledTask  -TaskName 'MCStreamSrv' | Out-Null
Start-ScheduledTask   -TaskName 'MCStreamSrv'
$ok = $false
$deadline = (Get-Date).AddSeconds(45)
while ((Get-Date) -lt $deadline) {
    Start-Sleep -Milliseconds 800
    $code = & curl.exe -sk -o NUL -w '%{http_code}' --max-time 3 -H 'Authorization: Bearer wHUTup98pWezQyJjAhPZquutLGubdWAu' 'https://127.0.0.1:8080/api/v1/version' 2>$null
    if ("$code" -eq '200') { $ok = $true; break }
}
"api up = $ok"

$vf = "$env:TEMP\v.json"; $hf = "$env:TEMP\h.json"
& curl.exe -sk -H 'Authorization: Bearer wHUTup98pWezQyJjAhPZquutLGubdWAu' -o $vf 'https://127.0.0.1:8080/api/v1/version' 2>$null
& curl.exe -sk -H 'Authorization: Bearer wHUTup98pWezQyJjAhPZquutLGubdWAu' -o $hf 'https://127.0.0.1:8080/api/v1/health' 2>$null
"version: " + ((Get-Content $vf -Raw -Encoding UTF8) -replace '\s+', ' ')
$j = (Get-Content $hf -Raw -Encoding UTF8) | ConvertFrom-Json
"taskbar: " + ($j.taskbar | ConvertTo-Json -Compress)
"kiosk  : enabled=$($j.kiosk.enabled) armed=$($j.kiosk.armed)"
"game   : model=$($j.game.display_model) w=$($j.game.display_width) h=$($j.game.display_height) tw=$($j.game.display_target_width) th=$($j.game.display_target_height) state=$($j.game.state)"
"server : pid=$($j.server.pid) ver=$($j.server.version) up=$($j.server.uptime_s)"
