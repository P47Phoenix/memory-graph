//! Issue #354: a node whose Raft log is purged with no snapshot covering it
//! (the snapshots folder gone, and the disk guard refusing the rebuild)
//! must not go fatal when, as leader, it would have to send a snapshot: to
//! a new learner, or to a follower that comes back behind the purge point.
//! openraft 0.9 stops its Raft core ("snapshot not found") in both cases.
//! Such a node refuses to add or promote members, and does not campaign
//! (unless it is the only voter) until the snapshot policy has built the
//! snapshot, which it does as soon as the disk guard allows.
mod support;
use support::*;

use graph_server::testing::{ClusterTestbed, CLUSTER_WAIT, TEST_RAFT};
use graph_server::{InitMode, RaftSettings};
use graph_store::Store;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + CLUSTER_WAIT;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

const KNOBS: RaftSettings = RaftSettings {
    snapshot_log_entries: 5,
    log_keep_entries: 2,
    purge_batch_size: 1,
    ..TEST_RAFT
};

/// A testbed whose nodes each have their own free-space probe (all
/// plentiful at first) and `--min-free-disk 0`: only a snapshot build
/// (one copy of the store) is ever refused.
fn testbed(n: usize) -> (ClusterTestbed, BTreeMap<u64, Arc<AtomicU64>>) {
    let free: BTreeMap<u64, Arc<AtomicU64>> = (1..=n as u64)
        .map(|i| (i, Arc::new(AtomicU64::new(u64::MAX))))
        .collect();
    let f2 = free.clone();
    let tb = ClusterTestbed::with_config(n, exts(), move |id, c| {
        c.raft = Some(KNOBS);
        c.min_free_disk = 0;
        let f = Arc::clone(&f2[&id]);
        c.free_space_probe = Some(Arc::new(move |_| Some(f.load(Ordering::SeqCst))));
    });
    (tb, free)
}

fn write(tb: &ClusterTestbed, from: usize, to: usize) {
    tb.write_via_leader(|c| {
        for i in from..to {
            let f = small_file(i);
            c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
        }
    });
}

fn purged(tb: &ClusterTestbed, id: u64) -> u64 {
    let m = tb.node(id).raft().unwrap().metrics();
    m.purged.map_or(0, |p| p.index)
}

/// The log is purged and no snapshot reaches the purge point.
fn gap(m: &openraft::RaftMetrics<u64, openraft::BasicNode>) -> bool {
    let p = m.purged.map(|l| l.index);
    p.is_some() && m.snapshot.map(|l| l.index) < p
}

fn running_ok(tb: &ClusterTestbed, id: u64) -> bool {
    tb.node(id).raft().unwrap().metrics().running_state.is_ok()
}

/// Stop `id`, delete its snapshots folder, leave it less than one copy of
/// the store free, and restart it: its log stays purged, with no snapshot.
fn restart_without_snapshot(tb: &mut ClusterTestbed, free: &AtomicU64, id: u64) {
    tb.node_mut(id).stop();
    std::fs::remove_dir_all(tb.data_dir(id).join("snapshots")).unwrap();
    free.store(1, Ordering::SeqCst);
    tb.node_mut(id).restart();
    let node = tb.node(id).raft().unwrap();
    assert!(gap(&node.metrics()), "{:?}", node.metrics());
}

