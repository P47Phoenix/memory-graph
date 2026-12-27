//! Story 67 (#115): a full disk while a node appends to its Raft log or
//! applies an entry answers the write `RESOURCE_EXHAUSTED` and does not
//! stop the node; once space is freed the node recovers by itself and a
//! retried write is applied exactly once everywhere. Driven by the
//! ClusterTestbed's disk-full failpoints (`DiskStall::fail_log_append`,
//! `DiskStall::fail_apply`) and by [`FullDisk`] storage backends whose
//! writes fail inside redb (a real ENOSPC path), with a hard timeout on
//! every wait.
mod support;
use support::*;

use graph_client::RemoteStore;
use graph_core::NodeKind;
use graph_server::full_disk::FullDisk;
use graph_server::raft::disk_stall::{DiskStall, StallSource};
use graph_server::testing::{ClusterTestbed, CLUSTER_WAIT, TEST_RAFT};
use graph_server::{FreeSpaceProbe, RaftSettings};
use graph_store::{Store, StoreRead};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn stall(tb: &ClusterTestbed, id: u64) -> DiskStall {
    tb.node(id).raft().expect("running").disk_stall.clone()
}

/// The node's store slot: the same `Arc` before and after means the node
/// was not restarted (its store may have been reopened in place).
fn slot_ptr(tb: &ClusterTestbed, id: u64) -> usize {
    Arc::as_ptr(&tb.node(id).running().expect("running").slot) as usize
}

