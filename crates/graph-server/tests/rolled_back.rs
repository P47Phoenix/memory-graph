//! Issue #483: a member whose whole data directory was put back to an older
//! copy. It lacks entries it acknowledged and has forgotten votes it cast.
//! It cannot know that itself; the leader it acknowledged them to can, and
//! says so. The way out is the one both messages name: remove the node,
//! clear its data directory and join it again.
mod support;
use support::*;

use graph_core::NodeKind;
use graph_server::testing::{ClusterTestbed, CLUSTER_WAIT, TEST_RAFT};
use graph_server::{InitMode, JoinSpec, RaftSettings};
use graph_store::StoreRead;

/// Rolls a voter back to a copy of its data directory from before 5 writes
/// (`purged`: which the leader's log no longer holds), and follows the
/// advice.
fn roll_back(purged: bool) {
    let (_one, log) = logged();
    let knobs = RaftSettings {
        snapshot_log_entries: u64::MAX,
        snapshot_log_bytes: u64::MAX,
        log_keep_entries: 0,
        purge_batch_size: 1,
        // Only the leader that was told can notice: no other one because of
        // a slow machine.
        election_min_ms: 3000,
        election_max_ms: 5000,
        ..TEST_RAFT
    };
    let mut tb = ClusterTestbed::with_config(3, exts(), |_, c| c.raft = Some(knobs));
    tb.form();
    let leader = tb.leader();
    let id = tb.ids().into_iter().find(|i| *i != leader).unwrap();
    write(&tb, 0);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    tb.node_mut(id).stop();
    let dir = tb.data_dir(id);
    let old = files_under(&dir);
    tb.node_mut(id).restart();
    for i in 1..6 {
        write(&tb, i);
    }
    let acked = tb.leader_last_log_index();
    tb.wait_applied(acked, CLUSTER_WAIT);
    if purged {
        tb.client(leader).admin_trigger_snapshot(None).unwrap();
        let node = tb.node(leader).raft().unwrap().clone();
        wait_until("the purge", || {
            node.metrics().purged.is_some_and(|p| p.index >= acked)
        });
        // One entry above it, or the leader has only the snapshot to send.
        write(&tb, 6);
        tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    }
    let files = 6 + usize::from(purged);
    // Nothing so far, restarts included, looks like a loss.
    const LOST: &str = "lost Raft log entries it had acknowledged";
    assert_eq!(log.having(LOST), Vec::<String>::new());
    let same_leader = |tb: &ClusterTestbed| tb.leader() == leader;
    assert!(same_leader(&tb), "a leader change: nobody could notice");

    tb.node_mut(id).stop();
    std::fs::remove_dir_all(&dir).unwrap();
    for (f, bytes) in &old {
        let p = dir.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }
    tb.node_mut(id).restart();
    wait_until("the leader to notice", || !log.having(LOST).is_empty());
    let said = log.having(LOST);
    assert!(
        said[0].contains("ERROR")
            && said[0].contains(&format!("target_node={id}"))
            && said[0].contains("remove the node from the cluster, clear its data directory"),
        "{said:?}"
    );
    if cfg!(debug_assertions) {
        // openraft asserts that this never happens, which ends the leader's
        // Raft core in a debug build. A supervisor starts it again.
        let l = tb.node(leader).raft().unwrap().raft.clone();
        wait_until("openraft's assertion", || {
            // The core dropped its metrics.
            l.metrics().has_changed().is_err()
        });
        tb.node_mut(leader).stop();
        tb.node_mut(leader).restart();
    } else if purged {
        // Entries cannot follow on the old log: the node stops, and says
        // the same.
        tb.node(id).wait_fatal(CLUSTER_WAIT);
        let e = tb.node(id).raft().unwrap().metrics().running_state;
        let e = e.unwrap_err().to_string();
        assert!(
            e.contains("so the entries between are lost") && e.contains("join it again"),
            "{e}"
        );
    }

    // The advice.
    let leader = tb.wait_leader(CLUSTER_WAIT);
    let c = tb.client(leader);
    if leader == id {
        // (Debug builds only: it caught up and won the election.)
        let to = tb.ids().into_iter().find(|i| *i != id).unwrap();
        c.admin_transfer_leader(to).unwrap();
    }
    let leader = tb.wait_leader(CLUSTER_WAIT);
    assert_ne!(leader, id);
    let c = tb.client(leader);
    c.admin_remove(id, true).unwrap();
    tb.node_mut(id).stop();
    std::fs::remove_dir_all(&dir).unwrap();
    let mut join = JoinSpec::new(tb.node(leader).endpoint());
    join.auto_promote = true;
    join.timeout = CLUSTER_WAIT;
    tb.node_mut(id).config_mut().init = InitMode::Join(join);
    log.clear();
    tb.node_mut(id).restart();
    tb.wait_voters(&tb.ids(), CLUSTER_WAIT);
    write(&tb, 7);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let c = tb.client(id);
    assert_eq!(c.count_nodes(NodeKind::File).unwrap(), files + 1);
    assert_eq!(summary(&c), summary(&tb.client(tb.leader())));
    assert_eq!(log.having(LOST), Vec::<String>::new());
}

