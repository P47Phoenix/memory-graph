# Observability

Logs, Prometheus metrics and health probes for `memory-graph serve` (a `--db` server or a [cluster](cluster.md) node).

```sh
memory-graph serve --data-dir ./n1 --listen 127.0.0.1:7001 --metrics-listen 127.0.0.1:9101 --log-format json
curl -s 127.0.0.1:9101/metrics                                   # Prometheus text format 0.0.4
memory-graph --server 127.0.0.1:7001 health --ready && echo ready  # exit 0 ready, 1 not (or unreachable)
MEMORY_GRAPH_LOG=debug memory-graph serve ...                     # RPC and apply spans
```

## Logs

Logs go to stderr. Stdout carries only the `listening on` start line, and `metrics on` before it; under `--log-format json` these are JSON objects too, with `event` (`metrics`/`listening`) and `addr`, and their `message` keeps the text form, so a container runtime that merges stdout into the log stream sees only JSON.

- `--log-format text` (default) or `json`: one object per line with `timestamp`, `level`, `target`, `message`, the event's fields beside it, and `span` (the innermost span and its fields).
- `--log-level <filter>` (or `MEMORY_GRAPH_LOG`; default `info`) takes `tracing` EnvFilter syntax, e.g. `info,graph_server=debug`. `serve` does not read `RUST_LOG`: use `--log-level trace` (or `MEMORY_GRAPH_LOG=trace`) for trace output.
- At `debug`, every gRPC call logs `rpc finished` inside an `rpc` span (`method`, `peer`, `outcome`, `duration_ms`) and every applied log entry `applied` inside an `apply` span (`index`, `kind`, `files`, `duration_ms`).

## Metrics

`--metrics-listen HOST:PORT` serves `GET /metrics` (plain HTTP/1.1, one request per connection, at most 64 connections at once and 5 s to send the request; anything else is 404/405). `Admin.Metrics` returns the same text over gRPC. Names are stable:

