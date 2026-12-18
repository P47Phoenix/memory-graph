# Documentation index

Start here. Each document opens with a TL;DR, then details, then links to raw data.

## Suggested reading order for a newcomer
1. The [README](../README.md) quick start, then the [guides](#guides) for the parts you use.
2. [Glossary](glossary.md): plain meanings of every technical word. Skim it, and come back when a word is unclear.
3. The "In plain words" box at the top of [ADR 0001](adr/0001-storage.md) and [ADR 0002](adr/0002-parsing-and-crate-layout.md). [ADR 0003](adr/0003-data-model.md) and [ADR 0004](adr/0004-client-server-and-replication.md) also open with an "In plain words" section (no special vocabulary, then a table of the decisions made and the questions still open).
4. The [epic](epic-code-memory-graph.md), to see the goal and the planned stories.
5. The technical sections of the ADRs, then the [spikes](#spikes-evidence) for evidence.
6. [Learnings](learnings.md) as a quick list of key facts and pitfalls.

## Guides
How to use and run memory-graph (the [README](../README.md) has the quick start):
- [guide/indexing.md](guide/indexing.md): incremental indexing, pruning, paths, per-file failures, sizing (threads, memory, disk), progress and traces.
- [guide/querying.md](guide/querying.md): search grains, `--kind`, symbol patterns, paging, JSON output, MCP.
- [guide/server.md](guide/server.md): `memory-graph serve`, choosing `--db` or `--server`, the LOCK file, exit codes, retries and write deadlines.
- [guide/cluster.md](guide/cluster.md): a Raft cluster: bootstrap, tuning, TOML config, backups (with an S3 walkthrough), join/promote/remove, read modes.
- [guide/observability.md](guide/observability.md): logs, metrics (the stable metric names) and health probes.
- [guide/docker.md](guide/docker.md): the container image.
- [guide/languages.md](guide/languages.md): supported languages, extensions and tokenizer dialects.
- [guide/storage.md](guide/storage.md): the on-disk format, size, reclaiming space, the retired v1 format.
- [guide/development.md](guide/development.md): building, tests, CI gates, the test corpus, using it as a library.
- [mcp.md](mcp.md): connecting AI assistants over MCP.

## Glossary
- [glossary.md](glossary.md): every technical term in plain words, in alphabetical order.

## Product
- [Epic: Language-agnostic code memory graph](epic-code-memory-graph.md): the goal, how we measure success, and the list of planned stories (1-19, plus 20-25 for the client/server and cluster work added by ADR 0004, accepted 2026-09-28).

## Architecture decision records
| ADR | Status | One line |
|---|---|---|
| [0001 Storage engine](adr/0001-storage.md) | Accepted (provisional); JSON-node-per-token part superseded by 0003 | Where the data lives: the redb database with our own graph on top, each node knowing its `parent`. |
| [0002 Parsing and crate layout](adr/0002-parsing-and-crate-layout.md) | Accepted | How the code is split into three crates, how language readers report spans, the fallback tokenizer for any language, and the pure-Rust check in CI. |
| [0003 Data model](adr/0003-data-model.md) | **Accepted** (by the owner, 2026-10-09; amended 2026-12-17, #108) | The storage format as built (`V2Store`, the only format since v1 was retired on 2026-09-25): a dictionary, one stream per file, and count postings instead of one record per token; also covers snapshots, versioning and the deferred sharding design (unbuilt until about 1 B tokens per store). Opens with an "In plain words" section. |
| [0004 Client/server and replication](adr/0004-client-server-and-replication.md) | **Accepted** (by the user, 2026-09-28) | Runs memory-graph as a real database: `memory-graph serve` reached over gRPC from any machine, hostable as a Raft cluster where every node serves reads, any node accepts writes, and a write is acknowledged only once a majority has it on disk. Supersedes the Unix-socket transport of ADR 0003 Q5. Opens with an "In plain words" section. |
| [0005 MCP access](adr/0005-mcp.md) | **Accepted** (by the user, 2026-09-29) | Read-only MCP tools over stdio (`memory-graph mcp`) and an opt-in loopback streamable HTTP endpoint (`serve --mcp-listen`), so AI assistants can query the graph. |
| [0006 Snapshots to object storage](adr/0006-snapshots-object-storage.md) | **Accepted** (by the user, 2026-09-29) | The leader copies each Raft snapshot to `file://` or S3-compatible storage (`--backup-url`), and `--restore` seeds a new cluster from one. |
| [0007 Source encodings](adr/0007-source-encodings.md) | **Accepted** (by the owner, 2026-09-30) | Index files in any encoding (UTF-16, Windows-1252, the ANSI code page, Shift_JIS, GBK, Big5, ...): each file is decoded to UTF-8, spans point into the decoded text, the encoding is recorded, and `--encoding` overrides detection. |
| [0008 Read cache](adr/0008-read-cache.md) | **Accepted** (by the owner, 2026-10-05) | Size redb's page cache from available memory; later phases gated on measurement. |
| [0009 OpenTelemetry](adr/0009-opentelemetry.md) | **Accepted** (by the owner, 2026-10-09) | Optional OTLP traces, metrics and logs from `serve`. |
| [0010 Symbol lookup and positions](adr/0010-symbol-lookup-and-positions.md) | **Accepted** (by the owner, 2026-10-09) | Case-insensitive symbol lookup (`sym_fold`) and position queries. |
| [0011 Infix search](adr/0011-infix-search.md) | **Accepted** (by the owner, 2026-10-10) | Substring search over the dictionary. |
| [0012 Authentication](adr/0012-authentication.md) | **Accepted** (by the owner, 2026-10-10) | Bearer tokens, roles and a cluster secret for `serve`. |
| [0013 Policy authorization](adr/0013-policy-authorization.md) | **Accepted** (by the owner, 2026-11-20) | Per-org and per-repo policies (a strict Cedar subset) on top of the tokens. |
| [0014 Reference snapshots](adr/0014-reference-snapshots.md) | **Accepted** (by the owner, 2026-12-02) | A single-node `--db` server's Raft snapshot is a reference to its live store, with copies made on demand. |
| [0015 Indexed revision](adr/0015-indexed-revision.md) | **Accepted** (by the owner, 2026-12-03) | Record which revision each repo was indexed at. |
| [0016 TLS on the wire](adr/0016-tls-on-the-wire.md) | **Accepted** (by the owner, 2026-12-07) | Native TLS 1.3 for clients, peers and MCP HTTP (rustls, pure Rust). |

## Spikes (evidence)
| Spike | TL;DR | Raw data |
|---|---|---|
| [Parsing](spikes/parser.md) | Experiment on reading code: `syn` finds Rust symbols, the fallback tokenizer finds tokens. | none |
| [Storage](spikes/storage.md) | Experiment on the database: redb works, at about 690 bytes per token. | none |
| [Data model](spikes/data-model.md) | Experiment on size: the cost per token is the record around it, not the text; a stream model measured about 25x smaller. | [spikes/data-model/](../spikes/data-model/README.md) (code, README, logs) |
| [Q4/Q5 decision paper](spikes/q4-q5-decision-paper.md) | Decision record (not an ADR), decided by the user 2026-09-20: a daemon for cross-process access, shard by (org, repo) with the build deferred; keeps the options and evidence. | none |
| [v2 store checkpoint](spikes/v2-checkpoint.md) | ADR story 4 go/no-go input at 9.9 M tokens (not a decision): v2 is 24x smaller and 5.1x faster to ingest, no query worse than 1.51x v1; on real `syn` alone selective token search is 2.7x v1 and size is 39.95 B/token. Includes the fixed `search_symbols` regression (#22). | [spikes/data-model/logs/](../spikes/data-model/README.md) (`v2_checkpoint_*`), harness `crates/graph-store/examples/v2bench.rs` |
| [Daemon and locking](spikes/daemon-and-locking.md) | Experiment on cross-process access: a socket daemon adds under 1 ms per query even at 9.9 M tokens (5 ms trigger not tripped); today's lock is held for a whole index run (20 s per 2.5 M tokens) and retries starve under load. | [spikes/daemon/](../spikes/daemon/README.md) (code, README, logs) |
| [RPC overhead](spikes/rpc-overhead.md) | Measurement for epic story 20 (not a decision): the gRPC server adds 0.06 ms per empty call and 0.13-0.16 ms per query at p50 over the embedded store on the corpus (5 ms trigger not tripped); found and fixed a needless paging round trip for small unlimited searches. | harness `crates/graph-client/examples/rpc_bench.rs` |
| [Raft replication](spikes/raft-replication.md) | Measurement for epic story 21 (not a decision). Replicated ingest runs at 94% of embedded on one and on three loopback nodes (the 50% trigger is not tripped). A log entry is its payload plus 25 B. fsync-bound throughput is 664 / 392 small entries/s (1 / 3 nodes). The corpus snapshot builds in 0.15 s and installs in 0.17 s. Measuring found that `raft.redb` never shrank after a purge, fixed by compacting the log after a purge. Stage F (story 25) adds the run at 10 M tokens: 71-81% of embedded ingest, snapshot install in 1.2 s, RPC overhead p50 under 1.6 ms, no trigger tripped on an idle machine (one loaded run at 43%, #123). It also adds a 62-minute soak with 12 restarts: no acknowledged write lost, `raft.redb` under 4 MB. | ignored tests `measure_replication` and `measure_replication_at_scale` in `crates/graph-cli/tests/cluster_e2e.rs`; `scripts/cluster_soak.py` |
| [Idle CPU](spikes/idle-cpu.md) | Measurement for issue #205 (not a decision): an idle `serve --db` in Docker woke 39.6 times/s, which on Docker Desktop for macOS is host CPU billed to the VM. The cause was Raft's timers (a 75 ms tick fanned out to the readiness and snapshot-policy loops, even on a sole voter), not the store. After the fix it woke 3.0 times/s (`--data-dir`, one node: 5.7), all of it openraft's tick timer. Since issue #226 (an openraft whose disabled tick parks) it is 0.0/s, and 0.1-0.2/s in the image (its health check). A Linux test and a Docker workflow step guard it. | `scripts/idle-cpu.sh`; the `idle` tests in `crates/graph-cli/tests/serve_e2e.rs` |

## Deployment
- [deploy/compose.md](deploy/compose.md): a three-node cluster with Docker Compose (`deploy/compose/cluster.yml`), and the CI check that runs it end to end.
- [deploy/kubernetes.md](deploy/kubernetes.md): a StatefulSet with a headless Service, node ids from the pod ordinal, gRPC readiness, a PodDisruptionBudget and the scale-down procedure (manifests in `deploy/kubernetes/`).
- [deploy/data-dir.md](deploy/data-dir.md): what a node's data directory holds, backup with `cluster snapshot --out` and restore with `serve --bootstrap --restore`.
- Logs, metrics and health probes: [guide/observability.md](guide/observability.md).

## Learnings
- [learnings.md](learnings.md): a short list of lasting facts, measured numbers, rules and review mistakes to avoid, each linking to the details.

The `spikes/` directory at the repository root holds spike code that is deliberately **not** built by the cargo workspace.
