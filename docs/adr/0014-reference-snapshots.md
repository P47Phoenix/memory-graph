# ADR 0014: Reference snapshots for a single-node `--db` server

**Status:** Accepted (2026-12-02, by the owner; proposed on 2026-12-01). The owner accepted it with its defaults and asked that reference mode log a start-up warning about its integrity risk (no independent local copy, the Raft log purged), plus docs and examples that show `--db` and `--data-dir` side by side (R9). Answers issue [#347](https://github.com/P47Phoenix/memory-graph/issues/347). Amends [ADR 0004](0004-client-server-and-replication.md) D7 ("a snapshot is a consistent copy of the store file") and [ADR 0006](0006-snapshots-object-storage.md) (a backup per snapshot build); see [Amendments](#amendments). Builds on the disk guard of issue #348 / PR #353.

## In plain words

1. A `--db` server is a cluster of one. Its store already holds every applied write durably, and records the last applied Raft log index in the same transaction.
2. Today every snapshot is a full copy of that store. On one node, the copy only exists so that openraft may purge its log, and nobody ever reads it.
3. This ADR makes a `--db` server's snapshot a **reference**: a small `.ref.meta` file that says "the live store holds everything up to index N". The log is purged up to N as before.
4. Real copies are made only when someone needs the bytes: `cluster snapshot --out` and `cluster snapshot --upload`.
5. A `--db` server refuses every membership change, so nothing ever needs to send a reference to another node.

## Context

The numbers in #347, from a 50 GB store on one `--db` server:

- **Disk at rest about 2x the store**: 49.9 GB store + 49.9 GB snapshot + 4.3 GB log, about 104 GB. Peaks reach about 3x while a build runs next to a `vacuum --compact`.
- **Hour-long builds.** `export_snapshot` copies every row in one read transaction. Builds grew from about 9 to 60 minutes as the store grew (`snapshot built index=7209 took_ms=3601872`).
- **Unbounded log growth on a short disk.** A build needs free space for a full copy, even with `--min-free-disk 0` (#348). Without that space every build is postponed and the log is never purged: it grew from 27 GB to 150 GB in six days, and the total reached 355 GB.

What openraft needs from a snapshot (the pinned fork, openraft 0.9.25):

- At start-up `get_initial_state` keeps only the current snapshot's meta. It calls the builder only when there is no snapshot and the log was purged.
- A purge goes up to `snapshot.last_log_id + 1 - max_in_snapshot_log_to_keep`, capped at the snapshot.
- Snapshot data is read only to replicate it (`full_snapshot`), to install it, and by `Raft::get_snapshot`, which memory-graph never calls.
- The meta needs `last_log_id` and `last_membership`. `read_applied` reads both from the store.

## Decisions

| # | Decision |
|---|---|
| R1 | **The sidecar says what it is.** `SnapshotSidecar` gains `kind: copy \| reference` and `format: u32`, both `#[serde(default)]` (copy, 1), so every existing local `.meta` and every backup `.meta` still parses. A copy keeps format 1 (so binaries from before this ADR still read backups). A reference is format 2, with an empty `sha256` and `size` 0. A binary refuses a snapshot directory holding a sidecar format above the one it knows (a hard start-up error), and `--restore` refuses one too, as well as any reference. |
| R2 | **A distinct name.** A reference is `snap-<term>-<index>.ref.meta`, and its phantom data path is `snap-<term>-<index>.ref.redb` (never created), so `meta_path_of` and `read_sidecar` work unchanged. Listing accepts a reference without a data file. At one index, a snapshot of the node's own kind wins. A build reuses a pair at the same index only if it is the same kind, so a copy moves to a reference without waiting for a new entry. The existing prune removes the old copy once the first reference is written. |
| R3 | **A mode, set per server.** `serve --snapshot-mode reference\|copy` (config key `snapshot-mode`). The default is `reference` under `--db` and `copy` under `--data-dir`, which refuses `reference`. A reference build reads the live store's marker and membership, writes the meta durably, and prunes. It takes no disk guard and is not reported to the backup uploader. A copy build is unchanged: the disk guard of #353, then the export. The snapshot policy and `cluster snapshot` skip the disk-guard pre-check in reference mode, and so does the start-up rebuild of an outdated snapshot. |
| R4 | **The single-node rule is enforced.** `AddLearner`, `Promote`, `Remove`, `TransferLeader`, `Join` and `UpdateAdvertise` against a `--db` server answer `FAILED_PRECONDITION` ("a --db server is a cluster of one; use --data-dir to add nodes"). The leader-side auto-promote is never started there. `RaftNode`'s membership mutators refuse too, as a backstop. This applies to every `--db` server, in either mode. |
| R5 | **Copies on demand.** `SnapshotDir::export_copy` checks the disk guard, exports the store to `snap-export-<nanos>-<n>.redb.tmp` (never pruned while in use, swept at the next start after a crash), and describes that file by its own marker, sha256 and size. While it is written, what it still has to write is reserved in the disk guard, so every other check (a copy build, a write) counts that room. It is not a build: it does not touch the build counters, the policy's back-off or `cluster status`'s "snapshots blocked". On-demand copies are **single-flight** (`export_copy_shared`): a caller arriving while one is made waits for it and shares it, so two callers never write two copies. The export runs on the blocking pool and finishes even if its caller goes away. A finished copy is kept for 10 minutes and handed to a later caller while the store has applied nothing since, so a cancelled `--out` is not an hour of wasted work; its file is removed once the keep runs out and its last holder lets go. `cluster snapshot --out` on a reference server builds a reference (so the purge moves forward), takes the shared copy, streams it with its sha256 and size, and lets go of it. Without `--out` it reports the reference. `cluster snapshot --upload` makes the copy in a detached task and queues it for the uploader once made; the upload job holds it until the job ends or is superseded. The caller is answered within its deadline: if the export or the upload runs past it, it gets `DEADLINE_EXCEEDED` ("continues in the background") and both go on. An on-demand copy reads the store through an export lease like a build (issue #336: the store's lock is held only to take the view, so reads, writes and a compact never queue behind it, and a store swap cancels it through the lease table), and uses the cancellable export of issue #337: it registers a cancel token like a build, so a graceful stop cancels it within a few rows, removes its temp file, fails every caller waiting on it with a cancelled error that names the shutdown, and drops a kept copy (nothing is kept or reused after shutdown). An install would cancel it too, though none reaches a single-node server. While it runs, its progress shows like a build's (`cluster status`'s `building` line, `snapshot_build`). A reference is never handed to the uploader: it would find no file, count it as replaced, and backups would silently stop. |
| R6 | **Never stream the live store.** `send_snapshot` refuses a reference with a clear message (a non-fatal `Unreachable`, retried by openraft). With R4 it is unreachable. |
| R7 | **Wire, additive.** `SnapshotInfo.kind = 7` and `StatusResponse.snapshot_kind = 38`. `PROTOCOL_VERSION` is unchanged; an older client sees the reference's size 0 and empty digest. |
| R8 | **Start-up.** A reference is never "outdated" in reference mode (it holds no store bytes, so the format and extractor checks do not apply), so the outdated-snapshot repair leaves it alone. In copy mode a reference counts as outdated, and so does a copy in reference mode: the start-up repair replaces it with the node's own kind (a reference at once; a copy after the disk guard). The interrupted-install repair stays quiet, because the log reaches the marker. A new check runs before openraft starts: if the store's marker is below the current reference snapshot or below the log's purge point, the server refuses to start (see the safety argument). The server logs the resolved snapshot mode and why at start-up. A reference written before openraft runs is at the store's applied index, so the snapshot policy never finds a build due and a build at that index is reused: in reference mode the node therefore purges the log up to the current snapshot (keeping `log_keep_entries`) right after start-up, and `cluster snapshot` does the same once its snapshot is current, so an idle server never keeps an unpurged log. (These explicit purges do not wait for `purge_batch_size`. Under `--data-dir`, the store-behind-log refusal never tells a member to delete its `raft.redb`, which holds its vote: it is told to restore the node, or remove it and join again.) |
| R9 | **A start-up warning (asked for by the owner, 2026-12-02).** A server running with reference snapshots logs one warning at start-up: no independent local copy of the store is kept (the snapshot is metadata pointing at the live store), and the Raft log is purged up to it (`log_keep_entries` 0 by default). So the log entries that would otherwise let an operator check or replay recent writes before a backup are gone, and a damaged store file has nothing local to recover from. It tells the operator to take backups (`cluster snapshot --out` or `--upload`, or `--backup-url`, which switches a `--db` server to copy snapshots), or to use `--snapshot-mode copy` (or `serve --data-dir` for a real server). A larger `--log-keep-entries` is not offered as a mitigation: the start-up check refuses any store whose marker is below the current reference, so kept entries cannot be replayed onto an older store copy. The message is constant; its fields are the mode, `log_keep_entries` and whether a backup location is configured (the backup URL itself is not logged). Without a backup location the warning is stronger (a separate message). A copy-mode server prints none. The docs and examples show the two setups (a local `--db` server and a real `--data-dir` server) side by side, with when to use each. |

## Safety argument

**Why the live store can stand in for the snapshot.**

- openraft believing its snapshot is at X while the store is at X+n is fine: `last_purged <= snapshot <= committed` holds, and a purge is capped at X.
- On restart, the applied state is read from the store's marker (X+n), and the log holds every entry above X minus the keep. The `RAFT_SM` marker makes any replay exactly-once, so nothing is applied twice.
- The full-copy path already had this race: `export_snapshot` reads the marker while applies continue.
- openraft reads a snapshot's data only to send or install it. With one member and R4, it never does.

**The one new invariant:** the store's marker is at or above the reference's index, durably.

- Every apply commits its marker in the same transaction as its data, with redb's default durability. `Durability::None` exists only under `cfg(test)`.
- A reference is written after reading a marker that is already committed, so the meta never names an index the store could lose. Its meta is written through a synced temp file and a rename before openraft hears of it. The parent directory is synced only best effort (a no-op on Windows; errors ignored on Unix), so a power cut can lose the newest meta. That is benign: the store still holds everything up to the lost reference, and on restart openraft sees an older snapshot (or none, and asks for a build, which writes a new reference). The real invariant, the marker at or above the purge point, is held by the store's own commits, not by the meta.

**The start-up refusal.** If the store's marker is below the current reference snapshot, or below the log's purge point, the store is older than its log, for example an old `<db>` copied back (with or without `<db>.snapshots` removed too). The entries below may be purged, so serving would skip them, or openraft would fail with an opaque re-apply error. The server refuses to start, and says to put back the matching store, or to remove `<db>.raft.redb` and `<db>.snapshots` to start a new log from the store as it is.

**Power cuts.** The power-cut tests (`tests/reference_snapshot.rs`) cut power after a reference and before its purge, and kill the log's disk inside the purge, for each cut mode. After the restart, the marker is at or above the reference, no acknowledged write is lost, and only entries above the marker are applied.

## Amendments

- **ADR 0004 D7:** "A snapshot is a consistent copy of the store file" becomes true only for `--data-dir` nodes and `--snapshot-mode copy`. A `--db` server's default snapshot is a reference to its live store.
- **ADR 0006:** "the leader copies each snapshot it builds" holds in copy mode. A `--db` server with a backup per build (`--backup-on leader` or `all`) defaults to copy mode. A reference server backs up with `--backup-on none` and `cluster snapshot --upload`.

## Consequences

- At rest, a `--db` server holds about the store plus a small log (about 54 GB for the 50 GB store in #347). There are no copy-time builds, and the log is purged however full the volume is.
- `<db>.snapshots/` is no longer a local recovery copy. A restorable copy comes from `cluster snapshot --out` or a backup.
- `cluster snapshot --out` and `--upload` still need room for one copy, and take as long as a copy takes.

## Decisions taken as defaults (open questions; the owner may override)

1. **Downgrade.** Binaries released before this change cannot be made to refuse a reference. They skip a meta whose data file is missing, and with a purged log openraft rebuilds a full copy at start-up: correct, but costly. Accepted and documented. The `format` field is enforced by binaries from now on (R1).
2. **`--backup-url` with `--backup-on leader|all` under `--db`.** The default mode becomes copy, and `--snapshot-mode reference` is refused with that combination, because a backup per build needs real copies. `--backup-on` itself defaults to `leader`, so `serve --db --backup-url ...` with no other flag stays in copy mode; reference snapshots with backups need `--backup-on none` (backups then come from `cluster snapshot --upload`). `--upload` and `--out` always build a copy on demand.
3. **`--log-keep-entries`** defaults to 0 in reference mode (there are no followers), so the ~54 GB target holds. An explicit flag still wins.
4. **The single-node guard applies to every `--db` server**, copy mode included.
5. **`--snapshot-log-percent`** (issue #338, which scales the byte trigger with the store, default 10) defaults to 0 in reference mode: a reference build is free, so scaling would only let `<db>.raft.redb` grow to a tenth of the store. An explicit flag or config key still wins.

## Alternatives considered

- **Hard-link the store as the snapshot.** The store keeps being written, so a hard link shares the changing bytes, and a link is not a consistent copy (the reason `install_with` copies). A reflink (copy-on-write clone) would be consistent, but only some file systems (Btrfs, XFS, APFS, ReFS) support it, and a reflink of a file redb is writing is not a consistent read without a pause.
- **Incremental snapshots.** These would cut the copy time but not the copy's disk space, and they need a format and an install path. That is much more than one node needs, since it never sends its snapshot.
- **Keep copies and only fix the disk guard.** This removes the unbounded log growth, but it keeps 2x disk and the hour-long builds.

## Not changed

- `--data-dir` clusters keep full-copy snapshots for `InstallSnapshot`.
- The write path, the purge mechanics, the log store, the `check_log_and_store` refusal, and the openraft fork.