#[test]
fn a_sole_voter_without_a_snapshot_refuses_a_learner_and_stays_up() {
    let _w = watchdog(
        "a_sole_voter_without_a_snapshot_refuses_a_learner_and_stays_up",
        TEST_LIMIT,
    );
    let (mut tb, free) = testbed(1);
    write(&tb, 0, 12);
    wait_until("a snapshot and a purged log", || {
        let m = tb.node(1).raft().unwrap().metrics();
        m.snapshot.is_some() && m.purged.is_some()
    });
    restart_without_snapshot(&mut tb, &free[&1], 1);
    // It leads (a sole voter).
    assert_eq!(tb.leader(), 1);

    let cfg = tb.node_config(2, InitMode::Uninitialized);
    tb.add_node(2, cfg, exts()).unwrap();
    let addr = tb.node(2).endpoint();
    let c = tb.client(1);
    let added = c.admin_add_learner(2, &addr, false);
    std::thread::sleep(Duration::from_secs(2));
    assert!(running_ok(&tb, 1), "node 1 went fatal");
    let err = added.expect_err("no learner without a snapshot to send it");
    assert!(
        err.to_string().contains("no snapshot covers"),
        "a clear refusal: {err}"
    );
    let (_, learners) = tb.membership(1);
    assert!(learners.is_empty(), "{learners:?}");

    // Space frees up: the snapshot is built, and the learner joins.
    free[&1].store(u64::MAX, Ordering::SeqCst);
    wait_until("the snapshot once space is free", || {
        !gap(&tb.node(1).raft().unwrap().metrics())
    });
    c.admin_add_learner(2, &addr, true).unwrap();
    assert!(running_ok(&tb, 1));
}

#[test]
fn a_node_without_a_snapshot_does_not_lead_a_lagging_follower() {
    let _w = watchdog(
        "a_node_without_a_snapshot_does_not_lead_a_lagging_follower",
        TEST_LIMIT,
    );
    let (mut tb, free) = testbed(3);
    tb.form();
    write(&tb, 0, 3);
    // Node 3 goes down; the others move on and purge past it.
    let behind = tb.node(3).applied_index();
    tb.node_mut(3).stop();
    write(&tb, 3, 20);
    wait_until("nodes 1 and 2 purged past node 3", || {
        purged(&tb, 1) > behind && purged(&tb, 2) > behind
    });
    // Node 2 leads, so node 1 restarts as a follower.
    if tb.leader() != 2 {
        tb.client(tb.leader()).admin_transfer_leader(2).unwrap();
        wait_until("node 2 leads", || tb.leader() == 2);
    }
    restart_without_snapshot(&mut tb, &free[&1], 1);
    let last = tb.leader_last_log_index();
    wait_until("node 1 caught up", || tb.node(1).applied_index() >= last);
    // A transfer to it is refused (checked below, after the fatal check:
    // without the fix it succeeds, and node 1 then leads at once).
    let transfer = tb.client(2).admin_transfer_leader(1);

    // Node 2 goes down and node 3 comes back, behind node 1's purge point:
    // only node 1 (whose log is newer) could win. As leader it would have
    // to send node 3 a snapshot it does not have.
    tb.node_mut(2).stop();
    tb.node_mut(3).restart();
    let quiet = Instant::now() + Duration::from_secs(4);
    let mut led = false;
    while Instant::now() < quiet {
        assert!(running_ok(&tb, 1), "node 1 went fatal");
        let m = tb.node(1).raft().unwrap().metrics();
        led |= m.state == openraft::ServerState::Leader;
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!led, "node 1 led without a snapshot");
    let err = transfer.expect_err("no leadership without a snapshot");
    assert!(err.to_string().contains("no snapshot covers"), "{err}");

    // Space frees up: node 1 builds the snapshot, campaigns, leads, and
    // brings node 3 up to date with it.
    free[&1].store(u64::MAX, Ordering::SeqCst);
    wait_until("node 1 leads", || {
        tb.node(1).raft().unwrap().metrics().state == openraft::ServerState::Leader
    });
    let last = tb.leader_last_log_index();
    wait_until("node 3 caught up", || tb.node(3).applied_index() >= last);
    assert!(running_ok(&tb, 1));
    assert!(running_ok(&tb, 3));
}

