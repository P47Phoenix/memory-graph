//! Issue #340: a crash during the start-up compaction of the Raft log.
//!
//! redb 2.6's `Database::compact` works in place: no temporary file and no
//! rename. It makes a few two-phase commits to release free pages, then
//! runs a loop of commits that move pages down, each followed by commits
//! that free the old pages, and the file is truncated as its tail frees
//! up. So "a crash before, in the middle of or after the copy" means "the
//! disk dies at the n-th sync of the compaction", for every n. There is no
//! leftover temporary file to clean up.
use super::tests::wait_compacted;
use super::*;
use crate::powercut::{CutMode, PowerCutDisk};

const CRASH_DIR: &str = "/n340";

fn crash_path() -> &'static Path {
    Path::new("/n340/raft.redb")
}

fn open_on(disk: &PowerCutDisk) -> Result<RedbLogStore, StoreError> {
    RedbLogStore::open_with(crash_path(), Some(Box::new(disk.open(crash_path()))))
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn entry(index: u64, len: usize) -> Entry {
    Entry {
        log_id: LogId::new(CommittedLeaderId::new(2, 1), index),
        payload: EntryPayload::Normal(LogRequest {
            command: vec![index as u8; len],
        }),
    }
}

/// `compact_on_start` without its sparsity checks. Over a storage backend
/// `file_bytes` (a `stat` of the path) is 0, so without the test gate the
/// compaction would always skip as under the floor.
fn compact_now(log: &RedbLogStore) -> bool {
    log.set_compact_gate(Some(Arc::new(|| {})));
    let done = log.compact_on_start();
    log.set_compact_gate(None);
    done
}

/// A mostly empty log on a power-cut disk: 40 entries of 64 KiB (redb
/// allocates 128 KiB for each), a vote, a committed index, and a purge of
/// the first 36 that is not compacted afterwards. Returns the durable
/// image and the log's contents.
fn sparse_log_image() -> (Vec<u8>, LogContents) {
    let disk = PowerCutDisk::new();
    let mut log = open_on(&disk).unwrap();
    log.set_compact_max_live(0);
    for batch in 0..10u64 {
        let wt = log.write_txn().unwrap();
        {
            let mut t = wt.open_table(LOG).unwrap();
            for i in 1..=4u64 {
                let e = entry(batch * 4 + i, 64 << 10);
                t.insert(e.log_id.index, encode_entry(&e).as_slice())
                    .unwrap();
            }
        }
        wt.commit().unwrap();
    }
    let rt = rt();
    rt.block_on(log.save_vote(&Vote::new_committed(2, 1)))
        .unwrap();
    rt.block_on(log.save_committed(Some(LogId::new(CommittedLeaderId::new(2, 1), 39))))
        .unwrap();
    rt.block_on(log.purge(LogId::new(CommittedLeaderId::new(2, 1), 36)))
        .unwrap();
    wait_compacted(&log);
    let want = log.contents().unwrap();
    assert_eq!(want.entries.len(), 4);
    assert_eq!(want.meta.len(), 3, "vote, committed, purged");
    drop(log);
    assert!(!disk.unsynced(crash_path()));
    (disk.image(crash_path()), want)
}

/// After a crash, the log opened over `disk` must hold exactly `want`.
/// The compaction must then complete on it, shrinking the file to under
/// half of `before`. And the log must serve: reads, an append, a vote and
/// a reopen.
fn check_recovered(disk: &PowerCutDisk, want: &LogContents, before: u64, what: &str) {
    let mut log = open_on(disk).unwrap_or_else(|e| panic!("{what}: reopen: {e}"));
    assert_eq!(&log.contents().unwrap(), want, "{what}: the log changed");
    assert!(compact_now(&log), "{what}: the compaction completes");
    let after = disk.file_len(crash_path());
    assert!(after < before / 2, "{what}: {before} B -> {after} B");
    assert_eq!(&log.contents().unwrap(), want, "{what}: after compacting");
    let rt = rt();
    let st = rt.block_on(log.get_log_state()).unwrap();
    assert_eq!(st.last_purged_log_id.map(|l| l.index), Some(36), "{what}");
    assert_eq!(st.last_log_id.map(|l| l.index), Some(40), "{what}");
    assert_eq!(
        rt.block_on(log.read_vote()).unwrap(),
        Some(Vote::new_committed(2, 1)),
        "{what}"
    );
    assert_eq!(log.committed_index(), Some(39), "{what}");
    log.insert_for_test(&entry(41, 100));
    rt.block_on(log.save_vote(&Vote::new_committed(3, 1)))
        .unwrap();
    let got = rt.block_on(log.try_get_log_entries(0..)).unwrap();
    assert_eq!(
        got.iter().map(|e| e.log_id.index).collect::<Vec<_>>(),
        [37, 38, 39, 40, 41],
        "{what}: no entry lost or duplicated"
    );
    drop(log);
    let log = open_on(disk).unwrap();
    let mut more = want.clone();
    more.entries.insert(41, encode_entry(&entry(41, 100)));
    more.meta.insert(
        K_VOTE.into(),
        serde_json::to_vec(&Vote::<NodeId>::new_committed(3, 1)).unwrap(),
    );
    assert_eq!(log.contents().unwrap(), more, "{what}: after a reopen");
}

/// The crash sweep. For every sync n of a start-up compaction, the disk
/// dies at that sync: the sync fails and the compaction reports false.
/// Then one of two things happens:
///
/// * a power cut, in each [`CutMode`]: unsynced writes dropped, a random
///   subset of them kept or torn, or a random prefix of them kept;
/// * a process kill, where every write so far is kept because the OS
///   still writes back its cache.
///
/// Each time, the reopened log holds exactly what it held before, the next
/// compaction completes, and the log serves.
#[test]
fn a_crash_at_any_sync_of_the_start_up_compaction_is_repaired() {
    let (image, want) = sparse_log_image();
    let before = image.len() as u64;
    // A clean run, to count the syncs the compaction makes.
    let disk = PowerCutDisk::new();
    disk.seed(crash_path(), image.clone());
    let log = open_on(&disk).unwrap();
    let opened = disk.syncs(crash_path());
    assert!(compact_now(&log));
    let syncs = disk.syncs(crash_path()) - opened;
    drop(log);
    // The release commits, then several page-moving passes: enough syncs
    // that most crash points fall inside the copy.
    assert!(syncs >= 12, "the compaction made only {syncs} syncs");
    let fresh = PowerCutDisk::new();
    fresh.seed(crash_path(), image.clone());
    check_recovered(&fresh, &want, before, "no crash");
    let mut leftovers = 0u64;
    for n in 1..=syncs {
        let kill = std::iter::once(None);
        let cuts = CutMode::all(n).into_iter().map(Some);
        for cut in kill.chain(cuts) {
            let what = format!("crash at sync {n} of {syncs}, {cut:?} (None: a kill)");
            let disk = PowerCutDisk::new();
            disk.seed(crash_path(), image.clone());
            let log = open_on(&disk).unwrap();
            disk.fail_at_sync(crash_path(), n);
            assert!(
                !compact_now(&log),
                "{what}: the disk died in the compaction"
            );
            assert!(disk.is_dead(crash_path()), "{what}");
            let disk = match cut {
                None => {
                    let at_death = disk.image(crash_path());
                    drop(log);
                    let fresh = PowerCutDisk::new();
                    fresh.seed(crash_path(), at_death);
                    fresh
                }
                Some(mode) => {
                    leftovers += disk.power_cut_with(Path::new(CRASH_DIR), mode);
                    drop(log);
                    disk
                }
            };
            check_recovered(&disk, &want, before, &what);
        }
    }
    assert!(leftovers > 0, "some cuts kept unsynced writes");
}
