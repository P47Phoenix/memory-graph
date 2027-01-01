//! `memory_graph.v1.Admin` (ADR 0004 D9/D10): `Status`, `SysInfo`,
//! `Compact` and `Shutdown` (stage A); `Members`, `Leader`,
//! `TriggerSnapshot` (stage B); membership administration with its guards
//! (stage C): `AddLearner`, `Promote`, `Remove`, `TransferLeader`, `Join`,
//! plus `TriggerElect` (the transfer's second half) and `ReadIndex` (a
//! follower's linearizable read barrier).
//!
//! Membership changes may be sent to any node: a follower forwards them to
//! the leader ([`crate::forward`]), which enforces the guards:
//!
//! * `AddLearner` / `Join`: the new node is asked who it is (`Status`) and
//!   refused when it is another node, belongs to another cluster
//!   (`WrongCluster`) or runs other extractors; `Join` also checks the
//!   store format and protocol versions, and refuses a node id that is a
//!   member at another address or already a voter.
//! * `Promote`: an unknown id, or a node whose extractor version set hash
//!   differs (asked again at promotion time) is refused.
//! * Idempotence (a client retry after a lost answer, or two concurrent
//!   requests): `Promote` of a voter, `AddLearner` of a member at the same
//!   address, and `Remove` of a non-member succeed without a change,
//!   answering the log index of the membership in effect (`Remove` also sets
//!   `not_a_member`, so an operator sees a mistyped id).
//! * `Remove`: the leader itself ("transfer leadership first"), 3 voters
//!   down to 2 without `force`, and any removal for which the voters that
//!   are reachable now are fewer than a quorum of the new voter set or of
//!   the old one (joint consensus needs both), or no voter would be left,
//!   are refused. The quorum refusal is a transient one (see
//!   [`QUORUM_REFUSAL`]): clients retry it until their write deadline.
//!
//! `TransferLeader` (openraft 0.9 has no transfer of its own): the leader
//! checks the target is a voter with a replication lag of zero, takes the
//! one transfer slot (a concurrent second transfer is refused), refuses new
//! writes and membership changes (`NoLeader`, the client retries), waits
//! until no proposal that passed its check earlier is still in flight, and
//! checks the target's lag again (an entry appended behind the transfer's
//! back leaves the target a shorter log, and nobody votes for it). It then
//! waits, best effort, for every reachable voter's appends to settle, stops
//! its heartbeats and its own elections, and asks the target to campaign
//! every [`TRANSFER_POLL`] (`Admin.TriggerElect` -> `Raft::trigger().elect()`)
//! until it leads or [`TRANSFER_WAIT`] passes. Voters grant the vote once
//! their leader lease (`election_timeout_max` since the last heartbeat or
//! acknowledged append) runs out, before any of them campaigns on its own
//! (the lease plus at least `election_timeout_min`), so the target, asking
//! every poll, wins. A campaigning target ignores requests for
//! [`ELECT_SETTLE`] after its own election starts, so the votes of a
//! campaign (each persisted with an fsync) can come back before the next.
//! A `TriggerElect` that fails or takes over [`TRIGGER_TIMEOUT`] ends the
//! transfer at once, well within a lease: heartbeats resume before any
//! follower's lease runs out, so a transfer to a dead target disturbs
//! nobody. Heartbeats, elections and writes are switched back on whatever
//! the outcome (a guard).
use super::{status, Ctx};
use crate::forward::{forward_error, Route};
use crate::raft::node::{gap_in, installing_in, JoinerReady};
use crate::raft::{NodeId, RaftSettings};
use crate::SERVER_VERSION;
use graph_proto::{pb, PROTOCOL_VERSION};
use graph_store::StoreError;
use openraft::ServerState;
use std::collections::BTreeSet;
use std::io::Read;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tonic::{Request, Response, Status};

pub struct AdminService {
    pub ctx: Arc<Ctx>,
}

impl AdminService {
    /// A running copy's progress (a snapshot build, issue #337, or a
    /// compact, issue #366) as `cluster status` shows it, with the stall
    /// check of issue #339.
    fn progress_message(
        &self,
        p: crate::raft::snapshot_dir::BuildProgress,
    ) -> pb::SnapshotBuildProgress {
        let stalled_for = p.stalled_for(self.ctx.raft.snapshots.stall_warn());
        pb::SnapshotBuildProgress {
            stalled: stalled_for.is_some(),
            stalled_for_secs: stalled_for.map_or(0, |d| d.as_secs()),
            written_bytes: p.export.bytes_written,
            store_bytes: p.store_bytes,
            approx_percent: p.approx_percent() as u32,
            elapsed_secs: p.started.elapsed().as_secs(),
            tables_done: p.export.tables_done,
            tables_total: p.export.tables_total,
            rows_written: p.export.rows_written,
            rows_total: p.export.rows_total,
            table: p.export.table,
            phase: p.phase.to_string(),
        }
    }
}

/// How long `TriggerSnapshot` waits for the build.
const SNAPSHOT_WAIT: Duration = Duration::from_secs(600);

/// How long a membership change waits for the node it names to answer
/// `Status`.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// `TransferLeader`'s target catch-up wait is this many
/// `election_timeout_max` ([`transfer_catch_up`]; issue #260)...
pub const TRANSFER_CATCH_UP_ELECTIONS: u64 = 5;

/// ... but never under this floor (the former fixed bound), so a test
/// cluster with short elections keeps its slack on a starved host.
pub const TRANSFER_CATCH_UP_FLOOR: Duration = Duration::from_secs(10);

/// How long `TransferLeader` waits for the target to catch up before it
/// refuses: [`TRANSFER_CATCH_UP_ELECTIONS`] times `election_max_ms`, at
/// least [`TRANSFER_CATCH_UP_FLOOR`] (10 s with the cluster defaults).
pub fn transfer_catch_up(s: &RaftSettings) -> Duration {
    Duration::from_millis(
        s.election_max_ms
            .saturating_mul(TRANSFER_CATCH_UP_ELECTIONS),
    )
    .max(TRANSFER_CATCH_UP_FLOOR)
}

/// The longest a `TransferLeader` can take on the leader before it
/// answers: two catch-up waits, the in-flight drain, the settle wait and
/// the campaign wait (75 s with the cluster defaults). A client's admin
/// deadline (`graph_client::ClientConfig::admin_deadline`, default 180 s)
/// must exceed it, or the client gives up on a transfer still in progress;
/// `membership.rs` pins that.
pub fn transfer_worst_case(s: &RaftSettings) -> Duration {
    2 * transfer_catch_up(s) + s.transfer_drain_bound() + TRANSFER_SETTLE + TRANSFER_WAIT
}

/// How long `TransferLeader` keeps asking the target to campaign.
pub const TRANSFER_WAIT: Duration = Duration::from_secs(20);

/// How long the leader keeps trying to promote an `--auto-promote` joiner
/// (it waits for the joiner's lag to reach zero). The joiner asks again
/// while it is a learner, so a leader change does not lose the intent.
pub const AUTO_PROMOTE_WAIT: Duration = Duration::from_secs(3600);

pub(crate) fn role(s: ServerState) -> &'static str {
    match s {
        ServerState::Leader => "leader",
        ServerState::Follower => "follower",
        ServerState::Candidate => "candidate",
        ServerState::Learner => "learner",
        ServerState::Shutdown => "shutdown",
    }
}

fn rejected(msg: String) -> Status {
    status(StoreError::Rejected(msg))
}

/// Refuse a leader-only operation on another node (the forwarded case:
/// the client goes to the leader itself).
fn ensure_leader(ctx: &Ctx) -> Result<(), Status> {
    if ctx.raft.is_leader() {
        Ok(())
    } else {
        Err(status(ctx.raft.not_leader()))
    }
}

/// Refuse a membership change on a `--db` server (ADR 0014): it is a
/// cluster of one by construction, and its reference snapshots could never
/// be sent to a second member. `FAILED_PRECONDITION`, in either snapshot
/// mode (`RaftNode` refuses them too, as a backstop).
fn ensure_multi_node(ctx: &Ctx) -> Result<(), Status> {
    if ctx.raft.single_node {
        return Err(Status::failed_precondition(
            crate::raft::node::SINGLE_NODE_REFUSAL,
        ));
    }
    Ok(())
}

/// [`ensure_leader`] for a membership change: also `NoLeader` while a
/// leadership transfer runs here (the client retries, and reaches the new
/// leader).
fn ensure_leader_idle(ctx: &Ctx) -> Result<(), Status> {
    ensure_leader(ctx)?;
    ctx.raft.no_leader_while_transferring().map_err(status)
}

