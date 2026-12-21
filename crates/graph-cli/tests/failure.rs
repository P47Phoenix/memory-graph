//! CLI failure path: a file whose extraction has an invalid token span fails
//! alone; one whose symbols alone are invalid keeps its tokens (#203).
//! A fake extractor is injected through `graph_cli::index_dir`'s opener, so
//! production code needs no test hook.
use graph_cli::{index_dir, DirOpts};
use graph_core::NodeKind;
use graph_core::{Extraction, Extractor, Span, SymbolDecl, SymbolKind, TokenClass, TokenDecl};
use graph_store::{open_store, Store, StoreRead, V2Store};
use std::path::Path;

struct Fake;
impl Extractor for Fake {
    fn language(&self) -> &str {
        "zig"
    }
    /// `bad...`: an inverted symbol and token (rejected). `overlap...`: two
    /// partially overlapping symbols over valid tokens (stored tokens-only).
    fn extract(&self, source: &str) -> Extraction {
        assert!(!source.starts_with("panic"), "extractor panics");
        let bad = source.starts_with("bad");
        let at = |start: usize, end: usize| Span {
            start: start as u32,
            end: end as u32,
            start_line: 1,
            start_col: start as u32 + 1,
            end_line: 1,
            end_col: end as u32 + 1,
        };
        let symbol = |name: &str, span| SymbolDecl {
            owner: None,
            name: name.into(),
            kind: SymbolKind::Function,
            lang_kind: None,
            span,
        };
        if source.starts_with("overlap") {
            let n = source.len();
            return Extraction {
                symbols: vec![symbol("a", at(0, n - 1)), symbol("b", at(1, n))],
                tokens: vec![TokenDecl {
                    text: source.into(),
                    class: TokenClass::Identifier,
                    span: at(0, n),
                }],
                has_errors: false,
            };
        }
        let span = if bad { at(3, 1) } else { at(0, source.len()) };
        let tokens = if bad {
            vec![TokenDecl {
                text: "x".into(),
                class: TokenClass::Other,
                span,
            }]
        } else {
            vec![]
        };
        Extraction {
            symbols: vec![symbol("s", span)],
            tokens,
            has_errors: false,
        }
    }
}

fn open(db: &Path) -> anyhow::Result<Box<dyn Store>> {
    Ok(open_store(db, vec![Box::new(Fake)])?)
}

fn run(db: &Path, dir: &Path, json: bool, prune: bool) -> (anyhow::Result<()>, String) {
    let mut out = Vec::new();
    let r = index_dir(
        DirOpts {
            db,
            org: "o",
            repo: "r",
            dir,
            json,
            max_file_size: Some(1 << 20),
            prune,
            force: false,
            reindex: false,
            jobs: 2,
            progress: None,
            memory: None,
            deterministic: false,
            stats: false,
            trace: None,
            disk_probe: None,
            min_free_disk: graph_cli::diskinfo::MinFree::Default,
            disk_check: true,
            chunk_bytes: graph_cli::DEFAULT_CHUNK_BYTES,
            remote: None,
            encoding: None,
            strict_encoding: false,
            compact: false,
            page_cache_bytes: 0,
            revision: None,
            extractors_hash: None,
        },
        open,
        &mut out,
    );
    (r.map(|_| ()), String::from_utf8(out).unwrap())
}