fn raft_running(tb: &ClusterTestbed, id: u64) -> bool {
    tb.node(id)
        .raft()
        .expect("running")
        .raft
        .metrics()
        .borrow()
        .running_state
        .is_ok()
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + CLUSTER_WAIT;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The wire status code of a `Vacuum` sent straight to node `id`.
fn raw_vacuum_code(tb: &ClusterTestbed, id: u64) -> tonic::Code {
    let endpoint = tb.node(id).endpoint();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let ep = tonic::transport::Endpoint::from_shared(format!("http://{endpoint}")).unwrap();
        // Windows can answer 10048 (AddrInUse) to a connect while other
        // tests open many connections: the local port it picked is still
        // taken for this address. Another try gets another port.
        let deadline = Instant::now() + CLUSTER_WAIT;
        let ch = loop {
            match ep.connect().await {
                Ok(ch) => break ch,
                Err(e) => assert!(Instant::now() < deadline, "connect: {e:?}"),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let mut w = graph_proto::pb::write_client::WriteClient::new(ch);
        match w.vacuum(graph_proto::pb::VacuumRequest {}).await {
            Ok(_) => tonic::Code::Ok,
            Err(s) => s.code(),
        }
    })
}

fn files(c: &RemoteStore) -> usize {
    c.count_nodes(NodeKind::File).unwrap()
}

/// Every node applied the leader's log and holds `n` files, at the same
/// marker: the retried write landed exactly once on each.
fn assert_converged(tb: &ClusterTestbed, n: usize) {
    let idx = tb.leader_last_log_index();
    tb.wait_applied(idx, CLUSTER_WAIT);
    let markers: Vec<u64> = tb
        .ids()
        .iter()
        .map(|id| tb.node(*id).applied_index())
        .collect();
    assert!(markers.iter().all(|m| *m == markers[0]), "{markers:?}");
    for id in tb.ids() {
        assert_eq!(files(&tb.client(id)), n, "node {id}");
    }
}

fn formed() -> ClusterTestbed {
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    tb.write_via_leader(|c| c.index_bytes("o", "r", "a.rs", b"fn a() {}", None))
        .unwrap();
    assert_converged(&tb, 1);
    tb
}

#[test]
fn leader_log_append_disk_full_answers_resource_exhausted_and_recovers() {
    let _w = watchdog("leader log append disk full", Duration::from_secs(180));
    let tb = formed();
    let l = tb.leader();
    let slot = slot_ptr(&tb, l);
    let marker = tb.node(l).applied_index();
    // The pre-propose disk check passes (the default probe); the append's
    // commit then meets a full disk.
    let st = stall(&tb, l);
    st.fail_log_append(true);
    let c = tb.client(l);
    let e = c
        .index_bytes("o", "r", "b.rs", b"fn b() {}", None)
        .unwrap_err();
    assert!(
        graph_proto::error::is_disk_full(&e.to_string()),
        "a disk-full refusal: {e:?}"
    );
    assert!(e.to_string().contains("Raft log"), "{e}");
    assert!(st.is_stalled(StallSource::LogAppend));
    // The typed status code, straight from the wire.
    assert_eq!(raw_vacuum_code(&tb, l), tonic::Code::ResourceExhausted);
    // Unacknowledged, the marker unchanged, the node alive and serving
    // reads.
    assert_eq!(tb.node(l).applied_index(), marker);
    assert!(raft_running(&tb, l), "the node's Raft did not stop");
    assert_eq!(slot_ptr(&tb, l), slot, "not restarted");
    assert_eq!(files(&c), 1, "LOCAL reads still served");
    // Space is freed: the stall clears by itself, and a retry succeeds.
    st.fail_log_append(false);
    wait_until("the append stall to clear", || st.current().is_none());
    tb.write_via_leader(|c| c.index_bytes("o", "r", "b.rs", b"fn b() {}", None))
        .unwrap();
    assert_converged(&tb, 2);
    assert!(raft_running(&tb, l));
    assert_eq!(slot_ptr(&tb, l), slot, "not restarted");
}

#[test]
fn leader_apply_disk_full_answers_resource_exhausted_and_recovers() {
    let _w = watchdog("leader apply disk full", Duration::from_secs(180));
    let tb = formed();
    let l = tb.leader();
    let slot = slot_ptr(&tb, l);
    let marker = tb.node(l).applied_index();
    let st = stall(&tb, l);
    st.fail_apply(true);
    let c = tb.client(l);
    let e = c
        .index_bytes("o", "r", "b.rs", b"fn b() {}", None)
        .unwrap_err();
    assert!(
        graph_proto::error::is_disk_full(&e.to_string()),
        "a disk-full refusal: {e:?}"
    );
    assert!(e.to_string().contains("apply"), "{e}");
    assert!(st.is_stalled(StallSource::Apply));
    assert_eq!(raw_vacuum_code(&tb, l), tonic::Code::ResourceExhausted);
    assert_eq!(tb.node(l).applied_index(), marker, "marker unchanged");
    assert!(raft_running(&tb, l), "the node's Raft did not stop");
    assert_eq!(slot_ptr(&tb, l), slot, "not restarted");
    assert_eq!(files(&c), 1, "LOCAL reads still served");
    // The Raft core goes on: this node still leads (heartbeats flow).
    assert_eq!(tb.leader(), l);
    st.fail_apply(false);
    wait_until("the apply stall to clear", || st.current().is_none());
    tb.write_via_leader(|c| c.index_bytes("o", "r", "b.rs", b"fn b() {}", None))
        .unwrap();
    assert_converged(&tb, 2);
    assert!(raft_running(&tb, l));
    assert_eq!(slot_ptr(&tb, l), slot, "not restarted");
}

#[test]
fn follower_apply_disk_full_lags_and_catches_up() {
    let _w = watchdog("follower apply disk full", Duration::from_secs(180));
    let tb = formed();
    let l = tb.leader();
    let f = *tb.ids().iter().find(|id| **id != l).unwrap();
    let slot = slot_ptr(&tb, f);
    let marker = tb.node(f).applied_index();
    let st = stall(&tb, f);
    st.fail_apply(true);
    // The leader and the other follower commit and apply it.
    tb.write_via_leader(|c| c.index_bytes("o", "r", "b.rs", b"fn b() {}", None))
        .unwrap();
    let idx = tb.leader_last_log_index();
    wait_until("the follower's apply to stall", || {
        st.is_stalled(StallSource::Apply)
    });
    // Its log keeps up; its store does not move; it is still running.
    wait_until("the follower's log to hold the entry", || {
        tb.node(f).raft().unwrap().metrics().last_log_index >= Some(idx)
    });
    assert_eq!(tb.node(f).applied_index(), marker, "marker unchanged");
    assert!(raft_running(&tb, f), "the node's Raft did not stop");
    assert_eq!(files(&tb.client(f)), 1, "LOCAL reads still served");
    st.fail_apply(false);
    assert_converged(&tb, 2);
    assert!(st.current().is_none());
    assert_eq!(slot_ptr(&tb, f), slot, "not restarted");
}

// ---- linearizable reads during a stall ---------------------------------

/// A linearizable reader of node `id` only, with a long budget: a stall
/// must answer at once, not wait the budget out.
fn lin_reader(tb: &ClusterTestbed, id: u64) -> RemoteStore {
    let mut cfg = graph_client::ClientConfig::new(tb.node(id).endpoint());
    cfg.read_mode = graph_client::ReadMode::Linearizable;
    cfg.retry.budget = Duration::from_secs(30);
    RemoteStore::connect(cfg).unwrap()
}

fn assert_fast_disk_full_read(tb: &ClusterTestbed, id: u64) {
    let r = lin_reader(tb, id);
    let t0 = Instant::now();
    let e = r.count_nodes(NodeKind::File).unwrap_err();
    assert!(
        graph_proto::error::is_disk_full(&e.to_string()),
        "a disk-full answer: {e:?}"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "answered at once, not at the deadline: {:?}",
        t0.elapsed()
    );
}

#[test]
fn a_linearizable_read_on_an_apply_stalled_leader_answers_at_once() {
    let _w = watchdog("linearizable read, apply stall", Duration::from_secs(180));
    let tb = formed();
    let l = tb.leader();
    let st = stall(&tb, l);
    st.fail_apply(true);
    let _ = tb
        .client(l)
        .index_bytes("o", "r", "b.rs", b"fn b() {}", None)
        .unwrap_err();
    assert_fast_disk_full_read(&tb, l);
    st.fail_apply(false);
    wait_until("the stall to clear", || st.current().is_none());
    assert_eq!(lin_reader(&tb, l).count_nodes(NodeKind::File).unwrap(), 2);
    assert_converged(&tb, 2);
}

#[test]
fn a_linearizable_read_on_an_append_stalled_leader_answers_at_once() {
    let _w = watchdog("linearizable read, append stall", Duration::from_secs(180));
    let tb = formed();
    let l = tb.leader();
    let st = stall(&tb, l);
    st.fail_log_append(true);
    let _ = tb
        .client(l)
        .index_bytes("o", "r", "b.rs", b"fn b() {}", None)
        .unwrap_err();
    // Before the peers' election timeout: no newer leader is known yet.
    assert_fast_disk_full_read(&tb, l);
    st.fail_log_append(false);
    wait_until("the stall to clear", || st.current().is_none());
    tb.write_via_leader(|c| c.index_bytes("o", "r", "b.rs", b"fn b() {}", None))
        .unwrap();
    assert_converged(&tb, 2);
}

// ---- a stall longer than the election timeout ---------------------------

/// The leader's log append stalls for longer than an election timeout: the
/// peers elect a new leader; the stalled node, whose held core still says
/// it leads, answers a write `NotLeader` naming the new leader (seen in
/// its `AppendEntries`), so a client of the old leader alone lands its
/// write there. Once space is freed the old leader steps down, its
/// unreplicated entry is truncated, and it rejoins as a follower without
/// a restart.
#[test]
fn a_long_append_stall_moves_leadership_and_the_old_leader_rejoins() {
    let _w = watchdog("long append stall", Duration::from_secs(180));
    let tb = formed();
    let old = tb.leader();
    let slot = slot_ptr(&tb, old);
    let st = stall(&tb, old);
    st.fail_log_append(true);
    let c = tb.client(old);
    let e = c
        .index_bytes("o", "r", "b.rs", b"fn b() {}", None)
        .unwrap_err();
    assert!(graph_proto::error::is_disk_full(&e.to_string()), "{e:?}");
    // The peers elect another leader.
    wait_until("a new leader", || tb.leader() != old);
    let new = tb.leader();
    // The stalled node's raw answer is now NotLeader (UNAVAILABLE) ...
    wait_until("the stalled node to learn of the new leader", || {
        tb.node(old).raft().unwrap().newer_leader().is_some()
    });
    assert_eq!(tb.node(old).raft().unwrap().newer_leader().unwrap().0, new);
    assert_eq!(raw_vacuum_code(&tb, old), tonic::Code::Unavailable);
    // ... and a client of the old leader alone follows it: the write lands.
    c.index_bytes("o", "r", "c.rs", b"fn c() {}", None).unwrap();
    assert_eq!(files(&tb.client(new)), 2);
    // Space is freed: the old leader steps down and catches up.
    st.fail_log_append(false);
    wait_until("the stall to clear", || st.current().is_none());
    wait_until("the old leader to follow", || {
        tb.node(old).raft().unwrap().metrics().state != openraft::ServerState::Leader
    });
    tb.write_via_leader(|c| c.index_bytes("o", "r", "b.rs", b"fn b() {}", None))
        .unwrap();
    assert_converged(&tb, 3);
    assert!(raft_running(&tb, old));
    assert_eq!(slot_ptr(&tb, old), slot, "not restarted");
}

// ---- concurrent writes behind a stalled entry ---------------------------

#[test]
fn concurrent_writes_behind_a_stalled_apply_all_refused_then_land_once() {
    let _w = watchdog("concurrent writes behind a stall", Duration::from_secs(180));
    let tb = formed();
    let l = tb.leader();
    let st = stall(&tb, l);
    st.fail_apply(true);
    let ep = tb.node(l).endpoint();
    let writers: Vec<_> = (0..4)
        .map(|i| {
            let ep = ep.clone();
            std::thread::spawn(move || {
                let mut cfg = graph_client::ClientConfig::new(ep);
                cfg.write_deadline = Duration::from_secs(15);
                let c = RemoteStore::connect(cfg).unwrap();
                c.index_bytes("o", "r", &format!("w{i}.rs"), b"fn w() {}", None)
                    .unwrap_err()
                    .to_string()
            })
        })
        .collect();
    for w in writers {
        let e = w.join().unwrap();
        assert!(graph_proto::error::is_disk_full(&e), "{e}");
    }
    let marker = tb.node(l).applied_index();
    assert_eq!(files(&tb.client(l)), 1, "nothing applied on the leader");
    st.fail_apply(false);
    wait_until("the stall to clear", || st.current().is_none());
    assert!(tb.node(l).applied_index() >= marker);
    // Every client retries: each file lands exactly once.
    for i in 0..4 {
        tb.write_via_leader(|c| c.index_bytes("o", "r", &format!("w{i}.rs"), b"fn w() {}", None))
            .unwrap();
    }
    assert_converged(&tb, 5);
}

// ---- a follower's log append stalls ------------------------------------

#[test]
fn a_follower_append_stall_leaves_the_leader_serving_and_catches_up() {
    let _w = watchdog("follower append stall", Duration::from_secs(180));
    let tb = formed();
    let l = tb.leader();
    let f = *tb.ids().iter().find(|id| **id != l).unwrap();
    let slot = slot_ptr(&tb, f);
    let st = stall(&tb, f);
    st.fail_log_append(true);
    for i in 0..3 {
        tb.write_via_leader(|c| c.index_bytes("o", "r", &format!("f{i}.rs"), b"fn f() {}", None))
            .unwrap();
    }
    wait_until("the follower's append to stall", || {
        st.is_stalled(StallSource::LogAppend)
    });
    assert_eq!(tb.leader(), l, "the leader keeps leading");
    assert_eq!(files(&tb.client(l)), 4);
    assert!(raft_running(&tb, f));
    st.fail_log_append(false);
    assert_converged(&tb, 4);
    assert_eq!(slot_ptr(&tb, f), slot, "not restarted");
}

// ---- real redb errors: a backend whose disk fills ----------------------

/// A testbed whose nodes keep their store and log on [`FullDisk`] files:
/// the full-disk error reaches redb itself and poisons the open database
/// (`PreviousIo`), as a real ENOSPC does.
fn formed_on_full_disks() -> (ClusterTestbed, Vec<FullDisk>) {
    let disks: Vec<FullDisk> = (0..3).map(|_| FullDisk::new()).collect();
    let d2 = disks.clone();
    let mut tb = ClusterTestbed::with_config(3, exts(), move |id, c| {
        c.storage_backend = Some(d2[(id - 1) as usize].factory());
    });
    tb.form();
    tb.write_via_leader(|c| c.index_bytes("o", "r", "a.rs", b"fn a() {}", None))
        .unwrap();
    assert_converged(&tb, 1);
    (tb, disks)
}

#[test]
fn redb_append_disk_full_reopens_the_log_and_recovers() {
    let _w = watchdog("redb append disk full", Duration::from_secs(180));
    let (tb, disks) = formed_on_full_disks();
    let l = tb.leader();
    let slot = slot_ptr(&tb, l);
    let marker = tb.node(l).applied_index();
    let disk = &disks[(l - 1) as usize];
    disk.set_log_full(true);
    let e = tb
        .client(l)
        .index_bytes("o", "r", "b.rs", b"fn b() {}", None)
        .unwrap_err();
    assert!(graph_proto::error::is_disk_full(&e.to_string()), "{e:?}");
    let st = stall(&tb, l);
    assert!(st.is_stalled(StallSource::LogAppend));
    assert_eq!(tb.node(l).applied_index(), marker);
    assert_eq!(files(&tb.client(l)), 1, "LOCAL reads still served");
    // Space comes back: the retry reopens raft.redb (clearing PreviousIo)
    // and the append goes through, without a restart.
    disk.set_log_full(false);
    wait_until("the stall to clear", || st.current().is_none());
    tb.write_via_leader(|c| c.index_bytes("o", "r", "b.rs", b"fn b() {}", None))
        .unwrap();
    assert_converged(&tb, 2);
    assert!(raft_running(&tb, l));
    assert_eq!(slot_ptr(&tb, l), slot, "not restarted");
}

#[test]
fn redb_apply_disk_full_reopens_the_store_and_recovers() {
    let _w = watchdog("redb apply disk full", Duration::from_secs(180));
    let (tb, disks) = formed_on_full_disks();
    let l = tb.leader();
    let slot = slot_ptr(&tb, l);
    let marker = tb.node(l).applied_index();
    let disk = &disks[(l - 1) as usize];
    disk.set_store_full(true);
    let e = tb
        .client(l)
        .index_bytes("o", "r", "b.rs", b"fn b() {}", None)
        .unwrap_err();
    assert!(graph_proto::error::is_disk_full(&e.to_string()), "{e:?}");
    let st = stall(&tb, l);
    assert!(st.is_stalled(StallSource::Apply));
    // Not from the store: it cannot be opened again while the volume is full.
    let applied = tb.node(l).raft().unwrap().metrics().last_applied;
    assert_eq!(applied.map(|a| a.index), Some(marker), "nothing applied");
    assert!(raft_running(&tb, l));
    disk.set_store_full(false);
    wait_until("the stall to clear", || st.current().is_none());
    tb.write_via_leader(|c| c.index_bytes("o", "r", "b.rs", b"fn b() {}", None))
        .unwrap();
    assert_converged(&tb, 2);
    assert!(raft_running(&tb, l));
    assert_eq!(slot_ptr(&tb, l), slot, "not restarted");
}

/// Every node's disk fills (store and log): writes are refused, elections
/// stall on their vote writes too, and nothing exits. Once space is back
/// everywhere the cluster recovers by itself, elects a leader and a
/// retried write lands once on every node, with no restart.
#[test]
fn the_whole_cluster_full_recovers_without_restarts() {
    let _w = watchdog("whole cluster full", Duration::from_secs(240));
    let (tb, disks) = formed_on_full_disks();
    let slots: Vec<usize> = tb.ids().iter().map(|id| slot_ptr(&tb, *id)).collect();
    let l = tb.leader();
    for d in &disks {
        d.set_store_full(true);
        d.set_log_full(true);
    }
    let e = tb
        .client(l)
        .index_bytes("o", "r", "b.rs", b"fn b() {}", None)
        .unwrap_err();
    assert!(graph_proto::error::is_disk_full(&e.to_string()), "{e:?}");
    // Let elections run into the full disks for a while.
    std::thread::sleep(Duration::from_secs(3));
    for id in tb.ids() {
        let state = tb
            .node(id)
            .raft()
            .unwrap()
            .raft
            .metrics()
            .borrow()
            .running_state
            .clone();
        assert!(state.is_ok(), "node {id} still running: {state:?}");
        assert_eq!(files(&tb.client(id)), 1, "node {id}: LOCAL reads");
    }
    for d in &disks {
        d.set_store_full(false);
        d.set_log_full(false);
    }
    for id in tb.ids() {
        let st = stall(&tb, id);
        wait_until("every stall to clear", || st.current().is_none());
    }
    tb.write_via_leader(|c| c.index_bytes("o", "r", "b.rs", b"fn b() {}", None))
        .unwrap();
    assert_converged(&tb, 2);
    for (i, id) in tb.ids().iter().enumerate() {
        assert!(raft_running(&tb, *id));
        assert_eq!(slot_ptr(&tb, *id), slots[i], "node {id} not restarted");
    }
}

// Issue #348: every snapshot build checks the disk guard, the start-up
// ones included.

/// Snapshot names (data, meta and temp files) in a snapshots directory.
fn snapshot_files(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("snap"))
                .collect()
        })
        .unwrap_or_default()
}

