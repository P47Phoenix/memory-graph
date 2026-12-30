//! [`RedbLogStore`]: the Raft log and hard state in their own redb file
//! (`<db>.raft.redb`, ADR 0004 D6/D7).
//!
//! Tables: `raft_log` (`index -> encoded entry`) and `raft_meta` (`vote`,
//! `committed`, `last_purged`, each serde_json). redb's default durability is
//! `Immediate` (every commit fsyncs), so an entry is on disk when `append`
//! commits, and only then is openraft's `LogFlushed` callback invoked: a
//! write acknowledged by the leader is in the log on disk (D7).
//!
//! Entry encoding (own framing, not serde: an `IndexChunk` carries up to 8
//! MiB of source bytes and serde_json would render them as a number list):
//! `kind:u8 | term:u64 | node_id:u64 | index:u64 | payload`, little endian,
//! where kind 0 = blank (no payload), 1 = normal (payload = the prost
//! `LogCommand` bytes), 2 = membership (payload = serde_json `Membership`).
//! Golden-byte tested below.
//!
//! **The log and the store always fit** (issue #480). openraft 0.9.25 asks
//! for the purge up to a snapshot right after it *queued* the snapshot's
//! install, not after the install. Done at once, the purge would be durable
//! while the store is still the old one for as long as the copy takes, and a
//! node killed then has neither the entries nor the snapshot. So:
//!
//! - the log knows how far the store is ([`PurgeGate`]) and holds back a
//!   purge above it. When the state machine reports the store there
//!   ([`StoreProgress::reached`]) the purge is only released: the next
//!   write that openraft makes to the log carries it out, in the same
//!   transaction. So openraft's core stays the one writer of this file
//!   while it runs, but for the compaction, which excludes everything else.
//!   (redb needs that: a transaction that waited behind another one whose
//!   commit met a full disk panics.) On a node that is idle after an
//!   install the old entries stay until then, which harms nothing;
//! - an append never leaves a hole in the log
//!   ([`RedbLogStore::wait_for_place`]);
//! - what a stop between the swap of the store and the held purge leaves is
//!   put right at the next start ([`RedbLogStore::fit_to_store`]).
use super::types::{Entry, LogId, LogRequest, NodeId, StorageError, StorageIOError, TypeConfig};
use graph_store::StoreError;
use openraft::storage::{LogFlushed, LogState, RaftLogStorage};
use openraft::{
    AnyError, CommittedLeaderId, EntryPayload, Membership, RaftLogReader, RaftTypeConfig, Vote,
};
use redb::{
    Database, ReadTransaction, ReadableTable, ReadableTableMetadata, StorageBackend,
    TableDefinition, WriteTransaction,
};
use std::fmt::Debug;
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, RwLockReadGuard};

const LOG: TableDefinition<u64, &[u8]> = TableDefinition::new("raft_log");
const META: TableDefinition<&str, &[u8]> = TableDefinition::new("raft_meta");
const K_VOTE: &str = "vote";
const K_COMMITTED: &str = "committed";
const K_PURGED: &str = "last_purged";

/// Free space a purge may leave in `raft.redb` before it is compacted
/// (beyond the live pages again): see [`RedbLogStore::compact_if_sparse`].
const COMPACT_SLACK: u64 = 1 << 20;

/// The most live log a compaction may rewrite (the stall bound): above it
/// the purge skips compacting and a later purge, with less left, tries
/// again. See [`RedbLogStore::compact_if_sparse`].
pub const COMPACT_MAX_LIVE: u64 = 64 << 20;

/// How long dropping the last handle of a log store waits for a
/// background compaction to end (it cannot be interrupted, and the file
/// stays open until it ends).
pub const COMPACT_DRAIN: std::time::Duration = std::time::Duration::from_secs(120);

/// How often a running compaction logs its progress (a large log's
/// start-up compaction can take minutes; issue #340).
pub const COMPACT_PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

const KIND_BLANK: u8 = 0;
const KIND_NORMAL: u8 = 1;
const KIND_MEMBERSHIP: u8 = 2;

/// `<db>.raft.redb` for a store at `db`.
pub fn log_path(db: &Path) -> PathBuf {
    let mut p = db.as_os_str().to_owned();
    p.push(".raft.redb");
    PathBuf::from(p)
}

/// What a test-only observer of [`RedbLogStore::append`] sees, in order
/// (`durability_order_log_flushed_after_commit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendEvent {
    /// The redb commit of the entries up to `last_index` returned.
    Committed { last_index: u64 },
    /// openraft's `LogFlushed` callback for them is about to be invoked.
    Flushed { last_index: u64 },
}

pub type AppendObserver = Arc<dyn Fn(AppendEvent) + Send + Sync>;

/// Test-only hook run while a compaction holds the write side of the lock.
#[cfg(test)]
type CompactGate = Arc<dyn Fn() + Send + Sync>;

/// What [`RedbLogStore::probe`] found in a log file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogProbe {
    /// The file exists.
    pub exists: bool,
    /// A vote was saved (the node was initialized, voted or was contacted
    /// by a leader).
    pub vote: bool,
    /// Entries in the log.
    pub entries: u64,
    /// A purge point was saved.
    pub purged: bool,
}

impl LogProbe {
    /// No Raft state at all.
    pub fn is_blank(&self) -> bool {
        !self.vote && !self.had_entries()
    }

    /// The log has, or had (they were purged), entries.
    pub fn had_entries(&self) -> bool {
        self.entries > 0 || self.purged
    }
}

fn open_err(path: &Path, e: redb::DatabaseError) -> StoreError {
    match e {
        redb::DatabaseError::DatabaseAlreadyOpen => StoreError::Locked(path.display().to_string()),
        e => StoreError::OpenFailed {
            path: path.display().to_string(),
            reason: e.to_string(),
        },
    }
}

/// Whether a background compaction runs, waitable.
#[derive(Default)]
struct Busy {
    running: Mutex<bool>,
    idle: Condvar,
}

impl Busy {
    fn lock(&self) -> std::sync::MutexGuard<'_, bool> {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Mark it running; false if it already was.
    fn start(&self) -> bool {
        !std::mem::replace(&mut *self.lock(), true)
    }

    fn stop(&self) {
        *self.lock() = false;
        self.idle.notify_all();
    }

    fn is_running(&self) -> bool {
        *self.lock()
    }

    /// Wait until no compaction runs; false on timeout.
    fn wait_idle(&self, timeout: std::time::Duration) -> bool {
        let g = self.lock();
        let (g, _) = self
            .idle
            .wait_timeout_while(g, timeout, |r| *r)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !*g
    }
}

/// How far the store is, for the log's purges (see the module docs).
struct PurgeGate {
    state: Mutex<PurgeGateState>,
    /// Counts the changes that can end an append's wait.
    changed: tokio::sync::watch::Sender<u64>,
}

#[derive(Default)]
struct PurgeGateState {
    /// The store durably holds everything below this index. `None`: nobody
    /// reports it (a log store on its own), and every purge runs at once.
    store_next: Option<u64>,
    /// A purge asked for above the store at that time, not done yet.
    held: Option<LogId>,
}

impl PurgeGateState {
    fn allows(&self, upto: LogId) -> bool {
        self.store_next.is_none_or(|next| upto.index < next)
    }

    /// The held purge, if the store has got there since.
    fn released(&self) -> Option<LogId> {
        self.held.filter(|h| self.allows(*h))
    }
}

impl Default for PurgeGate {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            changed: tokio::sync::watch::channel(0).0,
        }
    }
}

impl PurgeGate {
    fn lock(&self) -> std::sync::MutexGuard<'_, PurgeGateState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// openraft asks for the purge up to `upto`: what to purge now. If the
    /// store is not there yet, `upto` is kept, and the answer is the purge
    /// released before it, if that has not run.
    fn ask(&self, upto: LogId) -> Option<LogId> {
        let mut g = self.lock();
        if g.allows(upto) {
            return Some(upto);
        }
        let released = g.released();
        g.held = Some(upto);
        released
    }

    fn released(&self) -> Option<LogId> {
        self.lock().released()
    }

    /// The purge up to `upto` is on disk.
    fn done(&self, upto: LogId) {
        self.lock().held.take_if(|h| h.index <= upto.index);
    }
}

/// The state machine's side of the log's purge gate: it reports how far the
/// store is, and never touches the log itself.
pub struct StoreProgress {
    gate: Arc<PurgeGate>,
}

impl StoreProgress {
    /// The store durably holds everything up to `index`: a purge that
    /// waited for it runs with the next write to the log.
    pub fn reached(&self, index: u64) {
        let mut g = self.gate.lock();
        g.store_next = g.store_next.max(Some(index + 1));
        drop(g);
        self.gate.changed.send_modify(|n| *n += 1);
    }

    /// The store will not get to a purge that is still held: its install
    /// failed. The purge never runs (the next start puts the log right).
    pub fn failed(&self) {
        let mut g = self.gate.lock();
        g.held = g.released();
        drop(g);
        self.gate.changed.send_modify(|n| *n += 1);
    }
}

impl Drop for StoreProgress {
    fn drop(&mut self) {
        self.failed();
    }
}

/// Clears [`Busy`] when the background compaction ends, also when its
/// task is dropped unrun (a runtime shutting down).
struct BusyGuard(Arc<Busy>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Stops the progress thread of a compaction when dropped, and waits for
/// it (so no progress line follows the compaction's end).
struct ProgressTicker {
    stop: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ProgressTicker {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Shared by the handles callers hold (not by the background
/// compaction's clone): when the last one goes, the store is closing, and
/// that drop waits for a running compaction, whose clone keeps the file
/// open, so a reopen right after never finds it locked.
struct Owner {
    busy: Arc<Busy>,
    closing: Arc<AtomicBool>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::SeqCst);
        if !self.busy.wait_idle(COMPACT_DRAIN) {
            tracing::warn!(
                drain_ms = COMPACT_DRAIN.as_millis() as u64,
                "raft log: a compaction still runs after the log was closed"
            );
        }
    }
}

#[derive(Clone)]
pub struct RedbLogStore {
    /// Every transaction holds the read side; the post-purge compaction
    /// takes the write side, so no transaction of ours is open while redb
    /// moves pages.
    db: Arc<RwLock<Database>>,
    path: PathBuf,
    /// The file size right after the last compaction (0: none yet).
    compacted_bytes: Arc<AtomicU64>,
    /// A background compaction is running.
    compacting: Arc<Busy>,
    /// The last caller-held handle was dropped: a compaction skips.
    closing: Arc<AtomicBool>,
    /// `None` only in the background compaction's own clone.
    owner: Option<Arc<Owner>>,
    /// See [`COMPACT_MAX_LIVE`] (tests lower it).
    max_live: Arc<AtomicU64>,
    /// See [`COMPACT_PROGRESS_EVERY`], in milliseconds (tests lower it).
    progress_every: Arc<AtomicU64>,
    observer: Option<AppendObserver>,
    /// Disk-full retries of the log's writes (story 67).
    stall: super::disk_stall::DiskStall,
    /// The database was closed for a reopen that has not succeeded yet:
    /// every transaction fails with `PreviousIo` until it does.
    closed: Arc<AtomicBool>,
    /// Test-only: reopen over this storage backend, not the file.
    reopen_backend: Option<crate::powercut::BackendFactory>,
    /// Holds back a purge above the store (see the module docs).
    purge_gate: Arc<PurgeGate>,
    #[cfg(test)]
    compact_gate: Arc<std::sync::Mutex<Option<CompactGate>>>,
    /// Test-only: why the last `compact_if_sparse` returned before
    /// compacting (`None`: it compacted, or none ran yet).
    #[cfg(test)]
    last_skip: Arc<std::sync::Mutex<Option<&'static str>>>,
}

/// A redb transaction together with the read guard of the store's lock it
/// was begun under. Fields drop in declaration order, so the transaction
/// always ends before the guard is released: the ordering the compaction
/// relies on is enforced by the type, not by convention.
pub(crate) struct Guarded<'a, T> {
    txn: T,
    _guard: RwLockReadGuard<'a, Database>,
}

impl<T> std::ops::Deref for Guarded<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.txn
    }
}

