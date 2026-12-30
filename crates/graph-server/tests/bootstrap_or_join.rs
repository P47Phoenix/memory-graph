//! `--bootstrap-or-join` (ADR 0004 D10, stage E): ordinal 0 of a
//! StatefulSet that lost its volume rejoins the existing cluster (never a
//! second one); on a first deployment it bootstraps as soon as every
//! sibling answered that it has no cluster; siblings that disagree are
//! refused; `--force-bootstrap` skips the question. A first join that did
//! not finish is resumed.
//!
//! Deterministic: every wait is on a condition with a hard timeout; the
//! siblings are in-process nodes this test started.
mod support;

use graph_server::paths::BootstrapOrJoin;
use graph_server::raft::log_store::RedbLogStore;
use graph_server::testing::{tcp_connect, ClusterTestbed, DeadAddr, CLUSTER_WAIT};
use graph_server::{InitMode, JoinSpec};
use std::time::{Duration, Instant};
use support::*;

fn spec(siblings: Vec<String>, probe: Duration) -> BootstrapOrJoin {
    let mut join = JoinSpec::new(siblings.first().cloned().unwrap_or_default());
    join.auto_promote = true;
    join.timeout = Duration::from_secs(30);
    BootstrapOrJoin {
        ordinal: 0,
        join,
        siblings,
        probe_timeout: probe,
        force_bootstrap: false,
    }
}

#[test]
fn a_pod_0_that_lost_its_volume_rejoins_the_existing_cluster() {
    let _w = watchdog(
        "a_pod_0_that_lost_its_volume_rejoins_the_existing_cluster",
        TEST_LIMIT,
    );
    lost_volume_rejoin(None);
}

/// Issue #301: the same with auth on. The lost node's removal is a
/// node-originated `Remove` with the cluster secret (marked forwarded, role
/// `write`), and the old pod 0 was the leader, so a sibling may still name
/// it (this very node, not serving yet) as the leader.
#[test]
fn a_pod_0_that_lost_its_volume_rejoins_with_auth_on() {
    let _w = watchdog(
        "a_pod_0_that_lost_its_volume_rejoins_with_auth_on",
        TEST_LIMIT,
    );
    let f = graph_server::testing::auth::AuthFixture::new();
    lost_volume_rejoin(Some(&f));
}

fn lost_volume_rejoin(auth: Option<&graph_server::testing::auth::AuthFixture>) {
    let mut tb = match auth {
        Some(f) => {
            let mut tb = ClusterTestbed::with_config(3, exts(), |_, c| c.auth = f.config());
            tb.set_client_credentials(Some(f.creds(&f.write)));
            tb
        }
        None => ClusterTestbed::new(3, exts()),
    };
    tb.form();
    tb.write_via_leader(|c| index_files(c, "o", "r", &[small_file(0), small_file(1)]));
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let cluster_id = tb.client(2).admin_status().unwrap().cluster_id;
    assert!(!cluster_id.is_empty());
    let (ep1, ep2, ep3) = (
        tb.node(1).endpoint(),
        tb.node(2).endpoint(),
        tb.node(3).endpoint(),
    );

    // Pod 0 (node 1) loses its volume.
    tb.node_mut(1).stop();
    let dir = tb.node(1).data_dir().to_path_buf();
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&dir).unwrap();

    // Recorded at another address: refused, nothing written.
    {
        let cfg = tb.node_mut(1).config_mut();
        cfg.init = InitMode::BootstrapOrJoin(spec(
            vec![ep2.clone(), ep3.clone()],
            Duration::from_secs(20),
        ));
        cfg.advertise = Some("127.0.0.1:9".into());
    }
    let e = tb.node_mut(1).try_restart().unwrap_err().to_string();
    assert!(e.contains("not at this node's address"), "{e}");
    assert!(e.contains("cluster remove 1"), "recovery steps: {e}");
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        0,
        "a refused start writes nothing"
    );

    // At its own address: the old member is removed and the node joins.
    tb.node_mut(1).config_mut().advertise = Some(ep1.clone());
    tb.node_mut(1).restart();
    let st = tb.client(1).admin_status().unwrap();
    assert_eq!(
        st.cluster_id, cluster_id,
        "the same cluster, never a new one"
    );
    tb.wait_voters(&[1, 2, 3], CLUSTER_WAIT);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert_eq!(summary(&tb.client(1)), summary(&tb.client(2)));
    let json = graph_server::NodeJson::read(&dir.join("node.json"))
        .unwrap()
        .unwrap();
    assert_eq!(json.cluster_id.as_deref(), Some(cluster_id.as_str()));
    assert!(!json.bootstrapped, "joined, not bootstrapped");

    // A plain restart afterwards is a restart (initialized directory).
    tb.node_mut(1).stop();
    tb.node_mut(1).restart();
    assert_eq!(tb.client(1).admin_status().unwrap().cluster_id, cluster_id);
}

