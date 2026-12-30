//! Stage B (ADR 0004 D5-D7, epic story 21): replication through the
//! in-process `ClusterTestbed`. Every wait has a hard timeout; failures are
//! injected through deterministic hooks (failpoints, the fault plan, a fake
//! disk probe), never by sleeping and hoping.
mod support;
use support::*;

use graph_client::RemoteStore;
use graph_core::{Extractor, NodeKind};
use graph_server::raft::log_store::AppendEvent;
use graph_server::testing::{ClusterTestbed, TestServer, CLUSTER_WAIT, TEST_RAFT};
use graph_server::{InitMode, RaftSettings, ServeConfig};
use graph_store::conformance::run_differential;
use graph_store::{
    BatchFile, Hit, IndexOptions, Query, RepoInfo, Store, StoreError, StoreRead, SymbolHit,
    SymbolQuery, ORIGIN_DIRECTORY,
};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A > 1 MiB JavaScript file (the corpus has none that large).
fn big_js() -> Vec<u8> {
    let mut s = String::new();
    let mut i = 0;
    while s.len() < (1 << 20) + 4096 {
        s.push_str(&format!("function f{i}(a) {{ return a + {i}; }}\n"));
        i += 1;
    }
    s.into_bytes()
}

/// Three languages from the vendored corpus (Rust, C#, TypeScript/HTML).
const CORPUS_REPOS: [&str; 3] = ["anyhow", "rebus-rabbitmq", "conduit-ui"];

/// The corpus repos plus one file over 1 MiB.
fn index_corpus_subset(s: &dyn Store) {
    for repo in CORPUS_REPOS {
        index_files(s, "corpus", repo, &files_under(&corpus_root().join(repo)));
    }
    index_files(s, "corpus", "big", &[("big.js".to_string(), big_js())]);
}

/// Settings for tests that snapshot and purge often.
fn snappy() -> RaftSettings {
    RaftSettings {
        snapshot_log_entries: 5,
        log_keep_entries: 2,
        purge_batch_size: 1,
        ..TEST_RAFT
    }
}

/// What a corpus store answers, for comparing replicas: counts and
/// `describe`, a spread of searches at several grains and symbol searches
/// (limited), and the exact tokens of every 16th file of every corpus repo
/// plus the big one. (`run_differential` walks every node from the roots,
/// which over a whole corpus is minutes of RPCs, so it runs on the
/// replicas after the corpus is pruned.)
type TokenRow = (
    String,
    Option<graph_core::Span>,
    Option<graph_core::TokenClass>,
);

#[derive(Debug, PartialEq)]
struct CorpusAnswers {
    summary: (Vec<usize>, Vec<RepoInfo>),
    searches: Vec<Vec<Hit>>,
    symbols: Vec<Vec<SymbolHit>>,
    tokens: Vec<Option<Vec<TokenRow>>>,
}

fn corpus_answers(s: &dyn StoreRead) -> CorpusAnswers {
    use graph_store::Grain;
    let mut searches = Vec::new();
    for text in ["fn", "class", "Error", "impl"] {
        for grain in [Grain::Token, Grain::Symbol, Grain::Class, Grain::File] {
            let mut q = Query::new(text);
            q.grain = grain;
            q.limit = Some(100);
            searches.push(s.search(&q).unwrap());
        }
    }
    let symbols = ["new*", "Error", "f1*"]
        .iter()
        .map(|pat| {
            let mut q = SymbolQuery::new(*pat);
            q.limit = Some(100);
            s.search_symbols(&q).unwrap()
        })
        .collect();
    let tok = |repo: &str, path: &str| {
        s.file_tokens("corpus", repo, path).unwrap().map(|v| {
            v.into_iter()
                .map(|n| (n.name, n.span, n.token_class))
                .collect::<Vec<_>>()
        })
    };
    let mut tokens = Vec::new();
    for repo in CORPUS_REPOS {
        for (path, _) in files_under(&corpus_root().join(repo)).iter().step_by(16) {
            tokens.push(tok(repo, path));
        }
    }
    let big = tok("big", "big.js");
    assert!(
        big.as_ref().is_some_and(|t| t.len() > 10_000),
        "the > 1 MiB file"
    );
    tokens.push(big);
    CorpusAnswers {
        summary: summary(s),
        searches,
        symbols,
        tokens,
    }
}

/// Remove the corpus again (a replicated `prune` of every repo, then a
/// replicated `vacuum`).
fn prune_corpus(s: &dyn Store) {
    for repo in CORPUS_REPOS.iter().chain(["big"].iter()) {
        let removed = s
            .prune_files("corpus", repo, &HashSet::new(), false)
            .unwrap();
        assert!(!removed.is_empty(), "{repo}");
    }
    s.vacuum().unwrap();
}

#[test]
fn three_nodes_replicate_and_answer_identically() {
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    let leader = tb.client(tb.leader());
    index_corpus_subset(&leader);
    let d = tempfile::tempdir().unwrap();
    let embedded = oracle(d.path());
    index_corpus_subset(embedded.as_ref());
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    // Every replica holds the same corpus as the embedded oracle.
    let want = corpus_answers(embedded.as_ref());
    for id in tb.ids() {
        assert!(
            corpus_answers(&tb.client(id)) == want,
            "node {id} answers differently from the embedded oracle"
        );
    }
    // Prune and vacuum replicate too; then the full differential harness
    // (its own seed, every grain, traversal) on the replicas.
    prune_corpus(&leader);
    prune_corpus(embedded.as_ref());
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    for id in tb.ids() {
        assert_eq!(
            summary(&tb.client(id)),
            summary(embedded.as_ref()),
            "node {id} after prune"
        );
    }
    run_differential(&replica(&tb, 1), &replica(&tb, 3));
    run_differential(embedded.as_ref(), &replica(&tb, 2));
}

/// The differential harness writes through one replica and compares it with
/// the other: [`Replica`] waits for both, even if one applies slowly.
#[test]
fn the_differential_harness_waits_for_a_slow_follower() {
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    let leader = tb.leader();
    let slow = tb.ids().into_iter().find(|i| *i != leader).unwrap();
    let hook: graph_store::MarkedCommitHook = std::sync::Arc::new(|_| {
        std::thread::sleep(Duration::from_millis(60));
        Ok(())
    });
    tb.node(slow)
        .slot()
        .unwrap()
        .set_marked_commit_hook(Some(hook));
    run_differential(&replica(&tb, slow), &replica(&tb, leader));
}

/// Issue #323: a delete sent to a follower is forwarded to the leader,
/// replicated, and applied on every node; other orgs are untouched. A dry
/// run on a follower is answered locally and changes nothing.
#[test]
fn delete_sent_to_a_follower_applies_everywhere() {
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    let leader = tb.leader();
    let files: Vec<_> = (0..4).map(small_file).collect();
    for (o, r) in [("gone", "a"), ("gone", "b"), ("keep", "a"), ("keep", "b")] {
        index_files(&tb.client(leader), o, r, &files);
    }
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let follower = tb.ids().into_iter().find(|i| *i != leader).unwrap();
    let f = tb.client(follower);
    let dry = f.delete_scope("gone", None, true).unwrap();
    assert_eq!(dry.repos, ["a", "b"]);
    assert_eq!(dry.files, 8);
    assert!(dry.org_removed);
    let before = summary(&tb.client(leader));
    assert_eq!(before.1.len(), 4, "the dry run changed nothing");
    // A repo, then the org, both through the follower.
    let st = f.delete_scope("keep", Some("b"), false).unwrap();
    assert_eq!((st.repos.len(), st.files, st.org_removed), (1, 4, false));
    let st = f.delete_scope("gone", None, false).unwrap();
    assert_eq!(st, dry, "the real run removed what the dry run named");
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let want = summary(&tb.client(leader));
    assert_eq!(want.1.len(), 1, "{:?}", want.1);
    assert_eq!(
        (want.1[0].org.as_str(), want.1[0].repo.as_str()),
        ("keep", "a")
    );
    assert_eq!(want.1[0].files, 4);
    for id in tb.ids() {
        let c = tb.client(id);
        assert_eq!(summary(&c), want, "node {id}");
        assert!(
            c.describe(Some("gone"), None).unwrap().is_empty(),
            "node {id}"
        );
        assert!(
            c.roots().unwrap().iter().all(|n| n.name != "gone"),
            "node {id}"
        );
        let mut q = Query::new("x");
        q.org = Some("gone".into());
        assert!(c.search(&q).unwrap().is_empty(), "node {id}");
        let mut sq = SymbolQuery::new("*");
        sq.org = Some("gone".into());
        assert!(c.search_symbols(&sq).unwrap().is_empty(), "node {id}");
    }
    // Retrying is a no-op on every node.
    assert_eq!(
        f.delete_scope("gone", None, false).unwrap(),
        graph_store::DeleteStats::default()
    );
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    for id in tb.ids() {
        assert_eq!(summary(&tb.client(id)), want, "node {id} after the retry");
    }
}

#[test]
fn leader_loss_elects_and_writes_resume() {
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    let old = tb.leader();
    let files: Vec<_> = (0..5).map(small_file).collect();
    index_files(&tb.client(old), "o", "r", &files);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let survivors: Vec<u64> = tb.ids().into_iter().filter(|i| *i != old).collect();
    // Readers on the survivors, LOCAL, for the whole election.
    let stop = Arc::new(AtomicBool::new(false));
    let failures = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));
    let readers: Vec<_> = survivors
        .iter()
        .map(|id| {
            let c = tb.client(*id);
            let (stop, failures, reads) =
                (Arc::clone(&stop), Arc::clone(&failures), Arc::clone(&reads));
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match c.count_nodes(NodeKind::File) {
                        Ok(n) => {
                            assert!((5..=8).contains(&n), "{n} files");
                            reads.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(e) => {
                            eprintln!("read failed: {e}");
                            failures.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
            })
        })
        .collect();
    tb.node_mut(old).stop();
    let new = tb.leader();
    assert_ne!(new, old);
    let more: Vec<_> = (5..8).map(small_file).collect();
    index_files(&tb.client(new), "o", "r", &more);
    stop.store(true, Ordering::SeqCst);
    for r in readers {
        r.join().unwrap();
    }
    assert_eq!(failures.load(Ordering::SeqCst), 0, "LOCAL reads failed");
    assert!(reads.load(Ordering::SeqCst) > 0);
    tb.node_mut(old).restart();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert_eq!(summary(&tb.client(old)), summary(&tb.client(new)));
    assert_eq!(tb.client(old).count_nodes(NodeKind::File).unwrap(), 8);
}

#[test]
fn laggard_catches_up_by_install_snapshot() {
    let mut tb = ClusterTestbed::with_config(3, exts(), |_, c| c.raft = Some(snappy()));
    tb.form();
    let leader = tb.leader();
    let laggard = tb.ids().into_iter().find(|i| *i != leader).unwrap();
    let c = tb.client(leader);
    index_files(&c, "o", "r", &[small_file(0)]);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let behind = tb
        .node(laggard)
        .raft()
        .unwrap()
        .metrics()
        .last_log_index
        .unwrap();
    tb.node_mut(laggard).stop();
    // One entry per file: enough to snapshot and purge past the laggard.
    // Under load the two survivors may hold an election meanwhile; a write
    // refused with a transient `NoLeader` is retried (#370).
    for i in 1..20 {
        let deadline = Instant::now() + CLUSTER_WAIT;
        loop {
            match c.index_bytes("o", "r", &small_file(i).0, &small_file(i).1, None) {
                Ok(_) => break,
                Err(e @ graph_store::StoreError::NoLeader { .. }) => {
                    assert!(Instant::now() < deadline, "write {i}: {e}");
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("write {i}: {e}"),
            }
        }
    }
    let raft = tb.node(leader).raft().unwrap().raft.clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let m = rt.block_on(async {
        raft.wait(Some(CLUSTER_WAIT))
            .metrics(
                |m| m.purged.is_some_and(|p| p.index > behind),
                "the leader purged past the laggard",
            )
            .await
            .unwrap()
    });
    // QA 6: the purge keeps `log_keep_entries` entries below the snapshot.
    let (purged, snap) = (m.purged.unwrap().index, m.snapshot.unwrap().index);
    assert!(
        purged + snappy().log_keep_entries <= snap,
        "purged {purged} with the snapshot at {snap} keeps fewer than {} entries",
        snappy().log_keep_entries
    );
    // QA 9 / D8: while the laggard installs the snapshot, its LOCAL reads
    // answer UNAVAILABLE (the client moves on) instead of waiting. The
    // install is held at a gate to observe that deterministically.
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let gate_state = Mutex::new(Some((entered_tx, release_rx)));
    tb.node_mut(laggard).config_mut().install_gate = Some(Arc::new(move || {
        // Only the first install waits.
        if let Some((entered, release)) = gate_state.lock().unwrap().take() {
            entered.send(()).unwrap();
            release.recv().unwrap();
        }
    }));
    tb.node_mut(laggard).restart();
    entered_rx
        .recv_timeout(CLUSTER_WAIT)
        .expect("the laggard started installing the snapshot");
    let mut cfg = graph_client::ClientConfig::new(tb.node(laggard).endpoint());
    // One endpoint: the client retries UNAVAILABLE for its read budget,
    // then reports it (the gate holds the install for all of it).
    cfg.retry.budget = Duration::from_millis(300);
    let e = RemoteStore::connect(cfg)
        .unwrap()
        .count_nodes(NodeKind::File)
        .unwrap_err();
    assert!(
        matches!(e, StoreError::Locked(ref m) if m.contains("snapshot")),
        "a read during the install: {e:?}"
    );
    release_tx.send(()).unwrap();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert!(
        tb.node(laggard).raft().unwrap().snapshots_installed() >= 1,
        "the laggard caught up through InstallSnapshot"
    );
    assert_eq!(summary(&tb.client(laggard)), summary(&tb.client(leader)));
    assert_eq!(tb.client(laggard).count_nodes(NodeKind::File).unwrap(), 20);
    run_differential(&replica(&tb, laggard), &replica(&tb, leader));
}

/// #151, a cluster upgrade: the leader's current snapshot predates the
/// upgrade (an older, upgradable store format in its file and sidecar). A
/// lagging follower installs it and upgrades it in place; after the leader
/// restarts it replaces the old snapshot with a fresh one.
#[test]
fn laggard_installs_a_pre_upgrade_snapshot_and_the_leader_rebuilds_it_on_restart() {
    // No policy builds: the one snapshot is taken on demand below, so the
    // aged pair is certainly the one the leader sends.
    let manual = RaftSettings {
        snapshot_log_entries: u64::MAX,
        snapshot_log_bytes: u64::MAX,
        ..snappy()
    };
    let mut tb = ClusterTestbed::with_config(3, exts(), move |_, c| c.raft = Some(manual));
    tb.form();
    let leader = tb.leader();
    let laggard = tb.ids().into_iter().find(|i| *i != leader).unwrap();
    let c = tb.client(leader);
    index_files(&c, "o", "r", &[small_file(0)]);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let behind = tb
        .node(laggard)
        .raft()
        .unwrap()
        .metrics()
        .last_log_index
        .unwrap();
    tb.node_mut(laggard).stop();
    for i in 1..20 {
        c.index_bytes("o", "r", &small_file(i).0, &small_file(i).1, None)
            .unwrap();
    }
    let raft = tb.node(leader).raft().unwrap().raft.clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let node = tb.node(leader).raft().unwrap().clone();
    rt.block_on(async {
        node.snapshot_now(CLUSTER_WAIT).await.unwrap();
        raft.wait(Some(CLUSTER_WAIT))
            .metrics(
                |m| m.purged.is_some_and(|p| p.index > behind),
                "the leader purged past the laggard",
            )
            .await
            .unwrap()
    });
    drop((node, raft));
    // Age the leader's current snapshot (nothing streams it: the laggard
    // is down and the other follower is current).
    let old = *graph_store::UPGRADABLE_SCHEMA_VERSIONS.last().unwrap();
    let snaps = tb.data_dir(leader).join("snapshots");
    let current = || {
        let mut metas: Vec<_> = std::fs::read_dir(&snaps)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.extension().is_some_and(|x| x == "meta")
                    && p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("snap-")
            })
            .collect();
        assert_eq!(metas.len(), 1, "{metas:?}");
        let data = metas.pop().unwrap().with_extension("redb");
        let side = graph_server::raft::snapshot_dir::read_sidecar(&data).unwrap();
        (side, data)
    };
    let (before, data) = current();
    graph_server::testing::age_snapshot(&data, Some(old), None).unwrap();
    assert_eq!(graph_store::detect_format(&data).unwrap(), Some(old));
    tb.node_mut(laggard).restart();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert!(
        tb.node(laggard).raft().unwrap().snapshots_installed() >= 1,
        "the laggard caught up through InstallSnapshot"
    );
    // The leader still has only the aged pair: that is what it sent.
    let (sent, _) = current();
    assert_eq!(
        (sent.index, sent.store_format_version),
        (before.index, old),
        "the leader's snapshot was replaced before it was sent"
    );
    assert_eq!(tb.client(laggard).count_nodes(NodeKind::File).unwrap(), 20);
    assert_eq!(summary(&tb.client(laggard)), summary(&tb.client(leader)));
    // The laggard's own pair (the installed one) is in this build's format.
    let lag_snaps = tb.data_dir(laggard).join("snapshots");
    let lag_side = std::fs::read_dir(&lag_snaps)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            p.extension().is_some_and(|x| x == "redb")
                && p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("snap-")
        })
        .map(|p| graph_server::raft::snapshot_dir::read_sidecar(&p).unwrap())
        .unwrap();
    // No policy builds anywhere: the laggard's only pair is the one it
    // installed (the aged one's log id), upgraded to this build's format.
    assert_eq!(
        (lag_side.index, lag_side.term, &lag_side.snapshot_id),
        (before.index, before.term, &before.snapshot_id)
    );
    assert_eq!(lag_side.store_format_version, graph_store::SCHEMA_VERSION);
    // A restart of the old leader replaces its aged snapshot.
    tb.node_mut(leader).stop();
    tb.node_mut(leader).restart();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let (fresh, data) = current();
    assert_eq!(fresh.store_format_version, graph_store::SCHEMA_VERSION);
    assert!(fresh.index >= before.index);
    assert_eq!(
        graph_store::detect_format(&data).unwrap(),
        Some(graph_store::SCHEMA_VERSION)
    );
    run_differential(&replica(&tb, laggard), &replica(&tb, leader));
}

/// #151 QA: a restarted node replaces a snapshot made by another build
/// (older format, other extractors) before it serves; with no policy
/// builds, only the start-up repair can have done it.
#[test]
fn a_restart_replaces_a_snapshot_made_by_another_build() {
    let manual = RaftSettings {
        snapshot_log_entries: u64::MAX,
        snapshot_log_bytes: u64::MAX,
        ..snappy()
    };
    let old = *graph_store::UPGRADABLE_SCHEMA_VERSIONS.last().unwrap();
    for (format, hash) in [(Some(old), None), (None, Some("another-build"))] {
        let mut tb = ClusterTestbed::with_config(1, exts(), move |_, c| c.raft = Some(manual));
        tb.form();
        index_files(&tb.client(1), "o", "r", &[small_file(0), small_file(1)]);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let node = tb.node(1).raft().unwrap().clone();
        let (index, _) = rt.block_on(node.snapshot_now(CLUSTER_WAIT)).unwrap();
        drop(node);
        tb.node_mut(1).stop();
        let snaps = tb.data_dir(1).join("snapshots");
        let pair = || {
            let metas: Vec<_> = std::fs::read_dir(&snaps)
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.extension().is_some_and(|x| x == "meta"))
                .collect();
            assert_eq!(metas.len(), 1, "{metas:?}");
            let data = metas[0].with_extension("redb");
            (
                graph_server::raft::snapshot_dir::read_sidecar(&data).unwrap(),
                data,
            )
        };
        let (_, data) = pair();
        graph_server::testing::age_snapshot(&data, format, hash).unwrap();
        tb.node_mut(1).restart();
        let (side, data) = pair();
        assert_eq!(side.index, index, "{format:?} {hash:?}");
        assert_eq!(side.store_format_version, graph_store::SCHEMA_VERSION);
        assert_ne!(side.extractors_hash, "another-build");
        assert_eq!(
            graph_store::detect_format(&data).unwrap(),
            Some(graph_store::SCHEMA_VERSION)
        );
        assert_eq!(tb.client(1).count_nodes(NodeKind::File).unwrap(), 2);
    }
}
#[test]
fn restart_with_persisted_state() {
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    let files: Vec<_> = (0..10).map(small_file).collect();
    index_files(&tb.client(tb.leader()), "o", "r", &files);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let before = summary(&tb.client(1));
    let status = tb.client(1).admin_status().unwrap();
    let members = member_list(&tb.client(1));
    for id in tb.ids() {
        tb.node_mut(id).stop();
    }
    for id in tb.ids() {
        tb.node_mut(id).restart();
    }
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    for id in tb.ids() {
        let c = tb.client(id);
        assert_eq!(summary(&c), before, "node {id}");
        let st = c.admin_status().unwrap();
        assert_eq!(st.cluster_id, status.cluster_id, "node {id}");
        assert!(!st.cluster_id.is_empty());
        assert_eq!(member_list(&c), members, "node {id}");
    }
}

/// Write one batch through the leader and return its log index, checking
/// it is the index the test armed a failpoint for.
fn write_at(tb: &ClusterTestbed, target: u64, files: &[(String, Vec<u8>)]) {
    let c = tb.client(tb.leader());
    index_files(&c, "o", "r", files);
    assert_eq!(
        c.applied_index().load(Ordering::SeqCst),
        target,
        "the batch landed at the armed index"
    );
}

/// The shared body of the two exactly-once crash tests: arm a failpoint on
/// node 2 at the next index, write, see node 2 stop, kill and restart it
/// without the failpoint, and compare it to an embedded oracle.
fn crash_and_replay(arm: impl Fn(&mut ServeConfig, u64), disarm: impl Fn(&mut ServeConfig)) {
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    let warm: Vec<_> = (0..3).map(small_file).collect();
    index_files(&tb.client(tb.leader()), "o", "r", &warm);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert_ne!(tb.leader(), 2, "node 1 bootstrapped and leads");
    let target = tb.leader_last_log_index() + 1;
    tb.node_mut(2).stop();
    arm(tb.node_mut(2).config_mut(), target);
    tb.node_mut(2).restart();
    tb.wait_applied(target - 1, CLUSTER_WAIT);
    let batch: Vec<_> = (3..7).map(small_file).collect();
    write_at(&tb, target, &batch);
    tb.node(2).wait_fatal(CLUSTER_WAIT);
    let m = tb.node(2).raft().unwrap().metrics();
    assert!(
        m.last_log_index.unwrap_or(0) >= target,
        "the entry is in node 2's log"
    );
    assert_eq!(tb.node(2).applied_index(), target - 1, "and not applied");
    tb.node_mut(2).kill();
    disarm(tb.node_mut(2).config_mut());
    tb.node_mut(2).restart();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let c2 = tb.client(2);
    let st = c2.admin_status().unwrap();
    assert_eq!(
        st.applied_index, st.committed_index,
        "last_applied equals committed"
    );
    let d = tempfile::tempdir().unwrap();
    let o = oracle(d.path());
    index_files(o.as_ref(), "o", "r", &warm);
    index_files(o.as_ref(), "o", "r", &batch);
    assert_eq!(summary(&c2), summary(o.as_ref()));
    assert_eq!(
        c2.count_nodes(NodeKind::File).unwrap(),
        7,
        "no duplicate files"
    );
}

