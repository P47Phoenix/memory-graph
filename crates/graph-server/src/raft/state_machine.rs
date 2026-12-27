//! [`StoreStateMachine`]: the store as openraft's state machine (ADR 0004
//! D5/D7).
//!
//! Apply: every entry becomes exactly one store transaction through the
//! marked writes (`index_prepared_marked` and friends, chunking forced to
//! one transaction), which also records the entry's log id in `RAFT_SM`.
//! An entry at or below the stored marker is skipped but still answered
//! (openraft wants one response per entry), so a restart replay is
//! exactly-once. `applied_state` reads the marker back.
//!
//! Errors: a deterministic refusal by the store (a NUL in a language, an
//! invalid span: `Rejected` and its kin) is the entry's outcome
//! (`LogResponse::Failed`), the same on every replica; the refused write
//! rolls back and the marker alone then moves to the entry in its own
//! transaction, so the store's marker always equals openraft's
//! `last_applied`. A disk-full error is retried in place until space is
//! freed ([`DiskStall`], story 67): the node keeps running and serving
//! reads, and writes waiting on it answer `RESOURCE_EXHAUSTED`. Any other
//! I/O-class error (`Storage`, `Corrupt`, `Locked`) is returned to openraft
//! as a `StorageError`: it stops the node rather than let one replica
//! silently diverge; a restart replays from the marker.
//!
//! An extractor that panics on a file of an `IndexChunk` (issue #443) fails
//! that file only, exactly as an embedded `index` does: the store catches
//! the panic around the extractor call and the file's slot of the entry's
//! response is the same refusal (`graph_store::extractor_panic_refusal`);
//! the other files are stored and the marker moves. The outcome depends
//! only on the entry's bytes and the extractor set (an extractor's panic is
//! as deterministic as its output), so every replica and every replay
//! agrees, and a log that an older binary could not apply replays cleanly.
//! Any other panic in the apply still stops the node.
//!
//! Snapshots live in a [`SnapshotDir`] (`snapshots/snap-<term>-<index>.redb`
//! plus a `.meta`; see that module for the crash-safety argument):
//! `build_snapshot` = `export_snapshot` (one read transaction, so the copy
//! is consistent and carries its own marker, from which the metadata is
//! read); `install_snapshot` = `StoreSlot::install_snapshot` (close, rename,
//! reopen under the slot's write lock) and, only once that succeeded, the
//! received file becomes the current snapshot. A build holds the slot's
//! read lock only while it takes its export's read transaction
//! (`StoreSlot::begin_export`, issue #336); the copy itself, up to an hour
//! on a large store, runs with no slot lock held, so reads, writes, a
//! compact and an install all proceed. The copy is still one point in time
//! (that read transaction) and carries its own marker. Because the export
//! keeps the store's file open, every swap or close of the store (an
//! install, a compact, a reopen after an I/O error, the shutdown's close)
//! cancels the running build first and waits for it to let go: the build
//! stops within a few rows of its copy, removes its temp file and counts as
//! cancelled. An install also cancels it up front (issue #337), and no build
//! starts until the install ends; the node's shutdown does the same.
//!
//! A mid-batch I/O error: `apply` gets entries in batches, and an I/O-class
//! error on one entry fails the whole call, so the responses already
//! produced for earlier entries of that batch (which did commit, with their
//! markers) are dropped. openraft stops the node; the clients of those
//! entries see an error (UNAVAILABLE/INTERNAL) for a write that landed.
//! That is safe to retry: `IndexChunk` is idempotent through file
//! fingerprints (an unchanged file is a no-op), `Prune`, `Vacuum` and
//! `Delete` by construction (a second delete finds nothing and is a no-op), and `IngestExtraction` when the extraction is identical,
//! which a retry of the same request is (ADR 0004 D2/D7).
use super::disk_stall::{DiskStall, StallSource};
use super::log_store::StoreProgress;
use super::snapshot_dir::{InstallStep, SnapshotDir};
use super::types::{
    log_id_of, marker_of, Entry, ErrDetail, LogId, LogResponse, SnapshotFile, SnapshotMeta,
    StorageError, StorageIOError, StoredMembership, TypeConfig,
};
use crate::slot::StoreSlot;
use graph_proto::pb;
use graph_store::{IndexOptions, RaftMarker, StoreError, V2Store};
use openraft::storage::{RaftSnapshotBuilder, RaftStateMachine};
use openraft::{AnyError, EntryPayload, RaftTypeConfig, Snapshot};
use std::collections::HashSet;
use std::sync::Arc;

/// Test-only failpoints of the state machine ([`crate::TestingHooks`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SmFailpoints {
    /// Fail `apply` (an I/O-class error: openraft stops the node) just
    /// before the entry at this index is applied: it is in the log and
    /// committed, and nothing of it is in the store.
    pub fail_before_apply: Option<u64>,
}

pub struct StoreStateMachine {
    slot: Arc<StoreSlot>,
    snapshots: Arc<SnapshotDir>,
    failpoints: SmFailpoints,
    obs: Arc<crate::observe::Observability>,
    testing_apply_gate: Option<TestingApplyGate>,
    stall: DiskStall,
    /// Told how far the store is, so the log never purges past it (issue
    /// #480); `None` for a state machine on its own (unit tests).
    progress: Option<Arc<StoreProgress>>,
}

/// Testing only, not a supported API (#[doc(hidden)]): called (on the
/// blocking pool) with each entry's log index just before `apply` applies
/// it; a test blocks in it to hold the applied index below the committed
/// one while the node keeps receiving and committing entries (heartbeats
/// included): a slow apply, deterministically.
#[doc(hidden)]
pub type TestingApplyGate = Arc<dyn Fn(u64) + Send + Sync>;

pub use super::snapshot_dir::replace_file;

fn sm_err(e: impl std::error::Error + 'static) -> StorageError {
    StorageIOError::write_state_machine(AnyError::new(&e)).into()
}

fn sm_read_err(e: impl std::error::Error + 'static) -> StorageError {
    StorageIOError::read_state_machine(AnyError::new(&e)).into()
}

/// Whether a store error is a deterministic refusal (the entry's outcome)
/// rather than an I/O failure (fatal for this node).
fn is_refusal(e: &StoreError) -> bool {
    matches!(
        e,
        StoreError::Rejected(_)
            | StoreError::NotUtf8(_)
            | StoreError::Binary(_)
            | StoreError::TooLarge(_)
            | StoreError::InvalidSpan(_)
            | StoreError::Schema(_)
            | StoreError::Protocol(_)
    )
}

impl StoreStateMachine {
    pub fn new(slot: Arc<StoreSlot>, snapshots: Arc<SnapshotDir>) -> Self {
        Self {
            slot,
            snapshots,
            failpoints: SmFailpoints::default(),
            obs: Arc::default(),
            testing_apply_gate: None,
            stall: DiskStall::new(),
            progress: None,
        }
    }

    /// Report every durable change of the store to the log
    /// ([`RedbLogStore::track_store`](super::log_store::RedbLogStore::track_store)).
    pub fn with_progress(mut self, progress: StoreProgress) -> Self {
        self.progress = Some(Arc::new(progress));
        self
    }

    /// Testing only: see [`TestingApplyGate`].
    #[doc(hidden)]
    pub fn with_testing_apply_gate(mut self, gate: Option<TestingApplyGate>) -> Self {
        self.testing_apply_gate = gate;
        self
    }

    /// Record apply timings (and spans) into `obs`.
    pub fn with_obs(mut self, obs: Arc<crate::observe::Observability>) -> Self {
        self.obs = obs;
        self
    }

    /// The node's disk-full stall state: an entry whose apply fails with a
    /// disk-full error is retried in place (story 67).
    pub fn with_disk_stall(mut self, stall: DiskStall) -> Self {
        self.stall = stall;
        self
    }

    pub fn with_failpoints(mut self, failpoints: SmFailpoints) -> Self {
        self.failpoints = failpoints;
        self
    }