impl Guarded<'_, WriteTransaction> {
    pub(crate) fn commit(self) -> Result<(), redb::CommitError> {
        let Guarded { txn, _guard } = self;
        txn.commit()
    }

    pub(crate) fn abort(self) -> Result<(), redb::StorageError> {
        let Guarded { txn, _guard } = self;
        txn.abort()
    }
}

impl Debug for RedbLogStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RedbLogStore")
    }
}

pub fn encode_entry(e: &Entry) -> Vec<u8> {
    let (kind, payload): (u8, Vec<u8>) = match &e.payload {
        EntryPayload::Blank => (KIND_BLANK, Vec::new()),
        EntryPayload::Normal(r) => (KIND_NORMAL, r.command.clone()),
        EntryPayload::Membership(m) => (
            KIND_MEMBERSHIP,
            serde_json::to_vec(m).expect("Membership serializes"),
        ),
    };
    let mut out = Vec::with_capacity(25 + payload.len());
    out.push(kind);
    out.extend_from_slice(&e.log_id.leader_id.term.to_le_bytes());
    out.extend_from_slice(&e.log_id.leader_id.node_id.to_le_bytes());
    out.extend_from_slice(&e.log_id.index.to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

pub fn decode_entry(bytes: &[u8]) -> Result<Entry, StoreError> {
    if bytes.len() < 25 {
        return Err(StoreError::Corrupt(format!(
            "raft log entry is {} bytes, expected at least 25",
            bytes.len()
        )));
    }
    let u = |i: usize| u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
    let log_id = LogId::new(CommittedLeaderId::new(u(1), u(9)), u(17));
    let payload = &bytes[25..];
    let payload = match bytes[0] {
        KIND_BLANK => EntryPayload::Blank,
        KIND_NORMAL => EntryPayload::Normal(LogRequest {
            command: payload.to_vec(),
        }),
        KIND_MEMBERSHIP => EntryPayload::Membership(
            serde_json::from_slice::<Membership<NodeId, openraft::impls::BasicNode>>(payload)
                .map_err(|e| StoreError::Corrupt(format!("raft log membership entry: {e}")))?,
        ),
        k => {
            return Err(StoreError::Corrupt(format!(
                "raft log entry kind {k} is unknown"
            )))
        }
    };
    Ok(Entry { log_id, payload })
}

fn read_err(e: impl std::error::Error + 'static) -> StorageError {
    StorageIOError::read_logs(AnyError::new(&e)).into()
}

fn write_err(e: impl std::error::Error + 'static) -> StorageError {
    StorageIOError::write_logs(AnyError::new(&e)).into()
}

impl RedbLogStore {
    /// Open or create the log file at `path`.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        Self::open_with(path, None)
    }

    /// [`open`](Self::open), over a test-only redb [`StorageBackend`]
    /// (the power-cut tests) instead of the file when `backend` is `Some`.
    pub fn open_with(
        path: &Path,
        backend: Option<Box<dyn StorageBackend>>,
    ) -> Result<Self, StoreError> {
        let opened = match backend {
            Some(b) => Database::builder().create_with_backend(crate::powercut::DynBackend(b)),
            None => Database::create(path),
        };
        let db = opened.map_err(|e| open_err(path, e))?;
        let wt = db.begin_write()?;
        wt.open_table(LOG)?;
        wt.open_table(META)?;
        wt.commit()?;
        let compacting = Arc::new(Busy::default());
        let closing = Arc::new(AtomicBool::new(false));
        Ok(Self {
            db: Arc::new(RwLock::new(db)),
            path: path.to_path_buf(),
            compacted_bytes: Arc::new(AtomicU64::new(0)),
            owner: Some(Arc::new(Owner {
                busy: Arc::clone(&compacting),
                closing: Arc::clone(&closing),
            })),
            compacting,
            closing,
            max_live: Arc::new(AtomicU64::new(COMPACT_MAX_LIVE)),
            progress_every: Arc::new(AtomicU64::new(COMPACT_PROGRESS_EVERY.as_millis() as u64)),
            observer: None,
            stall: super::disk_stall::DiskStall::new(),
            closed: Arc::new(AtomicBool::new(false)),
            reopen_backend: None,
            purge_gate: Arc::default(),
            #[cfg(test)]
            compact_gate: Arc::default(),
            #[cfg(test)]
            last_skip: Arc::default(),
        })
    }

    /// Encoded bytes of the entries above `after`, up to and including
    /// `upto`, in the log right now (the snapshot policy's byte trigger,
    /// `--snapshot-log-bytes`). It reads every value in the range under
    /// the log's read lock (a compaction waits meanwhile), so the policy
    /// asks only for the entries applied since its last call, and for
    /// those above a new snapshot when one lands.
    pub fn bytes_between(&self, after: u64, upto: u64) -> Result<u64, StoreError> {
        if upto <= after {
            return Ok(0);
        }
        let rt = self.read_txn()?;
        let t = rt.open_table(LOG)?;
        let mut n = 0u64;
        for row in t.range::<u64>((Bound::Excluded(after), Bound::Included(upto)))? {
            let (_, v) = row?;
            n += v.value().len() as u64;
        }
        Ok(n)
    }

    /// What the log at `path` holds, read without creating anything (a
    /// missing file is [`LogProbe::default`]): the start-up consistency
    /// check between `node.json`, the log and the store (ADR 0004 D6).
    pub fn probe(path: &Path) -> Result<LogProbe, StoreError> {
        if !path.exists() {
            return Ok(LogProbe::default());
        }
        let db = Database::open(path).map_err(|e| open_err(path, e))?;
        let rt = db.begin_read()?;
        let entries = match rt.open_table(LOG) {
            Ok(t) => t.len()?,
            Err(redb::TableError::TableDoesNotExist(_)) => 0,
            Err(e) => return Err(e.into()),
        };
        let (vote, purged) = match rt.open_table(META) {
            Ok(t) => (t.get(K_VOTE)?.is_some(), t.get(K_PURGED)?.is_some()),
            Err(redb::TableError::TableDoesNotExist(_)) => (false, false),
            Err(e) => return Err(e.into()),
        };
        Ok(LogProbe {
            exists: true,
            vote,
            entries,
            purged,
        })
    }

    fn guard(&self) -> RwLockReadGuard<'_, Database> {
        self.db.read().unwrap_or_else(|p| p.into_inner())
    }

    /// A read transaction bound to the read side of the lock
    /// ([`Guarded`]: the compiler keeps the guard alive for as long as the
    /// transaction, so [`Self::compact_if_sparse`] can rely on no
    /// transaction of ours being open while it holds the write side).
    pub(crate) fn read_txn(&self) -> Result<Guarded<'_, ReadTransaction>, redb::TransactionError> {
        let guard = self.guard();
        self.check_open()?;
        let txn = guard.begin_read()?;
        Ok(Guarded { txn, _guard: guard })
    }

    /// A write transaction bound to the read side of the lock (see
    /// [`Self::read_txn`]); end it with [`Guarded::commit`].
    pub(crate) fn write_txn(
        &self,
    ) -> Result<Guarded<'_, WriteTransaction>, redb::TransactionError> {
        let guard = self.guard();
        self.check_open()?;
        let txn = guard.begin_write()?;
        Ok(Guarded { txn, _guard: guard })
    }

    /// Test-only: `compact_if_sparse` calls this while it holds the write
    /// side of the lock, before compacting (a test holds it open). While a
    /// gate is set the sparsity checks (floor, twice live, the cap) do not
    /// skip: a gated test is about the locking, and must reach the gate
    /// whatever redb's page accounting says on the machine at hand (#237).
    #[cfg(test)]
    pub(crate) fn set_compact_gate(&self, gate: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self
            .compact_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = gate;
    }

    /// Shrink the file once a purge left it mostly free pages: redb reuses
    /// freed pages but never returns them to the file system, so without
    /// this `raft.redb` keeps the high-water mark of every entry ever
    /// between two snapshots (measured: a corpus index left 3.4x the source
    /// on disk after the snapshot purged the whole log).
    ///
    /// Cheap when there is nothing to gain: a file that has not grown by
    /// [`COMPACT_SLACK`] since the last compaction is left alone after one
    /// `stat`. Otherwise it compacts only when the file is at least twice
    /// its live pages plus [`COMPACT_SLACK`], so a steady state does not
    /// compact on every purge. `Database::compact` commits with two-phase
    /// commits (crash safe: an interrupted compaction leaves a valid file).
    ///
    /// **Stall bound.** It holds the write side of the lock, so every log
    /// read and write (`append`, `save_vote`, `save_committed`) waits for
    /// it, and the Raft core awaits those. `purge` runs it in the
    /// background, so the core never awaits the compaction itself, but it
    /// may await an append queued behind it. So it runs only when the live
    /// log after the purge is at most [`COMPACT_MAX_LIVE`] (64 MiB): redb
    /// then rewrites at most that much plus a few fsynced commits, well
    /// under a second on a disk writing 100 MB/s, below the 1 s minimum
    /// election timeout. A larger live log is skipped (logged at info) and
    /// the next purge, with less left, tries again. Returns whether it
    /// compacted; a failure is logged, never fatal (the log is intact
    /// either way).
    pub fn compact_if_sparse(&self) -> bool {
        self.compact_sparse(false)
    }

    /// [`compact_if_sparse`](Self::compact_if_sparse) without the
    /// [`COMPACT_MAX_LIVE`] cap, for start-up, before the Raft core runs:
    /// nothing appends yet, so a large live log stalls nobody. Without it a
    /// log whose live part never gets under the cap (large entries kept
    /// below each snapshot, issues #330/#331: 260 MB live in a 16 GB file)
    /// never shrinks, restart or not.
    pub fn compact_on_start(&self) -> bool {
        self.compact_sparse(true)
    }

    fn compact_sparse(&self, uncapped: bool) -> bool {
        #[cfg(test)]
        self.record_skip(None);
        if self.closing.load(Ordering::SeqCst) {
            return self.skip("closing");
        }
        let file = self.file_bytes();
        let floor = self.compacted_bytes.load(Ordering::Relaxed);
        if file < floor.saturating_add(COMPACT_SLACK) && !self.gated() {
            return self.skip("under the floor");
        }
        // Exclusive from the first commit on: a write of openraft's that
        // waited behind one of these inside redb, and saw it fail on a full
        // disk, would panic. It waits out here instead.
        let mut db = self.db.write().unwrap_or_else(|p| p.into_inner());
        if self.closed.load(Ordering::SeqCst) {
            return self.skip("closed for a reopen");
        }
        let live = {
            // A purge's pages are released only by later commits: two
            // empty ones (as `compact` does itself) make `allocated_pages`
            // exact.
            let release = || -> Result<(), redb::Error> {
                for _ in 0..2 {
                    db.begin_write()?.commit()?;
                }
                Ok(())
            };
            let stats = release().and_then(|()| {
                let wt = db.begin_write()?;
                let s = wt.stats();
                wt.abort()?;
                Ok(s?)
            });
            match stats {
                Ok(s) => s.allocated_pages() * s.page_size() as u64,
                Err(e) => {
                    tracing::warn!(error = %e, "raft log: reading page stats failed");
                    return self.skip("page stats failed");
                }
            }
        };
        // Not worth it while the file is within twice its live data (redb
        // keeps a floor: its region layout and power-of-two value
        // allocations).
        if file < live.saturating_mul(2).saturating_add(COMPACT_SLACK) && !self.gated() {
            return self.skip("within twice live");
        }
        let max_live = self.max_live.load(Ordering::Relaxed);
        if live > max_live && !uncapped && !self.gated() {
            tracing::info!(
                file,
                live,
                max_live,
                "raft log: compaction skipped, the live log is too large to rewrite without \
                 stalling appends (a later purge retries)"
            );
            return self.skip("above the cap");
        }
        #[cfg(test)]
        {
            let gate = self
                .compact_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(g) = gate {
                g();
            }
        }
        if self.closing.load(Ordering::SeqCst) {
            return self.skip("closing");
        }
        let when = if uncapped {
            "at start-up"
        } else {
            "after a purge"
        };
        if uncapped {
            // Start-up waits for it (the node serves once it is done).
            tracing::info!(
                file,
                live,
                "raft log: compacting a mostly empty log file at start-up"
            );
        }
        // `compact` itself loops until a pass makes no progress. It is one
        // opaque call (redb does not expose its passes), so a ticker beside
        // it logs that it is still running, with the file's size so far,
        // for a large log (issue #340).
        let started = std::time::Instant::now();
        let ticker = self.progress_ticker(file, live, when, started);
        let res = db.compact();
        drop(ticker);
        drop(db);
        if let Err(e) = res {
            // redb's compaction commits with two-phase commits: the file is
            // valid as of its last completed commit (the log intact). As
            // before, the next purge retries only once the file has grown
            // by `COMPACT_SLACK` (a failing disk is not retried on every
            // purge); a start retries regardless.
            self.compacted_bytes
                .store(self.file_bytes(), Ordering::Relaxed);
            tracing::warn!(
                error = %e,
                took_ms = started.elapsed().as_millis() as u64,
                when,
                "raft log: compaction failed"
            );
            return self.skip("compaction failed");
        }
        let after = self.file_bytes();
        self.compacted_bytes.store(after, Ordering::Relaxed);
        tracing::info!(
            before = file,
            after,
            live,
            took_ms = started.elapsed().as_millis() as u64,
            when,
            "raft log compacted"
        );
        true
    }

    /// Logs "raft log: compaction in progress" every
    /// [`COMPACT_PROGRESS_EVERY`] (tests lower it) until dropped, on its own
    /// thread under the caller's subscriber. A compaction that ends sooner
    /// logs nothing more than its end (and, at start-up, its start: a
    /// compaction after a purge logs no start line).
    fn progress_ticker(
        &self,
        before: u64,
        live: u64,
        when: &'static str,
        started: std::time::Instant,
    ) -> ProgressTicker {
        let every = std::time::Duration::from_millis(self.progress_every.load(Ordering::Relaxed));
        let path = self.path.clone();
        let (stop, rx) = std::sync::mpsc::channel::<()>();
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        let thread = std::thread::Builder::new()
            .name("raft-log-compact-progress".into())
            .spawn(move || {
                tracing::dispatcher::with_default(&dispatch, || {
                    let mut ticks = 0u64;
                    while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                        rx.recv_timeout(every)
                    {
                        ticks += 1;
                        // The file shrinks as redb moves pages down and
                        // truncates the free tail.
                        let file = std::fs::metadata(&path).map_or(0, |m| m.len());
                        tracing::info!(
                            before,
                            file,
                            live,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            ticks,
                            when,
                            "raft log: compaction in progress"
                        );
                    }
                })
            });
        match thread {
            Ok(t) => ProgressTicker {
                stop: Some(stop),
                thread: Some(t),
            },
            Err(e) => {
                // Only the progress lines are lost.
                tracing::warn!(error = %e, "raft log: no compaction progress ticker");
                ProgressTicker {
                    stop: None,
                    thread: None,
                }
            }
        }
    }

    /// Test-only: lower [`COMPACT_PROGRESS_EVERY`].
    #[doc(hidden)]
    pub fn set_compact_progress_every(&self, every: std::time::Duration) {
        self.progress_every
            .store(every.as_millis().max(1) as u64, Ordering::Relaxed);
    }

    // Skip bookkeeping for `compact_if_sparse` (the reasons are test-only).

    /// `compact_if_sparse` gives up for `_reason`: records it (in tests)
    /// and returns false.
    fn skip(&self, _reason: &'static str) -> bool {
        #[cfg(test)]
        self.record_skip(Some(_reason));
        false
    }

    /// Test-only: set (or with `None`, clear) the reason `last_skip` reports.
    #[cfg(test)]
    fn record_skip(&self, reason: Option<&'static str>) {
        *self
            .last_skip
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = reason;
    }

    /// Test-only: why the last `compact_if_sparse` skipped, if it did.
    #[cfg(test)]
    pub(crate) fn last_skip(&self) -> Option<&'static str> {
        *self
            .last_skip
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A test gate is set (see [`Self::set_compact_gate`]); always false
    /// outside tests.
    fn gated(&self) -> bool {
        #[cfg(test)]
        {
            self.compact_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    /// Whether a background compaction (started by a purge) is running.
    pub fn is_compacting(&self) -> bool {
        self.compacting.is_running()
    }

    /// Wait (blocking) until no background compaction runs; false on
    /// timeout. Shutdown calls it, so the file can be reopened after.
    pub fn wait_compaction(&self, timeout: std::time::Duration) -> bool {
        self.compacting.wait_idle(timeout)
    }

    /// Test-only: lower [`COMPACT_MAX_LIVE`].
    #[doc(hidden)]
    pub fn set_compact_max_live(&self, bytes: u64) {
        self.max_live.store(bytes, Ordering::Relaxed);
    }

    fn check_open(&self) -> Result<(), redb::TransactionError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(redb::TransactionError::Storage(
                redb::StorageError::PreviousIo,
            ));
        }
        Ok(())
    }

    /// Close and reopen the log's redb database (story 67): after an I/O
    /// error (a full disk) redb answers every later operation `PreviousIo`
    /// until the database is reopened, and the reopen repairs the file if
    /// the failed commit left it needing it. Holds the write side of the
    /// lock throughout, so no transaction sees the database in between;
    /// if the reopen fails, every transaction answers `PreviousIo` until a
    /// later call succeeds.
    pub fn reopen_db(&self) -> Result<(), StoreError> {
        let mut g = self.db.write().unwrap_or_else(|p| p.into_inner());
        self.closed.store(true, Ordering::SeqCst);
        // The old database must be dropped (releasing its file lock)
        // before the file is opened again: an empty in-memory one holds
        // its place meanwhile, never used (`closed` is set).
        let placeholder = Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .map_err(|e| open_err(&self.path, e))?;
        drop(std::mem::replace(&mut *g, placeholder));
        let open = || match &self.reopen_backend {
            Some(f) => {
                Database::builder().create_with_backend(crate::powercut::DynBackend(f(&self.path)))
            }
            None => Database::create(&self.path),
        };
        // redb 2.6.3 can panic in here when the volume fills up during its
        // repair (an assertion as it rolls the repair back). Nothing of that
        // database is left, and opening it again repairs it again, so it
        // counts as one more `PreviousIo`: tried again, but not for ever.
        let db = std::panic::catch_unwind(std::panic::AssertUnwindSafe(open))
            .map_err(|p| {
                StoreError::Storage(format!(
                    "opening the raft log panicked ({}): {}",
                    graph_store::panic_message(&*p),
                    redb::StorageError::PreviousIo
                ))
            })?
            .map_err(|e| open_err(&self.path, e))?;
        *g = db;
        self.closed.store(false, Ordering::SeqCst);
        tracing::warn!(path = %self.path.display(), "raft log reopened after an I/O error");
        Ok(())
    }

    /// Test-only: [`reopen_db`](Self::reopen_db) opens this backend.
    pub fn set_reopen_backend(&mut self, f: Option<crate::powercut::BackendFactory>) {
        self.reopen_backend = f;
    }

    /// `f`, retried in place on a full disk (and on `PreviousIo`, after a
    /// reopen) through the node's [`DiskStall`](super::disk_stall::DiskStall).
    fn retried<T>(
        &self,
        src: super::disk_stall::StallSource,
        mut f: impl FnMut(&Self) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        self.stall.retry(
            src,
            || {
                // A reopen that failed (redb's repair met the full disk)
                // is tried again first, and its own error is the answer
                // (a disk-full one keeps the retry going).
                if self.closed.load(Ordering::SeqCst) {
                    self.reopen_db().map_err(write_err)?;
                }
                f(self)
            },
            || {
                if let Err(e) = self.reopen_db() {
                    tracing::warn!(error = %e, "raft log: reopen failed; retrying");
                }
            },
        )
    }

    /// The read `f`, for a caller on a runtime worker. A write that met a
    /// full disk leaves the database answering `PreviousIo` until it is
    /// reopened. The core retries its own writes, but a leader's
    /// replication tasks read the log beside them, a compaction can be the
    /// write that failed, and openraft stops the node on any error of a
    /// read: it is then retried like the writes, on the blocking pool.
    async fn reading<T: Send + 'static>(
        &self,
        f: impl Fn(&Self) -> Result<T, StorageError> + Send + 'static,
    ) -> Result<T, StorageError> {
        match f(self) {
            Err(e) if graph_proto::error::is_previous_io(&e.to_string()) => {}
            r => return r,
        }
        self.blocking(move |s| {
            s.stall.retry_read(
                || {
                    if s.closed.load(Ordering::SeqCst) {
                        s.reopen_db().map_err(write_err)?;
                    }
                    f(&s)
                },
                || {
                    if let Err(e) = s.reopen_db() {
                        tracing::warn!(error = %e, "raft log: reopen failed; retrying");
                    }
                },
            )
        })
        .await
    }

    /// The node's disk-full stall state: an append that fails with a
    /// disk-full error is retried in place instead of stopping the node.
    pub fn set_disk_stall(&mut self, stall: super::disk_stall::DiskStall) {
        self.stall = stall;
    }

    /// Record every append's commit and flush callback (tests only).
    pub fn set_observer(&mut self, observer: Option<AppendObserver>) {
        self.observer = observer;
    }

    /// The last committed index this node persisted (`save_committed`).
    pub fn committed_index(&self) -> Option<u64> {
        self.meta::<Option<LogId>>(K_COMMITTED)
            .ok()
            .flatten()
            .flatten()
            .map(|l| l.index)
    }

    /// The log file's size on disk.
    pub fn file_bytes(&self) -> u64 {
        std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0)
    }

    fn meta<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>, StorageError> {
        let rt = self.read_txn().map_err(read_err)?;
        let t = rt.open_table(META).map_err(read_err)?;
        match t.get(key).map_err(read_err)? {
            None => Ok(None),
            Some(v) => serde_json::from_slice(v.value())
                .map(Some)
                .map_err(read_err),
        }
    }

    fn set_meta<T: serde::Serialize>(&self, key: &str, value: &T) -> Result<(), StorageError> {
        let bytes = serde_json::to_vec(value).map_err(write_err)?;
        let wt = self.write_txn().map_err(write_err)?;
        {
            let mut t = wt.open_table(META).map_err(write_err)?;
            t.insert(key, bytes.as_slice()).map_err(write_err)?;
        }
        self.commit(wt)
    }

    fn last_log_id(&self) -> Result<Option<LogId>, StorageError> {
        let rt = self.read_txn().map_err(read_err)?;
        let t = rt.open_table(LOG).map_err(read_err)?;
        let last = t.last().map_err(read_err)?;
        let out = match &last {
            None => None,
            Some((_, v)) => Some(decode_entry(v.value()).map_err(read_err)?.log_id),
        };
        drop(last);
        Ok(out)
    }

    /// Commit a write of openraft's, with the purge the store has released
    /// since the last one, if any.
    fn commit(&self, wt: Guarded<'_, WriteTransaction>) -> Result<(), StorageError> {
        let released = self.purge_gate.released();
        if let Some(upto) = released {
            Self::purge_in(&wt, upto, upto.index)?;
        }
        wt.commit().map_err(write_err)?;
        if let Some(upto) = released {
            self.purge_gate.done(upto);
            self.compact_in_background();
        }
        Ok(())
    }

    /// Delete `range` of indexes in one transaction.
    fn delete_range(&self, lo: Bound<u64>, hi: Bound<u64>) -> Result<(), StorageError> {
        let wt = self.write_txn().map_err(write_err)?;
        {
            let mut t = wt.open_table(LOG).map_err(write_err)?;
            let keys: Vec<u64> = t
                .range::<u64>((lo, hi))
                .map_err(write_err)?
                .map(|r| r.map(|(k, _)| k.value()))
                .collect::<Result<_, _>>()
                .map_err(write_err)?;
            for k in keys {
                t.remove(k).map_err(write_err)?;
            }
        }
        self.commit(wt)
    }

    /// Put `e` in the log directly (unit tests: openraft's flush callback
    /// cannot be built outside openraft).
    #[cfg(test)]
    pub(crate) fn insert_for_test(&self, e: &Entry) {
        let wt = self.write_txn().unwrap();
        wt.open_table(LOG)
            .unwrap()
            .insert(e.log_id.index, encode_entry(e).as_slice())
            .unwrap();
        wt.commit().unwrap();
    }

    /// The index of the last purged entry (`None`: nothing purged).
    pub fn last_purged_index(&self) -> Result<Option<u64>, StoreError> {
        let io = |e: StorageError| StoreError::Storage(format!("raft log: {e}"));
        let purged: Option<LogId> = self.meta(K_PURGED).map_err(io)?;
        Ok(purged.map(|l| l.index))
    }

    /// The last log index: the last entry's, else the purge point's.
    pub fn last_index(&self) -> Result<Option<u64>, StoreError> {
        let io = |e: StorageError| StoreError::Storage(format!("raft log: {e}"));
        Ok(self.log_state().map_err(io)?.last_log_id.map(|l| l.index))
    }

    fn log_state(&self) -> Result<LogState<TypeConfig>, StorageError> {
        let last_purged_log_id: Option<LogId> = self.meta(K_PURGED)?;
        Ok(LogState {
            last_purged_log_id,
            last_log_id: self.last_log_id()?.or(last_purged_log_id),
        })
    }

    fn entries_in(&self, range: (Bound<u64>, Bound<u64>)) -> Result<Vec<Entry>, StorageError> {
        let rt = self.read_txn().map_err(read_err)?;
        let t = rt.open_table(LOG).map_err(read_err)?;
        let mut out = Vec::new();
        for row in t.range::<u64>(range).map_err(read_err)? {
            let (_, v) = row.map_err(read_err)?;
            out.push(decode_entry(v.value()).map_err(read_err)?);
        }
        Ok(out)
    }

    /// Entries in the log right now (tests and status).
    pub fn len(&self) -> Result<u64, StoreError> {
        let rt = self.read_txn()?;
        Ok(rt.open_table(LOG)?.len()?)
    }

    pub fn is_empty(&self) -> Result<bool, StoreError> {
        Ok(self.len()? == 0)
    }

    /// Test-only: every stored byte of the log, raw (each entry by index,
    /// and the vote, committed and purge point by key), to check that a
    /// crash and a repair left the log exactly as it was.
    #[doc(hidden)]
    pub fn contents(&self) -> Result<LogContents, StoreError> {
        let rt = self.read_txn()?;
        let mut out = LogContents::default();
        for row in rt.open_table(LOG)?.iter()? {
            let (k, v) = row?;
            out.entries.insert(k.value(), v.value().to_vec());
        }
        for row in rt.open_table(META)?.iter()? {
            let (k, v) = row?;
            out.meta.insert(k.value().to_string(), v.value().to_vec());
        }
        Ok(out)
    }
}

