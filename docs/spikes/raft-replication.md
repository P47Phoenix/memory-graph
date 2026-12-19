# Measurement: Raft replication cost (log size, fsync throughput, ingest, snapshots)

Status: stage B evidence, plus the stage F run at scale and the soak (section "Stage F at scale", epic story 25) (epic story 21, [ADR 0004](../adr/0004-client-server-and-replication.md) D5-D7 and its revisit trigger "replicated ingest below 50% of embedded"). Date 2026-09-28. Not a decision.

**TL;DR (plain language).**
- **Replicated ingest runs at 94% of embedded speed, on one node and on three loopback nodes alike. The ADR trigger (below 50%) is not tripped.** [M]
- **A log entry is its payload plus 25 bytes of framing, and the payload is about the source itself (1.02x).** The corpus is 19 write entries (the client cuts batches at 8 MiB); framing is 0.03% of the log. [M]
- **`raft.redb` is bigger than what it holds before a snapshot: 4.06x the source after one corpus pass, 2.18x after three.** redb rounds large values up to page-order allocations, and an empty redb file is already 1.59 MB. [M]
- **After a snapshot purges the log, the file used to stay at its high-water mark (redb reuses freed pages but never returns them). The log store now compacts after a purge: 11.0 MB went down to 2.66 MB (0.53x of the 5.05 MB indexed), and that is the size gate.** [M]
- **fsync-bound throughput: 664 small entries/s and 108 MB/s of 1 MiB entries on one node; 392 entries/s and 65 MB/s on three nodes.** Three nodes add a network round trip and a follower fsync per entry, and cost 40% of small-entry throughput. Batched ingest does not notice, because the entries are 8 MiB. [M]
- **A snapshot of the 17 MB corpus store builds in 0.15 s. A new learner receives and installs it and is serving in 0.17 s.** [M]

**Labels.** [M] measured on this machine, [E] estimated (method stated). Machine: AMD Ryzen 9 7950X (16 cores, 32 threads), 63 GB RAM, NVMe SSDs (Crucial T700, WD SN850X), Windows 11 Pro (10.0.26200), rustc 1.98.1, `--release`, openraft 0.9, tonic 0.14, redb 2.6.3. Other programs were running; warm page cache. Every node is a separate `memory-graph serve --data-dir` process on `127.0.0.1` (loopback, no real network), with its data directory on the same disk.

## Method

- Harness: the ignored test `measure_replication` in `crates/graph-cli/tests/cluster_e2e.rs`, driving the real release binary exactly as a user would:

  ```sh
  cargo test --release -p graph-cli --test cluster_e2e measure_replication -- --ignored --nocapture
  ```

- Data: the vendored corpus (`testdata/corpus`, nine repos, 1,684,464 source bytes). Each repo is indexed as one `memory-graph index --org corpus --repo <name>` run, a new process each time, so every timing includes nine process starts.
- **Embedded ingest:** `--db <new file>`, best of 3.
- **Replicated ingest:** the same nine runs with `--server <leader>`. One node: `serve --data-dir --bootstrap`. Three nodes: node 1 `--bootstrap`, nodes 2 and 3 `--wait-for-membership`, joined with `cluster add-learner` / `cluster promote` before the clock starts. The clock stops when the leader has acknowledged the last write, which means a majority has fsynced it.
- **Log contents:** after a one-node ingest, the node is stopped and `raft.redb` is read directly (the `raft_log` table): entries, encoded bytes, and 25 bytes of framing per entry (`kind | term | node | index`, see `raft/log_store.rs`).
- **fsync throughput:** `RemoteStore::index_bytes` in a loop, one call = one log entry (a `Write.IndexFile` proposal). 300 calls with a 1 KiB single-token file, then 20 calls with a 1 MiB single-token file. Single tokens keep the store's per-token work small, so the loop measures the log (proposal, replication, fsync, apply) rather than the tokenizer.
- **Snapshot build:** `cluster snapshot --json` against the one-node server after the corpus ingest (built on the server; no download).
- **Snapshot install:** with `--log-keep-entries 0`, the snapshot above purges the whole log. A fresh `--wait-for-membership` node is then added with `cluster add-learner`. It can only catch up by an `InstallSnapshot`. The time runs from the add until its `applied_index` (from `cluster status`) reaches the leader's. (Measured in stage B. Since stage C, `--wait-for-membership` is retired and `measure_replication` starts the node with `--join <leader> --standby` instead, timing from the start of the joining process.)
- **Size gate:** `raft_log_after_snapshot_and_purge_stays_within_bounds_of_source` in `crates/graph-cli/tests/size_gate.rs` (debug build; the sizes do not depend on the build).

