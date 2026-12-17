# run-fork.ps1 — launch the PARALLEL TEST FORK next to the live instance.
#
# Everything that the live install owns is redirected at launch time:
#   PI_SU_HOME      → its own ps-audit.db (never the real ~/.pi-su one)
#   the exe dir      → its own config.json (ports, service intent, sandbox name)
#   identifier       → own single-instance mutex AND own WebView2 user-data
#                      folder, which is what makes a private CDP port work
#   the CDP port     → 9224 (the repo suites use 9223)
# Prints the PID; kill THAT pid only — never `taskkill /IM pi-supervisor.exe`
# (that name pattern also matches the live instance's process).
param(
    [string]$Fork = 'C:\Users\ele\Tea\pi-supervisor-test',
    [string]$TargetDir = '',
    [int]$CdpPort = 9224,
    [string]$PiSuHome = '',
    [switch]$PublicCdp   # bind CDP on 0.0.0.0 so the SANDBOX can drive the UI
)

$ErrorActionPreference = 'Stop'
if (-not $TargetDir) { $TargetDir = Join-Path $Fork 'target' }
if (-not $PiSuHome) { $PiSuHome = Join-Path $Fork '.pisu' }
# The cargo artifact is named after the PACKAGE (pi-supervisor.exe); the
# productName only renames inside a bundled installer. Accept whichever exists
# — but NEVER by image name: `taskkill /IM pi-supervisor.exe` would also hit
# the LIVE instance, so every kill in this harness goes by PID.
$exe = @(
    (Join-Path $TargetDir 'release\pi-supervisor.exe'),
    (Join-Path $TargetDir 'release\Pi Supervisor Test.exe')
) | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $exe) { throw "fork exe not found under $TargetDir\release (run build-fork.ps1)" }
New-Item -ItemType Directory -Force -Path $PiSuHome | Out-Null

$env:PI_SU_HOME = $PiSuHome
$cdp = "--remote-debugging-port=$CdpPort --remote-allow-origins=*"
if ($PublicCdp) { $cdp = "$cdp --remote-debugging-address=0.0.0.0" }
$env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = $cdp

$p = Start-Process -FilePath $exe -WorkingDirectory (Split-Path $exe) -PassThru
Set-Content -Path (Join-Path $Fork 'fork.pid') -Value $p.Id
Write-Output "fork pid=$($p.Id) exe=$exe pidFile=$(Join-Path $Fork 'fork.pid')"
