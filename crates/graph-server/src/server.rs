//! Start-up and shutdown (ADR 0004 D4/D6/D10): resolve the node's files
//! ([`NodePaths`]: `--data-dir` or `--db`) and identity (`node.json`,
//! [`InitMode`]), open the store, bind, write the LOCK sidecar, start the
//! Raft node, serve until told to stop. Shutdown
//! order: health `""` and `memory-graph.ready` go `NOT_SERVING` at once; stop
//! accepting and finish in-flight requests (bounded by the grace period);
//! shut the Raft node down (bounded by the grace period too, logged on
//! expiry); close the store; remove the sidecar last.
use crate::conn::ConnIo;
use crate::disk::{system_probe, DiskGuard, FreeSpaceProbe};
use crate::extractors::{extractors_hash, share};
use crate::lock::LockFile;
use crate::paths::{self, ClusterIdentity, InitMode, NodeJson, NodePaths};
use crate::raft::log_store::{AppendObserver, RedbLogStore};
use crate::raft::network::FaultPlan;
use crate::raft::node::NodeStart;
use crate::raft::snapshot_dir::{SnapshotDir, SnapshotMode};
use crate::raft::state_machine::SmFailpoints;
use crate::raft::{RaftNode, RaftSettings};
use crate::services::admin::AdminService;
use crate::services::raft::RaftService;
use crate::services::store::StoreService;
use crate::services::write::WriteService;
use crate::services::{Ctx, ServerInfo};
use crate::slot::StoreSlot;
use crate::snapshots::SnapshotTable;
use crate::READY_SERVICE;
use graph_core::Extractor;
use graph_proto::pb::admin_server::AdminServer;
use graph_proto::pb::raft_server::RaftServer;
use graph_proto::pb::store_server::StoreServer;
use graph_proto::pb::write_server::WriteServer;
use graph_proto::CheckVersion;
use graph_store::StoreError;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_stream::wrappers::TcpListenerStream;
use tokio_stream::StreamExt;
use tonic::service::interceptor::InterceptedService;
use tonic_health::ServingStatus;

/// Produces the `sysinfo --json` document for `Admin.SysInfo`, given the
/// store path. The CLI passes its own report; without one the server
/// answers a minimal document.
pub type SysInfoFn = Arc<dyn Fn(&Path) -> serde_json::Value + Send + Sync>;

/// How a server is configured (the `serve` flags).
#[derive(Clone)]
pub struct ServeConfig {
    /// `--db` mode (stage A): the store file; `<db>.raft.redb`, `<db>.LOCK`
    /// and `<db>.snapshots/` go next to it. Empty in `--data-dir` mode
    /// (both set is refused).
    pub db: PathBuf,
    /// `--data-dir` mode (ADR 0004 D6): `node.json`, `graph.redb`,
    /// `raft.redb`, `snapshots/`, `LOCK` in this directory.
    pub data_dir: Option<PathBuf>,
    /// What a `--data-dir` node does at start-up (ignored in `--db` mode).
    pub init: InitMode,
    /// Where to listen; port 0 picks a free one (see [`Running::addr`]).
    pub listen: SocketAddr,
    /// This node's Raft id. `--db` mode: default 1. `--data-dir` mode:
    /// required on the first start, then read from `node.json` (a
    /// different value is refused).
    pub node_id: Option<u64>,
    /// `host:port` peers and clients reach this node at; default the bound
    /// address with a wildcard IP replaced by the host name. Stored in
    /// `node.json` (a different value on restart is refused).
    pub advertise: Option<String>,
    /// `--update-advertise`: a restarted member now listens at this address;
    /// it asks the cluster to record it, then rewrites `node.json`
    /// ([`crate::advertise`]). Refused on a first start and in `--db` mode.
    pub update_advertise: Option<String>,
    /// How long `--update-advertise` keeps asking before the start fails.
    pub update_advertise_timeout: Duration,
    /// Raft timing and log retention; `None` picks
    /// [`RaftSettings::cluster`] (`--data-dir`) or
    /// [`RaftSettings::standalone`] (`--db`).
    pub raft: Option<RaftSettings>,
    /// The disk guard (`--min-free-disk`): writes and copies of the store
    /// (copy snapshot builds, on-demand copies) are refused
    /// (`RESOURCE_EXHAUSTED`) while the volume has less than this plus one
    /// snapshot copy free; a reference snapshot build (ADR 0014) is never
    /// checked. 0 (the library default) turns the write check off; the CLI
    /// passes its own default.
    pub min_free_disk: u64,
    /// The free-space probe (tests inject a fake one); `None`: the system's.
    pub free_space_probe: Option<FreeSpaceProbe>,
    /// Test-only: the fault plan every node of a testbed consults before
    /// sending a Raft RPC.
    pub fault_plan: Option<FaultPlan>,
    /// Test-only: observe the log store's commits and flush callbacks.
    pub append_observer: Option<AppendObserver>,
    /// redb cache size; `None` keeps redb's default.
    pub cache_bytes: Option<usize>,
    /// Snapshot handle (and store snapshot) max age; default 15 minutes.
    pub snapshot_max_age: Duration,
    /// `--snapshot-stall-warn` (issue #339): a running snapshot build whose
    /// bytes and rows copied have not changed for this long is logged at
    /// warn (once per stall) and shown stalled by `cluster status`; zero
    /// turns the check off. Default
    /// [`DEFAULT_SNAPSHOT_STALL_WARN`](crate::raft::build_stall::DEFAULT_SNAPSHOT_STALL_WARN)
    /// (10 minutes).
    pub snapshot_stall_warn: Duration,
    /// How long in-flight requests get to finish on shutdown; default 30 s.
    pub shutdown_grace: Duration,
    /// The `Admin.SysInfo` provider.
    pub sysinfo: Option<SysInfoFn>,
    /// Fault injection for tests of the client and CLI (never set by
    /// `serve`).
    pub testing: TestingHooks,
    /// Test-only: open the store and the log over these redb storage
    /// backends instead of files (the power-cut tests). Snapshots, installs
    /// and `compact` still use files and are not supported with it.
    pub storage_backend: Option<crate::powercut::BackendFactory>,
    /// Test-only: the same for the Raft log alone, so that snapshot installs
    /// still work.
    pub log_backend: Option<crate::powercut::BackendFactory>,
    /// Test-only: a snapshot install waits at this gate (holding the
    /// store's install state) until the test opens it.
    pub install_gate: Option<crate::slot::InstallGate>,
    /// `--metrics-listen`: serve Prometheus text at `/metrics` here (port
    /// 0 picks a free one, see [`Running::metrics_addr`]); `None`: off.
    pub metrics_listen: Option<SocketAddr>,
    /// `--mcp-listen` and the other `--mcp-*` flags (ADR 0005 D4): the
    /// MCP endpoint; `None` (the default): no MCP endpoint listens.
    pub mcp: Option<crate::mcp::McpConfig>,
    /// `--ready-max-lag`: `memory-graph.ready` is `SERVING` only while this
    /// node's applied index is within this many entries of the leader's
    /// committed index (default [`crate::DEFAULT_READY_MAX_LAG`]).
    pub ready_max_lag: u64,
    /// Testing only, not a supported API (hidden from the docs, like the
    /// failpoints): hold apply back (see
    /// [`crate::raft::state_machine::TestingApplyGate`]).
    #[doc(hidden)]
    pub testing_apply_gate: Option<crate::raft::state_machine::TestingApplyGate>,
    /// Testing only, not a supported API: called on the blocking pool just
    /// before the start-up compaction of the Raft log (a test holds it to
    /// probe health meanwhile). Set, the compaction step runs whatever the
    /// log's size.
    #[doc(hidden)]
    pub testing_start_compaction_gate: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Testing only, not a supported API: the snapshot build hook
    /// ([`crate::raft::snapshot_dir::BuildHook`]) installed on this node's
    /// snapshot directory when it is opened, before Raft starts, so it
    /// covers start-up builds and survives a testbed restart (a hook set on
    /// a running node's directory dies with it).
    #[doc(hidden)]
    pub testing_snapshot_build_hook: Option<crate::raft::snapshot_dir::BuildHook>,
    /// Testing only, not a supported API: the snapshot install hook
    /// ([`crate::raft::snapshot_dir::InstallHook`]) of this node. `serve`
    /// sets it only from the test-only `MEMORY_GRAPH_TESTING_PAUSE_INSTALL_AT`
    /// environment variable.
    #[doc(hidden)]
    pub testing_install_hook: Option<crate::raft::snapshot_dir::InstallHook>,
    /// `--backup-url` and friends (ADR 0006): upload snapshots; `None`: off.
    pub backup: Option<crate::backup::BackupConfig>,
    /// `--snapshot-mode` (ADR 0014): what snapshot builds make. `None`: the
    /// default, [`resolve_snapshot_mode`] (references for a `--db` server
    /// without per-build backups, copies otherwise).
    pub snapshot_mode: Option<SnapshotMode>,
    /// `--restore-allow-extractor-mismatch`: a verified restore accepts a
    /// backup made by other extractors.
    pub restore_allow_extractor_mismatch: bool,
    /// The `s3://` settings of an `s3://` `--restore` (`--backup-endpoint`,
    /// `--backup-region`, `--backup-virtual-host`,
    /// `--backup-credentials-file`, `--backup-profile`,
    /// `--backup-connect-to`).
    pub restore_s3: crate::backup::S3Options,
    /// `--worker-threads`: the tokio runtime's worker threads in
    /// [`run_blocking`]; `None` keeps tokio's default (one per CPU, or
    /// `TOKIO_WORKER_THREADS`). Fewer idle workers mean fewer idle wakeups
    /// on a many-core host. [`start`] runs on the caller's runtime and
    /// ignores it.
    pub worker_threads: Option<std::num::NonZeroUsize>,
    /// OTLP metrics (ADR 0009 D6): the node's snapshot and duration
    /// histograms are exported through it once the node is up.
    pub otlp_metrics: Option<crate::telemetry::OtlpMetrics>,
    /// `--auth-tokens` and `--cluster-secret-file` (ADR 0012); the default
    /// (no token file) is auth off.
    pub auth: crate::auth::AuthConfig,
    /// `--insecure-transport` (ADR 0012 D4): with auth on, listen and
    /// advertise on addresses other than loopback anyway (tokens then cross
    /// the network in clear text unless a proxy or mesh adds TLS).
    pub insecure_transport: bool,
    /// `--tls-cert`, `--tls-key`, `--tls-client-ca`, `--tls-ca` (ADR 0016):
    /// serve TLS on `--listen` and `--mcp-listen`, and dial peers with it;
    /// `None` (the default): plaintext.
    pub tls: Option<crate::tls::TlsConfig>,
}

/// How long a restart whose `node.json` address differs from the one its
/// membership lists waits for the leader to catch it up (its log may be
/// merely behind) before refusing to start.
pub const ADVERTISE_CATCHUP: Duration = Duration::from_secs(5);