## Results

### Ingest [M]

| run | seconds | share of embedded speed |
|---|---:|---:|
| embedded (`--db`, best of 3) | 1.319 | 100% |
| one node (`--data-dir --bootstrap`, `--server`) | 1.399 | 94% |
| three nodes, via the leader | 1.398 | 94% |

The server parses and commits on the leader as the embedded store would. The 6% gap is the client reading and sending files, plus the log entry's own fsync. Three nodes cost no more than one here because an ingest is 19 entries, so a follower's round trip and fsync per entry amount to milliseconds in total. [M]

### The log [M]

| quantity | value |
|---|---:|
| entries after one corpus pass | 21 (19 writes, a blank entry and the bootstrap membership) |
| encoded bytes | 1,720,142 |
| framing | 525 B (25 B/entry) |
| payload | 1,719,617 B (1.02x source) |
| `raft.redb` after one pass (1 pass) | 6,836,224 B (4.06x source) |
| `raft.redb` after three passes (3 passes, size gate) | 11,030,528 B (2.18x of 5,053,392 B) |
| after `cluster snapshot` + purge, before compaction (3 passes) | 11,030,528 B (unchanged: 2.18x) |
| after `cluster snapshot` + purge + compaction (3 passes) | 2,658,304 B (0.53x) |
| empty `raft.redb` (just created) | 1,589,248 B |

The payload is the prost `LogCommand`: the file bytes, their path, language and fingerprint. It is replicated as bytes and never as JSON (D5). The file overhead before a snapshot is redb's rather than the log's. Each ~90 KB entry takes a power-of-two run of pages, and a small file is dominated by its 1.6 MB floor.

**Compaction after a purge (added in this change).** Without it, a snapshot purges the log's rows but the file keeps its size. redb reuses the pages for later entries but never truncates. So between two snapshots the file held the largest log it ever had: up to `--snapshot-log-bytes` (default 1 GiB) plus the kept entries. `RedbLogStore::purge` now calls `compact_if_sparse`, which works in four steps:

1. It releases the purge's pages with two empty commits. redb frees pages only on a later commit, and `compact` does the same itself.
2. It reads the live size from redb's own stats (`allocated_pages x page_size`).
3. It runs `Database::compact` if the file is at least twice that size plus 1 MiB, and has grown by 1 MiB since the last compaction.
4. It takes the write side of a lock that every log transaction holds the read side of, so no transaction of ours is open, as `compact` requires.

We chose redb's `compact` over rebuilding the file, for these reasons:

- **Durability is intact.** `compact` commits with two-phase commits, so an interrupted compaction leaves a valid file with the purge already done. Rebuilding would need a second file, a rename that has to be atomic, and a directory fsync on every platform. That is more code, and more crash windows for the vote and the purge point, which live in the same file.
- **Its cost is bounded.** The pause is bounded by what the purge left: `--log-keep-entries` entries, default 1000. Appends wait for it, and it runs once per snapshot. Here it takes milliseconds.
- **Rebuilding cannot do better.** A fresh redb file is already 1.59 MB, and the compacted file ends near that floor plus one growth region.

This also found a policy bug: `purge_batch_size` was 64, so openraft purged only once 64 entries could go. A whole corpus index is 19 entries of up to 8 MiB, so after a snapshot nothing was purged at all. Up to 64 x 8 MiB of log could stay. It is now 1. A purge is one range delete plus, at most, one compaction.

