# Scale curve: tokens vs performance (issue #108)

Status: measured 2026-12-09. Proposes a verdict only; ADR 0003 and issue #108 are unchanged.

## Question

ADR 0003 defers sharding until one file is not enough. Its example split point is 200 M tokens or 20 GB. Its sharding spike (story 13) was never run, so that number has never been measured. This spike measures one store, one node and three nodes on cumulative subsets of the real pinned bench corpus, from 26 M to 877 M tokens. It checks where each #108 limit is crossed:

- query p95 > 100 ms;
- 3-node ingest < 50% of embedded;
- snapshot install slower than log replay;
- transient disk > 2x the DB.

## Verdict (proposed)

**Up to 877 M tokens (the whole corpus, a 23.7 GB store), none of the size-dependent limits is crossed. This gives no shard size from these limits.**

- **Query p95:** the closest limit. The worst query class (a hot term at class grain) reaches 95-98 ms p95/p99 at 568-877 M tokens, but it does not cross 100 ms.
- **3-node ingest:** stays at 64-74% of embedded.
- **Snapshot install:** stays at 3-9% of log-replay time.
- **Transient disk:** above 2x at every size, including 26 M tokens, so it cannot pick a shard size. It is structural: in copy mode a node holds store + snapshot + log, and a learner holds the received snapshot plus the installed store.

**If a size must be named:** the worst query class is bounded by its result limit and stays flat (95.7 ms at 568 M, 95.1 ms at 877 M), so it does not predict a crossing. The mixed workload does grow: its p95 slope is about 1.1-1.4 and it reaches 61 ms at 877 M, which puts a 100 ms crossing at roughly **1.3-1.5 B tokens**. That is an extrapolation from one run per point, so treat it as the size to re-measure at, not a measured limit.

**ADR 0003's example:** at 200-250 M tokens the store is only about 8.6 GB, and nothing measured here degrades at that size. Its 20 GB example (about 700-800 M tokens here) is also inside the range where no limit is crossed.

**A real defect found on the way, independent of sharding:** above about 430 M tokens, `cluster snapshot` can time out after 600 s (details below).

## Method

**Corpus:** `scripts/fetch-bench-corpus.py` at `D:/tmp/bench-corpus`: 31 repos, 5.35 GB.

**Index units:** `scripts/scale_curve.py units` lists them, committed as `scale-curve-units.tsv`:
- every repo smallest first;
- then llvm-project, split into its subdirectories (`llvm/`, `llvm/test/` and `llvm/test/CodeGen/` split further), smallest first;
- each unit is indexed as one repo, named by its path with `.` (for example `llvm-project.llvm.lib`).

**Points:** point *n* is the first N units of that list, so each point is a superset of the one before. The N per point:

| point | p1 | p2 | p3 | p4 | p5 | p6 | p7 | p8 |
|---|---|---|---|---|---|---|---|---|
| N units | 16 | 19 | 22 | 26 | 28 | 30 | 68 | 134 |

- No source is duplicated.
- llvm-project's loose top-level files and dot-directories are not in any unit, under 1 MB in all.
- The 877.18 M tokens of p8 match the 877.1-877.3 M of the read-cache spike's full index.
- Targets were 25/50/100/200/300/450/650/877 M. The actual points are 26, 53, 118, 249, 323, 431, 568 and 877 M, because whole repos come in coarse steps (dotnet-runtime is one 664 MiB unit).

**Harnesses:** the existing ones, extended behind env vars (still `#[ignore]`d). `scripts/scale-curve-run.ps1` runs one point. Each point runs two harnesses, then `scripts/scale-curve-sample.ps1`.

`measure_replication_at_scale` (`crates/graph-cli/tests/cluster_e2e.rs`), with `MG_SCALE_SOURCE`, `MG_SCALE_UNITS` and `MG_PROFILE_RAFT=1`:
- embedded `index --db` (one run);
- reopen;
- 1-node ingest via `--server` with `--log-keep-entries 0`;
- `cluster snapshot`;
- a `--join --standby` learner installing it;
- 3-node ingest through the leader.

`readbench` (`crates/graph-cli/tests/readbench.rs`), with `MG_READBENCH_UNITS`:
- its own in-process index of the same units;
- latency per query class, 10 warm passes;
- the mixed-workload warm row.

The classes are:
- hot and rare terms at token, symbol, method, class and file grain;
- `search_symbols`;
- `file_tokens`;
- `describe`.

Hot and rare terms are sampled from each subset, so they change between points. Each point's `workload.json` was kept in the scratch dir.

**Sampler** (`scripts/scale-curve-sample.ps1`):
- polls every 0.4 s;
- records PeakWorkingSet64 for every process, tagged from its command line (server leader/follower/learner, `index` client, test binary);
- records peak bytes per node dir.

