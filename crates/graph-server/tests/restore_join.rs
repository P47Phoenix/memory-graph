//! A restored node's store holds data that its Raft log does not: the log of
//! a new cluster starts at 0. Members that join it must still get all of it,
//! whatever happened between the restore and the join.
mod support;
use support::*;

use graph_client::{ClientConfig, ReadMode, RemoteStore};
use graph_core::NodeKind;
use graph_server::raft::node::JOINER_SNAPSHOT_WAIT;
use graph_server::testing::{ClusterTestbed, DeadAddr, CLUSTER_WAIT, TEST_RAFT};
use graph_server::{InitMode, JoinSpec, RaftSettings, ServeConfig};
use graph_store::{open_store, Store, StoreRead};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const FILES: usize = 8;

/// A store file as `cluster snapshot --out` leaves it: no `.meta` beside it.
fn backup(dir: &Path) -> PathBuf {
    let p = dir.join("backup.redb");
    let s = open_store(&p, exts()).unwrap();
    for i in 0..FILES {
        let f = small_file(i);
        s.index_bytes("o", "restored", &f.0, &f.1, None).unwrap();
    }
    p
}

/// Node 1 restored from `snap`, alone.
fn restored(n: usize, snap: &Path, tweak: impl Fn(u64, &mut ServeConfig)) -> ClusterTestbed {
    ClusterTestbed::with_config(n, exts(), |id, c| {
        if id == 1 {
            c.init = InitMode::Bootstrap {
                restore: Some(snap.to_path_buf()),
            };
        }
        tweak(id, c);
    })
}

/// A restart does not restore again: the same start without `--restore`.
fn restart(tb: &mut ClusterTestbed) {
    tb.node_mut(1).config_mut().init = InitMode::Restart;
    tb.node_mut(1).restart();
}

fn join_cfg(tb: &ClusterTestbed, id: u64, auto_promote: bool) -> ServeConfig {
    let mut spec = JoinSpec::new(tb.node(1).endpoint());
    spec.auto_promote = auto_promote;
    spec.timeout = Duration::from_secs(20);
    tb.node_config(id, InitMode::Join(spec))
}

fn join(tb: &mut ClusterTestbed, id: u64) {
    let cfg = join_cfg(tb, id, true);
    tb.add_node(id, cfg, exts()).unwrap();
}

fn write(tb: &ClusterTestbed, i: usize) {
    let f = small_file(i);
    tb.client(tb.leader())
        .index_bytes("o", "restored", &f.0, &f.1, None)
        .unwrap();
}

/// Everything a store says about the files `0..files`, down to the tokens.
/// (Node ids are per store, so not those.)
fn contents(s: &dyn StoreRead, files: usize) -> String {
    let mut out = format!("{:?}", summary(s));
    for i in 0..files {
        let path = small_file(i).0;
        let tokens = s
            .file_tokens("o", "restored", &path)
            .unwrap()
            .unwrap_or_else(|| panic!("`{path}` is missing"));
        for t in tokens {
            out.push_str(&format!("\n{path} {:?} {:?} {:?}", t.kind, t.name, t.span));
        }
    }
    out
}

/// Each of `nodes`, asked itself, holds the files `0..files`, all the same.
fn assert_all_hold(tb: &ClusterTestbed, nodes: &[u64], files: usize) {
    let last = tb.leader_last_log_index();
    for n in nodes {
        wait_node_applied(&tb.client(*n), last);
    }
    let counts: Vec<_> = nodes
        .iter()
        .map(|n| (*n, tb.client(*n).count_nodes(NodeKind::File).unwrap()))
        .collect();
    // For a failure: how each node got what it has.
    let how: Vec<_> = nodes
        .iter()
        .map(|n| {
            let raft = tb.node(*n).raft().unwrap();
            let purged = raft.metrics().purged.map(|l| l.index);
            (*n, purged, raft.snapshots_installed())
        })
        .collect();
    assert!(
        counts.iter().all(|(_, c)| *c == files),
        "files per node, {files} expected: {counts:?}; log purged up to, snapshots installed: \
         {how:?}"
    );
    let first = contents(&tb.client(nodes[0]), files);
    for n in &nodes[1..] {
        assert_eq!(contents(&tb.client(*n), files), first, "node {n}");
    }
}

/// The issue as reported: restore, two members join and become voters, the
/// restored node goes away. Writes before, between and after the joins.
#[test]
fn members_that_join_a_restored_node_get_its_data() {
    let _w = watchdog("members_that_join_a_restored_node", TEST_LIMIT);
    let root = tempfile::tempdir().unwrap();
    let mut tb = restored(1, &backup(root.path()), |_, _| {});
    write(&tb, FILES);
    join(&mut tb, 2);
    write(&tb, FILES + 1);
    join(&mut tb, 3);
    write(&tb, FILES + 2);
    tb.wait_voters(&[1, 2, 3], CLUSTER_WAIT);
    let files = FILES + 3;
    assert_all_hold(&tb, &[1, 2, 3], files);
    let before = contents(&tb.client(1), files);

    tb.node_mut(1).stop();
    let mut c = ClientConfig::new(tb.node(tb.leader()).endpoint());
    c.read_mode = ReadMode::Linearizable;
    let c = RemoteStore::connect(c).unwrap();
    assert_eq!(contents(&c, files), before, "without the restored node");
    // Back again, it is one of them.
    restart(&mut tb);
    write(&tb, files);
    assert_all_hold(&tb, &[1, 2, 3], files + 1);
}