#[test]
fn invalid_span_fails_one_file_and_exits_nonzero() {
    let d = tempfile::tempdir().unwrap();
    let (db, dir) = (d.path().join("g.redb"), d.path().join("src"));
    std::fs::create_dir(&dir).unwrap();
    let w = |n: &str, c: &str| std::fs::write(dir.join(n), c).unwrap();
    w("old.zig", "fine old");
    w("gone.zig", "fine gone");
    let (r, _) = run(&db, &dir, false, false);
    r.unwrap();

    w("old.zig", "bad now");
    w("new.zig", "bad new");
    w("ok.zig", "fine new");
    std::fs::remove_file(dir.join("gone.zig")).unwrap();

    // Text mode, with --prune.
    let (r, text) = run(&db, &dir, false, true);
    let err = format!("{:#}", r.unwrap_err());
    assert!(err.contains("2 file(s) failed"), "{err}");
    assert!(text.contains("failed=2"), "{text}");
    assert!(text.contains("  failed: new.zig: invalid span: "), "{text}");
    assert!(text.contains("  failed: old.zig: invalid span: "), "{text}");
    assert!(
        !text.contains('`'),
        "path is not repeated in the reason: {text}"
    );

    let s = V2Store::open(&db).unwrap();
    assert!(s.file_tokens("o", "r", "ok.zig").unwrap().is_some());
    assert!(s.file_tokens("o", "r", "new.zig").unwrap().is_none());
    // Old version preserved, and --prune was skipped so gone.zig remains too.
    assert!(s.file_tokens("o", "r", "old.zig").unwrap().is_some());
    assert!(s.file_tokens("o", "r", "gone.zig").unwrap().is_some());
    assert_eq!(s.count_nodes(NodeKind::File).unwrap(), 3);
    assert_eq!(s.count_nodes(NodeKind::Symbol).unwrap(), 3);
    drop(s);

    // JSON mode.
    let (r, json) = run(&db, &dir, true, false);
    assert!(r.is_err());
    let v: serde_json::Value = serde_json::from_str(json.trim()).unwrap();
    assert_eq!(v["failed"], 2);
    let files = v["failed_files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0]["path"], "new.zig");
    assert!(files[0]["reason"]
        .as_str()
        .unwrap()
        .starts_with("invalid span"));
    assert_eq!(v["files"], 1);
}

/// #203: a file whose symbols fail span validation is stored with its tokens
/// and no symbols, the run succeeds (and prunes), and the file is reported
/// as a warning naming the extractor and the span, in text and JSON.
#[test]
fn invalid_symbol_span_keeps_tokens_and_warns() {
    let d = tempfile::tempdir().unwrap();
    let (db, dir) = (d.path().join("g.redb"), d.path().join("src"));
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("gone.zig"), "fine gone").unwrap();
    run(&db, &dir, false, false).0.unwrap();
    std::fs::remove_file(dir.join("gone.zig")).unwrap();
    std::fs::write(dir.join("ov.zig"), "overlapping").unwrap();
    std::fs::write(dir.join("ok.zig"), "fine").unwrap();

    let (r, text) = run(&db, &dir, false, true);
    r.unwrap();
    assert!(text.contains("failed=0 pruned=1"), "{text}");
    assert!(
        text.contains("  warning: ov.zig: extractor `") && text.contains("partially overlap"),
        "{text}"
    );
    let s = V2Store::open(&db).unwrap();
    assert_eq!(s.file_tokens("o", "r", "ov.zig").unwrap().unwrap().len(), 1);
    assert_eq!(s.count_nodes(NodeKind::Symbol).unwrap(), 1, "only ok.zig's");
    drop(s);

    std::fs::write(dir.join("ov.zig"), "overlap again").unwrap();
    let (r, json) = run(&db, &dir, true, false);
    r.unwrap();
    let v: serde_json::Value = serde_json::from_str(json.trim()).unwrap();
    assert_eq!(v["failed"], 0, "{v}");
    assert_eq!(v["degraded"], 1, "{v}");
    assert_eq!(v["degraded_files"][0]["path"], "ov.zig", "{v}");
    assert!(v["degraded_files"][0]["warning"]
        .as_str()
        .unwrap()
        .contains("partially overlap"));
}

/// A panicking extractor mid-run fails that one file (#82), without hanging,
/// for any `jobs` and batching: every other file is stored, the run exits
/// nonzero naming the file, and `--prune` is skipped.
#[test]
fn extractor_panic_fails_one_file_for_any_jobs() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("src");
    std::fs::create_dir(&dir).unwrap();
    for i in 0..600 {
        let body = if i == 400 { "panic" } else { "fine" };
        std::fs::write(dir.join(format!("f{i:04}.zig")), body).unwrap();
    }
    for (jobs, deterministic) in [(1, true), (8, true), (1, false), (8, false)] {
        let db = d.path().join(format!("g{jobs}{deterministic}.redb"));
        let mut out = Vec::new();
        let r = index_dir(
            DirOpts {
                db: &db,
                org: "o",
                repo: "r",
                dir: &dir,
                json: false,
                max_file_size: Some(1 << 20),
                prune: false,
                force: false,
                reindex: false,
                jobs,
                progress: Some(false),
                memory: None,
                deterministic,
                stats: false,
                trace: None,
                disk_probe: None,
                min_free_disk: graph_cli::diskinfo::MinFree::Default,
                disk_check: true,
                chunk_bytes: graph_cli::DEFAULT_CHUNK_BYTES,
                remote: None,
                encoding: None,
                strict_encoding: false,
                compact: false,
                page_cache_bytes: 0,
                revision: None,
                extractors_hash: None,
            },
            open,
            &mut out,
        );
        let err = format!("{:#}", r.unwrap_err());
        assert!(err.contains("1 file(s) failed"), "{err}");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("failed=1"), "{text}");
        assert!(
            text.contains("  failed: f0400.zig: extractor panicked: extractor panics"),
            "{text}"
        );
        let s = V2Store::open(&db).unwrap();
        assert_eq!(s.count_nodes(NodeKind::File).unwrap(), 599, "jobs {jobs}");
        assert!(s.file_tokens("o", "r", "f0400.zig").unwrap().is_none());
    }
}

