# Issue #108's 20 B extension (docs/spikes/scale-curve.md): one checkpoint
# of the grown scale curve. Grows the stores kept in -Work/grow/s (an
# embedded DB, a one-node server, up to 5 B a three-node cluster) to the
# first -Units units of -Work/units-grow.tsv (scale_curve.py grow-units)
# through cluster_e2e's measure_scale_growing, one invocation per target,
# and runs readbench on the grown embedded DB. Salted copies a point needs
# are written first (salt-corpus.py) and deleted once every remaining
# target has indexed them. Results go to -Work/<Point>/ (scale.log,
# readbench.log, sample*.csv), and one line to -Work/progress.log. Run
# points one at a time on an otherwise idle machine.
param(
    [Parameter(Mandatory)] [int] $Units,
    [Parameter(Mandatory)] [string] $Point,
    [string] $Targets = 'embedded,one,three',
    [switch] $Learner,
    # The readbench workload file: reused when it exists, else sampled from
    # this point's units and saved there.
    [string] $Workload,
    # Delete the embedded DB after its readbench (the last point, for disk).
    [switch] $DropEmbedded,
    # Delete the three-node cluster after this point (the 3-node cap).
    [switch] $DropThree,
    [string] $Work = 'D:/tmp/108-20b-work',
    [string] $Src = 'D:/tmp/108-20b-src',
    [int64] $MinFreeGB = 200
)
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
$dir = Join-Path $Work $Point
New-Item -ItemType Directory -Force $dir | Out-Null
$grow = Join-Path $Work 'grow'
$state = Join-Path $grow 's'
if (-not $env:CARGO_TARGET_DIR) { throw 'set CARGO_TARGET_DIR' }
$all = Get-Content (Join-Path $Work 'units-grow.tsv')
$lines = $all | Select-Object -First $Units
$lines | ForEach-Object { $f = $_ -split "`t"; "$($f[0])`t$($f[1])" } |
    Set-Content (Join-Path $dir 'units.txt') -Encoding utf8NoBOM
$t0 = Get-Date
$free = (Get-PSDrive D).Free
Add-Content (Join-Path $Work 'progress.log') ("{0:u} {1}: start, units={2}, D: free {3:N0} GB" -f (Get-Date), $Point, $Units, ($free / 1e9))

# Salted copies this point needs, by copy number: the units of the copy
# that some target has not indexed yet.
$from = $Units
$st = if (Test-Path (Join-Path $state 'state.json')) { Get-Content (Join-Path $state 'state.json') -Raw | ConvertFrom-Json } else { $null }
foreach ($t in ($Targets -split ',')) {
    $d = if ($st -and $st.$t) { [int] $st.$t.units } else { 0 }
    $from = [math]::Min($from, $d)
}
$need = @{}
foreach ($l in ($lines | Select-Object -Skip $from)) {
    $p = ($l -split "`t")[1]
    if ($p -match '^s(\d\d)/(.*)$') {
        $k = [int] $Matches[1]
        if (-not $need.ContainsKey($k)) { $need[$k] = @() }
        $need[$k] += $Matches[2]
    }
}
foreach ($k in ($need.Keys | Sort-Object)) {
    $ul = Join-Path $Work ("salt-units-{0:d2}.txt" -f $k)
    $need[$k] | Set-Content $ul -Encoding utf8NoBOM
    python (Join-Path $here 'salt-corpus.py') --src $Src --units $ul --copy $k --jobs 16 |
        Select-Object -Last 1 | Add-Content (Join-Path $dir 'salt.log')
    if ($LASTEXITCODE -ne 0) { throw "salt-corpus failed for copy $k" }
}

function Invoke-Sampled([string] $out, [scriptblock] $body) {
    $stop = Join-Path $dir 'stop.flag'
    Remove-Item $stop -ErrorAction SilentlyContinue
    $p = Start-Process pwsh -PassThru -WindowStyle Hidden -ArgumentList @('-NoProfile', '-File',
        (Join-Path $here 'scale-curve-sample.ps1'), '-Dir', $grow, '-Out', $out, '-StopFile', $stop,
        '-MinFreeBytes', [string]([int64]$MinFreeGB * 1000000000), '-DiskStopFile', (Join-Path $dir 'diskstop.flag'))
    try { & $body } finally {
        New-Item -ItemType File $stop | Out-Null
        $p.WaitForExit()
        Remove-Item $stop
    }
    if (Test-Path (Join-Path $dir 'diskstop.flag')) {
        Add-Content (Join-Path $Work 'progress.log') ("{0:u} {1}: STOPPED, D: free fell under {2} GB" -f (Get-Date), $Point, $MinFreeGB)
        throw "disk stop at $Point"
    }
}

