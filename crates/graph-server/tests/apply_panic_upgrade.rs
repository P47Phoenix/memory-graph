//! Issue #443, the upgrade: a cluster whose Raft log already holds a
//! committed entry that an older binary could not apply (its extractor
//! panicked in the apply, so every node's Raft core stopped and every
//! restart stopped again) recovers on the fixed binary: the entry replays
//! with the panicking file failed, and every node agrees.
//!
//! The older binary is this one with the containment switched off
//! (`graph_store::testing_contain_extractor_panics`), which is process-wide:
//! that is why this test has a test binary of its own. Keep it the only
//! test here.
mod support;
use support::*;

use graph_server::testing::{ClusterTestbed, CLUSTER_WAIT};
use graph_store::conformance::{extractor_panic_batch, panicking_extractors};
use graph_store::{BatchFile, IndexOptions, Store, ORIGIN_DIRECTORY};
use std::time::Duration;

fn batch_files(batch: &[(String, Vec<u8>)]) -> Vec<BatchFile<'_>> {
    batch
        .iter()
        .map(|(p, b)| BatchFile {
            path: p,
            bytes: b,
            origin: Some(ORIGIN_DIRECTORY),
            ..Default::default()
        })
        .collect()
}

/// `""` on node `id`'s listener: `Ok(true)` while SERVING.
fn serving(tb: &ClusterTestbed, id: u64) -> Result<bool, graph_store::StoreError> {
    graph_client::probe_health(&tb.node(id).endpoint(), "", Duration::from_secs(5))
}

#[test]
fn a_log_poisoned_by_an_older_binary_replays_cleanly() {
    let _w = watchdog(
        "a_log_poisoned_by_an_older_binary_replays_cleanly",
        Duration::from_secs(600),
    );
    let mut tb = ClusterTestbed::new(3, panicking_extractors());
    tb.form();
    let warm: Vec<_> = (0..3).map(small_file).collect();
    index_files(&tb.client(tb.leader()), "o", "w", &warm);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);

    // The older binary: the apply of the entry panics on every node and
    // each Raft core stops. The write is never answered as applied.
    graph_store::testing_contain_extractor_panics(false);
    let batch = extractor_panic_batch();
    let c = tb.client(tb.leader());
    let r = c.index_batch("o", "r", &batch_files(&batch), IndexOptions::default());
    assert!(r.is_err(), "{r:?}");
    for id in tb.ids() {
        tb.node(id).wait_fatal(CLUSTER_WAIT);
        // A node whose Raft core stopped does not report SERVING.
        assert_eq!(serving(&tb, id).ok(), Some(false), "node {id}");
    }
    drop(c);

    // Restarting it as it was: the committed entry replays and the node
    // stops again (or refuses to start), every time.
    for id in tb.ids() {
        tb.node_mut(id).kill();
    }
    let mut started = Vec::new();
    for id in tb.ids() {
        match tb.node_mut(id).try_restart() {
            Ok(()) => started.push(id),
            // Its start replays the committed entry itself.
            Err(e) => assert!(e.to_string().contains("extractor panic"), "node {id}: {e}"),
        }
    }
    for id in started {
        tb.node(id).wait_fatal(CLUSTER_WAIT);
    }

    // The fixed binary: the same log replays, the file fails alone.
    for id in tb.ids() {
        tb.node_mut(id).kill();
    }
    graph_store::testing_contain_extractor_panics(true);
    for id in tb.ids() {
        tb.node_mut(id).restart();
    }
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let d = tempfile::tempdir().unwrap();
    let oracle = graph_store::open_store(&d.path().join("o.redb"), panicking_extractors()).unwrap();
    index_files(oracle.as_ref(), "o", "w", &warm);
    let out = oracle
        .index_batch("o", "r", &batch_files(&batch), IndexOptions::default())
        .unwrap();
    assert_eq!(out.iter().filter(|r| r.is_err()).count(), 2);
    for id in tb.ids() {
        let m = tb.node(id).raft().unwrap().metrics();
        assert!(m.running_state.is_ok(), "node {id}: {:?}", m.running_state);
        assert_eq!(
            summary(&tb.client(id)),
            summary(oracle.as_ref()),
            "node {id}"
        );
        assert_eq!(serving(&tb, id).ok(), Some(true), "node {id}");
    }
    // And it takes writes again.
    let c = tb.client(tb.leader());
    c.index_bytes("o", "r", "after.panic", b"fine", None)
        .unwrap();
}
