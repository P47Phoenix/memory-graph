//! End to end over the real binary (ADR 0004 stage A, epic story 20):
//! `memory-graph serve` in one process, the CLI with `--server` in others.
//!
//! * The vendored corpus indexed and queried through a server answers
//!   byte for byte what an embedded run answers (timing normalised).
//! * Reads from a second process are served while an index run writes.
//! * The served file, reopened embedded after the server stops, answers
//!   exactly what the server answered.
//! * Target selection errors, the embedded-only flag refusals, `health`
//!   and `cluster leader` exit codes, the `Locked` message, and graceful
//!   shutdown removing the LOCK sidecar (Admin.Shutdown; SIGTERM on unix).
mod common;

use common::readiness::{start_serve, StartOptions};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_memory-graph");

fn corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/corpus")
}

/// The corpus repos, in name order (each is indexed as one repo).
fn corpus_repos() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(corpus())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// A `memory-graph` command with the target environment cleared (so the
/// developer's own MEMORY_GRAPH_SERVER cannot leak in) and a short lock
/// wait.
fn cmd() -> Command {
    let mut c = Command::new(BIN);
    c.env_remove("MEMORY_GRAPH_SERVER")
        .env_remove("MEMORY_GRAPH_READ")
        .env_remove("MEMORY_GRAPH_WRITE_DEADLINE")
        .env_remove("MEMORY_GRAPH_READ_DEADLINE")
        .env_remove("MEMORY_GRAPH_TESTING_STALL_WRITES_AFTER")
        .env_remove("MEMORY_GRAPH_TESTING_WITHHOLD_LEADER")
        .env_remove("MEMORY_GRAPH_TESTING_FAIL_BEFORE_APPLY")
        .env_remove("MEMORY_GRAPH_WORKER_THREADS")
        .env_remove("TOKIO_WORKER_THREADS")
        .env("MEMORY_GRAPH_LOCK_WAIT_MS", "300");
    c
}

