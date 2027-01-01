//! [`RaftNode`]: start the Raft node over the store (ADR 0004 D5-D7),
//! initialize a one-member cluster when asked (`--bootstrap`, or `--db`
//! mode's first start), resume from the log after, run the snapshot policy,
//! and answer the leader and membership questions the services ask.
use super::disk_stall::DiskStall;
use super::log_store::{AppendObserver, RedbLogStore};
use super::network::{FaultPlan, FaultyNetwork, GrpcNetwork, NetStats, Prober};
use super::snapshot_dir::{SnapshotDir, SnapshotMode};
use super::state_machine::{SmFailpoints, StoreStateMachine};
use super::types::{log_id_of, LogRequest, LogResponse, NodeId, TypeConfig};
use crate::disk::DiskGuard;
use crate::paths::ClusterIdentity;
use crate::slot::StoreSlot;
use graph_store::StoreError;
use openraft::error::{CheckIsLeaderError, ClientWriteError, RaftError};
use openraft::impls::BasicNode;
use openraft::storage::RaftLogStorage;
use openraft::{Config, Raft, RaftMetrics, ServerState, SnapshotPolicy, Vote};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// The suggested client back-off when no leader is known (`NoLeader`).
pub const NO_LEADER_RETRY_MS: u64 = 200;

/// The refusal of a membership change on a `--db` server (ADR 0014).
pub const SINGLE_NODE_REFUSAL: &str =
    "a --db server is a cluster of one; use --data-dir to add nodes";

/// The start of the refusal of a member added (or promoted) by a leader
/// whose purged Raft log no snapshot covers (issue #354).
pub const SNAPSHOT_GAP_REFUSAL: &str = "this node's Raft log is purged and no snapshot covers \
     it (the disk guard refused the build), so it cannot send a new member a snapshot";

/// The purge point when no snapshot reaches it (issue #354): `purged` and
/// `snapshot` are log indices, as openraft's metrics hold them.
pub fn uncovered_purge(purged: Option<u64>, snapshot: Option<u64>) -> Option<u64> {
    let p = purged?;
    snapshot.is_none_or(|s| s < p).then_some(p)
}

/// The index of the snapshot a node is installing, if it is: openraft asks
/// for the purge up to it (and shows it in its metrics) as soon as the
/// install is queued, and moves the applied index only when the install has
/// ended. Outside an install nothing above the applied index is purged:
/// openraft purges below a snapshot of this store, and the start-up checks
/// refuse a store behind its log. Both indices must come from one value of
/// the metrics.
pub fn installing_to(purged: Option<u64>, applied: Option<u64>) -> Option<u64> {
    let p = purged?;
    applied.is_none_or(|a| a < p).then_some(p)
}

/// [`uncovered_purge`] of `m`.
pub(crate) fn gap_in(m: &RaftMetrics<NodeId, BasicNode>) -> Option<u64> {
    uncovered_purge(m.purged.map(|l| l.index), m.snapshot.map(|l| l.index))
}

/// [`installing_to`] of `m`.
pub(crate) fn installing_in(m: &RaftMetrics<NodeId, BasicNode>) -> Option<u64> {
    installing_to(m.purged.map(|l| l.index), m.last_applied.map(|l| l.index))
}

/// How long one request to add a member waits for the snapshot that member
/// needs ([`RaftNode::ready_for_joiner`]). The build goes on, and the next
/// request finds it. About half of a client's default write deadline (10 s),
/// so that `cluster add-learner` asks again and then says why it gave up.
pub const JOINER_SNAPSHOT_WAIT: Duration = Duration::from_secs(5);

/// A request to add a member that comes this soon after the last one is the
/// same one asked again: it is told when the build it waited for has failed.
const JOINER_ASKS_AGAIN: Duration = Duration::from_secs(30);

/// Whether a member can be added now ([`RaftNode::ready_for_joiner`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinerReady {
    Yes,
    /// The snapshot it needs is still being built; ask again.
    Building,
    /// The snapshot is there, the start of the log not purged yet: openraft
    /// waits until no member is being sent those entries. Ask again.
    Purging,
}

/// The snapshot build that requests to add a member wait for.
struct JoinerWait {
    /// The failed builds before it.
    failed: u64,
    asked: tokio::time::Instant,
}

/// How long a blocking `AddLearner` waits for the learner to catch up.
pub const ADD_LEARNER_CATCH_UP: Duration = Duration::from_secs(60);

/// Raft timing and log-retention knobs (the `serve` flags of ADR 0004
/// D5/D7). [`RaftSettings::cluster`] is the `--data-dir` default,
/// [`RaftSettings::standalone`] the stage A `--db` one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RaftSettings {
    /// Leader heartbeat, and openraft's per-`AppendEntries` timeout.
    pub heartbeat_ms: u64,
    pub election_min_ms: u64,
    pub election_max_ms: u64,
    /// Build a snapshot once this many entries were applied since the last
    /// one (`--snapshot-log-entries`, default 10 000).
    pub snapshot_log_entries: u64,
    /// ... or once the applied log entries above the last one hold this
    /// many encoded bytes (`--snapshot-log-bytes`, default 1 GiB; entries
    /// appended but not applied yet count once applied). It is the floor
    /// of the byte trigger: the trigger is the larger of this and
    /// `snapshot_log_percent` of the store file ([`snapshot_bytes_trigger`]).
    pub snapshot_log_bytes: u64,
    /// The byte trigger scales with the store (issue #338): it is at least
    /// this percentage of the store file's length (`--snapshot-log-percent`,
    /// default 10; 0 turns scaling off, leaving `snapshot_log_bytes` alone;
    /// above 100 counts as 100). A snapshot is a full copy of the store, so
    /// on a 100 GB store a fixed 1 GiB trigger would copy it for every GiB of
    /// log; at 10% it copies it once per 10 GB of log. The scaled share is
    /// capped at half the volume's free headroom above what the disk guard
    /// keeps ([`snapshot_bytes_trigger`]), so the log cannot wedge a volume
    /// sized for the fixed trigger.
    pub snapshot_log_percent: u64,
    /// Entries kept in the log below the snapshot (`--log-keep-entries`,
    /// default 1000), so a briefly lagging follower catches up from the
    /// log rather than by a snapshot.
    pub log_keep_entries: u64,
    /// Purge only once this many entries can go at once (default 1).
    pub purge_batch_size: u64,
    /// At most this many entries per `AppendEntries` (the byte cap in the
    /// network also applies).
    pub max_payload_entries: u64,
    /// A leader that has heard from no quorum for this long while a
    /// proposal waits answers that proposal `NoLeader` (retryable), so a
    /// client's write deadline holds during a partition (issue #116).
    /// `NoLeader` does not mean the write was not applied; retries are
    /// idempotent. `None`: `election_max_ms` (by then a follower cut off
    /// from a leader would have started an election), at least twice the
    /// heartbeat. Slow but healthy writes are not
    /// affected: heartbeats keep the quorum acknowledgement fresh however
    /// long an entry takes (`--quorum-loss-timeout`).
    pub quorum_loss_ms: Option<u64>,
    /// The first back-off after a failed snapshot build, ms (default 30 s);
    /// it doubles with each failure in a row up to
    /// [`SNAPSHOT_RETRY_MAX`] (issues #330, #331). Not a `serve` flag.
    pub snapshot_retry_ms: u64,
}

impl RaftSettings {
    /// `--data-dir` defaults: heartbeats every 250 ms, elections after
    /// 1-2 s of silence.
    pub const fn cluster() -> Self {
        Self {
            heartbeat_ms: 250,
            election_min_ms: 1000,
            election_max_ms: 2000,
            snapshot_log_entries: 10_000,
            snapshot_log_bytes: 1 << 30,
            snapshot_log_percent: DEFAULT_SNAPSHOT_LOG_PERCENT,
            log_keep_entries: 1000,
            // 1, not a bigger batch: an entry carries up to 8 MiB of
            // source, so waiting for 64 purgeable entries could keep
            // 512 MiB of log after a snapshot (a whole corpus index is a
            // handful of entries). A purge is one range delete.
            purge_batch_size: 1,
            max_payload_entries: 64,
            quorum_loss_ms: None,
            snapshot_retry_ms: SNAPSHOT_RETRY.as_millis() as u64,
        }
    }

    /// `--db` (stage A) defaults. The sole voter campaigns at once on
    /// start (not at its first tick) and suspends its ticks while
    /// it leads alone ([`TickControl`]), so the timings do not shape
    /// start-up. They paced openraft 0.9.25's tick timer, which woke every
    /// 1.5 heartbeats while suspended (issue #205; it was 50 ms, a tick
    /// every 75 ms). With the patched openraft (issue #226) the suspended
    /// tick loop parks, so they no longer affect an idle server either.
    pub const fn standalone() -> Self {
        Self {
            heartbeat_ms: 500,
            election_min_ms: 2000,
            election_max_ms: 4000,
            ..Self::cluster()
        }
    }

    /// [`standalone`](Self::standalone) for a `--db` server making
    /// reference snapshots (ADR 0014): `log_keep_entries` 0, as a cluster
    /// of one has no follower to catch up from the log, so the log is
    /// purged right up to each snapshot; and `snapshot_log_percent` 0, as a
    /// reference build is free (a few hundred bytes), so scaling the byte
    /// trigger with the store (issue #338) would only let the Raft log grow
    /// to a tenth of the store. An explicit `--log-keep-entries` or
    /// `--snapshot-log-percent` still wins.
    pub const fn standalone_reference() -> Self {
        Self {
            log_keep_entries: 0,
            snapshot_log_percent: 0,
            ..Self::standalone()
        }
    }
}

/// The default of [`RaftSettings::snapshot_log_percent`]
/// (`--snapshot-log-percent`).
pub const DEFAULT_SNAPSHOT_LOG_PERCENT: u64 = 10;

/// The snapshot policy's byte trigger (issue #338): the larger of `floor`
/// (`--snapshot-log-bytes`) and `percent` of `store_bytes` (the store
/// file's length), that share capped at half of `headroom` (the free space
/// above what the disk guard keeps for writes and a snapshot build,
/// [`DiskGuard::snapshot_headroom`]; `None`: unknown, no cap). The cap
/// keeps a log that only a snapshot purges from growing into the room a
/// build needs on a volume sized for the old fixed trigger; it never takes
/// the trigger below `floor`. `percent` 0 is `floor` alone; above 100 counts
/// as 100. Never overflows (the product is taken in 128 bits and is at most
/// `store_bytes`).
pub fn snapshot_bytes_trigger(
    floor: u64,
    percent: u64,
    store_bytes: u64,
    headroom: Option<u64>,
) -> u64 {
    trigger_and_capped(floor, percent, store_bytes, headroom).0
}

/// [`snapshot_bytes_trigger`], and whether the headroom cap lowered it:
/// only when the trigger is below what it would be without the cap (a cap
/// under the floor that the floor overrides anyway is not one).
fn trigger_and_capped(
    floor: u64,
    percent: u64,
    store_bytes: u64,
    headroom: Option<u64>,
) -> (u64, bool) {
    // At most `store_bytes`, so it fits.
    let scaled = (u128::from(store_bytes) * u128::from(percent.min(100)) / 100) as u64;
    let uncapped = floor.max(scaled);
    let trigger = match headroom.map(|h| h / 2) {
        Some(cap) => floor.max(cap.min(scaled)),
        None => uncapped,
    };
    (trigger, trigger < uncapped)
}

/// A leader transfer's in-flight drain waits at most this many
/// `election_timeout_max` ([`RaftSettings::transfer_drain_bound`]; issue
/// #260): tied to the election config, so a cluster with longer timings
/// gets a proportionally longer drain instead of a fixed 10 s that a
/// starved 1-CPU host could exceed.
pub const TRANSFER_DRAIN_ELECTIONS: u64 = 15;

impl RaftSettings {
    /// How long `TransferLeader` waits for the writes and membership
    /// changes in flight to be answered by Raft before it refuses:
    /// [`TRANSFER_DRAIN_ELECTIONS`] times `election_max_ms`.
    pub fn transfer_drain_bound(&self) -> Duration {
        Duration::from_millis(
            self.election_max_ms
                .saturating_mul(TRANSFER_DRAIN_ELECTIONS),
        )
    }

    /// The quorum-loss window (see [`RaftSettings::quorum_loss_ms`]).
    pub fn quorum_loss_window(&self) -> Duration {
        Duration::from_millis(self.quorum_loss_ms.unwrap_or_else(|| {
            self.election_max_ms
                .max(self.heartbeat_ms.saturating_mul(2))
        }))
    }

    /// Checks the timings. Always: `election_min_ms < election_max_ms` and
    /// `heartbeat_ms < election_min_ms` (or followers call elections while
    /// the leader is alive). For a cluster (`multi_member`, the
    /// `--data-dir` mode) also `3 * heartbeat_ms < election_min_ms`: the
    /// freshness lease ([`freshness_lease`]) is `election_min_ms - 2 *
    /// heartbeat_ms`, so it must outlast one heartbeat, or every local read
    /// says `stale_possible` (lease 0) or the flag flickers between
    /// heartbeats. A sole voter (`--db`) is always fresh, so that rule does
    /// not apply to it.
    pub fn validate(&self, multi_member: bool) -> Result<(), String> {
        if self.election_min_ms >= self.election_max_ms {
            return Err(format!(
                "election timeout min ({} ms) must be below election timeout max ({} ms)",
                self.election_min_ms, self.election_max_ms
            ));
        }
        if self.heartbeat_ms >= self.election_min_ms {
            return Err(format!(
                "heartbeat interval ({} ms) must be below election timeout min ({} ms), \
                 or followers call elections while the leader is alive",
                self.heartbeat_ms, self.election_min_ms
            ));
        }
        // openraft refreshes its "last quorum ack" metric at least every
        // 1.5 heartbeats, so a shorter window could fire on a healthy
        // leader between two refreshes. The default always passes; checked
        // when set explicitly or for a cluster, so existing `--db` timings
        // keep working.
        let q = self.quorum_loss_window().as_millis() as u64;
        if (self.quorum_loss_ms.is_some() || multi_member)
            && q < self.heartbeat_ms.saturating_mul(2)
        {
            return Err(format!(
                "quorum-loss timeout ({q} ms) must be at least twice the heartbeat interval \
                 ({} ms), or a healthy leader could answer NoLeader",
                self.heartbeat_ms
            ));
        }
        if multi_member && self.heartbeat_ms.saturating_mul(3) >= self.election_min_ms {
            return Err(format!(
                "heartbeat interval ({} ms) must be below a third of election timeout min \
                 ({} ms): the read freshness lease is election_min - 2 * heartbeat ({} ms) \
                 and must outlast one heartbeat, or local reads report stale_possible \
                 always or intermittently",
                self.heartbeat_ms,
                self.election_min_ms,
                freshness_lease(self).as_millis()
            ));
        }
        Ok(())
    }
}

impl Default for RaftSettings {
    fn default() -> Self {
        Self::cluster()
    }
}

/// Everything [`RaftNode::start`] needs.
pub struct NodeStart {
    pub node_id: NodeId,
    /// Advertised address (`BasicNode.addr` of this node).
    pub advertise: String,
    pub slot: Arc<StoreSlot>,
    pub log_path: std::path::PathBuf,
    pub snapshots: Arc<SnapshotDir>,
    pub identity: Arc<ClusterIdentity>,
    /// Initialize a one-member cluster if the log is not initialized yet.
    pub initialize: bool,
    /// Test-only: the log lives on this storage backend, not in a file.
    pub storage_backend: Option<crate::powercut::BackendFactory>,
    /// This node's extractor version set hash (sent on every Raft RPC).
    pub extractors_hash: String,
    pub settings: RaftSettings,
    pub disk: DiskGuard,
    /// Test hooks.
    pub faults: Option<FaultPlan>,
    pub failpoints: SmFailpoints,
    pub append_observer: Option<AppendObserver>,
    /// Metrics and readiness inputs this node records (stage E).
    pub obs: Arc<crate::observe::Observability>,
    /// Testing only: see [`crate::raft::state_machine::TestingApplyGate`].
    #[doc(hidden)]
    pub testing_apply_gate: Option<crate::raft::state_machine::TestingApplyGate>,
    /// The cluster secret the node's Raft client sends (ADR 0012 D3).
    pub auth: Arc<crate::auth::Auth>,
    /// A `--db` server: a cluster of one by construction, whose membership
    /// never changes (ADR 0014; the backstop in every membership mutator).
    pub single_node: bool,
}