**Why the gate uses three passes.** The spec's gate is `raft.redb <= 1.5x source` after an index, a snapshot and a purge. With one corpus pass (1.68 MB) no redb file can meet it: an empty one is 1.59 MB (0.94x), and the compacted log measured 1.58x, made of that floor plus one region redb grows into on the next write. Three passes index 5.05 MB, so the ratio measures the log rather than redb's constant, and the gate passes at 0.53x. On a real tree (hundreds of MB) the floor is negligible. [M]

### fsync throughput [M]

| cluster | 1 KiB entries/s | 1 MiB entries/s | 1 MiB MB/s |
|---|---:|---:|---:|
| one node | 664 | 103.1 | 108.1 |
| three nodes (loopback) | 392 | 62.3 | 65.3 |

Every entry costs, in order: the leader's log fsync, a follower's log fsync (three nodes: the first of two followers), and the leader's apply transaction with its own fsync, before the acknowledgement. The small-entry rate is fsync latency: about 1.5 ms per entry on one node and 2.6 ms on three. The client sends one entry per call, so nothing is pipelined. `index` batches files into 8 MiB entries, so an ingest pays this per 8 MiB, not per file. [M]

A real network adds its round trip per entry. At 0.5 ms it would cost three nodes about 15% more on small entries [E], and nothing measurable on 8 MiB ingest batches [E].

### Snapshots [M]

| operation | time | size |
|---|---:|---:|
| build (`cluster snapshot`, corpus store) | 0.148 s | 17,379,328 B |
| transfer + install on a new learner, until it applied the leader's index | 0.167 s | same |

The build is `V2Store::export_snapshot` from one read transaction, plus the SHA-256 and the `.meta`. The install streams 1 MiB chunks over the `Raft` service, verifies the SHA-256 and size, and swaps the store file under the slot's write lock. Reads on the learner answer `UNAVAILABLE` during that window (D8). `cluster add-learner` returned after 0.021 s, before the install finished: openraft's blocking add waits for the change and the replication stream, not for a snapshot install. The CLI's help text says so, and the e2e test waits on `applied_index` instead. [M]

## Verdict

- ADR 0004 revisit trigger ("replicated ingest below 50% of embedded"): **not tripped**. The measurement is 94% on one node and on three loopback nodes. [M]
- The log does not accumulate on disk after snapshots, now that a purge compacts. The size gate pins it at <= 1.5x the indexed source (measured 0.53x). [M]
- Not measured here: a real network, a large tree (the corpus is 1.7 MB), and a follower on a slower disk than the leader. The small-entry numbers are the floor that a real network adds to. [E]

## Stage F at scale (epic story 25)

Date 2026-09-28. Same machine as above: AMD Ryzen 9 7950X, 63 GB RAM, NVMe, Windows 11 Pro, rustc 1.98.1, `--release`. Three nodes are separate `serve --data-dir` processes on loopback, sharing one disk. All numbers are [M].