#[test]
fn crash_after_log_before_apply_replays_once() {
    crash_and_replay(
        |c, at| c.testing.fail_before_apply = Some(at),
        |c| c.testing.fail_before_apply = None,
    );
}

#[test]
fn kill_during_apply_reapplies_exactly_once() {
    crash_and_replay(
        |c, at| c.testing.fail_in_apply_txn = Some(at),
        |c| c.testing.fail_in_apply_txn = None,
    );
}

#[test]
fn acked_write_survives_killing_every_node() {
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    let files: Vec<_> = (0..6).map(small_file).collect();
    // Acknowledged: the call returned, with the log index of its entry.
    let c = tb.client(tb.leader());
    index_files(&c, "o", "r", &files);
    let acked = c.applied_index().load(Ordering::SeqCst);
    assert!(acked > 0, "the write reported its log index");
    // Killed the moment the write returned (no status call in between).
    for id in tb.ids() {
        tb.node_mut(id).kill();
    }
    drop(c);
    for id in tb.ids() {
        tb.node_mut(id).restart();
    }
    tb.wait_applied(acked, CLUSTER_WAIT);
    for id in tb.ids() {
        let c = tb.client(id);
        for (path, _) in &files {
            assert!(
                c.file_tokens("o", "r", path).unwrap().is_some(),
                "node {id} lost {path}"
            );
        }
    }
}

#[test]
fn durability_order_log_flushed_after_commit() {
    type Events = Arc<Mutex<Vec<AppendEvent>>>;
    let logs: Vec<Events> = (0..3).map(|_| Events::default()).collect();
    let l2 = logs.clone();
    let mut tb = ClusterTestbed::with_config(3, exts(), move |id, c| {
        let log = Arc::clone(&l2[id as usize - 1]);
        c.append_observer = Some(Arc::new(move |e| log.lock().unwrap().push(e)));
    });
    tb.form();
    for i in 0..5 {
        let f = small_file(i);
        tb.client(tb.leader())
            .index_bytes("o", "r", &f.0, &f.1, None)
            .unwrap();
    }
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    for (i, log) in logs.iter().enumerate() {
        let ev = log.lock().unwrap().clone();
        assert!(ev.len() >= 10, "node {} saw appends: {ev:?}", i + 1);
        for pair in ev.chunks(2) {
            match pair {
                [AppendEvent::Committed { last_index: a }, AppendEvent::Flushed { last_index: b }] =>
                {
                    assert_eq!(a, b)
                }
                other => panic!("node {}: flushed before commit: {other:?}", i + 1),
            }
        }
    }
}

#[test]
fn snapshot_file_is_consistent_and_restorable() {
    let tb = ClusterTestbed::new(1, exts());
    let c = tb.client(1);
    index_corpus_subset(&c);
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("backup.redb");
    let info = c.admin_trigger_snapshot(Some(&out)).unwrap();
    assert_eq!(std::fs::metadata(&out).unwrap().len(), info.size);
    assert!(info.last_applied_index > 0);
    let src = c.admin_status().unwrap();
    let cfg = ServeConfig::for_data_dir(
        d.path().join("restored"),
        "127.0.0.1:0".parse().unwrap(),
        InitMode::Bootstrap {
            restore: Some(out.clone()),
        },
        Some(1),
    );
    let restored = TestServer::try_start_config(cfg, exts()).unwrap();
    let r = RemoteStore::connect(graph_client::ClientConfig::new(restored.endpoint())).unwrap();
    let st = r.admin_status().unwrap();
    assert_ne!(st.cluster_id, src.cluster_id, "a restore is a new cluster");
    assert!(
        st.last_log_index < 5 && st.last_log_index < src.last_log_index,
        "the log starts fresh: {} vs {}",
        st.last_log_index,
        src.last_log_index
    );
    assert!(
        corpus_answers(&r) == corpus_answers(&c),
        "the restored node answers differently from the source"
    );
}

#[test]
fn bootstrap_is_idempotent_on_restart() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("n1");
    let cfg = |init| ServeConfig::for_data_dir(&dir, "127.0.0.1:0".parse().unwrap(), init, Some(1));
    let boot = InitMode::Bootstrap { restore: None };
    let mut s = TestServer::try_start_config(cfg(boot.clone()), exts()).unwrap();
    let c = RemoteStore::connect(graph_client::ClientConfig::new(s.endpoint())).unwrap();
    c.index_bytes("o", "r", "a.rs", b"fn a() {}", None).unwrap();
    let first = c.admin_status().unwrap();
    drop(c);
    s.stop();
    for init in [boot, InitMode::Restart, InitMode::Uninitialized] {
        let s = TestServer::try_start_config(cfg(init.clone()), exts()).unwrap();
        let c = RemoteStore::connect(graph_client::ClientConfig::new(s.endpoint())).unwrap();
        let st = c.admin_status().unwrap();
        assert_eq!(st.cluster_id, first.cluster_id, "{init:?}");
        assert_eq!(st.members, first.members, "{init:?}");
        assert!(st.last_log_index >= first.last_log_index, "{init:?}");
        assert_eq!(c.count_nodes(NodeKind::File).unwrap(), 1, "{init:?}");
    }
}

#[test]
fn empty_dir_without_flags_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("n");
    let cfg = ServeConfig::for_data_dir(
        &dir,
        "127.0.0.1:0".parse().unwrap(),
        InitMode::Restart,
        Some(1),
    );
    let e = TestServer::try_start_config(cfg, exts())
        .err()
        .expect("refused");
    assert!(
        matches!(e, StoreError::Rejected(ref m) if m.contains("--bootstrap")),
        "{e:?}"
    );
    assert!(!dir.join("node.json").exists() && !dir.join("graph.redb").exists());
}

#[test]
fn node_id_mismatch_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("n");
    let addr = "127.0.0.1:0".parse().unwrap();
    let boot = InitMode::Bootstrap { restore: None };
    drop(
        TestServer::try_start_config(
            ServeConfig::for_data_dir(&dir, addr, boot.clone(), Some(1)),
            exts(),
        )
        .unwrap(),
    );
    let e =
        TestServer::try_start_config(ServeConfig::for_data_dir(&dir, addr, boot, Some(2)), exts())
            .err()
            .expect("refused");
    let m = e.to_string();
    assert!(m.contains("node 1") && m.contains("--node-id 2"), "{m}");
    // Without --node-id the recorded one is used.
    drop(
        TestServer::try_start_config(
            ServeConfig::for_data_dir(&dir, addr, InitMode::Restart, None),
            exts(),
        )
        .unwrap(),
    );
}

/// The headers a Raft peer sends (protocol version, cluster id, extractor
/// version set hash), for raw `Raft` RPCs in tests.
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
        if !self.cluster.is_empty() {
            md.insert("mg-cluster-id", self.cluster.parse().unwrap());
        }
        if !self.hash.is_empty() {
            md.insert("mg-extractors-hash", self.hash.parse().unwrap());
        }
        Ok(req)
    }
}

/// Dev review 12 and 7: Raft traffic from a node with other extractors,
/// from another cluster, or naming no cluster at all is refused
/// (`FAILED_PRECONDITION`) before Raft sees it; the node keeps leading.
#[test]
fn raft_rpcs_from_other_extractors_or_clusters_are_refused() {
    use graph_proto::pb;
    let d = tempfile::tempdir().unwrap();
    let s = TestServer::try_start_config(
        ServeConfig::for_data_dir(
            d.path().join("n"),
            "127.0.0.1:0".parse().unwrap(),
            InitMode::Bootstrap { restore: None },
            Some(1),
        ),
        exts(),
    )
    .unwrap();
    let c = RemoteStore::connect(graph_client::ClientConfig::new(s.endpoint())).unwrap();
    let me = c.admin_status().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let endpoint = format!("http://{}", s.endpoint());
    let vote = pb::VoteRequest {
        vote: Some(pb::RaftVote {
            term: me.current_term + 5,
            node_id: 9,
            committed: false,
        }),
        last_log_id: None,
    };
    let append = pb::AppendEntriesRequest {
        vote: Some(pb::RaftVote {
            term: me.current_term + 5,
            node_id: 9,
            committed: true,
        }),
        prev_log_id: None,
        leader_commit: None,
        entries: vec![],
    };
    for (cluster, hash, what) in [
        (
            me.cluster_id.clone(),
            "other-extractors".to_string(),
            "extractor",
        ),
        (me.cluster_id.clone(), String::new(), "extractor"),
        (
            "another-cluster".to_string(),
            me.extractors_hash.clone(),
            "wrong cluster",
        ),
        (String::new(), me.extractors_hash.clone(), "named none"),
    ] {
        let peer = PeerHeaders { cluster, hash };
        let (v, a) = rt.block_on(async {
            let ch = graph_server::testing::connect(endpoint.clone()).await;
            let mut c = pb::raft_client::RaftClient::with_interceptor(ch, peer);
            (
                c.vote(vote).await.unwrap_err(),
                c.append_entries(append.clone()).await.unwrap_err(),
            )
        });
        for st in [v, a] {
            assert_eq!(st.code(), tonic::Code::FailedPrecondition, "{st:?}");
            assert!(st.message().contains(what), "{what}: {st:?}");
        }
    }
    // Nothing reached Raft: same term, still the leader, writes work.
    c.index_bytes("o", "r", "a.rs", b"fn a() {}", None).unwrap();
    let after = c.admin_status().unwrap();
    // The forged RPCs named term +5; none of it was taken on.
    assert!(
        after.current_term < me.current_term + 5,
        "{} vs {}",
        after.current_term,
        me.current_term
    );
    assert_eq!(after.role, "leader");
    assert_eq!(after.node_id, 1);
}

#[test]
fn install_snapshot_refuses_other_extractors_hash() {
    use graph_proto::pb;
    let d = tempfile::tempdir().unwrap();
    let s = TestServer::try_start_config(
        ServeConfig::for_data_dir(
            d.path().join("n"),
            "127.0.0.1:0".parse().unwrap(),
            InitMode::Bootstrap { restore: None },
            Some(1),
        ),
        exts(),
    )
    .unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let endpoint = format!("http://{}", s.endpoint());
    let me = RemoteStore::connect(graph_client::ClientConfig::new(s.endpoint()))
        .unwrap()
        .admin_status()
        .unwrap();
    // A well-formed peer: this node's cluster id and extractors hash in
    // the headers, so each refusal below is about the snapshot itself.
    let peer = PeerHeaders {
        cluster: me.cluster_id.clone(),
        hash: me.extractors_hash.clone(),
    };
    let header = |hash: &str, format: u64, size: u64, sha: &str| pb::InstallSnapshotRequest {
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
                store_format_version: format,
                extractors_hash: hash.into(),
                size,
                sha256: sha.into(),
            },
        )),
    };
    let chunk = pb::InstallSnapshotRequest {
        msg: Some(pb::install_snapshot_request::Msg::Chunk(vec![1, 2, 3])),
    };
    let send = |msgs: Vec<pb::InstallSnapshotRequest>| {
        rt.block_on(async {
            let ch = graph_server::testing::connect(endpoint.clone()).await;
            let mut c = pb::raft_client::RaftClient::with_interceptor(ch, peer.clone());
            c.install_snapshot(tokio_stream::iter(msgs)).await
        })
        .unwrap_err()
    };
    let sha_of_123 = "039058c6f2c0cb492c533b0a4d14ef77cc0f78abccced5287d84a1a2011cfb81";
    let upgradable = *graph_store::UPGRADABLE_SCHEMA_VERSIONS.last().unwrap();
    let too_old = *graph_store::UPGRADABLE_SCHEMA_VERSIONS
        .iter()
        .min()
        .unwrap()
        - 1;
    for (hash, format) in [
        ("another-extractor-set", graph_store::SCHEMA_VERSION),
        ("another-extractor-set", upgradable),
        (me.extractors_hash.as_str(), graph_store::SCHEMA_VERSION + 1),
        (me.extractors_hash.as_str(), too_old),
    ] {
        let st = send(vec![header(hash, format, 3, sha_of_123), chunk.clone()]);
        assert_eq!(st.code(), tonic::Code::FailedPrecondition, "{st:?}");
    }
    // #151: an older format this binary upgrades passes the version checks
    // (here it then fails on its digest, so nothing is installed).
    let st = send(vec![
        header(&me.extractors_hash, upgradable, 3, &"0".repeat(64)),
        chunk.clone(),
    ]);
    assert_eq!(st.code(), tonic::Code::DataLoss, "{st:?}");
    // QA 3: matching hash and format, but the bytes are not what the
    // header says: DATA_LOSS for a wrong digest, INVALID_ARGUMENT for a
    // stream longer than its declared size; nothing is left behind.
    let ok_hash = me.extractors_hash.as_str();
    let st = send(vec![
        header(ok_hash, graph_store::SCHEMA_VERSION, 3, &"0".repeat(64)),
        chunk.clone(),
    ]);
    assert_eq!(st.code(), tonic::Code::DataLoss, "{st:?}");
    let st = send(vec![
        header(ok_hash, graph_store::SCHEMA_VERSION, 3, sha_of_123),
        chunk.clone(),
        chunk.clone(),
    ]);
    assert_eq!(st.code(), tonic::Code::InvalidArgument, "{st:?}");
    // A short stream is DATA_LOSS too (size differs).
    let st = send(vec![header(
        ok_hash,
        graph_store::SCHEMA_VERSION,
        3,
        sha_of_123,
    )]);
    assert_eq!(st.code(), tonic::Code::DataLoss, "{st:?}");
    // The node is untouched and still leads.
    let c = RemoteStore::connect(graph_client::ClientConfig::new(s.endpoint())).unwrap();
    c.index_bytes("o", "r", "a.rs", b"fn a() {}", None).unwrap();
    let st = c.admin_status().unwrap();
    assert_eq!(st.role, "leader");
    let leftovers: Vec<_> = std::fs::read_dir(d.path().join("n/snapshots"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// Issue #453: a snapshot's sender goes away (its leader stepped down, its
/// connection dropped), which ends the RPC. The received file is removed
/// then, not left until the next restart, whether the sender goes while it
/// still streams or while openraft has the whole file and has yet to answer
/// (here with a refusal, so no install takes it). The second case leaked.
#[test]
fn an_abandoned_snapshot_stream_leaves_no_temp_file() {
    use graph_proto::pb;
    use sha2::{Digest, Sha256};
    use tokio_stream::StreamExt;
    let _w = watchdog(
        "an_abandoned_snapshot_stream_leaves_no_temp_file",
        TEST_LIMIT,
    );
    // While armed, the node's next log append (and with it its Raft core)
    // is held until released.
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let gate = Arc::new(Mutex::new(None));
    let g2 = Arc::clone(&gate);
    let mut tb = ClusterTestbed::with_config(1, exts(), move |_, c| {
        let (gate, entered_tx) = (Arc::clone(&g2), entered_tx.clone());
        c.append_observer = Some(Arc::new(move |e| {
            if !matches!(e, AppendEvent::Committed { .. }) {
                return;
            }
            let armed: Option<std::sync::mpsc::Receiver<()>> = gate.lock().unwrap().take();
            if let Some(release) = armed {
                entered_tx.send(()).unwrap();
                let _ = release.recv_timeout(CLUSTER_WAIT);
            }
        }));
    });
    tb.form();
    let c = tb.client(1);
    c.index_bytes("o", "r", "a.rs", b"fn a() {}", None).unwrap();
    let me = c.admin_status().unwrap();
    let node = tb.node(1).raft().unwrap().clone();
    let body = vec![7u8; 4096];
    // Term 0: openraft refuses it, so nothing installs (or renames) the file.
    let header = |size: usize| pb::InstallSnapshotRequest {
        msg: Some(pb::install_snapshot_request::Msg::Header(
            pb::InstallSnapshotHeader {
                vote: Some(pb::RaftVote {
                    term: 0,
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
                size: size as u64,
                sha256: Sha256::digest(&body)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect(),
            },
        )),
    };
    let chunk = pb::InstallSnapshotRequest {
        msg: Some(pb::install_snapshot_request::Msg::Chunk(body.clone())),
    };
    let peer = PeerHeaders {
        cluster: me.cluster_id.clone(),
        hash: me.extractors_hash.clone(),
    };
    let (rt, ch) = connect_raft(&tb, 1);
    // `whole`: the stream ends after its chunk; otherwise the header promises
    // more, and the stream stays open.
    let send = |whole: bool| {
        let mut r = pb::raft_client::RaftClient::with_interceptor(ch.clone(), peer.clone());
        let size = if whole { body.len() } else { 2 * body.len() };
        let msgs = tokio_stream::iter(vec![header(size), chunk.clone()]);
        rt.spawn(async move {
            if whole {
                r.install_snapshot(msgs).await
            } else {
                r.install_snapshot(msgs.chain(tokio_stream::pending()))
                    .await
            }
        })
    };
    let received = || {
        std::fs::read_dir(node.snapshots.dir())
            .unwrap()
            .flatten()
            .any(|e| {
                e.file_name().to_string_lossy().starts_with("incoming-")
                    && std::fs::metadata(e.path()).is_ok_and(|m| m.len() == body.len() as u64)
            })
    };

    // 1. Gone while streaming.
    let call = send(false);
    poll_until("the chunk to arrive", received);
    abandon(&rt, &ch, &peer, call);
    poll_until("the partly received file to be removed", || {
        snapshot_temps(&node).is_empty()
    });

    // 2. Gone while openraft has the file: its core is held in an append.
    *gate.lock().unwrap() = Some(release_rx);
    let writer = std::thread::spawn({
        let c = tb.client(1);
        move || c.index_bytes("o", "r", "b.rs", b"fn b() {}", None)
    });
    entered_rx
        .recv_timeout(CLUSTER_WAIT)
        .expect("the append is held");
    let call = send(true);
    poll_until("the file to be handed to openraft", || {
        node.snapshots.handed_over() == 1
    });
    // Gone before openraft can answer, or the RPC would clean up itself.
    abandon(&rt, &ch, &peer, call);
    assert_eq!(snapshot_temps(&node).len(), 1, "openraft's to install");
    assert_eq!(node.disk.reservations(), 1, "its space is still reserved");
    release_tx.send(()).unwrap();
    poll_until("the refused file to be removed", || {
        snapshot_temps(&node).is_empty()
    });
    poll_until("the disk reservation to be released", || {
        node.disk.reservations() == 0
    });
    writer.join().unwrap().unwrap();
    assert_eq!(node.snapshots_installed(), 0);
    assert_eq!(tb.client(1).count_nodes(NodeKind::File).unwrap(), 2);

    // 3. The Raft core has stopped but the server runs on (as a library's
    //    may): refused before anything is received, however often it is
    //    tried. An answer from a stopped core removes no file (see
    //    `a_stop_leaves_a_running_install_its_file`), so they would pile up.
    rt.block_on(node.raft.shutdown()).unwrap();
    for _ in 0..2 {
        let st = rt.block_on(send(true)).unwrap().unwrap_err();
        assert_eq!(st.code(), tonic::Code::Unavailable, "{st:?}");
        assert_eq!(snapshot_temps(&node), Vec::<String>::new());
    }

    // 4. The same for a core that panicked: it never said so in its
    //    metrics, it only dropped them.
    drop(node);
    tb.node_mut(1).stop();
    tb.node_mut(1).restart();
    let node = tb.node(1).raft().unwrap().clone();
    node.raft
        .external_request(|_| panic!("testing: the Raft core panics"));
    let metrics = node.raft.metrics();
    poll_until("the core to be gone", || metrics.has_changed().is_err());
    assert!(metrics.borrow().running_state.is_ok(), "it said nothing");
    let (rt, ch) = connect_raft(&tb, 1);
    let mut r = pb::raft_client::RaftClient::with_interceptor(ch, peer);
    let msgs = tokio_stream::iter(vec![header(body.len()), chunk]);
    let st = rt.block_on(r.install_snapshot(msgs)).unwrap_err();
    assert_eq!(st.code(), tonic::Code::Unavailable, "{st:?}");
    assert!(st.message().contains("core has stopped"), "{st:?}");
    assert_eq!(snapshot_temps(&node), Vec::<String>::new());
}

/// A runtime and a raw connection to node `id`'s Raft service.
fn connect_raft(
    tb: &ClusterTestbed,
    id: u64,
) -> (tokio::runtime::Runtime, tonic::transport::Channel) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let endpoint = format!("http://{}", tb.node(id).endpoint());
    let ch = rt.block_on(graph_server::testing::connect(endpoint));
    (rt, ch)
}

/// Give up `call`, an RPC on `ch`, and wait until the node has seen that:
/// the reset goes first on the connection, so the node reads it before the
/// RPCs answered here. (They are refused for their headers: a Raft core that
/// is held, or installs a snapshot, answers nothing.)
fn abandon<T>(
    rt: &tokio::runtime::Runtime,
    ch: &tonic::transport::Channel,
    peer: &PeerHeaders,
    call: tokio::task::JoinHandle<T>,
) {
    use graph_proto::pb;
    assert!(!call.is_finished(), "the RPC has not been answered");
    call.abort();
    let stranger = PeerHeaders {
        hash: String::new(),
        ..peer.clone()
    };
    let mut probe = pb::raft_client::RaftClient::with_interceptor(ch.clone(), stranger);
    rt.block_on(async {
        assert!(call.await.is_err_and(|e| e.is_cancelled()));
        for _ in 0..10 {
            probe.vote(pb::VoteRequest::default()).await.unwrap_err();
        }
    });
}

/// A real snapshot of node 1 sent to node 2 (a node outside the cluster),
/// whose install is held at the slot's gate, and whose sender went away.
struct AbandonedInstall {
    tb: ClusterTestbed,
    /// Node 2.
    node: graph_server::raft::node::RaftNode,
    /// The snapshot's id.
    sent: String,
    release: std::sync::mpsc::Sender<()>,
}

fn abandoned_install() -> AbandonedInstall {
    use graph_proto::pb;
    use graph_server::raft::wire;
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release, release_rx) = std::sync::mpsc::channel::<()>();
    let held = Arc::new(Mutex::new(Some((entered_tx, release_rx))));
    let tb = ClusterTestbed::with_config(2, exts(), move |id, c| {
        if id == 2 {
            let held = Arc::clone(&held);
            c.install_gate = Some(Arc::new(move || {
                // Only the first install waits.
                let first = held.lock().unwrap().take();
                if let Some((entered, release)) = first {
                    entered.send(()).unwrap();
                    let _ = release.recv_timeout(CLUSTER_WAIT);
                }
            }));
        }
    });
    let c = tb.client(1);
    c.index_bytes("o", "r", "a.rs", b"fn a() {}", None).unwrap();
    c.admin_trigger_snapshot(None).unwrap();
    let me = c.admin_status().unwrap();
    let from = tb.node(1).raft().unwrap().clone();
    let (side, path) = from.snapshots.current().expect("node 1's snapshot");
    let node = tb.node(2).raft().unwrap().clone();
    let header = pb::InstallSnapshotRequest {
        msg: Some(pb::install_snapshot_request::Msg::Header(
            pb::InstallSnapshotHeader {
                vote: Some(pb::RaftVote {
                    term: me.current_term,
                    node_id: 1,
                    committed: true,
                }),
                last_log_id: side.last_log_id.as_ref().map(wire::log_id_to_pb),
                membership_json: wire::membership_to_json(&side.membership),
                snapshot_id: side.snapshot_id.clone(),
                store_format_version: side.store_format_version,
                extractors_hash: side.extractors_hash.clone(),
                size: side.size,
                sha256: side.sha256.clone(),
            },
        )),
    };
    let mut msgs = vec![header];
    msgs.extend(
        std::fs::read(path)
            .unwrap()
            .chunks(1 << 20)
            .map(|b| pb::InstallSnapshotRequest {
                msg: Some(pb::install_snapshot_request::Msg::Chunk(b.to_vec())),
            }),
    );
    let peer = PeerHeaders {
        cluster: me.cluster_id.clone(),
        hash: me.extractors_hash.clone(),
    };
    let (rt, ch) = connect_raft(&tb, 2);
    let mut sender = pb::raft_client::RaftClient::with_interceptor(ch.clone(), peer.clone());
    let call = rt.spawn(async move { sender.install_snapshot(tokio_stream::iter(msgs)).await });
    entered_rx
        .recv_timeout(CLUSTER_WAIT)
        .expect("node 2 is installing the snapshot");
    abandon(&rt, &ch, &peer, call);
    AbandonedInstall {
        sent: side.snapshot_id,
        tb,
        node,
        release,
    }
}

/// Issue #453: once openraft installs a received snapshot, its file is not
/// the RPC's any more. A sender that goes away then neither takes the file
/// from under the install (which would stop the node) nor leaves it behind.
#[test]
fn an_install_whose_sender_went_away_completes() {
    let _w = watchdog("an_install_whose_sender_went_away_completes", TEST_LIMIT);
    let a = abandoned_install();
    let node = &a.node;
    assert_eq!(snapshot_temps(node).len(), 1, "the file being installed");
    assert_eq!(node.disk.reservations(), 1, "its space is still reserved");
    a.release.send(()).unwrap();
    poll_until("the install to end", || node.disk.reservations() == 0);
    assert_eq!(node.snapshots_installed(), 1);
    assert_eq!(snapshot_temps(node), Vec::<String>::new());
    assert_eq!(node.snapshots.current().unwrap().0.snapshot_id, a.sent);
    assert!(
        node.metrics().running_state.is_ok(),
        "the Raft core runs on"
    );
    assert_eq!(a.tb.client(2).count_nodes(NodeKind::File).unwrap(), 1);
}

/// Issue #453: a stop does not wait for a running install, only for the Raft
/// core, so openraft answers with an error while the install still needs the
/// received file. It must keep it: the install completes, and the next start
/// has the snapshot instead of copying the store again.
#[test]
fn a_stop_leaves_a_running_install_its_file() {
    let _w = watchdog("a_stop_leaves_a_running_install_its_file", TEST_LIMIT);
    let AbandonedInstall {
        mut tb,
        node,
        sent,
        release,
    } = abandoned_install();
    // The stop itself waits for the store, which the install holds.
    let releaser = std::thread::spawn(move || {
        poll_until("openraft's answer", || node.disk.reservations() == 0);
        assert!(node.metrics().running_state.is_err(), "the core stopped");
        let temps = snapshot_temps(&node);
        release.send(()).unwrap();
        poll_until("the install to end", || node.snapshots_installed() == 1);
        (temps, snapshot_temps(&node))
    });
    tb.node_mut(2).stop();
    let (during, after) = releaser.join().unwrap();
    assert_eq!(during.len(), 1, "the file being installed: {during:?}");
    assert_eq!(after, Vec::<String>::new());
    tb.node_mut(2).restart();
    let node = tb.node(2).raft().unwrap();
    assert_eq!(node.snapshots.current().unwrap().0.snapshot_id, sent);
    assert_eq!(node.snapshots.built(), 0, "nothing copied at the start");
    assert_eq!(tb.client(2).count_nodes(NodeKind::File).unwrap(), 1);
}

#[test]
fn disk_guard_refuses_write_with_resource_exhausted() {
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let f2 = Arc::clone(&free);
    let d = tempfile::tempdir().unwrap();
    let mut cfg = ServeConfig::for_data_dir(
        d.path().join("n"),
        "127.0.0.1:0".parse().unwrap(),
        InitMode::Bootstrap { restore: None },
        Some(1),
    );
    cfg.min_free_disk = 1 << 30;
    cfg.free_space_probe = Some(Arc::new(move |_| Some(f2.load(Ordering::SeqCst))));
    let s = TestServer::try_start_config(cfg, exts()).unwrap();
    let mut ccfg = graph_client::ClientConfig::new(s.endpoint());
    ccfg.write_deadline = Duration::from_secs(2);
    let c = RemoteStore::connect(ccfg).unwrap();
    c.index_bytes("o", "r", "a.rs", b"fn a() {}", None).unwrap();
    let before = c.admin_status().unwrap().applied_index;
    free.store(1 << 20, Ordering::SeqCst);
    let e = c
        .index_bytes("o", "r", "b.rs", b"fn b() {}", None)
        .unwrap_err();
    assert!(
        graph_proto::error::is_disk_full(&e.to_string()),
        "a disk-full refusal: {e:?}"
    );
    // The typed status code, straight from the wire.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let code = rt.block_on(async {
        let ch = graph_server::testing::connect(format!("http://{}", s.endpoint())).await;
        let mut w = graph_proto::pb::write_client::WriteClient::new(ch);
        w.vacuum(graph_proto::pb::VacuumRequest {})
            .await
            .unwrap_err()
            .code()
    });
    assert_eq!(code, tonic::Code::ResourceExhausted);
    assert!(
        c.admin_trigger_snapshot(None).is_err(),
        "no snapshot either"
    );
    assert_eq!(
        c.admin_status().unwrap().applied_index,
        before,
        "nothing logged"
    );
    free.store(u64::MAX, Ordering::SeqCst);
    c.index_bytes("o", "r", "b.rs", b"fn b() {}", None).unwrap();
    assert_eq!(c.count_nodes(NodeKind::File).unwrap(), 2);
}