/// [`RedbLogStore::contents`]: the log's stored bytes.
#[doc(hidden)]
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LogContents {
    /// Encoded entries by index.
    pub entries: std::collections::BTreeMap<u64, Vec<u8>>,
    /// `vote`, `committed`, `last_purged` (serde_json), as saved.
    pub meta: std::collections::BTreeMap<String, Vec<u8>>,
}

/// Short enough for a failed `assert_eq!`: each entry as its length and a
/// hash of its bytes (entries run to megabytes), the metadata in full.
impl Debug for LogContents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use std::hash::{Hash, Hasher};
        let entries: std::collections::BTreeMap<u64, (usize, u64)> = self
            .entries
            .iter()
            .map(|(k, v)| {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                v.hash(&mut h);
                (*k, (v.len(), h.finish()))
            })
            .collect();
        let meta: std::collections::BTreeMap<&str, String> = self
            .meta
            .iter()
            .map(|(k, v)| (k.as_str(), String::from_utf8_lossy(v).into_owned()))
            .collect();
        f.debug_struct("LogContents")
            .field("entries (len, hash)", &entries)
            .field("meta", &meta)
            .finish()
    }
}

impl RaftLogReader<TypeConfig> for RedbLogStore {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + Debug + Send>(
        &mut self,
        range: RB,
    ) -> Result<Vec<Entry>, StorageError> {
        let range = (range.start_bound().cloned(), range.end_bound().cloned());
        self.reading(move |s| s.entries_in(range)).await
    }
}