**Method.**
- **Harness:** the ignored test `measure_replication_at_scale` in `crates/graph-cli/tests/cluster_e2e.rs`, which drives the release binary. `MG_SCALE_TOKENS=10000000` generates a deterministic tree of about that many tokens (`generate_tree`: Rust, C#, JavaScript, HTML with extractors, Python on the fallback tokenizer, in ten repos). Without it, the harness uses the vendored corpus.
- **Ingest:** one `index` process per repo. Embedded is best of 3 on the corpus, one run at 10 M. The one-node run uses `--bootstrap --log-keep-entries 0`. The three-node run has two `--join --auto-promote` nodes, and the clock starts once there are three voters.
- **Snapshot:** built with `cluster snapshot` on the one-node server. Install is timed from starting a `--join --standby` learner after the purge until it has applied the leader's index.
- **Reads:** six token searches (`--org`, limit 100), 50 rounds after a warm-up, in process through `RemoteStore` (local and linearizable) against the leader and a follower of the three-node cluster. The baseline is the same queries on the embedded file in process. "RPC overhead" is remote p50 minus embedded p50.
- **Runs:** the corpus and 10 M results below come from an idle machine; the 10 M row shows two runs. Earlier 10 M runs overlapped with `cargo` builds on the same machine. They measured 3-node ingest at 43% and 66% of embedded, and one-node ingest at 76% and 79%. See issue #123.

```sh
cargo test --release -p graph-cli --test cluster_e2e measure_replication_at_scale -- --ignored --nocapture
MG_SCALE_TOKENS=10000000 cargo test --release -p graph-cli --test cluster_e2e measure_replication_at_scale -- --ignored --nocapture
```

| | corpus | 10 M tokens (2 idle runs) |
|---|---:|---:|
| source | 1,684,464 B, 660 files, 243,987 tokens | 41,728,360 B, 10,811 files, 10,006,836 tokens |
| store | 17,379,328 B | 539,504,640 B |
| embedded ingest | 1.324 s | 9.160 / 8.935 s |
| 1-node ingest (share of embedded) | 1.280 s (103%) | 11.345 / 11.202 s (81% / 80%) |
| 3-node ingest via the leader (share of embedded; trigger < 50%) | 1.424 s (93%) | 12.328 / 12.575 s (74% / 71%) |
| snapshot build | 0.135 s | 3.860 / 3.823 s |
| snapshot transfer + install on a new learner | 0.165 s | 1.246 / 1.222 s |
| read p50 / p95, embedded (in process) | 0.570 / 0.701 ms | 9.812 / 11.599 ms |
| read p50 / p95, follower local | 0.773 / 0.917 ms | 10.342 / 12.091 ms |
| read p50 / p95, follower linearizable | 0.966 / 1.098 ms | 11.000 / 13.176 ms |
| read p50 / p95, leader local | 0.777 / 0.914 ms | 11.032 / 13.381 ms |
| read p50 / p95, leader linearizable | 0.893 / 1.027 ms | 11.414 / 13.537 ms |
| RPC overhead p50 (worst of the four; trigger > 5 ms) | 0.396 ms | 1.603 / 0.954 ms |

**Reading it.**
- Replicated ingest loses ground with size. On the corpus it matches embedded. At 10 M tokens it runs at 80% on one node and 71-74% on three. Each 8 MiB entry now pays its log fsync on the leader, a follower's fsync and the apply transaction, and the three nodes share one disk.
- Under concurrent build load, one three-node run dropped to 43%, past the D5 trigger. It did not reproduce on an idle machine. It is issue #123: the margin is thinner at scale, and one shared disk is the worst case.
- **Linearizable versus local reads on a follower:** linearizable adds about 0.2 ms at the corpus and 0.5-0.7 ms at 10 M. That is one ReadIndex round trip to the leader.
- **RPC overhead** stays at 0.2-0.4 ms on the corpus and 0.4-1.6 ms at 10 M, where answers are 100 hits with spans. That is well under the 5 ms D1 trigger.
- **The D7 trigger (install slower than replaying the retained log):** a new learner installs the 540 MB store in 1.2 s, while the same log took 11 s to apply on the leader. The trigger is not tripped.

### Re-run on a mostly idle machine (issue #123) [M]

Date 2026-10-12. Same machine, `origin/main` at `0e66092`, `MG_SCALE_TOKENS=10000000`, three back-to-back runs. No `cargo` build or other benchmark ran alongside. The generated tree is unchanged (41,728,360 B, 10,811 files), and the store indexes it as 9,877,116 tokens in 539,504,640 B. Both this count and the 10,006,836 above are the stored token count that the harness reads back from the index, not a count from the generator. The bytes and files match exactly, so the tree is the same. The 1.3% difference comes from tokenizer and extractor changes merged between the two runs. I did not bisect which change caused it.

| run | embedded ingest | 1-node (share) | 3-node via the leader (share; trigger < 50%) |
|---|---:|---:|---:|
| 1 | not captured | not captured | 14.722 s (74%) |
| 2 | not captured | not captured | 14.741 s (73%) |
| 3 | 10.488 s | 13.500 s (78%) | 14.469 s (72%) |

The share is computed by the harness against the same run's embedded ingest. For runs 1 and 2, only the summary line was kept. Run 3 also measured: snapshot build 4.6 s, learner install 1.1 s, and a worst RPC overhead p50 of 0.36 ms.

The result is 72-74% on three nodes and 78% on one, which matches the 71-81% measured on an idle machine on 2026-09-28. The 43% run did not reproduce. D5 is not tripped. The trigger is judged on an idle, dedicated machine, which is the spike's method. A run that shares its one disk with a concurrent build measures that contention, not replication. No code change was made. Measuring on separate disks or machines, and profiling where the three-node gap grows with size, are tracked in issue #319 (the profile is below, "Gap profile (#319)"). They are still worth doing when that hardware is available. It would remove the shared-disk worst case, but it is not needed to clear the trigger.

### Gap profile (#319) [M]

Date 2026-12-08. Commit `9d87c71` (branch `spike/319-gap-profile`), AMD Ryzen 9 7950X, 63 GB RAM, Windows 11 Pro, power plan High performance. All files (source tree, embedded db, three node dirs) on one Crucial T700 4 TB NVMe (`D:`). A Defender exclusion for the scratch dir was added for the runs and removed (and checked gone) afterwards. `--release`, runs back to back, nothing else building.

**Method.** `MG_PROFILE_RAFT=1` (new, off by default and absent from `/metrics` when off) makes each node time its Raft log append: encode+insert of the entries, and the redb commit (page writes and the fsync), exported as `mg_raft_append_encode_seconds_total` and `mg_raft_append_commit_seconds_total`. Apply time is the existing `mg_apply_duration_seconds` sum. `measure_replication_at_scale` starts every node with `--metrics-listen` when the variable is set, scrapes before and after the 1-node and the 3-node ingest only, and now reads the whole source tree once (discarded) before the embedded phase, so embedded no longer pays the cold cache alone.

```sh
MG_PROFILE_RAFT=1 MG_SCALE_TOKENS=50000000 cargo test --release -p graph-cli --test cluster_e2e measure_replication_at_scale -- --ignored --nocapture
```

| size | run | embedded | 1-node (share) | 3-node (share; trigger < 50%) |
|---|---|---:|---:|---:|
| corpus (2,429,131 B, 795 files, 334,527 tokens, 31 repos) | 1 | 4.490 s | 4.416 s (102%) | 4.411 s (102%) |
| | 2 | 4.497 s | 4.421 s (102%) | 4.425 s (102%) |
| | 3 | 4.495 s | 4.408 s (102%) | 4.407 s (102%) |
| 10 M (41,728,360 B, 10,811 files, 9,877,116 tokens) | 1 | 10.133 s | 12.782 s (79%) | 13.790 s (73%) |
| | 2 | 10.800 s | 13.033 s (83%) | 13.661 s (79%) |
| | 3 | 10.210 s | 13.160 s (78%) | 14.161 s (72%) |
| 50 M (209,550,275 B, 54,055 files, 49,384,648 tokens, 2.16 GB store) | 1 | 50.510 s | 65.669 s (77%) | 72.553 s (70%) |
| | 2 | 50.389 s | 66.155 s (76%) | 72.812 s (69%) |
| | 3 | 50.069 s | 65.274 s (77%) | 72.795 s (69%) |

The corpus has grown since September (31 repos, one `index` process each), so its times are dominated by process start-up and are not comparable with the 1.3 s above. 10 M lands at 72-79%, inside the 71-81% recorded before: the sanity check holds.

**Deltas (means of three runs).**

| size | 1-node minus embedded (client + log path) | 3-node minus 1-node (replication) | margin to the D5 trigger (3-node share minus 50%) |
|---|---:|---:|---:|
| corpus | -0.08 s | 0.00 s | 52 points |
| 10 M | +2.61 s | +0.88 s | 25 points (worst run 22) |
| 50 M | +15.38 s | +7.02 s | 19 points (worst run 19) |

**Where the time goes (seconds during the ingest, means of three runs; node 1 is the leader).**

| size | phase | node | encode | commit (fsync) | apply |
|---|---|---|---:|---:|---:|
| 10 M | 1-node | 1 | 0.032 | 0.049 | 11.85 |
| 10 M | 3-node | 1 | 0.031 | 0.068 | 12.61 |
| 10 M | 3-node | 2 / 3 | 0.036 | 0.063 | 12.65 / 12.71 |
| 50 M | 1-node | 1 | 0.183 | 0.222 | 63.76 |
| 50 M | 3-node | 1 | 0.174 | 0.256 | 69.86 |
| 50 M | 3-node | 2 / 3 | 0.187 | 0.293 / 0.322 | 68.99 / 69.20 |

**Reading it.**
- The Raft log append is not the gap. Encode plus commit is under 0.1 s at 10 M and under 0.6 s at 50 M on every node, below 1% of the ingest. The follower fsync is the same order (0.06-0.32 s).
- The state-machine apply is. On one node the apply sum (11.8 s at 10 M, 63.8 s at 50 M) is already longer than the whole embedded ingest (10.4 s, 50.3 s), which parses and writes in the client: the server's serial apply of each batch, not the client or the log, sets the clustered ingest time, and it accounts for most of the 1-node delta.
- On three nodes the leader's apply grows by 0.76 s at 10 M and 6.1 s at 50 M, which is most of the 3-node minus 1-node delta (0.88 s, 7.0 s). The followers apply the same entries at the same time on the same disk and CPU, so the growth is apply under contention from the other two appliers, not replication traffic or fsync.
- The gap grows faster than the corpus: the 3-node share falls from 75% (10 M mean) to 69% (50 M), and the margin to D5 from 25 to 19 points. Not tripped.

**Caveats.** `generate_tree` draws from about 24 words, so the dictionary stays tiny and real source would intern more strings. All three nodes share one NVMe and one CPU: this is the worst case for the "apply under contention" effect, and separate disks or machines (issue #319 item 1) would likely shrink the 3-node minus 1-node delta. The Defender exclusion covered the scratch dir only for these runs; earlier sections ran with Defender on. `mg_apply_duration_seconds` times the apply call; time an entry waits for apply is not in it.

**Conclusion.** The three-node gap grows in the state-machine apply, not in the Raft log append or the follower fsync. The apply already exceeds embedded ingest on a single node, and sharing one disk and CPU with two more appliers adds roughly 10% to it at 50 M. Faster apply is the lever, if the margin ever matters; the log path is not. Issue #406 followed it up (next section).

### Apply profile (#406) [M]

Date 2026-12-18. Branch `perf/406-apply` from `86c1c51`, the same machine and disk as above (Ryzen 9 7950X, one NVMe `D:`), `--release`, runs back to back. No Defender exclusion covered the scratch dir (`D:\tmp\406-work`) this time, unlike the #319 runs, so absolute times are a little higher.

**Method.** `MG_PROFILE_RAFT=1` now also splits every `IndexChunk` apply into three counters: decode (the log command bytes to a message), prepare (`Store::prepare` of every file: decode, parse, tokenize, lay out the v2 stream) and store commit (`index_prepared_marked`: the one marked transaction, fsync included). They are exported as `mg_apply_decode_seconds_total`, `mg_apply_prepare_seconds_total`, `mg_apply_commit_seconds_total` and `mg_apply_index_chunks_total`, under the same switch and with the same "not part of the metric contract" rule as the append timers. `measure_replication_at_scale` prints them next to the apply sum.

```sh
MG_PROFILE_RAFT=1 MG_SCALE_TOKENS=10000000 cargo test --release -p graph-cli --test cluster_e2e measure_replication_at_scale -- --ignored --nocapture
```

**Where the apply time went (before, 10 M, node 1, three runs).**

| run | embedded | 1-node (share) | 1-node apply | decode | prepare | store commit | 3-node (share) | 3-node leader apply (prepare / commit) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 10.847 s | 13.550 s (80%) | 12.340 s | 0.012 | 3.996 | 8.325 | 14.433 s (75%) | 13.203 s (4.247 / 8.934) |
| 2 | 11.157 s | 13.804 s (81%) | 12.703 s | 0.011 | 4.091 | 8.594 | 15.203 s (73%) | 13.815 s (4.353 / 9.437) |
| 3 | 10.984 s | 13.674 s (80%) | 12.452 s | 0.011 | 4.016 | 8.417 | 14.675 s (75%) | 13.366 s (4.197 / 9.149) |

**Reading it.**
- Decoding the log command is free (about 0.01 s; the bytes are already a protobuf message).
- A third of the apply (4.0 s of 12.4 s) was the prepare: every node parses the files of each entry itself (by design: ADR 0015 D3, each node records its own extractors hash), and `apply_command` did it on one thread, file after file, before the entry's transaction. The embedded ingest parses on every core and overlaps that with its single writer, so it never pays the parse on the critical path.
- The store commit (8.3-8.6 s) is the rest: one transaction and fsync per entry, and an entry carries up to 8 MiB of source, so 42 MB of source makes only a handful of entries per repo and per-entry fsync is not the lever. The commit alone stays below the whole embedded ingest (10.3-11.2 s), which writes the same data on one writer in its own `--chunk-bytes` transactions (its commit time was not measured separately).

**Fix (Phase 2).** `apply_command` now prepares an `IndexChunk`'s files on up to `available_parallelism()` scoped threads (`prepare_chunk`, with the extractor stack size, #245), then commits them in the same single marked transaction as before. Each file is prepared exactly as before (`Store::prepare`, its fingerprint pre-check against the store as it was before the entry's commit), results are kept in file order and the first error in file order is returned, so the outcome, a refusal included, is identical on every replica and for any thread count (unit test `a_parallel_prepare_matches_the_serial_one`, 1/2/8/64 threads, a duplicate path, two bad files). Nothing on disk, on the wire, in the `LogCommand` or in the Raft durability changes; the `raft_sm` marker, failpoints and the disk-stall retry are untouched (a retried entry re-prepares, as before). If no prepare thread can be started the entry is prepared serially, as before, rather than failing the apply. One difference: the transient parse memory of an entry is now that of up to one thread per core at once (bounded by the 8 MiB entry cap), where it was one file at a time; the server apply has no scratch budget like the embedded ingest's, so parse memory is up to one file per core at once, bounded by the 8 MiB entry cap. A chunk with an early bad file still prepares every file before returning that file's error: wasted work only, the outcome is the same.

**After (10 M, three runs).**

| run | embedded | 1-node (share) | 1-node apply | decode | prepare | store commit | 3-node (share) | 3-node leader apply (prepare / commit) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 10.905 s | 10.418 s (105%) | 9.226 s | 0.012 | 0.795 | 8.412 | 11.700 s (93%) | 10.389 s (1.101 / 9.265) |
| 2 | 10.567 s | 10.546 s (100%) | 9.286 s | 0.012 | 0.756 | 8.512 | 11.575 s (91%) | 10.394 s (1.126 / 9.245) |
| 3 | 10.295 s | 10.424 s (99%) | 9.323 s | 0.012 | 0.781 | 8.523 | 11.690 s (88%) | 10.401 s (1.138 / 9.240) |

Means: the 1-node share goes from 80% to 101% of embedded (ingest 13.68 s to 10.46 s), the 3-node share from 74% to 91% (14.77 s to 11.66 s), and the 1-node apply from 12.50 s to 9.28 s. Prepare drops from 4.03 s to 0.78 s (1.1 s on three nodes, which share the 16 cores); the store commit is unchanged.

**What is left.** The apply is now the store commit (about 90% of it). Further gains would need the commit to overlap the next entry's prepare (pipelining applies, which openraft hands to the state machine one batch at a time and the leader's `index_here` proposes one entry at a time), or fewer, larger transactions across entries (several entries in one redb transaction, which changes the per-entry exactly-once unit and would want an ADR note). Neither is needed for D5: the 3-node margin to the trigger is now about 41 points at 10 M. The caveats of the #319 section apply (generated source with a tiny dictionary; all nodes on one disk and CPU; `mg_apply_duration_seconds` excludes the time an entry waits for apply). 50 M was not re-measured.

