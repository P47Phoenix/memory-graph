# Architecture diagrams

Beginner-friendly pictures of how memory-graph is built and how it behaves. Names and steps come from the code in `crates/` and the ADRs in [docs/adr/](adr/); the [CLAUDE.md](../CLAUDE.md) architecture section is the short written reference. If a diagram and an ADR ever disagree on a decision, the ADR wins; if a diagram and the code disagree on what is built, the code wins and the diagram is a bug.

## Legend

- **Built** means `main` as of 2026-12-18 (refreshed for issue #404). Solid boxes and lines are built.
- **Dashed** boxes and lines are not built: decided but deferred (sharding, [ADR 0003](adr/0003-data-model.md) Q4) or optional.
- Sizes: **[M]** measured, **[E]** estimated (same tags as the ADRs).
- **History: the v1 format.** The original layout stored every token as its own JSON node row (about 525 B per token [M]; a fresh index of a 10 GB tree reached 420 GB). It was retired on 2026-09-25 ([ADR 0003](adr/0003-data-model.md) D5). `RedbStore`, the `Backend` enum, `--backend v1` and `migrate` are gone; the last release that reads or converts a v1 file is git tag `v1-last`. This tree refuses a v1 file (schema version 1 or 2) with `StoreError::LegacyFormat` and never writes to it. Earlier revisions of this page, with v1 diagrams, are in git history.

## Index

Data model first, because it is the heart of the design.

1. [Data model: dictionary, streams, postings](#1-data-model-dictionary-streams-postings)
2. [One source line, stored](#2-one-source-line-stored)
3. [Size per token](#3-size-per-token)
4. [System overview: crates and dependencies](#4-system-overview-crates-and-dependencies)
5. [Ingest of one file](#5-ingest-of-one-file)
6. [Directory index: fingerprint skip and chunked commits](#6-directory-index-fingerprint-skip-and-chunked-commits)
7. [Search with roll-up by grain](#7-search-with-roll-up-by-grain)
8. [describe and filter validation](#8-describe-and-filter-validation)
9. [Snapshots](#9-snapshots)
10. [Server and Raft cluster](#10-server-and-raft-cluster)
11. [A write through a follower](#11-a-write-through-a-follower)
12. [Security layers: TLS, authentication, authorization](#12-security-layers-tls-authentication-authorization)
13. [Sharding layout and search fan-out (key decided, build deferred)](#13-sharding-layout-and-search-fan-out-key-decided-build-deferred)
14. [Versioning and upgrade on open](#14-versioning-and-upgrade-on-open)
15. [Where to read more](#15-where-to-read-more)

---

## 1. Data model: dictionary, streams, postings

**Built ([ADR 0003](adr/0003-data-model.md), `V2Store` in `crates/graph-store/src/v2.rs`).** Containment is org > repo > file > symbol > token, but only orgs, repos and files are rows. Each file's symbols and tokens are one compact byte **stream** (with a checkpoint every 64 tokens, `codec::CHECKPOINT_EVERY`, for fast random access); a **dictionary** turns token text into small term ids; **postings** record, per term and file, how often the term occurs and at which token ordinals. A small **catalog** of counters is kept in step with every write so `describe` never decodes a stream.

**How to read it:** boxes are redb tables in one file (table names as in the code). Arrows are "points to" relationships. TOKEN and SYMBOL have no table of their own: they live in the stream.

```mermaid
flowchart TD
    NODES["nodes: org, repo and file rows (JSON Node: name, parent, path, language, fingerprint, encoding)"]
    NAMES["names: parent, kind, name to node id"]
    STREAM["stream: file id to encoded stream (symbols, then per token term id, class, span gap; checkpoints)"]
    DICT["dict: text to term id"]
    DREV["dict_rev_blocks: term id to text, packed blocks"]
    POST["post: (term id, file id) to count and ordinals, block-encoded"]
    CAT["catalog: per repo and language counters behind describe"]
    NAMES --> NODES
    NODES -->|file id| STREAM
    STREAM -->|term ids| DREV
    DICT --> POST
    POST -->|file id| STREAM
```

Other tables: `meta` (`schema_version`, counters such as `next_id`, `next_term`, `next_batch_id`, and the derived-table versions), `children`, `symbols_by_name` and `sym_fold` (exact and case-insensitive symbol lookup, [ADR 0010](adr/0010-symbol-lookup-and-positions.md)), `file_keys` (per-file sort key for search filters), `refs` and `content_files` (content refcounts; content sharing is not enabled, so `content_id` equals the file id), `open_batch` (the chunked-ingest marker, diagram 6), `indexed` (the indexed revision per repo, [ADR 0015](adr/0015-indexed-revision.md)) and `raft_sm` (the last applied Raft entry, created only by a server's marked writes, [ADR 0004](adr/0004-client-server-and-replication.md) D7). Derived tables (`sym_fold`, `refs`/`content_files`, `file_keys`) carry their own versions in `meta` and are rebuilt on open when stale. Token ids are synthetic and unstable across re-index.

---

## 2. One source line, stored

Take the single line `fn add(a: i32) {}` in file `src/lib.rs`. The extractor reports one symbol (`add`, function) and tokens with spans. The store, not the extractor, derives parents from span containment ([ADR 0002](adr/0002-parsing-and-crate-layout.md)).

**How to read it:** follow the boxes down. The left branch is the file's own rows; the right branch is the shared dictionary and postings.

```mermaid
flowchart TD
    SRC["Source line: fn add(a: i32) {}"]
    EX["Extractor returns one SymbolDecl (function add, span) and TokenDecls (text, class, span)"]
    PARENT["Parent rule: a symbol contains a token if sym.start <= tok.start < sym.end, else the file is the parent"]
    SRC --> EX --> PARENT
    B1["File row in nodes: path, language, fingerprint, parent = repo"]
    B2["Stream for the file: symbol add (kind, span, token ordinal range), then per token a varint of term id and class, and a span gap"]
    B3["Dictionary: each distinct token text stored once per store"]
    B4["Postings: term id and file id to count and ordinals"]
    B5["Catalog: file, symbol, token, kind and class counters for the repo and language"]
    PARENT --> B1 --> B2
    PARENT --> B3 --> B4
    PARENT --> B5
```

---

## 3. Size per token

**Measured.** `crates/graph-cli/tests/size_gate.rs` pins the database at no more than 13x its source and 90 B per token on the vendored corpus (measured 10.2x and about 70 B per token; about 40 B per token at 10 M tokens, where page and dictionary overhead amortise; see [guide/storage.md](guide/storage.md)). For comparison, the retired v1 layout cost about 525 B per token [M] (81x the source on the spike corpus). Scale measurements up to 20 B tokens are in the [scale curve spike](spikes/scale-curve.md).

---

## 4. System overview: crates and dependencies

**Built.** Arrows point from a crate to a crate it depends on (from the `Cargo.toml` files; simplified). Everything is pure Rust; `scripts/check-no-c-deps.py` enforces it in CI.

**How to read it:** follow arrows downward; `graph-core` depends on nothing in the workspace. The `graph-lang-*` box stands for every extractor crate (Rust via `syn`, the rest token-stream scanners); the CLI registers them through `graph_cli::shipped_extractors()` behind `lang-*` features.

```mermaid
flowchart TD
    CLI["graph-cli: the memory-graph binary (index, search, serve, mcp, cluster, auth, ...)"]
    SERVER["graph-server: serve, gRPC services, openraft node, forwarding, auth, TLS, backups, MCP over HTTP"]
    CLIENT["graph-client: RemoteStore (Store over gRPC), the one TLS connector"]
    MCP["graph-mcp: MCP protocol and read tools over any StoreRead"]
    AUTHZ["graph-authz: policy language (ADR 0013)"]
    PROTO["graph-proto: .proto wire contract, generated code, conversions"]
    STORE["graph-store: Store / StoreRead traits, V2Store on redb, conformance suite"]
    LANG["graph-lang-*: language extractors"]
    CORE["graph-core: schema, Extractor trait, fallback tokenizer, language detection"]
    REDB[("redb: embedded key-value file")]
    CLI --> SERVER
    CLI --> CLIENT
    CLI --> MCP
    CLI --> LANG
    SERVER --> CLIENT
    SERVER --> MCP
    SERVER --> AUTHZ
    SERVER --> PROTO
    CLIENT --> PROTO
    PROTO --> STORE
    MCP --> STORE
    CLI --> STORE
    CLI --> AUTHZ
    SERVER --> STORE
    STORE --> CORE
    LANG --> CORE
    STORE --> REDB
```

**The store traits.** `Store` (reads, writes, `snapshot()`) extends the read-only `StoreRead`, so a snapshot handle answers every read and nothing else. Both are object-safe: callers hold a `Box<dyn Store>` from `open_store(path, extractors)` (embedded, always a `V2Store`) or a `RemoteStore` (over gRPC) and never name the concrete type. `graph_store::conformance` runs the same black-box suite (`run_all`, `run_differential`, `run_crash_rerun_differential`) against both. Language detection lives in `graph-core/src/language.rs`: on directory runs the CLI passes `language: None` and the store detects it.

---

## 5. Ingest of one file

**Built.** `memory-graph index-file` sends one file to the store; the store detects the language when none is given, picks the extractor and writes the file's row, stream, postings and catalog counters in one write transaction.

```mermaid
sequenceDiagram
    participant CLI as CLI (index-file)
    participant Store as V2Store
    participant Reg as Extractor
    participant redb as redb file
    CLI->>Store: index_bytes(org, repo, path, bytes, language)
    Store->>Store: decode to UTF-8 (ADR 0007), detect language if None
    Store->>Store: compute fingerprint
    Store->>redb: begin write transaction
    Store->>redb: fingerprint unchanged? then refresh origin only
    Store->>Reg: extract(language, source)
    Reg-->>Store: symbols and tokens with spans
    Store->>Store: validate spans, parent rule by span containment
    Store->>redb: replace file row, stream, postings, catalog, derived tables
    Store->>redb: commit
    Store-->>CLI: ingest stats
```

The fingerprint is a SHA-256 of the source bytes, the language, `Extractor::version()` and the format version, so an unchanged file is a no-op on re-index except for refreshing `origin`.

---

## 6. Directory index: fingerprint skip and chunked commits

**Built.** `memory-graph index <dir>` walks the tree and streams files into `Store::index_batch` with language `None`. A large batch is committed in chunks (default every 64 MiB of source, `--chunk-bytes`); each file is replaced atomically inside one chunk. While a batch is open (every index_batch, chunked or not), the `open_batch` table names its org and repo, so `describe` can report the repo as in progress, and a crash leaves the marker behind until the next run finishes the repo. There is no repo-level atomic visibility: a reader between chunks sees some files new and some old.

```mermaid
sequenceDiagram
    participant CLI as CLI (index)
    participant Store as V2Store (index_batch)
    participant Reg as Extractor
    participant redb as redb file
    CLI->>Store: index_batch(org, repo, files, reindex)
    loop each chunk
        Store->>redb: begin write transaction, set open_batch marker
        loop each file in the chunk
            Store->>Store: detect language, compute fingerprint
            alt fingerprint equal (and not --reindex)
                Store->>redb: refresh origin only
            else different or new
                Store->>Reg: extract(language, source)
                Store->>redb: replace the file's rows and stream
            end
        end
        Store->>redb: commit the chunk
    end
    Store->>redb: final chunk clears the open_batch marker
    Store-->>CLI: one outcome per file
```

Non-UTF-8 files are decoded ([ADR 0007](adr/0007-source-encodings.md)); oversized files give a per-file error. A file whose symbols alone fail span validation is stored with its tokens and no symbols and reported as a warning; a file whose tokens fail is reported as failed and not stored. `index --prune` removes only files indexed from a directory run. The indexed revision of a repo (`--revision`, [ADR 0015](adr/0015-indexed-revision.md)) is recorded in the `indexed` table. See [guide/indexing.md](guide/indexing.md).

---

## 7. Search with roll-up by grain

**Built.** A search by exact text (or prefix/infix, [ADR 0011](adr/0011-infix-search.md)) reports hits at token, symbol, method, class, file, repo or org grain; a roll-up groups hits by ancestor and counts them.

**How to read it:** language and repo filters apply on the per-file key before any stream is decoded. File, repo and org grains need only posting counts; token and symbol grains decode the streams of candidate files. Order is deterministic: `(org, repo, file path, start_byte, ordinal)`.

```mermaid
sequenceDiagram
    participant CLI as CLI (search)
    participant Store as V2Store
    participant redb as redb file
    CLI->>Store: search(text, grain, filters, limit)
    Store->>redb: dictionary lookup, text to term id(s)
    Store->>redb: postings for the term(s), candidate files
    Store->>redb: filter candidates by file_keys (repo, language, path)
    alt grain is file, repo or org
        Store->>Store: sum posting counts by parent chain
    else grain is token, symbol, method or class, or a token-class filter
        Store->>redb: decode the candidate files' streams (from the nearest checkpoint)
    end
    Note over Store,redb: candidates iterate sorted by path, so limit stops early
    Store-->>CLI: hits or counts in the deterministic order
```

See [guide/querying.md](guide/querying.md) for the grains, filters and `--json`.

---

## 8. describe and filter validation

**Built.** Every CLI `search` or `symbols` first validates its filters: empty `--org`, `--repo`, `--language` and `--kind` values are rejected, then `describe` checks that org/repo match something indexed, the language is present and the kind is known. `describe` reads the `catalog` table (kept in the same write transaction as every ingest, prune and delete), so it costs O(repos), not O(tokens).

```mermaid
sequenceDiagram
    participant CLI as CLI (search or symbols)
    participant Store as V2Store
    participant redb as redb file
    CLI->>CLI: reject empty filter values
    CLI->>Store: describe(org, repo)
    Store->>redb: read catalog counters per repo and language
    Store->>redb: read open_batch and indexed rows
    Store-->>CLI: RepoInfo (languages, symbol kinds, encodings, open batch, indexed revision)
    CLI->>CLI: check org/repo, language and kind against RepoInfo
    CLI->>Store: run the real search
```

---

## 9. Snapshots

**Built (single store; [ADR 0003](adr/0003-data-model.md) story 10).** A snapshot is one redb read transaction on the store file: every read through the handle sees the same committed state while writers continue. A handle older than the maximum age (default 15 minutes, `DEFAULT_MAX_SNAPSHOT_AGE`) fails its next read with `SnapshotExpired`. Open read transactions keep the pages freed after they began in use, so they hold back page reuse and the `vacuum --compact` estimate ([guide/storage.md](guide/storage.md)).

```mermaid
sequenceDiagram
    participant Reader
    participant Store as V2Store
    participant redb as redb file
    Reader->>Store: snapshot()
    Store->>redb: begin read transaction
    Store-->>Reader: handle (StoreRead only)
    Reader->>Store: search / describe / paging through the handle
    Store->>redb: reads in the same transaction
    alt handle older than max age
        Store-->>Reader: SnapshotExpired
    end
```

Over gRPC a client opens a server-side snapshot handle per connection and pages through it (`RemoteStore`). The multi-shard snapshot protocol (manifest, `commit_epoch`, retry, `repair`) was designed in ADR 0003 D3 for sharding and is **not built**, because sharding is deferred (diagram 13).

Raft snapshots are a different thing (diagram 10): a server's point-in-time copy of, or reference to, the store used to catch up followers and for backups ([ADR 0004](adr/0004-client-server-and-replication.md) D7, [ADR 0006](adr/0006-snapshots-object-storage.md), [ADR 0014](adr/0014-reference-snapshots.md)).

---

## 10. Server and Raft cluster

**Built ([ADR 0004](adr/0004-client-server-and-replication.md)).** `memory-graph serve` owns the store and serves it over gRPC (services Store, Write, Admin, Raft in `crates/graph-proto/proto/`). Every server is an openraft node, also when it runs alone. Writes become Raft log entries (`LogCommand`) that each node applies to its store exactly once, keyed by the `raft_sm` marker. Every node serves reads; any node accepts writes and forwards them to the leader (diagram 11).

**How to read it:** one node in detail, two peers summarised. Clients are the CLI with `--server`, `RemoteStore` in a library, and MCP clients.

```mermaid
flowchart LR
    subgraph CLIENTS["Clients"]
        C1["memory-graph --server host:port (RemoteStore)"]
        C2["MCP client over HTTP: serve --mcp-listen (memory-graph mcp over stdio is a local process: embedded, or a RemoteStore like the line above)"]
    end
    subgraph NODE["serve node"]
        TLSL["TLS (optional, ADR 0016)"]
        AUTH["AuthLayer: tokens, roles, policies (ADR 0012, 0013)"]
        SVC["gRPC services: Store, Write, Admin, Raft"]
        RAFT["openraft node: log in raft.redb, snapshots dir"]
        SM["state machine: applies LogCommands with the raft_sm marker"]
        DB[("graph.redb: V2Store")]
        TLSL --> AUTH --> SVC
        SVC -->|reads| DB
        SVC -->|writes| RAFT --> SM --> DB
    end
    P2["peer node 2"]
    P3["peer node 3"]
    C1 --> TLSL
    C2 --> TLSL
    RAFT <-->|"AppendEntries, InstallSnapshot"| P2
    RAFT <-->|"AppendEntries, InstallSnapshot"| P3
```

Layouts: `serve --data-dir` holds `node.json`, `graph.redb`, `raft.redb`, `snapshots/` and `LOCK`; `serve --db <file>` keeps `<db>.raft.redb`, `<db>.snapshots/` and `<db>.LOCK` beside the file. A `--db` server takes reference snapshots by default (only a `.ref.meta` file at the store's applied marker, no copy; [ADR 0014](adr/0014-reference-snapshots.md)) and refuses membership changes; `--data-dir` nodes take copy snapshots, can join, be promoted, removed and transfer leadership, and can back up snapshots to `file://` or S3 storage ([ADR 0006](adr/0006-snapshots-object-storage.md)). Guides: [guide/server.md](guide/server.md), [guide/cluster.md](guide/cluster.md), [deploy/data-dir.md](deploy/data-dir.md).

---

## 11. A write through a follower

**Built (`crates/graph-server/src/forward.rs`).** A node that is not the leader forwards writes (an `Index` as a bounded stream), membership changes and the linearizable read barrier (`Admin.ReadIndex`) to the leader. The `mg-forwarded-by` header stops forwarding loops. A write is acknowledged once a majority has the entry on disk and the leader has applied it.

```mermaid
sequenceDiagram
    participant CLI as CLI (--server follower)
    participant F as follower
    participant L as leader
    participant P as other voter
    CLI->>F: Write.Index (stream of files)
    F->>L: forward, with mg-forwarded-by
    L->>L: append LogCommand to raft.redb
    L->>P: AppendEntries
    P-->>L: stored on disk
    L->>L: majority reached, commit, apply to graph.redb
    L-->>F: result
    F-->>CLI: ingest stats
    L->>F: AppendEntries (commit index)
    F->>F: apply the entry to its own graph.redb
```

If the leader changes during a long write, the client retries through the new leader; an entry is never applied twice because of the `raft_sm` marker.

---

## 12. Security layers: TLS, authentication, authorization

**Built.** Each layer is opt-in and documented in its ADR and in [guide/server.md](guide/server.md).

```mermaid
flowchart TD
    REQ["incoming gRPC or MCP HTTP request"]
    TLS["TLS 1.3 handshake, optional client certificate (ADR 0016; rustls, pure Rust)"]
    TOK["bearer token checked against the token file, SHA-256, constant time (ADR 0012)"]
    ROLE["role table: read, write, admin; cluster secret for peer calls (ADR 0012)"]
    POL["per-org and per-repo policies, --auth-policies (ADR 0013, graph-authz)"]
    SVC["service handler"]
    REQ --> TLS --> TOK --> ROLE --> POL --> SVC
```

Exit codes on the client side: 8 unauthenticated, 9 permission denied, 10 TLS. With `--auth-tokens` but no TLS, listening or advertising beyond loopback needs `--insecure-transport` (tokens would cross the network in clear text); a TLS listener counts as secure. A TLS node dials its peers with TLS, and a join across TLS modes is refused.

---

## 13. Sharding layout and search fan-out (key decided, build deferred)

**Specified; key decided, build deferred (ADR 0003, Q4 decided 2026-09-20; stories 13-17).** The partition key and id layout are fixed now; stories 14-17 are built only after the measured 100 M run (story 6) and the story 13 spike show the single-file ceiling. *(2026-12-17: superseded, sharding stays unbuilt until about 1 B tokens per store; see the [ADR 0003](adr/0003-data-model.md) Q4 amendment, #108.)* A shard is one redb file holding whole repos (partition key `(org, repo)`: an org may span shards, a repo never does). Each shard has its own dictionary, streams, postings and rows. A search asks every shard in parallel and merges the answers.

**How to read it:** nothing here is built, so every box is dashed: the top arrows are routing from the manifest, the lower arrows are the search fan-out and merge. The k-way merge uses the same deterministic key as a single store, so results are identical.

```mermaid
flowchart TD
    MAN["manifest (small file, atomically replaced): shards {shard_id, path, state, repos, commit_epoch, format versions} and routing (org, repo) to shard_id"]
    subgraph SH1["Shard 1 (one redb file)"]
        D1["Dictionary 1"]
        R1["Repos A, B: rows, streams, postings"]
    end
    subgraph SH2["Shard 2 (one redb file)"]
        D2["Dictionary 2"]
        R2["Repos C, D: rows, streams, postings"]
    end
    SHN["Shard N (up to 1,024 shards, 10 bits in the id)"]
    MAN -.-> SH1
    MAN -.-> SH2
    MAN -.-> SHN
    Q["Search: text"]
    Q -.-> T1["Resolve text to a term id in each shard (per-shard dictionaries)"]
    T1 -.-> SH1
    T1 -.-> SH2
    SH1 -.-> MERGE["k-way merge by (org, repo, path, start_byte, ordinal), roll-up counts summed by group key"]
    SH2 -.-> MERGE
    MERGE -.-> LIM["limit applied after the merge, each shard yields at most limit rows"]
    style MAN stroke-dasharray: 5 5
    style SH1 stroke-dasharray: 5 5
    style SH2 stroke-dasharray: 5 5
    style SHN stroke-dasharray: 5 5
    style MERGE stroke-dasharray: 5 5
```

Ids (ADR): entities `tag(1) | shard(10) | local(53)`; tokens `1 | shard(10) | file_local(28) | ordinal(25)`, emitted as JSON strings. Fan-out routes strictly by the manifest routing table, never by presence. Split threshold example: 200 M tokens or 20 GB (*2026-12-17: superseded by the measured ~1 B tokens per store, ADR 0003 Q4 amendment, #108*; Q4 decided: key `(org, repo)`, one file per shard; the threshold stays tunable). An unavailable shard fails the query unless a partial result is explicitly requested. The deferred sharding stories (13 spike, 14 manifest/snapshots/repair, 15 partitioned store, 16 rebalance, 17 soak) are in the ADR 0003 story table.

---

## 14. Versioning and upgrade on open

**Built (ADR 0003 D2 and D5; `crates/graph-store/src/v2.rs`, `api.rs`).** `schema_version` in `meta` names the on-disk layout and is checked at open; `SCHEMA_VERSION` (`V2_SCHEMA_VERSION`) is **12** today. Versions 9, 10 and 11 (`UPGRADABLE_SCHEMA_VERSIONS`) are upgraded in place on the first open by a schema-12 binary, in one small commit with no re-index (9 and 10 are restamped; 11 also has its catalog encoding counts recounted); there is no downgrade. Derived tables have their own versions in `meta` and rebuild themselves when stale. `detect_format` reads the version without a full open.

```mermaid
sequenceDiagram
    participant U as User or server
    participant Bin as memory-graph (schema 12)
    participant F as database file
    U->>Bin: open
    Bin->>F: read meta schema_version
    alt 12
        Bin->>Bin: open, rebuild any stale derived table
    else 9, 10 or 11
        Bin->>F: upgrade in place in one commit (restamp, recount for 11)
    else 1 or 2 (retired v1)
        Bin-->>U: LegacyFormat (re-index, or use the v1-last release), file untouched
    else anything else
        Bin-->>U: SchemaMismatch, file untouched
    end
```

In a cluster the schema version is part of the extractors hash every Raft RPC, join and snapshot install checks, so all nodes upgrade together. Upgrade notes: [guide/storage.md](guide/storage.md). `memory-graph export` writes NDJSON; the v1 to v2 `migrate` exists only in `v1-last`.

---

## 15. Where to read more

| Topic | Guide | Decision |
|---|---|---|
| Data model, snapshots, versioning | [guide/storage.md](guide/storage.md) | [ADR 0003](adr/0003-data-model.md), [ADR 0001](adr/0001-storage.md) (engine) |
| Extractors and crate layout | [guide/languages.md](guide/languages.md), [adding a language](adding-a-language.md) | [ADR 0002](adr/0002-parsing-and-crate-layout.md) |
| Server, gRPC, RemoteStore, Raft | [guide/server.md](guide/server.md), [guide/cluster.md](guide/cluster.md) | [ADR 0004](adr/0004-client-server-and-replication.md) |
| MCP | [mcp.md](mcp.md) | [ADR 0005](adr/0005-mcp.md) |
| Backups to object storage | [deploy/data-dir.md](deploy/data-dir.md) | [ADR 0006](adr/0006-snapshots-object-storage.md) |
| Source encodings | [guide/indexing.md](guide/indexing.md) | [ADR 0007](adr/0007-source-encodings.md) |
| Read cache | [guide/storage.md](guide/storage.md) | [ADR 0008](adr/0008-read-cache.md) |
| OpenTelemetry, metrics | [guide/observability.md](guide/observability.md) | [ADR 0009](adr/0009-opentelemetry.md) |
| Symbol lookup, infix search | [guide/querying.md](guide/querying.md) | [ADR 0010](adr/0010-symbol-lookup-and-positions.md), [ADR 0011](adr/0011-infix-search.md) |
| Authentication, authorization | [guide/server.md](guide/server.md) | [ADR 0012](adr/0012-authentication.md), [ADR 0013](adr/0013-policy-authorization.md) |
| Reference snapshots | [guide/cluster.md](guide/cluster.md) | [ADR 0014](adr/0014-reference-snapshots.md) |
| Indexed revision | [guide/indexing.md](guide/indexing.md) | [ADR 0015](adr/0015-indexed-revision.md) |
| TLS | [guide/server.md](guide/server.md) | [ADR 0016](adr/0016-tls-on-the-wire.md) |
