//! A restored node's store holds data that its Raft log does not: the log of
//! a new cluster starts at 0. Members that join it must still get all of it,
//! whatever happened between the restore and the join.
mod support;
use support::*;

use graph_client::{ClientConfig, ReadMode, RemoteStore};
use graph_core::NodeKind;
use graph_proto::pb::admin_client::AdminClient;
use graph_server::raft::node::JOINER_SNAPSHOT_WAIT;
use graph_server::testing::{ClusterTestbed, DeadAddr, CLUSTER_WAIT, TEST_RAFT};
use graph_server::{InitMode, JoinSpec, RaftSettings, ServeConfig};
use graph_store::{open_store, Store, StoreError, StoreRead};
use std::net::SocketAddr;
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

/// An address for a node that must have the same one twice.
fn free_port() -> SocketAddr {
    DeadAddr::reserve().to_string().parse().unwrap()
}

/// What an older version did: `id` is added without any snapshot.
fn add_without_snapshot(tb: &ClusterTestbed, id: u64, addr: &str) {
    let raft = tb.node(1).raft().unwrap().raft.clone();
    let node = openraft::BasicNode::new(addr);
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(raft.add_learner(id, node, false))
        .unwrap();
}

/// The builds that node 1 started.
fn builds(tb: &ClusterTestbed) -> u64 {
    tb.node(1).raft().unwrap().snapshots.build_state().started
}

/// Each snapshot build of node 1 takes `long`, then ends with `end`.
fn slow_builds(tb: &ClusterTestbed, long: Duration, end: fn() -> Result<(), StoreError>) {
    let snapshots = &tb.node(1).raft().unwrap().snapshots;
    snapshots.set_build_hook(Some(Arc::new(move |_| {
        std::thread::sleep(long);
        end()
    })));
}

