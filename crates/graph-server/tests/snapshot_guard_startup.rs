//! Issue #348: openraft rebuilds a snapshot inside `Raft::new` when there
//! is none on disk and the log was purged; that build went around the disk
//! guard and started a full copy of the store on a nearly full volume.
//! Every build now checks the guard first. At start-up a refusal is logged,
//! no copy is started, the node starts and serves, and the snapshot policy
//! builds the snapshot once space frees up.
//!
//! Its own test binary: it installs a global log subscriber to read what
//! the server logged (from the testbed's runtime threads).
mod support;
use support::*;

use graph_core::NodeKind;
use graph_server::testing::{ClusterTestbed, CLUSTER_WAIT, TEST_RAFT};
use graph_server::RaftSettings;
use graph_store::{Store, StoreRead};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Buf {
    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
    fn since(&self, from: usize) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()[from..]).into_owned()
    }
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + CLUSTER_WAIT;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn snapshot_files(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_startup_rebuild_without_room_is_refused_and_the_node_serves() {
    let _w = watchdog(
        "a_startup_rebuild_without_room_is_refused_and_the_node_serves",
        TEST_LIMIT,
    );
    let logs = Buf::default();
    let w = logs.clone();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("graph_server=info"))
        .with_ansi(false)
        .with_writer(move || w.clone())
        .try_init()
        .expect("this binary's only test installs the log subscriber");

    // `--min-free-disk 0`: writes are never refused, and a snapshot build
    // still needs room for one copy of the store.
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let f2 = Arc::clone(&free);
    let mut tb = ClusterTestbed::with_config(1, exts(), move |_, c| {
        c.raft = Some(RaftSettings {
            snapshot_log_entries: 5,
            log_keep_entries: 2,
            purge_batch_size: 1,
            ..TEST_RAFT
        });
        let f = Arc::clone(&f2);
        c.min_free_disk = 0;
        c.free_space_probe = Some(Arc::new(move |_| Some(f.load(Ordering::SeqCst))));
    });
    let c = tb.client(1);
    for i in 0..12 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    drop(c);
    let raft = tb.node(1).raft().unwrap().raft.clone();
    wait_until("a snapshot and a purged log", || {
        let m = raft.metrics().borrow().clone();
        m.snapshot.is_some() && m.purged.is_some()
    });
    drop(raft);
    tb.node_mut(1).stop();

    // The snapshot folder is gone, the log purged, and less than one copy
    // of the store is free.
    let snaps = tb.data_dir(1).join("snapshots");
    std::fs::remove_dir_all(&snaps).unwrap();
    free.store(1, Ordering::SeqCst);
    let mark = logs.len();
    tb.node_mut(1).restart();

    let after = logs.since(mark);
    assert!(
        after.contains("snapshot build refused by the disk guard"),
        "the refusal is logged:\n{after}"
    );
    assert!(
        !after.contains("snapshot build started"),
        "no copy of the store was started:\n{after}"
    );
    let node = tb.node(1).raft().unwrap();
    let st = node.snapshots.build_state();
    assert!(st.failed >= 1, "{st:?}");
    assert!(
        graph_proto::error::is_disk_full(st.last_error.as_deref().unwrap_or("")),
        "{st:?}"
    );
    assert_eq!(node.snapshots.built(), 0);
    let left: Vec<_> = snapshot_files(&snaps)
        .into_iter()
        .filter(|n| n.starts_with("snap"))
        .collect();
    assert!(left.is_empty(), "no snapshot file written: {left:?}");

    // The node started and keeps serving reads and writes.
    let raft = node.raft.clone();
    assert!(raft.metrics().borrow().running_state.is_ok());
    let c = tb.client(1);
    assert_eq!(c.count_nodes(NodeKind::File).unwrap(), 12);
    let f = small_file(12);
    c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    assert_eq!(c.count_nodes(NodeKind::File).unwrap(), 13);
    assert!(raft.metrics().borrow().running_state.is_ok());
    assert!(
        logs.since(mark).matches("snapshot build started").count() == 0,
        "still no copy while the disk is full"
    );

    // Space frees up: the snapshot policy builds the snapshot (the "not
    // built" answer at start-up did not wedge openraft).
    free.store(u64::MAX, Ordering::SeqCst);
    wait_until("the snapshot once space is free", || {
        raft.metrics().borrow().snapshot.is_some()
    });
    assert!(snapshot_files(&snaps).iter().any(|n| n.ends_with(".meta")));
    assert_eq!(c.count_nodes(NodeKind::File).unwrap(), 13);
}
