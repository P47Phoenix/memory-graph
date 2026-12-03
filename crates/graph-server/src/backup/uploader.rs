//! [`Backup`]: the uploader (ADR 0006 E2, E7, E9 and the failure modes).
//!
//! A snapshot build hands it a job ([`Backup::snapshot_built`]) and returns
//! at once. One worker thread uploads one snapshot at a time; a job that
//! arrives while one is queued replaces it (the newer snapshot supersedes
//! the older), so a slow or failing sink costs at most one upload's worth of
//! work and never holds up a build or a purge. Each upload streams the data
//! object from an open handle on the snapshot (see the module docs of
//! [`super`] for why not a copy), checks the bytes read against the
//! sidecar, then writes the `.meta` (the commit), then applies retention.
use super::{parse_stem, BackupConfig, BackupOn, BackupSink, ObjectInfo, UPLOAD_RETRIES};
use crate::paths::ClusterIdentity;
use crate::raft::snapshot_dir::{hex, SnapshotSidecar, TempFile};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

/// Whether this node is the leader right now.
pub type IsLeader = Box<dyn Fn() -> bool + Send + Sync>;

/// What `cluster status` and `/metrics` report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackupStats {
    /// Log index of the last snapshot committed to the sink (0: none yet).
    pub last_index: u64,
    /// Unix seconds of that commit (0: none yet).
    pub last_success_unix: u64,
    /// Uploads that failed after every retry.
    pub failures_total: u64,
    /// Bytes written to the sink (data and `.meta`), successful uploads.
    pub bytes_total: u64,
    /// Snapshots committed since start.
    pub uploads_total: u64,
    /// The last failure's message; cleared by the next success.
    pub last_error: String,
}

/// A committed backup, as [`Backup::upload_now`] reports it.
#[derive(Debug, Clone)]
pub struct Uploaded {
    /// The data object's key in the sink (`<cluster_id>/snap-T-I.redb`).
    pub key: String,
    /// Its restorable URL ([`BackupSink::url_of`]).
    pub url: String,
    pub side: SnapshotSidecar,
}

/// Why an on-demand upload ([`Backup::upload_now`]) did not commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadError {
    /// A newer snapshot replaced the file before the upload opened it:
    /// upload the current snapshot instead.
    Replaced(String),
    /// This node has no cluster id to key the backup by yet.
    NoClusterId,
    /// The uploader stopped (the server is shutting down).
    Stopped,
    /// The upload failed (after its retries).
    Failed(String),
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Replaced(m) | Self::Failed(m) => f.write_str(m),
            Self::NoClusterId => f.write_str("this node has no cluster id yet"),
            Self::Stopped => f.write_str("the server is shutting down"),
        }
    }
}

/// The answer [`Backup::upload_now`] hands back.
pub type UploadResult = Result<Uploaded, UploadError>;

/// Who waits for a job's outcome (`cluster snapshot --upload`).
type Waiter = tokio::sync::oneshot::Sender<UploadResult>;

struct Job {
    side: SnapshotSidecar,
    path: PathBuf,
    waiters: Vec<Waiter>,
    /// An on-demand copy this job owns (ADR 0014, a reference node's
    /// `cluster snapshot --upload`): removed when the job is dropped,
    /// whether it committed, failed, was superseded or stopped.
    owned: Option<Arc<TempFile>>,
}

/// How one job ended, for its waiters.
enum JobEnd {
    /// Committed now, or already committed before.
    Done(Box<Uploaded>),
    /// Failed (after the retries), or skipped for a reason that is not a
    /// commit.
    Failed(UploadError),
    /// A newer snapshot (or a stop) replaced it: its waiters move on.
    Superseded,
}

#[derive(Default)]
struct Queue {
    pending: Option<Job>,
    busy: bool,
    stop: bool,
}

struct Inner {
    cfg: BackupConfig,
    sink: Arc<dyn BackupSink>,
    identity: Arc<ClusterIdentity>,
    is_leader: OnceLock<IsLeader>,
    queue: Mutex<Queue>,
    cv: Condvar,
    stats: Mutex<BackupStats>,
    /// The failing sweep of unfinished uploads was logged at warn once.
    sweep_warned: std::sync::atomic::AtomicBool,
}