#[test]
fn an_ex_leader_without_a_snapshot_restarts_as_a_follower() {
    let _w = watchdog(
        "an_ex_leader_without_a_snapshot_restarts_as_a_follower",
        TEST_LIMIT,
    );
    let (mut tb, free) = testbed(3);
    tb.form();
    write(&tb, 0, 3);
    let behind = tb.node(3).applied_index();
    tb.node_mut(3).stop();
    write(&tb, 3, 20);
    wait_until("nodes 1 and 2 purged past node 3", || {
        purged(&tb, 1) > behind && purged(&tb, 2) > behind
    });
    if tb.leader() != 1 {
        tb.client(tb.leader()).admin_transfer_leader(1).unwrap();
        wait_until("node 1 leads", || tb.leader() == 1);
    }
    // Node 2 goes down, then node 1, still leader with its committed vote:
    // openraft would restore that leadership at its restart and replicate
    // at once, before any campaign.
    tb.node_mut(2).stop();
    let m = tb.node(1).raft().unwrap().metrics();
    assert_eq!(m.state, openraft::ServerState::Leader);
    restart_without_snapshot(&mut tb, &free[&1], 1);
    tb.node_mut(3).restart();
    let quiet = Instant::now() + Duration::from_secs(4);
    let mut led = false;
    while Instant::now() < quiet {
        assert!(running_ok(&tb, 1), "node 1 went fatal");
        let m = tb.node(1).raft().unwrap().metrics();
        led |= m.state == openraft::ServerState::Leader;
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!led, "node 1 resumed as leader without a snapshot");
    let st = tb.client(1).admin_status().unwrap();
    assert!(st.snapshot_gap.is_some(), "the gap shows in the status");

    free[&1].store(u64::MAX, Ordering::SeqCst);
    wait_until("node 1 leads", || {
        tb.node(1).raft().unwrap().metrics().state == openraft::ServerState::Leader
    });
    let last = tb.leader_last_log_index();
    wait_until("node 3 caught up", || tb.node(3).applied_index() >= last);
    assert!(running_ok(&tb, 1));
    assert_eq!(tb.client(1).admin_status().unwrap().snapshot_gap, None);
}

/// QA's probe: like the test above, but node 2 stays up, so node 2 can
/// lead and bring node 3 back while node 1 (an ex-leader) has the gap.
#[test]
fn an_ex_leader_without_a_snapshot_lets_a_healthy_voter_lead() {
    let _w = watchdog(
        "an_ex_leader_without_a_snapshot_lets_a_healthy_voter_lead",
        TEST_LIMIT,
    );
    let (mut tb, free) = testbed(3);
    tb.form();
    write(&tb, 0, 3);
    let behind = tb.node(3).applied_index();
    tb.node_mut(3).stop();
    write(&tb, 3, 20);
    wait_until("node 1 purged past node 3", || purged(&tb, 1) > behind);
    if tb.leader() != 1 {
        tb.client(tb.leader()).admin_transfer_leader(1).unwrap();
        wait_until("node 1 leads", || tb.leader() == 1);
    }
    restart_without_snapshot(&mut tb, &free[&1], 1);
    tb.node_mut(3).restart();
    let quiet = Instant::now() + Duration::from_secs(4);
    let mut led = false;
    while Instant::now() < quiet {
        assert!(running_ok(&tb, 1), "node 1 went fatal");
        let m = tb.node(1).raft().unwrap().metrics();
        led |= m.state == openraft::ServerState::Leader && gap(&m);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!led, "node 1 led without a snapshot");

    free[&1].store(u64::MAX, Ordering::SeqCst);
    wait_until("node 1's snapshot", || {
        !gap(&tb.node(1).raft().unwrap().metrics())
    });
    write(&tb, 20, 22);
    let last = tb.leader_last_log_index();
    for id in [1, 2, 3] {
        wait_until("every node caught up", || {
            tb.node(id).applied_index() >= last
        });
        assert!(running_ok(&tb, id));
    }
}