/// Ask the server at `addr` who it is (`Admin.Status`) and refuse
/// (`FAILED_PRECONDITION`) a server that is another node, belongs to
/// another cluster (`WrongCluster`), or runs other extractors;
/// `UNAVAILABLE` when it cannot be asked. Otherwise a foreign or dead
/// member would sit in the membership, and a leader would replicate to it
/// forever.
async fn probe_node(ctx: &Ctx, id: NodeId, addr: &str) -> Result<pb::StatusResponse, Status> {
    let st = async {
        let tls = ctx.auth.peer_tls();
        let ch = graph_client::tls::connect(addr, tls.as_ref(), PROBE_TIMEOUT)
            .await
            .map_err(|e| match e {
                graph_client::tls::ConnectError::BadAddress(m) => Status::invalid_argument(m),
                e => Status::unavailable(format!("cannot reach node {id} at {addr}: {e}")),
            })?;
        pb::admin_client::AdminClient::with_interceptor(
            ch,
            crate::auth::NodeHeaders::new(&ctx.auth),
        )
        .status(pb::StatusRequest {})
        .await
        .map(tonic::Response::into_inner)
        .map_err(|e| {
            Status::unavailable(format!(
                "node {id} at {addr} did not answer Status: {}",
                e.message()
            ))
        })
    };
    let st = tokio::time::timeout(PROBE_TIMEOUT, st)
        .await
        .map_err(|_| {
            Status::unavailable(format!(
                "node {id} at {addr} did not answer within {PROBE_TIMEOUT:?}"
            ))
        })??;
    if st.node_id != id {
        return Err(Status::failed_precondition(format!(
            "the server at {addr} is node {}, not node {id}",
            st.node_id
        )));
    }
    let ours = ctx.info.cluster_id();
    if !st.cluster_id.is_empty() && st.cluster_id != ours {
        return Err(status(StoreError::WrongCluster {
            expected: ours,
            found: st.cluster_id,
        }));
    }
    check_extractors(ctx, id, addr, &st.extractors_hash)?;
    Ok(st)
}

/// `UpdateAdvertise`: the server at the new address must already be a
/// member of this cluster, so it reports this cluster's id. [`probe_node`]
/// lets an empty id through (a node that is still joining); a member being
/// moved has one, so an empty id here is a server that is not it: an empty
/// `theirs` is refused, like a different one.
fn check_moved_member_cluster(
    ours: &str,
    id: NodeId,
    addr: &str,
    theirs: &str,
) -> Result<(), Status> {
    if theirs.is_empty() || theirs != ours {
        return Err(Status::failed_precondition(format!(
            "the server at {addr} reports cluster id `{theirs}`, not this cluster's `{ours}`: \
             it is not member {id} of this cluster"
        )));
    }
    Ok(())
}

/// In the refusal while a member cannot be added yet because of it; with the
/// transient flag, a joiner asks again (`join::classify`).
pub const NEW_MEMBER_SNAPSHOT: &str = "the snapshot that a new member needs";

/// Before `id` is added: refuse for now while the snapshot it needs is not
/// there ([`RaftNode::ready_for_joiner`]). Joiners and the CLI ask again by
/// themselves; the refusal is typed, so a forward passes it on as it is.
///
/// [`RaftNode::ready_for_joiner`]: crate::raft::RaftNode::ready_for_joiner
async fn ready_for_joiner(ctx: &Ctx, id: NodeId) -> Result<(), Status> {
    let why = match ctx.raft.ready_for_joiner(id).await.map_err(status)? {
        JoinerReady::Yes => return Ok(()),
        JoinerReady::Building => format!("is still building {NEW_MEMBER_SNAPSHOT}"),
        JoinerReady::Purging => format!(
            "has {NEW_MEMBER_SNAPSHOT}, but cannot purge the start of its Raft log while another \
             member is being sent it"
        ),
    };
    Err(graph_proto::error::transient_rejection(format!(
        "node {} {why} (see `cluster status`); try again",
        ctx.info.node_id
    )))
}

fn check_extractors(ctx: &Ctx, id: NodeId, addr: &str, theirs: &str) -> Result<(), Status> {
    if theirs != ctx.info.extractors_hash {
        return Err(Status::failed_precondition(format!(
            "node {id} at {addr} runs extractor version set `{theirs}`, this cluster `{}`: a \
             replica must extract identically (ADR 0004 D5)",
            ctx.info.extractors_hash
        )));
    }
    Ok(())
}

fn members_of(ctx: &Ctx) -> Vec<pb::Member> {
    let m = ctx.raft.metrics();
    let mem = m.membership_config.membership();
    let voters: BTreeSet<NodeId> = mem.voter_ids().collect();
    mem.nodes()
        .map(|(id, n)| pb::Member {
            node_id: *id,
            addr: n.addr.clone(),
            role: if voters.contains(id) {
                "voter".into()
            } else {
                "learner".into()
            },
            // Only this node's own hash is known here; the others are
            // checked (asked) at add, join and promotion time.
            extractors_hash: if *id == ctx.info.node_id {
                ctx.info.extractors_hash.clone()
            } else {
                String::new()
            },
        })
        .collect()
}

/// The log index of the membership in effect (what an idempotent
/// membership change that had nothing to do answers).
fn membership_index(m: &openraft::RaftMetrics<NodeId, openraft::BasicNode>) -> u64 {
    m.membership_config.log_id().map_or(0, |l| l.index)
}

/// `Promote` on the leader, with its guards.
async fn promote_guarded(ctx: &Ctx, id: NodeId) -> Result<u64, Status> {
    ensure_multi_node(ctx)?;
    ensure_leader_idle(ctx)?;
    let m = ctx.raft.metrics();
    let mem = m.membership_config.membership();
    let Some(node) = mem.get_node(&id) else {
        return Err(rejected(format!(
            "node {id} is not a member; add it as a learner first (`serve --join`, or \
             `cluster add-learner`)"
        )));
    };
    if mem.voter_ids().any(|v| v == id) {
        // Idempotent: a retried promote whose first attempt committed, or
        // two concurrent promotes of one node, both succeed.
        tracing::info!(node = id, "promote: the node is already a voter");
        return Ok(membership_index(&m));
    }
    let addr = node.addr.clone();
    // The promotion gate (ADR 0004 D9): asked now, not remembered from the
    // join, so a learner restarted with other extractors is caught.
    let st = probe_node(ctx, id, &addr).await?;
    // From the promotion on, its acknowledgement may be needed for every
    // commit, also the promotion's own. So not before it can give one.
    if st.cluster_id.is_empty() {
        return Err(graph_proto::error::transient_rejection(format!(
            "node {id} at {addr} is still joining: it does not know yet that it was accepted, and \
             takes no entries until then. Promote it once it runs"
        )));
    }
    // Its server still answers for a moment after its Raft node stopped. The
    // log index it reports then may be that of entries it failed to write.
    if st.role == role(ServerState::Shutdown) {
        return Err(graph_proto::error::transient_rejection(format!(
            "the Raft node of node {id} at {addr} has stopped, so it takes no entries. Its log \
             says why: start it again, or remove it (`cluster remove {id}`), clear its data \
             directory and join it again"
        )));
    }
    // Emptied since it acknowledged entries: it has to get them again first
    // (if the log no longer holds them, it stops, and must be replaced).
    let acked = m.replication.as_ref().and_then(|r| r.get(&id)?.as_ref());
    if let Some(acked) = acked.filter(|a| a.index > st.last_log_index) {
        return Err(graph_proto::error::transient_rejection(format!(
            "node {id} at {addr} has acknowledged the Raft log up to index {} but holds it only \
             up to {}: its data directory was cleared or replaced. Promote it once it has caught \
             up; if it does not, remove it (`cluster remove {id}`), clear its data directory and \
             join it again",
            acked.index, st.last_log_index
        )));
    }
    // An add of one voter (not "these are the voters"), so concurrent
    // promotes do not undo each other.
    ctx.raft.promote(id).await.map_err(status)
}

/// The voters (other than this leader) that are reachable right now: RPCs
/// to them succeed (no `last_error`) and something was matched.
fn reachable_voters(ctx: &Ctx, voters: &BTreeSet<NodeId>) -> BTreeSet<NodeId> {
    let m = ctx.raft.metrics();
    let last = m.last_log_index.unwrap_or(0);
    let repl = m.replication.clone().unwrap_or_default();
    voters
        .iter()
        .copied()
        .filter(|id| {
            if *id == ctx.info.node_id {
                return true;
            }
            let Some(Some(matched)) = repl.get(id) else {
                return false;
            };
            let lag = last.saturating_sub(matched.index);
            ctx.raft.net_stats.last_error(*id, lag).is_none()
        })
        .collect()
}