/// Test-only behaviour a [`ServeConfig`] can ask for, so the CLI's exit
/// codes 3/4/5 can be driven end to end against a real server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TestingHooks {
    /// Act as if no leader were known: writes and linearizable reads answer
    /// `NoLeader`, `Status`/`Hello`/`Leader` report none, `memory-graph.ready`
    /// is `NOT_SERVING`.
    pub withhold_leader: bool,
    /// Answer `Hello` with this protocol version instead of the real one.
    pub hello_protocol_version: Option<u32>,
    /// Leave `symbol_infix` out of `Hello`'s capabilities, as a server
    /// older than ADR 0011 would (the client then refuses infix patterns).
    pub without_symbol_infix: bool,
    /// Leave `indexed_revision` out of `Hello`'s capabilities, as a server
    /// older than ADR 0015 (tests the client's refusal of `--revision`).
    pub without_indexed_revision: bool,
    /// Leave `delete` out of `Hello`'s capabilities, as a server older than
    /// issue #323 would (the client then refuses `delete_scope`).
    pub without_delete: bool,
    /// Let this many write proposals through, then park every later one
    /// forever (a future that never resolves), so a run cannot finish and a
    /// test can kill the server mid-write deterministically. The first
    /// parked proposal prints `memory-graph serve: testing: writes stalled
    /// after N` on stdout. `serve` sets it only from the test-only
    /// `MEMORY_GRAPH_TESTING_STALL_WRITES_AFTER` environment variable.
    pub stall_writes_after: Option<usize>,
    /// Failpoint: `apply` fails (an I/O error, so openraft stops the node)
    /// just before the entry at this log index, which is then in the log
    /// and committed but not applied.
    pub fail_before_apply: Option<u64>,
    /// Failpoint: the store transaction applying the entry at this log
    /// index fails just before its commit (data and marker staged, then
    /// rolled back), and openraft stops the node.
    pub fail_in_apply_txn: Option<u64>,
    /// Failpoint: a first start fails right after writing `node.json`,
    /// before the Raft node is initialized (a crash in that window).
    pub fail_after_node_json: bool,
    /// Failpoint: `--update-advertise` fails right after the cluster
    /// committed the new address, before `node.json` is rewritten (a crash
    /// in that window).
    pub fail_before_advertise_rewrite: bool,
    /// `--update-advertise` rewrites `node.json` as soon as the leader
    /// committed the new address, without waiting for this node's own log
    /// to hold it (the behaviour before that wait existed), so a test can
    /// leave a node with a lagging membership view.
    pub advertise_rewrite_skip_wait: bool,
    /// How long a restart whose `node.json` address differs from its
    /// membership's waits for the leader to catch it up before refusing
    /// (default [`ADVERTISE_CATCHUP`]).
    pub advertise_catchup_ms: Option<u64>,
    /// Hold every received `AppendEntries` that carries entries for this
    /// long before handing it to Raft (a slow link or disk, longer than
    /// the leader's heartbeat timeout). Heartbeats are not delayed.
    pub delay_append_entries_ms: Option<u64>,
    /// The default deadline of a request this node forwards to the leader
    /// (when the client sent none) instead of `forward::FORWARD_*_TIMEOUT`.
    pub forward_timeout_ms: Option<u64>,
    /// A `TransferLeader` holds its slot (writes refused, heartbeats on)
    /// this long before it starts, so a test can act while one runs.
    pub transfer_hold_ms: Option<u64>,
    /// Every write proposal, once counted as in flight, waits this long
    /// before it reaches Raft, so a test can start a `TransferLeader`
    /// while a write is in flight (the transfer's drain).
    pub hold_proposal_ms: Option<u64>,
    /// Answer `Search` and `SearchSymbols` without `name_pos`, as a server
    /// from before ADR 0010 D3 does, so the client's fallback to the span
    /// start can be tested end to end.
    pub omit_name_pos: bool,
}

impl ServeConfig {
    /// `--db` mode (stage A).
    pub fn new(db: impl Into<PathBuf>, listen: SocketAddr) -> Self {
        Self {
            db: db.into(),
            data_dir: None,
            init: InitMode::Restart,
            listen,
            node_id: None,
            advertise: None,
            update_advertise: None,
            update_advertise_timeout: crate::advertise::DEFAULT_UPDATE_ADVERTISE_TIMEOUT,
            raft: None,
            min_free_disk: 0,
            free_space_probe: None,
            fault_plan: None,
            append_observer: None,
            cache_bytes: None,
            snapshot_max_age: Duration::from_secs(15 * 60),
            snapshot_stall_warn: crate::raft::build_stall::DEFAULT_SNAPSHOT_STALL_WARN,
            shutdown_grace: Duration::from_secs(30),
            sysinfo: None,
            testing: TestingHooks::default(),
            storage_backend: None,
            log_backend: None,
            install_gate: None,
            metrics_listen: None,
            mcp: None,
            ready_max_lag: crate::DEFAULT_READY_MAX_LAG,
            testing_apply_gate: None,
            testing_start_compaction_gate: None,
            testing_snapshot_build_hook: None,
            testing_install_hook: None,
            backup: None,
            snapshot_mode: None,
            restore_allow_extractor_mismatch: false,
            restore_s3: crate::backup::S3Options::default(),
            worker_threads: None,
            otlp_metrics: None,
            auth: crate::auth::AuthConfig::default(),
            insecure_transport: false,
            tls: None,
        }
    }

    /// `--data-dir` mode (stage B) with `init` and `node_id`.
    pub fn for_data_dir(
        dir: impl Into<PathBuf>,
        listen: SocketAddr,
        init: InitMode,
        node_id: Option<u64>,
    ) -> Self {
        let mut c = Self::new(PathBuf::new(), listen);
        c.data_dir = Some(dir.into());
        c.init = init;
        c.node_id = node_id;
        c
    }
}

impl std::fmt::Debug for ServeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeConfig")
            .field("db", &self.db)
            .field("data_dir", &self.data_dir)
            .field("init", &self.init)
            .field("listen", &self.listen)
            .field("node_id", &self.node_id)
            .field("advertise", &self.advertise)
            .field("update_advertise", &self.update_advertise)
            .field("raft", &self.raft)
            .field("min_free_disk", &self.min_free_disk)
            .field("cache_bytes", &self.cache_bytes)
            .field("snapshot_max_age", &self.snapshot_max_age)
            .field("snapshot_stall_warn", &self.snapshot_stall_warn)
            .field("shutdown_grace", &self.shutdown_grace)
            .field("sysinfo", &self.sysinfo.is_some())
            .field("testing", &self.testing)
            .field("metrics_listen", &self.metrics_listen)
            .field("mcp", &self.mcp)
            .field("ready_max_lag", &self.ready_max_lag)
            .field("backup", &self.backup)
            .field("snapshot_mode", &self.snapshot_mode)
            .field(
                "restore_allow_extractor_mismatch",
                &self.restore_allow_extractor_mismatch,
            )
            .field("restore_s3", &self.restore_s3)
            .field("worker_threads", &self.worker_threads)
            .field("otlp_metrics", &self.otlp_metrics.is_some())
            .field("auth", &self.auth)
            .field("insecure_transport", &self.insecure_transport)
            .field("tls", &self.tls)
            .finish()
    }
}

/// What a server's snapshot builds make (ADR 0014, `serve
/// --snapshot-mode`), from what was asked for (`requested`, `None`: the
/// default), whether it is a `--data-dir` node and its `--backup-on` (when
/// it has a `--backup-url`):
///
/// * a `--data-dir` node makes copies (a follower is sent one); asking it
///   for references is refused;
/// * a `--db` server with a backup per build (`--backup-url` with
///   `--backup-on leader` or `all`) makes copies by default, and asking it
///   for references is refused: each build's upload needs a copy (`cluster
///   snapshot --upload` and `--out` make one on demand in either mode);
/// * any other `--db` server makes references by default.
///
/// The CLI resolves the mode with this too, to default `--log-keep-entries`
/// to 0 for references (a cluster of one has no follower to keep log
/// entries for).
pub fn resolve_snapshot_mode(
    requested: Option<SnapshotMode>,
    data_dir: bool,
    backup_on: Option<crate::backup::BackupOn>,
) -> Result<SnapshotMode, String> {
    use crate::backup::BackupOn;
    let per_build_backups = matches!(backup_on, Some(BackupOn::Leader | BackupOn::All));
    match requested {
        Some(SnapshotMode::Copy) => Ok(SnapshotMode::Copy),
        None if data_dir || per_build_backups => Ok(SnapshotMode::Copy),
        None => Ok(SnapshotMode::Reference),
        Some(SnapshotMode::Reference) if data_dir => Err(
            "--snapshot-mode reference needs --db: a --data-dir node may send its snapshot to a \
             follower, which needs a copy (reference snapshots are for a single-node --db \
             server)"
                .into(),
        ),
        Some(SnapshotMode::Reference) if per_build_backups => Err(
            "--snapshot-mode reference cannot back up every snapshot (--backup-url with \
             --backup-on leader or all): a reference has no data to upload. Use --snapshot-mode \
             copy, or --backup-on none and `cluster snapshot --upload`, which uploads a copy \
             made on demand"
                .into(),
        ),
        Some(SnapshotMode::Reference) => Ok(SnapshotMode::Reference),
    }
}

/// The start-up warning of a server making reference snapshots (ADR 0014,
/// required by the owner when accepting it): the risks, once, at warn.
/// Reference mode keeps no independent local copy of the store: the
/// snapshot is metadata pointing at the live store, and the Raft log is
/// purged up to it (`log_keep_entries` 0 by default), so the log entries
/// that would otherwise let an operator check or replay recent writes
/// before a backup are gone, and a damaged store file has no local copy or
/// log to recover from. Stronger (a separate message) when no backup
/// location is configured. Messages are constant (ADR 0009 D9); the
/// values are fields, and the backup URL itself is not logged.
pub fn warn_reference_mode(
    mode: SnapshotMode,
    settings: &RaftSettings,
    backup: Option<&crate::backup::BackupConfig>,
) {
    if mode != SnapshotMode::Reference {
        return;
    }
    // A reference server with a backup location backs up with
    // `--backup-on none` (`resolve_snapshot_mode` refuses references with a
    // backup per build), so `--backup-on` is not worth a field.
    let backup_configured = backup.is_some();
    if backup_configured {
        tracing::warn!(
            mode = %mode,
            log_keep_entries = settings.log_keep_entries,
            backup_configured,
            "reference snapshots: no independent local copy of the store is kept (the \
             snapshot is metadata pointing at the live store) and the Raft log is purged up to \
             it, so recent writes cannot be checked or replayed from the log before a backup, \
             and a damaged store file has no local copy or log to recover from; take backups \
             regularly (cluster snapshot --upload or --out), or use --snapshot-mode copy (or \
             serve --data-dir for a real server)"
        );
    } else {
        tracing::warn!(
            mode = %mode,
            log_keep_entries = settings.log_keep_entries,
            backup_configured,
            "reference snapshots WITHOUT ANY BACKUP LOCATION: no independent local copy of the \
             store is kept (the snapshot is metadata pointing at the live store) and the Raft \
             log is purged up to it, so recent writes cannot be checked or replayed from the \
             log before a backup, and if the store file is damaged there is nothing local to \
             recover from and no backup either; take backups (cluster snapshot --out, or \
             --backup-url, which switches a --db server to copy snapshots and backs up every \
             build), or use --snapshot-mode copy (or serve --data-dir for a real server)"
        );
    }
}

