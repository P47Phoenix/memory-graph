//! Issue #480: a follower that stops anywhere inside a snapshot install
//! starts again and catches up. openraft asks for the log's purge as soon as
//! it has queued the install, so a purge done at once would leave a node
//! with the old store and none of the entries above it. The log holds that
//! purge back until the store is the snapshot's.
//!
//! Here the install fails at each step in process, with the state on disk
//! checked; `cluster_e2e` kills real processes at the same steps.
mod support;
use support::*;

use graph_core::NodeKind;
use graph_server::raft::log_store::RedbLogStore;
use graph_server::raft::snapshot_dir::InstallStep;
use graph_server::testing::{ClusterTestbed, CLUSTER_WAIT, TEST_RAFT};
use graph_server::RaftSettings;
use graph_store::{Store, StoreRead, V2Store};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

type MetricsRx =
    tokio::sync::watch::Receiver<openraft::RaftMetrics<u64, openraft::impls::BasicNode>>;

const KNOBS: RaftSettings = RaftSettings {
    snapshot_log_entries: u64::MAX,
    snapshot_log_bytes: u64::MAX,
    log_keep_entries: 0,
    purge_batch_size: 1,
    ..TEST_RAFT
};

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + CLUSTER_WAIT;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// `(the store's applied index, the log's purge point)` of a stopped node.
fn on_disk(dir: &Path) -> (u64, u64) {
    let store = V2Store::open(dir.join("graph.redb")).unwrap();
    let log = RedbLogStore::open(&dir.join("raft.redb")).unwrap();
    (
        store.raft_marker().unwrap().map_or(0, |m| m.index),
        log.last_purged_index().unwrap().unwrap_or(0),
    )
}

/// Three nodes, the third (returned) stopped and behind what the others'
/// logs still hold; with the index of the snapshot it will be sent.
fn cluster_with_a_laggard() -> (ClusterTestbed, u64, u64) {
    let mut tb = ClusterTestbed::with_config(3, exts(), |_, c| c.raft = Some(KNOBS));
    tb.form();
    let leader = tb.leader();
    let laggard = tb.ids().into_iter().find(|i| *i != leader).unwrap();
    write(&tb, 0);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    tb.node_mut(laggard).stop();
    let snap = leave_behind(&tb, laggard, 1);
    (tb, laggard, snap)
}

fn write(tb: &ClusterTestbed, i: usize) {
    let (path, bytes) = small_file(i);
    tb.write_via_leader(|c| c.index_bytes("o", "r", &path, &bytes, None).unwrap());
}

/// Write file `i` with `laggard` down, then purge every other node's log up
/// to a snapshot that holds it (whichever of them leads later). `laggard` is
/// cut off meanwhile: an append to it that runs on past openraft's timeout
/// (`GrpcNetwork::transfer`) would hand it the entry after its restart, and it
/// would need no snapshot.
fn leave_behind(tb: &ClusterTestbed, laggard: u64, i: usize) -> u64 {
    let others: Vec<u64> = tb.ids().into_iter().filter(|id| *id != laggard).collect();
    tb.partition(&[laggard], &others);
    write(tb, i);
    let upto = tb.leader_last_log_index();
    let mut snap = 0;
    for id in others {
        wait_until("the entry on every running node", || {
            tb.node(id).applied_index() >= upto
        });
        tb.client(id).admin_trigger_snapshot(None).unwrap();
        let node = tb.node(id).raft().unwrap().clone();
        wait_until("the purge", || {
            node.metrics().purged.is_some_and(|p| p.index >= upto)
        });
        snap = node.metrics().purged.unwrap().index;
    }
    tb.heal();
    snap
}

