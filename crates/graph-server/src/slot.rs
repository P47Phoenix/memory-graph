//! [`StoreSlot`]: the one `V2Store` a server owns, behind a read/write lock
//! (ADR 0004 D7). Reads, writes and Raft apply take the read lock (the
//! store serializes writers itself); `compact` and a snapshot install take
//! the write lock, close the store, swap the file and reopen it with the
//! same extractors. The slot also owns the snapshot handle table, because a
//! swap must drop every handle first (they read the old file).
//!
//! Snapshot exports (issue #336): a Raft snapshot build takes an
//! [`ExportLease`] ([`StoreSlot::begin_export`]): a read transaction begun
//! under the read lock, which is then released, so the copy (up to an hour
//! on a large store) holds no slot lock and blocks neither a swap nor the
//! readers that would queue behind a waiting writer. The lease keeps the
//! store's file open, so before any swap or close touches the file it
//! cancels the running exports through their own cancel tokens and waits
//! for their leases to drop (a few rows of copying); the old file is never
//! renamed, removed or reopened while an export still reads it.
//!
//! Client reads during a snapshot install (D8): the install marks the slot
//! as installing before it waits for the write lock, and
//! [`StoreSlot::with_store_read`] answers `Locked` (`UNAVAILABLE` on the
//! wire) at once while it is, so a client moves to its next endpoint rather
//! than wait for the swap. Raft apply and writes use
//! [`StoreSlot::with_store`], which waits (an install is short, and failing
//! an apply would stop the node).
use crate::extractors::register_all;
use crate::powercut::{BackendFactory, DynBackend};
use crate::snapshots::SnapshotTable;
use graph_core::Extractor;
use graph_store::{
    CancelToken, CompactStats, ExportProgress, ExportSource, MarkedCommitHook, StoreError, V2Store,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// Test-only: called by a snapshot install once it holds the write lock
/// and every snapshot handle is gone, just before the swap; the test blocks
/// inside it to observe the install in progress.
pub type InstallGate = Arc<dyn Fn() + Send + Sync>;

/// How long a swap waits for requests still reading a dropped snapshot
/// handle before it refuses (`Locked`) and leaves the store as it was.
pub const HANDLE_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

pub struct StoreSlot {
    store: RwLock<Option<V2Store>>,
    path: PathBuf,
    extractors: Vec<Arc<dyn Extractor>>,
    cache_bytes: Option<usize>,
    max_snapshot_age: Duration,
    snapshots: SnapshotTable,
    /// Test-only failpoint kept across reopenings (compact, install).
    marked_commit_hook: Mutex<Option<MarkedCommitHook>>,
    /// Test-only: the store lives on these backends, not in a file.
    backend: Option<BackendFactory>,
    /// A snapshot install is under way (reads fail fast).
    installing: AtomicBool,
    install_gate: Mutex<Option<InstallGate>>,
    handle_drain_timeout: Mutex<Duration>,
    /// The running snapshot exports' cancel tokens (issue #336), by lease.
    exports: Mutex<ExportLeases>,
}

/// The live [`ExportLease`]s of a slot (issue #336).
#[derive(Default)]
struct ExportLeases {
    next_id: u64,
    live: Vec<(u64, CancelToken)>,
}

/// A snapshot export's view of the store, taken with
/// [`StoreSlot::begin_export`] (issue #336): the store as of one read
/// transaction, read with no slot lock held. It keeps the store's file
/// open, so every swap or close of the store cancels it (through the
/// export's own [`CancelToken`]) and waits until it is dropped before it
/// touches the file.
///
/// Never take the slot's lock (`with_store`, `with_store_read`, ...) while
/// holding a lease: a swap waiting for the lease holds the write lock, and
/// that wait is not bounded, so the two would wait for each other forever.
pub struct ExportLease<'a> {
    slot: &'a StoreSlot,
    id: u64,
    source: Option<ExportSource>,
}

impl ExportLease<'_> {
    /// What the export copies.
    pub fn source(&self) -> &ExportSource {
        self.source
            .as_ref()
            .expect("an export lease holds its source until it is dropped")
    }
}

impl Drop for ExportLease<'_> {
    fn drop(&mut self) {
        // The read transaction (and with it the old file) goes first; only
        // then may a waiting swap go on.
        drop(self.source.take());
        self.slot
            .lock_exports()
            .live
            .retain(|(id, _)| *id != self.id);
    }
}

/// A swap or close waiting for cancelled exports logs this often.
const EXPORT_DRAIN_WARN_EVERY: Duration = Duration::from_secs(10);

/// [`StoreSlot::close`] (shutdown) waits at most this long for cancelled
/// exports to let go; unlike a swap it then closes anyway, since the
/// process exit releases the file.
const CLOSE_EXPORT_WAIT: Duration = Duration::from_secs(30);

/// Clears the installing flag however the install ends.
struct Installing<'a>(&'a AtomicBool);

impl Drop for Installing<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// #74: at startup, warn for every language whose stored symbols came from
/// an extractor this server was built without (clients' `index --server`
/// is parsed here, so this is where the gap is known). Never fatal.
fn warn_extractor_gaps(store: &V2Store) {
    match graph_store::Store::extractor_gaps(store, None, None) {
        Ok(gaps) => {
            for g in gaps {
                tracing::warn!(
                    org = %g.org,
                    repo = %g.repo,
                    language = %g.language,
                    stored_extractor = %g.stored_version,
                    detail = %g,
                    "stored symbols came from an extractor this server lacks"
                );
            }
        }
        Err(e) => tracing::warn!(error = %e, "checking stored extractors failed"),
    }
}

impl StoreSlot {
    /// Open the store at `path` (redb's exclusive lock: `Locked` while
    /// another process holds it) with `extractors` registered.
    pub fn open(
        path: &Path,
        extractors: Vec<Arc<dyn Extractor>>,
        cache_bytes: Option<usize>,
        max_snapshot_age: Duration,
    ) -> Result<Arc<Self>, StoreError> {
        Self::open_with(path, extractors, cache_bytes, max_snapshot_age, None)
    }