/// Asks a running server to stop; cloneable, usable from any task.
#[derive(Clone, Default)]
pub struct ShutdownHandle {
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl ShutdownHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn trigger(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_triggered(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    pub async fn wait(&self) {
        loop {
            if self.is_triggered() {
                return;
            }
            let notified = self.notify.notified();
            if self.is_triggered() {
                return;
            }
            notified.await;
        }
    }
}

/// A started server.
pub struct Running {
    /// The address actually bound (a port-0 config gets the real port).
    pub addr: SocketAddr,
    /// Where `/metrics` is served (`--metrics-listen`), as bound.
    pub metrics_addr: Option<SocketAddr>,
    /// Where the MCP endpoint listens (`--mcp-listen`), as bound; `None`:
    /// off. The endpoint is `http://<mcp_addr>/mcp`.
    pub mcp_addr: Option<SocketAddr>,
    shutdown: ShutdownHandle,
    task: tokio::task::JoinHandle<Result<(), StoreError>>,
    pub slot: Arc<StoreSlot>,
    pub raft: RaftNode,
    /// Where this node keeps its files.
    pub paths: NodePaths,
    /// The cluster id as this node knows it.
    pub identity: Arc<ClusterIdentity>,
    /// The backup uploader (`--backup-url`).
    pub backup: Option<crate::backup::Backup>,
    /// The services' shared context (the metrics golden test renders it).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) ctx: Arc<Ctx>,
}

impl Running {
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        self.shutdown.clone()
    }

    /// The node's auth state (ADR 0012): tests reload it with
    /// [`Auth::reload_now`](crate::auth::Auth::reload_now) and read its
    /// refusal counters.
    pub fn auth(&self) -> Arc<crate::auth::Auth> {
        Arc::clone(&self.ctx.auth)
    }

    /// Every metric family this node exports, read now (what `/metrics`
    /// and OTLP export).
    pub fn metrics_snapshot(&self) -> crate::observe::MetricsSnapshot {
        crate::observe::snapshot(&self.ctx)
    }

    /// The worker threads of the runtime the caller is on (what
    /// `--worker-threads`, `TOKIO_WORKER_THREADS` or the CPU count gave to
    /// [`run_blocking`]'s runtime, where `on_ready` runs); 0 outside one.
    pub fn worker_threads(&self) -> usize {
        tokio::runtime::Handle::try_current()
            .map(|h| h.metrics().num_workers())
            .unwrap_or(0)
    }

    /// Ask it to stop (returns at once; [`wait`](Self::wait) for the end).
    pub fn shutdown(&self) {
        self.shutdown.trigger();
    }

    /// Wait until the server has stopped and everything is closed.
    pub async fn wait(self) -> Result<(), StoreError> {
        self.task
            .await
            .map_err(|e| StoreError::Storage(format!("server task: {e}")))?
    }
}

fn io_err(what: &str, e: std::io::Error) -> StoreError {
    StoreError::Storage(format!("{what}: {e}"))
}

/// Resolve the node's files and start plan; refuses every inconsistent
/// combination before anything is written.
fn resolve(cfg: &ServeConfig) -> Result<(NodePaths, Option<paths::StartPlan>), StoreError> {
    match &cfg.data_dir {
        Some(dir) => {
            if !cfg.db.as_os_str().is_empty() {
                return Err(StoreError::Rejected(
                    "--data-dir and --db cannot be used together".into(),
                ));
            }
            let p = NodePaths::for_data_dir(dir);
            let plan = paths::plan(&p, &cfg.init, cfg.node_id)?;
            Ok((p, Some(plan)))
        }
        None => Ok((NodePaths::for_db(&cfg.db), None)),
    }
}

/// Start a server on the current tokio runtime.
pub async fn start(
    mut cfg: ServeConfig,
    extractors: Vec<Arc<dyn Extractor>>,
) -> Result<Running, StoreError> {
    if cfg.testing != TestingHooks::default() || cfg.testing_apply_gate.is_some() {
        eprintln!("memory-graph serve: WARNING: test-only fault injection hooks are active");
        tracing::warn!(
            hooks = ?cfg.testing,
            apply_gate = cfg.testing_apply_gate.is_some(),
            "test-only fault injection hooks are active"
        );
    }
    // ADR 0012: the token and secret files are read (and refused on any
    // problem) and the transport guard checked before anything else, so a
    // misconfigured node never talks to its peers.
    // ADR 0016: the TLS files are read and checked (D2) before anything is
    // bound, and an advertised address's scheme must agree with the mode
    // (D4); every refusal is `StoreError::Tls` (exit 10).
    let clustered = cfg.data_dir.is_some()
        || matches!(cfg.init, InitMode::Join(_) | InitMode::BootstrapOrJoin(_));
    let tls = match &cfg.tls {
        Some(t) => Some(crate::tls::NodeTls::load(t, clustered)?),
        None => None,
    };
    settle_advertise_schemes(&mut cfg)?;
    let auth = crate::auth::Auth::load_with_tls(&cfg.auth, cfg.data_dir.is_some(), tls)?;
    check_transport(&cfg, auth.enabled())?;
    // `--mcp-listen` (ADR 0005 D4): loopback unless allowed, refused before
    // any port is opened.
    if let Some(m) = &cfg.mcp {
        crate::mcp::check_bind(m)?;
    }
    // `--bootstrap-or-join` becomes a bootstrap or a join first (ordinal
    // 0 on an empty directory asks its siblings; a lost volume must not
    // create a second cluster).
    if let (InitMode::BootstrapOrJoin(spec), Some(dir)) = (&cfg.init, &cfg.data_dir) {
        cfg.init = crate::join::resolve_bootstrap_or_join(
            spec,
            dir,
            cfg.node_id,
            cfg.advertise.as_deref(),
            &auth,
        )
        .await?;
    }
    let hash = extractors_hash(&extractors);
    let (paths, plan) = resolve(&cfg)?;
    // A bad --backup-url (or s3:// endpoint, region or credentials) is
    // refused before anything is written. Opening a sink sends nothing.
    if let Some(b) = &cfg.backup {
        if b.sink.is_none() {
            drop(
                b.open_sink()
                    .map_err(|e| StoreError::Rejected(format!("--backup-url {e}")))?,
            );
        }
    }
    // `--update-advertise` moves a member: refused before anything is
    // opened or written for a node that is not one.
    if cfg.update_advertise.is_some() {
        match &plan {
            None => {
                return Err(StoreError::Rejected(
                    "--update-advertise needs --data-dir (a --db server is a cluster of one; \
                     its address is --advertise)"
                        .into(),
                ))
            }
            Some(p) if p.existing.is_none() => {
                return Err(StoreError::Rejected(
                    "--update-advertise changes the address of a node that already belongs \
                     to a cluster; this data directory is new (use --advertise)"
                        .into(),
                ))
            }
            Some(_) => {}
        }
    }
    if let Some(r) = &cfg.raft {
        r.validate(paths.data_dir.is_some())
            .map_err(|e| StoreError::Rejected(format!("Raft settings: {e}")))?;
    }
    let snapshot_mode = resolve_snapshot_mode(
        cfg.snapshot_mode,
        paths.data_dir.is_some(),
        cfg.backup.as_ref().map(|b| b.on),
    )
    .map_err(StoreError::Rejected)?;
    let node_id = match &plan {
        Some(p) => p.node_id,
        None => cfg.node_id.unwrap_or(1),
    };
    // `--join` on a directory that already belongs to a cluster is a
    // restart, but not into another cluster: refused before anything is
    // opened (ADR 0004 D6).
    if let (InitMode::Join(spec), Some(p)) = (&cfg.init, &plan) {
        if let Some(mine) = p.existing.as_ref().and_then(|j| j.cluster_id.as_deref()) {
            crate::join::check_peer_cluster(&spec.peer, mine, &auth).await?;
        }
    }
    // Bind before anything is written: a port in use must not leave a store
    // behind (the next start would find a store and no node.json). A store
    // held by another server is still refused below, by redb's lock.
    let listener = TcpListener::bind(cfg.listen)
        .await
        .map_err(|e| io_err(&format!("cannot listen on {}", cfg.listen), e))?;
    let addr = listener
        .local_addr()
        .map_err(|e| io_err("local address", e))?;
    let metrics_listener = match cfg.metrics_listen {
        Some(m) => Some(
            TcpListener::bind(m)
                .await
                .map_err(|e| io_err(&format!("cannot listen on {m} (--metrics-listen)"), e))?,
        ),
        None => None,
    };
    let metrics_addr = match &metrics_listener {
        Some(l) => Some(
            l.local_addr()
                .map_err(|e| io_err("metrics local address", e))?,
        ),
        None => None,
    };
    // `--mcp-listen`: checked above, bound before anything is written like
    // the other listeners.
    let mcp_listener = match &cfg.mcp {
        Some(m) => {
            let l = TcpListener::bind(m.listen)
                .await
                .map_err(|e| io_err(&format!("cannot listen on {} (--mcp-listen)", m.listen), e))?;
            let bound = l.local_addr().map_err(|e| io_err("MCP local address", e))?;
            crate::mcp::warn_at_start(m, bound);
            Some((l, bound))
        }
        None => None,
    };
    let mcp_addr = mcp_listener.as_ref().map(|(_, a)| *a);
    if let Some(dir) = &paths.data_dir {
        std::fs::create_dir_all(dir)
            .map_err(|e| io_err(&format!("creating `{}`", dir.display()), e))?;
    }
    if let Some(snap) = plan.as_ref().and_then(|p| p.restore.as_deref()) {
        let checks = crate::backup::restore::RestoreChecks {
            extractors_hash: hash.clone(),
            allow_extractor_mismatch: cfg.restore_allow_extractor_mismatch,
            min_free_disk: cfg.min_free_disk,
            probe: Some(cfg.free_space_probe.clone().unwrap_or_else(system_probe)),
        };
        let s = snap.to_string_lossy().into_owned();
        if crate::backup::is_url(&s) {
            // Blocking (the s3:// client refuses to run on this runtime).
            let store = paths.store.clone();
            let s3 = cfg.restore_s3.clone();
            crate::backup::off_runtime("--restore", move || {
                crate::backup::restore::restore_from_url(&s, &store, &checks, &s3)
            })
            .await
            .map_err(StoreError::Storage)??;
        } else {
            crate::backup::restore::restore_from_path(snap, &paths.store, &checks)?;
        }
    }
    if plan.as_ref().is_some_and(|p| p.overwrite) {
        let to = paths::move_aside(&paths)?;
        tracing::warn!(
            data_dir = %paths.data_dir.as_deref().unwrap_or(Path::new("")).display(),
            to = %to.display(),
            "WARNING: --accept-snapshot-overwrite: the store and Raft log found in the data \
             directory (no node.json) were moved aside; this node joins empty and catches up \
             from the leader"
        );
    }
    let store_existed = cfg.storage_backend.is_some() || paths.store.exists();
    let log_probe = match &cfg.storage_backend {
        Some(_) => None,
        None => Some(RedbLogStore::probe(&paths.log)?),
    };
    // A lost store is refused before opening one would create it (and
    // make the next start look consistent).
    if let (Some(probe), Some(p)) = (log_probe, &plan) {
        if p.existing.is_some() && !store_existed {
            paths::check_log_and_store(
                paths.data_dir.as_deref().unwrap_or(Path::new("")),
                probe,
                false,
                0,
            )?;
        }
    }
    // redb's exclusive lock is the ownership check (`Locked` for a second
    // server on the same file); everything else follows.
    let slot = StoreSlot::open_with(
        &paths.store,
        extractors,
        cfg.cache_bytes,
        cfg.snapshot_max_age,
        cfg.storage_backend.clone(),
    )?;
    slot.set_install_gate(cfg.install_gate.clone());
    if let Some(at) = cfg.testing.fail_in_apply_txn {
        slot.set_marked_commit_hook(Some(Arc::new(move |m: &graph_store::RaftMarker| {
            if m.index == at {
                tracing::warn!(index = at, "testing: failpoint in the apply transaction");
                Err(StoreError::Storage(format!(
                    "testing: failpoint in the transaction applying entry {at}"
                )))
            } else {
                Ok(())
            }
        })));
    }
    let mut initialize = plan.is_none();
    // `--update-advertise` on a restart whose address differs: the new
    // address, and node.json as it is until the cluster recorded it.
    let mut moved: Option<(PathBuf, NodeJson)> = None;
    let (identity, advertise) = match (&plan, &paths.node_json) {
        (Some(plan), Some(json_path)) => {
            let (json, advertise) = match &plan.existing {
                Some(found) => {
                    if let Some(a) = &cfg.advertise {
                        if a != &found.advertise {
                            return Err(StoreError::Rejected(format!(
                                "--advertise {a} differs from {} recorded in `{}`; to move \
                                 this node to a new address, restart it with \
                                 --update-advertise {a} (instead of --advertise)",
                                found.advertise,
                                json_path.display()
                            )));
                        }
                    }
                    let advertise = match &cfg.update_advertise {
                        Some(a) if a != &found.advertise => {
                            if found.cluster_id.is_none() {
                                return Err(StoreError::Rejected(format!(
                                    "--update-advertise {a}: this node never joined its \
                                     cluster (no cluster id in `{}`), so no member knows its \
                                     address; start it with --join again",
                                    json_path.display()
                                )));
                            }
                            tracing::warn!(
                                from = %found.advertise,
                                to = %a,
                                "--update-advertise: moving this node to a new address"
                            );
                            let mut json = found.clone();
                            json.advertise = a.clone();
                            moved = Some((json_path.clone(), json));
                            a.clone()
                        }
                        Some(a) => {
                            tracing::info!(
                                addr = %a,
                                "--update-advertise: already the recorded address; nothing to do"
                            );
                            found.advertise.clone()
                        }
                        None => found.advertise.clone(),
                    };
                    // The log and the store must agree before the node
                    // takes part in any election (QA: a lost raft.redb
                    // would let it vote twice in a term).
                    if let Some(probe) = log_probe {
                        let marker = slot.with_store(|s| s.raft_marker())?.map_or(0, |m| m.index);
                        paths::check_log_and_store(
                            paths.data_dir.as_deref().unwrap_or(Path::new("")),
                            probe,
                            store_existed,
                            marker,
                        )?;
                    }
                    initialize = found.bootstrapped;
                    (found.clone(), advertise)
                }
                None => {
                    let advertise = cfg
                        .advertise
                        .clone()
                        .unwrap_or_else(|| paths::default_advertise(addr));
                    let cluster_id = plan.bootstrap.then(paths::mint_cluster_id);
                    let json = NodeJson {
                        node_id,
                        cluster_id: cluster_id.clone(),
                        advertise: advertise.clone(),
                        binary_version: crate::SERVER_VERSION.into(),
                        protocol_version: graph_proto::PROTOCOL_VERSION,
                        store_format_version: graph_store::SCHEMA_VERSION,
                        extractors_hash: hash.clone(),
                        created: paths::now_secs(),
                        bootstrapped: plan.bootstrap,
                    };
                    json.write(json_path)?;
                    if cfg.testing.fail_after_node_json {
                        return Err(StoreError::Storage(
                            "testing: failpoint after writing node.json, before the Raft \
                             node is initialized"
                                .into(),
                        ));
                    }
                    initialize = plan.bootstrap;
                    if let Some(id) = &cluster_id {
                        tracing::warn!(
                            cluster_id = %id,
                            node_id,
                            data_dir = %paths.data_dir.as_deref().unwrap_or(Path::new("")).display(),
                            "WARNING: --bootstrap created a NEW cluster; nodes of any other \
                             cluster will refuse it"
                        );
                    }
                    (json, advertise)
                }
            };
            (
                Arc::new(ClusterIdentity::for_node(json_path, json)),
                advertise,
            )
        }
        _ => (
            Arc::new(ClusterIdentity::fixed("standalone")),
            cfg.advertise.clone().unwrap_or_else(|| addr.to_string()),
        ),
    };
    // Decided now, not when it is time to join: by then a message meant for a
    // removed member with this node id may have set the cluster id.
    let first_join = identity.get().is_none();
    let lock = LockFile::create_at(&paths.lock, &addr.to_string())
        .map_err(|e| io_err("LOCK sidecar", e))?;
    // The store is open, so it exists and this process owns it; and nothing
    // measured the free space yet.
    crate::raft::snapshot_dir::remove_install_leftovers(&paths.store);
    if paths.data_dir.is_some() {
        crate::raft::snapshot_dir::report_old_store(&paths.store);
    }
    let snapshots = Arc::new(SnapshotDir::open_with_mode(
        &paths.snapshots_dir,
        &hash,
        snapshot_mode,
    )?);
    snapshots.set_build_hook(cfg.testing_snapshot_build_hook.clone());
    snapshots.set_install_hook(cfg.testing_install_hook.clone());
    let mode_reason = if cfg.snapshot_mode.is_some() {
        "--snapshot-mode"
    } else if paths.data_dir.is_some() {
        "the --data-dir default (a follower may be sent a copy)"
    } else if snapshot_mode == SnapshotMode::Copy {
        "the --db default with --backup-url and --backup-on leader or all (--backup-on \
         defaults to leader): each build is uploaded, which needs a copy"
    } else {
        "the --db default"
    };
    tracing::info!(
        mode = %snapshot_mode,
        reason = mode_reason,
        dir = %paths.snapshots_dir.display(),
        "snapshot mode"
    );
    snapshots.set_stall_warn(cfg.snapshot_stall_warn);
    tracing::info!(
        snapshot_stall_warn_s = cfg.snapshot_stall_warn.as_secs(),
        "snapshot builds without progress for snapshot_stall_warn_s are warned about \
         (0: the check is off)"
    );
    let guard_dir = match &paths.data_dir {
        Some(d) => d.clone(),
        None => paths
            .store
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf),
    };
    let disk = DiskGuard::new(
        cfg.min_free_disk,
        cfg.free_space_probe.clone().unwrap_or_else(system_probe),
        &guard_dir,
        &paths.store,
        &paths.log,
    );
    let settings = cfg.raft.unwrap_or(if paths.data_dir.is_some() {
        RaftSettings::cluster()
    } else if snapshot_mode == SnapshotMode::Reference {
        // ADR 0014: no follower to keep log entries for below a reference.
        RaftSettings::standalone_reference()
    } else {
        RaftSettings::standalone()
    });
    tracing::info!(
        mode = %snapshot_mode,
        snapshot_log_entries = settings.snapshot_log_entries,
        snapshot_log_bytes = settings.snapshot_log_bytes,
        snapshot_log_percent = settings.snapshot_log_percent,
        log_keep_entries = settings.log_keep_entries,
        "snapshot policy"
    );
    warn_reference_mode(snapshot_mode, &settings, cfg.backup.as_ref());
    let obs = crate::observe::Observability::new();
    // Before the Raft core runs (nothing appends, so nothing stalls): shrink
    // a log file a past purge left mostly empty, however large its live
    // part (issues #330, #331). Health answers NOT_SERVING meanwhile.
    let listener = if cfg.storage_backend.is_none() {
        compact_log_at_start(
            &paths.log,
            listener,
            cfg.testing_start_compaction_gate.clone(),
            auth.tls().cloned(),
        )
        .await
    } else {
        listener
    };
    let mut raft = RaftNode::start(NodeStart {
        node_id,
        advertise: advertise.clone(),
        slot: Arc::clone(&slot),
        log_path: paths.log.clone(),
        snapshots: Arc::clone(&snapshots),
        identity: Arc::clone(&identity),
        // `--db` mode initializes a one-member cluster on first start
        // (stage A); `--data-dir` only a node that minted its cluster
        // (`bootstrapped` in node.json: `--bootstrap` on an empty dir),
        // also on a later start if a crash came before the initialization
        // (guarded by `is_initialized`, so a no-op once it happened).
        initialize,
        storage_backend: cfg.log_backend.clone().or(cfg.storage_backend.clone()),
        extractors_hash: hash.clone(),
        settings,
        disk,
        faults: cfg.fault_plan.clone(),
        failpoints: SmFailpoints {
            fail_before_apply: cfg.testing.fail_before_apply,
        },
        append_observer: cfg.append_observer.clone(),
        obs: Arc::clone(&obs),
        testing_apply_gate: cfg.testing_apply_gate.clone(),
        auth: Arc::clone(&auth),
        // `--db` is a cluster of one (ADR 0014: no membership change).
        single_node: paths.data_dir.is_none(),
    })
    .await?;
    // A restart that keeps node.json's address (no move asked for): the
    // membership this node loaded must list it there too. They differ after
    // a `--update-advertise` that stopped between the cluster committing the
    // new address and node.json being rewritten; serving at the old address
    // would then leave the leader replicating to the new one. Refused, with
    // the flag that finishes the move (ADR 0004 Q3, docs/deploy/data-dir.md).
    // Checked once serving (below): a log that is merely behind gets a
    // bounded wait to catch up from the leader first.
    let check_address = moved.is_none() && plan.as_ref().is_some_and(|p| p.existing.is_some());
    raft.withhold_leader = cfg.testing.withhold_leader;
    raft.hold_proposal = cfg.testing.hold_proposal_ms.map(Duration::from_millis);
    // Backups (ADR 0006): each new snapshot build hands the uploader a job
    // and returns; the uploader decides by the leadership at that moment.
    let backup = match &cfg.backup {
        Some(b) => {
            let backup = crate::backup::Backup::start(b.clone(), Arc::clone(&identity))
                .map_err(|e| StoreError::Rejected(format!("--backup-url {e}")))?;
            // The metrics channel, not the Raft handle: the hook lives in
            // the snapshot directory, which the Raft node owns.
            let rx = raft.raft.metrics();
            let withhold = raft.withhold_leader;
            backup.set_is_leader(Box::new(move || {
                let m = rx.borrow();
                !withhold
                    && m.state == openraft::ServerState::Leader
                    && m.current_leader == Some(node_id)
            }));
            // Only copies are reported as builds: a reference has nothing to
            // upload (ADR 0014; `resolve_snapshot_mode` refuses references
            // with a backup per build).
            if snapshot_mode == SnapshotMode::Copy {
                let hook = backup.clone();
                snapshots.set_on_built(Some(Arc::new(move |side, path| {
                    hook.snapshot_built(side, path)
                })));
            }
            Some(backup)
        }
        None => None,
    };
    let shutdown = ShutdownHandle::new();
    let ctx = Arc::new(Ctx {
        slot: Arc::clone(&slot),
        raft: raft.clone(),
        info: ServerInfo {
            node_id,
            identity: Arc::clone(&identity),
            extractors_hash: hash,
            db_path: paths.store.display().to_string(),
            listen_addr: addr.to_string(),
            started: Instant::now(),
            hello_protocol_version: cfg
                .testing
                .hello_protocol_version
                .unwrap_or(graph_proto::PROTOCOL_VERSION),
            capabilities: [
                (
                    graph_store::CAPABILITY_SYMBOL_INFIX,
                    cfg.testing.without_symbol_infix,
                ),
                (graph_store::CAPABILITY_DELETE, cfg.testing.without_delete),
                (
                    graph_store::CAPABILITY_INDEXED_REVISION,
                    cfg.testing.without_indexed_revision,
                ),
            ]
            .into_iter()
            .filter(|(_, off)| !off)
            .map(|(c, _)| c.to_string())
            .collect(),
            data_dir: paths
                .data_dir
                .as_ref()
                .map(|d| d.display().to_string())
                .unwrap_or_default(),
            advertise,
            mcp_addr,
        },
        shutdown: shutdown.clone(),
        sysinfo: cfg.sysinfo.clone(),
        stall_writes_after: cfg.testing.stall_writes_after,
        transfer_hold: cfg.testing.transfer_hold_ms.map(Duration::from_millis),
        omit_name_pos: cfg.testing.omit_name_pos,
        writes_proposed: std::sync::atomic::AtomicUsize::new(0),
        fwd: crate::forward::Forwarder::new(node_id, cfg.fault_plan.clone())
            .with_default_timeout(cfg.testing.forward_timeout_ms.map(Duration::from_millis))
            .with_auth(Arc::clone(&auth)),
        auto_promoting: std::sync::Mutex::new(std::collections::BTreeSet::new()),
        last_elect: std::sync::Mutex::new(None),
        backup: backup.clone(),
        auth: Arc::clone(&auth),
    });
    auth.spawn_reloader(shutdown.clone());
    if auth.policies_on() {
        // ADR 0013 D1 (Q8): an org whose name holds `/` cannot be named by
        // a `Repo::` policy (the id splits at the first `/`).
        let orgs = slot.with_store_read(|s| graph_store::StoreRead::describe(s, None, None));
        if let Ok(rows) = orgs {
            let mut seen = std::collections::BTreeSet::new();
            for r in rows.iter().filter(|r| r.org.contains('/')) {
                if seen.insert(r.org.clone()) {
                    tracing::warn!(
                        org = %r.org,
                        "auth policies: this org's name contains `/`; a `Repo::` policy cannot \
                         address its repos (grant it through `Org::` or an unconstrained \
                         resource)"
                    );
                }
            }
        }
    }
    if let Some(otlp) = &cfg.otlp_metrics {
        // A weak link: the exporter must not keep a stopped node alive.
        let node = Arc::downgrade(&ctx);
        let recorders = otlp.attach(Box::new(move || {
            node.upgrade().map(|ctx| crate::observe::snapshot(&ctx))
        }));
        ctx.auth.set_otlp(recorders.clone());
        ctx.raft.obs.set_otlp(recorders);
    }