### Soak (60 minutes) [M]

Script: `scripts/cluster_soak.py` (see [testing.md](../testing.md)). It ran in release on the machine above, from `stage-f` at `ccbdff1` (which includes Stage D, PR #119):

```sh
python scripts/cluster_soak.py --bin target/release/memory-graph --minutes 62 --csv soak-samples.csv
```

The three nodes ran with `--snapshot-log-entries 1000 --log-keep-entries 100`, so snapshots and purges happen every few thousand writes rather than every 10000. The writer loop alternated one-file `index-file` batches and 20-file `index <dir>` batches through `--server a,b,c`.

**Restarts.** A node was restarted every 5 minutes, round robin, alternating a graceful stop (Ctrl-Break) and a kill (TerminateProcess). That made 12 restarts: 6 graceful, all of which exited 0, and 6 kills. Each restarted node caught up with the leader's committed index in 0.01-0.70 s.

**Writes.** 39,512 batches were attempted and all 39,512 were acknowledged; none failed. At the end, every node held every acknowledged batch with every file, and all three had converged at applied index 58,974.

**Purge policy.** The purged index advanced from 0 to about 57,900 on every node. `log_bytes` (the size of `raft.redb`) stayed between 0.73 and 3.9 MB for the whole hour, against a 64 MiB bound. It did not grow with the ~59,000 entries written.

| t (min) | node 1 log_bytes / purged | node 2 | node 3 |
|---:|---:|---:|---:|
| 0 | 1,589,248 / 0 | 1,589,248 / 0 | 1,589,248 / 0 |
| 5 | 2,117,632 / 4,900 | 1,617,920 / 4,900 | 1,617,920 / 4,900 |
| 10 | 1,531,904 / 9,900 | 2,019,328 / 9,900 | 1,617,920 / 9,900 |
| 15 | 1,531,904 / 14,900 | 1,605,632 / 14,900 | 2,117,632 / 14,900 |
| 20 | 2,060,288 / 18,900 | 1,605,632 / 18,900 | 1,748,992 / 18,900 |
| 25 | 1,748,992 / 23,900 | 3,702,784 / 23,900 | 1,748,992 / 23,900 |
| 30 | 1,789,952 / 27,900 | 1,691,648 / 27,900 | 1,789,952 / 27,901 |
| 35 | 1,789,952 / 32,901 | 1,691,648 / 32,900 | 1,531,904 / 32,901 |
| 40 | 1,638,400 / 37,902 | 1,691,648 / 37,901 | 1,531,904 / 37,902 |
| 45 | 1,638,400 / 42,902 | 1,773,568 / 42,928 | 1,531,904 / 42,902 |
| 50 | 1,638,400 / 46,902 | 1,773,568 / 46,928 | 1,773,568 / 46,902 |
| 55 | 1,896,448 / 51,902 | 1,773,568 / 51,928 | 1,835,008 / 51,902 |
| 60 | 1,896,448 / 55,902 | 1,691,648 / 55,930 | 1,835,008 / 55,902 |
| 62 (end) | 1,896,448 / 57,902 | 1,691,648 / 57,930 | 1,515,520 / 57,902 |

Peaks over the run: 2.83 MB (node 1), 3.87 MB (node 2), 3.93 MB (node 3). The CI `cluster` workflow runs a 5-minute variant weekly (`--minutes 5 --restart-every 60`).

### Stage F verdict

- **D1 (RPC overhead > 5 ms p50 at 10 M tokens):** not tripped. The worst p50 was 1.6 ms.
- **D5 (replicated ingest < 50% of embedded):** not tripped on an idle machine, which measured 71-81%. One run under load measured 43%. The 2026-10-12 re-run for issue #123 measured 72-74% on three nodes, so the 43% did not reproduce.
- **D7 (snapshot install slower than log replay):** not tripped. Install took 1.2 s, against 11 s to apply the log.
- **Soak:** no acknowledged write was lost in 62 minutes with 12 restarts, and the log stayed bounded (under 4 MB) with the purged index advancing on every node.