/// A free-space probe reading `free`.
fn probe_of(free: &Arc<AtomicU64>) -> FreeSpaceProbe {
    let f = Arc::clone(free);
    Arc::new(move |_| Some(f.load(Ordering::SeqCst)))
}

/// A store ahead of both its snapshot and its log (what an interrupted
/// snapshot install leaves; here made by truncating the log) needs a fresh
/// snapshot before the node may serve. Without room for it the restart
/// fails at once with a `disk full` error naming the remedy, and no copy
/// is started.
#[test]
fn a_stale_install_repair_without_room_fails_the_start_fast() {
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let p = probe_of(&free);
    let mut tb = ClusterTestbed::with_config(1, exts(), move |_, c| {
        c.raft = Some(RaftSettings {
            snapshot_log_entries: u64::MAX,
            ..TEST_RAFT
        });
        c.min_free_disk = 0;
        c.free_space_probe = Some(p.clone());
    });
    let c = tb.client(1);
    for i in 0..3 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    drop(c);
    tb.node_mut(1).stop();
    let dir = tb.data_dir(1);
    // The log keeps its vote and first entry but no longer reaches the
    // store's marker, as after an install's store swap.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut log =
            graph_server::raft::log_store::RedbLogStore::open(&dir.join("raft.redb")).unwrap();
        let from = openraft::LogId::new(openraft::CommittedLeaderId::new(1, 1), 2);
        openraft::storage::RaftLogStorage::truncate(&mut log, from)
            .await
            .unwrap();
        assert_eq!(log.last_index().unwrap(), Some(1));
    });
    drop(rt);
    let snaps = dir.join("snapshots");
    assert!(snapshot_files(&snaps).is_empty());
    free.store(1, Ordering::SeqCst);
    let t = Instant::now();
    let e = tb
        .node_mut(1)
        .try_restart()
        .expect_err("no room for the repair's snapshot");
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    let msg = e.to_string();
    assert!(graph_proto::error::is_disk_full(&msg), "{msg}");
    assert!(
        msg.contains("--min-free-disk") && msg.contains("interrupted snapshot install"),
        "{msg}"
    );
    assert!(
        snapshot_files(&snaps).is_empty(),
        "no temp file: {:?}",
        snapshot_files(&snaps)
    );
}