#[test]
fn a_first_deployment_bootstraps_once_every_sibling_is_uninitialized() {
    let _w = watchdog(
        "a_first_deployment_bootstraps_once_every_sibling_is_uninitialized",
        TEST_LIMIT,
    );
    // Node 1 is some other, unrelated cluster; nodes 2 and 3 wait
    // uninitialized (pods 1 and 2 of a new StatefulSet).
    let mut tb = ClusterTestbed::new(1, exts());
    for id in [2, 3] {
        let cfg = tb.node_config(id, InitMode::Uninitialized);
        tb.add_node(id, cfg, exts()).unwrap();
    }
    let (ep1, ep2, ep3) = (
        tb.node(1).endpoint(),
        tb.node(2).endpoint(),
        tb.node(3).endpoint(),
    );
    let other = tb.client(1).admin_status().unwrap().cluster_id;

    // Every sibling answers "no cluster": bootstrap at once, long before
    // the probe timeout.
    let t = Instant::now();
    let cfg = tb.node_config(
        4,
        InitMode::BootstrapOrJoin(spec(vec![ep2, ep3], Duration::from_secs(120))),
    );
    tb.add_node(4, cfg, exts()).unwrap();
    assert!(
        t.elapsed() < Duration::from_secs(60),
        "stopped asking early: {:?}",
        t.elapsed()
    );
    let new = tb.client(4).admin_status().unwrap().cluster_id;
    assert!(!new.is_empty() && new != other, "a new cluster {new}");
    let ep4 = tb.node(4).endpoint();

    // Siblings in two different clusters: refused.
    let cfg = tb.node_config(
        5,
        InitMode::BootstrapOrJoin(spec(vec![ep1.clone(), ep4], Duration::from_secs(20))),
    );
    let e = tb.add_node(5, cfg, exts()).unwrap_err().to_string();
    assert!(e.contains("disagree"), "{e}");

    // --force-bootstrap does not ask.
    let mut s = spec(vec![ep1], Duration::from_secs(20));
    s.force_bootstrap = true;
    let cfg = tb.node_config(6, InitMode::BootstrapOrJoin(s));
    tb.add_node(6, cfg, exts()).unwrap();
    let forced = tb.client(6).admin_status().unwrap().cluster_id;
    assert!(forced != other && forced != new, "{forced}");
}

#[test]
fn unreachable_siblings_are_asked_until_the_probe_timeout() {
    let _w = watchdog(
        "unreachable_siblings_are_asked_until_the_probe_timeout",
        TEST_LIMIT,
    );
    let dead = DeadAddr::reserve();
    let mut tb = ClusterTestbed::new(1, exts());
    let probe = Duration::from_secs(2);
    let t = Instant::now();
    let cfg = tb.node_config(
        2,
        InitMode::BootstrapOrJoin(spec(vec![dead.to_string()], probe)),
    );
    tb.add_node(2, cfg, exts()).unwrap();
    assert!(t.elapsed() >= probe, "asked for {:?}", t.elapsed());
    let a = tb.client(1).admin_status().unwrap().cluster_id;
    let b = tb.client(2).admin_status().unwrap().cluster_id;
    assert!(!b.is_empty() && a != b);
}

/// A sibling that accepts TCP but never answers may be a live member: pod
/// 0 refuses to start rather than bootstrap a second, empty cluster.
#[test]
fn a_silent_sibling_is_refused_not_bootstrapped_over() {
    let _w = watchdog(
        "a_silent_sibling_is_refused_not_bootstrapped_over",
        TEST_LIMIT,
    );
    // Bound and listening (the OS completes the handshake), never accepted.
    let hung = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = hung.local_addr().unwrap().to_string();
    let mut tb = ClusterTestbed::new(1, exts());
    let cfg = tb.node_config(
        2,
        InitMode::BootstrapOrJoin(spec(vec![addr], Duration::from_secs(3))),
    );
    let dir = cfg.data_dir.clone().unwrap();
    let e = tb.add_node(2, cfg, exts()).unwrap_err().to_string();
    assert!(e.contains("did not answer Status"), "{e}");
    assert!(!e.contains("cluster secret"), "nothing to correct: {e}");
    assert!(e.contains("--force-bootstrap"), "{e}");
    assert!(
        !dir.join("node.json").exists(),
        "a refused start bootstraps nothing"
    );
    drop(hung);
}