fn run(args: &[&str]) -> Output {
    cmd().args(args).output().unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// `args` must succeed; its stdout.
fn ok(args: &[&str]) -> String {
    let o = run(args);
    assert!(
        o.status.success(),
        "{args:?} failed ({:?}):\n{}{}",
        o.status.code(),
        stdout(&o),
        stderr(&o)
    );
    stdout(&o)
}

/// Drop what differs between two runs of the same work: elapsed times,
/// and the `stale_possible` a server adds to JSON read output (checked on
/// its own in `json_reads_carry_stale_possible_and_server_takes_a_list`).
fn normalize(s: &str) -> String {
    let mut s = s
        .replace(",\"stale_possible\":false", "")
        .replace("\"stale_possible\":false,", "");
    for key in ["elapsed=", "\"elapsed_ms\":"] {
        let mut out = String::with_capacity(s.len());
        let mut rest = s.as_str();
        while let Some(i) = rest.find(key) {
            out.push_str(&rest[..i + key.len()]);
            out.push('N');
            rest = rest[i + key.len()..].trim_start_matches(|c: char| c.is_ascii_digit());
        }
        out.push_str(rest);
        s = out;
    }
    s
}

/// A running `memory-graph serve` on a free port (`--listen 127.0.0.1:0`;
/// the bound address is read from its "listening on" line).
struct Server {
    child: Child,
    addr: String,
    db: PathBuf,
    /// The `listening on ...` start line.
    start_line: String,
    /// Every later stdout line of the server (the reader thread keeps
    /// draining the pipe so the server never blocks on, or fails, a print).
    lines: std::sync::mpsc::Receiver<String>,
}

impl Server {
    fn start(db: &Path) -> Server {
        Self::start_env(db, &[])
    }

    fn start_env(db: &Path, env: &[(&str, &str)]) -> Server {
        Self::start_with(db, env, &[])
    }

    fn start_with(db: &Path, env: &[(&str, &str)], extra: &[&str]) -> Server {
        let mut c = cmd();
        c.envs(env.iter().copied())
            .args(["serve", "--db"])
            .arg(db)
            .args(extra);
        Self::spawn(c, db)
    }

    /// `c` (a `serve` command with its target flags: `--db <db>`, or
    /// `--data-dir ...` whose store is `db`), listening on a free port.
    fn spawn(mut c: Command, db: &Path) -> Server {
        c.arg("--listen").arg("127.0.0.1:0");
        let mut s = start_serve(c, StartOptions::default());
        Server {
            child: s.child,
            addr: s.addr,
            db: db.to_path_buf(),
            start_line: s.start_lines.pop().expect("the listening line"),
            lines: s.stdout,
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// `Admin.Shutdown`, then wait for the process to exit.
    fn shutdown(mut self) {
        let s = graph_client::RemoteStore::connect(graph_client::ClientConfig::new(&self.addr))
            .expect("connect for shutdown");
        s.admin_shutdown(Duration::from_secs(10))
            .expect("Admin.Shutdown");
        drop(s);
        self.wait_exit();
    }

    fn wait_exit(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(st) = self.child.try_wait().unwrap() {
                assert!(st.success(), "serve exited with {st:?}");
                return;
            }
            assert!(Instant::now() < deadline, "serve did not stop");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn lock_path(&self) -> PathBuf {
        let mut p = self.db.as_os_str().to_owned();
        p.push(".LOCK");
        PathBuf::from(p)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// The read commands compared between targets, as argument lists (the
/// target flags are added by the caller).
fn queries() -> Vec<Vec<&'static str>> {
    vec![
        vec!["describe"],
        vec!["describe", "--json"],
        vec!["search", "Subscribe"],
        vec!["search", "Subscribe", "--json"],
        vec!["search", "return", "--grain", "method", "--limit", "50"],
        vec!["search", "string", "--grain", "file", "--json"],
        vec![
            "search", "Handle", "--grain", "class", "--offset", "3", "--limit", "7",
        ],
        vec!["search", "//", "--kind", "comment", "--grain", "repo"],
        vec!["symbols", "*", "--limit", "300"],
        vec!["symbols", "Get*", "--json"],
        vec![
            "symbols",
            "*",
            "--kind",
            "method",
            "--language",
            "csharp",
            "--offset",
            "10",
            "--limit",
            "25",
        ],
        vec!["export"],
    ]
}

/// Run every query against `target` (`["--db", path]` or `["--server",
/// addr]`), returning the normalised outputs.
fn answers(target: &[&str]) -> Vec<String> {
    queries()
        .iter()
        .map(|q| {
            let mut a: Vec<&str> = target.to_vec();
            a.extend(q);
            normalize(&ok(&a))
        })
        .collect()
}

fn index_corpus(target: &[&str]) -> Vec<String> {
    let root = corpus();
    corpus_repos()
        .iter()
        .map(|repo| {
            let dir = root.join(repo);
            let dir = dir.to_str().unwrap();
            let mut a: Vec<&str> = target.to_vec();
            a.extend([
                "index",
                "--org",
                "corpus",
                "--repo",
                repo,
                "--no-progress",
                dir,
            ]);
            normalize(&ok(&a))
        })
        .collect()
}

fn assert_same(what: &str, a: &[String], b: &[String]) {
    assert_eq!(a.len(), b.len(), "{what}: different number of answers");
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        assert!(
            x == y,
            "{what}: answer {i} differs\n--- first ---\n{}\n--- second ---\n{}",
            x.chars().take(3000).collect::<String>(),
            y.chars().take(3000).collect::<String>()
        );
    }
}

/// The corpus through a server answers what an embedded run answers; the
/// served file reopened embedded after a graceful shutdown answers the
/// same again, and the LOCK sidecar is gone.
#[test]
fn served_corpus_matches_embedded_and_survives_reopen() {
    let d = tempfile::tempdir().unwrap();
    let local = d.path().join("local.redb");
    let served = d.path().join("served.redb");
    let local_s = local.to_str().unwrap();
    let served_s = served.to_str().unwrap();

    let local_index = index_corpus(&["--db", local_s]);
    let local_answers = answers(&["--db", local_s]);
    // The comparison is only worth something if the answers are not empty.
    assert!(
        local_answers[0].contains("corpus/anyhow"),
        "{}",
        local_answers[0]
    );
    assert!(local_answers.iter().all(|a| !a.trim().is_empty()));

    let server = Server::start(&served);
    assert!(server.lock_path().is_file(), "serve writes <db>.LOCK");
    let addr = server.addr.clone();
    let remote_index = index_corpus(&["--server", &addr]);
    let remote_answers = answers(&["--server", &addr]);
    // Linearizable reads answer the same on a single node.
    let lin = answers(&["--server", &addr, "--read", "linearizable"]);
    assert_same(
        "index output (embedded vs --server)",
        &local_index,
        &remote_index,
    );
    assert_same(
        "queries (embedded vs --server)",
        &local_answers,
        &remote_answers,
    );
    assert_same("queries (local vs linearizable)", &remote_answers, &lin);
    // A re-run is all unchanged through the server too.
    let again = ok(&[
        "--server",
        &addr,
        "index",
        "--org",
        "corpus",
        "--repo",
        "anyhow",
        "--no-progress",
        corpus().join("anyhow").to_str().unwrap(),
    ]);
    assert!(again.contains("unchanged="), "{again}");

    let lock = server.lock_path();
    server.shutdown();
    assert!(
        !lock.exists(),
        "a graceful shutdown removes the LOCK sidecar"
    );

    let reopened = answers(&["--db", served_s]);
    assert_same(
        "queries (--server vs reopened embedded)",
        &remote_answers,
        &reopened,
    );
}

/// A second process reads while an index run is writing; every read
/// succeeds and the final state is complete.
#[test]
fn reads_are_served_during_an_index_run() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let server = Server::start(&db);
    let addr = server.addr.clone();
    let root = corpus();
    let mut writer = cmd()
        .args([
            "--server",
            &addr,
            "index",
            "--org",
            "corpus",
            "--repo",
            "all",
            "--no-progress",
        ])
        .arg(&root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reads = 0;
    loop {
        let done = writer.try_wait().unwrap().is_some();
        let o = run(&["--server", &addr, "describe", "--json"]);
        assert!(o.status.success(), "read during index: {}", stderr(&o));
        let v: serde_json::Value = serde_json::from_str(&stdout(&o)).unwrap();
        assert!(v["repos"].is_array());
        reads += 1;
        if done {
            break;
        }
    }
    let out = writer.wait_with_output().unwrap();
    assert!(out.status.success(), "index: {}", stderr(&out));
    assert!(reads >= 1);
    let files: u64 = serde_json::from_str::<serde_json::Value>(&stdout(&out))
        .ok()
        .and_then(|v| v["files"].as_u64())
        .unwrap_or_else(|| {
            let s = stdout(&out);
            s.split("files=")
                .nth(1)
                .and_then(|r| r.split_whitespace().next())
                .and_then(|n| n.parse().ok())
                .unwrap()
        });
    let desc: serde_json::Value =
        serde_json::from_str(&ok(&["--server", &addr, "describe", "--json"])).unwrap();
    assert_eq!(desc["repos"][0]["files"].as_u64(), Some(files));
    server.shutdown();
}

/// `--db` with a server (flag or env) is an error naming both; `--read`
/// needs a server; the embedded-only flags are refused with a server.
/// None of this needs a server to be running.
#[test]
fn target_selection_errors() {
    let o = run(&["--db", "x.redb", "--server", "127.0.0.1:1", "describe"]);
    assert_eq!(o.status.code(), Some(1));
    let e = stderr(&o);
    assert!(
        e.contains("--db `x.redb`") && e.contains("--server 127.0.0.1:1"),
        "{e}"
    );

    let o = cmd()
        .env("MEMORY_GRAPH_SERVER", "127.0.0.1:2")
        .args(["--db", "x.redb", "describe"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1));
    let e = stderr(&o);
    assert!(
        e.contains("--db `x.redb`") && e.contains("MEMORY_GRAPH_SERVER=127.0.0.1:2"),
        "{e}"
    );

    let o = run(&["--read", "linearizable", "describe"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        stderr(&o).contains("--read applies only with --server"),
        "{}",
        stderr(&o)
    );

    let o = run(&["--server", "127.0.0.1:1", "--chunk-bytes", "5", "describe"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        stderr(&o).contains("--chunk-bytes does not apply with --server")
            && stderr(&o).contains("8 MiB"),
        "{}",
        stderr(&o)
    );
    let d = tempfile::tempdir().unwrap();
    let o = run(&[
        "--server",
        "127.0.0.1:1",
        "--cache-bytes",
        "5",
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        d.path().to_str().unwrap(),
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        stderr(&o).contains("pass it to `memory-graph serve`"),
        "{}",
        stderr(&o)
    );

    // `health` with no server asks the default 127.0.0.1:7000 (the image's
    // HEALTHCHECK, ADR 0016 D9); `cluster` needs a server.
    let o = run(&["health"]);
    assert!(
        o.status.success() || stderr(&o).contains("127.0.0.1:7000"),
        "{}",
        stderr(&o)
    );
    let o = run(&["cluster", "status"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        stderr(&o).contains("cluster needs --server"),
        "{}",
        stderr(&o)
    );
    // `serve` takes --db, not --server.
    let o = run(&["--server", "127.0.0.1:1", "serve"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("serve takes --db"), "{}", stderr(&o));
}

/// `health` exits 1 before the server is up and 0 once it serves (and
/// `--ready` once a leader is known); `cluster leader` names node 1;
/// `cluster status --json` and `sysinfo --server` describe the node.
#[test]
fn health_cluster_and_sysinfo() {
    // A port nothing listens on: bind, note, release.
    let free = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().to_string()
    };
    let o = run(&["--server", &free, "health"]);
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    assert_eq!(stdout(&o).trim(), "NOT_SERVING");

    let d = tempfile::tempdir().unwrap();
    let server = Server::start(&d.path().join("g.redb"));
    let addr = server.addr.clone();
    assert_eq!(ok(&["--server", &addr, "health"]).trim(), "SERVING");
    // The ready service follows the leader, which a single node elects at
    // once; allow it a moment.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let o = run(&["--server", &addr, "health", "--ready"]);
        if o.status.success() {
            break;
        }
        assert!(Instant::now() < deadline, "never ready: {}", stdout(&o));
        std::thread::sleep(Duration::from_millis(100));
    }
    let leader = ok(&["--server", &addr, "cluster", "leader"]);
    assert_eq!(leader.trim(), format!("1 {addr}"));
    let st: serde_json::Value =
        serde_json::from_str(&ok(&["--server", &addr, "cluster", "status", "--json"])).unwrap();
    assert_eq!(st["node_id"], 1);
    assert_eq!(st["leader_id"], 1);
    assert_eq!(st["state"], "Leader");
    let text = ok(&["--server", &addr, "sysinfo"]);
    assert!(
        text.starts_with(&format!("server {addr} node 1 (leader: 1)\n")),
        "{text}"
    );
    assert!(text.contains("cpus:"), "{text}");
    let j: serde_json::Value =
        serde_json::from_str(&ok(&["--server", &addr, "sysinfo", "--json"])).unwrap();
    assert_eq!(j["node_id"], 1);
    assert!(j["report"].is_object() && j["report"].get("text").is_none());
    // vacuum through the server, with the server's own compact.
    // #349: the server estimates and decides; this small store is not worth
    // it by the default threshold, a forced one runs, and a threshold of 0
    // the client sends runs too.
    let v = ok(&["--server", &addr, "vacuum", "--compact"]);
    assert!(
        v.contains("vacuum: removed")
            && v.contains("compact: skipped, estimated reclaim ")
            && v.contains("below the 15% threshold")
            && !v.contains(" bytes -> "),
        "{v}"
    );
    let v = ok(&["--server", &addr, "vacuum", "--compact", "--force-compact"]);
    assert!(
        v.contains("compact: running, ") && v.contains(", forced") && v.contains(" bytes -> "),
        "{v}"
    );
    let v = ok(&[
        "--server",
        &addr,
        "vacuum",
        "--compact",
        "--compact-min-reclaim",
        "0",
    ]);
    assert!(
        v.contains("at least the 0% threshold") && v.contains(" bytes -> "),
        "{v}"
    );
    server.shutdown();
    let o = run(&["--server", &addr, "health"]);
    assert_eq!(o.status.code(), Some(1), "after shutdown: {}", stdout(&o));
}

/// Issue #338: `serve --snapshot-log-percent` reaches the server. With a
/// 16K `--snapshot-log-bytes` floor, a ~64 KB index is past the floor:
/// `--snapshot-log-percent 0` (the fixed trigger) builds a snapshot, and
/// 100 (the whole store file, which holds more than its log) does not.
#[test]
fn snapshot_log_percent_reaches_the_server() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let mut text = String::new();
    let mut n = 0;
    while text.len() < 64 << 10 {
        text.push_str(&format!("fn f{n}() -> u32 {{ {n} }}\n"));
        n += 1;
    }
    std::fs::write(src.join("big.rs"), text).unwrap();
    let status = |addr: &str| -> serde_json::Value {
        serde_json::from_str(&ok(&["--server", addr, "cluster", "status", "--json"])).unwrap()
    };
    for (percent, builds) in [("0", true), ("100", false)] {
        let db = d.path().join(format!("g{percent}.redb"));
        let server = Server::start_with(
            &db,
            &[],
            &[
                "--snapshot-log-entries",
                "1000000",
                "--snapshot-log-bytes",
                "16K",
                "--snapshot-log-percent",
                percent,
            ],
        );
        let addr = server.addr.clone();
        ok(&[
            "--server",
            &addr,
            "index",
            "--org",
            "o",
            "--repo",
            "r",
            src.to_str().unwrap(),
        ]);
        // Long enough for the policy to see the write and read the store
        // size (it reads it at most once a second).
        let deadline = Instant::now() + Duration::from_secs(if builds { 30 } else { 3 });
        let mut st = status(&addr);
        while st["snapshot_index"] == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            st = status(&addr);
        }
        if builds {
            assert_ne!(st["snapshot_index"], 0, "percent {percent}: {st}");
        } else {
            assert_eq!(st["snapshot_index"], 0, "percent {percent}: {st}");
        }
        server.shutdown();
    }
}

/// Issue #338: `--snapshot-log-percent` alone, or the config key
/// `snapshot-log-percent` alone (no other Raft option), reaches the
/// server: its policy logs the percentage in effect at start (the default
/// when neither is given: 0 for a `--db` server making reference
/// snapshots, ADR 0014; 10 with `--snapshot-mode copy`).
#[test]
fn snapshot_log_percent_alone_reaches_the_server() {
    let d = tempfile::tempdir().unwrap();
    let toml = d.path().join("serve.toml");
    std::fs::write(&toml, "snapshot-log-percent = 37\n").unwrap();
    let toml = toml.to_str().unwrap().to_string();
    let cases: [(&[&str], u64); 4] = [
        (&[], 0),
        (&["--snapshot-mode", "copy"], 10),
        (&["--snapshot-log-percent", "0"], 0),
        (&["--config", &toml], 37),
    ];
    for (i, (extra, want)) in cases.into_iter().enumerate() {
        let db = d.path().join(format!("p{i}.redb"));
        let mut c = cmd();
        c.args(["serve", "--db"]).arg(&db).args(extra).args([
            "--log-format",
            "json",
            "--listen",
            "127.0.0.1:0",
        ]);
        let s = start_serve(
            c,
            StartOptions {
                echo_stderr: false,
                ..StartOptions::default()
            },
        );
        let log = s.stderr;
        let server = Server {
            child: s.child,
            addr: s.addr,
            db: db.clone(),
            start_line: s.start_lines.last().cloned().unwrap_or_default(),
            lines: s.stdout,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        let line = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let l = log
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("{extra:?}: no snapshot policy line"));
            if l.contains("snapshot policy: a snapshot is built") {
                break l;
            }
        };
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["percent"], want, "{extra:?}: {line}");
        server.shutdown();
    }
}

/// `delete` (issue #323) through `--server`: dry run, refusal without
/// --yes, a repo, then the org with the server's own compact; the other
/// org stays.
#[test]
fn delete_over_server() {
    let d = tempfile::tempdir().unwrap();
    let server = Server::start(&d.path().join("g.redb"));
    let addr = server.addr.clone();
    for (org, repo) in [("acme", "a"), ("acme", "b"), ("keep", "a")] {
        let src = d.path().join(format!("{org}-{repo}"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("lib.rs"), format!("fn {org}_{repo}() {{}}\n")).unwrap();
        ok(&[
            "--server",
            &addr,
            "index",
            "--org",
            org,
            "--repo",
            repo,
            src.to_str().unwrap(),
        ]);
    }
    let repos = || -> Vec<String> {
        let v: serde_json::Value =
            serde_json::from_str(&ok(&["--server", &addr, "describe", "--json"])).unwrap();
        v["repos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                format!(
                    "{}/{}",
                    r["org"].as_str().unwrap(),
                    r["repo"].as_str().unwrap()
                )
            })
            .collect()
    };
    assert_eq!(repos(), ["acme/a", "acme/b", "keep/a"]);
    let o = run(&["--server", &addr, "delete", "--org", "acme"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("without --yes"), "{}", stderr(&o));
    let dry = ok(&["--server", &addr, "delete", "--org", "acme", "--dry-run"]);
    assert!(
        dry.contains("would delete org acme: 2 repos (a, b), 2 files, 2 symbols"),
        "{dry}"
    );
    assert_eq!(repos(), ["acme/a", "acme/b", "keep/a"]);
    let out = ok(&[
        "--server", &addr, "delete", "--org", "acme", "--repo", "a", "--yes",
    ]);
    assert!(
        out.contains("deleted acme/a: 1 repos (a), 1 files"),
        "{out}"
    );
    assert_eq!(repos(), ["acme/b", "keep/a"]);
    let out = ok(&[
        "--server",
        &addr,
        "delete",
        "--org",
        "acme",
        "--yes",
        "--compact",
        "--json",
    ]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["deleted"]["repos"], serde_json::json!(["b"]));
    assert_eq!(v["deleted"]["org_removed"], true);
    assert!(v["compact"]["after_bytes"].is_u64(), "{out}");
    // #349: a tiny store; the server skipped the compact by the default
    // threshold and says so, with its estimate.
    assert_eq!(v["compact"]["skipped"], true, "{out}");
    assert_eq!(v["compact"]["min_reclaim_percent"], 15, "{out}");
    assert!(v["compact"]["live_bytes"].as_u64().unwrap() > 0, "{out}");
    assert_eq!(repos(), ["keep/a"]);
    let sym = ok(&["--server", &addr, "symbols", "*", "--json"]);
    assert!(!sym.contains("acme") && sym.contains("keep_a"), "{sym}");
    let out = ok(&["--server", &addr, "delete", "--org", "acme", "--yes"]);
    assert!(out.contains("nothing to delete"), "{out}");
    server.shutdown();
}

/// ADR 0015 with `--server`: `index --revision` is recorded with the
/// server's extractors hash (the one `cluster status` reports, which an
/// embedded `--db` run of this binary records too); `describe --json`
/// shows both; the record survives `cluster snapshot --out` and a restore
/// from it; `delete` removes it.
#[test]
fn index_revision_over_server() {
    let d = tempfile::tempdir().unwrap();
    let server = Server::start(&d.path().join("g.redb"));
    let addr = server.addr.clone();
    let src = d.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("lib.rs"), "fn a() {}\n").unwrap();
    let s = src.to_str().unwrap();
    ok(&[
        "--server",
        &addr,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        "--revision",
        "abc123",
        s,
    ]);
    let repo = |target: &[&str]| -> serde_json::Value {
        let mut a = target.to_vec();
        a.extend(["describe", "--json"]);
        let v: serde_json::Value = serde_json::from_str(&ok(&a)).unwrap();
        v["repos"][0].clone()
    };
    let st: serde_json::Value =
        serde_json::from_str(&ok(&["--server", &addr, "cluster", "status", "--json"])).unwrap();
    let hash = st["extractors_hash"].as_str().unwrap().to_string();
    let r = repo(&["--server", &addr]);
    assert_eq!(r["indexed_revision"], "abc123", "{r}");
    assert_eq!(r["indexed_extractors_hash"], hash.as_str(), "{r}");
    assert_eq!(r["open_batch"], false);
    // D5: the embedded run records the same hash as the server.
    let local = d.path().join("local.redb");
    let local = local.to_str().unwrap();
    ok(&[
        "--db",
        local,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        "--revision",
        "abc123",
        s,
    ]);
    assert_eq!(
        repo(&["--db", local])["indexed_extractors_hash"],
        hash.as_str()
    );
    // A snapshot carries it, and a store restored from it answers it.
    let snap = d.path().join("snap.redb");
    ok(&[
        "--server",
        &addr,
        "cluster",
        "snapshot",
        "--out",
        snap.to_str().unwrap(),
    ]);
    assert_eq!(
        repo(&["--db", snap.to_str().unwrap()])["indexed_revision"],
        "abc123"
    );
    let restored = d.path().join("restored");
    let rs = {
        let mut c = cmd();
        c.args(["serve", "--data-dir"])
            .arg(&restored)
            .args(["--node-id", "1", "--bootstrap", "--restore"])
            .arg(&snap);
        Server::spawn(c, &restored.join("graph.redb"))
    };
    let r = repo(&["--server", &rs.addr]);
    assert_eq!(r["indexed_revision"], "abc123", "after restore: {r}");
    rs.shutdown();
    // Delete removes it: a re-created repo starts with no revision.
    ok(&[
        "--server", &addr, "delete", "--org", "o", "--repo", "r", "--yes",
    ]);
    ok(&["--server", &addr, "index", "--org", "o", "--repo", "r", s]);
    let r = repo(&["--server", &addr]);
    assert!(r.get("indexed_revision").is_none(), "{r}");
    assert_eq!(r["indexed_extractors_hash"], hash.as_str());
    server.shutdown();
}

/// `serve --worker-threads 2` (issue #205) starts and serves writes and
/// reads; the env var works too; 0 is refused before anything opens.
#[test]
fn worker_threads_caps_the_pool_and_refuses_zero() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let src = d.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("a.rs"),
        "fn alpha() {}
",
    )
    .unwrap();
    let server = Server::start_with(&db, &[], &["--worker-threads", "2"]);
    assert!(
        server.start_line.contains(", 2 worker threads)"),
        "{}",
        server.start_line
    );
    let addr = server.addr.clone();
    assert_eq!(ok(&["--server", &addr, "health"]).trim(), "SERVING");
    ok(&[
        "--server",
        &addr,
        "index",
        src.to_str().unwrap(),
        "--org",
        "o",
        "--repo",
        "r",
    ]);
    let hits = ok(&["--server", &addr, "search", "alpha"]);
    assert!(hits.contains("alpha"), "{hits}");
    server.shutdown();

    // The environment variable sets it as well.
    let server = Server::start_with(&db, &[("MEMORY_GRAPH_WORKER_THREADS", "1")], &[]);
    assert!(
        server.start_line.contains(", 1 worker threads)"),
        "{}",
        server.start_line
    );
    let hits = ok(&["--server", &server.addr, "search", "alpha"]);
    assert!(hits.contains("alpha"), "{hits}");
    server.shutdown();

    // Precedence: flag > MEMORY_GRAPH_WORKER_THREADS > config file >
    // TOKIO_WORKER_THREADS > one per CPU.
    let toml = d.path().join("serve.toml");
    std::fs::write(
        &toml,
        "worker-threads = 3
",
    )
    .unwrap();
    let toml = toml.to_str().unwrap();
    for (env, extra, want) in [
        (vec![], vec!["--config", toml], 3),
        (
            vec![("MEMORY_GRAPH_WORKER_THREADS", "1")],
            vec!["--config", toml],
            1,
        ),
        (
            vec![("MEMORY_GRAPH_WORKER_THREADS", "1")],
            vec!["--config", toml, "--worker-threads", "2"],
            2,
        ),
        (vec![("TOKIO_WORKER_THREADS", "3")], vec![], 3),
        (
            vec![("TOKIO_WORKER_THREADS", "0")],
            vec!["--worker-threads", "2"],
            2,
        ),
        (
            vec![("TOKIO_WORKER_THREADS", "1")],
            vec!["--config", toml],
            3,
        ),
    ] {
        let server = Server::start_with(&db, &env, &extra);
        assert!(
            server
                .start_line
                .contains(&format!(", {want} worker threads)")),
            "{env:?} {extra:?}: {}",
            server.start_line
        );
        server.shutdown();
    }

    // Refused with exit 2 before anything opens: 0, over the 1024 cap
    // (99999999 once reached a 42 GB working set), and a bad
    // TOKIO_WORKER_THREADS (tokio itself would panic). Each run has a
    // deadline, so a regression that lets one through fails, not hangs.
    for (env, args, names, why) in [
        (
            None,
            vec!["--worker-threads", "0"],
            "--worker-threads",
            "at least 1",
        ),
        (
            None,
            vec!["--worker-threads", "99999999"],
            "--worker-threads",
            "at most 1024",
        ),
        (
            Some(("MEMORY_GRAPH_WORKER_THREADS", "0")),
            vec![],
            "--worker-threads",
            "at least 1",
        ),
        (
            Some(("TOKIO_WORKER_THREADS", "0")),
            vec![],
            "TOKIO_WORKER_THREADS",
            "at least 1",
        ),
        (
            Some(("TOKIO_WORKER_THREADS", "100000")),
            vec![],
            "TOKIO_WORKER_THREADS",
            "at most 1024",
        ),
        (
            Some(("TOKIO_WORKER_THREADS", "many")),
            vec![],
            "TOKIO_WORKER_THREADS",
            "not a thread count",
        ),
    ] {
        let mut c = cmd();
        if let Some((k, v)) = env {
            c.env(k, v);
        }
        c.arg("serve")
            .args(args)
            .args(["--db"])
            .arg(d.path().join("never.redb"))
            .args(["--listen", "127.0.0.1:0"]);
        let o = output_within(c, Duration::from_secs(60));
        let e = stderr(&o);
        assert_eq!(o.status.code(), Some(2), "{env:?}: {e}");
        assert!(e.contains(names) && e.contains(why), "{env:?}: {e}");
        assert!(!d.path().join("never.redb").exists());
    }
}