#[test]
fn an_install_that_dies_at_any_step_leaves_a_node_that_starts_again() {
    let (mut tb, laggard, _) = cluster_with_a_laggard();
    let steps = &InstallStep::ALL[2..]; // before these openraft knows nothing
    assert_eq!(steps[0], InstallStep::HandedOver);
    for (k, &step) in steps.iter().enumerate() {
        let snap = leave_behind(&tb, laggard, 2 + k);
        let (before, _) = on_disk(&tb.data_dir(laggard));
        assert!(before < snap, "{step:?}: the store is behind the snapshot");
        // The node's Raft metrics, for the hook: it dies only once openraft
        // has the purge behind it. (Not the node itself, which would keep
        // its own files open: it owns the hook.)
        let metrics = Arc::new(OnceLock::new());
        let died = Arc::new(Mutex::new(false));
        let hook = {
            let (metrics, died) = (Arc::clone(&metrics), Arc::clone(&died));
            move |at: InstallStep| {
                if at != step {
                    return;
                }
                wait_until("openraft's purge", || {
                    let m: Option<&MetricsRx> = metrics.get();
                    let purged = m.and_then(|m| m.borrow().purged);
                    purged.is_some_and(|p| p.index >= snap)
                });
                *died.lock().unwrap() = true;
                panic!("testing: the install dies at {step:?}");
            }
        };
        tb.node_mut(laggard).config_mut().testing_install_hook = Some(Arc::new(hook));
        tb.node_mut(laggard).restart();
        let _ = metrics.set(tb.node(laggard).raft().unwrap().raft.metrics());
        tb.node(laggard).wait_fatal(CLUSTER_WAIT);
        assert!(*died.lock().unwrap(), "{step:?}: the hook ended the node");
        tb.node_mut(laggard).config_mut().testing_install_hook = None;
        tb.node_mut(laggard).stop();

        let (store, purged) = on_disk(&tb.data_dir(laggard));
        assert!(
            store >= purged,
            "{step:?}: the log is purged to {purged}, the store is at {store}"
        );
        let swapped = !matches!(step, InstallStep::HandedOver | InstallStep::Staged);
        assert_eq!(store, if swapped { snap } else { before }, "{step:?}");
        let done = step == InstallStep::Purged;
        assert_eq!(purged >= snap, done, "{step:?}: purged to {purged}");

        tb.node_mut(laggard).restart();
        tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
        let leader = tb.leader();
        assert_eq!(
            summary(&tb.client(laggard)),
            summary(&tb.client(leader)),
            "{step:?}"
        );
        assert_eq!(
            tb.client(laggard).count_nodes(NodeKind::File).unwrap(),
            3 + k,
            "{step:?}"
        );
        tb.node_mut(laggard).stop();
    }
}

/// No kill is needed for #480: a graceful stop waits for the Raft core, not
/// for its install, and closes the store. An install that has not reached the
/// swap by then fails, and must leave the log as it was.
#[test]
fn a_stop_that_closes_the_store_before_the_swap_leaves_a_node_that_starts_again() {
    let (mut tb, laggard, snap) = cluster_with_a_laggard();
    let (before, _) = on_disk(&tb.data_dir(laggard));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release, release_rx) = std::sync::mpsc::channel::<()>();
    let held = Mutex::new(Some((entered_tx, release_rx)));
    tb.node_mut(laggard).config_mut().testing_install_hook = Some(Arc::new(move |at| {
        if at != InstallStep::Staged {
            return;
        }
        // Only the first install waits.
        let first = held.lock().unwrap().take();
        if let Some((entered, release)) = first {
            entered.send(()).unwrap();
            let _ = release.recv_timeout(CLUSTER_WAIT);
        }
    }));
    tb.node_mut(laggard).restart();
    entered_rx.recv_timeout(CLUSTER_WAIT).expect("an install");
    let node = tb.node(laggard).raft().unwrap().clone();
    wait_until("openraft's purge", || {
        node.metrics().purged.is_some_and(|p| p.index >= snap)
    });
    let slot = Arc::clone(tb.node(laggard).slot().unwrap());
    let snaps = Arc::clone(&node.snapshots);
    drop(node);
    let releaser = std::thread::spawn(move || {
        wait_until("the stop to close the store", || {
            slot.with_store(|_| Ok(())).is_err()
        });
        release.send(()).unwrap();
    });
    tb.node_mut(laggard).stop();
    releaser.join().unwrap();
    assert_eq!(snaps.installed(), 0, "the install could not swap the store");
    drop(snaps);
    let (store, purged) = on_disk(&tb.data_dir(laggard));
    assert_eq!(store, before);
    assert!(
        purged <= store,
        "purged to {purged}, the store is at {store}"
    );
    tb.node_mut(laggard).restart();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert_eq!(tb.client(laggard).count_nodes(NodeKind::File).unwrap(), 2);
}

/// An install that completes leaves the log purged on disk by the time
/// openraft hears of it, as before.
#[test]
fn a_completed_install_purges_the_log() {
    let (mut tb, laggard, snap) = cluster_with_a_laggard();
    tb.node_mut(laggard).restart();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert_eq!(tb.node(laggard).raft().unwrap().snapshots_installed(), 1);
    // Entries above the snapshot are appended and applied as usual.
    write(&tb, 2);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    tb.node_mut(laggard).stop();
    let (store, purged) = on_disk(&tb.data_dir(laggard));
    assert_eq!(purged, snap);
    assert!(store > snap);
}