/// A `--data-dir` node that bootstraps on `listen`, as `TestServer`.
fn bootstrap_cfg(dir: &Path, listen: &str, node_id: u64) -> ServeConfig {
    let mut cfg = ServeConfig::for_data_dir(
        dir,
        listen.parse().unwrap(),
        InitMode::Bootstrap { restore: None },
        Some(node_id),
    );
    cfg.raft = Some(graph_server::testing::TEST_RAFT);
    cfg.shutdown_grace = Duration::from_secs(5);
    cfg
}

fn connect(endpoint: String) -> RemoteStore {
    let mut cfg = graph_client::ClientConfig::new(endpoint);
    cfg.write_deadline = Duration::from_secs(5);
    RemoteStore::connect(cfg).unwrap()
}

/// Dev review 1: a port already in use fails the first start before
/// anything is written, and the retry on a free port starts normally.
#[test]
fn a_failed_bind_leaves_the_data_dir_startable() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("n");
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = bootstrap_cfg(&dir, &taken.local_addr().unwrap().to_string(), 1);
    let e = TestServer::try_start_config(cfg, exts())
        .err()
        .expect("the port is taken");
    assert!(e.to_string().contains("cannot listen"), "{e}");
    for f in ["node.json", "graph.redb", "raft.redb"] {
        assert!(!dir.join(f).exists(), "{f} was written by a failed start");
    }
    let s = TestServer::try_start_config(bootstrap_cfg(&dir, "127.0.0.1:0", 1), exts()).unwrap();
    let c = connect(s.endpoint());
    c.index_bytes("o", "r", "a.rs", b"fn a() {}", None).unwrap();
    assert_eq!(c.admin_status().unwrap().role, "leader");
}

/// Dev review 2: a crash between writing node.json and initializing the
/// Raft node (a failpoint) is finished by the next start, with or without
/// `--bootstrap`: the node initializes, leads and takes writes.
#[test]
fn a_crash_between_node_json_and_initialize_is_finished_on_restart() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("n");
    let mut cfg = bootstrap_cfg(&dir, "127.0.0.1:0", 1);
    cfg.testing.fail_after_node_json = true;
    let e = TestServer::try_start_config(cfg, exts())
        .err()
        .expect("failpoint");
    assert!(e.to_string().contains("failpoint"), "{e}");
    let json = graph_server::NodeJson::read(&dir.join("node.json"))
        .unwrap()
        .expect("node.json was written");
    assert!(json.bootstrapped && json.cluster_id.is_some());
    let mut cfg = bootstrap_cfg(&dir, "127.0.0.1:0", 1);
    cfg.init = InitMode::Restart;
    cfg.node_id = None;
    let s = TestServer::try_start_config(cfg, exts()).unwrap();
    let c = connect(s.endpoint());
    c.index_bytes("o", "r", "a.rs", b"fn a() {}", None).unwrap();
    let st = c.admin_status().unwrap();
    assert_eq!(st.role, "leader");
    assert_eq!(st.cluster_id, json.cluster_id.unwrap());
}

/// QA 1: a node whose raft.redb was lost (deleted, or replaced by an empty
/// one) while its store says entries were applied refuses to start (it
/// would forget its vote), and so does one whose store was lost while its
/// log has state. Put back, it starts.
#[test]
fn restart_refuses_missing_raft_log() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("n");
    let backup = d.path().join("backup");
    std::fs::create_dir_all(&backup).unwrap();
    {
        let s =
            TestServer::try_start_config(bootstrap_cfg(&dir, "127.0.0.1:0", 1), exts()).unwrap();
        connect(s.endpoint())
            .index_bytes("o", "r", "a.rs", b"fn a() {}", None)
            .unwrap();
    }
    for f in ["raft.redb", "graph.redb"] {
        std::fs::copy(dir.join(f), backup.join(f)).unwrap();
    }
    let start = |init: InitMode| {
        let mut cfg = bootstrap_cfg(&dir, "127.0.0.1:0", 1);
        cfg.init = init;
        TestServer::try_start_config(cfg, exts())
    };
    let refused = |what: &str| {
        for init in [
            InitMode::Restart,
            InitMode::Bootstrap { restore: None },
            InitMode::Uninitialized,
        ] {
            let e = start(init.clone()).err().expect("refused");
            assert!(
                matches!(e, StoreError::Rejected(ref m) if m.contains(what)
                    && m.ends_with(graph_server::paths::REPLACE_MEMBER)),
                "{init:?}: {e:?}"
            );
        }
    };
    std::fs::remove_file(dir.join("raft.redb")).unwrap();
    refused("vote twice");
    // A blank log (as a fresh `raft.redb` would be) is no better.
    drop(graph_server::raft::log_store::RedbLogStore::open(&dir.join("raft.redb")).unwrap());
    refused("vote twice");
    std::fs::copy(backup.join("raft.redb"), dir.join("raft.redb")).unwrap();
    std::fs::remove_file(dir.join("graph.redb")).unwrap();
    refused("store (graph.redb) is missing");
    assert!(
        !dir.join("graph.redb").exists(),
        "a refused start creates no store"
    );
    std::fs::copy(backup.join("graph.redb"), dir.join("graph.redb")).unwrap();
    let s = start(InitMode::Restart).unwrap();
    assert_eq!(
        connect(s.endpoint()).count_nodes(NodeKind::File).unwrap(),
        1
    );
}

/// Dev review 3: a follower whose `AppendEntries` take longer than the
/// leader's heartbeat (the per-call timeout openraft imposes) still gets
/// every entry: the leader's retry joins the transfer under way instead of
/// cancelling it, and heartbeats keep flowing, so there is no election.
#[test]
fn a_slow_append_longer_than_the_heartbeat_still_replicates() {
    let delay = TEST_RAFT.heartbeat_ms * 4;
    let mut tb = ClusterTestbed::with_config(3, exts(), move |id, c| {
        if id == 3 {
            c.testing.delay_append_entries_ms = Some(delay);
        }
    });
    tb.form();
    let leader = tb.leader();
    let term = tb.node(leader).raft().unwrap().metrics().current_term;
    let c = tb.client(leader);
    for i in 0..3 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert_eq!(tb.client(3).count_nodes(NodeKind::File).unwrap(), 3);
    let l = tb.node(leader).raft().unwrap();
    assert!(
        l.net_stats.joined_transfers() > 0,
        "the leader's retries joined the slow transfers"
    );
    assert_eq!(l.metrics().current_term, term, "no election");
}

/// #116: a write that takes longer than the quorum-loss window to commit,
/// because every follower is slow (not gone), still succeeds. openraft 0.9
/// sends a follower no heartbeat while an append to it is under way, so
/// the leader hears nothing from either follower for longer than the
/// window; the liveness probe finds them `SERVING`, so the leader never
/// answers the write `NoLeader`.
///
/// The timings keep the append delay between the window and the election
/// timeout: the followers, hearing nothing meanwhile either, must not call
/// an election (QA: with the delay above `election_min` this test failed 7
/// of 22 runs on an election, not on the check under test).
#[test]
fn a_slow_but_healthy_write_is_not_cut_off_by_the_quorum_loss_window() {
    let raft = RaftSettings {
        heartbeat_ms: 150,
        election_min_ms: 2000,
        election_max_ms: 3000,
        quorum_loss_ms: Some(300),
        ..TEST_RAFT
    };
    let window = raft.quorum_loss_window();
    // Past the window by far, well short of the election timeout.
    let delay = 800;
    let mut tb = ClusterTestbed::with_config(3, exts(), move |id, c| {
        c.raft = Some(raft);
        if id != 1 {
            c.testing.delay_append_entries_ms = Some(delay);
        }
    });
    tb.form();
    let leader = tb.leader();
    let term = tb.node(leader).raft().unwrap().metrics().current_term;
    let mut cfg = graph_client::ClientConfig::new(tb.node(leader).endpoint());
    cfg.write_deadline = Duration::from_secs(1);
    let c = RemoteStore::connect(cfg).unwrap();
    let t0 = Instant::now();
    let f = small_file(0);
    c.index_bytes("o", "r", &f.0, &f.1, None)
        .expect("a slow but healthy write succeeds");
    let took = t0.elapsed();
    assert!(
        took > window,
        "the write outlasted the window (and the write deadline): {took:?}"
    );
    let l = tb.node(leader).raft().unwrap();
    assert_eq!(l.metrics().current_term, term, "no election");
    // The silent followers were asked directly and answered SERVING.
    let (alive, dead) = l.net_stats.probes();
    assert!(alive > 0, "alive {alive}, dead {dead}");
}

/// Final review 1: while a slow follower's transfer is under way the
/// leader's log keeps growing, so openraft's retries ask for more entries
/// than the transfer carries. They join it (a partial success up to what
/// it carried) rather than starting a second, overlapping transfer that
/// would split the link; nothing stale keeps running. The follower
/// converges with no election. The writer stops as soon as a retry joined
/// a shorter transfer (bounded at 200 writes), so the test waits on the
/// event, not on a guess of how long it takes.
#[test]
fn a_growing_log_joins_the_slow_transfer_instead_of_overlapping_it() {
    let delay = TEST_RAFT.heartbeat_ms * 4;
    let mut tb = ClusterTestbed::with_config(3, exts(), move |id, c| {
        if id == 3 {
            c.testing.delay_append_entries_ms = Some(delay);
        }
    });
    tb.form();
    let leader = tb.leader();
    let l = tb.node(leader).raft().unwrap();
    let term = l.metrics().current_term;
    let c = tb.client(leader);
    // Forming the cluster changes the membership twice while node 3 is
    // still receiving: openraft drops those replication streams, and the
    // connection's drop aborts their transfers (measured: 3 here). Not
    // asserted, as it depends on timing; the unit test
    // `stale_transfers_are_aborted_and_a_vote_change_never_joins` pins it.
    let aborted_at_form = l.net_stats.inflight_aborted();
    let mut written = 0;
    while l.net_stats.partial_joins() == 0 {
        assert!(written < 200, "no retry joined a shorter transfer");
        let f = small_file(written);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
        written += 1;
    }
    // #117: after the PartialSuccess openraft must send the remainder to
    // the real follower (a debug build also runs openraft's
    // debug_assert_partial_success on the answer). The leader's own view of
    // node 3's matched index reaches its last entry, and node 3 has it all.
    let last = tb.leader_last_log_index();
    tb.wait_applied(last, CLUSTER_WAIT);
    let deadline = std::time::Instant::now() + CLUSTER_WAIT;
    loop {
        let matched = l
            .metrics()
            .replication
            .as_ref()
            .and_then(|r| r.get(&3).cloned().flatten())
            .map(|id| id.index);
        if matched >= Some(last) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "leader never saw node 3 match {last}: {matched:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(tb.client(3).count_nodes(NodeKind::File).unwrap(), written);
    assert_eq!(l.metrics().current_term, term, "no election");
    assert!(l.net_stats.joined_transfers() >= l.net_stats.partial_joins());
    // While the log grew nothing superseded a transfer (same vote, same
    // place in the log), so nothing needed aborting: the retries joined.
    // Before this fix each longer retry started a second transfer.
    assert_eq!(l.net_stats.inflight_aborted(), aborted_at_form);
}

/// QA 2: `AddLearner` asks the server it is about to add who it is, and
/// refuses one of another cluster, one running other extractors, and one
/// that is another node; the membership is unchanged.
#[test]
fn adding_a_node_of_another_cluster_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let a =
        TestServer::try_start_config(bootstrap_cfg(&d.path().join("a"), "127.0.0.1:0", 1), exts())
            .unwrap();
    let b =
        TestServer::try_start_config(bootstrap_cfg(&d.path().join("b"), "127.0.0.1:0", 2), exts())
            .unwrap();
    let mut other = ServeConfig::for_data_dir(
        d.path().join("c"),
        "127.0.0.1:0".parse().unwrap(),
        InitMode::Uninitialized,
        Some(3),
    );
    other.raft = Some(graph_server::testing::TEST_RAFT);
    let c = TestServer::try_start_config(
        other,
        vec![Box::new(graph_lang_rust::RustExtractor) as Box<dyn Extractor>],
    )
    .unwrap();
    let ca = connect(a.endpoint());
    for (id, addr, what) in [
        (2, b.endpoint(), "wrong cluster"),
        (3, c.endpoint(), "extractor"),
        (5, b.endpoint(), "is node 2"),
    ] {
        let e = ca.admin_add_learner(id, &addr, true).unwrap_err();
        assert!(e.to_string().contains(what), "{what}: {e}");
    }
    assert_eq!(member_list(&ca).len(), 1, "nothing was added");
    // The refused clusters are untouched too.
    assert_eq!(member_list(&connect(b.endpoint())).len(), 1);
}

/// Dev review 8: two promotes racing each other both take effect (each is
/// "add this voter", not "these are the voters").
#[test]
fn concurrent_promotes_both_take_effect() {
    let tb = ClusterTestbed::new(3, exts());
    let leader = tb.leader();
    let c = tb.client(leader);
    for id in [2, 3] {
        c.admin_add_learner(id, &tb.node(id).endpoint(), true)
            .unwrap();
    }
    let promoters: Vec<_> = [2u64, 3]
        .into_iter()
        .map(|id| {
            let c = tb.client(leader);
            std::thread::spawn(move || {
                let deadline = Instant::now() + CLUSTER_WAIT;
                loop {
                    match c.admin_promote(id) {
                        Ok(_) => return,
                        // One change at a time: the other one's joint
                        // configuration may still be in progress.
                        Err(e) if Instant::now() < deadline => {
                            eprintln!("promote {id}: {e}; retrying");
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        Err(e) => panic!("promote {id}: {e}"),
                    }
                }
            })
        })
        .collect();
    for p in promoters {
        p.join().unwrap();
    }
    let voters: Vec<u64> = member_list(&c)
        .into_iter()
        .filter(|(_, _, role)| role == "voter")
        .map(|(id, _, _)| id)
        .collect();
    assert_eq!(voters, vec![1, 2, 3]);
}

/// A JavaScript file of about `bytes` bytes that is one block comment (a
/// handful of tokens, so a 20 MiB file indexes quickly).
fn comment_js(bytes: usize, fill: u8) -> Vec<u8> {
    let mut v = b"/*".to_vec();
    v.extend(std::iter::repeat_n(b'a' + fill % 26, bytes));
    v.extend_from_slice(b"*/\nfunction f() { return 1; }\n");
    v
}

/// QA 5: a follower that was away while a backlog bigger than one
/// `AppendEntries` (`RAFT_RPC_MAX_BYTES`) built up (several MiB-sized
/// entries, a 20 MiB file that is an entry alone, and a 100-file batch)
/// catches up through `PayloadTooLarge` splitting and answers the same.
#[test]
fn payload_too_large_backlog_and_a_20_mib_file_replicate() {
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    let leader = tb.leader();
    let away = tb.ids().into_iter().find(|i| *i != leader).unwrap();
    tb.node_mut(away).stop();
    let c = tb.client(leader);
    // How long the leader took to write (and apply) the backlog: the
    // follower's catch-up has to apply the same entries again.
    let wrote = Instant::now();
    for i in 0..6u8 {
        c.index_bytes(
            "o",
            "big",
            &format!("m{i}.js"),
            &comment_js(1536 << 10, i),
            None,
        )
        .unwrap();
    }
    let huge = comment_js(20 << 20, 7);
    c.index_bytes("o", "big", "huge.js", &huge, None).unwrap();
    let batch: Vec<_> = (0..100).map(small_file).collect();
    let chunk: Vec<BatchFile<'_>> = batch
        .iter()
        .map(|(p, b)| BatchFile {
            path: p,
            bytes: b,
            language: None,
            origin: Some(ORIGIN_DIRECTORY),
            ..Default::default()
        })
        .collect();
    c.index_batch("o", "r", &chunk, IndexOptions::default())
        .unwrap();
    let backlog_work = wrote.elapsed();
    tb.node_mut(away).restart();
    // Issue #147: under CPU load the entries reach the follower within
    // about a second, but applying them (the 100-file batch above all)
    // costs the follower what it cost the leader, which on a loaded
    // runner was 11-14 s by itself. So the wait scales with the measured
    // cost of this payload on this machine, not a fixed deadline.
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT + backlog_work * 2);
    assert!(
        tb.node(leader)
            .raft()
            .unwrap()
            .net_stats
            .payload_too_large()
            > 0,
        "the backlog was split by PayloadTooLarge"
    );
    let (ca, cl) = (tb.client(away), tb.client(leader));
    assert_eq!(summary(&ca), summary(&cl));
    assert_eq!(ca.count_nodes(NodeKind::File).unwrap(), 107);
    let toks = |s: &RemoteStore| {
        s.file_tokens("o", "big", "huge.js")
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|n| (n.name.len(), n.span))
            .collect::<Vec<_>>()
    };
    assert_eq!(toks(&ca), toks(&cl));
}

