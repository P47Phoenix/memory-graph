# Scale curve: tokens vs performance (issue #108)

Status: measured 2026-12-09 (26 M - 877 M) and 2026-12-09..14 (877 M - 20 B, [below](#extension-877-m-to-20-b-tokens)). The owner closed #108 on 2026-12-17 with the [ADR 0003](../adr/0003-data-model.md) Q4 amendment (sharding not built until about 1 B tokens per store).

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

## Extension: 877 M to 20 B tokens

Measured 2026-12-09 to 2026-12-14 on the same machine. The 26 M - 877 M section above is unchanged. Full data: [scale-curve-20b.csv](scale-curve-20b.csv), charts in [scale-curve-20b/](scale-curve-20b/).

### Verdict above 877 M (proposed)

**The query limit is the first one crossed, and it is crossed well before any other limit: the worst query class goes over 100 ms p95 at 1.28 B tokens (about a 37 GB store), the mixed workload at 1.80 B (about 49 GB).** If a shard size must be named from these limits, it is **about 1 B tokens (roughly 25-30 GB of store) per shard**, below both crossings. ADR 0003's 200 M / 20 GB example sits safely inside that.

- **Query p95:** both curves keep growing at a log-log slope of about 1.1-1.8. Hot-term searches return at most 50 results, yet take 0.45 s p95 at 3.2 B, 2.7 s at 10 B and 6.7 s at 20 B. Rare-term queries stay under 80 ms even at 20 B. The cost is the posting list of a frequent term, not the store size as such.
- **3-node ingest:** stays at 62-70% of embedded up to the 5 B cap. Not crossed.
- **Snapshot install vs log replay:** install is 3-4% of replay up to 5 B. Not crossed.
- **Transient disk:** above 2x at every size, as before (structural).
- **A single server stops at about 0.9 TB of store on this 4 TB disk** (finding below): the disk guard refuses writes once free space is under one snapshot copy of the store. Up to 10 B the server's store was 0.94-1.09x the embedded DB at 0.88-1.80 B, 1.20-1.25x at 3.2-5.2 B and 1.90x at 10 B (the 0.88-5.2 B values are after an explicit snapshot and log purge; the 10 B value is the 1-node status with no snapshot taken, per the caps below).

### Method

**Real corpus (points up to 1.80 B):** the base corpus plus 24 more pinned, permissively licensed repos (`fetch-bench-corpus.py --set ext`, fetched to `D:/tmp/bench-corpus-ext`): roslyn, tensorflow, godot, aws-sdk-go-v2, azure-sdk-for-java, angular, duckdb, deno, home-assistant, terraform-provider-aws (MPL-2.0), hadoop, efcore, pandas, scikit-learn, grpc, envoy, flink, bazel, onnxruntime, trino, maui, airflow, istio, azure-sdk-for-net. Licences: MIT, Apache-2.0, BSD-3-Clause, MPL-2.0, each checked with `gh api` like the base list. They are 9.1 GiB on disk but yield only about 0.11 M tokens/MiB (the base corpus: 0.164), so the whole real corpus is **1.80 B tokens, not the ~2 B aimed for**.

**Salted copies (points above 1.80 B):** `scripts/salt-corpus.py` writes copy K of every real unit with the suffix `_sK` on identifiers (mixed-case or snake_case words; keywords, all-caps words, escapes, hex-only words, `_t` types, a few mixed-case keywords and the files of case-insensitive languages are left alone), each copy in its own org `scale-sKK`. On 17 checked repos a copy indexed to exactly the same token count, files and symbol kinds (one symbol of 5,705 differed; about 0.03% of C/C++ tokens moved from keyword to identifier class). The store has no cross-path dedup (fingerprints are keyed by org/repo/path), so salting is what keeps the dictionary from being shared. 3.18 B = real + part of copy 1; 5.21 B = + copy 2 part; 10.19 B = + copies up to 5; 19.82 B = real + 10 copies.

**Grown stores, not rebuilt per point:** `measure_scale_growing` (`crates/graph-cli/tests/cluster_e2e.rs`), run per checkpoint by `scripts/scale-curve-grow.ps1`, keeps one embedded DB, one 1-node server and (up to 5 B) one 3-node cluster and indexes only the new units at each checkpoint, in the same order, so the cumulative ingest time is the from-scratch time less the restarts between checkpoints. The 877 M checkpoint repeats #409's p8 as a continuity check and matches it: worst class 95.4 against 95.1 ms, mixed 61.5 against 61.4 ms, 3-node 66% against 64%, install/replay 0.040 against 0.043.

**Queries:** `readbench` on the grown embedded DB (`MG_READBENCH_DB`). The workload is the 877 M point's own (p8's terms) at 877 M, sampled per point at 1.28 B and 1.80 B, then **frozen at the 1.80 B workload** for 3.2-20 B, so later points measure size, not new terms.

**Caps:** 3-node and snapshot install only up to 5 B (owner decision). From 10 B the 1-node run takes no explicit snapshot and no learner.

### Results

| tokens | DB GB | B/token | embedded M tok/s | 1-node M tok/s (share) | 3-node M tok/s (share) | worst p95 ms | mixed p95 ms | snapshot build s | learner install s | log replay s | 1-node store GB | leader peak WS GB | readbench WS GB |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 0.88 B | 23.7 | 27.0 | 0.95 | 0.78 (82%) | 0.63 (66%) | 95.4 | 61.5 | 1109 | 43 | 1073 | 25.8 | 9.7 | 0.4 |
| 1.28 B | 36.6 | 28.5 | 0.79 | 0.67 (85%) | 0.49 (62%) | 157.5 | 93.6 | 795 | 68 | 1847 | 34.4 | 8.6 | 0.4 |
| 1.80 B (all real) | 49.4 | 27.4 | 0.61 | 0.62 (100%) | 0.43 (70%) | 283.4 | 103.4 | 1228 | 112 | 2836 | 49.4 | 9.6 | 0.6 |
| 3.18 B (salted) | 83.8 | 26.4 | 0.60 | 0.53 (87%) | 0.38 (63%) | 450.5 | 181.8 | 4712 | 230 | 5886 | 100.9 | 10.1 | 1.0 |
| 5.21 B (salted) | 137.5 | 26.4 | 0.48 | 0.46 (96%) | 0.31 (65%) | 776.8 | 323.2 | 6837 | 329 | 11002 | 171.8 | 10.3 | 1.7 |
| 10.19 B (salted) | 266.3 | 26.1 | 0.39 | 0.36 (92%) | capped | 2654.7 | 885.2 | - | - | 27584 | 504.8 | 7.9 | 2.2 |
| 19.82 B (salted) | 517.6 | 26.1 | 0.28 | refused (disk guard) | capped | 6676.6 | 3785.3 | - | - | - | - | 8.9 | 2.9 |

The worst class is the hot-term class-grain search at every point. Snapshot build is timed from the first explicit request until a snapshot covers the applied index (an automatic build may be in flight, which is why 1.28 B is quicker than 877 M).

### Limits

| limit | crossed? | where |
|---|---|---|
| query p95 > 100 ms (worst class) | **yes** | first at 1.28 B (158 ms); 6.7 s at 19.8 B |
| query p95 > 100 ms (mixed workload) | **yes** | first at 1.80 B (103 ms); 3.8 s at 19.8 B |
| 3-node ingest < 50% of embedded | no, up to the 5 B cap | 62-70% |
| snapshot install slower than log replay | no, up to the 5 B cap | install is 3.0-4.0% of replay |
| transient disk > 2x DB | yes at every size | structural, as in the section above |

**Other trends:** B/token stays at 26-28 (the dictionary keeps amortising even with salted copies). Embedded ingest falls from 0.95 to 0.28 M tokens/s (slope about -0.4 over the full range, segments -0.03 to -0.74); 1-node and 3-node fall about as fast. Log replay grows at a slope of 1.3. Leader working set stays at 8-10 GB; readbench's grows to 2.9 GB. Reopen stays under 40 ms.

### Why the 1-node share reaches 92-100%

In #409 the 1-node server ran at about 80% of embedded. Here it reaches 100% at 1.80 B and 92-96% from 5 B. The grown method is not the cause (the 877 M point repeats #409's 82%). The per-checkpoint segments show the embedded side slowing faster: from 1.28 B to 1.80 B the embedded segment took 1,304 s against the server's 1,015 s, and from 3.2 B to 5.2 B 5,504 s against 5,230 s. The embedded path runs one `memory-graph index --db` process per unit, which opens the large file and starts with an empty redb cache every time, while the server keeps one process and a warm cache across all units. Once the store is several times the 63 GB of RAM, those cold starts cost more than the server's log overhead. So above about 1.5 B the share overstates the cluster's efficiency against a long-lived embedded writer. Read it as "server vs a cold CLI per repo", not as a fix. A follow-up could time an in-process embedded writer.

### Findings

- **A single server needs about 2x its store in free disk plus the log.** At 19.8 B the 1-node server's write was refused with `disk full: write refused: 874205982720 bytes free ..., need 878587817985 (--min-free-disk 1 + one snapshot copy of the 878587817984-byte store; the Raft log is 121574764544 bytes)`. The guard works as designed: a copy-mode node must keep room for one snapshot copy. But with a store of 0.88 TB and a 0.12 TB log, a 4 TB disk that also held the embedded DB and source could not take the next write. On top of that, the server's store was 0.94-1.09x the embedded DB at 0.88-1.80 B, 1.20-1.25x at 3.2-5.2 B and 1.90x at 10 B (the 0.88-5.2 B values are after an explicit snapshot and log purge; the 10 B value is the 1-node status with no snapshot taken, per the caps below), up to 505 GB against 266 GB at 10 B, so a single node at about 10-20 B needs 2-3 TB of disk. This is a capacity limit for one node that comes from disk, independent of the query limit, and it is the other reason to shard well below 10 B. Not retried, per the owner.
- **A leader change makes `index --server` fail ([#410](https://github.com/P47Phoenix/memory-graph/issues/410)).** At about 1.3 B the 3-node ingest saw an election mid-ingest, and the CLI failed the unit with "not the leader" instead of re-routing. The harness now retries any failed unit up to 5 times, looking up the leader afresh before each attempt, with the lost time kept in the total.
- **Lost `cluster snapshot` requests ([#408](https://github.com/P47Phoenix/memory-graph/issues/408))** recur at scale. The harness avoids them by timing until a snapshot covers the applied index instead of trusting the server's 600 s wait.

### Caveats

- **Salted copies repeat structure.** The frozen hot terms (`NEXT`, `CHECK`, `const`, `return`, `llvm`, `name`) are all-caps or all-lower, so they are not salted, and their postings grow with every copy. That makes the hot classes pessimistic compared with new real code, whose frequent terms would be spread over more words. The rare terms are mixed-case identifiers that are salted, so their postings stay flat per copy, which makes the rare classes optimistic. The crossings at 1.28 B and 1.80 B are on real code and do not depend on salting.
- The real corpus is 1.80 B, not 2 B. The extension repos yield fewer tokens per byte than the base ones.
- One run per point, one NVMe for every node, Defender on.
- At 3.2 B the first attempt was killed when the session ended, partway into copy 1. That copy's org was deleted from the embedded DB before the rerun, so redb reused its freed pages.
- At 1.28 B the 3-node cluster was rebuilt from scratch after the leader-change failure.

### Reproducing

```powershell
python scripts/fetch-bench-corpus.py --set ext --dest D:/tmp/bench-corpus-ext
# D:/tmp/108-20b-src: junctions base -> D:/tmp/bench-corpus, ext -> D:/tmp/bench-corpus-ext
python scripts/scale_curve.py grow-units --src D:/tmp/108-20b-src --copies 10 > D:/tmp/108-20b-work/units-grow.tsv
$env:CARGO_TARGET_DIR = 'D:/tmp/108-20b-target'
./scripts/scale-curve-grow.ps1 -Units 134 -Point g01 -Learner   # then 151, 158, 310, 470 (-DropThree), 939 and 1738 (-Targets embedded,one)
python scripts/scale_curve.py report --work D:/tmp/108-20b-work --csv docs/spikes/scale-curve-20b.csv --svg-dir docs/spikes/scale-curve-20b
```
