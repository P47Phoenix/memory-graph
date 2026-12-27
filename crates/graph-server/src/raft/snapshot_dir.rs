//! [`SnapshotDir`]: the snapshot files of one node (ADR 0004 D6/D7).
//!
//! Layout: `<snapshots_dir>/snap-<term>-<index>.redb` (an exported store
//! whose own `RAFT_SM` marker is the snapshot's last log id) plus
//! `snap-<term>-<index>.meta` ([`SnapshotSidecar`], JSON: term, index,
//! membership, sha256, size, extractors hash, store format). One pair is
//! kept: older pairs are removed only after a new one is complete.
//!
//! Crash safety: a build exports to its own `snap-build-<nanos>-<n>.redb.tmp`
//! (unique per build, so concurrent builds never touch each other's file and
//! every error path removes it), renames it to its final name, then writes
//! the meta through a temp file and a rename.
//! The current snapshot is the highest-index meta whose data file exists
//! with the recorded size; a crash between the renames leaves a data file
//! without a meta (ignored, and the previous pair is still there because it
//! is only removed afterwards). Pruning older pairs never touches a
//! `*.tmp` file, which may be a concurrent build's export in progress
//! (#185); temp files orphaned by a crash are swept when the directory is
//! opened.
//!
//! Concurrency: builds (blocking tasks) and installs can run at the same
//! time. Each promotion (rename, fsync, meta, prune) holds one lock, so a
//! prune never removes another promotion's renamed file before its meta
//! exists. A promotion older than the current pair (a build that exported
//! before an install of a later snapshot finished) is discarded and the
//! newer pair kept: openraft's snapshot only ever moves forward, and a
//! newer committed snapshot is always a valid answer.
//!
//! A build at an index that already has a complete pair reuses it, unless that pair was made by another build
//! (older store format or other extractors, #151): the rebuilt pair is then
//! named `snap-<term>-<index>-r<nanos>` rather than overwriting the existing
//! file, so a meta never describes a different file of the same name and a
//! file being streamed is never replaced. The current pair is chosen by the
//! meta's contents, not its name.
//!
//! Reference snapshots (ADR 0014, issue #347): a single-node `--db` server
//! in reference mode ([`SnapshotMode`]) writes no data file. A build reads
//! the live store's marker and membership and writes only
//! `snap-<term>-<index>.ref.meta` (sidecar `kind: reference`, format 2, no
//! sha256, size 0), then prunes every other pair, a copy included. Its
//! phantom data path `snap-<term>-<index>.ref.redb` is never created; it
//! keeps [`meta_path_of`] and [`read_sidecar`] working. The store's marker
//! is at or above a reference's index, durably (every apply commits its
//! marker with its data), so openraft can purge the log up to it. Such a
//! build takes no disk guard: it writes a few hundred bytes. A real copy is
//! made only on demand ([`SnapshotDir::export_copy`], for `cluster snapshot
//! --out` and `--upload`), into a temp file outside the pairs, behind the
//! disk guard. A reference is never streamed to a follower
//! (`network::send_snapshot` refuses it) nor handed to the backup uploader.
//!
//! Cancellation (issue #337): every build exports with its own
//! [`CancelToken`]. A snapshot install ([`begin_install`](SnapshotDir::begin_install))
//! and the node's shutdown ([`shut_down`](SnapshotDir::shut_down)) cancel
//! the running builds, which stop within a few rows, let go of the store
//! and remove their temp file; a build started meanwhile starts cancelled.
//! A build exports from a [`StoreSlot::begin_export`] lease, holding the
//! slot's lock only to take its view (issue #336), so any other swap or
//! close of the store (a compact, a reopen after an I/O error) cancels it
//! the same way through the same token. A cancelled build is counted apart
//! (`BuildState::cancelled`), not as a failure.
use super::types::{LogId, SnapshotFile, SnapshotMeta, StoredMembership, TypeConfig};
use crate::disk::DiskGuard;
use crate::slot::StoreSlot;
use graph_store::{CancelToken, ExportProgress, StoreError, V2Store};
use openraft::Snapshot;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// What a snapshot is (ADR 0014, issue #347), and what a node's builds
/// make (`serve --snapshot-mode`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SnapshotMode {
    /// A full copy of the store in its own file (ADR 0004 D7): what a
    /// follower is sent and what a backup uploads. The only kind before
    /// ADR 0014, so a sidecar without a `kind` is one.
    #[default]
    Copy,
    /// Metadata only: the live store is the snapshot. Its marker is at or
    /// above the recorded index, durably, so openraft can purge the log up
    /// to it. Only a single-node `--db` server makes them; there is no data
    /// file, so it can never be streamed or uploaded.
    Reference,
}

impl SnapshotMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Reference => "reference",
        }
    }
}

impl std::str::FromStr for SnapshotMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "copy" => Ok(Self::Copy),
            "reference" => Ok(Self::Reference),
            other => Err(format!("`{other}`: expected reference or copy")),
        }
    }
}

impl std::fmt::Display for SnapshotMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The sidecar format of a copy: the format every binary before ADR 0014
/// wrote, so a copy's sidecar (and a backup's `.meta`) stays readable by
/// them (they ignore the new `kind` and `format` fields).
pub const SIDECAR_FORMAT_COPY: u32 = 1;
/// The sidecar format of a reference (ADR 0014).
pub const SIDECAR_FORMAT_REFERENCE: u32 = 2;
/// The highest sidecar format this binary reads. A snapshot directory
/// holding a higher one (a newer binary's) is refused at start-up, and a
/// backup with one is refused by `--restore`.
pub const SIDECAR_FORMAT_MAX: u32 = SIDECAR_FORMAT_REFERENCE;

fn sidecar_format_default() -> u32 {
    SIDECAR_FORMAT_COPY
}

/// The `.meta` next to a snapshot file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotSidecar {
    pub term: u64,
    pub index: u64,
    pub last_log_id: Option<LogId>,
    pub membership: StoredMembership,
    pub snapshot_id: String,
    /// Lowercase hex SHA-256 of the data file (empty for a reference).
    pub sha256: String,
    /// The data file's length (0 for a reference).
    pub size: u64,
    pub extractors_hash: String,
    pub store_format_version: u64,
    /// A copy or a reference (ADR 0014); absent (a sidecar written before
    /// it existed): a copy.
    #[serde(default)]
    pub kind: SnapshotMode,
    /// The sidecar format ([`SIDECAR_FORMAT_COPY`] or
    /// [`SIDECAR_FORMAT_REFERENCE`]); absent: 1.
    #[serde(default = "sidecar_format_default")]
    pub format: u32,
}

impl SnapshotSidecar {
    pub fn meta(&self) -> SnapshotMeta {
        SnapshotMeta {
            last_log_id: self.last_log_id,
            last_membership: self.membership.clone(),
            snapshot_id: self.snapshot_id.clone(),
        }
    }

    /// Whether this is a reference (no data file).
    pub fn is_reference(&self) -> bool {
        self.kind == SnapshotMode::Reference
    }
}

/// `snap-<term>-<index>` for a last log id (`snap-0-0` for an empty one).
pub fn stem(last: Option<&LogId>) -> String {
    match last {
        Some(id) => format!("snap-{}-{}", id.leader_id.term, id.index),
        None => "snap-0-0".into(),
    }
}

/// The phantom data path of a reference at `last`
/// (`snap-<term>-<index>.ref.redb`, never created): its meta is
/// `snap-<term>-<index>.ref.meta`, so [`meta_path_of`] and [`read_sidecar`]
/// work on it as on a copy's data file.
pub fn reference_path(dir: &Path, last: Option<&LogId>) -> PathBuf {
    dir.join(format!("{}.ref.redb", stem(last)))
}

/// The sidecar format recorded in a `.meta` file's text (1 when absent or
/// unreadable as JSON: the latter is warned about and skipped elsewhere).
fn format_of(text: &str) -> u64 {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| v.get("format").and_then(serde_json::Value::as_u64))
        .unwrap_or(SIDECAR_FORMAT_COPY as u64)
}

/// The `.meta` path of a snapshot data file.
pub fn meta_path_of(data: &Path) -> PathBuf {
    data.with_extension("meta")
}

/// Read the sidecar of a data file.
pub fn read_sidecar(data: &Path) -> Result<SnapshotSidecar, StoreError> {
    let p = meta_path_of(data);
    let text = std::fs::read_to_string(&p)
        .map_err(|e| StoreError::Storage(format!("reading `{}`: {e}", p.display())))?;
    serde_json::from_str(&text).map_err(|e| StoreError::Corrupt(format!("`{}`: {e}", p.display())))
}

/// SHA-256 (lowercase hex) and length of a file, read in 1 MiB blocks.
pub fn sha256_file(path: &Path) -> Result<(String, u64), StoreError> {
    sha256_file_with(path, u64::MAX, &mut || {})
}

/// How often a hash reports progress (issue #373).
const HASH_PROGRESS_EVERY: u64 = 64 << 20;

/// [`sha256_file`], calling `tick` each time another `every` bytes have
/// been hashed (issue #373: a long hash of a large copy is progress, not a
/// stall).
fn sha256_file_with(
    path: &Path,
    every: u64,
    tick: &mut dyn FnMut(),
) -> Result<(String, u64), StoreError> {
    let io = |e: std::io::Error| StoreError::Storage(format!("reading `{}`: {e}", path.display()));
    let f = std::fs::File::open(path).map_err(io)?;
    sha256_reader(f, every, tick).map_err(io)
}

/// The hash of [`sha256_file_with`] over any reader. A threshold, not a
/// multiple: a short read (NFS) must not skip every later tick.
fn sha256_reader(
    mut r: impl Read,
    every: u64,
    tick: &mut dyn FnMut(),
) -> std::io::Result<(String, u64)> {
    let every = every.max(1);
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut n = 0u64;
    let mut next = every;
    loop {
        let k = r.read(&mut buf)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        n += k as u64;
        while n >= next {
            next += every;
            tick();
        }
    }
    Ok((hex(&h.finalize()), n))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Rename `from` over `to` (removing `to` first where the platform's
/// rename refuses to replace an existing file).
pub fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) if to.exists() => {
            std::fs::remove_file(to)?;
            std::fs::rename(from, to)
        }
        Err(e) => Err(e),
    }
}