    // Health (D10): "" is SERVING once the store is open (now);
    // `memory-graph.ready` follows the known leader.
    let (reporter, health) = tonic_health::server::health_reporter();
    reporter
        .set_service_status("", ServingStatus::Serving)
        .await;
    {
        // Shutdown step 1: the moment shutdown starts, both health names
        // go NOT_SERVING (load balancers stop routing here during the
        // drain), before anything else is torn down.
        // A running snapshot build is cancelled at the same moment (issue
        // #337), not after the drain: a `cluster snapshot` waiting on it
        // would otherwise hold the drain open until the copy ends. The
        // waiter then answers "cancelled" at once.
        let reporter = reporter.clone();
        let shutdown = shutdown.clone();
        let snapshots = Arc::clone(&snapshots);
        tokio::spawn(async move {
            shutdown.wait().await;
            snapshots.shut_down();
            mark_not_serving(&reporter).await;
        });
    }
    {
        let reporter = reporter.clone();
        let shutdown = shutdown.clone();
        let mut rx = raft.raft.metrics();
        let raft_for_health = raft.clone();
        let max_lag = cfg.ready_max_lag;
        let silence = crate::observe::leader_silence_limit(settings.election_max_ms);
        // A follower re-checks at least this often: the time since a
        // leader last reached it grows without any event.
        let recheck = (silence / 4).min(Duration::from_secs(1));
        tokio::spawn(async move {
            let mut last = None;
            loop {
                if shutdown.is_triggered() {
                    return;
                }
                let (ready, leads, stopped) = {
                    let m = rx.borrow_and_update();
                    let leads = m.state == openraft::ServerState::Leader
                        && m.current_leader == Some(raft_for_health.node_id);
                    // `Some(None)`: stopped normally (`Fatal::Stopped`).
                    let stopped = m.running_state.is_err().then(|| core_stop_reason(&m));
                    (
                        raft_ready(&raft_for_health, &m, max_lag, silence),
                        leads,
                        stopped,
                    )
                };
                if let Some(fault) = stopped {
                    // Issue #443: the Raft core stopped on an error (an
                    // I/O-class apply error, a failpoint): this node no
                    // longer applies or replicates, so neither name may
                    // answer SERVING. `serve` exits on it
                    // (`run_blocking_with`); a restart replays the log.
                    if let (Some(why), false) = (fault, shutdown.is_triggered()) {
                        tracing::error!(error = %why, "raft core stopped; health is NOT_SERVING");
                    }
                    mark_not_serving(&reporter).await;
                    return;
                }
                // Only a change is reported: tonic-health notifies every
                // watcher on each update, even an unchanged one (issue
                // #205: an idle server must not wake for nothing).
                if last != Some(ready) {
                    tracing::info!(ready, max_lag, "readiness changed");
                    last = Some(ready);
                    reporter
                        .set_service_status(
                            READY_SERVICE,
                            if ready {
                                ServingStatus::Serving
                            } else {
                                ServingStatus::NotServing
                            },
                        )
                        .await;
                }
                if shutdown.is_triggered() {
                    // Raced the shutdown watcher: never leave SERVING behind.
                    mark_not_serving(&reporter).await;
                    return;
                }
                // Applied index and leadership come with the Raft
                // metrics; the leader's committed index with its
                // heartbeats (noted by the Raft service). A leader is
                // ready for as long as it leads, so only a follower needs
                // the timer (the `withhold_leader` test hook's leader is
                // not ready for as long as it leads: no timer either).
                tokio::select! {
                    r = rx.changed() => if r.is_err() {
                        // The Raft node is gone (a shutdown, or its core
                        // ended): never leave SERVING behind.
                        mark_not_serving(&reporter).await;
                        return;
                    },
                    _ = raft_for_health.obs.leader_commit_changed() => {}
                    _ = shutdown.wait() => {}
                    // The leader's silence, and a backstop for a change
                    // noted between the check and the wait
                    // (`Notify::notify_waiters` keeps no permit).
                    _ = tokio::time::sleep(recheck), if !leads => {}
                }
            }
        });
    }
    tokio::spawn(SnapshotTable::reaper(Arc::downgrade(&slot)));

