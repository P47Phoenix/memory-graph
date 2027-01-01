//! A node in its first `--join` takes no Raft message until a leader has
//! accepted the join. A voter whose data directory was emptied has
//! forgotten what it acknowledged: its vote, or its acknowledgement of
//! entries, could make a leader of a node that lacks a committed write.
mod support;

use graph_client::{ClientConfig, RemoteStore};
use graph_server::paths::BootstrapOrJoin;
use graph_server::raft::log_store::RedbLogStore;
use graph_server::testing::{
    connect, tcp_connect, ClusterTestbed, DeadAddr, TestServer, CLUSTER_WAIT,
};
use graph_server::{InitMode, JoinSpec};
use graph_store::{Store, StoreRead};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use support::*;

const TEST_LIMIT: Duration = Duration::from_secs(180);
/// How long a join that finds no leader goes on: several elections.
const NO_LEADER: Duration = Duration::from_secs(5);

fn formed() -> ClusterTestbed {
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    write(&tb, 0);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    tb
}

/// The data directory of node `id` (stopped) is lost.
fn empty(tb: &ClusterTestbed, id: u64) {
    let dir = tb.data_dir(id);
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
}

fn files(tb: &ClusterTestbed, id: u64) -> usize {
    tb.client(id)
        .count_nodes(graph_core::NodeKind::File)
        .unwrap()
}

/// Node `id` starts with `--join` through `peer`, for [`NO_LEADER`], and
/// does not get in. Returns the error.
fn join_fails(tb: &mut ClusterTestbed, id: u64, peer: String) -> String {
    let mut join = JoinSpec::new(peer);
    join.timeout = NO_LEADER;
    tb.node_mut(id).config_mut().init = InitMode::Join(join);
    tb.node_mut(id).try_restart().unwrap_err().to_string()
}

/// Node `id`, whose join failed, is started without `--join` and with
/// `--bootstrap`. Whether one of them ran; the last one still does.
fn starts_without_join(tb: &mut ClusterTestbed, id: u64) -> bool {
    for init in [InitMode::Bootstrap { restore: None }, InitMode::Restart] {
        tb.node_mut(id).config_mut().init = init.clone();
        match tb.node_mut(id).try_restart() {
            Ok(()) => return true,
            Err(e) => {
                let e = e.to_string();
                assert!(e.contains("never finished joining"), "{init:?}: {e}");
                assert!(e.contains("--join"), "{init:?}: {e}");
            }
        }
    }
    false
}

/// Whether node `id` acknowledges small file `i` within a few seconds.
fn writes_to(tb: &ClusterTestbed, id: u64, i: usize) -> bool {
    let mut cfg = ClientConfig::new(tb.node(id).endpoint());
    cfg.write_deadline = NO_LEADER;
    let (path, bytes) = small_file(i);
    RemoteStore::connect(cfg)
        .unwrap()
        .index_bytes("o", "r", &path, &bytes, None)
        .is_ok()
}

/// The leader's side of a join of node `id` at `addr`, sent by hand.
fn ask_to_join(
    tb: &ClusterTestbed,
    leader: u64,
    id: u64,
    addr: &str,
    auto_promote: bool,
    limit: Duration,
) -> Result<(), String> {
    let hash = tb.client(leader).admin_status().unwrap().extractors_hash;
    let req = graph_server::join::join_request(id, addr, &hash, auto_promote);
    admin(tb, leader, limit, |mut c| async move {
        c.join(req).await.map(|_| ())
    })
    .map_err(|e| e.message().to_string())
}

type Admin = graph_proto::pb::admin_client::AdminClient<
    tonic::service::interceptor::InterceptedService<
        tonic::transport::Channel,
        graph_proto::SendVersion,
    >,
>;

/// One call to node `id`'s `Admin` service, without the client's retries.
fn admin<F>(
    tb: &ClusterTestbed,
    id: u64,
    limit: Duration,
    call: impl FnOnce(Admin) -> F,
) -> Result<(), tonic::Status>
where
    F: std::future::Future<Output = Result<(), tonic::Status>>,
{
    let to = format!("http://{}", tb.node(id).endpoint());
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let c = graph_proto::pb::admin_client::AdminClient::with_interceptor(
            connect(to).await,
            graph_proto::SendVersion,
        );
        match tokio::time::timeout(limit, call(c)).await {
            Ok(r) => r,
            Err(_) => Err(tonic::Status::deadline_exceeded("no answer in time")),
        }
    })
}

