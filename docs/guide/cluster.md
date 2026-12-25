# Cluster

`serve --data-dir` runs a node that replicates through Raft (ADR 0004 D5-D9). Every write is a log entry that a majority fsyncs before it is acknowledged, and every node answers reads from its own copy. Nodes join with `--join`, and any node takes writes and membership commands (forwarding them to the leader).

A `--data-dir` node is the real-server setup: copy snapshots always, about twice the store on disk plus the log, and room to grow to a cluster. For a personal or development store on one machine, `serve --db` is lighter; see [which should I run?](server.md#which-should-i-run).

Everything in the [server guide](server.md) (targets, exit codes, write deadlines) applies here too. The data directory itself (layout, disk planning, backup, restore, moving a node) is documented once, in [docs/deploy/data-dir.md](../deploy/data-dir.md).

```sh
memory-graph serve --data-dir ./n1 --bootstrap --node-id 1 --listen 127.0.0.1:7001   # a NEW one-node cluster (prints a warning saying so)
memory-graph --server 127.0.0.1:7001 index --org acme --repo api ./api
memory-graph --server 127.0.0.1:7001 cluster status          # role, term, leader, log, snapshot, members, lag
memory-graph --server 127.0.0.1:7001 cluster snapshot --out backup.redb
memory-graph serve --data-dir ./n1 --listen 127.0.0.1:7001   # later: a restart needs no flags
```

## Starting a node

- **Data directory.** It holds `node.json`, `graph.redb`, `raft.redb`, `snapshots/` and `LOCK` ([layout](../deploy/data-dir.md#layout)). `--data-dir` and `--db` are exclusive.
- **Start-up.** `--bootstrap` on an empty directory creates a new cluster with a random id and this node as its only voter. On a directory that is already initialized it is a plain restart, so a container can keep the flag in its command. With neither flag, an initialized directory restarts from its state and an empty one is refused ("pass --bootstrap"). `--node-id` is required on the first start and then read from `node.json`; a different id is refused.
- **`--advertise HOST:PORT`** is the address peers and clients reach this node at. The default is the listen address, with `0.0.0.0` or `[::]` replaced by the host name. It is stored in `node.json` and in the cluster membership, so a restart with a different `--advertise` is refused. To change it, see [moving a node](../deploy/data-dir.md#moving-a-node) (`--update-advertise`).
- **`cluster status [--json]`** adds, for a data-dir node: role, cluster id, advertised address, snapshot and purged indexes, every member with its role and address, the leader's per-peer replication lag, and the log and store file sizes. **`cluster snapshot [--out FILE] [--json]`** builds a snapshot now. With `--out` it downloads the file to this machine and verifies its SHA-256 and size.

## Tuning: log, snapshots, timing, disk

- **Log and snapshots.** A snapshot is built after `--snapshot-log-entries` (default 10000) applied entries or once the applied entries above the last snapshot hold the byte trigger's worth of log: the larger of `--snapshot-log-bytes` (default 1G) and `--snapshot-log-percent` (0-100, default 10) percent of the store file (its length on disk, which counts free pages until a `vacuum --compact`). A snapshot is a full copy of the store, so a fixed 1G trigger on a 90 GB store would copy it for every GB written; at 10% it copies it once per 9 GB of log. `--snapshot-log-percent 0` gives the fixed trigger. The scaled share is capped at half the volume's free headroom (the free space above `--min-free-disk` plus one snapshot copy of the store; with the guard off, above the copy alone), never below `--snapshot-log-bytes`: only a snapshot purges the log, and writes and builds both need that room, so on a volume sized for the fixed trigger the log must not grow into it. The entry-count trigger (`--snapshot-log-entries`) is not scaled: a large store taking many small writes should raise it too. The store size and free space are read at most once a second, and the trigger in effect is logged (`snapshot policy: ... trigger_bytes`, with `floor_bytes`, `percent`, `store_bytes` and `headroom_bytes`) when the node starts, whenever it moves by an eighth or more, and (as a warning) when the headroom cap starts to apply; each build's `building a snapshot` line carries it too. The log below it is then purged, keeping `--log-keep-entries` (default 1000) so a briefly lagging follower catches up from the log, and `raft.redb` is compacted (right after the purge when at most 64 MiB of log is left, otherwise at the next start, before the node takes part in Raft). While that start-up compaction runs, health answers `NOT_SERVING` for both `""` and `memory-graph.ready` at once, so Docker and Kubernetes probes fail fast instead of timing out; other RPCs wait until it is done. The MCP endpoint (`--mcp-listen`) is not answered during it either: a request waits until the compaction ends, so give MCP clients a timeout or probe health first. On a large log the compaction logs `raft log: compaction in progress` every 10 seconds (file size so far, elapsed time) and `raft log compacted` with `took_ms` at the end. It is crash safe: a node killed or powered off in the middle of it starts again with the log intact, and that start compacts it again if it is still mostly empty.
- **Snapshot kinds.** A `--data-dir` node's snapshot is a full copy of the store (a follower may be sent it). A single-node `--db` server makes metadata-only reference snapshots by default instead ([server guide](server.md#snapshots-of-a---db-server), [ADR 0014](../adr/0014-reference-snapshots.md)); what follows about builds, their disk space and the disk guard applies to copies.
- **Long and failed snapshot builds.** A build is a full copy of the store, so on a large store it can take many minutes. The node keeps answering while it runs, and it logs its progress every 10 s (key and value bytes copied, the tables and rows done out of the total, and `approx_percent`: the rows copied as a percentage of the rows to copy, which reaches 100 when the copy ends; it weighs every row alike, so it is a share of the rows rather than of the bytes or the time); `cluster status` shows the same counts while it runs (a `building` line, `snapshot_build` in `--json`). A build whose bytes, rows and tables copied have not changed for `--snapshot-stall-warn` (default `10m`; `0` turns the check off) is stalled, for example on a hung network file system or a lock it waits on: it logs `snapshot build stalled` at warn once per stall (with the build id, `elapsed_s`, `stalled_for_s`, the table and the bytes written), logs `snapshot build resumed after a stall` if it moves again, and `cluster status` adds `(stalled for 12m)` to its `building` line (`stalled` and `stalled_for_secs` in `--json`). A stall is only reported; the build is not cancelled. The warning covers the whole build: taking its view of the store, the export and the copy's final commit (step `copy`; a very slow commit can warn, since nothing moves while it syncs), then the steps after the copy (issue #373): `open` (opening the copy), `promote_lock`, `hash` (each 64 MiB hashed is progress, so a long healthy hash is not a stall), `rename`, `fsync` and `meta`. Entering a step is progress, so a stall means that step has not moved for the threshold; the warning and progress lines carry a `phase` field, and past the copy the `building` line adds `step fsync` (`phase` in `--json`). It comes at most one progress interval (10 s) late. The copy is one point in time: it reads the store through a read transaction taken when the build starts, so writes that land meanwhile are in the next snapshot, not this one. The build holds the store's lock only while it takes that transaction, not for the copy, so reads, writes, `vacuum --compact --server` and a snapshot install never queue behind it. A graceful stop (Ctrl-C, SIGTERM), a snapshot install arriving from the leader, or anything else that closes or replaces the store file (`vacuum --compact --server`, a reopen after an I/O error) cancels a running build: it stops within a few rows of its copy, removes its temp file and logs `snapshot build cancelled`, so none of them waits for the copy to finish, and the old store file is never replaced while the build still reads it. One wait remains: a copy already committing its last step finishes that commit first, and reads wait meanwhile. A compact that runs during a build costs you that build (the policy retries it later). A `vacuum --compact` without `--force-compact` that would skip does not cancel a running build: it skips and logs `a snapshot build is running ... retry after the build or use --force-compact`, because the build pins freed pages and makes the estimate low. Don't schedule `--force-compact` often (a cron job, say): every run cancels the build in progress, and if builds never finish the Raft log is never purged. Run it between builds. A cancelled build is not a failure (no back-off, nothing in `SNAPSHOTS BLOCKED`); a `cluster snapshot` waiting on it answers that it was cancelled, and the snapshot policy builds again when one is due. A build that took more than 5 s makes the next one wait as long as it took, so builds never run back to back. That wait applies to the automatic policy only: a `cluster snapshot` that arrives while a build runs waits for it and, if it ended below the index asked for, builds again at once (still behind the disk guard, which refuses at once rather than at the timeout; issue #408). A failed build (for example a full disk) does not stop the node: its temp file is removed, and it is retried after 30 s, doubling per failure in a row up to 30 minutes, never giving up. Each failure is logged at error with the cause, the space a build needs and the volume's path. `cluster status` shows the same reason (`SNAPSHOTS BLOCKED`, `snapshot_blocked` in `--json`) while snapshots are blocked; the Raft log is not purged meanwhile. The server deletes only files it owns: its snapshot temp files and snapshot pairs older than the current one.
- **Long compacts.** `vacuum --compact --server` holds the store's lock while it copies the store, so on a large store reads, writes and snapshot installs wait for it. It logs its progress every 10 s like a build (`compact in progress`, with the same counts and the same `--snapshot-stall-warn` check: `compact stalled`, `compact resumed after a stall`), and `cluster status` shows a `compacting` line (`compact` in `--json`, the same fields as `snapshot_build`) while it runs. A graceful stop (Ctrl-C, SIGTERM) or a snapshot install arriving from the leader cancels it within a few rows of its copy instead of waiting for it: the temp copy is removed and the command fails with `compact cancelled: the server is shutting down` (the store file is left as it was; run `vacuum --compact` again once the server is back) or `compact cancelled: a snapshot install from the leader is replacing the store` (the leader's snapshot is itself a freshly written, compact copy, so there is nothing to run again). A compact asked for during shutdown or an install does not start (`compact not started: ...`).
- **Timing.** `--heartbeat-interval` (ms, default 250), `--election-timeout-min` / `--election-timeout-max` (ms, default 1000 / 2000).
- **Disk guard.** `--min-free-disk` (a size, or a percentage of the volume; the default for a data directory is 5% of it, between 2G and 32G, and off for `--db`). Writes and snapshot builds are refused with `RESOURCE_EXHAUSTED` while less than that plus one snapshot copy is free (a `--db` server's reference snapshots are never refused: they copy nothing). With the guard off, a snapshot build still waits until the volume has room for one copy of the store (it is postponed, never started into a full disk); writes are not checked. Likewise, whatever `--min-free-disk` is, a follower refuses an `InstallSnapshot` (`RESOURCE_EXHAUSTED`, before writing anything; the leader retries) unless it has room for two copies of the snapshot, the received file and the staged store, plus `--min-free-disk`, and `--restore` refuses to start unless the volume has room for the backup plus `--min-free-disk`. The copy's size is estimated from the store file's length, which overestimates it (the copy leaves out free pages), so a build may wait for a little more space than it uses. Every build is checked, including the one a node makes at start-up when its snapshot folder is missing and its log was purged: without room it logs `snapshot build refused by the disk guard; no copy of the store was started`, starts and serves anyway, and builds the snapshot once space is freed. The one exception is the start-up repair of an interrupted snapshot install, which a node cannot serve without: there a refusal stops the start with a `disk full` error that says to free space or lower `--min-free-disk` (the guard asks for `--min-free-disk` plus the store file's length, a little more than the copy uses). A node that started without its snapshot this way has a purged log and nothing to send a peer that needs one (a follower behind the purge point, or a new learner), so until it has built the snapshot (which it retries as soon as the guard allows) it does not campaign or accept a leadership transfer while other voters exist (it logs `not campaigning: the Raft log is purged and no snapshot covers it`), and refuses `cluster add-learner` and `cluster promote` with an error that says so. A node that was leader when it stopped restarts as a follower in this state. `cluster status` shows it on a `gap` line (`snapshot_gap` in `--json`). If it is the only node whose log is up to date, the cluster has no leader until that space is freed.

### A stopped Raft core

A node's Raft core stops on an error it cannot get past: an I/O error in the store or the log (not a full disk, which stalls instead), a panic in the apply outside an extractor, or a panic in the Raft core task itself (an extractor's panic fails only its file, see the [server guide](server.md#a-file-that-fails-on-the-server)). The node then answers `NOT_SERVING` on both health names, and `serve` shuts down and exits with code 1 (`the Raft core stopped: ...` on stderr) instead of lingering; restart it, and it replays its log from the store's marker. Every node must run the same `memory-graph` build, release profile included (see [upgrades](server.md#upgrades-one-binary-version-per-cluster-during-writes)): an extractor's outcome on a file is the same on every node only then.

### Quorum loss

A leader that has heard from no quorum for `--quorum-loss-timeout` (ms, default max(election timeout max, 2 × heartbeat)) answers its pending writes `NoLeader`, so on a minority partition a client's write fails with exit code 4 instead of hanging. That takes at most about its write deadline plus 1.5x the window (the window, then a health probe of the silent voters of up to half of it); with a 1 s write deadline and the 2 s default window, expect up to 4 s. Slow but healthy writes are not affected. `NoLeader` does not mean the write was not applied; retries are idempotent.

A real network partition is bounded this way; a peer whose process answers health checks but cannot append (disk full, a stuck apply, a middlebox dropping only Raft RPCs) still keeps a pending write waiting, as before.

## Configuration file

`serve --config serve.toml` (or `MEMORY_GRAPH_CONFIG`) reads the same settings from TOML: every `serve` flag is a key of the same name, kebab-case or snake_case, plus `db` and `cache-bytes`; a switch is `true`/`false`, a list an array. A flag on the command line, or its environment variable (`MEMORY_GRAPH_LOG`, `MEMORY_GRAPH_WORKER_THREADS`), overrides the file, and the file overrides the defaults. An unknown key is an error, and the file's values go through the flags' own checks. For example:

```toml
data-dir = "/var/lib/memory-graph"
listen = "0.0.0.0:7000"
advertise = "node1.internal:7000"
node-id = 1
bootstrap = true
metrics-listen = "0.0.0.0:9100"
log-format = "json"
```

## Backups

`cluster snapshot --out FILE` downloads a consistent copy of the store from any node (from a `--db` server with reference snapshots, a copy made on demand); `serve --data-dir <empty dir> --bootstrap --node-id 1 --restore FILE` seeds a new cluster from it. `serve --backup-url file://<dir>` or `s3://bucket/prefix` copies every snapshot the leader builds (ADR 0006). The full reference (retention, failure handling, restore checks, S3 flags and credentials, and the production TLS, lifecycle and IAM notes) is in [docs/deploy/data-dir.md](../deploy/data-dir.md#backup).

### Walkthrough: backups to S3-compatible storage

`--backup-url s3://bucket/prefix` writes backups to an S3-compatible server over plain HTTP: MinIO, Ceph RGW, R2, B2, Garage, or AWS S3 through a TLS sidecar (native HTTPS waits on #104). A walkthrough on one machine with SeaweedFS's S3 gateway in Docker (which turns SigV4 auth on from the two variables; any S3-compatible server works the same way):

```sh
export AWS_ACCESS_KEY_ID=mg-demo AWS_SECRET_ACCESS_KEY=mg-demo-secret-123
docker run -d --name s3 -p 8333:8333 -e AWS_ACCESS_KEY_ID -e AWS_SECRET_ACCESS_KEY chrislusf/seaweedfs:4.48 server -s3 -dir=/data
until docker exec s3 sh -c "echo 's3.bucket.create -name mg-backups' | weed shell -master=localhost:9333" 2>&1 \
  | grep -q "created bucket"; do sleep 1; done   # retries until SeaweedFS is up

memory-graph serve --data-dir ./n1 --bootstrap --node-id 1 --listen 127.0.0.1:7001 \
  --backup-url s3://mg-backups/prod --backup-endpoint http://127.0.0.1:8333 &
memory-graph --server 127.0.0.1:7001 index --org acme --repo api ./api
memory-graph --server 127.0.0.1:7001 cluster snapshot --upload   # upload now; prints the URL and sha256
memory-graph --server 127.0.0.1:7001 cluster backups             # newest first, with the URLs --restore takes

# Rebuild from the newest backup into an empty directory (a new cluster):
CLUSTER=$(memory-graph --server 127.0.0.1:7001 cluster status --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["cluster_id"])')
memory-graph serve --data-dir ./restored --bootstrap --node-id 1 --listen 127.0.0.1:7002 \
  --restore s3://mg-backups/prod/$CLUSTER/latest --backup-endpoint http://127.0.0.1:8333 &
memory-graph --server 127.0.0.1:7002 describe                    # the same answers as 127.0.0.1:7001
```

The leader also uploads every snapshot it builds (`--backup-on leader`, the default) and keeps the newest 7 (`--backup-keep`). Credentials come from the environment or `--backup-credentials-file`, never from a flag. For production, see [S3 in production](../deploy/data-dir.md#s3-in-production-tls-lifecycle-and-iam) (the TLS sidecar recipe for AWS, the bucket lifecycle rule and a minimal IAM policy). CI runs this path against SeaweedFS on every push (`s3-e2e` job, `crates/graph-cli/tests/s3_e2e.rs`).

Measurements (ingest on one and three nodes, snapshots, read latency, the corpus and 10 M tokens, a 60-minute soak): [docs/spikes/raft-replication.md](../spikes/raft-replication.md).

## More nodes: join, promote, remove

```sh
memory-graph serve --data-dir ./n2 --node-id 2 --listen 127.0.0.1:7002 --join 127.0.0.1:7001 --auto-promote
memory-graph serve --data-dir ./n3 --node-id 3 --listen 127.0.0.1:7003 --join 127.0.0.1:7001 --auto-promote
memory-graph --server 127.0.0.1:7003 cluster members          # 1 voter ... (leader), 2 voter ..., 3 voter ...
memory-graph --server 127.0.0.1:7002 index --org acme --repo api ./api   # a follower: forwarded to the leader
memory-graph --server 127.0.0.1:7002 cluster transfer-leader 2
memory-graph --server 127.0.0.1:7001 cluster remove 3 --force
```

### Joining

- **`--join <host:port>`** names any member (it forwards to the leader). On an empty directory the node asks to be added as a learner, takes the cluster id, and catches up from the leader's log or snapshot; it prints its `listening on` line once it is in. It retries while no leader answers, up to `--join-timeout` (default `2m`). The leader refuses a node with another extractor version set, store format or protocol version, a node id that is already a member at another address, and a node id that is already a voter (an empty directory under a voter's id would have lost its vote and log: `cluster remove` it first).
- **`--auto-promote`** makes the node a voter once its replication lag is zero (the leader does it; a node restarted while still a learner asks again). **`--standby`**, the default without `--auto-promote`, keeps it a learner: a read replica that replicates everything, answers reads and forwards writes, until `cluster promote <id>`.
- **Idempotent restarts.** `--bootstrap` and `--join` on a directory that already belongs to the cluster are plain restarts, so a container keeps the same command line. A directory of another cluster is refused with `WrongCluster` (exit code 6) before anything is opened. A directory that holds a store or a log but no `node.json` (a `--db` file copied in, say) is refused unless `--accept-snapshot-overwrite`, which moves what it holds into `replaced-<time>/` and joins empty.

### Writes and reads through any node

- **Writes through any node.** A write sent to a follower or learner is forwarded to the leader by the server (an `index` streams through, a few files at a time), and the answer is the leader's (`forwarded_to_leader`; `cluster status --json` counts `writes_forwarded_total`). With no leader known the server answers `NoLeader` and the client retries until `--write-deadline` (then exit code 4); a node cut off from the majority refuses writes this way while it keeps answering `local` reads. Membership commands are forwarded the same way, so `--server` may name any node.
- **`--read local`** (the default) answers from the node's own store at once, even with no leader; it may miss the latest acknowledged writes. With `--json` the output of `search`, `symbols` and `describe` then says `"stale_possible": true`: the node knows no leader, has not heard from it within the freshness lease (`election_timeout_min` minus two heartbeats), or has not applied what the leader last reported committed; `false` otherwise. `"stale_possible": false` is a best-effort hint, not a guarantee: detection lags by up to the lease (after a leader dies, or while a leader is cut off from the majority). Output of an embedded `--db` run has no `stale_possible`.
- **`--read linearizable`** sees every write acknowledged before the read began: on a follower the node asks the leader for its read index and answers once it has applied it. With no reachable leader (a node cut off in a minority, an election) it fails with `NoLeader` (exit code 4) instead of answering stale data, once `--read-deadline` (or `MEMORY_GRAPH_READ_DEADLINE`, default 5s; it also bounds the first connect) has passed. Only `--read linearizable` guarantees freshness.
- **Several nodes in `--server`.** `--server a:7000,b:7000,c:7000` (or the same in `MEMORY_GRAPH_SERVER`) uses the first node that answers and moves on to the next when one is down or has no leader, so a script keeps working while a node restarts. Each time the client moves to another node (this, or following a leader redirect) it sends that node `Hello` again before the call, so the protocol version and capabilities it checks are the new node's: a call that lands on an older node (another cluster in the list, or a node not yet upgraded) fails with the same "upgrade it" error, and for `delete` and a protocol mismatch exit code 5, as against that node directly, instead of being sent to it.

### Membership commands

- **`cluster members [--json]`** lists every member with its role and address and marks the leader.
- **`cluster add-learner <id> <host:port> [--no-wait]`** adds a node that is already serving (the node is asked who it is first: another node id, another cluster or other extractors are refused).
- **`cluster promote <id>`** makes a learner a voter; it is refused for an unknown node or a node whose extractor version set differs (asked again at promotion time).
- Membership changes are idempotent under a retry: promoting a voter, adding a learner already listed at the same address, and removing a node that is not a member succeed without a change. A change (`add-learner`, `promote`, `remove`) that times out may still commit later: check `cluster members` before retrying. Like any write, a membership command (`add-learner`, `promote`, `remove`, `transfer-leader`) whose `--write-deadline` runs out while it is still following a redirect to a new leader exits with code 4 (`NoLeader`), not 1 (#410).
- **`cluster remove <id> [--force]`** is refused for the leader ("transfer leadership first"), for any removal after which the voters reachable right now would be fewer than a quorum of the remaining voters or of the current ones (`--force` does not override this), and for 3 voters down to 2 unless `--force` (two voters tolerate no failure). A learner is removed without these checks. The quorum refusal is often only momentary: a leader elected a moment ago (right after `cluster transfer-leader`, say) counts a peer as unreachable until its first append to it is matched, and a voter that just came back may still show its last error. So the CLI retries that refusal until `--write-deadline` (default `10s`): a `cluster remove` straight after a `transfer-leader` succeeds once the new leader reaches its peers, and a voter that stays down is still refused, with the same message and exit code 1, when the deadline passes.
- **`cluster transfer-leader <id>`** hands leadership to a voter that has caught up. openraft 0.9 has no transfer of its own, so the leader pauses new writes and membership changes (clients retry, as in an election), lets what is in flight finish, pauses its heartbeats and asks the target to call an election every 50 ms; the target wins as soon as the leader lease (`--election-timeout-max`) runs out, before any other node campaigns. Only one transfer runs at a time; if the target cannot be reached the transfer ends at once and the old leader keeps leading undisturbed, and if it does not take over within 20 s the old leader resumes.
- **Exit code 6:** the data directory belongs to another cluster than `--join`'s peer (or a node named in `add-learner` does).

## TLS between nodes

A node started with `--tls-cert` / `--tls-key` serves TLS and dials every peer with TLS, using its own certificate as the client certificate; a node without dials plaintext ([ADR 0016](../adr/0016-tls-on-the-wire.md) D4). Stored addresses stay bare `host:port`: the scheme follows the node, so `--advertise` and `--join` take `host:port` (an `https://` that matches the node's mode is accepted, a scheme that disagrees is refused at start, exit 10).

- **Every TLS node needs a CA** to verify its peers: `--tls-ca <pem>` (or `--tls-client-ca`, which then also requires client certificates from the peers and clients). Without one `serve` refuses to start (exit 10).
- **Node certificates** need both `serverAuth` and `clientAuth` extended key usage, and a SAN for the address each node advertises.
- **A joiner's TLS mode must match the cluster's.** A plaintext node joining a TLS cluster (or the reverse) fails at once with exit 10, not after the join timeout.
- **Switching a cluster to TLS (or back) is stop-all, restart-all**: stop every node, restart each with the TLS flags and a CA. The stored addresses stay valid. A rolling switch is not supported (half the nodes could not reach the other half).
- Certificates are reloaded with the token files, so a renewal needs no restart.
- Writes, membership changes and a `--join` sent to a TLS follower are forwarded to the leader over TLS, like on a plaintext cluster (tested in process by `graph-server/tests/tls_cluster.rs`: a three-node TLS cluster that replicates, a forwarded write, a learner joining through a follower).

```sh
memory-graph serve --data-dir /data --bootstrap --node-id 1 --listen 0.0.0.0:7000 \
  --advertise n1.internal:7000 --tls-cert n1.crt --tls-key n1.key --tls-ca ca.crt
memory-graph serve --data-dir /data --join n1.internal:7000 --node-id 2 --listen 0.0.0.0:7000 \
  --advertise n2.internal:7000 --tls-cert n2.crt --tls-key n2.key --tls-ca ca.crt
memory-graph --server https://n1.internal:7000 --tls-ca ca.crt cluster status
```

## Deployment

- [docs/deploy/compose.md](../deploy/compose.md): a three-node cluster with `deploy/compose/cluster.yml`, checked end to end in CI.
- [docs/deploy/kubernetes.md](../deploy/kubernetes.md): a StatefulSet from `deploy/kubernetes/`, with `serve --node-id-from-hostname --bootstrap-or-join <pod 0>`; a pod 0 that lost its volume asks the other pods and rejoins their cluster instead of creating a second one.
- [docs/deploy/data-dir.md](../deploy/data-dir.md): the data directory, backup and restore, moving a node.
- [Observability](observability.md): logs, metrics and health probes.