impl RaftLogStorage<TypeConfig> for RedbLogStore {
    type LogReader = Self;

    async fn get_log_state(&mut self) -> Result<LogState<TypeConfig>, StorageError> {
        self.log_state()
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &Vote<NodeId>) -> Result<(), StorageError> {
        let vote = *vote;
        self.blocking(move |s| {
            s.retried(super::disk_stall::StallSource::LogMeta, |s| {
                s.set_meta(K_VOTE, &vote)
                    .map_err(|e| StorageIOError::write_vote(AnyError::new(&e)).into())
            })
        })
        .await
    }

    async fn read_vote(&mut self) -> Result<Option<Vote<NodeId>>, StorageError> {
        self.meta(K_VOTE)
            .map_err(|e| StorageIOError::read_vote(AnyError::new(&e)).into())
    }

    async fn save_committed(&mut self, committed: Option<LogId>) -> Result<(), StorageError> {
        self.blocking(move |s| {
            s.retried(super::disk_stall::StallSource::LogMeta, |s| {
                s.set_meta(K_COMMITTED, &committed)
            })
        })
        .await
    }

    async fn read_committed(&mut self) -> Result<Option<LogId>, StorageError> {
        self.meta(K_COMMITTED)
    }

    async fn append<I>(
        &mut self,
        entries: I,
        callback: LogFlushed<TypeConfig>,
    ) -> Result<(), StorageError>
    where
        I: IntoIterator<Item = <TypeConfig as RaftTypeConfig>::Entry> + Send,
        I::IntoIter: Send,
    {
        let entries: Vec<Entry> = entries.into_iter().collect();
        if let Some(first) = entries.first() {
            if let Err(e) = self.wait_for_place(first.log_id.index).await {
                callback.log_io_completed(Err(std::io::Error::other(e.to_string())));
                return Err(e);
            }
        }
        // The redb commit fsyncs: off the runtime workers (openraft awaits
        // this on its own task, so nothing else of the node waits on it).
        let written = self
            .blocking(move |s| {
                // A disk-full error is retried in place (the transaction
                // rolled back, so nothing of the entries is in the log);
                // any other error stops the node (story 67, DiskStall).
                let stall = s.stall.clone();
                // Only entries a client wrote grow the log by much; the
                // blank and membership entries of an election or a change
                // are let through below the floor (a node short of space
                // must still be able to elect and be elected).
                let normal = entries
                    .iter()
                    .any(|e| matches!(e.payload, EntryPayload::Normal(_)));
                s.retried(super::disk_stall::StallSource::LogAppend, |s| {
                    if normal {
                        // Below --min-free-disk: stall before redb meets
                        // ENOSPC (which would poison the database).
                        stall.precheck("raft log append").map_err(write_err)?;
                    }
                    let profile = super::profile::enabled();
                    let started = profile.then(std::time::Instant::now);
                    let wt = s.write_txn().map_err(write_err)?;
                    let mut last = 0u64;
                    {
                        let mut t = wt.open_table(LOG).map_err(write_err)?;
                        for e in &entries {
                            let enc = encode_entry(e);
                            last = e.log_id.index;
                            t.insert(e.log_id.index, enc.as_slice())
                                .map_err(write_err)?;
                        }
                    }
                    if let Some(e) = stall.injected(super::disk_stall::StallSource::LogAppend) {
                        // Testing: the commit's fsync found the disk full.
                        wt.abort().map_err(write_err)?;
                        return Err(write_err(e));
                    }
                    // `Immediate` durability: the commit returns once the
                    // entries are fsynced, and only then is the flush
                    // reported (D7).
                    let encoded = started.map(|t| t.elapsed());
                    s.commit(wt)?;
                    if let (Some(t), Some(encode)) = (started, encoded) {
                        // Issue #319: encode+insert vs the commit (fsync).
                        super::profile::record_append(encode, t.elapsed() - encode);
                    }
                    if let Some(o) = &s.observer {
                        o(AppendEvent::Committed { last_index: last });
                    }
                    Ok(last)
                })
            })
            .await;
        match written {
            Ok(last_index) => {
                // The observer sees the flush report as a wrapper around the
                // callback: after the commit, right before openraft learns.
                if let Some(o) = &self.observer {
                    o(AppendEvent::Flushed { last_index });
                }
                callback.log_io_completed(Ok(()));
                Ok(())
            }
            Err(e) => {
                callback.log_io_completed(Err(std::io::Error::other(e.to_string())));
                Err(e)
            }
        }
    }

