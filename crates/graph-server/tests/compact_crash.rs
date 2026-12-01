//! Issue #340: a node whose start-up compaction of `raft.redb` crashed
//! starts again. On that start it repairs the file, compacts it and serves
//! reads and writes, with no entry of the log lost or changed.
//!
//! The start-up compaction runs on the real file only. A node on a
//! `PowerCutDisk` skips it, and a running test cannot kill it at a chosen
//! point inside redb's single `compact` call. So the crash is made offline,
//! on a copy of the node's stopped log:
//!
//! 1. Pad the stopped log with pages that are then freed, below its live
//!    pages, so it is mostly empty and a compaction must move pages
//!    (`support::pad_raft_log`).
//! 2. Seed a `PowerCutDisk` with it and run redb's compaction there, with
//!    the disk dying at a chosen sync.
//! 3. Write back what a kill or a power cut leaves over the real file.
//! 4. Restart the node.
//!
//! The unit sweep in `raft::log_store` covers every sync and every cut
//! mode. This test covers the node: the start-up path, the store beside
//! the log, and serving afterwards.
mod support;
use support::*;

use graph_core::NodeKind;
use graph_server::powercut::{CutMode, PowerCutDisk};
use graph_server::raft::log_store::{LogContents, RedbLogStore};
use graph_server::testing::{ClusterTestbed, TEST_RAFT};
use graph_store::{Store, StoreRead};
use std::path::Path;

/// What the log in the file `bytes` holds, read from a copy (opening it
/// repairs it, and the original must stay as the crash left it).
fn contents_of(bytes: &[u8], scratch: &Path) -> LogContents {
    let copy = scratch.join("copy.raft.redb");
    let _ = std::fs::remove_file(&copy);
    std::fs::write(&copy, bytes).unwrap();
    let log = RedbLogStore::open(&copy).unwrap();
    let c = log.contents().unwrap();
    drop(log);
    std::fs::remove_file(&copy).unwrap();
    c
}

/// How a crashed compaction's disk is left.
#[derive(Debug, Clone, Copy)]
enum Crash {
    /// The process was killed: every write so far reaches the file.
    Kill,
    /// The power went: what `CutMode` keeps of the unsynced writes.
    PowerCut(CutMode),
}

/// Where in the compaction's syncs the disk dies.
#[derive(Debug, Clone, Copy)]
enum At {
    First,
    Middle,
    Last,
}

/// The file redb's compaction of `padded` leaves when the disk dies at
/// sync `at` (1-based, at most what a clean run makes), then `crash`.
fn crashed_image(padded: &[u8], at: u64, crash: Crash) -> Vec<u8> {
    let p = Path::new("/c340/raft.redb");
    let disk = PowerCutDisk::new();
    disk.seed(p, padded.to_vec());
    let mut db = redb::Database::builder()
        .create_with_backend(disk.open(p))
        .unwrap();
    disk.fail_at_sync(p, at);
    assert!(db.compact().is_err(), "sync {at}: the disk died");
    match crash {
        Crash::Kill => {
            let img = disk.image(p);
            drop(db);
            img
        }
        Crash::PowerCut(mode) => {
            disk.power_cut_with(Path::new("/c340"), mode);
            drop(db);
            disk.image(p)
        }
    }
}

/// How many syncs redb's compaction of `padded` makes.
fn compaction_syncs(padded: &[u8]) -> u64 {
    let p = Path::new("/c340/raft.redb");
    let disk = PowerCutDisk::new();
    disk.seed(p, padded.to_vec());
    let mut db = redb::Database::builder()
        .create_with_backend(disk.open(p))
        .unwrap();
    let opened = disk.syncs(p);
    assert!(db.compact().unwrap(), "the compaction moved pages");
    disk.syncs(p) - opened
}