/// What the start-up refusal is for stays refused: an operator puts an old
/// `graph.redb` back under a log that was purged past it.
#[test]
fn an_old_store_put_back_by_hand_is_still_refused() {
    let (mut tb, laggard, snap) = cluster_with_a_laggard();
    let store = tb.data_dir(laggard).join("graph.redb");
    let old = tb.root().join("old-graph.redb");
    std::fs::copy(&store, &old).unwrap();
    tb.node_mut(laggard).restart();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    tb.node_mut(laggard).stop();
    // The operator keeps the live store: a start, refused or not, must not
    // delete the only copy of it.
    let aside = tb.data_dir(laggard).join("graph.redb.old");
    std::fs::rename(&store, &aside).unwrap();
    let live = std::fs::read(&aside).unwrap();
    std::fs::copy(&old, &store).unwrap();
    let dir = tb.data_dir(laggard);
    let files = || {
        let mut v = Vec::new();
        for d in [dir.clone(), dir.join("snapshots")] {
            let rd = std::fs::read_dir(d).unwrap();
            v.extend(
                rd.map(|e| e.unwrap().path())
                    .filter(|p| !p.ends_with("LOCK")),
            );
        }
        v.sort();
        v
    };
    let before = files();
    let e = tb.node_mut(laggard).try_restart().unwrap_err().to_string();
    assert!(
        e.contains("older than its Raft log")
            && e.contains(&format!("the Raft log was purged up to index {snap}")),
        "{e}"
    );
    assert_eq!(files(), before, "a refused start deletes nothing");
    assert!(std::fs::read(&aside).unwrap() == live);

    // Put back, it starts; one that stays beside the store is left alone.
    std::fs::copy(&aside, &store).unwrap();
    tb.node_mut(laggard).restart();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert!(std::fs::read(&aside).unwrap() == live);
}

/// What a killed install leaves behind is a full copy of the store. With it
/// still there a nearly full volume would refuse the leader's snapshot, or
/// the start-up repair, for good. The disk here has room for exactly what is
/// needed without the leftovers.
#[test]
fn what_a_killed_install_leaves_is_removed_at_the_start() {
    for (step, half_copies) in [
        // The next install: the received file and its staged copy.
        (InstallStep::Staged, 5),
        // The start-up repair: a snapshot of the swapped store.
        (InstallStep::Renamed, 3),
    ] {
        let (mut tb, laggard, _) = cluster_with_a_laggard();
        let dir = tb.data_dir(laggard);
        let leftovers = || {
            let files = |d: &Path| -> Vec<_> {
                let rd = std::fs::read_dir(d).into_iter().flatten().flatten();
                rd.map(|e| e.path()).collect()
            };
            let mut all = files(&dir);
            all.extend(files(&dir.join("snapshots")));
            all.retain(|p| {
                let n = p.file_name().unwrap().to_string_lossy().to_string();
                n.ends_with(".tmp")
                    || (n.starts_with("snap-")
                        && n.ends_with(".redb")
                        && !p.with_extension("meta").exists())
            });
            all.sort();
            all
        };
        tb.node_mut(laggard).config_mut().testing_install_hook = Some(Arc::new(move |at| {
            if at == step {
                panic!("testing: the install dies at {step:?}");
            }
        }));
        tb.node_mut(laggard).restart();
        tb.node(laggard).wait_fatal(CLUSTER_WAIT);
        tb.node_mut(laggard).stop();
        let left = leftovers();
        assert!(!left.is_empty(), "{step:?}");

        // The snapshot it was sent.
        let sent = tb.data_dir(tb.leader()).join("snapshots");
        let copy = std::fs::read_dir(&sent)
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .max()
            .unwrap();
        eprintln!("{step:?}: a copy is {copy} bytes, left: {left:?}");
        let cfg = tb.node_mut(laggard).config_mut();
        cfg.testing_install_hook = None;
        let d = dir.clone();
        cfg.free_space_probe = Some(Arc::new(move |_| {
            let taken: u64 = std::iter::once(d.join("graph.redb.install.tmp"))
                .chain(
                    std::fs::read_dir(d.join("snapshots"))
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|e| e.path()),
                )
                .filter_map(|p| std::fs::metadata(p).ok())
                .map(|m| m.len())
                .sum();
            Some((copy * half_copies / 2).saturating_sub(taken))
        }));
        tb.node_mut(laggard).restart();
        tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
        let files = tb.client(laggard).count_nodes(NodeKind::File).unwrap();
        assert_eq!(files, 2, "{step:?}");
        tb.node_mut(laggard).stop();
        assert_eq!(leftovers(), Vec::<std::path::PathBuf>::new(), "{step:?}");
    }
}
