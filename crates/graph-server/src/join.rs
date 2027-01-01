//! The joiner's side of `serve --join <peer>` (ADR 0004 D6/D9).
//!
//! * First start (no cluster id yet): once this node serves (the leader
//!   asks it who it is before adding it), send `Admin.Join` to the peer,
//!   which forwards it to the leader; retry with back-off while no leader
//!   answers (no leader yet, the peer unreachable, a `NotLeader` naming the
//!   leader) until `--join-timeout`; any refusal (other extractors, another
//!   store format, the node id taken) fails the start at once. The answer
//!   carries the cluster id, adopted and written to `node.json`; the leader
//!   has added this node as a learner and catches it up by log or snapshot.
//! * Restart (a cluster id in `node.json`): before anything is opened, the
//!   peer is asked for its cluster id ([`check_peer_cluster`]); another
//!   cluster is refused with `WrongCluster`, an unreachable peer only
//!   warned about (a whole cluster restarting at once must not wait for
//!   the peer it happened to name).
//! * `--auto-promote`: the leader promotes the node once its lag is zero
//!   (a task on the leader). While this node is still a learner it sends
//!   `Join` again every [`REJOIN_INTERVAL`] ([`spawn_rejoin`]), so neither
//!   a restart of the joiner nor a change of leader loses the intent (the
//!   leader keeps one promotion task per node). Such a re-send is marked
//!   `rejoin`: a leader that no longer lists the node (it was removed, and
//!   a removed node may never see the entry that removed it) refuses it
//!   rather than adding it back, and the joiner stops asking (a warning).
use crate::auth::{Auth, NodeHeaders};
use crate::paths::{ClusterIdentity, JoinSpec};
use crate::raft::{NodeId, RaftNode};
use crate::server::ShutdownHandle;
use graph_proto::error::WireError;
use graph_proto::{pb, PROTOCOL_VERSION};
use graph_store::StoreError;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tonic::Code;

/// How often a learner that asked for `--auto-promote` asks again.
pub const REJOIN_INTERVAL: Duration = Duration::from_secs(2);
/// How long [`spawn_rejoin`] waits for this node to be in its own
/// membership before it warns.
const NOT_A_MEMBER_WARNING: Duration = Duration::from_secs(60);

/// One `Join` attempt (the leader probes this node and commits a
/// membership entry) may take this long.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the restart check waits for the peer's cluster id.
const PEER_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// The status of a failed dial: `UNAVAILABLE` naming the address, with
/// the connector's error kept as its source so a TLS failure stays
/// findable by type (ADR 0016 D8, [`graph_client::tls::tls_failure`]).
pub(crate) fn connect_status(addr: &str, e: &graph_client::tls::ConnectError) -> tonic::Status {
    match e {
        graph_client::tls::ConnectError::BadAddress(m) => {
            tonic::Status::invalid_argument(m.clone())
        }
        graph_client::tls::ConnectError::Transport(_) => match e.tls() {
            // A TLS failure is final: a typed refusal, never retried.
            Some(t) => graph_proto::store_error_to_status(&StoreError::Tls(format!(
                "cannot reach {addr}: {t}"
            ))),
            None => tonic::Status::unavailable(format!("cannot reach {addr}: {e}")),
        },
    }
}

/// An `Admin` client of another node, carrying this node's cluster secret
/// (ADR 0012 D3).
pub(crate) async fn admin(
    addr: &str,
    connect_timeout: Duration,
    auth: &Arc<Auth>,
) -> Result<
    pb::admin_client::AdminClient<
        tonic::service::interceptor::InterceptedService<tonic::transport::Channel, NodeHeaders>,
    >,
    tonic::Status,
> {
    admin_with(addr, connect_timeout, NodeHeaders::new(auth)).await
}

/// [`admin`] with these headers.
pub(crate) async fn admin_with(
    addr: &str,
    connect_timeout: Duration,
    headers: NodeHeaders,
) -> Result<
    pb::admin_client::AdminClient<
        tonic::service::interceptor::InterceptedService<tonic::transport::Channel, NodeHeaders>,
    >,
    tonic::Status,
> {
    let tls = headers.auth.peer_tls();
    let ch = graph_client::tls::connect(addr, tls.as_ref(), connect_timeout)
        .await
        .map_err(|e| connect_status(addr, &e))?;
    Ok(pb::admin_client::AdminClient::with_interceptor(ch, headers))
}

/// Restart with `--join`: refuse (`WrongCluster`) a peer of another
/// cluster than `mine`, the one recorded in `node.json`. An unreachable
/// peer (or one that has no cluster id yet) is not a refusal.
pub async fn check_peer_cluster(
    peer: &str,
    mine: &str,
    auth: &Arc<Auth>,
) -> Result<(), StoreError> {
    let asked = tokio::time::timeout(PEER_CHECK_TIMEOUT, async {
        admin(peer, PEER_CHECK_TIMEOUT, auth)
            .await?
            .status(pb::StatusRequest {})
            .await
            .map(tonic::Response::into_inner)
    })
    .await;
    match asked {
        Ok(Ok(st)) if !st.cluster_id.is_empty() && st.cluster_id != mine => {
            Err(StoreError::WrongCluster {
                expected: st.cluster_id,
                found: mine.to_string(),
            })
        }
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => {
            tracing::warn!(peer, error = %e.message(), "--join: the peer did not answer; restarting from persisted state");
            Ok(())
        }
        Err(_) => {
            tracing::warn!(
                peer,
                "--join: the peer did not answer in time; restarting from persisted state"
            );
            Ok(())
        }
    }
}

/// What a `Join` attempt's failure means for the loop.
pub(crate) enum Next {
    /// Try again (after a back-off), at this address.
    Retry(String),
    /// A refusal: give up.
    Fail(StoreError),
}

pub(crate) fn classify(current: &str, st: &tonic::Status) -> Next {
    if st.details().is_empty()
        && (st.code() == Code::Unavailable
            || graph_proto::error::is_transport_loss(st.code(), st.message()))
    {
        return Next::Retry(current.to_string());
    }
    // Refused for now only: the leader is building the snapshot this node
    // needs. Every other refusal is the caller's to judge.
    if graph_proto::error::is_transient_rejection(st)
        && st
            .message()
            .contains(crate::services::admin::NEW_MEMBER_SNAPSHOT)
    {
        return Next::Retry(current.to_string());
    }
    match WireError::from(st) {
        WireError::NotLeader {
            leader_addr: Some(addr),
            ..
        } => Next::Retry(addr),
        WireError::NotLeader { .. } | WireError::NoLeader { .. } => {
            Next::Retry(current.to_string())
        }
        WireError::Store(StoreError::Locked(_)) => Next::Retry(current.to_string()),
        other => Next::Fail(other.into()),
    }
}

/// The `Join` request of this node.
pub fn join_request(
    node_id: NodeId,
    advertise: &str,
    extractors_hash: &str,
    auto_promote: bool,
) -> pb::JoinRequest {
    pb::JoinRequest {
        node_id,
        advertise: advertise.to_string(),
        extractors_hash: extractors_hash.to_string(),
        store_format_version: graph_store::SCHEMA_VERSION,
        protocol_version: PROTOCOL_VERSION,
        auto_promote,
        rejoin: false,
        tls: false,
    }
}

/// The first join: `Join` through `spec.peer` until a leader accepts it or
/// `spec.timeout` passes; adopts the cluster id it answers.
pub async fn join(
    spec: &JoinSpec,
    req: pb::JoinRequest,
    identity: &ClusterIdentity,
    auth: &Arc<Auth>,
) -> Result<pb::JoinResponse, StoreError> {
    let deadline = Instant::now() + spec.timeout;
    let mut target = spec.peer.clone();
    let mut delay = Duration::from_millis(100);
    let mut last = String::new();
    loop {
        let limit = ATTEMPT_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()));
        let attempt = tokio::time::timeout(limit, async {
            admin(&target, Duration::from_secs(5), auth)
                .await?
                .join(req.clone())
                .await
                .map(tonic::Response::into_inner)
        })
        .await;
        match attempt {
            Ok(Ok(resp)) => {
                adopt(identity, &resp.cluster_id)?;
                tracing::info!(
                    peer = %spec.peer,
                    cluster_id = %resp.cluster_id,
                    leader = ?resp.leader_id,
                    "joined the cluster as a learner"
                );
                return Ok(resp);
            }
            Ok(Err(st)) => match classify(&target, &st) {
                Next::Fail(e) => {
                    return Err(match e {
                        e @ (StoreError::WrongCluster { .. }
                        | StoreError::Tls(_)
                        | StoreError::Protocol(_)
                        | StoreError::SchemaMismatch { .. }) => e,
                        e => StoreError::Rejected(format!(
                            "joining the cluster through {} was refused: {e}",
                            spec.peer
                        )),
                    })
                }
                Next::Retry(next) => {
                    last = st.message().to_string();
                    if next != target {
                        tracing::info!(from = %target, to = %next, "--join: following the leader");
                        target = next;
                        delay = Duration::from_millis(100);
                    }
                }
            },
            // Cut short by the deadline, it says less than the one before.
            Err(_) if limit < ATTEMPT_TIMEOUT && !last.is_empty() => {}
            Err(_) => last = format!("no answer within {limit:.0?}"),
        }
        if Instant::now() + delay > deadline {
            return Err(StoreError::Rejected(format!(
                "could not join the cluster through {} within {:?} (--join-timeout): no leader \
                 accepted the request; last error: {last}. If the leader added node {} as a \
                 learner before the answer was lost, it stays in the membership as a learner \
                 that never runs: remove it (`memory-graph cluster remove {}`) or start this \
                 node again with the same --join to resume",
                spec.peer, spec.timeout, req.node_id, req.node_id
            )));
        }
        tracing::debug!(target = %target, error = %last, ?delay, "--join: retrying");
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(2));
    }
}