/// No snapshot, and fewer entries applied than `snapshot_log_entries`:
/// only the gap makes the rebuild due once space frees up.
#[test]
fn a_gap_below_the_entry_trigger_is_still_rebuilt() {
    let _w = watchdog("a_gap_below_the_entry_trigger_is_still_rebuilt", TEST_LIMIT);
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let f2 = Arc::clone(&free);
    let mut tb = ClusterTestbed::with_config(1, exts(), move |_, c| {
        c.raft = Some(RaftSettings {
            snapshot_log_entries: 1000,
            log_keep_entries: 0,
            purge_batch_size: 1,
            ..TEST_RAFT
        });
        c.min_free_disk = 0;
        let f = Arc::clone(&f2);
        c.free_space_probe = Some(Arc::new(move |_| Some(f.load(Ordering::SeqCst))));
    });
    write(&tb, 0, 6);
    let c = tb.client(1);
    c.admin_trigger_snapshot(None).unwrap();
    drop(c);
    wait_until("a purged log", || purged(&tb, 1) > 0);
    restart_without_snapshot(&mut tb, &free, 1);
    let applied = tb.node(1).applied_index();
    assert!(applied < 1000, "below the entry trigger: {applied}");

    free.store(u64::MAX, Ordering::SeqCst);
    wait_until("the rebuild once space is free", || {
        !gap(&tb.node(1).raft().unwrap().metrics())
    });
    assert!(running_ok(&tb, 1));
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        if e.file_type().unwrap().is_file() {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

fn names(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    v.sort();
    v
}

/// Issue #377: a snapshots folder put back from an older copy holds a
/// snapshot below the log's purge point. openraft used to panic in
/// `Raft::new` (`purge_upto <= snapshot_last_log_id`); the node now sets
/// the old pair aside (kept, renamed `stale-*`), starts with the #354 gap,
/// and rebuilds the snapshot once the disk guard allows.
#[test]
fn a_snapshot_older_than_the_purge_point_is_set_aside_and_rebuilt() {
    let _w = watchdog(
        "a_snapshot_older_than_the_purge_point_is_set_aside_and_rebuilt",
        TEST_LIMIT,
    );
    let (mut tb, free) = testbed(1);
    write(&tb, 0, 8);
    wait_until("a first snapshot and a purged log", || {
        let m = tb.node(1).raft().unwrap().metrics();
        m.snapshot.is_some() && m.purged.is_some()
    });
    let snaps = tb.data_dir(1).join("snapshots");
    let old = tb.data_dir(1).join("snapshots-old");
    // Copy a consistent folder: stop, copy, restart.
    tb.node_mut(1).stop();
    copy_dir(&snaps, &old);
    tb.node_mut(1).restart();
    let old_index = tb.node(1).raft().unwrap().metrics().snapshot.unwrap().index;

    write(&tb, 8, 30);
    wait_until("a purge past the old snapshot", || {
        purged(&tb, 1) > old_index
    });

    tb.node_mut(1).stop();
    std::fs::remove_dir_all(&snaps).unwrap();
    std::fs::rename(&old, &snaps).unwrap();
    let before = names(&snaps);
    free[&1].store(1, Ordering::SeqCst);
    tb.node_mut(1).restart();

    let m = tb.node(1).raft().unwrap().metrics();
    assert!(gap(&m), "started as if there were no snapshot: {m:?}");
    assert!(running_ok(&tb, 1));
    let after = names(&snaps);
    for n in before.iter().filter(|n| n.starts_with("snap-")) {
        assert!(
            after.contains(&format!("stale-{n}")),
            "{n} kept as stale-{n}: {after:?}"
        );
        assert!(!after.contains(n), "{n} set aside: {after:?}");
    }

    free[&1].store(u64::MAX, Ordering::SeqCst);
    wait_until("the rebuild once space is free", || {
        !gap(&tb.node(1).raft().unwrap().metrics())
    });
    assert!(running_ok(&tb, 1));
    // The stale files are still there after the rebuild's pruning.
    let last = names(&snaps);
    assert!(
        before
            .iter()
            .filter(|n| n.starts_with("snap-"))
            .all(|n| last.contains(&format!("stale-{n}"))),
        "{last:?}"
    );
}