**Metric definitions:**
- **Log replay:** the 1-node leader's `mg_apply_duration_seconds_sum` over the ingest, i.e. the time to apply the whole log. This is the D7 method of `raft-replication.md`.
- **Learner install:** from starting the learner process until it has applied the leader's index.
- **Transient disk:** the peak of the leader dir plus the learner dir during the 1-node phase, over the 1-node store size.
- **Query limit:** judged on the worst class p95. The mixed p95 is also reported.

**Bends:** `scale_curve.py report` computes the log-log slope of every segment. A curve "bends" at the first segment whose slope departs by more than 0.25 from the mean slope of the first two segments.

**Machine:**
- AMD Ryzen 9 7950X (16 cores, 32 threads), 63 GB RAM, Windows 11 Pro, power plan High performance.
- Source, scratch and all node dirs on one Crucial T700 4 TB NVMe (`D:`).
- Defender real-time protection on, with no exclusion for the scratch dir.
- `--release`, points run one at a time, nothing else building.
- Total wall time about 9 h (p1-p8: 3 to 141 min each, plus the p6 rerun).

## Results

Full data: [scale-curve.csv](scale-curve.csv). Sizes in GB are 10^9 bytes.

| tokens | DB GB | B/token | embedded tok/s | 1-node tok/s (share) | 3-node tok/s (share) | worst-class p95 ms | mixed p95 ms | snapshot build s | learner install s | log replay s | leader+learner disk / DB | leader peak WS GB | reopen s |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 26.2 M | 1.08 | 41.2 | 1.08 M | 0.89 M (82%) | 0.80 M (74%) | 11.5 | 8.5 | 9.1 | 2.3 | 27.2 | 4.0 | 1.46 | 0.002 |
| 53.2 M | 2.16 | 40.5 | 1.04 M | 0.82 M (79%) | 0.73 M (70%) | 11.9 | 10.2 | 19.8 | 4.9 | 61.6 | 4.0 | 2.79 | 0.002 |
| 117.7 M | 4.30 | 36.5 | 1.03 M | 0.82 M (80%) | 0.74 M (72%) | 81.6 | 10.2 | 41.6 | 8.0 | 137.8 | 4.0 | 5.28 | 0.003 |
| 249.2 M | 8.59 | 34.5 | 0.92 M | 0.75 M (82%) | 0.63 M (69%) | 82.6 | 25.5 | 102.3 | 15.8 | 321.7 | 3.4 | 6.92 | 0.002 |
| 323.5 M | 9.74 | 30.1 | 0.84 M | 0.71 M (84%) | 0.54 M (65%) | 83.1 | 36.7 | 147.2 | 20.2 | 443.4 | 4.1 | 8.03 | 0.003 |
| 430.7 M | 12.89 | 29.9 | 0.75 M | 0.65 M (87%) | 0.51 M (68%) | 65.7 | 33.2 | 220.0 | 23.0 | 641.7 | 2.8 | 7.39 | 0.003 |
| 568.4 M | 19.42 | 34.2 | 0.71 M | 0.58 M (83%) | 0.46 M (65%) | 95.7 | 45.0 | 350.7 | 30.1 | 939.1 | 3.4 | 8.77 | 0.009 |
| 877.2 M | 23.66 | 27.0 | 0.94 M | 0.74 M (79%) | 0.60 M (64%) | 95.1 | 61.4 | 509.6 | 49.2 | 1136.9 | 3.9 | 9.66 | 0.009 |

Notes on the table:

**Store size:**
- B/token falls from 41 to 27 as the dictionary amortises.
- The DB size moves in steps (redb grows its file in large regions). The 1-node server's store is larger than the embedded DB at some points: 10.8 GB against 8.6 GB at 249 M, and 25.8 GB against 23.7 GB at 877 M.

**Ingest rate:**
- The embedded rate falls from 1.08 M to 0.71 M tokens/s at 568 M.
- It recovers at 877 M, where the added llvm test files are cheap per token.
- readbench's own in-process index (single writer) ran at 0.19-0.77 M tokens/s. It is not the embedded figure used for the share.

**Automatic snapshot builds during ingest:**
- None below 249 M.
- From 249 M: 1 on the 1-node server (about 75 s) and 3 across the 3-node cluster (350-400 s).
- From 568 M: 2 and 6 (1-node 245-250 s; 3-node about 1,220 s).
- These are the main reason the cluster ingest rate falls.

**Memory (peak working set):**
- Leader: 1.5 GB at 26 M, rising to 9.7 GB at 877 M. It grows sublinearly above 118 M.
- Followers: up to 7.9 GB.
- In-process readbench: up to 2.3 GB.
- The learner: about 30 MB, since the install streams to disk.

**Peak disk:**
- For the whole point (embedded DB + 3 nodes + snapshots), 178 GB at 877 M.
- For leader + learner in the 1-node phase, 99 GB at 877 M.