/// Issue #339: `serve --snapshot-stall-warn` reaches the server, which logs
/// the threshold it uses at start (the default 10m, a given value, 0: off).
#[test]
fn snapshot_stall_warn_reaches_the_server() {
    let d = tempfile::tempdir().unwrap();
    for (i, (args, want)) in [
        (&[][..], "snapshot_stall_warn_s=600"),
        (
            &["--snapshot-stall-warn", "7m"][..],
            "snapshot_stall_warn_s=420",
        ),
        (
            &["--snapshot-stall-warn", "0"][..],
            "snapshot_stall_warn_s=0",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut c = cmd();
        c.args(["serve", "--db"])
            .arg(d.path().join(format!("g{i}.redb")))
            .args(args)
            .args(["--listen", "127.0.0.1:0"]);
        let mut s = start_serve(c, StartOptions::default());
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut seen = Vec::new();
        let found = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match s.stderr.recv_timeout(left) {
                Ok(l) if l.contains("snapshot_stall_warn_s=") => break Some(l),
                Ok(l) => seen.push(l),
                Err(_) => break None,
            }
        };
        let _ = s.child.kill();
        let _ = s.child.wait();
        let line = found.unwrap_or_else(|| panic!("{args:?}: no threshold line in {seen:#?}"));
        assert!(
            line.split_whitespace().any(|w| w == want),
            "{args:?}: {line}"
        );
    }
}

