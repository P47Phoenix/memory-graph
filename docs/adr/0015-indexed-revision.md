# ADR 0015: Record each repo's indexed revision and extractor hash

**Status:** Accepted (2026-12-03, by the owner; proposed the same day). Answers issue [#385](https://github.com/P47Phoenix/memory-graph/issues/385). Touches the store (a new table), the wire contract and the Raft log of [ADR 0004](0004-client-server-and-replication.md).

## In plain words

1. After a run of `index` **completes**, the store records two strings for that repo: the git revision the caller passed (`--revision <sha>`) and the extractor hash of the binary that parsed the files.
2. `describe --json` (and `Store.Describe`, and the MCP `describe` tool) returns them as `indexed_revision` and `indexed_extractors_hash`.
3. A loader skips a repo when the revision matches the forge's head, the hash matches the server's `extractors_hash` (`cluster status`), and `open_batch` is false. It no longer needs its own state file, which goes stale after restores, a second loader or an image swap.

## Context

A daily refresh of an org with about 770 repos spends 46 minutes cloning repos that have not changed. Skipping the unchanged ones takes about 3 minutes. Today only a loader-side state file can tell them apart, and the store is the one place that knows what it actually holds.

## Decisions

- **D1. Storage.** A new table `indexed`: key `"org\0repo"`, value `{revision, extractors_hash}`. It is created on first write, and readers treat a missing table as empty, as with `open_batch` and `raft_sm`. Stored bytes of existing tables do not change, so `V2_SCHEMA_VERSION` is not bumped and an older binary still opens the file (it ignores the table). The catalog cannot hold it: it stores only `u64` values, and older readers reject unknown catalog keys.
- **D2. When it is written.** Only in the transaction that completes a run: the one that clears the repo's open batch today (`commit_each_counted` in `graph-store/src/v2.rs`). An interrupted store batch keeps the previous row, and `open_batch` stays true. *Amended 2026-12-04 (#388):* one CLI run is several store batches (or `Index` requests), and each completed one clears `open_batch`, so only the run's final batch records the revision; earlier batches record the hash and clear the revision. A run stopped between batches therefore leaves no revision (a loader re-indexes the repo) instead of the old one over partly new data. A completed run without `--revision` clears the revision and still records the hash, so an old revision never outlives the data it described.
- **D3. On a server.** One run is cut into several `IndexChunk` log entries. `IndexChunk` gains `optional string revision = 5` and `bool last = 6`. `index_here` (`services/write.rs`) sets them on the final entry only, and the state machine records the row when it applies that entry. Each node records **its own** `extractors_hash` at apply time, because each node parses the files itself. `LOG_COMMANDS_VERSION` goes from 3 to 4, so an older node is refused as a peer instead of applying entries whose new fields it would drop (the same guard as delete).
- **D4. Wire.** `IndexHeader.revision = 4` (optional), and `RepoInfo` gains `optional string indexed_revision = 9` and `optional string indexed_extractors_hash = 10`. The server announces a Hello capability `indexed_revision`. Against a server without it, `index --revision --server` fails with a clear error, as delete does (#329). Reading `describe` from an older server simply leaves both fields unset.
- **D5. Embedded `--db`.** The CLI passes `graph_server::extractors_hash(shipped_extractors)` into the store as an opaque string. graph-store stores and returns it but never computes it, so it gains no dependency on graph-server.
- **D6. Lifecycle.** Delete (#323) removes the row. Prune leaves it. Compact and `export_snapshot` copy the table (it joins their hand-kept table list), so snapshots and installs carry it. A reindex overwrites it.

## Consequences

- A loader can skip unchanged repos with one `describe --json` call, and the answer survives restores, failover and image swaps, because it lives with the data.
- One more small table. Its size is one short row per repo, so the size gate is not affected.
- A mixed-version cluster cannot run: the log-command bump refuses older peers, so every node upgrades together.

## Residual risk

- A binary from before this change can still index a repo in the file (embedded `--db`). It does not know the table, so it leaves the old row behind, and that row then describes a run that is no longer the latest. In a cluster the peer guard prevents this. On a single file, run the new binary after any downgrade, or delete the repo's row by reindexing.
- The revision is whatever the caller passed. The store does not check it against the files.