    if let Some(l) = metrics_listener {
        tokio::spawn(crate::observe::serve_metrics(
            l,
            Arc::clone(&ctx),
            shutdown.clone(),
        ));
    }

    if let (Some((l, _)), Some(mut m)) = (mcp_listener, cfg.mcp.clone()) {
        // The write tools never index this node's own files.
        m.excluded = [
            paths.data_dir.clone(),
            Some(paths.store.clone()),
            Some(paths.log.clone()),
            Some(paths.snapshots_dir.clone()),
            paths.node_json.clone(),
            Some(paths.lock.clone()),
        ]
        .into_iter()
        .flatten()
        .collect();
        tokio::spawn(crate::mcp::serve(l, m, Arc::clone(&ctx), shutdown.clone()));
    }

    let no_limit = usize::MAX;
    let router = tonic::transport::Server::builder()
        .layer(
            crate::observe::RpcLayer::new(Arc::clone(&obs))
                .with_server_address(&ctx.info.advertise),
        )
        // Inside the RPC layer (a refusal is counted and spanned like any
        // answer), outside every service (before the version check).
        .layer(crate::auth::AuthLayer::new(Arc::clone(&auth)))
        .add_service(health)
        .add_service(InterceptedService::new(
            StoreServer::new(StoreService {
                ctx: Arc::clone(&ctx),
            })
            .max_decoding_message_size(no_limit)
            .max_encoding_message_size(no_limit),
            CheckVersion,
        ))
        .add_service(InterceptedService::new(
            WriteServer::new(WriteService {
                ctx: Arc::clone(&ctx),
            })
            .max_decoding_message_size(no_limit)
            .max_encoding_message_size(no_limit),
            CheckVersion,
        ))
        .add_service(InterceptedService::new(
            AdminServer::new(AdminService {
                ctx: Arc::clone(&ctx),
            })
            .max_decoding_message_size(no_limit)
            .max_encoding_message_size(no_limit),
            CheckVersion,
        ))
        .add_service(InterceptedService::new(
            RaftServer::new(RaftService {
                raft: raft.raft.clone(),
                identity: Arc::clone(&identity),
                snapshots: Arc::clone(&snapshots),
                disk: raft.disk.clone(),
                delay_append: cfg
                    .testing
                    .delay_append_entries_ms
                    .map(Duration::from_millis),
                obs: Arc::clone(&obs),
            })
            .max_decoding_message_size(no_limit)
            .max_encoding_message_size(no_limit),
            CheckVersion,
        ));
    let incoming: IncomingStream = {
        let weak = Arc::downgrade(&slot);
        match auth.tls() {
            None => Box::pin(
                TcpListenerStream::new(listener)
                    .map(move |r| r.map(|t| ConnIo::for_slot(t, weak.clone()))),
            ),
            // ADR 0016 D7: handshakes in their own tasks, off the accept loop.
            Some(t) => Box::pin(crate::tls::incoming(listener, Arc::clone(t)).map(move |r| {
                r.map(|(s, peer)| ConnIo::for_slot_with_peer(s, peer, weak.clone()))
            })),
        }
    };
    let signal = {
        let s = shutdown.clone();
        async move { s.wait().await }
    };
    let mut serve = tokio::spawn(router.serve_with_incoming_shutdown(incoming, signal));
    tracing::info!(
        %addr,
        metrics = ?metrics_addr,
        mcp = ?mcp_addr,
        store = %paths.store.display(),
        node_id,
        "serving"
    );