fn no_build_runs(tb: &ClusterTestbed) -> bool {
    !tb.node(1).raft().unwrap().snapshots.build_state().running()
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

/// `cluster snapshot` in the one-off run that restores, then a restart: the
/// snapshot is still the one that the members get.
#[test]
fn a_snapshot_made_before_a_restart_is_reused() {
    let _w = watchdog("a_snapshot_made_before_a_restart", TEST_LIMIT);
    let root = tempfile::tempdir().unwrap();
    let mut tb = restored(1, &backup(root.path()), |_, _| {});
    tb.client(1).admin_trigger_snapshot(None).unwrap();
    tb.node_mut(1).stop();
    restart(&mut tb);
    join(&mut tb, 2);
    tb.wait_voters(&[1, 2], CLUSTER_WAIT);
    assert_all_hold(&tb, &[1, 2], FILES);
    assert_eq!(builds(&tb), 0, "since the restart");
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
    assert_eq!(builds(&tb), 1);
}

/// Node 1 restored, its snapshot builds taking longer than one request to
/// join waits; and how long that is.
fn slow_to_build(root: &Path) -> (ClusterTestbed, Duration) {
    let tb = restored(1, &backup(root), |_, _| {});
    let long = JOINER_SNAPSHOT_WAIT + Duration::from_secs(2);
    slow_builds(&tb, long, || Ok(()));
    (tb, long)
}

fn assert_joined_with_one_build(tb: &ClusterTestbed) {
    assert_eq!(builds(tb), 1);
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
    cfg.listen = free_port();
    let started = Instant::now();
    let e = tb.add_node(2, cfg.clone(), exts()).unwrap_err().to_string();
    assert!(e.contains("no answer within"), "{e}");
    assert!(started.elapsed() < JOINER_SNAPSHOT_WAIT, "not within 1 s");
    assert_eq!(tb.membership(1).0.len(), 1);
    assert!(tb.membership(1).1.is_empty());
    if let InitMode::Join(spec) = &mut cfg.init {
        spec.timeout = JOINER_SNAPSHOT_WAIT * 6;
    }
    tb.add_node(2, cfg, exts()).unwrap();
    assert_joined_with_one_build(&tb);
}

/// Node 1 restored, upgraded, with a learner 2 that an older version added and
/// that never received anything; and where node 2 is to run.
fn with_old_learner(root: &Path, hold_back: bool) -> (ClusterTestbed, SocketAddr) {
    let mut tb = restored(1, &backup(root), |_, _| {});
    let addr = free_port();
    if hold_back {
        tb.drop_append_entries_to(2);
    }
    add_without_snapshot(&tb, 2, &addr.to_string());
    tb.node_mut(1).stop();
    restart(&mut tb);
    write(&tb, FILES);
    (tb, addr)
}

/// Such a learner, started (or added) again, gets the data if nothing of the
/// log reaches it before the leader has answered. This holds back every
/// AppendEntries to it until then, which nothing does outside of a test: see
/// the next one.
#[test]
fn a_learner_that_an_older_version_added_gets_the_data_if_it_has_no_log_yet() {
    let _w = watchdog("a_learner_that_an_older_version_added", TEST_LIMIT);
    for again in ["--join", "add-learner"] {
        let root = tempfile::tempdir().unwrap();
        let (mut tb, addr) = with_old_learner(root.path(), true);
        if again == "--join" {
            let mut cfg = join_cfg(&tb, 2, true);
            cfg.listen = addr;
            tb.add_node(2, cfg, exts()).unwrap();
            tb.heal();
        } else {
            let mut cfg = tb.node_config(2, InitMode::Uninitialized);
            cfg.listen = addr;
            tb.add_node(2, cfg, exts()).unwrap();
            let c = tb.client(1);
            c.admin_add_learner(2, &addr.to_string(), false).unwrap();
            tb.heal();
            assert_all_hold(&tb, &[1, 2], FILES + 1);
            c.admin_promote(2).unwrap();
        }
        tb.wait_voters(&[1, 2], CLUSTER_WAIT);
        assert_all_hold(&tb, &[1, 2], FILES + 1);
    }
}

/// The same `--join` with nothing held back, and a build that takes a while.
#[test]
#[ignore = "fails until a joining node refuses Raft messages before a leader accepted it \
            (fix/no-vote-before-join): the log reaches it during the build"]
fn a_learner_that_an_older_version_added_gets_the_data_when_it_joins_again() {
    let _w = watchdog("an_old_learner_joins_again", TEST_LIMIT);
    let root = tempfile::tempdir().unwrap();
    let (mut tb, addr) = with_old_learner(root.path(), false);
    slow_builds(&tb, Duration::from_secs(2), || Ok(()));
    let mut cfg = join_cfg(&tb, 2, true);
    cfg.listen = addr;
    tb.add_node(2, cfg, exts()).unwrap();
    tb.wait_voters(&[1, 2], CLUSTER_WAIT);
    assert_all_hold(&tb, &[1, 2], FILES + 1);
}

/// A running learner that asks again for its promotion, right after the
/// leader restarted (which then knows nothing of what it acknowledged), is
/// not refused because there is no room for a snapshot. A first join is.
#[test]
fn a_rejoin_needs_no_snapshot() {
    let _w = watchdog("a_rejoin_needs_no_snapshot", TEST_LIMIT);
    let root = tempfile::tempdir().unwrap();
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let probe = Arc::clone(&free);
    let mut tb = restored(2, &backup(root.path()), move |_, c| {
        let probe = Arc::clone(&probe);
        c.free_space_probe = Some(Arc::new(move |_| Some(probe.load(Ordering::SeqCst))));
    });
    let addr = tb.node(2).endpoint();
    add_without_snapshot(&tb, 2, &addr);
    wait_node_applied(&tb.client(2), tb.leader_last_log_index());
    tb.node_mut(1).stop();
    tb.drop_append_entries_to(2);
    restart(&mut tb);
    write(&tb, FILES);
    free.store(1000, Ordering::SeqCst);

    let leader = tb.node(1).endpoint();
    let hash = tb.client(1).admin_status().unwrap().extractors_hash;
    let ask = |rejoin: bool| {
        let mut req = graph_server::join::join_request(2, &addr, &hash, false);
        req.rejoin = rejoin;
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let ch = graph_server::testing::connect(format!("http://{leader}")).await;
            AdminClient::with_interceptor(ch, graph_proto::SendVersion)
                .join(req)
                .await
        })
    };
    ask(true).expect("a re-join");
    assert!(tb.node(1).raft().unwrap().metrics().purged.is_none());
    let e = ask(false).unwrap_err();
    assert_eq!(e.code(), tonic::Code::ResourceExhausted, "{e:?}");
}

