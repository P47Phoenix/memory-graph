//! The server's disk guard (ADR 0004 D7): before accepting a write and
//! before building a snapshot, check the free space on the data volume
//! against `--min-free-disk` plus room for one snapshot copy (a snapshot is
//! a full copy of the store). Refusal is `StoreError::Storage("disk full
//! ...")`, which the wire maps to `RESOURCE_EXHAUSTED`.
//!
//! The probe is a copy of graph-cli's `diskinfo::sample_dir` (the free
//! bytes only): moving it into a shared crate would make graph-server
//! depend on graph-cli's module layout or add a crate for twenty lines.
use graph_store::StoreError;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Free bytes for this user on the volume holding a directory, if the
/// platform says; tests inject a fake one.
pub type FreeSpaceProbe = Arc<dyn Fn(&Path) -> Option<u64> + Send + Sync>;

/// The real probe (`GetDiskFreeSpaceExW` / `statvfs`).
pub fn system_probe() -> FreeSpaceProbe {
    Arc::new(free_bytes)
}

#[cfg(windows)]
pub fn free_bytes(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: `wide` is NUL-terminated and outlives the call; the three out
    // pointers are valid u64s; the return value is checked.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
    (ok != 0).then_some(avail)
}

#[cfg(unix)]
pub fn free_bytes(dir: &Path) -> Option<u64> {
    let s = rustix::fs::statvfs(dir).ok()?;
    let frsize = if s.f_frsize > 0 {
        s.f_frsize
    } else {
        s.f_bsize
    };
    Some(s.f_bavail.saturating_mul(frsize))
}

#[cfg(not(any(windows, unix)))]
pub fn free_bytes(_dir: &Path) -> Option<u64> {
    None
}

/// The guard of one node.
#[derive(Clone)]
pub struct DiskGuard {
    /// Keep at least this much free (0: the guard is off).
    pub min_free: u64,
    probe: FreeSpaceProbe,
    /// The directory whose volume is checked.
    dir: PathBuf,
    store: PathBuf,
    log: PathBuf,
    /// Copies of the store being written now (an on-demand export, ADR
    /// 0014): each file and the size it is expected to reach. What they
    /// have still to write is counted against the free space in every
    /// check, so a check made while one runs does not count that room
    /// twice.
    in_flight: Arc<Mutex<Vec<(PathBuf, u64)>>>,
}

/// A copy in flight ([`DiskGuard::reserve`]); released when dropped.
pub struct Reservation {
    in_flight: Arc<Mutex<Vec<(PathBuf, u64)>>>,
    path: PathBuf,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut v = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(i) = v.iter().position(|(p, _)| *p == self.path) {
            v.remove(i);
        }
    }
}

impl DiskGuard {
    pub fn new(min_free: u64, probe: FreeSpaceProbe, dir: &Path, store: &Path, log: &Path) -> Self {
        Self {
            min_free,
            probe,
            dir: dir.to_path_buf(),
            store: store.to_path_buf(),
            log: log.to_path_buf(),
            in_flight: Arc::default(),
        }
    }

    /// Count a copy being written to `path`, expected to reach `estimate`
    /// bytes, in every check until the returned reservation is dropped.
    pub fn reserve(&self, path: &Path, estimate: u64) -> Reservation {
        self.in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((path.to_path_buf(), estimate));
        Reservation {
            in_flight: Arc::clone(&self.in_flight),
            path: path.to_path_buf(),
        }
    }

    /// How many copies are in flight.
    pub fn reservations(&self) -> usize {
        self.in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// What the copies in flight have still to write.
    pub fn reserved(&self) -> u64 {
        self.in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(p, est)| est.saturating_sub(Self::size(p)))
            .sum()
    }

    fn size(p: &Path) -> u64 {
        std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
    }

    /// The store file's length (0 if it cannot be read).
    pub fn store_bytes(&self) -> u64 {
        Self::size(&self.store)
    }

    /// The free space above what writes and a snapshot build keep free
    /// (`min_free` plus one copy of a `store_bytes` store; with the guard
    /// off, `min_free` 0, the copy alone), saturating at 0; `None` when the
    /// platform cannot say. The snapshot policy caps its scaled byte trigger
    /// at half of it (issue #338).
    pub fn snapshot_headroom(&self, store_bytes: u64) -> Option<u64> {
        (self.probe)(&self.dir)
            .map(|free| free.saturating_sub(self.min_free.saturating_add(store_bytes)))
    }

    /// `Ok` when the volume has `min_free` plus one snapshot copy (the
    /// store's size) free; an unreadable volume passes (never refuse on a
    /// platform that cannot say).
    pub fn check(&self, what: &str) -> Result<(), StoreError> {
        let store = Self::size(&self.store);
        self.check_need(
            what,
            store,
            &format!("one snapshot copy of the {store}-byte store"),
        )
    }

    /// `Ok` when the volume has `min_free` plus `extra` bytes free (a
    /// snapshot install: the received file and the staged copy of it).
    pub fn check_extra(&self, what: &str, extra: u64) -> Result<(), StoreError> {
        self.check_need(what, extra, &format!("{extra} bytes for the {what}"))
    }

    /// The check before a streamed snapshot install of a `size`-byte
    /// snapshot: the received file plus the staged copy the swap renames
    /// into place, `2 * size`, plus `min_free`. Like
    /// [`check_snapshot`](Self::check_snapshot) it applies with the guard
    /// off too (issue #355): an install is a full copy of the store.
    pub fn check_install(&self, size: u64) -> Result<(), StoreError> {
        let extra = size.saturating_mul(2);
        self.check_need_always(
            "snapshot install",
            extra,
            &format!("{extra} bytes for the received {size}-byte snapshot and its staged copy"),
        )
    }

