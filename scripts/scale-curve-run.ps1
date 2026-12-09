# Issue #108 (docs/spikes/scale-curve.md): one point of the scale curve.
# Indexes the first -Units units of scale_curve.py's list (units-all.tsv
# in -Work) through measure_replication_at_scale (embedded, 1-node,
# 3-node) and readbench, with scale-curve-sample.ps1 sampling memory and
# disk around each, into -Work/<Point>/. Run points one at a time on an
# otherwise idle machine.
param(
    [Parameter(Mandatory)] [int] $Units,
    [Parameter(Mandatory)] [string] $Point,
    [string] $Work = 'D:/tmp/108-curve-work',
    [string] $Corpus = 'D:/tmp/bench-corpus',
    [switch] $Skip3Node
)
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
$dir = Join-Path $Work $Point
New-Item -ItemType Directory -Force $dir | Out-Null
$all = Get-Content (Join-Path $Work 'units-all.tsv') | ForEach-Object { ($_ -split "`t")[0] }
$all | Select-Object -First $Units | Set-Content (Join-Path $dir 'units.txt') -Encoding utf8NoBOM
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = 'D:/tmp/108-curve-target' }

function Invoke-Sampled([string] $sampleDir, [string] $out, [scriptblock] $body) {
    New-Item -ItemType Directory -Force $sampleDir | Out-Null
    $stop = Join-Path $dir 'stop.flag'
    Remove-Item $stop -ErrorAction SilentlyContinue
    $p = Start-Process pwsh -PassThru -WindowStyle Hidden -ArgumentList @('-NoProfile', '-File',
        (Join-Path $here 'scale-curve-sample.ps1'), '-Dir', $sampleDir, '-Out', $out, '-StopFile', $stop)
    try { & $body } finally {
        New-Item -ItemType File $stop | Out-Null
        $p.WaitForExit()
        Remove-Item $stop
    }
}

$t0 = Get-Date
$env:MG_SCALE_SOURCE = $Corpus
$env:MG_SCALE_UNITS = Join-Path $dir 'units.txt'
$env:MG_SCALE_DIR = Join-Path $dir 'scale'
$env:MG_PROFILE_RAFT = '1'
$env:MG_SCALE_SKIP_3NODE = if ($Skip3Node) { '1' } else { '0' }
Invoke-Sampled $env:MG_SCALE_DIR (Join-Path $dir 'sample.csv') {
    cargo test --release -j 4 -p graph-cli --test cluster_e2e measure_replication_at_scale -- --ignored --nocapture --exact 2>&1 |
        Tee-Object (Join-Path $dir 'scale.log') | Out-Null
}
if ($LASTEXITCODE -ne 0) { throw "cluster_e2e failed for $Point" }

$env:MG_READBENCH_CORPUS = $Corpus
$env:MG_READBENCH_UNITS = Join-Path $dir 'units.txt'
$env:MG_READBENCH_WORKDIR = Join-Path $dir 'rb'
$env:MG_READBENCH_REPS = '10'
Invoke-Sampled $env:MG_READBENCH_WORKDIR (Join-Path $dir 'sample-rb.csv') {
    cargo test --release -j 4 -p graph-cli --test readbench measure_reads -- --ignored --nocapture --exact 2>&1 |
        Tee-Object (Join-Path $dir 'readbench.log') | Out-Null
}
if ($LASTEXITCODE -ne 0) { throw "readbench failed for $Point" }
# The hot and rare terms change with the subset: keep each point's.
Copy-Item (Join-Path $env:MG_READBENCH_WORKDIR 'readbench-workload.json') (Join-Path $dir 'workload.json')
Remove-Item -Recurse -Force $env:MG_READBENCH_WORKDIR, $env:MG_SCALE_DIR -ErrorAction SilentlyContinue

$log = Get-Content (Join-Path $dir 'scale.log') -Raw
$tok = [regex]::Match($log, 'indexed: (\d+) tokens').Groups[1].Value
$n1 = [regex]::Match($log, '1-node ingest via --server: \S+ s \((\d+)%').Groups[1].Value
$n3 = [regex]::Match($log, '3-node ingest via the leader: \S+ s \((\d+)%').Groups[1].Value
$mins = [math]::Round(((Get-Date) - $t0).TotalMinutes, 1)
$n3s = if ($n3) { "$n3%" } else { 'skipped' }
Add-Content (Join-Path $Work 'progress.log') ("{0:u} {1}: units={2} tokens={3} 1-node={4}% 3-node={5} took {6} min" -f (Get-Date), $Point, $Units, $tok, $n1, $n3s, $mins)