    let task = {
        let shutdown = shutdown.clone();
        let slot = Arc::clone(&slot);
        let raft = raft.clone();
        let reporter = reporter.clone();
        let grace = cfg.shutdown_grace;
        let backup = backup.clone();
        let snapshots = Arc::clone(&snapshots);
        tokio::spawn(async move {
            let result = tokio::select! {
                r = &mut serve => match r {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(StoreError::Storage(format!("server: {e}"))),
                    Err(e) => Err(StoreError::Storage(format!("server task: {e}"))),
                },
                _ = async { shutdown.wait().await; tokio::time::sleep(grace).await } => {
                    tracing::warn!(?grace, "in-flight requests did not finish within the grace period; aborting");
                    serve.abort();
                    Ok(())
                }
            };
            // Health already went NOT_SERVING when shutdown began (above);
            // re-assert it in case serving ended on its own.
            mark_not_serving(&reporter).await;
            // Backups stop taking jobs (an upload in progress is left to
            // finish or fail on its own thread; nothing waits for it).
            snapshots.set_on_built(None);
            if let Some(b) = &backup {
                b.stop();
            }
            if tokio::time::timeout(grace, raft.shutdown()).await.is_err() {
                tracing::warn!(
                    ?grace,
                    "raft node did not shut down within the grace period; continuing"
                );
            }
            slot.close();
            // Last: the sidecar names this process as the holder until the
            // store is closed.
            drop(lock);
            tracing::info!("stopped");
            result
        })
    };
    if check_address && !listed_at(&raft, node_id, &ctx.info.advertise) {
        // Serving at node.json's address: if the leader lists this node
        // there, it replicates here and the view catches up; if it lists
        // another address, it never does and the start is refused.
        let wait = cfg
            .testing
            .advertise_catchup_ms
            .map_or(ADVERTISE_CATCHUP, Duration::from_millis);
        let advertise = ctx.info.advertise.clone();
        let want = advertise.clone();
        let _ = raft
            .raft
            .wait(Some(wait))
            .metrics(
                move |m| {
                    m.membership_config
                        .membership()
                        .get_node(&node_id)
                        .is_none_or(|n| n.addr == want)
                },
                "node.json's address in this node's membership",
            )
            .await;
        let listed = raft
            .metrics()
            .membership_config
            .membership()
            .get_node(&node_id)
            .map(|n| n.addr.clone());
        if let Some(listed) = listed.filter(|l| *l != advertise) {
            shutdown.trigger();
            let _ = task.await;
            return Err(StoreError::Rejected(format!(
                "this node's address in node.json is {advertise}, but the cluster's membership \
                 records node {node_id} at {listed} (an --update-advertise that stopped after \
                 the cluster committed it); restart with --update-advertise {listed}, listening \
                 where {listed} reaches, to finish the move"
            )));
        }
        tracing::info!(%advertise, "membership caught up with node.json's address");
    }
    // `--join`: serving now (the leader asks this node who it is before
    // adding it), so ask to be added; a refusal or the timeout stops the
    // server again and fails the start.
    if let InitMode::Join(spec) = &cfg.init {
        let mut req = crate::join::join_request(
            node_id,
            &ctx.info.advertise,
            &ctx.info.extractors_hash,
            spec.auto_promote,
        );
        // ADR 0016 D4: the leader refuses a joiner of the other mode.
        req.tls = auth.tls().is_some();
        if first_join {
            if let Err(e) = crate::join::join(spec, req.clone(), &identity, &auth).await {
                shutdown.trigger();
                let _ = task.await;
                return Err(e);
            }
        }
        if spec.auto_promote {
            crate::join::spawn_rejoin(
                raft.clone(),
                spec.peer.clone(),
                req,
                shutdown.clone(),
                Arc::clone(&auth),
            );
        }
    }
    // `--update-advertise`: serving at the new address now (the leader asks
    // it who it is), so ask the cluster to record it: through this node
    // first (it forwards to the leader it knows, or leads itself), then the
    // other members at the addresses its membership lists. node.json
    // follows only once the change is committed; a refusal or the timeout
    // stops the server again and fails the start, node.json unchanged.
    if let Some((json_path, json)) = moved {
        let mut endpoints = vec![addr.to_string()];
        endpoints.extend(
            raft.metrics()
                .membership_config
                .membership()
                .nodes()
                .filter(|(id, _)| **id != node_id)
                .map(|(_, n)| n.addr.clone()),
        );
        let done = crate::advertise::update_advertise(
            &endpoints,
            node_id,
            &json.advertise,
            cfg.update_advertise_timeout,
            &auth,
        )
        .await;
        // Committed, but node.json not rewritten: say so, and how to finish.
        let not_rewritten = |e: StoreError| {
            StoreError::Storage(format!(
                "the cluster recorded node {node_id} at {new}, but `{}` was not rewritten: {e}; \
                 fix that, then restart with --update-advertise {new} to finish the move (a \
                 plain restart is refused until then)",
                json_path.display(),
                new = json.advertise,
            ))
        };
        // The leader's commit does not need this node in its majority, so
        // this node's own log may not hold the new address yet. node.json
        // follows only once it does (bounded wait): otherwise a stop in that
        // window leaves node.json ahead of the local membership, and the
        // restart check would name the old address.
        let in_own_log = |raft: &RaftNode| {
            let want = json.advertise.clone();
            let r = raft.raft.clone();
            async move {
                r.wait(Some(Duration::from_secs(30)))
                    .metrics(
                        move |m| {
                            m.membership_config
                                .membership()
                                .get_node(&node_id)
                                .is_some_and(|n| n.addr == want)
                        },
                        "new address in this node's membership",
                    )
                    .await
                    .map(|_| ())
                    .map_err(|e| {
                        StoreError::Storage(format!(
                            "this node's own log did not receive the new address: {e}"
                        ))
                    })
            }
        };
        let done = match done {
            Ok(_) if cfg.testing.fail_before_advertise_rewrite => {
                // Deterministic: the crash comes once this node's own log
                // holds the committed address (bounded wait).
                let _ = in_own_log(&raft).await;
                Err(not_rewritten(StoreError::Storage(
                    "testing: failpoint after the new address was committed, before node.json \
                     was rewritten"
                        .into(),
                )))
            }
            Ok(_) if cfg.testing.advertise_rewrite_skip_wait => {
                json.write(&json_path).map_err(not_rewritten)
            }
            Ok(_) => match in_own_log(&raft).await {
                Ok(()) => json.write(&json_path).map_err(not_rewritten),
                Err(e) => Err(not_rewritten(e)),
            },
            Err(e) => Err(e),
        };
        if let Err(e) = done {
            shutdown.trigger();
            let _ = task.await;
            return Err(e);
        }
        tracing::info!(
            advertise = %json.advertise,
            node_json = %json_path.display(),
            "--update-advertise: node.json records the new address"
        );
    }
    Ok(Running {
        addr,
        metrics_addr,
        mcp_addr,
        shutdown,
        task,
        slot,
        raft,
        paths,
        identity,
        backup,
        ctx,
    })
}

/// Whether `host` (an IP address or a name, resolved) is loopback only:
/// `127.0.0.0/8`, `::1`, `localhost`. A name that does not resolve, or
/// resolves to any other address, is not.
pub fn is_loopback_host(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    use std::net::ToSocketAddrs;
    match (h, 0u16).to_socket_addrs() {
        Ok(addrs) => {
            let addrs: Vec<_> = addrs.collect();
            !addrs.is_empty() && addrs.iter().all(|a| a.ip().is_loopback())
        }
        Err(_) => false,
    }
}

/// The host part of an `--advertise` value (`host:port`, `[v6]:port` or a
/// URI).
pub fn advertise_host(a: &str) -> &str {
    let a = a.split_once("://").map_or(a, |(_, rest)| rest);
    let a = a.trim_end_matches('/');
    if let Some(rest) = a.strip_prefix('[') {
        return rest.split_once(']').map_or(rest, |(h, _)| h);
    }
    a.rsplit_once(':').map_or(a, |(h, _)| h)
}

/// ADR 0012 D4: with auth on, every listener (`--listen`, `--mcp-listen`,
/// `--metrics-listen`) and the advertised address must be loopback unless
/// `--insecure-transport` is given: without TLS a token crosses the network
/// in clear text.
pub fn check_transport(cfg: &ServeConfig, auth_on: bool) -> Result<(), StoreError> {
    if !auth_on {
        return Ok(());
    }
    // ADR 0016 D5: a listener served with TLS is secure; only the plaintext
    // ones (all of them without --tls-cert, else just --metrics-listen) are
    // checked.
    let tls = cfg.tls.is_some();
    let mut exposed: Vec<String> = Vec::new();
    if !tls && !cfg.listen.ip().is_loopback() {
        exposed.push(format!("--listen {}", cfg.listen));
    }
    for (flag, a) in [
        ("--advertise", cfg.advertise.as_deref()),
        ("--update-advertise", cfg.update_advertise.as_deref()),
    ] {
        if let Some(a) = a.filter(|_| !tls) {
            if !is_loopback_host(advertise_host(a)) {
                exposed.push(format!("{flag} {a}"));
            }
        }
    }
    if let Some(m) = cfg.mcp.as_ref().filter(|_| !tls) {
        if !m.listen.ip().is_loopback() {
            exposed.push(format!("--mcp-listen {}", m.listen));
        }
    }
    if let Some(m) = cfg.metrics_listen {
        if !m.ip().is_loopback() {
            exposed.push(format!("--metrics-listen {m}"));
        }
    }
    if exposed.is_empty() {
        return Ok(());
    }
    if cfg.insecure_transport {
        eprintln!(
            "memory-graph serve: WARNING: --insecure-transport: {} not loopback; bearer tokens, \
             the cluster secret and all data cross the network in clear text unless a \
             TLS-terminating proxy or mesh is in front (docs/security.md)",
            exposed.join(", ")
        );
        tracing::warn!(
            exposed = %exposed.join(", "),
            "--insecure-transport: tokens and data cross the network in clear text unless a TLS \
             proxy or mesh is in front"
        );
        return Ok(());
    }
    let advice = if tls {
        "--metrics-listen is never TLS; bind it to loopback, or pass --insecure-transport to \
         acknowledge it"
    } else {
        "Serve TLS (--tls-cert, --tls-key), or put a TLS-terminating proxy or mesh in front and \
         pass --insecure-transport to acknowledge it"
    };
    Err(StoreError::Rejected(format!(
        "with --auth-tokens, {} must be loopback: it is plaintext, so tokens would cross the \
         network in clear text. {advice} (docs/security.md)",
        exposed.join(", ")
    )))
}