/// Run `c` to completion, but kill it and fail if it is still running
/// after `limit` (a server that should have refused to start).
fn output_within(mut c: Command, limit: Duration) -> Output {
    let mut child = c
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let drain = |r: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = drain(child.stdout.take().map(|r| Box::new(r) as _));
    let err = drain(child.stderr.take().map(|r| Box::new(r) as _));
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("still running after {limit:?}; killed");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    Output {
        status,
        stdout: out.join().unwrap(),
        stderr: err.join().unwrap(),
    }
}

/// An embedded open of a served file waits a little, then names the
/// server's pid and address; a second `serve` on the file says the same.
#[test]
fn locked_file_names_the_server() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let server = Server::start(&db);
    let db_s = db.to_str().unwrap();
    let t0 = Instant::now();
    let o = run(&["--db", db_s, "describe"]);
    assert_eq!(o.status.code(), Some(1));
    // MEMORY_GRAPH_LOCK_WAIT_MS=300: it retried, then gave up.
    assert!(t0.elapsed() >= Duration::from_millis(250));
    let e = stderr(&o);
    let want = format!(
        "is locked by pid {} (memory-graph serve on {}); use --server {} or stop it",
        server.pid(),
        server.addr,
        server.addr
    );
    assert!(e.contains(&want), "{e}\nwanted: {want}");

    let o = run(&["serve", "--db", db_s, "--listen", "127.0.0.1:0"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains(&want), "{}", stderr(&o));
    server.shutdown();
    // Free again: the embedded open works.
    ok(&["--db", db_s, "describe"]);
}

