# memory-graph

An embedded graph database for source code. It indexes one or more repositories into a single file and answers questions such as "where is the token `Node` used?" or "which methods start with `parse`?" with exact byte, line and column spans.

- **Language-agnostic.** Every file of every language is tokenized with exact spans. Languages with an extractor ([22 of them](#languages)) additionally get symbols: functions, types, methods and so on.
- **One file, optionally served.** The database is a single [redb](https://github.com/cberner/redb) file, about 10x the size of the indexed source. Opened in-process by default; `memory-graph serve` shares it with other processes, machines and containers over gRPC, and can run as a replicated Raft cluster.
- **Pure Rust.** No C dependencies (enforced in CI), so it builds anywhere Rust does and ships as a 7 MB static container image.
- **Incremental.** Unchanged files are skipped on re-index; deleted files can be pruned.

The graph is `Org → Repo → File → Symbol → Token`.

## Install

**From source** (current stable Rust; there is no pinned minimum version):

```sh
cargo build --release
# the binary is target/release/memory-graph; put it on your PATH or call it by path
```

**Docker** (no toolchain needed; see the [Docker guide](docs/guide/docker.md)):

```sh
docker pull ghcr.io/p47phoenix/memory-graph:main
docker run --rm ghcr.io/p47phoenix/memory-graph:main --help
```

## Quick start

Index a directory as a repo, then query it. Every command takes `--db <file>` (default `./graph.redb`); the file is created on the first `index`. `--org` and `--repo` are names you choose; they become the top two levels of the graph, and one database can hold many repos.

```sh
memory-graph --db ./g index --org acme --repo api ./api        # whole directory; honors .gitignore, skips binaries
memory-graph --db ./g describe                                  # what got indexed: languages and symbol kinds per repo
memory-graph --db ./g search Node --language rust               # every token `Node` in Rust files (prints nothing if absent)
memory-graph --db ./g symbols 'Node*' --kind struct --json      # struct definitions whose name starts with `Node`
```

What that looks like on this repository's own `crates/graph-core/src`:

```text
$ memory-graph --db ./g index --org demo --repo graph-core crates/graph-core/src
indexed demo/graph-core: files=6 unchanged=0 symbols=589 tokens=27510 skipped=0 failed=0 pruned=0 elapsed=134ms
  rust: 6

$ memory-graph --db ./g search Node --language rust --limit 2
demo/graph-core/schema.rs:140:12	rust	Node	hits=1
demo/graph-core/schema.rs:202:17	rust	tests::node_round_trip::n	hits=1

$ memory-graph --db ./g describe
demo/graph-core: 6 files
  rust: 6 files, 589 symbols, 27510 tokens
    constant/const: 18
    function/fn: 129
    method/fn: 50
    ...
```

Run the same `index` again and every file is reported as `unchanged`: nothing is rewritten.

## Commands

| Command | What it does |
|---|---|
| `index --org O --repo R <DIR>` | Index a directory as one repo. Honors `.gitignore`, skips binary files and, with `--max-file-size`, large ones. `--revision REV` records the revision for the repo when the run completes ([skipping unchanged repos](docs/guide/indexing.md#skipping-unchanged-repos-indexed-revision)). |
| `index-file --org O --repo R <PATH>` | Index a single file (`--language` overrides detection). Re-indexing replaces it. |
| `search <TEXT>` | Find whole tokens by exact text (case-sensitive; no wildcards or partial words). Filters: `--language`, `--org`, `--repo`, `--kind` (token class), `--grain` (token, symbol, method, class, file, repo, org), `--symbol-kind`. |
| `symbols <PATTERN>` | Find symbol definitions by name: exact, `prefix*`, `'*needle*'` (inside a name), `'*needle'` (end of a name), or `*` for everything: `symbols '*get*'` finds `Gadget`, a bare `symbols Get` does not ([what matches](docs/guide/querying.md#what-matches-whole-tokens-prefixes-infix), [patterns](docs/guide/querying.md#symbol-patterns)). ASCII letters match in either case (`widget` finds `Widget`); `--exact-case` matches case exactly ([case](docs/guide/querying.md#case)). Filters: `--kind` (symbol kind), `--language`, `--org`, `--repo`, `--file`. Each hit points at the line and column of its name, not at an attribute above it ([declaration position](docs/guide/querying.md#declaration-position)); `--json` also keeps the full span. An exact name also prints, after the symbol rows, identifier-token rows (kind column `token`) with that exact text from languages without symbols: uses, not declarations, with a note on stderr; `--no-token-fallback` restores the symbol-only output ([token fallback](docs/guide/querying.md#identifier-token-fallback)). |
| `describe` | Per repo: files, languages, symbols, tokens and the symbol kinds present (`--org`/`--repo` to narrow), and the `indexed_revision` / `indexed_extractors_hash` of the last completed `index` run. |
| `sysinfo` | What `index` sizes itself from on this machine: CPUs, memory and its source, the starting budget, free disk on the database's volume. |
| `vacuum [--compact]` | Drop dictionary terms no file uses; `--compact` rebuilds the file to give the space back when that is estimated to reclaim at least `--compact-min-reclaim` percent (default 15; `--force-compact` always rebuilds). See [storage](docs/guide/storage.md#reclaiming-space-vacuum---compact). |
| `delete --org O [--repo R] (--dry-run \| --yes) [--compact]` | Remove a repo, or a whole org with every repo in it, so `describe` and every query stop showing it. `--dry-run` prints what would go; without it `--yes` is required. `--compact` reclaims the space afterwards. A missing org or repo is a no-op (exit 0). On `--db` and `--server` ([details](docs/guide/storage.md#deleting-an-org-or-a-repo)). |
| `export [--out FILE]` | Dump every node (org, repo, file, symbol, token, with spans) as newline-delimited JSON. An escape hatch; there is no importer yet. |
| `mcp` | Serve the queries as read-only MCP tools over stdio for AI assistants, plus opt-in `index_path`/`prune` write tools with `--allow-writes` ([docs/mcp.md](docs/mcp.md)). |
| `serve --db FILE` / `serve --data-dir DIR [--bootstrap \| --join PEER [--auto-promote \| --standby]]` `[--listen HOST:PORT]` | Serve a database file, or a cluster node's data directory, over gRPC for `--server` clients ([server](docs/guide/server.md), [cluster](docs/guide/cluster.md)). `--db` is for a local, single-machine store (reference snapshots, smallest disk, back it up yourself); `--data-dir` is the real server (copy snapshots, can grow to a cluster): see [which should I run?](docs/guide/server.md#which-should-i-run). |
| `health [--ready]` | With `--server`: exit 0 when the server is serving (`--ready`: and has a leader), 1 when not. |
| `cluster status` / `cluster leader` / `cluster snapshot [--out FILE]` | With `--server`: the node's role, term, leader, log indexes, members and replication lag; `leader` exits 3 when there is none; `snapshot` builds a Raft snapshot and can download it. |
| `cluster members` / `add-learner ID ADDR` / `promote ID` / `remove ID [--force]` / `transfer-leader ID` | With `--server` (any node; forwarded to the leader): list, grow and shrink the membership, with guards ([membership](docs/guide/cluster.md#more-nodes-join-promote-remove)). |

`search`, `symbols` and `describe` take `--json` (an object on stdout); `search` and `symbols` also take `--limit`/`--offset` for paging, with results ordered by org, repo, file, position.

Global options: `--db <file>` (default `./graph.redb`), `--server <host:port>[,<host:port>...]` and `--read local|linearizable` ([server guide](docs/guide/server.md)), `--chunk-bytes` (commit a transaction every this many source bytes, default 64 MiB) and `--cache-bytes` (redb's page cache; default a quarter of available memory, clamped to 64 MiB..4 GiB). Run `memory-graph <command> --help` for the full list.

## Source encodings

Files in UTF-16, Windows code pages, Shift_JIS, GBK, Big5 and other encodings are detected and decoded to UTF-8, so one search matches across them; override detection with `--encoding` or a `.memory-graph.toml`: [docs/guide/indexing.md](docs/guide/indexing.md#source-encodings).

## Languages

Languages are detected per file from the extension, the filename or a `#!` line, so a polyglot repo needs no flags. Every file gets exact-span tokens; these also get symbols:

Rust (`syn`), C#, JavaScript, TypeScript, Python, Java, Kotlin, Swift, Dart, Ruby, Lua, Perl, PHP, Groovy and Gradle build scripts, PowerShell, Visual Basic, Objective-C, Zig and ZON, Nim, Julia, Erlang, Clojure and EDN, OCaml, HTML, ASP.NET markup, Razor, SQL, shell, R, F#, Haskell, Elixir, GDScript, C, C++, Go, Scala, COBOL, RPG IV, assembly, Terraform / HCL, CSS and SCSS, the documentation formats Markdown, reStructuredText and AsciiDoc (sections from their headings), and the config and data formats YAML, JSON (with comments), JSON5, TOML and INI (keys, tables and sections), XML (elements with an `id` / `name` / `Include`, with MSBuild targets, properties and items and Maven dependencies), Dockerfile (stages, `ARG` / `ENV` / `LABEL`) and Makefile (rules, variables, `define`s, `include`s), and the schema and API formats Protobuf (messages, enums, services and rpcs, fields) and GraphQL (types, fields, directives, named operations and fragments).

Extensions and what each extractor finds: [docs/guide/languages.md](docs/guide/languages.md). To add one: [docs/adding-a-language.md](docs/adding-a-language.md).

Library users: `graph_store::IndexOptions` is no longer `Copy` (it now holds the ADR 0015 `indexed` run); clone it instead. See [Using it as a library](docs/guide/development.md#using-it-as-a-library).

## Server mode

One served database for many processes, machines and containers, exit codes, retries, TLS (`serve --tls-cert/--tls-key`, `--server https://...`, exit code 10): [docs/guide/server.md](docs/guide/server.md).

## Cluster

3-node Raft clusters, membership, backups: [docs/guide/cluster.md](docs/guide/cluster.md).

## Observability

Logs, Prometheus metrics, health and readiness probes: [docs/guide/observability.md](docs/guide/observability.md).

## Where to go next

| Guide | What it covers |
|---|---|
| [Indexing](docs/guide/indexing.md) | Incremental rules, `--prune`/`--force`, paths, per-file failures, source encodings, sizing (threads, memory, disk), progress and traces |
| [Querying](docs/guide/querying.md) | Grains, `--kind`, symbol patterns, paging, `--json`, MCP |
| [Server mode](docs/guide/server.md) | `serve --db`, choosing the target, LOCK, exit codes, retries and write deadlines; [which should I run?](docs/guide/server.md#which-should-i-run) (a local `--db` server vs a real `--data-dir` server) |
| [Cluster](docs/guide/cluster.md) | Bootstrap, tuning, TOML config, backups (S3 walkthrough), join/promote/remove, read modes |
| [Observability](docs/guide/observability.md) | Logs, metrics, health and readiness |
| [Docker](docs/guide/docker.md) | The container image: first run, Windows, mounts, Compose, serving, troubleshooting, tags |
| [Languages](docs/guide/languages.md) | Extensions, extractors, tokenizer dialects |
| [Storage](docs/guide/storage.md) | Format, size, reclaiming space, schema upgrades, the retired v1 format |
| [Development](docs/guide/development.md) | Building, tests, CI gates, test corpus, using it as a library |
| [Deployment](docs/deploy/data-dir.md) | Data directory, backup and restore; also [Compose](docs/deploy/compose.md) and [Kubernetes](docs/deploy/kubernetes.md) |
| [Documentation index](docs/README.md) | Glossary, epic, ADRs, spikes, learnings |

Contributors: [CLAUDE.md](CLAUDE.md) has the architecture summary and invariants.

## License

[Apache-2.0](LICENSE).