fn big_file(i: usize) -> (String, Vec<u8>) {
    let mut src = format!("fn big{i}() -> u32 {{ {i} }}\n").into_bytes();
    src.extend(std::iter::repeat_n(b'/', 200 << 10));
    src.push(b'\n');
    (format!("src/big{i}.rs"), src)
}

#[test]
fn a_crash_during_the_start_up_compaction_is_repaired_on_the_next_start() {
    let _w = watchdog(
        "a_crash_during_the_start_up_compaction_is_repaired_on_the_next_start",
        TEST_LIMIT,
    );
    let scratch = tempfile::tempdir().unwrap();
    let mut tb = ClusterTestbed::with_config(1, exts(), |_, c| {
        c.raft = Some(TEST_RAFT);
    });
    let log = tb.data_dir(1).join("raft.redb");
    let mut files = 0usize;
    {
        let c = tb.client(1);
        for i in 0..6 {
            let (path, bytes) = big_file(i);
            c.index_bytes("o", "r", &path, &bytes, None).unwrap();
            files += 1;
        }
    }
    tb.node_mut(1).stop();
    // Crash points: the first sync (before any page moved), the middle of
    // the page-moving passes, and the last sync (after the copy, at the
    // final commits). The last is reached under each kind of crash.
    let cases = [
        (At::First, Crash::Kill),
        (At::Middle, Crash::Kill),
        (At::Middle, Crash::PowerCut(CutMode::Prefix { seed: 340 })),
        (At::Last, Crash::PowerCut(CutMode::Subset { seed: 340 })),
        (At::Last, Crash::PowerCut(CutMode::DropUnsynced)),
    ];
    let mut prev: Option<LogContents> = None;
    for (round, (point, crash)) in cases.into_iter().enumerate() {
        pad_raft_log(&log);
        let padded = std::fs::read(&log).unwrap();
        let syncs = compaction_syncs(&padded);
        assert!(syncs >= 12, "the compaction made only {syncs} syncs");
        let at = match point {
            At::First => 1,
            At::Middle => syncs / 2,
            At::Last => syncs,
        };
        let what = format!("round {round}: crash at sync {at} of {syncs}, {crash:?}");
        let before = padded.len() as u64;
        assert!(before > 24 << 20, "{what}: padded to {before} B");
        let want = contents_of(&padded, scratch.path());
        // No entry the node had before the last round was lost or changed
        // since (it may have appended, and purged below a snapshot).
        if let Some(prev) = &prev {
            let first = want.entries.keys().next().copied().unwrap_or(u64::MAX);
            for (i, bytes) in &prev.entries {
                if *i >= first {
                    assert_eq!(want.entries.get(i), Some(bytes), "{what}: entry {i}");
                }
            }
            assert!(
                want.entries.keys().last() >= prev.entries.keys().last(),
                "{what}"
            );
        }
        let crashed = crashed_image(&padded, at, crash);
        assert_eq!(
            contents_of(&crashed, scratch.path()),
            want,
            "{what}: the crash changed the log"
        );
        std::fs::write(&log, &crashed).unwrap();
        // The restart repairs the file (its open), compacts it, and serves.
        tb.node_mut(1).restart();
        let after = std::fs::metadata(&log).unwrap().len();
        assert!(
            after < before / 2,
            "{what}: compacted at start-up: {before} B -> {after} B"
        );
        let c = tb.client(1);
        assert_eq!(c.count_nodes(NodeKind::File).unwrap(), files, "{what}");
        let (path, bytes) = small_file(round);
        c.index_bytes("o", "r", &path, &bytes, None).unwrap();
        files += 1;
        assert_eq!(c.count_nodes(NodeKind::File).unwrap(), files, "{what}");
        drop(c);
        tb.node_mut(1).stop();
        // The crash left no stray file beside the log.
        let mut names: Vec<String> = std::fs::read_dir(tb.data_dir(1))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("raft"))
            .collect();
        names.sort();
        assert_eq!(names, ["raft.redb"], "{what}");
        prev = Some(want);
    }
}