/// SIGTERM stops the server gracefully too: exit 0, LOCK sidecar gone.
#[cfg(unix)]
#[test]
fn sigterm_shuts_down_gracefully() {
    let d = tempfile::tempdir().unwrap();
    let mut server = Server::start(&d.path().join("g.redb"));
    let lock = server.lock_path();
    assert!(lock.is_file());
    let st = Command::new("kill")
        .args(["-TERM", &server.pid().to_string()])
        .status()
        .unwrap();
    assert!(st.success());
    server.wait_exit();
    assert!(!lock.exists(), "SIGTERM removes the LOCK sidecar");
}

/// Exit codes 3, 4 and 5 through the real binary, against an in-process
/// server whose test hooks withhold the leader or answer `Hello` with a
/// foreign protocol version.
#[test]
fn exit_codes_3_4_5_end_to_end() {
    use graph_server::testing::TestServer;
    let d = tempfile::tempdir().unwrap();
    let no_leader = TestServer::start_with(&d.path().join("a.redb"), vec![], |c| {
        c.testing.withhold_leader = true;
    });
    let addr = no_leader.endpoint();
    // 3: `cluster leader` finds none.
    let o = run(&["--server", &addr, "cluster", "leader"]);
    assert_eq!(o.status.code(), Some(3), "{}", stderr(&o));
    // 4: a write gets no leader within its deadline.
    let src = d.path().join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a.txt"), "alpha beta").unwrap();
    let t0 = Instant::now();
    let o = run(&[
        "--server",
        &addr,
        "--write-deadline",
        "500ms",
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        "--no-progress",
        src.to_str().unwrap(),
    ]);
    assert_eq!(o.status.code(), Some(4), "{}", stderr(&o));
    assert!(
        t0.elapsed() >= Duration::from_millis(500),
        "it retried until its --write-deadline first"
    );
    assert!(
        stderr(&o).contains(&format!("server {addr}")),
        "{}",
        stderr(&o)
    );
    // Reads still work without a leader (LOCAL).
    ok(&["--server", &addr, "describe"]);
    drop(no_leader);

    // 5: the server speaks another protocol version.
    let foreign = TestServer::start_with(&d.path().join("b.redb"), vec![], |c| {
        c.testing.hello_protocol_version = Some(99);
    });
    let o = run(&["--server", &foreign.endpoint(), "describe"]);
    assert_eq!(o.status.code(), Some(5), "{}", stderr(&o));
    assert!(stderr(&o).contains("protocol version 99"), "{}", stderr(&o));
}

/// Story 67 (#115): a write the server refuses with `RESOURCE_EXHAUSTED`
/// because its apply met a full disk exits 1 with a message that says the
/// disk is full; the server keeps running, and once space is freed the
/// same command succeeds.
#[test]
fn disk_full_on_the_server_exits_1_and_says_so() {
    use graph_server::testing::TestServer;
    let d = tempfile::tempdir().unwrap();
    let server = TestServer::start(&d.path().join("g.redb"), vec![]);
    let addr = server.endpoint();
    let src = d.path().join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a.txt"), "alpha beta").unwrap();
    let index = [
        "--server",
        &addr,
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        "--no-progress",
        src.to_str().unwrap(),
    ];
    let stall = server.running().unwrap().raft.disk_stall.clone();
    stall.fail_apply(true);
    let o = run(&index);
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    assert!(stderr(&o).contains("disk full"), "{}", stderr(&o));
    // Still serving reads.
    ok(&["--server", &addr, "describe"]);
    stall.fail_apply(false);
    // The node's own retry notices the space within its backoff.
    let deadline = Instant::now() + Duration::from_secs(30);
    while stall.current().is_some() {
        assert!(Instant::now() < deadline, "the stall did not clear");
        std::thread::sleep(Duration::from_millis(20));
    }
    ok(&index);
    assert!(server.is_running());
}

