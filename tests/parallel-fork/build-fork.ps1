# build-fork.ps1 — background build of the PARALLEL TEST FORK.
#
# Why backgrounded: the host PowerShell MCP caps one command at 600 s and
# 64 KB per stream, so a cargo build must NOT run inside the MCP call. This
# script only LAUNCHES cargo (and reports the PID); the caller polls
# build.log / build.exit from the sandbox over the workspace mount.
#
# Isolation contract (see ../AGENTS.md):
#   * CARGO_TARGET_DIR lives inside the fork → never touches the repo's
#     src-tauri/target and never overwrites an exe the live instance runs.
#   * config.json is written next to the built exe (release config_path =
#     exe dir), with pageant/bridge/notify OFF and hostps on a private port.
param(
    [string]$Fork = 'C:\Users\ele\Tea\pi-supervisor-test',
    [string]$TargetDir = '',
    [switch]$Offline
)

$ErrorActionPreference = 'Stop'
if (-not $TargetDir) { $TargetDir = Join-Path $Fork 'target' }
$env:CARGO_TARGET_DIR = $TargetDir
$src = Join-Path $Fork 'src-tauri'
$log = Join-Path $Fork 'build.log'
$exitFile = Join-Path $Fork 'build.exit'
Remove-Item $exitFile -ErrorAction SilentlyContinue

$cargoArgs = @('build', '--release', '--features', 'custom-protocol')
if ($Offline) { $cargoArgs += '--offline' }

# Wrapper: cargo writes only to files; the exit code is published as a file
# the sandbox can stat. Encoding notes: PowerShell's own `>` writes UTF-16LE
# (reads as spaced-out garbage on the sandbox side of the mount) and cmd's
# redirection is not PowerShell-expandable, so we pipe into Out-File -Encoding
# utf8 with a wide -Width to stop line wrapping.
$inner = "cargo $($cargoArgs -join ' ') 2>&1 | Out-File -FilePath '$log' -Encoding utf8 -Width 4096; Set-Content -Path '$exitFile' -Value `$LASTEXITCODE"
$p = Start-Process -FilePath 'powershell.exe' `
    -ArgumentList @('-NoProfile', '-Command', $inner) `
    -WorkingDirectory $src -WindowStyle Hidden -PassThru
Set-Content -Path (Join-Path $Fork 'build.pid') -Value $p.Id

# Frontend: cargo does NOT run beforeBuildCommand (that is `tauri build`), so
# dist/ must already exist. Ship the isolation config next to the exe.
if (-not (Test-Path (Join-Path $Fork 'dist\index.html'))) {
    Write-Output 'WARN dist/index.html missing — run: npm run build in the fork'
}
$rel = Join-Path $TargetDir 'release'
New-Item -ItemType Directory -Force -Path $rel | Out-Null
Copy-Item (Join-Path $Fork 'tests\parallel-fork\fork.config.json') (Join-Path $rel 'config.json') -Force
Write-Output "started cargo build pid=$($p.Id) log=$log target=$TargetDir"