/// The uploader of one server; cheap to clone.
#[derive(Clone)]
pub struct Backup {
    inner: Arc<Inner>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Backup {
    /// Open the sink and start the worker thread.
    pub fn start(cfg: BackupConfig, identity: Arc<ClusterIdentity>) -> Result<Self, String> {
        let sink = cfg.open_sink()?;
        let inner = Arc::new(Inner {
            cfg,
            sink,
            identity,
            is_leader: OnceLock::new(),
            queue: Mutex::new(Queue::default()),
            cv: Condvar::new(),
            stats: Mutex::new(BackupStats::default()),
            sweep_warned: Default::default(),
        });
        let worker = Arc::clone(&inner);
        std::thread::Builder::new()
            .name("backup-upload".into())
            .spawn(move || worker.run())
            .map_err(|e| format!("starting the backup thread: {e}"))?;
        tracing::info!(
            sink = %inner.sink.describe(),
            on = %inner.cfg.on,
            keep = inner.cfg.keep,
            "snapshot backups enabled"
        );
        Ok(Self { inner })
    }

    /// Tell it how to know whether this node leads (set once the Raft node
    /// runs; builds before that are not uploaded under `--backup-on
    /// leader`).
    pub fn set_is_leader(&self, f: IsLeader) {
        let _ = self.inner.is_leader.set(f);
    }

    pub fn on(&self) -> BackupOn {
        self.inner.cfg.on
    }

    pub fn sink(&self) -> &Arc<dyn BackupSink> {
        &self.inner.sink
    }

    pub fn stats(&self) -> BackupStats {
        lock(&self.inner.stats).clone()
    }

    /// Count a backup that failed before it reached the uploader (an
    /// on-demand copy that could not be made, ADR 0014), so `cluster
    /// status` and `/metrics` show it like a failed upload.
    pub fn record_failure(&self, msg: String) {
        let mut s = lock(&self.inner.stats);
        s.failures_total += 1;
        s.last_error = msg;
    }

    /// A snapshot build completed (called on the build's thread): queue it
    /// if this node uploads, replacing any queued one. Never blocks.
    pub fn snapshot_built(&self, side: &SnapshotSidecar, path: &Path) {
        let i = &self.inner;
        let upload = match i.cfg.on {
            BackupOn::None => false,
            BackupOn::All => true,
            BackupOn::Leader => i.is_leader.get().is_some_and(|f| f()),
        };
        if !upload {
            return;
        }
        if side.is_reference() {
            // Never reached (references are not reported as builds), and
            // never queued: there is no file, and the upload would count as
            // replaced, so backups would silently stop (ADR 0014).
            tracing::error!(
                index = side.index,
                "backup: a reference snapshot has no data to upload; not queued"
            );
            return;
        }
        let _ = self.enqueue(side, path, None, None);
    }

    /// Queue `side` (replacing a queued job, whose waiters then wait for
    /// this one); once stopped, the waiter comes back.
    /// An owned copy (`owned`) goes with the job, and is removed if the job
    /// is not queued (stopped, or a newer one stands).
    fn enqueue(
        &self,
        side: &SnapshotSidecar,
        path: &Path,
        waiter: Option<Waiter>,
        owned: Option<Arc<TempFile>>,
    ) -> Result<(), Option<Waiter>> {
        let i = &self.inner;
        let mut q = lock(&i.queue);
        if q.stop {
            return Err(waiter);
        }
        let mut waiters: Vec<Waiter> = waiter.into_iter().collect();
        if let Some(old) = q.pending.take() {
            if old.side.index > side.index {
                // A newer one is already queued: it stands, and serves
                // this waiter too.
                let mut old = old;
                old.waiters.append(&mut waiters);
                q.pending = Some(old);
                return Ok(());
            }
            if old.side.index != side.index {
                tracing::info!(
                    superseded = old.side.index,
                    by = side.index,
                    "backup: a newer snapshot supersedes the queued upload"
                );
            }
            waiters.extend(old.waiters);
        }
        q.pending = Some(Job {
            side: side.clone(),
            path: path.to_path_buf(),
            waiters,
            owned,
        });
        i.cv.notify_all();
        Ok(())
    }

    /// `cluster backups`: this cluster's committed backups in the sink,
    /// highest index first. Blocking: call it off the async runtime.
    pub fn list(&self) -> Result<Vec<super::restore::Listed>, UploadError> {
        let prefix = self.inner.prefix().map_err(|_| UploadError::NoClusterId)?;
        super::restore::list_committed(self.inner.sink.as_ref(), &prefix)
            .map_err(|e| UploadError::Failed(e.to_string()))
    }

    /// `cluster snapshot --upload`: queue `side` (the snapshot at `path`)
    /// now, whatever `--backup-on` says, and return a receiver of its
    /// outcome. Never blocks. A newer snapshot that supersedes it while it
    /// is queued is what gets committed (and reported); a pair already
    /// committed counts as done. Dropping the receiver (a caller that gave
    /// up) does not cancel the upload: it goes on in the background.
    pub fn upload_now(
        &self,
        side: &SnapshotSidecar,
        path: &Path,
    ) -> tokio::sync::oneshot::Receiver<UploadResult> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if side.is_reference() {
            let _ = tx.send(Err(UploadError::Failed(format!(
                "snapshot {} is a reference (ADR 0014: no data file); upload a copy made on \
                 demand",
                side.index
            ))));
            return rx;
        }
        if let Err(Some(tx)) = self.enqueue(side, path, Some(tx), None) {
            let _ = tx.send(Err(UploadError::Stopped));
        }
        rx
    }