/// The server dies in the middle of an index run: the client does not
/// call that a protocol error (exit 5); it retries the write until its
/// deadline and then fails naming the server and the lost connection.
///
/// Deterministic: the server's test hook
/// (`MEMORY_GRAPH_TESTING_STALL_WRITES_AFTER=0`) parks every write
/// proposal, so the run's `Index` call is in flight and can never finish;
/// the test waits for the server's "writes stalled" line, then kills it.
#[test]
fn server_killed_mid_index_is_a_lost_connection_not_a_protocol_error() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a.txt"), "alpha beta").unwrap();
    std::fs::write(src.join("b.rs"), "fn b() {}").unwrap();
    let mut server = Server::start_env(
        &d.path().join("g.redb"),
        &[("MEMORY_GRAPH_TESTING_STALL_WRITES_AFTER", "0")],
    );
    let addr = server.addr.clone();
    let writer = cmd()
        .args([
            "--server",
            &addr,
            "--write-deadline",
            "500ms",
            "index",
            "--org",
            "o",
            "--repo",
            "r",
            "--no-progress",
        ])
        .arg(&src)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let line = server
        .lines
        .recv_timeout(Duration::from_secs(60))
        .expect("the server reached its write stall");
    assert!(line.contains("writes stalled after 0"), "{line}");
    // Only this test's own child process.
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let t0 = Instant::now();
    let out = writer.wait_with_output().unwrap();
    let code = out.status.code();
    let err = stderr(&out);
    assert_ne!(code, Some(5), "not a protocol error: {err}");
    assert_ne!(code, Some(0), "the run cannot have succeeded: {err}");
    assert!(
        err.contains(&format!("server {addr}")) && err.contains("connection lost"),
        "the message names the server and the lost connection: {err}"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(8),
        "--write-deadline 500ms bounds the retries"
    );
}

/// Stage D (ADR 0004 D8): `--json` read output over a server carries
/// `stale_possible` (false on a single node, which always leads), an
/// embedded run's does not; `--server` and `MEMORY_GRAPH_SERVER` take a
/// comma-separated list and skip a dead endpoint.
#[test]
fn json_reads_carry_stale_possible_and_server_takes_a_list() {
    let d = tempfile::tempdir().unwrap();
    let embedded = d.path().join("e.redb");
    let src = d.path().join("a.rs");
    std::fs::write(&src, "fn a() {}\n").unwrap();
    let src = src.to_str().unwrap();
    let e = embedded.to_str().unwrap();
    ok(&["--db", e, "index-file", "--org", "o", "--repo", "r", src]);
    for q in [
        vec!["describe", "--json"],
        vec!["search", "a", "--json"],
        vec!["symbols", "a", "--json"],
    ] {
        let mut a = vec!["--db", e];
        a.extend(&q);
        let j: serde_json::Value = serde_json::from_str(&ok(&a)).unwrap();
        assert!(j.get("stale_possible").is_none(), "embedded {q:?}: {j}");
    }
    let server = Server::start(&d.path().join("s.redb"));
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().to_string()
    };
    let list = format!("{dead}, {}", server.addr);
    ok(&[
        "--server",
        &list,
        "index-file",
        "--org",
        "o",
        "--repo",
        "r",
        src,
    ]);
    for q in [
        vec!["describe", "--json"],
        vec!["search", "a", "--json"],
        vec!["symbols", "a", "--json"],
    ] {
        let mut a = vec!["--server", list.as_str()];
        a.extend(&q);
        let j: serde_json::Value = serde_json::from_str(&ok(&a)).unwrap();
        assert_eq!(j["stale_possible"], false, "server {q:?}: {j}");
    }
    let o = cmd()
        .env("MEMORY_GRAPH_SERVER", &list)
        .args(["describe", "--json", "--read", "linearizable"])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    let j: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(j["repos"][0]["repo"], "r");
    assert_eq!(j["stale_possible"], false);
    let o = run(&["--server", " , ", "describe"]);
    assert!(!o.status.success());
    server.shutdown();
}

/// Stage D review (QA 2): a linearizable read that finds no leader fails
/// with exit code 4, bounded by `--read-deadline`, and explains itself as a
/// read (never the write's "not acknowledged ... rerunning it is safe");
/// a local read on the same node still answers, flagged `stale_possible`.
/// Deterministic: the server's test hook
/// (`MEMORY_GRAPH_TESTING_WITHHOLD_LEADER`) makes it know no leader.
#[test]
fn leaderless_linearizable_read_is_a_bounded_read_failure() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let src = d.path().join("a.rs");
    std::fs::write(&src, "fn a() {}\n").unwrap();
    let db_s = db.to_str().unwrap();
    ok(&[
        "--db",
        db_s,
        "index-file",
        "--org",
        "o",
        "--repo",
        "r",
        src.to_str().unwrap(),
    ]);
    let server = Server::start_env(&db, &[("MEMORY_GRAPH_TESTING_WITHHOLD_LEADER", "1")]);
    let t0 = Instant::now();
    let o = run(&[
        "--server",
        &server.addr,
        "--read",
        "linearizable",
        "--read-deadline",
        "300ms",
        "describe",
    ]);
    let took = t0.elapsed();
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(4), "{err}");
    assert!(
        err.contains("linearizable read found no leader") && err.contains("--read-deadline"),
        "{err}"
    );
    assert!(
        !err.contains("not acknowledged"),
        "a read, not a write: {err}"
    );
    assert!(
        took < Duration::from_secs(4),
        "--read-deadline 300ms bounds the read (default 5 s): {took:?}"
    );
    // The same bound from the environment.
    let o = cmd()
        .env("MEMORY_GRAPH_READ_DEADLINE", "300ms")
        .args([
            "--server",
            &server.addr,
            "--read",
            "linearizable",
            "describe",
        ])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(4), "{}", stderr(&o));
    let j: serde_json::Value =
        serde_json::from_str(&ok(&["--server", &server.addr, "describe", "--json"])).unwrap();
    assert_eq!(j["repos"][0]["repo"], "r");
    assert_eq!(j["stale_possible"], true, "no leader known: {j}");
    server.shutdown();
}

/// Idle wakeups of a served node (issue #205): an idle `serve` must not
/// wake on its own more than a few times a second. On Docker Desktop for
/// macOS every wakeup costs a VM exit, billed to the VM rather than the
/// container, so the wakeup rate is the number to guard, not CPU time.
///
/// A wakeup is a context switch, voluntary or not, of any of the server's
/// threads (`/proc/<pid>/task/*/status`), the same count
/// `scripts/idle-cpu.sh` reports for a container. See
/// `docs/spikes/idle-cpu.md` for the measurements behind the limits.
#[cfg(target_os = "linux")]
mod idle {
    use super::*;
    use std::collections::HashMap;

    /// How long a fresh server is left to settle (election, readiness,
    /// first metrics) before the window starts.
    const SETTLE: Duration = Duration::from_secs(2);
    /// The measured window.
    const WINDOW: Duration = Duration::from_secs(10);
    /// How often `/proc` is sampled within the window. Reading `/proc`
    /// does not wake the server; sampling often only keeps the switches of
    /// a thread that exits mid-window (a tokio blocking-pool thread, say)
    /// from being lost.
    const SAMPLE: Duration = Duration::from_millis(200);