#[derive(Clone)]
pub struct RaftNode {
    pub raft: Raft<TypeConfig>,
    pub log_store: RedbLogStore,
    pub node_id: NodeId,
    pub addr: String,
    pub snapshots: Arc<SnapshotDir>,
    /// The store this node applies to.
    slot: Arc<StoreSlot>,
    /// One [`ready_for_joiner`](Self::ready_for_joiner) at a time: nodes that
    /// join together share one snapshot.
    joiner_snapshot: Arc<tokio::sync::Mutex<Option<JoinerWait>>>,
    /// One [`add_learner`](Self::add_learner) at a time, so that it reads the
    /// membership the one before it left.
    adding: Arc<tokio::sync::Mutex<()>>,
    pub disk: DiskGuard,
    /// Per-peer network outcomes (the last error, shown in `Status`).
    pub net_stats: NetStats,
    /// Test fault injection, also obeyed by the quorum-loss probe.
    pub faults: Option<FaultPlan>,
    /// The quorum-loss check's liveness probes, shared by every write.
    pub prober: Prober,
    /// Test hook ([`crate::server::TestingHooks::withhold_leader`]).
    pub withhold_leader: bool,
    /// The timings this node runs with.
    pub settings: RaftSettings,
    /// Set while this leader hands leadership over (`TransferLeader`): new
    /// proposals, membership changes and read barriers answer `NoLeader`
    /// (the client retries) so the log stops growing and the target, caught
    /// up, gets the old leader's vote. Taken with a compare-exchange: one
    /// transfer at a time.
    pub transferring: Arc<AtomicBool>,
    /// Whether openraft's elections are on, as [`sync_elect`](Self::sync_elect)
    /// last set them (issue #354).
    elect_on: Arc<AtomicBool>,
    /// Serializes [`sync_elect`](Self::sync_elect).
    elect_lock: Arc<std::sync::Mutex<()>>,
    /// Elections are off because of the gap (for the "back on" log line).
    gap_off: Arc<AtomicBool>,
    /// Proposals (writes and membership changes) between their check of
    /// `transferring` and their end: a transfer waits for zero after it
    /// set the flag, so no entry can be appended behind its back.
    pub in_flight: Arc<AtomicUsize>,
    /// Test hook ([`crate::server::TestingHooks::hold_proposal_ms`]): a
    /// write proposal waits this long after it was counted in
    /// [`in_flight`](Self::in_flight), before it reaches Raft.
    pub hold_proposal: Option<Duration>,
    /// Metrics and readiness inputs (apply timings, RPC timings, the last
    /// leader contact and the leader's committed index as heard over
    /// `AppendEntries`): what readiness (D10) and a `LOCAL` read's
    /// [`ReadMeta`](graph_proto::ReadMeta) (D8) both judge by.
    pub obs: Arc<crate::observe::Observability>,
    /// Linearizable reads on this node waiting to apply the leader's read
    /// index right now (a test observes a read parked there).
    pub read_index_waits: Arc<AtomicUsize>,
    /// Disk-full stalls of this node's log append and apply (story 67):
    /// retried in place, and a write waiting here meanwhile answers
    /// `RESOURCE_EXHAUSTED`. Its failpoints are a ClusterTestbed's.
    pub disk_stall: DiskStall,
    /// Whether openraft's tick is suspended because this node leads alone
    /// ([`TickControl`], issue #205), and what holds it on.
    pub ticks: Arc<TickControl>,
    /// A `--db` server ([`NodeStart::single_node`]): every membership
    /// change is refused.
    pub single_node: bool,
}

/// openraft's tick (elections, heartbeats) suspended while this node is the
/// leader and the only member, voter or learner (issue #205): it has nobody
/// to heartbeat and nobody to lose an election to, and every tick publishes
/// the Raft metrics, which wakes the readiness and snapshot-policy loops.
/// With the patched openraft (issue #226) the suspended tick loop parks
/// until `tick(true)` wakes it, so an idle sole voter does not wake at all;
/// on openraft 0.9.25 the loop still woke every 1.5 heartbeats to check the
/// flag. Ticks resume the moment
/// the membership grows (the metrics show it) and are held on for the
/// whole of any membership change ([`TickHold`]), so a new learner is
/// heartbeated from its first entry and a leader that removed itself still
/// steps down.
#[derive(Default)]
pub struct TickControl {
    state: std::sync::Mutex<TickState>,
    changed: tokio::sync::Notify,
}

#[derive(Default)]
struct TickState {
    /// Membership changes in flight ([`TickHold`]).
    holds: usize,
    suspended: bool,
}

impl TickControl {
    /// Whether ticks are suspended right now.
    pub fn suspended(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .suspended
    }

    /// Suspend or resume per `alone` (this node leads alone), unless a
    /// hold keeps them on.
    fn apply(&self, raft: &Raft<TypeConfig>, alone: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let suspend = alone && st.holds == 0;
        if suspend != st.suspended {
            raft.runtime_config().tick(!suspend);
            st.suspended = suspend;
            tracing::debug!(suspended = suspend, "raft ticks");
        }
    }
}

/// Ticks held on while it lives ([`TickControl`]); dropping it lets
/// [`idle_ticks`] decide again.
pub struct TickHold {
    ticks: Arc<TickControl>,
}

impl TickHold {
    fn new(ticks: &Arc<TickControl>, raft: &Raft<TypeConfig>) -> Self {
        let mut st = ticks.state.lock().unwrap_or_else(|e| e.into_inner());
        st.holds += 1;
        if st.suspended {
            raft.runtime_config().tick(true);
            st.suspended = false;
            tracing::debug!(suspended = false, "raft ticks (membership change)");
        }
        Self {
            ticks: Arc::clone(ticks),
        }
    }
}

impl Drop for TickHold {
    fn drop(&mut self) {
        let mut st = self.ticks.state.lock().unwrap_or_else(|e| e.into_inner());
        st.holds -= 1;
        drop(st);
        // One waiter (`idle_ticks`); `notify_one` keeps the permit if it
        // is not waiting right now.
        self.ticks.changed.notify_one();
    }
}

/// Whether this node leads and is the only member (no other voter, no
/// learner): nobody needs its heartbeats ([`TickControl`]).
pub fn leads_alone(m: &RaftMetrics<NodeId, BasicNode>, node: NodeId) -> bool {
    m.state == ServerState::Leader
        && m.current_leader == Some(node)
        && m.membership_config
            .membership()
            .nodes()
            .map(|(id, _)| *id)
            .eq([node])
}

/// Suspends openraft's tick while this node leads alone and resumes it
/// otherwise ([`TickControl`]), re-deciding on every metrics change and
/// whenever a [`TickHold`] ends. Ends when the Raft node shuts down.
async fn idle_ticks(node: RaftNode) {
    let mut rx = node.raft.metrics();
    loop {
        let alone = {
            let m = rx.borrow_and_update();
            if m.running_state.is_err() {
                return;
            }
            leads_alone(&m, node.node_id)
        };
        node.ticks.apply(&node.raft, alone);
        tokio::select! {
            r = rx.changed() => if r.is_err() { return },
            _ = node.ticks.changed.notified() => {}
        }
    }
}