/// Node 1 is asked once to promote node `id`.
fn promote(tb: &ClusterTestbed, id: u64) -> Result<(), tonic::Status> {
    admin(tb, 1, NO_LEADER, |mut c| async move {
        let req = graph_proto::pb::PromoteRequest { node_id: id };
        c.promote(req).await.map(|_| ())
    })
}

/// A joiner's way to a member: closed (its connections end at once) until
/// it is opened.
struct Way {
    peer: String,
    open: Arc<AtomicBool>,
}

impl Way {
    fn to(member: std::net::SocketAddr) -> Way {
        let way = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = way.local_addr().unwrap().to_string();
        let open = Arc::new(AtomicBool::new(false));
        let is_open = Arc::clone(&open);
        std::thread::spawn(move || {
            for from in way.incoming().map_while(Result::ok) {
                if !is_open.load(Ordering::SeqCst) {
                    continue;
                }
                let to = tcp_connect(member).unwrap();
                for (mut a, mut b) in [
                    (from.try_clone().unwrap(), to.try_clone().unwrap()),
                    (to, from),
                ] {
                    std::thread::spawn(move || std::io::copy(&mut a, &mut b));
                }
            }
        });
        Way { peer, open }
    }

    fn open(&self) {
        self.open.store(true, Ordering::SeqCst);
    }
}

/// Node `id` starts in a thread and joins through `way` for `timeout`.
/// Returns its address too.
fn joins_in_a_thread(
    tb: &ClusterTestbed,
    id: u64,
    way: &Way,
    auto_promote: bool,
    timeout: Duration,
) -> (
    String,
    std::thread::JoinHandle<Result<TestServer, graph_store::StoreError>>,
) {
    let mut join = JoinSpec::new(way.peer.clone());
    join.auto_promote = auto_promote;
    join.timeout = timeout;
    let here = DeadAddr::reserve();
    let addr = here.to_string();
    let mut cfg = tb.node_config(id, InitMode::Join(join));
    cfg.listen = addr.parse().unwrap();
    let joiner = std::thread::spawn(move || {
        drop(here);
        TestServer::try_start_config(cfg, exts())
    });
    (addr, joiner)
}

/// Node `id` holds no Raft state and no cluster id.
fn took_nothing(tb: &ClusterTestbed, id: u64) {
    let dir = tb.node_config(id, InitMode::Restart).data_dir.unwrap();
    let log = RedbLogStore::probe(&dir.join("raft.redb")).unwrap();
    assert!(log.is_blank(), "{log:?}");
    let json = graph_server::NodeJson::read(&dir.join("node.json"))
        .unwrap()
        .unwrap();
    assert_eq!(json.cluster_id, None);
}

/// Nodes 1 and 2 commit a write while node 3 is away, then both stop.
fn a_write_without_node_3(tb: &mut ClusterTestbed) {
    tb.node_mut(3).stop();
    write(tb, 1);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    tb.node_mut(2).stop();
    tb.node_mut(1).stop();
}

/// Nodes 1 and 3 run: the write node 3 missed is there, and a new one works.
fn nothing_is_lost(tb: &ClusterTestbed) {
    // Not the old leader: that would send the client on to the leader it
    // knew last, which may be down.
    wait_until("a leader that a quorum follows", || {
        let m = tb.node(tb.leader()).raft().unwrap().metrics();
        m.millis_since_quorum_ack.is_some_and(|ms| ms < 1000)
    });
    write(tb, 2);
    for id in [1, 3] {
        wait_until("all three files", || files(tb, id) == 3);
    }
}