    /// Voluntary plus nonvoluntary context switches of each live thread of
    /// `pid`, by thread id.
    fn switches(pid: u32) -> HashMap<u64, u64> {
        let mut m = HashMap::new();
        let Ok(dir) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            return m;
        };
        for e in dir.flatten() {
            let Ok(tid) = e.file_name().to_string_lossy().parse::<u64>() else {
                continue;
            };
            // The thread may have exited since the listing.
            let Ok(status) = std::fs::read_to_string(e.path().join("status")) else {
                continue;
            };
            let n = status
                .lines()
                .filter_map(|l| {
                    l.strip_prefix("voluntary_ctxt_switches:")
                        .or_else(|| l.strip_prefix("nonvoluntary_ctxt_switches:"))
                })
                .filter_map(|v| v.trim().parse::<u64>().ok())
                .sum();
            m.insert(tid, n);
        }
        m
    }

    /// Wakeups per second of `pid` over [`WINDOW`], and the most threads
    /// seen. A thread already there at the start counts from its first
    /// sample, one born in the window counts in full, and one that exits
    /// counts up to its last sample.
    fn wakeups_per_s(pid: u32) -> (f64, usize) {
        let first = switches(pid);
        let mut last = first.clone();
        let mut threads = first.len();
        let start = Instant::now();
        while start.elapsed() < WINDOW {
            std::thread::sleep(SAMPLE);
            let now = switches(pid);
            threads = threads.max(now.len());
            last.extend(now);
        }
        let secs = start.elapsed().as_secs_f64();
        let total: u64 = last
            .iter()
            .map(|(tid, n)| n.saturating_sub(first.get(tid).copied().unwrap_or(0)))
            .sum();
        (total as f64 / secs, threads)
    }

    fn check(what: &str, server: Server, max_per_s: f64) {
        std::thread::sleep(SETTLE);
        let (rate, threads) = wakeups_per_s(server.pid());
        println!(
            "idle {what}: {rate:.1} wakeups/s over {}s, {threads} threads (limit {max_per_s})",
            WINDOW.as_secs()
        );
        assert!(
            rate < max_per_s,
            "idle {what} woke {rate:.1} times/s ({threads} threads), limit {max_per_s} (issue #205)"
        );
        server.shutdown();
    }

    /// `serve --db`. Measured in Docker on 32 vCPUs (60 s windows): about
    /// 40 wakeups/s before issue #205 (a 75 ms Raft tick fanned out to the
    /// readiness and snapshot-policy loops on every tick), 2.9/s after,
    /// all of it openraft's tick timer (every 750 ms with the 500 ms
    /// heartbeat). This test measured 3.0/s, and 50.5/s on the code before
    /// the fix (Linux container, same machine). The rate is timer-driven:
    /// it held at 2.9-3.0/s across runs, under a CPU-starved `--cpus=2`
    /// with hogs, and beside the rest of this binary. 5/s keeps 1.7x of
    /// room yet fails each partial revert measured in review: ticks never
    /// suspended (5.6/s), event-driven loops reverted (6.9/s), both (6.7/s),
    /// a 50 ms heartbeat (26/s).
    ///
    /// Since issue #226 openraft's tick loop parks while ticks are off
    /// (the patched openraft in the workspace `Cargo.toml`), so that last
    /// timer is gone too: this test measures 0.0/s (and the image 0.1/s,
    /// its 30 s HEALTHCHECK). The limit is now 1/s. openraft 0.9.25's
    /// polling tick loop alone fails it (3.0/s), and so should each partial
    /// revert above. Measured on the patched openraft in review (#324),
    /// `--db` / `--data-dir`:
    /// - ticks never suspended: 4.3 / 8.2
    /// - readiness re-check timer re-armed on a leader: 2.2 / 2.2
    /// - snapshot policy back on its 1 s timer: 2.2 / 2.1
    /// - both timers: 3.4 / 3.6
    ///
    /// An unconditional `set_service_status` and a 50 ms heartbeat now cost
    /// nothing at idle: with ticks parked, nothing runs either.
    #[test]
    fn idle_serve_db_barely_wakes() {
        let d = tempfile::tempdir().unwrap();
        let server = Server::start(&d.path().join("g.redb"));
        check("serve --db", server, 1.0);
    }

    /// `serve --data-dir --bootstrap`, one node. Measured as above: 8.3/s
    /// before issue #205, 5.5/s after (the cluster's 250 ms heartbeat makes
    /// the tick timer wake every 375 ms); this test measured 5.7/s, and
    /// 10.6/s before the fix. It held at 5.2-5.8/s under the same loads
    /// as above, so 8/s (1.45x of room) fails ticks never suspended
    /// (11.0/s) and both S1 and S2 reverted (11.4/s); the event-driven loops
    /// alone (8.8/s) sit just over it.
    ///
    /// Since issue #226 (openraft's tick loop parks while ticks are off)
    /// this measures 0.0/s, so the limit is 1/s, which also fails openraft
    /// 0.9.25's polling tick loop (5.7/s).
    #[test]
    fn idle_serve_data_dir_barely_wakes() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("node");
        let mut c = cmd();
        c.arg("serve")
            .arg("--data-dir")
            .arg(&dir)
            .args(["--bootstrap", "--node-id", "1"])
            // The test machine's free space is not what is being tested.
            .args(["--min-free-disk", "1"]);
        let server = Server::spawn(c, &dir.join("graph.redb"));
        check("serve --data-dir", server, 1.0);
    }

    /// Voter ids of the cluster as `server` reports them.
    fn voters(server: &str) -> Vec<u64> {
        let o = run(&["--server", server, "cluster", "members", "--json"]);
        if !o.status.success() {
            return Vec::new();
        }
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap_or_default();
        let mut ids: Vec<u64> = v["members"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|m| m["role"] == "voter")
                    .filter_map(|m| m["node_id"].as_u64())
                    .collect()
            })
            .unwrap_or_default();
        ids.sort_unstable();
        ids
    }

    fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(120);
        while !f() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Issue #325: a node that grew to two voters and shrank back to a
    /// sole voter gets back to (near) 0 wakeups/s, like one that has
    /// always been alone. A stale `TickHold`, or a loop left on a timer
    /// by the membership change, would show up only here. Ticks
    /// suspending is read from node 1's own debug log (`raft ticks`,
    /// `suspended: true`), the line `TickControl` prints on each change.
    #[test]
    fn idle_after_shrinking_back_to_a_sole_voter_barely_wakes() {
        let d = tempfile::tempdir().unwrap();
        let dir1 = d.path().join("n1");
        let mut c = cmd();
        c.arg("serve")
            .arg("--data-dir")
            .arg(&dir1)
            .args(["--bootstrap", "--node-id", "1", "--min-free-disk", "1"])
            .args(["--log-format", "json"])
            .args(["--log-level", "info,graph_server::raft::node=debug"])
            .arg("--listen")
            .arg("127.0.0.1:0");
        let s = start_serve(
            c,
            StartOptions {
                echo_stderr: false,
                ..StartOptions::default()
            },
        );
        let log = s.stderr;
        let n1 = Server {
            child: s.child,
            addr: s.addr,
            db: dir1.join("graph.redb"),
            start_line: s.start_lines.last().cloned().unwrap_or_default(),
            lines: s.stdout,
        };
        let suspended = |l: &str| l.contains("raft ticks") && l.contains("\"suspended\":true");

        let dir2 = d.path().join("n2");
        let mut c = cmd();
        c.arg("serve")
            .arg("--data-dir")
            .arg(&dir2)
            .args(["--join", &n1.addr, "--auto-promote", "--node-id", "2"])
            .args(["--min-free-disk", "1"]);
        let n2 = Server::spawn(c, &dir2.join("graph.redb"));
        wait_for("node 2 to become a voter", || voters(&n1.addr) == [1, 2]);
        // Drop every line up to the growth; the suspension looked for is
        // the one after the shrink.
        while log.try_recv().is_ok() {}

        let o = run(&[
            "--server",
            &n1.addr,
            "--write-deadline",
            "60s",
            "cluster",
            "remove",
            "2",
        ]);
        assert!(o.status.success(), "cluster remove 2: {}", stderr(&o));
        wait_for("node 1 to be the sole voter", || voters(&n1.addr) == [1]);
        n2.shutdown();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match log.recv_timeout(left) {
                Ok(l) if suspended(&l) => break,
                Ok(_) => {}
                Err(e) => panic!("node 1 never suspended its ticks after the shrink: {e:?}"),
            }
        }
        // The reader thread keeps draining node 1's stderr meanwhile.
        check("serve --data-dir after a shrink", n1, 1.0);
        drop(log);
    }
}

