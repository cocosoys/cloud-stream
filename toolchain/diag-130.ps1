$root  = 'C:\Program Files\cloud-stream'
$stage = 'C:\Users\client002\AppData\Local\Temp\cs-stage'
$log   = 'C:\Users\client002\AppData\Local\Temp\robolog.txt'
"=== whoami / elevation ==="
whoami
"elevated = " + ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
"=== 占用 cloud-stream 的进程 ==="
Get-Process | Where-Object { $_.Path -like '*cloud-stream*' } | ForEach-Object { "$($_.Id) $($_.ProcessName) $($_.Path)" }
"=== 直接试写 exe ==="
try { $fs = [IO.File]::Open("$root\stream-server.exe", 'Open', 'ReadWrite', 'None'); "writable"; $fs.Close() } catch { "WRITE FAIL: $($_.Exception.Message)" }
"=== 目录 ACL 摘要 ==="
(Get-Acl $root).Access | ForEach-Object { "$($_.IdentityReference) $($_.FileSystemRights) $($_.AccessControlType)" }
"=== robocopy 明细 ==="
& robocopy $stage $root /E /XF stream-config.toml /R:1 /W:1 /LOG:$log /NP | Out-Null
"exit = $LASTEXITCODE"
Get-Content $log | Where-Object { $_ -match 'ERROR|错误|拒绝|denied' } | Select-Object -First 30