/// A sibling that accepted a connection and then stopped (a hung member
/// that is being restarted) is refused too: refused connections at the end
/// do not make it "nothing there".
#[test]
fn a_silent_sibling_that_stops_is_not_bootstrapped_over() {
    let _w = watchdog(
        "a_silent_sibling_that_stops_is_not_bootstrapped_over",
        TEST_LIMIT,
    );
    let hung = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = hung.local_addr().unwrap();
    let mut tb = ClusterTestbed::new(1, exts());
    // Long enough for several refused connects (2 s each on Windows).
    let cfg = tb.node_config(
        2,
        InitMode::BootstrapOrJoin(spec(vec![addr.to_string()], Duration::from_secs(8))),
    );
    let dir = cfg.data_dir.clone().unwrap();
    let stops = std::thread::spawn(move || {
        let first = hung.accept().unwrap();
        drop((first, hung));
        DeadAddr::hold(addr)
    });
    let e = tb.add_node(2, cfg, exts()).unwrap_err().to_string();
    assert!(e.contains("accepted a TCP connection"), "{e}");
    assert!(!dir.join("node.json").exists(), "bootstraps nothing");
    drop(stops.join().unwrap());
}

/// Node 1 of a formed 3-node cluster lost its volume, removed its old
/// member and stopped before it joined: `node.json` is there without a
/// cluster id. Node 1 is stopped.
fn unfinished_join() -> (ClusterTestbed, String) {
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    tb.write_via_leader(|c| index_files(c, "o", "r", &[small_file(0)]));
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let cluster_id = tb.client(2).admin_status().unwrap().cluster_id;
    let (ep1, ep2, ep3) = (
        tb.node(1).endpoint(),
        tb.node(2).endpoint(),
        tb.node(3).endpoint(),
    );
    tb.node_mut(1).stop();
    let dir = tb.node(1).data_dir();
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::create_dir_all(dir).unwrap();
    let cfg = tb.node_mut(1).config_mut();
    cfg.advertise = Some(ep1);
    cfg.init = InitMode::BootstrapOrJoin(spec(vec![ep2, ep3], Duration::from_secs(20)));
    cfg.testing.fail_after_node_json = true;
    let e = tb.node_mut(1).try_restart().unwrap_err().to_string();
    assert!(e.contains("failpoint"), "{e}");
    tb.node_mut(1).config_mut().testing.fail_after_node_json = false;
    let json = node_json(&tb);
    assert_eq!((json.cluster_id, json.bootstrapped), (None, false));
    let (voters, learners) = tb.membership(tb.wait_leader(CLUSTER_WAIT));
    assert!(!voters.contains(&1) && !learners.contains(&1), "removed");
    (tb, cluster_id)
}

fn node_json(tb: &ClusterTestbed) -> graph_server::NodeJson {
    graph_server::NodeJson::read(&tb.node(1).data_dir().join("node.json"))
        .unwrap()
        .unwrap()
}

fn node_1_joins(mut tb: ClusterTestbed, cluster_id: String) {
    tb.node_mut(1).restart();
    assert_eq!(tb.client(1).admin_status().unwrap().cluster_id, cluster_id);
    tb.wait_voters(&[1, 2, 3], CLUSTER_WAIT);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert_eq!(summary(&tb.client(1)), summary(&tb.client(2)));
}

/// The join failed, or the process died, after the old member was removed:
/// the next start joins, it does not only listen.
#[test]
fn an_unfinished_join_is_resumed() {
    let _w = watchdog("an_unfinished_join_is_resumed", TEST_LIMIT);
    let (tb, cluster_id) = unfinished_join();
    node_1_joins(tb, cluster_id);
}

/// A late vote request, meant for the removed member, reached node 1 before
/// its join failed: the saved vote does not make it a member.
#[test]
fn an_unfinished_join_with_a_vote_is_resumed() {
    let _w = watchdog("an_unfinished_join_with_a_vote_is_resumed", TEST_LIMIT);
    let (tb, cluster_id) = unfinished_join();
    let log = tb.node(1).data_dir().join("raft.redb");
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        use openraft::storage::RaftLogStorage;
        let mut log = RedbLogStore::open(&log).unwrap();
        log.save_vote(&openraft::Vote::new(2, 3)).await.unwrap();
    });
    drop(rt);
    assert!(RedbLogStore::probe(&log).unwrap().vote);
    node_1_joins(tb, cluster_id);
}