/// What tonic serves from: plain or TLS connections.
type IncomingStream =
    std::pin::Pin<Box<dyn tokio_stream::Stream<Item = std::io::Result<ConnIo>> + Send>>;

/// ADR 0016 D4: `--advertise` / `--update-advertise` stay `host:port`. A
/// scheme that agrees with the node's mode is dropped (so `node.json` and
/// the membership keep the bare address); one that disagrees is refused.
fn settle_advertise_schemes(cfg: &mut ServeConfig) -> Result<(), StoreError> {
    use graph_client::tls::{host_port, scheme_of, Scheme};
    let tls = cfg.tls.is_some();
    for (flag, a) in [
        ("--advertise", &mut cfg.advertise),
        ("--update-advertise", &mut cfg.update_advertise),
    ] {
        let Some(addr) = a.as_mut() else { continue };
        match scheme_of(addr) {
            None => {}
            Some(s) if (s == Scheme::Https) == tls => *addr = host_port(addr).to_string(),
            Some(Scheme::Https) => {
                return Err(StoreError::Tls(format!(
                    "{flag} {addr} names TLS, but this node serves plaintext (no --tls-cert)"
                )))
            }
            Some(Scheme::Http) => {
                return Err(StoreError::Tls(format!(
                    "{flag} {addr} names plaintext, but this node serves TLS (--tls-cert); give \
                     host:port"
                )))
            }
        }
    }
    Ok(())
}

/// A Raft log file smaller than this is never worth a start-up compaction.
const START_COMPACT_MIN: u64 = 1 << 20;

/// What a node that is still starting answers a call it has no service for
/// yet (issue #485): `UNAVAILABLE` without details, which clients, joining
/// nodes and Raft peers already send again. tonic's own answer is
/// `UNIMPLEMENTED`, which a client takes for a server that is too old and
/// gives up on.
async fn starting() -> tonic::codegen::http::Response<tonic::body::Body> {
    tonic::Status::unavailable("this node is starting: it checks its Raft log; try again")
        .into_http()
}

/// The start-up compaction of the Raft log (issues #330, #331):
/// [`RedbLogStore::compact_on_start`], before the Raft core runs, so its
/// write lock stalls nobody whatever the live log's size. It can take a
/// while on a large, mostly empty file, so meanwhile a health-only server
/// answers on the main listener: both health names `NOT_SERVING`, at once,
/// instead of a probe hanging on a listener nobody accepts on (Docker and
/// Kubernetes probes would time out and could restart the node in a loop).
/// Every other call is answered [`starting`].
/// Returns the listener for the real server.
async fn compact_log_at_start(
    log: &Path,
    listener: TcpListener,
    gate: Option<Arc<dyn Fn() + Send + Sync>>,
    tls: Option<Arc<crate::tls::NodeTls>>,
) -> TcpListener {
    let size = std::fs::metadata(log).map_or(0, |m| m.len());
    if size < START_COMPACT_MIN && gate.is_none() {
        return listener;
    }
    let (reporter, health) = tonic_health::server::health_reporter();
    reporter
        .set_service_status("", ServingStatus::NotServing)
        .await;
    reporter
        .set_service_status(READY_SERVICE, ServingStatus::NotServing)
        .await;
    // Connections are accepted by a task of ours (and handed over by a
    // channel), so the listener comes back once it is stopped.
    let listener = Arc::new(listener);
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<ConnIo>>(16);
    let accept = {
        let l = Arc::clone(&listener);
        tokio::spawn(async move {
            loop {
                let r = l.accept().await;
                // ADR 0016 D9: with TLS this health server is TLS too (no
                // plaintext side port), each handshake in its own task.
                match (&tls, r) {
                    (Some(tls), Ok((tcp, peer))) => {
                        let (tls, tx2) = (Arc::clone(tls), tx.clone());
                        tokio::spawn(async move {
                            if let Some(s) =
                                crate::tls::handshake(&tls, crate::tls::Alpn::H2, tcp).await
                            {
                                let s = crate::conn::ServerStream::Tls(Box::new(s));
                                let _ = tx2.send(Ok(ConnIo::with_peer(s, Some(peer)))).await;
                            }
                        });
                        if tx.is_closed() {
                            return;
                        }
                    }
                    (_, r) => {
                        if tx.send(r.map(|(s, _)| ConnIo::new(s))).await.is_err() {
                            return;
                        }
                    }
                }
            }
        })
    };
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let mut server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_routes(
                tonic::service::Routes::new(health)
                    .into_axum_router()
                    .fallback(starting)
                    .into(),
            )
            .serve_with_incoming_shutdown(
                tokio_stream::wrappers::ReceiverStream::new(rx),
                async move {
                    let _ = stop_rx.await;
                },
            ),
    );
    tracing::info!(
        log = %log.display(),
        file = size,
        "starting: checking the Raft log for a start-up compaction; health answers \
         NOT_SERVING until it is done"
    );
    let path = log.to_path_buf();
    let done = tokio::task::spawn_blocking(move || {
        if let Some(g) = gate {
            g();
        }
        match RedbLogStore::open(&path) {
            Ok(l) => {
                l.compact_on_start();
            }
            Err(e) => tracing::warn!(error = %e, "start-up compaction: could not open the log"),
        }
    })
    .await;
    if let Err(e) = done {
        tracing::warn!(error = %e, "start-up compaction task failed");
    }
    // Hand-back: up to 16 connections accepted but not yet served (queued
    // in the channel) are reset here. Accepted: they are probes or clients
    // that retry, and the window is a moment at the end of the start-up.
    accept.abort();
    let _ = accept.await;
    let _ = stop_tx.send(());
    if tokio::time::timeout(Duration::from_secs(2), &mut server)
        .await
        .is_err()
    {
        server.abort();
        let _ = server.await;
    }
    match Arc::try_unwrap(listener) {
        Ok(l) => l,
        Err(_) => unreachable!("the accept task, the only other owner, has ended"),
    }
}

/// Whether `memory-graph.ready` is `SERVING`: a leader is known (and the
/// test hook does not hide it), a leader reached this node within `silence`
/// (unless it is the leader), and it applied the leader's committed index
/// to within `max_lag` entries ([`crate::observe::is_ready`]).
fn raft_ready(
    raft: &RaftNode,
    m: &openraft::RaftMetrics<crate::raft::NodeId, openraft::impls::BasicNode>,
    max_lag: u64,
    silence: Duration,
) -> bool {
    crate::observe::is_ready(
        crate::observe::Readiness {
            leader_known: !raft.withhold_leader && m.current_leader.is_some(),
            is_leader: m.current_leader == Some(raft.node_id)
                && m.state == openraft::ServerState::Leader,
            applied: m.last_applied.as_ref().map_or(0, |l| l.index),
            leader_commit: raft.obs.leader_commit(),
            since_heard: raft.obs.since_heard_from_leader(),
        },
        max_lag,
        silence,
    )
}

/// Shutdown step 1: report `""` and [`READY_SERVICE`] as `NOT_SERVING`.
pub(crate) async fn mark_not_serving(reporter: &tonic_health::server::HealthReporter) {
    reporter
        .set_service_status("", ServingStatus::NotServing)
        .await;
    reporter
        .set_service_status(READY_SERVICE, ServingStatus::NotServing)
        .await;
}

/// The blocking entry point (`memory-graph serve`): builds a multi-thread
/// runtime, serves until Ctrl-C / SIGTERM (or `Admin.Shutdown`), then
/// shuts down gracefully.
pub fn run_blocking(
    cfg: ServeConfig,
    extractors: Vec<Box<dyn Extractor>>,
) -> Result<(), StoreError> {
    run_blocking_with(cfg, extractors, |_| {})
}

/// [`run_blocking`], calling `on_ready` with the started server (its bound
/// address, and `/metrics` address if any) once the
/// store is open, the LOCK sidecar written and the listener accepting (the
/// CLI prints it, so `--listen 127.0.0.1:0` is usable by scripts and tests).
pub fn run_blocking_with(
    cfg: ServeConfig,
    extractors: Vec<Box<dyn Extractor>>,
    on_ready: impl FnOnce(&Running) + Send + 'static,
) -> Result<(), StoreError> {
    let rt = build_runtime(cfg.worker_threads).map_err(|e| io_err("tokio runtime", e))?;
    rt.block_on(async move {
        // The handlers go in before anything starts (#224): a supervisor
        // may send SIGTERM as soon as it reads the start line, or while a
        // long store open or log replay runs, and a signal that arrives
        // before its handler kills the process with the default action (no
        // graceful stop, LOCK sidecar left). One received during `start` is
        // kept, and stops the server gracefully right after it started.
        let signals = Signals::install().map_err(|e| io_err("signal handlers", e))?;
        let running = start(cfg, share(extractors)).await?;
        on_ready(&running);
        let handle = running.shutdown_handle();
        tokio::spawn(async move {
            signals.wait().await;
            tracing::info!("signal received; shutting down");
            handle.trigger();
        });
        running.wait_or_core_stop().await
    })
}

impl Running {
    /// [`wait`](Self::wait), and if the Raft core stops on an error first
    /// (issue #443: it no longer applies or replicates, and health already
    /// answers `NOT_SERVING`), shut down gracefully and answer that error,
    /// so `serve` exits non-zero and a supervisor restarts it (a restart
    /// replays the log from the store's marker). A node shut down on
    /// request ends as `wait` does, and an error the server itself ended
    /// with is answered as it is, never replaced by the core's.
    pub async fn wait_or_core_stop(self) -> Result<(), StoreError> {
        let shutdown = self.shutdown_handle();
        let watcher = tokio::spawn(core_stopped(self.raft.raft.metrics(), shutdown.clone()));
        let r = self.wait().await;
        // The server has ended: end the watcher too (it waits on the
        // trigger), even when the Raft node's own shutdown timed out and
        // its metrics never change again.
        shutdown.trigger();
        let stopped = watcher.await.ok().flatten();
        merge_core_stop(r, stopped)
    }
}

/// What `serve` ends with: the server's own error first, else the core's.
fn merge_core_stop(r: Result<(), StoreError>, stopped: Option<String>) -> Result<(), StoreError> {
    match (r, stopped) {
        (Err(e), _) => Err(e),
        (Ok(()), Some(why)) => Err(StoreError::Storage(format!(
            "the Raft core stopped: {why}; this node no longer applies or replicates \
             writes, so it shut down (a restart replays its log from the store's marker)"
        ))),
        (Ok(()), None) => Ok(()),
    }
}

/// Why the Raft core stopped on an error, if it did. `Fatal::Stopped` is
/// openraft's normal stop (a shutdown, whoever asked for it), not a fault.
fn core_stop_reason(
    m: &openraft::RaftMetrics<crate::raft::NodeId, openraft::impls::BasicNode>,
) -> Option<String> {
    match &m.running_state {
        Ok(()) | Err(openraft::error::Fatal::Stopped) => None,
        Err(e) => Some(e.to_string()),
    }
}