$env:MG_SCALE_SOURCE = $Src
$env:MG_GROW_DIR = $state
$env:MG_GROW_UNITS = Join-Path $dir 'units.txt'
$env:MG_PROFILE_RAFT = '1'
$env:MG_GROW_LEARNER = if ($Learner) { '1' } else { '0' }
$log = Join-Path $dir 'scale.log'
foreach ($t in ($Targets -split ',')) {
    $env:MG_GROW_TARGETS = $t
    Invoke-Sampled (Join-Path $dir "sample-$t.csv") {
        cargo test --release -j 4 -p graph-cli --test cluster_e2e measure_scale_growing -- --ignored --nocapture --exact 2>&1 |
            Tee-Object -Append $log | Out-Null
    }
    if ($LASTEXITCODE -ne 0) { throw "measure_scale_growing failed for $Point/$t" }
    if ($t -eq 'embedded') {
        $env:MG_READBENCH_CORPUS = $Src
        $env:MG_READBENCH_UNITS = Join-Path $dir 'units.txt'
        $env:MG_READBENCH_WORKDIR = Join-Path $dir 'rb'
        $env:MG_READBENCH_REPS = '10'
        $env:MG_READBENCH_DB = Join-Path $state 'embedded.redb'
        $env:MG_READBENCH_WORKLOAD = if ($Workload) { $Workload } else { Join-Path $dir 'workload.json' }
        Invoke-Sampled (Join-Path $dir 'sample-rb.csv') {
            cargo test --release -j 4 -p graph-cli --test readbench measure_reads -- --ignored --nocapture --exact 2>&1 |
                Tee-Object (Join-Path $dir 'readbench.log') | Out-Null
        }
        if ($LASTEXITCODE -ne 0) { throw "readbench failed for $Point" }
        Copy-Item (Join-Path $dir 'rb/readbench-workload.json') (Join-Path $dir 'workload.json') -Force
        Remove-Item -Recurse -Force (Join-Path $dir 'rb') -ErrorAction SilentlyContinue
        Remove-Item Env:MG_READBENCH_DB
        if ($DropEmbedded) { Remove-Item -Force (Join-Path $state 'embedded.redb') }
    }
}
if ($DropThree) {
    foreach ($c in 'c1', 'c2', 'c3') { Remove-Item -Recurse -Force (Join-Path $state $c) -ErrorAction SilentlyContinue }
}
# Copies every remaining target has indexed: units of later points never
# come from them again (the list only grows).
foreach ($k in ($need.Keys | Sort-Object)) {
    $last = $all | Select-Object -Skip $Units -First 1
    if (-not $last -or ($last -split "`t")[1] -notmatch ('^s{0:d2}/' -f $k)) {
        Remove-Item -Recurse -Force (Join-Path $Src ('s{0:d2}' -f $k)) -ErrorAction SilentlyContinue
    }
}

$text = Get-Content $log -Raw
$tok = [regex]::Match($text, 'indexed: (\d+) tokens').Groups[1].Value
$n1 = [regex]::Match($text, '1-node ingest via --server: \S+ s \((\d+)%').Groups[1].Value
$n3 = [regex]::Match($text, '3-node ingest via the leader: \S+ s \((\d+)%').Groups[1].Value
$mins = [math]::Round(((Get-Date) - $t0).TotalMinutes, 1)
$n1s = if ($n1) { "$n1%" } else { 'skipped' }
$n3s = if ($n3) { "$n3%" } else { 'skipped' }
$free = (Get-PSDrive D).Free
Add-Content (Join-Path $Work 'progress.log') ("{0:u} {1}: done, units={2} tokens={3} 1-node={4} 3-node={5} took {6} min, D: free {7:N0} GB" -f (Get-Date), $Point, $Units, $tok, $n1s, $n3s, $mins, ($free / 1e9))
