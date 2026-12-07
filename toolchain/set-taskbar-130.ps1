$cfg = 'C:\Program Files\cloud-stream\stream-config.toml'
$bak = "$cfg.bak-$(Get-Date -Format 'yyyyMMdd-HHmm')"
Copy-Item $cfg $bak -Force
"backup = $bak"

$raw = [IO.File]::ReadAllText($cfg, [Text.Encoding]::UTF8)
if ($raw -notmatch '(?m)^\s*taskbar\s*=') {
    $sep = if ($raw.EndsWith("`n")) { '' } else { "`r`n" }
    $add = $sep + "# 任务栏：auto 跟 kiosk 走；always 有观看者就藏；never 从不藏。`r`n" + "taskbar = 'always'`r`n"
    [IO.File]::WriteAllText($cfg, $raw + $add, (New-Object Text.UTF8Encoding($false)))
    "appended taskbar = 'always'"
} else {
    "taskbar 键已存在，未改动"
}

"=== 回读尾部 ==="
Get-Content $cfg -Encoding UTF8 | Select-Object -Last 4 | ForEach-Object { "  |$_|" }

"=== 语法自检：--print-config ==="
$exe = 'C:\Program Files\cloud-stream\stream-server.exe'
$out = & $exe --config $cfg --print-config 2>&1
$out | Select-String -Pattern 'taskbar|kiosk\b|width|height' | ForEach-Object { $_.Line }

"=== 重启计划任务 ==="
Disable-ScheduledTask -TaskName 'MCStreamSrv' | Out-Null
Stop-ScheduledTask  -TaskName 'MCStreamSrv' -ErrorAction SilentlyContinue
Get-Process stream-server -ErrorAction SilentlyContinue | ForEach-Object { "kill $($_.Id)"; $_ | Stop-Process -Force }
Start-Sleep -Seconds 2
Enable-ScheduledTask -TaskName 'MCStreamSrv' | Out-Null
Start-ScheduledTask  -TaskName 'MCStreamSrv'
Start-Sleep -Seconds 4

$hf = "$env:TEMP\h3.json"
& curl.exe -sk -H 'Authorization: Bearer wHUTup98pWezQyJjAhPZquutLGubdWAu' -o $hf 'https://127.0.0.1:8080/api/v1/health' 2>$null
$j = (Get-Content $hf -Raw -Encoding UTF8) | ConvertFrom-Json
"taskbar = " + ($j.taskbar | ConvertTo-Json -Compress)
"server  = pid $($j.server.pid) up $($j.server.uptime_s)s"
