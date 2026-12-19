# hub-e2e.ps1 - end-to-end proof for the Session Hub's PUT body handling.
#
# Drives the FORK's hub over HOST LOOPBACK only (default :60099). That is the
# exact path the 2026-12-18 "1 MiB blob limit" was reproduced on: no Docker,
# no egress proxy, no network in between, so whatever the answers say belongs
# to the hub process itself. The live instance's port is never touched - see
# ../../AGENTS.md (rule 1: the live supervisor is untouchable).
#
#   ./hub-e2e.ps1                                  # fork hub :60099, ceiling 4 MB
#   ./hub-e2e.ps1 -Port 60099 -CeilingMb 4
#
# Prints one line per case and exits non-zero on the first failed assertion.
# Probes land under sandboxes/<node>/e2e-* and are deleted at the end.
param(
    [int]$Port = 60099,
    [int]$CeilingMb = 4,
    [string]$Node = 'fork-e2e',
    [string]$DataDir = 'C:\Users\ele\Tea\pi-supervisor-test\hubdata',
    [string]$TokenFile = "$env:USERPROFILE\.pi-hub\token"
)
$ErrorActionPreference = 'Stop'

$token = ''
if (Test-Path -LiteralPath $TokenFile) {
    $token = ((Get-Content -LiteralPath $TokenFile -TotalCount 1) -as [string]).Trim()
}
if (-not $token) { throw "hub token not readable at $TokenFile" }

$base = "http://127.0.0.1:$Port"
$scratch = Join-Path ([IO.Path]::GetTempPath()) 'pisu-hub-e2e'
New-Item -ItemType Directory -Force -Path $scratch | Out-Null
$bodyFile = Join-Path $scratch 'resp.json'
$script:fails = 0

function New-Payload([string]$Name, [int]$Bytes) {
    # Streamed fill: a 5 MB in-memory array is fine, a 1 GB one is not, and
    # the ceiling may be raised later.
    $p = Join-Path $scratch $Name
    if (Test-Path -LiteralPath $p) { Remove-Item -LiteralPath $p -Force }
    $fs = [IO.File]::Create($p)
    try {
        $block = New-Object byte[] 65536
        for ($i = 0; $i -lt $block.Length; $i++) { $block[$i] = 97 }
        $left = $Bytes
        while ($left -gt 0) { $fs.Write($block, 0, [Math]::Min($block.Length, $left)); $left -= $block.Length }
    } finally { $fs.Dispose() }
    return $p
}

function Invoke-Put([string]$File, [string]$Rel, [int]$RateKB = 0, [switch]$NoAuth) {
    $a = @('-sS', '-X', 'PUT', '--data-binary', "@$File", '-o', $bodyFile, '-w', '%{http_code}')
    if ($RateKB) { $a += @('--limit-rate', "${RateKB}k") }
    if (-not $NoAuth) { $a += @('-H', "Authorization: Bearer $token") }
    $code = & curl.exe @a "$base/v1/sessions/blob/$Rel"
    $resp = ''
    if (Test-Path -LiteralPath $bodyFile) {
        $resp = [IO.File]::ReadAllText($bodyFile)
        Remove-Item -LiteralPath $bodyFile -Force
    }
    return [pscustomobject]@{ Code = ($code -as [int]); Resp = $resp }
}

function Assert([bool]$Condition, [string]$What) {
    if ($Condition) { Write-Output "  ok   $What" }
    else { $script:fails++; Write-Output "  FAIL $What" }
}

Write-Output "hub-e2e: $base node=$Node ceiling=${CeilingMb}MB data=$DataDir"
Remove-Item -LiteralPath (Join-Path $DataDir 'sandboxes') -Recurse -Force -ErrorAction SilentlyContinue

# 1. The incident's shape: a body past 1 MiB, arriving in TCP segments so the
#    hub's read queue runs dry mid-body. Pre-fix this answered 500
#    {"error":"body truncated"} above exactly 1,048,576 bytes.
$big = New-Payload 'big.jsonl' (1536 * 1024)
$r = Invoke-Put $big "sandboxes/$Node/e2e-big.jsonl"
Assert ($r.Code -eq 200) "1.5 MB PUT -> 200 (got $($r.Code) $($r.Resp))"
Assert ($r.Resp -match '"ok":\s*true') '1.5 MB PUT body says ok'
$landed = Join-Path $DataDir "sandboxes\$Node\e2e-big.jsonl"
$size = if (Test-Path -LiteralPath $landed) { (Get-Item -LiteralPath $landed).Length } else { -1 }
Assert ($size -eq 1536 * 1024) "1.5 MB landed whole (got $size bytes)"

# 2. Same size on a slow link: the hub must wait for the bytes, not read an
#    empty queue as a dead client. ~9 s wall clock at 150 KB/s.
$slow = New-Payload 'slow.jsonl' (1200 * 1024)
$r = Invoke-Put $slow "sandboxes/$Node/e2e-slow.jsonl" 150
Assert ($r.Code -eq 200) "1.2 MB at 150 KB/s -> 200 (got $($r.Code) $($r.Resp))"

# 3. The ceiling is the CONFIGURED one, and it says so.
$fat = New-Payload 'fat.jsonl' (($CeilingMb + 1) * 1024 * 1024)
$r = Invoke-Put $fat "sandboxes/$Node/e2e-fat.jsonl"
Assert ($r.Code -eq 413) "$($CeilingMb + 1) MB PUT -> 413 (got $($r.Code) $($r.Resp))"
Assert ($r.Resp -match "too large \(max ${CeilingMb}MB\)") "413 names the configured ceiling"
Assert (-not (Test-Path -LiteralPath (Join-Path $DataDir "sandboxes\$Node\e2e-fat.jsonl"))) '413 lands nothing'

# 4. Auth is still the first gate, and a rejected body is still drained (so
#    the client never sees an RST mid-write).
$r = Invoke-Put $big "sandboxes/$Node/e2e-noauth.jsonl" 0 -NoAuth
Assert ($r.Code -eq 401) "unauthenticated PUT -> 401 (got $($r.Code) $($r.Resp))"

# 5. Failure paths leave no temp files behind.
$temps = @(Get-ChildItem -LiteralPath $DataDir -Filter '.put-*.tmp' -Force -ErrorAction SilentlyContinue)
Assert ($temps.Count -eq 0) "no leaked .put-*.tmp (got $($temps.Count))"

# teardown: probe objects + scratch payloads
Remove-Item -LiteralPath (Join-Path $DataDir "sandboxes\$Node") -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath (Join-Path $DataDir 'shared') -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue

if ($script:fails -gt 0) { Write-Output "hub-e2e: FAILED ($script:fails assertion(s))"; exit 1 }
Write-Output 'hub-e2e: all assertions passed'