/// QA 6: a follower that lags by fewer entries than `log_keep_entries`
/// catches up from the log (no snapshot install), although the leader
/// snapshotted and purged meanwhile.
#[test]
fn a_short_lag_follower_catches_up_from_the_log() {
    let settings = RaftSettings {
        log_keep_entries: 50,
        ..snappy()
    };
    let mut tb = ClusterTestbed::with_config(3, exts(), move |_, c| c.raft = Some(settings));
    tb.form();
    let leader = tb.leader();
    let lag = tb.ids().into_iter().find(|i| *i != leader).unwrap();
    let c = tb.client(leader);
    index_files(&c, "o", "r", &[small_file(0)]);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let behind = tb
        .node(lag)
        .raft()
        .unwrap()
        .metrics()
        .last_log_index
        .unwrap();
    tb.node_mut(lag).stop();
    for i in 1..12 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    // The snapshot policy builds asynchronously: wait (bounded).
    let raft = tb.node(leader).raft().unwrap().raft.clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let m = rt.block_on(async {
        raft.wait(Some(CLUSTER_WAIT))
            .metrics(
                |m| m.snapshot.is_some_and(|s| s.index > behind),
                "the leader snapshotted past the lagging follower",
            )
            .await
            .unwrap()
    });
    assert!(m.purged.is_none_or(|p| p.index < behind), "{:?}", m.purged);
    tb.node_mut(lag).restart();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert_eq!(tb.node(lag).raft().unwrap().snapshots_installed(), 0);
    assert_eq!(tb.client(lag).count_nodes(NodeKind::File).unwrap(), 12);
}

/// QA 7: a follower whose disk guard trips refuses appends before writing
/// anything (RESOURCE_EXHAUSTED, visible in the leader's Status), the
/// others keep committing, and it catches up once space is freed.
#[test]
fn a_follower_with_a_full_disk_lags_and_catches_up() {
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let f3 = Arc::clone(&free);
    let mut tb = ClusterTestbed::with_config(3, exts(), move |id, c| {
        if id == 3 {
            let f = Arc::clone(&f3);
            c.min_free_disk = 1 << 30;
            c.free_space_probe = Some(Arc::new(move |_| Some(f.load(Ordering::SeqCst))));
        }
    });
    tb.form();
    assert_ne!(tb.leader(), 3);
    free.store(1 << 20, Ordering::SeqCst);
    let c = tb.client(tb.leader());
    let files: Vec<_> = (0..4).map(small_file).collect();
    for f in &files {
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    let committed = c.admin_status().unwrap().applied_index;
    let deadline = Instant::now() + CLUSTER_WAIT;
    loop {
        let st = c.admin_status().unwrap();
        let peer = st.replication.iter().find(|p| p.node_id == 3).cloned();
        if peer
            .as_ref()
            .is_some_and(|p| p.last_error.contains("ResourceExhausted"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no disk-full error for node 3: {peer:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        tb.node(3).applied_index() < committed,
        "node 3 appended nothing while its disk was full: {} vs {committed}",
        tb.node(3).applied_index()
    );
    free.store(u64::MAX, Ordering::SeqCst);
    tb.wait_applied(committed, CLUSTER_WAIT);
    assert_eq!(tb.client(3).count_nodes(NodeKind::File).unwrap(), 4);
}

/// QA 8: a leader cut off from the majority cannot commit (its client's
/// write fails at the deadline); the majority elects a leader and commits;
/// after healing every node converges on the majority's history.
#[test]
fn a_minority_partition_cannot_commit_and_heals() {
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    let old = tb.leader();
    let others: Vec<u64> = tb.ids().into_iter().filter(|i| *i != old).collect();
    tb.partition(&[old], &others);
    let mut cfg = graph_client::ClientConfig::new(tb.node(old).endpoint());
    cfg.write_deadline = Duration::from_secs(2);
    let lonely = RemoteStore::connect(cfg).unwrap();
    // #116: the cut-off leader accepts the proposal but can never commit
    // it; once no quorum has answered it for the quorum-loss window (1.2 s
    // here) it answers `NoLeader`, the client retries until its 2 s write
    // deadline and fails with `NoLeader` (exit 4 in the CLI). Bounded:
    // deadline plus the window plus one back-off, with margin.
    let t0 = Instant::now();
    let r = lonely.index_bytes("o", "r", "lost.rs", b"fn lost() {}", None);
    let took = t0.elapsed();
    assert!(
        matches!(r, Err(graph_store::StoreError::NoLeader { .. })),
        "a minority write must fail NoLeader: {r:?}"
    );
    let bound = Duration::from_secs(2)
        + Duration::from_millis(TEST_RAFT.election_max_ms)
        + Duration::from_millis(1500);
    assert!(took < bound, "took {took:?}, bound {bound:?}");
    // The old leader may still believe it leads; wait for the majority's.
    let deadline = Instant::now() + CLUSTER_WAIT;
    let new = loop {
        let found = others.iter().copied().find(|i| {
            let m = tb.node(*i).raft().unwrap().metrics();
            m.state == openraft::ServerState::Leader && m.current_leader == Some(*i)
        });
        if let Some(id) = found {
            break id;
        }
        assert!(Instant::now() < deadline, "the majority elected no leader");
        std::thread::sleep(Duration::from_millis(20));
    };
    let files: Vec<_> = (0..3).map(small_file).collect();
    index_files(&tb.client(new), "o", "r", &files);
    tb.heal();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    // Healed, the old leader learns the new term and truncates its
    // uncommitted proposal; every node then holds the majority's history.
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let want = summary(&tb.client(new));
    for id in tb.ids() {
        assert_eq!(summary(&tb.client(id)), want, "node {id}");
    }
}

/// QA 10 / Dev review 14: a snapshot the disk guard postponed is built
/// once space is freed, on an idle node (no writes to wake the policy).
#[test]
fn a_postponed_snapshot_is_built_on_an_idle_node() {
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let f2 = Arc::clone(&free);
    let mut tb = ClusterTestbed::with_config(1, exts(), move |_, c| {
        c.raft = Some(RaftSettings {
            snapshot_log_entries: 1000,
            ..snappy()
        });
        let f = Arc::clone(&f2);
        c.min_free_disk = 1 << 30;
        c.free_space_probe = Some(Arc::new(move |_| Some(f.load(Ordering::SeqCst))));
    });
    let c = tb.client(1);
    for i in 0..6 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    drop(c);
    tb.node_mut(1).stop();
    // Due at once on the next start, but the disk is "full".
    free.store(1 << 20, Ordering::SeqCst);
    tb.node_mut(1).config_mut().raft = Some(snappy());
    tb.node_mut(1).restart();
    let raft = tb.node(1).raft().unwrap().raft.clone();
    assert!(raft.metrics().borrow().snapshot.is_none());
    free.store(u64::MAX, Ordering::SeqCst);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        raft.wait(Some(CLUSTER_WAIT))
            .metrics(|m| m.snapshot.is_some(), "the postponed snapshot")
            .await
            .unwrap();
    });
}

/// A Rust file of about `bytes` bytes (one log entry a little larger).
fn rust_file_of(i: usize, bytes: usize) -> (String, Vec<u8>) {
    let mut s = String::new();
    let mut n = 0;
    while s.len() < bytes {
        s.push_str(&format!("fn g{i}_{n}() -> u32 {{ {n} }}\n"));
        n += 1;
    }
    (format!("src/big{i}.rs"), s.into_bytes())
}

/// Issue #211: the `--snapshot-log-bytes` trigger, end to end, twice in a
/// row (the entry trigger is off). The first build is held after it took
/// its snapshot while a second write lands above it; once it finishes, the
/// bytes of that write still count toward the next snapshot, so a second
/// one follows. (The policy used to restart the count at the first
/// snapshot's arrival, dropping what was appended during its build.)
#[test]
fn the_log_bytes_trigger_builds_snapshots_back_to_back() {
    let _w = watchdog(
        "the_log_bytes_trigger_builds_snapshots_back_to_back",
        TEST_LIMIT,
    );
    const LIMIT: u64 = 16 << 10;
    let tb = ClusterTestbed::with_config(1, exts(), |_, c| {
        c.raft = Some(RaftSettings {
            snapshot_log_entries: u64::MAX,
            snapshot_log_bytes: LIMIT,
            // The fixed limit alone (issue #338 scales it with the store).
            snapshot_log_percent: 0,
            ..TEST_RAFT
        });
    });
    let node = tb.node(1).raft().unwrap().clone();
    assert!(node.metrics().snapshot.is_none());
    // The first new build reports itself and waits for the release (on
    // the node's blocking pool, after the pair was promoted and before
    // openraft hears of it); later ones pass.
    let (built_tx, built_rx) = std::sync::mpsc::channel::<u64>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let built_tx = Mutex::new(built_tx);
    let release_rx = Mutex::new(Some(release_rx));
    node.snapshots.set_on_built(Some(Arc::new(move |side, _| {
        let _ = built_tx.lock().unwrap().send(side.index);
        if let Some(rx) = release_rx.lock().unwrap().take() {
            let _ = rx.recv_timeout(CLUSTER_WAIT * 3);
        }
    })));
    let c = tb.client(1);
    let (path, bytes) = rust_file_of(1, 2 * LIMIT as usize);
    c.index_bytes("o", "r", &path, &bytes, None).unwrap();
    let first = built_rx
        .recv_timeout(CLUSTER_WAIT)
        .expect("a snapshot built by the byte trigger");
    let (path, bytes) = rust_file_of(2, 2 * LIMIT as usize);
    c.index_bytes("o", "r", &path, &bytes, None).unwrap();
    let applied = node.metrics().last_applied.map_or(0, |l| l.index);
    assert!(
        first < applied,
        "the held build ({first}) is below the second write ({applied})"
    );
    release_tx.send(()).unwrap();
    let second = built_rx
        .recv_timeout(CLUSTER_WAIT)
        .expect("a second snapshot for the bytes written during the first build");
    assert!(
        second >= applied,
        "second snapshot at {second}, want {applied}"
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        node.raft
            .wait(Some(CLUSTER_WAIT))
            .metrics(
                |m| m.snapshot.is_some_and(|s| s.index >= applied),
                "the second snapshot",
            )
            .await
            .unwrap();
    });
    node.snapshots.set_on_built(None);
    assert_eq!(c.count_nodes(NodeKind::File).unwrap(), 2);
}

/// Issue #338: the byte trigger scales with the store. The floor is 16 KiB
/// throughout. At 100% of the store nothing is built, though the log holds
/// several times the floor (a fixed trigger would have built at once).
/// Then, with the log's bytes `B` and the store's size `S` measured, a
/// restart with a percentage whose share of `S` is above `B` (by at least
/// 1% of `S`) builds nothing either, and one whose share is below `B` (by
/// as much), and itself well above the floor, builds: the threshold in
/// play is the scaled one, not the floor.
#[test]
fn the_log_bytes_trigger_scales_with_the_store_size() {
    let _w = watchdog(
        "the_log_bytes_trigger_scales_with_the_store_size",
        TEST_LIMIT,
    );
    const FLOOR: u64 = 16 << 10;
    let settings = |percent: u64| RaftSettings {
        snapshot_log_entries: u64::MAX,
        snapshot_log_bytes: FLOOR,
        snapshot_log_percent: percent,
        ..TEST_RAFT
    };
    let mut tb = ClusterTestbed::with_config(1, exts(), |_, c| {
        c.raft = Some(settings(100));
    });
    let measure = |tb: &ClusterTestbed| {
        let node = tb.node(1).raft().unwrap();
        let applied = node.metrics().last_applied.map_or(0, |l| l.index);
        (
            node.log_store.bytes_between(0, applied).unwrap(),
            node.disk.store_bytes(),
        )
    };
    // Enough log for a few percent of the store (whose file starts at
    // several MB on a fresh store, whatever it holds).
    let c = tb.client(1);
    for i in 0..64 {
        let (path, bytes) = rust_file_of(i, 4 * FLOOR as usize);
        c.index_bytes("o", "r", &path, &bytes, None).unwrap();
        let (b, s) = measure(&tb);
        if i >= 7 && b * 100 >= 4 * s {
            break;
        }
    }
    drop(c);
    let no_snapshot_for_a_while = |tb: &ClusterTestbed, what: &str| {
        // Past POLICY_TICK, so the policy has read the store size.
        let until = Instant::now() + Duration::from_millis(2500);
        while Instant::now() < until {
            let m = tb.node(1).raft().unwrap().metrics();
            assert!(m.snapshot.is_none(), "a snapshot {what}: {:?}", m.snapshot);
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    no_snapshot_for_a_while(&tb, "at 100% of the store");
    let (b, s) = measure(&tb);
    assert!(b >= 8 * FLOOR, "the log holds {b} bytes");
    // B lies in [q, q + 1) percent of S.
    let q = b * 100 / s;
    eprintln!("log {b} bytes, store {s} bytes: {q}% of the store");
    assert!(
        q >= 2 && (q - 1) * s / 100 > 2 * FLOOR,
        "the scaled trigger under the log ({}% of {s}) must be well above the floor",
        q.saturating_sub(1)
    );
    // Above B by at least 1% of S: still nothing.
    tb.node_mut(1).stop();
    tb.node_mut(1).config_mut().raft = Some(settings(q + 2));
    tb.node_mut(1).restart();
    no_snapshot_for_a_while(&tb, &format!("at {}% of the store", q + 2));
    let (b2, s2) = measure(&tb);
    assert!(
        (q + 2) * s2 / 100 > b2,
        "the store or log moved on restart: log {b2}, store {s2}"
    );
    // Below B by at least 1% of S, and well above the floor: built.
    tb.node_mut(1).stop();
    tb.node_mut(1).config_mut().raft = Some(settings(q - 1));
    tb.node_mut(1).restart();
    let raft = tb.node(1).raft().unwrap().raft.clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        raft.wait(Some(CLUSTER_WAIT))
            .metrics(
                |m| m.snapshot.is_some(),
                "a snapshot once the log reaches the scaled trigger",
            )
            .await
            .unwrap();
    });
}

/// Issue #338: the scaled byte trigger is capped at half the volume's free
/// headroom above `--min-free-disk` plus one snapshot copy. At 100% of the
/// store with free space to spare nothing is built; once the (fake) volume
/// has only 64 KiB of headroom, the trigger drops to 32 KiB (above the
/// 16 KiB floor) and the log, far past that, is snapshotted and purged
/// rather than growing into the room a build needs.
#[test]
fn the_scaled_trigger_is_capped_by_the_free_headroom() {
    let _w = watchdog(
        "the_scaled_trigger_is_capped_by_the_free_headroom",
        TEST_LIMIT,
    );
    const FLOOR: u64 = 16 << 10;
    const MIN_FREE: u64 = 1 << 20;
    // Headroom above MIN_FREE + the store; u64::MAX: unlimited free space.
    let headroom = Arc::new(AtomicU64::new(u64::MAX));
    let h = Arc::clone(&headroom);
    let tb = ClusterTestbed::with_config(1, exts(), move |_, c| {
        c.raft = Some(RaftSettings {
            snapshot_log_entries: u64::MAX,
            snapshot_log_bytes: FLOOR,
            snapshot_log_percent: 100,
            ..TEST_RAFT
        });
        c.min_free_disk = MIN_FREE;
        let h = Arc::clone(&h);
        c.free_space_probe = Some(Arc::new(move |dir: &Path| {
            let h = h.load(Ordering::SeqCst);
            if h == u64::MAX {
                return Some(u64::MAX);
            }
            let store = std::fs::metadata(dir.join("graph.redb")).map_or(0, |m| m.len());
            Some(MIN_FREE + store + h)
        }));
    });
    let c = tb.client(1);
    for i in 0..8 {
        let (path, bytes) = rust_file_of(i, 4 * FLOOR as usize);
        c.index_bytes("o", "r", &path, &bytes, None).unwrap();
    }
    let node = tb.node(1).raft().unwrap().clone();
    let until = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < until {
        assert!(
            node.metrics().snapshot.is_none(),
            "a snapshot with free space to spare"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    headroom.store(64 << 10, Ordering::SeqCst);
    // Past the policy's next reading, then a write wakes it.
    std::thread::sleep(Duration::from_millis(1200)); // POLICY_TICK is 1 s
    let (path, bytes) = rust_file_of(100, 512);
    c.index_bytes("o", "r", &path, &bytes, None).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        node.raft
            .wait(Some(CLUSTER_WAIT))
            .metrics(
                |m| m.snapshot.is_some(),
                "a snapshot once the headroom caps the trigger",
            )
            .await
            .unwrap();
    });
}

/// Poll `probe` until it holds; fail with `what` after [`CLUSTER_WAIT`].
fn poll_until(what: &str, mut probe: impl FnMut() -> bool) {
    let deadline = Instant::now() + CLUSTER_WAIT;
    while !probe() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Issue #211: a backlog appended while apply lags counts toward the byte
/// trigger once applied, and not before. Apply is held above a
/// byte-triggered snapshot while four ~6 KiB entries (more than the 16 KiB
/// limit in all) are appended one by one, then released one entry at a
/// time. Nothing is built while the backlog waits, nor as the first two
/// entries apply (under the limit). The third makes a snapshot due; the
/// build waits behind the fourth entry's held apply (openraft's state
/// machine runs its commands in order), so exactly one snapshot, at the
/// fourth, follows its release, and none after. Counting the unapplied
/// backlog would build as soon as the first entry applied, and again after.
#[test]
fn a_lagging_apply_counts_its_backlog_toward_the_byte_trigger_once_applied() {
    let _w = watchdog(
        "a_lagging_apply_counts_its_backlog_toward_the_byte_trigger_once_applied",
        TEST_LIMIT,
    );
    const LIMIT: u64 = 16 << 10;
    // Apply holds every entry above the index it is set to (`None`: all
    // pass); a held apply gives up after a minute, never hanging a run.
    let held: Arc<(Mutex<Option<u64>>, std::sync::Condvar)> = Arc::default();
    let gate = Arc::clone(&held);
    let tb = ClusterTestbed::with_config(1, exts(), move |_, c| {
        c.raft = Some(RaftSettings {
            snapshot_log_entries: u64::MAX,
            snapshot_log_bytes: LIMIT,
            // The fixed limit alone (issue #338 scales it with the store).
            snapshot_log_percent: 0,
            ..TEST_RAFT
        });
        let gate = Arc::clone(&gate);
        c.testing_apply_gate = Some(Arc::new(move |index| {
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut h = gate.0.lock().unwrap();
            while h.is_some_and(|x| index > x) && Instant::now() < deadline {
                h = gate
                    .1
                    .wait_timeout(h, Duration::from_millis(100))
                    .unwrap()
                    .0;
            }
        }));
    });
    let hold_above = |i: Option<u64>| {
        *held.0.lock().unwrap() = i;
        held.1.notify_all();
    };
    let node = tb.node(1).raft().unwrap().clone();
    let (built_tx, built_rx) = std::sync::mpsc::channel::<u64>();
    let built_tx = Mutex::new(built_tx);
    node.snapshots.set_on_built(Some(Arc::new(move |side, _| {
        let _ = built_tx.lock().unwrap().send(side.index);
    })));
    // A first snapshot, by bytes.
    let (path, bytes) = rust_file_of(1, 2 * LIMIT as usize);
    tb.client(1)
        .index_bytes("o", "r", &path, &bytes, None)
        .unwrap();
    let base = node.metrics().last_applied.unwrap().index;
    assert_eq!(built_rx.recv_timeout(CLUSTER_WAIT).unwrap(), base);
    poll_until("the first snapshot", || {
        node.metrics().snapshot.is_some_and(|s| s.index >= base)
    });
    // Four entries appended above it one by one (each committed on its
    // own, so each is its own apply command), none applied.
    hold_above(Some(base));
    let endpoint = tb.node(1).endpoint();
    let mut writers = Vec::new();
    for i in 1..=4u64 {
        let endpoint = endpoint.clone();
        writers.push(std::thread::spawn(move || {
            let mut cfg = graph_client::ClientConfig::new(endpoint);
            cfg.write_deadline = CLUSTER_WAIT * 2;
            let c = RemoteStore::connect(cfg).unwrap();
            let (path, bytes) = rust_file_of(10 + i as usize, 6 << 10);
            c.index_bytes("o", "r", &path, &bytes, None).unwrap();
        }));
        poll_until("the backlog entry appended", || {
            node.metrics().last_log_index >= Some(base + i)
        });
        // Past its flush and commit before the next one is proposed.
        std::thread::sleep(Duration::from_millis(100));
    }
    let quiet = |what: &str| {
        if let Ok(i) = built_rx.recv_timeout(Duration::from_millis(1000)) {
            panic!("a snapshot at {i} {what}");
        }
    };
    quiet("while the backlog waits");
    for step in 1..=3u64 {
        hold_above(Some(base + step));
        poll_until("the next backlog entry applied", || {
            tb.node(1).applied_index() >= base + step
        });
        quiet(&format!("with {step} of 4 backlog entries applied"));
    }
    hold_above(None);
    assert_eq!(
        built_rx.recv_timeout(CLUSTER_WAIT).unwrap(),
        base + 4,
        "the byte-triggered snapshot of the applied backlog"
    );
    quiet("after the backlog's snapshot");
    for w in writers {
        w.join().unwrap();
    }
    node.snapshots.set_on_built(None);
    assert_eq!(tb.client(1).count_nodes(NodeKind::File).unwrap(), 5);
}

/// QA 11: `Admin.Compact` (`vacuum --compact`) is node-local: it writes
/// no log entry and leaves the applied state as it was.
#[test]
fn compact_writes_no_log_entry() {
    let d = tempfile::tempdir().unwrap();
    let s =
        TestServer::try_start_config(bootstrap_cfg(&d.path().join("n"), "127.0.0.1:0", 1), exts())
            .unwrap();
    let c = connect(s.endpoint());
    index_files(&c, "o", "r", &(0..5).map(small_file).collect::<Vec<_>>());
    let before = c.admin_status().unwrap();
    // Forced: a small store is not worth compacting by the default (#349).
    let st = c.admin_compact_with(Some(15), true).unwrap();
    assert!(!st.skipped && st.forced, "{st:?}");
    let after = c.admin_status().unwrap();
    assert_eq!(after.last_log_index, before.last_log_index);
    assert_eq!(after.applied_index, before.applied_index);
    assert_eq!(c.count_nodes(NodeKind::File).unwrap(), 5);
}

/// #212: a file whose symbol spans fail validation is stored tokens-only
/// with a span warning; through the leader the caller gets that warning,
/// and every follower stores the file exactly as an embedded store does.
#[test]
fn degraded_tokens_only_file_replicates_identically() {
    use graph_store::conformance::invalid_symbol_span_extractors;
    let src: &[u8] = b"alpha beta gamma delta epsilon\n";
    let file = |path, language| BatchFile {
        path,
        bytes: src,
        language: Some(language),
        origin: None,
        ..Default::default()
    };
    let d = IndexOptions::default();
    let files = [file("ok.txt", "text"), file("bad.ov", "conf-overlap")];

    let mut tb = ClusterTestbed::new(3, invalid_symbol_span_extractors());
    tb.form();
    let out = tb
        .client(tb.leader())
        .index_batch("o", "r", &files, d.clone())
        .unwrap();
    assert!(out[0].as_ref().unwrap().span_warning.is_none());
    let st = out[1].as_ref().expect("degraded, not rejected");
    let w = st
        .span_warning
        .as_deref()
        .expect("the warning reaches the caller");
    // Names the extractor and its version (`conf-overlap` version 1).
    assert!(w.contains("conf-overlap-1"), "{w}");
    assert_eq!((st.symbols, st.tokens), (0, 5), "{st:?}");

    let dir = tempfile::tempdir().unwrap();
    let embedded =
        graph_store::open_store(&dir.path().join("e.redb"), invalid_symbol_span_extractors())
            .unwrap();
    embedded.index_batch("o", "r", &files, d.clone()).unwrap();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    for id in tb.ids() {
        assert_eq!(
            summary(&tb.client(id)),
            summary(embedded.as_ref()),
            "node {id}"
        );
    }
    let followers: Vec<u64> = tb.ids().into_iter().filter(|&i| i != tb.leader()).collect();
    for &id in &followers {
        run_differential(embedded.as_ref(), &replica(&tb, id));
    }
}

/// ADR 0010 D4 / story 57: `sym_fold` is derived and local. A snapshot from
/// a new leader carries it, a follower that installs that snapshot answers
/// case-insensitive lookups at once, and nothing in the Raft log names it.
#[test]
fn a_follower_installing_a_snapshot_answers_case_insensitive_lookups() {
    let raft_proto = include_str!("../../graph-proto/proto/memory_graph/v1/raft.proto");
    assert!(
        !raft_proto.contains("sym_fold") && !raft_proto.contains("exact_case"),
        "no LogCommand variant may reference sym_fold"
    );
    let mut tb = ClusterTestbed::with_config(3, exts(), |_, c| c.raft = Some(snappy()));
    tb.form();
    let leader = tb.leader();
    let laggard = tb.ids().into_iter().find(|i| *i != leader).unwrap();
    let c = tb.client(leader);
    index_files(&c, "o", "r", &[small_file(0)]);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let behind = tb
        .node(laggard)
        .raft()
        .unwrap()
        .metrics()
        .last_log_index
        .unwrap();
    tb.node_mut(laggard).stop();
    c.index_bytes(
        "o",
        "r",
        "Widget.cs",
        b"public class Widget { }\npublic class widGet { }\n",
        None,
    )
    .unwrap();
    for i in 1..20 {
        c.index_bytes("o", "r", &small_file(i).0, &small_file(i).1, None)
            .unwrap();
    }
    let raft = tb.node(leader).raft().unwrap().raft.clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        raft.wait(Some(CLUSTER_WAIT))
            .metrics(
                |m| m.purged.is_some_and(|p| p.index > behind),
                "the leader purged past the laggard",
            )
            .await
            .unwrap()
    });
    tb.node_mut(laggard).restart();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert!(
        tb.node(laggard).raft().unwrap().snapshots_installed() >= 1,
        "the laggard caught up through InstallSnapshot"
    );
    let names = |s: &dyn StoreRead, pattern: &str, exact_case: bool| -> Vec<String> {
        let mut q = SymbolQuery::new(pattern);
        q.exact_case = exact_case;
        s.search_symbols(&q)
            .unwrap()
            .into_iter()
            .map(|h| h.name)
            .collect()
    };
    let follower = tb.client(laggard);
    assert_eq!(names(&follower, "widget", false), ["Widget", "widGet"]);
    assert_eq!(names(&follower, "WID*", false), ["Widget", "widGet"]);
    assert!(names(&follower, "widget", true).is_empty());
    assert_eq!(names(&follower, "Widget", true), ["Widget"]);
    for pat in ["widget", "WID*", "f1*", "F1*"] {
        assert_eq!(
            names(&follower, pat, false),
            names(&tb.client(leader), pat, false),
            "{pat}"
        );
    }
    graph_store::conformance::run_differential(&replica(&tb, laggard), &replica(&tb, leader));
}

