# Issue #108 (docs/spikes/scale-curve.md): samples, until -StopFile exists,
# the peak working set of every memory-graph / test process and the bytes
# on disk under -Dir, per immediate child of each directory under it (the
# harness's temp dir: embedded0.redb, one, learner, c1..c3). Writes
# -Out as CSV: kind,name,value (kind = mem | disk_total | disk_transient).
# Run it in the background around one scale-curve point.
param(
    [Parameter(Mandatory)] [string] $Dir,
    [Parameter(Mandatory)] [string] $Out,
    [Parameter(Mandatory)] [string] $StopFile,
    [int] $IntervalMs = 2000
)
$peak = @{}
$diskTotal = 0L
$diskTransient = 0L
function Get-TreeBytes([string] $p) {
    if (-not (Test-Path -LiteralPath $p)) { return 0L }
    $s = (Get-ChildItem -LiteralPath $p -Recurse -File -Force -ErrorAction SilentlyContinue |
        Measure-Object Length -Sum).Sum
    if ($null -eq $s) { 0L } else { [int64] $s }
}
while (-not (Test-Path -LiteralPath $StopFile)) {
    Get-Process -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -like 'memory-graph*' -or $_.Name -like 'cluster_e2e*' -or $_.Name -like 'readbench*' } |
        ForEach-Object {
            $key = "$($_.Name)#$($_.Id)"
            $v = [int64] $_.PeakWorkingSet64
            if (-not $peak.ContainsKey($key) -or $peak[$key] -lt $v) { $peak[$key] = $v }
        }
    $total = Get-TreeBytes $Dir
    if ($total -gt $diskTotal) { $diskTotal = $total }
    # The one-node phase's transient disk: store + log + snapshot (one)
    # plus the learner's copy (learner).
    $tr = 0L
    Get-ChildItem -LiteralPath $Dir -Directory -Force -ErrorAction SilentlyContinue | ForEach-Object {
        $tr += (Get-TreeBytes (Join-Path $_.FullName 'one')) + (Get-TreeBytes (Join-Path $_.FullName 'learner'))
    }
    if ($tr -gt $diskTransient) { $diskTransient = $tr }
    Start-Sleep -Milliseconds $IntervalMs
}
$lines = @('kind,name,value')
foreach ($k in $peak.Keys) { $lines += "mem,$k,$($peak[$k])" }
$lines += "disk_total,all,$diskTotal"
$lines += "disk_transient,one+learner,$diskTransient"
Set-Content -LiteralPath $Out -Value $lines -Encoding utf8
