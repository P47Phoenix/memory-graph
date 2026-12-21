# Server mode

A database file is opened by one process at a time. To share one between processes, machines or containers, serve it and point the other commands at the server:

```sh
memory-graph serve --db ./g --listen 127.0.0.1:7000     # prints: memory-graph serve: listening on 127.0.0.1:7000 (db ./g, node 1, 16 worker threads)
memory-graph --server 127.0.0.1:7000 index --org acme --repo api ./api
memory-graph --server 127.0.0.1:7000 search foo --language rust
export MEMORY_GRAPH_SERVER=127.0.0.1:7000                 # every command in this shell now uses the server
memory-graph describe
memory-graph health && echo up                            # exit 0 when serving, 1 when not
```

For a replicated cluster (`serve --data-dir`), see the [cluster guide](cluster.md). For logs, metrics and health probes, see [observability](observability.md).

## Which should I run?

Two setups serve a store. Pick by what the store is for, not by size.

| | Local / single machine: `serve --db` | Real server: `serve --data-dir` |
|---|---|---|
| Use it for | A personal or development store; one process on one machine; no cluster planned | Production or a shared team store; anything that may grow to a cluster (`--join`, `cluster promote`) |
| Snapshots | Reference snapshots (the default, unless `--backup-url` backs up every build): metadata pointing at the live store ([ADR 0014](../adr/0014-reference-snapshots.md)) | Full copies, always (a follower may be sent one) |
| Disk | The store plus a tiny log | About twice the store (store plus snapshot copy) plus the log; plan with [data-dir.md](../deploy/data-dir.md) |
| Members | Always one; membership changes are refused | One to many |
| Trade-off | No independent local copy, and the log is purged up to the snapshot: back up regularly (the server warns about this at start-up, see [Risks](#snapshots-of-a---db-server)) | Uses more disk, and the disk guard is on by default |
| Backups | `cluster snapshot --out FILE` (a copy made on demand), or `--backup-url` (which switches a `--db` server to copy snapshots and backs up every build), or `--backup-url --backup-on none` with `cluster snapshot --upload` (references kept) | `--backup-url` (the leader uploads every snapshot), or `cluster snapshot --out` |

```sh
# Local / single machine: one store file, reference snapshots, smallest disk.
memory-graph serve --db ./graph.redb --listen 127.0.0.1:7000
memory-graph --server 127.0.0.1:7000 cluster snapshot --out backup-$(date +%F).redb   # back it up regularly

# Real server: a data directory, copy snapshots, ready to grow to a cluster.
memory-graph serve --data-dir ./node1 --bootstrap --node-id 1 --listen 0.0.0.0:7000 \
  --backup-url file:///srv/mg-backups
```

Moving from one to the other: take `cluster snapshot --out FILE` from the `--db` server and start the real server from it with `serve --data-dir <empty dir> --bootstrap --node-id 1 --restore FILE` ([cluster guide](cluster.md#backups)).

## Same commands, same answers

Every command takes `--server` in place of `--db` and prints byte for byte what it prints on the file (tested on the vendored corpus). `index --server` reads and sends the files; the server parses and commits them (the progress view shows `send` and `replicate: acked by leader N (idx K)` stages, and `--stats` an `rpc` row). Reads run while an index writes.

Also over `--server`: `sysinfo` prints the server machine's report under `server <addr> node N (leader: M)`; `vacuum --compact [--compact-min-reclaim P] [--force-compact]` compacts the server's file when the server estimates it is worth it ([storage](storage.md#reclaiming-space-vacuum---compact)); `delete --org O [--repo R] --yes [--compact]` removes an org or repo through the leader ([storage](storage.md#deleting-an-org-or-a-repo)); `health [--ready]` and `cluster status [--json]` / `cluster leader` report on the node.

## A file that fails on the server

`index --server` fails a file exactly as `index --db` does, and prints the same `failed: <path>: <reason>` line, counts and `--json`. That includes an extractor that panics on a file (an extractor bug): the server parses each file in its Raft apply, catches the panic around that one extractor call, and stores the other files of the batch; the write succeeds with that file failed, and `index` exits non-zero at the end as on a file. Every node of a cluster applies the same entry to the same outcome, because a panic, like an extractor's output, depends only on the file's bytes and the extractor version. The panic's message is only reported (to the client, and as an `extractor panicked; the file failed and the entry applied` warning with the path, org, repo and log index in each node's log); it is never stored, and nothing of a failed file is (an older stored copy of it is left as it was). Every extraction in the apply runs on a thread with the same 16 MiB stack, whatever the batch size or CPU count. Some things cannot be caught: an extractor that overflows that stack or runs out of memory, or panics again while unwinding, aborts the process (on every node that applies the file), and an extractor that keeps state between files (a cache, a lock left poisoned by its panic) could fail later files on one node only. Run the same build profile on every node: a debug build checks assertions and integer overflow that a release build does not, so a debug node can fail a file (contained, as above) that a release node stores. Debug builds are for tests. A panic anywhere else in the apply (the store, decoding) still stops the node's Raft core, as an I/O error does.

A node whose Raft core stopped on an error, or whose core task panicked (`the Raft core ended without reporting why (panicked)`), no longer applies or replicates writes. Its health then answers `NOT_SERVING` for both `""` and `memory-graph.ready`, and `serve` shuts down gracefully and exits with code 1 and `the Raft core stopped: <cause>`, so a supervisor restarts it; the restart replays the log from the store's marker.

**Release note (#443).** Before this release, an extractor panic during a server's apply stopped the Raft core of every node that applied the entry, while `health` still answered `SERVING`, and every restart replayed the entry and stopped again: one bad file could take a whole cluster down. A log left in that state replays cleanly on this release (upgrade the binary and restart the nodes). The failed file travels as a per-file `rejected` error with a fixed text, with no protocol change: an older `memory-graph` client stops its `index --server` run with ``rejected: `<path>`: extractor panicked: ...`` instead of reporting the file and going on: the other files of that batch are stored, but files in later batches are never sent, so upgrade the client too (or re-run it with the failing file excluded) to index the rest. A panic message is reported on one line: its first 512 characters are kept, then escaped (control characters, ANSI escapes and bidirectional controls as `\u{..}`, a backslash as `\\`), and a panic with a non-string payload reads `(non-string panic payload)`.

## Choosing the target

`--db` and `--server` are exclusive; `MEMORY_GRAPH_SERVER` stands in for `--server` (the flag wins), and `--db` together with either is an error that names both. Neither means `./graph.redb`. `--read linearizable` (or `MEMORY_GRAPH_READ`) makes reads wait until they see every acknowledged write; the default `local` reads the node's store as it is (the same thing on a single node).

## Settings that belong to the server

`--cache-bytes` goes to `serve`; `--chunk-bytes` is refused with `--server` (the server cuts its log entries at 8 MiB itself); `--jobs` only sizes the client's reading threads (a warning says so); the disk guard runs on the server, which reports a full disk as an error.

## `serve` options and the LOCK file

- `--listen` defaults to `127.0.0.1:7000` (`0.0.0.0:7000` to accept other machines; port `0` picks a free port and the printed line names it).
- `--node-id` (default 1 with `--db`), `--cache-bytes` (default derived from available memory, sampled once when the store opens; see [storage](storage.md)), `--snapshot-max-age` (how long a paging client's frozen view may live, default `15m`), `--snapshot-stall-warn` (warn when a running snapshot build has made no progress for this long, default `10m`, `0` turns it off; see [cluster](cluster.md)).
- Snapshots of a `--db` server's Raft log follow the same knobs as a cluster's ([cluster guide](cluster.md)): `--snapshot-log-entries` (default 10000), `--snapshot-log-bytes` (default 1G, the floor of the byte trigger) and `--snapshot-log-percent` (default 10 with `--snapshot-mode copy`: the byte trigger is the larger of `--snapshot-log-bytes` and this percentage of the store file, so a large store is not copied for every GiB of log, capped at half the free disk headroom above one snapshot copy; 0 is `--snapshot-log-bytes` alone). With reference snapshots (the `--db` default) it defaults to 0: a reference costs nothing to build, so scaling would only let `<db>.raft.redb` grow to a tenth of the store; an explicit `--snapshot-log-percent` still wins. The server logs the trigger in effect (`snapshot policy: ... trigger_bytes`) when it starts and when it moves by an eighth or more.
- `--worker-threads N` (env `MEMORY_GRAPH_WORKER_THREADS`, config key `worker-threads`; 1 to 1024) sets the server's async worker threads; the `listening on` line reports the count. Precedence: the flag, then `MEMORY_GRAPH_WORKER_THREADS`, then the config file, then tokio's own `TOKIO_WORKER_THREADS` (checked the same way: 0, over 1024 or a non-number is an error, exit 2), then one per CPU the process may use. On a many-core host or a Docker Desktop VM, 2-4 workers serve a typical team with fewer threads, less memory and somewhat less idle CPU. Idle workers park, so this barely changes the idle wakeup rate: that is set by the Raft tick, which a node leading alone (any `--db` server) suspends ([ADR 0004](../adr/0004-client-server-and-replication.md)).
- With `--db` it writes `<db>.LOCK` (`{"pid", "listen", "started"}`) next to the file and removes it on a graceful stop: Ctrl-C, SIGTERM, `docker stop`; on Windows Ctrl-C or Ctrl-Break, which is what a supervisor sends a console process started in its own process group (e.g. Python's `send_signal(signal.CTRL_BREAK_EVENT)`). `taskkill /F` is a kill, not a graceful stop. The Raft log lives in `<db>.raft.redb`. `--data-dir` ([cluster guide](cluster.md)) keeps everything in one directory instead.

## Snapshots of a `--db` server

A `--db` server is a cluster of one, and its store already holds every applied write durably (each write commits its Raft log index with its data). So by default its snapshots are **reference snapshots** ([ADR 0014](../adr/0014-reference-snapshots.md)): a snapshot build writes only a small `<db>.snapshots/snap-<term>-<index>.ref.meta` naming the store's applied index, and the Raft log in `<db>.raft.redb` is purged up to it. There is no copy of the store on disk, no copy time, and a full volume never holds up the purge, so at rest the disk holds about the store plus a small log. A build used to copy the whole store (about twice the store at rest, hour-long builds on a 50 GB store, and an unpurged log when the volume had no room for a copy).

- **Real copies on demand.** `cluster snapshot --out FILE` builds a reference, then makes a full copy of the store and streams it (verified by SHA-256 and size). `cluster snapshot --upload` uploads such a copy to `--backup-url`. Only one copy is made at a time: a second `--out` or `--upload` while one is made shares it. A finished copy is kept for 10 minutes for a retry while nothing new is written (a `--out` you cancelled and run again gets it at once), then deleted. While a copy is made, `cluster status` shows its progress on the `building` line (`snapshot_build` in `--json`), as for a build. A copy reads the store through its own view, not under the store's lock, so reads, writes and `vacuum --compact` never wait for it. A `vacuum --compact` without `--force-compact` that would skip skips while a copy runs (`a snapshot build or copy is running ...`), leaving the copy alone; `--force-compact` cancels it. A graceful stop (Ctrl-C, SIGTERM), or anything that swaps the store file (a compact that runs, a reopen after an I/O error), cancels a copy in flight within a few rows and deletes it: the `--out` or `--upload` waiting on it fails with "on-demand snapshot copy cancelled: the server is shutting down, or the store file is being swapped ..."; run it again afterwards. An `--upload` whose copy or upload outlasts the request answers `DEADLINE_EXCEEDED` and goes on in the background (`cluster backups` shows it once committed). If it then fails (no room for the copy, say), the server logs a warning, and `cluster status` shows it in the backup line (`failures_total` and `last_backup_error` in `--json`); nothing is uploaded, and you run `--upload` again once fixed. A copy needs room for one copy of the store (the [disk guard](cluster.md#tuning-log-snapshots-timing-disk)); without it the command fails with `RESOURCE_EXHAUSTED` and the reference snapshots go on. Without `--out`, `cluster snapshot` prints `a reference snapshot` and the index.
- **`<db>.snapshots/` is not a recovery copy.** For a copy you can restore, take `cluster snapshot --out` or a backup; restore it into a `--data-dir --bootstrap --restore` node ([cluster guide](cluster.md#backups)).
- **`stale-*` snapshot files.** At start-up a snapshot older than the Raft log's purge point (a snapshots folder restored from an older copy) is renamed `stale-*` and kept for you (issue #377), under `snapshots/` or `<db>.snapshots/`. A stale copy can be as large as the store and counts against free disk (`--min-free-disk`). It is safe to delete once you are sure you don't need it.
- **`--snapshot-mode reference|copy`** (config key `snapshot-mode`). `copy` keeps the old behaviour: every build is a full copy, checked against the disk guard. It is the default when `--backup-url` uploads every build (`--backup-on leader` or `all`), because those uploads need copies; `--snapshot-mode reference` is refused with that combination. **`--backup-on` defaults to `leader`, so `serve --db --backup-url ...` alone stays in copy mode.** For reference snapshots with backups, pass `--backup-on none` and back up with `cluster snapshot --upload`. The server logs the mode it picked and why at start-up (`snapshot mode mode=... reason=...`). `--data-dir` refuses `reference` (followers need copies).
- **`--log-keep-entries` and `--snapshot-log-percent`** default to 0 for reference snapshots (no follower to catch up from the log, and nothing to save by building less often); an explicit value wins. The server logs the values in effect at start-up (`snapshot policy`).
- **No members.** `cluster add-learner`, `promote`, `remove`, `transfer-leader` and a `--join` against a `--db` server are refused with `FAILED_PRECONDITION` (`a --db server is a cluster of one; use --data-dir to add nodes`), in either mode.
- **Moving between modes.** A store with a copy on disk moves to reference snapshots at its next start (the copy is deleted, even on a full volume, and the log is purged up to the reference right away, without waiting for a write); a reference server restarted with `--snapshot-mode copy` builds a copy at start-up when the volume has room.
- **A store older than its log.** If the store's applied index is below the current reference snapshot or below the point the log was purged to (an older `<db>` copied back over the live one, with or without `<db>.snapshots` removed), `serve` refuses to start: put back the matching store, or remove `<db>.raft.redb` and `<db>.snapshots` to start a new log from the store as it is.
- **Risks.** Reference mode keeps no independent local copy of the store: the snapshot is metadata pointing at the live store, and the Raft log is purged up to it (`--log-keep-entries` 0 by default). So the log entries that would otherwise let you check or replay recent writes before a backup are gone, and if the store file is damaged there is no local copy or log to recover from. Take regular backups (`cluster snapshot --out`, `cluster snapshot --upload`, or `--backup-url`, which switches a `--db` server to copy snapshots), or use `--snapshot-mode copy` (or `serve --data-dir` for a real server). Keeping more log entries does not help: a store older than the current reference is refused at start-up, so kept entries cannot be replayed onto an older copy. The server says this once at start-up, at warn: `reference snapshots: no independent local copy of the store is kept ...` (fields `mode`, `log_keep_entries`, `backup_configured`; the URL is not logged), or `reference snapshots WITHOUT ANY BACKUP LOCATION: ...` when it has no `--backup-url`. A copy-mode server does not. For a store that matters, see [Which should I run?](#which-should-i-run).
- **Downgrades.** A binary from before this change finds no snapshot file next to the reference and, with the log purged, builds a full copy at start-up: correct, but it costs the copy. A sidecar format newer than the binary knows is refused at start-up from now on.

`cluster status` shows the kind (`snapshot  at 812 (reference)`, `snapshot_kind` in `--json`). `cluster snapshot` also prints where the log is purged to (`log purged up to 812`, `purged_index` in `--json`); on a reference server it purges up to the snapshot even when nothing new was applied.

A served file opened directly waits up to 5 s for the lock (`MEMORY_GRAPH_LOCK_WAIT_MS` changes that), then says who holds it: `database ./g is locked by pid 4242 (memory-graph serve on 127.0.0.1:7000); use --server 127.0.0.1:7000 or stop it`. Once the server stops, the file opens directly again and answers exactly as the server did.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | Failure (and `health`: not serving; a read whose server is unreachable or whose connection was lost) |
| 3 | `cluster leader` found no leader |
| 4 | A write was not acknowledged within its deadline (`--write-deadline`, default 10 s of retries): no leader, the server unreachable, or the connection lost mid-write; or a `--read linearizable` read that found no leader within `--read-deadline` |
| 5 | The server speaks another protocol or store format version, or lacks a capability the command needs (`delete` against a server older than issue #323) |
| 6 | A data directory (or a node named in a membership change) belongs to another cluster (`WrongCluster`) |
| 7 | `serve` refused its OpenTelemetry settings (an `https://` or malformed `--otlp-endpoint` / `otlp-endpoint`, a bad `--otlp-signals`) or could not build the exporters (`TELEMETRY_CONFIG`, [ADR 0009](../adr/0009-opentelemetry.md)). A problem in an `OTEL_*` environment variable is not fatal: it logs one error and `serve` runs with OpenTelemetry off |
| 8 | The server requires a token and none was given, or it refused the one given ([ADR 0012](../adr/0012-authentication.md)) |
| 9 | The token's role may not do this |
| 10 | TLS ([ADR 0016](../adr/0016-tls-on-the-wire.md)): the server's certificate is not trusted or does not cover the name dialled, the client spoke plaintext to a TLS server or TLS to a plaintext one, a client certificate was missing or refused, a TLS file could not be read; or `serve` refused its TLS settings (RSA, a key that does not match, an expired certificate, a cluster node without `--tls-ca`, an `--advertise` scheme against the node's mode), or a joiner's TLS mode differs from the cluster's. Never retried |

## Retries and write deadlines

**An error does not prove a write failed.** A write that fails with a lost connection or exit code 4 may still have been applied (the server can commit it and die before answering). Rerunning it is safe: `index` skips unchanged files by fingerprint, `prune` and `vacuum` are idempotent, and `ingest` of the same extraction stores the same thing. A retried write reports what the retry did: a `prune` that landed before the connection was lost reports 0 removed on the retry, though the stored state is correct.

**Write deadline.** `--write-deadline <duration>` (or `MEMORY_GRAPH_WRITE_DEADLINE`; e.g. `500ms`, `10s`, `2m`; default `10s`) is how long a write keeps retrying through no leader or a lost connection before it fails with exit code 4. It runs from the start of the write, with one exception (#410): an attempt that ran at least half the deadline and was then cut short by a leader change (a redirect to the new leader, an `index` stream refused after some of its entries committed, or the connection lost when the leader died) starts a full deadline again, so a long `index` batch is resent through the new leader (the files already committed are skipped by fingerprint) even if the batch itself ran longer than the deadline. An attempt that ends on `NoLeader` (a leader cut off from the majority after its `--quorum-loss-timeout`, a failed forward) or that fails fast never does, so a write to a minority still fails within about the deadline plus 1.5x the quorum-loss window (see the cluster guide); a write that committed some entries before its leader lost the majority can take one extra deadline, no more. The worst case is bounded: at most 16 restarts per write, each after an attempt that a leader change cut short. A redirect to a new leader still pending when the deadline runs out is exit code 4 too. A membership change refused only for the moment (`cluster remove`'s quorum check right after a leader change, see the cluster guide) is retried within the same deadline, and then fails with that refusal (exit code 1).

## Upgrades: one binary version per cluster during writes

**Run one `memory-graph` version on every node of a cluster while it takes writes.** Upgrade between write bursts: stop writing, upgrade and restart the nodes, then write again. There is no guard for this; it is up to you (#212).

Why: every replica applies a write itself, running its own build's code on it. Two builds can store the same file differently. For example, the build before the span safety net (#203) rejects a file whose symbol spans are invalid, while a later build stores its tokens with no symbols and a span warning. Replicas on different builds then hold different data and give different answers. Nodes refuse Raft traffic, snapshots and joins from a peer whose extractor versions (or store format, tokenizer or decoder versions) differ, so a bump of those stops replication rather than diverging. A change in behaviour that keeps those versions, like the one above, is not caught. So when an extractor's output changes, bump its version: the extractors hash then keeps mixed clusters apart. The same goes for the build profile, which the hash does not include: every node runs a release build (a debug build checks assertions and overflow that can fail a file a release node stores; debug builds are for tests).

## TLS

`serve` speaks TLS 1.3 itself ([ADR 0016](../adr/0016-tls-on-the-wire.md); pure Rust, always compiled in):

```sh
memory-graph serve --db graph.redb --listen 0.0.0.0:7443 \
  --tls-cert server.crt --tls-key server.key
memory-graph --server https://mg.example.com:7443 describe
memory-graph --server https://10.0.0.5:7443 --tls-ca ca.crt --tls-server-name mg.internal describe
```

- **Server flags.** `--tls-cert` (the chain, leaf first, PEM) and `--tls-key` (PKCS#8 or SEC1 PEM) go together. `--tls-client-ca <pem>` additionally requires a client certificate signed by that CA (mTLS); a client certificate does not identify a principal, tokens still do (ADR 0012). The same certificate serves gRPC, `grpc.health.v1` and `--mcp-listen` (HTTPS); `--metrics-listen` stays plaintext, bind it to loopback.
- **Handshakes.** Each runs in its own task with a 10 s limit, at most 1024 at once on each TLS listener (the gRPC port and `--mcp-listen` have a cap each, so idle sockets on one do not refuse handshakes on the other); a connection over that is closed at once (`mg_tls_handshake_failures_total{reason="overload"}`).
- **Keys.** ECDSA P-256 / P-384 or Ed25519 (RSA certificates in a CA file are skipped with a warning). RSA is refused at start, as are a key that does not match the certificate and an expired certificate; a certificate that expires within 30 days is a warning. Make one with openssl:

  ```sh
  openssl ecparam -name prime256v1 -genkey -noout -out ca.key
  openssl req -x509 -new -key ca.key -sha256 -days 3650 -subj "/CN=mg CA" -out ca.crt
  openssl ecparam -name prime256v1 -genkey -noout -out server.key
  openssl req -new -key server.key -subj "/CN=mg" -out server.csr
  printf "subjectAltName=DNS:mg.internal,IP:10.0.0.5\nextendedKeyUsage=serverAuth,clientAuth\n" > ext.cnf
  openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 365 -sha256 -extfile ext.cnf -out server.crt
  ```

  or with cert-manager (`privateKey: { algorithm: ECDSA, size: 256 }`). `scripts/gen-tls-fixtures.sh` makes the test set.
- **Reload.** The certificate, key and client CA are re-read with the token files (every 5 s and on SIGHUP), by content: new connections get the new certificate, open ones keep theirs. A pair that does not load is logged and the last good one kept.
- **Clients.** `https://` in `--server` / `MEMORY_GRAPH_SERVER` selects TLS; a bare `host:port` or `http://` stays plaintext. The server's certificate is checked against `--tls-ca` (`MEMORY_GRAPH_TLS_CA`) when given, else the public web roots built in (webpki-roots); the name checked is the host dialled, or `--tls-server-name` (`MEMORY_GRAPH_TLS_SERVER_NAME`). `--tls-client-cert` / `--tls-client-key` (`MEMORY_GRAPH_TLS_CLIENT_CERT` / `_KEY`) present a client certificate. Every TLS failure exits **10** with the fix in the message, and is never retried.
- **The transport guard.** A TLS listener counts as secure: with `--auth-tokens` and TLS, a non-loopback `--listen` / `--advertise` / `--mcp-listen` needs no `--insecure-transport`.
- **Health checks.** `memory-graph health` over `https://` honours the same flags and variables. With no server given it asks `127.0.0.1:7000`, over `https://` when `MEMORY_GRAPH_TLS_CA` or `MEMORY_GRAPH_TLS_SERVER_NAME` is set (or `--tls-ca` is passed), plaintext otherwise; a public-CA certificate with neither set is probed in plaintext, so set `MEMORY_GRAPH_TLS_SERVER_NAME` or pass the address. `MEMORY_GRAPH_TLS_CA` also doubles as `serve`'s peer CA when `--tls-ca` is not given. See the Docker guide for the image's `HEALTHCHECK`; in Kubernetes use an `exec` probe (the built-in gRPC probe cannot take a private CA):

  ```yaml
  livenessProbe:
    exec:
      command: ["/memory-graph", "health"]
  env:
  - { name: MEMORY_GRAPH_SERVER, value: "https://127.0.0.1:7000" }
  - { name: MEMORY_GRAPH_TLS_CA, value: /etc/mg-tls/ca.crt }
  - { name: MEMORY_GRAPH_TLS_SERVER_NAME, value: mg.internal }
  ```

See the cluster guide for TLS between nodes.
