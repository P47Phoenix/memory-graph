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
use graph_store::{Store, StoreRead};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// Everything this process logs, one line per event.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Lines {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Lines {
    fn having(&self, what: &str) -> Vec<String> {
        let all = String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned();
        let lines = all.lines().filter(|l| l.contains(what));
        lines.map(str::to_string).collect()
    }
}

/// The log, from here on, for one test at a time.
fn logged() -> (MutexGuard<'static, ()>, Lines) {
    static ONE: Mutex<()> = Mutex::new(());
    static LINES: OnceLock<Lines> = OnceLock::new();
    let one = ONE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let lines = LINES.get_or_init(|| {
        let l = Lines::default();
        let w = l.clone();
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || w.clone())
            .init();
        l
    });
    lines.0.lock().unwrap().clear();
    (one, lines.clone())
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + CLUSTER_WAIT;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn write(tb: &ClusterTestbed, i: usize) {
    let (path, bytes) = small_file(i);
    tb.write_via_leader(|c| c.index_bytes("o", "r", &path, &bytes, None).unwrap());
}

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
    log.0.lock().unwrap().clear();
    tb.node_mut(id).restart();
    tb.wait_voters(&tb.ids(), CLUSTER_WAIT);
    write(&tb, 7);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let c = tb.client(id);
    assert_eq!(c.count_nodes(NodeKind::File).unwrap(), files + 1);
    assert_eq!(summary(&c), summary(&tb.client(tb.leader())));
    assert_eq!(log.having(LOST), Vec::<String>::new());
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