    /// The check before a snapshot build: like [`check`](Self::check), but
    /// with the guard off (`min_free` 0, the `--db` default) it still
    /// requires room for the copy itself. A build is a full copy of the
    /// store; one started without that room fills the disk, fails with
    /// ENOSPC and leaves nothing behind but a log that cannot be purged
    /// (issue #330), so it is postponed instead.
    /// What a snapshot build needs free, and the directory whose volume is
    /// checked: one copy of the store, estimated from the store file's
    /// length (an overestimate: the copy leaves out free pages), plus
    /// `min_free`.
    pub fn snapshot_need(&self) -> (u64, &Path) {
        (
            self.min_free.saturating_add(Self::size(&self.store)),
            &self.dir,
        )
    }

    pub fn check_snapshot(&self) -> Result<(), StoreError> {
        let store = Self::size(&self.store);
        self.check_need_always(
            "snapshot",
            store,
            &format!("one snapshot copy of the {store}-byte store"),
        )
    }

    fn check_need(&self, what: &str, extra: u64, why: &str) -> Result<(), StoreError> {
        if self.min_free == 0 {
            return Ok(());
        }
        self.check_need_always(what, extra, why)
    }

    fn check_need_always(&self, what: &str, extra: u64, why: &str) -> Result<(), StoreError> {
        let Some(free) = (self.probe)(&self.dir) else {
            return Ok(());
        };
        let reserved = self.reserved();
        let need = self.min_free.saturating_add(extra).saturating_add(reserved);
        if free < need {
            let in_flight = if reserved > 0 {
                format!(" + {reserved} bytes a copy of the store being written now still needs")
            } else {
                String::new()
            };
            return Err(StoreError::Storage(format!(
                "disk full: {what} refused: {free} bytes free on the volume of `{}`, \
                 need {need} (--min-free-disk {} + {why}{in_flight}; the Raft log is {} bytes)",
                self.dir.display(),
                self.min_free,
                Self::size(&self.log),
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_below_min_free_plus_a_snapshot_copy() {
        let d = tempfile::tempdir().unwrap();
        let store = d.path().join("g.redb");
        std::fs::write(&store, vec![0u8; 100]).unwrap();
        let log = d.path().join("raft.redb");
        let g = DiskGuard::new(1000, Arc::new(|_| Some(1099)), d.path(), &store, &log);
        let e = g.check("write").unwrap_err();
        assert!(graph_proto::error::is_disk_full(&e.to_string()), "{e}");
        let g = DiskGuard::new(1000, Arc::new(|_| Some(1100)), d.path(), &store, &log);
        assert!(g.check("write").is_ok());
        let g = DiskGuard::new(0, Arc::new(|_| Some(0)), d.path(), &store, &log);
        assert!(g.check("write").is_ok(), "off at 0");
        let g = DiskGuard::new(1000, Arc::new(|_| None), d.path(), &store, &log);
        assert!(g.check("write").is_ok(), "unknown passes");
    }

    /// ADR 0014: a copy in flight counts what it has still to write in
    /// every check until its reservation is dropped.
    #[test]
    fn a_copy_in_flight_counts_what_it_still_has_to_write() {
        let d = tempfile::tempdir().unwrap();
        let store = d.path().join("g.redb");
        std::fs::write(&store, vec![0u8; 100]).unwrap();
        let log = d.path().join("raft.redb");
        let tmp = d.path().join("export.tmp");
        std::fs::write(&tmp, vec![0u8; 30]).unwrap();
        let g = DiskGuard::new(0, Arc::new(|_| Some(150)), d.path(), &store, &log);
        assert!(g.check_snapshot().is_ok(), "150 free, 100 needed");
        let r = g.clone().reserve(&tmp, 100);
        assert_eq!(
            (g.reserved(), g.reservations()),
            (70, 1),
            "shared by clones"
        );
        let e = g.check_snapshot().unwrap_err().to_string();
        assert!(
            e.contains("need 170") && e.contains("being written now"),
            "{e}"
        );
        drop(r);
        assert_eq!(g.reserved(), 0);
        assert!(g.check_snapshot().is_ok());
    }

    /// Issue #330: with the guard off (the `--db` default) a snapshot
    /// build still needs room for its copy; writes are not checked.
    #[test]
    fn a_snapshot_build_needs_room_for_its_copy_even_with_the_guard_off() {
        let d = tempfile::tempdir().unwrap();
        let store = d.path().join("g.redb");
        std::fs::write(&store, vec![0u8; 100]).unwrap();
        let log = d.path().join("raft.redb");
        let g = DiskGuard::new(0, Arc::new(|_| Some(99)), d.path(), &store, &log);
        assert!(g.check("write").is_ok(), "writes: off at 0");
        let e = g.check_snapshot().unwrap_err();
        assert!(graph_proto::error::is_disk_full(&e.to_string()), "{e}");
        let g = DiskGuard::new(0, Arc::new(|_| Some(100)), d.path(), &store, &log);
        assert!(g.check_snapshot().is_ok());
        let g = DiskGuard::new(10, Arc::new(|_| Some(109)), d.path(), &store, &log);
        assert!(g.check_snapshot().is_err(), "min_free adds to the copy");
        let g = DiskGuard::new(0, Arc::new(|_| None), d.path(), &store, &log);
        assert!(g.check_snapshot().is_ok(), "unknown passes");
    }

    #[test]
    fn the_system_probe_reads_something_here() {
        let d = tempfile::tempdir().unwrap();
        assert!(free_bytes(d.path()).is_some());
    }
}
