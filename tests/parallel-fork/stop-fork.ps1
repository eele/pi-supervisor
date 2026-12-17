# stop-fork.ps1 — kill the fork BY PID ONLY.
#
# `taskkill /IM pi-supervisor.exe` is forbidden in this harness: the fork
# binary keeps the cargo package name (pi-supervisor.exe), so an image-name
# kill would take down the LIVE instance too (and with it this sandbox's own
# MCP / SSH path). WebView2 spawns msedgewebview2.exe children that outlive
# the app by seconds — /T cleans the tree we own.
param([string]$Fork = 'C:\Users\ele\Tea\pi-supervisor-test')

$pidFile = Join-Path $Fork 'fork.pid'
if (-not (Test-Path $pidFile)) { Write-Output 'no fork.pid — nothing to stop'; exit 0 }
$forkPid = (Get-Content $pidFile | Select-Object -First 1).Trim()
$live = (Get-Process pi-supervisor -ErrorAction SilentlyContinue | Select-Object -Expand Id) -join ','
Write-Output "pi-supervisor pids before: $live (fork pid from file: $forkPid)"
Start-Process -FilePath 'taskkill' -ArgumentList @('/PID', $forkPid, '/T', '/F') -WindowStyle Hidden -Wait
Start-Sleep -Seconds 2
$after = (Get-Process pi-supervisor -ErrorAction SilentlyContinue | Select-Object -Expand Id) -join ','
Write-Output "pi-supervisor pids after : $after"
if ($after -notmatch '\d') { Write-Output 'WARNING: no pi-supervisor process left — the live instance should still be running!' }