fn adopt(identity: &ClusterIdentity, cluster_id: &str) -> Result<(), StoreError> {
    if let Some(mine) = identity.get() {
        if mine != cluster_id {
            return Err(StoreError::WrongCluster {
                expected: cluster_id.to_string(),
                found: mine,
            });
        }
        return Ok(());
    }
    identity
        .check_or_adopt(Some(cluster_id), true)
        .map_err(StoreError::Storage)
}

/// `--auto-promote`: while this node is a learner, send `Join` again every
/// [`REJOIN_INTERVAL`] (to the leader it knows, else the peer). Ends once
/// it is a voter, or at shutdown.
pub fn spawn_rejoin(
    raft: RaftNode,
    peer: String,
    mut req: pb::JoinRequest,
    shutdown: ShutdownHandle,
    auth: Arc<Auth>,
) {
    let me = raft.node_id;
    // Never an add: a leader that no longer lists this node refuses it (it
    // was removed) instead of adding it back.
    req.rejoin = true;
    tokio::spawn(async move {
        let started = Instant::now();
        let mut warned = false;
        loop {
            tokio::select! {
                _ = shutdown.wait() => return,
                _ = tokio::time::sleep(REJOIN_INTERVAL) => {}
            }
            let m = raft.metrics();
            let mem = m.membership_config.membership();
            if mem.voter_ids().any(|v| v == me) {
                tracing::info!("promoted to voter");
                return;
            }
            if mem.get_node(&me).is_none() {
                // Not a member (yet): the leader's first AppendEntries
                // has not arrived.
                if !warned && started.elapsed() >= NOT_A_MEMBER_WARNING {
                    warned = true;
                    tracing::warn!(
                        node_id = me,
                        "this node has a cluster id but is still not a member of the cluster \
                         as far as it knows: no leader sends it anything. If `cluster members` \
                         on another node does not list it, clear its data directory and join it \
                         again"
                    );
                }
                continue;
            }
            let target = raft.leader().addr.unwrap_or_else(|| peer.clone());
            let r = tokio::time::timeout(ATTEMPT_TIMEOUT, async {
                admin(&target, Duration::from_secs(5), &auth)
                    .await?
                    .join(req.clone())
                    .await
            })
            .await;
            match r {
                Ok(Ok(_)) => {}
                Ok(Err(st)) => match classify(&target, &st) {
                    Next::Retry(_) => {
                        tracing::debug!(%target, error = %st.message(), "re-join; retrying")
                    }
                    // A refusal (removed, a member at another address,
                    // other extractors): asking again changes nothing.
                    Next::Fail(e) => {
                        tracing::warn!(
                            %target,
                            error = %e,
                            "the leader refused this node's --auto-promote re-join; not asking \
                             again (re-add it with `cluster add-learner` if it was removed)"
                        );
                        return;
                    }
                },
                Err(_) => tracing::debug!(%target, "re-join timed out"),
            }
        }
    });
}

/// Whether `raft` is a learner (a member that is not a voter).
pub fn is_learner(raft: &RaftNode) -> bool {
    let m = raft.metrics();
    let mem = m.membership_config.membership();
    mem.get_node(&raft.node_id).is_some() && !mem.voter_ids().any(|v| v == raft.node_id)
}

// ---------------------------------------------------------------------------
// `--bootstrap-or-join` (ADR 0004 D10).

/// What ordinal 0 found among its siblings ([`discover`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Discovery {
    /// No sibling reported a cluster id: bootstrap.
    NoCluster,
    /// `via` answered `cluster_id`; its membership is `members`.
    Cluster {
        cluster_id: String,
        via: String,
        members: Vec<pb::Member>,
    },
}

/// How long one sibling probe (connect + `Status`) may take.
const PROBE_ATTEMPT: Duration = Duration::from_secs(2);
/// The connect timeout inside a call that is itself limited to
/// [`PROBE_ATTEMPT`]: longer, so a hung member is always reported as "did
/// not answer", never as a connect timeout.
const CALL_CONNECT: Duration = Duration::from_secs(4);
/// How long a name lookup may take before it is unknown rather than
/// unfinished ([`Probe::LookingUp`]). A missing name can take long: Windows
/// needed up to 9.7 s for one without a dot.
const LOOKUP_LIMIT: Duration = Duration::from_secs(15);
/// Pause between probe rounds.
const PROBE_ROUND: Duration = Duration::from_millis(200);

/// What one probe of a member's address found.
#[derive(Debug, Clone)]
enum Probe {
    /// It answered `Status`.
    Answered(Box<pb::StatusResponse>),
    /// Clearly nothing there: no such name, or the connection was refused.
    Unreachable,
    /// Nothing answered the TCP handshake within [`PROBE_ATTEMPT`]. An
    /// address that only ever does this counts as unreachable; after a
    /// [`Probe::Unknown`] or [`Probe::Running`] it does not, since a hung
    /// process also stops answering handshakes once its accept queue is full.
    TimedOut,
    /// The name lookup is still running and goes on in the next probe: no
    /// news, what earlier probes found stands.
    LookingUp,
    /// Nothing is known about it, and why: this machine could not ask (out
    /// of ports or files, no route, a failed name lookup, ...).
    Unknown(String),
    /// It accepted a TCP connection but `Status` failed or was not answered
    /// (how is in the text). So something runs there: a later refused
    /// connection only says that it stopped, not that it is no member, and
    /// it may be back in a moment. Only its answer ends this doubt.
    Running(String),
}

/// What a failed TCP connect says about the other side.
fn connect_failure(e: &std::io::Error) -> Probe {
    match e.kind() {
        std::io::ErrorKind::ConnectionRefused => Probe::Unreachable,
        std::io::ErrorKind::TimedOut => Probe::TimedOut,
        _ => Probe::Unknown(format!("it could not be asked: {e}")),
    }
}

/// What a failed name lookup says: only the resolver's answer that the name
/// does not exist means that nothing is there. A resolver that did not
/// answer, or a failure of this machine, does not. Neither does "the name
/// has no address" of glibc and Windows (`WSANO_DATA`): glibc also says so
/// when the IPv4 question failed and the IPv6 one had no data. (musl
/// reports that failure as such, so its text for it is listed.)
///
/// On Windows std gives the resolver's code (`WSAHOST_NOT_FOUND`).
/// Elsewhere it gives the resolver's text (glibc, musl, macOS), or an OS
/// error code when a system call failed; a text not listed here is
/// unknown, the safe side.
fn lookup_failure(e: &std::io::Error) -> Probe {
    let text = e.to_string();
    let no_such_name = if cfg!(windows) {
        e.raw_os_error() == Some(11001)
    } else {
        e.raw_os_error().is_none()
            && [
                "Name or service not known",
                "Name does not resolve",
                "Name has no usable address",
                "nodename nor servname provided",
            ]
            .iter()
            .any(|t| text.contains(t))
    };
    if no_such_name {
        Probe::Unreachable
    } else {
        Probe::Unknown(format!("its name could not be looked up: {text}"))
    }
}

type Resolved = std::io::Result<Vec<std::net::SocketAddr>>;

/// The name lookups that are running. One that takes longer than a probe
/// goes on in the next probe of the same name, instead of being started
/// again and never finishing.
struct Lookups {
    /// How long one probe waits.
    wait: Duration,
    /// [`LOOKUP_LIMIT`].
    limit: Duration,
    running: std::sync::Mutex<
        std::collections::HashMap<String, (Instant, tokio::task::JoinHandle<Resolved>)>,
    >,
}

impl Lookups {
    fn new(wait: Duration, limit: Duration) -> Arc<Self> {
        Arc::new(Self {
            wait,
            limit,
            running: Default::default(),
        })
    }