/// ADR 0011 D3 / story 68: `--read-deadline` travels to the server as the
/// request's deadline, so an infix scan that cannot finish in it fails
/// (exit 1) and prints no rows, never a partial page. Without the small
/// deadline the same query answers.
#[test]
fn a_small_read_deadline_stops_an_infix_query_with_no_rows() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let db_s = db.to_str().unwrap();
    for repo in corpus_repos() {
        let dir = corpus().join(&repo);
        ok(&[
            "--db",
            db_s,
            "index",
            "--org",
            "o",
            "--repo",
            &repo,
            dir.to_str().unwrap(),
        ]);
    }
    let server = Server::start(&db);
    let all = ok(&["--server", &server.addr, "symbols", "*er*", "--limit", "5"]);
    assert_eq!(all.lines().count(), 5, "{all}");
    let o = run(&[
        "--server",
        &server.addr,
        "--read-deadline",
        "1ms",
        "symbols",
        "*er*",
    ]);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(1), "{err}");
    assert!(stdout(&o).is_empty(), "no partial rows: {}", stdout(&o));
    // With 1 ms the client's own timeout can fire before the server's typed
    // `DeadlineExceeded` (at 95% of it) arrives; either way it is an error.
    let lower = err.to_ascii_lowercase();
    assert!(
        lower.contains("deadline") || lower.contains("timeout expired"),
        "{err}"
    );
}

/// Issue #338 with ADR 0014: a `--db` server making reference snapshots
/// defaults `--snapshot-log-percent` to 0 (builds are free there, so
/// scaling the byte trigger with the store would only grow the log); an
/// explicit flag wins; copy mode keeps the default of 10. Read from the
/// `snapshot policy` start-up line.
#[test]
fn reference_mode_defaults_snapshot_log_percent_to_0() {
    for (extra, mode, percent) in [
        (&[][..], "reference", 0u64),
        (&["--snapshot-log-percent", "5"][..], "reference", 5),
        (&["--snapshot-mode", "copy"][..], "copy", 10),
    ] {
        let d = tempfile::tempdir().unwrap();
        let mut c = cmd();
        c.arg("serve")
            .arg("--db")
            .arg(d.path().join("g.redb"))
            .args(["--log-format", "json", "--listen", "127.0.0.1:0"])
            .args(extra);
        let mut s = start_serve(
            c,
            StartOptions {
                echo_stderr: false,
                ..StartOptions::default()
            },
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        let line = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let l = s
                .stderr
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("{extra:?}: no `snapshot policy` line"));
            if l.contains("\"snapshot policy\"") {
                break l;
            }
        };
        assert!(
            line.contains(&format!("\"snapshot_log_percent\":{percent}"))
                && line.contains(&format!("\"mode\":\"{mode}\"")),
            "{extra:?}: {line}"
        );
        let _ = s.child.kill();
        let _ = s.child.wait();
    }
}

/// ADR 0014 (the owner's condition for accepting it): a server making
/// reference snapshots warns once at start-up about the risks; more
/// strongly when it has no backup location; a copy server does not.
#[test]
fn reference_mode_warns_about_its_risks_at_start() {
    let d = tempfile::tempdir().unwrap();
    let backups = d.path().join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    let url = format!("file://{}", backups.display()).replace('\\', "/");
    let with_backup: Vec<&str> = vec!["--backup-url", &url, "--backup-on", "none"];
    // (extra flags, the warning's marker, whether a warning is expected)
    let cases: [(&[&str], &str, bool); 3] = [
        (&[], "reference snapshots WITHOUT ANY BACKUP LOCATION", true),
        (
            &with_backup,
            "reference snapshots: no independent local copy",
            true,
        ),
        (&["--snapshot-mode", "copy"], "reference snapshots", false),
    ];
    for (i, (extra, marker, expected)) in cases.into_iter().enumerate() {
        let mut c = cmd();
        c.arg("serve")
            .arg("--db")
            .arg(d.path().join(format!("w{i}.redb")))
            .args(["--log-format", "json", "--listen", "127.0.0.1:0"])
            .args(extra);
        let mut s = start_serve(
            c,
            StartOptions {
                echo_stderr: false,
                ..StartOptions::default()
            },
        );
        // Every start-up line (they come before `listening on`), and a
        // moment for the pipe to deliver them.
        let mut lines = Vec::new();
        while let Ok(l) = s.stderr.recv_timeout(Duration::from_millis(1500)) {
            lines.push(l);
        }
        let _ = s.child.kill();
        let _ = s.child.wait();
        let warns: Vec<&String> = lines
            .iter()
            .filter(|l| l.contains("reference snapshots"))
            .collect();
        if expected {
            assert_eq!(warns.len(), 1, "{extra:?}: once: {lines:#?}");
            let w = warns[0];
            assert!(
                w.contains(marker)
                    && w.contains("\"level\":\"WARN\"")
                    && w.contains("\"log_keep_entries\":0")
                    && w.contains(&format!("\"backup_configured\":{}", !extra.is_empty()))
                    && w.contains("--snapshot-mode copy")
                    && !w.contains("--log-keep-entries")
                    && !w.contains("backup_on")
                    && !w.contains(&url)
                    && !w.contains(&backups.display().to_string()),
                "{extra:?}: {w}"
            );
        } else {
            assert!(
                warns.is_empty(),
                "{extra:?}: no warning in copy mode: {warns:#?}"
            );
        }
    }
}

/// Issue #443: the real `memory-graph serve` whose Raft core stops on an
/// error (the test-only `MEMORY_GRAPH_TESTING_FAIL_BEFORE_APPLY` failpoint
/// fails an apply with an I/O error) does not linger answering SERVING: it
/// reports NOT_SERVING, shuts down and exits with code 1, naming the cause.
#[test]
fn serve_exits_1_when_its_raft_core_stops() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let mut c = cmd();
    c.env("MEMORY_GRAPH_TESTING_FAIL_BEFORE_APPLY", "6")
        .args(["serve", "--db"])
        .arg(&db)
        .arg("--listen")
        .arg("127.0.0.1:0");
    // Kill the server if an assertion fails first: a leaked child would
    // hold the test's output pipes open.
    struct Kill(common::readiness::ServeProcess);
    impl Drop for Kill {
        fn drop(&mut self) {
            if matches!(self.0.child.try_wait(), Ok(None)) {
                let _ = self.0.child.kill();
                let _ = self.0.child.wait();
            }
        }
    }
    let mut guard = Kill(start_serve(c, StartOptions::default()));
    let s = &mut guard.0;
    let addr = s.addr.clone();
    let mut failed = false;
    for i in 0..10 {
        let f = d.path().join(format!("f{i}.rs"));
        std::fs::write(&f, format!("fn f{i}() {{}}\n")).unwrap();
        let o = run(&[
            "--server",
            &addr,
            "--write-deadline",
            "2s",
            "index-file",
            "--org",
            "o",
            "--repo",
            "r",
            f.to_str().unwrap(),
        ]);
        if !o.status.success() {
            failed = true;
            break;
        }
    }
    assert!(failed, "the failpoint fired");
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(st) = s.child.try_wait().unwrap() {
            break st;
        }
        assert!(Instant::now() < deadline, "serve is still running");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(1), "{status:?}");
    // Every stderr line, up to the end of the pipe.
    let mut lines = Vec::new();
    while let Ok(l) = s.stderr.recv_timeout(Duration::from_secs(10)) {
        lines.push(l);
    }
    let err = lines.join("\n");
    assert!(err.contains("the Raft core stopped"), "{err}");
    assert!(err.contains("failpoint"), "{err}");
    assert!(
        err.contains("test-only fault injection is on (MEMORY_GRAPH_TESTING_FAIL_BEFORE_APPLY)"),
        "{err}"
    );
}
