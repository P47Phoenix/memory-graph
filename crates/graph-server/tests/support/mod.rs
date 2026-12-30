//! Helpers shared by the cluster test binaries (`cluster.rs`, stage B;
//! `membership.rs`, stage C): extractors, corpus files, a replica as a
//! `Store` for the differential harness, summaries.
#![allow(dead_code)]
use graph_client::RemoteStore;
use graph_core::{Extraction, Extractor, Node, NodeId as GNodeId, NodeKind};
use graph_server::testing::{ClusterTestbed, CLUSTER_WAIT};
use graph_store::{
    open_store, BatchFile, Hit, IndexOptions, IngestStats, Page, PreparedFile, Query, RepoInfo,
    SnapshotStats, Store, StoreError, StoreRead, SymbolHit, SymbolQuery, VacuumStats,
    ORIGIN_DIRECTORY,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

pub type R<T> = Result<T, StoreError>;

pub fn exts() -> Vec<Box<dyn Extractor>> {
    vec![
        Box::new(graph_lang_rust::RustExtractor),
        Box::new(graph_lang_csharp::CSharpExtractor),
        Box::new(graph_lang_javascript::JavaScriptExtractor),
    ]
}

/// A TLS fixture under `testdata/tls` (ADR 0016).
pub fn fx(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/tls")
        .join(name)
}

/// The certificate fixture `<name>.crt`.
pub fn cert(name: &str) -> PathBuf {
    fx(&format!("{name}.crt"))
}

/// The private key fixture `<name>.TEST-ONLY.key`.
pub fn key(name: &str) -> PathBuf {
    fx(&format!("{name}.TEST-ONLY.key"))
}

pub fn corpus_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/corpus")
}