    /// The addresses of `name`, or what it means that there are none (yet).
    async fn resolve<F>(
        &self,
        name: &str,
        start: impl FnOnce() -> F,
    ) -> Result<Vec<std::net::SocketAddr>, Probe>
    where
        F: std::future::Future<Output = Resolved> + Send + 'static,
    {
        let running = self.running.lock().expect("lookups").remove(name);
        let (since, mut task) = running.unwrap_or_else(|| (Instant::now(), tokio::spawn(start())));
        match tokio::time::timeout(self.wait, &mut task).await {
            Ok(Ok(Ok(addrs))) => Ok(addrs),
            Ok(Ok(Err(e))) => Err(lookup_failure(&e)),
            Ok(Err(e)) => Err(Probe::Unknown(format!("its name lookup failed: {e}"))),
            Err(_) => {
                let took = since.elapsed();
                let mut running = self.running.lock().expect("lookups");
                running.insert(name.to_string(), (since, task));
                Err(if took < self.limit {
                    Probe::LookingUp
                } else {
                    Probe::Unknown(format!(
                        "its name lookup did not finish within {:?}",
                        self.limit
                    ))
                })
            }
        }
    }
}

/// Whether a connect failed because this machine has no network of the
/// address's family (no IPv6, say): the network is unreachable, or the
/// system does not have the family at all.
fn no_network(e: &std::io::Error) -> bool {
    // EAFNOSUPPORT, for which std has no kind.
    let no_family = if cfg!(windows) {
        10047
    } else if cfg!(target_vendor = "apple") {
        47
    } else {
        97
    };
    e.kind() == std::io::ErrorKind::NetworkUnreachable || e.raw_os_error() == Some(no_family)
}

/// The plain TCP connection to a member at `addrs`: `None` once one of them
/// accepts, else what the failures say (one unknown among them makes the
/// whole unknown, else one timeout makes it a timeout).
///
/// A family this machine has no network for ([`no_network`] for each of its
/// addresses) is left out when an address of the other family was refused:
/// a name with an IPv4 and an IPv6 address, on a machine without IPv6. So a
/// member that listens only on IPv6 counts as down while this machine has
/// lost its IPv6 network and the IPv4 address is refused.
async fn probe_tcp<C>(
    addrs: Vec<std::net::SocketAddr>,
    connect: impl Fn(std::net::SocketAddr) -> C,
) -> Option<Probe>
where
    C: std::future::Future<Output = std::io::Result<()>>,
{
    // Per address: its family, whether there is no network for it, and what
    // its failure says.
    let mut failures: Vec<(bool, bool, Probe)> = Vec::new();
    for a in addrs {
        failures.push(
            match tokio::time::timeout(PROBE_ATTEMPT, connect(a)).await {
                Ok(Ok(())) => return None,
                Ok(Err(e)) => (a.is_ipv6(), no_network(&e), connect_failure(&e)),
                Err(_) => (a.is_ipv6(), false, Probe::TimedOut),
            },
        );
    }
    for v6 in [false, true] {
        let no_network = failures.iter().all(|(f, none, _)| *f != v6 || *none);
        let other_refused = failures
            .iter()
            .any(|(f, _, p)| *f != v6 && matches!(p, Probe::Unreachable));
        if no_network && other_refused {
            failures.retain(|(f, _, _)| *f != v6);
        }
    }
    let mut failed = Probe::Unreachable;
    for (_, _, this) in failures {
        match this {
            Probe::Unknown(_) => failed = this,
            Probe::TimedOut if !matches!(failed, Probe::Unknown(_)) => failed = this,
            _ => {}
        }
    }
    Some(failed)
}

/// A failed call to a member that accepted a TCP connection, for a message.
/// One about credentials or TLS says what to do, since the message may go on
/// to `--force-bootstrap`, which is not the way out then.
fn call_failure(st: &tonic::Status) -> String {
    let what = format!("{:?}: {}", st.code(), st.message());
    match WireError::from(st) {
        WireError::Store(
            StoreError::Unauthenticated(_)
            | StoreError::PermissionDenied { .. }
            | StoreError::Tls(_),
        ) => format!(
            "{what}; a member is running there: correct this node's cluster secret or \
             certificates first"
        ),
        _ => what,
    }
}

async fn probe(addr: &str, auth: &Arc<Auth>, lookups: &Lookups) -> Probe {
    // First the plain TCP connection, which separates "nothing there" from
    // "there but silent" (a process that accepts and never answers).
    let host_port = addr.split_once("://").map_or(addr, |(_, rest)| rest);
    let host_port = host_port.trim_end_matches('/');
    let name = host_port.to_string();
    let lookup = || async move { Ok(tokio::net::lookup_host(name).await?.collect()) };
    let addrs = match lookups.resolve(host_port, lookup).await {
        Ok(addrs) => addrs,
        Err(p) => return p,
    };
    let failed = probe_tcp(addrs, |a| async move {
        tokio::net::TcpStream::connect(a).await.map(drop)
    })
    .await;
    if let Some(failed) = failed {
        return failed;
    }
    let asked = tokio::time::timeout(PROBE_ATTEMPT, async {
        admin(addr, CALL_CONNECT, auth)
            .await?
            .status(pb::StatusRequest {})
            .await
            .map(tonic::Response::into_inner)
    })
    .await;
    match asked {
        Ok(Ok(st)) => Probe::Answered(Box::new(st)),
        Ok(Err(e)) => Probe::Running(format!(
            "it accepted a TCP connection but Status failed ({})",
            call_failure(&e)
        )),
        Err(_) => Probe::Running(format!(
            "it accepted a TCP connection but did not answer Status within {PROBE_ATTEMPT:?}"
        )),
    }
}

/// `Admin.Members` of `via`, one attempt.
async fn list_members(via: &str, auth: &Arc<Auth>) -> Result<Vec<pb::Member>, String> {
    let asked = tokio::time::timeout(PROBE_ATTEMPT, async {
        admin(via, CALL_CONNECT, auth)
            .await?
            .members(pb::MembersRequest {})
            .await
            .map(tonic::Response::into_inner)
    })
    .await;
    match asked {
        Ok(Ok(r)) => Ok(r.members),
        Ok(Err(e)) => Err(call_failure(&e)),
        Err(_) => Err(format!("no answer within {PROBE_ATTEMPT:?}")),
    }
}

/// Ask `siblings` (`Admin.Status`, in rounds, until `timeout`) whether a
/// cluster exists. Returns as soon as one reports a cluster id and lists
/// its members, or once every sibling answered that it has none (a first
/// deployment: they wait to join ordinal 0). At the deadline:
///
/// * the name lookup of a sibling is still running: it is waited for, up to
///   [`LOOKUP_LIMIT`], and decides; what was found before it started is too
///   old to bootstrap on;
/// * a sibling reported a cluster but none listed the members: refused;
/// * a sibling accepted a connection and never answered `Status`, whatever
///   later probes found: refused, since it may be a live member;
/// * the probe of a sibling failed without saying whether it is there (an
///   error of this machine), and no later probe was refused or found no such
///   name: refused, for the same reason;
/// * otherwise (nothing but "no such name", refused connections and connect
///   timeouts from every sibling that did not answer)
///   [`Discovery::NoCluster`].
///
/// Siblings reporting two different cluster ids are refused.
pub async fn discover(
    siblings: &[String],
    timeout: Duration,
    auth: &Arc<Auth>,
) -> Result<Discovery, StoreError> {
    let (a, b) = (Arc::clone(auth), Arc::clone(auth));
    let lookups = Lookups::new(PROBE_ATTEMPT, LOOKUP_LIMIT);
    discover_with(
        siblings,
        timeout,
        LOOKUP_LIMIT,
        move |addr: String| {
            let (auth, lookups) = (Arc::clone(&a), Arc::clone(&lookups));
            async move { probe(&addr, &auth, &lookups).await }
        },
        move |via: String| {
            let auth = Arc::clone(&b);
            async move { list_members(&via, &auth).await }
        },
    )
    .await
}

