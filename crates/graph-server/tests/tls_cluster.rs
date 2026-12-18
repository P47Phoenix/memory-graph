//! A cluster with TLS on every node (ADR 0016, issue #403): Raft
//! replication between TLS peers, a write forwarded by a TLS follower, and
//! a learner that joins through a TLS follower (the `Join` forwarded to the
//! leader) and catches up. Every node uses the `server-p256` fixture
//! (SAN `127.0.0.1` and `localhost`) and trusts `ca-p256` for its peers.
mod support;
use support::*;

use graph_client::tls::{TlsClient, TlsOptions};
use graph_core::NodeKind;
use graph_server::testing::{ClusterTestbed, CLUSTER_WAIT};
use graph_server::tls::TlsConfig;
use graph_server::{InitMode, JoinSpec};
use graph_store::conformance::run_differential;
use graph_store::{Store, StoreRead};
use std::time::{Duration, Instant};

fn node_tls() -> TlsConfig {
    TlsConfig {
        peer_ca: Some(cert("ca-p256")),
        ..TlsConfig::new(cert("server-p256"), key("server-p256"))
    }
}

fn client_tls() -> TlsClient {
    TlsClient::from_options(&TlsOptions {
        ca: Some(cert("ca-p256")),
        ..TlsOptions::default()
    })
    .expect("client TLS options")
}

/// `n` nodes, every one with TLS, and a testbed client that dials them
/// over `https://`.
fn tls_testbed(n: usize) -> ClusterTestbed {
    let mut tb = ClusterTestbed::with_config(n, exts(), |_, c| c.tls = Some(node_tls()));
    tb.set_client_tls(Some(client_tls()));
    tb
}

fn files() -> Vec<(String, Vec<u8>)> {
    let mut f = files_under(&corpus_root().join("anyhow"));
    f.truncate(40);
    f.extend((0..10).map(small_file));
    f
}

/// Three TLS nodes form one cluster (Raft over TLS), replicate an index,
/// and every node answers like an embedded index of the same files.
#[test]
fn three_tls_nodes_replicate_and_answer_identically() {
    let _w = watchdog(
        "three_tls_nodes_replicate_and_answer_identically",
        TEST_LIMIT,
    );
    let mut tb = tls_testbed(3);
    tb.form();
    let files = files();
    index_files(&tb.client(tb.leader()), "o", "r", &files);
    let d = tempfile::tempdir().unwrap();
    let embedded = oracle(d.path());
    index_files(embedded.as_ref(), "o", "r", &files);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let want = summary(embedded.as_ref());
    // summary(): counts of Org, Repo, File, Symbol, Token.
    assert_eq!(want.0[2], files.len());
    for id in tb.ids() {
        assert_eq!(summary(&tb.client(id)), want, "node {id}");
    }
    run_differential(embedded.as_ref(), &replica(&tb, 2));
    run_differential(&replica(&tb, 1), &replica(&tb, 3));
}

/// A write sent to a TLS follower is forwarded to the leader over TLS and
/// replicated to every node.
#[test]
fn a_write_to_a_tls_follower_is_forwarded() {
    let _w = watchdog("a_write_to_a_tls_follower_is_forwarded", TEST_LIMIT);
    let mut tb = tls_testbed(3);
    tb.form();
    let leader = tb.leader();
    let f = tb.ids().into_iter().find(|i| *i != leader).unwrap();
    let c = tb.client(f);
    let (p, b) = small_file(0);
    c.index_bytes("o", "r", &p, &b, None).unwrap();
    assert_eq!(c.hello().node_id, f, "the client stayed on the follower");
    assert_eq!(c.admin_status().unwrap().writes_forwarded_total, 1);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    for id in tb.ids() {
        assert_eq!(
            tb.client(id).count_nodes(NodeKind::File).unwrap(),
            1,
            "node {id}"
        );
    }
}

/// A TLS learner joins through a TLS follower: the follower forwards the
/// `Join` to the leader, which adds it as a learner over TLS, and the
/// learner catches up to the same answers.
#[test]
fn a_tls_learner_joins_through_a_follower_and_catches_up() {
    let _w = watchdog(
        "a_tls_learner_joins_through_a_follower_and_catches_up",
        TEST_LIMIT,
    );
    let mut tb = tls_testbed(3);
    tb.form();
    let files: Vec<_> = (0..8).map(small_file).collect();
    index_files(&tb.client(tb.leader()), "o", "r", &files);
    let leader = tb.leader();
    let f = tb.ids().into_iter().find(|i| *i != leader).unwrap();
    let mut spec = JoinSpec::new(tb.node(f).endpoint());
    spec.auto_promote = false;
    spec.timeout = Duration::from_secs(20);
    let mut cfg = tb.node_config(4, InitMode::Join(spec));
    cfg.tls = Some(node_tls());
    tb.add_node(4, cfg, exts())
        .expect("node 4 joins through a follower");
    let deadline = Instant::now() + CLUSTER_WAIT;
    loop {
        let (voters, learners) = tb.membership(tb.leader());
        if learners.contains(&4) {
            assert_eq!(voters.len(), 3, "{voters:?}");
            break;
        }
        assert!(Instant::now() < deadline, "node 4 never became a learner");
        std::thread::sleep(Duration::from_millis(20));
    }
    // A write after the join reaches the learner too.
    let (p, b) = small_file(99);
    tb.client(tb.leader())
        .index_bytes("o", "r", &p, &b, None)
        .unwrap();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let want = summary(&tb.client(tb.leader()));
    assert_eq!(summary(&tb.client(4)), want);
    assert_eq!(want.0[2], 9, "files");
}