/// In a three-node cluster, a follower whose start-up rebuild the guard
/// refuses (snapshots folder gone, log purged, too little free) starts,
/// keeps replicating the leader's writes, and builds its snapshot once
/// space frees up.
#[test]
fn a_follower_whose_startup_rebuild_is_refused_keeps_replicating() {
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let p = probe_of(&free);
    let mut tb = ClusterTestbed::with_config(3, exts(), move |id, c| {
        c.raft = Some(RaftSettings {
            snapshot_log_entries: 5,
            log_keep_entries: 2,
            purge_batch_size: 1,
            ..TEST_RAFT
        });
        if id == 3 {
            c.min_free_disk = 0;
            c.free_space_probe = Some(p.clone());
        }
    });
    tb.form();
    assert_ne!(tb.leader(), 3);
    for i in 0..12 {
        let f = small_file(i);
        tb.write_via_leader(|c| c.index_bytes("o", "r", &f.0, &f.1, None))
            .unwrap();
    }
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let raft = tb.node(3).raft().unwrap().raft.clone();
    wait_until("node 3's snapshot and purge", || {
        let m = raft.metrics().borrow().clone();
        m.snapshot.is_some() && m.purged.is_some()
    });
    drop(raft);
    tb.node_mut(3).stop();
    let snaps = tb.data_dir(3).join("snapshots");
    std::fs::remove_dir_all(&snaps).unwrap();
    free.store(1, Ordering::SeqCst);
    tb.node_mut(3).restart();

    let node = tb.node(3).raft().unwrap();
    let st = node.snapshots.build_state();
    assert!(st.failed >= 1, "the start-up rebuild was refused: {st:?}");
    assert!(
        graph_proto::error::is_disk_full(st.last_error.as_deref().unwrap_or("")),
        "{st:?}"
    );
    assert_eq!(node.snapshots.built(), 0);
    assert!(
        snapshot_files(&snaps).is_empty(),
        "{:?}",
        snapshot_files(&snaps)
    );
    assert!(raft_running(&tb, 3));

    for i in 12..15 {
        let f = small_file(i);
        tb.write_via_leader(|c| c.index_bytes("o", "r", &f.0, &f.1, None))
            .unwrap();
    }
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    for id in tb.ids() {
        assert_eq!(files(&tb.client(id)), 15, "node {id}");
    }
    assert!(raft_running(&tb, 3));

    free.store(u64::MAX, Ordering::SeqCst);
    let raft = tb.node(3).raft().unwrap().raft.clone();
    wait_until("node 3's snapshot once space is free", || {
        raft.metrics().borrow().snapshot.is_some()
    });
    assert!(snapshot_files(&snaps).iter().any(|n| n.ends_with(".meta")));
}

