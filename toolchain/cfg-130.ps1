$cfg  = 'C:\Program Files\cloud-stream\stream-config.toml'
$hf   = "$env:TEMP\h2.json"
& curl.exe -sk -H 'Authorization: Bearer wHUTup98pWezQyJjAhPZquutLGubdWAu' -o $hf 'https://127.0.0.1:8080/api/v1/health' 2>$null
$j = (Get-Content $hf -Raw -Encoding UTF8) | ConvertFrom-Json
"=== game 段全部键 ==="
$j.game.PSObject.Properties | ForEach-Object { "  $($_.Name) = $($_.Value)" }
"=== 配置里的 kiosk / taskbar 行（原样输出） ==="
$lines = Get-Content $cfg -Encoding UTF8
for ($i = 0; $i -lt $lines.Count; $i++) { if ($lines[$i] -match '^\s*(kiosk|taskbar|width|height)\s*=') { "line $($i+1): " + $lines[$i] } }
"=== 文件末尾 3 行 ==="
$lines | Select-Object -Last 3 | ForEach-Object { "  |$_|" }
"=== 是否 UTF8 BOM ==="
$b = [IO.File]::ReadAllBytes($cfg)[0..2]; ($b | ForEach-Object { $_.ToString('X2') }) -join ' '