pub struct SnapshotDir {
    dir: PathBuf,
    extractors_hash: String,
    /// What this node's builds make (ADR 0014), set at open.
    mode: SnapshotMode,
    /// Snapshots installed from a leader since start (tests, status).
    installed: AtomicU64,
    /// Full copies built since start (not references, not on-demand
    /// exports).
    built: AtomicU64,
    /// References written since start.
    references: AtomicU64,
    /// On-demand copies exported since start ([`SnapshotDir::export_copy`]).
    exports: AtomicU64,
    /// Told about every new build (the backup uploader); must not block.
    on_built: std::sync::RwLock<Option<OnBuilt>>,
    /// Test failpoint: fail a promotion after the data file's rename and
    /// before its meta is written (a crash there).
    #[cfg(test)]
    pub(crate) fail_before_meta: std::sync::atomic::AtomicBool,
    /// Held across a whole promotion (rename, meta, prune).
    promote_lock: std::sync::Mutex<()>,
    /// Promotions that got as far as removing the older pairs
    /// ([`Self::current`]).
    promotions: AtomicU64,
    /// Makes temp names unique within this process.
    temp_seq: AtomicU64,
    /// What the builds did so far (issues #330, #331): the snapshot policy
    /// reads it to tell a build still running from one that failed.
    state: std::sync::Mutex<BuildState>,
    /// Test hook run inside a build ([`BuildHook`]).
    build_hook: std::sync::RwLock<Option<BuildHook>>,
    /// Test hook run as a build enters each post-copy step ([`PhaseHook`]).
    phase_hook: std::sync::RwLock<Option<PhaseHook>>,
    /// The node's disk guard, checked before every build (issue #348):
    /// `None` (unit tests, a bare directory) builds unchecked.
    disk_guard: std::sync::RwLock<Option<DiskGuard>>,
    /// How often a running build logs its progress.
    progress_every: std::sync::Mutex<std::time::Duration>,
    /// Progress lines logged since start (tests).
    progress_reports: AtomicU64,
    /// Why snapshots are blocked now (set by the snapshot policy; shown by
    /// `cluster status`).
    blocked: std::sync::Mutex<Option<String>>,
    /// Test hook run inside every on-demand export.
    export_hook: std::sync::RwLock<Option<BuildHook>>,
    /// Test hook run on every progress report of a running compact
    /// ([`CompactHook`], issue #366).
    compact_hook: std::sync::RwLock<Option<CompactHook>>,
    /// The running compact's latest progress (issue #366), by compact id;
    /// read by its progress log and [`compact_progress`](Self::compact_progress).
    compact_now: ProgressMap,
    /// The single-flight on-demand copy.
    shared: Arc<std::sync::Mutex<SharedExport>>,
    shared_cv: std::sync::Condvar,
    /// The running builds' cancel tokens, installs under way and the
    /// shutdown flag (issue #337).
    cancels: std::sync::Mutex<Cancels>,
    /// The running builds' latest progress, by build (issue #337): fed by
    /// the export's callback, read by the progress log and
    /// [`build_progress`](Self::build_progress).
    progress_now: ProgressMap,
    /// A build whose counts have not moved for this long is stalled
    /// (issue #339); zero: never.
    stall_warn: std::sync::Mutex<std::time::Duration>,
    /// Stall warnings and resumes logged since start (tests); live, not
    /// summed when a build ends.
    stall_warnings: std::sync::Arc<AtomicU64>,
    stall_resumes: std::sync::Arc<AtomicU64>,
    /// Received snapshots handed to openraft (tests).
    handed_over: AtomicU64,
    /// Test hook run at each step of an install ([`InstallHook`]).
    install_hook: std::sync::RwLock<Option<InstallHook>>,
}

/// The running builds' latest progress, by build id.
type ProgressMap = std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<u64, BuildProgress>>>;

/// Test hook run on a running compact's progress reports (issue #366),
/// with the compact's token: one that blocks until the token is cancelled
/// stands for a compact that takes hours.
pub type CompactHook = Arc<dyn Fn(&CancelToken) + Send + Sync>;

/// What cancelled a compact (issue #366), set once by the first cause.
type CompactCause = Arc<std::sync::OnceLock<&'static str>>;

/// [`CompactCause`]s.
const CAUSE_SHUTDOWN: &str = "shutdown";
const CAUSE_INSTALL: &str = "install";

/// What cancels builds (issue #337) and compacts (issue #366).
#[derive(Default)]
struct Cancels {
    next_id: u64,
    running: Vec<(u64, CancelToken)>,
    /// Running `vacuum --compact`s ([`SnapshotDir::run_compact`]), with
    /// what cancelled each (recorded when it is cancelled: an install's
    /// count is back to zero by the time the compact reports).
    compacts: Vec<(u64, CancelToken, CompactCause)>,
    installs: u32,
    shut_down: bool,
}

/// A running build's progress, from its export's callback (issue #337).
#[derive(Debug, Clone)]
pub struct BuildProgress {
    /// The export's own counts (bytes, rows, tables, and their totals).
    pub export: ExportProgress,
    /// The store file's size when the build started.
    pub store_bytes: u64,
    pub started: std::time::Instant,
    /// When the export's counts (bytes, rows, tables) last changed; the
    /// build's start until it reports any (issue #339: the stall check).
    pub last_change: std::time::Instant,
    /// The step the build is in (issue #373): [`PHASE_COPY`], then the
    /// post-copy steps ([`PHASE_OPEN`] ...). Entering a step is progress, so
    /// a stall means "this step has not moved for the threshold". Empty for
    /// a compact.
    pub phase: &'static str,
}

/// Build steps (issue #373), as `cluster status` shows them.
pub const PHASE_COPY: &str = "copy";
/// Opening the copy and reading its marker.
pub const PHASE_OPEN: &str = "open";
/// Waiting for the promote lock.
pub const PHASE_PROMOTE_LOCK: &str = "promote_lock";
/// The copy's sha256 (each block hashed is progress).
pub const PHASE_HASH: &str = "hash";
/// Renaming the copy to its final name.
pub const PHASE_RENAME: &str = "rename";
/// Syncing the data file.
pub const PHASE_FSYNC: &str = "fsync";
/// Writing the meta durably and pruning older pairs.
pub const PHASE_META: &str = "meta";

/// Test hook run as a build enters each post-copy step (issue #373), with
/// the step's name: one that blocks stands for a hung hash, fsync or lock.
pub type PhaseHook = std::sync::Arc<dyn Fn(&'static str) + Send + Sync>;

impl BuildProgress {
    /// Rows copied against the rows the export copies, clamped to 100
    /// (issue #339). Both counts are exact, from the export's own read
    /// transaction, so it reaches 100 when the copy ends. It weighs every
    /// row alike, so a table of large rows moves it less than its share of
    /// the bytes. (It used to be bytes copied against the store file's
    /// size, which counts free pages and page overhead the copy leaves
    /// out: a full build ended near 32%.) No rows to copy: 100 once every
    /// table is done, else 0.
    pub fn approx_percent(&self) -> u64 {
        let e = &self.export;
        if e.rows_total == 0 {
            return if e.tables_total > 0 && e.tables_done >= e.tables_total {
                100
            } else {
                0
            };
        }
        e.rows_written
            .saturating_mul(100)
            .checked_div(e.rows_total)
            .unwrap_or(0)
            .min(100)
    }

    /// How long the build has made no progress, once that is at least
    /// `threshold` (zero: never); see [`super::build_stall::stalled_for`].
    pub fn stalled_for(&self, threshold: std::time::Duration) -> Option<std::time::Duration> {
        super::build_stall::stalled_for(self.last_change, std::time::Instant::now(), threshold)
    }

    /// The `last_change` of a build whose export now reports `p` at `now`,
    /// after `prev`: progress is a change of the counts, not a report, so
    /// unchanged counts keep the previous instant (issue #339).
    pub(super) fn next_last_change(
        prev: Option<&BuildProgress>,
        p: &ExportProgress,
        now: std::time::Instant,
    ) -> std::time::Instant {
        match prev {
            Some(prev) if !prev.moved_from(p) => prev.last_change,
            _ => now,
        }
    }

    /// The counts whose change is progress.
    pub(super) fn moved_from(&self, p: &ExportProgress) -> bool {
        (
            self.export.bytes_written,
            self.export.rows_written,
            self.export.tables_done,
        ) != (p.bytes_written, p.rows_written, p.tables_done)
    }
}

/// Holds off builds while a snapshot install runs
/// ([`SnapshotDir::begin_install`]).
pub struct Installing<'a>(&'a SnapshotDir);

impl Drop for Installing<'_> {
    fn drop(&mut self) {
        let mut c = self.0.lock_cancels();
        c.installs = c.installs.saturating_sub(1);
    }
}

/// A temp file removed when dropped (every error path); a no-op once the
/// file has been renamed into place. An on-demand copy
/// ([`SnapshotDir::export_copy`]) hands one to whoever streams or uploads
/// it, and the copy is removed when they drop it.
#[derive(Debug)]
pub struct TempFile(PathBuf);

impl TempFile {
    /// Take ownership of the file at `path`: it is removed when this is
    /// dropped.
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Give up ownership: the file stays, and whoever takes the returned
    /// path removes it.
    pub fn keep(mut self) -> PathBuf {
        let path = std::mem::take(&mut self.0);
        std::mem::forget(self);
        path
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Test hook run by a build with its temp file, after the export and while
/// its export lease still holds the store's file open (no slot lock is
/// held, issue #336): an `Err` fails the build there (a failed or disk-full
/// export, issues #330/#331), and a hook that blocks stands for a long
/// export (one that polls [`SnapshotDir::cancel_requested`] stands for a
/// cooperative one, which a swap or close of the store cancels and waits
/// for).
pub type BuildHook = std::sync::Arc<dyn Fn(&Path) -> Result<(), StoreError> + Send + Sync>;

/// A step of a snapshot install on the receiving node, in order (issue
/// #480): where the test-only [`InstallHook`] is called.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStep {
    /// Part of the snapshot was written to the received (temp) file.
    Receiving,
    /// The received file is complete and verified; openraft has not been
    /// told about it.
    Received,
    /// openraft's state machine took the file; nothing is replaced yet.
    HandedOver,
    /// The staged copy beside the store is complete; the store is the old one.
    Staged,
    /// The store is the snapshot's; the snapshot is not the current one.
    Swapped,
    /// The received file has its final name, but no meta yet.
    Renamed,
    /// The snapshot is the current one.
    Promoted,
    /// The log's purge up to the snapshot is released (openraft's next write
    /// to the log runs it); openraft has not been answered.
    Released,
}

impl InstallStep {
    pub const ALL: [InstallStep; 8] = [
        Self::Receiving,
        Self::Received,
        Self::HandedOver,
        Self::Staged,
        Self::Swapped,
        Self::Renamed,
        Self::Promoted,
        Self::Released,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Receiving => "receiving",
            Self::Received => "received",
            Self::HandedOver => "handed-over",
            Self::Staged => "staged",
            Self::Swapped => "swapped",
            Self::Renamed => "renamed",
            Self::Promoted => "promoted",
            Self::Released => "released",
        }
    }
}

impl std::str::FromStr for InstallStep {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|k| k.as_str() == s)
            .ok_or_else(|| format!("`{s}`: not a step of a snapshot install"))
    }
}

/// Test hook run on a blocking thread at each step of a snapshot install
/// (issue #480). One that never returns holds the install there until the
/// process is killed; one that panics fails the install there, which stops
/// the node with the files as they are.
pub type InstallHook = std::sync::Arc<dyn Fn(InstallStep) + Send + Sync>;

/// A running build logs its progress this often by default.
pub const BUILD_PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

/// What this node's snapshot builds did since start (issues #330, #331).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildState {
    /// Builds started.
    pub started: u64,
    /// Builds ended, either way.
    pub finished: u64,
    /// Builds that failed.
    pub failed: u64,
    /// Failures since the last successful build (a build the disk guard
    /// refused before writing anything is not one).
    pub consecutive_failures: u32,
    /// The last failure's error.
    pub last_error: Option<String>,
    /// Builds cancelled (by a snapshot install, a compact or other swap of
    /// the store, or the node's shutdown, issues #337/#336): ended, but
    /// neither failed nor successful.
    pub cancelled: u64,
    /// How long the last successful build took.
    pub last_duration: Option<std::time::Duration>,
}

impl BuildState {
    /// Whether a build is under way.
    pub fn running(&self) -> bool {
        self.started > self.finished
    }
}

/// Stops a build's progress thread when dropped.
struct Progress<'a> {
    stop: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<u64>>,
    total: &'a AtomicU64,
}