/// The `cluster snapshot` race: `snapshot_now`'s own pre-check passes, then
/// space runs out before the build, which the guard refuses. The call
/// answers that at once as `disk full` (RESOURCE_EXHAUSTED on the wire),
/// not a timeout, writes nothing, and the next call succeeds once space is
/// free.
#[test]
fn snapshot_now_answers_a_build_the_guard_refuses_at_once() {
    let armed = Arc::new(AtomicBool::new(false));
    let passes = Arc::new(AtomicU64::new(0));
    let (a, n) = (Arc::clone(&armed), Arc::clone(&passes));
    // Armed: the first check passes, every later one sees a full disk.
    let probe: FreeSpaceProbe = Arc::new(move |_| {
        if a.load(Ordering::SeqCst) && n.fetch_add(1, Ordering::SeqCst) > 0 {
            Some(1)
        } else {
            Some(u64::MAX)
        }
    });
    let tb = ClusterTestbed::with_config(1, exts(), move |_, c| {
        c.raft = Some(RaftSettings {
            snapshot_log_entries: u64::MAX,
            ..TEST_RAFT
        });
        c.min_free_disk = 0;
        c.free_space_probe = Some(probe.clone());
    });
    let c = tb.client(1);
    let f = small_file(1);
    c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    let node = tb.node(1).raft().unwrap().clone();
    let snaps = node.snapshots.dir().to_path_buf();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    armed.store(true, Ordering::SeqCst);
    let t = Instant::now();
    let e = rt
        .block_on(node.snapshot_now(CLUSTER_WAIT))
        .expect_err("the guard refused the build");
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    assert!(
        passes.load(Ordering::SeqCst) >= 2,
        "pre-check, then the build"
    );
    let msg = e.to_string();
    assert!(graph_proto::error::is_disk_full(&msg), "{msg}");
    assert_eq!(
        graph_proto::error::store_error_to_status(&e).code(),
        tonic::Code::ResourceExhausted
    );
    assert!(
        snapshot_files(&snaps).is_empty(),
        "{:?}",
        snapshot_files(&snaps)
    );
    assert!(node.metrics().running_state.is_ok());
    armed.store(false, Ordering::SeqCst);
    let (index, _) = rt.block_on(node.snapshot_now(CLUSTER_WAIT)).unwrap();
    assert!(index > 0);
    assert!(snapshot_files(&snaps).iter().any(|n| n.ends_with(".meta")));
}

