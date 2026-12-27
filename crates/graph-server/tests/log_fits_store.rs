//! Issue #480: a node's Raft log and its store always fit, whatever runs at
//! the same time and wherever the node dies. One real node (its log, store,
//! snapshots and openraft core) is driven by a leader made up here, which
//! sends what a legal Raft leader may send: batches, snapshots, entries of a
//! deposed leader that never commit. Between them the node builds its own
//! snapshots, dies and starts again.
//!
//! Checked all along ([`Rig::check`]): the log has no hole and no entry that
//! lost, its purge point is at or below the store's marker and the node's
//! snapshot, what the node acknowledged is in the log or the store, and the
//! core runs.
//!
//! openraft's debug assertions reject one legal case (a snapshot over a
//! shorter log whose last entry has a higher term), so that one is only
//! played without them: `cargo test --release -p graph-server --test
//! log_fits_store`. `LOG_FITS_STORE_ROUNDS` makes the stress test longer.
mod support;
use support::*;

use graph_server::full_disk::FullDisk;
use graph_server::raft::disk_stall::StallSource;
use graph_server::raft::node::RaftNode;
use graph_server::raft::snapshot_dir::InstallStep;
use graph_server::raft::types::{Entry, LogId, NodeId, SnapshotFile, SnapshotMeta, TypeConfig};
use graph_server::testing::{ClusterTestbed, CLUSTER_WAIT, TEST_RAFT};
use graph_server::RaftSettings;
use graph_store::{RaftMarker, V2Store};
use openraft::raft::{AppendEntriesRequest, AppendEntriesResponse};
use openraft::{
    BasicNode, CommittedLeaderId, EntryPayload, Membership, Snapshot, StoredMembership, Vote,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Sent = tokio::task::JoinHandle<Result<(), String>>;

const LEADER: NodeId = 99;
const NODE: NodeId = 2;
const NEVER: u64 = u64::MAX;

/// What the test makes the node do, shared with its hooks.
struct Script {
    /// `apply` waits here (before this index) until `apply_go`.
    apply_stop: AtomicU64,
    apply_there: AtomicBool,
    apply_go: AtomicBool,
    /// A build waits, before it takes its view, until `apply_there`.
    build_waits: AtomicBool,
    /// The install panics at this step.
    die_at: Mutex<Option<InstallStep>>,
    /// From this step on nothing can be written at this path (a directory
    /// is there), as on a volume that filled up.
    full_at: Mutex<Option<(InstallStep, PathBuf)>>,
}

impl Script {
    fn new() -> Arc<Self> {
        Arc::new(Script {
            apply_stop: AtomicU64::new(NEVER),
            apply_there: AtomicBool::new(false),
            apply_go: AtomicBool::new(false),
            build_waits: AtomicBool::new(false),
            die_at: Mutex::new(None),
            full_at: Mutex::new(None),
        })
    }

    fn clear(&self) {
        self.apply_stop.store(NEVER, Ordering::SeqCst);
        self.build_waits.store(false, Ordering::SeqCst);
        self.apply_go.store(true, Ordering::SeqCst);
        *self.die_at.lock().unwrap() = None;
        if let Some((_, p)) = self.full_at.lock().unwrap().take() {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

fn wait_flag(f: &AtomicBool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !f.load(Ordering::SeqCst) && Instant::now() < end {
        std::thread::sleep(Duration::from_micros(200));
    }
}

fn log_id(term: u64, index: u64) -> LogId {
    LogId::new(CommittedLeaderId::new(term, LEADER), index)
}

/// `addr`: the node's own, which a restart checks.
fn membership(addr: &str) -> Membership<NodeId, BasicNode> {
    let nodes = BTreeMap::from([
        (LEADER, BasicNode::new("127.0.0.1:9")),
        (NODE, BasicNode::new(addr)),
    ]);
    // The node is a learner: it never campaigns against the made-up leader.
    Membership::new(vec![BTreeSet::from([LEADER])], nodes)
}

struct Rig {
    tb: ClusterTestbed,
    rt: tokio::runtime::Runtime,
    script: Arc<Script>,
    addr: String,
    keep: u64,
    /// The committed history: the term of each index.
    terms: Vec<u64>,
    /// The leader's term.
    term: u64,
    /// The entries below this index were acknowledged.
    acked: u64,
    /// The volume of the Raft log.
    disk: FullDisk,
    /// The next entry to send: all below it are the leader's on the node.
    next: u64,
    seed: u64,
}

impl Rig {
    fn new(keep: u64, seed: u64) -> Self {
        let script = Script::new();
        let s = Arc::clone(&script);
        let disk = FullDisk::new();
        let d = disk.clone();
        let tb = ClusterTestbed::with_config(2, exts(), move |id, c| {
            c.raft = Some(RaftSettings {
                snapshot_log_entries: u64::MAX,
                snapshot_log_bytes: u64::MAX,
                log_keep_entries: keep,
                purge_batch_size: 1,
                ..TEST_RAFT
            });
            c.log_backend = (id == NODE).then(|| d.factory());
            let a = Arc::clone(&s);
            c.testing_apply_gate = Some(Arc::new(move |index| {
                if index == a.apply_stop.load(Ordering::SeqCst) {
                    a.apply_there.store(true, Ordering::SeqCst);
                    wait_flag(&a.apply_go);
                }
            }));
            let b = Arc::clone(&s);
            c.free_space_probe = Some(Arc::new(move |_| {
                if b.build_waits.load(Ordering::SeqCst) {
                    wait_flag(&b.apply_there);
                }
                Some(1 << 40)
            }));
            let i = Arc::clone(&s);
            c.testing_install_hook = Some(Arc::new(move |at| {
                if let Some((step, p)) = &*i.full_at.lock().unwrap() {
                    if *step == at {
                        // Not empty: Windows renames a file over an empty one.
                        std::fs::create_dir_all(p.join("full")).unwrap();
                    }
                }
                if *i.die_at.lock().unwrap() == Some(at) {
                    panic!("testing: the install dies at {at:?}");
                }
            }));
        });
        let addr = tb.node(NODE).endpoint().replace("http://", "");
        let mut rig = Rig {
            tb,
            addr,
            rt: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap(),
            script,
            keep,
            terms: vec![1],
            term: 1,
            next: 0,
            acked: 0,
            disk,
            seed: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
        };
        rig.append(1);
        rig.wait_applied(0);
        rig
    }

    fn rand(&mut self, n: u64) -> u64 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        (self.seed >> 11) % n
    }

    fn node(&self) -> &RaftNode {
        self.tb.node(NODE).raft().unwrap()
    }

    fn id(&self, index: u64) -> LogId {
        log_id(self.terms[index as usize], index)
    }

    fn vote(&self) -> Vote<NodeId> {
        Vote::new_committed(self.term, LEADER)
    }

    /// Grow the history to hold `index`.
    fn grow(&mut self, index: u64) {
        while self.terms.len() as u64 <= index {
            self.terms.push(self.term);
        }
    }

    fn entry(&self, id: LogId) -> Entry {
        Entry {
            log_id: id,
            payload: if id.index == 0 {
                EntryPayload::Membership(membership(&self.addr))
            } else {
                EntryPayload::Blank
            },
        }
    }

    fn send(&self, req: AppendEntriesRequest<TypeConfig>) -> Sent {
        let raft = self.node().raft.clone();
        self.rt.spawn(async move {
            match raft.append_entries(req).await {
                Ok(AppendEntriesResponse::Success) => Ok(()),
                other => Err(format!("{other:?}")),
            }
        })
    }

    fn try_append(&mut self, n: u64) -> Result<(), String> {
        let sent = self.start_append(n);
        self.end_append(sent)
    }

    fn end_append(&mut self, (sent, last): (Sent, u64)) -> Result<(), String> {
        self.rt.block_on(sent).unwrap()?;
        self.next = last + 1;
        self.acked = self.acked.max(self.next);
        Ok(())
    }

    fn start_append(&mut self, n: u64) -> (Sent, u64) {
        self.start_append_committed(n, self.next + n - 1)
    }

    /// The next `n` entries, of which the node is told that those up to
    /// `commit` are committed.
    fn start_append_committed(&mut self, n: u64, commit: u64) -> (Sent, u64) {
        let first = self.next;
        let last = first + n - 1;
        self.grow(last);
        let sent = self.send(AppendEntriesRequest {
            vote: self.vote(),
            prev_log_id: first.checked_sub(1).map(|i| self.id(i)),
            entries: (first..=last).map(|i| self.entry(self.id(i))).collect(),
            leader_commit: Some(self.id(commit)),
        });
        (sent, last)
    }

    /// Send the next `n` entries, committed.
    fn append(&mut self, n: u64) {
        let r = self.try_append(n);
        r.unwrap_or_else(|e| panic!("append of {n} from {}: {e}", self.next));
    }

    /// A leader of a higher term appends `n` entries that never commit and
    /// is deposed; the next one has `tail` entries of the old term more. It
    /// was elected, so it has every acknowledged entry: also those that
    /// this node, just started, has in its log but not in its store yet.
    fn lost_branch(&mut self, n: u64, tail: u64) {
        let base = self.next.max(self.acked) - 1;
        self.grow(base + tail);
        let term = self.term + 1;
        let sent = self.send(AppendEntriesRequest {
            vote: Vote::new_committed(term, LEADER),
            prev_log_id: Some(self.id(base)),
            entries: (1..=n)
                .map(|i| self.entry(log_id(term, base + i)))
                .collect(),
            leader_commit: Some(self.id(base)),
        });
        self.rt.block_on(sent).unwrap().unwrap();
        self.term = term + 1;
    }

    /// Hand the node the leader's snapshot at `index`, as the Raft service
    /// does. The answer comes when the install ended.
    fn install(&mut self, index: u64) -> tokio::task::JoinHandle<bool> {
        self.grow(index);
        let last = self.id(index);
        let path = self.node().snapshots.incoming_path();
        let members = StoredMembership::new(Some(self.id(0)), membership(&self.addr));
        {
            let s = V2Store::open(&path).unwrap();
            let m = RaftMarker {
                term: last.leader_id.term,
                node_id: LEADER,
                index,
            };
            s.mark_only(m, Some(&serde_json::to_vec(&members).unwrap()))
                .unwrap();
        }
        let snapshot = Snapshot {
            meta: SnapshotMeta {
                last_log_id: Some(last),
                last_membership: members,
                snapshot_id: format!("made-up-{index}-{}", self.seed),
            },
            snapshot: Box::new(SnapshotFile { path }),
        };
        self.next = self.next.max(index + 1);
        let (raft, vote) = (self.node().raft.clone(), self.vote());
        self.rt
            .spawn(async move { raft.install_full_snapshot(vote, snapshot).await.is_ok() })
    }

    fn build(&self) {
        let raft = self.node().raft.clone();
        self.rt
            .block_on(async move { raft.trigger().snapshot().await })
            .unwrap();
    }

    /// Apply a batch of `n`, and build a snapshot whose view is taken when
    /// `at` of its entries are applied; returns when the build has ended
    /// and the batch is still running, if there was a build.
    fn build_inside_a_batch(&mut self, n: u64, at: u64) {
        let s = Arc::clone(&self.script);
        let first = self.next;
        s.apply_there.store(false, Ordering::SeqCst);
        s.apply_go.store(false, Ordering::SeqCst);
        s.apply_stop.store(first + at, Ordering::SeqCst);
        s.build_waits.store(true, Ordering::SeqCst);
        let ended = self.node().snapshots.build_state().finished;
        self.build();
        self.append(n);
        let end = Instant::now() + Duration::from_secs(5);
        while self.node().snapshots.build_state().finished == ended && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
        // openraft hears of the build and asks for the purge.
        let upto = (first + at).saturating_sub(1 + self.keep);
        let end = Instant::now() + Duration::from_millis(300);
        while Instant::now() < end
            && upto > 0
            && self.node().metrics().purged.is_none_or(|p| p.index < upto)
        {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn applied(&self) -> Option<u64> {
        let slot = self.tb.node(NODE).slot().unwrap();
        let m = slot.with_store(|s| s.raft_marker()).ok()?;
        m.map(|m| m.index)
    }

    fn wait_applied(&self, index: u64) {
        let end = Instant::now() + CLUSTER_WAIT;
        while self.applied().is_none_or(|a| a < index) {
            assert!(
                self.node().metrics().running_state.is_ok(),
                "the core stopped: {:?}",
                self.node().metrics().running_state
            );
            assert!(Instant::now() < end, "never applied {index}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The invariant, on the running node.
    fn check(&self, when: &str) {
        let node = self.node();
        let state = node.metrics().running_state;
        assert!(state.is_ok(), "{when}: the core stopped: {state:?}");
        // Purged as far as openraft knows; on disk with the next write.
        let pending = node.log_store.pending_purge();
        // A compaction may have been the last to meet a full volume; the next
        // write of the core would open the log again.
        let log = node.log_store.contents().or_else(|_| {
            node.log_store.reopen_db()?;
            node.log_store.contents()
        });
        let log = log.unwrap();
        let purged: Option<LogId> = log
            .meta
            .get("last_purged")
            .and_then(|b| serde_json::from_slice(b).unwrap());
        // After the log: an install may be moving it on.
        let marker = self.applied();
        let ids: Vec<LogId> = log
            .entries
            .iter()
            .map(|(k, v)| {
                let n = |at: usize| u64::from_le_bytes(v[at..at + 8].try_into().unwrap());
                assert_eq!(n(17), *k, "{when}: an entry under another index");
                LogId::new(CommittedLeaderId::new(n(1), n(9)), *k)
            })
            .collect();
        let shown = format!("purged {purged:?}, marker {marker:?}, entries {ids:?}");
        for (want, id) in (purged.map_or(0, |p| p.index + 1)..).zip(&ids) {
            assert_eq!(id.index, want, "{when}: a hole in the log: {shown}");
        }
        // What is purged, this node can still send as a snapshot.
        let snap = node.snapshots.current().map(|(s, _)| s.index);
        assert!(
            purged.is_none_or(|p| snap.is_some_and(|s| p.index <= s)),
            "{when}: purged above the snapshot at {snap:?}: {shown}, files {:?}",
            std::fs::read_dir(self.tb.data_dir(NODE).join("snapshots"))
                .map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
        );
        let Some(marker) = marker else { return };
        assert!(
            purged.is_none_or(|p| p.index <= marker),
            "{when}: purged above the store: {shown}"
        );
        for i in marker + 1..self.acked {
            assert!(
                ids.contains(&self.id(i)),
                "{when}: acknowledged entry {i} is lost: {shown}"
            );
        }
        let live = ids.iter().filter(|id| Some(id.index) > pending);
        for id in live.filter(|id| id.index <= marker) {
            assert_eq!(*id, self.id(id.index), "{when}: a stale entry: {shown}");
        }
    }

    /// An install that ends, so that its purge waits for the next write to
    /// the log.
    fn install_with_a_purge_to_come(&mut self, at: u64) {
        let install = self.install(at);
        assert!(self.rt.block_on(install).unwrap(), "the install failed");
        assert_eq!(self.node().log_store.pending_purge(), Some(at));
    }

    /// Run `f` while one of the next writes to the log meets a full volume
    /// that has room again right after; then a write that surely has room, so
    /// that the log is repaired before the next fault. A volume that fills up
    /// during redb's repair can damage the log: issue #486, and no test here.
    /// Returns whether a write failed.
    fn one_write_fails(&mut self, f: impl FnOnce(&mut Self)) -> bool {
        let n = self.rand(40);
        self.disk.fail_log_write(Some(n));
        f(self);
        let failed = self.disk.fail_log_write(None);
        self.append(1);
        failed
    }

    /// Start again after a crash or a stop, and check at once.
    fn restart(&mut self) {
        self.script.clear();
        self.disk.set_log_full(false);
        self.tb.node_mut(NODE).restart();
        self.check("after the start");
        let marker = self.applied().unwrap();
        // A leader finds out where the node is; from there on it resends.
        self.next = marker + 1;
    }
}

/// Finding 1 of the review: a build that takes its view inside a batch lets
/// openraft purge past what the state machine has reported yet. The next
/// append must go through.
#[test]
fn a_build_inside_a_batch_does_not_stop_the_node() {
    let mut rig = Rig::new(0, 1);
    rig.append(3);
    rig.wait_applied(3);
    rig.build_inside_a_batch(5, 3);
    let purged = rig.node().metrics().purged.map(|p| p.index);
    assert_eq!(purged, Some(6), "openraft's purge reached into the batch");
    // The build's view is durable: nothing to wait for.
    assert_eq!(rig.node().log_store.last_purged_index().unwrap(), Some(6));
    let r = rig.try_append(2);
    rig.script.clear();
    r.expect("an append while the batch runs");
    rig.wait_applied(rig.next - 1);
    rig.check("after the batch");
}

/// The write that carries out a released purge meets a full volume: it
/// waits for room, and the node goes on.
#[test]
fn an_append_with_a_released_purge_on_a_full_volume_waits_for_room() {
    let mut rig = Rig::new(0, 1);
    rig.append(3);
    rig.wait_applied(3);
    rig.install_with_a_purge_to_come(6);
    rig.check("the purge is to come");
    rig.disk.set_log_full(true);
    let sent = rig.start_append(2);
    std::thread::sleep(Duration::from_millis(400));
    let state = rig.node().metrics().running_state;
    assert!(state.is_ok(), "the core stopped: {state:?}");
    assert!(!sent.0.is_finished(), "acknowledged on a full volume");
    assert!(rig.node().disk_stall.is_stalled(StallSource::LogAppend));
    rig.disk.set_log_full(false);
    rig.end_append(sent).unwrap();
    assert_eq!(rig.node().log_store.last_purged_index().unwrap(), Some(6));
    rig.wait_applied(rig.next - 1);
    rig.check("with room again");
}

/// Dev re-review of a8056cc: writes to the log meet a full volume while
/// installs release purges, and appends and compactions run. A second writer
/// beside openraft's core stopped most nodes here. For what this leaves out
/// (issue #486) see [`Rig::one_write_fails`].
#[test]
fn a_log_volume_that_fills_up_and_empties_does_not_stop_the_node() {
    let mut rig = Rig::new(0, 3);
    let mut failed = 0;
    for round in 0..30 {
        let hit = rig.one_write_fails(|rig| {
            let at = rig.next + rig.rand(3);
            let install = rig.install(at);
            assert!(rig.rt.block_on(install).unwrap(), "the install failed");
            for _ in 0..4 {
                rig.append(2);
            }
        });
        failed += u32::from(hit);
        rig.wait_applied(rig.next - 1);
        rig.check(&format!("round {round}"));
    }

    assert!(failed >= 10, "only {failed} writes failed");
}

/// QA of e569277: a node can be killed before it hears that entries it
/// acknowledged are committed, so its store starts behind them. A new leader
/// has those entries, and its own never replace them.
#[test]
fn a_leader_elected_after_a_kill_keeps_the_acknowledged_entries() {
    let mut rig = Rig::new(0, 1);
    for round in 0..10 {
        let sent = rig.start_append_committed(6, rig.next + 1);
        rig.end_append(sent).unwrap();
        rig.tb.node_mut(NODE).kill();
        rig.restart();
        assert!(rig.next < rig.acked, "the store is not behind the log");
        rig.lost_branch(2, 1);
        rig.check(&format!("round {round}, the lost branch"));
        rig.append(8);
        rig.wait_applied(rig.next - 1);
        rig.check(&format!("round {round}"));
    }
}

/// Finding 3: the node holds an entry of a deposed leader's higher term,
/// and dies on either side of the swap for a snapshot whose last entry has a
/// lower term.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "openraft's debug assertions reject this legal case; run with --release"
)]
fn a_lost_entry_of_a_higher_term_does_not_leave_a_hole() {
    for step in [
        InstallStep::Staged,
        InstallStep::Swapped,
        InstallStep::Renamed,
        InstallStep::Promoted,
    ] {
        let mut rig = Rig::new(0, 1);
        rig.append(8);
        rig.wait_applied(8);
        rig.lost_branch(1, 3);
        *rig.script.die_at.lock().unwrap() = Some(step);
        let install = rig.install(11);
        rig.tb.node(NODE).wait_fatal(CLUSTER_WAIT);
        let _ = rig.rt.block_on(install);
        rig.tb.node_mut(NODE).stop();
        rig.restart();
        rig.append(5);
        rig.wait_applied(rig.next - 1);
        rig.check(&format!("{step:?}, after more entries"));
        rig.tb.node_mut(NODE).stop();
        rig.restart();
    }
}

/// The same state, made by hand so that a debug build can start from it:
/// the store is the snapshot's, the log still the old one.
#[test]
fn a_start_after_the_swap_drops_a_lost_entry_of_a_higher_term() {
    let mut rig = Rig::new(0, 1);
    rig.append(8);
    rig.wait_applied(8);
    rig.lost_branch(1, 3);
    rig.tb.node_mut(NODE).stop();
    {
        let s = V2Store::open(rig.tb.data_dir(NODE).join("graph.redb")).unwrap();
        let marker = RaftMarker {
            term: 1,
            node_id: LEADER,
            index: 11,
        };
        s.mark_only(marker, None).unwrap();
    }
    rig.restart();
    assert_eq!(rig.node().log_store.last_purged_index().unwrap(), Some(11));
    rig.append(5);
    rig.wait_applied(16);
    rig.check("after more entries");
    rig.tb.node_mut(NODE).stop();
    rig.restart();
}

fn stress(keep: u64, seed: u64, rounds: u64) {
    let mut rig = Rig::new(keep, seed);
    let mut done = BTreeMap::<&str, u32>::new();
    for round in 0..rounds {
        let op = rig.rand(100);
        let n = 1 + rig.rand(6);
        let name = match op {
            0..=29 => {
                rig.append(n);
                "append"
            }
            30..=49 => {
                let at = rig.rand(n + 1);
                rig.build_inside_a_batch(n + 1, at.min(n));
                // While the batch still runs.
                let more = 1 + rig.rand(3);
                rig.append(more);
                rig.script.clear();
                "build inside a batch"
            }
            50..=52 => {
                rig.build();
                "build"
            }
            53..=56 => {
                let at = rig.next + rig.rand(n);
                rig.install_with_a_purge_to_come(at);
                rig.disk.set_log_full(true);
                let more = 1 + rig.rand(3);
                let sent = rig.start_append(more);
                std::thread::sleep(Duration::from_millis(rig.rand(120)));
                match rig.rand(3) {
                    0 => {
                        rig.tb.node_mut(NODE).kill();
                        let _ = rig.end_append(sent);
                        rig.restart();
                    }
                    1 => {
                        rig.tb.node_mut(NODE).stop();
                        let _ = rig.end_append(sent);
                        rig.restart();
                    }
                    _ => {
                        rig.disk.set_log_full(false);
                        rig.end_append(sent).unwrap();
                        rig.append(1);
                        rig.wait_applied(rig.next - 1);
                    }
                }
                "full log volume"
            }
            57..=58 => {
                rig.one_write_fails(|rig| {
                    let at = rig.next + rig.rand(3);
                    let install = rig.install(at);
                    assert!(rig.rt.block_on(install).unwrap(), "the install failed");
                    rig.append(n);
                });
                "log volume that comes and goes"
            }
            59..=64 => {
                // Only a leader of a later term sends the snapshot; with
                // debug assertions, one at an entry of its own.
                let (lost, tail) = (n.min(3), 1 + rig.rand(6));
                rig.lost_branch(lost, tail);
                let own = rig.terms.len() as u64;
                let old = !cfg!(debug_assertions) && rig.rand(3) > 0;
                let at = if old { own - 1 } else { own };
                let how = rig.rand(3);
                crash_or_install(&mut rig, at, how);
                "lost branch and install"
            }
            65..=84 => {
                let at = rig.next + rig.rand(6);
                let how = rig.rand(5);
                crash_or_install(&mut rig, at, how);
                "install"
            }
            85..=92 => {
                rig.append(n);
                rig.tb.node_mut(NODE).kill();
                rig.restart();
                "kill"
            }
            _ => {
                rig.append(n);
                rig.tb.node_mut(NODE).stop();
                rig.restart();
                "stop"
            }
        };
        *done.entry(name).or_default() += 1;
        let when = format!("keep {keep}, seed {seed}, round {round}, {name}");
        rig.check(&when);
    }
    let last = rig.next - 1;
    rig.append(1);
    rig.wait_applied(last + 1);
    rig.check("at the end");
    eprintln!("keep {keep}, seed {seed}: {rounds} rounds, {done:?}, last index {last}");
}

/// `how` 0: the install dies at a random step. 1: the node goes away while
/// it runs. 4: the volume fills up during it. Else it ends, with an append
/// sent behind it.
fn crash_or_install(rig: &mut Rig, at: u64, how: u64) {
    match how {
        0 => {
            let steps = &InstallStep::ALL[2..];
            let step = steps[rig.rand(steps.len() as u64) as usize];
            *rig.script.die_at.lock().unwrap() = Some(step);
            let install = rig.install(at);
            rig.tb.node(NODE).wait_fatal(CLUSTER_WAIT);
            let _ = rig.rt.block_on(install);
            rig.tb.node_mut(NODE).stop();
            rig.restart();
        }
        4 => {
            let dir = rig.tb.data_dir(NODE);
            rig.grow(at);
            let snap = graph_server::raft::snapshot_dir::stem(Some(&rig.id(at)));
            let full = if rig.rand(2) == 0 {
                // The copy that the store is swapped for.
                (InstallStep::HandedOver, dir.join("graph.redb.install.tmp"))
            } else {
                // The meta of the node's own snapshot, after the swap.
                let snap = dir.join("snapshots").join(format!("{snap}.meta"));
                (InstallStep::Swapped, snap)
            };
            *rig.script.full_at.lock().unwrap() = Some(full);
            let install = rig.install(at);
            rig.tb.node(NODE).wait_fatal(CLUSTER_WAIT);
            let _ = rig.rt.block_on(install);
            rig.tb.node_mut(NODE).stop();
            rig.restart();
        }
        1 => {
            let install = rig.install(at);
            std::thread::sleep(Duration::from_millis(rig.rand(40)));
            if rig.rand(2) == 0 {
                rig.tb.node_mut(NODE).kill();
            } else {
                rig.tb.node_mut(NODE).stop();
            }
            let _ = rig.rt.block_on(install);
            rig.restart();
        }
        _ => {
            let install = rig.install(at);
            std::thread::sleep(Duration::from_millis(rig.rand(10)));
            let n = 1 + rig.rand(4);
            // Ahead of the snapshot in the core's queue it would be refused
            // (its previous entry is only in the snapshot): sent again.
            let end = Instant::now() + CLUSTER_WAIT;
            while let Err(e) = rig.try_append(n) {
                assert!(
                    e.contains("Conflict") && Instant::now() < end,
                    "append behind an install: {e}"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(rig.rt.block_on(install).unwrap(), "the install failed");
        }
    }
}

#[test]
fn the_log_and_the_store_always_fit() {
    let rounds = std::env::var("LOG_FITS_STORE_ROUNDS")
        .ok()
        .and_then(|r| r.parse().ok())
        .unwrap_or(40);
    let seed = std::env::var("LOG_FITS_STORE_SEED")
        .ok()
        .and_then(|r| r.parse().ok())
        .unwrap_or(1);
    std::thread::scope(|s| {
        for keep in [0, 1, 1000] {
            s.spawn(move || stress(keep, seed + keep, rounds));
        }
    });
}