/// Every file under `dir`, sorted, as `(relative path, bytes)`.
pub fn files_under(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let rel = p
                    .strip_prefix(dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, std::fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

/// Nothing under `dir` was added, removed or changed since `before`
/// ([`files_under`]), but for the lock of a server and the bytes of its Raft
/// log, which redb writes to when it opens the file.
pub fn assert_unchanged(dir: &Path, before: &[(String, Vec<u8>)]) {
    let mut now = files_under(dir);
    now.retain(|(f, _)| f != "LOCK" && !f.ends_with(".LOCK"));
    let names = |v: &[(String, Vec<u8>)]| v.iter().map(|(f, _)| f.clone()).collect::<Vec<_>>();
    assert_eq!(names(&now), names(before));
    for ((f, a), (_, b)) in now.iter().zip(before) {
        assert!(a == b || f.ends_with("raft.redb"), "`{f}` changed");
    }
}

pub fn index_files(s: &dyn Store, org: &str, repo: &str, files: &[(String, Vec<u8>)]) {
    for chunk in files.chunks(64) {
        let batch: Vec<BatchFile<'_>> = chunk
            .iter()
            .map(|(p, b)| BatchFile {
                path: p,
                bytes: b,
                language: None,
                origin: Some(ORIGIN_DIRECTORY),
                ..Default::default()
            })
            .collect();
        s.index_batch(org, repo, &batch, IndexOptions::default())
            .unwrap();
    }
}

/// One replica as a `Store` for the differential harness: reads go to
/// that node only (LOCAL), writes to the leader, and a write returns once
/// every running member has applied it. The harness may write through this
/// replica and then compare it with another one, so its own node is not
/// enough.
pub struct Replica {
    reads: RemoteStore,
    writes: RemoteStore,
    /// A linearizable client of each running member, by node id.
    members: Vec<(u64, RemoteStore)>,
}

impl Replica {
    /// A linearizable read on a node returns once the node has applied every
    /// write acknowledged before it, whichever node leads now.
    fn synced<T>(&self, r: R<T>) -> R<T> {
        for (id, c) in &self.members {
            if let Err(e) = c.count_nodes(NodeKind::Org) {
                panic!("node {id} did not catch up with a write: {e}");
            }
        }
        r
    }
}

impl StoreRead for Replica {
    fn get(&self, id: GNodeId) -> R<Option<Node>> {
        self.reads.get(id)
    }
    fn parent(&self, id: GNodeId) -> R<Option<Node>> {
        self.reads.parent(id)
    }
    fn count_nodes(&self, kind: NodeKind) -> R<usize> {
        self.reads.count_nodes(kind)
    }
    fn roots(&self) -> R<Vec<Node>> {
        self.reads.roots()
    }
    fn children(&self, id: GNodeId) -> R<Vec<Node>> {
        self.reads.children(id)
    }
    fn descendants(&self, id: GNodeId) -> R<Vec<Node>> {
        self.reads.descendants(id)
    }
    fn ancestors(&self, id: GNodeId) -> R<Vec<Node>> {
        self.reads.ancestors(id)
    }
    fn children_page(&self, id: GNodeId, offset: usize, limit: usize) -> R<Page<Node>> {
        self.reads.children_page(id, offset, limit)
    }
    fn descendants_page(&self, id: GNodeId, offset: usize, limit: usize) -> R<Page<Node>> {
        self.reads.descendants_page(id, offset, limit)
    }
    fn file_tokens(&self, org: &str, repo: &str, path: &str) -> R<Option<Vec<Node>>> {
        self.reads.file_tokens(org, repo, path)
    }
    fn describe(&self, org: Option<&str>, repo: Option<&str>) -> R<Vec<RepoInfo>> {
        self.reads.describe(org, repo)
    }
    fn describe_by_scan(&self, org: Option<&str>, repo: Option<&str>) -> R<Vec<RepoInfo>> {
        self.reads.describe_by_scan(org, repo)
    }
    fn search_symbols(&self, q: &SymbolQuery) -> R<Vec<SymbolHit>> {
        self.reads.search_symbols(q)
    }
    fn search(&self, q: &Query) -> R<Vec<Hit>> {
        self.reads.search(q)
    }
}

impl Store for Replica {
    fn snapshot(&self) -> R<Box<dyn StoreRead + Send + '_>> {
        self.reads.snapshot()
    }
    fn snapshot_stats(&self) -> SnapshotStats {
        self.reads.snapshot_stats()
    }
    fn index_bytes_opts(
        &self,
        org: &str,
        repo: &str,
        path: &str,
        bytes: &[u8],
        language: Option<&str>,
        origin: Option<&str>,
        opts: IndexOptions,
    ) -> R<IngestStats> {
        self.synced(
            self.writes
                .index_bytes_opts(org, repo, path, bytes, language, origin, opts),
        )
    }
    fn ingest_file_with_origin(
        &self,
        org: &str,
        repo: &str,
        path: &str,
        language: &str,
        ex: &Extraction,
        origin: Option<&str>,
    ) -> R<IngestStats> {
        self.synced(
            self.writes
                .ingest_file_with_origin(org, repo, path, language, ex, origin),
        )
    }
    fn index_batch(
        &self,
        org: &str,
        repo: &str,
        files: &[BatchFile<'_>],
        opts: IndexOptions,
    ) -> R<Vec<R<IngestStats>>> {
        self.synced(self.writes.index_batch(org, repo, files, opts))
    }
    fn prepare(
        &self,
        org: &str,
        repo: &str,
        file: &BatchFile<'_>,
        opts: IndexOptions,
    ) -> R<PreparedFile> {
        self.writes.prepare(org, repo, file, opts)
    }
    fn index_prepared(
        &self,
        org: &str,
        repo: &str,
        files: Vec<PreparedFile>,
        opts: IndexOptions,
    ) -> R<Vec<R<IngestStats>>> {
        self.synced(self.writes.index_prepared(org, repo, files, opts))
    }
    fn prune_files(
        &self,
        org: &str,
        repo: &str,
        keep: &HashSet<String>,
        dry_run: bool,
    ) -> R<Vec<String>> {
        self.synced(self.writes.prune_files(org, repo, keep, dry_run))
    }
    fn delete_scope(
        &self,
        org: &str,
        repo: Option<&str>,
        dry_run: bool,
    ) -> R<graph_store::DeleteStats> {
        self.synced(self.writes.delete_scope(org, repo, dry_run))
    }
    fn vacuum(&self) -> R<VacuumStats> {
        self.synced(self.writes.vacuum())
    }
}

pub fn replica(tb: &ClusterTestbed, id: u64) -> Replica {
    let leader = tb.leader();
    let m = tb.node(leader).raft().unwrap().metrics();
    let members = m
        .membership_config
        .nodes()
        .map(|(n, _)| *n)
        .filter(|n| tb.ids().contains(n) && tb.node(*n).is_running())
        .map(|n| {
            let mut cfg = tb.client_config(n);
            cfg.read_mode = graph_client::ReadMode::Linearizable;
            cfg.retry.budget = CLUSTER_WAIT;
            let c = RemoteStore::connect(cfg).unwrap_or_else(|e| panic!("node {n}: {e}"));
            (n, c)
        })
        .collect();
    Replica {
        reads: tb.client(id),
        writes: tb.client(leader),
        members,
    }
}

/// The read surfaces the crash tests compare: counts per kind and
/// `describe`.
pub fn summary(s: &dyn StoreRead) -> (Vec<usize>, Vec<RepoInfo>) {
    let counts = [
        NodeKind::Org,
        NodeKind::Repo,
        NodeKind::File,
        NodeKind::Symbol,
        NodeKind::Token,
    ]
    .iter()
    .map(|k| s.count_nodes(*k).unwrap())
    .collect();
    // ADR 0015: a server records every run's hash, an embedded oracle only
    // when asked; the hash itself is checked where it is recorded.
    (
        counts,
        graph_store::conformance::portable(s.describe(None, None).unwrap()),
    )
}

pub fn oracle(dir: &Path) -> Box<dyn Store> {
    open_store(&dir.join("oracle.redb"), exts()).unwrap()
}

pub fn small_file(i: usize) -> (String, Vec<u8>) {
    (
        format!("src/f{i}.rs"),
        format!("fn f{i}() -> u32 {{ {i} }}\n").into_bytes(),
    )
}

/// (id, addr, role) of every member.
pub fn member_list(c: &RemoteStore) -> Vec<(u64, String, String)> {
    c.admin_members()
        .unwrap()
        .members
        .into_iter()
        .map(|m| (m.node_id, m.addr, m.role))
        .collect()
}

/// A per-test watchdog: if the returned guard is still alive after
/// `limit`, the whole test binary exits with a message naming `what`
/// (a hung test fails loudly instead of holding CI until its own timeout).
/// Drop the guard (end of the test) to disarm it.
pub fn watchdog(what: &'static str, limit: Duration) -> Watchdog {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(limit) {
            eprintln!("WATCHDOG: test {what} still running after {limit:?}; failing the run");
            std::process::exit(101);
        }
    });
    Watchdog { _tx: tx }
}

