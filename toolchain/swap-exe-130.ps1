$root = 'C:\Program Files\cloud-stream'
$exe  = Join-Path $root 'stream-server.exe'
$new  = 'C:\Users\client002\AppData\Local\Temp\stream-server-1156.exe'
"incoming sha = " + (Get-FileHash $new -Algorithm SHA256).Hash

"=== 停任务 ==="
Disable-ScheduledTask -TaskName 'MCStreamSrv' | Out-Null
Stop-ScheduledTask  -TaskName 'MCStreamSrv' -ErrorAction SilentlyContinue
Get-Process stream-server -ErrorAction SilentlyContinue | ForEach-Object { "kill $($_.Id)"; $_ | Stop-Process -Force }
Start-Sleep -Seconds 2
$inv = @(Get-Process | Where-Object { $_.Path -like '*cloud-stream*' } | ForEach-Object { "$($_.Id):$($_.ProcessName)" })
"still alive: " + ($inv -join ' ')

"=== 替换 ==="
Copy-Item $new $exe -Force
"deployed sha = " + (Get-FileHash $exe -Algorithm SHA256).Hash
"deployed size= " + (Get-Item $exe).Length

"=== 顺带把上一轮写坏的那行注释改成干净的一行 ==="
$cfg = Join-Path $root 'stream-config.toml'
$lines = [IO.File]::ReadAllLines($cfg, [Text.Encoding]::UTF8)
$out = @()
foreach ($l in $lines) {
    # 只删那一条被写坏的注释：它是唯一同时以 # 开头又提到 always 的行
    if ($l -match '^#.*always') { continue }
    $out += $l
}
if ($out.Count -lt $lines.Count) {
    [IO.File]::WriteAllLines($cfg, $out, (New-Object Text.UTF8Encoding($false)))
    "removed $($lines.Count - $out.Count) broken comment line(s)"
} else { "no broken comment found" }
"tail: " + (($out | Select-Object -Last 2) -join ' | ')

"=== 起服务 ==="
Enable-ScheduledTask -TaskName 'MCStreamSrv' | Out-Null
Start-ScheduledTask  -TaskName 'MCStreamSrv'
$ok = $false
$deadline = (Get-Date).AddSeconds(45)
while ((Get-Date) -lt $deadline) {
    Start-Sleep -Milliseconds 800
    $code = & curl.exe -sk -o NUL -w '%{http_code}' --max-time 3 -H 'Authorization: Bearer wHUTup98pWezQyJjAhPZquutLGubdWAu' 'https://127.0.0.1:8080/api/v1/version' 2>$null
    if ("$code" -eq '200') { $ok = $true; break }
}
"api up = $ok"
$vf = "$env:TEMP\v2.json"; $hf = "$env:TEMP\h4.json"
& curl.exe -sk -H 'Authorization: Bearer wHUTup98pWezQyJjAhPZquutLGubdWAu' -o $vf 'https://127.0.0.1:8080/api/v1/version' 2>$null
& curl.exe -sk -H 'Authorization: Bearer wHUTup98pWezQyJjAhPZquutLGubdWAu' -o $hf 'https://127.0.0.1:8080/api/v1/health' 2>$null
"version: " + ((Get-Content $vf -Raw -Encoding UTF8) -replace '\s+', ' ')
$j = (Get-Content $hf -Raw -Encoding UTF8) | ConvertFrom-Json
"taskbar: " + ($j.taskbar | ConvertTo-Json -Compress)