/// Node 1 learned the cluster id and stopped before it was promoted, and
/// the leader's own promotion task is gone (here: never asked for). The
/// next start asks again.
#[test]
fn a_learner_that_restarts_is_still_promoted() {
    let _w = watchdog("a_learner_that_restarts_is_still_promoted", TEST_LIMIT);
    let (mut tb, cluster_id) = unfinished_join();
    let init = tb.node_mut(1).config_mut().init.clone();
    let ep2 = tb.node(2).endpoint();
    tb.node_mut(1).config_mut().init = InitMode::Join(JoinSpec::new(ep2));
    tb.node_mut(1).restart();
    tb.node_mut(1).stop();
    assert_eq!(node_json(&tb).cluster_id.as_ref(), Some(&cluster_id));
    assert!(tb.membership(2).1.contains(&1), "{:?}", tb.membership(2));
    tb.node_mut(1).config_mut().init = init;
    node_1_joins(tb, cluster_id);
}

/// The leader added node 1 as a learner, but it stopped before it learned
/// the cluster id.
#[test]
fn a_join_whose_answer_was_lost_is_resumed() {
    let _w = watchdog("a_join_whose_answer_was_lost_is_resumed", TEST_LIMIT);
    let (mut tb, cluster_id) = unfinished_join();
    let dir = tb.node(1).data_dir().to_path_buf();
    let aside = tempfile::tempdir().unwrap();
    // The directory as the unfinished join left it; then the real join.
    for f in std::fs::read_dir(&dir).unwrap().flatten() {
        if f.path().is_file() {
            std::fs::copy(f.path(), aside.path().join(f.file_name())).unwrap();
        }
    }
    let init = tb.node_mut(1).config_mut().init.clone();
    let ep2 = tb.node(2).endpoint();
    tb.node_mut(1).config_mut().init = InitMode::Join(JoinSpec::new(ep2));
    tb.node_mut(1).restart();
    tb.node_mut(1).stop();
    assert!(tb.membership(2).1.contains(&1), "{:?}", tb.membership(2));
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    for f in std::fs::read_dir(aside.path()).unwrap().flatten() {
        std::fs::copy(f.path(), dir.join(f.file_name())).unwrap();
    }
    assert_eq!(node_json(&tb).cluster_id, None);
    tb.node_mut(1).config_mut().init = init;
    node_1_joins(tb, cluster_id);
}

/// An unfinished join means that there is a cluster: with nobody to join
/// (or --force-bootstrap) the start is refused and says what to do. It
/// neither bootstraps nor listens without ever joining.
#[test]
fn an_unfinished_join_never_bootstraps() {
    let _w = watchdog("an_unfinished_join_never_bootstraps", TEST_LIMIT);
    let (mut tb, cluster_id) = unfinished_join();
    let before = node_json(&tb);
    let init = tb.node_mut(1).config_mut().init.clone();
    let dead = DeadAddr::reserve();
    let none = spec(vec![dead.to_string()], Duration::from_secs(1));
    let mut force = none.clone();
    force.force_bootstrap = true;
    for s in [none, force, spec(vec![], Duration::from_secs(1))] {
        tb.node_mut(1).config_mut().init = InitMode::BootstrapOrJoin(s);
        let e = tb.node_mut(1).try_restart().unwrap_err().to_string();
        assert!(e.contains("did not finish joining"), "{e}");
        assert_eq!(node_json(&tb), before);
    }
    tb.node_mut(1).config_mut().init = init;
    node_1_joins(tb, cluster_id);
}

/// A member that has a Raft log is never taken for a new node, whatever
/// its node.json says: it restarts, and is not removed.
#[test]
fn a_member_with_a_log_is_not_an_unfinished_join() {
    let _w = watchdog("a_member_with_a_log_is_not_an_unfinished_join", TEST_LIMIT);
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    let index = tb.leader_last_log_index();
    tb.wait_applied(index, CLUSTER_WAIT);
    let (ep2, ep3) = (tb.node(2).endpoint(), tb.node(3).endpoint());
    tb.node_mut(1).stop();
    let path = tb.node(1).data_dir().join("node.json");
    let mut json = node_json(&tb);
    json.cluster_id = None;
    json.bootstrapped = false;
    json.write(&path).unwrap();
    tb.node_mut(1).config_mut().init =
        InitMode::BootstrapOrJoin(spec(vec![ep2, ep3], Duration::from_secs(20)));
    tb.node_mut(1).restart();
    assert!(tb.membership(2).0.contains(&1), "still a voter");
    tb.wait_voters(&[1, 2, 3], CLUSTER_WAIT);
}

