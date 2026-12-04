//! The disk guard, with a scripted volume: plenty of space until the
//! database passes a size, then almost none. The run must stop cleanly
//! (what is ready is committed, the database stays consistent), and a rerun
//! must resume, skipping what was stored.
use graph_cli::diskinfo::{DiskProbe, DiskSample, MinFree};
use graph_cli::{index_dir, DirOpts};
use graph_store::{open_store, Store};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;

const GIB: u64 = 1 << 30;

fn open(db: &Path) -> anyhow::Result<Box<dyn Store>> {
    Ok(open_store(db, graph_cli::shipped_extractors())?)
}

fn run(
    db: &Path,
    dir: &Path,
    probe: DiskProbe,
    min_free: MinFree,
) -> (anyhow::Result<()>, serde_json::Value) {
    run_with(db, dir, probe, min_free, true, false, None)
}

fn run_with(
    db: &Path,
    dir: &Path,
    probe: DiskProbe,
    min_free: MinFree,
    disk_check: bool,
    deterministic: bool,
    revision: Option<&str>,
) -> (anyhow::Result<()>, serde_json::Value) {
    let mut out = Vec::new();
    let r = index_dir(
        DirOpts {
            db,
            org: "o",
            repo: "r",
            dir,
            json: true,
            max_file_size: Some(1 << 20),
            prune: false,
            force: false,
            reindex: false,
            jobs: 4,
            memory: None,
            deterministic,
            stats: true,
            trace: None,
            progress: Some(false),
            disk_probe: Some(probe),
            min_free_disk: min_free,
            disk_check,
            chunk_bytes: if deterministic { 64 << 20 } else { 64 << 10 },
            remote: None,
            encoding: None,
            strict_encoding: false,
            compact: false,
            page_cache_bytes: 0,
            revision,
            extractors_hash: revision.map(|_| "h"),
        },
        open,
        &mut out,
    );
    let v = serde_json::from_slice(&out).unwrap_or(serde_json::Value::Null);
    (r.map(|_| ()), v)
}

fn describe(db: &Path) -> serde_json::Value {
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_memory-graph"))
        .args(["--db", db.to_str().unwrap(), "describe", "--json"])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap()
}

#[test]
fn stops_cleanly_when_the_disk_runs_low_and_resumes() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("src");
    std::fs::create_dir(&dir).unwrap();
    for i in 0..3000 {
        let body = format!("fn f{i}() {{ {} }}\n", "let x = 1; ".repeat(300));
        std::fs::write(dir.join(format!("f{i:03}.rs")), body).unwrap();
    }
    let db = d.path().join("g.redb");

    // Free space "drops" once the database has grown 512 KB past the size
    // it was created with (redb preallocates).
    let db_path = db.clone();
    let seen = Arc::new(AtomicU64::new(0));
    let base = Arc::new(AtomicU64::new(0));
    let (seen2, base2) = (seen.clone(), base.clone());
    let shrinking: DiskProbe = Arc::new(move |_p: &Path| {
        let len = std::fs::metadata(&db_path).map_or(0, |m| m.len());
        if len > 0 && base2.load(Relaxed) == 0 {
            base2.store(len, Relaxed);
        }
        seen2.fetch_max(len, Relaxed);
        let grown = len.saturating_sub(base2.load(Relaxed));
        Some(DiskSample {
            total: 1000 * GIB,
            available: if grown > 512 << 10 { GIB } else { 100 * GIB },
        })
    });
    let (r, _) = run(&db, &dir, shrinking, MinFree::Bytes(2 * GIB));
    let err = format!("{:#}", r.unwrap_err());
    assert!(err.contains("stopped before the disk filled"), "{err}");
    assert!(err.contains("free space and rerun to resume"), "{err}");
    assert!(
        seen.load(Relaxed) > base.load(Relaxed) + (512 << 10),
        "the probe saw the database grow"
    );

    // Consistent, partial store.
    let desc = describe(&db);
    let repo = &desc["repos"][0];
    assert_eq!(repo["open_batch"], false, "{desc}");
    let stored = repo["files"].as_u64().unwrap();
    assert!(stored > 0 && stored < 3000, "stored {stored}: {desc}");

    // Just above the reserve again: the rerun must not count the file's
    // existing data as its own growth, skips what was stored, and finishes.
    let generous: DiskProbe = Arc::new(|_p: &Path| {
        Some(DiskSample {
            total: 1000 * GIB,
            available: 2 * GIB + 200 * (1 << 20),
        })
    });
    let (r, sum) = run(&db, &dir, generous, MinFree::Bytes(2 * GIB));
    r.unwrap();
    assert_eq!(sum["files"], 3000, "{sum}");
    assert_eq!(sum["unchanged"].as_u64().unwrap(), stored, "{sum}");
    assert_eq!(sum["stats"]["disk"]["stopped"], serde_json::Value::Null);
    assert!(sum["stats"]["disk"]["projected_bytes"].as_u64().unwrap() > 0);
}

#[test]
fn refuses_up_front_below_the_reserve() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("src");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("a.rs"), "fn a() {}\n").unwrap();
    let db = d.path().join("g.redb");
    let low: DiskProbe = Arc::new(|_p: &Path| {
        Some(DiskSample {
            total: 100 * GIB,
            available: GIB,
        })
    });
    let (r, _) = run(&db, &dir, low, MinFree::Default);
    let err = format!("{:#}", r.unwrap_err());
    assert!(
        err.contains("refusing to index") && err.contains("--no-disk-check"),
        "{err}"
    );
    assert!(!db.exists(), "nothing was created");
}