/// The acknowledged write is on nodes 1 and 2. Node 2 lost its directory
/// and joins through node 3, which lacks the write. Node 2's vote would
/// make node 3 the leader.
#[test]
fn an_emptied_voter_that_joins_does_not_vote() {
    let _w = watchdog("an_emptied_voter_that_joins_does_not_vote", TEST_LIMIT);
    let mut tb = formed();
    a_write_without_node_3(&mut tb);
    empty(&tb, 2);
    tb.node_mut(3).restart();
    let peer = tb.node(3).endpoint();
    let e = join_fails(&mut tb, 2, peer);
    let leads = tb.node(3).raft().unwrap().is_leader();
    tb.node_mut(1).restart();
    nothing_is_lost(&tb);
    assert!(!leads, "node 3 got node 2's vote");
    assert!(e.contains("could not join"), "{e}");
    took_nothing(&tb, 2);
}

/// The same node, whose join failed, started again without `--join`: it is
/// refused. As a node that waits for `cluster add-learner`, which only the
/// library can start, it runs but does not vote.
#[test]
fn a_node_without_a_cluster_id_does_not_vote() {
    let _w = watchdog("a_node_without_a_cluster_id_does_not_vote", TEST_LIMIT);
    let mut tb = formed();
    a_write_without_node_3(&mut tb);
    empty(&tb, 2);
    let dead = DeadAddr::reserve();
    join_fails(&mut tb, 2, dead.to_string());
    let started = starts_without_join(&mut tb, 2);
    took_nothing(&tb, 2);
    if !started {
        tb.node_mut(2).config_mut().init = InitMode::Uninitialized;
        tb.node_mut(2).restart();
    }
    tb.node_mut(3).restart();
    let until = Instant::now() + NO_LEADER;
    let mut leads = false;
    while Instant::now() < until && !leads {
        leads = tb.node(3).raft().unwrap().is_leader();
        std::thread::sleep(Duration::from_millis(20));
    }
    tb.node_mut(1).restart();
    nothing_is_lost(&tb);
    assert!(!leads, "node 3 got node 2's vote");
    assert!(!started, "node 2 started");
}

/// Node 3 still leads in an old term, cut off from the others. They
/// committed a write in a newer one; then node 1 stopped and node 2 lost its
/// directory. Node 2 must not acknowledge anything to node 3.
fn an_old_leader_and_an_emptied_voter() -> ClusterTestbed {
    let mut tb = formed();
    tb.client(tb.leader()).admin_transfer_leader(3).unwrap();
    wait_until("node 3 to lead", || tb.leader() == 3);
    tb.partition(&[3], &[1, 2]);
    let newer = |tb: &ClusterTestbed| {
        [1, 2]
            .into_iter()
            .find(|i| tb.node(*i).raft().unwrap().is_leader())
    };
    wait_until("a newer leader", || newer(&tb).is_some());
    write(&tb, 1);
    tb.node_mut(2).stop();
    tb.node_mut(1).stop();
    empty(&tb, 2);
    assert!(tb.node(3).raft().unwrap().is_leader(), "the old leader");
    tb
}

#[test]
fn an_emptied_voter_that_joins_follows_no_old_leader() {
    let _w = watchdog(
        "an_emptied_voter_that_joins_follows_no_old_leader",
        TEST_LIMIT,
    );
    let mut tb = an_old_leader_and_an_emptied_voter();
    tb.heal();
    let dead = DeadAddr::reserve();
    let e = join_fails(&mut tb, 2, dead.to_string());
    assert!(e.contains("could not join"), "{e}");
    took_nothing(&tb, 2);
    tb.node_mut(1).restart();
    nothing_is_lost(&tb);
}

/// The same, but the join failed while the old leader was still cut off, and
/// then node 2 was started without `--join`.
#[test]
fn a_failed_join_started_without_join_follows_no_old_leader() {
    let _w = watchdog(
        "a_failed_join_started_without_join_follows_no_old_leader",
        TEST_LIMIT,
    );
    let mut tb = an_old_leader_and_an_emptied_voter();
    let dead = DeadAddr::reserve();
    join_fails(&mut tb, 2, dead.to_string());
    let started = starts_without_join(&mut tb, 2);
    tb.heal();
    let acknowledged = writes_to(&tb, 3, 3);
    eprintln!("node 2 started: {started}; the old leader acknowledged a write: {acknowledged}");
    tb.node_mut(1).restart();
    nothing_is_lost(&tb);
    assert!(!acknowledged, "the old leader got node 2's acknowledgement");
    assert!(!started, "node 2 started");
    took_nothing(&tb, 2);
}