/// A live node at the address the cluster records for pod 0's id is not a
/// lost incarnation: the start is refused and nothing is removed.
#[test]
fn a_live_duplicate_at_the_recorded_address_is_not_removed() {
    let _w = watchdog(
        "a_live_duplicate_at_the_recorded_address_is_not_removed",
        TEST_LIMIT,
    );
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    let (ep1, ep2, ep3) = (
        tb.node(1).endpoint(),
        tb.node(2).endpoint(),
        tb.node(3).endpoint(),
    );
    // A second process claiming node 1 at node 1's (live) address.
    let mut cfg = tb.node_config(
        4,
        InitMode::BootstrapOrJoin(spec(vec![ep2, ep3], Duration::from_secs(20))),
    );
    cfg.node_id = Some(1);
    cfg.advertise = Some(ep1);
    let e = tb.add_node(4, cfg, exts()).unwrap_err().to_string();
    assert!(e.contains("not a lost incarnation"), "{e}");
    assert!(e.contains("cluster remove 1"), "recovery steps: {e}");
    let leader = tb.leader();
    assert!(
        tb.membership(leader).0.contains(&1),
        "node 1 is still a voter"
    );
}

/// A connect error that is not "refused" (here: no TCP connection can be
/// made to the broadcast address, which fails locally and sends nothing)
/// says nothing about the sibling: pod 0 refuses rather than bootstrap.
#[test]
fn a_sibling_that_cannot_be_asked_is_not_bootstrapped_over() {
    let _w = watchdog(
        "a_sibling_that_cannot_be_asked_is_not_bootstrapped_over",
        TEST_LIMIT,
    );
    let addr = "255.255.255.255:9".to_string();
    let e = std::net::TcpStream::connect(&addr).unwrap_err();
    assert!(
        !matches!(
            e.kind(),
            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::TimedOut
        ),
        "the test needs another error: {e}"
    );
    let mut tb = ClusterTestbed::new(1, exts());
    let cfg = tb.node_config(
        2,
        InitMode::BootstrapOrJoin(spec(vec![addr], Duration::from_secs(1))),
    );
    let dir = cfg.data_dir.clone().unwrap();
    let e = tb.add_node(2, cfg, exts()).unwrap_err().to_string();
    assert!(e.contains("could not be asked"), "{e}");
    assert!(e.contains("--force-bootstrap"), "{e}");
    assert!(!dir.join("node.json").exists(), "bootstraps nothing");
}

/// A running cluster refuses this node's Status (no cluster secret, or the
/// wrong one): the refusal names that, not "did not answer", and tells to
/// correct it before anything else.
#[test]
fn a_wrong_cluster_secret_is_named_and_not_bootstrapped_over() {
    let _w = watchdog(
        "a_wrong_cluster_secret_is_named_and_not_bootstrapped_over",
        TEST_LIMIT,
    );
    let f = graph_server::testing::auth::AuthFixture::new();
    let other = graph_server::testing::auth::AuthFixture::new();
    let mut tb = ClusterTestbed::with_config(1, exts(), |_, c| c.auth = f.config());
    let ep1 = tb.node(1).endpoint();
    for (id, auth) in [(2, Default::default()), (3, other.config())] {
        let mut cfg = tb.node_config(
            id,
            InitMode::BootstrapOrJoin(spec(vec![ep1.clone()], Duration::from_secs(1))),
        );
        cfg.auth = auth;
        let dir = cfg.data_dir.clone().unwrap();
        let e = tb.add_node(id, cfg, exts()).unwrap_err().to_string();
        assert!(e.contains("Status failed (Unauthenticated"), "{e}");
        assert!(!e.contains("did not answer"), "{e}");
        let (fix, force) = (
            e.find("cluster secret or cert"),
            e.find("--force-bootstrap"),
        );
        assert!(fix.is_some() && fix < force, "correct it first: {e}");
        assert!(!e.contains(&f.secret) && !e.contains(&other.secret));
        assert!(!dir.join("node.json").exists(), "bootstraps nothing");
    }
}