/// Temp files left in a node's snapshot directory.
fn snapshot_temps(node: &graph_server::raft::node::RaftNode) -> Vec<String> {
    std::fs::read_dir(node.snapshots.dir())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect()
}

/// Wait until `node` has no temp file in its snapshot folder. For a node
/// whose policy may build, or whose leader may send it a snapshot, at any
/// moment: such a file may be in use when looked at once (issue #453), but
/// it goes, and a leaked one does not.
fn wait_no_temps(node: &graph_server::raft::node::RaftNode) {
    let deadline = Instant::now() + CLUSTER_WAIT;
    loop {
        let temps = snapshot_temps(node);
        if temps.is_empty() {
            return;
        }
        assert!(Instant::now() < deadline, "temp files left: {temps:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Settings for the snapshot-recovery tests (issues #330, #331): a build
/// every 5 entries, a short back-off.
fn recovery_raft() -> RaftSettings {
    RaftSettings {
        snapshot_log_entries: 5,
        log_keep_entries: 1,
        snapshot_retry_ms: 200,
        ..TEST_RAFT
    }
}

/// Issue #330: a snapshot build that fails (here ENOSPC in the middle of
/// the export, after its temp file was written) used to end openraft's
/// Raft core ("quit RaftCore::main on error ... os error 28"), leaving a
/// node that answered nothing. Now the node keeps running and writing, the
/// temp file is removed, the failure is counted and retried with a growing
/// back-off (not every policy tick), and once the cause is gone the next
/// build succeeds and the log is purged below it.
#[test]
fn a_failed_snapshot_build_keeps_the_node_running_and_backs_off() {
    let _w = watchdog(
        "a_failed_snapshot_build_keeps_the_node_running_and_backs_off",
        TEST_LIMIT,
    );
    let tb = ClusterTestbed::with_config(1, exts(), |_, c| {
        c.raft = Some(recovery_raft());
    });
    let node = tb.node(1).raft().unwrap().clone();
    let saw_temp = Arc::new(AtomicBool::new(false));
    let fail = Arc::new(AtomicBool::new(true));
    let failed_at: Arc<Mutex<Vec<Instant>>> = Arc::default();
    let (s2, f2, t2) = (
        Arc::clone(&saw_temp),
        Arc::clone(&fail),
        Arc::clone(&failed_at),
    );
    node.snapshots
        .set_build_hook(Some(Arc::new(move |tmp: &Path| {
            if !f2.load(Ordering::SeqCst) {
                return Ok(());
            }
            t2.lock().unwrap().push(Instant::now());
            if tmp.exists() {
                s2.store(true, Ordering::SeqCst);
            }
            Err(StoreError::Storage(
                std::io::Error::from_raw_os_error(28).to_string(),
            ))
        })));
    let c = tb.client(1);
    for i in 0..6 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    poll_until("two failed builds", || {
        node.snapshots.build_state().failed >= 2
    });
    let first_two = Instant::now();
    assert!(
        saw_temp.load(Ordering::SeqCst),
        "the export wrote its temp file"
    );
    assert!(
        node.metrics().running_state.is_ok(),
        "the Raft core runs on"
    );
    assert!(node.metrics().snapshot.is_none());
    wait_no_temps(&node);
    // Writes and reads still work.
    let f = small_file(100);
    c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    assert_eq!(c.count_nodes(NodeKind::File).unwrap(), 7);
    // Backed off, doubling: 200, 400, 800, 1600 ms between failures. A
    // constant delay (even woken only by the 1 s policy tick) leaves about
    // 1 s before the fifth failure, so the last gap tells them apart.
    poll_until("five failed builds", || {
        node.snapshots.build_state().failed >= 5
    });
    let st = node.snapshots.build_state();
    let at = failed_at.lock().unwrap().clone();
    let gaps: Vec<Duration> = at.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(
        gaps.len() >= 4 && gaps[3] >= Duration::from_millis(1500),
        "the back-off doubles: gaps {gaps:?} (since two: {:?})",
        first_two.elapsed()
    );
    assert!(st.consecutive_failures >= 2, "{st:?}");
    assert!(
        st.last_error
            .as_deref()
            .unwrap_or("")
            .contains("os error 28"),
        "{st:?}"
    );
    // `cluster status` says why snapshots are blocked, with the space a
    // build needs and where.
    let blocked = c.admin_status().unwrap().snapshot_blocked;
    assert!(
        blocked.contains("os error 28")
            && blocked.contains("bytes free")
            && blocked.contains("on the volume of"),
        "{blocked}"
    );
    // Space is back: the next retry builds, and the log is purged.
    fail.store(false, Ordering::SeqCst);
    poll_until("a snapshot after the failures", || {
        let m = node.metrics();
        m.snapshot.is_some() && m.purged.is_some()
    });
    assert_eq!(node.snapshots.build_state().consecutive_failures, 0);
    poll_until("snapshots no longer blocked", || {
        c.admin_status().unwrap().snapshot_blocked.is_empty()
    });
    assert!(node.metrics().running_state.is_ok());
    assert_eq!(snapshot_temps(&node), Vec::<String>::new());
    node.snapshots.set_build_hook(None);
}

/// Issue #331: a long snapshot build (parked inside the export, holding
/// its export lease) does not stop the node answering: the health
/// service, reads and writes all answer within 2 s while it runs. It logs
/// its progress, and is neither reported as failed nor triggered again
/// however long it runs (it used to be, every 30 s); once it ends the log
/// is purged below it.
#[test]
fn a_long_snapshot_build_is_waited_for_and_the_node_keeps_answering() {
    let _w = watchdog(
        "a_long_snapshot_build_is_waited_for_and_the_node_keeps_answering",
        TEST_LIMIT,
    );
    let tb = ClusterTestbed::with_config(1, exts(), |_, c| {
        c.raft = Some(recovery_raft());
    });
    let node = tb.node(1).raft().unwrap().clone();
    node.snapshots.set_progress_every(Duration::from_millis(50));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    let release_rx = Mutex::new(Some(release_rx));
    node.snapshots
        .set_build_hook(Some(Arc::new(move |_: &Path| {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
                if let Some(rx) = release_rx.lock().unwrap().take() {
                    let _ = rx.recv_timeout(CLUSTER_WAIT * 3);
                }
            }
            Ok(())
        })));
    let c = tb.client(1);
    for i in 0..6 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    entered_rx
        .recv_timeout(CLUSTER_WAIT)
        .expect("a build reached the export");
    // Several times the 200 ms retry interval.
    std::thread::sleep(Duration::from_millis(1200));
    let st = node.snapshots.build_state();
    assert!(st.running(), "{st:?}");
    assert_eq!((st.started, st.failed), (1, 0), "{st:?}");
    // Issue #337: `cluster status` reports the build's progress from the
    // export's counts (the export is done; the hook stands after it).
    let b = c
        .admin_status()
        .unwrap()
        .snapshot_build
        .expect("a running build's progress");
    assert_eq!(b.tables_done, b.tables_total, "{b:?}");
    assert!(b.tables_total >= 15, "{b:?}");
    assert_eq!(b.rows_written, b.rows_total, "{b:?}");
    assert!(b.written_bytes > 0 && b.store_bytes > 0, "{b:?}");
    // Issue #339: rows copied of the rows to copy, so a finished copy is at
    // 100 (it was bytes against the store file's size, ending near 32%).
    assert_eq!(b.approx_percent, 100, "{b:?}");
    for _ in 0..3 {
        let t = Instant::now();
        assert!(
            graph_client::probe_health(&tb.node(1).endpoint(), "", Duration::from_secs(2)).unwrap(),
            "health answers during the build"
        );
        assert_eq!(c.count_nodes(NodeKind::File).unwrap(), 6);
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }
    let t = Instant::now();
    let f = small_file(200);
    c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "write took {:?}",
        t.elapsed()
    );
    release_tx.send(()).unwrap();
    poll_until("the long build's snapshot and purge", || {
        let m = node.metrics();
        m.snapshot.is_some() && m.purged.is_some()
    });
    assert!(
        node.snapshots.progress_reports() >= 3,
        "progress logged: {}",
        node.snapshots.progress_reports()
    );
    assert_eq!(node.snapshots.build_state().failed, 0);
    // Well under the default --snapshot-stall-warn (10m): no stall.
    assert_eq!(node.snapshots.stall_warnings(), 0);
    poll_until("no build progress once it ended", || {
        c.admin_status().unwrap().snapshot_build.is_none()
    });
    assert!(!node.snapshots.build_state().running());
    node.snapshots.set_build_hook(None);
}

/// Issue #339: a build whose counts stop moving (here one parked after its
/// export by the build hook) is shown stalled by `cluster status` once
/// `--snapshot-stall-warn` has passed, and the warning is logged once per
/// stall, however long it lasts. With the check off (0) nothing is stalled.
#[test]
fn a_stalled_snapshot_build_is_warned_once_and_shown_in_status() {
    let _w = watchdog(
        "a_stalled_snapshot_build_is_warned_once_and_shown_in_status",
        TEST_LIMIT,
    );
    let threshold = Duration::from_millis(400);
    let tb = ClusterTestbed::with_config(1, exts(), |_, c| {
        c.raft = Some(recovery_raft());
        c.snapshot_stall_warn = threshold;
    });
    let node = tb.node(1).raft().unwrap().clone();
    assert_eq!(
        node.snapshots.stall_warn(),
        threshold,
        "the config reached it"
    );
    node.snapshots.set_progress_every(Duration::from_millis(50));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    let release_rx = Mutex::new(Some(release_rx));
    node.snapshots
        .set_build_hook(Some(Arc::new(move |_: &Path| {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
                if let Some(rx) = release_rx.lock().unwrap().take() {
                    let _ = rx.recv_timeout(CLUSTER_WAIT * 3);
                }
            }
            Ok(())
        })));
    let c = tb.client(1);
    for i in 0..6 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    entered_rx
        .recv_timeout(CLUSTER_WAIT)
        .expect("a build reached the export");
    poll_until("the parked build is shown stalled", || {
        c.admin_status()
            .unwrap()
            .snapshot_build
            .is_some_and(|b| b.stalled)
    });
    // The warning lands within a progress tick of the status. (On a loaded
    // machine the build may also have stalled, and resumed, before its
    // export reported anything: count relative to that.)
    poll_until("the stall's warning", || {
        node.snapshots.stall_warnings() == node.snapshots.stall_resumes() + 1
    });
    let counts = || {
        (
            node.snapshots.stall_warnings(),
            node.snapshots.stall_resumes(),
        )
    };
    let at_stall = counts();
    // Several thresholds more: still one warning for this one stall.
    std::thread::sleep(threshold * 3);
    assert_eq!(counts(), at_stall);
    let b = c
        .admin_status()
        .unwrap()
        .snapshot_build
        .expect("still building");
    assert!(b.stalled, "{b:?}");
    assert!(b.stalled_for_secs >= 1, "{b:?}");
    assert_eq!(b.approx_percent, 100, "the copy itself is done: {b:?}");
    // The check off: the same build is not reported stalled.
    node.snapshots.set_stall_warn(Duration::ZERO);
    let b = c
        .admin_status()
        .unwrap()
        .snapshot_build
        .expect("still building");
    assert!(!b.stalled && b.stalled_for_secs == 0, "{b:?}");
    node.snapshots.set_stall_warn(threshold);
    release_tx.send(()).unwrap();
    poll_until("the build's snapshot", || node.metrics().snapshot.is_some());
    poll_until("no build progress once it ended", || {
        c.admin_status().unwrap().snapshot_build.is_none()
    });
    // No second warning. Entering the post-copy steps is progress (issue
    // #373), so a progress tick that sees it before the build ends logs one
    // resume line.
    let (w, r) = counts();
    assert_eq!(w, at_stall.0);
    assert!(
        r == at_stall.1 || r == at_stall.1 + 1,
        "{r} vs {at_stall:?}"
    );
    assert_eq!(node.snapshots.build_state().failed, 0);
    node.snapshots.set_build_hook(None);
}

/// Issue #373: the stall guard stays alive after the copy. A build parked
/// in a post-copy step (a hung open, then a hung fsync) is warned once per
/// step and shows the step in `cluster status`; entering the next step is
/// progress, so the second step's stall is a new one (one resume between).
#[test]
fn a_build_stalled_after_its_copy_is_warned_per_step() {
    let _w = watchdog(
        "a_build_stalled_after_its_copy_is_warned_per_step",
        TEST_LIMIT,
    );
    let threshold = Duration::from_millis(400);
    let tb = ClusterTestbed::with_config(1, exts(), |_, c| {
        c.raft = Some(recovery_raft());
        c.snapshot_stall_warn = threshold;
    });
    let node = tb.node(1).raft().unwrap().clone();
    node.snapshots.set_progress_every(Duration::from_millis(50));
    // Park the first build to reach "open", then the same build at "fsync".
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<&'static str>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let gate = Mutex::new(Some((entered_tx, release_rx)));
    node.snapshots
        .set_phase_hook(Some(Arc::new(move |phase: &'static str| {
            if phase != "open" && phase != "fsync" {
                return;
            }
            let g = gate.lock().unwrap();
            if let Some((tx, rx)) = g.as_ref() {
                let _ = tx.send(phase);
                let _ = rx.recv_timeout(CLUSTER_WAIT * 3);
            }
            if phase == "fsync" {
                drop(g);
                gate.lock().unwrap().take();
            }
        })));
    let counts = || {
        (
            node.snapshots.stall_warnings(),
            node.snapshots.stall_resumes(),
        )
    };
    let c = tb.client(1);
    for i in 0..6 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    assert_eq!(entered_rx.recv_timeout(CLUSTER_WAIT), Ok("open"));
    // (A loaded machine may have stalled and resumed during the copy.)
    let (w0, r0) = counts();
    let status = || c.admin_status().unwrap().snapshot_build.expect("building");
    poll_until("the build parked in open is shown stalled", || {
        let b = status();
        b.stalled && b.phase == "open"
    });
    poll_until("one warning for the open step", || {
        counts().0 > w0 && counts().0 == counts().1 + 1
    });
    let at_open = counts();
    std::thread::sleep(threshold * 3);
    assert_eq!(counts(), at_open, "one warning per stall");
    release_tx.send(()).unwrap();
    assert_eq!(entered_rx.recv_timeout(CLUSTER_WAIT), Ok("fsync"));
    poll_until("the build parked in fsync is shown stalled", || {
        let b = status();
        b.stalled && b.phase == "fsync"
    });
    // The step boundary reset the stall: resumed once, then warned again.
    poll_until("a second warning, for the fsync step", || {
        counts() == (at_open.0 + 1, at_open.1 + 1)
    });
    std::thread::sleep(threshold * 3);
    assert_eq!(counts(), (at_open.0 + 1, at_open.1 + 1));
    assert!(r0 <= at_open.1);
    release_tx.send(()).unwrap();
    poll_until("the build's snapshot", || node.metrics().snapshot.is_some());
    poll_until("no build progress once it ended", || {
        c.admin_status().unwrap().snapshot_build.is_none()
    });
    assert_eq!(node.snapshots.build_state().failed, 0);
    node.snapshots.set_phase_hook(None);
}

/// Issue #337 (QA review): a graceful stop while a `cluster snapshot` RPC
/// waits on a build cancels the build when the stop begins, not after the
/// request drain (which that waiting RPC would hold open for the whole
/// grace period, 30 s here): the RPC answers at once, the drain ends, and
/// the node stops within a few seconds with the build counted cancelled.
#[test]
fn a_graceful_stop_cancels_a_build_a_cluster_snapshot_waits_on() {
    let _w = watchdog(
        "a_graceful_stop_cancels_a_build_a_cluster_snapshot_waits_on",
        TEST_LIMIT,
    );
    let mut tb = ClusterTestbed::with_config(1, exts(), |_, c| {
        c.raft = Some(recovery_raft());
        c.shutdown_grace = Duration::from_secs(30);
    });
    let node = tb.node(1).raft().unwrap().clone();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    let weak = Arc::downgrade(&node.snapshots);
    node.snapshots
        .set_build_hook(Some(Arc::new(move |_: &Path| {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let until = Instant::now() + Duration::from_secs(60);
            while Instant::now() < until && !weak.upgrade().is_some_and(|s| s.cancel_requested()) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        })));
    let c = tb.client(1);
    // Below the policy's threshold: only `cluster snapshot` builds.
    for i in 0..2 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    let waiter = std::thread::spawn(move || {
        let r = c.admin_trigger_snapshot(None);
        (r, Instant::now())
    });
    entered_rx
        .recv_timeout(CLUSTER_WAIT)
        .expect("the build reached the export");
    let t = Instant::now();
    tb.node_mut(1).stop();
    let took = t.elapsed();
    let (r, answered) = waiter.join().unwrap();
    assert!(
        took < Duration::from_secs(10),
        "the stop waited {took:?} (the drain held open by the waiting RPC)"
    );
    let e = r.expect_err("the build was cancelled");
    assert!(
        answered.duration_since(t) < Duration::from_secs(10),
        "the RPC answered after {:?}: {e}",
        answered.duration_since(t)
    );
    let st = node.snapshots.build_state();
    assert_eq!(
        (st.started, st.finished, st.cancelled, st.failed),
        (1, 1, 1, 0),
        "{st:?}"
    );
    assert_eq!(snapshot_temps(&node), Vec::<String>::new(), "temp removed");
}