impl Drop for Progress<'_> {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let n = t.join().unwrap_or(0);
            self.total.fetch_add(n, Ordering::SeqCst);
        }
    }
}

/// An on-demand copy of the store shared by everyone who asked for it
/// while it was made ([`SnapshotDir::export_copy_shared`]): its sidecar and
/// its temp file, removed when the last holder drops it.
#[derive(Debug, Clone)]
pub struct SharedCopy {
    pub side: SnapshotSidecar,
    pub file: Arc<TempFile>,
}

/// A finished on-demand copy is kept this long for a later caller.
pub const EXPORT_KEEP: std::time::Duration = std::time::Duration::from_secs(600);

/// The single-flight state of on-demand copies.
struct SharedExport {
    running: bool,
    /// Exports finished since start.
    gen: u64,
    /// The last export's copy, while it is kept.
    cached: Option<SharedCopy>,
    /// The last export's error, for its waiters.
    last_error: Option<SharedError>,
    keep: std::time::Duration,
    /// Set by [`SnapshotDir::shut_down`]: nothing is kept or reused from
    /// then on.
    shut_down: bool,
}

/// Ends a single-flight export when dropped
/// ([`SnapshotDir::export_copy_shared`]): clears `running`, records the
/// copy (kept for its keep) or the error (a panic when no result was set),
/// and wakes the waiters.
struct ExportFinish<'a> {
    shared: &'a Arc<std::sync::Mutex<SharedExport>>,
    cv: &'a std::sync::Condvar,
    result: Option<Result<SharedCopy, SharedError>>,
}

impl Drop for ExportFinish<'_> {
    fn drop(&mut self) {
        let mut st = lock_unpoisoned(self.shared);
        st.running = false;
        st.gen += 1;
        let gen = st.gen;
        match self.result.take() {
            // After shutdown the copy goes to its holders only, never into
            // the keep (an export that passed its cancel check just before
            // the shutdown would otherwise outlive it).
            Some(Ok(_)) if st.shut_down => {
                st.cached = None;
                st.last_error = None;
            }
            Some(Ok(c)) => {
                st.cached = Some(c);
                st.last_error = None;
                // Drop the kept copy once the keep runs out (its holders
                // keep the file until they are done).
                let shared = Arc::clone(self.shared);
                let keep = st.keep;
                let _ = std::thread::Builder::new()
                    .name("snapshot-export-keep".into())
                    .spawn(move || {
                        std::thread::sleep(keep);
                        let mut st = lock_unpoisoned(&shared);
                        if st.gen == gen {
                            st.cached = None;
                        }
                    });
            }
            Some(Err(e)) => {
                st.cached = None;
                st.last_error = Some(e);
            }
            None => {
                st.cached = None;
                st.last_error = Some(SharedError {
                    cancelled: false,
                    msg: "the on-demand snapshot copy failed (it panicked)".into(),
                });
            }
        }
        drop(st);
        self.cv.notify_all();
    }
}

/// The error of a cancelled on-demand copy, with its cause, for the
/// `--out` / `--upload` caller.
fn export_cancelled() -> StoreError {
    StoreError::Cancelled(
        "on-demand snapshot copy cancelled: the server is shutting down, or the store file is \
         being swapped (a `vacuum --compact`, a reopen after an I/O error, or a snapshot \
         install); the copy was removed"
            .into(),
    )
}

/// An on-demand export's registration in the cancel bookkeeping
/// ([`SnapshotDir::export_copy`]); removed when dropped.
struct Registered<'a>(&'a SnapshotDir, u64);

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.0.unregister_build(self.1);
    }
}

/// The error of a compact cancelled by a shutdown or an install (issue
/// #366; `what`: "cancelled" or "not started"), with what to do next.
fn compact_cancelled(what: &str, cause: Option<&'static str>) -> StoreError {
    let msg = match cause {
        Some(CAUSE_INSTALL) => format!(
            "compact {what}: a snapshot install from the leader is replacing the store; no temp \
             copy is left. The installed snapshot is itself a compact copy, so there is no need to \
             run `vacuum --compact` again"
        ),
        Some(_) => format!(
            "compact {what}: the server is shutting down; the store file is unchanged (no temp \
             copy left). Run `vacuum --compact` again once the server is back"
        ),
        None => format!(
            "compact {what}: it was cancelled; the store file is unchanged (no temp copy left)"
        ),
    };
    StoreError::Cancelled(msg)
}

/// A compact's registration in the cancel bookkeeping
/// ([`SnapshotDir::run_compact`]); removed when dropped.
struct CompactRegistered<'a>(&'a SnapshotDir, u64);

impl Drop for CompactRegistered<'_> {
    fn drop(&mut self) {
        self.0.unregister_compact(self.1);
    }
}

/// An export's error as its waiters get it (`StoreError` is not `Clone`):
/// a cancel stays a cancel.
#[derive(Debug, Clone)]
struct SharedError {
    cancelled: bool,
    msg: String,
}

impl SharedError {
    fn of(e: &StoreError) -> Self {
        match e {
            StoreError::Cancelled(m) => Self {
                cancelled: true,
                msg: m.clone(),
            },
            e => Self {
                cancelled: false,
                msg: e.to_string(),
            },
        }
    }

    fn to_error(&self) -> StoreError {
        if self.cancelled {
            StoreError::Cancelled(self.msg.clone())
        } else {
            StoreError::Storage(self.msg.clone())
        }
    }
}

fn lock_unpoisoned<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What a promotion did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Promoted {
    /// The file became the current pair.
    New,
    /// A newer pair already existed; the file was discarded.
    Stale,
    /// A build found a complete pair of this build at the same log id
    /// already in place (a concurrent build won the race, #217); the file
    /// was discarded and that pair returned.
    Reused,
}

/// The copy of a received snapshot that an install swaps the store for.
fn staged_path(store: &Path) -> PathBuf {
    let mut p = store.as_os_str().to_owned();
    p.push(".install.tmp");
    PathBuf::from(p)
}

