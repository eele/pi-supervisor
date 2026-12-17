# Create (or refresh) the parallel test fork from the main checkout.
#
# The fork is a *sibling* instance that can run next to the live
# pi-supervisor: different app identifier (own mutex + WebView2 profile),
# private ports, own audit DB, and the host-mutating commands gated. It is a
# TEST HARNESS, never a product build — see ../../AGENTS.md.
#
#   ./make-fork.ps1                     # fork at C:\Users\ele\Tea\pi-supervisor-test
#   ./make-fork.ps1 -ForkDir D:\tmp\pisu-fork
#
# Idempotent: re-copying sources is rsync-ish; the fork's own .pisu/ audit DB
# and target/ (build cache) survive.
param([string]$ForkDir = 'C:\Users\ele\Tea\pi-supervisor-test')
$ErrorActionPreference = 'Stop'

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
Write-Host "repo=$RepoRoot fork=$ForkDir"

if (-not (Test-Path -LiteralPath (Join-Path $ForkDir 'src-tauri'))) {
    New-Item -ItemType Directory -Force -Path $ForkDir | Out-Null
}
$robocopy = "$env:SystemRoot\System32\Robocopy.exe"
if (-not (Test-Path -LiteralPath $robocopy)) { $robocopy = 'robocopy' }
# robocopy exit codes < 8 are success; mirror source trees, keep the fork's
# own target/ + .pisu/ + node_modules untouched (they are not in the source).
foreach ($dir in @('src-tauri', 'src', 'tests', 'scripts', 'e2e-real')) {
    $from = Join-Path $RepoRoot $dir
    if (Test-Path -LiteralPath $from) {
        & $robocopy $from (Join-Path $ForkDir $dir) /E /XD target node_modules .pisu `
            /XF build.log build.exit test.log test.exit fork.pid /NFL /NDL /NJH /NJS |
            Out-Null
        if ($LASTEXITCODE -ge 8) { throw "robocopy $dir failed (code $LASTEXITCODE)" }
    }
}
foreach ($file in @('package.json', 'package-lock.json', 'tsconfig.json', 'vite.config.ts')) {
    $src = Join-Path $RepoRoot $file
    if (Test-Path -LiteralPath $src) {
        Copy-Item -LiteralPath $src -Destination (Join-Path $ForkDir $file) -Force
    }
}

# Apply the isolation patch (identifier/productName, PI_PS_PORT/PI_BRIDGE_PORT/
# PI_NOTIFY_PORT, PI_SU_HOME, command gates). git apply --check first so a
# drifted fork fails loudly instead of half-patching.
$patch = Join-Path $PSScriptRoot 'fork-isolation.patch'
$gitApply = @('-c', 'core.autocrlf=false', '-c', 'core.safecrlf=false', 'apply')
Push-Location $ForkDir
try {
    # Native stderr under $ErrorActionPreference=Stop is a terminating error in
    # PS 7.x, and "not yet applied" shows up as stderr: run the probes in
    # continue mode and judge by exit code only.
    $prevEap = $ErrorActionPreference; $ErrorActionPreference = 'Continue'
    $prevNap = $PSNativeCommandUseErrorActionPreference
    $PSNativeCommandUseErrorActionPreference = $false
    $null = git ($gitApply + @('--reverse', '--check', $patch)) 2>$null
    $reverseOk = ($LASTEXITCODE -eq 0)
    $null = git ($gitApply + @('--check', $patch)) 2>$null
    $forwardOk = ($LASTEXITCODE -eq 0)
    $ErrorActionPreference = $prevEap; $PSNativeCommandUseErrorActionPreference = $prevNap
    if ($reverseOk) {
        Write-Host 'fork-isolation.patch already applied'
    } elseif ($forwardOk) {
        git ($gitApply + @($patch))
        if ($LASTEXITCODE -ne 0) { throw 'git apply failed' }
        Write-Host 'fork-isolation.patch applied'
    } else {
        throw 'fork-isolation.patch neither applies nor reverses: the fork tree drifted, inspect by hand'
    }
} finally { Pop-Location }

Write-Host "fork ready: $ForkDir  (next: build-fork.ps1)"
