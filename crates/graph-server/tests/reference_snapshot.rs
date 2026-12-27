//! ADR 0014 (issue #347): a single-node `--db` server makes reference
//! snapshots. A build writes only `snap-T-I.ref.meta` at the live store's
//! marker; the log is purged up to it; a restart keeps its state and makes
//! no copy; `cluster snapshot --out` and `--upload` make a copy on demand;
//! membership changes are refused; a store rolled back below its reference
//! refuses to start; and a power cut around the reference and its purge
//! loses and re-applies nothing.
mod support;
use support::*;

use graph_client::{ClientConfig, RemoteStore};
use graph_server::backup::{BackupConfig, BackupOn};
use graph_server::powercut::{CutMode, PowerCutDisk};
use graph_server::testing::TestServer;
use graph_server::{InitMode, RaftSettings, ServeConfig, SnapshotMode};
use graph_store::{Store, StoreRead};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(60);

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn client(s: &TestServer) -> RemoteStore {
    let mut cfg = ClientConfig::new(s.endpoint());
    cfg.write_deadline = Duration::from_secs(15);
    RemoteStore::connect(cfg).unwrap()
}

/// `<db>.snapshots`.
fn snaps_dir(db: &Path) -> PathBuf {
    let mut p = db.as_os_str().to_owned();
    p.push(".snapshots");
    PathBuf::from(p)
}