    /// [`upload_now`](Self::upload_now) of an on-demand copy (ADR 0014):
    /// the job holds `copy`, which `side` describes, until it ends
    /// (committed, failed, superseded by a newer snapshot, or the uploader
    /// stopped); the file is removed once its last holder lets go.
    pub fn upload_now_owned(
        &self,
        side: &SnapshotSidecar,
        copy: Arc<TempFile>,
    ) -> tokio::sync::oneshot::Receiver<UploadResult> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let path = copy.path().to_path_buf();
        if let Err(Some(tx)) = self.enqueue(side, &path, Some(tx), Some(copy)) {
            let _ = tx.send(Err(UploadError::Stopped));
        }
        rx
    }

    /// Wait until nothing is queued or uploading (tests), up to `timeout`;
    /// whether it got there.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let i = &self.inner;
        let q = lock(&i.queue);
        let (q, _) =
            i.cv.wait_timeout_while(q, timeout, |q| q.pending.is_some() || q.busy)
                .unwrap_or_else(PoisonError::into_inner);
        q.pending.is_none() && !q.busy
    }

    /// Stop the worker after its current upload (never waits for it: a
    /// hung sink must not hold up a shutdown).
    pub fn stop(&self) {
        let mut q = lock(&self.inner.queue);
        q.stop = true;
        q.pending = None;
        self.inner.cv.notify_all();
    }
}

/// Reads through to `inner`, hashing and counting.
struct Hashing<R> {
    inner: R,
    hash: Sha256,
    n: u64,
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let k = self.inner.read(buf)?;
        self.hash.update(&buf[..k]);
        self.n += k as u64;
        Ok(k)
    }
}

/// Why one upload attempt ended without a commit.
enum Outcome {
    /// Retry (and count if the retries run out).
    Failed(String),
    /// Count at once: retrying cannot help (403, a 4xx the sink calls
    /// `InvalidInput`).
    Fatal(String),
    /// Not a failure: a newer snapshot replaced the file before it was
    /// opened, or there is no cluster id to key it by yet.
    Skipped(UploadError),
    /// Not a failure: the pair is already committed (by another node
    /// sharing the URL, or before a restart).
    Committed(Box<Uploaded>),
}

/// A sink error as an outcome: `PermissionDenied` and `InvalidInput` are
/// not retried (credentials, a policy or a bad request do not heal in
/// seconds; the next snapshot tries again).
fn failed(msg: String, e: &std::io::Error) -> Outcome {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::InvalidInput => {
            Outcome::Fatal(msg)
        }
        _ => Outcome::Failed(msg),
    }
}

impl Inner {
    fn run(self: Arc<Self>) {
        loop {
            let job = {
                let q = lock(&self.queue);
                let mut q = self
                    .cv
                    .wait_while(q, |q| q.pending.is_none() && !q.stop)
                    .unwrap_or_else(PoisonError::into_inner);
                if q.stop {
                    return;
                }
                q.busy = true;
                q.pending.take().expect("woken with a job")
            };
            let end = self.upload_with_retries(&job);
            // An owned copy is removed before anyone hears the outcome, so
            // a caller told "committed" finds no temp file left.
            let mut job = job;
            drop(job.owned.take());
            let mut q = lock(&self.queue);
            q.busy = false;
            match end {
                JobEnd::Done(u) => {
                    for w in job.waiters {
                        let _ = w.send(Ok((*u).clone()));
                    }
                }
                JobEnd::Failed(e) => {
                    for w in job.waiters {
                        let _ = w.send(Err(e.clone()));
                    }
                }
                // The newer job answers them (a stop drops them: the
                // waiters see the disconnect).
                JobEnd::Superseded => {
                    if let Some(next) = q.pending.as_mut() {
                        next.waiters.extend(job.waiters);
                    }
                }
            }
            self.cv.notify_all();
        }
    }