/// A TCP proxy to `to` that closes its `drop_nth` connection (from 1).
/// Its threads end with the test process.
fn proxy_dropping(to: std::net::SocketAddr, drop_nth: usize) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for (i, c) in l.incoming().enumerate() {
            let (Ok(c), true) = (c, i + 1 != drop_nth) else {
                continue;
            };
            let Ok(s) = tcp_connect(to) else {
                continue;
            };
            let (c2, s2) = (c.try_clone().unwrap(), s.try_clone().unwrap());
            for (mut from, mut into) in [(c, s), (s2, c2)] {
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut from, &mut into);
                    let _ = into.shutdown(std::net::Shutdown::Write);
                });
            }
        }
    });
    addr
}

/// The connection for `Members` (the third to the sibling: the TCP probe,
/// `Status`, `Members`) is lost once: asked again, not a failed start.
#[test]
fn listing_the_members_is_retried() {
    let _w = watchdog("listing_the_members_is_retried", TEST_LIMIT);
    let mut tb = ClusterTestbed::new(1, exts());
    let cluster_id = tb.client(1).admin_status().unwrap().cluster_id;
    let via = proxy_dropping(tb.node(1).addr(), 3);
    let cfg = tb.node_config(
        2,
        InitMode::BootstrapOrJoin(spec(vec![via], Duration::from_secs(20))),
    );
    tb.add_node(2, cfg, exts()).unwrap();
    assert_eq!(tb.client(2).admin_status().unwrap().cluster_id, cluster_id);
}

/// Something at the recorded address accepts connections but does not
/// answer: it may be a live, slow member, so it is not removed. Once the
/// address is closed, the same start rejoins.
#[test]
fn a_silent_member_at_the_recorded_address_is_not_removed() {
    let _w = watchdog(
        "a_silent_member_at_the_recorded_address_is_not_removed",
        TEST_LIMIT,
    );
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    let (ep1, ep2, ep3) = (
        tb.node(1).endpoint(),
        tb.node(2).endpoint(),
        tb.node(3).endpoint(),
    );
    let cluster_id = tb.client(2).admin_status().unwrap().cluster_id;
    let addr1 = tb.node(1).addr();
    tb.node_mut(1).stop();
    let dir = tb.node(1).data_dir().to_path_buf();
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    // Bound and listening (the OS completes the handshake), never accepted.
    tb.node_mut(1).release_addrs();
    let hung = std::net::TcpListener::bind(addr1).unwrap();
    {
        let cfg = tb.node_mut(1).config_mut();
        cfg.init = InitMode::BootstrapOrJoin(spec(vec![ep2, ep3], Duration::from_secs(3)));
        cfg.advertise = Some(ep1);
    }
    let r = tb.node_mut(1).try_restart();
    assert!(
        tb.membership(2).0.contains(&1),
        "node 1 is still a voter: {:?}",
        tb.membership(2)
    );
    let e = r.unwrap_err().to_string();
    assert!(e.contains("it is not removed"), "{e}");
    assert!(e.contains("cluster remove 1"), "recovery steps: {e}");

    drop(hung);
    tb.node_mut(1).restart();
    assert_eq!(tb.client(1).admin_status().unwrap().cluster_id, cluster_id);
    tb.wait_voters(&[1, 2, 3], CLUSTER_WAIT);
}

#[test]
fn other_ordinals_join_and_initialized_ordinal_0_restarts() {
    let _w = watchdog(
        "other_ordinals_join_and_initialized_ordinal_0_restarts",
        TEST_LIMIT,
    );
    let mut tb = ClusterTestbed::new(1, exts());
    let ep1 = tb.node(1).endpoint();
    let cluster_id = tb.client(1).admin_status().unwrap().cluster_id;
    let mut s = spec(vec![], Duration::from_secs(20));
    s.ordinal = 1;
    s.join.peer = ep1.clone();
    let cfg = tb.node_config(2, InitMode::BootstrapOrJoin(s));
    tb.add_node(2, cfg, exts()).unwrap();
    assert_eq!(tb.client(2).admin_status().unwrap().cluster_id, cluster_id);
    tb.wait_voters(&[1, 2], CLUSTER_WAIT);
    // Node 1 restarted as ordinal 0 with an initialized directory: a
    // restart, whatever the siblings say (here: node 2, same cluster).
    tb.node_mut(1).stop();
    tb.node_mut(1).config_mut().init =
        InitMode::BootstrapOrJoin(spec(vec![tb.node(2).endpoint()], Duration::from_secs(20)));
    tb.node_mut(1).restart();
    assert_eq!(tb.client(1).admin_status().unwrap().cluster_id, cluster_id);
    tb.wait_voters(&[1, 2], CLUSTER_WAIT);
}
