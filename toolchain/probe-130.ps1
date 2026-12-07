$ErrorActionPreference = 'Continue'
"whoami = " + (whoami)
"host   = " + (hostname)
$exe = 'C:\Program Files\cloud-stream\stream-server.exe'
if (Test-Path $exe) {
    $i = Get-Item $exe
    "exe    = $($i.Length) B  $($i.LastWriteTime)"
    "sha256 = " + (Get-FileHash $exe -Algorithm SHA256).Hash
} else {
    "exe    = <missing>"
}
"svc    = " + ((Get-Service sshd).Status)
Get-Service | Where-Object { $_.Name -match 'cloud|stream' } | ForEach-Object { "service: $($_.Name) $($_.Status) $($_.StartType)" }
Get-ScheduledTask | Where-Object { $_.TaskName -match 'cloud|stream' } | ForEach-Object { "task: $($_.TaskPath)$($_.TaskName) $($_.State)" }
try { (Invoke-RestMethod 'https://192.168.59.130:8080/api/v1/version' -SkipCertificateCheck -Headers @{Authorization='Bearer wHUTup98pWezQyJjAhPZquutLGubdWAu'} -TimeoutSec 10) | ConvertTo-Json -Compress } catch { "version api: $($_.Exception.Message)" }