/// `index` of `dir` into whatever `open` opens (with `remote` for a
/// `--server` run, whose `db` is empty), in text or JSON mode.
fn run_into(
    db: &Path,
    dir: &Path,
    json: bool,
    remote: Option<graph_cli::progress::RemoteBoard>,
    open: impl FnOnce(&Path) -> anyhow::Result<Box<dyn Store>>,
) -> (anyhow::Result<()>, String) {
    let mut out = Vec::new();
    let r = index_dir(
        DirOpts {
            db,
            org: "o",
            repo: "r",
            dir,
            json,
            max_file_size: Some(1 << 20),
            prune: false,
            force: false,
            reindex: false,
            jobs: 4,
            progress: Some(false),
            memory: None,
            deterministic: false,
            stats: false,
            trace: None,
            disk_probe: None,
            min_free_disk: graph_cli::diskinfo::MinFree::Default,
            disk_check: true,
            chunk_bytes: graph_cli::DEFAULT_CHUNK_BYTES,
            remote,
            encoding: None,
            strict_encoding: false,
            compact: false,
            page_cache_bytes: 0,
            revision: None,
            extractors_hash: None,
        },
        open,
        &mut out,
    );
    (r.map(|_| ()), String::from_utf8(out).unwrap())
}

/// Issue #443: `index --server` reports a file whose extractor panics as
/// `index --db` does: the same `failed:` line, counts and JSON, the same
/// nonzero end, and the same stored files; the server's Raft apply contains
/// the panic and keeps running.
#[test]
fn extractor_panic_reads_the_same_embedded_and_through_a_server() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("src");
    std::fs::create_dir(&dir).unwrap();
    for i in 0..40 {
        let body = if i == 7 || i == 30 { "panic" } else { "fine" };
        std::fs::write(dir.join(format!("f{i:02}.zig")), body).unwrap();
    }
    let server = graph_server::testing::TestServer::start(
        &d.path().join("served.redb"),
        vec![Box::new(Fake)],
    );
    let remote = || {
        let c =
            graph_client::RemoteStore::connect(graph_client::ClientConfig::new(server.endpoint()))
                .unwrap();
        let board = graph_cli::progress::RemoteBoard::new(
            &server.endpoint(),
            c.hello().leader_id,
            c.applied_index(),
            c.forwarded_to_leader(),
        );
        (c, board)
    };
    // The summary line without its timing.
    let lines = |text: &str| -> Vec<String> {
        text.lines()
            .map(|l| l.split(" elapsed=").next().unwrap().to_string())
            .collect()
    };
    for json in [false, true] {
        // One store each side, so the second run (unchanged files) agrees too.
        let db = d.path().join("embedded.redb");
        let (er, etext) = run_into(&db, &dir, json, None, open);
        let (c, board) = remote();
        let (sr, stext) = run_into(Path::new(""), &dir, json, Some(board), move |_| {
            Ok(Box::new(c) as Box<dyn Store>)
        });
        let (ee, se) = (
            format!("{:#}", er.unwrap_err()),
            format!("{:#}", sr.unwrap_err()),
        );
        assert!(ee.contains("2 file(s) failed"), "{ee}");
        assert_eq!(ee, se);
        if json {
            let v = |t: &str| serde_json::from_str::<serde_json::Value>(t).unwrap();
            let (ev, sv) = (v(&etext), v(&stext));
            assert_eq!(ev["failed"], 2, "{ev}");
            assert_eq!(ev["failed_files"], sv["failed_files"], "{ev}\n{sv}");
            for k in ["files", "failed", "symbols", "tokens", "skipped"] {
                assert_eq!(ev[k], sv[k], "{k}: {ev}\n{sv}");
            }
        } else {
            for want in [
                "  failed: f07.zig: extractor panicked: extractor panics",
                "  failed: f30.zig: extractor panicked: extractor panics",
            ] {
                assert!(etext.contains(want), "{etext}");
                assert!(stext.contains(want), "{stext}");
            }
            let pick = |t: &str| -> Vec<String> {
                lines(t)
                    .into_iter()
                    .filter(|l| l.starts_with("indexed ") || l.contains("failed"))
                    .collect()
            };
            assert_eq!(pick(&etext), pick(&stext));
        }
    }
    let (c, _) = remote();
    let embedded = V2Store::open(&d.path().join("embedded.redb")).unwrap();
    assert_eq!(c.count_nodes(NodeKind::File).unwrap(), 38);
    assert_eq!(embedded.count_nodes(NodeKind::File).unwrap(), 38);
    assert!(c.file_tokens("o", "r", "f07.zig").unwrap().is_none());
    let raft = &server.running().unwrap().raft;
    assert!(
        raft.metrics().running_state.is_ok(),
        "the Raft core runs on"
    );
}