/// Pod 0 through `--bootstrap-or-join`: without a quorum its old member
/// cannot be removed, so it never serves. With one it joins.
#[test]
fn an_emptied_pod_0_does_not_vote() {
    let _w = watchdog("an_emptied_pod_0_does_not_vote", TEST_LIMIT);
    let mut tb = formed();
    a_write_without_node_3(&mut tb);
    empty(&tb, 1);
    tb.node_mut(3).restart();
    let (ep1, siblings) = (
        tb.node(1).endpoint(),
        vec![tb.node(2).endpoint(), tb.node(3).endpoint()],
    );
    let mut join = JoinSpec::new(siblings[0].clone());
    join.auto_promote = true;
    join.timeout = NO_LEADER;
    let cfg = tb.node_mut(1).config_mut();
    cfg.advertise = Some(ep1);
    cfg.init = InitMode::BootstrapOrJoin(BootstrapOrJoin {
        ordinal: 0,
        join,
        siblings,
        probe_timeout: NO_LEADER,
        force_bootstrap: false,
    });
    let e = tb.node_mut(1).try_restart().unwrap_err().to_string();
    assert!(e.contains("removing the old member failed"), "{e}");
    assert!(!tb.node(3).raft().unwrap().is_leader());
    tb.node_mut(2).restart();
    wait_until("node 2 to lead", || tb.leader() == 2);
    tb.node_mut(1).restart();
    tb.wait_voters(&[1, 2, 3], CLUSTER_WAIT);
    nothing_is_lost(&tb);
}

/// The leader accepted the join, but the joiner does not know: the leader's
/// entries are refused until the joiner asked again, then they arrive.
#[test]
fn a_join_whose_answer_is_lost_recovers() {
    let _w = watchdog("a_join_whose_answer_is_lost_recovers", TEST_LIMIT);
    let tb = ClusterTestbed::new(1, exts());
    write(&tb, 0);
    let way = Way::to(tb.node(1).addr());
    let (addr, joiner) = joins_in_a_thread(&tb, 2, &way, true, CLUSTER_WAIT);
    // The join the joiner gets no answer to.
    wait_until("the leader to accept it", || {
        ask_to_join(&tb, 1, 2, &addr, true, CLUSTER_WAIT).is_ok()
    });
    let raft = tb.node(1).raft().unwrap();
    wait_until("the joiner to refuse entries", || {
        raft.net_stats
            .last_error(2, 1)
            .is_some_and(|e| e.contains("this node is joining"))
    });
    // Several more tries.
    std::thread::sleep(Duration::from_secs(3));
    way.open();
    let t = Instant::now();
    let joiner = joiner.join().unwrap().expect("joined");
    let joined = t.elapsed();
    tb.wait_voters(&[1, 2], CLUSTER_WAIT);
    eprintln!("joined after {joined:?}, a voter after {:?}", t.elapsed());
    write(&tb, 1);
    drop(joiner);
}

/// The same, and the operator promotes the node meanwhile. As a voter it
/// would be needed for every commit, also the promotion itself, and take no
/// entry: the cluster would stand still for good.
#[test]
fn a_node_that_is_still_joining_is_not_promoted() {
    let _w = watchdog("a_node_that_is_still_joining_is_not_promoted", TEST_LIMIT);
    let tb = ClusterTestbed::new(1, exts());
    write(&tb, 0);
    let way = Way::to(tb.node(1).addr());
    let (addr, joiner) = joins_in_a_thread(&tb, 2, &way, false, CLUSTER_WAIT);
    wait_until("the leader to accept it", || {
        ask_to_join(&tb, 1, 2, &addr, false, CLUSTER_WAIT).is_ok()
    });
    let e = promote(&tb, 2).unwrap_err();
    assert!(writes_to(&tb, 1, 1), "no more writes after: {e}");
    assert!(e.message().contains("still joining"), "{e}");
    assert!(graph_proto::error::is_transient_rejection(&e), "{e:?}");
    way.open();
    let joiner = joiner.join().unwrap().expect("joined");
    tb.client(1).admin_promote(2).unwrap();
    tb.wait_voters(&[1, 2], CLUSTER_WAIT);
    write(&tb, 2);
    drop(joiner);
}