/// Issue #337: a graceful stop while a snapshot build is copying the store
/// cancels the build (here one parked in the export for up to a minute,
/// polling for the cancel like the export polls its token) instead of
/// waiting for it: the node stops within seconds, the build counts as
/// cancelled, not failed, and no temp file is left. The node restarts on
/// the same directory and builds again.
#[test]
fn a_graceful_stop_cancels_a_running_snapshot_build() {
    let _w = watchdog(
        "a_graceful_stop_cancels_a_running_snapshot_build",
        TEST_LIMIT,
    );
    let mut tb = ClusterTestbed::with_config(1, exts(), |_, c| {
        c.raft = Some(recovery_raft());
    });
    let node = tb.node(1).raft().unwrap().clone();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    let weak = Arc::downgrade(&node.snapshots);
    node.snapshots
        .set_build_hook(Some(Arc::new(move |_: &Path| {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let until = Instant::now() + Duration::from_secs(60);
            while Instant::now() < until && !weak.upgrade().is_some_and(|s| s.cancel_requested()) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        })));
    let c = tb.client(1);
    for i in 0..6 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    entered_rx
        .recv_timeout(CLUSTER_WAIT)
        .expect("a build reached the export");
    assert!(node.snapshots.build_state().running());
    drop(c);
    let t = Instant::now();
    tb.node_mut(1).stop();
    assert!(
        t.elapsed() < Duration::from_secs(15),
        "the stop waited {:?} for the build",
        t.elapsed()
    );
    let st = node.snapshots.build_state();
    assert_eq!(
        (st.started, st.finished, st.cancelled, st.failed),
        (1, 1, 1, 0),
        "{st:?}"
    );
    assert_eq!(snapshot_temps(&node), Vec::<String>::new(), "temp removed");
    drop(node);
    tb.node_mut(1).restart();
    let node = tb.node(1).raft().unwrap().clone();
    let c = tb.client(1);
    for i in 10..16 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    poll_until("a snapshot after the restart", || {
        node.metrics().snapshot.is_some()
    });
    assert_eq!(node.snapshots.build_state().cancelled, 0);
}

/// Issue #366: a graceful stop while `vacuum --compact --server`
/// (`Admin.Compact`) is copying the store cancels the compact (here one
/// parked on its first progress report for up to a minute, polling its
/// token like the copy does) instead of waiting for it under the slot's
/// write lock: `cluster status` shows the compact while it runs, the node
/// stops within seconds, the caller is told the server is shutting down,
/// no temp copy is left, and the node restarts on the intact store.
#[test]
fn a_graceful_stop_cancels_a_running_compact() {
    let _w = watchdog("a_graceful_stop_cancels_a_running_compact", TEST_LIMIT);
    let mut tb = ClusterTestbed::with_config(1, exts(), |_, c| {
        c.raft = Some(recovery_raft());
    });
    let node = tb.node(1).raft().unwrap().clone();
    let store = tb.node(1).slot().unwrap().path().to_path_buf();
    let c = tb.client(1);
    for i in 0..6 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    let files = c.count_nodes(NodeKind::File).unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    node.snapshots
        .set_compact_hook(Some(Arc::new(move |token: &graph_store::CancelToken| {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let until = Instant::now() + Duration::from_secs(60);
            while Instant::now() < until && !token.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
        })));
    let compact = std::thread::spawn(move || c.admin_compact_with(Some(0), true));
    entered_rx
        .recv_timeout(CLUSTER_WAIT)
        .expect("the compact is copying");
    let st = tb.client(1).admin_status().unwrap();
    let p = st.compact.expect("cluster status shows the compact");
    assert!(p.tables_total > 0, "{p:?}");
    let t = Instant::now();
    tb.node_mut(1).stop();
    assert!(
        t.elapsed() < Duration::from_secs(15),
        "the stop waited {:?} for the compact",
        t.elapsed()
    );
    let r = compact.join().unwrap();
    let e = r.expect_err("the compact was cancelled");
    assert!(e.to_string().contains("shutting down"), "{e}");
    let temps: Vec<String> = std::fs::read_dir(store.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.contains("compact-"))
        .collect();
    assert!(temps.is_empty(), "temp copy left: {temps:?}");
    node.snapshots.set_compact_hook(None);
    drop(node);
    tb.node_mut(1).restart();
    assert_eq!(
        tb.client(1).count_nodes(NodeKind::File).unwrap(),
        files,
        "the store is intact"
    );
}

/// Issue #342 (with #336/#337): in a three-node cluster a follower's long
/// snapshot build (parked inside the export for up to two minutes, polling
/// for the cancel like the export polls its token) meets an incoming
/// `InstallSnapshot`: the follower is cut off mid-build while the leader
/// writes on and purges past it, then healed, so the leader sends its
/// snapshot. Nothing deadlocks: the install cancels the build and lands
/// promptly; the build counts as cancelled (started == finished, no
/// failure); no temp file or export lease is left; `snapshot_blocked` is
/// clear; and the follower replicates new writes afterwards.
///
/// The first install is not the end of it (issue #453). The leader may still
/// be building, or a new one elected, and then purges past what it just
/// sent and sends a second snapshot; and the follower's policy may start
/// another build at once, which that second install cancels too. So what is
/// left behind is waited for: a file or lease in use goes, a leaked one
/// stays and times the wait out. And no fixed number of writes makes the
/// follower build: a snapshot installed among them leaves it only a few
/// entries above that one. So a wait for its build writes on.
#[test]
fn a_follower_install_cancels_its_long_snapshot_build() {
    let _w = watchdog(
        "a_follower_install_cancels_its_long_snapshot_build",
        TEST_LIMIT,
    );
    const F: u64 = 3;
    let tb = {
        let mut tb = ClusterTestbed::with_config(3, exts(), |_, c| {
            c.raft = Some(recovery_raft());
        });
        tb.form();
        tb
    };
    assert_eq!(tb.leader(), 1, "node 1 bootstrapped and leads");
    let mut files = 0usize;
    // `everywhere`: wait until every node applied it (not while one is cut off).
    let mut write = |tb: &ClusterTestbed, n: usize, everywhere: bool| {
        let c = tb.client(tb.leader());
        for _ in 0..n {
            let f = small_file(files);
            c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
            files += 1;
        }
        if everywhere {
            tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
        }
        files
    };
    // Wait for a build (or the purge after it), writing on every second.
    let write_until = |tb: &ClusterTestbed,
                       write: &mut dyn FnMut(&ClusterTestbed, usize, bool) -> usize,
                       what: &str,
                       probe: &mut dyn FnMut() -> bool| {
        let mut wrote = Instant::now();
        poll_until(what, || {
            if probe() {
                return true;
            }
            if wrote.elapsed() >= Duration::from_secs(1) {
                write(tb, 1, false);
                wrote = Instant::now();
            }
            false
        });
    };
    write(&tb, 6, true);
    let node = tb.node(F).raft().unwrap().clone();
    let slot = Arc::clone(tb.node(F).slot().unwrap());
    write_until(
        &tb,
        &mut write,
        "the follower's first snapshot",
        &mut || node.metrics().snapshot.is_some() && !node.snapshots.build_state().running(),
    );
    let before = node.snapshots.build_state();
    assert_eq!(before.failed, 0, "{before:?}");

    // Park the follower's next build inside its export. `cancelled_rx` hears
    // from it only if it was cancelled there.
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (cancelled_tx, cancelled_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Mutex::new(Some((entered_tx, cancelled_tx)));
    let weak = Arc::downgrade(&node.snapshots);
    node.snapshots
        .set_build_hook(Some(Arc::new(move |_: &Path| {
            // Only the first build parks; later ones go straight through.
            let Some((entered, cancelled)) = entered_tx.lock().unwrap().take() else {
                return Ok(());
            };
            let _ = entered.send(());
            let until = Instant::now() + Duration::from_secs(120);
            while Instant::now() < until {
                if weak.upgrade().is_some_and(|s| s.cancel_requested()) {
                    let _ = cancelled.send(());
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        })));
    write(&tb, 6, true);
    write_until(
        &tb,
        &mut write,
        "the follower's build reached its export",
        &mut || entered_rx.try_recv().is_ok(),
    );
    assert!(node.snapshots.build_state().running());
    assert_eq!(slot.exports_running(), 1, "the build holds its lease");

    // Cut the follower off mid-build; the leader writes on and purges past it.
    let behind = node.metrics().last_log_index.unwrap();
    let installed_before = node.snapshots_installed();
    tb.partition(&[F], &[1, 2]);
    write(&tb, 30, false);
    let lead = tb.node(tb.leader()).raft().unwrap().clone();
    write_until(
        &tb,
        &mut write,
        "the leader purged past the follower",
        &mut || lead.metrics().purged.is_some_and(|p| p.index > behind),
    );
    assert!(
        node.snapshots.build_state().running(),
        "still parked while cut off"
    );
    assert_eq!(node.snapshots_installed(), installed_before);

    // Heal: the leader (perhaps a new one, after the follower's elections)
    // sends its snapshot, whose install cancels the parked build.
    let t = Instant::now();
    let sent_before = tb.faults().snapshots_sent().len();
    tb.heal();
    poll_until("the follower installed the leader's snapshot", || {
        node.snapshots_installed() > installed_before
    });
    let took = t.elapsed();
    cancelled_rx
        .recv_timeout(CLUSTER_WAIT)
        .expect("the parked build was cancelled");
    let mut st = node.snapshots.build_state();
    poll_until("the follower's builds ended", || {
        st = node.snapshots.build_state();
        st.started == st.finished
    });
    assert!(
        st.cancelled > before.cancelled,
        "the parked build counts as cancelled: {st:?}"
    );
    assert_eq!((st.failed, st.consecutive_failures), (0, 0), "{st:?}");
    assert!(
        took < CLUSTER_WAIT,
        "the install took {took:?} after the heal"
    );
    poll_until("no export lease left", || slot.exports_running() == 0);
    wait_no_temps(&node);
    assert!(
        node.metrics().running_state.is_ok(),
        "the Raft core runs on"
    );
    poll_until("the follower's snapshots not blocked", || {
        tb.client(F)
            .admin_status()
            .unwrap()
            .snapshot_blocked
            .is_empty()
    });
    // openraft reports the install a moment after it is counted.
    poll_until("the installed snapshot in the metrics", || {
        node.metrics().snapshot.is_some_and(|s| s.index > behind)
    });
    let installed = node.metrics().snapshot.unwrap();

    // The follower replicates on (and its later builds go through).
    let built = node.snapshots.built();
    let total = write(&tb, 6, true);
    assert_eq!(tb.client(F).count_nodes(NodeKind::File).unwrap(), total);
    write_until(
        &tb,
        &mut write,
        "a snapshot of the follower's own after the install",
        &mut || {
            node.snapshots.built() > built
                && node
                    .metrics()
                    .snapshot
                    .is_some_and(|s| s.index > installed.index)
        },
    );
    let st = node.snapshots.build_state();
    assert_eq!(st.failed, 0, "{st:?}");
    // One or a few snapshots are due (see above): far fewer than this, which
    // an install that always leads to another passes.
    let sent = tb.faults().snapshots_sent().split_off(sent_before);
    let to_f = sent.iter().filter(|s| s.to == F).count();
    assert!(to_f <= 20, "{to_f} snapshots sent after the heal: {sent:?}");
    node.snapshots.set_build_hook(None);
}

/// Issue #330: with the disk guard off (the `--db` default) a build still
/// needs room for a full copy of the store: without it, it is postponed
/// (never started, so it cannot fill the disk), and built once space frees.
#[test]
fn a_snapshot_build_without_room_for_its_copy_is_postponed_with_the_guard_off() {
    let _w = watchdog(
        "a_snapshot_build_without_room_for_its_copy_is_postponed_with_the_guard_off",
        TEST_LIMIT,
    );
    let free = Arc::new(AtomicU64::new(1));
    let f2 = Arc::clone(&free);
    let tb = ClusterTestbed::with_config(1, exts(), move |_, c| {
        c.raft = Some(recovery_raft());
        let f = Arc::clone(&f2);
        c.min_free_disk = 0;
        c.free_space_probe = Some(Arc::new(move |_| Some(f.load(Ordering::SeqCst))));
    });
    let node = tb.node(1).raft().unwrap().clone();
    let c = tb.client(1);
    for i in 0..6 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(node.snapshots.build_state().started, 0, "postponed");
    assert!(node.metrics().snapshot.is_none());
    let blocked = c.admin_status().unwrap().snapshot_blocked;
    assert!(blocked.contains("snapshot postponed"), "{blocked}");
    free.store(u64::MAX, Ordering::SeqCst);
    poll_until("the postponed snapshot", || {
        node.metrics().snapshot.is_some()
    });
    poll_until("the postponement cleared from status", || {
        c.admin_status().unwrap().snapshot_blocked.is_empty()
    });
}

/// Review of #333: `cluster snapshot` (`snapshot_now`) checks for room for
/// the copy, and a build that fails while it waits answers that failure at
/// once (a full disk as `disk full`, RESOURCE_EXHAUSTED on the wire, with
/// the space needed and the volume), not a timeout.
#[test]
fn snapshot_now_answers_a_failed_build_at_once() {
    let _w = watchdog("snapshot_now_answers_a_failed_build_at_once", TEST_LIMIT);
    let tb = ClusterTestbed::with_config(1, exts(), |_, c| {
        c.raft = Some(RaftSettings {
            snapshot_log_entries: u64::MAX,
            ..recovery_raft()
        });
    });
    let node = tb.node(1).raft().unwrap().clone();
    node.snapshots.set_build_hook(Some(Arc::new(|_: &Path| {
        Err(StoreError::Storage(
            std::io::Error::from_raw_os_error(28).to_string(),
        ))
    })));
    let c = tb.client(1);
    let f = small_file(1);
    c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let t = Instant::now();
    let e = rt
        .block_on(node.snapshot_now(CLUSTER_WAIT))
        .expect_err("the build failed");
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    let msg = e.to_string();
    assert!(graph_proto::error::is_disk_full(&msg), "{msg}");
    assert!(
        msg.contains("bytes free") && msg.contains("on the volume of"),
        "{msg}"
    );
    assert!(node.metrics().running_state.is_ok());
    node.snapshots.set_build_hook(None);
    let (index, _) = rt.block_on(node.snapshot_now(CLUSTER_WAIT)).unwrap();
    assert!(index > 0);
}

/// Issue #408: `cluster snapshot` asked while an automatic build runs is
/// not answered by that build alone. It ends below the requested index and
/// (having taken longer than `DUTY_FLOOR_MIN`) makes the policy wait as
/// long again; the explicit request builds again as soon as it ends,
/// without that wait, and answers a snapshot at or above its index.
#[test]
fn snapshot_now_builds_again_after_an_automatic_build_below_its_index() {
    let _w = watchdog(
        "snapshot_now_builds_again_after_an_automatic_build_below_its_index",
        TEST_LIMIT,
    );
    // Longer than DUTY_FLOOR_MIN (5 s), so the policy backs off as long.
    const PARK: Duration = Duration::from_secs(8);
    let tb = ClusterTestbed::with_config(1, exts(), |_, c| {
        c.raft = Some(recovery_raft());
    });
    let node = tb.node(1).raft().unwrap().clone();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    node.snapshots
        .set_build_hook(Some(Arc::new(move |_: &Path| {
            // Only the first (automatic) build is slow.
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
                std::thread::sleep(PARK);
            }
            Ok(())
        })));
    let c = tb.client(1);
    let mut files = 0;
    let mut write = |n: usize| {
        for _ in 0..n {
            let f = small_file(files);
            c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
            files += 1;
        }
    };
    write(6);
    entered_rx
        .recv_timeout(CLUSTER_WAIT)
        .expect("the automatic build started");
    let entered = Instant::now();
    let parked_at = node.metrics().last_applied.unwrap().index;
    write(3);
    let applied = node.metrics().last_applied.unwrap().index;
    assert!(applied > parked_at, "{applied} > {parked_at}");
    assert!(node.snapshots.build_state().running());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // Before the fix the next build started only after the policy's wait,
    // at the earliest 2 x PARK after the automatic build began.
    let (index, _) = rt
        .block_on(node.snapshot_now(PARK + Duration::from_secs(4)))
        .expect("a snapshot at or above the requested index");
    let took = entered.elapsed();
    assert!(index >= applied, "{index} >= {applied}");
    assert!(took < PARK * 2, "{took:?}");
    let st = node.snapshots.build_state();
    assert!(st.finished >= 2 && st.failed == 0, "{st:?}");
    node.snapshots.set_build_hook(None);
}

/// Issue #408: when the build `cluster snapshot` waited on ends below its
/// index and the disk guard now refuses another, it answers that refusal
/// at once, not after its timeout.
#[test]
fn snapshot_now_answers_a_refused_rebuild_at_once() {
    let _w = watchdog("snapshot_now_answers_a_refused_rebuild_at_once", TEST_LIMIT);
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let f2 = Arc::clone(&free);
    let f_hook = Arc::clone(&free);
    let tb = ClusterTestbed::with_config(1, exts(), move |_, c| {
        c.raft = Some(recovery_raft());
        let f = Arc::clone(&f2);
        c.min_free_disk = 0;
        c.free_space_probe = Some(Arc::new(move |_| Some(f.load(Ordering::SeqCst))));
    });
    let node = tb.node(1).raft().unwrap().clone();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    // The automatic build parks until the test has asked (the request has
    // passed the disk guard), then fills the volume before it ends: the
    // order is fixed by the signal, not by wall-clock time.
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let go_rx = Mutex::new(go_rx);
    node.snapshots
        .set_build_hook(Some(Arc::new(move |_: &Path| {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
                go_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(CLUSTER_WAIT)
                    .expect("the test asked for a snapshot");
                f_hook.store(1, Ordering::SeqCst);
            }
            Ok(())
        })));
    let c = tb.client(1);
    for i in 0..9 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
        if i == 5 {
            entered_rx
                .recv_timeout(CLUSTER_WAIT)
                .expect("the automatic build started");
        }
    }
    assert!(node.snapshots.build_state().running());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let t = Instant::now();
    let e = rt
        .block_on(async {
            let ask = node.snapshot_now(CLUSTER_WAIT);
            // `biased`: `ask` is polled first, and its first poll runs the
            // disk guard before it awaits; only then is the parked build
            // released, and it fills the volume before it ends.
            let release = async {
                go_tx.send(()).unwrap();
                std::future::pending::<()>().await
            };
            tokio::select! { biased; r = ask => r, _ = release => unreachable!() }
        })
        .expect_err("the rebuild was refused");
    assert_eq!(free.load(Ordering::SeqCst), 1);
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    let msg = e.to_string();
    assert!(graph_proto::error::is_disk_full(&msg), "{msg}");
    node.snapshots.set_build_hook(None);
}

/// Issue #341: [`recovery_raft`], except that the leader (node 1) keeps 20
/// entries below its snapshot, so a follower that is merely slow (a loaded
/// CI host) is caught up from the log, not by a snapshot: the test decides
/// when a snapshot is sent, by stopping a node while the leader writes on.
fn issue_341_raft(id: u64) -> RaftSettings {
    RaftSettings {
        log_keep_entries: if id == 1 { 20 } else { 1 },
        ..recovery_raft()
    }
}

/// Issue #341: a build hook that fails every build with os error 28
/// (ENOSPC on Unix) inside the export, after the temp file was written,
/// while `fail` is set, counting each failure in `failures`.
fn failing_build_hook(
    fail: Arc<AtomicBool>,
    failures: Arc<AtomicU64>,
) -> graph_server::raft::snapshot_dir::BuildHook {
    Arc::new(move |_: &Path| {
        if !fail.load(Ordering::SeqCst) {
            return Ok(());
        }
        failures.fetch_add(1, Ordering::SeqCst);
        Err(StoreError::Storage(
            std::io::Error::from_raw_os_error(28).to_string(),
        ))
    })
}

/// Issue #341: what a node with no snapshot yet must look like while its
/// builds fail: still running, no snapshot with a log id adopted, nothing
/// purged, nothing on disk (no snapshot, no temp file, no `not-built`
/// file), and the failure counted with its cause. (The builder's fallback
/// here is the empty `not-built` snapshot, whose last log id is `None`;
/// openraft drops it, so it cannot show up in the metrics either way.)
fn assert_builds_failing(node: &graph_server::raft::node::RaftNode) {
    let m = node.metrics();
    assert!(m.running_state.is_ok(), "the Raft core runs on");
    assert!(
        m.snapshot.is_none(),
        "no snapshot with a log id adopted: {:?}",
        m.snapshot
    );
    assert!(m.purged.is_none(), "nothing purged: {:?}", m.purged);
    assert!(node.snapshots.current().is_none(), "no snapshot on disk");
    assert_eq!(node.snapshots.built(), 0);
    // The failing builds retry every few hundred ms, so one may be in
    // flight (its temp file written, its failure not yet cleaned up) at
    // any instant; on a loaded host that was seen on main too. What must
    // hold is that no temp file is left behind: one appears between
    // builds.
    wait_no_temps(node);
    assert!(
        !node.snapshots.dir().join("not-built").exists(),
        "the fallback is never written"
    );
    let st = node.snapshots.build_state();
    assert!(st.failed >= 1 && st.consecutive_failures >= 1, "{st:?}");
    assert!(
        st.last_error
            .as_deref()
            .unwrap_or("")
            .contains("os error 28"),
        "{st:?}"
    );
}

/// Issue #341: every snapshot any node tried to send was a real, built one
/// (a log id, not the `not-built` fallback), no running node has a
/// `not-built` file, and every current snapshot on disk has a log id.
fn assert_no_fallback_anywhere(tb: &ClusterTestbed) {
    for s in tb.faults().snapshots_sent() {
        assert!(s.last_log_id.is_some(), "an empty snapshot was sent: {s:?}");
        assert_ne!(s.snapshot_id, "not-built", "{s:?}");
    }
    for id in tb.ids() {
        let Some(raft) = tb.node(id).raft() else {
            continue;
        };
        assert!(
            !raft.snapshots.dir().join("not-built").exists(),
            "node {id}: the fallback is never written"
        );
        if let Some((side, _)) = raft.snapshots.current() {
            assert!(side.last_log_id.is_some(), "node {id}: {side:?}");
        }
    }
}