// Issue #355: a snapshot install and `--restore` each write a full copy
// of the store; both refuse up front when the volume has no room for it,
// whatever --min-free-disk is (here 0, the `--db` default).

/// Passes a gRPC peer's headers (protocol version, cluster id, extractors
/// hash), so the node takes the call as Raft traffic.
#[derive(Clone)]
struct PeerHeaders {
    cluster: String,
    hash: String,
}

impl tonic::service::Interceptor for PeerHeaders {
    fn call(&mut self, mut req: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
        let md = req.metadata_mut();
        md.insert(
            graph_proto::PROTOCOL_VERSION_HEADER,
            graph_proto::PROTOCOL_VERSION.to_string().parse().unwrap(),
        );
        md.insert("mg-cluster-id", self.cluster.parse().unwrap());
        md.insert("mg-extractors-hash", self.hash.parse().unwrap());
        Ok(req)
    }
}

/// A streamed InstallSnapshot with too little free space for the received
/// file and its staged copy is refused RESOURCE_EXHAUSTED before a byte is
/// written; with room, the same stream gets past the guard (and fails on
/// its digest instead). The node keeps leading.
#[test]
fn a_snapshot_install_without_room_is_refused_and_writes_nothing() {
    use graph_proto::pb;
    let _w = watchdog("snapshot install without room", Duration::from_secs(120));
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let p = probe_of(&free);
    let tb = ClusterTestbed::with_config(1, exts(), move |_, c| {
        c.raft = Some(RaftSettings {
            snapshot_log_entries: u64::MAX,
            ..TEST_RAFT
        });
        c.min_free_disk = 0;
        c.free_space_probe = Some(p.clone());
    });
    let c = tb.client(1);
    let me = c.admin_status().unwrap();
    let snaps = tb.node(1).raft().unwrap().snapshots.dir().to_path_buf();
    let size: u64 = 3;
    let msgs = || {
        vec![
            pb::InstallSnapshotRequest {
                msg: Some(pb::install_snapshot_request::Msg::Header(
                    pb::InstallSnapshotHeader {
                        vote: Some(pb::RaftVote {
                            term: 99,
                            node_id: 7,
                            committed: true,
                        }),
                        last_log_id: None,
                        membership_json: serde_json::to_vec(
                            &graph_server::raft::types::StoredMembership::default(),
                        )
                        .unwrap(),
                        snapshot_id: "x".into(),
                        store_format_version: graph_store::SCHEMA_VERSION,
                        extractors_hash: me.extractors_hash.clone(),
                        size,
                        sha256: "0".repeat(64),
                    },
                )),
            },
            pb::InstallSnapshotRequest {
                msg: Some(pb::install_snapshot_request::Msg::Chunk(vec![1, 2, 3])),
            },
        ]
    };
    let peer = PeerHeaders {
        cluster: me.cluster_id.clone(),
        hash: me.extractors_hash.clone(),
    };
    let endpoint = format!("http://{}", tb.node(1).endpoint());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let send = || {
        rt.block_on(async {
            let ch = tonic::transport::Endpoint::from_shared(endpoint.clone())
                .unwrap()
                .connect()
                .await
                .unwrap();
            let mut r = pb::raft_client::RaftClient::with_interceptor(ch, peer.clone());
            r.install_snapshot(tokio_stream::iter(msgs())).await
        })
        .unwrap_err()
    };
    // One byte short of the received file plus its staged copy.
    free.store(2 * size - 1, Ordering::SeqCst);
    let st = send();
    assert_eq!(st.code(), tonic::Code::ResourceExhausted, "{st:?}");
    assert!(graph_proto::error::is_disk_full(st.message()), "{st:?}");
    assert!(st.message().contains("snapshot install"), "{st:?}");
    let left: Vec<_> = std::fs::read_dir(&snaps)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "no partial file: {left:?}");
    assert_eq!(tb.node(1).raft().unwrap().disk.reservations(), 0);
    // Exactly enough: past the guard, refused on the digest.
    free.store(2 * size, Ordering::SeqCst);
    let st = send();
    assert_eq!(st.code(), tonic::Code::DataLoss, "{st:?}");
    free.store(u64::MAX, Ordering::SeqCst);
    c.index_bytes("o", "r", "a.rs", b"fn a() {}", None).unwrap();
    assert_eq!(c.admin_status().unwrap().role, "leader");
}