/// A learner lost its directory after it had everything, so the leader's
/// record of it says that it is ready to be promoted. It is not, until it has
/// joined again.
#[test]
fn an_emptied_learner_is_not_promoted_before_it_joined() {
    let _w = watchdog(
        "an_emptied_learner_is_not_promoted_before_it_joined",
        TEST_LIMIT,
    );
    let mut tb = ClusterTestbed::new(1, exts());
    write(&tb, 0);
    let peer = tb.node(1).endpoint();
    let cfg = tb.node_config(2, InitMode::Join(JoinSpec::new(peer.clone())));
    tb.add_node(2, cfg, exts()).unwrap();
    wait_until("the leader to know that node 2 has everything", || {
        let m = tb.node(1).raft().unwrap().metrics();
        let matched = m.replication.and_then(|r| r.get(&2).copied().flatten());
        matched.map(|l| l.index) == m.last_log_index
    });
    tb.node_mut(2).stop();
    empty(&tb, 2);
    // The leader promotes it as soon as it can.
    let addr = tb.node(2).endpoint();
    ask_to_join(&tb, 1, 2, &addr, true, CLUSTER_WAIT).unwrap();
    let dead = DeadAddr::reserve();
    join_fails(&mut tb, 2, dead.to_string());
    let (voters, _) = tb.membership(1);
    assert!(writes_to(&tb, 1, 1), "no more writes; voters {voters:?}");
    assert_eq!(voters, [1].into());
    took_nothing(&tb, 2);
    // Accepted, but nothing has reached it yet: still not ready.
    tb.drop_append_entries_to(2);
    tb.node_mut(2).config_mut().init = InitMode::Join(JoinSpec::new(peer));
    tb.node_mut(2).restart();
    let e = promote(&tb, 2).unwrap_err();
    assert!(writes_to(&tb, 1, 2), "no more writes after: {e}");
    assert!(e.message().contains("has caught up"), "{e}");
    assert!(graph_proto::error::is_transient_rejection(&e), "{e:?}");
    tb.heal();
    if cfg!(debug_assertions) {
        // As in `rolled_back.rs`: openraft's assertion ends the leader's core.
        let l = tb.node(1).raft().unwrap().raft.clone();
        wait_until("openraft's assertion", || {
            l.metrics().has_changed().is_err()
        });
        tb.node_mut(1).stop();
        tb.node_mut(1).restart();
        tb.wait_leader(CLUSTER_WAIT);
    } else {
        // The log no longer holds what it lost: it stops, and is replaced.
        // Until its process has ended it reports entries it did not write.
        tb.node(2).wait_fatal(CLUSTER_WAIT);
        let e = promote(&tb, 2).unwrap_err();
        assert!(writes_to(&tb, 1, 3), "no more writes after: {e}");
        assert!(e.message().contains("has stopped"), "{e}");
        assert!(graph_proto::error::is_transient_rejection(&e), "{e:?}");
        tb.client(1).admin_remove(2, false).unwrap();
        tb.node_mut(2).stop();
        empty(&tb, 2);
        tb.node_mut(2).restart();
    }
    tb.client(1).admin_promote(2).unwrap();
    tb.wait_voters(&[1, 2], CLUSTER_WAIT);
    write(&tb, 3);
    wait_until("node 2 to have everything", || files(&tb, 2) == 4);
}

/// Node 4 was a learner when node 3 was cut off, and became a voter after
/// that. Then it lost its directory. Node 3 still leads in its old term and
/// lists it as a learner, but must not let it in.
#[test]
fn an_old_leader_accepts_no_emptied_voter() {
    let _w = watchdog("an_old_leader_accepts_no_emptied_voter", TEST_LIMIT);
    let mut tb = formed();
    let cfg = tb.node_config(4, InitMode::Join(JoinSpec::new(tb.node(1).endpoint())));
    tb.add_node(4, cfg, exts()).unwrap();
    tb.client(tb.leader()).admin_transfer_leader(3).unwrap();
    wait_until("node 3 to lead", || tb.leader() == 3);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    tb.partition(&[3], &[1, 2, 4]);
    let newer = |tb: &ClusterTestbed| {
        [1, 2]
            .into_iter()
            .find(|i| tb.node(*i).raft().unwrap().is_leader())
    };
    wait_until("a newer leader", || newer(&tb).is_some());
    let new = newer(&tb).unwrap();
    tb.client(new).admin_promote(4).unwrap();
    assert!(tb.membership(new).0.contains(&4));
    tb.node_mut(4).stop();
    empty(&tb, 4);
    assert!(tb.node(3).raft().unwrap().is_leader(), "the old leader");
    let peer = tb.node(3).endpoint();
    let e = join_fails(&mut tb, 4, peer);
    assert!(e.contains("could not join"), "{e}");
    took_nothing(&tb, 4);
}

