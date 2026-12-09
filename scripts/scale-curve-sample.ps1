# Issue #108 (docs/spikes/scale-curve.md): samples, until -StopFile exists,
# the peak working set of every memory-graph / test process (tagged by its
# command line: server leader / follower / learner, index --db, index
# --server, the test binary) and the peak bytes on disk under -Dir, in
# total and per node dir of the harness's temp dir (one, learner, c1..c3,
# and one+learner together). Writes -Out as CSV: kind,name,value.
param(
    [Parameter(Mandatory)] [string] $Dir,
    [Parameter(Mandatory)] [string] $Out,
    [Parameter(Mandatory)] [string] $StopFile,
    [int] $IntervalMs = 400,
    # Issue #108's 20 B extension: when the drive's free space falls under
    # this, write -DiskStopFile and stop the measurement's processes.
    [int64] $MinFreeBytes = 0,
    [string] $DiskStopFile
)
$peak = @{}
$role = @{}
$disk = @{}
function Get-TreeBytes([string] $p) {
    if (-not (Test-Path -LiteralPath $p)) { return 0L }
    $s = (Get-ChildItem -LiteralPath $p -Recurse -File -Force -ErrorAction SilentlyContinue |
        Measure-Object Length -Sum).Sum
    if ($null -eq $s) { 0L } else { [int64] $s }
}
function Get-Role($proc) {
    $cl = (Get-CimInstance Win32_Process -Filter "ProcessId=$($proc.Id)" -ErrorAction SilentlyContinue).CommandLine
    if ($proc.Name -notlike 'memory-graph*') { return 'test' }
    if ($null -eq $cl) { return 'unknown' }
    if ($cl -match ' serve ') {
        if ($cl -match '--standby') { return 'server_learner' }
        if ($cl -match '--join') { return 'server_follower' }
        return 'server_leader'
    }
    if ($cl -match ' index ' -and $cl -match '--db') { return 'index_db' }
    if ($cl -match ' index ') { return 'index_server' }
    return 'cli_other'
}
function Set-Peak([string] $k, [int64] $v) {
    if (-not $disk.ContainsKey($k) -or $disk[$k] -lt $v) { $disk[$k] = $v }
}
while (-not (Test-Path -LiteralPath $StopFile)) {
    Get-Process -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -like 'memory-graph*' -or $_.Name -like 'cluster_e2e*' -or $_.Name -like 'readbench*' } |
        ForEach-Object {
            $key = "$($_.Name)#$($_.Id)"
            if (-not $role.ContainsKey($key)) { $role[$key] = Get-Role $_ }
            $v = [int64] $_.PeakWorkingSet64
            if (-not $peak.ContainsKey($key) -or $peak[$key] -lt $v) { $peak[$key] = $v }
        }
    Set-Peak 'all' (Get-TreeBytes $Dir)
    if ($MinFreeBytes -gt 0) {
        $free = (Get-PSDrive ([IO.Path]::GetPathRoot([IO.Path]::GetFullPath($Dir)).Substring(0, 1))).Free
        if (-not $disk.ContainsKey('min_free') -or $disk['min_free'] -gt $free) { $disk['min_free'] = $free }
        if ($free -lt $MinFreeBytes -and $DiskStopFile) {
            New-Item -ItemType File -Force $DiskStopFile | Out-Null
            Get-Process -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -like 'memory-graph*' -or $_.Name -like 'cluster_e2e*' -or $_.Name -like 'readbench*' } |
                Stop-Process -Force -ErrorAction SilentlyContinue
        }
    }
    Get-ChildItem -LiteralPath $Dir -Directory -Force -ErrorAction SilentlyContinue | ForEach-Object {
        $sizes = @{}
        foreach ($n in 'one', 'learner', 'c1', 'c2', 'c3') {
            $sizes[$n] = Get-TreeBytes (Join-Path $_.FullName $n)
            Set-Peak $n $sizes[$n]
        }
        Set-Peak 'one+learner' ($sizes['one'] + $sizes['learner'])
    }
    Start-Sleep -Milliseconds $IntervalMs
}
$lines = @('kind,name,value')
foreach ($k in $peak.Keys) { $lines += "mem,$($role[$k]),$($peak[$k])" }
foreach ($k in $disk.Keys) { $lines += "disk,$k,$($disk[$k])" }
Set-Content -LiteralPath $Out -Value $lines -Encoding utf8
