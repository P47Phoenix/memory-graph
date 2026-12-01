# Storage

What the database file holds, how big it gets, and how to give space back.

- **Format.** One redb file holding an interned dictionary, one compact stream per file with sparse checkpoints, and count postings ([ADR 0003](../adr/0003-data-model.md)).
- **Size.** About 10x the source (measured 10.2x) and 70 bytes per token on the small test corpus (40 bytes per token at 10 M tokens, where page and dictionary overhead amortise). `scripts/measure-size.py` prints the full table and `crates/graph-cli/tests/size_gate.rs` enforces the ratio in CI (13x, 90 B/token; a reindex plus compact must stay within 1.2x of a fresh index).
- **Growth and reclaiming space.** Unchanged files add nothing on a rerun. `--reindex` can double the file until `vacuum --compact`, since redb reuses freed pages but never shrinks the file (and grows a file under 4 GiB by doubling it); an embedded `--reindex` run that replaced files prints a hint when the file ends at 2.5x its live data or more (a fresh or compacted file measures about 1.65x). `vacuum` frees dictionary terms after churn; `--compact` rebuilds the file when that is estimated to be worth it ([below](#reclaiming-space-vacuum---compact)).
- **Catalog.** `describe` and filter validation read a small counter catalog kept in step with every write, so they cost O(repos), not O(tokens). It is part of the format, written from the first index.
- **Page cache.** redb keeps recently read pages in memory. Without `--cache-bytes` (or serve's `cache-bytes`) the cache is a quarter of the memory available when the store opens, clamped to 64 MiB..4 GiB, or 256 MiB if the platform cannot report memory ([ADR 0008](../adr/0008-read-cache.md) phase 1); the cache is split 9:1 between reads and writes. An explicit size always wins. This applies to the CLI and serve only; library callers of `V2Store::open` keep redb's 1 GiB unless they pass a size. During `index` the page cache comes off the `--memory` ingest budget (#236): with a percentage (the default 70%), the heap the pipeline may grow into is that share of the free memory above the OS reserve **less the page cache** (`--cache-bytes`, or the derived size), so the two do not claim the same RAM. If a derived cache would leave less than the budget's floor (256 MiB of source, scaled down on small machines), `index` shrinks that cache, no lower than 64 MiB, until the budget sits at the floor; this is routine on a 16 GB machine, so it is silent. An explicit `--cache-bytes` is kept as given: when it pushes the budget onto the floor, `index` prints one warning with the numbers; pass a smaller `--cache-bytes` or a fixed `--memory` to choose the split yourself. A fixed `--memory 2G` is used as given: the cache is not subtracted from it. `index --stats --json` reports the cache it used (after any shrinking) as `stats.memory.page_cache`. Later samples during the run subtract only the part of the cache that has not yet shown up as a fall in free memory, so a filling cache is not counted twice. `memory-graph sysinfo` shows the same starting budget, labelled `index budget (after N page cache)`. `serve` is unchanged. The parse stack is not in the budget either (#254).
- **Versioned on disk.** Any change to the stored bytes bumps the schema version; a file from another version is refused without being written to.

## Reclaiming space: `vacuum --compact`

```sh
memory-graph vacuum                                          # drop dictionary terms no file uses
memory-graph vacuum --compact                                # ...then rebuild the file if it reclaims >= 15%
memory-graph vacuum --compact --compact-min-reclaim 30       # a threshold of your own (0..100; 0 always rebuilds)
memory-graph vacuum --compact --force-compact                # rebuild whatever the estimate says
```

A rebuild copies every row into a new file and renames it over the old one, so it needs free space for a full copy and, on a large store, takes a long time (tens of minutes at 30 GB). It only pays off after large deletes or re-indexes, so `--compact` first estimates what it would reclaim and skips the rebuild when that is below `--compact-min-reclaim` percent of the file (default 15; issue #349).

- **The estimate.** It reads redb's allocated pages (after two empty commits, so pages the last write freed count as free) and predicts the length of the rebuilt file from redb's growth rule: under 4 GiB a new file doubles from 1 MiB until the data fits, above that it grows 4 GiB at a time. So a fresh or just-compacted store, already at that length, shows next to nothing to reclaim, and a store under about 4 MiB never does (a rebuild would not make it smaller). The estimate errs high on the rebuilt size, so it can skip a rebuild that would have gained a little; `--force-compact` is the way past it.
- **Output.** A skip prints `compact: skipped, estimated reclaim N bytes (P%) of F bytes is below the 15% threshold (--compact-min-reclaim); pass --force-compact to compact anyway` and leaves the file alone. A rebuild prints `compact: running, estimated reclaim N bytes (P%) of F bytes, at least the 15% threshold (--compact-min-reclaim)` (or `, forced`) and then `compact: <before> bytes -> <after> bytes`. `--compact-min-reclaim` and `--force-compact` need `--compact`.
- **`delete --compact` and `index --reindex --compact`** take the same estimate with the default threshold; when they skip, `memory-graph vacuum --compact --force-compact` forces the rebuild. `delete --compact --json` reports the decision in its `compact` object (`skipped`, `forced`, `live_bytes`, `estimated_reclaim_bytes`, `min_reclaim_percent`, beside `before_bytes` and `after_bytes`).
- **On a server.** `--server <addr> vacuum --compact` sends the threshold and `--force-compact` in `Admin.Compact`; the server estimates, decides, and logs the decision at info (`compact ran` or `compact skipped: ...`, with the file, live and estimated reclaim bytes). A skip does not take the store's write lock or drop open snapshot handles. Compatibility: an older client sends no threshold and gets the default 15%, so its `vacuum --compact` may now skip (it prints `compact: N bytes -> N bytes`, the file unchanged); an older server ignores the new fields and always rebuilds.

## Deleting an org or a repo

`memory-graph delete --org O --repo R` removes one repo; `memory-graph delete --org O` removes the org and every repo in it (issue #323). Both work on `--db` and `--server`.

```sh
memory-graph delete --org acme --repo old-service --dry-run   # what would go; changes nothing
memory-graph delete --org acme --repo old-service --yes       # remove it
memory-graph delete --org event-2026 --yes --compact          # a whole org, then reclaim the space
```

- **What goes.** Every file of the repo whatever wrote it (`index`, `index-file`, `ingest`; unlike `index --prune`, which only removes directory-run files), its symbols and tokens, and the repo node, plus the org node when the whole org is deleted or its last repo is. The catalog is updated in the same transaction, so `describe` (and the MCP `list_repos` tool), `search` and `symbols` stop showing it at once. Other orgs and repos, including a repo of the same name in another org, are untouched. Names are case-sensitive, as indexed. An unfinished-batch marker left on a deleted repo by a crashed `index` is cleared too, so indexing the repo again does not report a stale open batch.
- **Confirmation.** Without `--dry-run`, `--yes` is required; without it the command refuses (exit 1) and changes nothing. `--dry-run` prints the repos, files, symbols and tokens that would be removed (from the catalog, the counts `describe` shows). `--json` prints `{"dry_run": ..., "deleted": {"repos": [...], "files": N, "symbols": N, "tokens": N, "org_removed": bool}}`.
- **Missing is a no-op.** Deleting an org or repo that does not exist changes nothing, prints `nothing to delete: ... not found` and exits 0, so a retry after a lost reply is safe. Deleting an empty repo (one pruned to 0 files, which `describe` lists as `0 files`) removes it.
- **One transaction.** The delete is all or nothing; a crash leaves either the old state or the new one.
- **Space.** Like a prune, a delete frees pages and dictionary terms but does not shrink the file. `--compact` then runs `vacuum` and rebuilds the file, as `vacuum --compact` does (needs free space for a full copy), when the rebuild is estimated to reclaim at least 15% of the file ([above](#reclaiming-space-vacuum---compact)); on `--server` it runs the server's vacuum and `Admin.Compact`. `--compact` cannot be combined with `--dry-run`.
- **Server and cluster.** `Write.Delete` needs the `write` role under auth, dry run included. Any node accepts it: a follower forwards it to the leader, and it replicates as one Raft entry that every node applies exactly once. A dry run is answered by the node it reaches. A server that supports it lists `delete` in its `Hello` capabilities; against an older server `delete --server` refuses before sending anything, with `this server does not support delete; upgrade it` and exit code 5 (protocol), and changes nothing. The wire protocol version is unchanged, so older CLIs keep working with a newer server. Peers are guarded separately: the set of Raft log commands has its own version (`LOG_COMMANDS_VERSION`, now 2), which is part of the extractor hash every peer RPC, join and snapshot install compares, so a node from before `delete` is refused as a cluster member instead of replicating entries it cannot apply. Upgrade every node of a cluster together.

## Schema 12: source encodings (upgrade notes)

Schema 12 ([ADR 0007](../adr/0007-source-encodings.md) C6) lets a File record carry its source `encoding` and `lossy` flag, and adds per-repo encoding and lossy counts to the catalog behind `describe`.

- **Upgraded on open.** A schema 9, 10 or 11 database is upgraded the first time a schema-12 binary opens it, in one small commit, with no re-index: 9 and 10 are only restamped (everything in them is UTF-8); 11 also has its encoding counts recounted from its File nodes. UTF-8 files keep their bytes and fingerprints, so the next `index` re-parses none of them.
- **Older binaries refuse it.** Once upgraded, a binary older than schema 12 refuses the file with a schema mismatch and leaves it untouched. Keep a copy before the first open if you may need to roll back.
- **No rolling cluster upgrade.** The schema change and the decoder version both change the cluster's extractor hash, so old and new nodes cannot share a Raft log. Upgrade every node together, or snapshot, upgrade and restore (`serve --bootstrap --restore`).
- **Backups.** A backup or snapshot taken before the upgrade (schema 9, 10 or 11) restores into a schema-12 server and is upgraded on open, with correct encoding counts.
- **Anything else** (older than 9, newer than 12, or the retired v1 format) is refused without being written to.

## The v1 format is retired (2026-09-25)

The original per-node layout cost about 525 bytes per token (a fresh index of a 10 GB tree reached 420 GB). Opening a v1 file fails with a message naming its schema version and leaves it untouched. Re-index from source into a new file, or convert it with the last v1-capable release, git tag `v1-last`, using `memory-graph migrate <new.redb>`.

`--backend v2` is accepted as a no-op, `--backend v1` is an error; `--v2-chunk-bytes`/`--v2-cache-bytes` are now `--chunk-bytes`/`--cache-bytes` (old spellings still work).