/// Issue #341 (follow-up of #333, whose build-failure tests use one node):
/// in a three-node cluster, every snapshot build on one follower fails
/// with os error 28 (ENOSPC on Unix) inside the export, after its temp file
/// was written. The builder's fallback answer is never adopted, streamed or
/// installed anywhere; the follower keeps replicating and answering,
/// reports the failure (build counters, `last_error`, the `cluster status`
/// reason), and still does after a restart with the builds failing on.
/// Once the failure clears its next build succeeds and it purges its log.
/// Failing again with a real snapshot on disk, the fallback is that
/// snapshot: nothing is replaced or sent, and it recovers again. A laggard
/// caught up by the leader shows that snapshots on the wire are recorded
/// (and that the record outlives `heal`), and the failing follower itself,
/// lagging behind the leader's purge, still installs the leader's snapshot.
#[test]
fn a_follower_whose_snapshot_builds_fail_keeps_replicating_and_recovers() {
    let _w = watchdog(
        "a_follower_whose_snapshot_builds_fail_keeps_replicating_and_recovers",
        TEST_LIMIT,
    );
    // Node 1 bootstraps and leads; node 3 is the failing follower, node 2
    // the healthy one.
    const F: u64 = 3;
    const OTHER: u64 = 2;
    let fail = Arc::new(AtomicBool::new(true));
    let hook_failures = Arc::new(AtomicU64::new(0));
    let (fail2, failures2) = (Arc::clone(&fail), Arc::clone(&hook_failures));
    let mut tb = ClusterTestbed::with_config(3, exts(), move |id, c| {
        c.raft = Some(issue_341_raft(id));
        if id == F {
            // On the config, not the running node's directory: it survives
            // the restarts below and covers any start-up build.
            c.testing_snapshot_build_hook = Some(failing_build_hook(
                Arc::clone(&fail2),
                Arc::clone(&failures2),
            ));
        }
    });
    tb.form();
    let leader = tb.leader();
    assert_eq!(leader, 1, "node 1 bootstrapped and leads");
    let c = tb.client(leader);
    let status_blocked =
        |tb: &ClusterTestbed| tb.client(F).admin_status().unwrap().snapshot_blocked;
    let mut files = 0usize;
    let mut write = |c: &RemoteStore, n: usize| {
        for _ in 0..n {
            let f = small_file(files);
            c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
            files += 1;
        }
        files
    };

    // 1. The follower's builds fail; it replicates on, and says why.
    write(&c, 6);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let node = tb.node(F).raft().unwrap().clone();
    poll_until("two failed builds on the follower", || {
        node.snapshots.build_state().failed >= 2
    });
    // The healthy nodes build as usual (the follower purges too; the
    // leader keeps 20 entries, more than it has yet).
    for id in [leader, OTHER] {
        let n = tb.node(id).raft().unwrap().clone();
        poll_until("a snapshot (and purge) on a healthy node", || {
            let m = n.metrics();
            m.snapshot.is_some() && (id == leader || m.purged.is_some())
        });
        assert_eq!(n.snapshots.build_state().failed, 0, "node {id}");
    }
    assert_builds_failing(&node);
    poll_until("the follower's status reports the failed build", || {
        status_blocked(&tb).contains("os error 28")
    });
    let blocked = status_blocked(&tb);
    assert!(
        blocked.contains("bytes free") && blocked.contains("on the volume of"),
        "{blocked}"
    );
    let total = write(&c, 3);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert_eq!(tb.client(F).count_nodes(NodeKind::File).unwrap(), total);
    assert_builds_failing(&node);
    assert_eq!(tb.leader(), leader, "no election meanwhile");

    // 2. Restarted with the builds still failing: it rejoins, replicates
    //    and reports the failure again (its counters start afresh).
    let before_restart = hook_failures.load(Ordering::SeqCst);
    // The handle holds the node's store open; let it go first.
    drop(node);
    tb.node_mut(F).stop();
    tb.node_mut(F).restart();
    let node = tb.node(F).raft().unwrap().clone();
    let total = write(&c, 6);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    poll_until("a failed build after the restart", || {
        node.snapshots.build_state().failed >= 1
    });
    assert!(hook_failures.load(Ordering::SeqCst) > before_restart);
    assert_builds_failing(&node);
    poll_until("the restarted follower's status reports it", || {
        status_blocked(&tb).contains("os error 28")
    });
    assert_eq!(node.snapshots_installed(), 0, "caught up from the log");
    assert_eq!(tb.client(F).count_nodes(NodeKind::File).unwrap(), total);
    assert_eq!(tb.leader(), leader, "no election meanwhile");
    // Nothing was streamed: no node needed a snapshot, and the follower
    // has none to offer.
    assert_eq!(tb.faults().snapshots_sent(), Vec::new());

    // 3. The failure clears: the next retry builds, and the log is purged.
    fail.store(false, Ordering::SeqCst);
    poll_until("the follower's own snapshot and purge", || {
        let m = node.metrics();
        node.snapshots.built() >= 1 && m.snapshot.is_some() && m.purged.is_some()
    });
    let st = node.snapshots.build_state();
    assert_eq!(st.consecutive_failures, 0, "{st:?}");
    assert_eq!(node.snapshots_installed(), 0, "built, not installed");
    let side = node.snapshots.current().expect("a snapshot on disk").0;
    assert!(side.last_log_id.is_some(), "{side:?}");
    poll_until("the follower's status no longer blocked", || {
        status_blocked(&tb).is_empty()
    });
    write(&c, 1);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert!(node.metrics().running_state.is_ok());
    wait_no_temps(&node);

    // 4. Failing again, now with a real snapshot on disk: the builder's
    //    fallback is that current snapshot, which openraft already has, so
    //    nothing is replaced, purged further or sent. Then it recovers.
    let snap_before = node.metrics().snapshot.expect("a snapshot");
    let purged_before = node.metrics().purged;
    let side_before = node.snapshots.current().expect("a snapshot on disk").0;
    let built_before = node.snapshots.built();
    let failed_before = node.snapshots.build_state().failed;
    fail.store(true, Ordering::SeqCst);
    let total = write(&c, 6);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    poll_until("a failed build with a snapshot on disk", || {
        node.snapshots.build_state().failed > failed_before
    });
    let m = node.metrics();
    assert!(m.running_state.is_ok(), "the Raft core runs on");
    assert_eq!(m.snapshot, Some(snap_before), "the snapshot is kept");
    assert_eq!(m.purged, purged_before, "nothing purged further");
    assert_eq!(
        node.snapshots.current().expect("still on disk").0,
        side_before,
        "the current snapshot is neither replaced nor rewritten"
    );
    assert_eq!(node.snapshots.built(), built_before);
    assert_eq!(node.snapshots_installed(), 0);
    wait_no_temps(&node);
    assert_eq!(tb.faults().snapshots_sent(), Vec::new(), "nothing resent");
    poll_until("the follower's status reports the new failure", || {
        status_blocked(&tb).contains("os error 28")
    });
    assert_eq!(tb.client(F).count_nodes(NodeKind::File).unwrap(), total);
    fail.store(false, Ordering::SeqCst);
    poll_until("a newer snapshot of its own", || {
        let m = node.metrics();
        node.snapshots.built() > built_before
            && m.snapshot.is_some_and(|s| s.index > snap_before.index)
    });
    assert_eq!(node.snapshots.build_state().consecutive_failures, 0);
    poll_until("the follower's status no longer blocked again", || {
        status_blocked(&tb).is_empty()
    });
    assert_no_fallback_anywhere(&tb);

    // 5. A laggard (the healthy follower, stopped while the leader purges
    //    past it) is caught up by a snapshot: what went on the wire was the
    //    leader's real snapshot. The record is kept across `heal`.
    let behind = tb
        .node(OTHER)
        .raft()
        .unwrap()
        .metrics()
        .last_log_index
        .unwrap();
    tb.node_mut(OTHER).stop();
    let total = write(&c, 30);
    let lead = tb.node(leader).raft().unwrap().clone();
    poll_until("the leader purged past the healthy laggard", || {
        lead.metrics().purged.is_some_and(|p| p.index > behind)
    });
    tb.node_mut(OTHER).restart();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert!(tb.node(OTHER).raft().unwrap().snapshots_installed() >= 1);
    assert_eq!(tb.client(OTHER).count_nodes(NodeKind::File).unwrap(), total);
    tb.faults().heal();
    let sent = tb.faults().snapshots_sent();
    assert!(!sent.is_empty(), "the laggard's snapshot was recorded");
    for s in &sent {
        assert_eq!((s.from, s.to), (leader, OTHER), "{s:?}");
    }
    assert_no_fallback_anywhere(&tb);

    // 6. The failing follower, stopped while the leader purges past it,
    //    still installs the leader's snapshot (installs do not build), runs
    //    on, and its later builds fail as before without losing it.
    fail.store(true, Ordering::SeqCst);
    let behind = node.metrics().last_log_index.unwrap();
    drop(node);
    tb.node_mut(F).stop();
    let total = write(&c, 30);
    poll_until("the leader purged past the failing laggard", || {
        lead.metrics().purged.is_some_and(|p| p.index > behind)
    });
    tb.node_mut(F).restart();
    let node = tb.node(F).raft().unwrap().clone();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert!(node.snapshots_installed() >= 1, "installed while failing");
    assert_eq!(tb.client(F).count_nodes(NodeKind::File).unwrap(), total);
    let installed = node.metrics().snapshot.expect("the installed snapshot");
    assert!(installed.index > behind, "{installed:?}");
    write(&c, 6);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    poll_until("a failed build after the install", || {
        node.snapshots.build_state().failed >= 1
    });
    let m = node.metrics();
    assert!(m.running_state.is_ok(), "the Raft core runs on");
    assert_eq!(
        m.snapshot,
        Some(installed),
        "the installed snapshot is kept"
    );
    assert_eq!(
        node.snapshots.current().expect("on disk").0.last_log_id,
        Some(installed)
    );
    assert_eq!(node.snapshots.built(), 0);
    let sent = tb.faults().snapshots_sent();
    assert!(sent.iter().any(|s| s.to == F), "{sent:?}");
    for s in &sent {
        assert_eq!(s.from, leader, "only the leader sends: {s:?}");
    }
    assert_no_fallback_anywhere(&tb);
    assert_eq!(tb.leader(), leader, "no election meanwhile");
}

/// Issue #341: the same with the leader's builds failing (os error 28,
/// ENOSPC on Unix). The leader keeps taking writes and replicating, reports
/// the failure, and sends no snapshot (it has none, and needs none: it
/// never purges its log). The followers build and purge as usual. Once the
/// failure clears, the leader builds and purges too.
#[test]
fn a_leader_whose_snapshot_builds_fail_sends_nothing_and_recovers() {
    let _w = watchdog(
        "a_leader_whose_snapshot_builds_fail_sends_nothing_and_recovers",
        TEST_LIMIT,
    );
    const L: u64 = 1;
    let fail = Arc::new(AtomicBool::new(true));
    let failures = Arc::new(AtomicU64::new(0));
    let (fail2, failures2) = (Arc::clone(&fail), Arc::clone(&failures));
    let mut tb = ClusterTestbed::with_config(3, exts(), move |id, c| {
        c.raft = Some(recovery_raft());
        if id == L {
            c.testing_snapshot_build_hook = Some(failing_build_hook(
                Arc::clone(&fail2),
                Arc::clone(&failures2),
            ));
        }
    });
    tb.form();
    assert_eq!(tb.leader(), L, "node 1 bootstrapped and leads");
    let c = tb.client(L);
    for i in 0..6 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let lead = tb.node(L).raft().unwrap().clone();
    poll_until("two failed builds on the leader", || {
        lead.snapshots.build_state().failed >= 2
    });
    for id in [2, 3] {
        let n = tb.node(id).raft().unwrap().clone();
        poll_until("a snapshot and purge on a follower", || {
            let m = n.metrics();
            m.snapshot.is_some() && m.purged.is_some()
        });
        assert_eq!(n.snapshots.build_state().failed, 0, "node {id}");
    }
    assert_builds_failing(&lead);
    assert!(failures.load(Ordering::SeqCst) >= 2);
    poll_until("the leader's status reports the failed build", || {
        c.admin_status()
            .unwrap()
            .snapshot_blocked
            .contains("os error 28")
    });
    for i in 6..9 {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    for id in tb.ids() {
        assert_eq!(tb.client(id).count_nodes(NodeKind::File).unwrap(), 9);
    }
    assert_builds_failing(&lead);
    assert_eq!(tb.faults().snapshots_sent(), Vec::new(), "nothing sent");
    assert_eq!(tb.leader(), L, "no election meanwhile");
    fail.store(false, Ordering::SeqCst);
    poll_until("the leader's own snapshot and purge", || {
        let m = lead.metrics();
        lead.snapshots.built() >= 1 && m.snapshot.is_some() && m.purged.is_some()
    });
    assert_eq!(lead.snapshots.build_state().consecutive_failures, 0);
    poll_until("the leader's status no longer blocked", || {
        c.admin_status().unwrap().snapshot_blocked.is_empty()
    });
    // From here a slow follower may be sent the leader's new snapshot; any
    // that was is a real one.
    assert_no_fallback_anywhere(&tb);
    assert_eq!(tb.leader(), L, "no election meanwhile");
}

/// Issues #330/#331 (QA on #333): a Raft log whose live part stays above
/// the compaction cap is not compacted after its purge; a restart compacts
/// it before the node joins Raft, and the node then serves.
#[test]
fn a_restart_compacts_a_raft_log_left_sparse_above_the_cap() {
    let _w = watchdog(
        "a_restart_compacts_a_raft_log_left_sparse_above_the_cap",
        TEST_LIMIT,
    );
    let mut tb = ClusterTestbed::with_config(1, exts(), |_, c| {
        c.raft = Some(RaftSettings {
            snapshot_log_entries: 4,
            log_keep_entries: 0,
            purge_batch_size: 1,
            ..recovery_raft()
        });
    });
    let node = tb.node(1).raft().unwrap().clone();
    // No compaction after a purge, whatever is left live.
    node.log_store.set_compact_max_live(0);
    let c = tb.client(1);
    let log = tb.data_dir(1).join("raft.redb");
    // Measure and adapt (#370). Runtime compaction is off (above), but the
    // size left after a purge still varies: the automatic snapshots purge
    // early and redb reuses freed pages, and redb trims a free tail when it
    // commits (CI saw 3.6 MB left after the file had grown past 5.2 MB).
    // So write 1 MiB entries, snapshot and purge in rounds until the purged
    // file is at least 3 MiB past the empty log's size: free pages that
    // only a compaction gives back. Not 1 MiB (#392): the compacted file
    // keeps about 1.1 MB above the empty log (what is still live, in redb's
    // power-of-two allocations; CI saw 3686400 B -> 2711552 B over an empty
    // 1589248 B), so a 1 MiB margin left less than 1 MiB to reclaim. With
    // 3 MiB the reclaim asserted below stays well above that residue.
    let floor = std::fs::metadata(&log).unwrap().len();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut files = 0;
    let mut before = 0;
    for round in 0.. {
        assert!(
            round < 8,
            "raft.redb left {before} B after a purge (empty log {floor} B)"
        );
        let target = std::fs::metadata(&log).unwrap().len().max(floor) + (4 << 20);
        while std::fs::metadata(&log).unwrap().len() < target {
            assert!(files < 128, "raft.redb never grew after {files} writes");
            let (path, bytes) = rust_file_of(files, 1 << 20);
            c.index_bytes("o", "r", &path, &bytes, None).unwrap();
            files += 1;
        }
        let applied = node.metrics().last_applied.map_or(0, |l| l.index);
        let (snap, _) = rt
            .block_on(node.snapshot_now(CLUSTER_WAIT))
            .expect("a snapshot covering the writes");
        assert!(snap >= applied);
        poll_until("the log purged to the snapshot", || {
            node.metrics().purged.is_some_and(|p| p.index >= applied)
        });
        before = std::fs::metadata(&log).unwrap().len();
        if before >= floor + (3 << 20) {
            break;
        }
    }
    drop(c);
    drop(node);
    tb.node_mut(1).stop();
    tb.node_mut(1).restart();
    let after = std::fs::metadata(&log).unwrap().len();
    // Only the start-up compaction can give those free pages back. Without
    // it redb still trims a free tail on open (about 1 MB here), so also
    // require the excess over the empty log to at least halve: a skipped
    // compaction keeps most of it.
    assert!(
        after + (1 << 20) <= before && after.saturating_sub(floor) <= (before - floor) / 2,
        "compacted at start-up: {before} B -> {after} B (empty log {floor} B; \
         needs after <= {} B and excess <= {} B)",
        before - (1 << 20),
        (before - floor) / 2
    );
    assert_eq!(tb.client(1).count_nodes(NodeKind::File).unwrap(), files);
}

/// The owner on #333: while the start-up compaction runs, health answers
/// at once with NOT_SERVING (both names) instead of a probe hanging on a
/// listener nobody accepts on; once it is done, the node serves.
#[test]
fn health_answers_not_serving_during_the_start_up_compaction() {
    let _w = watchdog(
        "health_answers_not_serving_during_the_start_up_compaction",
        TEST_LIMIT,
    );
    let mut tb = ClusterTestbed::with_config(1, exts(), |_, c| {
        c.raft = Some(recovery_raft());
    });
    let endpoint = tb.node(1).endpoint();
    let same_port = endpoint.clone();
    tb.node_mut(1).stop();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = Mutex::new(Some(entered_tx));
    let release_rx = Mutex::new(Some(release_rx));
    tb.node_mut(1).config_mut().testing_start_compaction_gate = Some(Arc::new(move || {
        if let Some(tx) = entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
            if let Some(rx) = release_rx.lock().unwrap().take() {
                let _ = rx.recv_timeout(CLUSTER_WAIT * 3);
            }
        }
    }));
    let prober = std::thread::spawn(move || {
        entered_rx
            .recv_timeout(CLUSTER_WAIT)
            .expect("the start-up compaction began");
        let mut answers = Vec::new();
        for service in ["", graph_server::READY_SERVICE] {
            let t = Instant::now();
            let r = graph_client::probe_health(&endpoint, service, Duration::from_secs(2));
            answers.push((service, r.map_err(|e| e.to_string()), t.elapsed()));
        }
        release_tx.send(()).unwrap();
        answers
    });
    tb.node_mut(1).restart();
    for (service, r, took) in prober.join().unwrap() {
        assert_eq!(r, Ok(false), "{service:?}: NOT_SERVING");
        assert!(took < Duration::from_secs(2), "{service:?} took {took:?}");
    }
    // The same port, now the real server: SERVING.
    assert_eq!(tb.node(1).endpoint(), same_port);
    assert!(
        graph_client::probe_health(&same_port, "", Duration::from_secs(2)).unwrap(),
        "SERVING after the hand-back"
    );
    let f = small_file(1);
    tb.client(1)
        .index_bytes("o", "r", &f.0, &f.1, None)
        .unwrap();
}

/// Issue #485: a node that checks its Raft log at the start has no service
/// but health yet, and answered every other call `UNIMPLEMENTED`: "the
/// server is too old", exit code 5, and no second try. It says that it is
/// starting, and clients, joining nodes and peers send the call again.
#[test]
fn a_starting_node_is_unavailable_and_not_too_old() {
    use graph_proto::pb;
    let _w = watchdog("a_starting_node_is_unavailable_and_not_too_old", TEST_LIMIT);
    let mut tb = ClusterTestbed::with_config(1, exts(), |_, c| c.raft = Some(recovery_raft()));
    let endpoint = tb.node(1).endpoint();
    let known = tb.client(1);
    let f = small_file(1);
    known.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    tb.node_mut(1).stop();
    let (entered_tx, entered) = std::sync::mpsc::channel::<()>();
    let (release, release_rx) = std::sync::mpsc::channel::<()>();
    let held = Mutex::new(Some((entered_tx, release_rx)));
    tb.node_mut(1).config_mut().testing_start_compaction_gate = Some(Arc::new(move || {
        if let Some((entered, release)) = held.lock().unwrap().take() {
            let _ = entered.send(());
            let _ = release.recv_timeout(CLUSTER_WAIT * 3);
        }
    }));
    let calls = std::thread::spawn(move || {
        entered
            .recv_timeout(CLUSTER_WAIT)
            .expect("the check of the Raft log began");
        // The answer itself, from each service a peer or a client calls.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let answers = rt.block_on(async {
            let ch = graph_client::tls::channel_lazy(&endpoint, None, CLUSTER_WAIT).unwrap();
            let mut store = pb::store_client::StoreClient::new(ch.clone());
            let mut admin = pb::admin_client::AdminClient::new(ch.clone());
            let mut raft = pb::raft_client::RaftClient::new(ch);
            [
                store.hello(pb::HelloRequest::default()).await.err(),
                admin.join(pb::JoinRequest::default()).await.err(),
                raft.vote(pb::VoteRequest::default()).await.err(),
            ]
        });
        // A client that gives up before the node is ready.
        let mut short = graph_client::ClientConfig::new(endpoint.clone());
        short.retry.budget = Duration::from_millis(300);
        let gave_up = RemoteStore::connect(short).map(|_| ()).unwrap_err();
        // Clients that wait: a new one, and one that knew the node before.
        let mut cfg = graph_client::ClientConfig::new(endpoint);
        cfg.retry.budget = CLUSTER_WAIT;
        cfg.write_deadline = CLUSTER_WAIT;
        let new = std::thread::spawn(move || {
            let c = RemoteStore::connect(cfg)?;
            c.count_nodes(NodeKind::File)
        });
        let old = std::thread::spawn(move || {
            let f = small_file(2);
            known.index_bytes("o", "r", &f.0, &f.1, None).map(|_| ())
        });
        // Not a wait for anything: both have been refused by now, so that
        // what follows is a second try. The test is no less right without.
        std::thread::sleep(Duration::from_millis(500));
        release.send(()).unwrap();
        (answers, gave_up, new.join().unwrap(), old.join().unwrap())
    });
    tb.node_mut(1).restart();
    let (answers, gave_up, new, old) = calls.join().unwrap();
    for st in answers {
        let st = st.expect("no service answers yet");
        assert_eq!(st.code(), tonic::Code::Unavailable, "{st:?}");
        assert!(st.message().contains("this node is starting"), "{st:?}");
        assert!(st.details().is_empty(), "{st:?}");
    }
    assert!(
        gave_up.to_string().contains("this node is starting")
            && !matches!(gave_up, StoreError::Protocol(_)),
        "{gave_up:?}"
    );
    old.expect("the write is sent again");
    assert!((1..=2).contains(&new.expect("the read is sent again")));
    let files = tb.client(1).count_nodes(NodeKind::File).unwrap();
    assert_eq!(files, 2);
}