/// [`discover`] with these probes (scripted in the tests), waiting at most
/// `lookup_limit` longer for a name lookup.
async fn discover_with<P, M>(
    siblings: &[String],
    timeout: Duration,
    lookup_limit: Duration,
    probe: impl Fn(String) -> P,
    list_members: impl Fn(String) -> M,
) -> Result<Discovery, StoreError>
where
    P: std::future::Future<Output = Probe> + Send + 'static,
    M: std::future::Future<Output = Result<Vec<pb::Member>, String>>,
{
    let deadline = Instant::now() + timeout;
    let mut empty: std::collections::BTreeSet<String> = Default::default();
    // Siblings that may be live members, with the latest reason, and those
    // among them that accepted a connection. Only an answer (below) takes
    // one of the latter out again; for the others a refused connection or
    // "no such name" does too, but not a timeout.
    let mut suspect: std::collections::BTreeMap<String, String> = Default::default();
    let mut running: std::collections::BTreeSet<String> = Default::default();
    // Siblings whose name lookup is running. Once past the deadline
    // (`waiting`) only those that were running then: a later one of a
    // sibling that gave its result must not prolong the wait.
    let mut looking: std::collections::BTreeSet<String> = Default::default();
    let mut waiting = false;
    // The cluster id each sibling reported, in any round: from the first
    // one on, this node never bootstraps.
    let mut clusters: std::collections::BTreeMap<String, String> = Default::default();
    loop {
        let round: Vec<_> = siblings
            .iter()
            .map(|s| (s.clone(), tokio::spawn(probe(s.clone()))))
            .collect();
        let mut found: Vec<String> = Vec::new();
        for (addr, task) in round {
            let result = task
                .await
                .unwrap_or_else(|e| Probe::Unknown(format!("the probe failed: {e}")));
            if matches!(result, Probe::LookingUp) {
                if !waiting {
                    looking.insert(addr);
                }
                continue;
            }
            looking.remove(&addr);
            match result {
                Probe::Answered(st) => {
                    if st.cluster_id.is_empty() {
                        empty.insert(addr);
                    } else {
                        clusters.insert(addr.clone(), st.cluster_id);
                        found.push(addr);
                    }
                }
                Probe::Unreachable => {
                    if !running.contains(&addr) {
                        suspect.remove(&addr);
                    }
                }
                Probe::TimedOut | Probe::LookingUp => {}
                Probe::Unknown(why) => {
                    suspect.insert(addr, why);
                }
                Probe::Running(why) => {
                    running.insert(addr.clone());
                    suspect.insert(addr, why);
                }
            }
        }
        if let Some((via, cluster_id)) = clusters.first_key_value() {
            if let Some((other, id2)) = clusters.iter().find(|(_, c)| *c != cluster_id) {
                return Err(StoreError::Rejected(format!(
                    "--bootstrap-or-join: the other members disagree: {via} is in cluster \
                     {cluster_id} but {other} is in cluster {id2}; refusing to bootstrap or \
                     join until that is resolved"
                )));
            }
            let mut last = format!("{via} no longer answers");
            for via in found {
                match list_members(via.clone()).await {
                    Ok(members) => {
                        return Ok(Discovery::Cluster {
                            cluster_id: cluster_id.clone(),
                            via,
                            members,
                        })
                    }
                    Err(e) => last = format!("{via}: {e}"),
                }
            }
            if Instant::now() >= deadline {
                let known: Vec<&String> = clusters.keys().collect();
                return Err(StoreError::Rejected(format!(
                    "--bootstrap-or-join: {known:?} reported cluster {cluster_id}, but no member \
                     listed the cluster's members within {timeout:?}; last error: {last}. This \
                     node neither bootstraps nor joins; start it again once they answer"
                )));
            }
            tracing::debug!(error = %last, "--bootstrap-or-join: listing the members; retrying");
        } else if siblings.iter().all(|s| empty.contains(s)) {
            return Ok(Discovery::NoCluster);
        } else if Instant::now() >= deadline
            && Instant::now() < deadline + lookup_limit
            && looking
                .iter()
                .any(|s| !empty.contains(s) && !running.contains(s))
        {
            waiting = true;
        } else if Instant::now() >= deadline {
            // A sibling that is there but does not answer may be a live
            // member of a cluster (overloaded, partitioned), and so may one
            // this node could not ask: bootstrapping next to it would
            // create a second, empty cluster that reports ready. Refuse;
            // `--force-bootstrap` is the escape hatch.
            for s in looking {
                suspect
                    .entry(s)
                    .or_insert_with(|| "its name lookup did not finish in time".into());
            }
            suspect.retain(|s, _| !empty.contains(s));
            if !suspect.is_empty() {
                let why: Vec<String> = suspect
                    .iter()
                    .map(|(s, why)| format!("{s}: {why}"))
                    .collect();
                return Err(StoreError::Rejected(format!(
                    "--bootstrap-or-join: could not find out within {timeout:?} whether a \
                     cluster exists. {}. One of them may be a live member of an existing \
                     cluster, so this node neither bootstraps nor joins. \
                     Retry once they answer, or pass --force-bootstrap if every other \
                     member is known to be gone",
                    why.join("; ")
                )));
            }
            let down: Vec<&str> = siblings
                .iter()
                .map(String::as_str)
                .filter(|s| !empty.contains(*s))
                .collect();
            tracing::warn!(
                ?down,
                ?timeout,
                "--bootstrap-or-join: these members could not be reached (no such name, \
                 connection refused or connect timeout); none that answered is in a cluster, so \
                 this node bootstraps one"
            );
            return Ok(Discovery::NoCluster);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        tokio::time::sleep(if left.is_zero() {
            PROBE_ROUND
        } else {
            PROBE_ROUND.min(left)
        })
        .await;
    }
}

/// What is at the address the cluster records for this node's lost
/// incarnation ([`lost_incarnation`]).
#[derive(Debug)]
enum Incarnation {
    /// Nothing that is in a cluster: it is lost and may be removed.
    Lost,
    /// A live node of a cluster.
    Live(Box<pb::StatusResponse>),
    /// Not known within the timeout, with the last reason.
    Unclear(String),
}

/// Ask the recorded address until the answer is clear, for `timeout` (the
/// probe running then is finished, and there are always two).
/// "Lost" takes an answer without a cluster id, or two probes in a row that
/// found nothing there; a connect timeout counts for that only while no
/// probe was unknown ([`Probe::TimedOut`]). A refused connection ends that
/// doubt in [`discover`], but not here: here a wrong "nothing there" removes
/// a member of a live cluster, while a needless doubt only refuses a start
/// that can be tried again. After [`Probe::Running`] only an answer counts,
/// as in [`discover`].
///
/// The usual case is a pod back under its own name, which resolves to
/// nothing or to this process, whose port is not open yet: on Linux both
/// probes fail at once, so this waits [`PROBE_ROUND`]. Where a probe times
/// out (the old pod's address is still in the DNS; a refused connection on
/// Windows can also take that long) it waits up to twice [`PROBE_ATTEMPT`]
/// as well.
async fn lost_incarnation<P>(timeout: Duration, probe: impl Fn() -> P) -> Incarnation
where
    P: std::future::Future<Output = Probe>,
{
    let deadline = Instant::now() + timeout;
    let mut suspect: Option<String> = None;
    let mut running = false;
    let mut gone = 0;
    let mut probes = 0;
    loop {
        probes += 1;
        match probe().await {
            Probe::Answered(st) if !st.cluster_id.is_empty() => return Incarnation::Live(st),
            Probe::Answered(_) => return Incarnation::Lost,
            Probe::Unreachable if !running => gone += 1,
            Probe::TimedOut if suspect.is_none() => gone += 1,
            Probe::Unreachable | Probe::TimedOut => gone = 0,
            Probe::LookingUp => {}
            Probe::Unknown(why) => {
                gone = 0;
                suspect = Some(why);
            }
            Probe::Running(why) => {
                gone = 0;
                running = true;
                suspect = Some(why);
            }
        }
        if gone == 2 {
            return Incarnation::Lost;
        }
        // Whatever was found so far: past the deadline this always ends.
        if probes >= 2 && Instant::now() >= deadline {
            return Incarnation::Unclear(
                suspect.unwrap_or_else(|| "its name lookup did not finish in time".into()),
            );
        }
        tokio::time::sleep(PROBE_ROUND).await;
    }
}

/// Resolve [`InitMode::BootstrapOrJoin`](crate::InitMode::BootstrapOrJoin)
/// into the mode this start uses:
///
/// * an ordinal other than 0: [`InitMode::Join`](crate::InitMode::Join)
///   through the named peer (a restart when initialized);
/// * ordinal 0 on an initialized data directory: a restart (as `Join` when
///   it joined its cluster, so a learner is still promoted);
/// * ordinal 0 on an uninitialized one, or one whose first join did not
///   finish ([`unfinished_join`](crate::paths::unfinished_join); such a
///   node never bootstraps): [`discover`] among the siblings.
///   No cluster: bootstrap. A cluster (pod 0 lost its volume): join it
///   through the sibling that answered. If the cluster still lists this
///   node id (it was a voter or a learner), that member is the lost
///   incarnation: it is removed first (a voter that lost its log must not
///   vote again under its id), provided it is recorded at this node's
///   advertised address and clearly nothing that is in a cluster runs
///   there (a live duplicate, or an address that stays silent or cannot be
///   asked for the probe timeout, is refused, never removed); the node then
///   joins as a learner and, with `--auto-promote`, becomes a voter once
///   caught up.
///
/// `node_id` and `advertise` are this node's (`--node-id` /
/// `--node-id-from-hostname`, `--advertise`).
pub async fn resolve_bootstrap_or_join(
    spec: &crate::paths::BootstrapOrJoin,
    data_dir: &std::path::Path,
    node_id: Option<NodeId>,
    advertise: Option<&str>,
    auth: &Arc<Auth>,
) -> Result<crate::InitMode, StoreError> {
    use crate::InitMode;
    if spec.ordinal != 0 {
        return Ok(InitMode::Join(spec.join.clone()));
    }
    let paths = crate::NodePaths::for_data_dir(data_dir);
    let found = match &paths.node_json {
        Some(p) => crate::NodeJson::read(p)?,
        None => None,
    };
    let unfinished = match &found {
        Some(j) => crate::paths::unfinished_join(&paths, j)?,
        None => false,
    };
    let bootstrap = InitMode::Bootstrap { restore: None };
    // There was a cluster to join, and a bootstrap would not happen on this
    // directory anyway: the node would only listen.
    let no_cluster = || {
        if !unfinished {
            return Ok(bootstrap.clone());
        }
        Err(StoreError::Rejected(format!(
            "--bootstrap-or-join: this node did not finish joining a cluster (`{}` holds no \
             data yet), and no other member reports one now. Start it again once they \
             answer. If that cluster is gone for good, clear the data directory and start \
             this node again to create a new one",
            data_dir.display()
        )))
    };
    if let Some(j) = found.filter(|_| !unfinished) {
        // A node that joined restarts as the other ordinals do, so one that
        // stopped while still a learner asks again to be promoted.
        return Ok(match spec.siblings.first() {
            Some(peer) if j.cluster_id.is_some() && !j.bootstrapped => {
                InitMode::Join(crate::JoinSpec {
                    peer: peer.clone(),
                    ..spec.join.clone()
                })
            }
            _ => bootstrap,
        });
    }
    if spec.force_bootstrap || spec.siblings.is_empty() {
        if spec.force_bootstrap {
            tracing::warn!("--force-bootstrap: not asking the other members for a cluster");
        }
        return no_cluster();
    }
    tracing::info!(siblings = ?spec.siblings, "--bootstrap-or-join: ordinal 0 without a cluster yet; asking the other members whether one exists");
    let (cluster_id, via, members) =
        match discover(&spec.siblings, spec.probe_timeout, auth).await? {
            Discovery::NoCluster => return no_cluster(),
            Discovery::Cluster {
                cluster_id,
                via,
                members,
            } => (cluster_id, via, members),
        };
    let me = node_id.ok_or_else(|| {
        StoreError::Rejected(
            "--bootstrap-or-join needs a node id (--node-id or --node-id-from-hostname)".into(),
        )
    })?;
    tracing::warn!(
        %cluster_id,
        %via,
        node_id = me,
        "--bootstrap-or-join: a cluster already exists (this pod lost its data directory); \
         joining it instead of bootstrapping a new one"
    );
    if let Some(m) = members.iter().find(|m| m.node_id == me) {
        let token = if auth.enabled() {
            " --token-file <file>"
        } else {
            ""
        };
        let recovery = format!(
            "remove the old member (`memory-graph --server {via}{token} cluster remove {me} --force`) \
             and start this node again, or pass --force-bootstrap to create a new cluster (its \
             data would be separate from cluster {cluster_id})"
        );
        match advertise {
            Some(a) if a == m.addr => {}
            Some(a) => {
                return Err(StoreError::Rejected(format!(
                    "--bootstrap-or-join: cluster {cluster_id} lists node {me} at {}, not at this \
                     node's address {a}; refusing to replace it. To recover: {recovery}",
                    m.addr
                )))
            }
            None => {
                return Err(StoreError::Rejected(format!(
                    "--bootstrap-or-join: cluster {cluster_id} lists node {me} at {}; without \
                     --advertise this node cannot tell whether that is its lost incarnation. \
                     Pass --advertise, or to recover: {recovery}",
                    m.addr
                )))
            }
        }
        // Same address: is anything alive there? This node does not serve
        // yet, so an answer carrying a cluster id is a live incarnation (a
        // duplicate pod, a stale process), never the lost one: removing it
        // would remove a healthy member. So would removing one that is only
        // slow, or that this node could not ask.
        let lookups = Lookups::new(PROBE_ATTEMPT, LOOKUP_LIMIT);
        let ask = || probe(&m.addr, auth, &lookups);
        match lost_incarnation(spec.probe_timeout, ask).await {
            Incarnation::Lost => {}
            Incarnation::Live(st) => {
                return Err(StoreError::Rejected(format!(
                    "--bootstrap-or-join: cluster {cluster_id} lists node {me} at {}, and a live \
                     node {} of cluster {} answers there; that is not a lost incarnation, so it \
                     is not removed. Stop the other process (or give this one another node id \
                     or address), or to recover: {recovery}",
                    m.addr, st.node_id, st.cluster_id
                )))
            }
            Incarnation::Unclear(why) => {
                return Err(StoreError::Rejected(format!(
                    "--bootstrap-or-join: cluster {cluster_id} lists node {me} at {}, and this \
                     node could not tell within {:?} whether that member is still running: \
                     {why}. It may be live, so it is not removed. Start this node again \
                     once that address answers or is closed, or, if the old member is known to \
                     be gone, to recover: {recovery}",
                    m.addr, spec.probe_timeout
                )))
            }
        }
        if m.role == "voter" && !spec.join.auto_promote {
            tracing::warn!(
                node_id = me,
                "--bootstrap-or-join: removing a voter without --auto-promote; the cluster runs \
                 with one voter fewer until this node is promoted again (`cluster promote <node_id>`)"
            );
        }
        tracing::warn!(
            node_id = me,
            role = %m.role,
            "--bootstrap-or-join: removing this node's lost incarnation from the cluster before \
             joining again"
        );
        remove_lost_self(&via, me, spec.join.timeout, auth)
            .await
            .map_err(|e| {
                StoreError::Rejected(format!(
                    "--bootstrap-or-join: node {me} lost its data directory and is still a \
                     member of cluster {cluster_id}; removing the old member failed: {e}. To \
                     recover: {recovery}"
                ))
            })?;
    }
    let mut join = spec.join.clone();
    join.peer = via;
    Ok(InitMode::Join(join))
}

/// `Admin.Remove` of `id` through `peer` (forwarded to the leader), with
/// `force` (3 voters to 2: the node is back as a voter once it caught up),
/// retrying while no leader answers, or the leader refuses transiently,
/// until `timeout`. Public only for the membership tests.
#[doc(hidden)]
pub async fn remove_lost_self(
    peer: &str,
    id: NodeId,
    timeout: Duration,
    auth: &Arc<Auth>,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let mut target = peer.to_string();
    let mut delay = Duration::from_millis(100);
    loop {
        // Each attempt is capped by the time left (issue #320), so a hung
        // attempt never runs past the caller's deadline.
        let per_attempt = ATTEMPT_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()));
        let attempt = tokio::time::timeout(per_attempt, async {
            // A node-originated membership change. With auth on it is
            // marked forwarded, so the cluster secret carries the `write`
            // role (ADR 0012 D3), and a non-leader answers `NotLeader`,
            // which is followed once (`next_target`: the hint may name the
            // lost node itself, which is this node and does not serve yet,
            // so an unreachable hint falls back to `peer`). The identity is
            // this node's own id (issue #301): the lost incarnation is
            // removed by its successor, and the leader logs that id. With
            // auth off the peer forwards it, as before.
            let headers = NodeHeaders {
                auth: Arc::clone(auth),
                forwarded_by: auth.enabled().then_some(id),
            };
            admin_with(&target, Duration::from_secs(5), headers)
                .await?
                .remove(pb::RemoveRequest {
                    node_id: id,
                    force: true,
                })
                .await
        })
        .await;
        let last = match attempt {
            Ok(Ok(_)) => return Ok(()),
            Ok(Err(st)) => {
                // Removed meanwhile (a retry after a lost answer): done.
                if st.message().contains(&format!("node {id} is not a member")) {
                    return Ok(());
                }
                match classify(&target, &st) {
                    Next::Fail(e) => {
                        // The quorum check refuses transiently while the
                        // other members still settle (a typed flag, issue
                        // #225); retry that too. The text match covers a
                        // leader one release older (no flag yet) in a
                        // mixed-version cluster: drop it after one release.
                        if !graph_proto::error::is_transient_rejection(&st)
                            && !st
                                .message()
                                .contains(crate::services::admin::QUORUM_REFUSAL)
                        {
                            return Err(e.to_string());
                        }
                        st.message().to_string()
                    }
                    Next::Retry(next) => {
                        // A hint naming the lost node (this node, by id)
                        // is never followed: its address is this process,
                        // which may hold the port without answering yet.
                        let names_me = matches!(
                            WireError::from(&st),
                            WireError::NotLeader { leader_id: Some(l), .. } if l == id
                        );
                        target = next_target(peer, &target, next, names_me);
                        st.message().to_string()
                    }
                }
            }
            Err(_) => {
                target = peer.to_string();
                format!("no answer within {per_attempt:?}")
            }
        };
        if Instant::now() + delay > deadline {
            return Err(format!(
                "no leader removed it within {timeout:?}; last error: {last}"
            ));
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(2));
    }
}