/// `cluster add-learner` and `promote` are another way in than `--join`.
#[test]
fn learners_added_to_a_restored_node_get_its_data() {
    let _w = watchdog("learners_added_to_a_restored_node", TEST_LIMIT);
    let root = tempfile::tempdir().unwrap();
    let mut tb = restored(3, &backup(root.path()), |_, _| {});
    let c = tb.client(1);
    c.admin_add_learner(2, &tb.node(2).endpoint(), true)
        .unwrap();
    assert_all_hold(&tb, &[1, 2], FILES);
    write(&tb, FILES);
    c.admin_add_learner(3, &tb.node(3).endpoint(), true)
        .unwrap();
    assert_all_hold(&tb, &[1, 2, 3], FILES + 1);
    tb.form();
    assert_all_hold(&tb, &[1, 2, 3], FILES + 1);
}

/// The restored node stops, or dies, at each point before the join: between
/// `node.json` and the start of its Raft log, right after the start, and
/// after writes (also how a node looks that an older version restored).
#[test]
fn a_restart_between_restore_and_join_keeps_the_data_for_the_members() {
    let _w = watchdog("a_restart_between_restore_and_join", TEST_LIMIT);
    let root = tempfile::tempdir().unwrap();
    let snap = backup(root.path());
    for step in ["node.json", "killed", "stopped after a write"] {
        let mut tb = ClusterTestbed::new(1, exts());
        // Node 9 is the restored one here: its first start may fail.
        let mut cfg = tb.node_config(
            9,
            InitMode::Bootstrap {
                restore: Some(snap.clone()),
            },
        );
        let mut files = FILES;
        if step == "node.json" {
            cfg.testing.fail_after_node_json = true;
            let e = tb.add_node(9, cfg.clone(), exts()).unwrap_err();
            assert!(e.to_string().contains("failpoint"), "{e}");
            cfg.testing.fail_after_node_json = false;
            cfg.init = InitMode::Restart;
            tb.add_node(9, cfg, exts()).unwrap();
        } else {
            tb.add_node(9, cfg, exts()).unwrap();
            if step == "killed" {
                tb.node_mut(9).kill();
            } else {
                let f = small_file(files);
                tb.client(9)
                    .index_bytes("o", "restored", &f.0, &f.1, None)
                    .unwrap();
                files += 1;
                tb.node_mut(9).stop();
            }
            tb.node_mut(9).config_mut().init = InitMode::Restart;
            tb.node_mut(9).restart();
        }
        let mut spec = JoinSpec::new(tb.node(9).endpoint());
        spec.timeout = Duration::from_secs(20);
        let cfg = tb.node_config(2, InitMode::Join(spec));
        tb.add_node(2, cfg, exts()).unwrap();
        let applied = tb.client(9).admin_status().unwrap().applied_index;
        let joined = tb.client(2);
        wait_node_applied(&joined, applied);
        assert_eq!(
            contents(&joined, files),
            contents(&tb.client(9), files),
            "{step}"
        );
    }
}

/// A snapshot that is there already is what the members get: no second copy
/// of the store is made for them, and the entries above it stay in the log.
#[test]
fn a_join_reuses_the_snapshot_there_is() {
    let _w = watchdog("a_join_reuses_the_snapshot", TEST_LIMIT);
    let root = tempfile::tempdir().unwrap();
    let mut tb = restored(1, &backup(root.path()), |_, _| {});
    let builds = |tb: &ClusterTestbed| tb.node(1).raft().unwrap().snapshots.build_state().started;
    let at = tb
        .client(1)
        .admin_trigger_snapshot(None)
        .unwrap()
        .last_applied_index;
    let before = builds(&tb);
    write(&tb, FILES);
    join(&mut tb, 2);
    join(&mut tb, 3);
    tb.wait_voters(&[1, 2, 3], CLUSTER_WAIT);
    assert_all_hold(&tb, &[1, 2, 3], FILES + 1);
    assert_eq!(builds(&tb), before);
    let m = tb.node(1).raft().unwrap().metrics();
    assert!(m.purged.unwrap().index <= at, "{:?}", m.purged);
    for n in [2, 3] {
        assert_eq!(tb.node(n).raft().unwrap().snapshots_installed(), 1);
    }
}