/// While an install's stream is open, its two copies are reserved: a
/// snapshot build check that would pass without them is refused because
/// of the reserved bytes. Once the stream closes the reservation is gone.
#[test]
fn an_open_install_reserves_its_copies_until_the_stream_ends() {
    use graph_proto::pb;
    let _w = watchdog("open install reservation", Duration::from_secs(120));
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let p = probe_of(&free);
    let tb = ClusterTestbed::with_config(1, exts(), move |_, c| {
        c.raft = Some(RaftSettings {
            snapshot_log_entries: u64::MAX,
            ..TEST_RAFT
        });
        c.min_free_disk = 0;
        c.free_space_probe = Some(p.clone());
    });
    let c = tb.client(1);
    c.index_bytes("o", "r", "a.rs", b"fn a() {}", None).unwrap();
    let me = c.admin_status().unwrap();
    let node = tb.node(1).raft().unwrap().clone();
    let store = node.disk.store_bytes();
    assert!(store > 1);
    let size: u64 = 1 << 20;
    // Room for the install's two copies plus half the store: a build check
    // passes on its own, but not with the reservation counted.
    free.store(2 * size + store / 2, Ordering::SeqCst);
    assert!(node.disk.check_snapshot().is_ok(), "no reservation yet");
    let header = pb::InstallSnapshotRequest {
        msg: Some(pb::install_snapshot_request::Msg::Header(
            pb::InstallSnapshotHeader {
                vote: Some(pb::RaftVote {
                    term: 99,
                    node_id: 7,
                    committed: true,
                }),
                last_log_id: None,
                membership_json: serde_json::to_vec(
                    &graph_server::raft::types::StoredMembership::default(),
                )
                .unwrap(),
                snapshot_id: "x".into(),
                store_format_version: graph_store::SCHEMA_VERSION,
                extractors_hash: me.extractors_hash.clone(),
                size,
                sha256: "0".repeat(64),
            },
        )),
    };
    let peer = PeerHeaders {
        cluster: me.cluster_id.clone(),
        hash: me.extractors_hash.clone(),
    };
    let endpoint = format!("http://{}", tb.node(1).endpoint());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    // The header, then a stream that never ends until the task is aborted.
    let call = rt.spawn(async move {
        use tokio_stream::StreamExt;
        let ch = tonic::transport::Endpoint::from_shared(endpoint)
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut r = pb::raft_client::RaftClient::with_interceptor(ch, peer);
        let msgs = tokio_stream::iter(vec![header]).chain(tokio_stream::pending());
        r.install_snapshot(msgs).await
    });
    wait_until("the install's reservation", || {
        node.disk.reservations() == 1
    });
    assert!(node.disk.reserved() > 0);
    let e = node.disk.check_snapshot().unwrap_err().to_string();
    assert!(
        graph_proto::error::is_disk_full(&e) && e.contains("being written now"),
        "{e}"
    );
    call.abort();
    wait_until("the reservation to be released", || {
        node.disk.reservations() == 0
    });
    assert_eq!(node.disk.reserved(), 0);
    assert!(node.disk.check_snapshot().is_ok());
    free.store(u64::MAX, Ordering::SeqCst);
    c.index_bytes("o", "r", "b.rs", b"fn b() {}", None).unwrap();
}