    async fn truncate(&mut self, log_id: LogId) -> Result<(), StorageError> {
        self.blocking(move |s| {
            s.retried(super::disk_stall::StallSource::LogMeta, |s| {
                s.delete_range(Bound::Included(log_id.index), Bound::Unbounded)
            })
        })
        .await
    }

    /// Durable on return, unless the store does not hold everything up to
    /// `log_id` yet (a snapshot install under way): then it is done with the
    /// first write to the log after the store does (see the module docs).
    async fn purge(&mut self, log_id: LogId) -> Result<(), StorageError> {
        let now = self.purge_gate.ask(log_id);
        if now != Some(log_id) {
            tracing::debug!(upto = log_id.index, "the log purge waits for the store");
        }
        let Some(upto) = now else {
            return Ok(());
        };
        self.blocking(move |s| {
            s.purge_entries(upto, upto.index)?;
            s.purge_gate.done(upto);
            Ok(())
        })
        .await?;
        self.compact_in_background();
        Ok(())
    }
}

impl RedbLogStore {
    /// From now on hold back purges above what the store holds: everything
    /// up to `store_at` now (`None`: nothing), and what the returned handle
    /// reports later.
    pub fn track_store(&self, store_at: Option<u64>) -> StoreProgress {
        self.purge_gate.lock().store_next = Some(store_at.map_or(0, |at| at + 1));
        StoreProgress {
            gate: Arc::clone(&self.purge_gate),
        }
    }

    /// The index of a purge that openraft counts as done and that has not
    /// run yet: nothing reads the entries up to it any more.
    pub fn pending_purge(&self) -> Option<u64> {
        self.purge_gate.lock().held.map(|h| h.index)
    }

    /// Return once an entry at `first` can be written without leaving a
    /// hole below it.
    ///
    /// The one hole that is due to close is the one of an install: its
    /// purge is held, and the entries below the snapshot are only in the
    /// snapshot. An entry written above it now, and acknowledged, would be
    /// lost by a crash before the store is swapped, so this waits for the
    /// install (or its failure). openraft 0.9.25 should never come to that:
    /// right after the purge it queues its answer to the leader, which waits
    /// for the install, and every later command waits behind it. Every other
    /// append, also one while a purge is held, goes ahead; a purge that is
    /// released runs with the append, so it leaves no hole.
    ///
    /// Any other hole is an error, before anything is written: entries were
    /// lost (say, the data directory was put back to an older copy while the
    /// leader counts on the newer log), and a log with a hole never starts
    /// again. A log store on its own, with no store tracked, takes what it is
    /// given: openraft's storage suite writes logs with holes.
    async fn wait_for_place(&self, first: u64) -> Result<(), StorageError> {
        let mut changed = self.purge_gate.changed.subscribe();
        loop {
            changed.borrow_and_update();
            let (held, released) = {
                let g = self.purge_gate.lock();
                if g.store_next.is_none() {
                    return Ok(());
                }
                (g.held, g.released())
            };
            let last = self.reading(Self::log_state).await?.last_log_id;
            // By index: a lost entry of a higher term may be the last one.
            let next = [last, released].into_iter().flatten().map(|l| l.index + 1);
            let next = next.max().unwrap_or(0);
            if first <= next {
                return Ok(());
            }
            if held.is_none() {
                return Err(write_err(std::io::Error::other(format!(
                    "refused to write entries from {first}: this node's Raft log {}, so the \
                     entries between are lost (was its data directory put back \
                     to an older copy?). Remove the node from the cluster, clear its data \
                     directory and join it again",
                    last.map_or("is empty".to_string(), |l| format!("ends at {}", l.index))
                ))));
            }
            // Cannot fail: `self` keeps the sender.
            let _ = changed.changed().await;
        }
    }

    /// Whether the log's past reaches `marker`, the store's position: it
    /// holds exactly that entry, or it is purged up to there or beyond.
    /// `false`: the store got there by a snapshot.
    pub fn reaches(&self, marker: &LogId) -> Result<bool, StoreError> {
        Ok(self.last_purged_index()?.is_some_and(|p| p >= marker.index)
            || self.entry_id(marker.index)?.as_ref() == Some(marker))
    }

    fn entry_id(&self, index: u64) -> Result<Option<LogId>, StoreError> {
        let rt = self.read_txn()?;
        let t = rt.open_table(LOG)?;
        let id = match t.get(index)? {
            Some(v) => Some(
                decode_entry(v.value())
                    .map_err(|e| StoreError::Corrupt(format!("raft log entry {index}: {e}")))?
                    .log_id,
            ),
            None => None,
        };
        Ok(id)
    }

    /// Before openraft starts (blocking): finish what a crash between an
    /// install's swap of the store and its held purge left. If the log does
    /// not [reach](Self::reaches) the store's `marker`, everything up to the
    /// marker is purged: the store holds it. openraft cleans up only when
    /// the last log id is below the marker, term first, so it keeps an
    /// uncommitted entry of a higher term at a lower index, and the next
    /// append would leave a hole above it.
    ///
    /// An entry at the marker's index with another id is of a branch that
    /// lost (the marker is committed), and so is all that follows it: the
    /// whole log goes. Returns whether anything was purged.
    pub fn fit_to_store(&self, marker: LogId) -> Result<bool, StoreError> {
        if self.reaches(&marker)? {
            return Ok(false);
        }
        let conflict = self.entry_id(marker.index)?.is_some();
        let last = self.last_index()?;
        let upto = if conflict { u64::MAX } else { marker.index };
        self.purge_entries(marker, upto)
            .map_err(|e| StoreError::Storage(format!("raft log: {e}")))?;
        tracing::info!(
            marker = marker.index,
            log_last = last,
            conflict,
            "purged the Raft log up to the store, which got there by a snapshot"
        );
        Ok(true)
    }

    /// Record the purge point `log_id` and delete the entries up to index
    /// `upto`, in one transaction, durable on return (blocking).
    fn purge_entries(&self, log_id: LogId, upto: u64) -> Result<(), StorageError> {
        self.retried(super::disk_stall::StallSource::LogMeta, |s| {
            let wt = s.write_txn().map_err(write_err)?;
            Self::purge_in(&wt, log_id, upto)?;
            wt.commit().map_err(write_err)
        })
    }

    fn purge_in(wt: &WriteTransaction, log_id: LogId, upto: u64) -> Result<(), StorageError> {
        let bytes = serde_json::to_vec(&log_id).map_err(write_err)?;
        let mut meta = wt.open_table(META).map_err(write_err)?;
        meta.insert(K_PURGED, bytes.as_slice()).map_err(write_err)?;
        let mut t = wt.open_table(LOG).map_err(write_err)?;
        let keys: Vec<u64> = t
            .range::<u64>(..=upto)
            .map_err(write_err)?
            .map(|r| r.map(|(k, _)| k.value()))
            .collect::<Result<_, _>>()
            .map_err(write_err)?;
        for k in keys {
            t.remove(k).map_err(write_err)?;
        }
        Ok(())
    }

    /// [`compact_if_sparse`](Self::compact_if_sparse) after a purge.
    ///
    /// In the background: the Raft core awaits `purge`, and a compaction
    /// may take long enough to delay its heartbeats past an election
    /// timeout. At most one runs at a time.
    /// Its clone holds no `Owner`: dropping the caller's last handle waits
    /// for it (see `Owner`), so the file is closed on return.
    fn compact_in_background(&self) {
        if self.compacting.start() {
            let mut s = self.clone();
            s.owner = None;
            let done = BusyGuard(Arc::clone(&self.compacting));
            tokio::task::spawn_blocking(move || {
                s.compact_if_sparse();
                // Release the database before saying it is done.
                drop(s);
                drop(done);
            });
        }
    }

    /// Run a committing (fsyncing) body on the blocking pool.
    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(RedbLogStore) -> Result<T, StorageError> + Send + 'static,
    ) -> Result<T, StorageError> {
        let s = self.clone();
        tokio::task::spawn_blocking(move || f(s))
            .await
            .map_err(|e| write_err(std::io::Error::other(format!("log task: {e}"))))?
    }
}