    /// The state the marker records: `(last applied, membership)`.
    pub fn read_applied(store: &V2Store) -> Result<(Option<LogId>, StoredMembership), StoreError> {
        let last = store.raft_marker()?.map(log_id_of);
        let membership = match store.raft_membership()? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| StoreError::Corrupt(format!("raft membership in the store: {e}")))?,
            None => StoredMembership::default(),
        };
        Ok((last, membership))
    }

    /// [`apply_all_with`](Self::apply_all_with) without a stall state of
    /// the node's (unit tests).
    #[cfg(test)]
    fn apply_all(
        slot: &StoreSlot,
        entries: Vec<Entry>,
        failpoints: SmFailpoints,
        obs: &crate::observe::Observability,
        gate: Option<&TestingApplyGate>,
    ) -> Result<Vec<LogResponse>, StorageError> {
        Self::apply_all_with(slot, entries, failpoints, obs, gate, &DiskStall::new())
    }

    /// Apply `entries` in order; the blocking body of `apply`. An entry
    /// whose apply fails with a disk-full error is retried in place until
    /// space is freed (its transaction rolled back, so the marker has not
    /// moved), and the responses of the entries before it are kept.
    fn apply_all_with(
        slot: &StoreSlot,
        entries: Vec<Entry>,
        failpoints: SmFailpoints,
        obs: &crate::observe::Observability,
        gate: Option<&TestingApplyGate>,
        stall: &DiskStall,
    ) -> Result<Vec<LogResponse>, StorageError> {
        let mut out = Vec::with_capacity(entries.len());
        // ADR 0015 D3: the hash this node records for a completed run.
        let hash = crate::extractors::extractors_hash(slot.extractors());
        for e in entries {
            if let Some(g) = gate {
                g(e.log_id.index);
            }
            if failpoints.fail_before_apply == Some(e.log_id.index) {
                tracing::warn!(index = e.log_id.index, "testing: failpoint before apply");
                let err = StoreError::Storage(format!(
                    "testing: failpoint before applying entry {}",
                    e.log_id.index
                ));
                return Err(StorageIOError::apply(e.log_id, AnyError::new(&err)).into());
            }
            // One `apply` span per entry: index, command kind and file
            // count (recorded where the payload is decoded), duration.
            let span = tracing::debug_span!(
                "apply",
                index = e.log_id.index,
                kind = tracing::field::Empty,
                files = tracing::field::Empty,
                duration_ms = tracing::field::Empty,
            );
            if let EntryPayload::Normal(req) = &e.payload {
                obs.apply_links.link(&span, &req.command, e.log_id.index);
            }
            let _enter = span.enter();
            let started = std::time::Instant::now();
            // A client's write grows the store; blank and membership
            // entries only move the marker (and must not block an
            // election's entry on a node short of space).
            let normal = matches!(e.payload, EntryPayload::Normal(_));
            // Set when a reopen after an I/O error failed: the store is
            // closed, and the next try reopens it first.
            let reopen = std::cell::Cell::new(false);
            let r = stall.retry(
                StallSource::Apply,
                || {
                    if reopen.get() {
                        slot.reopen_after_io_error()?;
                        reopen.set(false);
                    }
                    if normal {
                        // Below --min-free-disk: stall before redb meets
                        // ENOSPC (which would poison the database).
                        stall.precheck("apply")?;
                    }
                    slot.with_store(|s| {
                        if let Some(io) = stall.injected(StallSource::Apply) {
                            // Testing: the entry's transaction met a full disk.
                            return Err(StoreError::Storage(io.to_string()));
                        }
                        Self::apply_one(s, &e, &hash)
                    })
                },
                || {
                    if let Err(err) = slot.reopen_after_io_error() {
                        tracing::warn!(error = %err, "store: reopen failed; retrying");
                        reopen.set(true);
                    }
                },
            );
            let secs = started.elapsed().as_secs_f64();
            span.record("duration_ms", secs * 1000.0);
            obs.observe_apply(secs);
            match &r {
                Ok(_) => tracing::debug!("applied"),
                Err(err) => tracing::error!(error = %err, "apply failed"),
            }
            let r = r.map_err(|err| {
                StorageError::from(StorageIOError::apply(e.log_id, AnyError::new(&err)))
            })?;
            out.push(r);
        }
        Ok(out)
    }

    /// One entry: `Ok(response)` including a `Failed` refusal; `Err` only
    /// for an I/O-class error.
    fn apply_one(store: &V2Store, e: &Entry, hash: &str) -> Result<LogResponse, StoreError> {
        let marker = marker_of(&e.log_id);
        if store
            .raft_marker()?
            .is_some_and(|cur| cur.index >= marker.index)
        {
            tracing::debug!(index = marker.index, "entry already applied; skipped");
            return Ok(LogResponse::Skipped);
        }
        let span = tracing::Span::current();
        match &e.payload {
            EntryPayload::Blank => span.record("kind", "blank"),
            EntryPayload::Membership(_) => span.record("kind", "membership"),
            EntryPayload::Normal(_) => &span,
        };
        let r = match &e.payload {
            EntryPayload::Blank => store.mark_only(marker, None).map(|()| LogResponse::Marked),
            EntryPayload::Membership(m) => {
                let stored = StoredMembership::new(Some(e.log_id), m.clone());
                let bytes = serde_json::to_vec(&stored)
                    .map_err(|e| StoreError::Protocol(format!("membership: {e}")))?;
                store
                    .mark_only(marker, Some(&bytes))
                    .map(|()| LogResponse::Marked)
            }
            EntryPayload::Normal(req) => {
                let t = std::time::Instant::now();
                req.decode()
                    .and_then(|cmd| Self::apply_command(store, cmd, marker, hash, t.elapsed()))
            }
        };
        match r {
            Ok(resp) => Ok(resp),
            // A concurrent replay stamped it first: same as skipped.
            Err(StoreError::AlreadyApplied { .. }) => Ok(LogResponse::Skipped),
            Err(e) if is_refusal(&e) => {
                tracing::warn!(index = marker.index, error = %e, "entry refused by the store");
                // The refused write rolled back; the entry is still applied
                // (its outcome is the refusal), so move the marker to it in
                // a transaction of its own. Otherwise openraft's
                // `last_applied` would run ahead of the store's marker: a
                // snapshot's `last_log_id` would be too low and a restart
                // after a purge would find `applied_state < last_purged`.
                Self::mark_refused(store, marker)?;
                Ok(LogResponse::Failed(ErrDetail::of(&e)))
            }
            Err(e) => Err(e),
        }
    }

    /// Stamp `marker` alone after a refused entry. Already-applied (a
    /// concurrent replay stamped it) is fine; an I/O error is fatal.
    fn mark_refused(store: &V2Store, marker: RaftMarker) -> Result<(), StoreError> {
        match store.mark_only(marker, None) {
            Ok(()) => Ok(()),
            Err(StoreError::AlreadyApplied { .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn apply_command(
        store: &V2Store,
        cmd: pb::LogCommand,
        marker: RaftMarker,
        extractors_hash: &str,
        decode: std::time::Duration,
    ) -> Result<LogResponse, StoreError> {
        use pb::log_command::Cmd;
        let Some(cmd) = cmd.cmd else {
            return Err(StoreError::Protocol("empty LogCommand".into()));
        };
        let span = tracing::Span::current();
        let (kind, files) = match &cmd {
            Cmd::IndexChunk(c) => ("index_chunk", c.files.len()),
            Cmd::IngestExtraction(_) => ("ingest_extraction", 1),
            Cmd::Prune(_) => ("prune", 0),
            Cmd::Vacuum(_) => ("vacuum", 0),
            Cmd::Noop(_) => ("noop", 0),
            Cmd::Delete(_) => ("delete", 0),
        };
        span.record("kind", kind);
        span.record("files", files);
        match cmd {
            Cmd::IndexChunk(c) => {
                // ADR 0015 D3: the run's last entry records its revision
                // with this node's own extractors hash (each node parses).
                let opts = IndexOptions {
                    reindex: c.reindex,
                    indexed: c.last.then(|| graph_store::IndexedRun {
                        revision: c.revision.clone(),
                        extractors_hash: extractors_hash.to_string(),
                    }),
                    ..Default::default()
                };
                let t_prepare = std::time::Instant::now();
                let prepared = prepare_chunk(store, &c, prepare_threads())?;
                let prepare = t_prepare.elapsed();
                let t_commit = std::time::Instant::now();
                let results =
                    store.index_prepared_marked(&c.org, &c.repo, prepared, opts, marker, None)?;
                if super::profile::enabled() {
                    super::profile::record_apply(decode, prepare, t_commit.elapsed());
                }
                // Issue #443: a contained extractor panic, on every replica
                // that applies the entry (a structured line, beside the
                // default panic hook's).
                for (r, f) in results.iter().zip(&c.files) {
                    let Err(e) = r else { continue };
                    let path = graph_core::normalize_path(&f.path);
                    if let Some(reason) = graph_store::extractor_panic_reason(e, &path) {
                        tracing::warn!(
                            index = marker.index,
                            org = %c.org,
                            repo = %c.repo,
                            path = %path,
                            reason,
                            "extractor panicked; the file failed and the entry applied"
                        );
                    }
                }
                Ok(LogResponse::Index(
                    results
                        .into_iter()
                        .map(|r| r.map_err(|e| ErrDetail::of(&e)))
                        .collect(),
                ))
            }
            Cmd::IngestExtraction(c) => {
                let ex: graph_core::Extraction = c
                    .extraction
                    .ok_or_else(|| {
                        StoreError::Protocol("IngestExtraction.extraction is missing".into())
                    })?
                    .try_into()
                    .map_err(|e: graph_proto::ConvertError| StoreError::Protocol(e.to_string()))?;
                let stats = store.ingest_file_marked(
                    &c.org,
                    &c.repo,
                    &c.path,
                    &c.language,
                    &ex,
                    c.origin.as_deref(),
                    marker,
                    None,
                )?;
                Ok(LogResponse::Ingest(stats))
            }
            Cmd::Prune(c) => {
                let keep: HashSet<String> = c.keep.into_iter().collect();
                let removed = store.prune_files_marked(&c.org, &c.repo, &keep, marker, None)?;
                Ok(LogResponse::Prune(removed))
            }
            Cmd::Vacuum(_) => {
                let stats = store.vacuum_marked(marker, None)?;
                Ok(LogResponse::Vacuum(stats.into()))
            }
            Cmd::Noop(_) => store.mark_only(marker, None).map(|()| LogResponse::Marked),
            Cmd::Delete(c) => {
                // ADR 0013 D6: an org-wide delete acts on exactly the repos
                // the leader listed at admission (an entry without a list
                // predates it: the whole org, as before).
                let stats = match (c.repo.as_deref(), c.repos) {
                    (None, Some(list)) => {
                        store.delete_repos_marked(&c.org, &list.names, marker, None)?
                    }
                    (repo, _) => store.delete_scope_marked(&c.org, repo, marker, None)?,
                };
                Ok(LogResponse::Delete(stats))
            }
        }
    }
}

impl RaftStateMachine<TypeConfig> for StoreStateMachine {
    type SnapshotBuilder = SnapshotBuilder;

    async fn applied_state(&mut self) -> Result<(Option<LogId>, StoredMembership), StorageError> {
        self.slot
            .with_store(Self::read_applied)
            .map_err(sm_read_err)
    }

    async fn apply<I>(&mut self, entries: I) -> Result<Vec<LogResponse>, StorageError>
    where
        I: IntoIterator<Item = <TypeConfig as RaftTypeConfig>::Entry> + Send,
        I::IntoIter: Send,
    {
        let entries: Vec<Entry> = entries.into_iter().collect();
        let slot = Arc::clone(&self.slot);
        let fp = self.failpoints;
        let obs = Arc::clone(&self.obs);
        let gate = self.testing_apply_gate.clone();
        let stall = self.stall.clone();
        let progress = self.progress.clone();
        // Parsing and committing block; keep them off the runtime workers.
        // On a thread with the extractor stack (issue #443): a chunk of one
        // file, a one-CPU node and a commit-time re-extraction all parse on
        // this thread, and must have the stack the parallel prepare threads
        // have (`EXTRACT_STACK_BYTES`), or a deep file would abort one node
        // and not another.
        on_extract_stack(move || {
            let last = entries.last().map(|e| e.log_id.index);
            let out = Self::apply_all_with(&slot, entries, fp, &obs, gate.as_ref(), &stall)?;
            if let (Some(p), Some(last)) = (&progress, last) {
                p.reached(last);
            }
            Ok(out)
        })
        .await
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        SnapshotBuilder {
            slot: Arc::clone(&self.slot),
            snapshots: Arc::clone(&self.snapshots),
            progress: self.progress.clone(),
        }
    }

    async fn begin_receiving_snapshot(&mut self) -> Result<Box<SnapshotFile>, StorageError> {
        Ok(Box::new(SnapshotFile {
            path: self.snapshots.incoming_path(),
        }))
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMeta,
        snapshot: Box<SnapshotFile>,
    ) -> Result<(), StorageError> {
        let slot = Arc::clone(&self.slot);
        let snaps = Arc::clone(&self.snapshots);
        let meta = meta.clone();
        let progress = self.progress.clone();
        let r = tokio::task::spawn_blocking(move || {
            // Cancels running builds and compacts once the snapshot passed
            // validation (issues #336, #337, #366).
            snaps
                .install_cancelling(slot.path(), &meta, &snapshot, |staged| {
                    slot.install_snapshot(staged)
                })
                .map_err(sm_err)?;
            snaps.at_install_step(InstallStep::Promoted);
            // Releases the purge openraft asked for when it queued this
            // install: only now does nothing need those entries any more.
            if let (Some(p), Some(last)) = (&progress, &meta.last_log_id) {
                p.reached(last.index);
            }
            snaps.at_install_step(InstallStep::Released);
            Ok(())
        })
        .await
        .map_err(|e| sm_err(std::io::Error::other(format!("install task: {e}"))))
        .and_then(|r| r);
        if let (Err(_), Some(p)) = (&r, &self.progress) {
            // openraft stops the node on this error; an append that waits
            // for the install must not keep it from doing so.
            p.failed();
        }
        r
    }

    async fn get_current_snapshot(&mut self) -> Result<Option<Snapshot<TypeConfig>>, StorageError> {
        let snaps = Arc::clone(&self.snapshots);
        tokio::task::spawn_blocking(move || snaps.current_snapshot())
            .await
            .map_err(|e| sm_read_err(std::io::Error::other(format!("snapshot task: {e}"))))
    }
}

pub struct SnapshotBuilder {
    slot: Arc<StoreSlot>,
    snapshots: Arc<SnapshotDir>,
    progress: Option<Arc<StoreProgress>>,
}

impl RaftSnapshotBuilder<TypeConfig> for SnapshotBuilder {
    /// Never an `Err` (issues #330, #331): openraft 0.9 ends its Raft core
    /// on a failed build (`RaftCore` propagates the state machine's command
    /// result), so one disk-full export stopped the whole node. A failed
    /// build is counted and logged by [`SnapshotDir::build`] (which also
    /// removes its temp file), and answers the current snapshot instead, or
    /// an empty one when there is none. The empty one is never newer than
    /// what openraft has, so it is dropped. The current pair is normally
    /// what openraft already has; it can be newer when an install promoted
    /// a pair while this build ran (the install race), and then openraft
    /// adopts that complete, committed pair, which is a valid snapshot (the
    /// store already holds it). Either way nothing is purged that a snapshot
    /// does not cover, and openraft's "building" flag is cleared so the
    /// snapshot policy can retry (with back-off, `node::snapshot_policy`).
    ///
    /// A build the disk guard refuses (issue #348) is such a failed build:
    /// [`SnapshotDir::build`] checks it before writing anything. This
    /// matters most at start-up, where openraft calls this builder from
    /// `Raft::new` when there is no snapshot on disk and the log was purged:
    /// an `Err` there would fail the node's start, and an unchecked build
    /// would copy the whole store onto a nearly full volume.
    async fn build_snapshot(&mut self) -> Result<Snapshot<TypeConfig>, StorageError> {
        let slot = Arc::clone(&self.slot);
        let snaps = Arc::clone(&self.snapshots);
        let progress = self.progress.clone();
        let r = tokio::task::spawn_blocking(move || match snaps.build(&slot) {
            Ok(s) => {
                // The build may have taken its view inside a batch that is
                // still being applied. What it saw is durable, so openraft's
                // purge up to it need not wait for the end of the batch.
                if let (Some(p), Some(last)) = (&progress, &s.meta.last_log_id) {
                    p.reached(last.index);
                }
                s
            }
            Err(_) => not_built(&snaps),
        })
        .await;
        Ok(match r {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, "snapshot build task failed");
                let snaps = Arc::clone(&self.snapshots);
                tokio::task::spawn_blocking(move || not_built(&snaps))
                    .await
                    .unwrap_or_else(|_| empty_snapshot(&self.snapshots))
            }
        })
    }
}

/// Run `f` on a new thread with `graph_core::EXTRACT_STACK_BYTES` of stack
/// (inside the caller's tokio runtime context) and await its result. A
/// panic in `f` is an error, as a `spawn_blocking` task's would be. A
/// thread the OS refuses is an error too, which stops the node (a restart
/// retries): falling back to a thread with a smaller stack could make this
/// node's outcome differ from its peers'.
async fn on_extract_stack<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, StorageError> + Send + 'static,
) -> Result<T, StorageError> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let rt = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("apply".into())
        .stack_size(graph_core::EXTRACT_STACK_BYTES)
        .spawn(move || {
            let _rt = rt.enter();
            let _ = tx.send(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)));
        })
        .map_err(|e| sm_err(std::io::Error::other(format!("apply thread: {e}"))))?;
    match rx.await {
        Ok(Ok(r)) => r,
        Ok(Err(p)) => Err(sm_err(std::io::Error::other(format!(
            "apply task: panicked with message {:?}",
            graph_store::panic_message(&*p)
        )))),
        Err(_) => Err(sm_err(std::io::Error::other(
            "apply task: ended without a result",
        ))),
    }
}

/// How many threads prepare one `IndexChunk`'s files: the machine's
/// parallelism (issue #406). The outcome never depends on it.
fn prepare_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// Prepare (parse, tokenize, lay out) every file of an `IndexChunk` on up
/// to `threads` threads, before the entry's one marked transaction (issue
/// #406: done serially this was a third of the apply, while the embedded
/// ingest parses on every core). Each file is prepared exactly as before
/// (`Store::prepare`, its own fingerprint pre-check against the store as it
/// stands before this entry's commit, which no prepare can change), the
/// results are kept in the entry's file order, and the first error *in
/// that order* is returned, so the outcome, a refusal included, is the same
/// on every replica whatever the thread count or timing. The threads get
/// the extractor stack (`EXTRACT_STACK_BYTES`, #245).
fn prepare_chunk(
    store: &V2Store,
    c: &pb::log_command::IndexChunk,
    threads: usize,
) -> Result<Vec<graph_store::PreparedFile>, StoreError> {
    prepare_files(&c.files, threads, usize::MAX, |f: &pb::FileBytes| {
        graph_store::Store::prepare(
            store,
            &c.org,
            &c.repo,
            &f.as_batch_file()
                .map_err(|e| StoreError::Protocol(e.to_string()))?,
            IndexOptions {
                reindex: c.reindex,
                ..Default::default()
            },
        )
    })
}