| Metric | Type | Meaning |
|---|---|---|
| `mg_raft_term` | gauge | Current Raft term |
| `mg_raft_leader_id` | gauge | Known leader's node id (0: none) |
| `mg_raft_role{role}` | gauge | 1 for the current role (`leader`, `follower`, `candidate`, `learner`, `shutdown`) |
| `mg_raft_last_log_index`, `mg_raft_committed_index`, `mg_raft_applied_index` | gauge | Last log entry, last known committed, last applied to the store |
| `mg_raft_snapshot_index`, `mg_raft_purged_index` | gauge | Current snapshot's index, last purged index (0: none) |
| `mg_raft_replication_lag{peer}` | gauge | Leader only: entries each peer is behind the leader's last log index |
| `mg_store_bytes`, `mg_log_bytes` | gauge | Store file and Raft log file sizes |
| `mg_snapshot_handles_open` | gauge | Open snapshot handles held for paging clients |
| `mg_disk_stalled{source}` | gauge | 1 while this node retries a full disk in place (`log`: Raft log writes, `apply`: the store; story 67); writes answer `RESOURCE_EXHAUSTED` meanwhile |
| `mg_rpc_duration_seconds{rpc,outcome}` | histogram | gRPC call duration until the response headers (buckets 0.5 ms to 10 s); `rpc` like `Store/Search` (`unknown` for any path that is not one of the server's methods, so a client cannot create label values), `outcome` `ok` or the gRPC code (`unavailable`, `failed_precondition`, ...) |
| `mg_rpc_total{rpc,outcome}` | counter | gRPC calls served |
| `mg_writes_forwarded_total` | counter | Writes and membership changes forwarded to the leader |
| `mg_auth_refusals_total` | counter | Calls refused by authentication or the role table (ADR 0012), by `reason` |
| `mg_tls_handshake_failures_total` | counter | TLS handshakes the listeners dropped (ADR 0016), by `reason` (`timeout`, `plaintext`, `certificate`, `handshake`, `overload`); zero without `--tls-cert` |
| `mg_authz_decisions_total` | counter | Policy decisions (ADR 0013), by `action` and `decision` (`allow`, `deny`); zero without `--auth-policies` |
| `mg_authz_policies` | gauge | Policies in the loaded set (0 without `--auth-policies`) |
| `mg_authz_reload_total` | counter | Reloads of the token and policy file pair, by `result` (`ok`, `error`: the last good pair kept) |
| `mg_authz_decision_seconds` | histogram | Time to decide one policy request |
| `mg_quorum_probes_total{outcome}` | counter | Leader only: health probes of voters that went silent while a write waited (`--quorum-loss-timeout`); `outcome` `alive` (answered `SERVING`) or `dead` |
| `mg_apply_duration_seconds` | histogram | Time to apply one committed log entry |
| `mg_build_info{version,protocol,store_format}` | gauge | Always 1 |
| `mg_backup_last_success_timestamp`, `mg_backup_last_index` | gauge | Unix time and log index of the last snapshot backup committed (`--backup-url`; 0: none) |
| `mg_backup_failures_total`, `mg_backup_bytes_total` | counter | Backups that failed after every retry, or failed and were then superseded by a newer snapshot (at most one per snapshot); bytes written by successful ones |
| `mg_mcp_tool_calls_total{tool,outcome}` | counter | MCP tool calls served by `serve --mcp-listen` ([docs/mcp.md](../mcp.md)) |
| `mg_read_decodes_total{kind}` | counter | Decodes done by queries; `kind` `dict` (reverse-dictionary block scans), `symbol` (symbol sections), `lazy` (stream headers) or `full` (whole streams) |
| `mg_read_decode_bytes_total{kind}` | counter | Encoded bytes behind those decodes: dict blocks scanned, symbol sections, for `lazy` the whole encoded size of each stream whose header was decoded (symbol bytes lie within it), for `full` the whole stream. Do not sum across kinds |
| `mg_read_decode_seconds_total{kind}` | counter | Seconds inside those decodes (`--read-timing` only, else 0) |
| `mg_read_queries_total`, `mg_read_query_seconds_total` | counter | Store read calls (including rejected or expired ones), and their wall time including the read-transaction open (`--read-timing` only) |
| `mg_read_txns_total`, `mg_read_dict_strings_total` | counter | Read transactions opened by store reads (snapshot reads reuse one); dictionary strings allocated by term lookups |
| `mg_read_search_items_total{kind}` | counter | Search work (#246): `postings` (candidate files' postings scanned), `walk_files` (files walked), `walk_tokens` (token records read through posting ordinals) |
| `mg_read_search_seconds_total{kind}` | counter | Seconds in search's phases: `posting` (the posting scan), `ctx` (resolving, filtering and sorting candidate files), `walk` (the per-file walk) (`--read-timing` only, else 0) |
| `mg_queries_total{rpc}`, `mg_query_exact_repeats_total{rpc}` | counter | Read RPCs (Store `Get` ... `Search`, one sample per method) answered by this node; and those that repeated an identical request (same method, same encoded request with the default search limit applied, whatever the read view) answered within 60 s at the same Raft applied index |
| `mg_otel_export_failures_total{signal}` | counter | OTLP export calls that failed or timed out; `signal` `traces`, `metrics` or `logs` (0 with OpenTelemetry off) |
| `mg_otel_dropped_total{signal}` | counter | Spans, log records or metric data points never exported: those in failed or timed-out exports, and those refused by a full batch queue (0 with OpenTelemetry off) |

The `mg_read_*` families (read cache phase 0, [ADR 0008](../adr/0008-read-cache.md)) count the store's read path. The share of query time spent decoding is the sum over kinds of `mg_read_decode_seconds_total` divided by `mg_read_query_seconds_total`; query time includes opening the read transaction. The exact-repeat share, `sum(mg_query_exact_repeats_total) / sum(mg_queries_total)` (or per `rpc`; over a time range, the ratio of the two `increase()`s), is the gate for ADR 0008 phase 3 (epic story 49, a result cache): it needs at least 20% exact repeats on a real workload. The ratio approximates the hit rate a result cache could reach and is mostly a lower bound: the same query with its repeated fields in another order hashes differently; a repeat is only counted while the first request is still in the per-node log (60 s, at most 65,536 entries, oldest dropped first, about 6 MB); counts are per node; and failed reads are not counted. The applied index is read before the read runs, so a write applied during it can, rarely, over-count a repeat. The read view is not part of the key: a local and a linearizable read of the same query at the same applied index count as a repeat. Counts are always on; the seconds families need `serve --read-timing` (config key `read-timing = true`, default off), because reading the clock around every decode is not free on every platform. The counters and the timing switch are **process-wide**: several servers sharing one process (as in tests) report the same totals, and once `--read-timing` turns timing on it stays on for the life of the process.

`cluster status --json` reports the same Raft and store numbers, `writes_forwarded_total`, `rpcs_total` and `entries_applied_total`; on the leader, `replication` lists each peer's `matched_index`, `lag` and `last_error` (the last failed Raft RPC to it, kept while RPCs to it keep failing or while it lags behind the leader; empty once it answers and has caught up).

Contract note on `outcome`: it is read from the response headers, so an error a streaming call (`Descendants`, `FileTokens`, snapshot download) reports in its trailers after its first message counts as `ok`; alert on stream failures from the client side.

### Metrics over OTLP

With `--otlp-endpoint` (or `OTEL_EXPORTER_OTLP_ENDPOINT`) and `metrics` among `--otlp-signals`, every family above is also pushed to the collector every `--otlp-metrics-interval` (default 60 s), under the OTel names in [ADR 0009 D6](../adr/0009-opentelemetry.md#d6-metrics) (`mg_raft_term` is `memory_graph.raft.term`, `mg_store_bytes` is `memory_graph.store.size`, and so on). Labels keep their names. Counters are cumulative monotonic sums; sizes that can shrink are up-down counters; the rest are gauges. The two duration histograms become `rpc.server.call.duration` (attributes `rpc.system`, `rpc.service`, `rpc.method`, `rpc.grpc.status_code`) and `memory_graph.raft.apply.duration`, with the same buckets. `mg_rpc_total` has no OTLP twin: it is the count of `rpc.server.call.duration`. A collector that is down or slow never slows serving: the failed exports show up in `mg_otel_export_failures_total{signal="metrics"}` on `/metrics`, and export resumes when the collector comes back.

Spans and log records wait in a bounded batch queue (2,048 by default, `OTEL_BSP_MAX_QUEUE_SIZE` / `OTEL_BLRP_MAX_QUEUE_SIZE`). When it is full, new items are dropped and counted in `mg_otel_dropped_total`, never waited for. Items still queued when a shutdown times out are counted as dropped too. Both `mg_otel_*` counters are **process-wide**, like the `mg_read_*` ones: several servers sharing one process (as in tests) report the same totals.

## OpenTelemetry

`serve` can export traces, metrics and logs over OTLP/gRPC to an OpenTelemetry Collector ([ADR 0009](../adr/0009-opentelemetry.md)). It is off by default and costs nothing when off. To try it in minutes, run the Compose demo ([`otel` profile](../deploy/compose.md#opentelemetry-demo-the-otel-profile)): a three-node cluster, a collector printing all three signals, and Jaeger.

**Enabling.** An endpoint from any source turns it on: `serve --otlp-endpoint http://collector:4317`. `--otlp-signals` only narrows what is sent (default `traces,metrics,logs`). An empty endpoint is the same as none. An endpoint that is valid but unreachable is not an error: `serve` starts, and the failed exports are counted (below). Only `serve` exports; other commands never do.

| Flag (`serve`) | Config key | Environment | Default |
|---|---|---|---|
| `--otlp-endpoint <url>` | `otlp-endpoint` | `OTEL_EXPORTER_OTLP_ENDPOINT` | unset: off |
| `--otlp-signals <list>` | `otlp-signals` | none | all three |
| `--otel-service-name <name>` | `otel-service-name` | `OTEL_SERVICE_NAME` | `memory-graph` |
| `--otlp-metrics-interval <duration>` | `otlp-metrics-interval` | none | `60s` |
| none | none | `OTEL_EXPORTER_OTLP_TIMEOUT` | 10 s |
| none | none | `OTEL_EXPORTER_OTLP_HEADERS` (auth headers; never logged or exported) | none |
| none | none | `OTEL_RESOURCE_ATTRIBUTES` | none |
| none | none | `OTEL_TRACES_SAMPLER`, `OTEL_TRACES_SAMPLER_ARG` | parent-based, always on |
| none | none | `OTEL_BSP_MAX_QUEUE_SIZE`, `OTEL_BLRP_MAX_QUEUE_SIZE` | 2,048 |
| none | none | `OTEL_SDK_DISABLED=true` | false |

- **Precedence:** the flag, then the config key, then the environment. `OTEL_SDK_DISABLED=true` turns everything off, whatever else is set.
- **Not supported:** an `https://` endpoint, per-signal endpoints (`OTEL_EXPORTER_OTLP_{TRACES,METRICS,LOGS}_ENDPOINT`), and `OTEL_EXPORTER_OTLP_PROTOCOL` other than `grpc` (no OTLP over HTTP). An `https://` endpoint from the flag or config key refuses to start with exit code 7 (`TELEMETRY_CONFIG`). Any of them from the environment logs one error and starts with OpenTelemetry off, so an injected variable cannot crash-loop `serve`.
- **Resource attributes:** `service.name` (the precedence above, then `service.name` in `OTEL_RESOURCE_ATTRIBUTES`), `service.version`, `host.name`, `service.instance.id` (the Raft node id) and `memory_graph.cluster` (the cluster id). `OTEL_RESOURCE_ATTRIBUTES` can add attributes but cannot override the node id, the cluster id or the version.
- **Signals and trace scope:** see [Traces](#traces-opentelemetry) (one trace per request across nodes; Raft heartbeats, AppendEntries and follower applies are not traced), [Metrics over OTLP](#metrics-over-otlp) and [Logs](#logs-opentelemetry).
- **Metric names:** every `/metrics` family has one OTel-named twin (`mg_raft_term` is `memory_graph.raft.term`, `mg_rpc_duration_seconds` is `rpc.server.call.duration`, and so on), except `mg_rpc_total`, which is the count of `rpc.server.call.duration`. The full table is [ADR 0009 D6](../adr/0009-opentelemetry.md#d6-metrics).
- **Privacy:** span attributes and log fields come from an allow-list of operational values (rpc and method names, outcomes, status codes, node ids, counts, sizes, durations, log indexes). Query text, MCP tool arguments, source and token text, repo and file paths and header values are never exported. The one client-identifying value is the `peer` attribute on `rpc` spans (the client's address); drop or hash it in the collector if it must not be stored.
- **Failure behaviour:** a collector that is down, slow or stalled never blocks or fails an RPC, a Raft step or an index batch. Spans and log records wait in a bounded queue; when it is full, new items are dropped, never waited for. Failed or timed-out exports count in `mg_otel_export_failures_total{signal}` and their items, plus the queue-full drops (the gap ADR 0009 D8 first left open, closed by story 52), in `mg_otel_dropped_total{signal}`, both on `/metrics`. Export errors are logged at most once a minute per signal, export resumes by itself when the collector is back, and shutdown flushes what is queued within a bound whether or not the collector answers.
- **Cost:** traces on add about 0.01 to 0.03 ms to a read at p50 on loopback, all three signals about 0.01 to 0.04 ms, within run-to-run noise; see [rpc-overhead.md](../spikes/rpc-overhead.md#opentelemetry-all-three-signals-on-versus-off-epic-story-54).

### A collector with TLS

`serve` exports plain-text gRPC only, so TLS and auth belong to a collector next to the node (a sidecar, or one per host) that receives on a local port and sends on over TLS (#104):

```yaml
receivers:
  otlp:
    protocols:
      grpc:
        endpoint: 127.0.0.1:4317     # local only: the node exports here in plain text
processors:
  batch: {}
exporters:
  otlp:
    endpoint: otel.example.com:4317  # the backend, over TLS
    tls:
      ca_file: /etc/otelcol/ca.pem   # omit to use the system roots
      # cert_file / key_file for mutual TLS
    headers:
      authorization: ${env:OTLP_AUTH} # the secret stays in the collector's environment
service:
  pipelines:
    traces:  { receivers: [otlp], processors: [batch], exporters: [otlp] }
    metrics: { receivers: [otlp], processors: [batch], exporters: [otlp] }
    logs:    { receivers: [otlp], processors: [batch], exporters: [otlp] }
```

and `serve --otlp-endpoint http://127.0.0.1:4317`. On Kubernetes, put the collector in the pod as a sidecar and keep the receiver on `127.0.0.1`.

## Traces (OpenTelemetry)

Off by default ([ADR 0009](../adr/0009-opentelemetry.md)). `serve --otlp-endpoint http://HOST:4317` (or `OTEL_EXPORTER_OTLP_ENDPOINT`) exports spans over OTLP/gRPC, without TLS, to a collector next to the node; `--otlp-signals traces` narrows the export to traces. Sampling is parent-based, always on, unless `OTEL_TRACES_SAMPLER` says otherwise.

- **One trace per request across nodes.** A `RemoteStore` call is a `client` span (a child of the caller's span, when the calling program has an OpenTelemetry layer); the server's `rpc` span is its child through W3C `traceparent`/`tracestate` metadata. A follower that forwards a write opens `forward` (`memory_graph.forwarded_by`), and the leader's `rpc` is its child. The leader's `apply` of the entry runs on the state machine's task, so it is not a child: it carries a **span link** to the leader's `rpc`, with `memory_graph.log_index`. The link is found on the node that proposed the entry, so it is missing when leadership moves while the request waits (the new leader's apply has no link, and the request's answer is the usual retry). Replication to followers and their applies are not part of the request's trace (a log entry carries no trace context); a follower's `apply` is a root of its own.
- `rpc` spans carry `rpc.system=grpc`, `rpc.service`, `rpc.method`, `rpc.grpc.status_code` (from the response headers, like `outcome`) and `server.address` (this node's advertised host). Like the local log, they also carry `peer`, the client's IP address and port: a collector that must not store client addresses should drop or hash that attribute. The OpenTelemetry fields are recorded only when traces are on, so the local logs are unchanged otherwise.
- Other spans: `index_batch` (an `Index` stream on the leader, `memory_graph.files`, `memory_graph.entries`), `mcp.tools_call` (`memory_graph.tool`, `outcome`), and `install_snapshot`, one span on each side of a snapshot install (the receiver's a child of the sender's), never one per chunk.
- **Not exported:** the Raft service's own `rpc` spans (heartbeats, AppendEntries, votes; they stay in the local logs), log events as span events (they are log records, below), and anything outside memory-graph's own crates. Span attributes are operational only: no query text, tool arguments, source, paths or header values.
- **Resource:** `service.name`, `service.version`, `host.name`, `service.instance.id` (the node id) and `memory_graph.cluster`. A node's first start learns its cluster id while starting; its spans wait until it has, so the first ones carry it too. Held spans keep their place in the batch queue, so beyond its bound (2,048 by default) new spans are dropped and counted, as below; whatever is still held at shutdown is sent then.
- **A collector that is down or stalled never fails or slows an RPC.** Each export is bounded by `OTEL_EXPORTER_OTLP_TIMEOUT` (default 10 s); a failed or timed-out export counts in `mg_otel_export_failures_total{signal="traces"}` and its spans in `mg_otel_dropped_total{signal="traces"}` (see the queue paragraph above), errors are logged at most once a minute, and export resumes by itself when the collector is back. On shutdown, queued and held spans are flushed, bounded by 10 s whether or not the collector answers.

## Logs (OpenTelemetry)

With an endpoint and `logs` among `--otlp-signals` (the default list), `serve`'s log events are also exported as OTLP log records ([ADR 0009 D7](../adr/0009-opentelemetry.md#d7-logs)):

- **The same events as stderr.** The `--log-level` / `MEMORY_GRAPH_LOG` filter applies to both. The OpenTelemetry crates' own events, and anything logged on the exporter's threads, are never exported, so a failing collector does not feed its own errors back.
- **Severity** is mapped from the level (`TRACE` 1, `DEBUG` 5, `INFO` 9, `WARN` 13, `ERROR` 17), the body is the message, and the instrumentation scope is the event's target.
- **Fields are allow-listed:** only operational ones (`method`, `outcome`, `status`, `signal`, `kind`, numeric `node` / `node_id` / `peer_id` ids, `term`, `index`, `count`, `files`, `bytes`, `duration_ms` and a few more; `telemetry::ALLOWED_LOG_FIELDS`) are exported. The rest (errors, paths, client and member addresses such as `peer`, anything else) stay in the local log only.
- **Trace ids.** With traces on too, a record logged inside an exported span carries its trace and span ids, and the JSON log line (`--log-format json`) gains `trace_id` (32 lowercase hex characters) and `span_id` (16) as its last fields: the same ids for one event in stderr, the OTLP record and the span. Outside a span there are no id fields, and zero ids never appear. With traces off, or OpenTelemetry off, JSON lines are unchanged; text logs are unchanged in every case.
- **Failures** behave like traces: a bounded queue, no blocking, `mg_otel_export_failures_total{signal="logs"}` and `mg_otel_dropped_total{signal="logs"}`, and a bounded flush on shutdown.


## Health

gRPC `grpc.health.v1`:

- The default service (`""`) is `SERVING` once the store is open.
- `memory-graph.ready` is `SERVING` only while a leader is known, a leader's `AppendEntries` (heartbeats included; learners get them too) reached this node within three maximum election timeouts, and it has applied to within `--ready-max-lag` entries (default 1000) of the leader's commit index, as heartbeats or a snapshot named it (a snapshot counts even if this node refuses it). A follower that does not know a commit index yet, just after it started, is not ready. A learner still catching up, or one cut off from the leader, is not ready; an idle, caught-up one is.
- Both go `NOT_SERVING` as soon as a shutdown starts.

`memory-graph health [--ready] --server <addr>` exits 0 when serving, 1 otherwise. It is the probe for the shell-less image: the Docker `HEALTHCHECK` runs `health`, Compose and Kubernetes use `--ready`.

## Deployment

[docs/deploy/compose.md](../deploy/compose.md), [docs/deploy/kubernetes.md](../deploy/kubernetes.md) and [docs/deploy/data-dir.md](../deploy/data-dir.md); see also the [cluster guide](cluster.md#deployment).