    fn upload_with_retries(&self, job: &Job) -> JobEnd {
        let mut attempt = 0;
        loop {
            match self.upload_once(job) {
                Ok((bytes, done)) => {
                    let mut s = lock(&self.stats);
                    s.last_index = job.side.index;
                    s.last_success_unix = crate::paths::now_secs();
                    s.bytes_total += bytes;
                    s.uploads_total += 1;
                    s.last_error.clear();
                    drop(s);
                    tracing::info!(
                        index = job.side.index,
                        term = job.side.term,
                        bytes,
                        sink = %self.sink.describe(),
                        "backup: snapshot committed"
                    );
                    if let Err(e) = self.retain() {
                        // Retention is housekeeping: logged, not a failure
                        // of the backup that just committed.
                        tracing::warn!(error = %e, "backup: retention failed");
                    }
                    return JobEnd::Done(Box::new(done));
                }
                Err(Outcome::Committed(done)) => {
                    tracing::info!(
                        index = job.side.index,
                        key = %done.key,
                        "backup: skipped: already committed"
                    );
                    return JobEnd::Done(done);
                }
                Err(Outcome::Skipped(why)) => {
                    tracing::info!(index = job.side.index, why = %why, "backup: skipped");
                    return JobEnd::Failed(why);
                }
                Err(o) => {
                    let (e, fatal) = match o {
                        Outcome::Fatal(e) => (e, true),
                        Outcome::Failed(e) => (e, false),
                        Outcome::Skipped(_) | Outcome::Committed(_) => {
                            unreachable!("handled above")
                        }
                    };
                    let (stopped, superseded) = {
                        let q = lock(&self.queue);
                        (q.stop, q.pending.is_some())
                    };
                    if stopped || superseded {
                        // Not retried: a newer snapshot (or the shutdown)
                        // replaces this job. A superseded failure is still
                        // counted (#368): otherwise a sink that stays broken
                        // while snapshots arrive faster than the retry
                        // window would look healthy forever. A stop is not.
                        if !stopped {
                            let mut s = lock(&self.stats);
                            s.failures_total += 1;
                            s.last_error = format!(
                                "backing up snapshot {} (term {}) to {}: {e} (superseded by a \
                                 newer snapshot before it was retried)",
                                job.side.index,
                                job.side.term,
                                self.sink.describe()
                            );
                        }
                        tracing::warn!(
                            index = job.side.index,
                            error = %e,
                            "backup: upload failed and was superseded (or stopped); not retried"
                        );
                        return JobEnd::Superseded;
                    }
                    if fatal || attempt >= UPLOAD_RETRIES {
                        let msg = format!(
                            "backing up snapshot {} (term {}) to {}: {e}",
                            job.side.index,
                            job.side.term,
                            self.sink.describe()
                        );
                        tracing::error!(attempts = attempt + 1, error = %msg, "backup failed");
                        let mut s = lock(&self.stats);
                        s.failures_total += 1;
                        s.last_error = msg.clone();
                        return JobEnd::Failed(UploadError::Failed(msg));
                    }
                    let delay = self.cfg.retry_backoff * 2u32.pow(attempt);
                    tracing::warn!(
                        attempt = attempt + 1,
                        ?delay,
                        error = %e,
                        "backup: upload failed; retrying"
                    );
                    attempt += 1;
                    // Wait for the backoff, waking early for a stop or a
                    // newer job (which then wins, see above).
                    let q = lock(&self.queue);
                    let _ = self
                        .cv
                        .wait_timeout_while(q, delay, |q| !q.stop && q.pending.is_none());
                }
            }
        }
    }

    fn prefix(&self) -> Result<String, Outcome> {
        match self.identity.get() {
            Some(id) if !id.is_empty() => Ok(format!("{id}/")),
            _ => Err(Outcome::Skipped(UploadError::NoClusterId)),
        }
    }

    /// Whether `meta_key` exists in the sink.
    fn meta_exists(&self, meta_key: &str) -> Result<bool, Outcome> {
        match self.sink.get(meta_key, &mut std::io::sink()) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(failed(format!("reading `{meta_key}`: {e}"), &e)),
        }
    }

    /// Data first, verified against the sidecar, then the `.meta`.
    fn upload_once(&self, job: &Job) -> Result<(u64, Uploaded), Outcome> {
        let prefix = self.prefix()?;
        let stem = crate::raft::snapshot_dir::stem(job.side.last_log_id.as_ref());
        let data_key = format!("{prefix}{stem}.redb");
        let meta_key = format!("{prefix}{stem}.meta");
        let done = Uploaded {
            url: self.sink.url_of(&data_key),
            key: data_key.clone(),
            side: job.side.clone(),
        };
        // Already committed (by another node sharing the URL, or before a
        // restart): never overwrite a committed pair's data.
        if self.meta_exists(&meta_key)? {
            return Err(Outcome::Committed(Box::new(done)));
        }
        let file = match std::fs::File::open(&job.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Outcome::Skipped(UploadError::Replaced(format!(
                    "`{}` was replaced by a newer snapshot before the upload began",
                    job.path.display()
                ))))
            }
            Err(e) => return Err(Outcome::Failed(format!("opening the snapshot: {e}"))),
        };
        let mut src = Hashing {
            inner: std::io::BufReader::with_capacity(1 << 20, file),
            hash: Sha256::new(),
            n: 0,
        };
        let put = self
            .sink
            .put(&data_key, &mut src)
            .map_err(|e| failed(format!("writing `{data_key}`: {e}"), &e))?;
        let sha = hex(&src.hash.finalize());
        if src.n != job.side.size || put != job.side.size || sha != job.side.sha256 {
            // Never commit bytes the sidecar does not describe; and never
            // delete data that a committed `.meta` (another node's) owns.
            if !self.meta_exists(&meta_key).unwrap_or(true) {
                let _ = self.sink.delete(&data_key);
            }
            return Err(Outcome::Failed(format!(
                "the snapshot read back as {} bytes (sha256 {sha}), but its meta records {} \
                 bytes (sha256 {})",
                src.n, job.side.size, job.side.sha256
            )));
        }
        let meta = serde_json::to_vec_pretty(&job.side).expect("sidecar serializes");
        self.sink
            .put(&meta_key, &mut meta.as_slice())
            .map_err(|e| failed(format!("writing `{meta_key}`: {e}"), &e))?;
        Ok((put + meta.len() as u64, done))
    }

    /// Keep the newest `keep` committed backups of this cluster (the
    /// `.meta` of an older one goes first, then its data), and sweep data
    /// objects without a `.meta` older than the orphan age. Only this
    /// cluster's prefix is touched.
    fn retain(&self) -> std::io::Result<()> {
        let Ok(prefix) = self.prefix() else {
            return Ok(());
        };
        let objects = self.sink.list(&prefix)?;
        let removed = plan_retention(
            &prefix,
            &objects,
            self.cfg.keep,
            self.cfg.orphan_age,
            SystemTime::now(),
        );
        for key in removed {
            tracing::info!(key = %key, "backup: retention removes");
            self.sink.delete(&key)?;
        }
        let cutoff = SystemTime::now()
            .checked_sub(self.cfg.orphan_age)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        // Not every S3-compatible store lists multipart uploads (some
        // answer 501): logged, never a failure of the retention pass.
        if let Err(e) = self.sink.sweep_incomplete(&prefix, cutoff) {
            if !self
                .sweep_warned
                .swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                tracing::warn!(error = %e, "backup: sweeping unfinished uploads failed (warned once)");
            } else {
                tracing::debug!(error = %e, "backup: sweeping unfinished uploads failed");
            }
        }
        Ok(())
    }
}