    /// [`open`](Self::open), over test-only storage backends when
    /// `backend` is `Some` ([`crate::powercut`]).
    pub fn open_with(
        path: &Path,
        extractors: Vec<Arc<dyn Extractor>>,
        cache_bytes: Option<usize>,
        max_snapshot_age: Duration,
        backend: Option<BackendFactory>,
    ) -> Result<Arc<Self>, StoreError> {
        let store = Self::open_store(
            path,
            &extractors,
            cache_bytes,
            max_snapshot_age,
            None,
            backend.as_ref(),
        )?;
        warn_extractor_gaps(&store);
        Ok(Arc::new(Self {
            store: RwLock::new(Some(store)),
            path: path.to_path_buf(),
            extractors,
            cache_bytes,
            max_snapshot_age,
            snapshots: SnapshotTable::new(max_snapshot_age),
            marked_commit_hook: Mutex::new(None),
            backend,
            installing: AtomicBool::new(false),
            install_gate: Mutex::new(None),
            handle_drain_timeout: Mutex::new(HANDLE_DRAIN_TIMEOUT),
            exports: Mutex::new(ExportLeases::default()),
        }))
    }

    fn lock_exports(&self) -> std::sync::MutexGuard<'_, ExportLeases> {
        self.exports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Take a snapshot export's view of the store (issue #336): a read
    /// transaction begun under the read lock, which is released before this
    /// returns, so the export copies with no slot lock held and never holds
    /// back a compact, an install or the readers queued behind one.
    ///
    /// `cancel` is the export's own token: a swap or close of the store
    /// ([`replace`](Self::replace), [`compact_with`](Self::compact_with),
    /// [`install_snapshot`](Self::install_snapshot),
    /// [`reopen_after_io_error`](Self::reopen_after_io_error),
    /// [`close`](Self::close)) cancels it and waits for the lease to be
    /// dropped before it closes or renames the file, so an export never
    /// keeps the old file open across a swap and never reads a file that
    /// changed under it. The wait is required where the same file is closed
    /// and opened again (a reopen, a close then restart: redb's file lock
    /// would refuse the open while the export holds it); for a rename-based
    /// swap (install, compact) it is a safety measure, since the rename
    /// itself would work with the export still open. Taking the lease under
    /// the read lock and draining under the write lock means none can be
    /// taken in between.
    pub fn begin_export(&self, cancel: &CancelToken) -> Result<ExportLease<'_>, StoreError> {
        // Both the read transaction and the registration happen under the
        // read lock: a swap (write lock) sees either no lease and a store
        // the export has not read yet, or the registered lease to cancel.
        // Only the lease's drop (unregistering) runs outside the lock, after
        // its read transaction is gone, which is what the swap waits for.
        self.with_store(|s| {
            let source = s.export_source()?;
            let mut leases = self.lock_exports();
            leases.next_id += 1;
            let id = leases.next_id;
            leases.live.push((id, cancel.clone()));
            Ok(ExportLease {
                slot: self,
                id,
                source: Some(source),
            })
        })
    }

    /// Exports reading the store now ([`begin_export`](Self::begin_export)).
    pub fn exports_running(&self) -> usize {
        self.lock_exports().live.len()
    }

    /// Cancel every running export and wait until each has dropped its
    /// lease (issue #336). Called with the write lock held, so no new one
    /// starts. A cancelled export stops within a few rows of its copy;
    /// one already committing its copy finishes that first. The wait is not
    /// bounded (as the write lock's wait for a build's read lock was before
    /// #336): failing an install here would stop the node. It logs every
    /// [`EXPORT_DRAIN_WARN_EVERY`] while it waits.
    fn cancel_exports(&self, why: &str) {
        self.cancel_exports_within(why, None);
    }

    /// [`cancel_exports`](Self::cancel_exports), giving up after `limit`
    /// when one is given: `false` if exports were still running then.
    fn cancel_exports_within(&self, why: &str, limit: Option<Duration>) -> bool {
        let n = {
            let leases = self.lock_exports();
            for (_, t) in &leases.live {
                t.cancel();
            }
            leases.live.len()
        };
        if n == 0 {
            return true;
        }
        tracing::info!(
            exports = n,
            reason = why,
            "cancelling the running snapshot export(s) before the store is closed or replaced"
        );
        let started = Instant::now();
        let mut warned = started;
        while self.exports_running() > 0 {
            if limit.is_some_and(|l| started.elapsed() >= l) {
                return false;
            }
            if warned.elapsed() >= EXPORT_DRAIN_WARN_EVERY {
                warned = Instant::now();
                tracing::warn!(
                    exports = self.exports_running(),
                    reason = why,
                    waited_s = started.elapsed().as_secs(),
                    "still waiting for cancelled snapshot export(s) to let go of the store"
                );
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    fn open_store(
        path: &Path,
        extractors: &[Arc<dyn Extractor>],
        cache_bytes: Option<usize>,
        max_snapshot_age: Duration,
        hook: Option<MarkedCommitHook>,
        backend: Option<&BackendFactory>,
    ) -> Result<V2Store, StoreError> {
        let mut store = match backend {
            Some(f) => V2Store::open_with_backend(path, DynBackend(f(path)), cache_bytes)?,
            None => V2Store::open_with_cache_bytes(path, cache_bytes)?,
        };
        store.set_max_snapshot_age(max_snapshot_age);
        store.set_marked_commit_hook(hook);
        register_all(&mut store, extractors);
        Ok(store)
    }

    fn reopen(&self) -> Result<V2Store, StoreError> {
        Self::open_store(
            &self.path,
            &self.extractors,
            self.cache_bytes,
            self.max_snapshot_age,
            self.hook(),
            self.backend.as_ref(),
        )
    }

    fn hook(&self) -> Option<MarkedCommitHook> {
        self.marked_commit_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Install (or clear) the store's test-only [`MarkedCommitHook`], now
    /// and on every reopening.
    pub fn set_marked_commit_hook(&self, hook: Option<MarkedCommitHook>) {
        *self
            .marked_commit_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook.clone();
        let mut g = self
            .store
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(s) = g.as_mut() {
            s.set_marked_commit_hook(hook);
        }
    }

    /// Install (or clear) the test-only [`InstallGate`].
    pub fn set_install_gate(&self, gate: Option<InstallGate>) {
        *self
            .install_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = gate;
    }

    /// How long a swap waits for readers of dropped snapshot handles
    /// (tests shorten it).
    pub fn set_handle_drain_timeout(&self, t: Duration) {
        *self
            .handle_drain_timeout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = t;
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn extractors(&self) -> &[Arc<dyn Extractor>] {
        &self.extractors
    }

    pub fn snapshots(&self) -> &SnapshotTable {
        &self.snapshots
    }

    pub fn max_snapshot_age(&self) -> Duration {
        self.max_snapshot_age
    }

    /// Whether a snapshot install is under way.
    pub fn is_installing(&self) -> bool {
        self.installing.load(Ordering::SeqCst)
    }

    /// Run `f` on the store under the read lock. `Locked` (UNAVAILABLE on
    /// the wire, ADR 0004 D8) in the moment between a swap closing the old
    /// file and reopening the new one, which the write lock makes
    /// unobservable except when the reopen itself failed.
    pub fn with_store<T>(
        &self,
        f: impl FnOnce(&V2Store) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let g = self
            .store
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match g.as_ref() {
            Some(s) => f(s),
            None => Err(StoreError::Locked(format!(
                "store `{}` is closed (a snapshot install or compact failed to reopen it)",
                self.path.display()
            ))),
        }
    }

    /// [`with_store`](Self::with_store) without waiting: `None` while the
    /// write lock is held (a compact or install under way, issue #366) or
    /// the store is closed, so `cluster status` answers during a compact.
    pub fn try_with_store<T>(
        &self,
        f: impl FnOnce(&V2Store) -> Result<T, StoreError>,
    ) -> Option<Result<T, StoreError>> {
        let g = match self.store.try_read() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        g.as_ref().map(f)
    }

    /// [`with_store`](Self::with_store) for a client read: `Locked` at
    /// once while a snapshot install is under way (ADR 0004 D8).
    pub fn with_store_read<T>(
        &self,
        f: impl FnOnce(&V2Store) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        if self.is_installing() {
            return Err(self.installing_error());
        }
        self.with_store(|s| {
            // Raced an install that began after the check above and is now
            // waiting for this read lock: still answer, the store is intact.
            f(s)
        })
    }

    fn installing_error(&self) -> StoreError {
        StoreError::Locked(format!(
            "store `{}` is being replaced by a snapshot from the leader; \
             try another node or retry in a moment",
            self.path.display()
        ))
    }

    /// Wait (bounded) until nobody reads a dropped snapshot view any more:
    /// such a view keeps the old file open, and Windows refuses to rename
    /// over an open file (Linux would reopen a file still locked).
    fn drain(
        &self,
        dropped: Vec<std::sync::Weak<Mutex<graph_store::V2Snapshot>>>,
    ) -> Result<(), StoreError> {
        let timeout = *self
            .handle_drain_timeout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let deadline = Instant::now() + timeout;
        loop {
            let busy = dropped.iter().filter(|w| w.strong_count() > 0).count();
            if busy == 0 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(StoreError::Locked(format!(
                    "store `{}`: {busy} request(s) still read a snapshot handle after {timeout:?}; \
                     not replacing the file now, retry later",
                    self.path.display()
                )));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Take the store out under the write lock, run `f` on it (which may
    /// close and replace the file), and put the store `f` returns back.
    /// Every running snapshot export is cancelled first and waited for
    /// ([`begin_export`](Self::begin_export), issue #336), and every
    /// snapshot handle dropped, under the write lock (so none can be opened
    /// in between); the swap waits for requests still reading a handle
    /// ([`HANDLE_DRAIN_TIMEOUT`], then `Locked` with the store left as it
    /// was). If `f` fails, the slot reopens the file
    /// (`compact` and `install_snapshot` leave it intact on failure) so the
    /// server keeps serving, or stays closed if even that fails, which
    /// every later call reports.
    pub fn replace<T>(
        &self,
        f: impl FnOnce(V2Store) -> Result<(V2Store, T), StoreError>,
    ) -> Result<T, StoreError> {
        let mut g = self
            .store
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.cancel_exports("store swap");
        let dropped = self.snapshots.clear();
        self.drain(dropped)?;
        let store = g.take().ok_or_else(|| {
            StoreError::Locked(format!("store `{}` is closed", self.path.display()))
        })?;
        match f(store) {
            Ok((store, out)) => {
                *g = Some(store);
                Ok(out)
            }
            Err(e) => {
                match self.reopen() {
                    Ok(store) => *g = Some(store),
                    Err(re) => tracing::error!(error = %re, "store could not be reopened"),
                }
                Err(e)
            }
        }
    }

    fn file_based(&self, what: &str) -> Result<(), StoreError> {
        if self.backend.is_some() {
            return Err(StoreError::Rejected(format!(
                "{what} needs a store file (this test store lives on a storage backend)"
            )));
        }
        Ok(())
    }

    /// `V2Store::compact` under the write lock (ADR 0004 D5: node-local,
    /// never replicated).
    pub fn compact(&self) -> Result<CompactStats, StoreError> {
        self.compact_with(0, true)
    }

    /// [`compact`](Self::compact) only when it is worth it (#349,
    /// `V2Store::compact_with`): forced, or estimated to reclaim at least
    /// `min_reclaim_percent` of the file. Logs the decision at info.
    ///
    /// **Pinned pages.** redb cannot release pages freed after an older
    /// read transaction began, so while a Raft snapshot build or a client
    /// snapshot handle is open the allocated-page count is inflated and the
    /// reclaim under-estimated (a store that compacted 68.7 -> 49.9 GB during
    /// a build would look not worth it). So the estimate is taken under the
    /// write lock, which stops new reads and new exports:
    /// - worth it: compact (the usual swap: running exports cancelled and
    ///   waited for, handles dropped and drained);
    /// - not worth it and no snapshot handle open: skip, without dropping
    ///   or cancelling anything or swapping. With no export running either,
    ///   nothing pins pages and the skip is close to exact (not guaranteed:
    ///   a request still reading a just-closed or expired handle, holding
    ///   its `Arc` until it finishes, can still pin pages, so a rare,
    ///   transient skip is possible; `--force-compact` gets past it). With a
    ///   snapshot build's export running, the estimate may be low; the
    ///   build is not cancelled for a compact that may not be worth it (a
    ///   frequent non-forced compact would cancel every build and the log
    ///   would never be purged), so it skips with a warning saying so;
    /// - not worth it but handles open: they may pin pages, so the handles
    ///   are dropped and drained and any running export cancelled (as for a
    ///   compact) and the decision is made again. That skip, if it still
    ///   skips, has dropped the handles and cancelled the export (logged).
    ///
    /// **A compact that runs cancels a running Raft snapshot build** (issue
    /// #336): the build's export reads the store with no slot lock held, so
    /// the compact does not wait for it; it cancels it (counted as a
    /// cancelled build, retried later by the snapshot policy) and waits
    /// only the few rows the export takes to notice (or, if the copy is
    /// already committing, for that commit). A forced compact always does.
    /// Run `vacuum --compact` outside snapshot builds if the build matters
    /// more (the server logs a running build's progress; `cluster status`
    /// shows it and the open handles).
    ///
    /// Forced: compacts straight away, no separate estimate first.
    ///
    /// Never cancelled; a server runs
    /// [`compact_with_cancellable`](Self::compact_with_cancellable) through
    /// `SnapshotDir::run_compact` (issue #366).
    pub fn compact_with(
        &self,
        min_reclaim_percent: u32,
        force: bool,
    ) -> Result<CompactStats, StoreError> {
        self.compact_with_cancellable(min_reclaim_percent, force, &CancelToken::new(), &mut |_| {})
    }

    /// [`compact_with`](Self::compact_with) with cooperative cancellation
    /// and a progress callback for its copy (issue #366,
    /// `V2Store::compact_with_cancellable`). A cancelled compact fails with
    /// `StoreError::Cancelled`, its temp copy removed and the store file
    /// untouched; the slot reopens the file (as after any failed compact),
    /// so the server keeps serving until whatever cancelled it (a shutdown,
    /// a snapshot install) takes the write lock.
    pub fn compact_with_cancellable(
        &self,
        min_reclaim_percent: u32,
        force: bool,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(&ExportProgress),
    ) -> Result<CompactStats, StoreError> {
        self.file_based("compact")?;
        let stats = if force {
            self.replace(|store| {
                store.compact_with_cancellable(min_reclaim_percent, true, cancel, progress)
            })?
        } else {
            let g = self
                .store
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let store = g.as_ref().ok_or_else(|| {
                StoreError::Locked(format!("store `{}` is closed", self.path.display()))
            })?;
            let est = store.compact_estimate()?;
            let handles = self.snapshots.len();
            // A running export's read transaction pins pages like a handle.
            let exports = self.exports_running();
            let worth_it = est.should_compact(min_reclaim_percent, false);
            drop(g);
            if !worth_it && handles == 0 {
                if exports > 0 {
                    // Not cancelled for a compact that may not be worth it:
                    // a frequent non-forced compact would otherwise cancel
                    // every build, and the log would never be purged.
                    tracing::warn!(
                        snapshot_exports = exports,
                        file_bytes = est.file_bytes,
                        live_bytes = est.live_bytes,
                        estimated_reclaim_bytes = est.reclaim_bytes,
                        min_reclaim_percent,
                        "compact skipped: a snapshot build or copy is running and pins freed \
                         pages, so the estimate may be low; retry after it or use \
                         --force-compact (which cancels it)"
                    );
                }
                CompactStats {
                    before_bytes: est.file_bytes,
                    after_bytes: est.file_bytes,
                    skipped: true,
                    forced: false,
                    live_bytes: est.live_bytes,
                    estimated_reclaim_bytes: est.reclaim_bytes,
                    min_reclaim_percent,
                }
            } else {
                if !worth_it {
                    tracing::info!(
                        snapshot_handles = handles,
                        snapshot_exports = exports,
                        file_bytes = est.file_bytes,
                        live_bytes = est.live_bytes,
                        estimated_reclaim_bytes = est.reclaim_bytes,
                        min_reclaim_percent,
                        "compact: open snapshot handles or a running snapshot export may pin \
                         freed pages; dropping them to estimate again"
                    );
                }
                // Decided again under the write lock, after the handles
                // are drained.
                self.replace(|store| {
                    store.compact_with_cancellable(min_reclaim_percent, false, cancel, progress)
                })?
            }
        };
        let pct = graph_store::CompactEstimate {
            file_bytes: stats.before_bytes,
            reclaim_bytes: stats.estimated_reclaim_bytes,
            ..Default::default()
        }
        .reclaim_percent();
        if stats.skipped {
            tracing::info!(
                file_bytes = stats.before_bytes,
                live_bytes = stats.live_bytes,
                estimated_reclaim_bytes = stats.estimated_reclaim_bytes,
                estimated_reclaim_percent = pct,
                min_reclaim_percent,
                "compact skipped: the estimated reclaim is below the threshold"
            );
        } else {
            tracing::info!(
                before_bytes = stats.before_bytes,
                after_bytes = stats.after_bytes,
                live_bytes = stats.live_bytes,
                estimated_reclaim_bytes = stats.estimated_reclaim_bytes,
                estimated_reclaim_percent = pct,
                min_reclaim_percent,
                force,
                "compact ran"
            );
        }
        Ok(stats)
    }

    /// Close the store, replace its file by the snapshot at `src`
    /// (`V2Store::install_snapshot`) and reopen it, under the write lock.
    /// Client reads answer `Locked` from the start of the call to its end.
    pub fn install_snapshot(&self, src: &Path) -> Result<(), StoreError> {
        self.file_based("a snapshot install")?;
        self.installing.store(true, Ordering::SeqCst);
        let _installing = Installing(&self.installing);
        let gate = self
            .install_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        self.replace(|store| {
            if let Some(gate) = &gate {
                gate();
            }
            drop(store);
            // Durable before the caller lets the log go (issue #480): the
            // bytes, then the rename. Leaving out either sync shows only on
            // a power cut, and no test here makes one of real files.
            std::fs::OpenOptions::new()
                .write(true)
                .open(src)
                .and_then(|f| f.sync_all())
                .map_err(|e| StoreError::Storage(format!("syncing the staged snapshot: {e}")))?;
            V2Store::install_snapshot(&self.path, src)?;
            crate::paths::try_sync_parent(&self.path).map_err(|e| {
                StoreError::Storage(format!("syncing the installed snapshot's directory: {e}"))
            })?;
            let store = self.reopen()?;
            Ok((store, ()))
        })
    }

    /// Close and reopen the store after an I/O error (story 67): redb
    /// answers every operation `PreviousIo` after one (a full disk) until
    /// the database is reopened, and the reopen repairs the file if the
    /// failed commit left it needing it. Snapshot handles are dropped and
    /// drained first, as for a swap ([`replace`](Self::replace)). If the
    /// reopen fails the store stays closed (`Locked` for every call) until
    /// a later call succeeds.
    pub fn reopen_after_io_error(&self) -> Result<(), StoreError> {
        let mut g = self
            .store
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.cancel_exports("reopen after an I/O error");
        let dropped = self.snapshots.clear();
        self.drain(dropped)?;
        drop(g.take());
        *g = Some(self.reopen()?);
        tracing::warn!(path = %self.path.display(), "store reopened after an I/O error");
        Ok(())
    }

    /// Close the store for good (shutdown): later calls answer `Locked`.
    /// A running export is cancelled and waited for first (at most
    /// [`CLOSE_EXPORT_WAIT`], then logged at error and closed anyway), so
    /// the file is normally really closed (and its lock released) when this
    /// returns.
    pub fn close(&self) {
        let mut g = self
            .store
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.cancel_exports_within("store close", Some(CLOSE_EXPORT_WAIT)) {
            // A copy stuck in its commit (a dead disk): do not hang the
            // shutdown on it. The store closes now; the export's read
            // transaction keeps the file (and redb's lock) until it ends or
            // the process exits.
            tracing::error!(
                exports = self.exports_running(),
                waited = ?CLOSE_EXPORT_WAIT,
                "closing the store while a cancelled snapshot export still reads it; the file \
                 stays open until that export ends or the process exits"
            );
        }
        self.snapshots.clear();
        *g = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store well above the few MiB a compact rebuilds even a tiny one to,
    /// with `gone` holding most of it. Sized so that, after deleting `gone`
    /// with a snapshot handle open, the pinned pages push the live count
    /// over the next power of two (the estimate says "not worth it"), while
    /// the exact count is under it (worth it). The pinned case needs live
    /// above 8 MiB with the file under about 21 MB: roughly 20% margins
    /// either way. A codec or redb change that shrinks storage by ~20%
    /// trips the test's precondition assert (it fails loudly, never passes
    /// falsely); resize the fixture then.
    fn big_slot(d: &Path) -> Arc<StoreSlot> {
        let slot =
            StoreSlot::open(&d.join("g.redb"), vec![], None, Duration::from_secs(900)).unwrap();
        for (repo, files) in [("keep", 60), ("gone", 200)] {
            slot.with_store(|s| {
                for i in 0..files {
                    let src: String = (0..80)
                        .map(|j| format!("fn f_{repo}_{i}_{j}(x_{j}: u{j}) {{ y_{i}_{j} }}\n"))
                        .collect();
                    graph_store::Store::index_bytes(
                        s,
                        "o",
                        repo,
                        &format!("f{i}.rs"),
                        src.as_bytes(),
                        None,
                    )?;
                }
                Ok(())
            })
            .unwrap();
        }
        slot
    }

    /// #349: an open snapshot handle pins the pages a later delete frees, so
    /// an estimate taken while it is open sees them as live and says "not
    /// worth it". The compact must not trust that: it drops the handles and
    /// decides again, and compacts.
    #[test]
    fn a_snapshot_handle_pinning_freed_pages_does_not_make_compact_skip() {
        let d = tempfile::tempdir().unwrap();
        let slot = big_slot(d.path());
        let id = slot
            .with_store(|s| Ok(slot.snapshots().open(7, s).unwrap()))
            .unwrap();
        slot.with_store(|s| graph_store::Store::delete_scope(s, "o", Some("gone"), false))
            .unwrap();
        slot.with_store(graph_store::Store::vacuum).unwrap();
        let pinned = slot.with_store(|s| s.compact_estimate()).unwrap();
        assert!(
            !pinned.should_compact(graph_store::DEFAULT_COMPACT_MIN_RECLAIM_PERCENT, false),
            "the handle pins the freed pages: {pinned:?}"
        );
        let st = slot
            .compact_with(graph_store::DEFAULT_COMPACT_MIN_RECLAIM_PERCENT, false)
            .unwrap();
        assert!(!st.skipped && !st.forced, "{st:?}");
        assert!(st.after_bytes < st.before_bytes, "{st:?}");
        assert!(slot.snapshots().get(id).is_err(), "the handle was dropped");
    }

    /// A skip with no snapshot handle open keeps everything as it was, and
    /// a skip with one open re-decides on exact numbers (dropping it).
    #[test]
    fn compact_skips_without_handles_and_redecides_with_them() {
        let d = tempfile::tempdir().unwrap();
        let slot = StoreSlot::open(
            &d.path().join("g.redb"),
            vec![],
            None,
            Duration::from_secs(900),
        )
        .unwrap();
        slot.with_store(|s| {
            graph_store::Store::index_bytes(s, "o", "r", "a.rs", b"fn a() {}", None)
        })
        .unwrap();
        let st = slot.compact_with(15, false).unwrap();
        assert!(st.skipped && st.live_bytes > 0, "{st:?}");
        let id = slot
            .with_store(|s| Ok(slot.snapshots().open(7, s).unwrap()))
            .unwrap();
        let st = slot.compact_with(15, false).unwrap();
        assert!(
            st.skipped,
            "a tiny store is not worth it either way: {st:?}"
        );
        assert!(slot.snapshots().get(id).is_err(), "dropped to re-decide");
        let st = slot.compact().unwrap();
        assert!(!st.skipped && st.forced, "{st:?}");
    }

    /// A request still reading a dropped snapshot view keeps the old file
    /// open: the swap waits for it and, past the drain timeout, refuses
    /// with the store left open and serving (it used to drop the handles
    /// outside the write lock and fail the rename on Windows, leaving the
    /// slot closed). Once the reader lets go, the swap goes through.
    #[test]
    fn a_swap_waits_for_readers_of_dropped_snapshot_handles() {
        let d = tempfile::tempdir().unwrap();
        let slot = StoreSlot::open(
            &d.path().join("g.redb"),
            vec![],
            None,
            Duration::from_secs(900),
        )
        .unwrap();
        slot.with_store(|s| {
            graph_store::Store::index_bytes(s, "o", "r", "a.rs", b"fn a() {}", None)
        })
        .unwrap();
        let id = slot
            .with_store(|s| Ok(slot.snapshots().open(7, s).unwrap()))
            .unwrap();
        // A request got the view and is mid-read.
        let held = slot.snapshots().get(id).unwrap();
        slot.set_handle_drain_timeout(Duration::from_millis(50));
        let e = slot.compact().unwrap_err();
        assert!(
            matches!(e, StoreError::Locked(ref m) if m.contains("snapshot handle")),
            "{e}"
        );
        // The store is still open and serving, the handle gone.
        assert_eq!(
            slot.with_store_read(|s| graph_store::StoreRead::count_nodes(
                s,
                graph_core::NodeKind::File
            ))
            .unwrap(),
            1
        );
        assert!(slot.snapshots().get(id).is_err());
        drop(held);
        slot.compact().unwrap();
        assert_eq!(
            slot.with_store_read(|s| graph_store::StoreRead::count_nodes(
                s,
                graph_core::NodeKind::File
            ))
            .unwrap(),
            1
        );
    }

    fn small_slot(d: &Path) -> Arc<StoreSlot> {
        let slot =
            StoreSlot::open(&d.join("g.redb"), vec![], None, Duration::from_secs(900)).unwrap();
        slot.with_store(|s| {
            graph_store::Store::index_bytes(s, "o", "r", "a.rs", b"fn a() {}", None)?;
            s.mark_only(marker(1), Some(b"m"))
        })
        .unwrap();
        slot
    }

    fn marker(index: u64) -> graph_store::RaftMarker {
        graph_store::RaftMarker {
            term: 1,
            index,
            node_id: 1,
        }
    }

    fn files(slot: &StoreSlot) -> usize {
        slot.with_store_read(|s| graph_store::StoreRead::count_nodes(s, graph_core::NodeKind::File))
            .unwrap()
    }

    /// An export on another thread, parked inside its copy (on its first
    /// progress report, with its view taken) until its token is cancelled
    /// (at most a minute), as a long, cooperative export would be. Answers
    /// the export's result once it ends.
    fn parked_export(
        slot: &Arc<StoreSlot>,
        dest: PathBuf,
    ) -> (
        CancelToken,
        std::sync::mpsc::Receiver<()>,
        std::thread::JoinHandle<Result<CompactStats, StoreError>>,
    ) {
        let token = CancelToken::new();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (slot, t) = (Arc::clone(slot), token.clone());
        let export = std::thread::spawn(move || {
            let lease = slot.begin_export(&t)?;
            let mut entered = Some(entered_tx);
            lease.source().export(&dest, &t, 1, &mut |_| {
                if let Some(tx) = entered.take() {
                    let _ = tx.send(());
                    let until = Instant::now() + Duration::from_secs(60);
                    while !t.is_cancelled() && Instant::now() < until {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            })
        });
        (token, entered_rx, export)
    }

    /// Issue #336: an export lease holds no slot lock. While it is held,
    /// client reads and writes go ahead at once; the copy made from it
    /// afterwards is the store as of the lease (marker and contents), not
    /// as of the copy.
    #[test]
    fn an_export_lease_holds_no_lock_and_copies_one_point_in_time() {
        let d = tempfile::tempdir().unwrap();
        let slot = small_slot(d.path());
        let token = CancelToken::new();
        let lease = slot.begin_export(&token).unwrap();
        assert_eq!(slot.exports_running(), 1);
        let t = Instant::now();
        assert_eq!(files(&slot), 1);
        slot.with_store(|s| {
            graph_store::Store::index_bytes(s, "o", "r", "b.rs", b"fn b() {}", None)?;
            s.mark_only(marker(2), None)
        })
        .unwrap();
        assert_eq!(files(&slot), 2);
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        let dest = d.path().join("copy.redb");
        lease
            .source()
            .export(&dest, &token, graph_store::EXPORT_REPORT_BYTES, &mut |_| {})
            .unwrap();
        drop(lease);
        assert_eq!(slot.exports_running(), 0);
        let copy = V2Store::open(&dest).unwrap();
        assert_eq!(copy.raft_marker().unwrap(), Some(marker(1)));
        assert_eq!(
            graph_store::StoreRead::count_nodes(&copy, graph_core::NodeKind::File).unwrap(),
            1
        );
        assert!(!token.is_cancelled(), "nothing cancelled it");
    }

    /// Issue #336: a compact that runs (forced, or not forced on a store
    /// worth compacting) while an export is parked mid-copy does not wait
    /// for the copy: it cancels the export, which stops and removes its
    /// file, and goes ahead within seconds; the store serves afterwards.
    #[test]
    fn a_compact_cancels_a_parked_export_and_goes_ahead() {
        for force in [true, false] {
            let d = tempfile::tempdir().unwrap();
            let (slot, want) = if force {
                (small_slot(d.path()), 1)
            } else {
                // Worth compacting, with no handle open.
                let slot = big_slot(d.path());
                slot.with_store(|s| graph_store::Store::delete_scope(s, "o", Some("gone"), false))
                    .unwrap();
                slot.with_store(graph_store::Store::vacuum).unwrap();
                (slot, 60)
            };
            let dest = d.path().join("copy.redb");
            let (token, entered, export) = parked_export(&slot, dest.clone());
            entered
                .recv_timeout(Duration::from_secs(30))
                .expect("the export is copying");
            let t = Instant::now();
            let s2 = Arc::clone(&slot);
            let compact = std::thread::spawn(move || s2.compact_with(15, force));
            let st = compact.join().unwrap().unwrap();
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "the compact waited {:?}",
                t.elapsed()
            );
            assert_eq!(st.forced, force, "{st:?}");
            assert!(!st.skipped, "{st:?}");
            assert!(token.is_cancelled());
            let r = export.join().unwrap();
            assert!(matches!(r, Err(StoreError::Cancelled(_))), "{r:?}");
            assert!(!dest.exists(), "the cancelled copy was removed");
            assert_eq!(slot.exports_running(), 0);
            let t = Instant::now();
            assert_eq!(files(&slot), want);
            assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        }
    }

    /// Issue #336 (dev review): a non-forced compact that is not worth it
    /// skips while a snapshot export runs, without cancelling it (a
    /// frequent `vacuum --compact` would otherwise cancel every build and
    /// the log would never be purged). A forced one then cancels it.
    #[test]
    fn a_compact_not_worth_it_skips_without_cancelling_a_running_export() {
        let d = tempfile::tempdir().unwrap();
        let slot = small_slot(d.path());
        let dest = d.path().join("copy.redb");
        let (token, entered, export) = parked_export(&slot, dest.clone());
        entered
            .recv_timeout(Duration::from_secs(30))
            .expect("the export is copying");
        let st = slot.compact_with(15, false).unwrap();
        assert!(st.skipped && !st.forced, "{st:?}");
        assert!(!token.is_cancelled(), "the export was left alone");
        assert_eq!(slot.exports_running(), 1);
        let st = slot.compact().unwrap();
        assert!(st.forced && !st.skipped, "{st:?}");
        assert!(token.is_cancelled());
        let r = export.join().unwrap();
        assert!(matches!(r, Err(StoreError::Cancelled(_))), "{r:?}");
        assert!(!dest.exists());
        assert_eq!(files(&slot), 1);
    }

    /// Issue #336 (file semantics, run on Windows too): a snapshot install
    /// while an export holds a view of the old file (parked mid-copy)
    /// cancels the export and waits for it to let go before renaming the
    /// file, so the rename and the removal of the old file never meet an
    /// open handle.
    /// The install lands within seconds, the export ends cancelled with no
    /// file left, and the slot serves the installed store.
    #[test]
    fn an_install_cancels_a_parked_export_before_it_touches_the_file() {
        let d = tempfile::tempdir().unwrap();
        let slot = small_slot(d.path());
        // The snapshot to install: the store with a second file, marker 5.
        let src = d.path().join("snap.redb");
        {
            let other = tempfile::tempdir().unwrap();
            let o = small_slot(other.path());
            o.with_store(|s| {
                graph_store::Store::index_bytes(s, "o", "r", "b.rs", b"fn b() {}", None)?;
                s.mark_only(marker(5), None)
            })
            .unwrap();
            o.with_store(|s| s.export_snapshot(&src)).unwrap();
        }
        let dest = d.path().join("copy.redb");
        let (token, entered, export) = parked_export(&slot, dest.clone());
        entered
            .recv_timeout(Duration::from_secs(30))
            .expect("the export is copying");
        let t = Instant::now();
        slot.install_snapshot(&src).unwrap();
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "the install waited {:?}",
            t.elapsed()
        );
        assert!(token.is_cancelled());
        let r = export.join().unwrap();
        assert!(matches!(r, Err(StoreError::Cancelled(_))), "{r:?}");
        assert!(!dest.exists());
        let mut old = slot.path().as_os_str().to_owned();
        old.push(".old");
        assert!(
            !PathBuf::from(old).exists(),
            "nothing is left beside the store"
        );
        assert_eq!(files(&slot), 2);
        assert_eq!(
            slot.with_store(|s| s.raft_marker()).unwrap(),
            Some(marker(5))
        );
        // And a new export goes ahead on the installed store.
        let again = d.path().join("again.redb");
        let lease = slot.begin_export(&CancelToken::new()).unwrap();
        lease
            .source()
            .export(
                &again,
                &CancelToken::new(),
                graph_store::EXPORT_REPORT_BYTES,
                &mut |_| {},
            )
            .unwrap();
    }

    /// The staged file is synced before the rename makes it the store: one
    /// that cannot be fails the install, and the old store stays and
    /// answers (issue #480).
    #[test]
    fn an_install_whose_staged_file_cannot_be_synced_leaves_the_old_store() {
        let d = tempfile::tempdir().unwrap();
        let slot = small_slot(d.path());
        let src = d.path().join("staged.redb");
        slot.with_store(|s| s.export_snapshot(&src)).unwrap();
        slot.with_store(|s| s.mark_only(marker(7), None)).unwrap();
        let mode = |readonly| {
            let mut p = std::fs::metadata(&src).unwrap().permissions();
            p.set_readonly(readonly);
            std::fs::set_permissions(&src, p).unwrap();
        };
        mode(true);
        if std::fs::OpenOptions::new().write(true).open(&src).is_ok() {
            return; // root: every file can be opened
        }
        let e = slot.install_snapshot(&src).unwrap_err().to_string();
        assert!(e.contains("syncing the staged snapshot"), "{e}");
        assert!(src.exists(), "not renamed");
        let at = slot.with_store(|s| s.raft_marker()).unwrap();
        assert_eq!(at, Some(marker(7)), "the old store answers");
        mode(false);
        slot.install_snapshot(&src).unwrap();
    }

    /// The rename may not be on disk when the directory cannot be synced:
    /// the install fails, so the log keeps its entries (issue #480). Here
    /// the directory cannot even be opened, but it can be written to.
    #[cfg(unix)]
    #[test]
    fn an_install_whose_directory_cannot_be_synced_fails() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("store");
        std::fs::create_dir(&dir).unwrap();
        let slot = small_slot(&dir);
        let src = dir.join("staged.redb");
        slot.with_store(|s| s.export_snapshot(&src)).unwrap();
        let mode = |m| std::fs::set_permissions(&dir, PermissionsExt::from_mode(m)).unwrap();
        mode(0o300);
        if std::fs::File::open(&dir).is_ok() {
            mode(0o700);
            return; // root: every directory can be opened
        }
        let r = slot.install_snapshot(&src);
        mode(0o700);
        let e = r.unwrap_err().to_string();
        assert!(e.contains("snapshot's directory"), "{e}");
        assert!(!src.exists(), "the swap itself was done");
    }

    /// Issue #336 (QA review): a reopen after an I/O error (say a full disk
    /// during a build) cancels a parked export and waits for it before it
    /// closes and reopens the same file. Without that, the export's read
    /// transaction keeps redb's file lock, the reopen fails `Locked` and the
    /// store stays closed.
    #[test]
    fn a_reopen_after_an_io_error_cancels_a_parked_export() {
        let d = tempfile::tempdir().unwrap();
        let slot = small_slot(d.path());
        let dest = d.path().join("copy.redb");
        let (token, entered, export) = parked_export(&slot, dest.clone());
        entered
            .recv_timeout(Duration::from_secs(30))
            .expect("the export is copying");
        let t = Instant::now();
        slot.reopen_after_io_error().unwrap();
        assert!(t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
        assert!(token.is_cancelled());
        assert_eq!(slot.exports_running(), 0);
        let r = export.join().unwrap();
        assert!(matches!(r, Err(StoreError::Cancelled(_))), "{r:?}");
        assert!(!dest.exists());
        assert_eq!(files(&slot), 1);
        assert_eq!(
            slot.with_store(|s| s.raft_marker()).unwrap(),
            Some(marker(1))
        );
    }

    /// Issue #336: closing the store (shutdown) cancels a parked export and
    /// waits for it, so the file is really closed when `close` returns: the
    /// same path opens again at once in this process (redb's file lock is
    /// released), as an in-process restart needs.
    #[test]
    fn close_waits_for_a_cancelled_export_to_let_go_of_the_file() {
        let d = tempfile::tempdir().unwrap();
        let slot = small_slot(d.path());
        let (token, entered, export) = parked_export(&slot, d.path().join("copy.redb"));
        entered
            .recv_timeout(Duration::from_secs(30))
            .expect("the export is copying");
        let t = Instant::now();
        slot.close();
        assert!(t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
        assert!(token.is_cancelled());
        assert_eq!(slot.exports_running(), 0);
        assert!(matches!(
            slot.begin_export(&CancelToken::new()),
            Err(StoreError::Locked(_))
        ));
        let reopened =
            StoreSlot::open(slot.path(), vec![], None, Duration::from_secs(900)).unwrap();
        assert_eq!(files(&reopened), 1);
        let r = export.join().unwrap();
        assert!(matches!(r, Err(StoreError::Cancelled(_))), "{r:?}");
    }

    /// During an install client reads fail fast with `Locked`; apply-side
    /// access waits; afterwards reads work again.
    #[test]
    fn reads_fail_fast_while_a_snapshot_installs() {
        let d = tempfile::tempdir().unwrap();
        let slot = StoreSlot::open(
            &d.path().join("g.redb"),
            vec![],
            None,
            Duration::from_secs(900),
        )
        .unwrap();
        let src = d.path().join("snap.redb");
        slot.with_store(|s| s.export_snapshot(&src)).unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        slot.set_install_gate(Some(Arc::new(move || {
            entered_tx.send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
        })));
        let s2 = Arc::clone(&slot);
        let installer = std::thread::spawn(move || s2.install_snapshot(&src));
        entered_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the install reached its gate");
        let e = slot
            .with_store_read(|s| graph_store::StoreRead::count_nodes(s, graph_core::NodeKind::File))
            .unwrap_err();
        assert!(
            matches!(e, StoreError::Locked(ref m) if m.contains("snapshot")),
            "{e}"
        );
        release_tx.send(()).unwrap();
        installer.join().unwrap().unwrap();
        assert!(!slot.is_installing());
        slot.with_store_read(|s| {
            graph_store::StoreRead::count_nodes(s, graph_core::NodeKind::File)
        })
        .unwrap();
    }
}