/// The words of `Remove`'s quorum refusal (tests match on this constant,
/// not a copy of it). The refusal is often transient: a leader elected a
/// moment ago (`cluster transfer-leader`, say) counts a peer as unreachable
/// until its first append to it is matched, and a voter that has just come
/// back may still show its last error. So it travels as a *transient*
/// refusal ([`graph_proto::error::transient_rejection`], issue #225), which
/// `RemoteStore` (the CLI) and the lost-self remove of `join.rs` retry until
/// their deadline; a voter that stays down is still refused, with this
/// message, once the deadline passes. The guard itself must stay strict:
/// proposing a joint-consensus change that cannot commit would block every
/// later membership change.
pub const QUORUM_REFUSAL: &str = "would drop below quorum";

/// `Remove` on the leader, with its guards. Returns the log index and
/// whether `id` was not a member (nothing changed; see issue #122).
async fn remove_guarded(ctx: &Ctx, id: NodeId, force: bool) -> Result<(u64, bool), Status> {
    ensure_multi_node(ctx)?;
    ensure_leader_idle(ctx)?;
    if id == ctx.info.node_id {
        return Err(rejected(format!(
            "node {id} is the leader; transfer leadership first (`cluster transfer-leader \
             <other voter>`), then remove it"
        )));
    }
    let m = ctx.raft.metrics();
    let mem = m.membership_config.membership();
    if mem.get_node(&id).is_none() {
        // Idempotent: a retried remove whose first attempt committed.
        tracing::info!(
            node = id,
            "remove: the node is not a member; nothing to remove"
        );
        return Ok((membership_index(&m), true));
    }
    let voters: BTreeSet<NodeId> = mem.voter_ids().collect();
    if !voters.contains(&id) {
        // A learner: no quorum is affected.
        return Ok((ctx.raft.remove(id, false).await.map_err(status)?, false));
    }
    let after: BTreeSet<NodeId> = voters.iter().copied().filter(|v| *v != id).collect();
    if after.is_empty() {
        return Err(rejected(format!("removing node {id} would leave no voter")));
    }
    // Joint consensus: the change commits only with a quorum of the old
    // voter set AND one of the new set, so both are checked (the removed
    // node counts toward the old set when it answers).
    for (set, which) in [(&after, "remain"), (&voters, "vote on the change")] {
        let quorum = set.len() / 2 + 1;
        let up = reachable_voters(ctx, set);
        if up.len() < quorum {
            let down: Vec<NodeId> = set.difference(&up).copied().collect();
            return Err(graph_proto::error::transient_rejection(format!(
                "removing node {id} {QUORUM_REFUSAL}: {} voters would {which} \
                 ({set:?}), a quorum is {quorum}, and only {} of them are reachable now \
                 ({down:?} are not); bring them back first. --force does not override this. \
                 (A node that just came back, or a leader elected a moment ago, can make this \
                 refusal momentary, so clients retry it until their write deadline; refused \
                 after that, check those nodes, then retry.)",
                set.len(),
                up.len()
            )));
        }
    }
    if voters.len() == 3 && after.len() == 2 && !force {
        return Err(rejected(format!(
            "removing node {id} takes the cluster from 3 voters to 2, which tolerates no \
             failure (a quorum of 2 is 2); pass --force to do it anyway, or add a voter first"
        )));
    }
    Ok((ctx.raft.remove(id, true).await.map_err(status)?, false))
}

/// Holds the transfer slot (new writes and membership changes answer
/// `NoLeader`) and switches this node's own elections off (the transfer
/// switches its heartbeats off later); all undone when dropped, whatever
/// the outcome.
struct TransferGuard<'a> {
    ctx: &'a Ctx,
}

impl<'a> TransferGuard<'a> {
    /// Take the transfer; a second concurrent `TransferLeader` is refused.
    fn new(ctx: &'a Ctx) -> Result<Self, Status> {
        if ctx
            .raft
            .transferring
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(rejected(
                "a leadership transfer is already in progress; wait for it to end".into(),
            ));
        }
        // Off for the transfer (`sync_elect` reads the flag under its lock,
        // so a concurrent call cannot turn them back on).
        ctx.raft.sync_elect();
        Ok(Self { ctx })
    }
}

impl Drop for TransferGuard<'_> {
    fn drop(&mut self) {
        let rc = self.ctx.raft.raft.runtime_config();
        rc.heartbeat(true);
        self.ctx.raft.transferring.store(false, Ordering::SeqCst);
        // Back on, unless no snapshot covers the purged log (issue #354).
        self.ctx.raft.sync_elect();
    }
}

/// How long `TransferLeader` waits for the other voters' in-flight appends
/// to settle before it asks the target to campaign.
pub const TRANSFER_SETTLE: Duration = Duration::from_secs(5);

/// A transfer target that is campaigning ignores a new `TriggerElect` for
/// this long after the election it started (see `trigger_elect`): well
/// under `election_timeout_min`, so the target still campaigns before any
/// other follower's own timer fires.
pub const ELECT_SETTLE: Duration = Duration::from_millis(300);

/// How long one `TriggerElect` to the transfer target may take: well under
/// a leader lease (heartbeats are off meanwhile).
pub const TRIGGER_TIMEOUT: Duration = Duration::from_millis(500);

/// In the refusal of a transfer whose target did not answer `TriggerElect`
/// (failed, or over [`TRIGGER_TIMEOUT`]): leadership stays here.
pub const TRIGGER_UNANSWERED: &str = "did not answer TriggerElect";

/// How often `TransferLeader` asks the target to campaign, and checks
/// whether it won.
pub const TRANSFER_POLL: Duration = Duration::from_millis(50);

/// Wait until `to` matched this leader's last log index (lag zero), or
/// refuse after [`transfer_catch_up`].
async fn wait_caught_up(ctx: &Ctx, to: NodeId) -> Result<(), Status> {
    let bound = transfer_catch_up(&ctx.raft.settings);
    ctx.raft
        .raft
        .wait(Some(bound))
        .metrics(
            |m| {
                let last = m.last_log_index;
                m.replication
                    .as_ref()
                    .and_then(|r| r.get(&to))
                    .is_some_and(|l| l.map(|l| l.index) == last)
            },
            "the transfer target caught up",
        )
        .await
        .map(|_| ())
        .map_err(|_| {
            rejected(format!(
                "node {to} did not catch up with the leader within {bound:?}; \
                 leadership stays here"
            ))
        })
}

/// `TransferLeader` on the leader (see the module doc).
async fn transfer_guarded(ctx: &Ctx, to: NodeId) -> Result<u64, Status> {
    ensure_multi_node(ctx)?;
    ensure_leader(ctx)?;
    let me = ctx.info.node_id;
    if to == me {
        return Ok(me);
    }
    let m = ctx.raft.metrics();
    let mem = m.membership_config.membership();
    let Some(node) = mem.get_node(&to) else {
        return Err(rejected(format!("node {to} is not a member")));
    };
    if !mem.voter_ids().any(|v| v == to) {
        return Err(rejected(format!(
            "node {to} is a learner; promote it before transferring leadership to it"
        )));
    }
    let addr = node.addr.clone();
    wait_caught_up(ctx, to).await?;
    let _guard = TransferGuard::new(ctx)?;
    // A proposal that passed its check before the flag went up may still
    // append: wait until none is in flight (each ends once applied), so
    // the lag check below sees every entry this leader will append.
    // Bounded by the election config (issue #260), not a fixed time.
    let bound = ctx.raft.settings.transfer_drain_bound();
    if !ctx.raft.drain_in_flight(bound).await {
        return Err(rejected(format!(
            "writes in flight did not finish within {bound:?}; leadership stays here"
        )));
    }
    // Re-check under the guard: no new write is accepted now, so what was
    // in flight when the first check passed must reach the target too.
    wait_caught_up(ctx, to).await?;
    // Every append a voter acknowledges renews leases (the followers', and
    // this leader's own through the quorum ack), and openraft re-sends an
    // append that timed out. So wait, best effort, until no append is in
    // flight to any reachable voter: then, with writes refused and
    // heartbeats off, nothing renews a lease.
    let voters: BTreeSet<NodeId> = ctx
        .raft
        .metrics()
        .membership_config
        .membership()
        .voter_ids()
        .collect();
    let settled = ctx
        .raft
        .raft
        .wait(Some(TRANSFER_SETTLE))
        .metrics(
            |m| {
                let last = m.last_log_index;
                let repl = m.replication.clone().unwrap_or_default();
                voters.iter().all(|v| {
                    *v == m.id
                        || repl.get(v).is_some_and(|l| l.map(|l| l.index) == last)
                        // Best effort: a voter whose last append failed
                        // counts as unreachable and is skipped, so one
                        // that has just recovered may be skipped too.
                        || ctx.raft.net_stats.last_error(*v, 1).is_some()
                })
            },
            "every reachable voter caught up",
        )
        .await
        .is_ok();
    if !settled {
        tracing::warn!("transfer: a voter still lags; transferring anyway");
    }
    if let Some(hold) = ctx.transfer_hold {
        // Test hook: the slot is held (writes refused, heartbeats still on)
        // this long before the transfer proper starts.
        tokio::time::sleep(hold).await;
    }
    tracing::info!(
        to,
        "transferring leadership: heartbeats off, asking the target to campaign"
    );
    ctx.raft.raft.runtime_config().heartbeat(false);
    let deadline = Instant::now() + TRANSFER_WAIT;
    loop {
        // The leader's own call to the transfer target.
        let mut client = ctx
            .fwd
            .admin_client_as_node(&addr, crate::auth::Role::Write)?;
        match tokio::time::timeout(
            TRIGGER_TIMEOUT,
            client.trigger_elect(pb::TriggerElectRequest {}),
        )
        .await
        {
            Ok(Ok(_)) => {}
            // The target cannot be asked: give up at once, well within one
            // lease, so the heartbeats resume (the guard) before any
            // follower's lease runs out and nobody else campaigns.
            Ok(Err(e)) => {
                return Err(rejected(format!(
                    "node {to} {TRIGGER_UNANSWERED} ({}); node {me} keeps leadership",
                    e.message()
                )))
            }
            Err(_) => {
                return Err(rejected(format!(
                    "node {to} {TRIGGER_UNANSWERED} within {TRIGGER_TIMEOUT:?}; node {me} \
                     keeps leadership"
                )))
            }
        }
        let won = ctx
            .raft
            .raft
            .wait(Some(TRANSFER_POLL))
            .metrics(|m| m.current_leader == Some(to), "the target leads")
            .await
            .is_ok();
        if won {
            tracing::info!(from = me, to, "leadership transferred");
            return Ok(to);
        }
        let now = ctx.raft.metrics().current_leader;
        if let Some(other) = now.filter(|l| *l != me && *l != to) {
            return Err(rejected(format!(
                "leadership moved to node {other} instead of node {to}; run the transfer again \
                 on the new leader"
            )));
        }
        if Instant::now() >= deadline {
            return Err(rejected(format!(
                "node {to} did not take over leadership within {TRANSFER_WAIT:?}; node {me} \
                 keeps it"
            )));
        }
    }
}