/// Remove what an install that never finished left beside the store: the
/// staged copy, a full one, without whose room a nearly full volume would
/// refuse the leader's snapshot for good. The caller has the store open, so
/// no other process is installing into it.
pub fn remove_install_leftovers(store: &Path) {
    let p = staged_path(store);
    match std::fs::remove_file(&p) {
        Ok(()) => tracing::info!(
            file = %p.display(),
            "removed what an interrupted snapshot install left"
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(
            file = %p.display(),
            error = %e,
            "could not remove what an interrupted snapshot install left"
        ),
    }
}

/// Warn about a `graph.redb.old` beside the store. A version that swapped
/// the store with two renames could leave one, but so can an operator who
/// put another store in place, and then it may be the only copy of the live
/// one: it is never deleted.
pub fn report_old_store(store: &Path) {
    let mut p = store.as_os_str().to_owned();
    p.push(".old");
    let p = PathBuf::from(p);
    if let Ok(m) = std::fs::metadata(&p) {
        tracing::warn!(
            file = %p.display(),
            bytes = m.len(),
            "an old copy of the store takes up space here: an earlier version's snapshot \
             install may have left it. The server does not use it; delete it if nobody put it \
             there on purpose"
        );
    }
}

/// Called with each newly built snapshot pair (not a reused one).
pub type OnBuilt = std::sync::Arc<dyn Fn(&SnapshotSidecar, &Path) + Send + Sync>;

impl SnapshotDir {
    /// [`open_with_mode`](Self::open_with_mode) making copies.
    pub fn open(dir: &Path, extractors_hash: &str) -> Result<Self, StoreError> {
        Self::open_with_mode(dir, extractors_hash, SnapshotMode::Copy)
    }

    /// Create the directory if needed and drop what an interrupted build,
    /// install or on-demand export left: temp files, and a `snap-*.redb`
    /// whose meta was not written yet. Nothing reads one without its meta,
    /// and it is a full copy of the store, which the start-up repair of an
    /// interrupted install needs the room for (issue #480). Refuses a directory
    /// holding a sidecar in a format above [`SIDECAR_FORMAT_MAX`] (written
    /// by a newer binary): skipping it would leave openraft without a
    /// snapshot over a purged log.
    pub fn open_with_mode(
        dir: &Path,
        extractors_hash: &str,
        mode: SnapshotMode,
    ) -> Result<Self, StoreError> {
        std::fs::create_dir_all(dir)
            .map_err(|e| StoreError::Storage(format!("creating `{}`: {e}", dir.display())))?;
        let mut no_meta = Vec::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.ends_with(".tmp") {
                    let _ = std::fs::remove_file(e.path());
                    continue;
                }
                if name.starts_with("snap-")
                    && name.ends_with(".redb")
                    && matches!(meta_path_of(&e.path()).try_exists(), Ok(false))
                {
                    no_meta.push(e.path());
                    continue;
                }
                if !(name.starts_with("snap-") && name.ends_with(".meta")) {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(e.path()) else {
                    continue;
                };
                let format = format_of(&text);
                if format > SIDECAR_FORMAT_MAX as u64 {
                    return Err(StoreError::Rejected(format!(
                        "snapshot meta `{}` is sidecar format {format}, and this binary reads \
                         formats up to {SIDECAR_FORMAT_MAX}: a newer memory-graph wrote it. Run \
                         that version (or newer), or remove this snapshots directory (the \
                         server then builds a fresh snapshot of its store when it starts)",
                        e.path().display()
                    )));
                }
            }
        }
        // Only now that no newer binary's files are here.
        for p in no_meta {
            tracing::info!(file = %p.display(), "removing a snapshot file that has no meta");
            let _ = std::fs::remove_file(&p);
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            extractors_hash: extractors_hash.to_string(),
            mode,
            installed: AtomicU64::new(0),
            built: AtomicU64::new(0),
            references: AtomicU64::new(0),
            exports: AtomicU64::new(0),
            on_built: std::sync::RwLock::new(None),
            #[cfg(test)]
            fail_before_meta: Default::default(),
            promote_lock: std::sync::Mutex::new(()),
            promotions: AtomicU64::new(0),
            temp_seq: AtomicU64::new(0),
            state: Default::default(),
            build_hook: std::sync::RwLock::new(None),
            phase_hook: std::sync::RwLock::new(None),
            disk_guard: std::sync::RwLock::new(None),
            progress_every: std::sync::Mutex::new(BUILD_PROGRESS_EVERY),
            progress_reports: AtomicU64::new(0),
            blocked: std::sync::Mutex::new(None),
            export_hook: std::sync::RwLock::new(None),
            compact_hook: std::sync::RwLock::new(None),
            compact_now: Default::default(),
            shared: Arc::new(std::sync::Mutex::new(SharedExport {
                running: false,
                gen: 0,
                cached: None,
                last_error: None,
                keep: EXPORT_KEEP,
                shut_down: false,
            })),
            shared_cv: std::sync::Condvar::new(),
            cancels: Default::default(),
            progress_now: Default::default(),
            stall_warn: std::sync::Mutex::new(super::build_stall::DEFAULT_SNAPSHOT_STALL_WARN),
            stall_warnings: Default::default(),
            stall_resumes: Default::default(),
            handed_over: AtomicU64::new(0),
            install_hook: std::sync::RwLock::new(None),
        })
    }

    fn lock_cancels(&self) -> std::sync::MutexGuard<'_, Cancels> {
        self.cancels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A snapshot install is starting (issue #337): cancel the running
    /// builds, which the install's swap would otherwise cancel and wait for
    /// anyway (issue #336), and start any build cancelled until the returned
    /// guard is dropped. The installed snapshot supersedes what they would
    /// have built.
    pub fn begin_install(&self) -> Installing<'_> {
        let mut c = self.lock_cancels();
        c.installs += 1;
        let n = c.running.len();
        for (_, t) in &c.running {
            t.cancel();
        }
        for (_, t, why) in &c.compacts {
            let _ = why.set(CAUSE_INSTALL);
            t.cancel();
        }
        let compacts = c.compacts.len();
        drop(c);
        if n > 0 {
            tracing::info!(
                builds = n,
                "a snapshot install cancels the running snapshot build"
            );
        }
        if compacts > 0 {
            tracing::warn!(
                compacts,
                "a snapshot install cancels the running compact (the installed snapshot replaces \
                 the store, and is itself a compact copy)"
            );
        }
        Installing(self)
    }

    /// The node is shutting down (issue #337): cancel the running builds
    /// and every later one, so the store can close without waiting for a
    /// copy to finish. Never undone (a restart opens a new directory
    /// handle).
    pub fn shut_down(&self) {
        let mut c = self.lock_cancels();
        c.shut_down = true;
        let n = c.running.len();
        for (_, t) in &c.running {
            t.cancel();
        }
        for (_, t, why) in &c.compacts {
            let _ = why.set(CAUSE_SHUTDOWN);
            t.cancel();
        }
        let compacts = c.compacts.len();
        drop(c);
        if n > 0 {
            tracing::info!(builds = n, "shutdown cancels the running snapshot build");
        }
        if compacts > 0 {
            tracing::warn!(
                compacts,
                "shutdown cancels the running compact (the store file is left as it was)"
            );
        }
        // A kept on-demand copy (ADR 0014) is not kept past shutdown: its
        // file goes once its last holder lets go, and nothing is kept or
        // reused from now on. (Reference builds are never registered here:
        // they copy nothing and stay instant.)
        let mut sh = lock_unpoisoned(&self.shared);
        sh.shut_down = true;
        sh.cached = None;
    }

    /// Whether a running build was asked to stop (tests: a [`BuildHook`]
    /// standing for a long export polls it like the export polls its
    /// token).
    #[doc(hidden)]
    pub fn cancel_requested(&self) -> bool {
        self.lock_cancels()
            .running
            .iter()
            .any(|(_, t)| t.is_cancelled())
    }

    /// The latest progress of the most recently started running build
    /// (`None`: no build is copying).
    pub fn build_progress(&self) -> Option<BuildProgress> {
        self.progress_now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .next_back()
            .cloned()
    }

    /// The latest progress of the running compact (issue #366; `None`:
    /// none is copying).
    pub fn compact_progress(&self) -> Option<BuildProgress> {
        lock_unpoisoned(&self.compact_now)
            .values()
            .next_back()
            .cloned()
    }

    /// Set (or clear) the test hook run on every progress report of a
    /// running compact ([`CompactHook`]).
    pub fn set_compact_hook(&self, f: Option<CompactHook>) {
        *self
            .compact_hook
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = f;
    }

    /// Run a compact (`vacuum --compact`, issue #366) as a cancellable,
    /// visible job: `f` gets a [`CancelToken`] and a progress callback to
    /// hand to `StoreSlot::compact_with_cancellable`. The node's shutdown
    /// ([`shut_down`](Self::shut_down)) and a snapshot install
    /// ([`begin_install`](Self::begin_install)) cancel it, so neither waits
    /// for a compact that may take hours under the slot's write lock; one
    /// asked for meanwhile never starts. A cancelled compact leaves the
    /// store file untouched and its temp copy removed, and fails with a
    /// `StoreError::Cancelled` naming the cause. While it copies, its
    /// progress is logged like a build's (with the same stall warning) and
    /// shown by [`compact_progress`](Self::compact_progress) (`cluster
    /// status`). `store_path` is the store file (its size is the progress's
    /// `store_bytes`).
    pub fn run_compact<T>(
        &self,
        store_path: &Path,
        f: impl FnOnce(&CancelToken, &mut dyn FnMut(&ExportProgress)) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let (id, token, why) = {
            let mut c = self.lock_cancels();
            c.next_id += 1;
            let id = c.next_id;
            let token = CancelToken::new();
            let why = CompactCause::default();
            if c.shut_down {
                let _ = why.set(CAUSE_SHUTDOWN);
                token.cancel();
            } else if c.installs > 0 {
                let _ = why.set(CAUSE_INSTALL);
                token.cancel();
            }
            c.compacts.push((id, token.clone(), Arc::clone(&why)));
            (id, token, why)
        };
        // Unregistered on every path, a panic included.
        let _registered = CompactRegistered(self, id);
        if token.is_cancelled() {
            return Err(compact_cancelled("not started", why.get().copied()));
        }
        let started = std::time::Instant::now();
        let store_bytes = std::fs::metadata(store_path).map_or(0, |m| m.len());
        lock_unpoisoned(&self.compact_now).insert(
            id,
            BuildProgress {
                export: ExportProgress::default(),
                store_bytes,
                started,
                last_change: started,
                phase: "",
            },
        );
        let _progress = self.progress_in(&self.compact_now, id, "compact");
        let hook = self
            .compact_hook
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let map = &self.compact_now;
        let mut report = |p: &ExportProgress| {
            {
                let mut m = lock_unpoisoned(map);
                let last_change =
                    BuildProgress::next_last_change(m.get(&id), p, std::time::Instant::now());
                m.insert(
                    id,
                    BuildProgress {
                        export: p.clone(),
                        store_bytes,
                        started,
                        last_change,
                        phase: "",
                    },
                );
            }
            if let Some(h) = &hook {
                h(&token);
            }
        };
        match f(&token, &mut report) {
            Err(StoreError::Cancelled(_)) if token.is_cancelled() => {
                Err(compact_cancelled("cancelled", why.get().copied()))
            }
            r => r,
        }
    }

    fn unregister_compact(&self, id: u64) {
        self.lock_cancels().compacts.retain(|(i, _, _)| *i != id);
        lock_unpoisoned(&self.compact_now).remove(&id);
    }

    /// Register a starting build's token (cancelled at once while an
    /// install runs or after shutdown).
    fn register_build(&self) -> (u64, CancelToken) {
        let mut c = self.lock_cancels();
        c.next_id += 1;
        let id = c.next_id;
        let token = CancelToken::new();
        if c.shut_down || c.installs > 0 {
            token.cancel();
        }
        c.running.push((id, token.clone()));
        (id, token)
    }

    fn unregister_build(&self, id: u64) {
        self.lock_cancels().running.retain(|(i, _)| *i != id);
        self.progress_now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    }

    /// Set (or clear) the hook told about each new build.
    pub fn set_on_built(&self, f: Option<OnBuilt>) {
        *self
            .on_built
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = f;
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn extractors_hash(&self) -> &str {
        &self.extractors_hash
    }

    pub fn installed(&self) -> u64 {
        self.installed.load(Ordering::SeqCst)
    }

    /// Full copies built since start (references and on-demand exports are
    /// not counted here).
    pub fn built(&self) -> u64 {
        self.built.load(Ordering::SeqCst)
    }

    /// References written since start.
    pub fn references_built(&self) -> u64 {
        self.references.load(Ordering::SeqCst)
    }

    /// On-demand copies exported since start.
    pub fn exports(&self) -> u64 {
        self.exports.load(Ordering::SeqCst)
    }

    /// What this node's builds make.
    pub fn mode(&self) -> SnapshotMode {
        self.mode
    }

    /// What the builds did so far.
    pub fn build_state(&self) -> BuildState {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn with_state(&self, f: impl FnOnce(&mut BuildState)) {
        f(&mut self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner));
    }

    /// Set (or clear) the test hook run inside every build ([`BuildHook`]).
    pub fn set_build_hook(&self, f: Option<BuildHook>) {
        *self
            .build_hook
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = f;
    }

    /// Set (or clear) the test hook run as a build enters each post-copy
    /// step ([`PhaseHook`], issue #373).
    pub fn set_phase_hook(&self, f: Option<PhaseHook>) {
        *self
            .phase_hook
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = f;
    }

    /// Build `id` is in step `phase` now (issue #373): its `last_change`
    /// moves (entering a step, or a hash block, is progress) and the test
    /// hook is told on entering a new step.
    fn enter_phase(&self, id: u64, phase: &'static str) {
        let entered = {
            let mut map = self
                .progress_now
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match map.get_mut(&id) {
                Some(p) => {
                    let entered = p.phase != phase;
                    p.phase = phase;
                    p.last_change = std::time::Instant::now();
                    entered
                }
                None => false,
            }
        };
        if entered {
            let hook = self
                .phase_hook
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(h) = hook {
                h(phase);
            }
        }
    }

    /// Set (or clear) the disk guard every build checks first
    /// ([`DiskGuard::check_snapshot`]; issue #348). The node sets it before
    /// anything can build: the start-up repairs, openraft's own rebuild in
    /// `Raft::new` (no snapshot on disk and a purged log), the snapshot
    /// policy and `cluster snapshot` all go through [`build`](Self::build).
    pub fn set_disk_guard(&self, guard: Option<DiskGuard>) {
        *self
            .disk_guard
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = guard;
    }

    /// Set how often a running build logs its progress (tests shorten it).
    pub fn set_progress_every(&self, every: std::time::Duration) {
        *self
            .progress_every
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = every;
    }

    /// Why snapshots are blocked now (`None`: they are not).
    pub fn blocked(&self) -> Option<String> {
        self.blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Set (or clear) why snapshots are blocked.
    pub fn set_blocked(&self, why: Option<String>) {
        *self
            .blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = why;
    }

    /// Progress lines logged by builds since start.
    pub fn progress_reports(&self) -> u64 {
        self.progress_reports.load(Ordering::SeqCst)
    }

    /// Set how long a running build may make no progress before it is
    /// reported stalled (`serve --snapshot-stall-warn`, issue #339); zero
    /// turns the check off. A build's stall warning reads it when the build
    /// starts; `cluster status` reads it on every call.
    pub fn set_stall_warn(&self, after: std::time::Duration) {
        *self
            .stall_warn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = after;
    }

    /// The stall threshold ([`set_stall_warn`](Self::set_stall_warn)).
    pub fn stall_warn(&self) -> std::time::Duration {
        *self
            .stall_warn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Stall warnings logged by builds since start (one per stall; tests).
    #[doc(hidden)]
    pub fn stall_warnings(&self) -> u64 {
        self.stall_warnings.load(Ordering::SeqCst)
    }

    /// Builds that moved again after a stall warning, since start (tests).
    #[doc(hidden)]
    pub fn stall_resumes(&self) -> u64 {
        self.stall_resumes.load(Ordering::SeqCst)
    }

    /// Received snapshots handed to openraft to install, since start
    /// (whether or not it installed them; tests).
    #[doc(hidden)]
    pub fn handed_over(&self) -> u64 {
        self.handed_over.load(Ordering::SeqCst)
    }

    pub(crate) fn note_handed_over(&self) {
        self.handed_over.fetch_add(1, Ordering::SeqCst);
    }

    /// Install (or clear) the test-only [`InstallHook`].
    #[doc(hidden)]
    pub fn set_install_hook(&self, f: Option<InstallHook>) {
        *self
            .install_hook
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = f;
    }

    fn install_hook(&self) -> Option<InstallHook> {
        self.install_hook
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Run the [`InstallHook`], if one is set (blocking).
    pub(crate) fn at_install_step(&self, step: InstallStep) {
        if let Some(h) = self.install_hook() {
            h(step);
        }
    }

    /// [`at_install_step`](Self::at_install_step) from async code.
    pub(crate) async fn at_install_step_async(&self, step: InstallStep) {
        if let Some(h) = self.install_hook() {
            let _ = tokio::task::spawn_blocking(move || h(step)).await;
        }
    }

    /// A fresh temp path for a snapshot being received.
    pub fn incoming_path(&self) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let n: u32 = rand::random();
        self.dir.join(format!("incoming-{nanos}-{n:08x}.redb.tmp"))
    }

    /// A fresh `<prefix>-<nanos>-<n>.redb.tmp` path in this directory.
    fn temp_path(&self, prefix: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let n = self.temp_seq.fetch_add(1, Ordering::SeqCst);
        self.dir.join(format!("{prefix}-{nanos}-{n:08x}.redb.tmp"))
    }

    fn data_path(&self, stem: &str) -> PathBuf {
        self.dir.join(format!("{stem}.redb"))
    }

    /// The complete snapshot pairs, highest index first.
    fn pairs(&self) -> Vec<(SnapshotSidecar, PathBuf)> {
        self.pairs_with(&|| ())
    }

    /// [`Self::pairs`], calling `listed` between the listing of the
    /// directory and the read of its files (a test seam).
    fn pairs_with(&self, listed: &dyn Fn()) -> Vec<(SnapshotSidecar, PathBuf)> {
        let mut out = Vec::new();
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return out;
        };
        let entries: Vec<_> = rd.flatten().collect();
        listed();
        for e in entries {
            let name = e.file_name().to_string_lossy().to_string();
            if !(name.starts_with("snap-") && name.ends_with(".meta")) {
                continue;
            }
            // `snap-T-I.ref.meta` -> `snap-T-I.ref.redb`: a reference's
            // phantom data path, which lines up with `meta_path_of`.
            let data = e.path().with_extension("redb");
            let Ok(side) = read_sidecar(&data) else {
                tracing::warn!(meta = %e.path().display(), "unreadable snapshot meta; ignored");
                continue;
            };
            if side.format > SIDECAR_FORMAT_MAX {
                // Refused at open; one written since is skipped.
                tracing::warn!(meta = %e.path().display(), format = side.format, "snapshot meta in a newer format; ignored");
                continue;
            }
            if side.is_reference() {
                // No data file: the live store is the snapshot.
                out.push((side, data));
                continue;
            }
            match std::fs::metadata(&data) {
                Ok(m) if m.len() == side.size => out.push((side, data)),
                _ => tracing::warn!(
                    file = %data.display(),
                    "snapshot file missing or not the size its meta records; ignored"
                ),
            }
        }
        // At one index (a rebuild that crashed before pruning, or a copy
        // and the reference that replaces it), a pair made by this build
        // comes first, then one of the kind this node makes.
        out.sort_by_key(|a| {
            (
                std::cmp::Reverse(a.0.index),
                self.is_outdated(&a.0),
                a.0.kind != self.mode,
            )
        });
        out
    }

    /// The current snapshot: the highest-index complete pair.
    pub fn current(&self) -> Option<(SnapshotSidecar, PathBuf)> {
        self.current_with(&|| ())
    }

    /// Readers take no lock (a promotion holds its lock while it hashes a
    /// whole copy), so a promotion can remove the pair that was just listed,
    /// and the one that replaces it was not there yet. Finding nothing
    /// while a promotion got to its pruning is therefore no answer: look
    /// again.
    fn current_with(&self, listed: &dyn Fn()) -> Option<(SnapshotSidecar, PathBuf)> {
        loop {
            let before = self.promotions.load(Ordering::SeqCst);
            let found = self.pairs_with(listed).into_iter().next();
            if found.is_some() || self.promotions.load(Ordering::SeqCst) == before {
                return found;
            }
        }
    }

    /// Issue #377: set aside every complete pair whose index is below
    /// `purged`, the Raft log's purge point (a snapshots folder restored
    /// from an older copy). openraft refuses to start on such a snapshot
    /// (it panics in `Raft::new`), and it can never serve a laggard: the
    /// entries between it and the purge point are gone. Each file of the
    /// pair is renamed with a `stale-` prefix, which every reader and the
    /// pruning ignore, so the `stale-*` files are kept for the operator.
    ///
    /// The meta is renamed first. A pair is only seen through its meta
    /// ([`Self::pairs`] lists `snap-*.meta`), so a crash between the two
    /// renames leaves no visible pair: just `stale-*.meta` and an orphan
    /// `snap-*.redb`. That orphan is not kept: the next build's
    /// `prune_except` removes it like any other `snap-*` leftover. (Data
    /// first would leave a meta whose data file is missing, also ignored,
    /// but meta first never lets a reader open a half-moved pair.) Returns
    /// the new paths.
    pub fn set_aside_below(&self, purged: u64) -> Result<Vec<PathBuf>, StoreError> {
        let _guard = self
            .promote_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut moved = Vec::new();
        for (side, data) in self.pairs() {
            if side.index >= purged {
                continue;
            }
            let mut files = vec![meta_path_of(&data)];
            if !side.is_reference() {
                files.push(data);
            }
            for from in files {
                let to = self.stale_path(&from);
                std::fs::rename(&from, &to).map_err(|e| {
                    StoreError::Storage(format!(
                        "setting aside the stale snapshot file `{}`: {e}",
                        from.display()
                    ))
                })?;
                moved.push(to);
            }
        }
        Ok(moved)
    }

    /// A free `stale-` name for `file` in this directory.
    fn stale_path(&self, file: &Path) -> PathBuf {
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let first = self.dir.join(format!("stale-{name}"));
        if !first.exists() {
            return first;
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        self.dir.join(format!("stale-{nanos}-{name}"))
    }

    /// Whether a pair was made by another build: an older store format (a
    /// snapshot from before an upgrade) or another extractor version set.
    /// Such a pair is never reused by a build, and is replaced at start-up
    /// (`node::repair_outdated_snapshot`) so no follower is sent it (#151).
    ///
    /// A snapshot of the other kind than this node makes (ADR 0014) is
    /// outdated too, so it is replaced at start-up the same way: a copy on
    /// a reference node (the old copy is pruned at once, freeing its disk),
    /// a reference on a copy node (a copy is built, after the disk guard).
    /// A reference on a reference node is never outdated: it holds no
    /// store bytes, so the format and the extractors do not apply to it.
    pub fn is_outdated(&self, side: &SnapshotSidecar) -> bool {
        match (side.kind, self.mode) {
            (SnapshotMode::Reference, SnapshotMode::Reference) => false,
            (SnapshotMode::Reference, SnapshotMode::Copy)
            | (SnapshotMode::Copy, SnapshotMode::Reference) => true,
            (SnapshotMode::Copy, SnapshotMode::Copy) => {
                side.store_format_version != graph_store::SCHEMA_VERSION
                    || side.extractors_hash != self.extractors_hash
            }
        }
    }

    /// Test-only: [`Self::current`] with a seam after its listing.
    #[cfg(test)]
    pub(super) fn testing_current_with(
        &self,
        listed: &dyn Fn(),
    ) -> Option<(SnapshotSidecar, PathBuf)> {
        self.current_with(listed)
    }

    pub fn current_snapshot(&self) -> Option<Snapshot<TypeConfig>> {
        self.current().map(|(side, path)| Snapshot {
            meta: side.meta(),
            snapshot: Box::new(SnapshotFile { path }),
        })
    }

    /// Remove every snapshot file but `keep` (and its meta). Errors are
    /// ignored: a file still being streamed to a follower on Windows may
    /// refuse, and a leftover is harmless (the next build retries).
    ///
    /// Temp files (`*.tmp`) are never removed here: one may belong to a
    /// concurrent build or install still writing it (#185). Each owner
    /// removes its own temp file, and [`SnapshotDir::open`] sweeps any
    /// left by a crash.
    fn prune_except(&self, keep: &Path) {
        // `keep` has its meta: a reader that starts from here on finds it.
        self.promotions.fetch_add(1, Ordering::SeqCst);
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let keep_meta = meta_path_of(keep);
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            let prunable = name.starts_with("snap-") && !name.ends_with(".tmp");
            if prunable && p != keep && p != keep_meta {
                let _ = std::fs::remove_file(&p);
            }
        }
    }

    /// Put `data` (a complete store file in this directory) in place as
    /// the snapshot `last`/`membership`: rename to its final name, then
    /// write its meta, then remove older pairs, all under `promote_lock`.
    ///
    /// If the current pair is newer than `last`, `data` is removed and the
    /// current pair returned with `Promoted::Stale`: a newer pair is never
    /// pruned for an older one.
    pub(super) fn promote(
        &self,
        data: &Path,
        last: Option<LogId>,
        membership: StoredMembership,
        snapshot_id: String,
    ) -> Result<(SnapshotSidecar, PathBuf, Promoted), StoreError> {
        self.promote_with(data, last, membership, snapshot_id, false, &|phase| {
            if phase == PHASE_FSYNC {
                self.at_install_step(InstallStep::Renamed);
            }
        })
    }

    /// [`Self::promote`] for a build: if a complete pair of this build
    /// (not [outdated](Self::is_outdated)) already exists at `last`, `data`
    /// is removed and that pair returned with `Promoted::Reused`. The check
    /// runs under `promote_lock`, so two builds at one index never both
    /// promote, and the second's prune never removes the file the first
    /// already handed to openraft (#217). An outdated pair at `last` is
    /// still replaced (#151).
    #[cfg(test)]
    pub(super) fn promote_built(
        &self,
        data: &Path,
        last: Option<LogId>,
        membership: StoredMembership,
        snapshot_id: String,
    ) -> Result<(SnapshotSidecar, PathBuf, Promoted), StoreError> {
        self.promote_built_phased(data, last, membership, snapshot_id, &|_| {})
    }

    /// [`Self::promote_built`], calling `phase` as it enters each step
    /// (issue #373: the promote lock, the hash, and each block hashed, the
    /// rename, the fsync, the meta).
    pub(super) fn promote_built_phased(
        &self,
        data: &Path,
        last: Option<LogId>,
        membership: StoredMembership,
        snapshot_id: String,
        phase: &dyn Fn(&'static str),
    ) -> Result<(SnapshotSidecar, PathBuf, Promoted), StoreError> {
        self.promote_with(data, last, membership, snapshot_id, true, phase)
    }

    fn promote_with(
        &self,
        data: &Path,
        last: Option<LogId>,
        membership: StoredMembership,
        snapshot_id: String,
        reuse_same_index: bool,
        phase: &dyn Fn(&'static str),
    ) -> Result<(SnapshotSidecar, PathBuf, Promoted), StoreError> {
        phase(PHASE_PROMOTE_LOCK);
        let _guard = self
            .promote_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((side, path)) = self.current() {
            if reuse_same_index
                && last.is_some()
                && side.last_log_id == last
                && !self.is_outdated(&side)
            {
                let _ = std::fs::remove_file(data);
                return Ok((side, path, Promoted::Reused));
            }
            if side.last_log_id > last {
                tracing::info!(
                    current = ?side.last_log_id,
                    incoming = ?last,
                    "snapshot older than the current one; discarded"
                );
                let _ = std::fs::remove_file(data);
                return Ok((side, path, Promoted::Stale));
            }
        }
        let io = |e: std::io::Error| StoreError::Storage(format!("snapshot: {e}"));
        phase(PHASE_HASH);
        // Progress every 64 MiB hashed (not every block: the callback
        // takes the progress map's lock).
        let (sha256, size) =
            sha256_file_with(data, HASH_PROGRESS_EVERY, &mut || phase(PHASE_HASH))?;
        let st = stem(last.as_ref());
        let mut final_path = self.data_path(&st);
        if data != final_path && final_path.exists() {
            // A pair at this index already exists (a rebuild of a snapshot
            // made by another build, #151): never overwrite its file, which
            // its meta describes and openraft may be streaming. The new pair
            // gets its own name; the old one is pruned once it is complete.
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            final_path = self.data_path(&format!("{st}-r{nanos}"));
        }
        if data != final_path {
            phase(PHASE_RENAME);
            replace_file(data, &final_path).map_err(io)?;
        }
        #[cfg(test)]
        if self.fail_before_meta.load(Ordering::SeqCst) {
            return Err(StoreError::Storage("failpoint: before the meta".into()));
        }
        // What the file is, not what this binary writes: a received file in
        // an older format is upgraded when `check_marker` opens it, and if it
        // were not, the sidecar says so and the start-up repair replaces it.
        let store_format_version =
            graph_store::detect_format(&final_path)?.unwrap_or(graph_store::SCHEMA_VERSION);
        let side = SnapshotSidecar {
            term: last.map_or(0, |l| l.leader_id.term),
            index: last.map_or(0, |l| l.index),
            last_log_id: last,
            membership,
            snapshot_id,
            sha256,
            size,
            extractors_hash: self.extractors_hash.clone(),
            store_format_version,
            kind: SnapshotMode::Copy,
            format: SIDECAR_FORMAT_COPY,
        };
        let meta = meta_path_of(&final_path);
        phase(PHASE_FSYNC);
        // Durable: the data file is synced before its meta exists, and the
        // meta through a synced temp file and a rename, then the directory
        // (a meta must never describe bytes that a power cut lost).
        std::fs::OpenOptions::new()
            .write(true)
            .open(&final_path)
            .and_then(|f| f.sync_all())
            .map_err(io)?;
        phase(PHASE_META);
        crate::paths::durable_write(
            &meta,
            serde_json::to_string_pretty(&side)
                .expect("sidecar serializes")
                .as_bytes(),
        )
        .map_err(io)?;
        self.prune_except(&final_path);
        Ok((side, final_path, Promoted::New))
    }

    /// Make a reference at `last` (the live store's marker, read by the
    /// caller) the current snapshot (ADR 0014): write its meta durably,
    /// then remove every other pair (a copy it replaces among them), under
    /// `promote_lock` like a copy's promotion. A current reference at the
    /// same log id is reused; a newer pair wins (`Stale`). A copy at the
    /// same log id is replaced, so a node moves from copies to references
    /// without waiting for a new entry.
    fn promote_reference(
        &self,
        last: Option<LogId>,
        membership: StoredMembership,
        snapshot_id: String,
    ) -> Result<(SnapshotSidecar, PathBuf, Promoted), StoreError> {
        let _guard = self
            .promote_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((side, path)) = self.current() {
            if last.is_some()
                && side.last_log_id == last
                && side.is_reference()
                && !self.is_outdated(&side)
            {
                return Ok((side, path, Promoted::Reused));
            }
            if side.last_log_id > last {
                tracing::info!(
                    current = ?side.last_log_id,
                    incoming = ?last,
                    "reference older than the current snapshot; not written"
                );
                return Ok((side, path, Promoted::Stale));
            }
        }
        #[cfg(test)]
        if self.fail_before_meta.load(Ordering::SeqCst) {
            return Err(StoreError::Storage("failpoint: before the meta".into()));
        }
        let data = reference_path(&self.dir, last.as_ref());
        let side = SnapshotSidecar {
            term: last.map_or(0, |l| l.leader_id.term),
            index: last.map_or(0, |l| l.index),
            last_log_id: last,
            membership,
            snapshot_id,
            sha256: String::new(),
            size: 0,
            // The binary that wrote it; not compared for a reference
            // (`is_outdated`), recorded for the operator.
            extractors_hash: self.extractors_hash.clone(),
            store_format_version: graph_store::SCHEMA_VERSION,
            kind: SnapshotMode::Reference,
            format: SIDECAR_FORMAT_REFERENCE,
        };
        let io = |e: std::io::Error| StoreError::Storage(format!("snapshot: {e}"));
        // Durable before openraft hears of it: a purge up to this index
        // must never outlive the meta that allowed it.
        crate::paths::durable_write(
            &meta_path_of(&data),
            serde_json::to_string_pretty(&side)
                .expect("sidecar serializes")
                .as_bytes(),
        )
        .map_err(io)?;
        self.prune_except(&data);
        Ok((side, data, Promoted::New))
    }

    /// Build a snapshot of the store in `slot` (blocking): export in one
    /// read transaction, read the copy's own marker, and promote. A build at
    /// an index that already has a complete pair reuses it.
    ///
    /// Every build is counted in [`build_state`](Self::build_state) (started,
    /// then finished, or failed with its error, or cancelled), logs its
    /// progress every [`BUILD_PROGRESS_EVERY`] while it runs (from the
    /// export's progress callback: bytes copied, tables and rows done, and a
    /// percentage of the rows), warns once if it stalls (issue #339), and
    /// removes its temp file on every error path.
    ///
    /// A build cancelled by an install, a swap of the store (a compact) or
    /// the shutdown (issues #337, #336) stops
    /// within a few rows of its copy and answers [`StoreError::Cancelled`];
    /// it counts in `cancelled`, not `failed`, and does not touch
    /// `consecutive_failures`.
    ///
    /// When the current copy already holds everything the store has applied,
    /// it is the answer and nothing is copied (issue #479).
    ///
    /// The disk guard ([`set_disk_guard`](Self::set_disk_guard)) is checked
    /// before a copy: a build without room for one copy of the store is refused
    /// before anything is written (a `disk full: ...` error, issue #348),
    /// logged, and counted as a failed build with that error (so a waiting
    /// `cluster snapshot` answers it at once), but not in
    /// `consecutive_failures`: nothing was attempted, so a refusal does not
    /// lengthen the snapshot policy's back-off after real failures.
    ///
    /// In reference mode (ADR 0014) a build writes only a meta at the live
    /// store's marker ([`build_reference`](Self::build_reference)): no copy,
    /// so no disk guard (a full volume must never stop the log from being
    /// purged) and no `on_built` (there is nothing to upload).
    pub fn build(&self, slot: &StoreSlot) -> Result<Snapshot<TypeConfig>, StoreError> {
        match self.mode {
            SnapshotMode::Reference => self.build_reference(slot),
            SnapshotMode::Copy => self.build_copy(slot),
        }
    }

    /// A reference build: the live store's marker and membership
    /// (`read_applied`), a durable meta, then the prune of every other
    /// pair. Counted in [`build_state`](Self::build_state) like a copy, so
    /// the snapshot policy follows it the same way.
    pub fn build_reference(&self, slot: &StoreSlot) -> Result<Snapshot<TypeConfig>, StoreError> {
        let started = std::time::Instant::now();
        self.with_state(|st| st.started += 1);
        let r: Result<Snapshot<TypeConfig>, StoreError> = (|| {
            let (last, membership) =
                slot.with_store(super::state_machine::StoreStateMachine::read_applied)?;
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            let snapshot_id = format!("{}-ref-{nanos}", stem(last.as_ref()));
            let (side, path, promoted) = self.promote_reference(last, membership, snapshot_id)?;
            if promoted == Promoted::New {
                self.references.fetch_add(1, Ordering::SeqCst);
            }
            Ok(Snapshot {
                meta: side.meta(),
                snapshot: Box::new(SnapshotFile { path }),
            })
        })();
        let took = started.elapsed();
        self.with_state(|st| {
            st.finished += 1;
            match &r {
                Ok(_) => {
                    st.consecutive_failures = 0;
                    st.last_duration = Some(took);
                }
                Err(e) => {
                    st.failed += 1;
                    st.consecutive_failures = st.consecutive_failures.saturating_add(1);
                    st.last_error = Some(e.to_string());
                }
            }
        });
        match &r {
            Ok(s) => tracing::info!(
                index = s.meta.last_log_id.map_or(0, |l| l.index),
                took_ms = took.as_millis() as u64,
                kind = "reference",
                "snapshot built"
            ),
            Err(e) => tracing::error!(
                error = %e,
                kind = "reference",
                "snapshot build failed"
            ),
        }
        r
    }

    /// A full-copy build (the disk guard first, then the export).
    fn build_copy(&self, slot: &StoreSlot) -> Result<Snapshot<TypeConfig>, StoreError> {
        let started = std::time::Instant::now();
        self.with_state(|st| st.started += 1);
        let (id, token) = self.register_build();
        // Shown (nothing copied yet) while the build takes its view of the
        // store, before its export reports anything.
        self.progress_now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id,
                BuildProgress {
                    export: ExportProgress::default(),
                    store_bytes: std::fs::metadata(slot.path()).map_or(0, |m| m.len()),
                    started,
                    last_change: started,
                    phase: PHASE_COPY,
                },
            );
        let r = self.build_registered(slot, started, id, &token);
        self.unregister_build(id);
        r
    }

    fn build_registered(
        &self,
        slot: &StoreSlot,
        started: std::time::Instant,
        id: u64,
        token: &CancelToken,
    ) -> Result<Snapshot<TypeConfig>, StoreError> {
        if token.is_cancelled() {
            let e = StoreError::Cancelled(
                "snapshot build not started: the node is shutting down or installing a snapshot"
                    .into(),
            );
            self.with_state(|st| {
                st.finished += 1;
                st.cancelled += 1;
            });
            tracing::info!(error = %e, "snapshot build cancelled before it started");
            return Err(e);
        }
        if let Some((side, path)) = self.already_built(slot) {
            let took = started.elapsed();
            self.with_state(|st| {
                st.finished += 1;
                st.consecutive_failures = 0;
                st.last_duration = Some(took);
            });
            tracing::info!(
                index = side.index,
                "no snapshot built: the current one holds everything this store has applied"
            );
            return Ok(Snapshot {
                meta: side.meta(),
                snapshot: Box::new(SnapshotFile { path }),
            });
        }
        if let Err(e) = self.check_disk() {
            self.with_state(|st| {
                st.finished += 1;
                st.failed += 1;
                st.last_error = Some(e.to_string());
            });
            tracing::warn!(
                error = %e,
                "snapshot build refused by the disk guard; no copy of the store was started"
            );
            return Err(e);
        }
        let r = self.build_inner(slot, started, id, token);
        let took = started.elapsed();
        self.with_state(|st| {
            st.finished += 1;
            match &r {
                Ok(_) => {
                    st.consecutive_failures = 0;
                    st.last_duration = Some(took);
                }
                Err(StoreError::Cancelled(_)) => st.cancelled += 1,
                Err(e) => {
                    st.failed += 1;
                    st.consecutive_failures = st.consecutive_failures.saturating_add(1);
                    st.last_error = Some(e.to_string());
                }
            }
        });
        match &r {
            Ok(s) => tracing::info!(
                index = s.meta.last_log_id.map_or(0, |l| l.index),
                took_ms = took.as_millis() as u64,
                "snapshot built"
            ),
            Err(e @ StoreError::Cancelled(_)) => tracing::info!(
                error = %e,
                took_ms = took.as_millis() as u64,
                "snapshot build cancelled; its temp file was removed"
            ),
            Err(e) => tracing::error!(
                error = %e,
                took_ms = took.as_millis() as u64,
                "snapshot build failed; its temp file was removed"
            ),
        }
        r
    }

    /// The current copy, when it is at the log id the store is at (issue
    /// #479): a build would copy the whole store only for the promotion to
    /// drop the copy ([`Promoted::Reused`]). The usual case is a build
    /// openraft queued behind a snapshot install.
    ///
    /// Any applied entry moves the store's log id, a membership change or a
    /// blank one too, so a match means that nothing is missing. A pair whose
    /// meta or file is missing, unreadable or of the wrong size is not
    /// current, and an outdated one does not count: both are built again.
    /// No purge depends on the copy: openraft drops a built snapshot that is
    /// not newer than the one it has, so it never purged after this one.
    fn already_built(&self, slot: &StoreSlot) -> Option<(SnapshotSidecar, PathBuf)> {
        // A store that cannot be read now is the build's to report.
        let (last, _) = slot
            .with_store(super::state_machine::StoreStateMachine::read_applied)
            .ok()?;
        let last = last?;
        self.current()
            .filter(|(side, _)| side.last_log_id == Some(last) && !self.is_outdated(side))
    }

    /// The disk guard's verdict on a build now (`Ok` without a guard).
    fn check_disk(&self) -> Result<(), StoreError> {
        match self.guard() {
            Some(g) => g.check_snapshot(),
            None => Ok(()),
        }
    }

    fn guard(&self) -> Option<DiskGuard> {
        self.disk_guard
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Set (or clear) the test hook run inside every on-demand export,
    /// after the copy is written and while its export lease is held (no
    /// slot lock: a blocking hook stands for a long export, which a store
    /// swap cancels through the lease).
    pub fn set_export_hook(&self, f: Option<BuildHook>) {
        *self
            .export_hook
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = f;
    }

    /// How long a finished on-demand copy nobody holds is kept for a later
    /// caller (default [`EXPORT_KEEP`]; tests shorten it).
    pub fn set_export_keep(&self, keep: std::time::Duration) {
        lock_unpoisoned(&self.shared).keep = keep;
    }

    /// The single-flight on-demand copy (ADR 0014; `cluster snapshot --out`
    /// and `--upload` on a reference node). Blocking.
    ///
    /// * While an export runs, a second caller waits for it and shares its
    ///   copy (or its error): two callers never write two copies.
    /// * A finished copy is kept for [`EXPORT_KEEP`] after it was made, and
    ///   handed to a later caller as long as the store has applied nothing
    ///   since (its marker is the copy's): a caller that gave up (a
    ///   cancelled `--out`) and asks again gets the copy its first request
    ///   paid for instead of a new hour-long export.
    /// * The copy's file is removed once the last holder drops it and the
    ///   keep has run out (or a newer export replaced it).
    pub fn export_copy_shared(&self, slot: &StoreSlot) -> Result<SharedCopy, StoreError> {
        // The store's marker now, read before the single-flight's lock: the
        // slot's lock is never taken while that lock is held (an exporter
        // holding a lease must never wait on a caller blocked on the slot).
        let marker = slot
            .with_store(super::state_machine::StoreStateMachine::read_applied)?
            .0;
        let mut st = lock_unpoisoned(&self.shared);
        loop {
            if st.running {
                let gen = st.gen;
                st = self
                    .shared_cv
                    .wait_while(st, |s| s.running && s.gen == gen)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(e) = st.last_error.clone().filter(|_| st.gen == gen + 1) {
                    return Err(e.to_error());
                }
                if let Some(c) = st.cached.clone().filter(|_| st.gen == gen + 1) {
                    return Ok(c);
                }
                continue;
            }
            if let Some(c) = st.cached.clone().filter(|_| !st.shut_down) {
                if marker == c.side.last_log_id {
                    tracing::info!(
                        index = c.side.index,
                        "reusing the on-demand snapshot copy made for an earlier request"
                    );
                    return Ok(c);
                }
                st.cached = None;
            }
            st.running = true;
            break;
        }
        drop(st);
        // Ends the export on every path, a panic included (in the export
        // or a test hook): otherwise `running` would stay set and every
        // later caller would wait forever.
        let mut finish = ExportFinish {
            shared: &self.shared,
            cv: &self.shared_cv,
            result: None,
        };
        let r = self.export_copy(slot).map(|(side, tmp)| SharedCopy {
            side,
            file: Arc::new(tmp),
        });
        finish.result = Some(match &r {
            Ok(c) => Ok(c.clone()),
            Err(e) => Err(SharedError::of(e)),
        });
        drop(finish);
        r
    }

    /// A thread logging build `id`'s progress (as its export last reported
    /// it, issue #337) every `progress_every` until the returned guard is
    /// dropped. It keeps logging the last counts while the build is past
    /// its export inside the guard (a parked test hook).
    ///
    /// It also watches for a stall (issue #339): once the counts have not
    /// moved for the stall threshold it logs one warning, and one line when
    /// they move again. It checks at least as often as the threshold, so a
    /// warning is late by at most `min(progress_every, threshold)`.
    fn progress(&self, id: u64) -> Progress<'_> {
        self.progress_in(&self.progress_now, id, "snapshot build")
    }

    /// [`progress`](Self::progress) for the entry `id` of `map`, logged as
    /// `what` (a snapshot build, or a compact: issue #366).
    fn progress_in(&self, map: &ProgressMap, id: u64, what: &'static str) -> Progress<'_> {
        let every = *self
            .progress_every
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stall = self.stall_warn();
        let tick = if stall.is_zero() {
            every
        } else {
            every.min(stall)
        }
        .max(std::time::Duration::from_millis(1));
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let now = std::sync::Arc::clone(map);
        let warnings = std::sync::Arc::clone(&self.stall_warnings);
        let resumes = std::sync::Arc::clone(&self.stall_resumes);
        let compact = what == "compact";
        // Log messages stay constant (`tests/log_messages.rs`): one per kind.
        macro_rules! say {
            ($lvl:ident, $build:literal, $compact:literal, $($f:tt)*) => {
                if compact {
                    tracing::$lvl!($($f)* $compact)
                } else {
                    tracing::$lvl!($($f)* $build)
                }
            };
        }
        let thread = std::thread::Builder::new()
            .name("snapshot-progress".into())
            .spawn(move || {
                let mut n = 0u64;
                let mut detector = super::build_stall::StallDetector::new(stall);
                let mut last_log = std::time::Instant::now();
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(tick) {
                    let Some(p) = now
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get(&id)
                        .cloned()
                    else {
                        continue;
                    };
                    let at = std::time::Instant::now();
                    match detector.observe(p.last_change, at) {
                        Some(super::build_stall::StallEvent::Stalled { stalled_for }) => {
                            warnings.fetch_add(1, Ordering::SeqCst);
                            say!(
                                warn,
                                "snapshot build stalled: no progress (bytes, rows) for \
                                 --snapshot-stall-warn",
                                "compact stalled: no progress (bytes, rows) for \
                                 --snapshot-stall-warn",
                                build = id,
                                phase = p.phase,
                                elapsed_s = p.started.elapsed().as_secs(),
                                stalled_for_s = stalled_for.as_secs(),
                                table = %p.export.table,
                                written = p.export.bytes_written,
                                rows_written = p.export.rows_written,
                                rows_total = p.export.rows_total,
                            );
                        }
                        Some(super::build_stall::StallEvent::Resumed { stalled_for }) => {
                            resumes.fetch_add(1, Ordering::SeqCst);
                            say!(
                                info,
                                "snapshot build resumed after a stall",
                                "compact resumed after a stall",
                                build = id,
                                phase = p.phase,
                                elapsed_s = p.started.elapsed().as_secs(),
                                stalled_for_s = stalled_for.as_secs(),
                                table = %p.export.table,
                                written = p.export.bytes_written,
                                rows_written = p.export.rows_written,
                                rows_total = p.export.rows_total,
                            );
                        }
                        None => {}
                    }
                    if at.duration_since(last_log) + tick / 2 < every {
                        continue;
                    }
                    last_log = at;
                    say!(
                        info,
                        "snapshot build in progress (written: key and value bytes copied; \
                         approx_percent: rows copied of the rows to copy)",
                        "compact in progress (written: key and value bytes copied; \
                         approx_percent: rows copied of the rows to copy)",
                        build = id,
                        phase = p.phase,
                        written = p.export.bytes_written,
                        store_bytes = p.store_bytes,
                        approx_percent = p.approx_percent(),
                        tables_done = p.export.tables_done,
                        tables_total = p.export.tables_total,
                        rows_written = p.export.rows_written,
                        rows_total = p.export.rows_total,
                        table = %p.export.table,
                        elapsed_s = p.started.elapsed().as_secs(),
                    );
                    n += 1;
                }
                n
            })
            .ok();
        Progress {
            stop: Some(tx),
            thread,
            total: &self.progress_reports,
        }
    }

    fn build_inner(
        &self,
        slot: &StoreSlot,
        started: std::time::Instant,
        id: u64,
        token: &CancelToken,
    ) -> Result<Snapshot<TypeConfig>, StoreError> {
        let tmp = TempFile(self.temp_path("snap-build"));
        let store_bytes = std::fs::metadata(slot.path()).map_or(0, |m| m.len());
        tracing::info!(
            store_bytes,
            temp = %tmp.0.display(),
            "snapshot build started (a full copy of the store)"
        );
        // Logs progress and watches for a stall until the build ends: the
        // copy, then its open, hash, rename, fsync and promote (issue #373).
        let progress = self.progress(id);
        {
            let hook = self
                .build_hook
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let now = &self.progress_now;
            let mut report = |p: &ExportProgress| {
                let mut map = now
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let last_change =
                    BuildProgress::next_last_change(map.get(&id), p, std::time::Instant::now());
                map.insert(
                    id,
                    BuildProgress {
                        export: p.clone(),
                        store_bytes,
                        started,
                        last_change,
                        phase: PHASE_COPY,
                    },
                );
            };
            // The slot's lock is held only to take the view (issue #336);
            // a swap or close cancels this export through `token`.
            let lease = slot.begin_export(token)?;
            lease
                .source()
                .export(&tmp.0, token, graph_store::EXPORT_REPORT_BYTES, &mut report)?;
            if let Some(h) = &hook {
                h(&tmp.0)?;
            }
            drop(lease);
        }
        // Cancelled after the copy committed (or while a test hook stood
        // for a long export): the install, the store swap or the shutdown
        // supersedes it.
        if token.is_cancelled() {
            return Err(StoreError::Cancelled(
                "snapshot build cancelled after its copy; the copy was removed".into(),
            ));
        }
        self.enter_phase(id, PHASE_OPEN);
        let (last, membership) = {
            let copy = V2Store::open(&tmp.0)?;
            super::state_machine::StoreStateMachine::read_applied(&copy)?
        };
        // Reusing a pair already at this index is decided inside the
        // promote, under its lock (#217).
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let snapshot_id = format!("{}-{nanos}", stem(last.as_ref()));
        let (side, path, promoted) =
            self.promote_built_phased(&tmp.0, last, membership, snapshot_id, &|phase| {
                self.enter_phase(id, phase)
            })?;
        drop(progress);
        drop(tmp);
        if promoted == Promoted::New {
            self.built.fetch_add(1, Ordering::SeqCst);
            let hook = self
                .on_built
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(f) = hook {
                f(&side, &path);
            }
        }
        Ok(Snapshot {
            meta: side.meta(),
            snapshot: Box::new(SnapshotFile { path }),
        })
    }

    /// A full copy of the store made now, outside the snapshot pairs (ADR
    /// 0014): what `cluster snapshot --out` streams and `--upload` uploads
    /// on a reference node, which has no copy on disk. Blocking.
    ///
    /// The disk guard is checked first (a refusal is a `disk full` error,
    /// `RESOURCE_EXHAUSTED`), then the store is exported to its own
    /// `snap-export-<nanos>-<n>.redb.tmp` (never pruned while it is being
    /// used, swept by [`open`](Self::open) after a crash), and its sidecar
    /// describes that file: the copy's own marker, sha256 and size. The
    /// returned [`TempFile`] removes the copy when dropped.
    ///
    /// Not a build: it is not counted in [`build_state`](Self::build_state)
    /// (a failed export must not make the snapshot policy back off or
    /// `cluster status` report snapshots blocked), nor in `built`, and
    /// `on_built` is not told.
    ///
    /// Cancellable like a build (issue #337): it registers its own
    /// [`CancelToken`], so the node's shutdown ([`shut_down`](Self::shut_down))
    /// stops it within a few rows and its temp file is removed (a
    /// `StoreError::Cancelled` saying so); one asked for after shutdown
    /// never starts. A snapshot install ([`begin_install`](Self::begin_install))
    /// cancels it too, like a build, though no install reaches a reference
    /// node (a single-node `--db` server) in production. Its progress is
    /// logged like a build's, and shown by [`build_progress`](Self::build_progress)
    /// (`cluster status`) while it runs.
    pub fn export_copy(&self, slot: &StoreSlot) -> Result<(SnapshotSidecar, TempFile), StoreError> {
        let (id, token) = self.register_build();
        // Unregistered on every path, a panic included.
        let _registered = Registered(self, id);
        let started = std::time::Instant::now();
        let store_bytes = std::fs::metadata(slot.path()).map_or(0, |m| m.len());
        // Shown (nothing copied yet) until the export reports, as a build.
        self.progress_now
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id,
                BuildProgress {
                    export: ExportProgress::default(),
                    store_bytes,
                    started,
                    last_change: started,
                    phase: PHASE_COPY,
                },
            );
        if token.is_cancelled() {
            return Err(StoreError::Cancelled(
                "on-demand snapshot copy not started: the server is shutting down (or installing \
                 a snapshot)"
                    .into(),
            ));
        }
        self.check_disk()?;
        let tmp = TempFile(self.temp_path("snap-export"));
        // Counted in every disk check while it is written (a copy build or
        // a write meanwhile must not count the same room).
        let _reserved = self.guard().map(|g| g.reserve(&tmp.0, store_bytes));
        tracing::info!(
            store_bytes,
            temp = %tmp.0.display(),
            "on-demand snapshot copy started (a full copy of the store)"
        );
        {
            let _progress = self.progress(id);
            let hook = self
                .export_hook
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let now = &self.progress_now;
            let mut report = |p: &ExportProgress| {
                let mut map = now
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let last_change =
                    BuildProgress::next_last_change(map.get(&id), p, std::time::Instant::now());
                map.insert(
                    id,
                    BuildProgress {
                        export: p.clone(),
                        store_bytes,
                        started,
                        last_change,
                        phase: PHASE_COPY,
                    },
                );
            };
            // Like a build (issue #336): the slot's lock is held only to
            // take the view; the copy reads through the lease, so reads,
            // writes and a compact never queue behind an operator's
            // `--out`. A store swap or close cancels it through the lease
            // table (and `token`). No slot lock is taken while the lease
            // is held.
            let exported = (|| {
                let lease = slot.begin_export(&token)?;
                lease.source().export(
                    &tmp.0,
                    &token,
                    graph_store::EXPORT_REPORT_BYTES,
                    &mut report,
                )?;
                if let Some(h) = &hook {
                    h(&tmp.0)?;
                }
                drop(lease);
                Ok::<(), StoreError>(())
            })();
            match exported {
                Err(StoreError::Cancelled(_)) => return Err(export_cancelled()),
                r => r?,
            }
        }
        if token.is_cancelled() {
            return Err(export_cancelled());
        }
        let (last, membership) = {
            let copy = V2Store::open(&tmp.0)?;
            super::state_machine::StoreStateMachine::read_applied(&copy)?
        };
        // After the open above, which may write (an upgrade): the digest is
        // of the bytes that will be read.
        let (sha256, size) = sha256_file(&tmp.0)?;
        let store_format_version =
            graph_store::detect_format(&tmp.0)?.unwrap_or(graph_store::SCHEMA_VERSION);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let side = SnapshotSidecar {
            term: last.map_or(0, |l| l.leader_id.term),
            index: last.map_or(0, |l| l.index),
            last_log_id: last,
            membership,
            snapshot_id: format!("{}-export-{nanos}", stem(last.as_ref())),
            sha256,
            size,
            extractors_hash: self.extractors_hash.clone(),
            store_format_version,
            kind: SnapshotMode::Copy,
            format: SIDECAR_FORMAT_COPY,
        };
        self.exports.fetch_add(1, Ordering::SeqCst);
        tracing::info!(
            index = side.index,
            size,
            took_ms = started.elapsed().as_millis() as u64,
            "on-demand snapshot copy exported"
        );
        Ok((side, tmp))
    }

    /// A snapshot file's own `RAFT_SM` marker must be the snapshot's last
    /// log id: the store's applied state after the install is read from
    /// that marker, so a file that says otherwise would leave the store and
    /// openraft disagreeing about what was applied.
    fn check_marker(path: &Path, meta: &SnapshotMeta) -> Result<(), StoreError> {
        let (last, _) = {
            let copy = V2Store::open(path)?;
            super::state_machine::StoreStateMachine::read_applied(&copy)?
        };
        if last != meta.last_log_id {
            return Err(StoreError::Rejected(format!(
                "snapshot file `{}` is at {last:?} but its metadata says {:?}",
                path.display(),
                meta.last_log_id
            )));
        }
        Ok(())
    }

    /// The node's install path: [`install_with`](Self::install_with), with
    /// running builds and compacts cancelled and new ones held off
    /// ([`begin_install`](Self::begin_install)) only once the file passes
    /// validation (format and marker), so a snapshot that is refused never
    /// cancels a user's compact (issue #366). A running build's export
    /// keeps the store's file open and the swap would cancel it and wait
    /// (#336); a compact holds the write lock the swap needs.
    pub fn install_cancelling(
        &self,
        store_path: &Path,
        meta: &SnapshotMeta,
        data: &SnapshotFile,
        swap: impl FnOnce(&Path) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let valid = matches!(graph_store::detect_format(&data.path), Ok(Some(_)))
            && Self::check_marker(&data.path, meta).is_ok();
        // Refused: `install_with` validates again, fails and cleans up.
        let _installing = valid.then(|| self.begin_install());
        self.install_with(store_path, meta, data, swap)
    }

    /// Install a received snapshot file (blocking): validate it, swap the
    /// store to a copy of it (`swap`, the slot's install under its write
    /// lock), and only then make it the current snapshot. A failed install
    /// leaves the current snapshot untouched and removes the received file.
    pub fn install_with(
        &self,
        store_path: &Path,
        meta: &SnapshotMeta,
        data: &SnapshotFile,
        swap: impl FnOnce(&Path) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let received = data.path.starts_with(&self.dir)
            && data
                .path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("incoming-"));
        let cleanup = || {
            if received {
                let _ = std::fs::remove_file(&data.path);
            }
        };
        let valid = match graph_store::detect_format(&data.path) {
            Ok(Some(_)) => Self::check_marker(&data.path, meta),
            Ok(None) => Err(StoreError::Rejected(format!(
                "`{}` is not a store file",
                data.path.display()
            ))),
            Err(e) => Err(e),
        };
        if let Err(e) = valid {
            cleanup();
            return Err(e);
        }
        // The swap consumes its source: install a copy (beside the store,
        // so the swap is a same-volume rename). Two copies are inherent,
        // not an oversight: the store and the retained snapshot file are
        // two files that diverge as soon as the store applies the next
        // entry, so the one received file cannot become both by renames
        // (a hard link would share the bytes and let the store's writes
        // corrupt the snapshot). An install therefore needs room for the
        // received file plus the staged copy (the Raft service checks
        // that against the disk guard before receiving).
        self.at_install_step(InstallStep::HandedOver);
        let staged = staged_path(store_path);
        let _ = std::fs::remove_file(&staged);
        let r = std::fs::copy(&data.path, &staged)
            .map_err(|e| StoreError::Storage(format!("staging the snapshot: {e}")))
            .and_then(|_| {
                self.at_install_step(InstallStep::Staged);
                swap(&staged)
            });
        let _ = std::fs::remove_file(&staged);
        if let Err(e) = r {
            cleanup();
            return Err(e);
        }
        self.at_install_step(InstallStep::Swapped);
        let promoted = if received {
            self.promote(
                &data.path,
                meta.last_log_id,
                meta.last_membership.clone(),
                meta.snapshot_id.clone(),
            )
        } else {
            // Not ours to move (a test's file): copy it in.
            let tmp = TempFile(self.temp_path("snap-copy"));
            std::fs::copy(&data.path, &tmp.0)
                .map_err(|e| StoreError::Storage(format!("snapshot copy: {e}")))
                .and_then(|_| {
                    self.promote(
                        &tmp.0,
                        meta.last_log_id,
                        meta.last_membership.clone(),
                        meta.snapshot_id.clone(),
                    )
                })
        };
        cleanup();
        let (side, _, promoted) = promoted?;
        if promoted == Promoted::Stale {
            // Unreachable under openraft: it drops a full snapshot at or
            // below `committed`, and a build covers at most `applied`, so no
            // pair can be newer than an install. Only a direct caller (the
            // race test) gets here; no `debug_assert!` for that reason.
            tracing::warn!(
                store_at = ?meta.last_log_id,
                pair_at = ?side.last_log_id,
                "installed a snapshot older than the current pair; pair kept"
            );
            return Ok(());
        }
        self.installed.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Issue #373 (review): the hash ticks once per `every` bytes even when
/// the reader returns short reads, and its digest is unchanged.
#[cfg(test)]
mod hash_progress_tests {
    use super::*;

    /// Returns at most `max` bytes per read, an odd size so no running
    /// total lands on a multiple of `every`.
    struct Short<'a>(&'a [u8], usize);
    impl Read for Short<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let k = self.0.len().min(self.1).min(buf.len());
            buf[..k].copy_from_slice(&self.0[..k]);
            self.0 = &self.0[k..];
            Ok(k)
        }
    }

    #[test]
    fn short_reads_still_tick_once_per_interval() {
        let data: Vec<u8> = (0..1_000_003u32).map(|i| i as u8).collect();
        let every = 64 * 1024;
        let mut ticks = 0u64;
        let (sha, n) = sha256_reader(Short(&data, 4097), every, &mut || ticks += 1).unwrap();
        assert_eq!(n, data.len() as u64);
        assert_eq!(ticks, n / every, "one tick per {every} bytes");
        let (whole, _) = sha256_reader(&data[..], every, &mut || {}).unwrap();
        assert_eq!(sha, whole);
        let mut none = 0;
        sha256_reader(Short(&data[..1000], 7), every, &mut || none += 1).unwrap();
        assert_eq!(none, 0, "under one interval: no tick");
    }
}