#[test]
fn no_disk_check_proceeds_below_the_reserve() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("src");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("a.rs"), "fn a() {}\n").unwrap();
    let db = d.path().join("g.redb");
    let low: DiskProbe = Arc::new(|_p: &Path| {
        Some(DiskSample {
            total: 100 * GIB,
            available: GIB,
        })
    });
    let (r, sum) = run_with(&db, &dir, low, MinFree::Default, false, false, None);
    r.unwrap();
    assert_eq!(sum["files"], 1, "{sum}");
    assert_eq!(sum["stats"]["disk"]["check"], false);
    assert_eq!(sum["stats"]["disk"]["stopped"], serde_json::Value::Null);
}

/// Under `--deterministic` a stop can catch a partial fixed batch: it is
/// written out, so nothing already parsed in order is lost.
#[test]
fn deterministic_stop_keeps_the_partial_batch() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("src");
    std::fs::create_dir(&dir).unwrap();
    for i in 0..600 {
        let body = format!("fn f{i}() {{ {} }}\n", "let x = 1; ".repeat(300));
        std::fs::write(dir.join(format!("f{i:03}.rs")), body).unwrap();
    }
    let db = d.path().join("g.redb");
    // Stop as soon as the first fixed batch (256 files) has been committed.
    let db_path = db.clone();
    let base = Arc::new(AtomicU64::new(0));
    let base2 = base.clone();
    let probe: DiskProbe = Arc::new(move |_p: &Path| {
        let len = std::fs::metadata(&db_path).map_or(0, |m| m.len());
        if len > 0 && base2.load(Relaxed) == 0 {
            base2.store(len, Relaxed);
        }
        let grown = len.saturating_sub(base2.load(Relaxed));
        Some(DiskSample {
            total: 1000 * GIB,
            available: if grown > 64 << 10 { GIB } else { 100 * GIB },
        })
    });
    let (r, _) = run_with(&db, &dir, probe, MinFree::Bytes(2 * GIB), true, true, None);
    let err = format!("{:#}", r.unwrap_err());
    assert!(err.contains("stopped before the disk filled"), "{err}");
    let stored = describe(&db)["repos"][0]["files"].as_u64().unwrap();
    // At least one whole batch, plus whatever partial batch was pending.
    assert!((256..600).contains(&stored), "stored {stored}");
    // Each fixed batch, the partial one too, is one commit and is counted.
    let txns = stored.div_ceil(256);
    assert!(
        err.contains(&format!("{stored} files stored in {txns} transactions")),
        "{err}"
    );
    assert!(
        !stored.is_multiple_of(256) || stored == 256 || stored == 512,
        "stored {stored}"
    );
}

/// ADR 0015: a run that stops part way must not leave its `--revision`
/// behind. Every flush records the hash, only the run's last flush the
/// revision, so a stopped run clears the revision recorded before it.
#[test]
fn a_stopped_run_clears_the_recorded_revision() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("src");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("a.rs"), "fn a() {}\n").unwrap();
    let db = d.path().join("g.redb");
    let plenty: DiskProbe = Arc::new(|_p: &Path| {
        Some(DiskSample {
            total: 1000 * GIB,
            available: 100 * GIB,
        })
    });
    let (r, _) = run_with(
        &db,
        &dir,
        plenty,
        MinFree::Bytes(2 * GIB),
        true,
        true,
        Some("old"),
    );
    r.unwrap();
    let repo = describe(&db)["repos"][0].clone();
    assert_eq!(repo["indexed_revision"], "old", "{repo}");
    for i in 0..600 {
        let body = format!("fn f{i}() {{ {} }}\n", "let x = 1; ".repeat(300));
        std::fs::write(dir.join(format!("f{i:03}.rs")), body).unwrap();
    }
    // Stop once the first fixed batch has been committed.
    let db_path = db.clone();
    let base = Arc::new(AtomicU64::new(0));
    let base2 = base.clone();
    let probe: DiskProbe = Arc::new(move |_p: &Path| {
        let len = std::fs::metadata(&db_path).map_or(0, |m| m.len());
        if len > 0 && base2.load(Relaxed) == 0 {
            base2.store(len, Relaxed);
        }
        let grown = len.saturating_sub(base2.load(Relaxed));
        Some(DiskSample {
            total: 1000 * GIB,
            available: if grown > 64 << 10 { GIB } else { 100 * GIB },
        })
    });
    let (r, _) = run_with(
        &db,
        &dir,
        probe,
        MinFree::Bytes(2 * GIB),
        true,
        true,
        Some("new"),
    );
    let err = format!("{:#}", r.unwrap_err());
    assert!(err.contains("stopped before the disk filled"), "{err}");
    let repo = describe(&db)["repos"][0].clone();
    let stored = repo["files"].as_u64().unwrap();
    assert!((2..601).contains(&stored), "partial: {repo}");
    // Neither `new` (the run did not finish) nor `old` (the data changed).
    assert!(repo.get("indexed_revision").is_none(), "{repo}");
    assert_eq!(repo["indexed_extractors_hash"], "h", "{repo}");
    assert_eq!(repo["open_batch"], false, "{repo}");
}