/// A leader that is cut off cannot commit the join of a new node. The next
/// try finds the node in its list, which does not mean that it was accepted.
#[test]
fn a_join_that_was_not_committed_is_not_accepted() {
    let _w = watchdog("a_join_that_was_not_committed_is_not_accepted", TEST_LIMIT);
    let tb = formed();
    let old = tb.leader();
    let others: Vec<u64> = (1..4).filter(|i| *i != old).collect();
    tb.partition(&[old], &others);
    let way = Way::to(tb.node(old).addr());
    let (addr, joiner) = joins_in_a_thread(&tb, 4, &way, false, NO_LEADER * 2);
    wait_until("the old leader to list node 4", || {
        let asked = ask_to_join(&tb, old, 4, &addr, false, Duration::from_secs(1));
        asked.is_ok() || tb.membership(old).1.contains(&4)
    });
    way.open();
    let e = match joiner.join().unwrap() {
        Ok(_) => panic!("node 4 joined"),
        Err(e) => e.to_string(),
    };
    assert!(e.contains("could not join"), "{e}");
    took_nothing(&tb, 4);
    tb.heal();
    write(&tb, 1);
}

/// The same when `cluster add-learner` and the join come at once: the join
/// can find the entry of the other request, which is not committed either.
#[test]
fn a_join_during_an_uncommitted_add_is_not_accepted() {
    let _w = watchdog(
        "a_join_during_an_uncommitted_add_is_not_accepted",
        TEST_LIMIT,
    );
    let tb = formed();
    let old = tb.leader();
    let others: Vec<u64> = (1..4).filter(|i| *i != old).collect();
    tb.partition(&[old], &others);
    let way = Way::to(tb.node(old).addr());
    let (addr, joiner) = joins_in_a_thread(&tb, 4, &way, false, NO_LEADER * 2);
    wait_until("node 4 to answer", || {
        std::net::TcpStream::connect(&addr).is_ok()
    });
    let hash = tb.client(old).admin_status().unwrap().extractors_hash;
    let to = format!("http://{}", tb.node(old).endpoint());
    let rt = tokio::runtime::Runtime::new().unwrap();
    let accepted = rt.block_on(async {
        let mut c = graph_proto::pb::admin_client::AdminClient::with_interceptor(
            connect(to).await,
            graph_proto::SendVersion,
        );
        // Both have seen that node 4 is no member, and wait to add it: the
        // add-learner first.
        let hold = tb.node(old).raft().unwrap().hold_adding().await;
        let req = graph_proto::pb::AddLearnerRequest {
            node_id: 4,
            addr: addr.clone(),
            blocking: false,
        };
        let mut a = c.clone();
        let add = tokio::spawn(async move { a.add_learner(req).await });
        tokio::time::sleep(Duration::from_secs(1)).await;
        let req = graph_server::join::join_request(4, &addr, &hash, false);
        let join = tokio::spawn(async move { c.join(req).await });
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(hold);
        wait_until("the old leader to list node 4", || {
            tb.membership(old).1.contains(&4)
        });
        // Its caller gives up, so the join goes on.
        add.abort();
        let r = tokio::time::timeout(NO_LEADER * 2, join).await;
        r.expect("an answer").unwrap().is_ok()
    });
    assert!(tb.membership(old).1.contains(&4), "nothing was added");
    assert!(!accepted, "accepted without a commit");
    assert!(joiner.join().unwrap().is_err());
    took_nothing(&tb, 4);
}