/// QA on #490: a learner cleared and joined again with its usual command
/// line, without a `cluster remove` (the membership does not change, so the
/// leader still knows what it had acknowledged). No vote and no write counts
/// on a learner, so that is no error. `purged`: the leader's log no longer
/// holds all it lacks.
fn clear_a_learner(purged: bool) {
    let (_one, log) = logged();
    let knobs = RaftSettings {
        snapshot_log_entries: u64::MAX,
        snapshot_log_bytes: u64::MAX,
        log_keep_entries: 0,
        purge_batch_size: 1,
        election_min_ms: 3000,
        election_max_ms: 5000,
        ..TEST_RAFT
    };
    let mut tb = ClusterTestbed::with_config(3, exts(), |_, c| c.raft = Some(knobs));
    tb.form();
    let leader = tb.leader();
    let via = tb.ids().into_iter().find(|i| *i != leader).unwrap();
    let mut join = JoinSpec::new(tb.node(via).endpoint());
    join.timeout = CLUSTER_WAIT;
    let mut cfg = tb.node_config(4, InitMode::Join(join.clone()));
    cfg.raft = Some(knobs);
    tb.add_node(4, cfg, exts()).unwrap();
    for i in 0..3 {
        write(&tb, i);
    }
    if purged {
        tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
        let upto = tb.leader_last_log_index();
        tb.client(leader).admin_trigger_snapshot(None).unwrap();
        let node = tb.node(leader).raft().unwrap().clone();
        wait_until("the purge", || {
            node.metrics().purged.is_some_and(|p| p.index >= upto)
        });
        write(&tb, 3);
    }
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert_eq!(tb.leader(), leader, "a leader change: nobody could notice");
    assert!(tb.membership(leader).1.contains(&4));

    tb.node_mut(4).stop();
    std::fs::remove_dir_all(tb.data_dir(4)).unwrap();
    tb.node_mut(4).config_mut().init = InitMode::Join(join);
    tb.node_mut(4).restart();
    const LOST: &str = "lost Raft log entries it had acknowledged";
    wait_until("the leader to notice", || !log.having(LOST).is_empty());
    if cfg!(debug_assertions) {
        // As in `roll_back`: openraft's assertion ends the leader's core.
        let l = tb.node(leader).raft().unwrap().raft.clone();
        wait_until("openraft's assertion", || {
            l.metrics().has_changed().is_err()
        });
        tb.node_mut(leader).stop();
        tb.node_mut(leader).restart();
    } else if purged {
        // The leader still sends what comes after the acknowledged entries,
        // and no longer has those: the learner stops, and says what to do.
        tb.node(4).wait_fatal(CLUSTER_WAIT);
        let e = tb.node(4).raft().unwrap().metrics().running_state;
        let e = e.unwrap_err().to_string();
        assert!(
            e.contains("so the entries between are lost") && e.contains("join it again"),
            "{e}"
        );
        tb.client(leader).admin_remove(4, false).unwrap();
        tb.node_mut(4).stop();
        std::fs::remove_dir_all(tb.data_dir(4)).unwrap();
        tb.node_mut(4).restart();
    }
    tb.wait_leader(CLUSTER_WAIT);
    write(&tb, 4);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let leader = tb.leader();
    assert!(tb.membership(leader).1.contains(&4), "still a learner");
    assert_eq!(summary(&tb.client(4)), summary(&tb.client(leader)));
    let said = log.having(LOST);
    assert!(
        said.len() == 1
            && said[0].contains(" WARN ")
            && said[0].contains("a learner lost")
            && said[0].contains("target_node=4"),
        "{said:?}"
    );
}

#[test]
fn a_learner_cleared_and_joined_again_is_no_error() {
    let _w = watchdog("a_learner_cleared_and_joined_again_is_no_error", TEST_LIMIT);
    clear_a_learner(false);
}

#[test]
fn a_learner_cleared_below_the_leaders_purge_point_is_no_error() {
    let _w = watchdog(
        "a_learner_cleared_below_the_leaders_purge_point_is_no_error",
        TEST_LIMIT,
    );
    clear_a_learner(true);
}

#[test]
fn a_member_put_back_to_an_older_copy_is_reported_by_its_leader() {
    let _w = watchdog(
        "a_member_put_back_to_an_older_copy_is_reported_by_its_leader",
        TEST_LIMIT,
    );
    roll_back(false);
}

#[test]
fn a_member_put_back_below_the_leaders_purge_point_is_reported_too() {
    let _w = watchdog(
        "a_member_put_back_below_the_leaders_purge_point_is_reported_too",
        TEST_LIMIT,
    );
    roll_back(true);
}