## Charts

Each chart has tokens on a log x-axis. A red dashed line marks a limit where there is one.

![worst class p95](scale-curve/scale-curve-q_worst_p95.svg)
![mixed p95](scale-curve/scale-curve-q_mixed_p95.svg)
![3-node share](scale-curve/scale-curve-node3_share.svg)
![install vs replay](scale-curve/scale-curve-learner_install_s.svg)
![transient disk](scale-curve/scale-curve-transient_over_db.svg)
![embedded ingest](scale-curve/scale-curve-embedded_tok_s.svg)
![1-node ingest](scale-curve/scale-curve-node1_tok_s.svg)
![3-node ingest](scale-curve/scale-curve-node3_tok_s.svg)
![snapshot build](scale-curve/scale-curve-snapshot_build_s.svg)
![DB size](scale-curve/scale-curve-db_bytes.svg)
![B/token](scale-curve/scale-curve-bytes_per_token.svg)
![leader working set](scale-curve/scale-curve-peak_ws_server_leader.svg)
![readbench working set](scale-curve/scale-curve-peak_ws_readbench.svg)
![reopen](scale-curve/scale-curve-reopen_s.svg)

## Limits

| limit | crossed? | where |
|---|---|---|
| query p95 > 100 ms (worst class) | no | max 95.7 ms (hot term, class grain, 568 M); p99 98.3 ms at 877 M |
| query p95 > 100 ms (mixed workload) | no | max 61.4 ms at 877 M, growing about linearly from 118 M |
| 3-node ingest < 50% of embedded | no | 64-74%, drifting down about 1 point per doubling |
| snapshot install slower than log replay | no | install is 3-9% of replay at every size |
| transient disk > 2x DB | yes, at every size (26 M on) | 2.8-4.1x. Structural, not size-driven (see above), so not a shard-size signal |

## Where the curves bend

From `scale_curve.py report`. Slopes are log-log; 1.0 is linear.

**Worst class p95** jumps between 53 M and 118 M, from 12 to 82 ms. That is when the hot terms change to very common words. It then stays flat at 66-98 ms. This is a workload step, not a trend: a hot class-grain query is bounded by its result limit, not by the store size.

**Mixed p95** is flat to 118 M (about 10 ms), then grows at a slope of about 1.1-1.4. It is driven by the hot token-grain terms, whose p95 goes from 7 ms to 74 ms.

**Snapshot build** is linear to about 250 M, then superlinear (slope 1.4-1.7 between 249 M and 568 M). At 877 M it builds 23.7 GB in 510 s, about 2.8 GB/min.

**Log replay** has a slope of 1.1-1.4 through 568 M. **Learner install** grows roughly linearly (segment slopes 0.46-1.13).

**Ingest rates** bend down between 249 M and 323 M:
- embedded slope -0.35;
- 3-node slope -0.59 (the first automatic snapshot builds during ingest);
- 1-node bends later, between 431 M and 568 M (slope -0.38).

All three recover at 877 M.

**Leader working set** grows linearly to 118 M, then at a slope of about 0.3-0.6.

**Reopen** stays at 2-9 ms, which is noise.

## Finding: lost `cluster snapshot` requests at scale

At p6 (431 M) and p8 (877 M), the explicit `cluster snapshot` after the 1-node ingest failed with "no snapshot at or above N after 600 s". This is the sequence in the logs:

1. The request landed while an automatic build was in flight.
2. That build finished below the request's applied index (321 against 401 at p6).
3. The policy's back-off ("the next build waits as long as this one took", 159 s) kept a new build from starting.
4. The `snapshot_now` wait (`crates/graph-server/src/raft/node.rs`) timed out after 600 s.

The harness now retries on the real-corpus path, and the table times the attempt that succeeded. The total wall time was 820 s at p6 and 1,110 s at p8.

Proposed follow-up issue: an explicit snapshot request should start a new build after an in-flight one finishes below its index, bypassing the back-off. It should not wait for a build that will never start. Filed as #408.

## Caveats

- One machine and one NVMe for every node, so this is the shared-disk worst case. Separate disks would raise the cluster shares.
- Defender was on.
- Each point was run once. The #319 runs saw a few points of run-to-run spread in the shares.
- Hot and rare terms are re-sampled per subset, so query classes are comparable in kind but not in exact terms.
- The units drop llvm-project's top-level `.gitignore`. The CLI index and readbench may also differ slightly in skipped dirs (`target/`, `node_modules/`).

## Reproducing

```powershell
python scripts/scale_curve.py units --corpus D:/tmp/bench-corpus > D:/tmp/108-curve-work/units-all.tsv
./scripts/scale-curve-run.ps1 -Units 16 -Point p1   # ... p2..p8 with N from the table above
python scripts/scale_curve.py report --work D:/tmp/108-curve-work
```
