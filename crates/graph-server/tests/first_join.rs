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
use graph_store::StoreRead;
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

/// Node `id` holds no Raft state and no cluster id.
fn took_nothing(tb: &ClusterTestbed, id: u64) {
    let dir = tb.data_dir(id);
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
    tb.wait_leader(CLUSTER_WAIT);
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

/// The same node, whose join failed, started again without `--join`: it has
/// no cluster id, so it still does not vote.
#[test]
fn a_node_without_a_cluster_id_does_not_vote() {
    let _w = watchdog("a_node_without_a_cluster_id_does_not_vote", TEST_LIMIT);
    let mut tb = formed();
    a_write_without_node_3(&mut tb);
    empty(&tb, 2);
    let dead = DeadAddr::reserve();
    join_fails(&mut tb, 2, dead.to_string());
    tb.node_mut(2).config_mut().init = InitMode::Restart;
    tb.node_mut(2).restart();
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
}

/// Node 3 still leads in an old term, cut off from the others. They
/// committed a write in a newer one; then node 1 stopped and node 2 lost its
/// directory. Node 2 must not acknowledge anything to node 3.
#[test]
fn an_emptied_voter_that_joins_follows_no_old_leader() {
    let _w = watchdog(
        "an_emptied_voter_that_joins_follows_no_old_leader",
        TEST_LIMIT,
    );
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
    tb.heal();
    let dead = DeadAddr::reserve();
    let e = join_fails(&mut tb, 2, dead.to_string());
    assert!(e.contains("could not join"), "{e}");
    took_nothing(&tb, 2);
    tb.node_mut(1).restart();
    nothing_is_lost(&tb);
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
    let leader = tb.node(1).addr();
    // The joiner's way to the leader: closed at first.
    let way = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut join = JoinSpec::new(way.local_addr().unwrap().to_string());
    join.auto_promote = true;
    join.timeout = CLUSTER_WAIT;
    let open = Arc::new(AtomicBool::new(false));
    let is_open = Arc::clone(&open);
    std::thread::spawn(move || {
        for from in way.incoming().map_while(Result::ok) {
            if !is_open.load(Ordering::SeqCst) {
                continue;
            }
            let to = tcp_connect(leader).unwrap();
            for (mut a, mut b) in [
                (from.try_clone().unwrap(), to.try_clone().unwrap()),
                (to, from),
            ] {
                std::thread::spawn(move || std::io::copy(&mut a, &mut b));
            }
        }
    });
    let here = DeadAddr::reserve();
    let addr = here.to_string();
    let mut cfg = tb.node_config(2, InitMode::Join(join));
    cfg.listen = addr.parse().unwrap();
    let joiner = std::thread::spawn(move || {
        drop(here);
        TestServer::try_start_config(cfg, exts())
    });
    // The join the joiner gets no answer to.
    let hash = tb.client(1).admin_status().unwrap().extractors_hash;
    let rt = tokio::runtime::Runtime::new().unwrap();
    let ask = || {
        rt.block_on(async {
            let ch = connect(format!("http://{}", tb.node(1).endpoint())).await;
            graph_proto::pb::admin_client::AdminClient::with_interceptor(
                ch,
                graph_proto::SendVersion,
            )
            .join(graph_server::join::join_request(2, &addr, &hash, true))
            .await
        })
    };
    wait_until("the leader to accept it", || ask().is_ok());
    let raft = tb.node(1).raft().unwrap();
    wait_until("the joiner to refuse entries", || {
        raft.net_stats
            .last_error(2, 1)
            .is_some_and(|e| e.contains("this node is joining"))
    });
    // Several more tries.
    std::thread::sleep(Duration::from_secs(3));
    open.store(true, Ordering::SeqCst);
    let t = Instant::now();
    let joiner = joiner.join().unwrap().expect("joined");
    let joined = t.elapsed();
    tb.wait_voters(&[1, 2], CLUSTER_WAIT);
    eprintln!("joined after {joined:?}, a voter after {:?}", t.elapsed());
    write(&tb, 1);
    drop(joiner);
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
        let c = RemoteStore::connect(ClientConfig::new(&pod.endpoint())).unwrap();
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
