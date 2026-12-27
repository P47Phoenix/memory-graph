//! What a follower does around a snapshot install: it copies its store no
//! second time (issue #479), and says what it does (issue #485).
//!
//! openraft shows the log as purged up to the snapshot as soon as it has
//! queued the install, and the snapshot itself only once the install has
//! ended. In between a node looks like one whose snapshot is lost (#354).
mod support;
use support::*;

use graph_core::NodeKind;
use graph_proto::pb;
use graph_server::raft::snapshot_dir::InstallStep;
use graph_server::testing::{ClusterTestbed, CLUSTER_WAIT, TEST_RAFT};
use graph_server::RaftSettings;
use graph_store::{Store, StoreRead};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock};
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

/// A follower held in the middle of an install.
struct Installing {
    tb: ClusterTestbed,
    id: u64,
    /// The index of the snapshot it installs.
    snap: u64,
    /// The full copies its builds made.
    copies: Arc<AtomicU64>,
    /// Ends the hold.
    go_on: mpsc::Sender<()>,
}

/// Three nodes, one of them back after the others purged what it lacks: it
/// has applied entries that no snapshot of its own holds, as followers
/// usually have. Its first install is held before the store is swapped, with
/// openraft's purge already asked for.
fn installing() -> Installing {
    let knobs = RaftSettings {
        // Only a missing snapshot makes the policy build one.
        snapshot_log_entries: u64::MAX,
        snapshot_log_bytes: u64::MAX,
        log_keep_entries: 0,
        purge_batch_size: 1,
        ..TEST_RAFT
    };
    let mut tb = ClusterTestbed::with_config(3, exts(), |_, c| c.raft = Some(knobs));
    tb.form();
    write(&tb, 0);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let leader = tb.leader();
    let id = tb.ids().into_iter().find(|i| *i != leader).unwrap();
    tb.node_mut(id).stop();
    // Cut off as well: an append that is still on its way must not reach it
    // after its restart.
    let others: Vec<u64> = tb.ids().into_iter().filter(|i| *i != id).collect();
    tb.partition(&[id], &others);
    write(&tb, 1);
    let upto = tb.leader_last_log_index();
    let mut snap = 0;
    for other in others {
        wait_until("the entry on every running node", || {
            tb.node(other).applied_index() >= upto
        });
        tb.client(other).admin_trigger_snapshot(None).unwrap();
        let node = tb.node(other).raft().unwrap().clone();
        wait_until("the purge", || {
            node.metrics().purged.is_some_and(|p| p.index >= upto)
        });
        snap = node.metrics().purged.unwrap().index;
    }
    tb.heal();

    let copies = Arc::new(AtomicU64::new(0));
    let n = Arc::clone(&copies);
    let (entered, is_in) = mpsc::channel::<()>();
    let (go_on, wait) = mpsc::channel::<()>();
    let first = Mutex::new(Some((entered, wait)));
    let c = tb.node_mut(id).config_mut();
    c.testing_snapshot_build_hook = Some(Arc::new(move |_| {
        n.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }));
    c.testing_install_hook = Some(Arc::new(move |at| {
        if at != InstallStep::Staged {
            return;
        }
        let first = first.lock().unwrap().take();
        if let Some((entered, wait)) = first {
            entered.send(()).unwrap();
            let _ = wait.recv_timeout(CLUSTER_WAIT);
        }
    }));
    tb.node_mut(id).restart();
    is_in.recv_timeout(CLUSTER_WAIT).expect("an install");
    let node = tb.node(id).raft().unwrap().clone();
    wait_until("openraft's purge", || {
        node.metrics().purged.is_some_and(|p| p.index >= snap)
    });
    Installing {
        tb,
        id,
        snap,
        copies,
        go_on,
    }
}

impl Installing {
    /// Ends the hold and waits until the node has everything.
    fn finish(&self) {
        self.go_on.send(()).unwrap();
        let tb = &self.tb;
        tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
        let node = tb.node(self.id).raft().unwrap();
        assert!(node.snapshots_installed() >= 1);
        wait_until("the installed snapshot in openraft's metrics", || {
            node.metrics()
                .snapshot
                .is_some_and(|s| s.index >= self.snap)
        });
        let files = tb.client(self.id).count_nodes(NodeKind::File).unwrap();
        assert_eq!(files, 2);
    }
}