fn run_mem(
    db: &Path,
    dir: &Path,
    memory: &str,
    jobs: usize,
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
            jobs,
            progress: Some(false),
            memory: Some(graph_cli::sysinfo::parse_memory_spec(memory).unwrap()),
            deterministic: false,
            stats: true,
            trace: None,
            disk_probe: None,
            min_free_disk: graph_cli::diskinfo::MinFree::Default,
            disk_check: true,
            chunk_bytes: graph_cli::DEFAULT_CHUNK_BYTES,
            remote: None,
            encoding: None,
            strict_encoding: false,
            compact: false,
            page_cache_bytes: 0,
            revision: None,
            extractors_hash: None,
        },
        open,
        &mut out,
    );
    (r.map(|_| ()), serde_json::from_slice(&out).unwrap())
}

/// Span failures are recorded at flush and panics on arrival, so the
/// failure list is sorted: the same under any budget or thread count.
#[test]
fn failed_files_order_does_not_depend_on_batching() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("src");
    std::fs::create_dir(&dir).unwrap();
    for i in 0..40 {
        let body = match i % 4 {
            0 => "bad span",
            1 => "panic now",
            _ => "fine",
        };
        std::fs::write(dir.join(format!("f{i:02}.zig")), body).unwrap();
    }
    let mut seen = Vec::new();
    for (k, (mem, jobs)) in [("1K", 1), ("64M", 8)].into_iter().enumerate() {
        let (r, v) = run_mem(&d.path().join(format!("g{k}.redb")), &dir, mem, jobs);
        assert!(r.is_err());
        assert_eq!(v["failed"], 20, "{v}");
        assert_eq!(v["files"], 20, "{v}");
        seen.push(v["failed_files"].clone());
    }
    assert_eq!(seen[0], seen[1]);
    let paths: Vec<_> = seen[0]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap().to_string())
        .collect();
    let mut sorted = paths.clone();
    sorted.sort();
    assert_eq!(paths, sorted);
}

/// A panicked file gives its budget back: many panicking files, each larger
/// than a tiny fixed budget, still finish (a leak would stall admission).
#[test]
fn panicked_files_release_their_budget() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("src");
    std::fs::create_dir(&dir).unwrap();
    let big = format!("panic{}", "x".repeat(8 << 10));
    for i in 0..30 {
        std::fs::write(dir.join(format!("p{i:02}.zig")), &big).unwrap();
    }
    std::fs::write(dir.join("z.zig"), "fine").unwrap();
    let db = d.path().join("g.redb");
    let t = std::thread::spawn(move || run_mem(&db, &dir, "4K", 2).1);
    let t0 = std::time::Instant::now();
    while !t.is_finished() {
        assert!(t0.elapsed().as_secs() < 60, "index stalled: budget leaked");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let v = t.join().unwrap();
    assert_eq!(v["failed"], 30, "{v}");
    assert_eq!(v["files"], 1, "{v}");
}

/// Make reading `path` fail for this process: no permissions on unix, an
/// exclusive (no sharing) handle on Windows. `None` when the platform lets
/// the read through anyway (running as root).
fn make_unreadable(path: &Path) -> Option<Box<dyn std::any::Any>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(path).is_ok() {
            return None;
        }
        Some(Box::new(()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let h = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .unwrap();
        assert!(
            std::fs::read(path).is_err(),
            "exclusive handle blocks reads"
        );
        Some(Box::new(h))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// A file that cannot be read is skipped as unreadable and blocks `--prune`
/// (#82: the writer's `walk_errors |= unreadable` had no test), so a
/// transient read failure never deletes stored files.
#[test]
fn unreadable_file_blocks_prune() {
    let d = tempfile::tempdir().unwrap();
    let (db, dir) = (d.path().join("g.redb"), d.path().join("src"));
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("gone.txt"), "gone\n").unwrap();
    std::fs::write(dir.join("locked.txt"), "locked\n").unwrap();
    let (r, _) = run(&db, &dir, false, false);
    r.unwrap();
    std::fs::remove_file(dir.join("gone.txt")).unwrap();
    let locked = dir.join("locked.txt");
    let Some(guard) = make_unreadable(&locked) else {
        eprintln!("skipped: this process can read any file");
        return;
    };
    let (r, text) = run(&db, &dir, false, true);
    drop(guard);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644));
    }
    r.unwrap();
    assert!(text.contains("skipped (unreadable): 1"), "{text}");
    assert!(text.contains("pruned=0"), "{text}");
    let s = V2Store::open(&db).unwrap();
    assert!(
        s.file_tokens("o", "r", "gone.txt").unwrap().is_some(),
        "--prune was skipped"
    );
}