/// The leader's side of `--auto-promote`: promote `id` once its matched
/// log index equals this leader's last log index (lag zero), retrying a
/// refused change (another membership change in progress) until
/// [`AUTO_PROMOTE_WAIT`]. Ends early when this node stops leading, `id`
/// leaves the membership or becomes a voter. One task per node id.
pub fn spawn_auto_promote(ctx: Arc<Ctx>, id: NodeId) {
    if ctx.raft.single_node {
        return;
    }
    {
        let mut set = ctx
            .auto_promoting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !set.insert(id) {
            return;
        }
    }
    tokio::spawn(async move {
        let deadline = Instant::now() + AUTO_PROMOTE_WAIT;
        let mut rx = ctx.raft.raft.metrics();
        loop {
            if ctx.shutdown.is_triggered() || !ctx.raft.is_leader() || Instant::now() >= deadline {
                break;
            }
            let (member, voter, caught_up) = {
                let m = rx.borrow();
                let mem = m.membership_config.membership();
                let matched = m
                    .replication
                    .as_ref()
                    .and_then(|r| r.get(&id))
                    .and_then(|l| l.map(|l| l.index));
                (
                    mem.get_node(&id).is_some(),
                    mem.voter_ids().any(|v| v == id),
                    matched.is_some() && matched == m.last_log_index,
                )
            };
            if !member || voter {
                break;
            }
            if caught_up {
                match promote_guarded(&ctx, id).await {
                    Ok(index) => {
                        tracing::info!(id, index, "auto-promoted the joiner to voter");
                        break;
                    }
                    Err(e) => tracing::warn!(id, error = %e.message(), "auto-promote; retrying"),
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            tokio::select! {
                r = rx.changed() => if r.is_err() { break },
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
        ctx.auto_promoting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    });
}

/// The refusal of a joiner whose transport mode (`JoinRequest.tls`)
/// differs from this leader's (ADR 0016 D4); `None` when they agree.
///
/// Belt and braces: over a direct connection a mismatched joiner already
/// fails at the transport (its dial is TLS against plaintext or the
/// reverse, a terminal `TlsFailure`, exit 10), so this is reached only
/// when something between them changes the transport (a TLS-terminating
/// proxy in front of the leader). Unit-tested here, reached through
/// `join_guarded` by a raw `Join` in both directions in
/// `tests/membership.rs` (`join_refuses_a_tls_joiner_on_a_plaintext_cluster`
/// and `join_refuses_a_plaintext_joiner_on_a_tls_cluster`); the transport
/// path is tested end to end in `graph-cli/tests/tls_e2e.rs`.
pub(crate) fn tls_mismatch(leader_tls: bool, joiner_tls: bool) -> Option<StoreError> {
    match (leader_tls, joiner_tls) {
        (true, false) => Some(StoreError::Tls(
            "cluster is TLS; restart the joiner with --tls-cert, --tls-key and --tls-ca".into(),
        )),
        (false, true) => Some(StoreError::Tls(
            "cluster is plaintext; restart the joiner without --tls-cert (or switch the whole \
             cluster to TLS: stop every node, restart each with the TLS flags)"
                .into(),
        )),
        _ => None,
    }
}

/// How long [`confirm_learner`] may take: well under the joiner's limit for
/// one attempt.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether the membership in effect is applied and lists node `id` as a
/// learner at `addr`.
fn applied_learner(
    m: &openraft::RaftMetrics<NodeId, openraft::BasicNode>,
    id: NodeId,
    addr: &str,
) -> bool {
    let mem = m.membership_config.membership();
    *m.membership_config.log_id() <= m.last_applied
        && mem.get_node(&id).is_some_and(|n| n.addr == addr)
        && mem.voter_ids().all(|v| v != id)
}

/// That node `id` is a learner at `addr` in the cluster's committed
/// membership, not only in this node's: a quorum says that this node leads,
/// and what it lists is applied. A deposed leader that is cut off still lists
/// as a learner a node that has become a voter since, and a node whose
/// addition it could not commit. `NoLeader` otherwise: the joiner asks again.
async fn confirm_learner(ctx: &Ctx, id: NodeId, addr: &str) -> Result<(), Status> {
    let why = match tokio::time::timeout(CONFIRM_TIMEOUT, ctx.raft.ensure_linearizable()).await {
        Ok(Ok(_)) => {
            if applied_learner(&ctx.raft.metrics(), id, addr) {
                return Ok(());
            }
            "the membership is changing".to_string()
        }
        Ok(Err(e @ StoreError::NotLeader { .. })) => return Err(status(e)),
        Ok(Err(e)) => e.to_string(),
        Err(_) => format!("no answer from a quorum within {CONFIRM_TIMEOUT:?}"),
    };
    tracing::info!(id, %addr, why, "a join is not confirmed; the joiner asks again");
    Err(status(StoreError::NoLeader {
        retry_after_ms: crate::raft::node::NO_LEADER_RETRY_MS,
    }))
}

/// Whether the node of `r` is a learner at its address already (a restarted
/// joiner that asks again); `false`: it is to be added. Refused when it can
/// be neither.
fn joins_as_learner(ctx: &Ctx, r: &pb::JoinRequest) -> Result<bool, Status> {
    let (id, addr) = (r.node_id, &r.advertise);
    let m = ctx.raft.metrics();
    let mem = m.membership_config.membership();
    match mem.get_node(&id) {
        Some(n) if n.addr != *addr => Err(rejected(format!(
            "node {id} is already a member at {}, not {addr}; remove it first (`cluster remove \
             {id}`) or join with another --node-id",
            n.addr
        ))),
        Some(_) if mem.voter_ids().any(|v| v == id) => Err(rejected(format!(
            "node {id} is already a voter; a voter restarts from its data directory and never \
             joins again (an empty directory under a voter's id would have lost its vote and \
             log: remove the node first)"
        ))),
        Some(_) => Ok(true),
        None if r.rejoin => Err(rejected(format!(
            "node {id} is not a member of this cluster (it was removed); it is not added back on \
             its own re-join. Add it again with `cluster add-learner {id} {addr}`, or join it \
             from an empty data directory"
        ))),
        None => Ok(false),
    }
}

/// `Join` on the leader.
async fn join_guarded(ctx: &Arc<Ctx>, r: pb::JoinRequest) -> Result<pb::JoinResponse, Status> {
    ensure_multi_node(ctx)?;
    ensure_leader_idle(ctx)?;
    let (id, addr) = (r.node_id, r.advertise.clone());
    if id == 0 || addr.is_empty() {
        return Err(rejected(
            "Join needs a node id (>= 1) and an advertised address".into(),
        ));
    }
    check_extractors(ctx, id, &addr, &r.extractors_hash)?;
    if r.store_format_version != graph_store::SCHEMA_VERSION {
        return Err(status(StoreError::SchemaMismatch {
            found: r.store_format_version,
        }));
    }
    if r.protocol_version != PROTOCOL_VERSION {
        return Err(status(StoreError::Protocol(format!(
            "node {id} speaks protocol version {}, this cluster {PROTOCOL_VERSION}",
            r.protocol_version
        ))));
    }
    // ADR 0016 D4: a cluster is all TLS or all plaintext. Checked here,
    // after any forwarding, so always on the leader.
    if let Some(e) = tls_mismatch(ctx.auth.tls().is_some(), r.tls) {
        return Err(status(e));
    }
    let mut log_index = 0;
    if !joins_as_learner(ctx, &r)? {
        probe_node(ctx, id, &addr).await?;
    }
    // A re-join adds nobody. A refusal for want of a snapshot would end it,
    // and the node would stay a learner until it is restarted.
    if !r.rejoin {
        ready_for_joiner(ctx, id).await?;
    }
    // Read again: the wait can be long.
    if joins_as_learner(ctx, &r)? {
        // Already a learner at this address: nothing to add.
    } else {
        log_index = ctx
            .raft
            .add_learner(id, &addr, false)
            .await
            .map_err(status)?;
        tracing::info!(id, %addr, log_index, "added a joining node as a learner");
    }
    // A first join opens the joiner to Raft messages, so its acceptance must
    // be a commit. Not so yet if the node was listed already, nor if another
    // request added it at the same time: `add_learner` answers for that one's
    // entry too.
    if !r.rejoin {
        confirm_learner(ctx, id, &addr).await?;
    }
    if r.auto_promote {
        spawn_auto_promote(Arc::clone(ctx), id);
    }
    Ok(pb::JoinResponse {
        cluster_id: ctx.info.cluster_id(),
        members: members_of(ctx),
        leader_id: Some(ctx.info.node_id),
        log_index,
    })
}

/// `UpdateAdvertise` on the leader (`serve --update-advertise`): member
/// `id` now listens at `addr`. Refused for an unknown node or an empty
/// address; the server at `addr` must be node `id` of this cluster with
/// this cluster's extractors (a misdirected update would point the leader's
/// replication at another process). The address in effect already: a no-op.
async fn update_advertise_guarded(ctx: &Ctx, id: NodeId, addr: &str) -> Result<u64, Status> {
    ensure_multi_node(ctx)?;
    if id == 0 || addr.is_empty() {
        return Err(rejected(
            "UpdateAdvertise needs a node id (>= 1) and an address".into(),
        ));
    }
    ensure_leader_idle(ctx)?;
    let m = ctx.raft.metrics();
    let Some(node) = m.membership_config.membership().get_node(&id) else {
        return Err(rejected(format!(
            "node {id} is not a member of this cluster; a new node joins with `serve --join`"
        )));
    };
    if node.addr == addr {
        tracing::info!(node = id, addr, "update-advertise: already this address");
        return Ok(membership_index(&m));
    }
    // Another member's recorded address, even while that member is down:
    // two members at one address would send one's traffic to the other.
    if let Some((other, _)) = m
        .membership_config
        .membership()
        .nodes()
        .find(|(o, n)| **o != id && n.addr == addr)
    {
        return Err(Status::failed_precondition(format!(
            "{addr} is the recorded address of member {other}; a member's address must be its \
             own (remove member {other} first if it moved away for good)"
        )));
    }
    let old = node.addr.clone();
    let st = probe_node(ctx, id, addr).await?;
    check_moved_member_cluster(&ctx.info.cluster_id(), id, addr, &st.cluster_id)?;
    let log_index = ctx.raft.set_node_addr(id, addr).await.map_err(status)?;
    tracing::info!(node = id, from = %old, to = addr, log_index, "updated a member's address");
    Ok(log_index)
}

/// Forward an admin request to the leader when this node is not it
/// (counted like a forwarded write), else fall through to the local body.
macro_rules! on_leader {
    ($self:ident, $req:ident, $method:ident) => {
        if let Route::Leader { addr, .. } = $self.ctx.fwd.route(&$self.ctx.raft, &$req)? {
            let deadline = $self
                .ctx
                .fwd
                .deadline($req.metadata(), crate::forward::FORWARD_ADMIN_TIMEOUT);
            let mut client = $self.ctx.fwd.admin_client(&addr)?;
            let resp = crate::forward::within(
                $self.ctx.fwd.me(),
                deadline,
                client.$method(crate::forward::Forwarder::request(
                    $req.into_inner(),
                    deadline,
                )),
            )
            .await
            .map_err(forward_error)?;
            $self.ctx.fwd.count();
            return Ok(Response::new(resp.into_inner()));
        }
    };
}

/// How long `UploadSnapshot` waits for the build and the upload's commit
/// when the request carries no deadline.
const UPLOAD_WAIT: Duration = Duration::from_secs(3600);

/// The time `UploadSnapshot` may take: the caller's deadline (default
/// [`UPLOAD_WAIT`]) less a margin (a tenth, at most 5 s), so the "continues
/// in the background" answer reaches the caller before it times out.
fn upload_budget(deadline: Option<Duration>) -> Duration {
    let d = deadline.unwrap_or(UPLOAD_WAIT);
    d.saturating_sub((d / 10).min(Duration::from_secs(5)))
}

/// This node's uploader, or `FAILED_PRECONDITION` without `--backup-url`.
fn backup_of(ctx: &Ctx) -> Result<crate::backup::Backup, Status> {
    ctx.backup.clone().ok_or_else(|| {
        Status::failed_precondition(format!(
            "node {} has no backup location (start it with --backup-url file://<dir> or \
             s3://bucket/prefix)",
            ctx.info.node_id
        ))
    })
}

/// What `TriggerSnapshot` reports of a snapshot (a reference: no size and
/// no digest, ADR 0014).
fn snapshot_info(side: &crate::raft::snapshot_dir::SnapshotSidecar) -> pb::SnapshotInfo {
    pb::SnapshotInfo {
        last_applied_index: side.index,
        last_applied_term: side.term,
        size: side.size,
        sha256: side.sha256.clone(),
        extractors_hash: side.extractors_hash.clone(),
        store_format_version: side.store_format_version,
        kind: side.kind.to_string(),
    }
}

/// A full copy of the store (ADR 0014,
/// [`crate::raft::snapshot_dir::SnapshotDir::export_copy_shared`]): behind
/// the disk guard (a `disk full` error without room for it), single-flight
/// (a caller arriving while one is made shares it), in a temp file removed
/// once its last holder drops it. The export runs on the blocking pool and
/// finishes even if the caller goes away, so a retry can reuse it.
async fn shared_copy(ctx: &Ctx) -> Result<crate::raft::snapshot_dir::SharedCopy, StoreError> {
    let snaps = Arc::clone(&ctx.raft.snapshots);
    let slot = Arc::clone(&ctx.slot);
    tokio::task::spawn_blocking(move || snaps.export_copy_shared(&slot))
        .await
        .map_err(|e| StoreError::Storage(format!("snapshot copy task: {e}")))?
}

type SnapshotStream =
    Pin<Box<dyn tokio_stream::Stream<Item = Result<pb::TriggerSnapshotResponse, Status>> + Send>>;

#[tonic::async_trait]
impl pb::admin_server::Admin for AdminService {
    async fn status(
        &self,
        _req: Request<pb::StatusRequest>,
    ) -> Result<Response<pb::StatusResponse>, Status> {
        let m = self.ctx.raft.metrics();
        let leader = self.ctx.raft.leader();
        let snaps = Arc::clone(&self.ctx.raft.snapshots);
        let applied_marker = m.last_applied.as_ref().map(|l| graph_store::RaftMarker {
            term: l.leader_id.term,
            index: l.index,
            node_id: l.leader_id.node_id,
        });
        let (marker, snapshots, snapshot_kind) = self
            .ctx
            .blocking(move |slot| {
                let kind = snaps
                    .current()
                    .map(|(side, _)| side.kind.to_string())
                    .unwrap_or_default();
                let read = |s: &graph_store::V2Store| {
                    Ok::<_, StoreError>((s.raft_marker()?, graph_store::Store::snapshot_stats(s)))
                };
                // Issue #366: a compact holds the write lock for its whole
                // copy; status must answer meanwhile (it shows the compact's
                // progress). Nothing is applied during a compact, so the
                // applied index is Raft's own, and no handle is open (the
                // compact dropped them).
                let compacting = snaps.compact_progress().is_some();
                let (marker, stats) = match compacting.then(|| slot.try_with_store(read)) {
                    Some(None) => (applied_marker, Default::default()),
                    Some(Some(r)) => r?,
                    None => slot.with_store(read)?,
                };
                Ok((marker, stats, kind))
            })
            .await?;
        let applied = m.last_applied.as_ref().map_or(0, |l| l.index);
        // What this node persisted as committed; never below what it
        // applied (apply only follows commit, and the save may lag).
        let committed = self
            .ctx
            .raft
            .log_store
            .committed_index()
            .unwrap_or(0)
            .max(applied);
        let last_log_index = m.last_log_index.unwrap_or(0);
        let replication = m
            .replication
            .as_ref()
            .map(|r| {
                r.iter()
                    .filter(|(id, _)| **id != self.ctx.info.node_id)
                    .map(|(id, matched)| {
                        let matched_index = matched.as_ref().map(|l| l.index);
                        let lag = last_log_index.saturating_sub(matched_index.unwrap_or(0));
                        pb::PeerLag {
                            node_id: *id,
                            matched_index,
                            lag,
                            last_error: self
                                .ctx
                                .raft
                                .net_stats
                                .last_error(*id, lag)
                                .unwrap_or_default(),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let store_bytes = std::fs::metadata(self.ctx.slot.path())
            .map(|m| m.len())
            .unwrap_or(0);
        Ok(Response::new(pb::StatusResponse {
            node_id: self.ctx.info.node_id,
            cluster_id: self.ctx.info.cluster_id(),
            leader_id: leader.id,
            leader_addr: leader.addr,
            state: format!("{:?}", m.state),
            current_term: m.current_term,
            applied_index: marker.map_or(0, |mk| mk.index),
            applied_term: marker.map_or(0, |mk| mk.term),
            committed_index: committed,
            last_log_index,
            server_version: SERVER_VERSION.into(),
            protocol_version: PROTOCOL_VERSION,
            store_format_version: graph_store::SCHEMA_VERSION,
            extractors_hash: self.ctx.info.extractors_hash.clone(),
            db_path: self.ctx.info.db_path.clone(),
            listen_addr: self.ctx.info.listen_addr.clone(),
            uptime_secs: self.ctx.info.started.elapsed().as_secs(),
            snapshots: Some(snapshots.into()),
            snapshot_handles: self.ctx.slot.snapshots().len() as u64,
            role: role(m.state).into(),
            snapshot_index: m.snapshot.map_or(0, |s| s.index),
            purged_index: m.purged.map_or(0, |p| p.index),
            // Not a gap: the snapshot that is being installed covers it.
            snapshot_gap: gap_in(&m).filter(|_| installing_in(&m).is_none()),
            members: members_of(&self.ctx),
            replication,
            log_bytes: self.ctx.raft.log_bytes(),
            store_bytes,
            data_dir: self.ctx.info.data_dir.clone(),
            advertise: self.ctx.info.advertise.clone(),
            writes_forwarded_total: self.ctx.fwd.forwarded_total(),
            rpcs_total: self.ctx.raft.obs.rpc_total(),
            entries_applied_total: self.ctx.raft.obs.apply_total(),
            disk_stalled: self.ctx.raft.disk_stall.sources(),
            disk_stall_message: self.ctx.raft.disk_stall.current().unwrap_or_default(),
            snapshot_blocked: self.ctx.raft.snapshots.blocked().unwrap_or_default(),
            snapshot_kind,
            snapshot_build: self
                .ctx
                .raft
                .snapshots
                .build_progress()
                .map(|p| self.progress_message(p)),
            compact: self
                .ctx
                .raft
                .snapshots
                .compact_progress()
                .map(|p| self.progress_message(p)),
            policy_hash: self.ctx.auth.policy_hash(),
            mcp_addr: self
                .ctx
                .info
                .mcp_addr
                .map(|a| a.to_string())
                .unwrap_or_default(),
            backup: self.ctx.backup.as_ref().map(|b| {
                let s = b.stats();
                pb::BackupStatus {
                    url: b.sink().describe(),
                    on: b.on().to_string(),
                    last_index: s.last_index,
                    last_success_unix: s.last_success_unix,
                    failures_total: s.failures_total,
                    bytes_total: s.bytes_total,
                    last_backup_error: s.last_error,
                }
            }),
        }))
    }

    async fn sys_info(
        &self,
        _req: Request<pb::SysInfoRequest>,
    ) -> Result<Response<pb::SysInfoResponse>, Status> {
        let json = match &self.ctx.sysinfo {
            Some(f) => {
                let f = Arc::clone(f);
                let db = self.ctx.slot.path().to_path_buf();
                tokio::task::spawn_blocking(move || f(&db))
                    .await
                    .map_err(|e| Status::internal(format!("sysinfo task: {e}")))?
            }
            None => {
                let size = std::fs::metadata(self.ctx.slot.path())
                    .map(|m| m.len())
                    .unwrap_or(0);
                serde_json::json!({
                    "db": self.ctx.info.db_path,
                    "store_size_bytes": size,
                    "pid": std::process::id(),
                    "server_version": SERVER_VERSION,
                    "note": "no sysinfo provider configured on this server",
                })
            }
        };
        Ok(Response::new(pb::SysInfoResponse {
            json: json.to_string(),
        }))
    }

    async fn compact(
        &self,
        req: Request<pb::CompactRequest>,
    ) -> Result<Response<pb::CompactResponse>, Status> {
        let req = req.into_inner();
        // #349: no threshold (an older client) keeps the old behaviour, an
        // unconditional compact; new clients always send one (15 by
        // default).
        let (min, force) = match req.min_reclaim_percent {
            Some(min) => (min, req.force),
            None => (0, true),
        };
        // Issue #366: cancellable (shutdown, a snapshot install) and shown
        // in `cluster status` while it copies.
        let snaps = Arc::clone(&self.ctx.raft.snapshots);
        let stats = self
            .ctx
            .blocking(move |slot| {
                snaps.run_compact(slot.path(), |cancel, progress| {
                    slot.compact_with_cancellable(min, force, cancel, progress)
                })
            })
            .await?;
        Ok(Response::new(pb::CompactResponse {
            stats: Some(stats.into()),
        }))
    }

    async fn shutdown(
        &self,
        req: Request<pb::ShutdownRequest>,
    ) -> Result<Response<pb::ShutdownResponse>, Status> {
        let grace = req.into_inner().grace_ms;
        tracing::info!(grace_ms = grace, "shutdown requested over Admin");
        self.ctx.shutdown.trigger();
        Ok(Response::new(pb::ShutdownResponse {}))
    }

    async fn members(
        &self,
        _req: Request<pb::MembersRequest>,
    ) -> Result<Response<pb::MembersResponse>, Status> {
        Ok(Response::new(pb::MembersResponse {
            members: members_of(&self.ctx),
            leader_id: self.ctx.raft.leader().id,
        }))
    }

    async fn leader(
        &self,
        _req: Request<pb::LeaderRequest>,
    ) -> Result<Response<pb::LeaderResponse>, Status> {
        let l = self.ctx.raft.leader();
        Ok(Response::new(pb::LeaderResponse {
            leader_id: l.id,
            leader_addr: l.addr,
        }))
    }

    async fn add_learner(
        &self,
        req: Request<pb::AddLearnerRequest>,
    ) -> Result<Response<pb::AddLearnerResponse>, Status> {
        on_leader!(self, req, add_learner);
        ensure_multi_node(&self.ctx)?;
        let r = req.into_inner();
        if r.node_id == 0 || r.addr.is_empty() {
            return Err(rejected(
                "AddLearner needs a node id (>= 1) and an address".into(),
            ));
        }
        ensure_leader_idle(&self.ctx)?;
        let m = self.ctx.raft.metrics();
        let mem = m.membership_config.membership();
        match mem.get_node(&r.node_id) {
            // `add_learner` answers for it: a retried add, or a refusal.
            Some(n) if n.addr != r.addr || mem.voter_ids().any(|v| v == r.node_id) => {}
            learner => {
                if learner.is_none() {
                    probe_node(&self.ctx, r.node_id, &r.addr).await?;
                }
                ready_for_joiner(&self.ctx, r.node_id).await?;
            }
        }
        let log_index = self
            .ctx
            .raft
            .add_learner(r.node_id, &r.addr, r.blocking)
            .await
            .map_err(status)?;
        Ok(Response::new(pb::AddLearnerResponse { log_index }))
    }

    async fn promote(
        &self,
        req: Request<pb::PromoteRequest>,
    ) -> Result<Response<pb::PromoteResponse>, Status> {
        on_leader!(self, req, promote);
        let log_index = promote_guarded(&self.ctx, req.into_inner().node_id).await?;
        Ok(Response::new(pb::PromoteResponse { log_index }))
    }

    async fn remove(
        &self,
        req: Request<pb::RemoveRequest>,
    ) -> Result<Response<pb::RemoveResponse>, Status> {
        on_leader!(self, req, remove);
        let r = req.into_inner();
        let (log_index, not_a_member) = remove_guarded(&self.ctx, r.node_id, r.force).await?;
        if !not_a_member {
            tracing::info!(node = r.node_id, log_index, "removed a member");
        }
        Ok(Response::new(pb::RemoveResponse {
            log_index,
            not_a_member,
        }))
    }

    async fn transfer_leader(
        &self,
        req: Request<pb::TransferLeaderRequest>,
    ) -> Result<Response<pb::TransferLeaderResponse>, Status> {
        on_leader!(self, req, transfer_leader);
        let leader_id = transfer_guarded(&self.ctx, req.into_inner().to_node_id).await?;
        Ok(Response::new(pb::TransferLeaderResponse { leader_id }))
    }

    async fn join(
        &self,
        req: Request<pb::JoinRequest>,
    ) -> Result<Response<pb::JoinResponse>, Status> {
        on_leader!(self, req, join);
        Ok(Response::new(
            join_guarded(&self.ctx, req.into_inner()).await?,
        ))
    }

    async fn update_advertise(
        &self,
        req: Request<pb::UpdateAdvertiseRequest>,
    ) -> Result<Response<pb::UpdateAdvertiseResponse>, Status> {
        on_leader!(self, req, update_advertise);
        let r = req.into_inner();
        let log_index = update_advertise_guarded(&self.ctx, r.node_id, &r.addr).await?;
        Ok(Response::new(pb::UpdateAdvertiseResponse { log_index }))
    }

    async fn trigger_elect(
        &self,
        _req: Request<pb::TriggerElectRequest>,
    ) -> Result<Response<pb::TriggerElectResponse>, Status> {
        // openraft ignores it on a leader and on a learner. The transferring
        // leader asks every `TRANSFER_POLL`; a new election every time would
        // restart this node's campaign before the votes of the last one
        // (each persisted with an fsync on the voter) came back, so while
        // an election it started is younger than `ELECT_SETTLE` the request
        // is a no-op.
        if let Some(p) = self.ctx.raft.installing_snapshot() {
            return Err(Status::failed_precondition(format!(
                "this node is installing a snapshot (up to index {p}); it does not take \
                 leadership until that has ended"
            )));
        }
        if let Some(p) = self.ctx.raft.snapshot_gap() {
            // Issue #354: as leader it could not send a lagging member a
            // snapshot; the transfer is refused and leadership stays put.
            return Err(Status::failed_precondition(format!(
                "{} (purged up to index {p}); it does not take leadership \
                 until the snapshot policy has built one",
                crate::raft::node::SNAPSHOT_GAP_REFUSAL
            )));
        }
        {
            let mut last = self
                .ctx
                .last_elect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let campaigning = self.ctx.raft.metrics().state == ServerState::Candidate;
            if campaigning && last.is_some_and(|t| t.elapsed() < ELECT_SETTLE) {
                return Ok(Response::new(pb::TriggerElectResponse {}));
            }
            *last = Some(Instant::now());
        }
        tracing::info!("campaigning on request (a leadership transfer)");
        self.ctx
            .raft
            .raft
            .trigger()
            .elect()
            .await
            .map_err(|e| status(StoreError::Storage(format!("raft: {e}"))))?;
        Ok(Response::new(pb::TriggerElectResponse {}))
    }

    async fn read_index(
        &self,
        _req: Request<pb::ReadIndexRequest>,
    ) -> Result<Response<pb::ReadIndexResponse>, Status> {
        ensure_leader(&self.ctx)?;
        let read_index = self.ctx.raft.ensure_linearizable().await.map_err(status)?;
        Ok(Response::new(pb::ReadIndexResponse { read_index }))
    }

    type TriggerSnapshotStream = SnapshotStream;

    async fn trigger_snapshot(
        &self,
        req: Request<pb::TriggerSnapshotRequest>,
    ) -> Result<Response<Self::TriggerSnapshotStream>, Status> {
        let download = req.into_inner().download;
        self.ctx
            .raft
            .snapshot_now(SNAPSHOT_WAIT)
            .await
            .map_err(status)?;
        // Open before answering: a newer build may remove the pair while we
        // stream, and an open handle keeps the bytes readable. A build can
        // also replace the pair between listing it and opening it: then the
        // newer pair is current, so look again once.
        let mut opened = None;
        let mut reference = None;
        for _ in 0..2 {
            let (side, path) = self
                .ctx
                .raft
                .snapshots
                .current()
                .ok_or_else(|| Status::internal("the snapshot was built but is not on disk"))?;
            if side.is_reference() {
                // ADR 0014: no file to stream (the live store is the
                // snapshot); a download gets a copy made now.
                reference = Some(side);
                break;
            }
            match std::fs::File::open(&path) {
                Ok(f) => {
                    opened = Some((side, f, None));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(Status::internal(format!("opening the snapshot: {e}"))),
            }
        }
        if let Some(side) = reference {
            if !download {
                let first = pb::TriggerSnapshotResponse {
                    msg: Some(pb::trigger_snapshot_response::Msg::Info(snapshot_info(
                        &side,
                    ))),
                };
                return Ok(Response::new(Box::pin(tokio_stream::iter([Ok(first)]))));
            }
            let copy = shared_copy(&self.ctx).await.map_err(status)?;
            let f = std::fs::File::open(copy.file.path()).map_err(|e| {
                Status::internal(format!("opening the on-demand snapshot copy: {e}"))
            })?;
            opened = Some((copy.side, f, Some(copy.file)));
        }
        let (side, file, tmp) = opened.ok_or_else(|| {
            Status::unavailable("the snapshot was replaced twice while opening it; retry")
        })?;
        let info = snapshot_info(&side);
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tokio::task::spawn_blocking(move || {
            // An on-demand copy is removed once streamed (or given up),
            // after its handle (dropped first: declared later) is closed,
            // as Windows refuses to remove an open file.
            let _tmp = tmp;
            let mut file = file;
            let first = pb::TriggerSnapshotResponse {
                msg: Some(pb::trigger_snapshot_response::Msg::Info(info)),
            };
            if tx.blocking_send(Ok(first)).is_err() || !download {
                return;
            }
            let mut buf = vec![0u8; crate::raft::network::SNAPSHOT_CHUNK_BYTES];
            loop {
                match file.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => {
                        let msg = pb::TriggerSnapshotResponse {
                            msg: Some(pb::trigger_snapshot_response::Msg::Chunk(buf[..n].to_vec())),
                        };
                        if tx.blocking_send(Ok(msg)).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        let _ = tx.blocking_send(Err(Status::internal(format!(
                            "reading the snapshot: {e}"
                        ))));
                        return;
                    }
                }
            }
        });
        Ok(Response::new(Box::pin(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        )))
    }

    async fn upload_snapshot(
        &self,
        req: Request<pb::UploadSnapshotRequest>,
    ) -> Result<Response<pb::UploadSnapshotResponse>, Status> {
        // The leader uploads (its backup settings count, not this node's).
        on_leader!(self, req, upload_snapshot);
        // Answer before the caller's deadline (less a margin for the
        // answer to travel back): an upload still running then goes on in
        // the background, and so does one whose caller gave up (dropping
        // the request drops only the receiver, never the upload).
        let started = std::time::Instant::now();
        let budget = upload_budget(crate::forward::incoming_timeout(req.metadata()));
        let left = || budget.saturating_sub(started.elapsed());
        let backup = backup_of(&self.ctx)?;
        self.ctx
            .raft
            .snapshot_now(left().min(SNAPSHOT_WAIT))
            .await
            .map_err(status)?;
        // A newer build can replace the snapshot before the uploader opens
        // it: then the newer one (the current snapshot) is uploaded and
        // reported instead.
        let mut attempts = 0;
        let up = loop {
            attempts += 1;
            let (side, path) = self
                .ctx
                .raft
                .snapshots
                .current()
                .ok_or_else(|| Status::internal("the snapshot was built but is not on disk"))?;
            let index = side.index;
            // ADR 0014: a reference is never handed to the uploader (it
            // would find no file). A copy is made in a detached task (an
            // export of a large store takes as long as a copy build) and
            // queued once made; the upload job holds it until it ends. The
            // caller is answered within its budget either way: if the
            // export or the upload runs past it, both go on in the
            // background.
            let (what, rx) = if side.is_reference() {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let ctx = Arc::clone(&self.ctx);
                let backup = backup.clone();
                tokio::spawn(async move {
                    let r = match shared_copy(&ctx).await {
                        Ok(copy) => {
                            tracing::info!(
                                index = copy.side.index,
                                "cluster snapshot --upload: on-demand copy made; uploading it"
                            );
                            backup
                                .upload_now_owned(&copy.side, copy.file)
                                .await
                                .unwrap_or(Err(crate::backup::UploadError::Stopped))
                        }
                        Err(e) => {
                            // The caller may have been answered already
                            // (DEADLINE_EXCEEDED): log it and count it in
                            // the backup status, or nobody would see it.
                            let msg = format!(
                                "cluster snapshot --upload: the on-demand copy failed: {e}"
                            );
                            tracing::warn!(
                                error = %e,
                                "cluster snapshot --upload: the on-demand copy failed; nothing was uploaded"
                            );
                            backup.record_failure(msg);
                            Err(crate::backup::UploadError::Failed(e.to_string()))
                        }
                    };
                    let _ = tx.send(r);
                });
                (
                    format!(
                        "an on-demand copy of the store (made now; the reference snapshot is at \
                         index {index})"
                    ),
                    rx,
                )
            } else {
                (format!("snapshot {index}"), backup.upload_now(&side, &path))
            };
            let r = match tokio::time::timeout(left(), rx).await {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err(crate::backup::UploadError::Stopped),
                Err(_) => {
                    return Err(Status::deadline_exceeded(format!(
                        "the upload of {what} did not finish within the request's deadline; it \
                         continues in the background (see `cluster status` and `cluster \
                         backups`)"
                    )))
                }
            };
            match r {
                Ok(up) => break up,
                Err(crate::backup::UploadError::Replaced(why)) if attempts < 3 => {
                    tracing::info!(why = %why, "cluster snapshot --upload: replaced; uploading the current one");
                }
                Err(e @ crate::backup::UploadError::NoClusterId) => {
                    return Err(Status::failed_precondition(format!("--upload: {e}")))
                }
                Err(e @ crate::backup::UploadError::Stopped) => {
                    return Err(Status::unavailable(format!("--upload: {e}")))
                }
                Err(e) => return Err(status(StoreError::Storage(format!("--upload: {e}")))),
            }
        };
        tracing::info!(url = %up.url, index = up.side.index, "cluster snapshot --upload: committed");
        Ok(Response::new(pb::UploadSnapshotResponse {
            backup: Some(pb::BackupEntry {
                url: up.url,
                term: up.side.term,
                index: up.side.index,
                size: up.side.size,
                sha256: up.side.sha256,
                extractors_hash: up.side.extractors_hash,
                store_format_version: up.side.store_format_version,
                error: String::new(),
            }),
            node_id: self.ctx.info.node_id,
        }))
    }

    async fn list_backups(
        &self,
        _req: Request<pb::ListBackupsRequest>,
    ) -> Result<Response<pb::ListBackupsResponse>, Status> {
        let backup = backup_of(&self.ctx)?;
        let location = backup.sink().describe();
        let b = backup.clone();
        let listed = crate::backup::off_runtime("listing the backups", move || b.list())
            .await
            .map_err(Status::internal)?
            .map_err(|e| match e {
                crate::backup::UploadError::NoClusterId => {
                    Status::failed_precondition(format!("listing the backups: {e}"))
                }
                e => status(StoreError::Storage(format!("listing the backups: {e}"))),
            })?;
        let sink = backup.sink();
        let backups = listed
            .into_iter()
            .map(|l| {
                let mut e = pb::BackupEntry {
                    url: sink.url_of(&l.key),
                    term: l.term,
                    index: l.index,
                    ..Default::default()
                };
                match l.meta {
                    Ok(side) => {
                        e.size = side.size;
                        e.sha256 = side.sha256;
                        e.extractors_hash = side.extractors_hash;
                        e.store_format_version = side.store_format_version;
                    }
                    Err(err) => e.error = err,
                }
                e
            })
            .collect();
        Ok(Response::new(pb::ListBackupsResponse {
            location,
            cluster_id: self.ctx.info.cluster_id(),
            backups,
        }))
    }

    async fn metrics(
        &self,
        _req: Request<pb::MetricsRequest>,
    ) -> Result<Response<pb::MetricsResponse>, Status> {
        Ok(Response::new(pb::MetricsResponse {
            text: crate::observe::render(&self.ctx),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::check_moved_member_cluster;

    /// A node that was promoted, moved or removed while its join waited for
    /// the quorum is not accepted, nor is one whose entry is not applied.
    #[test]
    fn only_an_applied_learner_is_accepted() {
        use openraft::{BasicNode, CommittedLeaderId, LogId, Membership, StoredMembership};
        use std::collections::{BTreeMap, BTreeSet};
        let at = |index| Some(LogId::new(CommittedLeaderId::new(1, 1), index));
        let accepted = |voters: &[u64], log: u64, applied: u64, id: u64, addr: &str| {
            let nodes = BTreeMap::from([(1, BasicNode::new("h:1")), (2, BasicNode::new("h:2"))]);
            let voters = BTreeSet::from_iter(voters.iter().copied());
            let mut m = openraft::RaftMetrics::new_initial(1);
            m.last_applied = at(applied);
            m.membership_config = std::sync::Arc::new(StoredMembership::new(
                at(log),
                Membership::new(vec![voters], nodes),
            ));
            super::applied_learner(&m, id, addr)
        };
        assert!(accepted(&[1], 5, 5, 2, "h:2"));
        assert!(!accepted(&[1, 2], 5, 5, 2, "h:2"), "a voter");
        assert!(!accepted(&[1], 5, 4, 2, "h:2"), "not applied");
        assert!(!accepted(&[1], 5, 5, 2, "h:3"), "another address");
        assert!(!accepted(&[1], 5, 5, 3, "h:3"), "not a member");
    }

    /// ADR 0016 D6: a joiner whose TLS mode differs from the cluster's is
    /// refused with a typed, terminal `Tls` error naming the fix.
    #[test]
    fn a_join_across_tls_modes_is_refused() {
        use super::tls_mismatch;
        use graph_store::StoreError;
        assert!(tls_mismatch(true, true).is_none());
        assert!(tls_mismatch(false, false).is_none());
        match tls_mismatch(true, false) {
            Some(StoreError::Tls(m)) => assert!(m.contains("--tls-cert"), "{m}"),
            e => panic!("{e:?}"),
        }
        match tls_mismatch(false, true) {
            Some(StoreError::Tls(m)) => assert!(m.contains("plaintext"), "{m}"),
            e => panic!("{e:?}"),
        }
    }

    /// Issue #260: the transfer catch-up wait tracks the election config,
    /// with the old 10 s as its floor; the worst case is pinned.
    #[test]
    fn transfer_catch_up_tracks_the_election_config() {
        use super::{transfer_catch_up, transfer_worst_case};
        use crate::raft::RaftSettings;
        use std::time::Duration;
        let c = RaftSettings::cluster();
        assert_eq!(transfer_catch_up(&c), Duration::from_secs(10));
        let slow = RaftSettings {
            election_min_ms: 3000,
            election_max_ms: 6000,
            ..c
        };
        assert_eq!(transfer_catch_up(&slow), Duration::from_secs(30));
        let fast = RaftSettings {
            election_min_ms: 100,
            election_max_ms: 200,
            ..c
        };
        assert_eq!(transfer_catch_up(&fast), Duration::from_secs(10), "floor");
        assert_eq!(transfer_worst_case(&c), Duration::from_secs(75));
    }

    /// The upload answers before the caller's deadline.
    #[test]
    fn the_upload_budget_leaves_a_margin() {
        use super::{upload_budget, UPLOAD_WAIT};
        use std::time::Duration;
        let s = Duration::from_secs;
        assert_eq!(upload_budget(Some(s(3660))), s(3655));
        assert_eq!(upload_budget(Some(s(20))), s(18));
        assert_eq!(upload_budget(None), UPLOAD_WAIT - s(5));
        assert_eq!(upload_budget(Some(Duration::ZERO)), Duration::ZERO);
    }

    /// Dev review 4: a moved member must report this cluster's id; an
    /// empty or a different one is refused.
    #[test]
    fn update_advertise_probe_requires_a_matching_cluster_id() {
        assert!(check_moved_member_cluster("abc", 3, "h:1", "abc").is_ok());
        for theirs in ["", "other"] {
            let e = check_moved_member_cluster("abc", 3, "h:1", theirs).unwrap_err();
            assert_eq!(e.code(), tonic::Code::FailedPrecondition);
            assert!(e.message().contains("not member 3"), "{}", e.message());
        }
        assert!(check_moved_member_cluster("", 3, "h:1", "").is_err());
    }
}