/// The same with a leader that is not cut off: its followers answer, but have
/// not stored the entry yet.
#[test]
fn a_join_that_is_not_committed_yet_is_not_accepted() {
    let _w = watchdog(
        "a_join_that_is_not_committed_yet_is_not_accepted",
        TEST_LIMIT,
    );
    let mut tb = ClusterTestbed::with_config(3, exts(), |_, c| {
        c.testing.delay_append_entries_ms = Some(2000);
    });
    tb.form();
    let leader = tb.leader();
    let way = Way::to(tb.node(leader).addr());
    let (addr, joiner) = joins_in_a_thread(&tb, 4, &way, false, CLUSTER_WAIT);
    let committed = || {
        let m = tb.node(leader).raft().unwrap().metrics();
        *m.membership_config.log_id() <= m.last_applied
    };
    let ask = || ask_to_join(&tb, leader, 4, &addr, false, CLUSTER_WAIT);
    std::thread::scope(|s| {
        s.spawn(|| wait_until("the join to be accepted", || ask().is_ok()));
        wait_until("the leader to list node 4", || {
            tb.membership(leader).1.contains(&4)
        });
        let answer = ask();
        // On a very slow machine it is committed by now.
        assert!(
            answer.is_err() || committed(),
            "accepted before it was committed"
        );
    });
    way.open();
    drop(joiner.join().unwrap().expect("joined"));
}

/// Stopped after the join was accepted and before any entry arrived: it has
/// the cluster id, so a restart takes the leader's entries.
#[test]
fn an_accepted_join_without_data_goes_on_after_a_restart() {
    let _w = watchdog(
        "an_accepted_join_without_data_goes_on_after_a_restart",
        TEST_LIMIT,
    );
    let mut tb = ClusterTestbed::new(1, exts());
    write(&tb, 0);
    tb.drop_append_entries_to(2);
    let join = JoinSpec::new(tb.node(1).endpoint());
    let cfg = tb.node_config(2, InitMode::Join(join));
    tb.add_node(2, cfg, exts()).unwrap();
    tb.node_mut(2).stop();
    let log = RedbLogStore::probe(&tb.data_dir(2).join("raft.redb")).unwrap();
    assert!(log.is_blank(), "{log:?}");
    tb.heal();
    tb.node_mut(2).config_mut().init = InitMode::Restart;
    tb.node_mut(2).restart();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert_eq!(files(&tb, 2), 1);
}

/// Three pods of a new StatefulSet started at once: one cluster, three
/// voters. An entry that reaches a joiner before its answer is refused once
/// and sent again.
#[test]
fn three_pods_started_at_once_form_one_cluster() {
    let _w = watchdog("three_pods_started_at_once_form_one_cluster", TEST_LIMIT);
    let (_one, log) = logged();
    let tb = ClusterTestbed::new(1, exts());
    let here: Vec<DeadAddr> = (0..3).map(|_| DeadAddr::reserve()).collect();
    let addrs: Vec<String> = here.iter().map(ToString::to_string).collect();
    let t = Instant::now();
    let pods: Vec<_> = (0u64..3)
        .zip(here)
        .map(|(ordinal, here)| {
            let mut join = JoinSpec::new(addrs[0].clone());
            join.auto_promote = true;
            let init = InitMode::BootstrapOrJoin(BootstrapOrJoin {
                ordinal,
                join,
                siblings: addrs[1..].to_vec(),
                probe_timeout: CLUSTER_WAIT,
                force_bootstrap: false,
            });
            let mut cfg = tb.node_config(ordinal + 11, init);
            cfg.listen = here.to_string().parse().unwrap();
            std::thread::spawn(move || {
                drop(here);
                TestServer::try_start_config(cfg, exts()).expect("a pod")
            })
        })
        .collect();
    let pods: Vec<TestServer> = pods.into_iter().map(|p| p.join().unwrap()).collect();
    for pod in &pods {
        let c = RemoteStore::connect(ClientConfig::new(pod.endpoint())).unwrap();
        wait_until("three voters", || {
            let m = member_list(&c);
            m.len() == 3 && m.iter().all(|(_, _, role)| role == "voter")
        });
    }
    eprintln!(
        "three voters after {:?}; refused while joining: {}",
        t.elapsed(),
        log.having("RPCError err").len()
    );
}