/// The body of [`prepare_chunk`]: `one` over `files` on up to `threads`
/// threads, results in file order, the first error in file order. Every
/// file is prepared even after an early error (only wasted work: the entry
/// is refused either way). A panic in `one` propagates, as on the serial
/// path: an extractor's panic never reaches here (the store contains it as
/// that file's refusal, issue #443), so what does is a bug outside the
/// extractors, and stopping the node is the safe answer to it.
/// `spawnable` is a test seam: spawns past it fail as an OS refusal
/// would (`usize::MAX` in production). A failed spawn never fails the
/// apply: the threads already started do the work, or with none, the files
/// are prepared serially on this thread.
fn prepare_files<T: Send>(
    files: &[pb::FileBytes],
    threads: usize,
    spawnable: usize,
    one: impl Fn(&pb::FileBytes) -> Result<T, StoreError> + Sync,
) -> Result<Vec<T>, StoreError> {
    let threads = threads.clamp(1, files.len().max(1));
    if threads == 1 {
        return files.iter().map(&one).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut slots: Vec<Option<Result<T, StoreError>>> = (0..files.len()).map(|_| None).collect();
    let started = std::thread::scope(|sc| {
        let (one, next) = (&one, &next);
        let mut handles = Vec::with_capacity(threads);
        for k in 0..threads {
            let h = if k >= spawnable {
                Err(std::io::Error::other("testing: spawn refused"))
            } else {
                std::thread::Builder::new()
                    .name(format!("apply-prepare-{k}"))
                    .stack_size(graph_core::EXTRACT_STACK_BYTES)
                    .spawn_scoped(sc, move || {
                        let mut done = Vec::new();
                        loop {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(f) = files.get(i) else { break };
                            done.push((i, one(f)));
                        }
                        done
                    })
            };
            match h {
                Ok(h) => handles.push(h),
                Err(e) => {
                    tracing::warn!(error = %e, started = handles.len(), "apply: fewer prepare threads");
                    break;
                }
            }
        }
        if handles.is_empty() {
            return false;
        }
        for h in handles {
            let done = h.join().unwrap_or_else(|p| std::panic::resume_unwind(p));
            for (i, r) in done {
                slots[i] = Some(r);
            }
        }
        true
    });
    if !started {
        return files.iter().map(&one).collect();
    }
    slots
        .into_iter()
        .map(|r| r.expect("every file of the chunk was prepared"))
        .collect()
}

/// What a failed build answers openraft: the current snapshot, or an empty
/// one (see [`SnapshotBuilder::build_snapshot`]).
fn not_built(snaps: &SnapshotDir) -> Snapshot<TypeConfig> {
    snaps
        .current_snapshot()
        .unwrap_or_else(|| empty_snapshot(snaps))
}

/// A snapshot with no last log id: never newer than any snapshot openraft
/// holds, so it is dropped without being read.
fn empty_snapshot(snaps: &SnapshotDir) -> Snapshot<TypeConfig> {
    Snapshot {
        meta: SnapshotMeta {
            last_log_id: None,
            last_membership: Default::default(),
            snapshot_id: "not-built".into(),
        },
        snapshot: Box::new(SnapshotFile {
            path: snaps.dir().join("not-built"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raft::log_store::RedbLogStore;
    use openraft::testing::{StoreBuilder, Suite};
    use std::path::Path;
    use std::time::Duration;

    /// One fresh store pair per test, in its own temp dir.
    struct Builder;

    fn sm_at(d: &Path) -> (Arc<StoreSlot>, StoreStateMachine) {
        let db = d.join("g.redb");
        let slot = StoreSlot::open(&db, vec![], None, Duration::from_secs(900)).unwrap();
        let snaps = Arc::new(SnapshotDir::open(&d.join("snapshots"), "h").unwrap());
        (Arc::clone(&slot), StoreStateMachine::new(slot, snaps))
    }

    impl StoreBuilder<TypeConfig, RedbLogStore, StoreStateMachine, tempfile::TempDir> for Builder {
        async fn build(
            &self,
        ) -> Result<(tempfile::TempDir, RedbLogStore, StoreStateMachine), StorageError> {
            let d = tempfile::tempdir().unwrap();
            let log = RedbLogStore::open(&d.path().join("raft.redb")).unwrap();
            let (_, sm) = sm_at(d.path());
            Ok((d, log, sm))
        }
    }

    /// ADR 0013 D6: an org-wide `Delete` with the leader's admission-time
    /// repo list deletes exactly those repos (a repo created after
    /// admission survives); one without a list (an entry from before the
    /// list existed) deletes the whole org, as before; a one-repo delete
    /// ignores any list.
    #[test]
    fn an_org_wide_delete_applies_its_admission_time_list() {
        let d = tempfile::tempdir().unwrap();
        let (slot, _) = sm_at(d.path());
        let repos = |org: &str| slot.with_store(|s| s.org_repo_names(org)).unwrap();
        slot.with_store(|s| {
            for (o, r) in [
                ("o", "a"),
                ("o", "late"),
                ("p", "a"),
                ("p", "b"),
                ("q", "a"),
            ] {
                graph_store::Store::index_bytes(s, o, r, "x.txt", b"alpha", None)?;
            }
            Ok(())
        })
        .unwrap();
        let del = |org: &str, repo: Option<&str>, list: Option<&[&str]>| pb::LogCommand {
            cmd: Some(pb::log_command::Cmd::Delete(pb::log_command::Delete {
                org: org.into(),
                repo: repo.map(str::to_string),
                repos: list.map(|l| pb::log_command::RepoList {
                    names: l.iter().map(|s| s.to_string()).collect(),
                }),
            })),
        };
        let m = |index| RaftMarker {
            term: 1,
            index,
            node_id: 1,
        };
        slot.with_store(|s| {
            StoreStateMachine::apply_command(
                s,
                del("o", None, Some(&["a"])),
                m(1),
                "h",
                Default::default(),
            )?;
            StoreStateMachine::apply_command(
                s,
                del("p", None, None),
                m(2),
                "h",
                Default::default(),
            )?;
            StoreStateMachine::apply_command(
                s,
                del("q", Some("a"), Some(&[])),
                m(3),
                "h",
                Default::default(),
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(repos("o"), ["late"], "created after admission: kept");
        assert!(repos("p").is_empty(), "no list: the whole org");
        assert!(repos("q").is_empty(), "one repo: the list is ignored");
    }

    /// openraft's own storage conformance suite over the log store and the
    /// state machine (ADR 0004 test plan, unit layer).
    #[test]
    fn openraft_storage_suite() {
        Suite::test_all(Builder).unwrap();
    }

    /// Story 67: a disk-full stall in the middle of a batch is retried in
    /// place; the entries before it stay applied (their responses are
    /// kept), the marker stops before the stalled one, and once space is
    /// back every entry is answered, in order.
    #[test]
    fn a_mid_batch_disk_full_stall_keeps_the_earlier_entries() {
        let d = tempfile::tempdir().unwrap();
        let (slot, _) = sm_at(d.path());
        let stall = DiskStall::new();
        let s2 = stall.clone();
        let gate: TestingApplyGate = Arc::new(move |i| {
            if i == 2 {
                s2.fail_apply(true);
            }
        });
        let (s3, slot3) = (stall.clone(), Arc::clone(&slot));
        let clearer = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while !s3.is_stalled(StallSource::Apply) {
                assert!(std::time::Instant::now() < deadline, "no stall");
                std::thread::sleep(Duration::from_millis(5));
            }
            let marker = slot3.with_store(|s| s.raft_marker()).unwrap().unwrap();
            s3.fail_apply(false);
            marker.index
        });
        let out = StoreStateMachine::apply_all_with(
            &slot,
            vec![blank(1), blank(2), blank(3)],
            NO_FP,
            &Default::default(),
            Some(&gate),
            &stall,
        )
        .unwrap();
        assert_eq!(clearer.join().unwrap(), 1, "stalled before entry 2");
        assert_eq!(out.len(), 3);
        assert!(
            out.iter().all(|r| matches!(r, LogResponse::Marked)),
            "{out:?}"
        );
        let marker = slot.with_store(|s| s.raft_marker()).unwrap().unwrap();
        assert_eq!(marker.index, 3);
        assert_eq!(stall.current(), None);
    }

    fn chunk_of(files: Vec<pb::FileBytes>) -> pb::log_command::IndexChunk {
        pb::log_command::IndexChunk {
            org: "o".into(),
            repo: "r".into(),
            reindex: false,
            files,
            revision: None,
            last: false,
        }
    }

    fn source(i: usize) -> pb::FileBytes {
        pb::FileBytes {
            // Path 5 twice: a duplicate path inside one chunk.
            path: format!("src/f{}.rs", if i == 6 { 5 } else { i }),
            bytes: format!("fn f{i}() {{ let x = {i}; }}\n")
                .repeat(i % 4 + 1)
                .into_bytes(),
            ..Default::default()
        }
    }

    /// Issue #406: the parallel prepare gives the serial outcome, whatever
    /// the thread count: the same applied results and store contents, and
    /// for a chunk with two bad files, the error of the first in file order.
    #[test]
    fn a_parallel_prepare_matches_the_serial_one() {
        let mut runs = Vec::new();
        for threads in [1, 2, 8, 64] {
            let d = tempfile::tempdir().unwrap();
            let (slot, _) = sm_at(d.path());
            let good = chunk_of((0..40).map(source).collect());
            let out = slot
                .with_store(|s| {
                    let p = prepare_chunk(s, &good, threads)?;
                    let r = s.index_prepared_marked(
                        "o",
                        "r",
                        p,
                        IndexOptions::default(),
                        marker_of(&log_id(1)),
                        None,
                    )?;
                    let r: Vec<_> = r.into_iter().map(|r| format!("{r:?}")).collect();
                    let infos = graph_store::StoreRead::describe(s, Some("o"), None)?;
                    Ok::<_, StoreError>((r, format!("{infos:?}")))
                })
                .unwrap();
            // Files 7 and 23 name different unknown encodings: file 7 wins.
            let mut bad: Vec<_> = (0..40).map(source).collect();
            bad[7].encoding_hint = Some("bogus-seven".into());
            bad[23].encoding_hint = Some("no-such-encoding".into());
            let err = slot
                .with_store(|s| match prepare_chunk(s, &chunk_of(bad), threads) {
                    Ok(_) => panic!("a bad chunk prepared"),
                    Err(e) => Ok::<_, StoreError>(format!("{e:?}")),
                })
                .unwrap();
            runs.push((threads, out, err));
        }
        let (_, out1, err1) = &runs[0];
        assert!(err1.contains("bogus-seven"), "{err1}");
        for (threads, out, err) in &runs[1..] {
            assert_eq!(out, out1, "threads {threads}");
            assert_eq!(err, err1, "threads {threads}");
        }
    }

    /// A per-file stand-in for `Store::prepare`: the path, or an error
    /// naming the file for paths containing "bad".
    fn fake_one(f: &pb::FileBytes) -> Result<String, StoreError> {
        if f.path.contains("bad") {
            Err(StoreError::Rejected(f.path.clone()))
        } else {
            Ok(f.path.clone())
        }
    }

    fn named(paths: &[&str]) -> Vec<pb::FileBytes> {
        paths
            .iter()
            .map(|p| pb::FileBytes {
                path: (*p).into(),
                ..Default::default()
            })
            .collect()
    }

    /// Issue #406: a panic while preparing one file, on a worker thread,
    /// propagates out of the apply as a panic (as on the serial path): it is
    /// neither swallowed nor turned into an entry refusal. Since #443 this
    /// is a panic from outside the extractors (here the per-file step
    /// itself panics, as a bug in decoding or the store would): only an
    /// extractor's panic is contained, by the store, as its file's refusal
    /// (`an_extractor_panic_fails_its_file_alone_at_every_thread_count`).
    #[test]
    fn a_panicking_prepare_propagates_at_every_thread_count() {
        let files = named(&["a", "b", "boom", "c", "d", "e", "f", "g"]);
        for threads in [1, 2, 8] {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                prepare_files(&files, threads, usize::MAX, |f| {
                    if f.path == "boom" {
                        panic!("testing: a panic outside the extractor");
                    }
                    fake_one(f)
                })
            }));
            let p = r.expect_err(&format!("threads {threads}: no panic"));
            assert_eq!(
                p.downcast_ref::<&str>(),
                Some(&"testing: a panic outside the extractor"),
                "threads {threads}"
            );
        }
    }

    /// Language `boom` (`.boom`): panics on a source containing `PANIC`.
    struct Boom;
    impl graph_core::Extractor for Boom {
        fn language(&self) -> &str {
            "boom"
        }
        fn extensions(&self) -> &[&str] {
            &["boom"]
        }
        fn extract(&self, src: &str) -> graph_core::Extraction {
            assert!(!src.contains("PANIC"), "testing: extractor panic");
            graph_core::Extraction {
                symbols: vec![],
                tokens: graph_core::tokenizer::tokenize(src),
                has_errors: false,
            }
        }
    }

    /// 40 `.boom` files, of which 5, 23 and 31 panic the extractor; 6 is
    /// a second copy of 5's path that does not.
    fn boom_chunk() -> pb::log_command::IndexChunk {
        chunk_of(
            (0..40)
                .map(|i| pb::FileBytes {
                    path: format!("src/f{}.boom", if i == 6 { 5 } else { i }),
                    bytes: if [5, 23, 31].contains(&i) {
                        format!("x{i} PANIC")
                    } else {
                        format!("x{i} fine")
                    }
                    .into_bytes(),
                    ..Default::default()
                })
                .collect(),
        )
    }

    /// Issue #443: an extractor that panics on files of an `IndexChunk`
    /// fails those files alone, whatever the thread count: the same
    /// per-file outcomes in file order (the refusal in each panicking
    /// file's slot), the same store contents, and the entry applies with
    /// the marker moved; nothing propagates.
    #[test]
    fn an_extractor_panic_fails_its_file_alone_at_every_thread_count() {
        let mut runs = Vec::new();
        for threads in [1, 2, 8, 64] {
            let d = tempfile::tempdir().unwrap();
            let db = d.path().join("g.redb");
            let ex: Vec<Arc<dyn graph_core::Extractor>> = vec![Arc::new(Boom)];
            let slot = StoreSlot::open(&db, ex, None, Duration::from_secs(900)).unwrap();
            let out = slot
                .with_store(|s| {
                    let p = prepare_chunk(s, &boom_chunk(), threads)?;
                    let r = s.index_prepared_marked(
                        "o",
                        "r",
                        p,
                        IndexOptions::default(),
                        marker_of(&log_id(1)),
                        None,
                    )?;
                    let r: Vec<_> = r.into_iter().map(|r| format!("{r:?}")).collect();
                    let infos = graph_store::StoreRead::describe(s, Some("o"), None)?;
                    let marker = s.raft_marker()?.map(|m| m.index);
                    Ok::<_, StoreError>((r, format!("{infos:?}"), marker))
                })
                .unwrap();
            runs.push((threads, out));
        }
        let (_, (r1, infos1, marker1)) = &runs[0];
        assert_eq!(*marker1, Some(1), "the entry applied");
        let failed: Vec<usize> = (0..r1.len())
            .filter(|&i| r1[i].contains("extractor panicked: testing: extractor panic"))
            .collect();
        assert_eq!(failed, [5, 23, 31], "{r1:?}");
        assert!(r1[6].starts_with("Ok("), "{}", r1[6]);
        for (threads, out) in &runs[1..] {
            assert_eq!(&out.0, r1, "threads {threads}");
            assert_eq!(&out.1, infos1, "threads {threads}");
        }
    }

    /// Language `deep`: recurses ~8 MiB deep before answering, more stack
    /// than a default 2 MiB thread has and less than `EXTRACT_STACK_BYTES`.
    struct Deep;
    impl graph_core::Extractor for Deep {
        fn language(&self) -> &str {
            "deep"
        }
        fn extensions(&self) -> &[&str] {
            &["deep"]
        }
        fn extract(&self, src: &str) -> graph_core::Extraction {
            #[inline(never)]
            fn down(n: u32) -> u64 {
                let frame = std::hint::black_box([n as u8; 8192]);
                if n == 0 {
                    0
                } else {
                    down(n - 1) + u64::from(frame[n as usize % 8192])
                }
            }
            std::hint::black_box(down(1000));
            graph_core::Extraction {
                symbols: vec![],
                tokens: graph_core::tokenizer::tokenize(src),
                has_errors: false,
            }
        }
    }

    fn chunk_entry(index: u64, repo: &str, n: usize) -> Entry {
        let mut c = chunk_of(
            (0..n)
                .map(|i| pb::FileBytes {
                    path: format!("f{i}.deep"),
                    bytes: format!("x{i}").into_bytes(),
                    ..Default::default()
                })
                .collect(),
        );
        c.repo = repo.into();
        let cmd = pb::LogCommand {
            cmd: Some(pb::log_command::Cmd::IndexChunk(c)),
        };
        Entry {
            log_id: log_id(index),
            payload: EntryPayload::Normal(super::super::types::LogRequest::new(&cmd)),
        }
    }

    /// Issue #443 (review): every extraction in the apply has the extractor
    /// stack, so a file that needs more than a default thread's stack is
    /// stored alike from a one-file chunk (prepared serially on the apply's
    /// own thread), from a many-file chunk (prepared on the parallel prepare
    /// threads) and when re-extracted inside the commit, instead of aborting
    /// the node on one path and not another.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_extraction_in_the_apply_has_the_extractor_stack() {
        let d = tempfile::tempdir().unwrap();
        let ex: Vec<Arc<dyn graph_core::Extractor>> = vec![Arc::new(Deep)];
        let slot =
            StoreSlot::open(&d.path().join("g.redb"), ex, None, Duration::from_secs(900)).unwrap();
        let snaps = Arc::new(SnapshotDir::open(&d.path().join("snapshots"), "h").unwrap());
        let mut sm = StoreStateMachine::new(Arc::clone(&slot), snaps);
        let out = sm
            .apply(vec![chunk_entry(1, "one", 1), chunk_entry(2, "many", 8)])
            .await
            .unwrap();
        for r in &out {
            let LogResponse::Index(files) = r else {
                panic!("{out:?}")
            };
            assert!(files.iter().all(|f| f.is_ok()), "{out:?}");
        }
        // Prepared unchanged (stored), changed by commit time: the commit
        // extracts it, on the same thread.
        let same = |index| chunk_entry(index, "one", 1);
        let mut changed = chunk_entry(3, "one", 1);
        if let EntryPayload::Normal(req) = &mut changed.payload {
            let mut cmd = req.decode().unwrap();
            if let Some(pb::log_command::Cmd::IndexChunk(c)) = &mut cmd.cmd {
                c.files.insert(
                    0,
                    pb::FileBytes {
                        path: "f0.deep".into(),
                        bytes: b"changed".to_vec(),
                        ..Default::default()
                    },
                );
            }
            *req = super::super::types::LogRequest::new(&cmd);
        }
        let out = sm.apply(vec![changed, same(4)]).await.unwrap();
        assert!(
            matches!(&out[0], LogResponse::Index(f) if f.iter().all(|r| r.is_ok())),
            "{out:?}"
        );
        let files = slot
            .with_store(|s| graph_store::StoreRead::count_nodes(s, graph_core::NodeKind::File))
            .unwrap();
        assert_eq!(files, 9);
    }

    /// Issue #443 (review): a contained panic is logged as one structured
    /// warning per file by the apply (path, entry index, reason), on every
    /// replica, beside the default panic hook's line.
    #[test]
    fn a_contained_panic_is_logged_with_its_path_and_entry() {
        use std::sync::Mutex;
        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let _guard = crate::testing::second_dispatcher();
        let buf = Buf::default();
        let w = buf.clone();
        let sub = tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || w.clone())
            .finish();
        let d = tempfile::tempdir().unwrap();
        let ex: Vec<Arc<dyn graph_core::Extractor>> = vec![Arc::new(Boom)];
        let slot =
            StoreSlot::open(&d.path().join("g.redb"), ex, None, Duration::from_secs(900)).unwrap();
        let cmd = pb::LogCommand {
            cmd: Some(pb::log_command::Cmd::IndexChunk(boom_chunk())),
        };
        let entry = Entry {
            log_id: log_id(7),
            payload: EntryPayload::Normal(super::super::types::LogRequest::new(&cmd)),
        };
        tracing::subscriber::with_default(sub, || {
            StoreStateMachine::apply_all(&slot, vec![entry], NO_FP, &Default::default(), None)
                .unwrap();
        });
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let warned: Vec<serde_json::Value> = text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| {
                v["fields"]["message"]
                    .as_str()
                    .is_some_and(|m| m.starts_with("extractor panicked"))
            })
            .collect();
        let paths: Vec<&str> = warned
            .iter()
            .map(|v| v["fields"]["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            paths,
            ["src/f5.boom", "src/f23.boom", "src/f31.boom"],
            "{text}"
        );
        for v in &warned {
            assert_eq!(v["level"], "WARN");
            assert_eq!(v["fields"]["index"], 7);
            assert_eq!(
                v["fields"]["reason"],
                "extractor panicked: testing: extractor panic"
            );
        }
    }

    /// Issue #443, through `apply` itself (prepare threads from the
    /// machine): the entry's response carries the refusals in their slots,
    /// the other files are stored and the marker moves; a second apply of
    /// the same entry (a replay) is skipped and changes nothing.
    #[test]
    fn an_entry_with_a_panicking_file_applies_and_replays_as_a_skip() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("g.redb");
        let ex: Vec<Arc<dyn graph_core::Extractor>> = vec![Arc::new(Boom)];
        let slot = StoreSlot::open(&db, ex, None, Duration::from_secs(900)).unwrap();
        let cmd = pb::LogCommand {
            cmd: Some(pb::log_command::Cmd::IndexChunk(boom_chunk())),
        };
        let entry = Entry {
            log_id: log_id(1),
            payload: EntryPayload::Normal(super::super::types::LogRequest::new(&cmd)),
        };
        let apply = |e: Entry| {
            StoreStateMachine::apply_all(&slot, vec![e], NO_FP, &Default::default(), None).unwrap()
        };
        let out = apply(entry.clone());
        let LogResponse::Index(results) = &out[0] else {
            panic!("{out:?}");
        };
        let failed: Vec<usize> = (0..results.len())
            .filter(|&i| results[i].is_err())
            .collect();
        assert_eq!(failed, [5, 23, 31]);
        let e = results[5].clone().unwrap_err().into_error();
        assert_eq!(
            graph_store::extractor_panic_reason(&e, "src/f5.boom"),
            Some("extractor panicked: testing: extractor panic"),
            "{e}"
        );
        let files = || {
            slot.with_store(|s| graph_store::StoreRead::count_nodes(s, graph_core::NodeKind::File))
                .unwrap()
        };
        assert_eq!(files(), 37, "the other 37 paths are stored");
        assert_eq!(
            slot.with_store(|s| s.raft_marker()).unwrap().unwrap().index,
            1
        );
        assert!(matches!(apply(entry)[0], LogResponse::Skipped));
        assert_eq!(files(), 37);
    }

    /// Issue #406: a refused spawn never fails the apply: with some threads
    /// started they do the work, with none the files are prepared serially;
    /// the outcome is the same either way.
    #[test]
    fn a_refused_spawn_falls_back_with_the_same_outcome() {
        let good = named(&["a", "b", "c", "d", "e", "f", "g", "h", "i"]);
        let bad = named(&["a", "bad1", "c", "bad2", "e", "f"]);
        let serial = prepare_files(&good, 1, usize::MAX, fake_one).unwrap();
        let serial_err = format!("{:?}", prepare_files(&bad, 1, usize::MAX, fake_one));
        assert!(serial_err.contains("bad1"), "{serial_err}");
        for spawnable in [0, 1, 3] {
            assert_eq!(
                prepare_files(&good, 8, spawnable, fake_one).unwrap(),
                serial,
                "spawnable {spawnable}"
            );
            assert_eq!(
                format!("{:?}", prepare_files(&bad, 8, spawnable, fake_one)),
                serial_err,
                "spawnable {spawnable}"
            );
        }
    }

    #[test]
    fn refusals_are_entry_outcomes_and_io_errors_are_not() {
        assert!(is_refusal(&StoreError::Rejected("x".into())));
        assert!(is_refusal(&StoreError::InvalidSpan("x".into())));
        assert!(!is_refusal(&StoreError::Storage("x".into())));
        assert!(!is_refusal(&StoreError::Corrupt("x".into())));
        assert!(!is_refusal(&StoreError::Locked("x".into())));
    }

    fn log_id(index: u64) -> LogId {
        LogId::new(openraft::CommittedLeaderId::new(1, 1), index)
    }

    fn blank(index: u64) -> Entry {
        Entry {
            log_id: log_id(index),
            payload: EntryPayload::Blank,
        }
    }

    /// A normal entry the store refuses deterministically (undecodable).
    fn refused(index: u64) -> Entry {
        Entry {
            log_id: log_id(index),
            payload: EntryPayload::Normal(super::super::types::LogRequest {
                command: vec![0x0a, 0xff],
            }),
        }
    }

    const NO_FP: SmFailpoints = SmFailpoints {
        fail_before_apply: None,
    };

    #[test]
    fn a_refused_entry_moves_the_marker_to_its_log_id() {
        let d = tempfile::tempdir().unwrap();
        let (slot, _) = sm_at(d.path());
        let out = StoreStateMachine::apply_all(
            &slot,
            vec![blank(1), refused(2)],
            NO_FP,
            &Default::default(),
            None,
        )
        .unwrap();
        assert_eq!(out[0], LogResponse::Marked);
        assert!(matches!(out[1], LogResponse::Failed(_)), "{:?}", out[1]);
        let marker = slot.with_store(|s| s.raft_marker()).unwrap().unwrap();
        assert_eq!(log_id_of(marker), log_id(2));
        // A replay of the refused entry is a skip, not a second refusal.
        let again =
            StoreStateMachine::apply_all(&slot, vec![refused(2)], NO_FP, &Default::default(), None)
                .unwrap();
        assert_eq!(again, vec![LogResponse::Skipped]);
    }

    #[test]
    fn the_before_apply_failpoint_stops_before_the_entry() {
        let d = tempfile::tempdir().unwrap();
        let (slot, _) = sm_at(d.path());
        let fp = SmFailpoints {
            fail_before_apply: Some(2),
        };
        assert!(StoreStateMachine::apply_all(
            &slot,
            vec![blank(1), blank(2)],
            fp,
            &Default::default(),
            None
        )
        .is_err());
        let marker = slot.with_store(|s| s.raft_marker()).unwrap().unwrap();
        assert_eq!(log_id_of(marker), log_id(1), "entry 1 applied, 2 not");
    }

    /// A refusal is the last applied entry, then a snapshot is built, the
    /// log purged up to it, and the node restarted: the store's applied
    /// state, openraft's last applied and the snapshot's last log id all
    /// agree, and none is below the purge.
    #[tokio::test]
    async fn refusal_then_snapshot_purge_restart_keeps_applied_state_consistent() {
        let d = tempfile::tempdir().unwrap();
        let lp = d.path().join("raft.redb");
        {
            let (slot, mut sm) = sm_at(d.path());
            let out = sm.apply(vec![blank(1), refused(2)]).await.unwrap();
            assert!(matches!(out[1], LogResponse::Failed(_)));
            let mut b = sm.get_snapshot_builder().await;
            let snap = b.build_snapshot().await.unwrap();
            assert_eq!(snap.meta.last_log_id, Some(log_id(2)));
            let mut log = RedbLogStore::open(&lp).unwrap();
            openraft::storage::RaftLogStorage::purge(&mut log, log_id(2))
                .await
                .unwrap();
            slot.close();
        }
        // Restart.
        let (_slot, mut sm) = sm_at(d.path());
        let (applied, _) = sm.applied_state().await.unwrap();
        let mut log = RedbLogStore::open(&lp).unwrap();
        let state = openraft::storage::RaftLogStorage::get_log_state(&mut log)
            .await
            .unwrap();
        let snap = sm.get_current_snapshot().await.unwrap().unwrap();
        assert_eq!(applied, Some(log_id(2)));
        assert_eq!(state.last_purged_log_id, Some(log_id(2)));
        assert_eq!(snap.meta.last_log_id, Some(log_id(2)));
    }

    /// A store file at `path` whose marker is `index`.
    fn marked_file(path: &Path, index: u64) {
        let s = V2Store::open(path).unwrap();
        s.mark_only(marker_of(&log_id(index)), None).unwrap();
    }

    fn meta_at(index: u64) -> SnapshotMeta {
        SnapshotMeta {
            last_log_id: Some(log_id(index)),
            last_membership: StoredMembership::default(),
            snapshot_id: format!("s{index}"),
        }
    }

    /// A slot whose current snapshot (built) is at index 1.
    fn with_snapshot_at_1(d: &Path) -> (Arc<StoreSlot>, Arc<SnapshotDir>) {
        let (slot, _) = sm_at(d);
        StoreStateMachine::apply_all(&slot, vec![blank(1)], NO_FP, &Default::default(), None)
            .unwrap();
        let snaps = Arc::new(SnapshotDir::open(&d.join("snapshots"), "h").unwrap());
        let snap = snaps.build(&slot).unwrap();
        assert_eq!(snap.meta.last_log_id, Some(log_id(1)));
        (slot, snaps)
    }

    /// An install that fails at the swap keeps the store and leaves neither
    /// the staged copy nor the received file, each a full copy.
    #[test]
    fn a_failed_install_leaves_no_copy_behind() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        let data = SnapshotFile {
            path: snaps.incoming_path(),
        };
        marked_file(&data.path, 5);
        let mut staged_at = None;
        let r = snaps.install_with(slot.path(), &meta_at(5), &data, |staged| {
            assert!(staged.exists());
            staged_at = Some(staged.to_path_buf());
            Err(StoreError::Storage("testing: no swap".into()))
        });
        assert!(r.unwrap_err().to_string().contains("no swap"));
        assert!(!staged_at.unwrap().exists());
        assert!(!data.path.exists());
        let at = slot.with_store(|s| s.raft_marker()).unwrap().unwrap();
        assert_eq!(at.index, 1);
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn a_build_names_the_pair_by_term_and_index_and_keeps_one() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        assert_eq!(
            files_in(snaps.dir()),
            vec!["snap-1-1.meta".to_string(), "snap-1-1.redb".to_string()]
        );
        let (side, path) = snaps.current().unwrap();
        assert_eq!(
            (side.term, side.index, side.extractors_hash.as_str()),
            (1, 1, "h")
        );
        let (sha, size) = super::super::snapshot_dir::sha256_file(&path).unwrap();
        assert_eq!((side.sha256, side.size), (sha, size));
        StoreStateMachine::apply_all(&slot, vec![blank(2)], NO_FP, &Default::default(), None)
            .unwrap();
        snaps.build(&slot).unwrap();
        assert_eq!(
            files_in(snaps.dir()),
            vec!["snap-1-2.meta".to_string(), "snap-1-2.redb".to_string()],
            "the older pair is removed once the new one is complete"
        );
        // Building again at the same index reuses the pair.
        let before = snaps.built();
        snaps.build(&slot).unwrap();
        assert_eq!(snaps.built(), before);
    }

    #[test]
    fn a_failed_install_leaves_the_current_snapshot_and_meta_untouched() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        let meta_before = std::fs::read(snaps.dir().join("snap-1-1.meta")).unwrap();
        let incoming = snaps.incoming_path();
        marked_file(&incoming, 5);
        let r = snaps.install_with(
            slot.path(),
            &meta_at(5),
            &SnapshotFile {
                path: incoming.clone(),
            },
            |_| Err(StoreError::Storage("injected install failure".into())),
        );
        assert!(r.is_err());
        assert_eq!(
            std::fs::read(snaps.dir().join("snap-1-1.meta")).unwrap(),
            meta_before
        );
        let (side, _) = snaps.current().unwrap();
        assert_eq!(side.last_log_id, Some(log_id(1)));
        assert!(!incoming.exists(), "the received file is cleaned up");
        assert_eq!(snaps.installed(), 0);
    }

    /// A received file whose own marker is not the snapshot's last log id
    /// is refused before any swap, and cleaned up.
    #[test]
    fn an_install_whose_file_marker_differs_from_its_meta_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        let incoming = snaps.incoming_path();
        marked_file(&incoming, 4);
        let mut swapped = false;
        let r = snaps.install_with(
            slot.path(),
            &meta_at(5),
            &SnapshotFile {
                path: incoming.clone(),
            },
            |_| {
                swapped = true;
                Ok(())
            },
        );
        assert!(
            matches!(r, Err(StoreError::Rejected(ref m)) if m.contains("metadata")),
            "{r:?}"
        );
        assert!(!swapped, "nothing was swapped");
        assert!(!incoming.exists());
        assert_eq!(snaps.current().unwrap().0.index, 1);
        assert_eq!(snaps.installed(), 0);
    }

    /// Dev review 5: a crash between an install's store swap (store at 5)
    /// and the promotion of the received file (snapshot still at 1), with
    /// a log that never held entries 2..=5: the start-up repair builds a
    /// snapshot of the store; with a log that does hold them, or a
    /// snapshot that is current, it does nothing.
    #[test]
    fn a_store_ahead_of_snapshot_and_log_gets_a_fresh_snapshot_at_start() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        // The swapped-in store: marker 5, entries 2..=5 never in the log.
        StoreStateMachine::apply_all(&slot, vec![blank(5)], NO_FP, &Default::default(), None)
            .unwrap();
        let log = RedbLogStore::open(&d.path().join("raft.redb")).unwrap();
        assert!(crate::raft::node::repair_stale_snapshot(&slot, &snaps, &log).unwrap());
        assert_eq!(snaps.current().unwrap().0.index, 5);
        // Now current: nothing to do.
        assert!(!crate::raft::node::repair_stale_snapshot(&slot, &snaps, &log).unwrap());
        // A store ahead of its snapshot whose log reaches the marker (the
        // normal case after a restart) is left alone.
        StoreStateMachine::apply_all(&slot, vec![blank(6)], NO_FP, &Default::default(), None)
            .unwrap();
        log.insert_for_test(&blank(6));
        assert!(!crate::raft::node::repair_stale_snapshot(&slot, &snaps, &log).unwrap());
        assert_eq!(snaps.current().unwrap().0.index, 5);
    }

    /// Issue #480: a log that ends above the store's marker need not hold
    /// the store's past. With another entry at the marker, or none, a
    /// snapshot of the store is built all the same.
    #[test]
    fn a_longer_log_without_the_stores_entry_gets_a_fresh_snapshot_too() {
        for at_marker in [true, false] {
            let d = tempfile::tempdir().unwrap();
            let (slot, snaps) = with_snapshot_at_1(d.path());
            StoreStateMachine::apply_all(&slot, vec![blank(5)], NO_FP, &Default::default(), None)
                .unwrap();
            let log = RedbLogStore::open(&d.path().join("raft.redb")).unwrap();
            for index in 2..=7 {
                if index != 5 || at_marker {
                    log.insert_for_test(&Entry {
                        log_id: LogId::new(openraft::CommittedLeaderId::new(2, 1), index),
                        payload: EntryPayload::Blank,
                    });
                }
            }
            let built = crate::raft::node::repair_stale_snapshot(&slot, &snaps, &log).unwrap();
            assert!(built, "an entry at the marker: {at_marker}");
            assert_eq!(snaps.current().unwrap().0.index, 5);
        }
    }

    /// Issue #480: an install that fails, or dies, ends the wait of an
    /// append above its snapshot; openraft could not stop the node before.
    #[tokio::test]
    async fn a_failed_install_ends_the_wait_of_an_append() {
        use openraft::storage::{RaftLogStorage, RaftLogStorageExt};
        for dies in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let (_slot, sm) = sm_at(d.path());
            let mut log = RedbLogStore::open(&d.path().join("raft.redb")).unwrap();
            log.insert_for_test(&blank(0));
            let mut sm = sm.with_progress(log.track_store(None));
            log.purge(log_id(9)).await.unwrap();
            let mut l = log.clone();
            let mut append = std::pin::pin!(l.blocking_append([blank(10)]));
            let wait = tokio::time::timeout(Duration::from_millis(100), append.as_mut());
            assert!(wait.await.is_err(), "it waits for the install");

            let path = sm.snapshots.incoming_path();
            if dies {
                marked_file(&path, 9);
                sm.snapshots.set_install_hook(Some(Arc::new(|at| {
                    if at == InstallStep::Staged {
                        panic!("testing: the install dies");
                    }
                })));
            }
            let file = Box::new(SnapshotFile { path });
            sm.install_snapshot(&meta_at(9), file).await.unwrap_err();
            let e = tokio::time::timeout(Duration::from_secs(20), append.as_mut())
                .await
                .expect("the wait ends")
                .unwrap_err();
            assert!(e.to_string().contains("entries from 10"), "{e}");
            assert_eq!(log.len().unwrap(), 1, "nothing written");
        }
    }

    /// Issue #348: the interrupted-install repair checks the disk guard too.
    /// Without room it fails at once with a `disk full` error that tells the
    /// operator what to do, writes nothing, and keeps the old pair.
    #[test]
    fn a_stale_install_repair_without_room_fails_fast() {
        use crate::disk::DiskGuard;
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(5)], NO_FP, &Default::default(), None)
            .unwrap();
        let log = RedbLogStore::open(&d.path().join("raft.redb")).unwrap();
        snaps.set_disk_guard(Some(DiskGuard::new(
            0,
            Arc::new(|_| Some(1)),
            d.path(),
            slot.path(),
            &d.path().join("raft.redb"),
        )));
        let before = files_in(snaps.dir());
        let e = crate::raft::node::repair_stale_snapshot(&slot, &snaps, &log).unwrap_err();
        let msg = e.to_string();
        assert!(graph_proto::error::is_disk_full(&msg), "{msg}");
        assert!(
            msg.contains("--min-free-disk") && msg.contains("free space"),
            "{msg}"
        );
        assert_eq!(files_in(snaps.dir()), before, "no temp file, old pair kept");
        assert_eq!(snaps.current().unwrap().0.index, 1);
    }

    /// #151: a current snapshot made by another build (an older store
    /// format, or another extractor version set hash) is rebuilt at start,
    /// even at the same index (a build never reuses it); a current one is
    /// left alone, and so is an outdated one the store is behind.
    #[test]
    fn an_outdated_snapshot_is_rebuilt_at_start() {
        use crate::raft::node::repair_outdated_snapshot;
        use crate::testing::age_snapshot;
        let old = *graph_store::UPGRADABLE_SCHEMA_VERSIONS.last().unwrap();
        for (format, hash) in [
            (Some(old), None),
            (None, Some("other")),
            (Some(old), Some("x")),
        ] {
            let d = tempfile::tempdir().unwrap();
            let (slot, snaps) = with_snapshot_at_1(d.path());
            assert!(!repair_outdated_snapshot(&slot, &snaps, ok).unwrap());
            let (_, path) = snaps.current().unwrap();
            age_snapshot(&path, format, hash).unwrap();
            let (side, _) = snaps.current().unwrap();
            assert!(snaps.is_outdated(&side), "{format:?} {hash:?}");
            let before = snaps.built();
            assert!(repair_outdated_snapshot(&slot, &snaps, ok).unwrap());
            assert_eq!(snaps.built(), before + 1);
            let (side, path) = snaps.current().unwrap();
            assert_eq!(side.index, 1, "rebuilt at the store's applied index");
            assert_eq!(side.store_format_version, graph_store::SCHEMA_VERSION);
            assert_eq!(side.extractors_hash, "h");
            assert_eq!(
                graph_store::detect_format(&path).unwrap(),
                Some(graph_store::SCHEMA_VERSION)
            );
            assert!(!repair_outdated_snapshot(&slot, &snaps, ok).unwrap());
        }
        // A store behind its outdated snapshot (not produced by any repair)
        // is left for the policy rather than rebuilt at a lower index.
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(3)], NO_FP, &Default::default(), None)
            .unwrap();
        snaps.build(&slot).unwrap();
        let (_, path) = snaps.current().unwrap();
        age_snapshot(&path, None, Some("other")).unwrap();
        std::fs::create_dir_all(d.path().join("behind")).unwrap();
        let fresh = sm_at(&d.path().join("behind")).0;
        StoreStateMachine::apply_all(&fresh, vec![blank(2)], NO_FP, &Default::default(), None)
            .unwrap();
        assert!(!repair_outdated_snapshot(&fresh, &snaps, ok).unwrap());
        assert_eq!(snaps.current().unwrap().0.index, 3);
    }

    fn ok() -> Result<(), StoreError> {
        Ok(())
    }

    /// #151 dev review: the start-up rebuild runs the disk guard first, and
    /// a refusal leaves the outdated pair as it was.
    #[test]
    fn an_outdated_snapshot_rebuild_checks_the_disk_first() {
        use crate::raft::node::repair_outdated_snapshot;
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        let (_, path) = snaps.current().unwrap();
        crate::testing::age_snapshot(&path, None, Some("other")).unwrap();
        let before = files_in(snaps.dir());
        let r = repair_outdated_snapshot(&slot, &snaps, || {
            Err(StoreError::Storage("disk full".into()))
        });
        assert!(r.is_err());
        assert_eq!(files_in(snaps.dir()), before);
        assert!(snaps.is_outdated(&snaps.current().unwrap().0));
    }

    /// Issue #348: every build checks the node's disk guard first. A
    /// refused build writes nothing (no temp file, no pair), is counted as
    /// a failed build with a `disk full` error (not in the failure streak),
    /// and the builder still
    /// answers openraft `Ok` (the current snapshot, or an empty one), never
    /// the `StorageError` that would stop the node or fail its start. Once
    /// space frees up the next build goes ahead.
    #[tokio::test]
    async fn a_build_the_disk_guard_refuses_writes_nothing_and_is_not_fatal() {
        use crate::disk::DiskGuard;
        use std::sync::atomic::{AtomicU64, Ordering};
        let d = tempfile::tempdir().unwrap();
        let (slot, mut sm) = sm_at(d.path());
        sm.apply(vec![blank(1)]).await.unwrap();
        let free = Arc::new(AtomicU64::new(1));
        let f = Arc::clone(&free);
        let guard = DiskGuard::new(
            0,
            Arc::new(move |_| Some(f.load(Ordering::SeqCst))),
            d.path(),
            slot.path(),
            &d.path().join("raft.redb"),
        );
        let snaps = Arc::clone(&sm.snapshots);
        snaps.set_disk_guard(Some(guard));

        // No snapshot yet: an empty one, dropped by openraft.
        let mut b = sm.get_snapshot_builder().await;
        let snap = b.build_snapshot().await.expect("never a StorageError");
        assert_eq!(snap.meta.last_log_id, None);
        assert!(files_in(snaps.dir()).is_empty(), "nothing written");
        assert_eq!(snaps.built(), 0);
        let st = snaps.build_state();
        assert_eq!(
            (st.started, st.finished, st.failed, st.consecutive_failures),
            (1, 1, 1, 0),
            "a refusal is a failed build, but not in the failure streak"
        );
        let err = st.last_error.unwrap();
        assert!(graph_proto::error::is_disk_full(&err), "{err}");
        assert!(err.contains("snapshot refused"), "{err}");
        // `SnapshotDir::build` itself answers the refusal.
        let e = snaps.build(&slot).unwrap_err();
        assert!(graph_proto::error::is_disk_full(&e.to_string()), "{e}");

        // Space frees up: built.
        free.store(u64::MAX, Ordering::SeqCst);
        let snap = b.build_snapshot().await.unwrap();
        assert_eq!(snap.meta.last_log_id, Some(log_id(1)));
        assert_eq!(snaps.build_state().consecutive_failures, 0);

        // Full again, with a current snapshot: that one is the answer, and
        // it is left as it was.
        sm.apply(vec![blank(2)]).await.unwrap();
        free.store(1, Ordering::SeqCst);
        let before = files_in(snaps.dir());
        let snap = b.build_snapshot().await.unwrap();
        assert_eq!(snap.meta.last_log_id, Some(log_id(1)));
        assert_eq!(files_in(snaps.dir()), before);
    }

    /// #151 dev review: a rebuild at the index of an outdated pair never
    /// overwrites its file; a crash after the new file's rename and before
    /// its meta leaves the old pair intact and current, and the next
    /// rebuild completes and prunes it.
    #[test]
    fn a_rebuild_at_the_same_index_survives_a_crash_before_its_meta() {
        use crate::raft::node::repair_outdated_snapshot;
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        let (_, path) = snaps.current().unwrap();
        crate::testing::age_snapshot(&path, None, Some("other")).unwrap();
        let old_bytes = std::fs::read(&path).unwrap();
        let old_meta = std::fs::read(snaps.dir().join("snap-1-1.meta")).unwrap();
        snaps
            .fail_before_meta
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(repair_outdated_snapshot(&slot, &snaps, ok).is_err());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            old_bytes,
            "old file untouched"
        );
        assert_eq!(
            std::fs::read(snaps.dir().join("snap-1-1.meta")).unwrap(),
            old_meta
        );
        let (side, cur) = snaps.current().unwrap();
        assert_eq!((side.index, cur), (1, path.clone()));
        assert_eq!(side.extractors_hash, "other");
        // The orphaned data file (no meta) is ignored; a retry completes.
        snaps
            .fail_before_meta
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(repair_outdated_snapshot(&slot, &snaps, ok).unwrap());
        let (side, cur) = snaps.current().unwrap();
        assert_eq!((side.index, side.extractors_hash.as_str()), (1, "h"));
        assert_ne!(cur, path);
        let (sha, size) = super::super::snapshot_dir::sha256_file(&cur).unwrap();
        assert_eq!((side.sha256, side.size), (sha, size));
        let files = files_in(snaps.dir());
        assert_eq!(files.len(), 2, "one pair left: {files:?}");
    }

    /// #185: a promote (here an install's) while a build is still writing
    /// its temp file prunes older pairs but leaves the temp file alone; the
    /// build then finishes and promotes, and a crash's leftover temp file is
    /// swept when the directory is reopened.
    #[test]
    fn a_promote_never_prunes_a_build_in_progress() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        let (side, current) = snaps.current().unwrap();
        // A build mid-export: its temp file exists, not yet promoted.
        let building = snaps.dir().join("snap-build.redb.tmp");
        slot.with_store(|s| s.export_snapshot(&building)).unwrap();
        let building_bytes = std::fs::read(&building).unwrap();
        // A concurrent install promotes (and prunes).
        let received = d.path().join("received.redb");
        std::fs::copy(&current, &received).unwrap();
        snaps
            .install_with(
                &d.path().join("store-not-swapped.redb"),
                &side.meta(),
                &SnapshotFile { path: received },
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(snaps.installed(), 1);
        assert_eq!(
            std::fs::read(&building).unwrap(),
            building_bytes,
            "the build's temp file survives the prune"
        );
        // The build finishes and promotes its file.
        let (built, path, promoted) = snaps
            .promote(
                &building,
                side.last_log_id,
                side.membership.clone(),
                "finished".into(),
            )
            .unwrap();
        assert_eq!(built.snapshot_id, "finished");
        assert_eq!(promoted, super::super::snapshot_dir::Promoted::New);
        assert!(!building.exists());
        let (cur, cur_path) = snaps.current().unwrap();
        assert_eq!((cur.snapshot_id.as_str(), cur_path), ("finished", path));
        assert_eq!(files_in(snaps.dir()).len(), 2, "one pair left");
        // A temp file orphaned by a crash is swept at the next open.
        std::fs::write(&building, b"partial").unwrap();
        let reopened = SnapshotDir::open(snaps.dir(), "h").unwrap();
        assert!(!building.exists());
        assert_eq!(reopened.current().unwrap().0.snapshot_id, "finished");
    }

    /// #185 review: a build (index 2) racing an install of an older
    /// snapshot (index 1) on two threads always ends with the newest pair
    /// current, a meta that matches its file, and no other files.
    #[test]
    fn a_build_racing_an_older_install_keeps_the_newest_pair() {
        for _ in 0..8 {
            let d = tempfile::tempdir().unwrap();
            let (slot, snaps) = with_snapshot_at_1(d.path());
            let (side1, path1) = snaps.current().unwrap();
            let received = d.path().join("received.redb");
            std::fs::copy(&path1, &received).unwrap();
            StoreStateMachine::apply_all(&slot, vec![blank(2)], NO_FP, &Default::default(), None)
                .unwrap();
            let store_path = d.path().join("store-not-swapped.redb");
            std::thread::scope(|sc| {
                let build = sc.spawn(|| snaps.build(&slot).map(|s| s.meta.last_log_id));
                let install = sc.spawn(|| {
                    snaps.install_with(
                        &store_path,
                        &side1.meta(),
                        &SnapshotFile {
                            path: received.clone(),
                        },
                        |_| Ok(()),
                    )
                });
                let built = build.join().unwrap().unwrap();
                assert!(built >= Some(log_id(2)));
                install.join().unwrap().unwrap();
            });
            let (side, cur) = snaps.current().unwrap();
            assert_eq!(side.last_log_id, Some(log_id(2)));
            let (sha, size) = super::super::snapshot_dir::sha256_file(&cur).unwrap();
            assert_eq!((side.sha256, side.size), (sha, size));
            let files = files_in(snaps.dir());
            assert_eq!(files.len(), 2, "one pair, no orphans: {files:?}");
            assert!(files.iter().all(|f| !f.ends_with(".tmp")));
        }
    }

    /// #185 review: promoting an older file than the current pair discards
    /// the file and leaves the pair unchanged.
    #[test]
    fn promoting_an_older_snapshot_is_stale_and_keeps_the_pair() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        let (side1, path1) = snaps.current().unwrap();
        let older = snaps.dir().join("older.redb.tmp");
        std::fs::copy(&path1, &older).unwrap();
        StoreStateMachine::apply_all(&slot, vec![blank(2)], NO_FP, &Default::default(), None)
            .unwrap();
        snaps.build(&slot).unwrap();
        let before = files_in(snaps.dir());
        let (side2, path2) = snaps.current().unwrap();
        assert_eq!(side2.last_log_id, Some(log_id(2)));
        let (side, path, promoted) = snaps
            .promote(
                &older,
                side1.last_log_id,
                side1.membership.clone(),
                "older".into(),
            )
            .unwrap();
        assert_eq!(promoted, super::super::snapshot_dir::Promoted::Stale);
        assert_eq!((side, path), (side2.clone(), path2.clone()));
        assert!(!older.exists(), "the stale file is removed");
        assert_eq!(snaps.current().unwrap(), (side2, path2));
        let mut expected = before;
        expected.retain(|f| f != "older.redb.tmp");
        assert_eq!(files_in(snaps.dir()), expected);
    }

    /// Found by the stress test of #480: a build that ends right after a
    /// reader listed the directory removes the pair on that list. The reader
    /// must find the new one, never no snapshot.
    #[test]
    fn a_reader_finds_a_snapshot_while_a_build_replaces_it() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        let looks = std::cell::Cell::new(0);
        let found = snaps.testing_current_with(&|| {
            looks.set(looks.get() + 1);
            if looks.get() == 1 {
                StoreStateMachine::apply_all(
                    &slot,
                    vec![blank(2)],
                    NO_FP,
                    &Default::default(),
                    None,
                )
                .unwrap();
                snaps.build(&slot).unwrap();
            }
        });
        assert_eq!(found.map(|(s, _)| s.index), Some(2));
        assert_eq!(looks.get(), 2);
    }

    /// #217: a build's promote of a second file at the current pair's index
    /// returns that pair and removes the new file, promoting nothing.
    #[test]
    fn promoting_a_build_at_the_current_index_reuses_the_pair() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        let (side1, path1) = snaps.current().unwrap();
        let before = files_in(snaps.dir());
        let second = snaps.dir().join("snap-build-second.redb.tmp");
        slot.with_store(|s| s.export_snapshot(&second)).unwrap();
        let built = snaps.built();
        let (side, path, promoted) = snaps
            .promote_built(
                &second,
                side1.last_log_id,
                side1.membership.clone(),
                "second".into(),
            )
            .unwrap();
        assert_eq!(promoted, super::super::snapshot_dir::Promoted::Reused);
        assert_eq!((side, path), (side1.clone(), path1.clone()));
        assert!(!second.exists(), "the new file is removed");
        assert_eq!(snaps.current().unwrap(), (side1, path1));
        assert_eq!(files_in(snaps.dir()), before);
        assert_eq!(snaps.built(), built);
    }

    /// Counts the copies `snaps` makes: the hook runs once a build has
    /// copied the store.
    fn count_copies(snaps: &SnapshotDir) -> Arc<std::sync::atomic::AtomicU64> {
        let n = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let n2 = Arc::clone(&n);
        snaps.set_build_hook(Some(Arc::new(move |_| {
            n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })));
        n
    }

    /// #479: a build with nothing to add to the current snapshot copies
    /// nothing, so it needs no room either, and ends as a successful one.
    #[test]
    fn a_build_at_the_current_index_copies_nothing() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        let copies = count_copies(&snaps);
        snaps.set_on_built(Some(Arc::new(|side, _| panic!("told of {}", side.index))));
        snaps.set_disk_guard(Some(refusing_guard(d.path(), &slot)));
        let pair = snaps.current().unwrap();
        let before = snaps.build_state();
        let snap = snaps.build(&slot).unwrap();
        assert_eq!(snap.meta, pair.0.meta());
        assert_eq!(snap.snapshot.path, pair.1);
        assert_eq!(snaps.current().unwrap(), pair);
        assert_eq!(copies.load(std::sync::atomic::Ordering::SeqCst), 0);
        let now = snaps.build_state();
        assert_eq!(
            (now.started, now.finished, now.failed, now.cancelled),
            (before.started + 1, before.finished + 1, 0, 0)
        );
        // One entry more, and the guard is asked again.
        StoreStateMachine::apply_all(&slot, vec![blank(2)], NO_FP, &Default::default(), None)
            .unwrap();
        let e = snaps.build(&slot).unwrap_err().to_string();
        assert!(e.contains("disk full"), "{e}");
    }

    /// #479: a build that needs no copy ends the back-off after failed ones,
    /// as any successful build does.
    #[test]
    fn a_build_that_copies_nothing_ends_the_back_off() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        let kept: Vec<_> = files_in(snaps.dir())
            .into_iter()
            .map(|f| snaps.dir().join(f))
            .map(|p| (std::fs::read(&p).unwrap(), p))
            .collect();
        for (_, p) in &kept {
            std::fs::remove_file(p).unwrap();
        }
        snaps.set_build_hook(Some(Arc::new(|_| {
            Err(StoreError::Rejected("a failed copy".into()))
        })));
        snaps.build(&slot).unwrap_err();
        assert_eq!(snaps.build_state().consecutive_failures, 1);
        for (bytes, p) in &kept {
            std::fs::write(p, bytes).unwrap();
        }
        // The hook would fail a copy.
        snaps.build(&slot).unwrap();
        let now = snaps.build_state();
        assert_eq!((now.consecutive_failures, now.failed), (0, 1));
    }

    /// #479: a membership change moves the store without changing its data.
    /// The snapshot before it lacks the membership, so it is not enough.
    #[test]
    fn a_membership_entry_makes_the_current_snapshot_too_old() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        let copies = count_copies(&snaps);
        let m = openraft::Membership::new(vec![std::collections::BTreeSet::from([1, 2])], None);
        let entry = Entry {
            log_id: log_id(2),
            payload: EntryPayload::Membership(m),
        };
        StoreStateMachine::apply_all(&slot, vec![entry], NO_FP, &Default::default(), None).unwrap();
        let snap = snaps.build(&slot).unwrap();
        assert_eq!(copies.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(snap.meta.last_log_id, Some(log_id(2)));
        let voters: Vec<_> = snap.meta.last_membership.voter_ids().collect();
        assert_eq!(voters, [1, 2]);
    }

    /// #479: a pair with a missing or damaged half is not a snapshot, and
    /// the next build replaces it although the store has not moved.
    #[test]
    fn a_damaged_pair_at_the_current_index_is_built_again() {
        type Damage = fn(&Path, &Path);
        let damages: [(&str, Damage); 4] = [
            ("no file", |data, _| std::fs::remove_file(data).unwrap()),
            ("no meta", |_, meta| std::fs::remove_file(meta).unwrap()),
            ("a cut file", |data, _| {
                let f = std::fs::OpenOptions::new().write(true).open(data).unwrap();
                f.set_len(f.metadata().unwrap().len() / 2).unwrap();
            }),
            ("a cut meta", |_, meta| std::fs::write(meta, "{").unwrap()),
        ];
        for (what, damage) in damages {
            let d = tempfile::tempdir().unwrap();
            let (slot, snaps) = with_snapshot_at_1(d.path());
            let copies = count_copies(&snaps);
            let (_, path) = snaps.current().unwrap();
            damage(&path, &path.with_extension("meta"));
            assert!(snaps.current().is_none(), "{what}");
            let snap = snaps.build(&slot).unwrap();
            assert_eq!(
                copies.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{what}"
            );
            assert_eq!(snap.meta.last_log_id, Some(log_id(1)), "{what}");
            let (side, path) = snaps.current().unwrap();
            let (sha, size) = super::super::snapshot_dir::sha256_file(&path).unwrap();
            assert_eq!((side.sha256, side.size), (sha, size), "{what}");
        }
    }

    /// #217: two builds at the same index racing on two threads leave one
    /// pair, both return its (valid) meta, and no temp file is left.
    #[test]
    fn two_builds_at_the_same_index_share_one_pair() {
        for _ in 0..100 {
            let d = tempfile::tempdir().unwrap();
            let (slot, snaps) = with_snapshot_at_1(d.path());
            StoreStateMachine::apply_all(&slot, vec![blank(2)], NO_FP, &Default::default(), None)
                .unwrap();
            let built_before = snaps.built();
            let barrier = std::sync::Barrier::new(2);
            let (a, b) = std::thread::scope(|sc| {
                let run = || {
                    barrier.wait();
                    snaps.build(&slot).unwrap().meta
                };
                let a = sc.spawn(run);
                let b = sc.spawn(run);
                (a.join().unwrap(), b.join().unwrap())
            });
            assert_eq!(a, b, "both builds return the same snapshot");
            assert_eq!(a.last_log_id, Some(log_id(2)));
            assert_eq!(snaps.built(), built_before + 1, "only one build promoted");
            let (side, cur) = snaps.current().unwrap();
            assert_eq!(side.meta(), a);
            let (sha, size) = super::super::snapshot_dir::sha256_file(&cur).unwrap();
            assert_eq!((side.sha256, side.size), (sha, size));
            let files = files_in(snaps.dir());
            assert_eq!(files.len(), 2, "one pair, no orphans: {files:?}");
            assert!(files.iter().all(|f| !f.ends_with(".tmp")));
        }
    }

    /// #185 review: temp files of every kind left by a crash are swept when
    /// the directory is opened; the complete pair is kept.
    #[test]
    fn open_sweeps_every_kind_of_orphaned_temp_file() {
        let d = tempfile::tempdir().unwrap();
        let (_slot, snaps) = with_snapshot_at_1(d.path());
        let dir = snaps.dir().to_path_buf();
        let before = files_in(&dir);
        for name in [
            "snap-1-1.meta.tmp",
            "incoming-123-0000abcd.redb.tmp",
            "snap-build-123-00000000.redb.tmp",
            "snap-copy-123-00000001.redb.tmp",
        ] {
            std::fs::write(dir.join(name), b"orphan").unwrap();
        }
        drop(snaps);
        let reopened = SnapshotDir::open(&dir, "h").unwrap();
        assert_eq!(files_in(&dir), before);
        assert_eq!(reopened.current().unwrap().0.index, 1);
    }

    /// #151: a received snapshot in an older, upgradable store format is
    /// installed; the store and the promoted pair are in this build's format.
    #[test]
    fn an_upgradable_older_format_snapshot_installs_and_upgrades() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        let old = *graph_store::UPGRADABLE_SCHEMA_VERSIONS.last().unwrap();
        // Build a pair at 5 elsewhere and age it: the leader's file.
        let src = tempfile::tempdir().unwrap();
        let (lslot, lsnaps) = with_snapshot_at_1(src.path());
        StoreStateMachine::apply_all(&lslot, vec![blank(5)], NO_FP, &Default::default(), None)
            .unwrap();
        lsnaps.build(&lslot).unwrap();
        let (_, lpath) = lsnaps.current().unwrap();
        drop(lslot);
        crate::testing::age_snapshot(&lpath, Some(old), None).unwrap();
        assert_eq!(graph_store::detect_format(&lpath).unwrap(), Some(old));
        let incoming = snaps.incoming_path();
        std::fs::copy(&lpath, &incoming).unwrap();
        snaps
            .install_with(
                slot.path(),
                &meta_at(5),
                &SnapshotFile { path: incoming },
                |staged| slot.install_snapshot(staged),
            )
            .unwrap();
        assert_eq!(
            slot.with_store(|s| s.raft_marker()).unwrap().unwrap().index,
            5
        );
        let (side, path) = snaps.current().unwrap();
        assert_eq!(side.index, 5);
        assert_eq!(side.store_format_version, graph_store::SCHEMA_VERSION);
        assert_eq!(
            graph_store::detect_format(&path).unwrap(),
            Some(graph_store::SCHEMA_VERSION)
        );
    }

    #[test]
    fn a_successful_install_promotes_the_file_then_its_meta() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        let incoming = snaps.incoming_path();
        marked_file(&incoming, 5);
        let mut swapped = false;
        snaps
            .install_with(
                slot.path(),
                &meta_at(5),
                &SnapshotFile { path: incoming },
                |_| {
                    swapped = true;
                    Ok(())
                },
            )
            .unwrap();
        assert!(swapped);
        let (side, _) = snaps.current().unwrap();
        assert_eq!(side.last_log_id, Some(log_id(5)));
        assert_eq!(snaps.installed(), 1);
        assert_eq!(
            files_in(snaps.dir()),
            vec!["snap-1-5.meta".to_string(), "snap-1-5.redb".to_string()]
        );
    }

    /// The crash windows of a build or install: a data file without its
    /// meta, or a meta whose file is not the recorded size, is no snapshot;
    /// the previous complete pair still is.
    #[test]
    fn an_incomplete_pair_is_no_snapshot() {
        let d = tempfile::tempdir().unwrap();
        let (_slot, snaps) = with_snapshot_at_1(d.path());
        // A newer data file with no meta (crash between the renames).
        marked_file(&snaps.dir().join("snap-1-9.redb"), 9);
        assert_eq!(snaps.current().unwrap().0.index, 1);
        // The current file truncated: no snapshot at all.
        std::fs::write(snaps.dir().join("snap-1-1.redb"), b"x").unwrap();
        assert!(snaps.current().is_none());
    }

    // --- ADR 0014: reference snapshots (issue #347) ---

    use super::super::snapshot_dir::{SnapshotMode, SIDECAR_FORMAT_REFERENCE};

    /// The same directory reopened in reference mode.
    fn as_reference(snaps: &SnapshotDir) -> Arc<SnapshotDir> {
        Arc::new(SnapshotDir::open_with_mode(snaps.dir(), "h", SnapshotMode::Reference).unwrap())
    }

    /// A guard that refuses every build: 1 byte free.
    fn refusing_guard(d: &Path, slot: &StoreSlot) -> crate::disk::DiskGuard {
        crate::disk::DiskGuard::new(
            0,
            Arc::new(|_| Some(1)),
            d,
            slot.path(),
            &d.join("raft.redb"),
        )
    }

    /// The critical inverse of #353's test: a reference build writes a few
    /// hundred bytes, so the disk guard (which asks for room for a whole
    /// copy) must never refuse it, or a full volume would stop the log from
    /// being purged again. With a guard that refuses everything, the build
    /// succeeds and writes only the reference.
    #[test]
    fn a_reference_build_succeeds_with_a_refusing_disk_guard() {
        let d = tempfile::tempdir().unwrap();
        let (slot, _) = sm_at(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(3)], NO_FP, &Default::default(), None)
            .unwrap();
        let snaps = Arc::new(
            SnapshotDir::open_with_mode(&d.path().join("snapshots"), "h", SnapshotMode::Reference)
                .unwrap(),
        );
        snaps.set_disk_guard(Some(refusing_guard(d.path(), &slot)));
        let snap = snaps
            .build(&slot)
            .expect("a reference build ignores the guard");
        assert_eq!(snap.meta.last_log_id, Some(log_id(3)));
        assert_eq!(files_in(snaps.dir()), vec!["snap-1-3.ref.meta".to_string()]);
        let st = snaps.build_state();
        assert_eq!((st.started, st.finished, st.failed), (1, 1, 0));
        assert_eq!((snaps.references_built(), snaps.built()), (1, 0));
        // The same guard still refuses an on-demand copy.
        let e = snaps.export_copy(&slot).unwrap_err();
        assert!(graph_proto::error::is_disk_full(&e.to_string()), "{e}");
        assert_eq!(files_in(snaps.dir()), vec!["snap-1-3.ref.meta".to_string()]);
        assert_eq!(snaps.build_state(), st, "an export is not a build");
    }

    /// A reference build writes only `snap-T-I.ref.meta` (kind reference,
    /// format 2, no digest, size 0, the store's marker), the current
    /// snapshot points at its phantom data path, and the next build at a
    /// higher index replaces it; a build at the same index reuses it.
    #[test]
    fn a_reference_build_writes_only_a_ref_meta() {
        let d = tempfile::tempdir().unwrap();
        let (slot, _) = sm_at(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(2)], NO_FP, &Default::default(), None)
            .unwrap();
        let snaps = Arc::new(
            SnapshotDir::open_with_mode(&d.path().join("snapshots"), "h", SnapshotMode::Reference)
                .unwrap(),
        );
        snaps.build(&slot).unwrap();
        assert_eq!(files_in(snaps.dir()), vec!["snap-1-2.ref.meta".to_string()]);
        let (side, path) = snaps.current().unwrap();
        assert_eq!(path, snaps.dir().join("snap-1-2.ref.redb"));
        assert!(!path.exists(), "a phantom path");
        assert_eq!(
            (
                side.kind,
                side.format,
                side.index,
                side.size,
                side.sha256.as_str()
            ),
            (SnapshotMode::Reference, SIDECAR_FORMAT_REFERENCE, 2, 0, "")
        );
        assert_eq!(
            snaps.current_snapshot().unwrap().meta.last_log_id,
            Some(log_id(2))
        );
        snaps.build(&slot).unwrap();
        assert_eq!(snaps.references_built(), 1, "reused at the same index");
        StoreStateMachine::apply_all(&slot, vec![blank(5)], NO_FP, &Default::default(), None)
            .unwrap();
        snaps.build(&slot).unwrap();
        assert_eq!(files_in(snaps.dir()), vec!["snap-1-5.ref.meta".to_string()]);
        assert_eq!(snaps.references_built(), 2);
        // Reopened: still the current snapshot (no data file needed).
        let reopened = as_reference(&snaps);
        assert_eq!(reopened.current().unwrap().0.index, 5);
    }

    /// Moving between modes: a copy on disk, reopened in reference mode,
    /// is outdated; a reference build at the same index (nothing new
    /// applied) wins over it and prunes it. Reopened in copy mode, the
    /// reference is outdated and the next copy build replaces it.
    #[test]
    fn a_reference_at_the_same_index_as_a_copy_wins_and_prunes_it() {
        let d = tempfile::tempdir().unwrap();
        let (slot, copies) = with_snapshot_at_1(d.path());
        let refs = as_reference(&copies);
        let (side, _) = refs.current().unwrap();
        assert_eq!(side.kind, SnapshotMode::Copy);
        assert!(refs.is_outdated(&side), "a copy on a reference node");
        assert!(crate::raft::node::repair_outdated_snapshot(&slot, &refs, ok).unwrap());
        assert_eq!(files_in(refs.dir()), vec!["snap-1-1.ref.meta".to_string()]);
        let (side, _) = refs.current().unwrap();
        assert!(side.is_reference() && !refs.is_outdated(&side));
        assert!(!crate::raft::node::repair_outdated_snapshot(&slot, &refs, ok).unwrap());
        // And back: a copy node rebuilds a copy over the reference.
        let copies = Arc::new(SnapshotDir::open(refs.dir(), "h").unwrap());
        assert!(copies.is_outdated(&copies.current().unwrap().0));
        assert!(crate::raft::node::repair_outdated_snapshot(&slot, &copies, ok).unwrap());
        assert_eq!(
            files_in(copies.dir()),
            vec!["snap-1-1.meta".to_string(), "snap-1-1.redb".to_string()]
        );
    }

    /// At one index, the kind this node makes comes first, whichever was
    /// written last (a crash before the prune leaves both).
    #[test]
    fn at_one_index_the_configured_kind_is_current() {
        let d = tempfile::tempdir().unwrap();
        let (slot, copies) = with_snapshot_at_1(d.path());
        // A reference written beside the copy, as if the prune had not run.
        let ref_meta = {
            let refs = as_reference(&copies);
            let keep = files_in(copies.dir());
            let bytes: Vec<(String, Vec<u8>)> = keep
                .iter()
                .map(|n| (n.clone(), std::fs::read(copies.dir().join(n)).unwrap()))
                .collect();
            refs.build(&slot).unwrap();
            for (n, b) in bytes {
                std::fs::write(copies.dir().join(n), b).unwrap();
            }
            refs.dir().join("snap-1-1.ref.meta")
        };
        assert!(ref_meta.exists());
        assert_eq!(copies.current().unwrap().0.kind, SnapshotMode::Copy);
        assert_eq!(
            as_reference(&copies).current().unwrap().0.kind,
            SnapshotMode::Reference
        );
    }

    /// A crash before a reference's meta is written leaves the previous
    /// pair (here a copy) current and untouched; the next build completes.
    #[test]
    fn a_reference_build_that_crashes_before_its_meta_keeps_the_old_pair() {
        let d = tempfile::tempdir().unwrap();
        let (slot, copies) = with_snapshot_at_1(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(4)], NO_FP, &Default::default(), None)
            .unwrap();
        let refs = as_reference(&copies);
        let before = files_in(refs.dir());
        refs.fail_before_meta
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(refs.build(&slot).is_err());
        assert_eq!(files_in(refs.dir()), before);
        assert_eq!(refs.current().unwrap().0.index, 1);
        assert_eq!(refs.build_state().failed, 1);
        refs.fail_before_meta
            .store(false, std::sync::atomic::Ordering::SeqCst);
        refs.build(&slot).unwrap();
        assert_eq!(files_in(refs.dir()), vec!["snap-1-4.ref.meta".to_string()]);
    }

    /// A sidecar written before ADR 0014 (no `kind`, no `format`) reads as
    /// a format-1 copy; a directory holding a format this binary does not
    /// know is refused at open, in either mode.
    #[test]
    fn old_metas_read_as_copies_and_newer_formats_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let (_slot, snaps) = with_snapshot_at_1(d.path());
        let meta = snaps.dir().join("snap-1-1.meta");
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&meta).unwrap()).unwrap();
        let o = v.as_object_mut().unwrap();
        o.remove("kind");
        o.remove("format");
        std::fs::write(&meta, serde_json::to_string(&v).unwrap()).unwrap();
        let side =
            super::super::snapshot_dir::read_sidecar(&snaps.dir().join("snap-1-1.redb")).unwrap();
        assert_eq!((side.kind, side.format), (SnapshotMode::Copy, 1));
        let reopened = SnapshotDir::open(snaps.dir(), "h").unwrap();
        assert_eq!(reopened.current().unwrap().0.index, 1);

        v.as_object_mut()
            .unwrap()
            .insert("format".into(), serde_json::json!(3));
        std::fs::write(&meta, serde_json::to_string(&v).unwrap()).unwrap();
        for mode in [SnapshotMode::Copy, SnapshotMode::Reference] {
            let e = SnapshotDir::open_with_mode(snaps.dir(), "h", mode)
                .err()
                .expect("refused");
            let msg = e.to_string();
            assert!(msg.contains("format 3") && msg.contains("newer"), "{msg}");
        }
    }

    /// An on-demand copy: a real store file outside the pairs (a temp
    /// name), its sidecar matching its bytes and its own marker; not a
    /// build (no counters, no `on_built`); removed when dropped.
    #[test]
    fn an_on_demand_copy_is_a_verified_temp_file_outside_the_pairs() {
        let d = tempfile::tempdir().unwrap();
        let (slot, _) = sm_at(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(3)], NO_FP, &Default::default(), None)
            .unwrap();
        let snaps = Arc::new(
            SnapshotDir::open_with_mode(&d.path().join("snapshots"), "h", SnapshotMode::Reference)
                .unwrap(),
        );
        snaps.build(&slot).unwrap();
        let told = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let t = Arc::clone(&told);
        snaps.set_on_built(Some(Arc::new(move |_, _| {
            t.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })));
        let st = snaps.build_state();
        let (side, tmp) = snaps.export_copy(&slot).unwrap();
        let path = tmp.path().to_path_buf();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        assert!(
            name.starts_with("snap-export-") && name.ends_with(".tmp"),
            "{name}"
        );
        let (sha, size) = super::super::snapshot_dir::sha256_file(&path).unwrap();
        assert_eq!((side.sha256.clone(), side.size), (sha, size));
        assert_eq!(
            (side.kind, side.format, side.last_log_id),
            (SnapshotMode::Copy, 1, Some(log_id(3)))
        );
        assert_eq!(
            StoreStateMachine::read_applied(&V2Store::open(&path).unwrap())
                .unwrap()
                .0,
            Some(log_id(3))
        );
        assert_eq!(snaps.build_state(), st);
        assert_eq!(
            (
                snaps.built(),
                snaps.exports(),
                told.load(std::sync::atomic::Ordering::SeqCst)
            ),
            (0, 1, 0)
        );
        // Still only the reference is a snapshot; the copy goes on drop.
        assert_eq!(snaps.current().unwrap().0.kind, SnapshotMode::Reference);
        drop(tmp);
        assert!(!path.exists());
        assert_eq!(files_in(snaps.dir()), vec!["snap-1-3.ref.meta".to_string()]);
    }

    /// openraft's builder on a reference node answers the reference (its
    /// meta at the store's marker) and never a copy.
    #[tokio::test]
    async fn the_builder_answers_a_reference_on_a_reference_node() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("g.redb");
        let slot = StoreSlot::open(&db, vec![], None, Duration::from_secs(900)).unwrap();
        let snaps = Arc::new(
            SnapshotDir::open_with_mode(&d.path().join("snapshots"), "h", SnapshotMode::Reference)
                .unwrap(),
        );
        let mut sm = StoreStateMachine::new(Arc::clone(&slot), Arc::clone(&snaps));
        sm.apply(vec![blank(1), blank(2)]).await.unwrap();
        snaps.set_disk_guard(Some(refusing_guard(d.path(), &slot)));
        let mut b = sm.get_snapshot_builder().await;
        let snap = b.build_snapshot().await.unwrap();
        assert_eq!(snap.meta.last_log_id, Some(log_id(2)));
        assert_eq!(files_in(snaps.dir()), vec!["snap-1-2.ref.meta".to_string()]);
        let cur = sm.get_current_snapshot().await.unwrap().unwrap();
        assert_eq!(cur.meta.last_log_id, Some(log_id(2)));
    }

    /// Issue #377: a reference below the purge point is set aside like a
    /// copy (its meta renamed `stale-*`, kept); one at the purge point stays.
    #[test]
    fn a_reference_below_the_purge_point_is_set_aside() {
        let d = tempfile::tempdir().unwrap();
        let (slot, _) = sm_at(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(1)], NO_FP, &Default::default(), None)
            .unwrap();
        let refs =
            SnapshotDir::open_with_mode(&d.path().join("snapshots"), "h", SnapshotMode::Reference)
                .unwrap();
        refs.build(&slot).unwrap();
        assert!(refs.set_aside_below(1).unwrap().is_empty());
        assert!(refs.current().is_some());
        let moved = refs.set_aside_below(2).unwrap();
        assert_eq!(moved.len(), 1, "{moved:?}");
        assert!(refs.current().is_none());
        assert_eq!(
            files_in(refs.dir()),
            vec!["stale-snap-1-1.ref.meta".to_string()]
        );
    }

    /// Issue #377: a crash between `set_aside_below`'s two renames (the meta
    /// moved, the data not yet) leaves no visible pair, and the orphan
    /// `snap-*.redb` is pruned by the next build while `stale-*.meta` stays.
    /// Meta first is what makes this safe: a pair is only found through its
    /// meta, so a half-moved pair can never be opened.
    #[test]
    fn a_crash_between_the_set_aside_renames_leaves_no_half_pair() {
        let d = tempfile::tempdir().unwrap();
        let (slot, _) = sm_at(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(1)], NO_FP, &Default::default(), None)
            .unwrap();
        let snaps = SnapshotDir::open(&d.path().join("snapshots"), "h").unwrap();
        snaps.build(&slot).unwrap();
        let (_, data) = snaps.current().unwrap();
        // The crash: only the first rename (the meta) happened.
        let meta = crate::raft::snapshot_dir::meta_path_of(&data);
        let stale_meta = snaps.dir().join(format!(
            "stale-{}",
            meta.file_name().unwrap().to_string_lossy()
        ));
        std::fs::rename(&meta, &stale_meta).unwrap();
        assert!(snaps.current().is_none());
        // A restart sets nothing aside: there is no visible pair left.
        assert!(snaps.set_aside_below(u64::MAX).unwrap().is_empty());
        assert_eq!(
            files_in(snaps.dir()),
            vec![
                "snap-1-1.redb".to_string(),
                "stale-snap-1-1.meta".to_string()
            ]
        );
        // The next build prunes the orphan data file and keeps stale-*.
        StoreStateMachine::apply_all(&slot, vec![blank(2)], NO_FP, &Default::default(), None)
            .unwrap();
        snaps.build(&slot).unwrap();
        assert_eq!(
            files_in(snaps.dir()),
            vec![
                "snap-1-2.meta".to_string(),
                "snap-1-2.redb".to_string(),
                "stale-snap-1-1.meta".to_string()
            ]
        );
    }

    /// `--restore` refuses a reference's meta and a newer sidecar format.
    #[test]
    fn restore_refuses_a_reference_and_a_newer_format() {
        let d = tempfile::tempdir().unwrap();
        let (slot, _) = sm_at(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(1)], NO_FP, &Default::default(), None)
            .unwrap();
        let refs = Arc::new(
            SnapshotDir::open_with_mode(&d.path().join("snapshots"), "h", SnapshotMode::Reference)
                .unwrap(),
        );
        refs.build(&slot).unwrap();
        let (mut side, _) = refs.current().unwrap();
        let checks = crate::backup::restore::RestoreChecks {
            extractors_hash: "h".into(),
            allow_extractor_mismatch: false,
            min_free_disk: 0,
            probe: None,
        };
        let e = crate::backup::restore::check_versions(&side, &checks).unwrap_err();
        assert!(e.to_string().contains("reference"), "{e}");
        side.kind = SnapshotMode::Copy;
        side.format = 9;
        let e = crate::backup::restore::check_versions(&side, &checks).unwrap_err();
        assert!(e.to_string().contains("format 9"), "{e}");
    }
    /// The store older than its log: the full refusal, both for a reference
    /// above the marker and for a log purged past it with no snapshot left
    /// (the snapshots directory removed too); a store at or above both
    /// starts.
    #[test]
    fn a_store_behind_its_reference_or_purged_log_is_refused_in_full() {
        use crate::raft::node::{behind_store_message, check_reference_behind_store};
        let d = tempfile::tempdir().unwrap();
        let (slot, _) = sm_at(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(2)], NO_FP, &Default::default(), None)
            .unwrap();
        let log = RedbLogStore::open(&d.path().join("raft.redb")).unwrap();
        let refs = Arc::new(
            SnapshotDir::open_with_mode(&d.path().join("snapshots"), "h", SnapshotMode::Reference)
                .unwrap(),
        );
        check_reference_behind_store(&slot, &refs, &log, true).unwrap();
        // A reference at 6 (written by a store that is now gone).
        let ahead = d.path().join("ahead");
        std::fs::create_dir_all(&ahead).unwrap();
        let (aslot, _) = sm_at(&ahead);
        StoreStateMachine::apply_all(&aslot, vec![blank(6)], NO_FP, &Default::default(), None)
            .unwrap();
        refs.build(&aslot).unwrap();
        let e = check_reference_behind_store(&slot, &refs, &log, true).unwrap_err();
        let meta = refs.dir().join("snap-1-6.ref.meta");
        let want = behind_store_message(
            slot.path(),
            2,
            &format!(
                "the reference snapshot `{}` says it holds everything up to 6",
                meta.display()
            ),
            true,
        );
        assert!(matches!(&e, StoreError::Rejected(m) if *m == want), "{e:?}");
        assert!(!want.contains("  "), "{want}");
        // No snapshot, a log purged up to 5.
        std::fs::remove_file(&meta).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut l = log.clone();
        rt.block_on(openraft::storage::RaftLogStorage::purge(&mut l, log_id(5)))
            .unwrap();
        let e = check_reference_behind_store(&slot, &refs, &log, true).unwrap_err();
        let want = behind_store_message(
            slot.path(),
            2,
            "the Raft log was purged up to index 5",
            true,
        );
        assert!(matches!(&e, StoreError::Rejected(m) if *m == want), "{e:?}");
        // A --data-dir member is never told to delete its log (its vote and
        // membership), nor to put it back to an older copy (#483).
        let e = check_reference_behind_store(&slot, &refs, &log, false).unwrap_err();
        let want = behind_store_message(
            slot.path(),
            2,
            "the Raft log was purged up to index 5",
            false,
        );
        assert!(matches!(&e, StoreError::Rejected(m) if *m == want), "{e:?}");
        assert!(
            want.ends_with(
                "Do not delete raft.redb: it holds this member's vote and membership. If the \
                 cluster has other nodes, remove this one from it (`cluster remove`), clear its \
                 data directory and join it again (`serve --join`); never put back an older copy \
                 of the directory or of a file in it. If this is the only node, restore a backup \
                 into an empty data directory (`serve --bootstrap --restore`)"
            ),
            "{want}"
        );
        assert!(!want.contains("  "), "{want}");
        StoreStateMachine::apply_all(&slot, vec![blank(5)], NO_FP, &Default::default(), None)
            .unwrap();
        check_reference_behind_store(&slot, &refs, &log, true).unwrap();
    }

    /// The on-demand copy is single-flight: callers arriving while it is
    /// made share it; a later caller reuses the kept copy while nothing was
    /// applied, and a new write makes the next caller export again; the
    /// file goes once its holders are gone and the keep ran out. While an
    /// export runs, the disk guard counts what it has still to write.
    #[test]
    fn on_demand_copies_are_single_flight_and_kept_briefly() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let d = tempfile::tempdir().unwrap();
        let (slot, _) = sm_at(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(3)], NO_FP, &Default::default(), None)
            .unwrap();
        let snaps = Arc::new(
            SnapshotDir::open_with_mode(&d.path().join("snapshots"), "h", SnapshotMode::Reference)
                .unwrap(),
        );
        let free = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
        let f = Arc::clone(&free);
        let guard = crate::disk::DiskGuard::new(
            0,
            Arc::new(move |_| Some(f.load(Ordering::SeqCst))),
            d.path(),
            slot.path(),
            &d.path().join("raft.redb"),
        );
        snaps.set_disk_guard(Some(guard.clone()));
        snaps.set_export_keep(Duration::from_millis(200));
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let reserved_inside = Arc::new(std::sync::atomic::AtomicU64::new(0));
        {
            let (e, r, g, ri) = (
                Arc::clone(&entered),
                Arc::clone(&release),
                guard.clone(),
                Arc::clone(&reserved_inside),
            );
            snaps.set_export_hook(Some(Arc::new(move |_| {
                ri.store(g.reservations() as u64, Ordering::SeqCst);
                e.store(true, Ordering::SeqCst);
                while !r.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            })));
        }
        let callers: Vec<_> = (0..3)
            .map(|_| {
                let (snaps, slot) = (Arc::clone(&snaps), Arc::clone(&slot));
                std::thread::spawn(move || snaps.export_copy_shared(&slot).unwrap())
            })
            .collect();
        while !entered.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        release.store(true, Ordering::SeqCst);
        let copies: Vec<_> = callers.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(snaps.exports(), 1, "one export for three callers");
        assert!(copies
            .iter()
            .all(|c| c.file.path() == copies[0].file.path()));
        assert_eq!(
            reserved_inside.load(Ordering::SeqCst),
            1,
            "counted while written"
        );
        assert_eq!(guard.reservations(), 0, "released once written");
        let path = copies[0].file.path().to_path_buf();
        drop(copies);
        // Kept: a later caller reuses it.
        let again = snaps.export_copy_shared(&slot).unwrap();
        assert_eq!((snaps.exports(), again.file.path()), (1, path.as_path()));
        drop(again);
        // A new write: the next caller exports again.
        StoreStateMachine::apply_all(&slot, vec![blank(4)], NO_FP, &Default::default(), None)
            .unwrap();
        let newer = snaps.export_copy_shared(&slot).unwrap();
        assert_eq!(snaps.exports(), 2);
        assert_eq!(newer.side.last_log_id, Some(log_id(4)));
        assert!(!path.exists(), "the stale copy went with its last holder");
        let newer_path = newer.file.path().to_path_buf();
        drop(newer);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while newer_path.exists() {
            assert!(std::time::Instant::now() < deadline, "the keep ran out");
            std::thread::sleep(Duration::from_millis(20));
        }
        // A refused export answers every caller with the disk-full error.
        free.store(1, Ordering::SeqCst);
        let e = snaps.export_copy_shared(&slot).unwrap_err();
        assert!(graph_proto::error::is_disk_full(&e.to_string()), "{e}");
    }

    /// An export that panics (here its hook) still ends: a caller waiting
    /// for it gets an error instead of waiting forever, the next caller
    /// exports again, and the panicked export's temp file is removed.
    #[test]
    fn a_panicking_export_does_not_wedge_later_copies() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let d = tempfile::tempdir().unwrap();
        let (slot, _) = sm_at(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(3)], NO_FP, &Default::default(), None)
            .unwrap();
        let snaps = Arc::new(
            SnapshotDir::open_with_mode(&d.path().join("snapshots"), "h", SnapshotMode::Reference)
                .unwrap(),
        );
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        {
            let (e, r) = (Arc::clone(&entered), Arc::clone(&release));
            snaps.set_export_hook(Some(Arc::new(move |_| {
                e.store(true, Ordering::SeqCst);
                while !r.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                panic!("injected export panic");
            })));
        }
        let first = {
            let (snaps, slot) = (Arc::clone(&snaps), Arc::clone(&slot));
            std::thread::spawn(move || snaps.export_copy_shared(&slot).map(|_| ()))
        };
        while !entered.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let waiter = {
            let (snaps, slot) = (Arc::clone(&snaps), Arc::clone(&slot));
            std::thread::spawn(move || snaps.export_copy_shared(&slot).map(|_| ()))
        };
        std::thread::sleep(Duration::from_millis(100));
        release.store(true, Ordering::SeqCst);
        assert!(first.join().is_err(), "the export panicked");
        let w = waiter.join().expect("the waiter did not panic");
        let e = w.expect_err("the waiter gets the failure").to_string();
        assert!(e.contains("panicked"), "{e}");
        snaps.set_export_hook(None);
        let copy = snaps
            .export_copy_shared(&slot)
            .expect("the next caller exports");
        assert_eq!(snaps.exports(), 1);
        let left: Vec<String> = files_in(snaps.dir())
            .into_iter()
            .filter(|f| f.starts_with("snap-export-"))
            .collect();
        assert_eq!(left.len(), 1, "only the new copy: {left:?}");
        drop(copy);
    }

    /// A build hook standing for a long, cooperative export (issue #337):
    /// it signals once it is running, then waits (at most a minute) until
    /// the build is asked to stop.
    fn parked_until_cancelled(snaps: &Arc<SnapshotDir>) -> std::sync::mpsc::Receiver<()> {
        parked_until_cancelled_signalled(snaps).0
    }

    /// [`parked_until_cancelled`], also signalling (second receiver) once
    /// the parked build has seen its cancellation. Issue #417: a test must
    /// wait on this rather than poll `cancel_requested()`, which is true
    /// only between the cancel and the build ending; a test thread
    /// descheduled for longer than that window would never see it.
    fn parked_until_cancelled_signalled(
        snaps: &Arc<SnapshotDir>,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Receiver<()>) {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (cancelled_tx, cancelled_rx) = std::sync::mpsc::channel::<()>();
        let tx = std::sync::Mutex::new(Some(tx));
        let cancelled_tx = std::sync::Mutex::new(Some(cancelled_tx));
        let weak = Arc::downgrade(snaps);
        snaps.set_build_hook(Some(Arc::new(move |_: &Path| {
            if let Some(tx) = tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let until = std::time::Instant::now() + Duration::from_secs(60);
            while std::time::Instant::now() < until {
                if weak.upgrade().is_some_and(|s| s.cancel_requested()) {
                    if let Some(tx) = cancelled_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        })));
        (rx, cancelled_rx)
    }

    /// Issue #337: a snapshot install arriving while a build copies the
    /// store cancels the build instead of waiting for the rest of the copy
    /// (#342: the counters stay consistent and nothing deadlocks). The
    /// build ends `Cancelled` (counted apart, not as a failure), its temp
    /// file is gone, the install lands, and builds work again afterwards.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_install_cancels_a_running_build() {
        let d = tempfile::tempdir().unwrap();
        let (slot, mut sm) = sm_at(d.path());
        sm.apply(vec![blank(1)]).await.unwrap();
        let snaps = Arc::clone(&sm.snapshots);
        let entered = parked_until_cancelled(&snaps);
        let build = {
            let (snaps, slot) = (Arc::clone(&snaps), Arc::clone(&slot));
            std::thread::spawn(move || snaps.build(&slot).map(|s| s.meta.last_log_id))
        };
        entered
            .recv_timeout(Duration::from_secs(30))
            .expect("the build is copying");
        assert!(snaps.build_progress().is_some(), "progress is exposed");
        let incoming = snaps.incoming_path();
        marked_file(&incoming, 5);
        let t = std::time::Instant::now();
        sm.install_snapshot(&meta_at(5), Box::new(SnapshotFile { path: incoming }))
            .await
            .unwrap();
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "the install waited {:?}",
            t.elapsed()
        );
        let r = build.join().unwrap();
        assert!(matches!(r, Err(StoreError::Cancelled(_))), "{r:?}");
        let st = snaps.build_state();
        assert_eq!(
            (
                st.started,
                st.finished,
                st.cancelled,
                st.failed,
                st.consecutive_failures
            ),
            (1, 1, 1, 0, 0),
            "{st:?}"
        );
        assert!(snaps.build_progress().is_none(), "no build is copying");
        assert!(
            files_in(snaps.dir()).iter().all(|f| !f.ends_with(".tmp")),
            "{:?}",
            files_in(snaps.dir())
        );
        assert_eq!(snaps.current().unwrap().0.index, 5);
        assert_eq!(
            slot.with_store(|s| s.raft_marker()).unwrap().unwrap().index,
            5
        );
        // Builds work again.
        snaps.set_build_hook(None);
        sm.apply(vec![blank(6)]).await.unwrap();
        let snap = snaps.build(&slot).unwrap();
        assert_eq!(snap.meta.last_log_id, Some(log_id(6)));
    }

    /// Issue #336: a build parked mid-export holds no slot lock. While it
    /// runs, client reads and Raft apply go ahead at once; a compact (here
    /// forced, as `vacuum --compact --force-compact` is) does not wait for
    /// the copy but cancels the build and goes ahead within seconds, and
    /// reads issued once it has cancelled the build (it then holds the
    /// write lock until the build lets go) answer promptly. The build ends
    /// cancelled (not failed), leaves no temp file, and builds work again.
    /// (Before #336 the compact waited for the whole build, a minute here,
    /// and every read queued behind the waiting compact.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_parked_build_blocks_neither_reads_nor_a_compact() {
        let d = tempfile::tempdir().unwrap();
        let (slot, mut sm) = sm_at(d.path());
        sm.apply(vec![blank(1)]).await.unwrap();
        let snaps = Arc::clone(&sm.snapshots);
        let (entered, cancelled) = parked_until_cancelled_signalled(&snaps);
        let build = {
            let (snaps, slot) = (Arc::clone(&snaps), Arc::clone(&slot));
            std::thread::spawn(move || snaps.build(&slot).map(|s| s.meta.last_log_id))
        };
        entered
            .recv_timeout(Duration::from_secs(30))
            .expect("the build is copying");
        assert_eq!(slot.exports_running(), 1, "the build holds an export lease");
        let read = |slot: &StoreSlot| {
            let t = std::time::Instant::now();
            slot.with_store_read(|s| {
                graph_store::StoreRead::count_nodes(s, graph_core::NodeKind::File)
            })
            .unwrap();
            t.elapsed()
        };
        assert!(read(&slot) < Duration::from_secs(2));
        let t = std::time::Instant::now();
        sm.apply(vec![blank(2)]).await.unwrap();
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());

        let t = std::time::Instant::now();
        let compact = {
            let slot = Arc::clone(&slot);
            std::thread::spawn(move || slot.compact())
        };
        // Once the compact holds the write lock and has cancelled the build
        // (before #336 it waited for the lock instead and never got here),
        // reads queue behind it only until the build lets go.
        // Issue #417: wait for the build itself to report the cancel (it
        // may end, clearing `cancel_requested()`, before a poll here runs).
        cancelled
            .recv_timeout(Duration::from_secs(20))
            .expect("the compact never cancelled the build");
        for _ in 0..5 {
            let took = read(&slot);
            assert!(took < Duration::from_secs(5), "a read took {took:?}");
        }
        let st = compact.join().unwrap().unwrap();
        assert!(st.forced && !st.skipped, "{st:?}");
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "the compact waited {:?}",
            t.elapsed()
        );
        let r = build.join().unwrap();
        assert!(matches!(r, Err(StoreError::Cancelled(_))), "{r:?}");
        let st = snaps.build_state();
        assert_eq!(
            (
                st.started,
                st.finished,
                st.cancelled,
                st.failed,
                st.consecutive_failures
            ),
            (1, 1, 1, 0, 0),
            "{st:?}"
        );
        assert_eq!(slot.exports_running(), 0);
        assert!(
            files_in(snaps.dir()).iter().all(|f| !f.ends_with(".tmp")),
            "{:?}",
            files_in(snaps.dir())
        );
        assert_eq!(
            slot.with_store(|s| s.raft_marker()).unwrap().unwrap().index,
            2
        );
        // Builds work again, at the compacted store's marker.
        snaps.set_build_hook(None);
        let snap = snaps.build(&slot).unwrap();
        assert_eq!(snap.meta.last_log_id, Some(log_id(2)));
    }

    /// Issue #337: while an install runs a build starts cancelled (it would
    /// only hold the install back), and once the node shuts down every
    /// build does; neither writes a file or counts as a failure.
    #[test]
    fn builds_during_an_install_or_after_shutdown_start_cancelled() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(2)], NO_FP, &Default::default(), None)
            .unwrap();
        let before = files_in(snaps.dir());
        {
            let _installing = snaps.begin_install();
            let e = snaps.build(&slot).unwrap_err();
            assert!(matches!(e, StoreError::Cancelled(_)), "{e:?}");
            assert_eq!(files_in(snaps.dir()), before);
        }
        // The install is over: a build goes ahead.
        assert_eq!(
            snaps.build(&slot).unwrap().meta.last_log_id,
            Some(log_id(2))
        );
        StoreStateMachine::apply_all(&slot, vec![blank(3)], NO_FP, &Default::default(), None)
            .unwrap();
        snaps.shut_down();
        let before = files_in(snaps.dir());
        for _ in 0..2 {
            let e = snaps.build(&slot).unwrap_err();
            assert!(matches!(e, StoreError::Cancelled(_)), "{e:?}");
        }
        assert_eq!(files_in(snaps.dir()), before);
        let st = snaps.build_state();
        assert_eq!(
            (st.cancelled, st.failed, st.consecutive_failures),
            (3, 0, 0)
        );
        assert_eq!(st.started, st.finished);
    }

    /// Issue #366: start a compact through `run_compact` that parks on its
    /// first progress report until its token is cancelled (at most 60 s,
    /// standing for a compact that takes hours), and wait until it copies.
    fn parked_compact(
        slot: &Arc<StoreSlot>,
        snaps: &Arc<SnapshotDir>,
    ) -> std::thread::JoinHandle<Result<graph_store::CompactStats, StoreError>> {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let tx = std::sync::Mutex::new(Some(tx));
        snaps.set_compact_hook(Some(Arc::new(move |token: &graph_store::CancelToken| {
            if let Some(tx) = tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            while !token.is_cancelled() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        })));
        let compact = {
            let (slot, snaps) = (Arc::clone(slot), Arc::clone(snaps));
            std::thread::spawn(move || {
                snaps.run_compact(slot.path(), |cancel, progress| {
                    slot.compact_with_cancellable(0, true, cancel, progress)
                })
            })
        };
        rx.recv_timeout(Duration::from_secs(30))
            .expect("the compact is copying");
        compact
    }

    /// The compact temp files next to the store (`<db>.compact-*.tmp`).
    fn compact_temps(slot: &StoreSlot) -> Vec<String> {
        files_in(slot.path().parent().unwrap())
            .into_iter()
            .filter(|f| f.contains("compact-"))
            .collect()
    }

    /// Issue #366: the node's shutdown cancels a running compact, which
    /// held the slot's write lock: closing the store is prompt instead of
    /// waiting out the compact, the compact's caller is told the server is
    /// shutting down, its temp copy is removed and the store reopens intact.
    /// A compact asked for after shutdown never starts.
    #[test]
    fn shutdown_cancels_a_running_compact() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(2)], NO_FP, &Default::default(), None)
            .unwrap();
        let compact = parked_compact(&slot, &snaps);
        let p = snaps
            .compact_progress()
            .expect("the compact shows progress");
        assert!(p.export.tables_total > 0, "{p:?}");
        assert!(snaps.build_progress().is_none(), "a compact is not a build");
        let t = std::time::Instant::now();
        snaps.shut_down();
        slot.close();
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "the close waited {:?} for the compact",
            t.elapsed()
        );
        let r = compact.join().unwrap();
        assert!(
            matches!(&r, Err(StoreError::Cancelled(m)) if m.contains("shutting down")),
            "{r:?}"
        );
        assert!(snaps.compact_progress().is_none());
        assert_eq!(compact_temps(&slot), Vec::<String>::new(), "temp removed");
        let path = slot.path().to_path_buf();
        drop(slot);
        let s = V2Store::open(&path).unwrap();
        assert_eq!(s.raft_marker().unwrap().unwrap().index, 2, "store intact");
        drop(s);
        let slot = StoreSlot::open(&path, vec![], None, Duration::from_secs(900)).unwrap();
        let r = snaps.run_compact(slot.path(), |c, p| {
            slot.compact_with_cancellable(0, true, c, p)
        });
        assert!(
            matches!(&r, Err(StoreError::Cancelled(m)) if m.contains("not started")),
            "{r:?}"
        );
    }

    /// Issue #366: a snapshot install cancels a running compact instead of
    /// waiting for it behind the slot's write lock (the installed snapshot
    /// replaces the store, so the compact's work would be lost anyway). The
    /// install lands promptly, the compact's caller is told why, and no
    /// temp copy is left. Once the install is over a compact runs.
    #[test]
    fn an_install_cancels_a_running_compact() {
        let d = tempfile::tempdir().unwrap();
        let (slot, snaps) = with_snapshot_at_1(d.path());
        let src = d.path().join("incoming.redb");
        StoreStateMachine::apply_all(&slot, vec![blank(2)], NO_FP, &Default::default(), None)
            .unwrap();
        slot.with_store(|s| s.export_snapshot(&src)).unwrap();
        StoreStateMachine::apply_all(&slot, vec![blank(3)], NO_FP, &Default::default(), None)
            .unwrap();
        let compact = parked_compact(&slot, &snaps);
        // A snapshot that fails validation (its marker is not the meta's)
        // is refused without touching the compact.
        let r = snaps.install_cancelling(
            slot.path(),
            &meta_at(5),
            &SnapshotFile { path: src.clone() },
            |staged| slot.install_snapshot(staged),
        );
        assert!(r.is_err(), "{r:?}");
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !compact.is_finished(),
            "a refused install cancelled the compact"
        );
        assert!(snaps.compact_progress().is_some());
        let t = std::time::Instant::now();
        snaps
            .install_cancelling(
                slot.path(),
                &meta_at(2),
                &SnapshotFile { path: src.clone() },
                |staged| slot.install_snapshot(staged),
            )
            .unwrap();
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "the install waited {:?} for the compact",
            t.elapsed()
        );
        let r = compact.join().unwrap();
        assert!(
            matches!(&r, Err(StoreError::Cancelled(m)) if m.contains("snapshot install")),
            "{r:?}"
        );
        assert_eq!(compact_temps(&slot), Vec::<String>::new(), "temp removed");
        assert_eq!(
            slot.with_store(|s| s.raft_marker()).unwrap().unwrap().index,
            2,
            "the installed snapshot"
        );
        snaps.set_compact_hook(None);
        let st = snaps
            .run_compact(slot.path(), |c, p| {
                slot.compact_with_cancellable(0, true, c, p)
            })
            .unwrap();
        assert!(!st.skipped, "{st:?}");
        assert!(snaps.compact_progress().is_none());
    }

    /// Issue #337 with ADR 0014: the node's shutdown cancels an on-demand
    /// copy in flight. The exporter and every waiter get the cancelled
    /// error, the copy's temp file is removed, and the single-flight is not
    /// wedged (a later call answers at once). Reference builds are not
    /// cancellable work: one still succeeds during an install and after
    /// shutdown.
    #[test]
    fn shutdown_cancels_an_on_demand_copy_and_spares_reference_builds() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let d = tempfile::tempdir().unwrap();
        let (slot, _) = sm_at(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(3)], NO_FP, &Default::default(), None)
            .unwrap();
        let snaps = Arc::new(
            SnapshotDir::open_with_mode(&d.path().join("snapshots"), "h", SnapshotMode::Reference)
                .unwrap(),
        );
        {
            let _installing = snaps.begin_install();
            snaps
                .build(&slot)
                .expect("a reference build during an install");
        }
        let entered = Arc::new(AtomicBool::new(false));
        {
            let (e, weak) = (Arc::clone(&entered), Arc::downgrade(&snaps));
            snaps.set_export_hook(Some(Arc::new(move |_: &Path| {
                e.store(true, Ordering::SeqCst);
                let deadline = std::time::Instant::now() + Duration::from_secs(60);
                while weak.upgrade().is_some_and(|s| !s.cancel_requested())
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            })));
        }
        let spawn = || {
            let (snaps, slot) = (Arc::clone(&snaps), Arc::clone(&slot));
            std::thread::spawn(move || snaps.export_copy_shared(&slot).map(|_| ()))
        };
        let exporter = spawn();
        while !entered.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let waiter = spawn();
        std::thread::sleep(Duration::from_millis(100));
        snaps.shut_down();
        for t in [exporter, waiter] {
            let r = t.join().unwrap();
            assert!(
                matches!(&r, Err(StoreError::Cancelled(m)) if m.contains("shutting down")),
                "{r:?}"
            );
        }
        let left: Vec<String> = files_in(snaps.dir())
            .into_iter()
            .filter(|f| f.starts_with("snap-export-"))
            .collect();
        assert!(left.is_empty(), "the copy was removed: {left:?}");
        assert_eq!(snaps.exports(), 0);
        let started = std::time::Instant::now();
        let r = snaps.export_copy_shared(&slot);
        assert!(matches!(r, Err(StoreError::Cancelled(_))), "{r:?}");
        assert!(started.elapsed() < Duration::from_secs(5), "not wedged");
        assert_eq!(snaps.build_state().cancelled, 0, "an export is not a build");
        StoreStateMachine::apply_all(&slot, vec![blank(4)], NO_FP, &Default::default(), None)
            .unwrap();
        let snap = snaps
            .build(&slot)
            .expect("a reference build after shutdown");
        assert_eq!(snap.meta.last_log_id, Some(log_id(4)));
    }

    /// Shutdown drops a kept on-demand copy: once its holder lets go the
    /// file is gone (not left for the keep's ten minutes), and a later call
    /// is answered cancelled rather than handed the kept copy.
    #[test]
    fn shutdown_drops_a_kept_on_demand_copy() {
        let d = tempfile::tempdir().unwrap();
        let (slot, _) = sm_at(d.path());
        StoreStateMachine::apply_all(&slot, vec![blank(3)], NO_FP, &Default::default(), None)
            .unwrap();
        let snaps = Arc::new(
            SnapshotDir::open_with_mode(&d.path().join("snapshots"), "h", SnapshotMode::Reference)
                .unwrap(),
        );
        snaps.set_export_keep(Duration::from_secs(600));
        let copy = snaps.export_copy_shared(&slot).unwrap();
        let path = copy.file.path().to_path_buf();
        snaps.shut_down();
        assert!(path.exists(), "its holder still has it");
        drop(copy);
        assert!(!path.exists(), "not kept past shutdown");
        let exports = |snaps: &SnapshotDir| -> Vec<String> {
            files_in(snaps.dir())
                .into_iter()
                .filter(|f| f.starts_with("snap-export-"))
                .collect()
        };
        assert!(exports(&snaps).is_empty());
        let r = snaps.export_copy_shared(&slot);
        assert!(
            matches!(&r, Err(StoreError::Cancelled(m)) if m.contains("shutting down")),
            "{:?}",
            r.map(|_| ())
        );
        assert!(exports(&snaps).is_empty());
        assert_eq!(snaps.exports(), 1);
    }
}