/// `<db>.raft.redb`.
fn log_path(db: &Path) -> PathBuf {
    let mut p = db.as_os_str().to_owned();
    p.push(".raft.redb");
    PathBuf::from(p)
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// Only `snap-*.ref.meta` files (at least one), and no data file at all.
fn only_references(dir: &Path) {
    let files = files_in(dir);
    assert!(!files.is_empty(), "a reference in {}", dir.display());
    for f in &files {
        assert!(
            f.starts_with("snap-") && f.ends_with(".ref.meta"),
            "only reference metas in {}: {files:?}",
            dir.display()
        );
    }
}

/// Snapshot after 5 entries, purge right up to it.
fn settings() -> RaftSettings {
    RaftSettings {
        snapshot_log_entries: 5,
        log_keep_entries: 0,
        purge_batch_size: 1,
        ..RaftSettings::standalone()
    }
}

fn index_some(c: &RemoteStore, from: usize, to: usize) {
    for i in from..to {
        let f = small_file(i);
        c.index_bytes("o", "r", &f.0, &f.1, None).unwrap();
    }
}

/// Every file's tokens: the query answers compared before and after.
fn answers(c: &RemoteStore, n: usize) -> Vec<Option<usize>> {
    (0..n)
        .map(|i| {
            c.file_tokens("o", "r", &small_file(i).0)
                .unwrap()
                .map(|t| t.len())
        })
        .collect()
}

#[test]
fn a_db_server_purges_up_to_references_and_restarts_without_a_copy() {
    let _w = watchdog("references_restart", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let mut s = TestServer::start_with(&db, exts(), |c| c.raft = Some(settings()));
    let c = client(&s);
    index_some(&c, 0, 12);
    let raft = s.running().unwrap().raft.raft.clone();
    wait_until("a snapshot and a purged log", || {
        let m = raft.metrics().borrow().clone();
        m.snapshot.is_some() && m.purged.is_some()
    });
    drop(raft);
    let info = c.admin_trigger_snapshot(None).unwrap();
    assert_eq!(info.kind, "reference");
    assert_eq!((info.size, info.sha256.as_str()), (0, ""));
    let st = c.admin_status().unwrap();
    assert_eq!(st.snapshot_kind, "reference");
    assert!(
        st.purged_index > 0 && st.purged_index == st.snapshot_index,
        "{st:?}"
    );
    assert_eq!(info.last_applied_index, st.snapshot_index);
    only_references(&snaps_dir(&db));
    let node = s.running().unwrap().raft.clone();
    assert_eq!(node.snapshots.built(), 0, "no copy built");
    assert!(node.snapshots.references_built() >= 1);
    drop(node);
    let before = (st.applied_index, summary(&c), answers(&c, 12));
    drop(c);

    s.restart();
    let c = client(&s);
    let st = c.admin_status().unwrap();
    assert_eq!(
        (st.applied_index, summary(&c), answers(&c, 12)),
        before,
        "same applied index and answers after the restart"
    );
    let node = s.running().unwrap().raft.clone();
    assert_eq!(
        (node.snapshots.built(), node.snapshots.exports()),
        (0, 0),
        "no full copy at start-up"
    );
    only_references(&snaps_dir(&db));
    // And it keeps serving writes, snapshots and purges.
    index_some(&c, 12, 20);
    let target = c.applied_index().load(Ordering::SeqCst);
    c.admin_trigger_snapshot(None).unwrap();
    let st = c.admin_status().unwrap();
    assert!(st.snapshot_index >= target, "{st:?}");
    only_references(&snaps_dir(&db));
}

/// The acceptance criterion's "missing snapshot folder": the folder is
/// removed and the log was purged; at start-up openraft asks for a build,
/// and a reference is written, not a copy, even with less than one store
/// copy free.
#[test]
fn a_missing_snapshot_folder_gets_a_reference_even_on_a_full_volume() {
    let _w = watchdog("missing_folder", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let f2 = Arc::clone(&free);
    let mut s = TestServer::start_with(&db, exts(), move |c| {
        c.raft = Some(settings());
        c.min_free_disk = 0;
        c.free_space_probe = Some(Arc::new(move |_| Some(f2.load(Ordering::SeqCst))));
    });
    let c = client(&s);
    index_some(&c, 0, 12);
    let raft = s.running().unwrap().raft.raft.clone();
    wait_until("a snapshot and a purged log", || {
        let m = raft.metrics().borrow().clone();
        m.purged.is_some_and(|p| p.index > 0)
    });
    drop(raft);
    let before = summary(&c);
    drop(c);
    s.stop();
    std::fs::remove_dir_all(snaps_dir(&db)).unwrap();
    free.store(1, Ordering::SeqCst);
    s.restart();
    let node = s.running().unwrap().raft.clone();
    assert_eq!(node.snapshots.built(), 0, "no copy");
    assert!(node.snapshots.references_built() >= 1, "a reference");
    only_references(&snaps_dir(&db));
    let c = client(&s);
    assert_eq!(summary(&c), before);
    // Full volume, `--min-free-disk 0`: writes and reference snapshots go on.
    index_some(&c, 12, 20);
    c.admin_trigger_snapshot(None).unwrap();
    assert_eq!(node.snapshots.blocked(), None);
    // ... and an on-demand copy is refused with RESOURCE_EXHAUSTED.
    let out = d.path().join("out.redb");
    let e = c.admin_trigger_snapshot(Some(&out)).unwrap_err();
    assert!(
        graph_proto::error::is_disk_full(&e.to_string()),
        "a disk-full refusal: {e}"
    );
    assert!(!out.exists());
    only_references(&snaps_dir(&db));
    assert_eq!(node.snapshots.blocked(), None, "an export is not a build");
}

/// A `--db` server is a cluster of one: every membership change is refused
/// with FAILED_PRECONDITION (the message names `--data-dir`).
#[test]
fn membership_changes_on_a_db_server_are_refused() {
    let _w = watchdog("membership_refused", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    for mode in [SnapshotMode::Reference, SnapshotMode::Copy] {
        let s = TestServer::start_with(&db, exts(), |c| c.snapshot_mode = Some(mode));
        let c = client(&s);
        let refused = |r: Result<u64, graph_store::StoreError>, what: &str| {
            let e = r.expect_err(what).to_string();
            assert!(
                e.contains("cluster of one") && e.contains("--data-dir"),
                "{what}: {e}"
            );
        };
        refused(c.admin_add_learner(2, "127.0.0.1:1", false), "add-learner");
        refused(c.admin_promote(2), "promote");
        refused(c.admin_transfer_leader(2), "transfer-leader");
        let e = c.admin_remove(2, true).expect_err("remove").to_string();
        assert!(e.contains("cluster of one"), "remove: {e}");
        // Join and update-advertise, over the raw Admin service.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let addr = format!("http://{}", s.endpoint());
        rt.block_on(async {
            let ch = tonic::transport::Endpoint::from_shared(addr)
                .unwrap()
                .connect()
                .await
                .unwrap();
            let mut a = graph_proto::pb::admin_client::AdminClient::new(ch);
            let st = a
                .join(graph_proto::pb::JoinRequest {
                    node_id: 2,
                    advertise: "127.0.0.1:1".into(),
                    extractors_hash: String::new(),
                    store_format_version: graph_store::SCHEMA_VERSION,
                    protocol_version: graph_proto::PROTOCOL_VERSION,
                    ..Default::default()
                })
                .await
                .expect_err("join");
            assert_eq!(st.code(), tonic::Code::FailedPrecondition, "{st:?}");
            assert!(st.message().contains("cluster of one"), "{st:?}");
            let st = a
                .update_advertise(graph_proto::pb::UpdateAdvertiseRequest {
                    node_id: 1,
                    addr: "127.0.0.1:2".into(),
                })
                .await
                .expect_err("update-advertise");
            assert_eq!(st.code(), tonic::Code::FailedPrecondition, "{st:?}");
            let st = a
                .add_learner(graph_proto::pb::AddLearnerRequest {
                    node_id: 2,
                    addr: "127.0.0.1:1".into(),
                    blocking: false,
                })
                .await
                .expect_err("add-learner");
            assert_eq!(st.code(), tonic::Code::FailedPrecondition, "{st:?}");
        });
        assert_eq!(member_list(&c).len(), 1, "{mode}: still one member");
    }
}

/// `--snapshot-mode copy` on a `--db` server still writes copies, and the
/// first reference build of a later reference-mode start prunes them.
#[test]
fn copy_mode_writes_copies_and_reference_mode_prunes_them() {
    let _w = watchdog("copy_mode", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    {
        let s = TestServer::start_with(&db, exts(), |c| {
            c.snapshot_mode = Some(SnapshotMode::Copy);
        });
        let c = client(&s);
        index_some(&c, 0, 4);
        let info = c.admin_trigger_snapshot(None).unwrap();
        assert_eq!(info.kind, "copy");
        assert!(info.size > 0 && !info.sha256.is_empty());
        let files = files_in(&snaps_dir(&db));
        assert!(files.iter().any(|f| f.ends_with(".redb")), "{files:?}");
        assert!(!files.iter().any(|f| f.ends_with(".ref.meta")), "{files:?}");
        assert_eq!(c.admin_status().unwrap().snapshot_kind, "copy");
    }
    // The default (reference) on the same files: the copy is replaced at
    // start-up, nothing new applied.
    let s = TestServer::start(&db, exts());
    only_references(&snaps_dir(&db));
    let node = s.running().unwrap().raft.clone();
    assert_eq!(node.snapshots.built(), 0);
    let c = client(&s);
    assert_eq!(answers(&c, 4).iter().filter(|a| a.is_some()).count(), 4);
}

/// A reference says the store holds everything up to its index. A store
/// file older than that (copied back) refuses to start, with what to do;
/// removing the Raft log and the snapshots as the message says starts it.
#[test]
fn a_store_rolled_back_below_its_reference_refuses_to_start() {
    let _w = watchdog("rolled_back", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let old = d.path().join("old.redb");
    {
        let s = TestServer::start_with(&db, exts(), |c| c.raft = Some(settings()));
        let c = client(&s);
        index_some(&c, 0, 3);
    }
    std::fs::copy(&db, &old).unwrap();
    {
        let s = TestServer::start_with(&db, exts(), |c| c.raft = Some(settings()));
        let c = client(&s);
        index_some(&c, 3, 12);
        c.admin_trigger_snapshot(None).unwrap();
    }
    // Whatever a refused start says, it leaves the files as they were, also
    // the live store that the operator set aside (issue #480).
    let mut aside = db.as_os_str().to_owned();
    aside.push(".old");
    let aside = PathBuf::from(aside);
    std::fs::rename(&db, &aside).unwrap();
    let live = std::fs::read(&aside).unwrap();
    std::fs::copy(&old, &db).unwrap();
    let before = files_under(d.path());
    let e = TestServer::try_start_with(&db, exts(), |c| c.raft = Some(settings()))
        .err()
        .expect("refused");
    let msg = e.to_string();
    assert!(
        msg.contains("older than its Raft log")
            && msg.contains("the reference snapshot")
            && msg.contains("`<db>.raft.redb` and `<db>.snapshots`"),
        "{msg}"
    );
    assert!(!msg.contains("  "), "no runs of spaces: {msg}");
    assert_unchanged(d.path(), &before);
    // Removing only the snapshots is not enough: the log was purged past
    // the old store's marker, and that is refused with the same advice
    // (not an opaque re-apply error from openraft).
    std::fs::remove_dir_all(snaps_dir(&db)).unwrap();
    let e = TestServer::try_start_with(&db, exts(), |c| c.raft = Some(settings()))
        .err()
        .expect("refused");
    let msg = e.to_string();
    assert!(
        msg.contains("older than its Raft log") && msg.contains("the Raft log was purged up to"),
        "{msg}"
    );
    assert!(!msg.contains("  "), "no runs of spaces: {msg}");
    std::fs::remove_file(log_path(&db)).unwrap();
    let _ = std::fs::remove_dir_all(snaps_dir(&db));
    let s = TestServer::start_with(&db, exts(), |c| c.raft = Some(settings()));
    let c = client(&s);
    assert_eq!(
        answers(&c, 12).iter().filter(|a| a.is_some()).count(),
        3,
        "the old store as it was"
    );
    index_some(&c, 3, 5);
    assert_eq!(answers(&c, 12).iter().filter(|a| a.is_some()).count(), 5);
    // Nor does a server that starts and works touch it.
    c.admin_compact().unwrap();
    drop(s);
    assert!(std::fs::read(&aside).unwrap() == live);
}

/// The restore side of a copy: a `--data-dir --bootstrap --restore` node.
fn restored_from(root: &Path, name: &str, from: &Path) -> TestServer {
    let dir = root.join(name);
    let c = ServeConfig::for_data_dir(
        &dir,
        "127.0.0.1:0".parse().unwrap(),
        InitMode::Bootstrap {
            restore: Some(from.to_path_buf()),
        },
        Some(1),
    );
    TestServer::try_start_config(c, exts()).unwrap()
}

/// `cluster snapshot --out` from a reference server is a real copy made on
/// demand: its bytes match what the server announced, it restores into a
/// `--data-dir` node with the same answers, and no temp file is left.
#[test]
fn cluster_snapshot_out_from_a_reference_server_restores() {
    let _w = watchdog("out_restores", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let s = TestServer::start_with(&db, exts(), |c| c.raft = Some(settings()));
    s.running()
        .unwrap()
        .raft
        .snapshots
        .set_export_keep(Duration::from_millis(100));
    let c = client(&s);
    index_some(&c, 0, 8);
    let out = d.path().join("out.redb");
    let info = c.admin_trigger_snapshot(Some(&out)).unwrap();
    assert_eq!(info.kind, "copy");
    let (sha, size) = graph_server::raft::snapshot_dir::sha256_file(&out).unwrap();
    assert_eq!((info.sha256.clone(), info.size), (sha, size));
    assert_eq!(
        info.last_applied_index,
        c.admin_status().unwrap().applied_index
    );
    // The copy is kept briefly for a retry, then removed.
    wait_until("the copy to be removed", || export_temps(&db).is_empty());
    only_references(&snaps_dir(&db));
    let node = s.running().unwrap().raft.clone();
    assert_eq!((node.snapshots.built(), node.snapshots.exports()), (0, 1));
    let want = (summary(&c), answers(&c, 8));
    let r = restored_from(d.path(), "restored", &out);
    let rc = client(&r);
    assert_eq!((summary(&rc), answers(&rc, 8)), want);
}

/// `cluster snapshot --upload` from a reference server (`--backup-on
/// none`) uploads a copy made on demand, commits it, removes the copy, and
/// the backup restores. A backup per build (`--backup-on leader`) with
/// `--snapshot-mode reference` is refused at start, and is a copy server
/// by default.
#[test]
fn upload_from_a_reference_server_commits_and_restores() {
    let _w = watchdog("upload_restores", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let bdir = d.path().join("backups");
    std::fs::create_dir_all(&bdir).unwrap();
    let url = format!("file://{}", bdir.display().to_string().replace('\\', "/"));
    let mut b = BackupConfig::new(url.clone());
    b.on = BackupOn::None;
    let bc = b.clone();
    let s = TestServer::start_with(&db, exts(), move |c| {
        c.raft = Some(settings());
        c.backup = Some(bc);
    });
    let c = client(&s);
    index_some(&c, 0, 8);
    s.running()
        .unwrap()
        .raft
        .snapshots
        .set_export_keep(Duration::from_millis(100));
    let up = c.admin_upload_snapshot().unwrap();
    let entry = up.backup.unwrap();
    assert!(entry.size > 0 && entry.index > 0, "{entry:?}");
    wait_until("the copy to be removed", || export_temps(&db).is_empty());
    only_references(&snaps_dir(&db));
    let listed = c.admin_list_backups().unwrap();
    assert_eq!(listed.backups.len(), 1);
    let want = (summary(&c), answers(&c, 8));
    drop(c);
    drop(s);
    // The committed backup restores (its URL, verified against its .meta).
    let data = PathBuf::from(entry.url.clone());
    let r = restored_from(d.path(), "restored", &data);
    let rc = client(&r);
    assert_eq!((summary(&rc), answers(&rc, 8)), want);
    drop(rc);
    drop(r);

    // A backup per build needs copies.
    let mut leader = BackupConfig::new(url);
    leader.on = BackupOn::Leader;
    let l2 = leader.clone();
    let e = TestServer::try_start_with(&d.path().join("h.redb"), exts(), move |c| {
        c.backup = Some(l2);
        c.snapshot_mode = Some(SnapshotMode::Reference);
    })
    .err()
    .expect("refused");
    assert!(e.to_string().contains("--backup-on"), "{e}");
    let s = TestServer::start_with(&d.path().join("h.redb"), exts(), move |c| {
        c.backup = Some(leader);
    });
    assert_eq!(
        s.running().unwrap().raft.snapshots.mode(),
        SnapshotMode::Copy,
        "per-build backups default to copies"
    );
}

/// A `--data-dir` node refuses `--snapshot-mode reference`.
#[test]
fn a_data_dir_node_refuses_reference_mode() {
    let d = tempfile::tempdir().unwrap();
    let mut c = ServeConfig::for_data_dir(
        d.path().join("n"),
        "127.0.0.1:0".parse().unwrap(),
        InitMode::Bootstrap { restore: None },
        Some(1),
    );
    c.snapshot_mode = Some(SnapshotMode::Reference);
    let e = TestServer::try_start_config(c, exts())
        .err()
        .expect("refused");
    assert!(e.to_string().contains("needs --db"), "{e}");
}

// --- Power cuts (the `powercut` harness, a `--db` server on it) ---

/// `entries`: the policy's trigger (`u64::MAX`: only `cluster snapshot`
/// builds).
fn powercut_config(db: &Path, disk: &PowerCutDisk, purge_batch: u64, entries: u64) -> ServeConfig {
    let mut c = ServeConfig::new(db, "127.0.0.1:0".parse().unwrap());
    c.shutdown_grace = Duration::from_secs(5);
    c.storage_backend = Some(disk.factory());
    c.raft = Some(RaftSettings {
        snapshot_log_entries: entries,
        snapshot_log_bytes: u64::MAX,
        log_keep_entries: 0,
        purge_batch_size: purge_batch,
        ..RaftSettings::standalone()
    });
    c
}

/// After the restart: the store's marker is at or above the reference,
/// every acknowledged file is there, and only entries above the marker
/// before the restart were applied (none twice).
fn check_after_cut(s: &TestServer, db: &Path, n: usize, mode: CutMode) {
    let metas: Vec<String> = files_in(&snaps_dir(db))
        .into_iter()
        .filter(|f| f.ends_with(".meta"))
        .collect();
    assert_eq!(metas.len(), 1, "{mode:?}: {metas:?}");
    let side = graph_server::raft::snapshot_dir::read_sidecar(
        &snaps_dir(db).join(&metas[0]).with_extension("redb"),
    )
    .unwrap();
    assert!(side.is_reference(), "{mode:?}");
    let c = client(s);
    let st = c.admin_status().unwrap();
    assert!(
        st.applied_index >= side.index,
        "{mode:?}: marker {} below the reference {}",
        st.applied_index,
        side.index
    );
    assert_eq!(
        answers(&c, n).iter().filter(|a| a.is_some()).count(),
        n,
        "{mode:?}: an acknowledged file was lost"
    );
    // Applied since this start: at most the entries above the reference
    // (a new leader's blank entry among them); a re-applied entry would
    // fail its exactly-once marker check and stop the node.
    assert!(
        st.entries_applied_total <= st.last_log_index.saturating_sub(side.index),
        "{mode:?}: {st:?}"
    );
}

fn cut_modes() -> [CutMode; 3] {
    [
        CutMode::DropUnsynced,
        CutMode::Subset { seed: 7 },
        CutMode::Prefix { seed: 11 },
    ]
}

/// A power cut after the reference's meta and before the purge (the purge
/// batch is never reached): the node restarts with nothing lost.
#[test]
fn a_power_cut_between_a_reference_and_its_purge_loses_nothing() {
    let _w = watchdog("powercut_before_purge", TEST_LIMIT);
    for mode in cut_modes() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("g.redb");
        let disk = PowerCutDisk::new();
        // The policy builds the reference (`cluster snapshot` would purge
        // whatever the batch size); openraft's own purge waits for a batch
        // that never comes.
        let mut s =
            TestServer::try_start_config(powercut_config(&db, &disk, u64::MAX, 5), exts()).unwrap();
        let c = client(&s);
        index_some(&c, 0, 6);
        let raft = s.running().unwrap().raft.raft.clone();
        wait_until("the policy's reference", || {
            raft.metrics().borrow().snapshot.is_some()
        });
        assert_eq!(raft.metrics().borrow().purged, None, "not purged yet");
        drop(raft);
        index_some(&c, 6, 8);
        drop(c);
        disk.power_cut_with(d.path(), mode);
        s.kill();
        s.restart();
        check_after_cut(&s, &db, 8, mode);
    }
}

/// The log's disk dies inside the purge that follows a reference (before
/// its commit writes anything, right after the commit's sync, or at that
/// sync, which then does not take effect), then the power goes out: the
/// node restarts with nothing lost and nothing applied twice.
#[test]
fn a_power_cut_inside_the_purge_loses_nothing() {
    let _w = watchdog("powercut_in_purge", TEST_LIMIT);
    // (fail_at_sync, n): the disk dies right after its n-th sync from now,
    // or at it.
    for (at, n) in [(false, 0u64), (false, 1), (true, 1)] {
        for mode in cut_modes() {
            let d = tempfile::tempdir().unwrap();
            let db = d.path().join("g.redb");
            let disk = PowerCutDisk::new();
            let mut s =
                TestServer::try_start_config(powercut_config(&db, &disk, 1, u64::MAX), exts())
                    .unwrap();
            let c = client(&s);
            index_some(&c, 0, 6);
            if at {
                disk.fail_at_sync(&log_path(&db), n);
            } else {
                disk.fail_after_syncs(&log_path(&db), n);
            }
            // The reference is written whatever the log does; the purge
            // after it is where the disk dies.
            let _ = c.admin_trigger_snapshot(None);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !disk.is_dead(&log_path(&db)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                disk.is_dead(&log_path(&db)),
                "at={at} n={n} {mode:?}: the log's disk died"
            );
            drop(c);
            disk.power_cut_with(d.path(), mode);
            s.kill();
            s.restart();
            check_after_cut(&s, &db, 6, mode);
        }
    }
}

// --- On-demand copies: single flight, cancellation, background uploads ---

/// A hook that holds every export until `release` is set, and says when
/// one is inside it.
fn holding_hook(
    entered: Arc<std::sync::atomic::AtomicBool>,
    release: Arc<std::sync::atomic::AtomicBool>,
) -> graph_server::raft::snapshot_dir::BuildHook {
    Arc::new(move |_| {
        entered.store(true, Ordering::SeqCst);
        while !release.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    })
}

fn export_temps(db: &Path) -> Vec<String> {
    files_in(&snaps_dir(db))
        .into_iter()
        .filter(|f| f.starts_with("snap-export-"))
        .collect()
}

fn raw_admin(
    rt: &tokio::runtime::Runtime,
    s: &TestServer,
) -> graph_proto::pb::admin_client::AdminClient<tonic::transport::Channel> {
    let addr = format!("http://{}", s.endpoint());
    rt.block_on(async {
        let ch = tonic::transport::Endpoint::from_shared(addr)
            .unwrap()
            .connect()
            .await
            .unwrap();
        graph_proto::pb::admin_client::AdminClient::new(ch)
    })
}

/// Two `--out` calls at once share one export (one copy written, never
/// two), get the same bytes, and the copy is removed once both are done
/// and its keep has run out.
#[test]
fn two_concurrent_out_calls_share_one_export() {
    let _w = watchdog("concurrent_out", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let s = TestServer::start_with(&db, exts(), |c| c.raft = Some(settings()));
    let c = client(&s);
    index_some(&c, 0, 8);
    let node = s.running().unwrap().raft.clone();
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    node.snapshots.set_export_hook(Some(holding_hook(
        Arc::clone(&entered),
        Arc::clone(&release),
    )));
    node.snapshots.set_export_keep(Duration::from_millis(200));
    let outs: Vec<PathBuf> = (0..2)
        .map(|i| d.path().join(format!("out{i}.redb")))
        .collect();
    let threads: Vec<_> = outs
        .iter()
        .cloned()
        .map(|out| {
            let ep = s.endpoint();
            std::thread::spawn(move || {
                let mut cfg = ClientConfig::new(ep);
                cfg.write_deadline = Duration::from_secs(15);
                let c = RemoteStore::connect(cfg).unwrap();
                c.admin_trigger_snapshot(Some(&out)).unwrap()
            })
        })
        .collect();
    wait_until("an export to start", || entered.load(Ordering::SeqCst));
    // Give the second call time to arrive while the first export runs.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(export_temps(&db).len(), 1, "one copy being written");
    release.store(true, Ordering::SeqCst);
    let infos: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(node.snapshots.exports(), 1, "one export for both calls");
    assert_eq!(infos[0].sha256, infos[1].sha256);
    for (out, info) in outs.iter().zip(&infos) {
        let (sha, size) = graph_server::raft::snapshot_dir::sha256_file(out).unwrap();
        assert_eq!((sha, size), (info.sha256.clone(), info.size));
    }
    wait_until("the shared copy to be removed", || {
        export_temps(&db).is_empty()
    });
    only_references(&snaps_dir(&db));
}

/// A `--out` whose caller gives up mid-export does not waste the export:
/// it finishes, and a retry (nothing applied since) gets that copy instead
/// of starting another.
#[test]
fn a_cancelled_out_is_reused_by_the_retry() {
    let _w = watchdog("cancelled_out", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let s = TestServer::start_with(&db, exts(), |c| c.raft = Some(settings()));
    let c = client(&s);
    index_some(&c, 0, 8);
    let node = s.running().unwrap().raft.clone();
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    node.snapshots.set_export_hook(Some(holding_hook(
        Arc::clone(&entered),
        Arc::clone(&release),
    )));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut a = raw_admin(&rt, &s);
    let call = rt.spawn(async move {
        let _ = a
            .trigger_snapshot(graph_proto::pb::TriggerSnapshotRequest { download: true })
            .await;
    });
    wait_until("the export to start", || entered.load(Ordering::SeqCst));
    call.abort();
    drop(rt);
    release.store(true, Ordering::SeqCst);
    wait_until("the abandoned export to finish", || {
        node.snapshots.exports() == 1
    });
    let out = d.path().join("out.redb");
    let info = c.admin_trigger_snapshot(Some(&out)).unwrap();
    assert_eq!(node.snapshots.exports(), 1, "the retry reused the copy");
    let (sha, size) = graph_server::raft::snapshot_dir::sha256_file(&out).unwrap();
    assert_eq!((sha, size), (info.sha256.clone(), info.size));
    // After a new write the kept copy is stale: a new export.
    index_some(&c, 8, 9);
    c.admin_trigger_snapshot(Some(&d.path().join("out2.redb")))
        .unwrap();
    assert_eq!(node.snapshots.exports(), 2);
}

/// `--upload` on a reference server answers within the caller's deadline
/// while the copy is still being made (DEADLINE_EXCEEDED, "continues in
/// the background"), and the upload then commits on its own and leaves no
/// temp file.
#[test]
fn an_upload_past_its_deadline_continues_in_the_background() {
    let _w = watchdog("upload_background", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let bdir = d.path().join("backups");
    std::fs::create_dir_all(&bdir).unwrap();
    let url = format!("file://{}", bdir.display()).replace('\\', "/");
    let mut b = BackupConfig::new(url);
    b.on = BackupOn::None;
    let s = TestServer::start_with(&db, exts(), move |c| {
        c.raft = Some(settings());
        c.backup = Some(b);
    });
    let c = client(&s);
    index_some(&c, 0, 8);
    let node = s.running().unwrap().raft.clone();
    node.snapshots.set_export_keep(Duration::from_millis(100));
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    node.snapshots.set_export_hook(Some(holding_hook(
        Arc::clone(&entered),
        Arc::clone(&release),
    )));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut a = raw_admin(&rt, &s);
    let started = Instant::now();
    let st = rt
        .block_on(async {
            let mut req = tonic::Request::new(graph_proto::pb::UploadSnapshotRequest {});
            req.set_timeout(Duration::from_secs(3));
            a.upload_snapshot(req).await
        })
        .expect_err("past its deadline");
    assert_eq!(st.code(), tonic::Code::DeadlineExceeded, "{st:?}");
    assert!(
        st.message().contains("continues in the background")
            && st.message().contains("on-demand copy"),
        "{st:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(entered.load(Ordering::SeqCst));
    release.store(true, Ordering::SeqCst);
    wait_until("the background upload to commit", || {
        c.admin_list_backups().unwrap().backups.len() == 1
    });
    wait_until("the copy to be removed", || export_temps(&db).is_empty());
    only_references(&snaps_dir(&db));
}

// --- QA round: the policy path on a full volume, the start-up move, the
// --- membership backstop ---

/// #348's steady state with references: a full volume (1 byte free,
/// `--min-free-disk 0`) never holds up a build, so the policy alone (no
/// `cluster snapshot`) snapshots and purges the log as writes come in.
#[test]
fn the_policy_purges_on_a_full_volume_without_a_trigger() {
    let _w = watchdog("policy_full_volume", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let s = TestServer::start_with(&db, exts(), |c| {
        c.raft = Some(settings());
        c.min_free_disk = 0;
        c.free_space_probe = Some(Arc::new(|_| Some(1)));
    });
    let c = client(&s);
    index_some(&c, 0, 12);
    let raft = s.running().unwrap().raft.raft.clone();
    wait_until("the policy to snapshot and purge", || {
        let m = raft.metrics().borrow().clone();
        m.purged.is_some_and(|p| p.index >= 5)
    });
    let node = s.running().unwrap().raft.clone();
    assert_eq!(node.snapshots.built(), 0);
    assert!(node.snapshots.references_built() >= 1);
    assert_eq!(node.snapshots.blocked(), None, "never postponed");
    only_references(&snaps_dir(&db));
}

/// An upgraded (or `--snapshot-mode copy`) server with a copy on disk and
/// an unpurged log, started in reference mode on a full volume: the copy
/// is replaced by a reference without the disk guard, and the log is
/// purged up to it at start-up, with no write and no `cluster snapshot`.
#[test]
fn a_copy_server_moved_to_references_purges_at_start_on_a_full_volume() {
    let _w = watchdog("move_purges_at_start", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let free = Arc::new(AtomicU64::new(u64::MAX));
    let probe = |f: &Arc<AtomicU64>| {
        let f = Arc::clone(f);
        let p: graph_server::FreeSpaceProbe = Arc::new(move |_| Some(f.load(Ordering::SeqCst)));
        p
    };
    let snap_index = {
        let p = probe(&free);
        let s = TestServer::start_with(&db, exts(), move |c| {
            c.snapshot_mode = Some(SnapshotMode::Copy);
            c.min_free_disk = 0;
            c.free_space_probe = Some(p);
        });
        let c = client(&s);
        index_some(&c, 0, 4);
        let info = c.admin_trigger_snapshot(None).unwrap();
        assert_eq!(info.kind, "copy");
        let st = c.admin_status().unwrap();
        assert_eq!(st.purged_index, 0, "copy mode keeps 1000 log entries");
        info.last_applied_index
    };
    free.store(1, Ordering::SeqCst);
    let p = probe(&free);
    let s = TestServer::start_with(&db, exts(), move |c| {
        c.min_free_disk = 0;
        c.free_space_probe = Some(p);
    });
    only_references(&snaps_dir(&db));
    let node = s.running().unwrap().raft.clone();
    assert_eq!(node.snapshots.built(), 0, "no copy on the full volume");
    let c = client(&s);
    let st = c.admin_status().unwrap();
    assert_eq!(st.snapshot_kind, "reference");
    assert!(st.applied_index >= snap_index, "{st:?}");
    assert!(
        st.purged_index >= snap_index,
        "the log is purged at start-up without a write: {st:?}"
    );
    // And `cluster snapshot` says what it did.
    let info = c.admin_trigger_snapshot(None).unwrap();
    assert_eq!(info.kind, "reference");
    assert!(c.admin_status().unwrap().purged_index >= info.last_applied_index);
}

/// The backstop behind the Admin guards: `RaftNode`'s membership mutators
/// refuse on a `--db` server themselves.
#[test]
fn raft_node_membership_mutators_refuse_on_a_db_server() {
    let d = tempfile::tempdir().unwrap();
    let s = TestServer::start(&d.path().join("g.redb"), exts());
    let node = s.running().unwrap().raft.clone();
    assert!(node.single_node);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let check = |r: Result<u64, graph_store::StoreError>, what: &str| {
        let e = r.expect_err(what).to_string();
        assert!(e.contains("cluster of one"), "{what}: {e}");
    };
    check(
        rt.block_on(node.add_learner(2, "127.0.0.1:1", false)),
        "add_learner",
    );
    check(
        rt.block_on(node.change_membership(std::collections::BTreeSet::from([1, 2]))),
        "change_membership",
    );
    check(rt.block_on(node.promote(2)), "promote");
    check(rt.block_on(node.remove(2, true)), "remove");
    check(
        rt.block_on(node.set_node_addr(1, "127.0.0.1:2")),
        "set_node_addr",
    );
    assert_eq!(
        node.metrics()
            .membership_config
            .membership()
            .nodes()
            .count(),
        1
    );
}

/// The start-up purge keeps `--log-keep-entries`: a copy with an unpurged
/// log moved to references with an explicit keep of 3 leaves exactly the
/// snapshot index minus 3 purged.
#[test]
fn the_start_up_purge_keeps_log_keep_entries() {
    let _w = watchdog("start_up_keep", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let snap_index = {
        let s = TestServer::start_with(&db, exts(), |c| {
            c.snapshot_mode = Some(SnapshotMode::Copy);
        });
        let c = client(&s);
        index_some(&c, 0, 8);
        let info = c.admin_trigger_snapshot(None).unwrap();
        assert_eq!(c.admin_status().unwrap().purged_index, 0);
        info.last_applied_index
    };
    assert!(snap_index > 3);
    let s = TestServer::start_with(&db, exts(), |c| {
        c.raft = Some(RaftSettings {
            log_keep_entries: 3,
            ..RaftSettings::standalone_reference()
        });
    });
    let st = client(&s).admin_status().unwrap();
    assert_eq!(st.snapshot_kind, "reference");
    assert_eq!(
        st.purged_index,
        snap_index - 3,
        "purged up to the snapshot less the 3 kept: {st:?}"
    );
}

/// Only `cluster snapshot` purges here: openraft's own purge waits for
/// `purge_batch_size` entries (never reached), and nothing was there to
/// purge at start-up; the explicit request purges up to the snapshot.
#[test]
fn cluster_snapshot_purges_past_the_purge_batch() {
    let _w = watchdog("snapshot_purges", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let s = TestServer::start_with(&db, exts(), |c| {
        c.raft = Some(RaftSettings {
            snapshot_log_entries: 5,
            purge_batch_size: u64::MAX,
            ..settings()
        });
    });
    let c = client(&s);
    index_some(&c, 0, 8);
    let raft = s.running().unwrap().raft.raft.clone();
    wait_until("the policy's snapshot", || {
        raft.metrics().borrow().snapshot.is_some()
    });
    assert_eq!(
        raft.metrics().borrow().purged,
        None,
        "openraft waits for the batch"
    );
    let info = c.admin_trigger_snapshot(None).unwrap();
    let st = c.admin_status().unwrap();
    assert!(
        st.purged_index >= info.last_applied_index && st.purged_index > 0,
        "cluster snapshot purged: {st:?}"
    );
}

/// A background `--upload` whose on-demand copy fails is not silent: the
/// backup status counts it, with its error.
#[test]
fn a_failed_on_demand_copy_shows_in_the_backup_status() {
    let _w = watchdog("upload_copy_fails", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let bdir = d.path().join("backups");
    std::fs::create_dir_all(&bdir).unwrap();
    let url = format!("file://{}", bdir.display()).replace('\\', "/");
    let mut b = BackupConfig::new(url);
    b.on = BackupOn::None;
    let s = TestServer::start_with(&db, exts(), move |c| {
        c.raft = Some(settings());
        c.backup = Some(b);
        c.min_free_disk = 0;
        c.free_space_probe = Some(Arc::new(|_| Some(1)));
    });
    let c = client(&s);
    index_some(&c, 0, 4);
    let e = c.admin_upload_snapshot().unwrap_err();
    assert!(graph_proto::error::is_disk_full(&e.to_string()), "{e}");
    let st = c.admin_status().unwrap();
    let backup = st.backup.unwrap();
    assert_eq!(backup.failures_total, 1, "{backup:?}");
    assert!(
        backup.last_backup_error.contains("on-demand copy failed")
            && graph_proto::error::is_disk_full(&backup.last_backup_error),
        "{backup:?}"
    );
}

/// Issue #336 for on-demand copies: a `--out` copy reads the store through
/// an export lease, not under the store's lock.
///
/// * Reads and writes go ahead while the copy runs.
/// * A forced compact swaps the store file: it takes the write lock,
///   cancels the copy through the lease table and waits only for the
///   copy's lease to drop (a few rows), not for the copy to finish. Reads
///   and writes issued while the compact waits there land promptly.
/// * Both `--out` callers sharing the copy (the single flight) get the
///   cancelled error naming the swap, no temp file is left, nothing is
///   kept, and a later `--out` starts a fresh copy and succeeds.
#[test]
fn an_on_demand_copy_blocks_no_reader_writer_or_compact() {
    let _w = watchdog("copy_lease", TEST_LIMIT);
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let s = TestServer::start_with(&db, exts(), |c| c.raft = Some(settings()));
    let c = client(&s);
    index_some(&c, 0, 4);
    let node = s.running().unwrap().raft.clone();
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let (e, seen) = (Arc::clone(&entered), Arc::clone(&cancel_seen));
        let weak = Arc::downgrade(&node.snapshots);
        node.snapshots
            .set_export_hook(Some(Arc::new(move |_: &Path| {
                e.store(true, Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(60);
                while weak.upgrade().is_some_and(|s| !s.cancel_requested())
                    && Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                // The compact now holds the write lock and waits for this
                // lease: stay a moment (a copy finishing its last rows), so
                // the test can read and write meanwhile.
                seen.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(500));
                Ok(())
            })));
    }
    let out_call = |name: &str| {
        let ep = s.endpoint();
        let out = d.path().join(name);
        std::thread::spawn(move || {
            let mut cfg = ClientConfig::new(ep);
            cfg.write_deadline = Duration::from_secs(15);
            RemoteStore::connect(cfg)
                .unwrap()
                .admin_trigger_snapshot(Some(&out))
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    };
    let first = out_call("out1.redb");
    wait_until("the copy to be under way", || {
        entered.load(Ordering::SeqCst)
    });
    let second = out_call("out2.redb");
    std::thread::sleep(Duration::from_millis(300));
    // While the copy runs: reads and writes do not wait for it.
    let t = Instant::now();
    assert_eq!(answers(&c, 4).iter().filter(|a| a.is_some()).count(), 4);
    index_some(&c, 4, 5);
    assert!(
        t.elapsed() < Duration::from_secs(20),
        "reads and writes did not wait"
    );
    // A forced compact, then a read and a write while it waits on the
    // copy's lease.
    let ep = s.endpoint();
    let t = Instant::now();
    let compact = std::thread::spawn(move || {
        RemoteStore::connect(ClientConfig::new(ep))
            .unwrap()
            .admin_compact_with(None, true)
            .map(|_| ())
            .map_err(|e| e.to_string())
    });
    wait_until("the compact to wait on the copy's lease", || {
        cancel_seen.load(Ordering::SeqCst)
    });
    let t_rw = Instant::now();
    let rw = {
        let ep = s.endpoint();
        std::thread::spawn(move || {
            let mut cfg = ClientConfig::new(ep);
            cfg.write_deadline = Duration::from_secs(15);
            let c = RemoteStore::connect(cfg).unwrap();
            let read = c
                .file_tokens("o", "r", &small_file(0).0)
                .map(|t| t.is_some());
            let f = small_file(5);
            let write = c.index_bytes("o", "r", &f.0, &f.1, None).map(|_| ());
            (
                read.map_err(|e| e.to_string()),
                write.map_err(|e| e.to_string()),
            )
        })
    };
    let (read, write) = rw.join().unwrap();
    assert_eq!(read, Ok(true));
    assert_eq!(write, Ok(()));
    assert!(
        t_rw.elapsed() < Duration::from_secs(15),
        "a read and a write behind the waiting compact landed promptly: {:?}",
        t_rw.elapsed()
    );
    compact.join().unwrap().expect("the forced compact ran");
    assert!(
        t.elapsed() < Duration::from_secs(30),
        "the compact did not wait out the copy"
    );
    for (name, r) in [
        ("first", first.join().unwrap()),
        ("second", second.join().unwrap()),
    ] {
        let e = r.expect_err(name);
        assert!(
            e.contains("cancelled") && e.contains("swapped"),
            "{name}: {e}"
        );
    }
    assert_eq!(
        node.snapshots.exports(),
        0,
        "the cancelled copy is not counted"
    );
    wait_until("no copy left", || export_temps(&db).is_empty());
    assert_eq!(answers(&c, 6).iter().filter(|a| a.is_some()).count(), 6);
    // Nothing was kept: the next --out starts a fresh copy.
    node.snapshots.set_export_hook(None);
    let out = d.path().join("out3.redb");
    let info = c.admin_trigger_snapshot(Some(&out)).unwrap();
    assert_eq!(node.snapshots.exports(), 1);
    let (sha, size) = graph_server::raft::snapshot_dir::sha256_file(&out).unwrap();
    assert_eq!((sha, size), (info.sha256.clone(), info.size));
}

/// Issue #338 with ADR 0014: the settings a `--db` server runs with. In
/// reference mode `snapshot_log_percent` and `log_keep_entries` default to
/// 0; explicit settings win; copy mode keeps the `--db` defaults (10 and
/// 1000).
#[test]
fn reference_mode_defaults_the_log_percent_and_keep_to_0() {
    let d = tempfile::tempdir().unwrap();
    let settings_of = |name: &str, tweak: &dyn Fn(&mut ServeConfig)| {
        let s = TestServer::start_with(&d.path().join(name), exts(), |c| tweak(c));
        let r = s.running().unwrap().raft.settings;
        (r.snapshot_log_percent, r.log_keep_entries)
    };
    assert_eq!(settings_of("a.redb", &|_| {}), (0, 0));
    assert_eq!(
        settings_of("b.redb", &|c| {
            c.raft = Some(RaftSettings {
                snapshot_log_percent: 5,
                ..RaftSettings::standalone_reference()
            })
        }),
        (5, 0)
    );
    assert_eq!(
        settings_of("c.redb", &|c| c.snapshot_mode = Some(SnapshotMode::Copy)),
        (10, 1000)
    );
}