/// #479: the snapshot policy asks for no build while an install is under
/// way. It did, taking the purge that waits for the install for a log that
/// no snapshot covers. And #485: that is also what it logged and answered,
/// blaming a disk guard that refused nothing.
#[test]
fn an_install_is_no_missing_snapshot() {
    let _w = watchdog("an_install_is_no_missing_snapshot", TEST_LIMIT);
    let (_one, log) = logged();
    let i = installing();
    // The policy has seen the install: this is what it does first.
    wait_until("the policy", || !log.having("not campaigning").is_empty());
    let said = log.having("not campaigning");
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].contains("while this node installs a snapshot from the leader")
            && said[0].contains(&format!("snapshot={}", i.snap)),
        "{said:?}"
    );
    let c = i.tb.client(i.id);
    let st = c.admin_status().unwrap();
    assert_eq!(
        (st.snapshot_gap, st.snapshot_blocked),
        (None, String::new())
    );
    let e = trigger_elect(&i.tb.node(i.id).endpoint());
    assert_eq!(e.code(), tonic::Code::FailedPrecondition, "{e}");
    assert!(e.message().contains("installing a snapshot"), "{e}");
    i.finish();
    wait_until("elections back on", || {
        !log.having("elections back on").is_empty()
    });
    for never in ["disk guard", "snapshot postponed", "no snapshot covers"] {
        assert_eq!(log.having(never), Vec::<String>::new());
    }
    // Entries after the install are applied after any build queued behind
    // it was started.
    write(&i.tb, 2);
    i.tb.wait_applied(i.tb.leader_last_log_index(), CLUSTER_WAIT);
    let state = i.tb.node(i.id).raft().unwrap().snapshots.build_state();
    assert_eq!(state.started, 0, "{state:?}");
}

/// The case the old text was written for keeps it (#354, #485): the
/// snapshots are gone, the log is purged, and the disk has no room.
#[test]
fn a_refused_build_still_says_that_the_disk_guard_refused_it() {
    let _w = watchdog(
        "a_refused_build_still_says_that_the_disk_guard_refused_it",
        TEST_LIMIT,
    );
    let (_one, log) = logged();
    let i = installing();
    i.finish();
    let Installing { mut tb, id, .. } = i;
    // The purge itself, which only a write to the log carries out.
    write(&tb, 2);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    tb.node_mut(id).stop();
    std::fs::remove_dir_all(tb.data_dir(id).join("snapshots")).unwrap();
    tb.node_mut(id).config_mut().free_space_probe = Some(Arc::new(|_| Some(1)));
    log.0.lock().unwrap().clear();
    tb.node_mut(id).restart();
    wait_until("the reason", || {
        let said = log.having("not campaigning");
        said.iter()
            .any(|l| l.contains("(the disk guard refused the build)"))
    });
    let st = tb.client(id).admin_status().unwrap();
    assert!(st.snapshot_gap.is_some(), "{st:?}");
    let e = trigger_elect(&tb.node(id).endpoint());
    assert!(e.message().contains("the disk guard refused"), "{e}");
}

/// The answer of the node at `addr` to a leadership transfer's request.
fn trigger_elect(addr: &str) -> tonic::Status {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let ch = graph_client::tls::channel_lazy(addr, None, CLUSTER_WAIT).unwrap();
        pb::admin_client::AdminClient::new(ch)
            .trigger_elect(pb::TriggerElectRequest::default())
            .await
            .expect_err("a node that installs a snapshot takes no leadership")
    })
}

/// #479: a build that openraft queued behind an install finds the snapshot
/// that was just installed, and copies nothing.
#[test]
fn a_build_queued_behind_an_install_makes_no_copy() {
    let _w = watchdog("a_build_queued_behind_an_install_makes_no_copy", TEST_LIMIT);
    let _one = logged();
    let i = installing();
    let node = i.tb.node(i.id).raft().unwrap().clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(node.raft.trigger().snapshot()).unwrap();
    i.finish();
    wait_until("the build's end", || {
        let s = node.snapshots.build_state();
        s.started > 0 && !s.running()
    });
    // (A new leader's first entry, on a slow machine, would make a build
    // useful: its copy is then the new snapshot.)
    assert_eq!(
        i.copies.load(Ordering::SeqCst),
        node.snapshots.built(),
        "a copy of the whole store was made and thrown away"
    );
    assert_eq!(node.snapshots.build_state().failed, 0);
}