/// Without room for the snapshot nobody is added, and the refusal says why;
/// the restored node goes on alone, and a join works once there is room.
#[test]
fn without_room_for_a_snapshot_the_join_is_refused() {
    let _w = watchdog("without_room_for_a_snapshot", TEST_LIMIT);
    let root = tempfile::tempdir().unwrap();
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let probe = Arc::clone(&free);
    let mut tb = restored(1, &backup(root.path()), move |_, c| {
        let probe = Arc::clone(&probe);
        c.free_space_probe = Some(Arc::new(move |_| Some(probe.load(Ordering::SeqCst))));
        c.raft = Some(RaftSettings {
            snapshot_retry_ms: 200,
            ..TEST_RAFT
        });
    });
    free.store(1000, Ordering::SeqCst);
    let cfg = join_cfg(&tb, 2, true);
    let e = tb.add_node(2, cfg, exts()).unwrap_err().to_string();
    assert!(e.contains("disk full") && e.contains("snapshot"), "{e}");
    assert_eq!(tb.membership(1).0.len(), 1);
    assert!(tb.membership(1).1.is_empty());
    free.store(u64::MAX, Ordering::SeqCst);
    write(&tb, FILES);
    // Another node: node 2 would have to come back at the port it had.
    join(&mut tb, 3);
    tb.wait_voters(&[1, 3], CLUSTER_WAIT);
    assert_all_hold(&tb, &[1, 3], FILES + 1);
}

/// Two nodes that ask at the same moment share one snapshot.
#[test]
fn two_joins_at_once_share_one_snapshot() {
    let _w = watchdog("two_joins_at_once", TEST_LIMIT);
    let root = tempfile::tempdir().unwrap();
    let tb = restored(3, &backup(root.path()), |_, _| {});
    std::thread::scope(|s| {
        for id in [2, 3] {
            let tb = &tb;
            s.spawn(move || {
                tb.client(1)
                    .admin_add_learner(id, &tb.node(id).endpoint(), true)
                    .unwrap()
            });
        }
    });
    assert_all_hold(&tb, &[1, 2, 3], FILES);
    assert_eq!(
        tb.node(1).raft().unwrap().snapshots.build_state().started,
        1
    );
}

/// Node 1 restored, its snapshot builds taking longer than one request to
/// join waits; and how long that is.
fn slow_to_build(root: &Path) -> (ClusterTestbed, Duration) {
    let tb = restored(1, &backup(root), |_, _| {});
    let long = JOINER_SNAPSHOT_WAIT + Duration::from_secs(2);
    tb.node(1)
        .raft()
        .unwrap()
        .snapshots
        .set_build_hook(Some(Arc::new(move |_| {
            std::thread::sleep(long);
            Ok(())
        })));
    (tb, long)
}

fn assert_joined_with_one_build(tb: &ClusterTestbed) {
    let snapshots = &tb.node(1).raft().unwrap().snapshots;
    assert_eq!(snapshots.build_state().started, 1);
    tb.wait_voters(&[1, 2], CLUSTER_WAIT);
    assert_all_hold(tb, &[1, 2], FILES);
}

/// A store so large that the snapshot takes longer than one request to join
/// waits: the joining node asks again and finds it, and no second build is
/// started beside the first.
#[test]
fn a_join_outlasts_a_long_snapshot_build() {
    let _w = watchdog("a_join_outlasts_a_long_snapshot_build", TEST_LIMIT);
    let root = tempfile::tempdir().unwrap();
    let (mut tb, long) = slow_to_build(root.path());
    let mut cfg = join_cfg(&tb, 2, true);
    if let InitMode::Join(spec) = &mut cfg.init {
        spec.timeout = long * 3;
    }
    let started = Instant::now();
    tb.add_node(2, cfg, exts()).unwrap();
    assert!(started.elapsed() >= long);
    assert_joined_with_one_build(&tb);
}

/// The joining node gives up before the snapshot is there
/// (`--join-timeout`); started again with the same command, it joins.
#[test]
fn a_join_that_gave_up_during_the_build_is_resumed() {
    let _w = watchdog("a_join_that_gave_up_during_the_build", TEST_LIMIT);
    let root = tempfile::tempdir().unwrap();
    let (mut tb, _) = slow_to_build(root.path());
    let mut cfg = join_cfg(&tb, 2, true);
    let InitMode::Join(spec) = &mut cfg.init else {
        unreachable!()
    };
    spec.timeout = Duration::from_secs(1);
    let port = DeadAddr::reserve();
    cfg.listen = port.to_string().parse().unwrap();
    drop(port);
    let e = tb.add_node(2, cfg.clone(), exts()).unwrap_err().to_string();
    assert!(e.contains("still building the snapshot"), "{e}");
    assert_eq!(tb.membership(1).0.len(), 1);
    assert!(tb.membership(1).1.is_empty());
    tb.add_node(2, cfg, exts()).unwrap();
    assert_joined_with_one_build(&tb);
}