/// Where [`remove_lost_self`] sends its next attempt (issue #301): a new
/// leader hint is followed once, and anything else (the hinted address is
/// unreachable, or answers `NoLeader`) goes back to `peer`. A hint that
/// names the lost node itself (`names_me`) is never followed: a peer that
/// has not yet noticed the lost leader is gone still names it, and that
/// address is this very process, which does not answer yet (it may hold
/// the port, so a call there hangs rather than failing). Following it,
/// every retry went there until the timeout while the peer had long since
/// elected a new leader.
#[doc(hidden)]
pub fn next_target(peer: &str, current: &str, hint: String, names_me: bool) -> String {
    if !names_me && hint != current {
        hint
    } else {
        peer.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Results handed out in order; the last one repeats.
    struct Script<T>(Mutex<Vec<T>>);

    impl<T: Clone> Script<T> {
        fn new(mut results: Vec<T>) -> Self {
            results.reverse();
            Self(Mutex::new(results))
        }

        fn next(&self) -> T {
            let mut left = self.0.lock().unwrap();
            if left.len() > 1 {
                left.pop().unwrap()
            } else {
                left[0].clone()
            }
        }
    }

    fn answered(cluster_id: &str) -> Probe {
        Probe::Answered(Box::new(pb::StatusResponse {
            cluster_id: cluster_id.into(),
            ..Default::default()
        }))
    }

    fn unknown() -> Probe {
        connect_failure(&std::io::ErrorKind::AddrInUse.into())
    }

    fn silent() -> Probe {
        Probe::Running("silent".into())
    }

    /// Alternating, for longer than [`SHORT`], and ending with `last`.
    fn alternating(a: Probe, last: Probe) -> Vec<Probe> {
        std::iter::repeat_n([a, last], 20).flatten().collect()
    }

    /// Long enough for several rounds of scripted probes.
    const SHORT: Duration = Duration::from_secs(1);

    type Listed = Result<Vec<pb::Member>, String>;

    async fn run(
        probes: Vec<(&str, Vec<Probe>)>,
        members: Vec<Listed>,
    ) -> Result<Discovery, StoreError> {
        run_with(Duration::from_millis(300), probes, members).await
    }

    /// [`run`], waiting `lookup_limit` for a lookup after the deadline.
    async fn run_with(
        lookup_limit: Duration,
        probes: Vec<(&str, Vec<Probe>)>,
        members: Vec<Listed>,
    ) -> Result<Discovery, StoreError> {
        let siblings: Vec<String> = probes.iter().map(|(s, _)| s.to_string()).collect();
        let probes: HashMap<String, Script<Probe>> = probes
            .into_iter()
            .map(|(s, p)| (s.to_string(), Script::new(p)))
            .collect();
        let members = Script::new(members);
        ends(discover_with(
            &siblings,
            SHORT,
            lookup_limit,
            |s| std::future::ready(probes[&s].next()),
            |_| std::future::ready(members.next()),
        ))
        .await
    }

    /// [`lost_incarnation`] with these probes, for [`SHORT`].
    async fn ask(script: Vec<Probe>) -> Incarnation {
        let script = Script::new(script);
        ends(lost_incarnation(SHORT, || {
            std::future::ready(script.next())
        }))
        .await
    }

    /// A loop that runs past its deadline fails its test, not hangs it.
    async fn ends<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(30), f)
            .await
            .expect("still asking long after the deadline")
    }

    #[test]
    fn only_a_refused_or_timed_out_connect_means_nothing_is_there() {
        use std::io::{Error, ErrorKind};
        let refused = connect_failure(&ErrorKind::ConnectionRefused.into());
        assert!(matches!(refused, Probe::Unreachable));
        let timed_out = connect_failure(&ErrorKind::TimedOut.into());
        assert!(matches!(timed_out, Probe::TimedOut));
        // WSAEADDRINUSE, WSAENOBUFS, WSAEMFILE; EADDRNOTAVAIL (no free
        // ports), EMFILE, ENFILE.
        #[cfg(windows)]
        let local = [10048, 10055, 10024];
        #[cfg(not(windows))]
        let local = [99, 24, 23];
        for code in local {
            let e = Error::from_raw_os_error(code);
            assert!(matches!(connect_failure(&e), Probe::Unknown(_)), "{e}");
        }
        for k in [ErrorKind::HostUnreachable, ErrorKind::NetworkUnreachable] {
            assert!(matches!(connect_failure(&k.into()), Probe::Unknown(_)));
        }
    }

    /// Only the refusal while the snapshot is built is asked again: not the
    /// same text without the flag, nor another refusal with it.
    #[test]
    fn only_the_wait_for_the_snapshot_is_asked_again() {
        use crate::services::admin::{NEW_MEMBER_SNAPSHOT, QUORUM_REFUSAL};
        use graph_proto::error::transient_rejection;
        let msg = format!("node 1 is still building {NEW_MEMBER_SNAPSHOT}; try again");
        let now = transient_rejection(msg.clone());
        assert!(matches!(classify("a:1", &now), Next::Retry(to) if to == "a:1"));
        let never = crate::services::status(StoreError::Rejected(msg));
        assert_eq!(now.code(), never.code());
        let other = transient_rejection(format!("removing node 2 {QUORUM_REFUSAL}"));
        for st in [never, other] {
            assert!(matches!(classify("a:1", &st), Next::Fail(_)), "{st:?}");
        }
    }

    /// The errors std really returns for each resolver (seen on Windows,
    /// musl and glibc; macOS from its `gai_strerror`).
    #[test]
    fn only_a_name_that_does_not_exist_is_unreachable() {
        use std::io::Error;
        #[cfg(windows)]
        let (none, local) = (
            [11001].map(Error::from_raw_os_error),
            // WSATRY_AGAIN, WSANO_RECOVERY, WSANO_DATA, WSAEMFILE.
            [11002, 11003, 11004, 10024].map(Error::from_raw_os_error),
        );
        #[cfg(not(windows))]
        let (none, local) = {
            let gai = |t: &str| Error::other(format!("failed to lookup address information: {t}"));
            (
                [
                    gai("Name or service not known"),
                    gai("Name does not resolve"),
                    gai("Name has no usable address"),
                    gai("nodename nor servname provided, or not known"),
                ],
                [
                    gai("Temporary failure in name resolution"),
                    gai("Try again"),
                    // glibc: also when A failed and AAAA has no data.
                    gai("No address associated with hostname"),
                    Error::from_raw_os_error(24),
                ],
            )
        };
        for e in none {
            assert!(matches!(lookup_failure(&e), Probe::Unreachable), "{e}");
        }
        for e in local {
            assert!(matches!(lookup_failure(&e), Probe::Unknown(_)), "{e}");
        }
    }

    /// The text (or code) this machine's resolver really gives for a name
    /// that does not exist (`.invalid` never does).
    #[tokio::test]
    #[ignore = "asks the machine's DNS server; run it when porting to another libc"]
    async fn a_missing_name_is_unreachable_on_this_machine() {
        let e = tokio::net::lookup_host("no-such-name.invalid:1").await;
        let e = e.err().expect("no such name");
        assert!(matches!(lookup_failure(&e), Probe::Unreachable), "{e}");
    }

    /// Lookups that a probe gives 20 ms, unknown after 300 ms.
    fn quick_lookups() -> Arc<Lookups> {
        Lookups::new(Duration::from_millis(20), Duration::from_millis(300))
    }

    /// A lookup that says "no such name" after `took`, or never ends.
    async fn missing_after(took: Option<Duration>) -> Resolved {
        match took {
            Some(took) => tokio::time::sleep(took).await,
            None => std::future::pending().await,
        }
        #[cfg(windows)]
        return Err(std::io::Error::from_raw_os_error(11001));
        #[cfg(not(windows))]
        Err(std::io::Error::other("Name or service not known"))
    }

    /// [`discover`] and [`lost_incarnation`] for one name whose n-th lookup
    /// takes `script[n]` (the last one repeats).
    async fn look_up(
        script: Vec<Option<Duration>>,
    ) -> (Result<Discovery, StoreError>, Incarnation) {
        let siblings = ["a:1".to_string()];
        let (lookups, left) = (quick_lookups(), Arc::new(Script::new(script.clone())));
        let found = ends(discover_with(
            &siblings,
            SHORT,
            Duration::from_millis(300),
            |s| {
                let (lookups, left) = (Arc::clone(&lookups), Arc::clone(&left));
                async move {
                    let r = lookups.resolve(&s, || missing_after(left.next())).await;
                    r.expect_err("no address")
                }
            },
            |_| std::future::ready(Ok(vec![])),
        ))
        .await;
        let (lookups, left) = (quick_lookups(), Script::new(script));
        let old = ends(lost_incarnation(SHORT, || async {
            let r = lookups.resolve("a:1", || missing_after(left.next())).await;
            r.expect_err("no address")
        }))
        .await;
        (found, old)
    }

    /// A missing name that takes several probes to look up, each time: down.
    #[tokio::test]
    async fn a_slow_lookup_goes_on_in_the_next_probe() {
        let (found, old) = look_up(vec![Some(Duration::from_millis(100))]).await;
        assert_eq!(found.unwrap(), Discovery::NoCluster);
        assert!(matches!(old, Incarnation::Lost), "{old:?}");
    }

    #[tokio::test]
    async fn a_lookup_that_does_not_finish_is_unknown() {
        // From the start, and after one that found no such name.
        for script in [vec![None], vec![Some(Duration::ZERO), None]] {
            let (found, old) = look_up(script.clone()).await;
            let e = found.expect_err("not a bootstrap").to_string();
            // By its own limit, before the deadline.
            assert!(
                e.contains("a:1: its name lookup did not finish within 300ms"),
                "{e}"
            );
            assert!(
                matches!(old, Incarnation::Unclear(_)),
                "{script:?}: {old:?}"
            );
        }
    }

    /// A lookup too slow for the whole search is refused, not taken for down.
    #[tokio::test]
    async fn a_sibling_that_was_never_looked_up_blocks_the_bootstrap() {
        let e = run(vec![("a:1", vec![Probe::LookingUp])], vec![]).await;
        let e = e.unwrap_err().to_string();
        assert!(e.contains("a:1: its name lookup did not finish"), "{e}");
        let r = run(
            vec![("a:1", vec![Probe::LookingUp, Probe::TimedOut])],
            vec![],
        )
        .await;
        assert_eq!(r.unwrap(), Discovery::NoCluster, "a slow name, then down");
    }

    /// "No such name", then a lookup that runs past the deadline: its result
    /// decides, not the old one.
    #[tokio::test]
    async fn a_lookup_running_at_the_deadline_decides() {
        let limit = Duration::from_secs(10);
        // Rounds of 200 ms: still looking well after the deadline.
        let then = |last: Vec<Probe>| {
            let looking = std::iter::repeat_n(Probe::LookingUp, 10);
            let mut script = vec![Probe::Unreachable];
            script.extend(looking);
            script.extend(last);
            vec![("a:1", script), ("b:1", vec![Probe::Unreachable])]
        };
        // It finds the sibling, which is asked.
        let r = run_with(limit, then(vec![answered("c")]), vec![Ok(vec![])]).await;
        assert!(
            matches!(&r, Ok(Discovery::Cluster { via, .. }) if via == "a:1"),
            "{r:?}"
        );
        let r = run_with(limit, then(vec![silent()]), vec![]).await;
        assert!(r.unwrap_err().to_string().contains("a:1: silent"));
        // No such name again: down. Its next slow lookup is not waited for.
        let t = Instant::now();
        let down = then(vec![Probe::Unreachable, Probe::LookingUp]);
        let r = run_with(limit, down, vec![]).await;
        assert_eq!(r.unwrap(), Discovery::NoCluster);
        assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
        // Nor is it while another sibling is still waited for.
        let t = Instant::now();
        let slow = |rounds: usize| {
            let mut script = vec![Probe::LookingUp; rounds];
            script.extend([Probe::Unreachable, Probe::LookingUp]);
            script
        };
        let r = run_with(limit, vec![("a:1", slow(8)), ("b:1", slow(12))], vec![]).await;
        assert_eq!(r.unwrap(), Discovery::NoCluster);
        assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
        // It does not finish within the limit: unknown.
        let r = run(then(vec![Probe::LookingUp]), vec![]).await;
        let e = r.unwrap_err().to_string();
        assert!(e.contains("a:1: its name lookup did not finish"), "{e}");
        assert!(!e.contains("b:1"), "{e}");
        // One that said it has no cluster is not waited for.
        let t = Instant::now();
        let script = vec![answered(""), Probe::LookingUp];
        let down = vec![Probe::Unreachable];
        let r = run_with(limit, vec![("a:1", script), ("b:1", down)], vec![]).await;
        assert_eq!(r.unwrap(), Discovery::NoCluster);
        assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
    }

    /// The same with real lookups: the second one starts before the deadline
    /// and ends after it.
    #[tokio::test]
    async fn a_slow_missing_name_is_down_after_its_last_lookup() {
        let lookups = Lookups::new(Duration::from_millis(20), Duration::from_secs(10));
        let (slow, t) = (Duration::from_millis(700), Instant::now());
        let r = ends(discover_with(
            &["a:1".to_string()],
            SHORT,
            Duration::from_secs(10),
            |s| {
                let lookups = Arc::clone(&lookups);
                async move {
                    let r = lookups.resolve(&s, || missing_after(Some(slow))).await;
                    r.expect_err("no address")
                }
            },
            |_| std::future::ready(Ok(vec![])),
        ))
        .await;
        assert_eq!(r.unwrap(), Discovery::NoCluster);
        assert!(t.elapsed() >= slow * 2, "waited: {:?}", t.elapsed());
        assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
    }

    /// Each sibling has its own lookup: a hanging one does not hold up the
    /// answer of another, whatever their order.
    #[tokio::test]
    async fn a_hanging_lookup_does_not_delay_the_other_siblings() {
        let lookups = quick_lookups();
        let t = Instant::now();
        let r = ends(discover_with(
            &["a:1".to_string(), "b:1".to_string()],
            Duration::from_secs(60),
            LOOKUP_LIMIT,
            |s| {
                let lookups = Arc::clone(&lookups);
                async move {
                    if s == "b:1" {
                        return answered("c");
                    }
                    let r = lookups.resolve(&s, || missing_after(None)).await;
                    r.expect_err("no address")
                }
            },
            |_| std::future::ready(Ok(vec![])),
        ))
        .await;
        assert!(matches!(r, Ok(Discovery::Cluster { via, .. }) if via == "b:1"));
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    }

    /// A sibling that once said it has no cluster does not block, also when
    /// it cannot be asked later.
    #[tokio::test]
    async fn a_sibling_without_a_cluster_is_not_a_suspect() {
        let r = run(
            vec![
                ("a:1", vec![answered(""), unknown()]),
                ("b:1", vec![Probe::Unreachable]),
            ],
            vec![],
        )
        .await;
        assert_eq!(r.unwrap(), Discovery::NoCluster);
    }

    /// A name with several addresses: any that accepts wins, then unknown,
    /// then a timeout, whatever their order.
    #[tokio::test]
    async fn one_unclear_address_makes_the_member_unclear() {
        use std::io::ErrorKind::{AddrInUse, ConnectionRefused, TimedOut};
        let ask = |kinds: Vec<Option<std::io::ErrorKind>>| async move {
            let addrs = (0..kinds.len()).map(|i| ([127, 0, 0, 1], i as u16).into());
            probe_tcp(addrs.collect(), |a| {
                let r = kinds[usize::from(a.port())].map_or(Ok(()), |k| Err(k.into()));
                std::future::ready(r)
            })
            .await
        };
        let (refused, timed_out, unknown) =
            (Some(ConnectionRefused), Some(TimedOut), Some(AddrInUse));
        assert!(ask(vec![refused, unknown, None]).await.is_none());
        for order in [[refused, timed_out], [timed_out, refused]] {
            let p = ask(order.to_vec()).await;
            assert!(matches!(p, Some(Probe::TimedOut)), "{order:?}: {p:?}");
        }
        for order in [
            [timed_out, unknown],
            [unknown, timed_out],
            [unknown, refused],
        ] {
            let p = ask(order.to_vec()).await;
            assert!(matches!(p, Some(Probe::Unknown(_))), "{order:?}: {p:?}");
        }
        let p = ask(vec![refused, refused]).await;
        assert!(matches!(p, Some(Probe::Unreachable)), "{p:?}");
    }

    /// A machine without IPv6 and a name with both kinds of address.
    #[tokio::test]
    async fn a_family_without_a_network_is_left_out_after_a_refusal() {
        use std::io::ErrorKind::{
            AddrInUse, ConnectionRefused, HostUnreachable, NetworkUnreachable, TimedOut,
        };
        // (IPv6 address, how its connect fails; `None`: it accepts).
        type Address = (bool, Option<std::io::ErrorKind>);
        let ask = |addrs: Vec<Address>| async move {
            let list = addrs.iter().enumerate().map(|(i, (v6, _))| {
                let ip: std::net::IpAddr = if *v6 {
                    std::net::Ipv6Addr::LOCALHOST.into()
                } else {
                    std::net::Ipv4Addr::LOCALHOST.into()
                };
                (ip, i as u16).into()
            });
            probe_tcp(list.collect(), |a| {
                let r = addrs[usize::from(a.port())].1;
                std::future::ready(r.map_or(Ok(()), |k| Err(k.into())))
            })
            .await
        };
        let none = (true, Some(NetworkUnreachable));
        let refused = (false, Some(ConnectionRefused));
        for order in [vec![none, refused], vec![refused, none, none]] {
            let p = ask(order.clone()).await;
            assert!(matches!(p, Some(Probe::Unreachable)), "{order:?}: {p:?}");
        }
        // The same the other way round.
        let p = ask(vec![
            (false, Some(NetworkUnreachable)),
            (true, Some(ConnectionRefused)),
        ])
        .await;
        assert!(matches!(p, Some(Probe::Unreachable)), "{p:?}");
        // It never hides an address that accepted or timed out.
        assert!(ask(vec![none, refused, (false, None)]).await.is_none());
        let p = ask(vec![none, refused, (false, Some(TimedOut))]).await;
        assert!(matches!(p, Some(Probe::TimedOut)), "{p:?}");
        for unclear in [
            // Nothing was refused.
            vec![none],
            vec![none, (false, Some(TimedOut))],
            // The family has a network, or the error is another one.
            vec![none, (true, Some(TimedOut)), refused],
            vec![none, (true, Some(ConnectionRefused)), refused],
            vec![(true, Some(HostUnreachable)), refused],
            vec![(true, Some(AddrInUse)), refused],
            // Refused in the same family: there is a network for it.
            vec![(false, Some(NetworkUnreachable)), refused],
        ] {
            let p = ask(unclear.clone()).await;
            assert!(matches!(p, Some(Probe::Unknown(_))), "{unclear:?}: {p:?}");
        }
        // What this system answers for a family it does not have.
        #[cfg(windows)]
        let code = 10047;
        #[cfg(target_vendor = "apple")]
        let code = 47;
        #[cfg(not(any(windows, target_vendor = "apple")))]
        let code = 97;
        assert!(no_network(&std::io::Error::from_raw_os_error(code)));
    }

    #[test]
    fn only_credential_errors_are_told_to_be_corrected() {
        let hint = "correct this node's cluster secret or certificates";
        for e in [
            StoreError::Unauthenticated("no".into()),
            StoreError::Tls("no".into()),
        ] {
            let m = call_failure(&graph_proto::store_error_to_status(&e));
            assert!(m.contains(hint), "{m}");
        }
        let m = call_failure(&tonic::Status::unavailable("this node is starting"));
        assert!(!m.contains(hint) && m.contains("is starting"), "{m}");
    }

    #[tokio::test]
    async fn an_unknown_probe_never_leads_to_a_bootstrap() {
        for (what, script) in [
            ("unknown all the time", vec![unknown()]),
            ("silent, then unknown", vec![silent(), unknown()]),
            ("down, then unknown", vec![Probe::Unreachable, unknown()]),
            ("silent, then timeouts", vec![silent(), Probe::TimedOut]),
            ("silent, then stopped", vec![silent(), Probe::Unreachable]),
            (
                "silent, a local fault, then stopped",
                vec![silent(), unknown(), Probe::Unreachable],
            ),
            (
                "a dead host: timeouts and no route in turn",
                alternating(unknown(), Probe::TimedOut),
            ),
        ] {
            let down = vec![Probe::Unreachable];
            let e = run(vec![("a:1", script), ("b:1", down)], vec![Ok(vec![])])
                .await
                .expect_err(what)
                .to_string();
            assert!(e.contains("neither bootstraps nor joins"), "{what}: {e}");
            assert!(e.contains("a:1") && !e.contains("b:1"), "{what}: {e}");
        }
    }

    /// The latest reason is the one to act on.
    #[tokio::test]
    async fn a_refusal_names_the_latest_reason() {
        let last = Probe::Unknown("the latest".into());
        let e = run(vec![("a:1", vec![silent(), last.clone()])], vec![])
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("a:1: the latest"), "{e}");
        let r = ask(vec![silent(), last]).await;
        assert!(
            matches!(&r, Incarnation::Unclear(w) if w == "the latest"),
            "{r:?}"
        );
    }

    #[tokio::test]
    async fn a_probe_that_panics_is_not_unreachable() {
        let r = ends(discover_with(
            &["a:1".to_string()],
            SHORT,
            LOOKUP_LIMIT,
            |s| async move {
                assert!(s.is_empty(), "a probe that panics");
                Probe::Unreachable
            },
            |_| std::future::ready(Ok(vec![])),
        ))
        .await;
        let e = r.unwrap_err().to_string();
        assert!(e.contains("the probe failed"), "{e}");
    }

    #[tokio::test]
    async fn a_sibling_that_is_down_does_not_block_the_bootstrap() {
        for script in [
            vec![unknown(), Probe::Unreachable],
            vec![unknown(), Probe::Unreachable, Probe::TimedOut],
            vec![Probe::TimedOut],
            // An answer ends every doubt.
            vec![silent(), answered(""), Probe::Unreachable],
        ] {
            let r = run(vec![("a:1", script.clone())], vec![Ok(vec![])]).await;
            assert_eq!(r.unwrap(), Discovery::NoCluster, "{script:?}");
        }
    }

    #[tokio::test]
    async fn listing_the_members_is_retried() {
        let r = run(
            vec![("a:1", vec![answered("c")])],
            vec![Err("local error".into()), Ok(vec![])],
        )
        .await;
        assert!(matches!(r, Ok(Discovery::Cluster { via, .. }) if via == "a:1"));
    }

    #[tokio::test]
    async fn the_next_sibling_is_asked_for_the_members() {
        let siblings = ["a:1".to_string(), "b:1".to_string()];
        let t = Instant::now();
        let r = ends(discover_with(
            &siblings,
            Duration::from_secs(60),
            LOOKUP_LIMIT,
            |_| std::future::ready(answered("c")),
            |via| {
                std::future::ready(if via == "b:1" {
                    Ok(vec![])
                } else {
                    Err("no".into())
                })
            },
        ))
        .await;
        assert!(matches!(r, Ok(Discovery::Cluster { via, .. }) if via == "b:1"));
        assert!(t.elapsed() < Duration::from_secs(30), "in the first round");
    }

    /// Once a cluster was reported, nothing later leads to a bootstrap or
    /// hides that two siblings disagree.
    #[tokio::test]
    async fn a_reported_cluster_is_not_forgotten() {
        let failing = || vec![Err("local error".to_string())];
        let e = run(
            vec![("a:1", vec![answered("c"), Probe::Unreachable])],
            failing(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(e.contains("reported cluster c"), "{e}");
        let e = run(
            vec![
                ("a:1", vec![answered("c"), Probe::Unreachable]),
                ("b:1", vec![silent(), answered("d")]),
            ],
            failing(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(e.contains("disagree"), "{e}");
    }

    #[tokio::test]
    async fn only_a_clearly_unreachable_incarnation_is_lost() {
        for first in [silent(), unknown(), Probe::Unreachable, Probe::TimedOut] {
            let r = ask(vec![first.clone(), answered("c")]).await;
            assert!(matches!(r, Incarnation::Live(_)), "{first:?}: {r:?}");
        }
        for script in [
            vec![unknown()],
            vec![Probe::Unreachable, unknown()],
            vec![silent(), Probe::TimedOut],
            vec![silent(), Probe::Unreachable],
            vec![silent(), unknown(), Probe::Unreachable],
            vec![Probe::TimedOut, silent(), Probe::TimedOut],
            alternating(Probe::Unreachable, unknown()),
            alternating(unknown(), Probe::TimedOut),
        ] {
            let r = ask(script.clone()).await;
            assert!(matches!(r, Incarnation::Unclear(_)), "{script:?}: {r:?}");
        }
        for script in [
            vec![Probe::Unreachable],
            vec![Probe::TimedOut],
            vec![unknown(), Probe::Unreachable],
            vec![silent(), answered("")],
            vec![answered("")],
        ] {
            let r = ask(script.clone()).await;
            assert!(matches!(r, Incarnation::Lost), "{script:?}: {r:?}");
        }
    }

    /// The loop ends at the deadline when every probe answers at once, and
    /// after two probes with a deadline that has already passed, also when
    /// one of them found the address down.
    #[tokio::test]
    async fn asking_ends_at_the_deadline() {
        let t = Instant::now();
        let mut script = alternating(Probe::Unreachable, unknown());
        script.push(Probe::Unreachable);
        script.push(unknown());
        assert!(matches!(ask(script).await, Incarnation::Unclear(_)));
        assert!(t.elapsed() >= SHORT, "ended early: {:?}", t.elapsed());
        for script in [
            vec![unknown()],
            vec![Probe::Unreachable, unknown()],
            vec![unknown(), Probe::Unreachable, unknown()],
        ] {
            let left = Script::new(script.clone());
            let asked = std::cell::Cell::new(0);
            let r = ends(lost_incarnation(Duration::ZERO, || {
                asked.set(asked.get() + 1);
                std::future::ready(left.next())
            }))
            .await;
            assert!(matches!(r, Incarnation::Unclear(_)), "{script:?}: {r:?}");
            assert_eq!(asked.get(), 2, "{script:?}");
        }
    }

    /// Issue #301: a hint is followed once; an unreachable hint (the lost
    /// node's own address) or `NoLeader` there goes back to the peer.
    #[test]
    fn a_hint_is_followed_once_then_the_peer_again() {
        let peer = "10.0.0.2:7000";
        let lost = "10.0.0.1:7000";
        let other = "10.0.0.4:7000";
        let t = next_target(peer, peer, other.into(), false);
        assert_eq!(t, other, "a new hint is followed");
        let t = next_target(peer, &t, t.clone(), false);
        assert_eq!(t, peer, "no new hint there (unreachable): back to the peer");
        assert_eq!(next_target(peer, peer, peer.into(), false), peer);
        assert_eq!(
            next_target(peer, peer, lost.into(), true),
            peer,
            "a hint naming the lost node itself is never followed"
        );
        let leader = "10.0.0.3:7000";
        assert_eq!(next_target(peer, other, leader.into(), false), leader);
    }
}