/// `--restore <file>` at bootstrap with less free space than the file
/// fails the start at once with a `disk full` error and writes neither the
/// store nor its staging copy.
#[test]
fn a_restore_without_room_fails_the_start_fast() {
    let d = tempfile::tempdir().unwrap();
    let backup = d.path().join("backup.redb");
    {
        let s = graph_store::open_store(&backup, exts()).unwrap();
        s.index_bytes("o", "r", "a.rs", b"fn a() {}", None).unwrap();
    }
    let size = std::fs::metadata(&backup).unwrap().len();
    let dir = d.path().join("n");
    let start = |free: u64| {
        let mut cfg = graph_server::ServeConfig::for_data_dir(
            dir.clone(),
            "127.0.0.1:0".parse().unwrap(),
            graph_server::InitMode::Bootstrap {
                restore: Some(backup.clone()),
            },
            Some(1),
        );
        cfg.raft = Some(TEST_RAFT);
        cfg.min_free_disk = 0;
        cfg.free_space_probe = Some(Arc::new(move |_| Some(free)));
        graph_server::testing::TestServer::try_start_config(cfg, exts())
    };
    let t = Instant::now();
    let e = start(size - 1).err().expect("no room for the restore");
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    let msg = e.to_string();
    assert!(graph_proto::error::is_disk_full(&msg), "{msg}");
    assert!(msg.contains("--restore"), "{msg}");
    assert!(!dir.join("graph.redb").exists(), "no store written");
    assert!(
        !dir.join("graph.redb.restore.tmp").exists(),
        "no staging copy written"
    );
    // With room, the same restore starts and serves the backup.
    let s = start(u64::MAX).unwrap();
    let c = RemoteStore::connect(graph_client::ClientConfig::new(s.endpoint())).unwrap();
    assert_eq!(files(&c), 1);
}