/// `cluster add-learner` during a long build, asked of the leader and of
/// another member: it asks again until the snapshot is there, and with too
/// short a deadline it says what it waited for.
#[test]
fn add_learner_outlasts_a_long_snapshot_build() {
    let _w = watchdog("add_learner_outlasts_a_long_build", TEST_LIMIT);
    for via in [1, 2] {
        let root = tempfile::tempdir().unwrap();
        let (tb, long) = slow_to_build_with_follower(root.path());
        let addr = tb.node(3).endpoint();
        let mut short = ClientConfig::new(tb.node(via).endpoint());
        short.write_deadline = Duration::from_secs(1);
        let short = RemoteStore::connect(short).unwrap();
        let e = short.admin_add_learner(3, &addr, true).unwrap_err();
        assert!(
            matches!(&e, StoreError::Rejected(m) if m.contains("still building the snapshot")),
            "via node {via}: {e:?}"
        );
        // The same again, by now on the build that runs.
        wait_until("the build ends", || no_build_runs(&tb));
        assert_eq!(builds(&tb), 1);

        let root = tempfile::tempdir().unwrap();
        let (tb, _) = slow_to_build_with_follower(root.path());
        let started = Instant::now();
        tb.client(via)
            .admin_add_learner(3, &tb.node(3).endpoint(), true)
            .unwrap_or_else(|e| panic!("via node {via}: {e:?}"));
        assert!(started.elapsed() >= long);
        assert_eq!(builds(&tb), 1);
        assert_all_hold(&tb, &[1, 3], FILES);
    }
}

/// [`slow_to_build`], with node 2 as a learner that was added without a
/// snapshot (so the log is not purged yet) and passes requests on, and node
/// 3 waiting to be added.
fn slow_to_build_with_follower(root: &Path) -> (ClusterTestbed, Duration) {
    let tb = restored(3, &backup(root), |_, _| {});
    let long = JOINER_SNAPSHOT_WAIT + Duration::from_secs(2);
    slow_builds(&tb, long, || Ok(()));
    add_without_snapshot(&tb, 2, &tb.node(2).endpoint());
    wait_node_applied(&tb.client(2), tb.leader_last_log_index());
    (tb, long)
}

/// The same for `--join` through a member that is not the leader.
#[test]
fn a_join_through_a_follower_outlasts_a_long_snapshot_build() {
    let _w = watchdog("a_join_through_a_follower", TEST_LIMIT);
    let root = tempfile::tempdir().unwrap();
    let (mut tb, long) = slow_to_build_with_follower(root.path());
    let mut spec = JoinSpec::new(tb.node(2).endpoint());
    spec.timeout = long * 3;
    let cfg = tb.node_config(4, InitMode::Join(spec));
    tb.add_node(4, cfg, exts()).unwrap();
    assert_eq!(builds(&tb), 1);
    assert_all_hold(&tb, &[1, 4], FILES);
}

/// A build that fails after the first answer ("still building") ends the
/// join with its error; it is not started again behind the joiner's back.
#[test]
fn a_build_that_fails_late_is_reported_and_not_repeated() {
    let _w = watchdog("a_build_that_fails_late", TEST_LIMIT);
    fn broken() -> Result<(), StoreError> {
        Err(StoreError::Storage("the disk broke".into()))
    }
    let root = tempfile::tempdir().unwrap();
    let mut tb = restored(1, &backup(root.path()), |_, _| {});
    slow_builds(&tb, JOINER_SNAPSHOT_WAIT + Duration::from_secs(2), broken);
    let mut cfg = join_cfg(&tb, 2, true);
    if let InitMode::Join(spec) = &mut cfg.init {
        spec.timeout = JOINER_SNAPSHOT_WAIT * 6;
    }
    let e = tb.add_node(2, cfg, exts()).unwrap_err().to_string();
    assert!(
        e.contains("the disk broke") && e.contains("no member was added"),
        "{e}"
    );
    assert_eq!(builds(&tb), 1);

    // Also when it fails while nobody waits: the next request hears of it.
    let mut short = ClientConfig::new(tb.node(1).endpoint());
    short.write_deadline = Duration::from_secs(1);
    let short = RemoteStore::connect(short).unwrap();
    let other = ClusterTestbed::new(3, exts());
    let addr = other.node(3).endpoint();
    let e = short.admin_add_learner(3, &addr, true).unwrap_err();
    assert!(e.to_string().contains("still building"), "{e}");
    wait_until("the build fails", || no_build_runs(&tb));
    let e = short.admin_add_learner(3, &addr, true).unwrap_err();
    assert!(e.to_string().contains("the disk broke"), "{e}");
    assert_eq!(builds(&tb), 2);
    assert!(tb.membership(1).1.is_empty());

    // Told once: after the repair the next one builds again.
    slow_builds(&tb, Duration::ZERO, || Ok(()));
    join(&mut tb, 4);
    tb.wait_voters(&[1, 4], CLUSTER_WAIT);
    assert_all_hold(&tb, &[1, 4], FILES);
}