/// Why the Raft core stopped when its metrics ended without a reason: the
/// core task itself panicked (an openraft assertion, or a panic in the log
/// store or network code it awaits) and dropped the sender.
const CORE_ENDED_UNREPORTED: &str = "the Raft core ended without reporting why (panicked)";

/// Waits until the Raft core stops on an error, then triggers `shutdown`
/// and answers the error; `None` once `shutdown` was triggered otherwise,
/// or once the core stopped normally (`Fatal::Stopped`). Metrics that end
/// without that normal stop, and without a shutdown, are a core that
/// panicked: that is answered as a stop too.
async fn core_stopped(
    mut rx: tokio::sync::watch::Receiver<
        openraft::RaftMetrics<crate::raft::NodeId, openraft::impls::BasicNode>,
    >,
    shutdown: ShutdownHandle,
) -> Option<String> {
    loop {
        if shutdown.is_triggered() {
            return None;
        }
        let (why, stopped_normally) = {
            let m = rx.borrow_and_update();
            let stopped_normally = matches!(m.running_state, Err(openraft::error::Fatal::Stopped));
            (core_stop_reason(&m), stopped_normally)
        };
        if let Some(why) = why {
            tracing::error!(error = %why, "raft core stopped; shutting down");
            shutdown.trigger();
            return Some(why);
        }
        tokio::select! {
            r = rx.changed() => if r.is_err() {
                if stopped_normally || shutdown.is_triggered() {
                    return None;
                }
                tracing::error!(error = CORE_ENDED_UNREPORTED, "raft core stopped; shutting down");
                shutdown.trigger();
                return Some(CORE_ENDED_UNREPORTED.to_string());
            },
            _ = shutdown.wait() => return None,
        }
    }
}

/// The multi-thread runtime [`run_blocking`] serves on: `worker_threads`
/// workers, or tokio's default (one per CPU, or `TOKIO_WORKER_THREADS`).
fn build_runtime(
    worker_threads: Option<std::num::NonZeroUsize>,
) -> std::io::Result<tokio::runtime::Runtime> {
    let mut b = tokio::runtime::Builder::new_multi_thread();
    if let Some(n) = worker_threads {
        b.worker_threads(n.get());
    }
    b.enable_all().build()
}

/// The stop signals `serve` handles, registered when built (not when first
/// awaited): Ctrl-C and SIGTERM on Unix; on Windows Ctrl-C, and Ctrl-Break
/// (what a supervisor sends a console process it started in its own process
/// group, e.g. Python's `send_signal(CTRL_BREAK_EVENT)` in
/// `scripts/cluster_soak.py`).
struct Signals {
    #[cfg(unix)]
    int: tokio::signal::unix::Signal,
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: Option<tokio::signal::windows::CtrlBreak>,
}

impl Signals {
    /// Register the handlers now; from here on these signals are delivered
    /// to [`wait`](Self::wait), never to the default action.
    fn install() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            Ok(Self {
                int: signal(SignalKind::interrupt())?,
                term: signal(SignalKind::terminate())?,
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                ctrl_c: tokio::signal::windows::ctrl_c()?,
                ctrl_break: tokio::signal::windows::ctrl_break().ok(),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            Ok(Self {})
        }
    }

    /// Resolve on the first of the signals.
    async fn wait(mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.int.recv() => {}
                _ = self.term.recv() => {}
            }
        }
        #[cfg(windows)]
        {
            match &mut self.ctrl_break {
                Some(brk) => {
                    tokio::select! {
                        _ = self.ctrl_c.recv() => {}
                        _ = brk.recv() => {}
                    }
                }
                None => {
                    self.ctrl_c.recv().await;
                }
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = &mut self;
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

/// Whether this node's membership view lists node `id` at `addr` (or not at
/// all: nothing to compare against).
fn listed_at(raft: &RaftNode, id: u64, addr: &str) -> bool {
    raft.metrics()
        .membership_config
        .membership()
        .get_node(&id)
        .is_none_or(|n| n.addr == addr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic_health::pb::health_server::Health;
    use tonic_health::pb::{health_check_response::ServingStatus as Pb, HealthCheckRequest};
    use tonic_health::server::{HealthReporter, HealthService};

    type Metrics = openraft::RaftMetrics<crate::raft::NodeId, openraft::impls::BasicNode>;

    fn metrics_with(state: Result<(), openraft::error::Fatal<crate::raft::NodeId>>) -> Metrics {
        let mut m = Metrics::new_initial(1);
        m.running_state = state;
        m
    }

    fn storage_fatal() -> openraft::error::Fatal<crate::raft::NodeId> {
        let e = std::io::Error::other("testing: apply failed");
        openraft::error::Fatal::StorageError(
            openraft::StorageIOError::write_state_machine(openraft::AnyError::new(&e)).into(),
        )
    }

    /// Issue #443 (review): a core that stops on an error triggers the
    /// shutdown and is answered; the core's normal stop (`Fatal::Stopped`,
    /// what the server's own teardown leaves when it ends by itself with an
    /// error) is not a fault, so it never replaces that error.
    #[tokio::test]
    async fn only_a_faulty_core_stop_is_reported() {
        let (tx, rx) = tokio::sync::watch::channel(metrics_with(Ok(())));
        let sd = ShutdownHandle::new();
        let w = tokio::spawn(core_stopped(rx, sd.clone()));
        tx.send(metrics_with(Err(openraft::error::Fatal::Stopped)))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!w.is_finished(), "a normal stop is not a fault");
        assert!(!sd.is_triggered());
        tx.send(metrics_with(Err(storage_fatal()))).unwrap();
        let why = tokio::time::timeout(Duration::from_secs(10), w)
            .await
            .expect("answered")
            .unwrap()
            .expect("a fault");
        assert!(why.contains("testing: apply failed"), "{why}");
        assert!(sd.is_triggered(), "the fault shuts the node down");
    }

    /// Issue #443 (re-review): a core task that panics drops its metrics
    /// sender with the state still `Ok`; that is a stop, which shuts the
    /// node down, not a quiet end that leaves `serve` running. A core that
    /// stopped normally first (`Fatal::Stopped`, then the sender dropped)
    /// is not one.
    #[tokio::test]
    async fn a_core_that_ends_without_a_reason_is_a_stop() {
        let (tx, rx) = tokio::sync::watch::channel(metrics_with(Ok(())));
        let sd = ShutdownHandle::new();
        let w = tokio::spawn(core_stopped(rx, sd.clone()));
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(tx);
        let why = tokio::time::timeout(Duration::from_secs(10), w)
            .await
            .expect("answered")
            .unwrap()
            .expect("a stop");
        assert_eq!(why, CORE_ENDED_UNREPORTED);
        assert!(sd.is_triggered(), "the node shuts down");

        let (tx, rx) = tokio::sync::watch::channel(metrics_with(Ok(())));
        let sd = ShutdownHandle::new();
        let w = tokio::spawn(core_stopped(rx, sd.clone()));
        tx.send(metrics_with(Err(openraft::error::Fatal::Stopped)))
            .unwrap();
        drop(tx);
        let r = tokio::time::timeout(Duration::from_secs(10), w)
            .await
            .expect("answered")
            .unwrap();
        assert_eq!(r, None, "a normal stop is not a fault");
        assert!(!sd.is_triggered());
    }

    /// Issue #443 (review): a watcher whose metrics never change again (the
    /// Raft node's shutdown timed out, its sender is still alive) ends as
    /// soon as the shutdown is triggered: `wait_or_core_stop` cannot hang.
    #[tokio::test]
    async fn the_watcher_ends_on_the_trigger_even_with_silent_metrics() {
        let (_tx, rx) = tokio::sync::watch::channel(metrics_with(Ok(())));
        let sd = ShutdownHandle::new();
        let w = tokio::spawn(core_stopped(rx, sd.clone()));
        tokio::time::sleep(Duration::from_millis(20)).await;
        sd.trigger();
        let r = tokio::time::timeout(Duration::from_secs(10), w)
            .await
            .expect("the watcher did not hang");
        assert_eq!(r.unwrap(), None);
    }

    /// The server's own error wins over the core's; a core stop alone is
    /// answered as one; neither is success.
    #[test]
    fn the_servers_own_error_is_kept() {
        let own = || Err(StoreError::Storage("server: listener failed".into()));
        let e = merge_core_stop(own(), Some("raft stopped".into())).unwrap_err();
        assert_eq!(e.to_string(), "storage error: server: listener failed");
        let e = merge_core_stop(own(), None).unwrap_err();
        assert_eq!(e.to_string(), "storage error: server: listener failed");
        let e = merge_core_stop(Ok(()), Some("disk".into())).unwrap_err();
        assert!(e.to_string().contains("the Raft core stopped: disk"), "{e}");
        assert!(merge_core_stop(Ok(()), None).is_ok());
    }

    async fn status(svc: &HealthService, name: &str) -> i32 {
        svc.check(tonic::Request::new(HealthCheckRequest {
            service: name.into(),
        }))
        .await
        .unwrap()
        .into_inner()
        .status
    }

    /// `--worker-threads N` builds a runtime with exactly N workers; none
    /// keeps tokio's default (at least one).
    #[test]
    fn worker_threads_sets_the_runtime_pool() {
        let rt = build_runtime(std::num::NonZeroUsize::new(2)).unwrap();
        assert_eq!(rt.metrics().num_workers(), 2);
        let rt = build_runtime(std::num::NonZeroUsize::new(1)).unwrap();
        assert_eq!(rt.metrics().num_workers(), 1);
        let rt = build_runtime(None).unwrap();
        assert!(rt.metrics().num_workers() >= 1);
        // The default is unchanged: one per CPU the process may use (when
        // tokio's own TOKIO_WORKER_THREADS does not say otherwise).
        if std::env::var_os("TOKIO_WORKER_THREADS").is_none() {
            assert_eq!(
                rt.metrics().num_workers(),
                std::thread::available_parallelism().unwrap().get()
            );
        }
        assert_eq!(
            ServeConfig::new("g.redb", ([127, 0, 0, 1], 0).into()).worker_threads,
            None
        );
    }

    /// Shutdown step 1 reports both health names NOT_SERVING.
    #[tokio::test]
    async fn mark_not_serving_flips_both_health_names() {
        let reporter = HealthReporter::new();
        let svc = HealthService::from_health_reporter(reporter.clone());
        reporter
            .set_service_status(READY_SERVICE, ServingStatus::Serving)
            .await;
        assert_eq!(status(&svc, "").await, Pb::Serving as i32);
        assert_eq!(status(&svc, READY_SERVICE).await, Pb::Serving as i32);
        mark_not_serving(&reporter).await;
        assert_eq!(status(&svc, "").await, Pb::NotServing as i32);
        assert_eq!(status(&svc, READY_SERVICE).await, Pb::NotServing as i32);
    }
}