/// The keys retention deletes, in order (each older backup's `.meta`
/// before its data; then orphans).
pub fn plan_retention(
    prefix: &str,
    objects: &[ObjectInfo],
    keep: usize,
    orphan_age: Duration,
    now: SystemTime,
) -> Vec<String> {
    // Only direct children of this cluster's prefix.
    let mine: Vec<&ObjectInfo> = objects
        .iter()
        .filter(|o| {
            o.key
                .strip_prefix(prefix)
                .is_some_and(|rest| !rest.contains('/'))
        })
        .collect();
    let mut metas: Vec<(u64, u64, &str)> = mine
        .iter()
        .filter(|o| o.key.ends_with(".meta"))
        .filter_map(|o| parse_stem(&o.key).map(|(t, i)| (i, t, o.key.as_str())))
        .collect();
    metas.sort_unstable_by(|a, b| b.cmp(a));
    let mut out = Vec::new();
    let mut committed = std::collections::BTreeSet::new();
    for (n, (_, _, meta)) in metas.iter().enumerate() {
        let data = format!("{}.redb", meta.strip_suffix(".meta").expect("a meta"));
        if keep == 0 || n < keep {
            committed.insert(data);
        } else {
            out.push(meta.to_string());
            out.push(data);
        }
    }
    for o in mine {
        if o.key.ends_with(".meta") || committed.contains(&o.key) || out.contains(&o.key) {
            continue;
        }
        let old = now
            .duration_since(o.modified)
            .is_ok_and(|age| age >= orphan_age);
        if old {
            out.push(o.key.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(key: &str, age_h: u64) -> ObjectInfo {
        ObjectInfo {
            key: key.into(),
            size: 1,
            modified: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 - age_h * 3600),
        }
    }

    #[test]
    fn retention_keeps_the_newest_and_sweeps_old_orphans_only() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let objects = vec![
            obj("c/snap-1-10.meta", 1),
            obj("c/snap-1-10.redb", 1),
            obj("c/snap-1-20.meta", 1),
            obj("c/snap-1-20.redb", 1),
            obj("c/snap-2-30.meta", 1),
            obj("c/snap-2-30.redb", 1),
            // An interrupted upload (no meta): young, then old.
            obj("c/snap-2-40.redb", 1),
            obj("c/snap-2-5.redb", 30),
            obj("c/snap-2-6.redb.part-0000abcd", 30),
            // Another cluster's prefix, and a nested key: never touched.
            obj("d/snap-1-1.meta", 99),
            obj("c/x/snap-1-1.redb", 99),
        ];
        let del = plan_retention("c/", &objects, 2, ORPHAN, now);
        assert_eq!(
            del,
            [
                "c/snap-1-10.meta",
                "c/snap-1-10.redb",
                "c/snap-2-5.redb",
                "c/snap-2-6.redb.part-0000abcd"
            ]
        );
        // keep 0: keep every committed backup.
        let del = plan_retention("c/", &objects, 0, ORPHAN, now);
        assert!(!del.iter().any(|k| k.ends_with(".meta")), "{del:?}");
    }

    const ORPHAN: Duration = super::super::ORPHAN_AGE;

    use crate::backup::FileSink;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A snapshot file and its correct sidecar at (term 1, `index`).
    fn snapshot(dir: &Path, index: u64, body: &[u8]) -> (SnapshotSidecar, PathBuf) {
        let path = dir.join(format!("snap-1-{index}.redb"));
        std::fs::write(&path, body).unwrap();
        let (sha256, size) = crate::raft::snapshot_dir::sha256_file(&path).unwrap();
        let last = openraft::LogId::new(openraft::CommittedLeaderId::new(1, 0), index);
        let side = SnapshotSidecar {
            term: 1,
            index,
            last_log_id: Some(last),
            membership: Default::default(),
            snapshot_id: "x".into(),
            sha256,
            size,
            extractors_hash: "h".into(),
            store_format_version: graph_store::SCHEMA_VERSION,
            kind: Default::default(),
            format: crate::raft::snapshot_dir::SIDECAR_FORMAT_COPY,
        };
        (side, path)
    }

    fn start(sink: Arc<dyn BackupSink>) -> Backup {
        let mut cfg = BackupConfig::new("file:///unused");
        cfg.on = BackupOn::All;
        cfg.retry_backoff = Duration::from_millis(5);
        cfg.sink = Some(sink);
        Backup::start(cfg, Arc::new(ClusterIdentity::fixed("c"))).unwrap()
    }

    const WAIT: Duration = Duration::from_secs(20);

    /// The open-handle guard: bytes that do not match the sidecar (the file
    /// changed under the handle, or a wrong sha) never get a `.meta`.
    #[test]
    fn a_mismatch_with_the_sidecar_is_never_committed() {
        let d = tempfile::tempdir().unwrap();
        let sink = Arc::new(FileSink::new(d.path().join("b")));
        let b = start(sink.clone());
        // The file changed after its sidecar was computed.
        let (side, path) = snapshot(d.path(), 5, b"original bytes");
        std::fs::write(&path, b"changed bytes!").unwrap();
        b.snapshot_built(&side, &path);
        assert!(b.wait_idle(WAIT));
        // A sidecar whose sha is wrong.
        let (mut side, path) = snapshot(d.path(), 6, b"more bytes");
        side.sha256 = "00".repeat(32);
        b.snapshot_built(&side, &path);
        assert!(b.wait_idle(WAIT));
        let s = b.stats();
        assert_eq!(s.failures_total, 2, "{s:?}");
        assert!(s.last_error.contains("sha256"), "{s:?}");
        assert!(
            sink.list("").unwrap().is_empty(),
            "nothing committed or left"
        );
    }

    /// Fails the first `n` puts, then works.
    struct Flaky(FileSink, AtomicUsize);
    impl BackupSink for Flaky {
        fn put(&self, k: &str, s: &mut dyn Read) -> std::io::Result<u64> {
            if self.1.fetch_sub(1, Ordering::SeqCst) > 0 {
                return Err(std::io::Error::other("flaky"));
            }
            self.1.store(0, Ordering::SeqCst);
            self.0.put(k, s)
        }
        fn get(&self, k: &str, d: &mut dyn Write) -> std::io::Result<u64> {
            self.0.get(k, d)
        }
        fn list(&self, p: &str) -> std::io::Result<Vec<ObjectInfo>> {
            self.0.list(p)
        }
        fn delete(&self, k: &str) -> std::io::Result<()> {
            self.0.delete(k)
        }
        fn describe(&self) -> String {
            "flaky".into()
        }
    }

    #[test]
    fn a_retry_that_succeeds_is_not_a_failure() {
        let d = tempfile::tempdir().unwrap();
        let sink = Arc::new(Flaky(
            FileSink::new(d.path().join("b")),
            AtomicUsize::new(1),
        ));
        let b = start(sink.clone());
        let (side, path) = snapshot(d.path(), 7, b"data");
        b.snapshot_built(&side, &path);
        assert!(b.wait_idle(WAIT));
        let s = b.stats();
        assert_eq!((s.failures_total, s.last_index, s.uploads_total), (0, 7, 1));
        assert!(s.last_error.is_empty());
    }

    /// #368: a sink that always fails while snapshots arrive faster than
    /// the retry window (every job is superseded mid-retry) still shows up
    /// in `failures_total` and `last_error`.
    #[test]
    fn a_failure_superseded_mid_retry_is_counted() {
        let d = tempfile::tempdir().unwrap();
        let sink = Arc::new(Flaky(
            FileSink::new(d.path().join("b")),
            AtomicUsize::new(usize::MAX / 2),
        ));
        let mut cfg = BackupConfig::new("file:///unused");
        cfg.on = BackupOn::All;
        // A retry window far longer than the test: every retry wait is cut
        // short by the next snapshot, never run out.
        cfg.retry_backoff = Duration::from_secs(600);
        cfg.sink = Some(sink.clone());
        let b = Backup::start(cfg, Arc::new(ClusterIdentity::fixed("c"))).unwrap();
        let deadline = std::time::Instant::now() + WAIT;
        let mut index = 1u64;
        while b.stats().failures_total == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "no failure counted: {:?}",
                b.stats()
            );
            let (side, path) = snapshot(d.path(), index, format!("s{index}").as_bytes());
            b.snapshot_built(&side, &path);
            index += 1;
            std::thread::sleep(Duration::from_millis(20));
        }
        let s = b.stats();
        assert!(s.failures_total >= 1, "{s:?}");
        assert!(s.last_error.contains("flaky"), "{s:?}");
        assert_eq!(s.uploads_total, 0, "{s:?}");
        b.stop();
    }

    /// A sink whose data puts wait on a gate the test opens.
    struct Gated(FileSink, Mutex<bool>, Condvar, AtomicUsize);
    impl BackupSink for Gated {
        fn put(&self, k: &str, s: &mut dyn Read) -> std::io::Result<u64> {
            self.3.fetch_add(1, Ordering::SeqCst);
            let g = self.1.lock().unwrap();
            let _g = self.2.wait_while(g, |open| !*open).unwrap();
            self.0.put(k, s)
        }
        fn get(&self, k: &str, d: &mut dyn Write) -> std::io::Result<u64> {
            self.0.get(k, d)
        }
        fn list(&self, p: &str) -> std::io::Result<Vec<ObjectInfo>> {
            self.0.list(p)
        }
        fn delete(&self, k: &str) -> std::io::Result<()> {
            self.0.delete(k)
        }
        fn describe(&self) -> String {
            "gated".into()
        }
    }

    /// While one upload is in flight, the newest of several later jobs
    /// replaces the others; the in-flight one still completes.
    #[test]
    fn a_newer_job_supersedes_queued_ones_while_one_is_in_flight() {
        let d = tempfile::tempdir().unwrap();
        let sink = Arc::new(Gated(
            FileSink::new(d.path().join("b")),
            Mutex::new(false),
            Condvar::new(),
            AtomicUsize::new(0),
        ));
        let b = start(sink.clone());
        let jobs: Vec<_> = (1..=3u64)
            .map(|i| snapshot(d.path(), i * 10, format!("s{i}").as_bytes()))
            .collect();
        b.snapshot_built(&jobs[0].0, &jobs[0].1);
        while sink.3.load(Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        b.snapshot_built(&jobs[1].0, &jobs[1].1);
        b.snapshot_built(&jobs[2].0, &jobs[2].1);
        *sink.1.lock().unwrap() = true;
        sink.2.notify_all();
        assert!(b.wait_idle(WAIT));
        let metas: Vec<String> = sink
            .list("c/")
            .unwrap()
            .into_iter()
            .map(|o| o.key)
            .filter(|k| k.ends_with(".meta"))
            .collect();
        assert_eq!(metas, ["c/snap-1-10.meta", "c/snap-1-30.meta"]);
        assert_eq!(b.stats().failures_total, 0);
    }

    /// ADR 0014: a reference (no data file) is never queued: `upload_now`
    /// answers it as failed at once, and `snapshot_built` drops it.
    #[test]
    fn a_reference_is_never_queued_for_upload() {
        let d = tempfile::tempdir().unwrap();
        let sink = Arc::new(FileSink::new(d.path().join("b")));
        let b = start(sink.clone());
        let (mut side, path) = snapshot(d.path(), 10, b"x");
        side.kind = crate::raft::snapshot_dir::SnapshotMode::Reference;
        side.format = crate::raft::snapshot_dir::SIDECAR_FORMAT_REFERENCE;
        b.snapshot_built(&side, &path);
        assert!(b.wait_idle(WAIT));
        let rx = b.upload_now(&side, &path);
        let r = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(rx)
            .unwrap();
        assert!(
            matches!(&r, Err(UploadError::Failed(m)) if m.contains("reference")),
            "{r:?}"
        );
        assert!(
            sink.list("c/").unwrap_or_default().is_empty(),
            "nothing uploaded"
        );
        assert_eq!(b.stats().uploads_total, 0);
    }

    /// An owned copy (`upload_now_owned`) is removed as soon as its job is
    /// superseded by a newer one while queued, and when the uploader stops
    /// with it still queued.
    #[test]
    fn an_owned_copy_is_removed_when_superseded_or_stopped() {
        let d = tempfile::tempdir().unwrap();
        let sink = Arc::new(Gated(
            FileSink::new(d.path().join("b")),
            Mutex::new(false),
            Condvar::new(),
            AtomicUsize::new(0),
        ));
        let b = start(sink.clone());
        // One upload in flight, held by the gate.
        let first = snapshot(d.path(), 10, b"s1");
        b.snapshot_built(&first.0, &first.1);
        while sink.3.load(Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let owned = |i: u64| {
            let (side, path) = snapshot(d.path(), i, format!("o{i}").as_bytes());
            let copy = Arc::new(crate::raft::snapshot_dir::TempFile::new(path.clone()));
            (side, copy, path)
        };
        let (s20, c20, p20) = owned(20);
        let _rx20 = b.upload_now_owned(&s20, c20);
        assert!(p20.exists(), "queued: kept");
        let (s30, c30, p30) = owned(30);
        let _rx30 = b.upload_now_owned(&s30, c30);
        assert!(!p20.exists(), "superseded while queued: removed");
        assert!(p30.exists());
        b.stop();
        assert!(!p30.exists(), "stopped while queued: removed");
        *sink.1.lock().unwrap() = true;
        sink.2.notify_all();
    }

    /// Stop during a retry backoff ends the job at once, uncounted.
    #[test]
    fn stop_during_a_backoff_ends_the_job_uncounted() {
        let d = tempfile::tempdir().unwrap();
        let sink = Arc::new(Flaky(
            FileSink::new(d.path().join("b")),
            AtomicUsize::new(100),
        ));
        let mut cfg = BackupConfig::new("file:///unused");
        cfg.on = BackupOn::All;
        cfg.retry_backoff = Duration::from_secs(3600);
        cfg.sink = Some(sink.clone());
        let b = Backup::start(cfg, Arc::new(ClusterIdentity::fixed("c"))).unwrap();
        let (side, path) = snapshot(d.path(), 3, b"x");
        b.snapshot_built(&side, &path);
        while sink.1.load(Ordering::SeqCst) == 100 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let t = std::time::Instant::now();
        b.stop();
        assert!(b.wait_idle(WAIT), "the worker left the backoff");
        assert!(t.elapsed() < Duration::from_secs(60));
        assert_eq!(b.stats().failures_total, 0);
    }

    /// `upload_now` uploads under `--backup-on none` and reports the commit;
    /// a pair already committed counts as done; a failure is reported to
    /// the waiter; after a stop it is refused at once.
    #[test]
    fn upload_now_waits_for_the_commit() {
        let d = tempfile::tempdir().unwrap();
        let sink = Arc::new(FileSink::new(d.path().join("b")));
        let mut cfg = BackupConfig::new("file:///unused");
        cfg.on = BackupOn::None;
        cfg.retry_backoff = Duration::from_millis(5);
        cfg.sink = Some(sink.clone());
        let b = Backup::start(cfg, Arc::new(ClusterIdentity::fixed("c"))).unwrap();
        let (side, path) = snapshot(d.path(), 4, b"four");
        // `none`: a build alone uploads nothing.
        b.snapshot_built(&side, &path);
        assert!(b.wait_idle(WAIT));
        assert!(sink.list("").unwrap().is_empty());
        let up = b.upload_now(&side, &path).blocking_recv().unwrap().unwrap();
        assert_eq!(up.key, "c/snap-1-4.redb");
        assert_eq!(up.url, format!("{}/c/snap-1-4.redb", sink.describe()));
        assert_eq!(up.side.sha256, side.sha256);
        assert!(sink.get("c/snap-1-4.meta", &mut std::io::sink()).is_ok());
        let again = b.upload_now(&side, &path).blocking_recv().unwrap().unwrap();
        assert_eq!(again.key, up.key);
        assert_eq!(b.stats().uploads_total, 1);
        // A snapshot whose bytes do not match its sidecar: the error.
        let (mut bad, bad_path) = snapshot(d.path(), 5, b"five");
        bad.sha256 = "00".repeat(32);
        let e = b
            .upload_now(&bad, &bad_path)
            .blocking_recv()
            .unwrap()
            .unwrap_err();
        assert!(e.to_string().contains("sha256"), "{e}");
        // The file replaced (removed) before the upload opened it.
        let (gone, gone_path) = snapshot(d.path(), 6, b"six");
        std::fs::remove_file(&gone_path).unwrap();
        let e = b
            .upload_now(&gone, &gone_path)
            .blocking_recv()
            .unwrap()
            .unwrap_err();
        assert!(matches!(e, UploadError::Replaced(_)), "{e:?}");
        // A caller that gave up does not cancel the upload.
        let (late, late_path) = snapshot(d.path(), 7, b"seven");
        drop(b.upload_now(&late, &late_path));
        assert!(b.wait_idle(WAIT));
        assert!(sink.get("c/snap-1-7.meta", &mut std::io::sink()).is_ok());
        b.stop();
        let e = b
            .upload_now(&side, &path)
            .blocking_recv()
            .unwrap()
            .unwrap_err();
        assert_eq!(e, UploadError::Stopped);
    }

    /// Without a cluster id the upload says so (typed, for the RPC's code).
    #[test]
    fn upload_now_without_a_cluster_id() {
        let d = tempfile::tempdir().unwrap();
        let sink = Arc::new(FileSink::new(d.path().join("b")));
        let mut cfg = BackupConfig::new("file:///unused");
        cfg.sink = Some(sink);
        let b = Backup::start(cfg, Arc::new(ClusterIdentity::fixed(""))).unwrap();
        let (side, path) = snapshot(d.path(), 4, b"four");
        let e = b
            .upload_now(&side, &path)
            .blocking_recv()
            .unwrap()
            .unwrap_err();
        assert_eq!(e, UploadError::NoClusterId);
        assert_eq!(b.list().unwrap_err(), UploadError::NoClusterId);
    }

    /// A pair already committed (another node on the same URL) is neither
    /// overwritten nor deleted.
    #[test]
    fn a_committed_pair_is_never_overwritten() {
        let d = tempfile::tempdir().unwrap();
        let sink = Arc::new(FileSink::new(d.path().join("b")));
        sink.put("c/snap-1-9.redb", &mut &b"theirs"[..]).unwrap();
        sink.put("c/snap-1-9.meta", &mut &b"{}"[..]).unwrap();
        let b = start(sink.clone());
        let (side, path) = snapshot(d.path(), 9, b"mine!!");
        b.snapshot_built(&side, &path);
        assert!(b.wait_idle(WAIT));
        let mut got = Vec::new();
        sink.get("c/snap-1-9.redb", &mut got).unwrap();
        assert_eq!(got, b"theirs");
        assert_eq!(b.stats().failures_total, 0);
    }
}