/// Two servers that both say they are node 2, added while the snapshot is
/// built: one is a member, the other is refused.
#[test]
fn one_id_is_not_added_at_two_addresses_during_a_build() {
    let _w = watchdog("one_id_at_two_addresses", TEST_LIMIT);
    let root = tempfile::tempdir().unwrap();
    let tb = restored(2, &backup(root.path()), |_, _| {});
    let other = ClusterTestbed::new(2, exts());
    slow_builds(&tb, Duration::from_secs(2), || Ok(()));
    let addrs = [tb.node(2).endpoint(), other.node(2).endpoint()];
    let results: Vec<_> = std::thread::scope(|s| {
        let asked: Vec<_> = addrs
            .iter()
            .map(|a| s.spawn(|| tb.client(1).admin_add_learner(2, a, false)))
            .collect();
        asked.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let refused: Vec<_> = results.iter().filter_map(|r| r.as_ref().err()).collect();
    assert_eq!(refused.len(), 1, "{results:?}");
    assert!(
        refused[0].to_string().contains("already a member at"),
        "{results:?}"
    );
}

/// An empty store needs no snapshot: everything to come is in the log.
#[test]
fn no_snapshot_is_built_for_an_empty_cluster() {
    let _w = watchdog("no_snapshot_for_an_empty_cluster", TEST_LIMIT);
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    assert_eq!(builds(&tb), 0);
    assert!(tb.node(1).raft().unwrap().metrics().purged.is_none());
}

/// Only what `log_keep_entries` allows is purged, and at least one entry.
#[test]
fn a_join_purges_no_more_of_the_log_than_it_must() {
    let _w = watchdog("a_join_purges_no_more", TEST_LIMIT);
    for keep in [3, 1000] {
        let root = tempfile::tempdir().unwrap();
        let mut tb = restored(1, &backup(root.path()), |_, c| {
            c.raft = Some(RaftSettings {
                log_keep_entries: keep,
                ..TEST_RAFT
            });
        });
        for i in 0..6 {
            write(&tb, FILES + i);
        }
        let at = tb.leader_last_log_index();
        assert!(at > 3);
        join(&mut tb, 2);
        let purged = tb.node(1).raft().unwrap().metrics().purged;
        assert_eq!(
            purged.map(|l| l.index),
            Some(at.saturating_sub(keep)),
            "{keep}"
        );
        assert_all_hold(&tb, &[1, 2], FILES + 6);
    }
}

/// A build that runs already is waited for. The disk has no room for a
/// second copy while the first is written, so to ask for one would fail.
#[test]
fn a_join_waits_for_the_build_that_runs_already() {
    let _w = watchdog("a_join_waits_for_the_build", TEST_LIMIT);
    let root = tempfile::tempdir().unwrap();
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let probe = Arc::clone(&free);
    let mut tb = restored(1, &backup(root.path()), move |_, c| {
        let probe = Arc::clone(&probe);
        c.free_space_probe = Some(Arc::new(move |_| Some(probe.load(Ordering::SeqCst))));
    });
    slow_builds(&tb, Duration::from_secs(2), || Ok(()));
    let c = tb.client(1);
    let running = std::thread::spawn(move || c.admin_trigger_snapshot(None));
    wait_until("the build starts", || builds(&tb) == 1);
    // A write above what that build covers.
    write(&tb, FILES);
    free.store(1000, Ordering::SeqCst);
    let joined = join_cfg(&tb, 2, true);
    let joined = tb.add_node(2, joined, exts());
    free.store(u64::MAX, Ordering::SeqCst);
    joined.unwrap();
    running.join().unwrap().unwrap();
    assert_eq!(builds(&tb), 1);
    tb.wait_voters(&[1, 2], CLUSTER_WAIT);
    assert_all_hold(&tb, &[1, 2], FILES + 1);
}