#[cfg(test)]
#[path = "log_store_crash_tests.rs"]
mod crash_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_golden_bytes() {
        let e = Entry {
            log_id: LogId::new(CommittedLeaderId::new(2, 1), 5),
            payload: EntryPayload::Normal(LogRequest {
                command: vec![0xAA, 0xBB],
            }),
        };
        let bytes = encode_entry(&e);
        let mut want = vec![1u8];
        want.extend_from_slice(&2u64.to_le_bytes());
        want.extend_from_slice(&1u64.to_le_bytes());
        want.extend_from_slice(&5u64.to_le_bytes());
        want.extend_from_slice(&[0xAA, 0xBB]);
        assert_eq!(bytes, want);
        assert_eq!(decode_entry(&bytes).unwrap(), e);
        let blank = Entry {
            log_id: LogId::new(CommittedLeaderId::new(0, 0), 0),
            payload: EntryPayload::Blank,
        };
        assert_eq!(encode_entry(&blank), vec![0u8; 25]);
        assert_eq!(decode_entry(&encode_entry(&blank)).unwrap(), blank);
        assert!(decode_entry(&[1, 2, 3]).is_err());
        let mut bad = encode_entry(&blank);
        bad[0] = 9;
        assert!(decode_entry(&bad).is_err());
    }

    #[test]
    fn membership_entry_round_trips() {
        let m = Membership::new(
            vec![[1u64].into_iter().collect()],
            [(1u64, openraft::impls::BasicNode::new("h:1"))]
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let e = Entry {
            log_id: LogId::new(CommittedLeaderId::new(1, 1), 1),
            payload: EntryPayload::Membership(m),
        };
        assert_eq!(decode_entry(&encode_entry(&e)).unwrap(), e);
    }

    fn blank(index: u64) -> Entry {
        Entry {
            log_id: at(1, index),
            payload: EntryPayload::Blank,
        }
    }

    /// A log of `n` entries (from 0) over a volume that can fill up.
    fn log_on_a_disk(d: &Path, n: u64) -> (RedbLogStore, crate::full_disk::FullDisk) {
        let path = d.join("raft.redb");
        let entries: Vec<LogId> = (0..n).map(|i| at(1, i)).collect();
        drop(log_of(d, &entries));
        let disk = crate::full_disk::FullDisk::new();
        let f = disk.factory();
        let mut log = RedbLogStore::open_with(&path, Some(f(&path))).unwrap();
        log.set_reopen_backend(Some(f));
        (log, disk)
    }

    /// Issue #480: a purge above the store is held back, on disk too, until
    /// the store is reported there, and then runs with openraft's next
    /// write; one the store covers runs at once.
    #[tokio::test]
    async fn a_purge_waits_for_the_store() {
        let d = tempfile::tempdir().unwrap();
        let entries: Vec<LogId> = (0..=6).map(|i| at(1, i)).collect();
        let mut log = log_of(d.path(), &entries);
        let progress = log.track_store(Some(3));
        let vote = Vote::new(1, 1);
        log.purge(at(1, 2)).await.unwrap();
        assert_eq!(log.last_purged_index().unwrap(), Some(2));
        assert_eq!(log.pending_purge(), None);
        log.purge(at(1, 9)).await.unwrap();
        progress.reached(8);
        log.save_vote(&vote).await.unwrap();
        assert_eq!(log.last_purged_index().unwrap(), Some(2));
        assert_eq!(ids(&log), entries[3..], "every entry above 2 is there");
        progress.reached(9);
        assert_eq!(log.last_purged_index().unwrap(), Some(2), "only released");
        assert_eq!(log.pending_purge(), Some(9));
        log.save_vote(&vote).await.unwrap();
        assert_eq!(log.last_purged_index().unwrap(), Some(9));
        assert!(log.is_empty().unwrap());
        assert_eq!(log.pending_purge(), None);
        // Once.
        log.insert_for_test(&blank(10));
        progress.reached(10);
        log.save_vote(&vote).await.unwrap();
        assert_eq!(log.last_purged_index().unwrap(), Some(9));
    }

    /// An install that fails drops the purge that waited for it, not one
    /// that the store had already reached.
    #[tokio::test]
    async fn a_failed_install_keeps_a_purge_already_released() {
        let d = tempfile::tempdir().unwrap();
        let entries: Vec<LogId> = (0..=6).map(|i| at(1, i)).collect();
        let mut log = log_of(d.path(), &entries);
        let progress = log.track_store(Some(1));
        log.purge(at(1, 3)).await.unwrap();
        progress.reached(3);
        progress.failed();
        assert_eq!(log.pending_purge(), Some(3));
        log.save_vote(&Vote::new(1, 1)).await.unwrap();
        assert_eq!(log.last_purged_index().unwrap(), Some(3));
        log.purge(at(1, 5)).await.unwrap();
        progress.failed();
        assert_eq!(log.pending_purge(), None);
    }

    /// redb 2.6.3 can panic while it opens a file that needs a repair on a
    /// volume that fills up. The write that wanted the log reopened tries
    /// again, and the node does not stop. (The panic itself comes from the
    /// backend here: redb's own needs a full disk at one exact write.)
    #[tokio::test(flavor = "multi_thread")]
    async fn a_panic_while_the_log_is_reopened_is_tried_again() {
        let d = tempfile::tempdir().unwrap();
        let (mut log, disk) = log_on_a_disk(d.path(), 6);
        let (opens, open) = (Arc::new(AtomicU64::new(0)), disk.factory());
        log.set_reopen_backend(Some(Arc::new({
            let (opens, disk) = (Arc::clone(&opens), disk.clone());
            move |path: &Path| {
                disk.set_log_full(false);
                if opens.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("testing: redb panics in its repair");
                }
                open(path)
            }
        })));
        disk.set_log_full(true);
        let vote = Vote::new(4, 1);
        log.save_vote(&vote).await.unwrap();
        assert_eq!(opens.load(Ordering::SeqCst), 2);
        assert_eq!(log.read_vote().await.unwrap(), Some(vote));
        assert_eq!(ids(&log).len(), 6);
    }

    /// Every write that openraft makes carries out a released purge, in its
    /// own transaction.
    #[tokio::test]
    async fn every_write_runs_a_released_purge() {
        use openraft::storage::RaftLogStorageExt;
        for op in 0..5 {
            let d = tempfile::tempdir().unwrap();
            let entries: Vec<LogId> = (0..=5).map(|i| at(1, i)).collect();
            let mut log = log_of(d.path(), &entries);
            let progress = log.track_store(Some(1));
            log.purge(at(1, 3)).await.unwrap();
            progress.reached(3);
            let mut left = vec![at(1, 4), at(1, 5)];
            match op {
                0 => {
                    woken(std::pin::pin!(log.blocking_append([blank(6)])))
                        .await
                        .unwrap();
                    left.push(at(1, 6));
                }
                1 => log.save_vote(&Vote::new(4, 1)).await.unwrap(),
                2 => log.save_committed(Some(at(1, 5))).await.unwrap(),
                3 => {
                    log.truncate(at(1, 5)).await.unwrap();
                    left.pop();
                }
                // Itself held: the one released before it still runs.
                _ => log.purge(at(1, 8)).await.unwrap(),
            }
            assert_eq!(log.last_purged_index().unwrap(), Some(3), "op {op}");
            assert_eq!(ids(&log), left, "op {op}");
            assert_eq!(log.pending_purge(), (op == 4).then_some(8), "op {op}");
        }
    }

    /// The log ends with an entry of a deposed leader's higher term below an
    /// installed snapshot: the first append above it purges that too.
    #[tokio::test]
    async fn an_append_after_an_install_drops_a_lost_entry() {
        use openraft::storage::RaftLogStorageExt;
        let d = tempfile::tempdir().unwrap();
        let mut log = log_of(d.path(), &[at(1, 0), at(1, 1), at(3, 2)]);
        let progress = log.track_store(Some(1));
        log.purge(at(2, 9)).await.unwrap();
        progress.reached(9);
        let mut next = blank(10);
        next.log_id = at(4, 10);
        woken(std::pin::pin!(log.blocking_append([next])))
            .await
            .unwrap();
        assert_eq!(ids(&log), [at(4, 10)]);
        assert_eq!(log.last_purged_index().unwrap(), Some(9));
    }

    /// A store with nothing in it yet covers no purge, not even one at 0.
    #[tokio::test]
    async fn a_purge_at_0_waits_for_a_store_with_no_marker() {
        let d = tempfile::tempdir().unwrap();
        let mut log = log_of(d.path(), &[at(1, 0)]);
        let progress = log.track_store(None);
        log.purge(at(1, 0)).await.unwrap();
        log.save_vote(&Vote::new(1, 1)).await.unwrap();
        assert_eq!(log.last_purged_index().unwrap(), None);
        progress.reached(0);
        log.save_vote(&Vote::new(1, 1)).await.unwrap();
        assert_eq!(log.last_purged_index().unwrap(), Some(0));
    }

    /// The store's position never goes back, and neither does the purge
    /// point: a purge that runs at once leaves no older one to run later.
    #[tokio::test]
    async fn neither_the_store_nor_the_purge_point_goes_back() {
        let d = tempfile::tempdir().unwrap();
        let entries: Vec<LogId> = (0..=9).map(|i| at(1, i)).collect();
        let mut log = log_of(d.path(), &entries);
        let progress = log.track_store(Some(1));
        log.purge(at(1, 7)).await.unwrap();
        progress.reached(8);
        progress.reached(2);
        log.purge(at(1, 8)).await.unwrap();
        assert_eq!(log.last_purged_index().unwrap(), Some(8), "not held");
        log.save_vote(&Vote::new(1, 1)).await.unwrap();
        assert_eq!(log.last_purged_index().unwrap(), Some(8));
        assert_eq!(ids(&log), [at(1, 9)]);
    }

    /// A released purge that frees most of the file compacts it, like any
    /// other.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_released_purge_compacts_the_log() {
        let d = tempfile::tempdir().unwrap();
        let mut log = RedbLogStore::open(&d.path().join("raft.redb")).unwrap();
        fill_24_mib(&log);
        let before = log.file_bytes();
        let progress = log.track_store(Some(0));
        log.purge(at(1, 22)).await.unwrap();
        log.save_vote(&Vote::new(1, 1)).await.unwrap();
        wait_compacted(&log);
        assert!(log.file_bytes() >= before, "held");
        progress.reached(22);
        log.save_vote(&Vote::new(1, 1)).await.unwrap();
        wait_compacted(&log);
        let after = log.file_bytes();
        assert!(after < 12 << 20, "{after} B left of {before} B");
    }

    /// The volume is full when a released purge runs: the write it runs with
    /// is retried until there is room for both, and a stop meanwhile leaves
    /// a log that the next start fits to the store.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_released_purge_on_a_full_disk_waits_for_room_or_the_stop() {
        for stop in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let (mut log, disk) = log_on_a_disk(d.path(), 6);
            let stall = super::super::disk_stall::DiskStall::new();
            log.set_disk_stall(stall.clone());
            let progress = log.track_store(Some(5));
            log.purge(at(1, 9)).await.unwrap();
            progress.reached(9);
            disk.set_log_full(true);
            let mut l = log.clone();
            let vote = Vote::new(4, 1);
            let write = tokio::spawn(async move { l.save_vote(&vote).await });
            tokio::time::timeout(std::time::Duration::from_secs(20), stall.stalled())
                .await
                .expect("the write stalls");
            assert!(!write.is_finished());
            assert_eq!(log.pending_purge(), Some(9));
            if stop {
                stall.stop();
                assert!(write.await.unwrap().is_err());
                disk.set_log_full(false);
                drop(log);
                let log = RedbLogStore::open(&d.path().join("raft.redb")).unwrap();
                assert_eq!(ids(&log).len(), 6, "the log as it was");
                assert!(log.fit_to_store(at(1, 9)).unwrap());
                assert_eq!(log.last_purged_index().unwrap(), Some(9));
            } else {
                disk.set_log_full(false);
                write.await.unwrap().unwrap();
                assert_eq!(log.last_purged_index().unwrap(), Some(9));
                assert_eq!(log.read_vote().await.unwrap(), Some(vote));
                assert!(log.is_empty().unwrap());
            }
        }
    }

    fn log_of(d: &Path, entries: &[LogId]) -> RedbLogStore {
        let log = RedbLogStore::open(&d.join("raft.redb")).unwrap();
        for e in entries {
            log.insert_for_test(&Entry {
                log_id: *e,
                payload: EntryPayload::Blank,
            });
        }
        log
    }

    fn at(term: u64, index: u64) -> LogId {
        LogId::new(CommittedLeaderId::new(term, 1), index)
    }

    fn ids(log: &RedbLogStore) -> Vec<LogId> {
        let c = log.contents().unwrap();
        let entries = c.entries.values().map(|v| decode_entry(v).unwrap().log_id);
        entries.collect()
    }

    /// Still pending after a while: a wait, not an answer.
    async fn waits(f: std::pin::Pin<&mut impl std::future::Future>) -> bool {
        tokio::time::timeout(std::time::Duration::from_millis(100), f)
            .await
            .is_err()
    }

    /// A wait that must end now.
    async fn woken<T>(f: std::pin::Pin<&mut impl std::future::Future<Output = T>>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(20), f)
            .await
            .expect("the wait ends")
    }

    /// While a write of the core is stalled on a full disk, a read on
    /// another task (a leader's replication) waits like it does: an error
    /// would stop the node for good. It says nothing about the stall.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_read_beside_a_write_on_a_full_disk_waits_for_room() {
        use super::super::disk_stall::{DiskStall, StallSource};
        use openraft::storage::RaftLogStorageExt;
        let d = tempfile::tempdir().unwrap();
        let (mut log, disk) = log_on_a_disk(d.path(), 6);
        let stall = DiskStall::new();
        log.set_disk_stall(stall.clone());
        let _progress = log.track_store(Some(1));
        disk.set_log_full(true);
        let mut l = log.clone();
        let write = tokio::spawn(async move { l.blocking_append([blank(6)]).await });
        tokio::time::timeout(std::time::Duration::from_secs(20), stall.stalled())
            .await
            .expect("the append stalls");
        // Past the first reopen, which finds the volume still full: from
        // then on nothing can be read, not even from redb's cache.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let mut l = log.clone();
        let read = tokio::spawn(async move { l.try_get_log_entries(4..6).await });
        let l = log.clone();
        let place = tokio::spawn(async move { l.wait_for_place(6).await });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!read.is_finished() && !place.is_finished());
        assert!(stall.is_stalled(StallSource::LogAppend));
        assert!(!stall.is_stalled(StallSource::LogMeta), "set by a read");
        disk.set_log_full(false);
        let end = std::time::Duration::from_secs(20);
        let r = tokio::time::timeout(end, read)
            .await
            .expect("the read ends");
        assert_eq!(r.unwrap().unwrap().len(), 2);
        let r = tokio::time::timeout(end, place).await.expect("it ends");
        r.unwrap().unwrap();
        let r = tokio::time::timeout(end, write).await.expect("it ends");
        r.unwrap().unwrap();
    }

    /// A compaction and a write wait for the same transaction to end, and the
    /// volume is full by then. Were both waiting inside redb, the commit of
    /// the first would fail and the second panic.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_compaction_is_no_second_writer_on_a_full_disk() {
        let d = tempfile::tempdir().unwrap();
        let (log, disk) = log_on_a_disk(d.path(), 1);
        fill_24_mib(&log);
        let before = log.write_txn().unwrap();
        let pause = || std::thread::sleep(std::time::Duration::from_millis(100));
        let l = log.clone();
        let compaction = std::thread::spawn(move || l.compact_if_sparse());
        pause();
        let mut l = log.clone();
        let write = tokio::spawn(async move { l.save_vote(&Vote::new(4, 1)).await });
        pause();
        disk.set_log_full(true);
        before.abort().unwrap();
        pause();
        disk.set_log_full(false);
        compaction.join().expect("the compaction panicked");
        write.await.unwrap().unwrap();
    }

    /// Any one write of appends, purges (held, released, direct), and the
    /// compactions they start meets a full volume that has room again right
    /// after, with a reader beside them, as openraft drives them: one write
    /// at a time. No call may fail, and the log stays whole. (Not here: a
    /// volume that fills up while redb repairs the file, issue #486.)
    #[tokio::test(flavor = "multi_thread")]
    async fn a_volume_that_fills_up_and_empties_fails_no_call() {
        use openraft::storage::RaftLogStorageExt;
        let rounds = std::env::var("LOG_FLAP_ROUNDS")
            .ok()
            .and_then(|r| r.parse().ok())
            .unwrap_or(60);
        let d = tempfile::tempdir().unwrap();
        let (mut log, disk) = log_on_a_disk(d.path(), 1);
        let stop = Arc::new(AtomicBool::new(false));
        let reader = tokio::spawn({
            let (stop, mut l) = (Arc::clone(&stop), log.clone());
            async move {
                while !stop.load(Ordering::SeqCst) {
                    l.try_get_log_entries(..).await.unwrap();
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            }
        });
        let progress = log.track_store(Some(0));
        let mut next = 1;
        let mut purged = None;
        let mut failed = 0;
        for round in 0..rounds {
            // Each write of a round in turn, and now and then none.
            disk.fail_log_write(Some(round * 7 % 24));
            let ok = |r: Result<(), StorageError>, what| {
                r.unwrap_or_else(|e| panic!("round {round}, {what}: {e}"))
            };
            let batch: Vec<Entry> = (next..next + 3)
                .map(|index| Entry {
                    log_id: at(1, index),
                    payload: EntryPayload::Normal(LogRequest {
                        command: vec![index as u8; 1 << 20],
                    }),
                })
                .collect();
            next += 3;
            ok(log.blocking_append(batch).await, "append");
            let upto = next - 2;
            if round % 2 == 0 {
                progress.reached(upto);
            }
            ok(log.purge(at(1, upto)).await, "purge");
            progress.reached(upto);
            ok(log.save_committed(Some(at(1, next - 1))).await, "commit");
            purged = Some(upto);
            failed += u32::from(disk.fail_log_write(None));
            // With room: the log is repaired before the next fault.
            ok(log.save_vote(&Vote::new(1, 1)).await, "vote");
        }
        assert!(
            u64::from(failed) >= rounds / 3,
            "only {failed} writes failed"
        );
        stop.store(true, Ordering::SeqCst);
        reader.await.unwrap();
        wait_compacted(&log);
        // The last compaction may have left the database to be reopened.
        log.save_vote(&Vote::new(9, 1)).await.unwrap();
        assert_eq!(log.last_purged_index().unwrap(), purged);
        assert_eq!(ids(&log), [at(1, next - 1)]);
    }

    /// An append is refused only when it would leave a hole in the log, and
    /// one above an install's snapshot waits for the install.
    #[tokio::test]
    async fn an_append_waits_for_an_install_and_never_leaves_a_hole() {
        let d = tempfile::tempdir().unwrap();
        let mut log = log_of(d.path(), &[at(1, 0), at(1, 1), at(1, 2)]);
        let progress = log.track_store(Some(1));
        log.wait_for_place(3).await.unwrap();
        // A purge held for a moment (a build inside a batch) is no reason
        // to wait: nothing is missing below the entry.
        log.purge(at(1, 2)).await.unwrap();
        log.wait_for_place(3).await.unwrap();
        // Overwriting after a truncation.
        log.wait_for_place(2).await.unwrap();

        // An install up to 9: entries 3 to 9 are only in the snapshot.
        log.purge(at(1, 9)).await.unwrap();
        log.wait_for_place(3).await.unwrap();
        let above = log.clone();
        let mut append = std::pin::pin!(above.wait_for_place(10));
        assert!(waits(append.as_mut()).await);
        progress.reached(5);
        assert!(waits(append.as_mut()).await, "not there yet");
        progress.reached(9);
        woken(append.as_mut()).await.unwrap();
        log.save_vote(&Vote::new(1, 1)).await.unwrap();
        assert_eq!(log.last_purged_index().unwrap(), Some(9));

        // An install that fails: the append is told.
        log.purge(at(1, 20)).await.unwrap();
        let mut append = std::pin::pin!(above.wait_for_place(21));
        assert!(waits(append.as_mut()).await);
        progress.failed();
        let e = woken(append.as_mut()).await.unwrap_err().to_string();
        assert!(
            e.contains("refused to write entries from 21")
                && e.contains("ends at 9")
                && e.contains("data directory put back to an older copy")
                && e.contains(
                    "Remove the node from the cluster, clear its data directory and join it again"
                ),
            "{e}"
        );
        // As is one that ends with its state machine.
        log.purge(at(1, 30)).await.unwrap();
        let mut append = std::pin::pin!(above.wait_for_place(31));
        assert!(waits(append.as_mut()).await);
        drop(progress);
        woken(append.as_mut()).await.unwrap_err();

        // No install at all: entries were lost.
        log.wait_for_place(11).await.unwrap_err();
        log.wait_for_place(10).await.unwrap();
        assert!(log.is_empty().unwrap(), "nothing was written");
    }

    /// The same through `append` itself, as openraft calls it: nothing is
    /// written before its place is there.
    #[tokio::test]
    async fn an_append_through_openrafts_call_waits_or_is_refused() {
        use openraft::storage::RaftLogStorageExt;
        let entry = |index| Entry {
            log_id: at(1, index),
            payload: EntryPayload::Blank,
        };
        let d = tempfile::tempdir().unwrap();
        let before = [at(1, 0), at(1, 1), at(1, 2)];
        let mut log = log_of(d.path(), &before);
        let progress = log.track_store(Some(2));
        let e = log.blocking_append([entry(5)]).await.unwrap_err();
        assert!(e.to_string().contains("entries from 5"), "{e}");
        assert_eq!(ids(&log), before);

        log.purge(at(1, 9)).await.unwrap();
        let mut l = log.clone();
        let mut append = std::pin::pin!(l.blocking_append([entry(10)]));
        assert!(waits(append.as_mut()).await);
        assert_eq!(ids(&log), before, "written before the install ended");
        progress.reached(9);
        woken(append.as_mut()).await.unwrap();
        assert_eq!(ids(&log), [at(1, 10)]);
        assert_eq!(log.last_purged_index().unwrap(), Some(9));
    }

    /// What a crash between an install's swap and its purge leaves, put
    /// right at the start (issue #480).
    #[test]
    fn a_log_that_does_not_reach_the_store_is_purged_to_it() {
        let low: Vec<LogId> = (0..=8).map(|i| at(1, i)).collect();
        let with = |more: &[LogId]| [&low[..], more].concat();
        type Case<'a> = (&'a str, Vec<LogId>, LogId, Option<Vec<LogId>>);
        let cases: Vec<Case> = vec![
            ("an ordinary restart", with(&[at(1, 9)]), at(1, 8), None),
            (
                "a crash before the swap, over a lost entry",
                with(&[at(2, 9)]),
                at(1, 8),
                None,
            ),
            ("a shorter log", low.clone(), at(1, 11), Some(vec![])),
            (
                "a shorter log whose lost entry has a higher term",
                with(&[at(2, 9)]),
                at(1, 11),
                Some(vec![]),
            ),
            (
                "the hole an older version left",
                with(&[at(2, 9), at(3, 12), at(3, 13)]),
                at(1, 11),
                Some(vec![at(3, 12), at(3, 13)]),
            ),
            (
                "another entry at the store's index, and what follows it",
                with(&[at(2, 9), at(2, 10), at(2, 11), at(2, 12)]),
                at(1, 11),
                Some(vec![]),
            ),
            ("an empty log", vec![], at(1, 11), Some(vec![])),
        ];
        for (what, entries, marker, want) in cases {
            let d = tempfile::tempdir().unwrap();
            let log = log_of(d.path(), &entries);
            assert_eq!(log.reaches(&marker).unwrap(), want.is_none(), "{what}");
            assert_eq!(log.fit_to_store(marker).unwrap(), want.is_some(), "{what}");
            let purged = want.is_some().then_some(marker.index);
            assert_eq!(log.last_purged_index().unwrap(), purged, "{what}");
            assert_eq!(ids(&log), want.unwrap_or(entries), "{what}");
            // Once is enough.
            assert!(!log.fit_to_store(marker).unwrap(), "{what}");
        }
        // Purged beyond the store: not for this function to judge.
        let d = tempfile::tempdir().unwrap();
        let log = log_of(d.path(), &[at(1, 12)]);
        log.purge_entries(at(1, 11), 11).unwrap();
        assert!(!log.fit_to_store(at(1, 9)).unwrap());
        assert_eq!(log.last_purged_index().unwrap(), Some(11));
    }

    /// A purge that frees most of the file compacts it: `raft.redb` does
    /// not keep the high-water mark of the log (the size gate in
    /// `graph-cli/tests/size_gate.rs` checks the same end to end).
    /// 24 entries of 1 MiB each, written the way `append` writes them (one
    /// fsynced transaction per batch of 4).
    pub(super) fn fill_24_mib(log: &RedbLogStore) {
        for batch in 0..6u64 {
            let wt = log.write_txn().unwrap();
            {
                let mut t = wt.open_table(LOG).unwrap();
                for i in 1..=4u64 {
                    let index = batch * 4 + i;
                    let e = Entry {
                        log_id: LogId::new(CommittedLeaderId::new(1, 1), index),
                        payload: EntryPayload::Normal(LogRequest {
                            command: vec![index as u8; 1 << 20],
                        }),
                    };
                    t.insert(index, encode_entry(&e).as_slice()).unwrap();
                }
            }
            wt.commit().unwrap();
        }
    }

    pub(super) fn wait_compacted(log: &RedbLogStore) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while log.is_compacting() {
            assert!(
                std::time::Instant::now() < deadline,
                "the background compaction did not finish within 60 s"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn purge_compacts_a_mostly_free_log_and_keeps_the_rest() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("raft.redb");
        let mut log = RedbLogStore::open(&path).unwrap();
        fill_24_mib(&log);
        let before = log.file_bytes();
        assert!(before > 24 << 20, "{before}");
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let purged = LogId::new(CommittedLeaderId::new(1, 1), 22);
        rt.block_on(log.purge(purged)).unwrap();
        wait_compacted(&log);
        let after = log.file_bytes();
        // redb rounds a 1 MiB value up to a 2 MiB allocation and keeps its
        // region layout: measured 84 MB -> 11.7 MB (the two live entries
        // take 4 MiB of it).
        assert!(
            after < 12 << 20,
            "a purge of 22 of 24 MiB entries leaves {after} B (was {before} B)"
        );
        // Compacting again right away is not worth it.
        assert!(!log.compact_if_sparse());
        // The rest of the log and the purge point survive, also a reopen.
        drop(log);
        let mut log = RedbLogStore::open(&path).unwrap();
        let st = rt.block_on(log.get_log_state()).unwrap();
        assert_eq!(st.last_purged_log_id, Some(purged));
        assert_eq!(st.last_log_id.map(|l| l.index), Some(24));
        let rest = rt.block_on(log.try_get_log_entries(0..100)).unwrap();
        assert_eq!(
            rest.iter().map(|e| e.log_id.index).collect::<Vec<_>>(),
            [23, 24]
        );
    }

    /// The compaction after a purge runs in the background: `purge`
    /// returns while it is held open (so the Raft core, which awaits
    /// `purge`, keeps sending heartbeats); a log reader on a clone of the
    /// store that holds a read transaction while it starts neither
    /// deadlocks nor sees a torn log; later appends and reads work.
    #[test]
    fn a_compaction_runs_beside_the_raft_core_without_deadlock() {
        use std::sync::mpsc;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("raft.redb");
        let mut log = RedbLogStore::open(&path).unwrap();
        fill_24_mib(&log);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        // A reader (the log reader openraft hands to replication) holds a
        // read transaction when the compaction wants the write side.
        let reader = log.clone();
        let rtxn = reader.read_txn().unwrap();
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        log.set_compact_gate(Some(Arc::new(move || {
            entered_tx.send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
        })));
        let purged = LogId::new(CommittedLeaderId::new(1, 1), 22);
        // `purge` returns although the compaction cannot even start yet.
        rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(20), log.purge(purged))
                .await
                .expect("purge returned while the compaction waits")
                .unwrap()
        });
        assert!(
            log.is_compacting(),
            "the compaction ended before the gate: {:?}",
            log.last_skip()
        );
        // The held read transaction still reads the whole log as of its
        // start (before the purge).
        assert_eq!(rtxn.open_table(LOG).unwrap().len().unwrap(), 24);
        drop(rtxn);
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the compaction took the write side once the reader let go");
        release_tx.send(()).unwrap();
        wait_compacted(&log);
        // Appends and reads go on.
        log.insert_for_test(&Entry {
            log_id: LogId::new(CommittedLeaderId::new(1, 1), 25),
            payload: EntryPayload::Blank,
        });
        let rest = rt.block_on(log.try_get_log_entries(0..100)).unwrap();
        assert_eq!(
            rest.iter().map(|e| e.log_id.index).collect::<Vec<_>>(),
            [23, 24, 25]
        );
        log.set_compact_gate(None);
    }

    /// The stall bound: a purge that leaves more live log than the cap
    /// does not compact (the write lock would be held for a long rewrite);
    /// once the cap allows it, the next attempt does.
    #[test]
    fn a_live_log_above_the_cap_is_not_compacted() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("raft.redb");
        let mut log = RedbLogStore::open(&path).unwrap();
        fill_24_mib(&log);
        // 4 entries (8 MiB of pages) stay live; the cap is 1 MiB.
        log.set_compact_max_live(1 << 20);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(log.purge(LogId::new(CommittedLeaderId::new(1, 1), 20)))
            .unwrap();
        wait_compacted(&log);
        let before = log.file_bytes();
        assert!(before > 24 << 20, "not compacted: {before} B");
        assert!(!log.compact_if_sparse(), "skipped above the cap");
        assert_eq!(log.file_bytes(), before);
        log.set_compact_max_live(COMPACT_MAX_LIVE);
        assert!(log.compact_if_sparse(), "compacts within the cap");
        assert!(log.file_bytes() < before / 2);
    }

    /// Issues #330/#331: a log whose live part stays above the cap is
    /// never compacted after a purge, so a restart compacts it (before the
    /// Raft core runs, nothing waits on the write lock), cap or not; the
    /// entries and the purge point survive.
    #[test]
    fn a_restart_compacts_a_sparse_log_above_the_cap() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("raft.redb");
        let mut log = RedbLogStore::open(&path).unwrap();
        fill_24_mib(&log);
        log.set_compact_max_live(1 << 20);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let purged = LogId::new(CommittedLeaderId::new(1, 1), 20);
        rt.block_on(log.purge(purged)).unwrap();
        wait_compacted(&log);
        let before = log.file_bytes();
        assert!(before > 24 << 20, "not compacted: {before} B");
        drop(log);
        let mut log = RedbLogStore::open(&path).unwrap();
        log.set_compact_max_live(1 << 20);
        assert!(log.compact_on_start(), "compacts above the cap");
        assert!(log.file_bytes() < before / 2, "{}", log.file_bytes());
        let st = rt.block_on(log.get_log_state()).unwrap();
        assert_eq!(st.last_purged_log_id, Some(purged));
        let rest = rt.block_on(log.try_get_log_entries(0..100)).unwrap();
        assert_eq!(
            rest.iter().map(|e| e.log_id.index).collect::<Vec<_>>(),
            [21, 22, 23, 24]
        );
        assert!(!log.compact_on_start(), "nothing left to gain");
    }

    /// CI (Linux): dropping the log right after a purge, while its
    /// background compaction runs, must close the file before the drop
    /// returns, or a reopen finds it `Locked`. Deterministic: the gate
    /// holds the compaction open until the drop has begun waiting.
    #[test]
    fn dropping_the_log_during_a_compaction_closes_it_before_returning() {
        use std::sync::mpsc;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("raft.redb");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let mut log = RedbLogStore::open(&path).unwrap();
        fill_24_mib(&log);
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        log.set_compact_gate(Some(Arc::new(move || {
            entered_tx.send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
        })));
        rt.block_on(log.purge(LogId::new(CommittedLeaderId::new(1, 1), 22)))
            .unwrap();
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the compaction started");
        let (dropped_tx, dropped_rx) = mpsc::channel::<()>();
        let dropper = std::thread::spawn(move || {
            drop(log);
            dropped_tx.send(()).unwrap();
        });
        // The drop cannot return while the compaction holds the file.
        assert!(dropped_rx
            .recv_timeout(std::time::Duration::from_millis(200))
            .is_err());
        release_tx.send(()).unwrap();
        dropped_rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the drop returned once the compaction ended");
        dropper.join().unwrap();
        let log = RedbLogStore::open(&path).expect("reopened, not Locked");
        assert_eq!(log.len().unwrap(), 2);
        drop(log);
        // Without the gate: drop at once after each purge, reopen at once.
        for round in 0..5u64 {
            let mut log = RedbLogStore::open(&path).unwrap();
            fill_24_mib(&log);
            rt.block_on(log.purge(LogId::new(CommittedLeaderId::new(1, 1), 22)))
                .unwrap();
            drop(log);
            RedbLogStore::open(&path)
                .unwrap_or_else(|e| panic!("round {round}: reopen after a purge: {e:?}"));
        }
    }

    /// The snapshot policy's byte trigger reads what the log holds, so it
    /// survives a restart: a reopened log answers the same ranges.
    #[test]
    fn bytes_between_counts_the_entries_in_the_range() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("raft.redb");
        let log = RedbLogStore::open(&path).unwrap();
        assert_eq!(log.bytes_between(0, u64::MAX).unwrap(), 0);
        let e = |i| Entry {
            log_id: LogId::new(CommittedLeaderId::new(1, 1), i),
            payload: EntryPayload::Normal(LogRequest {
                command: vec![7; 100],
            }),
        };
        log.insert_for_test(&e(1));
        log.insert_for_test(&e(2));
        log.insert_for_test(&e(3));
        drop(log);
        let log = RedbLogStore::open(&path).unwrap();
        assert_eq!(log.bytes_between(1, u64::MAX).unwrap(), 2 * 125);
        assert_eq!(log.bytes_between(1, 2).unwrap(), 125);
        assert_eq!(log.bytes_between(0, 3).unwrap(), 3 * 125);
        assert_eq!(log.bytes_between(3, 9).unwrap(), 0);
        assert_eq!(log.bytes_between(2, 1).unwrap(), 0);
    }
}