pub struct Watchdog {
    _tx: std::sync::mpsc::Sender<()>,
}

/// The default [`watchdog`] limit of a cluster test.
pub const TEST_LIMIT: Duration = Duration::from_secs(300);

/// Make the stopped Raft log at `log` mostly free pages, with its live
/// pages above the free ones, so a compaction has to move them (issue
/// #340). Writes 24 MiB to a table of its own, rewrites every row of the
/// Raft tables with the same bytes (their new pages land above the pad),
/// then deletes the pad. The log's contents are unchanged.
pub fn pad_raft_log(log: &Path) {
    const PAD: redb::TableDefinition<u64, &[u8]> = redb::TableDefinition::new("pad_340");
    const LOG: redb::TableDefinition<u64, &[u8]> = redb::TableDefinition::new("raft_log");
    const META: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("raft_meta");
    use redb::ReadableTable;
    let db = redb::Database::create(log).unwrap();
    let wt = db.begin_write().unwrap();
    {
        let mut t = wt.open_table(PAD).unwrap();
        for i in 0..24u64 {
            t.insert(i, vec![i as u8; 1 << 20].as_slice()).unwrap();
        }
    }
    wt.commit().unwrap();
    let wt = db.begin_write().unwrap();
    {
        let mut t = wt.open_table(LOG).unwrap();
        let rows: Vec<(u64, Vec<u8>)> = t
            .iter()
            .unwrap()
            .map(|r| r.map(|(k, v)| (k.value(), v.value().to_vec())).unwrap())
            .collect();
        for (k, v) in rows {
            t.insert(k, v.as_slice()).unwrap();
        }
        let mut m = wt.open_table(META).unwrap();
        let rows: Vec<(String, Vec<u8>)> = m
            .iter()
            .unwrap()
            .map(|r| {
                r.map(|(k, v)| (k.value().to_string(), v.value().to_vec()))
                    .unwrap()
            })
            .collect();
        for (k, v) in rows {
            m.insert(k.as_str(), v.as_slice()).unwrap();
        }
    }
    wt.commit().unwrap();
    let wt = db.begin_write().unwrap();
    wt.delete_table(PAD).unwrap();
    wt.commit().unwrap();
}

/// Everything this process logs, one line per event.
#[derive(Clone, Default)]
pub struct Lines(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Lines {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Lines {
    pub fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    /// The lines that contain `what`.
    pub fn having(&self, what: &str) -> Vec<String> {
        let all = String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned();
        let lines = all.lines().filter(|l| l.contains(what));
        lines.map(str::to_string).collect()
    }
}

/// The log, from here on, for one test at a time.
pub fn logged() -> (MutexGuard<'static, ()>, Lines) {
    static ONE: Mutex<()> = Mutex::new(());
    static LINES: OnceLock<Lines> = OnceLock::new();
    let one = ONE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let lines = LINES.get_or_init(|| {
        let l = Lines::default();
        let w = l.clone();
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || w.clone())
            .init();
        l
    });
    lines.clear();
    (one, lines.clone())
}

/// Polls `f` until it holds, for at most [`CLUSTER_WAIT`].
pub fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + CLUSTER_WAIT;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Writes small file `i` through the leader.
pub fn write(tb: &ClusterTestbed, i: usize) {
    let (path, bytes) = small_file(i);
    tb.write_via_leader(|c| c.index_bytes("o", "r", &path, &bytes, None).unwrap());
}