/// One proposal in flight ([`RaftNode::in_flight`]); leaves on drop.
pub struct InFlight(Arc<AtomicUsize>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The leader as this node knows it: id and advertised address.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeaderInfo {
    pub id: Option<NodeId>,
    pub addr: Option<String>,
}

/// Whether `node` (a leader with a write pending for `waited`) has lost
/// its quorum. Both must hold:
/// * some voter configuration (two during a joint change) lacks a
///   majority of voters that `answered` any RPC within the window (this
///   node counts): a heartbeat answer counts, so a slow transfer to a live
///   follower never makes it look gone;
/// * openraft's own quorum acknowledgement is `window` old (never one yet:
///   counted from the write's start).
///
/// Not while it follows (openraft answers the write itself), nor as the
/// sole voter (it is its own quorum).
pub fn quorum_lost(
    m: &RaftMetrics<NodeId, BasicNode>,
    node: NodeId,
    waited: Duration,
    window: Duration,
    answered: impl Fn(NodeId) -> bool,
) -> bool {
    if m.state != ServerState::Leader || m.current_leader != Some(node) {
        return false;
    }
    let mem = m.membership_config.membership();
    if mem.voter_ids().count() <= 1 {
        return false;
    }
    let reachable = mem.get_joint_config().iter().all(|set| {
        let up = set.iter().filter(|v| **v == node || answered(**v)).count();
        up > set.len() / 2
    });
    if reachable {
        return false;
    }
    match m.millis_since_quorum_ack {
        Some(ms) => Duration::from_millis(ms) >= window,
        None => waited >= window,
    }
}

fn fatal(e: impl std::fmt::Display) -> StoreError {
    StoreError::Storage(format!("raft: {e}"))
}

fn write_err(e: RaftError<NodeId, ClientWriteError<NodeId, BasicNode>>) -> StoreError {
    match e {
        RaftError::APIError(ClientWriteError::ForwardToLeader(f)) => StoreError::NotLeader {
            leader_id: f.leader_id,
            leader_addr: f.leader_node.map(|n| n.addr),
        },
        // Another change is still committing (a joiner's auto-promote, say):
        // a moment later this one goes through, so callers retry it like a
        // missing leader rather than give up (a `--join` racing another
        // node's promotion was refused outright).
        RaftError::APIError(ClientWriteError::ChangeMembershipError(
            openraft::error::ChangeMembershipError::InProgress(e),
        )) => {
            tracing::debug!(error = %e, "membership change: another one in progress; retry");
            StoreError::NoLeader {
                retry_after_ms: NO_LEADER_RETRY_MS,
            }
        }
        RaftError::APIError(ClientWriteError::ChangeMembershipError(e)) => {
            StoreError::Rejected(format!("membership change: {e}"))
        }
        RaftError::Fatal(e) => fatal(e),
    }
}

/// How long a membership change waits for its entries to commit. A change
/// that cannot commit (a new voter that refuses every append, a lost
/// quorum) fails with this instead of holding the request forever; its
/// entry stays in the log and commits if the cluster recovers.
pub const MEMBERSHIP_COMMIT_WAIT: Duration = Duration::from_secs(60);

/// A spawned openraft write ([`RaftNode::spawn_holding`]).
type WriteTask<T> =
    tokio::task::JoinHandle<Result<T, RaftError<NodeId, ClientWriteError<NodeId, BasicNode>>>>;

async fn committed<T>(change: WriteTask<T>) -> Result<T, StoreError> {
    // A timeout drops only this wait: the task (and the in-flight count
    // and tick hold it owns) runs on until openraft answers.
    match tokio::time::timeout(MEMBERSHIP_COMMIT_WAIT, change).await {
        Ok(Ok(r)) => r.map_err(write_err),
        Ok(Err(e)) => Err(join_err(e)),
        Err(_) => Err(StoreError::Rejected(commit_timeout_message())),
    }
}

/// The refusal of a membership change that did not commit in time.
fn commit_timeout_message() -> String {
    format!(
        "the membership change did not commit within {MEMBERSHIP_COMMIT_WAIT:?} (a node \
         it adds does not accept the leader's log, or a quorum is unreachable); it may \
         still commit if the cluster recovers: check `cluster members`"
    )
}

/// A proposal task that did not finish: cancelled by the runtime shutting
/// down (the node is going away: `NoLeader`, the client retries
/// elsewhere), or panicked (a storage fault).
fn join_err(e: tokio::task::JoinError) -> StoreError {
    if e.is_cancelled() {
        StoreError::NoLeader {
            retry_after_ms: NO_LEADER_RETRY_MS,
        }
    } else {
        StoreError::Storage(format!("raft proposal task: {e}"))
    }
}

impl RaftNode {
    /// Open the log, spawn the Raft task, initialize a one-member cluster
    /// when asked and the log is fresh, and, when this node is the only
    /// voter, wait until it leads (so a single node serves writes at once).
    pub async fn start(p: NodeStart) -> Result<Self, StoreError> {
        let s = p.settings;
        let config = Config {
            cluster_name: "memory-graph".into(),
            heartbeat_interval: s.heartbeat_ms,
            election_timeout_min: s.election_min_ms,
            election_timeout_max: s.election_max_ms,
            // The policy task below triggers snapshots (entries or bytes
            // since the last one, after the disk guard), so openraft's own
            // policy is off.
            snapshot_policy: SnapshotPolicy::Never,
            max_in_snapshot_log_to_keep: s.log_keep_entries,
            purge_batch_size: s.purge_batch_size.max(1),
            max_payload_entries: s.max_payload_entries.max(1),
            // Our `full_snapshot` streams the whole file in one RPC and
            // races openraft's cancel signal instead of a per-chunk timer.
            install_snapshot_timeout: 60_000,
            ..Config::default()
        }
        .validate()
        .map_err(fatal)?;
        let mut log_store = RedbLogStore::open_with(
            &p.log_path,
            p.storage_backend.as_ref().map(|f| f(&p.log_path)),
        )?;
        log_store.set_observer(p.append_observer.clone());
        let disk_stall = DiskStall::new();
        disk_stall.set_guard(Some(p.disk.clone()));
        // Every snapshot build checks the guard first (issue #348): the
        // start-up repairs below, and openraft's own rebuild inside
        // `Raft::new` when there is no snapshot on disk and the log was
        // purged, which would otherwise start a full copy of the store on a
        // nearly full volume. That rebuild's refusal is not fatal (the
        // builder answers "not built"; the policy builds once space frees).
        p.snapshots.set_disk_guard(Some(p.disk.clone()));
        log_store.set_disk_stall(disk_stall.clone());
        log_store.set_reopen_backend(p.storage_backend.clone());
        {
            let single_node = p.single_node;
            let (slot, snaps, log, disk) = (
                Arc::clone(&p.slot),
                Arc::clone(&p.snapshots),
                log_store.clone(),
                p.disk.clone(),
            );
            tokio::task::spawn_blocking(move || {
                // ADR 0014: a reference above the store (an older store
                // file put back) would let openraft skip entries it purged.
                check_reference_behind_store(&slot, &snaps, &log, single_node)?;
                set_aside_snapshots_below_purge(&snaps, &log)?;
                repair_stale_snapshot(&slot, &snaps, &log)?;
                // Best effort: an outdated snapshot only delays a laggard
                // (the policy's next build replaces it), so a failed or
                // disk-refused rebuild is logged and serve goes on. A
                // reference build needs no room (ADR 0014): no guard.
                let mode = snaps.mode();
                if let Err(e) = repair_outdated_snapshot(&slot, &snaps, || match mode {
                    SnapshotMode::Copy => disk.check_snapshot(),
                    SnapshotMode::Reference => Ok(()),
                }) {
                    tracing::warn!(
                        error = %e,
                        "could not replace a snapshot made by another build at start-up; \
                         the snapshot policy will replace it"
                    );
                }
                // Issue #480: after the repair, so a snapshot covers what
                // this purges.
                if let Some(m) = slot.with_store(|s| s.raft_marker())? {
                    log.fit_to_store(log_id_of(m))?;
                }
                Ok::<(), StoreError>(())
            })
            .await
            .map_err(fatal)??;
        }
        // Issue #354: no campaign from the first tick when the log is
        // purged and no snapshot on disk covers it (openraft's own rebuild
        // inside `Raft::new` may still fix that; `sync_elect`, from the
        // snapshot policy, turns elections back on once a snapshot covers
        // the purge point, or at once for a sole voter).
        let elect_at_start = {
            let purged = log_store.last_purged_index()?;
            let snap = p
                .snapshots
                .current_snapshot()
                .and_then(|s| s.meta.last_log_id.map(|l| l.index));
            uncovered_purge(purged, snap).is_none()
        };
        // openraft restores a committed self-vote as leadership inside
        // `Raft::new` and starts replicating at once, before anything above
        // could stop it: an ex-leader in that state would send a lagging
        // peer the snapshot it does not have. Save the same vote back
        // uncommitted (same term, same candidate: no new promise to anyone),
        // so it starts as a follower with elections off. A sole voter
        // campaigns again just below and wins alone.
        if !elect_at_start {
            let mut ls = log_store.clone();
            if let Some(v) = ls.read_vote().await.map_err(fatal)? {
                if v.is_committed() && v.leader_id().voted_for() == Some(p.node_id) {
                    let down = Vote::new(v.leader_id().get_term(), p.node_id);
                    ls.save_vote(&down).await.map_err(fatal)?;
                    tracing::warn!(
                        term = down.leader_id().get_term(),
                        "not resuming as leader: the Raft log is purged and no snapshot \
                         covers it; starting as a follower"
                    );
                }
            }
        }
        let config = Config {
            enable_elect: elect_at_start,
            ..config
        };
        // Issue #480: no purge gets ahead of the store.
        let marker = p.slot.with_store(|s| s.raft_marker())?;
        let progress = log_store.track_store(marker.map(|m| m.index));
        let has_membership = has_membership(p.initialize, log_store.last_index()?);
        let sm = StoreStateMachine::new(Arc::clone(&p.slot), Arc::clone(&p.snapshots))
            .with_progress(progress)
            .with_failpoints(p.failpoints)
            .with_disk_stall(disk_stall.clone())
            .with_obs(Arc::clone(&p.obs))
            .with_testing_apply_gate(p.testing_apply_gate.clone());
        let net_stats = NetStats::default();
        let net = GrpcNetwork::new(
            Arc::clone(&p.identity),
            &p.extractors_hash,
            net_stats.clone(),
        )
        .with_auth(Arc::clone(&p.auth));
        let net_metrics = net.metrics_slot();
        let config = Arc::new(config);
        let raft = match p.faults.clone() {
            Some(plan) => {
                let net = FaultyNetwork {
                    inner: net,
                    me: p.node_id,
                    plan,
                };
                Raft::new(p.node_id, config, net, log_store.clone(), sm).await
            }
            None => Raft::new(p.node_id, config, net, log_store.clone(), sm).await,
        }
        .map_err(fatal)?;
        let _ = net_metrics.set(raft.metrics());
        let mut initialized_now = false;
        if p.initialize && !raft.is_initialized().await.map_err(fatal)? {
            let mut members = BTreeMap::new();
            members.insert(p.node_id, BasicNode::new(&p.advertise));
            raft.initialize(members).await.map_err(fatal)?;
            initialized_now = true;
        }
        let node = Self {
            raft,
            log_store,
            node_id: p.node_id,
            addr: p.advertise,
            snapshots: p.snapshots,
            slot: p.slot,
            joiner_snapshot: Arc::default(),
            adding: Arc::default(),
            disk: p.disk,
            net_stats,
            faults: p.faults,
            prober: Prober::with_tls(p.auth.peer_tls()),
            withhold_leader: false,
            settings: s,
            transferring: Arc::new(AtomicBool::new(false)),
            elect_on: Arc::new(AtomicBool::new(elect_at_start)),
            elect_lock: Arc::default(),
            gap_off: Arc::new(AtomicBool::new(!elect_at_start)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            hold_proposal: None,
            read_index_waits: Arc::default(),
            disk_stall: disk_stall.clone(),
            obs: p.obs,
            ticks: Arc::default(),
            single_node: p.single_node,
        };
        // The metrics are published by the Raft task, so right after
        // `Raft::new`/`initialize` they may not show the membership yet:
        // wait for it on an initialized node before asking `sole_voter`,
        // or a single node could serve before it knows it leads. A joining
        // node with nothing yet has none to wait for: the leader brings it,
        // which it can only once this node serves.
        if has_membership && node.raft.is_initialized().await.map_err(fatal)? {
            node.raft
                .wait(Some(Duration::from_secs(30)))
                .metrics(
                    |m| {
                        m.membership_config
                            .membership()
                            .voter_ids()
                            .next()
                            .is_some()
                    },
                    "membership loaded",
                )
                .await
                .map_err(|e| fatal(format!("waiting for the membership: {e}")))?;
        }
        if node.sole_voter() {
            let me = node.node_id;
            // `initialize` campaigns at once (and its vote may not show in
            // the metrics yet: no second campaign). A restart whose
            // committed vote is its own resumes as leader at once; one
            // that is not (a crash mid-campaign) starts as a follower and
            // would campaign only at its first tick, 1.5 heartbeats away.
            // Alone, it has nobody to wait for.
            if !initialized_now && node.metrics().state != ServerState::Leader {
                node.raft.trigger().elect().await.map_err(fatal)?;
            }
            node.raft
                .wait(Some(Duration::from_secs(30)))
                .metrics(
                    |m| m.state == ServerState::Leader && m.current_leader == Some(me),
                    "single-voter leader",
                )
                .await
                .map_err(|e| fatal(format!("waiting to become leader: {e}")))?;
        }
        // ADR 0014: a reference written before openraft ran (the start-up
        // move from a copy, or after an upgrade) is at the store's applied
        // index, so the policy never finds a build due and a build at that
        // index is reused: nothing would ever purge the log below it on an
        // idle server. Purge it now.
        if node.snapshots.mode() == SnapshotMode::Reference {
            if let Err(e) = node.purge_to_snapshot(Duration::from_secs(30)).await {
                tracing::warn!(error = %e, "could not purge the log up to the snapshot at start-up");
            }
        }
        tokio::spawn(snapshot_policy(node.clone(), s));
        tokio::spawn(idle_ticks(node.clone()));
        Ok(node)
    }

    /// Whether this node is the one and only voter.
    fn sole_voter(&self) -> bool {
        let m = self.metrics();
        let voters: Vec<NodeId> = m.membership_config.membership().voter_ids().collect();
        voters == [self.node_id]
    }

    pub fn metrics(&self) -> RaftMetrics<NodeId, BasicNode> {
        self.raft.metrics().borrow().clone()
    }

    pub fn leader(&self) -> LeaderInfo {
        if self.withhold_leader {
            return LeaderInfo::default();
        }
        let m = self.metrics();
        let id = m.current_leader;
        let addr = id.and_then(|id| {
            m.membership_config
                .membership()
                .get_node(&id)
                .map(|n| n.addr.clone())
        });
        LeaderInfo { id, addr }
    }

    /// Whether this node leads right now (as far as it knows; a proposal
    /// is what confirms it).
    pub fn is_leader(&self) -> bool {
        if self.withhold_leader {
            return false;
        }
        let m = self.metrics();
        m.state == ServerState::Leader && m.current_leader == Some(self.node_id)
    }

    /// The error a leader-only operation answers on another node:
    /// `NotLeader` naming the leader when one is known, else `NoLeader`.
    pub fn not_leader(&self) -> StoreError {
        let l = self.leader();
        match l.id {
            Some(_) if l.addr.is_some() => StoreError::NotLeader {
                leader_id: l.id,
                leader_addr: l.addr,
            },
            _ => StoreError::NoLeader {
                retry_after_ms: NO_LEADER_RETRY_MS,
            },
        }
    }

    /// `NoLeader` while a leadership transfer runs (or the test hook
    /// withholds the leader).
    pub fn no_leader_while_transferring(&self) -> Result<(), StoreError> {
        if self.withhold_leader || self.transferring.load(Ordering::SeqCst) {
            return Err(StoreError::NoLeader {
                retry_after_ms: NO_LEADER_RETRY_MS,
            });
        }
        Ok(())
    }

    /// Wait until no proposal is in flight (each leaves once openraft has
    /// answered it), for at most `bound`. Returns whether it drained.
    pub async fn drain_in_flight(&self, bound: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + bound;
        while self.in_flight.load(Ordering::SeqCst) > 0 {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        true
    }

    /// Enter a proposal: counted in [`in_flight`](Self::in_flight) first,
    /// then refused (`NoLeader`) while a transfer runs. The count drops
    /// when the returned guard does.
    /// The backstop of the single-node rule (ADR 0014): a `--db` server
    /// is a cluster of one, so no membership change reaches Raft there
    /// (the Admin service refuses them first, `FAILED_PRECONDITION`). A
    /// reference snapshot can never be streamed, so a second member must
    /// never exist.
    fn membership_change_allowed(&self) -> Result<(), StoreError> {
        if self.single_node {
            return Err(StoreError::Rejected(SINGLE_NODE_REFUSAL.into()));
        }
        Ok(())
    }

    /// The index this node's Raft log is purged up to, when no snapshot
    /// covers it (issue #354): the snapshots folder was missing or stale at
    /// start-up and the disk guard refused the rebuild. openraft chooses a
    /// snapshot for any peer behind the purge point and stops its Raft core
    /// ("snapshot not found") when there is none, so such a node must not
    /// lead a cluster with other members, nor add one, until the snapshot
    /// policy has built the snapshot.
    ///
    /// Also the case while a snapshot is being installed, and with the same
    /// consequences: see [`installing_snapshot`](Self::installing_snapshot).
    pub fn snapshot_gap(&self) -> Option<u64> {
        gap_in(&self.metrics())
    }

    /// The index of the snapshot this node is installing ([`installing_to`]).
    pub fn installing_snapshot(&self) -> Option<u64> {
        installing_in(&self.metrics())
    }

    /// Whether this node may campaign: not while [`snapshot_gap`](Self::snapshot_gap)
    /// holds and other voters exist (a sole voter has nobody to send a
    /// snapshot to, and nobody else to lead), nor during a leadership
    /// transfer away from it.
    fn may_campaign(&self, m: &RaftMetrics<NodeId, BasicNode>) -> bool {
        !self.transferring.load(Ordering::SeqCst) && (gap_in(m).is_none() || self.sole_voter())
    }

    /// Switch openraft's elections to [`may_campaign`](Self::may_campaign)
    /// when that changes, logging a change the gap caused. Only a change is
    /// written: the snapshot policy calls this on every metrics change, and
    /// must not undo an `elect(false)` someone else set on a healthy node.
    pub(crate) fn sync_elect(&self) {
        // One at a time: a transfer starting between the read and the
        // switch must not have its "off" overwritten.
        let _g = self
            .elect_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // One value, so the message is about what the decision was made on.
        let m = self.metrics();
        let on = self.may_campaign(&m);
        if self.elect_on.swap(on, Ordering::SeqCst) == on {
            return;
        }
        self.raft.runtime_config().elect(on);
        if self.transferring.load(Ordering::SeqCst) {
            return;
        }
        if on {
            if self.gap_off.swap(false, Ordering::SeqCst) {
                tracing::info!("elections back on: a snapshot covers the purged Raft log");
            }
        } else if let Some(index) = installing_in(&m) {
            self.gap_off.store(true, Ordering::SeqCst);
            tracing::info!(
                snapshot = index,
                "not campaigning while this node installs a snapshot from the leader"
            );
        } else {
            self.gap_off.store(true, Ordering::SeqCst);
            tracing::warn!(
                purged = gap_in(&m).unwrap_or(0),
                "not campaigning: the Raft log is purged and no snapshot covers it \
                 (the disk guard refused the build); this node could not send a lagging \
                 member a snapshot. Free disk space so the snapshot policy can build one"
            );
        }
    }

    /// The refusal of a change that adds a member (or a voter) while
    /// [`snapshot_gap`](Self::snapshot_gap) holds: the new member needs a
    /// snapshot this node does not have (issue #354).
    fn adding_allowed(&self) -> Result<(), StoreError> {
        match self.snapshot_gap() {
            Some(p) => Err(StoreError::Rejected(format!(
                "{SNAPSHOT_GAP_REFUSAL} (purged up to index {p}); free disk space so the \
                 snapshot policy can build one (see `cluster status`), then retry"
            ))),
            None => Ok(()),
        }
    }

    fn proposal(&self) -> Result<InFlight, StoreError> {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let guard = InFlight(Arc::clone(&self.in_flight));
        self.no_leader_while_transferring()?;
        Ok(guard)
    }

    /// Ticks on for a membership change ([`TickControl`]).
    fn tick_hold(&self) -> TickHold {
        TickHold::new(&self.ticks, &self.raft)
    }

    /// Snapshots this node installed from a leader since it started.
    pub fn snapshots_installed(&self) -> u64 {
        self.snapshots.installed()
    }

    /// Run `f`'s openraft call in its own task, which owns `hold` (the
    /// in-flight count, and for a membership change the tick hold) until
    /// openraft answers. Once handed to openraft an entry is appended
    /// whether or not anyone still waits, so the count must not drop with
    /// a caller that stopped waiting (a cancelled RPC, a dropped forward,
    /// a timeout): a transfer could drain to zero while the entry is still
    /// on its way into the log (#232).
    fn spawn_holding<H, T, F, Fut>(&self, hold: H, f: F) -> tokio::task::JoinHandle<T>
    where
        H: Send + 'static,
        T: Send + 'static,
        F: FnOnce(Raft<TypeConfig>) -> Fut,
        Fut: std::future::Future<Output = T> + Send + 'static,
    {
        let call = f(self.raft.clone());
        tokio::spawn(async move {
            let _hold = hold;
            call.await
        })
    }

    /// Propose one command and wait for it to be applied on this node
    /// (ADR 0004 D7): returns the entry's response and its log index. The
    /// disk guard runs first (`RESOURCE_EXHAUSTED` on the wire).
    pub async fn propose(&self, req: LogRequest) -> Result<(LogResponse, u64), StoreError> {
        let in_flight = self.proposal()?;
        if let Some(hold) = self.hold_proposal {
            tokio::time::sleep(hold).await;
        }
        // Only the node that would append checks its disk; a follower
        // answers `NotLeader` naming the leader, whatever its disk.
        if self.metrics().state == ServerState::Leader {
            self.disk.check("write")?;
            // A log append or apply of this node retrying a full disk
            // (story 67): a new entry would only queue behind it.
            if let Some(m) = self.disk_stall.current() {
                return Err(self.stalled_answer(m));
            }
        }
        // ADR 0009 D5: this node's apply of the entry links to the request's
        // `rpc` span (the apply runs on the state machine's task). Only
        // with traces on; the link is dropped once the proposal answers.
        let _link = self
            .obs
            .apply_links
            .register(&req.command, crate::telemetry::current_rpc_context());
        // Once handed to openraft the entry is appended whether or not
        // anyone still waits for it: dropping `client_write` does not
        // withdraw it. So the write runs in its own task, which holds the
        // in-flight count until openraft answers, not until this caller
        // stops waiting (a cancelled RPC, or the quorum-loss answer below).
        // Otherwise a transfer could drain to zero while the entry is still
        // on its way into the log, check the target's lag, and then leave
        // the target one entry short, so no voter grants it a vote (#232).
        //
        // A partitioned leader holding such a write keeps a transfer from
        // starting, but cannot hang it: the transfer's drain is bounded by
        // `RaftSettings::transfer_drain_bound` and then refuses ("writes
        // in flight did not finish"), leadership staying here.
        let mut write =
            self.spawn_holding(
                in_flight,
                |raft| async move { raft.client_write(req).await },
            );
        tokio::select! {
            r = &mut write => match r {
                Ok(Ok(resp)) => {
                    let index = resp.log_id().index;
                    Ok((resp.response().clone(), index))
                }
                Ok(Err(e)) => Err(write_err(e)),
                Err(e) => Err(join_err(e)),
            },
            e = self.quorum_lost() => Err(e),
            // This node's log append or apply met a full disk and retries
            // in place: the write is not acknowledged (it may still land
            // once space is freed; a retry is idempotent, D2/D7).
            m = self.disk_stall.stalled() => Err(self.stalled_answer(m)),
        }
    }

    /// What a request waiting on this node gets while it retries a full
    /// disk (story 67): the disk-full refusal (`RESOURCE_EXHAUSTED`), or,
    /// when a stalled log append holds this node's Raft core and a peer
    /// already leads in a higher term (seen in its `AppendEntries`, which
    /// the held core cannot act on, so this node's own metrics still say
    /// it leads), `NotLeader` naming that peer: the client follows it and
    /// its write lands there.
    pub fn stalled_answer(&self, msg: String) -> StoreError {
        if self
            .disk_stall
            .is_stalled(super::disk_stall::StallSource::LogAppend)
        {
            if let Some((leader_id, leader_addr)) = self.newer_leader() {
                return StoreError::NotLeader {
                    leader_id: Some(leader_id),
                    leader_addr,
                };
            }
        }
        StoreError::Storage(msg)
    }

    /// A peer that leads in a term above this node's own Raft term, as
    /// seen in the `AppendEntries` it sent here.
    pub fn newer_leader(&self) -> Option<(NodeId, Option<String>)> {
        let m = self.metrics();
        let (term, id) = self.obs.seen_leader()?;
        if term <= m.current_term || id == self.node_id || id == 0 {
            return None;
        }
        let addr = m
            .membership_config
            .membership()
            .get_node(&id)
            .map(|n| n.addr.clone());
        Some((id, addr))
    }

    /// One shared probe round ([`Prober::round`]) over the voters that
    /// answered nothing within `window`: one probe per peer per `tick`
    /// however many writes wait, each within half the window. A test partition ([`FaultPlan`]) cuts
    /// probes as it cuts Raft RPCs.
    async fn probe_silent_voters(&self, window: Duration, tick: Duration) {
        let m = self.raft.metrics().borrow().clone();
        let mem = m.membership_config.membership();
        let peers: Vec<(NodeId, String)> = mem
            .voter_ids()
            .filter(|id| *id != self.node_id)
            .filter(|id| {
                self.faults
                    .as_ref()
                    .is_none_or(|f| f.connected(self.node_id, *id))
            })
            .filter_map(|id| mem.get_node(&id).map(|n| (id, n.addr.clone())))
            .collect();
        // A probe may need a new TCP + HTTP/2 connection: a heartbeat is
        // too tight for that under load (QA: a false NoLeader in 1 of 10
        // runs on a loaded 32-core host), so it gets half the window.
        let timeout = (window / 2).max(tick);
        self.prober
            .round(&self.net_stats, peers, window, tick, timeout)
            .await;
    }

    /// Resolves (with `NoLeader`) once this node leads but has heard from
    /// no quorum for [`RaftSettings::quorum_loss_window`] (issue #116): a
    /// leader cut off from its majority cannot commit, and openraft would
    /// keep the proposal pending until the partition heals. `NoLeader` does
    /// not mean the write was not applied: the entry may still commit later
    /// (if this node keeps leading once healed), and retries are idempotent
    /// (ADR 0004 D2/D7). Never resolves on a sole voter, or while the
    /// quorum answers (a Raft RPC or a liveness probe), however long the
    /// write itself takes.
    async fn quorum_lost(&self) -> StoreError {
        let window = self.settings.quorum_loss_window();
        let started = tokio::time::Instant::now();
        let mut rx = self.raft.metrics();
        let tick = Duration::from_millis(self.settings.heartbeat_ms.max(1));
        loop {
            let lost = {
                let m = rx.borrow_and_update();
                quorum_lost(&m, self.node_id, started.elapsed(), window, |id| {
                    self.net_stats.answered_within(id, window)
                })
            };
            // Before calling the quorum gone, ask the silent voters directly:
            // a slow transfer to a live peer also silences it (openraft
            // sends no heartbeat meanwhile). An answer counts for a window.
            let lost = lost && {
                self.probe_silent_voters(window, tick).await;
                let m = rx.borrow();
                quorum_lost(&m, self.node_id, started.elapsed(), window, |id| {
                    self.net_stats.answered_within(id, window)
                })
            };
            if lost {
                tracing::warn!(
                    window_ms = window.as_millis() as u64,
                    "no quorum acknowledged this leader within the window; \
                     answering the pending write NoLeader"
                );
                return StoreError::NoLeader {
                    retry_after_ms: NO_LEADER_RETRY_MS,
                };
            }
            // Metrics change at least every 1.5 heartbeats (openraft's
            // tick) once a peer exists (a sole voter never gets here: its
            // ticks may be suspended); the sleep also bounds the wait when
            // they do not.
            let _ = tokio::time::timeout(tick, rx.changed()).await;
        }
    }

    /// Before `id` is added: make sure that an empty member is sent a
    /// snapshot of this node's store. Waits for at most
    /// [`JOINER_SNAPSHOT_WAIT`]. Call it before the membership is read, which
    /// can change during the wait.
    ///
    /// A log that was never purged starts at index 0, and openraft sends an
    /// empty member that log and never a snapshot. But the store can hold
    /// data that no log entry has: a restored node (`--restore`) starts a new
    /// log beside a full store. Its members would become voters without that
    /// data, and nobody would notice. Nothing on disk tells such a store from
    /// one that got everything from its log (a node that an older version
    /// restored has no mark), so this asks for a snapshot in both cases. The
    /// purge point is durable and is never undone: whatever happens next,
    /// this node does not replay its log to an empty member again. The first
    /// entry is enough for that; `log_keep_entries` stay for a member that
    /// only lags.
    ///
    /// A learner that an older version added and that never received anything
    /// gets the snapshot too when it joins (`--join`): it takes nothing from
    /// the leader until its join is accepted, which is after this. Without
    /// `--join` (`cluster add-learner`) this is no guarantee: the leader sends
    /// it the log as soon as it runs, and once it has any of that before the
    /// purge is done, it goes on from the log. Such a node is to be removed,
    /// cleared and joined again. So is a learner that has replayed the log
    /// already, and one that was cleared: openraft does not allow a follower
    /// to lose what it acknowledged.
    pub async fn ready_for_joiner(&self, id: NodeId) -> Result<JoinerReady, StoreError> {
        let m = self.metrics();
        let matched = m
            .replication
            .as_ref()
            .and_then(|r| r.get(&id))
            .is_some_and(|l| l.is_some());
        if m.purged.is_some() || matched {
            return Ok(JoinerReady::Yes);
        }
        let slot = Arc::clone(&self.slot);
        let empty = tokio::task::spawn_blocking(move || {
            use graph_store::StoreRead;
            slot.with_store(|s| s.count_nodes(graph_core::NodeKind::Org))
                .map(|orgs| orgs == 0)
        })
        .await
        .map_err(fatal)??;
        // Whatever is written from here on is in the log.
        if empty {
            return Ok(JoinerReady::Yes);
        }
        match tokio::time::timeout(JOINER_SNAPSHOT_WAIT, self.purge_first_entry()).await {
            Ok(r) => r.map(|()| JoinerReady::Yes),
            Err(_) if self.metrics().snapshot.is_some() => Ok(JoinerReady::Purging),
            Err(_) => Ok(JoinerReady::Building),
        }
    }

    /// [`ready_for_joiner`](Self::ready_for_joiner) without its time limit:
    /// purge at least the first log entry, below the current snapshot, or one
    /// built now when there is none.
    async fn purge_first_entry(&self) -> Result<(), StoreError> {
        let mut wait = self.joiner_snapshot.lock().await;
        if self.metrics().purged.is_some() {
            return Ok(());
        }
        let failed = match &*wait {
            Some(w) if w.asked.elapsed() < JOINER_ASKS_AGAIN => w.failed,
            _ => self.snapshots.build_state().failed,
        };
        // Stays when the time limit ends this call: the next one goes on
        // waiting for the same build.
        *wait = Some(JoinerWait {
            failed,
            asked: tokio::time::Instant::now(),
        });
        let r = self.snapshot_and_purge(failed).await;
        *wait = None;
        r
    }

    /// `failed`: the builds that had failed before the one waited for.
    async fn snapshot_and_purge(&self, failed: u64) -> Result<(), StoreError> {
        let not_added = |e| match e {
            StoreError::Storage(msg) => StoreError::Storage(format!(
                "{msg}; a new member needs a snapshot of this node's store, and no member was \
                 added"
            )),
            e => e,
        };
        let published = || async {
            self.raft
                .wait(None)
                .metrics(|m| m.snapshot.is_some(), "a snapshot for a new member")
                .await
                .map_err(fatal)
        };
        // A build that runs already (the policy's, or one an earlier request
        // started) is waited for: a second copy would not fit on a disk that
        // the first is filling.
        while self.metrics().snapshot.is_none() && self.snapshots.build_state().running() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if self.metrics().snapshot.is_none() && self.snapshots.current().is_some() {
            // Built, and openraft publishes it a moment later.
            let _ = tokio::time::timeout(JOINER_SNAPSHOT_WAIT / 2, published()).await;
        }
        if self.metrics().snapshot.is_none() {
            let now = self.snapshots.build_state();
            if now.failed > failed {
                let e = build_failed_error(&self.disk, self.snapshots.mode(), &now);
                return Err(not_added(e));
            }
            tracing::info!(
                "building a snapshot for the node that joins: the store may hold data that the \
                 Raft log does not"
            );
            let limit = JOINER_SNAPSHOT_WAIT * 2;
            self.snapshot_now(limit).await.map_err(not_added)?;
        }
        let snapshot = self.metrics().snapshot.map_or(0, |s| s.index);
        let upto = snapshot.saturating_sub(self.settings.log_keep_entries);
        self.raft.trigger().purge_log(upto).await.map_err(fatal)?;
        self.raft
            .wait(None)
            .metrics(|m| m.purged.is_some(), "the first log entry purged")
            .await
            .map_err(fatal)?;
        tracing::info!(
            snapshot,
            upto,
            "purged the start of the Raft log: a node that joins gets a snapshot"
        );
        Ok(())
    }

    /// The log index of the membership if `id` is in it at `addr` (a retried
    /// add whose first attempt committed); refused if it is at another one.
    fn added_already(&self, id: NodeId, addr: &str) -> Result<Option<u64>, StoreError> {
        let m = self.metrics();
        let Some(n) = m.membership_config.membership().get_node(&id) else {
            return Ok(None);
        };
        if n.addr != addr {
            return Err(StoreError::Rejected(format!(
                "node {id} is already a member at {}, not {addr}",
                n.addr
            )));
        }
        tracing::info!(node = id, "add-learner: already a member at this address");
        Ok(Some(m.membership_config.log_id().map_or(0, |l| l.index)))
    }

    /// Hold every [`add_learner`](Self::add_learner) where it waits for the
    /// one before it, until the guard is dropped: tests make requests meet
    /// there.
    #[doc(hidden)]
    pub async fn hold_adding(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.adding).lock_owned().await
    }

    /// Add `id` at `addr` as a learner (a membership log entry); with
    /// `blocking`, wait until it has caught up. Returns the entry's index;
    /// for a member at `addr` already, the membership's. The caller asks
    /// [`ready_for_joiner`](Self::ready_for_joiner) first.
    pub async fn add_learner(
        &self,
        id: NodeId,
        addr: &str,
        blocking: bool,
    ) -> Result<u64, StoreError> {
        if let Some(index) = self.added_already(id, addr)? {
            return Ok(index);
        }
        self.membership_change_allowed()?;
        self.adding_allowed()?;
        let adding = self.adding.lock().await;
        // By the one that had the lock: openraft would keep that address and
        // answer success.
        if let Some(index) = self.added_already(id, addr)? {
            return Ok(index);
        }
        let hold = (self.proposal()?, self.tick_hold());
        // openraft's own `blocking` waits only its default half second and
        // then answers success whatever the learner's state, so the wait
        // for catch-up is ours, with a real timeout and a real error.
        // The task drops the in-flight count once the entry is committed:
        // the catch-up wait below appends nothing, so it must not hold up a
        // transfer's drain.
        let node = BasicNode::new(addr);
        let r = committed(self.spawn_holding(hold, |raft| async move {
            raft.add_learner(id, node, false).await
        }))
        .await?;
        drop(adding);
        let index = r.log_id().index;
        if blocking && id != self.node_id {
            self.raft
                .wait(Some(ADD_LEARNER_CATCH_UP))
                .metrics(
                    |m| {
                        m.replication
                            .as_ref()
                            .and_then(|r| r.get(&id))
                            .and_then(|l| l.as_ref())
                            .is_some_and(|l| l.index >= index)
                    },
                    "the new learner caught up",
                )
                .await
                .map_err(|e| {
                    StoreError::Rejected(format!(
                        "node {id} at {addr} was added as a learner (log index {index}) but did \
                         not catch up within {ADD_LEARNER_CATCH_UP:?}: {e}"
                    ))
                })?;
        }
        Ok(index)
    }

    /// Make exactly `voters` the voters (joint consensus, learners kept).
    /// Returns the final membership entry's index.
    pub async fn change_membership(&self, voters: BTreeSet<NodeId>) -> Result<u64, StoreError> {
        self.membership_change_allowed()?;
        self.adding_allowed()?;
        let hold = (self.proposal()?, self.tick_hold());
        let r = committed(self.spawn_holding(hold, |raft| async move {
            raft.change_membership(voters, true).await
        }))
        .await?;
        Ok(r.log_id().index)
    }

    /// Make `id` (already a learner) a voter, keeping every other member
    /// as it is at the moment the change is applied: an add, not a
    /// replacement of the voter set, so two promotes racing each other
    /// both take effect. Returns the final membership entry's index.
    pub async fn promote(&self, id: NodeId) -> Result<u64, StoreError> {
        self.membership_change_allowed()?;
        self.adding_allowed()?;
        let hold = (self.proposal()?, self.tick_hold());
        let change = openraft::ChangeMembers::AddVoterIds(BTreeSet::from([id]));
        let r = committed(self.spawn_holding(hold, |raft| async move {
            raft.change_membership(change, true).await
        }))
        .await?;
        Ok(r.log_id().index)
    }

    /// Remove `id` from the membership (joint consensus for a voter, which
    /// is not kept as a learner). The guards are the caller's
    /// (`Admin.Remove`). Returns the final membership entry's index.
    pub async fn remove(&self, id: NodeId, voter: bool) -> Result<u64, StoreError> {
        self.membership_change_allowed()?;
        let hold = (self.proposal()?, self.tick_hold());
        let ids = BTreeSet::from([id]);
        let change = if voter {
            openraft::ChangeMembers::RemoveVoters(ids)
        } else {
            openraft::ChangeMembers::RemoveNodes(ids)
        };
        let r = committed(self.spawn_holding(hold, |raft| async move {
            raft.change_membership(change, false).await
        }))
        .await?;
        Ok(r.log_id().index)
    }

    /// Replace member `id`'s address with `addr` (`--update-advertise`):
    /// one membership entry, voters and learners unchanged
    /// (`ChangeMembers::SetNodes`; every replication stream is rebuilt with
    /// the new address). The guards are the caller's
    /// (`Admin.UpdateAdvertise`). Returns the entry's index.
    pub async fn set_node_addr(&self, id: NodeId, addr: &str) -> Result<u64, StoreError> {
        self.membership_change_allowed()?;
        let hold = (self.proposal()?, self.tick_hold());
        let change = openraft::ChangeMembers::SetNodes(std::collections::BTreeMap::from([(
            id,
            BasicNode::new(addr),
        )]));
        let r = committed(self.spawn_holding(hold, |raft| async move {
            raft.change_membership(change, false).await
        }))
        .await?;
        Ok(r.log_id().index)
    }

    /// Build a snapshot now (after the disk guard) and wait until the
    /// current snapshot covers what was applied when asked; returns its
    /// `(index, term)`.
    ///
    /// A build that fails while this waits answers its error at once (a
    /// full disk as `disk full ...`, `RESOURCE_EXHAUSTED` on the wire), not a
    /// timeout (issues #330, #331).
    ///
    /// openraft ignores a trigger while a build runs, so a request that
    /// lands during an automatic build would be answered by that build,
    /// which may end below `applied`. Then this triggers a fresh build itself
    /// as soon as no build runs (single flight), after the disk guard again
    /// (a refusal answers at once), and not after the policy's back-off or
    /// duty floor: an explicit request is not throttled by the automatic
    /// policy (issue #408).
    ///
    /// The grace before building again (`EXPLICIT_REBUILD_GRACE`, 200 ms) is
    /// a heuristic for openraft publishing a just-finished snapshot into its
    /// metrics: on a busy node that takes longer, this can start a redundant
    /// build, correct but costly (a full copy in copy mode).
    pub async fn snapshot_now(&self, timeout: Duration) -> Result<(u64, u64), StoreError> {
        let applied = self.metrics().last_applied.map_or(0, |l| l.index);
        let before = self.snapshots.build_state();
        self.trigger_explicit_build().await?;
        // The build counters when this last triggered one.
        let mut triggered = before.clone();
        let mut triggered_at = tokio::time::Instant::now();
        // When this first saw a build end since that trigger.
        let mut ended_at: Option<tokio::time::Instant> = None;
        let deadline = tokio::time::Instant::now() + timeout;
        let mut rx = self.raft.metrics();
        loop {
            let done = rx.borrow().snapshot.filter(|s| s.index >= applied);
            if let Some(s) = done {
                // A reference at the applied index is reused, and openraft
                // purges only after a new one: purge here, so `cluster
                // snapshot` on an idle reference server never leaves an
                // unpurged log behind (ADR 0014).
                // This also purges where openraft's own purge waits for
                // `purge_batch_size` entries: an explicit request purges.
                if self.snapshots.mode() == SnapshotMode::Reference {
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    self.purge_to_snapshot(left).await?;
                }
                return Ok((s.index, s.leader_id.term));
            }
            let now = self.snapshots.build_state();
            if now.failed > before.failed {
                return Err(build_failed_error(&self.disk, self.snapshots.mode(), &now));
            }
            if now.cancelled > before.cancelled {
                return Err(fatal(
                    "the snapshot build was cancelled (a snapshot install or the node's \
                     shutdown); try again",
                ));
            }
            // No build runs and no snapshot covers `applied`, yet a build
            // ended since the last trigger (one that was running when
            // asked, below `applied`) or none started after it (openraft
            // ignored it: it came while openraft was still finishing a
            // build). After a grace for openraft to publish or start, build
            // again: the policy's back-off does not apply here.
            if !now.running() {
                let since = if now.finished > triggered.finished {
                    Some(*ended_at.get_or_insert_with(tokio::time::Instant::now))
                } else if now.started == triggered.started {
                    Some(triggered_at)
                } else {
                    None
                };
                if since.is_some_and(|t| t.elapsed() >= EXPLICIT_REBUILD_GRACE) {
                    if now.finished > triggered.finished {
                        tracing::info!(
                            applied,
                            "cluster snapshot: the build ended below the requested index; \
                             building again"
                        );
                    } else {
                        tracing::debug!(
                            applied,
                            "cluster snapshot: no build started after the trigger; triggering again"
                        );
                    }
                    triggered = now.clone();
                    triggered_at = tokio::time::Instant::now();
                    ended_at = None;
                    self.trigger_explicit_build().await?;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(fatal(format!(
                    "waiting for the snapshot: no snapshot at or above {applied} after {timeout:?}"
                )));
            }
            tokio::select! {
                r = rx.changed() => if r.is_err() { return Err(fatal("raft stopped")) },
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
    }

    /// The disk guard (a copy build only; a reference writes no copy, ADR
    /// 0014), then openraft's trigger: what `cluster snapshot` does before
    /// each build it asks for.
    async fn trigger_explicit_build(&self) -> Result<(), StoreError> {
        if self.snapshots.mode() == SnapshotMode::Copy {
            self.disk.check_snapshot()?;
        }
        self.raft.trigger().snapshot().await.map_err(fatal)
    }

    /// Purge the log up to the current snapshot, keeping
    /// `log_keep_entries`, if it is not purged that far yet, and wait (up to
    /// `wait`) until it is. openraft purges only right after a new snapshot,
    /// so a snapshot that was already current (a reference written at
    /// start-up, or reused at the same index) would otherwise leave the log
    /// as it was (ADR 0014).
    pub async fn purge_to_snapshot(&self, wait: Duration) -> Result<(), StoreError> {
        let m = self.metrics();
        let Some(snap) = m.snapshot else {
            return Ok(());
        };
        let upto = snap.index.saturating_sub(self.settings.log_keep_entries);
        if upto == 0 || m.purged.map_or(0, |p| p.index) >= upto {
            return Ok(());
        }
        tracing::info!(
            upto,
            snapshot = snap.index,
            "purging the log up to the snapshot"
        );
        self.raft.trigger().purge_log(upto).await.map_err(fatal)?;
        let waited = self
            .raft
            .wait(Some(wait))
            .metrics(
                |m| m.purged.map_or(0, |p| p.index) >= upto,
                "the log purged up to the snapshot",
            )
            .await;
        if let Err(e) = waited {
            tracing::warn!(
                upto,
                wait_ms = wait.as_millis() as u64,
                error = %e,
                "the log purge up to the snapshot did not finish in time; it goes on"
            );
        }
        Ok(())
    }

    /// openraft's read barrier (ADR 0004 D8, `LINEARIZABLE`): confirms
    /// leadership with a quorum and waits for the applied index to reach
    /// the read index, which it returns (a follower's read waits until it
    /// applied that index: `Admin.ReadIndex`).
    pub async fn ensure_linearizable(&self) -> Result<u64, StoreError> {
        self.no_leader_while_transferring()?;
        // A disk-full stall of this node (story 67): its applied index
        // cannot move (apply) or it cannot lead (append), so the barrier
        // would only wait out the client's deadline; answer at once.
        if let Some(m) = self.disk_stall.current() {
            return Err(self.stalled_answer(m));
        }
        let barrier = tokio::select! {
            r = self.raft.ensure_linearizable() => r,
            m = self.disk_stall.stalled() => return Err(self.stalled_answer(m)),
        };
        match barrier {
            Ok(read) => Ok(read.map_or(0, |l| l.index)),
            Err(RaftError::APIError(CheckIsLeaderError::ForwardToLeader(f))) => {
                Err(StoreError::NotLeader {
                    leader_id: f.leader_id,
                    leader_addr: f.leader_node.map(|n| n.addr),
                })
            }
            Err(RaftError::APIError(CheckIsLeaderError::QuorumNotEnough(_))) => {
                Err(StoreError::NoLeader {
                    retry_after_ms: NO_LEADER_RETRY_MS,
                })
            }
            Err(RaftError::Fatal(e)) => Err(fatal(e)),
        }
    }

    /// How fresh a `LOCAL` read on this node is (ADR 0004 D8), a
    /// best-effort hint (see [`freshness_lease`]). The leader is fresh
    /// while a quorum acknowledged it within the lease (a sole voter always
    /// is); a follower while it heard from a leader within the lease and
    /// has applied the commit index that leader sent. No known leader:
    /// stale possible.
    pub fn read_meta(&self) -> graph_proto::ReadMeta {
        let m = self.metrics();
        let applied = m.last_applied.map_or(0, |l| l.index);
        let lease = freshness_lease(&self.settings);
        let known = !self.withhold_leader && m.current_leader.is_some();
        if known && m.state == ServerState::Leader && m.current_leader == Some(self.node_id) {
            let voters = m.membership_config.membership().voter_ids().count();
            let acked = leader_within_lease(voters, m.millis_since_quorum_ack, lease);
            return graph_proto::ReadMeta {
                applied_index: applied,
                leader_committed_index: Some(applied),
                stale_possible: !acked || self.transferring.load(Ordering::SeqCst),
            };
        }
        let last = self.obs.last_leader_contact();
        let committed = last.and_then(|(_, c)| c);
        let recent = last.is_some_and(|(at, _)| at.elapsed() < lease);
        graph_proto::ReadMeta {
            applied_index: applied,
            leader_committed_index: committed,
            stale_possible: follower_stale(known, recent, applied, committed),
        }
    }

    pub async fn shutdown(&self) {
        // A running snapshot build stops within a few rows (and no new one
        // starts), so the store's close need not wait for its copy (issues
        // #337, #336).
        self.snapshots.shut_down();
        // A disk-full retry gives up, so the Raft core it may hold can stop.
        self.disk_stall.stop();
        if let Err(e) = self.raft.shutdown().await {
            tracing::warn!(error = %e, "raft shutdown");
        }
        // A background compaction after a purge keeps `raft.redb` open;
        // wait for it so a restart in this process can reopen the file.
        let log = self.log_store.clone();
        let drained = tokio::task::spawn_blocking(move || {
            log.wait_compaction(super::log_store::COMPACT_DRAIN)
        })
        .await
        .unwrap_or(false);
        if !drained {
            tracing::warn!("raft shutdown: the log compaction did not end in time");
        }
    }

    /// The log file's size.
    pub fn log_bytes(&self) -> u64 {
        self.log_store.file_bytes()
    }
}

/// The snapshot policy (ADR 0004 D7): build a snapshot once
/// `snapshot_log_entries` entries were applied above the last one, or the
/// applied entries above it hold the byte trigger's log bytes
/// ([`AppliedBytes`]; the trigger is [`snapshot_bytes_trigger`] of
/// `snapshot_log_bytes`, `snapshot_log_percent` and the store file's
/// length, read at most every [`POLICY_TICK`] by [`BytesTrigger`]), if the
/// disk guard allows; openraft
/// then purges the log below it, keeping `log_keep_entries`. Ends when the
/// Raft node shuts down.
///
/// It re-evaluates on every metrics change (an append, an apply, a new
/// snapshot), and every [`POLICY_TICK`] only while it waits on something
/// time can change: a build the disk guard refused is retried once space
/// frees up even on an idle cluster, a running build is followed until it
/// ends, and a back-off runs out. With none of these, an idle node does
/// not wake it (issue #205). The byte count covers the applied entries
/// above the last snapshot whenever they were appended, so neither a
/// restart, a build nor a lagging apply loses any of them.
///
/// Builds are followed through [`SnapshotDir::build_state`] (issues #330,
/// #331), not a timer: a build that runs for an hour on a large store is
/// waited for, not reported as failed and re-triggered. A build that
/// failed (the builder never fails openraft's command, which would stop
/// the Raft core; see `SnapshotBuilder::build_snapshot`) is retried after
/// [`snapshot_backoff`]: `snapshot_retry_ms`, doubling per failure in a
/// row up to [`SNAPSHOT_RETRY_MAX`], forever; each failure is logged at
/// error with the space a build needs and the volume, and recorded as the
/// reason `cluster status` shows ([`SnapshotDir::blocked`]). After a
/// successful build that took longer than [`DUTY_FLOOR_MIN`], the next one
/// waits as long as that one took, so builds on a large store never run
/// back to back (at most half the time is spent building). A build
/// openraft never started (its trigger was ignored) is triggered again
/// after `snapshot_retry_ms`.
async fn snapshot_policy(node: RaftNode, s: RaftSettings) {
    let mut rx = node.raft.metrics();
    let entries = s.snapshot_log_entries.max(1);
    let retry = Duration::from_millis(s.snapshot_retry_ms.max(1));
    let mut last_snap = rx.borrow().snapshot.map(|l| l.index);
    let mut counted = AppliedBytes::new(last_snap.unwrap_or(0));
    let mut pending: Option<Pending> = None;
    // No build before this (a back-off after a failure, or the duty floor
    // after a long build).
    let mut not_before: Option<std::time::Instant> = None;
    // The build counters as last seen (the duty floor starts at an end).
    let mut seen = node.snapshots.build_state();
    let mut disk_refused = false;
    let mut trigger = BytesTrigger::new(&s);
    loop {
        let (applied, snap, gap, installing, running) = {
            let m = rx.borrow();
            (
                m.last_applied.map_or(0, |l| l.index),
                m.snapshot.map(|l| l.index),
                gap_in(&m),
                installing_in(&m).is_some(),
                m.running_state.is_ok(),
            )
        };
        if !running {
            return;
        }
        // Issue #354: no campaign while no snapshot covers the purged log.
        node.sync_elect();
        if counted.stale(snap.unwrap_or(0), applied) {
            // Not a reset to "now" on a new snapshot: the entries applied
            // above it (appended while it was built) still count
            // (issue #211).
            let log = node.log_store.clone();
            let mut next = counted;
            counted = tokio::task::spawn_blocking(move || {
                next.update(snap.unwrap_or(0), applied, |a, b| {
                    log.bytes_between(a, b).unwrap_or(0)
                });
                next
            })
            .await
            .unwrap_or(AppliedBytes {
                snap: snap.unwrap_or(0),
                upto: applied.max(snap.unwrap_or(0)),
                bytes: 0,
            });
        }
        let builds = node.snapshots.build_state();
        if builds.finished > seen.finished {
            // The duty floor, from the build's own end (not from openraft
            // publishing the snapshot, which comes a moment later: a tick
            // in between must not start the next build at once).
            // Not after a failed or cancelled one (issue #337): its
            // `last_duration` is still the previous success's.
            if builds.failed == seen.failed && builds.cancelled == seen.cancelled {
                if let Some(d) = builds.last_duration.filter(|d| *d >= DUTY_FLOOR_MIN) {
                    tracing::info!(
                        took_s = d.as_secs(),
                        "snapshot policy: the next build waits as long as this one took"
                    );
                    let until = std::time::Instant::now() + d;
                    not_before = Some(not_before.map_or(until, |t| t.max(until)));
                }
            }
            seen = builds.clone();
        }
        if snap != last_snap {
            last_snap = snap;
            if pending
                .as_ref()
                .is_some_and(|p| snap.unwrap_or(0) >= p.applied)
            {
                pending = None;
            }
            if snap.is_some() && builds.consecutive_failures == 0 {
                node.snapshots.set_blocked(None);
            }
        }
        // Only a build this policy triggered (and waits for) sets the
        // back-off: a failed `cluster snapshot` (`snapshot_now`) or start-up
        // repair answers its own caller and does not delay the policy. (A
        // failed one does count in `consecutive_failures`, which sizes the
        // next back-off; a build the disk guard refused, issue #348, is not
        // counted there.)
        if let Some(mut p) = pending.take() {
            if builds.failed > p.builds.failed {
                let n = builds.consecutive_failures.max(1);
                let wait = snapshot_backoff(retry, n);
                let why = build_failed_message(&node.disk, node.snapshots.mode(), &builds);
                let (need, dir) = node.disk.snapshot_need();
                // Every failure is an error: the Raft log is not purged
                // until a build succeeds, and keeps growing.
                tracing::error!(
                    failures = n,
                    error = builds.last_error.as_deref().unwrap_or("unknown"),
                    need_bytes = need,
                    volume = %dir.display(),
                    retry_in_s = wait.as_secs(),
                    loud = n >= SNAPSHOT_FAILURES_LOUD,
                    "snapshot build failed; retrying after a back-off (a build needs about \
                     need_bytes free on the volume; the Raft log is not purged meanwhile)"
                );
                node.snapshots.set_blocked(Some(why));
                not_before = Some(std::time::Instant::now() + wait);
            } else if builds.cancelled > p.builds.cancelled && !builds.running() {
                // Cancelled by an install or the shutdown (issue #337): not a
                // failure; build again when one is still due.
                tracing::info!(
                    "the snapshot build was cancelled (a snapshot install or the shutdown); \
                     building again when one is due"
                );
            } else if builds.running() {
                // Still building, however long it takes.
                pending = Some(p);
            } else if builds.finished > p.builds.finished {
                // Built; openraft publishes the snapshot a moment later.
                let done = *p.done.get_or_insert_with(std::time::Instant::now);
                if done.elapsed() < retry {
                    pending = Some(p);
                } else {
                    tracing::warn!(
                        "a snapshot build ended without a newer snapshot; triggering again"
                    );
                }
            } else if p.at.elapsed() < retry {
                // Not started yet.
                pending = Some(p);
            } else {
                tracing::warn!("a triggered snapshot build never started; triggering again");
            }
        }
        if not_before.is_some_and(|t| std::time::Instant::now() >= t) {
            not_before = None;
        }
        let since = applied.saturating_sub(snap.unwrap_or(0));
        let bytes = counted.bytes;
        let trigger_bytes = trigger.current(std::time::Instant::now(), || {
            let store = node.disk.store_bytes();
            (store, node.disk.snapshot_headroom(store))
        });
        // Something must be applied above the snapshot for a build to cover
        // it: a lagging apply (or a byte limit of 0 from a library caller)
        // never makes the same snapshot due again, which would rebuild it
        // after every SNAPSHOT_RETRY.
        // A purged log no snapshot covers (issue #354) needs one now,
        // whatever the triggers say: the node does not campaign until then.
        // Not while a snapshot is being installed (issue #479): that is the
        // new snapshot, and a build asked for now runs right after it.
        let due = !installing
            && applied > snap.unwrap_or(0)
            && (gap.is_some() || since >= entries || bytes >= trigger_bytes);
        if !due {
            // Nothing to retry (a snapshot arrived some other way).
            if disk_refused {
                node.snapshots.set_blocked(None);
            }
            disk_refused = false;
        }
        if due && pending.is_none() && not_before.is_none() {
            // A reference build writes no copy (ADR 0014): never postponed
            // for lack of room, so the log is purged however full the
            // volume is.
            let room = match node.snapshots.mode() {
                SnapshotMode::Copy => node.disk.check_snapshot(),
                SnapshotMode::Reference => Ok(()),
            };
            match room {
                Ok(()) => {
                    if disk_refused {
                        // The postponement is over (space freed).
                        node.snapshots.set_blocked(None);
                    }
                    disk_refused = false;
                    tracing::info!(applied, since, bytes, trigger_bytes, "building a snapshot");
                    let builds = node.snapshots.build_state();
                    if node.raft.trigger().snapshot().await.is_err() {
                        return;
                    }
                    pending = Some(Pending {
                        applied,
                        at: std::time::Instant::now(),
                        builds,
                        done: None,
                    });
                }
                Err(e) => {
                    if !disk_refused {
                        tracing::warn!(error = %e, "snapshot postponed");
                        if let Some(p) = gap {
                            tracing::warn!(
                                purged = p,
                                "not campaigning: the Raft log is purged and no snapshot \
                                 covers it (the disk guard refused the build); this node could \
                                 not send a lagging member a snapshot. Free disk space so the \
                                 snapshot policy can build one"
                            );
                        }
                        disk_refused = true;
                        node.snapshots
                            .set_blocked(Some(format!("snapshot postponed: {e}")));
                    }
                }
            }
        }
        let waiting = disk_refused || pending.is_some() || not_before.is_some();
        tokio::select! {
            r = rx.changed() => if r.is_err() { return },
            _ = tokio::time::sleep(POLICY_TICK), if waiting => {}
        }
    }
}

/// What the policy logs about its byte trigger: constant messages (ADR
/// 0009 D9; the fields carry the numbers), as macros so that the log
/// macros take them as literals and a test can check them.
macro_rules! trigger_log {
    () => {
        "snapshot policy: a snapshot is built once the log above the last one holds \
         trigger_bytes (the larger of --snapshot-log-bytes and --snapshot-log-percent of the \
         store file, the latter capped at half the free headroom above --min-free-disk plus one \
         snapshot copy)"
    };
}
macro_rules! trigger_log_fixed {
    () => {
        "snapshot policy: a snapshot is built once the log above the last one holds \
         trigger_bytes (--snapshot-log-bytes; --snapshot-log-percent 0)"
    };
}
macro_rules! trigger_log_capped {
    () => {
        concat!(trigger_log!(), ": capped by the disk's free headroom")
    };
}

/// The policy's byte trigger with the store size it scales with (issue
/// #338): the store file's length and the volume's free space are read at
/// most once per [`POLICY_TICK`] (the policy wakes on every append and
/// apply), and not at all with scaling off. The effective trigger is
/// logged at the first reading (with scaling off, the floor once), and
/// again whenever it moves by an eighth or more since it was last logged
/// or the headroom cap starts applying (not on every flip at its edge).
#[derive(Debug, Clone)]
struct BytesTrigger {
    floor: u64,
    percent: u64,
    /// When the sizes were last read, and the trigger they gave.
    read_at: Option<std::time::Instant>,
    trigger: u64,
    /// The trigger as last logged, and whether the cap applied then.
    logged: Option<(u64, bool)>,
}

impl BytesTrigger {
    fn new(s: &RaftSettings) -> Self {
        Self {
            floor: s.snapshot_log_bytes,
            percent: s.snapshot_log_percent,
            read_at: None,
            trigger: s.snapshot_log_bytes,
            logged: None,
        }
    }

    /// The trigger at `now`. `read` answers the store file's length and the
    /// free headroom ([`DiskGuard::snapshot_headroom`]; `None`: unknown, no
    /// cap); it is called when the last reading is [`POLICY_TICK`] old (or
    /// there is none).
    fn current(
        &mut self,
        now: std::time::Instant,
        read: impl FnOnce() -> (u64, Option<u64>),
    ) -> u64 {
        if self.percent == 0 {
            if self.logged.is_none() {
                tracing::info!(
                    trigger_bytes = self.floor,
                    percent = 0u64,
                    trigger_log_fixed!()
                );
                self.logged = Some((self.floor, false));
            }
            return self.floor;
        }
        if self
            .read_at
            .is_some_and(|t| now.saturating_duration_since(t) < POLICY_TICK)
        {
            return self.trigger;
        }
        let (store, headroom) = read();
        self.read_at = Some(now);
        let (trigger, capped) = trigger_and_capped(self.floor, self.percent, store, headroom);
        self.trigger = trigger;
        // A cap that starts applying is always said; one that stops, or
        // flips back and forth near the boundary, only with a material move
        // (no warn/info pair every tick).
        if self
            .logged
            .is_none_or(|(l, c)| (capped && !c) || moved_materially(l, trigger))
        {
            if capped {
                tracing::warn!(
                    trigger_bytes = self.trigger,
                    floor_bytes = self.floor,
                    percent = self.percent.min(100),
                    store_bytes = store,
                    headroom_bytes = headroom.unwrap_or(0),
                    capped = true,
                    trigger_log_capped!()
                );
            } else {
                tracing::info!(
                    trigger_bytes = self.trigger,
                    floor_bytes = self.floor,
                    percent = self.percent.min(100),
                    store_bytes = store,
                    headroom_bytes = headroom,
                    capped = false,
                    trigger_log!()
                );
            }
            self.logged = Some((self.trigger, capped));
        }
        self.trigger
    }
}

/// Whether the byte trigger moved by an eighth or more of its last logged
/// value `was` (either way).
fn moved_materially(was: u64, now: u64) -> bool {
    was.abs_diff(now) >= (was / 8).max(1)
}

/// A build the policy triggered and waits for.
#[derive(Debug, Clone)]
struct Pending {
    /// The applied index when it was triggered: a snapshot at or above it
    /// ends the wait.
    applied: u64,
    at: std::time::Instant,
    /// The build counters when it was triggered.
    builds: super::snapshot_dir::BuildState,
    /// When the policy first saw the build ended well.
    done: Option<std::time::Instant>,
}

/// What a failed build says (the log, `cluster status`, `snapshot_now`):
/// its error, and the space a build needs (one copy of the store,
/// estimated from the store file's length, an overestimate, plus
/// `--min-free-disk`) on which volume.
fn build_failed_message(
    disk: &DiskGuard,
    mode: SnapshotMode,
    st: &super::snapshot_dir::BuildState,
) -> String {
    if mode == SnapshotMode::Reference {
        return format!(
            "snapshot build failed ({} in a row): {} (a reference snapshot: no copy of the \
             store is written)",
            st.consecutive_failures.max(1),
            st.last_error.as_deref().unwrap_or("unknown error"),
        );
    }
    let (need, dir) = disk.snapshot_need();
    format!(
        "snapshot build failed ({} in a row): {}; a build needs about {need} bytes free \
         (one copy of the store plus --min-free-disk) on the volume of `{}`",
        st.consecutive_failures.max(1),
        st.last_error.as_deref().unwrap_or("unknown error"),
        dir.display()
    )
}

/// [`build_failed_message`] as an error: a full disk is `disk full ...`
/// (`RESOURCE_EXHAUSTED` on the wire).
fn build_failed_error(
    disk: &DiskGuard,
    mode: SnapshotMode,
    st: &super::snapshot_dir::BuildState,
) -> StoreError {
    let msg = build_failed_message(disk, mode, st);
    if graph_proto::error::is_disk_full(st.last_error.as_deref().unwrap_or("")) {
        StoreError::Storage(format!("disk full: {msg}"))
    } else {
        StoreError::Storage(msg)
    }
}

/// The wait after the `failures`th failed build in a row: `first`,
/// doubling per failure, at most [`SNAPSHOT_RETRY_MAX`].
pub fn snapshot_backoff(first: Duration, failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(20);
    first
        .saturating_mul(1u32 << shift)
        .min(SNAPSHOT_RETRY_MAX.max(first))
}

/// The byte trigger's count: the encoded bytes of the applied log entries
/// above the last snapshot (issue #211), kept incrementally as the applied
/// index moves (only the newly applied entries are read) and restarted
/// from the entries still above a new snapshot when one lands. Applied
/// entries count whenever they were appended: before a restart, while a
/// snapshot was being built, or as a backlog a lagging node applies later.
/// Unapplied entries do not count yet: a build covers only the applied
/// index, so on a node whose apply lags, counting them would make every
/// new snapshot due again at once, each covering only what was applied
/// during the last build. A failed read counts those entries as 0 (the
/// next snapshot comes later).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AppliedBytes {
    /// The snapshot index the count is above.
    snap: u64,
    /// The applied index the count reaches.
    upto: u64,
    /// Encoded bytes of the log entries in `(snap, upto]`.
    bytes: u64,
}

impl AppliedBytes {
    fn new(snap: u64) -> Self {
        Self {
            snap,
            upto: snap,
            bytes: 0,
        }
    }

    /// Whether [`update`](Self::update) has anything to read for this
    /// snapshot and applied index.
    fn stale(&self, snap: u64, applied: u64) -> bool {
        snap != self.snap || applied > self.upto
    }

    /// Follow the snapshot to `snap` and the count to `applied`;
    /// `range(a, b)` answers the bytes of the entries in `(a, b]`. Each
    /// applied entry is read once, when it is applied, except those still
    /// above a new snapshot, which are read again to restart the count.
    fn update(&mut self, snap: u64, applied: u64, range: impl Fn(u64, u64) -> u64) {
        if snap != self.snap {
            self.bytes = if snap < self.upto {
                range(snap, self.upto)
            } else {
                0
            };
            self.upto = self.upto.max(snap);
            self.snap = snap;
        }
        if applied > self.upto {
            self.bytes = self.bytes.saturating_add(range(self.upto, applied));
            self.upto = applied;
        }
    }
}

/// The snapshot policy re-evaluates at least this often while a build is
/// refused or pending.
pub const POLICY_TICK: Duration = Duration::from_secs(1);

/// The default first back-off after a failed build
/// ([`RaftSettings::snapshot_retry_ms`]); also how long a trigger openraft
/// never acted on is waited for.
pub const SNAPSHOT_RETRY: Duration = Duration::from_secs(30);

/// The longest back-off between failed builds.
pub const SNAPSHOT_RETRY_MAX: Duration = Duration::from_secs(30 * 60);

/// From this many failed builds in a row, each failure logs at error.
pub const SNAPSHOT_FAILURES_LOUD: u32 = 3;

/// A successful build that took at least this long makes the next one wait
/// as long as it took (the duty floor; issue #331).
pub const DUTY_FLOOR_MIN: Duration = Duration::from_secs(5);

/// Whether an initialized node has a membership to load when it starts. Not
/// a joining node that stopped before its first entries or snapshot landed
/// (issue #480): a leader reached it, so it has a vote, and openraft calls it
/// initialized. `log_last` is of the log as fitted to the store
/// ([`RedbLogStore::fit_to_store`]), so a store that got its entries from a
/// snapshot shows there too.
fn has_membership(initialize: bool, log_last: Option<u64>) -> bool {
    initialize || log_last.is_some()
}

#[cfg(test)]
mod has_membership_tests {
    use super::*;

    #[test]
    fn only_a_joiner_with_nothing_yet_has_no_membership_to_wait_for() {
        assert!(!has_membership(false, None));
        assert!(has_membership(true, None), "--bootstrap");
        assert!(has_membership(false, Some(0)), "one entry, not applied yet");

        // Killed after the first snapshot became the store and before the
        // log's purge: the log is empty until it is fitted to the store.
        let d = tempfile::tempdir().unwrap();
        let log = RedbLogStore::open(&d.path().join("raft.redb")).unwrap();
        assert!(!has_membership(false, log.last_index().unwrap()));
        let marker = graph_store::RaftMarker {
            term: 1,
            node_id: 1,
            index: 5,
        };
        log.fit_to_store(log_id_of(marker)).unwrap();
        assert!(has_membership(false, log.last_index().unwrap()));
    }
}

/// How long `cluster snapshot` gives openraft to publish a build that just
/// ended before it builds again (issue #408).
const EXPLICIT_REBUILD_GRACE: Duration = Duration::from_millis(200);

/// Start-up repair of a crash between a snapshot install's store swap and
/// the promotion of the received file to the current snapshot (ADR 0004
/// D7): the store is then at the installed index N while the current
/// snapshot is an older M, and the log does not hold the entries between
/// (they came in the snapshot, never as entries). openraft would take M as
/// this node's snapshot while its applied state is N; a laggard it later
/// leads would get M and then need entries this node never had, forever.
/// So when the store's marker is above the current snapshot and the log
/// does not reach the marker ([`RedbLogStore::reaches`]: a log can end
/// above it and still hold another entry there, or none), a snapshot of the
/// store is built now, before openraft starts. Returns whether it built one. Without room for that
/// copy the disk guard refuses the build at once (issue #348) and the start
/// fails with its `disk full` error, which tells the operator to free space
/// or lower `--min-free-disk`: serving without the snapshot is not safe.
/// The guard asks for `--min-free-disk` plus the store file's length (an
/// overestimate of the copy), so a start that used to squeeze a copy into
/// less room than that now fails fast instead.
pub fn repair_stale_snapshot(
    slot: &StoreSlot,
    snaps: &SnapshotDir,
    log: &RedbLogStore,
) -> Result<bool, StoreError> {
    let Some(at) = slot.with_store(|s| s.raft_marker())? else {
        return Ok(false);
    };
    let marker = at.index;
    let snap = snaps.current().map_or(0, |(s, _)| s.index);
    if marker == 0 || snap >= marker || log.reaches(&log_id_of(at))? {
        return Ok(false);
    }
    let log_last = log.last_index()?.unwrap_or(0);
    tracing::warn!(
        marker,
        snapshot = snap,
        log_last,
        "the store is ahead of the current snapshot and the log (an interrupted snapshot \
         install); building a snapshot of the store before starting"
    );
    let started = std::time::Instant::now();
    snaps.build(slot).map_err(|e| match e {
        StoreError::Storage(msg) if graph_proto::error::is_disk_full(&msg) => {
            StoreError::Storage(format!(
                "{msg}; the store is ahead of its snapshot and log (an interrupted snapshot \
                 install) and needs a fresh snapshot before it can serve: free space on that \
                 volume or lower --min-free-disk, then start again"
            ))
        }
        e => e,
    })?;
    tracing::info!(
        marker,
        took_ms = started.elapsed().as_millis() as u64,
        "built a snapshot of the store at start-up"
    );
    Ok(true)
}

/// Start-up repair of issue #377: a snapshot whose last log id is below the
/// Raft log's purge point (the snapshots folder restored from an older
/// copy) makes openraft panic in `Raft::new`. Such pairs are renamed to
/// `stale-*` files, which are kept for the operator (see
/// `SnapshotDir::set_aside_below` for a crash between the renames), and the node starts as if it had no snapshot: the
/// #354 gap handling keeps it out of elections and membership changes, and
/// the snapshot is rebuilt once the disk guard allows. A stale reference
/// snapshot (ADR 0014) is handled the same way: the store has already been
/// checked to hold everything up to the purge point, so a new reference is
/// built at once. Returns the paths the files were moved to.
pub fn set_aside_snapshots_below_purge(
    snaps: &SnapshotDir,
    log: &RedbLogStore,
) -> Result<Vec<std::path::PathBuf>, StoreError> {
    let Some(purged) = log.last_purged_index()? else {
        return Ok(Vec::new());
    };
    let moved = snaps.set_aside_below(purged)?;
    for path in &moved {
        tracing::warn!(
            purged,
            moved_to = %path.display(),
            "a snapshot older than the Raft log's purge point (a restored or copied-back \
             snapshots folder) was set aside, not deleted; starting as if there were no \
             snapshot until a new one is built"
        );
    }
    Ok(moved)
}

/// Start-up refusal (ADR 0014): the store is older than its Raft log. The
/// store's marker must be at or above the log's purge point (the entries
/// below it are gone, so a store behind it can never get them) and at or
/// above a current reference snapshot (which says "the store holds
/// everything up to here", and lets openraft purge up to it), and the log
/// must hold what the store lacks of any other current snapshot. An older
/// `graph.redb` copied back over the live one breaks that; refused before
/// openraft starts (which would otherwise fail with an opaque re-apply
/// error, or skip entries), in either mode, with what to do.
///
/// The advice depends on the mode: a `--db` server (`single_node`) may drop
/// its log and snapshots and start a new log from the store; a `--data-dir`
/// member must not (its log holds its vote and membership), so it is told
/// [how to replace it](crate::paths::REPLACE_MEMBER). (A crash inside a
/// snapshot install does not lead here: the log is purged only once the
/// store holds the snapshot, issue #480. It did in versions before that.)
pub fn check_reference_behind_store(
    slot: &StoreSlot,
    snaps: &SnapshotDir,
    log: &RedbLogStore,
    single_node: bool,
) -> Result<(), StoreError> {
    let marker = slot.with_store(|s| s.raft_marker())?.map_or(0, |m| m.index);
    let purged = log.last_purged_index()?.unwrap_or(0);
    let reference = snaps
        .current()
        .filter(|(side, _)| side.is_reference())
        .map(|(side, path)| (side.index, super::snapshot_dir::meta_path_of(&path)));
    let (needed, why) = match &reference {
        Some((index, meta)) if *index >= purged => (
            *index,
            format!(
                "the reference snapshot `{}` says it holds everything up to {index}",
                meta.display()
            ),
        ),
        _ => (
            purged,
            format!("the Raft log was purged up to index {purged}"),
        ),
    };
    // openraft counts a purge as done that the log runs only with its next
    // write (issue #480), so the purge point can still be below a snapshot
    // whose entries never were in this log.
    let missing = match snaps.current() {
        Some((side, _)) if side.index > marker => match &side.last_log_id {
            Some(last) if log.reaches(last)? => None,
            _ => Some(side.index),
        },
        _ => None,
    };
    let why = match missing {
        _ if marker < needed => why,
        Some(index) => format!(
            "the current snapshot is at index {index} and the Raft log does not hold the \
             entries up to it"
        ),
        None => return Ok(()),
    };
    Err(StoreError::Rejected(behind_store_message(
        slot.path(),
        marker,
        &why,
        single_node,
    )))
}

/// The refusal of [`check_reference_behind_store`], with the advice for
/// a `--db` server (`single_node`) or a `--data-dir` member.
pub fn behind_store_message(
    store: &std::path::Path,
    marker: u64,
    why: &str,
    single_node: bool,
) -> String {
    let advice = if single_node {
        "Put back the store file that matches, or, to keep this store as it is, stop and \
         remove the Raft log and the snapshots directory next to it (`<db>.raft.redb` and \
         `<db>.snapshots`); the server then starts a new log from the store"
            .to_string()
    } else {
        format!(
            "Do not delete raft.redb: it holds this member's vote and membership. {}",
            crate::paths::REPLACE_MEMBER
        )
    };
    format!(
        "the store `{}` has applied the Raft log up to index {marker}, but {why}, and the log \
         entries below that may be gone: the store file is older than its Raft log (was it \
         restored or copied back, or did an older version crash in a snapshot install?). \
         {advice}",
        store.display()
    )
}

/// Start-up replacement of a current snapshot made by another build (#151):
/// one in an older store format (taken before this binary's upgrade) or
/// with another extractor version set hash. Its sidecar is what a leader
/// sends in an `InstallSnapshot` header, and a follower refuses another
/// hash (D5), so a lagging follower would wait for the log policy's next
/// build. A snapshot of the store (already upgraded by its open) is built
/// now instead (synchronously, a full export), at the store's applied
/// index, after `disk_check` (the `--min-free-disk` guard). A store behind
/// its snapshot (which the interrupted-install repair above does not
/// produce) keeps the old pair. Returns whether it built one; the caller
/// treats an error as a warning.
pub fn repair_outdated_snapshot(
    slot: &StoreSlot,
    snaps: &SnapshotDir,
    disk_check: impl FnOnce() -> Result<(), StoreError>,
) -> Result<bool, StoreError> {
    let Some((side, _)) = snaps.current() else {
        return Ok(false);
    };
    if !snaps.is_outdated(&side) {
        return Ok(false);
    }
    let marker = slot.with_store(|s| s.raft_marker())?.map_or(0, |m| m.index);
    if marker < side.index {
        tracing::warn!(
            marker,
            snapshot = side.index,
            "the current snapshot was made by another build but the store is behind it; \
             leaving it for the snapshot policy"
        );
        return Ok(false);
    }
    tracing::info!(
        snapshot = side.index,
        kind = %side.kind,
        mode = %snaps.mode(),
        format = side.store_format_version,
        extractors_hash = %side.extractors_hash,
        "the current snapshot was made by another build or is of the other kind; building a \
         fresh one"
    );
    disk_check()?;
    snaps.build(slot)?;
    Ok(true)
}

/// How long a leader's last quorum acknowledgement (or a follower's last
/// `AppendEntries` from its leader) keeps a `LOCAL` read "fresh"
/// (`stale_possible = false`, ADR 0004 D8): `election_timeout_min` minus
/// two heartbeats. openraft measures a leader's quorum ack from the send
/// time of the acknowledged request, and a follower that received it
/// neither campaigns nor grants a vote for at least
/// `election_timeout_min` after (openraft 0.9 is stricter still: a
/// follower of a known leader refuses votes for `election_timeout_max`
/// after its last heartbeat and campaigns only after that plus an election
/// timeout), so within the lease no other leader, and no write committed
/// elsewhere, can exist. The two-heartbeat margin covers the leader's
/// metrics being published once per core tick (every 1.5 heartbeats, so
/// the age read here can be that much low) plus clock drift; the
/// `election_timeout_min` base keeps the hint sound even if openraft's
/// vote lease were shortened. It stays a hint, not a
/// guarantee: only `--read linearizable` guarantees freshness (a follower
/// that still hears from a deposed leader cut off from the majority, for
/// one, stays "fresh" while it does).
pub fn freshness_lease(s: &RaftSettings) -> Duration {
    Duration::from_millis(
        s.election_min_ms
            .saturating_sub(s.heartbeat_ms.saturating_mul(2)),
    )
}

/// Whether a leader's quorum acknowledgement `millis_since_quorum_ack` ago
/// is within `lease` ([`freshness_lease`]); a sole voter always is.
pub fn leader_within_lease(
    voters: usize,
    millis_since_quorum_ack: Option<u64>,
    lease: Duration,
) -> bool {
    voters <= 1 || millis_since_quorum_ack.is_some_and(|ms| u128::from(ms) < lease.as_millis())
}

/// A follower's `stale_possible`: no known leader, no contact within the
/// lease, or the applied index below the leader's commit index as last
/// received.
pub fn follower_stale(known: bool, recent: bool, applied: u64, leader_commit: Option<u64>) -> bool {
    !known || !recent || leader_commit.is_some_and(|c| applied < c)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_commit_timeout_message_reads_as_one_line() {
        let m = super::commit_timeout_message();
        assert!(!m.contains("  ") && !m.contains('\n'), "{m:?}");
    }

    use super::*;

    /// Issue #338: the byte trigger is the larger of the floor and the
    /// percentage of the store; 0 is the floor alone; over 100 is 100; huge
    /// sizes neither overflow nor wrap.
    #[test]
    fn the_byte_trigger_scales_with_the_store_above_its_floor() {
        const GIB: u64 = 1 << 30;
        // Under the floor: the floor.
        assert_eq!(snapshot_bytes_trigger(GIB, 10, 0, None), GIB);
        assert_eq!(snapshot_bytes_trigger(GIB, 10, 5 * GIB, None), GIB);
        assert_eq!(snapshot_bytes_trigger(GIB, 10, 10 * GIB, None), GIB);
        // Above it: the percentage (rounded down).
        assert_eq!(snapshot_bytes_trigger(GIB, 10, 90 * GIB, None), 9 * GIB);
        assert_eq!(
            snapshot_bytes_trigger(GIB, 10, 10 * GIB + 10, None),
            GIB + 1
        );
        assert_eq!(snapshot_bytes_trigger(0, 10, 999, None), 99);
        assert_eq!(
            snapshot_bytes_trigger(16 << 10, 1, 100 << 20, None),
            1 << 20
        );
        // 0 turns scaling off, whatever the store.
        for store in [0, GIB, 140 * GIB, u64::MAX] {
            assert_eq!(snapshot_bytes_trigger(GIB, 0, store, None), GIB);
        }
        // 100 is the whole store; above 100 counts as 100.
        assert_eq!(snapshot_bytes_trigger(GIB, 100, 50 * GIB, None), 50 * GIB);
        assert_eq!(snapshot_bytes_trigger(GIB, 250, 50 * GIB, None), 50 * GIB);
        assert_eq!(
            snapshot_bytes_trigger(GIB, u64::MAX, 50 * GIB, None),
            50 * GIB
        );
        // Huge sizes: no overflow, never above the store, the floor kept.
        assert_eq!(snapshot_bytes_trigger(0, 100, u64::MAX, None), u64::MAX);
        assert_eq!(snapshot_bytes_trigger(0, 50, u64::MAX, None), u64::MAX / 2);
        assert_eq!(snapshot_bytes_trigger(0, 10, u64::MAX, None), u64::MAX / 10);
        assert_eq!(
            snapshot_bytes_trigger(u64::MAX, 10, u64::MAX, None),
            u64::MAX
        );
        assert_eq!(snapshot_bytes_trigger(u64::MAX, 0, 0, None), u64::MAX);
        // Monotonic in the store size and the percentage.
        let mut last = 0;
        for store in (0..200u64).map(|i| i * GIB) {
            let t = snapshot_bytes_trigger(GIB, 10, store, None);
            assert!(t >= last && t >= GIB && t <= store.max(GIB));
            last = t;
        }
        for p in 0..100 {
            assert!(
                snapshot_bytes_trigger(GIB, p, 77 * GIB, None)
                    <= snapshot_bytes_trigger(GIB, p + 1, 77 * GIB, None)
            );
        }
        // The shipped default.
        let s = RaftSettings::cluster();
        assert_eq!(s.snapshot_log_percent, 10);
        assert_eq!(s.snapshot_log_bytes, GIB);
        assert_eq!(RaftSettings::standalone().snapshot_log_percent, 10);
        // ADR 0014: builds are free in reference mode, so no scaling.
        let r = RaftSettings::standalone_reference();
        assert_eq!((r.snapshot_log_percent, r.log_keep_entries), (0, 0));
        assert_eq!(
            RaftSettings {
                snapshot_log_percent: 0,
                log_keep_entries: 0,
                ..RaftSettings::standalone()
            },
            r,
            "nothing else differs from --db's defaults"
        );
    }

    /// Issue #338: the policy reads the store size at most once per
    /// POLICY_TICK however often it wakes, never with scaling off, and
    /// follows the store as it grows.
    #[test]
    fn the_policy_reads_the_store_size_at_most_once_per_tick() {
        let s = RaftSettings {
            snapshot_log_bytes: 1000,
            snapshot_log_percent: 10,
            ..RaftSettings::cluster()
        };
        let mut t = BytesTrigger::new(&s);
        let reads = std::cell::Cell::new(0u32);
        let store = std::cell::Cell::new(50_000u64);
        let read = || {
            reads.set(reads.get() + 1);
            (store.get(), None)
        };
        let t0 = std::time::Instant::now();
        assert_eq!(t.current(t0, read), 5000);
        assert_eq!(reads.get(), 1);
        // Many wakes inside one tick: no new reading, the cached trigger.
        store.set(200_000);
        for ms in [0, 1, 10, 500, 999] {
            assert_eq!(t.current(t0 + Duration::from_millis(ms), read), 5000);
        }
        assert_eq!(reads.get(), 1);
        // A tick later: read again, the store grew.
        assert_eq!(t.current(t0 + POLICY_TICK, read), 20_000);
        assert_eq!(reads.get(), 2);
        // The store shrank under the floor: the floor.
        store.set(10);
        assert_eq!(t.current(t0 + POLICY_TICK * 2, read), 1000);
        assert_eq!(reads.get(), 3);
        // Scaling off: the floor, and the store is never read.
        let mut off = BytesTrigger::new(&RaftSettings {
            snapshot_log_percent: 0,
            ..s
        });
        let never = || -> (u64, Option<u64>) { panic!("read the store size with scaling off") };
        for i in 0..5 {
            assert_eq!(off.current(t0 + POLICY_TICK * i, never), 1000);
        }
    }

    /// Issue #338: the scaled share is capped at half the free headroom, so
    /// a log only a snapshot purges cannot eat the room a build needs; the
    /// cap never takes the trigger below the floor; unknown headroom is no
    /// cap.
    #[test]
    fn the_scaled_trigger_is_capped_at_half_the_headroom_never_below_the_floor() {
        const GIB: u64 = 1 << 30;
        let store = 140 * GIB;
        // Plenty of room: the scaled share (14 GiB).
        assert_eq!(
            snapshot_bytes_trigger(GIB, 10, store, Some(1000 * GIB)),
            14 * GIB
        );
        assert_eq!(
            snapshot_bytes_trigger(GIB, 10, store, Some(28 * GIB)),
            14 * GIB
        );
        assert_eq!(
            trigger_and_capped(GIB, 10, store, Some(28 * GIB)),
            (14 * GIB, false)
        );
        assert_eq!(snapshot_bytes_trigger(GIB, 10, store, None), 14 * GIB);
        // Tight: half the headroom.
        assert_eq!(
            snapshot_bytes_trigger(GIB, 10, store, Some(10 * GIB)),
            5 * GIB
        );
        assert_eq!(
            trigger_and_capped(GIB, 10, store, Some(10 * GIB)),
            (5 * GIB, true)
        );
        // Capped down to the floor is still capped (the scaled share was
        // higher); a floor above both is not capped at all.
        assert_eq!(trigger_and_capped(GIB, 10, store, Some(0)), (GIB, true));
        assert_eq!(
            trigger_and_capped(20 * GIB, 10, store, Some(10 * GIB)),
            (20 * GIB, false)
        );
        assert_eq!(
            trigger_and_capped(20 * GIB, 10, store, Some(0)),
            (20 * GIB, false)
        );
        assert_eq!(trigger_and_capped(GIB, 0, store, Some(0)), (GIB, false));
        assert_eq!(
            snapshot_bytes_trigger(GIB, 10, store, Some(28 * GIB - 2)),
            14 * GIB - 1
        );
        // Tighter still, or none at all: the floor, never below it.
        for h in [GIB, GIB / 2, 1, 0] {
            assert_eq!(snapshot_bytes_trigger(GIB, 10, store, Some(h)), GIB);
        }
        // The cap applies to the scaled share only: off (0) stays the floor.
        assert_eq!(snapshot_bytes_trigger(GIB, 0, store, Some(0)), GIB);
        // Monotonic in the headroom.
        let mut last = 0;
        for h in (0..64u64).map(|i| i * GIB) {
            let t = snapshot_bytes_trigger(GIB, 10, store, Some(h));
            assert!(t >= last && (GIB..=14 * GIB).contains(&t), "{h}: {t}");
            last = t;
        }
        assert_eq!(
            snapshot_bytes_trigger(0, 100, u64::MAX, Some(u64::MAX)),
            u64::MAX / 2
        );
    }

    /// Issue #338: the headroom is the free space above `min_free` plus one
    /// copy of the store, saturating; with the guard off the copy alone;
    /// unknown when the probe cannot say.
    #[test]
    fn the_headroom_is_free_space_above_the_guard_and_one_copy() {
        let d = tempfile::tempdir().unwrap();
        let (s, l) = (d.path().join("g.redb"), d.path().join("r.redb"));
        let g = |min_free: u64, free: Option<u64>| {
            DiskGuard::new(min_free, Arc::new(move |_| free), d.path(), &s, &l)
        };
        assert_eq!(g(100, Some(1000)).snapshot_headroom(300), Some(600));
        assert_eq!(g(100, Some(400)).snapshot_headroom(300), Some(0));
        assert_eq!(g(100, Some(10)).snapshot_headroom(300), Some(0));
        assert_eq!(g(0, Some(1000)).snapshot_headroom(300), Some(700));
        assert_eq!(g(u64::MAX, Some(u64::MAX)).snapshot_headroom(1), Some(0));
        assert_eq!(g(100, None).snapshot_headroom(300), None);
    }

    /// Issue #338: the policy caps through the reading, and logs the cap.
    #[test]
    fn the_policy_follows_the_headroom_at_its_reading_cadence() {
        let s = RaftSettings {
            snapshot_log_bytes: 1000,
            snapshot_log_percent: 10,
            ..RaftSettings::cluster()
        };
        let mut t = BytesTrigger::new(&s);
        let t0 = std::time::Instant::now();
        assert_eq!(t.current(t0, || (100_000, Some(u64::MAX))), 10_000);
        assert_eq!(t.logged, Some((10_000, false)));
        assert_eq!(t.current(t0 + POLICY_TICK, || (100_000, Some(8000))), 4000);
        assert_eq!(t.logged, Some((4000, true)));
        assert_eq!(
            t.current(t0 + POLICY_TICK * 2, || (100_000, Some(10))),
            1000
        );
        assert_eq!(t.current(t0 + POLICY_TICK * 3, || (100_000, None)), 10_000);
        assert_eq!(t.logged, Some((10_000, false)));
    }

    /// Issue #338: near the cap's boundary the trigger flips between capped
    /// and not with almost no change; the start of the cap is logged once,
    /// not a warn/info pair every tick. A material move is still logged.
    #[test]
    fn a_cap_flapping_at_its_boundary_logs_once() {
        let s = RaftSettings {
            snapshot_log_bytes: 1000,
            snapshot_log_percent: 10,
            ..RaftSettings::cluster()
        };
        let mut t = BytesTrigger::new(&s);
        let t0 = std::time::Instant::now();
        let at = |i: u32| t0 + POLICY_TICK * i;
        assert_eq!(t.current(at(0), || (100_000, Some(u64::MAX))), 10_000);
        assert_eq!(t.logged, Some((10_000, false)));
        // The cap starts (9998): logged.
        assert_eq!(t.current(at(1), || (100_000, Some(19_996))), 9998);
        assert_eq!(t.logged, Some((9998, true)));
        // Flapping: uncapped 10 000, capped 9998, ... nothing more.
        for i in 2..12 {
            let headroom = if i % 2 == 0 { 20_000 } else { 19_996 };
            let want = if i % 2 == 0 { 10_000 } else { 9998 };
            assert_eq!(t.current(at(i), || (100_000, Some(headroom))), want);
            assert_eq!(t.logged, Some((9998, true)), "tick {i}");
        }
        // A material move (the store grew) is logged, uncapped.
        assert_eq!(t.current(at(12), || (200_000, None)), 20_000);
        assert_eq!(t.logged, Some((20_000, false)));
    }

    /// Issue #338: the policy's log messages read as one line (no runs of
    /// spaces from a broken string continuation).
    #[test]
    fn the_trigger_log_messages_read_as_one_line() {
        for m in [trigger_log!(), trigger_log_fixed!(), trigger_log_capped!()] {
            assert!(!m.contains("  ") && !m.contains('\n'), "{m:?}");
            assert!(m.starts_with("snapshot policy: "), "{m:?}");
            // Constant: the log_messages gate cannot see macro messages.
            assert!(!m.contains('{') && !m.contains('}'), "{m:?}");
        }
    }

    /// Issue #338: the effective trigger is logged again only when it moved
    /// by an eighth or more (either way) since it was last logged.
    #[test]
    fn a_material_move_of_the_trigger_is_an_eighth() {
        assert!(!moved_materially(800, 800));
        assert!(!moved_materially(800, 899));
        assert!(moved_materially(800, 900));
        assert!(moved_materially(800, 700));
        assert!(!moved_materially(800, 701));
        assert!(moved_materially(0, 1));
        assert!(!moved_materially(0, 0));
        assert!(moved_materially(u64::MAX, 0));
        assert!(moved_materially(0, u64::MAX));
    }

    /// Issues #330/#331: the back-off after failed builds doubles from the
    /// first retry, is capped, and never overflows.
    #[test]
    fn the_snapshot_backoff_doubles_up_to_its_cap() {
        let s = Duration::from_secs;
        assert_eq!(snapshot_backoff(s(30), 0), s(30));
        assert_eq!(snapshot_backoff(s(30), 1), s(30));
        assert_eq!(snapshot_backoff(s(30), 2), s(60));
        assert_eq!(snapshot_backoff(s(30), 3), s(120));
        assert_eq!(snapshot_backoff(s(30), 6), s(960));
        assert_eq!(snapshot_backoff(s(30), 7), SNAPSHOT_RETRY_MAX);
        assert_eq!(snapshot_backoff(s(30), u32::MAX), SNAPSHOT_RETRY_MAX);
        assert_eq!(
            snapshot_backoff(Duration::MAX, u32::MAX),
            Duration::MAX,
            "a first retry above the cap is kept"
        );
        assert_eq!(
            snapshot_backoff(Duration::from_millis(200), 3),
            Duration::from_millis(800)
        );
    }

    /// Issue #211: the byte trigger counts every applied entry above the
    /// snapshot exactly once, whenever it was appended: a backlog applied
    /// after a snapshot landed, and entries applied while it was built.
    #[test]
    fn applied_bytes_count_each_applied_entry_above_the_snapshot() {
        // Entry i is 10 * i bytes; `reads` records every range asked.
        let reads = std::cell::RefCell::new(Vec::new());
        let range = |a: u64, b: u64| {
            reads.borrow_mut().push((a, b));
            (a + 1..=b).map(|i| 10 * i).sum::<u64>()
        };
        let mut c = AppliedBytes::new(0);
        assert!(!c.stale(0, 0));
        assert!(c.stale(0, 1), "a newly applied entry needs a read");
        assert!(c.stale(1, 0), "so does a new snapshot");
        // Start-up: what is applied above the snapshot counts.
        c.update(0, 3, range);
        assert_eq!(c.bytes, 10 + 20 + 30);
        // Only the newly applied entries are read.
        c.update(0, 5, range);
        assert_eq!(c.bytes, 150);
        assert_eq!(*reads.borrow(), [(0, 3), (3, 5)]);
        // A snapshot at 3 lands while 4 and 5 (applied during its build)
        // are above it: they still count.
        assert!(c.stale(3, 5));
        c.update(3, 5, range);
        assert_eq!(c.bytes, 40 + 50);
        assert!(!c.stale(3, 5));
        // A snapshot lands at the applied index with a backlog appended
        // above it, not applied yet: nothing counts until it is applied,
        // then all of it does.
        c.update(5, 5, range);
        assert_eq!(c.bytes, 0);
        c.update(5, 8, range);
        assert_eq!(c.bytes, 60 + 70 + 80);
        // A snapshot installed above the count (from a leader) restarts
        // it there.
        c.update(20, 20, range);
        assert_eq!(
            c,
            AppliedBytes {
                snap: 20,
                upto: 20,
                bytes: 0
            }
        );
        c.update(20, 21, range);
        assert_eq!(c.bytes, 210);
    }

    #[test]
    fn leads_alone_only_as_the_leader_and_only_member() {
        assert!(leads_alone(&leader_metrics(&[1], None), 1));
        // Another voter, or another node's view.
        assert!(!leads_alone(&leader_metrics(&[1, 2], None), 1));
        assert!(!leads_alone(&leader_metrics(&[1], None), 2));
        // A learner needs heartbeats too.
        let mut m = leader_metrics(&[1], None);
        let nodes = BTreeMap::from([(1, BasicNode::new("h:1")), (2, BasicNode::new("h:2"))]);
        m.membership_config = Arc::new(openraft::StoredMembership::new(
            None,
            openraft::Membership::new(vec![BTreeSet::from([1])], nodes),
        ));
        assert!(!leads_alone(&m, 1));
        // Not (yet) leading: a candidate or follower keeps its timers.
        let mut m = leader_metrics(&[1], None);
        m.state = ServerState::Candidate;
        assert!(!leads_alone(&m, 1));
    }

    fn leader_metrics(voters: &[NodeId], ack_ms: Option<u64>) -> RaftMetrics<NodeId, BasicNode> {
        let mut m = RaftMetrics::new_initial(1);
        m.state = ServerState::Leader;
        m.current_leader = Some(1);
        m.millis_since_quorum_ack = ack_ms;
        let nodes: BTreeMap<NodeId, BasicNode> = voters
            .iter()
            .map(|i| (*i, BasicNode::new(format!("h:{i}"))))
            .collect();
        let set: BTreeSet<NodeId> = voters.iter().copied().collect();
        m.membership_config = Arc::new(openraft::StoredMembership::new(
            None,
            openraft::Membership::new(vec![set], nodes),
        ));
        m
    }

    /// Issue #116: only a leader of several voters whose quorum has been
    /// silent for the window counts as having lost it.
    #[test]
    fn quorum_loss_needs_a_silent_quorum_for_the_window() {
        let w = Duration::from_millis(2000);
        let short = Duration::from_millis(10);
        let long = Duration::from_millis(5000);
        let none = |_| false;
        let all = |_| true;
        let only2 = |id| id == 2;
        let q = |ack, waited, answered: &dyn Fn(NodeId) -> bool| {
            quorum_lost(&leader_metrics(&[1, 2, 3], ack), 1, waited, w, answered)
        };
        // Acked recently: healthy, however long the write has waited.
        assert!(!q(Some(250), long, &none));
        // openraft's ack is stale but the peers answer heartbeats (a slow
        // transfer to live followers): healthy.
        assert!(!q(Some(5000), long, &all));
        // One peer of two answering is a majority with this node.
        assert!(!q(Some(5000), long, &only2));
        // Silent for the window, nobody answering: lost.
        assert!(q(Some(2000), short, &none));
        // Never acked: counted from the write's start.
        assert!(!q(None, short, &none));
        assert!(q(None, long, &none));
        // A sole voter is its own quorum.
        assert!(!quorum_lost(&leader_metrics(&[1], None), 1, long, w, none));
        // A follower: openraft answers the write itself.
        let mut f = leader_metrics(&[1, 2, 3], None);
        f.state = ServerState::Follower;
        f.current_leader = Some(2);
        assert!(!quorum_lost(&f, 1, long, w, none));
    }

    fn metrics_with(
        configs: Vec<BTreeSet<NodeId>>,
        nodes: &[NodeId],
    ) -> RaftMetrics<NodeId, BasicNode> {
        let mut m = leader_metrics(&[1, 2, 3], Some(5000));
        let nodes: BTreeMap<NodeId, BasicNode> = nodes
            .iter()
            .map(|i| (*i, BasicNode::new(format!("h:{i}"))))
            .collect();
        m.membership_config = Arc::new(openraft::StoredMembership::new(
            None,
            openraft::Membership::new(configs, nodes),
        ));
        m
    }

    /// A joint change needs a majority of both configurations: from
    /// {1,2,3} to {1,4,5} with only 2 and 3 answering, the new one has only
    /// the leader.
    #[test]
    fn quorum_loss_counts_every_joint_configuration() {
        let w = Duration::from_millis(2000);
        let long = Duration::from_millis(5000);
        let m = metrics_with(
            vec![BTreeSet::from([1, 2, 3]), BTreeSet::from([1, 4, 5])],
            &[1, 2, 3, 4, 5],
        );
        assert!(quorum_lost(&m, 1, long, w, |id| id == 2 || id == 3));
        assert!(!quorum_lost(&m, 1, long, w, |id| id == 2 || id == 4));
    }

    /// Learners are not voters: their answers never make a quorum, and a
    /// leader with learners but no other voter is a sole voter.
    #[test]
    fn quorum_loss_ignores_learners() {
        let w = Duration::from_millis(2000);
        let long = Duration::from_millis(5000);
        let m = metrics_with(vec![BTreeSet::from([1, 2, 3])], &[1, 2, 3, 4, 5]);
        assert!(quorum_lost(&m, 1, long, w, |id| id == 4 || id == 5));
        let sole = metrics_with(vec![BTreeSet::from([1])], &[1, 4, 5]);
        assert!(!quorum_lost(&sole, 1, long, w, |_| false));
    }

    #[test]
    fn quorum_loss_window_defaults_to_election_max_and_is_validated() {
        // A `--db` tuning with a heartbeat above half the election max
        // still validates: the default window is at least two heartbeats.
        let db = RaftSettings {
            heartbeat_ms: 150,
            election_min_ms: 200,
            election_max_ms: 250,
            ..RaftSettings::standalone()
        };
        db.validate(false).unwrap();
        assert_eq!(db.quorum_loss_window(), Duration::from_millis(300));
        let s = RaftSettings::cluster();
        assert_eq!(
            s.quorum_loss_window(),
            Duration::from_millis(s.election_max_ms)
        );
        let tight = RaftSettings {
            quorum_loss_ms: Some(s.heartbeat_ms),
            ..s
        };
        assert!(tight.validate(true).unwrap_err().contains("quorum-loss"));
        let ok = RaftSettings {
            quorum_loss_ms: Some(s.heartbeat_ms * 2),
            ..s
        };
        ok.validate(true).unwrap();
    }

    /// The lease ends before any other node can have been elected: below
    /// `election_timeout_min` by two heartbeats, for every shipped timing.
    #[test]
    fn freshness_lease_ends_before_an_election_can() {
        // `standalone` (`--db`) is a one-member cluster: its sole voter is
        // always fresh, whatever the lease.
        for s in [RaftSettings::cluster(), crate::testing::TEST_RAFT] {
            let lease = freshness_lease(&s);
            assert_eq!(
                lease,
                Duration::from_millis(s.election_min_ms - 2 * s.heartbeat_ms),
                "{s:?}"
            );
            assert!(lease.as_millis() < u128::from(s.election_min_ms), "{s:?}");
            // A healthy leader (acked by the last heartbeat) is inside it.
            assert!(lease > Duration::from_millis(s.heartbeat_ms), "{s:?}");
        }
        // Misconfigured timings: no lease, never "fresh" (the hint errs safe).
        let s = RaftSettings {
            heartbeat_ms: 600,
            election_min_ms: 1000,
            ..RaftSettings::cluster()
        };
        assert_eq!(freshness_lease(&s), Duration::ZERO);
    }

    /// Every timing `validate` accepts for a cluster has a lease longer
    /// than one heartbeat (exhaustive over a small grid); the shipped
    /// presets pass in their own modes.
    #[test]
    fn validated_cluster_settings_have_a_lease_above_one_heartbeat() {
        let mut accepted = 0;
        for heartbeat_ms in 0..=120u64 {
            for election_min_ms in 0..=300u64 {
                for election_max_ms in [election_min_ms, election_min_ms + 1, 1000] {
                    let s = RaftSettings {
                        heartbeat_ms,
                        election_min_ms,
                        election_max_ms,
                        ..RaftSettings::cluster()
                    };
                    if s.validate(true).is_ok() {
                        accepted += 1;
                        assert!(
                            freshness_lease(&s) > Duration::from_millis(heartbeat_ms),
                            "{s:?}"
                        );
                    }
                }
            }
        }
        assert!(accepted > 0);
        assert!(RaftSettings::cluster().validate(true).is_ok());
        assert!(crate::testing::TEST_RAFT.validate(true).is_ok());
        assert!(RaftSettings::standalone().validate(false).is_ok());
        // The boundary: 3 * heartbeat == election_min is refused.
        let edge = RaftSettings {
            heartbeat_ms: 200,
            election_min_ms: 600,
            election_max_ms: 1200,
            ..RaftSettings::cluster()
        };
        assert!(edge.validate(true).unwrap_err().contains("lease"));
        assert!(edge.validate(false).is_ok());
    }

    /// The window the review found: an ack older than the lease but younger
    /// than `election_timeout_max` (the old window) is stale now, including
    /// between `election_timeout_min` and the max, when another node may
    /// already lead.
    #[test]
    fn leader_is_stale_past_the_lease() {
        let s = crate::testing::TEST_RAFT;
        let lease = freshness_lease(&s);
        let ms = lease.as_millis() as u64;
        assert!(leader_within_lease(3, Some(0), lease));
        assert!(leader_within_lease(3, Some(ms - 1), lease));
        assert!(!leader_within_lease(3, Some(ms), lease));
        assert!(!leader_within_lease(3, Some(s.election_min_ms), lease));
        assert!(!leader_within_lease(3, Some(s.election_max_ms - 1), lease));
        assert!(!leader_within_lease(3, None, lease));
        // A sole voter cannot be deposed: always fresh.
        assert!(leader_within_lease(1, None, lease));
        assert!(leader_within_lease(1, Some(u64::MAX), lease));
    }

    #[test]
    fn follower_staleness_rules() {
        assert!(!follower_stale(true, true, 5, Some(5)));
        assert!(!follower_stale(true, true, 6, Some(5)));
        assert!(!follower_stale(true, true, 5, None));
        assert!(
            follower_stale(true, true, 4, Some(5)),
            "applied < leader_commit"
        );
        assert!(follower_stale(true, false, 5, Some(5)), "no recent contact");
        assert!(follower_stale(false, true, 5, Some(5)), "no known leader");
    }

    /// Issue #260: the transfer drain's bound is a fixed multiple of
    /// `election_max_ms`, so it moves with the election config.
    #[test]
    fn transfer_drain_bound_tracks_the_election_config() {
        let c = RaftSettings::cluster();
        assert_eq!(c.transfer_drain_bound(), Duration::from_secs(30));
        assert_eq!(
            c.transfer_drain_bound(),
            Duration::from_millis(c.election_max_ms * TRANSFER_DRAIN_ELECTIONS)
        );
        let slow = RaftSettings {
            election_min_ms: 3000,
            election_max_ms: 6000,
            ..c
        };
        assert_eq!(slow.transfer_drain_bound(), 3 * c.transfer_drain_bound());
        assert_ne!(
            RaftSettings::standalone().transfer_drain_bound(),
            c.transfer_drain_bound()
        );
        let huge = RaftSettings {
            election_max_ms: u64::MAX,
            ..c
        };
        assert_eq!(huge.transfer_drain_bound(), Duration::from_millis(u64::MAX));
    }
}