/// Issue #485: the starting node above ends the connections it has when it
/// is done, and a `Hello` on one of them ends as canceled. The client sends
/// it again, as it does when nobody answers.
#[test]
fn a_hello_that_lost_its_connection_is_sent_again() {
    let calls = Arc::new(AtomicU64::new(0));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();
    let n = Arc::clone(&calls);
    let lost = axum::Router::new().fallback(move || {
        n.fetch_add(1, Ordering::SeqCst);
        // What the client's own transport answers for such a call.
        let st = tonic::Status::cancelled("operation was canceled");
        async move { st.into_http::<tonic::body::Body>() }
    });
    rt.spawn(
        tonic::transport::Server::builder()
            .add_routes(lost.into())
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    let mut cfg = graph_client::ClientConfig::new(endpoint);
    cfg.retry.budget = Duration::from_secs(1);
    let e = RemoteStore::connect(cfg).map(|_| ()).unwrap_err();
    assert!(e.to_string().contains("connection lost"), "{e}");
    let calls = calls.load(Ordering::SeqCst);
    assert!(calls > 1, "sent {calls} time");
}

/// `IndexOptions` asking the store to record `revision` (ADR 0015); a
/// client sends only the revision, the server records its own hash.
fn recording(revision: &str) -> IndexOptions {
    IndexOptions {
        indexed: Some(graph_store::IndexedRun {
            revision: Some(revision.into()),
            extractors_hash: String::new(),
        }),
        ..Default::default()
    }
}

fn indexed_of(s: &dyn StoreRead, org: &str, repo: &str) -> (Option<String>, Option<String>, bool) {
    let d = s.describe(Some(org), Some(repo)).unwrap();
    let i = d.first().expect("repo is described");
    (
        i.indexed_revision.clone(),
        i.indexed_extractors_hash.clone(),
        i.open_batch,
    )
}

/// ADR 0015 D3: a run sent to a follower and cut into several `IndexChunk`
/// entries is recorded once its last entry applies, on every node, with
/// each node's own extractors hash (here all equal: one build).
#[test]
fn a_multi_entry_run_through_a_follower_records_on_every_node() {
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    let leader = tb.leader();
    let follower = tb.ids().into_iter().find(|i| *i != leader).unwrap();
    let files: Vec<(String, Vec<u8>)> = (0..3u8)
        .map(|i| (format!("m{i}.js"), comment_js(3 << 20, i)))
        .collect();
    let batch: Vec<BatchFile<'_>> = files
        .iter()
        .map(|(p, b)| BatchFile {
            path: p,
            bytes: b,
            language: None,
            origin: Some(ORIGIN_DIRECTORY),
            ..Default::default()
        })
        .collect();
    let before = tb.leader_last_log_index();
    let r = tb
        .client(follower)
        .index_batch("o", "r", &batch, recording("rev-1"))
        .unwrap();
    assert!(r.iter().all(|r| r.is_ok()), "{r:?}");
    let after = tb.leader_last_log_index();
    assert!(
        after >= before + 2,
        "the run took several entries ({before} -> {after})"
    );
    tb.wait_applied(after, CLUSTER_WAIT);
    let want = graph_server::extractors_hash(&graph_server::extractors::share(exts()));
    for id in tb.ids() {
        assert_eq!(
            indexed_of(&tb.client(id), "o", "r"),
            (Some("rev-1".into()), Some(want.clone()), false),
            "node {id}"
        );
    }
    // A later run without a revision clears it on every node.
    tb.client(follower)
        .index_batch("o", "r", &batch[..1], IndexOptions::default())
        .unwrap();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    for id in tb.ids() {
        assert_eq!(
            indexed_of(&tb.client(id), "o", "r"),
            (None, Some(want.clone()), false),
            "node {id}"
        );
    }
}

/// ADR 0015 D2/D3: an `Index` stream cut off after its first entry was
/// proposed (the client goes away mid-stream) commits that entry, but it
/// was not the run's last, so no node records the run: the previous record
/// stays.
#[test]
fn a_run_killed_mid_stream_is_not_recorded() {
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    let leader = tb.leader();
    let first = small_file(0);
    tb.client(leader)
        .index_batch(
            "o",
            "r",
            &[BatchFile {
                path: &first.0,
                bytes: &first.1,
                language: None,
                origin: Some(ORIGIN_DIRECTORY),
                ..Default::default()
            }],
            recording("old"),
        )
        .unwrap();
    let before = tb.leader_last_log_index();
    let ep = tb.node(leader).endpoint();
    let (tx, rx) = tokio::sync::mpsc::channel::<graph_proto::pb::IndexRequest>(4);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let call = rt.spawn(async move {
        let ch = graph_server::testing::connect(format!("http://{ep}")).await;
        let mut c = graph_proto::pb::write_client::WriteClient::with_interceptor(
            ch,
            graph_proto::SendVersion,
        );
        c.index(tokio_stream::wrappers::ReceiverStream::new(rx))
            .await
            .map(|r| r.into_inner())
    });
    use graph_proto::pb;
    let file = |p: &str, bytes: Vec<u8>| pb::IndexRequest {
        msg: Some(pb::index_request::Msg::File(pb::FileBytes {
            path: p.into(),
            bytes,
            ..Default::default()
        })),
    };
    rt.block_on(async {
        tx.send(pb::IndexRequest {
            msg: Some(pb::index_request::Msg::Header(pb::IndexHeader {
                org: "o".into(),
                repo: "r".into(),
                options: None,
                revision: Some("new".into()),
            })),
        })
        .await
        .unwrap();
        // Two files over half the entry cap: the second one closes the
        // first entry, which is proposed while the stream stays open.
        tx.send(file("a.js", comment_js(5 << 20, 1))).await.unwrap();
        tx.send(file("b.js", comment_js(5 << 20, 2))).await.unwrap();
    });
    poll_until("the first entry is proposed", || {
        tb.leader_last_log_index() > before
    });
    // The client goes away: the call is cancelled, the stream never ends
    // cleanly, so the server proposes no last entry.
    call.abort();
    drop(rt);
    drop(tx);
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    for id in tb.ids() {
        let c = tb.client(id);
        assert!(
            c.file_tokens("o", "r", "a.js").unwrap().is_some(),
            "node {id}: the proposed entry committed"
        );
        assert!(
            c.file_tokens("o", "r", "b.js").unwrap().is_none(),
            "node {id}"
        );
        let (rev, hash, open) = indexed_of(&c, "o", "r");
        assert_eq!(
            rev.as_deref(),
            Some("old"),
            "node {id}: the run is not recorded"
        );
        assert!(hash.is_some() && !open, "node {id}");
    }
}

/// Issue #410: a leader change in the middle of one long `Index` stream
/// (a multi-entry batch that runs past the client's write deadline) is
/// retried through the new leader, not failed: the call completes and the
/// cluster then answers exactly like a fresh embedded index of the same
/// files (entries committed before the change are skipped on the resend,
/// by fingerprint).
///
/// Deterministic, without depending on machine speed: the leader's apply
/// of the stream's second entry is held (`testing_apply_gate`) until a
/// transfer has begun, so the stream is always mid-way when leadership
/// moves, and the transfer starts only once the call has outlived its
/// write deadline. The transfer drains the held entry and refuses the
/// third (`NoLeader`, answered `NotLeader` after progress).
#[test]
fn a_leader_change_mid_index_is_retried_through_the_new_leader() {
    let _w = watchdog(
        "a_leader_change_mid_index_is_retried_through_the_new_leader",
        TEST_LIMIT,
    );
    // The node whose apply is held (0: none yet), the index above which it
    // is held, and the old leader's `transferring` flag that releases it.
    let held_node = Arc::new(AtomicU64::new(0));
    let held_above = Arc::new(AtomicU64::new(u64::MAX));
    let release: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::default();
    let mut tb = {
        let (held_node, held_above, release) = (
            Arc::clone(&held_node),
            Arc::clone(&held_above),
            Arc::clone(&release),
        );
        ClusterTestbed::with_config(3, exts(), move |id, c| {
            let (held_node, held_above, release) = (
                Arc::clone(&held_node),
                Arc::clone(&held_above),
                Arc::clone(&release),
            );
            c.testing_apply_gate = Some(Arc::new(move |index| {
                if held_node.load(Ordering::SeqCst) != id
                    || index <= held_above.load(Ordering::SeqCst)
                {
                    return;
                }
                // Never hang a run: give up after a minute.
                let limit = Instant::now() + Duration::from_secs(60);
                while Instant::now() < limit {
                    let flag = release.lock().unwrap().clone();
                    // Released by the transfer, or by the test disarming it.
                    if flag.is_some_and(|f| f.load(Ordering::SeqCst))
                        || held_node.load(Ordering::SeqCst) != id
                    {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }));
        })
    };
    tb.form();
    let old = tb.leader();
    let to = tb.ids().into_iter().find(|&i| i != old).unwrap();
    // Three files of just over 4 MiB, mostly blank (one function each, so
    // extraction stays cheap): each is a Raft entry of its own.
    let files: Vec<(String, Vec<u8>)> = (0..3)
        .map(|n| {
            let mut s = format!("function g{n}(a) {{ return a + {n}; }}\n");
            s.push_str(&" ".repeat((4 << 20) + 65536));
            s.push('\n');
            (format!("src/big{n}.js"), s.into_bytes())
        })
        .collect();
    assert!(
        2 * files[0].1.len() > graph_proto::RAFT_ENTRY_MAX_BYTES,
        "one entry per file"
    );
    // A client of the leader only. Back-offs stay well inside the deadline,
    // which itself outlasts the transfer's leader lease, so only the
    // restart of the deadline (#410) decides the outcome.
    let deadline = Duration::from_millis(2500);
    let mut cfg = graph_client::ClientConfig::new(tb.node(old).endpoint());
    cfg.write_deadline = deadline;
    cfg.retry.base = Duration::from_millis(10);
    cfg.retry.cap = Duration::from_millis(50);
    let c = RemoteStore::connect(cfg).unwrap();
    let before = tb.node(old).applied_index();
    *release.lock().unwrap() = Some(Arc::clone(&tb.node(old).raft().unwrap().transferring));
    // The stream's first entry is `before + 1`: hold the second and on.
    held_above.store(before + 1, Ordering::SeqCst);
    held_node.store(old, Ordering::SeqCst);
    let started = Instant::now();
    let done = Arc::new(AtomicBool::new(false));
    let transferred = Arc::new(AtomicBool::new(false));
    let admin = tb.client(to);
    let applied_on = {
        let n = tb.client(old);
        move || n.admin_status().map(|s| s.applied_index).unwrap_or(0)
    };
    let mover = {
        let done = Arc::clone(&done);
        let transferred = Arc::clone(&transferred);
        std::thread::spawn(move || {
            // The first entry applied (the second is held) and the call
            // past its deadline: move leadership (through the target).
            while !done.load(Ordering::SeqCst) {
                if applied_on() > before && started.elapsed() > deadline {
                    transferred.store(true, Ordering::SeqCst);
                    admin.admin_transfer_leader(to).unwrap();
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };
    let batch: Vec<BatchFile<'_>> = files
        .iter()
        .map(|(p, b)| BatchFile {
            path: p,
            bytes: b,
            language: None,
            origin: Some(ORIGIN_DIRECTORY),
            ..Default::default()
        })
        .collect();
    let r = c.index_batch("o", "r", &batch, IndexOptions::default());
    done.store(true, Ordering::SeqCst);
    mover.join().unwrap();
    held_node.store(0, Ordering::SeqCst);
    let results = r.unwrap_or_else(|e| panic!("index across a leader change: {e:?}"));
    assert!(
        transferred.load(Ordering::SeqCst),
        "leadership must move during the call ({:?})",
        started.elapsed()
    );
    assert_eq!(results.len(), files.len());
    for (f, r) in files.iter().zip(&results) {
        assert!(r.is_ok(), "{}: {r:?}", f.0);
    }
    assert_eq!(tb.wait_leader(CLUSTER_WAIT), to, "the new leader");
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    let d = tempfile::tempdir().unwrap();
    let embedded = oracle(d.path());
    index_files(embedded.as_ref(), "o", "r", &files);
    let answers = |s: &dyn StoreRead| {
        let toks: Vec<_> = files
            .iter()
            .map(|(p, _)| {
                s.file_tokens("o", "r", p).unwrap().map(|v| {
                    v.into_iter()
                        .map(|n| (n.name, n.span, n.token_class))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        (summary(s), toks)
    };
    let want = answers(embedded.as_ref());
    for id in tb.ids() {
        assert!(
            answers(&tb.client(id)) == want,
            "node {id} answers differently from a fresh embedded index"
        );
    }
    drop(tb);
}
/// Issue #410 review: a minority leader's write, a long attempt that ends
/// on `NoLeader` once its quorum-loss window passes, never restarts the
/// write deadline. With a deadline shorter than twice the window (so each
/// attempt runs at least half the deadline), the write still fails
/// `NoLeader` within the deadline plus 1.5 windows (plus slack), as
/// `serve --help`, docs/guide/cluster.md and ADR 0004 D8 promise.
#[test]
fn a_minority_leader_write_is_not_extended_past_its_deadline() {
    let _w = watchdog(
        "a_minority_leader_write_is_not_extended_past_its_deadline",
        TEST_LIMIT,
    );
    let mut tb = ClusterTestbed::new(3, exts());
    tb.form();
    let old = tb.leader();
    let others: Vec<u64> = tb.ids().into_iter().filter(|i| *i != old).collect();
    // Both followers killed, as in the review's black-box run.
    for id in &others {
        tb.node_mut(*id).kill();
    }
    let window = Duration::from_millis(TEST_RAFT.election_max_ms);
    let deadline = Duration::from_secs(1);
    assert!(deadline <= window * 2 && window >= deadline / 2);
    let mut cfg = graph_client::ClientConfig::new(tb.node(old).endpoint());
    cfg.write_deadline = deadline;
    let lonely = RemoteStore::connect(cfg).unwrap();
    let t0 = Instant::now();
    let r = lonely.index_bytes("o", "r", "lost.rs", b"fn lost() {}", None);
    let took = t0.elapsed();
    assert!(
        matches!(r, Err(StoreError::NoLeader { .. })),
        "a minority write must fail NoLeader: {r:?}"
    );
    let bound = deadline + window.mul_f64(1.5) + Duration::from_millis(1500);
    assert!(took < bound, "took {took:?}, bound {bound:?}");
}

/// Issue #443: the per-file outcomes of indexing the panicking batch
/// ([`graph_store::conformance::extractor_panic_batch`]) into `o/<repo>`:
/// files 1 and 3 fail with the extractor-panic refusal, the rest store.
fn index_panic_batch(s: &dyn Store, repo: &str) -> Vec<String> {
    let batch = graph_store::conformance::extractor_panic_batch();
    let files: Vec<BatchFile<'_>> = batch
        .iter()
        .map(|(p, b)| BatchFile {
            path: p,
            bytes: b,
            origin: Some(ORIGIN_DIRECTORY),
            ..Default::default()
        })
        .collect();
    let out = s
        .index_batch("o", repo, &files, IndexOptions::default())
        .unwrap();
    let reason = format!(
        "extractor panicked: {}",
        graph_store::conformance::EXTRACTOR_PANIC_MESSAGE
    );
    for (i, r) in out.iter().enumerate() {
        match r {
            Err(e) => {
                assert!([1, 3].contains(&i), "{i}: {e}");
                assert_eq!(
                    graph_store::extractor_panic_reason(e, &batch[i].0),
                    Some(reason.as_str())
                );
            }
            Ok(_) => assert!(![1, 3].contains(&i), "{i} stored"),
        }
    }
    out.iter()
        .map(|r| match r {
            Ok(st) => format!("ok {} {} {}", st.path, st.tokens, st.replaced),
            Err(e) => format!("err {e}"),
        })
        .collect()
}

/// The embedded store a replica must equal after the #443 tests' writes.
fn panic_oracle(dir: &Path) -> Box<dyn Store> {
    graph_store::open_store(
        &dir.join("oracle.redb"),
        graph_store::conformance::panicking_extractors(),
    )
    .unwrap()
}

fn assert_core_runs(tb: &ClusterTestbed) {
    for id in tb.ids() {
        let m = tb.node(id).raft().unwrap().metrics();
        assert!(m.running_state.is_ok(), "node {id}: {:?}", m.running_state);
    }
}

/// Issue #443: a file whose extractor panics, indexed through the leader
/// and through a follower, fails alone with the same refusal as in an
/// embedded store; every node applies the entry, stores the same files and
/// answers alike. A follower that crashed with the entry in its log but not
/// applied replays it cleanly, so does every node after a kill and restart,
/// and a learner that joins afterwards catches up through the log.
#[test]
fn an_extractor_panic_fails_its_file_on_every_replica_and_replays_cleanly() {
    let mut tb = ClusterTestbed::new(3, graph_store::conformance::panicking_extractors());
    tb.form();
    let leader = tb.leader();
    let follower = tb.ids().into_iter().find(|&i| i != leader).unwrap();
    let crashed = tb
        .ids()
        .into_iter()
        .find(|&i| i != leader && i != follower)
        .unwrap();
    let d = tempfile::tempdir().unwrap();
    let oracle = panic_oracle(d.path());

    let via_leader = index_panic_batch(&tb.client(leader), "r");
    let via_follower = index_panic_batch(&tb.client(follower), "r2");
    assert_eq!(via_leader, index_panic_batch(oracle.as_ref(), "r"));
    assert_eq!(via_follower, index_panic_batch(oracle.as_ref(), "r2"));
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert_core_runs(&tb);
    for id in tb.ids() {
        assert_eq!(
            summary(&tb.client(id)),
            summary(oracle.as_ref()),
            "node {id}"
        );
    }

    // A follower that stopped with the entry committed in its log and not
    // applied (the state an older binary's panic left) replays it.
    let target = tb.leader_last_log_index() + 1;
    tb.node_mut(crashed).stop();
    tb.node_mut(crashed).config_mut().testing.fail_before_apply = Some(target);
    tb.node_mut(crashed).restart();
    tb.wait_applied(target - 1, CLUSTER_WAIT);
    let c = tb.client(tb.leader());
    index_panic_batch(&c, "r3");
    index_panic_batch(oracle.as_ref(), "r3");
    assert_eq!(c.applied_index().load(Ordering::SeqCst), target);
    tb.node(crashed).wait_fatal(CLUSTER_WAIT);
    assert_eq!(tb.node(crashed).applied_index(), target - 1, "not applied");
    tb.node_mut(crashed).kill();
    tb.node_mut(crashed).config_mut().testing.fail_before_apply = None;
    tb.node_mut(crashed).restart();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert_core_runs(&tb);
    for id in tb.ids() {
        assert_eq!(
            summary(&tb.client(id)),
            summary(oracle.as_ref()),
            "node {id}"
        );
    }

    // Kill and restart every node, one at a time.
    for id in tb.ids() {
        tb.node_mut(id).kill();
        tb.node_mut(id).restart();
        tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    }
    assert_core_runs(&tb);
    for id in tb.ids() {
        assert_eq!(
            summary(&tb.client(id)),
            summary(oracle.as_ref()),
            "node {id}"
        );
        run_differential(oracle.as_ref(), &replica(&tb, id));
    }

    // A learner joining now replays the whole log, the panicking entries
    // included (nothing was snapshotted and purged).
    let leader = tb.leader();
    let m = tb.node(leader).raft().unwrap().metrics();
    assert!(m.purged.is_none(), "the log is whole: {:?}", m.purged);
    let cfg = tb.node_config(4, InitMode::Uninitialized);
    tb.add_node(4, cfg, graph_store::conformance::panicking_extractors())
        .unwrap();
    tb.client(leader)
        .admin_add_learner(4, &tb.node(4).endpoint(), true)
        .unwrap();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert_eq!(
        tb.node(4).raft().unwrap().snapshots_installed(),
        0,
        "log path"
    );
    assert_core_runs(&tb);
    assert_eq!(summary(&tb.client(4)), summary(oracle.as_ref()));
    run_differential(oracle.as_ref(), &replica(&tb, 4));
}

/// Issue #443, the snapshot path: after a panicking file's entry was
/// snapshotted and the log purged past it, a learner joins through
/// `InstallSnapshot` and agrees with every other node and an embedded store.
#[test]
fn a_learner_installs_a_snapshot_taken_after_an_extractor_panic() {
    let mut tb = ClusterTestbed::with_config(
        3,
        graph_store::conformance::panicking_extractors(),
        |_, c| c.raft = Some(snappy()),
    );
    tb.form();
    let d = tempfile::tempdir().unwrap();
    let oracle = panic_oracle(d.path());
    let c = tb.client(tb.leader());
    index_panic_batch(&c, "r");
    index_panic_batch(oracle.as_ref(), "r");
    let panicked_at = c.applied_index().load(Ordering::SeqCst);
    // One entry per file: enough to snapshot and purge past that entry.
    for i in 0..20 {
        let (p, b) = small_file(i);
        let deadline = Instant::now() + CLUSTER_WAIT;
        loop {
            match c.index_bytes("o", "s", &p, &b, None) {
                Ok(_) => break,
                Err(e @ StoreError::NoLeader { .. }) => {
                    assert!(Instant::now() < deadline, "write {i}: {e}");
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("write {i}: {e}"),
            }
        }
        oracle.index_bytes("o", "s", &p, &b, None).unwrap();
    }
    let leader = tb.leader();
    let raft = tb.node(leader).raft().unwrap().raft.clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        raft.wait(Some(CLUSTER_WAIT))
            .metrics(
                |m| m.purged.is_some_and(|p| p.index > panicked_at),
                "the leader purged past the panicking entry",
            )
            .await
            .unwrap()
    });
    let cfg = tb.node_config(4, InitMode::Uninitialized);
    tb.add_node(4, cfg, graph_store::conformance::panicking_extractors())
        .unwrap();
    tb.client(leader)
        .admin_add_learner(4, &tb.node(4).endpoint(), true)
        .unwrap();
    tb.wait_applied(tb.leader_last_log_index(), CLUSTER_WAIT);
    assert!(
        tb.node(4).raft().unwrap().snapshots_installed() >= 1,
        "the learner caught up through InstallSnapshot"
    );
    assert_core_runs(&tb);
    for id in tb.ids() {
        assert_eq!(
            summary(&tb.client(id)),
            summary(oracle.as_ref()),
            "node {id}"
        );
    }
    run_differential(oracle.as_ref(), &replica(&tb, 4));
}

/// Issue #443: `serve` (`run_blocking_with`) whose Raft core stops on an
/// error (here an I/O failpoint in the apply) does not linger as a node
/// that answers SERVING and applies nothing: it shuts down and returns the
/// error, so the process exits non-zero.
#[test]
fn serve_ends_with_an_error_when_its_raft_core_stops() {
    let d = tempfile::tempdir().unwrap();
    let mut cfg = ServeConfig::new(d.path().join("g.redb"), "127.0.0.1:0".parse().unwrap());
    cfg.shutdown_grace = Duration::from_secs(5);
    cfg.testing.fail_before_apply = Some(6);
    let (tx, rx) = std::sync::mpsc::channel();
    let t = std::thread::spawn(move || {
        graph_server::run_blocking_with(cfg, exts(), move |r| {
            tx.send(r.addr).unwrap();
        })
    });
    let addr = rx.recv_timeout(CLUSTER_WAIT).expect("serving");
    let mut ccfg = graph_client::ClientConfig::new(addr.to_string());
    ccfg.write_deadline = Duration::from_secs(5);
    let c = RemoteStore::connect(ccfg).unwrap();
    let mut failed = false;
    for i in 0..10 {
        let (p, b) = small_file(i);
        if c.index_bytes("o", "r", &p, &b, None).is_err() {
            failed = true;
            break;
        }
    }
    assert!(failed, "the failpoint fired");
    let t0 = Instant::now();
    while !t.is_finished() {
        assert!(t0.elapsed() < CLUSTER_WAIT, "serve is still running");
        std::thread::sleep(Duration::from_millis(20));
    }
    let e = t.join().unwrap().unwrap_err().to_string();
    assert!(e.contains("the Raft core stopped"), "{e}");
    assert!(e.contains("failpoint"), "{e}");
}
