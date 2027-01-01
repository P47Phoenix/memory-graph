//! Three real `memory-graph serve --data-dir` processes form a cluster
//! through the CLI (ADR 0004 stages B and C, epic stories 21 and 22):
//!
//! * node 1 `--bootstrap`, nodes 2 and 3 `--join <node 1> --standby`
//!   (learners), made voters with `cluster add-learner` (idempotent for a
//!   learner already there) and `cluster promote`;
//! * the vendored corpus indexed through node 1 with `--server`, and node 3
//!   (a follower, local reads) answering byte for byte what an embedded run
//!   answers;
//! * the leader stopped with `Admin.Shutdown`: a survivor reports a new
//!   leader through `cluster leader`, a write through it succeeds, and the
//!   old leader restarted from its data directory (no flags) catches up and
//!   answers the same;
//! * on unix, the new leader stopped with SIGTERM: it exits cleanly and the
//!   last two nodes elect a leader again;
//! * MCP (`serve --mcp-listen`) on a follower answers with the replicated
//!   data and keeps answering, `stale_possible: true`, after the leader is
//!   killed (ADR 0005 test plan item 5, epic story 34).
//!
//! Every wait polls a condition with a hard deadline and says what it was
//! waiting for; nothing sleeps and hopes.
mod common;

use common::readiness::{ready_timeout, start_serve, try_start_serve, StartOptions};
use graph_server::services::admin::QUORUM_REFUSAL;
use graph_server::testing::mcp_http::{http, McpHttpClient};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_memory-graph");

/// Hard limit for every wait (an election, a catch-up, a process exit).
const WAIT: Duration = Duration::from_secs(90);

/// Raft timing for the test cluster: short enough that an election after
/// the leader stops takes about a second, long enough that a busy CI
/// machine does not call spurious ones (they would be harmless anyway).
const RAFT_TIMING: [&str; 6] = [
    "--heartbeat-interval",
    "100",
    "--election-timeout-min",
    "500",
    "--election-timeout-max",
    "1000",
];

fn corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/corpus")
}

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

fn cmd() -> Command {
    let mut c = Command::new(BIN);
    c.env_remove("MEMORY_GRAPH_SERVER")
        .env_remove("MEMORY_GRAPH_READ")
        .env_remove("MEMORY_GRAPH_WRITE_DEADLINE")
        .env_remove("MEMORY_GRAPH_TESTING_STALL_WRITES_AFTER")
        .env_remove("MEMORY_GRAPH_TESTING_PAUSE_INSTALL_AT")
        .env("MEMORY_GRAPH_LOCK_WAIT_MS", "300");
    c
}

fn run(args: &[&str]) -> Output {
    cmd().args(args).output().unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn ok(args: &[&str]) -> String {
    let o = run(args);
    assert!(
        o.status.success(),
        "{args:?} failed ({:?}):\n{}{}",
        o.status.code(),
        text(&o.stdout),
        text(&o.stderr)
    );
    text(&o.stdout)
}

/// Drop what differs between two runs of the same work: elapsed times.
fn normalize(s: &str) -> String {
    // A server's JSON reads carry `stale_possible` (ADR 0004 D8), which
    // depends on each node's view of the leader, not on the data compared.
    let mut s = s.to_string();
    for v in ["false", "true"] {
        s = s
            .replace(&format!(",\"stale_possible\":{v}"), "")
            .replace(&format!("\"stale_possible\":{v},"), "");
    }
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

/// Poll `probe` until it returns `Some`, failing with `what` after [`WAIT`].
fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(v) = probe() {
            return v;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {WAIT:?} waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// One `memory-graph serve --data-dir` process.
struct Node {
    id: u64,
    dir: PathBuf,
    child: Option<Child>,
    addr: String,
    /// The MCP endpoint, when started with `--mcp-listen`.
    mcp: Option<SocketAddr>,
    /// The metrics endpoint, when started with `--metrics-listen`.
    metrics: Option<SocketAddr>,
}

impl Node {
    /// Start node `id` on `listen` with `extra` flags; returns once it
    /// printed its listening line.
    fn start(id: u64, dir: &Path, listen: &str, extra: &[&str]) -> Node {
        Self::start_env(Some(id), dir, listen, extra, &[])
    }

    /// [`start`](Self::start) with environment variables, and without
    /// `--node-id` when `id` is `None` (a joiner the leader numbers; `id`
    /// is then 0 here, ask [`status`](Self::status)).
    fn start_env(
        id: Option<u64>,
        dir: &Path,
        listen: &str,
        extra: &[&str],
        env: &[(&str, &str)],
    ) -> Node {
        let mut c = cmd();
        c.arg("serve").arg("--data-dir").arg(dir);
        if let Some(id) = id {
            c.args(["--node-id", &id.to_string()]);
        }
        c.args(["--listen", listen])
            .args(RAFT_TIMING)
            // The test machine's free space is not what is being tested.
            .args(["--min-free-disk", "1"])
            .args(extra);
        for (k, v) in env {
            c.env(k, v);
        }
        let started = start_serve(c, StartOptions::default());
        let (child, addr, mcp, metrics) =
            (started.child, started.addr, started.mcp, started.metrics);
        Node {
            id: id.unwrap_or(0),
            dir: dir.to_path_buf(),
            child: Some(child),
            addr,
            mcp,
            metrics,
        }
    }

    /// Kill the process outright (no shutdown, no flush): a crash.
    fn kill(&mut self) {
        let mut c = self.child.take().expect("running");
        c.kill().unwrap();
        c.wait().unwrap();
    }

    /// Restart from the data directory with no init flag (a plain
    /// restart), on the same address: the advertised address is part of
    /// the node's identity (`node.json`) and the peers' membership.
    fn restart(&mut self, extra: &[&str]) {
        assert!(self.child.is_none(), "node {} is still running", self.id);
        // The port was just released; a platform may hold it briefly.
        let listen = self.addr.clone();
        // One deadline for every attempt together: each gets what is left.
        let deadline = Instant::now() + ready_timeout();
        loop {
            let mut c = cmd();
            c.arg("serve")
                .arg("--data-dir")
                .arg(&self.dir)
                .args(["--listen", &listen])
                .args(RAFT_TIMING)
                .args(["--min-free-disk", "1"])
                .args(extra);
            let options = StartOptions {
                timeout: deadline.saturating_duration_since(Instant::now()),
                ..StartOptions::default()
            };
            match try_start_serve(c, options) {
                Ok(started) => {
                    self.child = Some(started.child);
                    return;
                }
                Err(failure) => {
                    let err = failure.stderr_text();
                    assert!(
                        Instant::now() < deadline
                            && (err.contains("in use") || err.contains("10048")),
                        "node {} did not restart on {listen}: {failure}",
                        self.id
                    );
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }

    /// `Admin.Shutdown`, then wait for a clean exit.
    fn shutdown(&mut self) {
        let s = graph_client::RemoteStore::connect(graph_client::ClientConfig::new(&self.addr))
            .expect("connect for shutdown");
        s.admin_shutdown(Duration::from_secs(10))
            .expect("Admin.Shutdown");
        drop(s);
        self.wait_exit();
    }

    fn wait_exit(&mut self) {
        let mut child = self.child.take().expect("running");
        let id = self.id;
        let st = wait_for(&format!("node {id} to exit"), || child.try_wait().unwrap());
        assert!(st.success(), "node {id} exited with {st:?}");
    }

    fn server(&self) -> [&str; 2] {
        ["--server", &self.addr]
    }

    /// `cluster status --json`, or `None` while the node does not answer.
    fn status(&self) -> Option<serde_json::Value> {
        let o = run(&["--server", &self.addr, "cluster", "status", "--json"]);
        if !o.status.success() {
            return None;
        }
        serde_json::from_slice(&o.stdout).ok()
    }

    fn applied(&self) -> u64 {
        self.status()
            .and_then(|s| s["applied_index"].as_u64())
            .unwrap_or(0)
    }

    /// `cluster leader` on this node: `Some(id)` once one is known.
    fn leader(&self) -> Option<u64> {
        let o = run(&["--server", &self.addr, "cluster", "leader", "--json"]);
        if !o.status.success() {
            return None;
        }
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).ok()?;
        v["leader_id"].as_u64()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            if matches!(c.try_wait(), Ok(None)) {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

/// The queries compared between an embedded run and a follower.
fn queries() -> Vec<Vec<&'static str>> {
    vec![
        vec!["describe"],
        vec!["describe", "--json"],
        vec!["search", "Subscribe", "--json"],
        vec!["search", "return", "--grain", "method", "--limit", "50"],
        vec!["search", "string", "--grain", "file", "--json"],
        vec!["symbols", "*", "--limit", "300"],
        vec!["symbols", "Get*", "--json"],
        vec!["export"],
    ]
}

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
            let mut a: Vec<&str> = target.to_vec();
            a.extend([
                "index",
                "--org",
                "corpus",
                "--repo",
                repo,
                "--no-progress",
                dir.to_str().unwrap(),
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

/// Wait until `node` has applied at least `index`.
fn wait_applied(node: &Node, index: u64) {
    wait_for(
        &format!("node {} to apply log index {index}", node.id),
        || (node.applied() >= index).then_some(()),
    );
}

/// The leader's committed index right now.
fn committed(leader: &Node) -> u64 {
    leader.status().expect("leader status")["committed_index"]
        .as_u64()
        .unwrap()
}

#[test]
fn three_processes_form_replicate_fail_over_and_catch_up() {
    let t0 = Instant::now();
    let d = tempfile::tempdir().unwrap();
    let local = d.path().join("local.redb");
    let local_s = local.to_str().unwrap();
    let local_index = index_corpus(&["--db", local_s]);
    let local_answers = answers(&["--db", local_s]);
    assert!(
        local_answers[0].contains("corpus/anyhow"),
        "{}",
        local_answers[0]
    );

    let dir = |i: u64| d.path().join(format!("n{i}"));
    let mut n1 = Node::start(1, &dir(1), "127.0.0.1:0", &["--bootstrap"]);
    wait_for("node 1 to elect itself", || {
        (n1.leader() == Some(1)).then_some(())
    });
    let st = n1.status().unwrap();
    let cluster_id = st["cluster_id"].as_str().unwrap().to_string();
    assert!(!cluster_id.is_empty(), "{st}");
    assert_eq!(st["role"], "leader", "{st}");
    let n2 = Node::start(
        2,
        &dir(2),
        "127.0.0.1:0",
        &["--join", &n1.addr, "--standby"],
    );
    let n3 = Node::start(
        3,
        &dir(3),
        "127.0.0.1:0",
        &["--join", &n1.addr, "--standby"],
    );
    // A joined standby is a learner of the cluster.
    assert_eq!(
        n2.status().unwrap()["cluster_id"].as_str(),
        Some(cluster_id.as_str())
    );

    // Make them voters through the membership commands.
    for n in [&n2, &n3] {
        let id = n.id.to_string();
        let added = ok(&["--server", &n1.addr, "cluster", "add-learner", &id, &n.addr]);
        assert!(added.contains("added as a learner"), "{added}");
        let promoted = ok(&["--server", &n1.addr, "cluster", "promote", &id]);
        assert!(promoted.contains("is now a voter"), "{promoted}");
    }
    let st = n1.status().unwrap();
    let voters: Vec<u64> = st["members"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "voter")
        .map(|m| m["node_id"].as_u64().unwrap())
        .collect();
    assert_eq!(voters, [1, 2, 3], "{st}");
    // Text status names every member and, on the leader, their lag.
    let text_status = ok(&["--server", &n1.addr, "cluster", "status"]);
    for n in [&n1, &n2, &n3] {
        assert!(text_status.contains(&n.addr), "{text_status}");
    }
    assert!(text_status.contains("lag"), "{text_status}");

    // Index through node 1, read from node 3 (a follower, local reads).
    let remote_index = index_corpus(&n1.server());
    assert_same(
        "index output (embedded vs node 1)",
        &local_index,
        &remote_index,
    );
    let target = committed(&n1);
    wait_applied(&n3, target);
    let st3 = n3.status().unwrap();
    assert_eq!(st3["role"], "follower", "{st3}");
    assert_eq!(
        st3["cluster_id"].as_str(),
        Some(cluster_id.as_str()),
        "{st3}"
    );
    assert_same(
        "queries (embedded vs follower node 3)",
        &local_answers,
        &answers(&n3.server()),
    );
    eprintln!("cluster formed and corpus replicated at {:?}", t0.elapsed());

    // Stop the leader; a survivor names a new one.
    n1.shutdown();
    let new_leader = wait_for("a new leader among nodes 2 and 3", || {
        n2.leader().filter(|&l| l == 2 || l == 3)
    });
    assert_eq!(
        wait_for("node 3 to agree on the leader", || n3.leader()),
        new_leader
    );
    let leader_out = ok(&["--server", &n3.addr, "cluster", "leader"]);
    let (l, other) = if new_leader == 2 {
        (&n2, &n3)
    } else {
        (&n3, &n2)
    };
    assert!(
        leader_out.starts_with(&format!("{new_leader} {}", l.addr)),
        "{leader_out}"
    );

    // Write through the new leader, then read it from the other survivor.
    let extra = d.path().join("extra");
    std::fs::create_dir_all(&extra).unwrap();
    std::fs::write(
        extra.join("after_failover.rs"),
        "pub fn written_after_failover() -> u32 { 7 }\n",
    )
    .unwrap();
    let extra_s = extra.to_str().unwrap();
    let index_extra = |target: &[&str]| {
        let mut a = target.to_vec();
        a.extend([
            "index",
            "--org",
            "corpus",
            "--repo",
            "extra",
            "--no-progress",
            extra_s,
        ]);
        normalize(&ok(&a))
    };
    assert_eq!(index_extra(&l.server()), index_extra(&["--db", local_s]));
    let target = committed(l);
    wait_applied(other, target);
    let hit = ok(&["--server", &other.addr, "search", "written_after_failover"]);
    assert!(hit.contains("after_failover.rs"), "{hit}");

    // The old leader restarts (no flags) and catches up.
    n1.restart(&[]);
    wait_applied(&n1, target);
    let st1 = wait_for("node 1 to rejoin as a follower", || {
        n1.status().filter(|s| s["role"] == "follower")
    });
    assert_eq!(
        st1["cluster_id"].as_str(),
        Some(cluster_id.as_str()),
        "{st1}"
    );
    let local_answers = answers(&["--db", local_s]);
    assert_same(
        "queries (embedded vs restarted node 1)",
        &local_answers,
        &answers(&n1.server()),
    );
    // Node 3 already matched in full; node 2 by its catalog (kept short:
    // every query is a process start).
    assert_eq!(
        normalize(&ok(&["--server", &n2.addr, "describe", "--json"])),
        local_answers[1],
        "describe --json (embedded vs node 2)"
    );

    // unix: SIGTERM the current leader; it exits cleanly and the two
    // remaining nodes still form a majority and elect a leader.
    #[cfg(unix)]
    {
        let (mut stopped, rest) = if new_leader == 2 {
            (n2, [&n1, &n3])
        } else {
            (n3, [&n1, &n2])
        };
        let pid = stopped.child.as_ref().unwrap().id().to_string();
        let st = Command::new("kill").args(["-TERM", &pid]).status().unwrap();
        assert!(st.success(), "kill -TERM {pid}");
        stopped.wait_exit();
        let again = wait_for("a leader after SIGTERM", || {
            rest[0].leader().filter(|&l| l != stopped.id)
        });
        assert!(again == 1 || rest.iter().any(|n| n.id == again), "{again}");
    }
    eprintln!("cluster e2e done in {:?}", t0.elapsed());
}

/// Holds a stopped node's port and drops every connection to it. Without
/// it, an append sent to the dead node can still be connecting when the node
/// is back (Windows retries a refused connect for about 2 s), and hand it the
/// entry it should need a snapshot for.
struct Closed {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Closed {
    fn at(addr: &str) -> Self {
        let l = std::net::TcpListener::bind(addr).unwrap();
        l.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = std::sync::Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !stopped.load(std::sync::atomic::Ordering::Relaxed) {
                if l.accept().is_err() {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        });
        Closed {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Closed {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = self.thread.take().unwrap().join();
    }
}

/// Start a `serve` that stops for good at `step` of the snapshot install it
/// is sent (`MEMORY_GRAPH_TESTING_PAUSE_INSTALL_AT`), and kill it there. It
/// may get there before it prints its listening line, so this waits for the
/// pause alone.
fn kill_in_install(dir: &Path, listen: &str, step: &str, extra: &[&str]) {
    use std::io::{BufRead, BufReader};
    let mut c = cmd();
    c.arg("serve")
        .arg("--data-dir")
        .arg(dir)
        .args(["--listen", listen])
        .args(RAFT_TIMING)
        .args(["--min-free-disk", "1"])
        .args(extra)
        .env("MEMORY_GRAPH_TESTING_PAUSE_INSTALL_AT", step)
        .stdout(Stdio::piped());
    let mut child = c.spawn().unwrap();
    let out = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let paused = format!("snapshot install paused at {step}");
    let deadline = Instant::now() + WAIT;
    let reached = loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) if line.contains(&paused) => break true,
            Ok(_) => {}
            Err(_) => break false,
        }
    };
    if reached {
        // Not a wait for a condition: time for a purge that does not wait
        // for the install (#480) to reach the disk. It never hides a pass.
        std::thread::sleep(Duration::from_millis(300));
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    assert!(reached, "the install never paused at {step}");
}

/// Issue #480: a node killed at any step of a snapshot install starts again
/// with its usual command line and catches up: a follower, and a learner
/// that joins.
#[test]
fn a_node_killed_during_a_snapshot_install_starts_again() {
    const STEPS: [&str; 8] = [
        "receiving",
        "received",
        "handed-over",
        "staged",
        "swapped",
        "renamed",
        "promoted",
        "released",
    ];
    // Snapshots only on request, and nothing kept in the log below them.
    const PURGE: [&str; 2] = ["--log-keep-entries", "0"];
    let d = tempfile::tempdir().unwrap();
    let dir = |i: u64| d.path().join(format!("n{i}"));
    let n1 = Node::start(
        1,
        &dir(1),
        "127.0.0.1:0",
        &[&PURGE[..], &["--bootstrap"]].concat(),
    );
    wait_for("node 1 to elect itself", || {
        (n1.leader() == Some(1)).then_some(())
    });
    let join = [&PURGE[..], &["--join", &n1.addr, "--standby"]].concat();
    let n2 = Node::start(2, &dir(2), "127.0.0.1:0", &join);
    let mut n3 = Node::start(3, &dir(3), "127.0.0.1:0", &join);
    for n in [&n2, &n3] {
        ok(&[
            "--server",
            &n1.addr,
            "cluster",
            "promote",
            &n.id.to_string(),
        ]);
    }
    // One file more, and a snapshot of it on both running nodes, whichever
    // of them leads: a node without it can only be sent that snapshot.
    let src = d.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let write = |i: usize| -> u64 {
        std::fs::write(
            src.join(format!("f{i}.rs")),
            format!("fn step_{i}() {{}}\n"),
        )
        .unwrap();
        let src = src.to_str().unwrap();
        ok(&[
            "--server", &n1.addr, "index", "--org", "o", "--repo", "r", src,
        ]);
        let upto = committed(&n1);
        for n in [&n1, &n2] {
            wait_applied(n, upto);
            ok(&["--server", &n.addr, "cluster", "snapshot"]);
            wait_for(&format!("node {} to purge its log", n.id), || {
                (n.status()?["purged_index"].as_u64()? >= upto).then_some(())
            });
        }
        upto
    };
    let same = |n: &Node, i: usize, step: &str| {
        let q = ["symbols", "step_*", "--json"];
        let ask = |n: &Node| normalize(&ok(&[&["--server", &n.addr], &q[..]].concat()));
        let (got, want) = (ask(n), ask(&n1));
        assert!(want.contains(&format!("step_{i}")), "{want}");
        assert_eq!(got, want, "node {} after a kill at {step}", n.id);
    };
    write(0);
    wait_applied(&n3, committed(&n1));
    for (k, step) in STEPS.iter().enumerate() {
        let i = k + 1;
        n3.kill();
        let closed = Closed::at(&n3.addr);
        let upto = write(i);
        drop(closed);
        kill_in_install(&n3.dir, &n3.addr, step, &PURGE);
        n3.restart(&PURGE);
        wait_applied(&n3, upto);
        same(&n3, i, step);

        // A learner's first start, repeated with the same command line.
        let id = 10 + k as u64;
        let id_s = id.to_string();
        let port = graph_server::testing::DeadAddr::reserve();
        let addr = port.to_string();
        let first = [&join[..], &["--node-id", &id_s]].concat();
        // Only now: another process has to bind it.
        drop(port);
        kill_in_install(&dir(id), &addr, step, &first);
        let learner = Node::start(id, &dir(id), &addr, &join);
        wait_applied(&learner, upto);
        same(&learner, i, step);
        drop(learner);
        ok(&["--server", &n1.addr, "cluster", "remove", &id_s, "--force"]);
    }
}

/// `serve --data-dir` refusals that need no cluster: an empty directory
/// without `--bootstrap`, `--restore` without `--bootstrap`, a different
/// `--node-id` on restart.
#[test]
fn data_dir_refusals() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("n");
    let o = run(&[
        "serve",
        "--data-dir",
        dir.to_str().unwrap(),
        "--node-id",
        "1",
        "--listen",
        "127.0.0.1:0",
    ]);
    assert!(!o.status.success());
    let err = text(&o.stderr);
    assert!(
        err.contains("not initialized") && err.contains("--bootstrap"),
        "{err}"
    );

    let o = run(&["serve", "--data-dir", "x", "--restore", "snap.redb"]);
    assert!(!o.status.success());
    assert!(
        text(&o.stderr).contains("--bootstrap"),
        "{}",
        text(&o.stderr)
    );

    // --bootstrap names what to do with a data directory: without one it
    // is refused, not ignored.
    let o = run(&["--db", "a.redb", "serve", "--bootstrap"]);
    assert!(!o.status.success());
    assert!(
        text(&o.stderr).contains("--data-dir"),
        "{}",
        text(&o.stderr)
    );

    let o = run(&["--db", "a.redb", "serve", "--data-dir", "x"]);
    assert!(!o.status.success());
    assert!(text(&o.stderr).contains("exclusive"), "{}", text(&o.stderr));

    // Bootstrap once, stop, then a different --node-id is refused and the
    // same one (or none) restarts; --bootstrap again is a plain restart.
    let mut n = Node::start(1, &dir, "127.0.0.1:0", &["--bootstrap"]);
    wait_for("node 1 to elect itself", || {
        (n.leader() == Some(1)).then_some(())
    });
    let id = n.status().unwrap()["cluster_id"]
        .as_str()
        .unwrap()
        .to_string();
    n.shutdown();
    let o = run(&[
        "serve",
        "--data-dir",
        dir.to_str().unwrap(),
        "--node-id",
        "2",
        "--listen",
        &n.addr,
    ]);
    assert!(!o.status.success());
    let err = text(&o.stderr);
    assert!(
        err.contains("wrong node")
            && err.contains("belongs to node 1")
            && err.contains("--node-id 2"),
        "{err}"
    );
    n.restart(&["--bootstrap"]);
    wait_for("the restarted node to lead", || {
        (n.leader() == Some(1)).then_some(())
    });
    assert_eq!(
        n.status().unwrap()["cluster_id"].as_str(),
        Some(id.as_str()),
        "--bootstrap on an initialized directory keeps the cluster"
    );
    n.shutdown();
}

/// The voters `cluster members --json` on `n` lists (empty while it does
/// not answer).
fn voters(n: &Node) -> Vec<u64> {
    let o = run(&["--server", &n.addr, "cluster", "members", "--json"]);
    if !o.status.success() {
        return Vec::new();
    }
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap_or_default();
    v["members"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|m| m["role"] == "voter")
                .filter_map(|m| m["node_id"].as_u64())
                .collect()
        })
        .unwrap_or_default()
}

/// Run `cluster remove <args>` through `server` once, as a script would,
/// with a generous write deadline (a loaded runner). Right after a
/// leadership change (or one slow heartbeat) the leader has no matched
/// index, or a fresh RPC error, for a peer that is up, and its quorum guard
/// refuses; that refusal is transient (issue #225) and the CLI itself
/// retries it until the write deadline, so no retry loop is needed here.
fn remove(server: &str, args: &[&str]) -> Output {
    let mut a = vec![
        "--server",
        server,
        "--write-deadline",
        "60s",
        "cluster",
        "remove",
    ];
    a.extend(args);
    run(&a)
}

/// Run the CLI and wait at most [`WAIT`] for it to exit (a `serve` that
/// should have been refused must not hang the test); kills only the
/// process it spawned.
fn run_bounded(args: &[&str]) -> Output {
    let mut child = cmd()
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + WAIT;
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let o = child.wait_with_output().unwrap();
            panic!(
                "{args:?} did not exit within {WAIT:?}:\n{}{}",
                text(&o.stdout),
                text(&o.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The documented restore (docs/deploy/data-dir.md): `cluster snapshot
/// --out`, `serve --bootstrap --restore`, two nodes `--join`. Every node
/// answers as the source did, and so does the cluster without the node that
/// was restored.
#[test]
fn nodes_that_join_a_restored_one_have_its_data() {
    let d = tempfile::tempdir().unwrap();
    let dir = |n: &str| d.path().join(n);
    let src = dir("src");
    std::fs::create_dir_all(&src).unwrap();
    for i in 0..5 {
        std::fs::write(src.join(format!("f{i}.rs")), format!("fn old_{i}() {{}}\n")).unwrap();
    }
    let index = |n: &Node, repo: &str| {
        let mut a = n.server().to_vec();
        a.extend(["index", "--org", "o", "--repo", repo, "--no-progress"]);
        a.push(src.to_str().unwrap());
        ok(&a);
    };
    let describe = |n: &Node, read: &str| {
        let mut a = n.server().to_vec();
        a.extend(["--read", read, "describe", "--json"]);
        normalize(&ok(&a))
    };
    let first = Node::start(1, &dir("source"), "127.0.0.1:0", &["--bootstrap"]);
    index(&first, "old");
    let backup = dir("backup.redb");
    let backup = backup.to_str().unwrap();
    let mut snapshot = first.server().to_vec();
    snapshot.extend(["cluster", "snapshot", "--out", backup]);
    ok(&snapshot);
    let source = describe(&first, "local");
    drop(first);

    let flags = ["--bootstrap", "--restore", backup];
    let mut n1 = Node::start(1, &dir("n1"), "127.0.0.1:0", &flags);
    assert_eq!(describe(&n1, "local"), source);
    let addr = n1.addr.clone();
    let join = ["--join", addr.as_str(), "--auto-promote"];
    let n2 = Node::start(2, &dir("n2"), "127.0.0.1:0", &join);
    index(&n1, "new");
    let n3 = Node::start(3, &dir("n3"), "127.0.0.1:0", &join);
    for n in [&n1, &n2, &n3] {
        wait_for(&format!("node {} to list three voters", n.id), || {
            (voters(n) == [1, 2, 3]).then_some(())
        });
    }
    let want = describe(&n1, "local");
    assert!(
        want.contains("\"old\"") && want.contains("\"new\""),
        "{want}"
    );
    for n in [&n2, &n3] {
        wait_applied(n, committed(&n1));
        assert_eq!(describe(n, "local"), want, "node {}", n.id);
    }
    n1.kill();
    wait_for("a new leader", || {
        n2.leader().filter(|l| *l != 1).map(|_| ())
    });
    for n in [&n2, &n3] {
        assert_eq!(describe(n, "linearizable"), want, "node {}", n.id);
    }
}

/// Stage C through the CLI (epic story 22): nodes 2 and 3 `--join
/// --auto-promote` and become voters; `cluster members` from any node;
/// an index sent to a follower is forwarded and readable on the third
/// node; `cluster remove` refuses the leader and 3 -> 2 without `--force`
/// (exit 1, the reason on stderr); `cluster transfer-leader` moves
/// leadership; `--force` removes; a data directory of another cluster
/// joining exits with code 6.
#[test]
fn join_forward_remove_transfer_and_wrong_cluster() {
    let t0 = Instant::now();
    let d = tempfile::tempdir().unwrap();
    let dir = |i: u64| d.path().join(format!("n{i}"));
    let mut n1 = Node::start(1, &dir(1), "127.0.0.1:0", &["--bootstrap"]);
    wait_for("node 1 to elect itself", || {
        (n1.leader() == Some(1)).then_some(())
    });
    let n1_addr = n1.addr.clone();
    let join = ["--join", n1_addr.as_str(), "--auto-promote"];
    let n2 = Node::start(2, &dir(2), "127.0.0.1:0", &join);
    let n3 = Node::start(3, &dir(3), "127.0.0.1:0", &join);
    wait_for("nodes 2 and 3 to be auto-promoted", || {
        (voters(&n1) == [1, 2, 3]).then_some(())
    });
    // The joint change that adds node 3 commits with nodes 1 and 2 alone,
    // so node 3 may not hold the membership yet (its first appends can
    // still be in back-off): its `cluster members` would be empty. Wait
    // until every node lists the three voters (seen on CI, main 585bf4b).
    for n in [&n2, &n3] {
        wait_for(&format!("node {} to list three voters", n.id), || {
            (voters(n) == [1, 2, 3]).then_some(())
        });
    }
    let members = ok(&["--server", &n3.addr, "cluster", "members"]);
    for want in ["1 voter", "2 voter", "3 voter", "(leader)"] {
        assert!(members.contains(want), "{want}: {members}");
    }
    eprintln!("joined and promoted at {:?}", t0.elapsed());

    // Index through node 2 (a follower): forwarded to node 1.
    let src = d.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.rs"), "pub fn forwarded_marker() -> u8 { 1 }\n").unwrap();
    std::fs::write(src.join("b.rs"), "pub fn second() {}\n").unwrap();
    let index = |target: &[&str]| {
        let mut a = target.to_vec();
        a.extend([
            "index",
            "--org",
            "o",
            "--repo",
            "r",
            "--no-progress",
            src.to_str().unwrap(),
        ]);
        normalize(&ok(&a))
    };
    let local = d.path().join("local.redb");
    assert_eq!(
        index(&n2.server()),
        index(&["--db", local.to_str().unwrap()])
    );
    let st2 = n2.status().unwrap();
    assert!(
        st2["writes_forwarded_total"].as_u64().unwrap() >= 1,
        "{st2}"
    );
    wait_applied(&n3, committed(&n1));
    let hit = ok(&["--server", &n3.addr, "search", "forwarded_marker"]);
    assert!(hit.contains("a.rs"), "{hit}");
    // `index --json` says whether the connected node forwarded the writes.
    for (i, (node, forwarded)) in [(&n2, true), (&n1, false)].into_iter().enumerate() {
        std::fs::write(
            src.join(format!("json{i}.rs")),
            format!("pub fn j{i}() {{}}\n"),
        )
        .unwrap();
        let mut a = node.server().to_vec();
        a.extend([
            "index",
            "--org",
            "o",
            "--repo",
            "r",
            "--no-progress",
            "--json",
            src.to_str().unwrap(),
        ]);
        let v: serde_json::Value = serde_json::from_str(&ok(&a)).unwrap();
        assert_eq!(
            v["forwarded_to_leader"], forwarded,
            "node {}: {v}",
            node.addr
        );
    }

    // Remove guards: refused with the reason, exit code 1.
    let o = run(&["--server", &n2.addr, "cluster", "remove", "1"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    assert!(
        text(&o.stderr).contains("transfer leadership first"),
        "{}",
        text(&o.stderr)
    );
    // The quorum guard runs before the 3 -> 2 one (--force cannot help an
    // unreachable quorum); a transient "not reachable" is retried by the
    // CLI, and the final answer is the 3 -> 2 refusal.
    let o = remove(&n3.addr, &["3"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    // Only the 3 -> 2 guard's words: the quorum refusal mentions --force
    // too ("--force does not override this").
    let err = text(&o.stderr);
    assert!(!err.contains(QUORUM_REFUSAL), "{err}");
    assert!(
        err.contains("3 voters to 2") && err.contains("pass --force"),
        "{err}"
    );
    assert_eq!(voters(&n1), [1, 2, 3]);
    // #122: a mistyped id is no error (exit 0) but says nothing was removed.
    let typo = ok(&["--server", &n2.addr, "cluster", "remove", "42"]);
    assert!(
        typo.contains("node 42 is not a member; nothing to remove"),
        "{typo}"
    );
    assert_eq!(voters(&n1), [1, 2, 3]);

    // Transfer leadership to node 2 (asked through node 3), then remove
    // node 3 with --force.
    let moved = ok(&["--server", &n3.addr, "cluster", "transfer-leader", "2"]);
    assert!(moved.contains("node 2 is now the leader"), "{moved}");
    wait_for("node 1 to follow node 2", || {
        (n1.leader() == Some(2)).then_some(())
    });
    // Node 2 has just become the leader: until its first append to a peer
    // is matched (a 100 ms RPC timeout can expire on a loaded runner), the
    // remove guard counts that peer as unreachable (seen on CI, PR #206).
    // Issue #225: the CLI retries that transient refusal itself, so the
    // remove right after the transfer, run once, succeeds.
    let o = remove(&n1.addr, &["3", "--force"]);
    assert!(
        o.status.success(),
        "remove 3 --force failed ({:?}):\n{}{}",
        o.status.code(),
        text(&o.stdout),
        text(&o.stderr)
    );
    let removed = text(&o.stdout);
    assert!(removed.contains("was removed"), "{removed}");
    wait_for("two voters", || (voters(&n2) == [1, 2]).then_some(()));
    eprintln!("guards, transfer and remove done at {:?}", t0.elapsed());

    // Another cluster's data directory joining: exit code 6.
    let mut other = Node::start(4, &dir(4), "127.0.0.1:0", &["--bootstrap"]);
    wait_for("node 4 to elect itself", || {
        (other.leader() == Some(4)).then_some(())
    });
    other.shutdown();
    let dir4 = dir(4);
    let mut args = vec![
        "serve",
        "--data-dir",
        dir4.to_str().unwrap(),
        "--listen",
        "127.0.0.1:0",
        "--min-free-disk",
        "1",
        "--join",
        &n1.addr,
        "--auto-promote",
    ];
    args.extend(RAFT_TIMING);
    let o = run_bounded(&args);
    assert_eq!(o.status.code(), Some(6), "{}", text(&o.stderr));
    assert!(
        text(&o.stderr).contains("wrong cluster"),
        "{}",
        text(&o.stderr)
    );

    // Issue #225, the other side: a voter that is really down. Two voters
    // (1, 2; node 2 leads): removing node 1 while it is dead would leave
    // one reachable voter of the two that vote on the change. The CLI
    // retries the transient refusal until its write deadline, then fails
    // with the refusal itself (exit 1, not the deadline's exit 4).
    n1.kill();
    // Wait until the leader counts node 1 unreachable (`last_error` in
    // `cluster status --json`): before that its guard would let the change
    // through, and a joint change with node 1 dead could never commit.
    wait_for("node 2 to see node 1 failing", || {
        let st = n2.status()?;
        st["replication"]
            .as_array()?
            .iter()
            .any(|p| p["node_id"] == 1 && !p["last_error"].as_str().unwrap_or_default().is_empty())
            .then_some(())
    });
    let t = Instant::now();
    // Bounded: a deadline regression must fail the test, not hang it.
    let o = run_bounded(&[
        "--server",
        &n2.addr,
        "--write-deadline",
        "3s",
        "cluster",
        "remove",
        "1",
    ]);
    let took = t.elapsed();
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{err}");
    assert!(err.contains(QUORUM_REFUSAL), "{err}");
    assert!(
        took >= Duration::from_secs(2) && took < WAIT,
        "retried until the 3 s deadline, then refused: took {took:?}"
    );
    assert_eq!(voters(&n2), [1, 2]);
    drop((n2, n3));
    eprintln!("cluster stage C e2e done in {:?}", t0.elapsed());
}

/// The numbers in `docs/spikes/raft-replication.md`. Not a gate (timings
/// depend on the machine): run it with
/// `cargo test --release -p graph-cli --test cluster_e2e measure_replication -- --ignored --nocapture`.
#[test]
#[ignore = "measurement for docs/spikes/raft-replication.md; run with --release --ignored"]
fn measure_replication() {
    use graph_store::Store;
    use redb::ReadableTable;
    let d = tempfile::tempdir().unwrap();
    let source: u64 = {
        fn walk(p: &Path) -> u64 {
            std::fs::read_dir(p)
                .unwrap()
                .flatten()
                .map(|e| {
                    let p = e.path();
                    if p.is_dir() {
                        if e.file_name() == ".git" {
                            0
                        } else {
                            walk(&p)
                        }
                    } else {
                        p.metadata().unwrap().len()
                    }
                })
                .sum()
        }
        walk(&corpus())
    };
    println!("corpus source bytes (all files): {source}");
    let secs = |t: Instant| t.elapsed().as_secs_f64();

    // Embedded ingest (best of 3; the first also warms the file cache).
    let mut embedded = f64::MAX;
    for i in 0..3 {
        let db = d.path().join(format!("embedded{i}.redb"));
        let t = Instant::now();
        index_corpus(&["--db", db.to_str().unwrap()]);
        embedded = embedded.min(secs(t));
    }
    println!("embedded corpus ingest: {embedded:.3} s (best of 3)");

    // One node: ingest, then the log's contents and size.
    let one = d.path().join("one");
    let mut n = Node::start(
        1,
        &one,
        "127.0.0.1:0",
        &["--bootstrap", "--log-keep-entries", "0"],
    );
    wait_for("node 1 to lead", || (n.leader() == Some(1)).then_some(()));
    let t = Instant::now();
    index_corpus(&n.server());
    let single = secs(t);
    println!(
        "1-node corpus ingest via --server: {single:.3} s ({:.0}% of embedded speed)",
        100.0 * embedded / single
    );
    // Snapshot build (through the RPC, without download).
    let t = Instant::now();
    let snap = ok(&["--server", &n.addr, "cluster", "snapshot", "--json"]);
    println!("snapshot build: {:.3} s ({snap})", secs(t));
    let st = n.status().unwrap();
    println!(
        "after snapshot+purge: log_bytes={} store_bytes={}",
        st["log_bytes"], st["store_bytes"]
    );
    // Install: a new member after the purge catches up by snapshot only.
    let two = d.path().join("two");
    let target = n.applied();
    let t = Instant::now();
    let n2 = Node::start(2, &two, "127.0.0.1:0", &["--join", &n.addr, "--standby"]);
    let added = secs(t);
    wait_applied(&n2, target);
    let st2 = n2.status().unwrap();
    println!(
        "snapshot transfer + install on a new learner: joined after {added:.3} s, \
         applied {target} after {:.3} s (learner snapshot_index={}, store_bytes={})",
        secs(t),
        st2["snapshot_index"],
        st2["store_bytes"]
    );
    drop(n2);
    n.shutdown();

    // Log contents: a fresh node, ingest, stop, read raft.redb directly.
    let raw = d.path().join("raw");
    let mut n = Node::start(1, &raw, "127.0.0.1:0", &["--bootstrap"]);
    wait_for("node 1 to lead", || (n.leader() == Some(1)).then_some(()));
    index_corpus(&n.server());
    n.shutdown();
    let log = raw.join("raft.redb");
    let file = std::fs::metadata(&log).unwrap().len();
    let db = redb::Database::open(&log).unwrap();
    let rt = db.begin_read().unwrap();
    let t: redb::TableDefinition<u64, &[u8]> = redb::TableDefinition::new("raft_log");
    let table = rt.open_table(t).unwrap();
    let (mut entries, mut normal, mut bytes) = (0u64, 0u64, 0u64);
    for row in table.iter().unwrap() {
        let (_, v) = row.unwrap();
        entries += 1;
        if v.value()[0] == 1 {
            normal += 1;
        }
        bytes += v.value().len() as u64;
    }
    println!(
        "log after corpus ingest: {entries} entries ({normal} writes), {bytes} B encoded \
         ({} B framing = 25 B/entry, {} B payload, {:.2}x source), raft.redb {file} B ({:.2}x source)",
        25 * entries,
        bytes - 25 * entries,
        (bytes - 25 * entries) as f64 / source as f64,
        file as f64 / source as f64
    );
    drop(table);
    drop(rt);
    drop(db);

    // Three nodes: ingest through the leader.
    let dirs: Vec<PathBuf> = (1..=3).map(|i| d.path().join(format!("c{i}"))).collect();
    let n1 = Node::start(1, &dirs[0], "127.0.0.1:0", &["--bootstrap"]);
    wait_for("node 1 to lead", || (n1.leader() == Some(1)).then_some(()));
    let join = ["--join", n1.addr.as_str(), "--auto-promote"];
    let n2 = Node::start(2, &dirs[1], "127.0.0.1:0", &join);
    let n3 = Node::start(3, &dirs[2], "127.0.0.1:0", &join);
    wait_for("three voters", || (voters(&n1).len() == 3).then_some(()));
    let _ = (&n2, &n3);
    let t = Instant::now();
    index_corpus(&n1.server());
    let triple = secs(t);
    println!(
        "3-node corpus ingest via the leader: {triple:.3} s ({:.0}% of embedded speed; ADR trigger < 50%)",
        100.0 * embedded / triple
    );

    // fsync throughput: one log entry per call, small and large payloads.
    let throughput = |addr: &str, label: &str| {
        let s = graph_client::RemoteStore::connect(graph_client::ClientConfig::new(addr)).unwrap();
        let small = b"x".repeat(1024);
        let n = 300;
        let t = Instant::now();
        for i in 0..n {
            s.index_bytes("m", label, &format!("s{i}.txt"), &small, Some("text"))
                .unwrap();
        }
        let e = secs(t);
        println!("{label}: {n} x 1 KiB writes: {:.0} entries/s", n as f64 / e);
        // One 1 MiB token: the store's per-token work stays small, so this
        // measures the log (replication + fsync), not the tokenizer.
        let big = b"y".repeat(1 << 20);
        let n = 20;
        let t = Instant::now();
        for i in 0..n {
            s.index_bytes("m", label, &format!("b{i}.txt"), &big, Some("text"))
                .unwrap();
        }
        let e = secs(t);
        println!(
            "{label}: {n} x 1 MiB writes: {:.1} entries/s, {:.1} MB/s",
            n as f64 / e,
            (n as f64 * big.len() as f64) / e / 1e6
        );
    };
    throughput(&n1.addr, "three-nodes");
    let mut n = Node::start(1, &d.path().join("tp"), "127.0.0.1:0", &["--bootstrap"]);
    wait_for("node 1 to lead", || (n.leader() == Some(1)).then_some(()));
    throughput(&n.addr, "one-node");
    n.shutdown();
}

/// Index every repo (sub-directory) of `root` through `target`, one
/// `memory-graph index` process per repo.
fn index_tree(target: &[&str], root: &Path, repos: &[String]) {
    for unit in repos {
        let dir = root.join(unit);
        // A nested unit (`MG_SCALE_UNITS`) is a repo named by its path.
        let repo = &unit.trim_matches('/').replace(['/', '\\'], ".");
        let mut a: Vec<&str> = target.to_vec();
        a.extend([
            "index",
            "--org",
            "scale",
            "--repo",
            repo,
            "--no-progress",
            dir.to_str().unwrap(),
        ]);
        ok(&a);
    }
}

/// Deterministic synthetic source across five languages (Rust, C#,
/// JavaScript and HTML with extractors, Python on the fallback tokenizer)
/// into `root/<repo>/`, about `tokens` tokens in all. Every file is a
/// function of its index only, so two runs generate the same bytes.
fn generate_tree(root: &Path, tokens: u64) -> Vec<String> {
    // A small LCG: deterministic, no dependency.
    let mut seed: u64 = 0x5eed_2026_0928;
    let mut next = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        seed >> 33
    };
    const WORDS: [&str; 24] = [
        "value", "count", "index", "buffer", "node", "graph", "token", "span", "reader", "writer",
        "cache", "entry", "store", "query", "limit", "offset", "state", "leader", "follower",
        "commit", "apply", "snapshot", "member", "config",
    ];
    // About 925 tokens per file (measured: 6,667 files gave 6.17 M).
    let per_file: u64 = 925;
    let files = tokens.div_ceil(per_file).max(1);
    let repos = 10u64;
    let mut names = Vec::new();
    for r in 0..repos {
        let name = format!("gen{r:02}");
        std::fs::create_dir_all(root.join(&name).join("src")).unwrap();
        names.push(name);
    }
    for f in 0..files {
        let repo = &names[(f % repos) as usize];
        let lang = f % 5;
        let w = |n: u64| WORDS[(n % WORDS.len() as u64) as usize];
        let mut body = String::new();
        // ~20 functions of ~75 tokens each.
        for k in 0..20 {
            let (a, b, c) = (w(next()), w(next()), w(next()));
            let n = next() % 1000;
            match lang {
                0 => body.push_str(&format!(
                    "/// {a} {b} {c}\npub fn {a}_{b}_{f}_{k}(x: u64, y: &str) -> u64 {{\n    let {c} = x + {n};\n    if y.len() > {n} {{ return {c} * 2; }}\n    let s = \"{a}-{b}\";\n    {c} + s.len() as u64\n}}\n\n"
                )),
                1 => body.push_str(&format!(
                    "    // {a} {b} {c}\n    public long {a}{b}{f}_{k}(long x, string y) {{\n        var {c} = x + {n};\n        if (y.Length > {n}) {{ return {c} * 2; }}\n        var s = \"{a}-{b}\";\n        return {c} + s.Length;\n    }}\n\n"
                )),
                2 => body.push_str(&format!(
                    "// {a} {b} {c}\nfunction {a}_{b}_{f}_{k}(x, y) {{\n  const {c} = x + {n};\n  if (y.length > {n}) {{ return {c} * 2; }}\n  const s = `{a}-{b}`;\n  return {c} + s.length;\n}}\n\n"
                )),
                3 => body.push_str(&format!(
                    "# {a} {b} {c}\ndef {a}_{b}_{f}_{k}(x, y):\n    {c} = x + {n}\n    if len(y) > {n}:\n        return {c} * 2\n    s = \"{a}-{b}\"\n    return {c} + len(s)\n\n"
                )),
                _ => body.push_str(&format!(
                    "<div id=\"{a}-{f}-{k}\" class=\"{b} {c}\">\n  <span data-n=\"{n}\">{a} {b}</span>\n  <a href=\"/{c}/{n}\">{c}</a>\n  <input name=\"{a}{k}\" value=\"{n}\">\n</div>\n"
                )),
            }
        }
        let (dir, file) = match lang {
            0 => ("src", format!("m{f}.rs")),
            1 => ("src", format!("C{f}.cs")),
            2 => ("src", format!("m{f}.js")),
            3 => ("src", format!("m{f}.py")),
            _ => ("src", format!("p{f}.html")),
        };
        let text = match lang {
            1 => format!("namespace Gen {{\npublic class C{f} {{\n{body}}}\n}}\n"),
            4 => format!("<!DOCTYPE html>\n<html>\n<body>\n{body}</body>\n</html>\n"),
            _ => body,
        };
        std::fs::write(root.join(repo).join(dir).join(file), text).unwrap();
    }
    names
}

/// Percentile `p` (0..=100) of `v` (sorted in place), in milliseconds.
fn pct_ms(v: &mut [Duration], p: usize) -> f64 {
    v.sort();
    let i = ((v.len() - 1) * p).div_ceil(100);
    v[i].as_secs_f64() * 1e3
}

/// The numbers in `docs/spikes/raft-replication.md`, "Stage F at scale"
/// (epic story 25). Not a gate: run it once, locally, in release:
///
/// ```sh
/// cargo test --release -p graph-cli --test cluster_e2e measure_replication_at_scale -- --ignored --nocapture
/// MG_SCALE_TOKENS=10000000 cargo test --release -p graph-cli --test cluster_e2e measure_replication_at_scale -- --ignored --nocapture
/// ```
///
/// Without `MG_SCALE_TOKENS` it measures the vendored corpus; with it, a
/// generated tree of about that many tokens ([`generate_tree`]).
/// `MG_SCALE_DIR` puts the temporary files somewhere other than the
/// system temp directory.
///
/// Issue #108 (`docs/spikes/scale-curve.md`): `MG_SCALE_SOURCE` with
/// `MG_SCALE_UNITS` (a file of directories relative to it, one per line,
/// each indexed as one repo, in order) measures that real-source subset;
/// `MG_SCALE_SKIP_3NODE=1` skips the three-node part. Run with
/// `MG_PROFILE_RAFT=1` so the one-node apply time (the log replay the
/// snapshot install is compared with) is printed.
#[test]
#[ignore = "measurement for docs/spikes/raft-replication.md; run with --release --ignored"]
fn measure_replication_at_scale() {
    use graph_store::Store;
    let d = match std::env::var_os("MG_SCALE_DIR") {
        Some(p) => {
            std::fs::create_dir_all(&p).unwrap();
            tempfile::tempdir_in(p).unwrap()
        }
        None => tempfile::tempdir().unwrap(),
    };
    let secs = |t: Instant| t.elapsed().as_secs_f64();
    let generated = std::env::var("MG_SCALE_TOKENS")
        .ok()
        .map(|v| v.parse::<u64>().expect("MG_SCALE_TOKENS: a number"));
    let units = std::env::var_os("MG_SCALE_UNITS").map(|f| {
        std::fs::read_to_string(f)
            .expect("read MG_SCALE_UNITS")
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect::<Vec<_>>()
    });
    let source = std::env::var_os("MG_SCALE_SOURCE").map(PathBuf::from);
    let real = units.is_some();
    let (root, repos) = match (generated, source, units) {
        (_, Some(src), Some(units)) => (src, units),
        (_, None, Some(_)) => panic!("MG_SCALE_UNITS needs MG_SCALE_SOURCE"),
        (Some(tokens), _, None) => {
            let root = d.path().join("src");
            let t = Instant::now();
            let repos = generate_tree(&root, tokens);
            println!("generated ~{tokens} tokens in {:.1} s", secs(t));
            (root, repos)
        }
        (None, _, None) => (corpus(), corpus_repos()),
    };
    {
        fn walk(p: &Path) -> (u64, u64) {
            let mut acc = (0, 0);
            for e in std::fs::read_dir(p).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    if e.file_name() != ".git" {
                        let (b, f) = walk(&p);
                        acc = (acc.0 + b, acc.1 + f);
                    }
                } else {
                    acc = (acc.0 + p.metadata().unwrap().len(), acc.1 + 1);
                }
            }
            acc
        }
        let (bytes, files) = repos.iter().fold((0, 0), |a, r| {
            let (b, f) = walk(&root.join(r));
            (a.0 + b, a.1 + f)
        });
        println!(
            "source: {bytes} bytes in {files} files, {} repos",
            repos.len()
        );
        // Issue #319: one discarded read of the whole tree, so the first
        // (embedded) ingest does not pay the cold page cache alone.
        fn warm(p: &Path) -> u64 {
            let mut n = 0;
            for e in std::fs::read_dir(p).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    if e.file_name() != ".git" {
                        n += warm(&p);
                    }
                } else {
                    n += std::fs::read(&p).map_or(0, |b| b.len() as u64);
                }
            }
            n
        }
        let t = Instant::now();
        let warmed: u64 = repos.iter().map(|r| warm(&root.join(r))).sum();
        println!(
            "warm-up read: {warmed} bytes in {:.1} s (discarded)",
            secs(t)
        );
    }
    // Issue #319: with MG_PROFILE_RAFT=1 (inherited by the nodes) every node
    // exports its append encode/commit timers; they are scraped around each
    // clustered ingest.
    let profiling = std::env::var("MG_PROFILE_RAFT").is_ok_and(|v| v == "1");
    fn metrics_flags<'a>(profiling: bool, extra: &[&'a str]) -> Vec<&'a str> {
        let mut v = extra.to_vec();
        if profiling {
            v.extend(["--metrics-listen", "127.0.0.1:0"]);
        }
        v
    }
    let scrape = |n: &Node| -> [f64; 6] {
        let Some(m) = n.metrics else {
            return [0.0; 6];
        };
        let r = http(m, "GET", "/metrics", &[], b"").unwrap();
        let v = |name: &str| {
            r.body
                .lines()
                .find_map(|l| l.strip_prefix(&format!("{name} ")))
                .map(|x| x.trim().parse::<f64>().expect("a number"))
                // A missing family means MG_PROFILE_RAFT did not reach the
                // node: fail instead of printing zero deltas.
                .unwrap_or_else(|| panic!("node {} exports no {name}", n.id))
        };
        [
            v("mg_raft_append_encode_seconds_total"),
            v("mg_raft_append_commit_seconds_total"),
            v("mg_apply_duration_seconds_sum"),
            // Issue #406: the IndexChunk apply split.
            v("mg_apply_decode_seconds_total"),
            v("mg_apply_prepare_seconds_total"),
            v("mg_apply_commit_seconds_total"),
        ]
    };
    let report = |phase: &str, nodes: &[&Node], before: &[[f64; 6]]| {
        if !profiling {
            return;
        }
        for (n, b) in nodes.iter().zip(before) {
            let a = scrape(n);
            println!(
                "profile {phase} node {}: encode {:.3} s, commit {:.3} s, apply {:.3} s \
                 (decode {:.3} s, prepare {:.3} s, store commit {:.3} s)",
                n.id,
                a[0] - b[0],
                a[1] - b[1],
                a[2] - b[2],
                a[3] - b[3],
                a[4] - b[4],
                a[5] - b[5]
            );
        }
    };

    // Embedded ingest: best of 3 on the corpus, once at scale.
    let runs = if generated.is_some() || real { 1 } else { 3 };
    let mut embedded = f64::MAX;
    let mut embedded_db = PathBuf::new();
    for i in 0..runs {
        let db = d.path().join(format!("embedded{i}.redb"));
        let t = Instant::now();
        index_tree(&["--db", db.to_str().unwrap()], &root, &repos);
        embedded = embedded.min(secs(t));
        embedded_db = db;
    }
    let t = Instant::now();
    let local = graph_store::open_store(&embedded_db, graph_cli::shipped_extractors()).unwrap();
    println!("reopen: {:.3} s", secs(t));
    let infos = local.describe(Some("scale"), None).unwrap();
    let tokens: usize = infos
        .iter()
        .flat_map(|r| r.languages.values())
        .map(|l| l.tokens)
        .sum();
    let files: usize = infos.iter().map(|r| r.files).sum();
    let langs: std::collections::BTreeSet<&String> =
        infos.iter().flat_map(|r| r.languages.keys()).collect();
    println!(
        "indexed: {tokens} tokens, {files} files, languages {langs:?}; db {} B",
        std::fs::metadata(&embedded_db).unwrap().len()
    );
    if real {
        for r in &infos {
            let t: usize = r.languages.values().map(|l| l.tokens).sum();
            println!("repo tokens: {} {t}", r.repo);
        }
    }
    println!("embedded ingest: {embedded:.3} s (best of {runs})");

    // One node: ingest, snapshot build, snapshot install on a new learner.
    let one = d.path().join("one");
    let mut n = Node::start(
        1,
        &one,
        "127.0.0.1:0",
        &metrics_flags(profiling, &["--bootstrap", "--log-keep-entries", "0"]),
    );
    wait_for("node 1 to lead", || (n.leader() == Some(1)).then_some(()));
    let before = [scrape(&n)];
    let t = Instant::now();
    index_tree(&n.server(), &root, &repos);
    let single = secs(t);
    report("1-node", &[&n], &before);
    println!(
        "1-node ingest via --server: {single:.3} s ({:.0}% of embedded speed; ADR trigger < 50%)",
        100.0 * embedded / single
    );
    let t = Instant::now();
    let snap = if real {
        // A `cluster snapshot` that lands during an automatic build waits
        // for it and then builds again (#408), so at 877 M tokens (510 s a
        // build) the two can outlast the server's 600 s wait. Retry, and
        // time the attempt that succeeded.
        let mut attempt = 0;
        loop {
            attempt += 1;
            let ta = Instant::now();
            let o = cmd()
                .args(["--server", &n.addr, "cluster", "snapshot", "--json"])
                .output()
                .unwrap();
            if o.status.success() {
                println!(
                    "snapshot request attempts: {attempt} (total {:.3} s)",
                    secs(t)
                );
                break (String::from_utf8_lossy(&o.stdout).into_owned(), ta);
            }
            println!(
                "snapshot request failed after {:.3} s: {}",
                secs(ta),
                String::from_utf8_lossy(&o.stderr).trim()
            );
            assert!(attempt < 3, "cluster snapshot failed three times");
        }
    } else {
        (
            ok(&["--server", &n.addr, "cluster", "snapshot", "--json"]),
            t,
        )
    };
    let (snap, t) = snap;
    println!("snapshot build: {:.3} s ({})", secs(t), snap.trim());
    let st = n.status().unwrap();
    println!(
        "after snapshot+purge: log_bytes={} store_bytes={}",
        st["log_bytes"], st["store_bytes"]
    );
    let target = n.applied();
    let t = Instant::now();
    let n2 = Node::start(
        2,
        &d.path().join("learner"),
        "127.0.0.1:0",
        &["--join", &n.addr, "--standby"],
    );
    let joined = secs(t);
    wait_applied(&n2, target);
    println!(
        "snapshot transfer + install on a new learner: joined after {joined:.3} s, applied \
         {target} after {:.3} s",
        secs(t)
    );
    drop(n2);
    n.shutdown();
    std::fs::remove_dir_all(&one).ok();
    std::fs::remove_dir_all(d.path().join("learner")).ok();
    if std::env::var("MG_SCALE_SKIP_3NODE").is_ok_and(|v| v == "1") {
        println!("3-node: skipped (MG_SCALE_SKIP_3NODE=1)");
        return;
    }

    // Three nodes: ingest through the leader.
    let dirs: Vec<PathBuf> = (1..=3).map(|i| d.path().join(format!("c{i}"))).collect();
    let n1 = Node::start(
        1,
        &dirs[0],
        "127.0.0.1:0",
        &metrics_flags(profiling, &["--bootstrap"]),
    );
    wait_for("node 1 to lead", || (n1.leader() == Some(1)).then_some(()));
    let join = metrics_flags(profiling, &["--join", n1.addr.as_str(), "--auto-promote"]);
    let n2 = Node::start(2, &dirs[1], "127.0.0.1:0", &join);
    let n3 = Node::start(3, &dirs[2], "127.0.0.1:0", &join);
    wait_for("three voters", || (voters(&n1).len() == 3).then_some(()));
    let before: Vec<[f64; 6]> = [&n1, &n2, &n3].iter().map(|n| scrape(n)).collect();
    let t = Instant::now();
    index_tree(&n1.server(), &root, &repos);
    let triple = secs(t);
    println!(
        "3-node ingest via the leader: {triple:.3} s ({:.0}% of embedded speed; ADR trigger < 50%)",
        100.0 * embedded / triple
    );
    wait_applied(&n2, committed(&n1));
    wait_applied(&n3, committed(&n1));
    report("3-node", &[&n1, &n2, &n3], &before);

    // Reads: the same queries embedded (in process), on the leader and on
    // a follower, local and linearizable.
    let words = ["value", "leader", "snapshot", "fn", "return", "class"];
    let queries: Vec<graph_store::Query> = words
        .iter()
        .map(|w| {
            let mut q = graph_store::Query::new(*w);
            q.org = Some("scale".into());
            q.limit = Some(100);
            q
        })
        .collect();
    let queries = if generated.is_some() || real {
        queries
    } else {
        // The corpus is not in org `scale`.
        queries
            .into_iter()
            .map(|mut q| {
                q.org = None;
                q
            })
            .collect()
    };
    let rounds = 50;
    let time_reads = |s: &dyn Store| {
        // One warm-up pass.
        for q in &queries {
            s.search(q).unwrap();
        }
        let mut v = Vec::new();
        for _ in 0..rounds {
            for q in &queries {
                let t = Instant::now();
                s.search(q).unwrap();
                v.push(t.elapsed());
            }
        }
        (pct_ms(&mut v, 50), pct_ms(&mut v, 95))
    };
    let remote = |addr: &str, mode: graph_client::ReadMode| {
        let mut c = graph_client::ClientConfig::new(addr);
        c.read_mode = mode;
        graph_client::RemoteStore::connect(c).unwrap()
    };
    use graph_client::ReadMode::{Linearizable, Local};
    let (e50, e95) = time_reads(local.as_ref());
    println!("read, embedded (in process): p50 {e50:.3} ms, p95 {e95:.3} ms");
    for (label, addr) in [("leader", &n1.addr), ("follower", &n2.addr)] {
        for (mode, m) in [("local", Local), ("linearizable", Linearizable)] {
            let (p50, p95) = time_reads(&remote(addr, m));
            println!(
                "read, {label} {mode}: p50 {p50:.3} ms, p95 {p95:.3} ms (RPC overhead p50 {:.3} ms \
                 over embedded; ADR trigger > 5 ms)",
                p50 - e50
            );
        }
    }
    drop(local);
    drop((n1, n2, n3));
}

/// One MCP `tools/call`; its `structuredContent`, which must not be an
/// error.
fn mcp_tool(c: &mut McpHttpClient, name: &str, args: Value) -> Value {
    let r = c.request("tools/call", json!({"name": name, "arguments": args}));
    assert_eq!(r["result"]["isError"], false, "{name}: {r}");
    r["result"]["structuredContent"].clone()
}

/// ADR 0005 test plan item 5, epic story 34: MCP on a follower of a real
/// three-process cluster returns the replicated data (equal to the CLI's
/// `--json` on an embedded copy), and its `LOCAL` reads keep working after
/// the leader is killed, saying `stale_possible: true` while no leader
/// vouches for the replica; with the node left alone, every read still
/// answers and says so. The follower's metrics count the calls per tool.
#[test]
fn mcp_on_a_follower_survives_a_leader_kill() {
    let d = tempfile::tempdir().unwrap();
    let repo = corpus().join("anyhow");
    let repo_s = repo.to_str().unwrap();
    let index = |target: &[&str]| {
        let mut a = target.to_vec();
        a.extend([
            "index",
            "--org",
            "corpus",
            "--repo",
            "anyhow",
            "--no-progress",
            repo_s,
        ]);
        ok(&a);
    };
    let local = d.path().join("local.redb");
    let local_s = local.to_str().unwrap();
    index(&["--db", local_s]);
    let cli: Value = serde_json::from_str(&ok(&[
        "--db", local_s, "search", "Error", "--grain", "token", "--limit", "500", "--json",
    ]))
    .unwrap();
    let expected = cli["results"].clone();
    assert!(expected.as_array().unwrap().len() > 20, "{expected}");

    let dir = |i: u64| d.path().join(format!("n{i}"));
    let mut n1 = Node::start(1, &dir(1), "127.0.0.1:0", &["--bootstrap"]);
    wait_for("node 1 to elect itself", || {
        (n1.leader() == Some(1)).then_some(())
    });
    let mut n2 = Node::start(
        2,
        &dir(2),
        "127.0.0.1:0",
        &["--join", &n1.addr, "--standby"],
    );
    let n3 = Node::start(
        3,
        &dir(3),
        "127.0.0.1:0",
        &[
            "--join",
            &n1.addr,
            "--standby",
            "--mcp-listen",
            "127.0.0.1:0",
            "--metrics-listen",
            "127.0.0.1:0",
        ],
    );
    for n in [&n2, &n3] {
        let id = n.id.to_string();
        ok(&["--server", &n1.addr, "cluster", "add-learner", &id, &n.addr]);
        ok(&["--server", &n1.addr, "cluster", "promote", &id]);
    }
    index(&n1.server());
    wait_applied(&n3, committed(&n1));
    assert_eq!(n3.status().unwrap()["role"], "follower");

    let mcp = n3.mcp.expect("node 3 printed its MCP address");
    let mut c = McpHttpClient::new(mcp);
    let args =
        json!({"text": "Error", "grain": "token", "org": "corpus", "repo": "anyhow", "limit": 500});
    let sc = mcp_tool(&mut c, "search", args.clone());
    assert_eq!(sc["items"], expected, "the follower's MCP answer");
    // The follower hears from its leader: its replica is vouched for.
    let fresh = wait_for("a fresh read on the follower", || {
        let sc = mcp_tool(&mut c, "search", args.clone());
        (sc["stale_possible"] == false).then_some(sc)
    });
    assert_eq!(fresh["items"], expected);

    // Kill the leader outright. Node 3's reads keep answering the same
    // data. Between the old leader's lease running out and a new leader
    // reaching node 3 they say `stale_possible: true`; that window can be
    // missed if the election is quick, so either outcome ends this phase:
    // a stale read, or a new leader already vouching (fresh again). The
    // lone-node phase below proves `stale_possible` deterministically.
    n1.kill();
    wait_for(
        "a stale read, or a new leader, after the leader kill",
        || {
            let sc = mcp_tool(&mut c, "search", args.clone());
            assert_eq!(sc["items"], expected, "a read after the leader kill");
            let new_leader = n3.leader().is_some_and(|l| l != 1);
            (sc["stale_possible"] == true || new_leader).then_some(())
        },
    );

    // Kill the other survivor too: node 3 alone has no leader and no
    // quorum, yet LOCAL reads still answer, every one stale_possible.
    let _ = wait_for("node 2 or 3 to lead", || n3.leader());
    n2.kill();
    wait_for("node 3 to notice it is alone", || {
        let sc = mcp_tool(&mut c, "search", args.clone());
        (sc["stale_possible"] == true).then_some(())
    });
    for _ in 0..3 {
        let sc = mcp_tool(&mut c, "search", args.clone());
        assert_eq!(sc["items"], expected);
        assert_eq!(sc["stale_possible"], true, "{}", sc["stale_possible"]);
    }
    let d = mcp_tool(&mut c, "describe", json!({}));
    assert_eq!(d["stale_possible"], true);
    assert!(d["repos"].to_string().contains("anyhow"), "{d}");

    // Per-tool counters on the follower's metrics.
    let m = http(
        n3.metrics.expect("node 3 printed its metrics address"),
        "GET",
        "/metrics",
        &[],
        b"",
    )
    .unwrap();
    assert_eq!(m.status, 200);
    let calls = |tool: &str| -> u64 {
        let key = format!("mg_mcp_tool_calls_total{{tool=\"{tool}\",outcome=\"ok\"}} ");
        m.body
            .lines()
            .find_map(|l| l.strip_prefix(&key))
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or(0)
    };
    assert!(calls("search") >= 6, "{}", m.body);
    assert_eq!(calls("describe"), 1, "{}", m.body);
    drop(n3);
}

/// ADR 0009 D5 and epic story 51 (with #249): three real processes export
/// traces to one in-test collector, and a write sent to a follower from
/// inside a span of the test's is one trace, checked by span id: the
/// follower's `rpc` is the client's child, `forward` the follower `rpc`'s,
/// the leader's `rpc` the `forward`'s, and the leader's `apply` of the
/// entry links to the leader's `rpc` (a link: the apply runs on the state
/// machine's task, ADR 0009 D5). Every span's resource names its node and
/// the cluster, the first ones too: node 1 bootstrapped and node 3 joined
/// without `--node-id`, so both learn their ids only inside `start`. Last,
/// a stalled collector does not hold up a node's shutdown.
#[test]
fn a_write_to_a_follower_is_one_trace_across_three_processes() {
    use graph_server::telemetry::{
        self, BatchTuning, NodeIdentity, TelemetryConfig, TelemetryOptions,
    };
    use graph_server::testing::{CollectedSpan, FakeCollector};
    use graph_store::Store;
    use tracing_subscriber::layer::SubscriberExt;
    let collector = FakeCollector::start();
    // The test process's own spans (the caller's and the client's) go to
    // the same collector.
    let options = TelemetryOptions {
        endpoint: Some(collector.endpoint()),
        signals: Some("traces".into()),
        ..Default::default()
    };
    let mut cfg =
        TelemetryConfig::resolve_with_env(&options, &NodeIdentity::default(), |_| None).unwrap();
    cfg.batch = BatchTuning {
        schedule_delay: Some(Duration::from_millis(50)),
        ..Default::default()
    };
    let guard = telemetry::init(&cfg).unwrap().expect("traces on");
    let subscriber = tracing::Dispatch::new(
        tracing_subscriber::registry().with(telemetry::tracing_layer(&guard).unwrap()),
    );
    // #389: other tests in this binary run in parallel with no subscriber;
    // when one of them reached graph-client's `client` span first, tracing
    // cached the callsite as "never" and the span was never created here
    // either (the trace went test -> node 2's rpc with no client span
    // between). See `second_dispatcher` for why holding it fixes that.
    let _second_dispatcher = graph_server::testing::second_dispatcher();
    // A failed flush (say, a cold first export) is retried by the loops
    // below, not a panic.
    let flush = || {
        let _ = guard.tracer_provider().unwrap().force_flush();
    };
    // Belt and braces next to the root cause above: the test process's
    // exporter opens its OTLP connection lazily, and a batch on that first,
    // cold export may be lost. Warm it up with a throwaway span before the
    // write, so the spans under test go over a connection known to work.
    tracing::dispatcher::with_default(&subscriber, || {
        tracing::info_span!(target: "graph_cli_e2e", "warmup").in_scope(|| {});
    });
    let warmed = |all: &[CollectedSpan]| all.iter().any(|s| s.name == "warmup");
    let mut warm = false;
    let warm_until = Instant::now() + WAIT;
    while !warm && Instant::now() < warm_until {
        flush();
        warm = warmed(&collector.wait_spans(Duration::from_millis(500), warmed));
    }
    assert!(warm, "test exporter never reached the collector");
    let endpoint = collector.endpoint();
    let otlp = [
        "--otlp-endpoint",
        endpoint.as_str(),
        "--otlp-signals",
        "traces",
    ];
    let env = [("OTEL_BSP_SCHEDULE_DELAY", "100")];
    let d = tempfile::tempdir().unwrap();
    let dir = |i: u64| d.path().join(format!("n{i}"));
    let with = |a: &[&str]| -> Vec<String> {
        a.iter().chain(otlp.iter()).map(|s| s.to_string()).collect()
    };
    fn args(v: &[String]) -> Vec<&str> {
        v.iter().map(String::as_str).collect()
    }
    let a1 = with(&["--bootstrap"]);
    let n1 = Node::start_env(Some(1), &dir(1), "127.0.0.1:0", &args(&a1), &env);
    wait_for("node 1 to elect itself", || {
        (n1.leader() == Some(1)).then_some(())
    });
    let join = with(&["--join", n1.addr.as_str(), "--auto-promote"]);
    let n2 = Node::start_env(Some(2), &dir(2), "127.0.0.1:0", &args(&join), &env);
    let mut n3 = Node::start_env(Some(3), &dir(3), "127.0.0.1:0", &args(&join), &env);
    wait_for("three voters", || (voters(&n1).len() == 3).then_some(()));
    let n3_id = 3;
    let cluster = n1.status().unwrap()["cluster_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(n1.leader(), Some(1));

    // The write, sent to node 2 (a follower) inside the test's span.
    let (trace, test_span_id) = tracing::dispatcher::with_default(&subscriber, || {
        use opentelemetry::trace::TraceContextExt;
        use tracing_opentelemetry::OpenTelemetrySpanExt;
        let root = tracing::info_span!(target: "graph_cli_e2e", "test");
        let sc = root.context().span().span_context().clone();
        // The client's runtime threads see the caller's span through the
        // instrumented future (ADR 0009 D5), not through a thread default.
        let _in = root.enter();
        let c =
            graph_client::RemoteStore::connect(graph_client::ClientConfig::new(&n2.addr)).unwrap();
        c.index_bytes("o", "r", "traced.rs", b"pub fn traced() {}\n", None)
            .unwrap();
        (sc.trace_id().to_string(), sc.span_id().to_string())
    });
    // A call on node 3 too, so its own spans are exported.
    assert!(n3.status().is_some());

    let node_of = |s: &CollectedSpan| s.resource.get("service.instance.id").cloned();
    let is_rpc_on =
        |s: &CollectedSpan, node: u64| s.name == "rpc" && node_of(s) == Some(node.to_string());
    let is_write_on = |s: &CollectedSpan, node: u64| {
        is_rpc_on(s, node) && s.attr("rpc.method") == Some("IndexFile")
    };
    let complete = |all: &[CollectedSpan]| {
        let t: Vec<_> = all.iter().filter(|s| s.trace_id == trace).collect();
        let leader_rpc = t.iter().find(|s| is_write_on(s, 1));
        leader_rpc.is_some_and(|r| {
            all.iter()
                .any(|a| a.name == "apply" && a.links.iter().any(|l| l.1 == r.span_id))
        }) && t.iter().any(|s| s.name == "client")
            && t.iter().any(|s| is_write_on(s, 2))
            && t.iter().any(|s| s.name == "forward")
            && all.iter().any(|s| is_rpc_on(s, n3_id))
    };
    // This process's spans (the caller's and the client's) ended above:
    // flush them now rather than on the batch schedule, and again while
    // waiting, so nothing sits in this process's batch queue.
    let until = Instant::now() + WAIT;
    let spans = loop {
        flush();
        let spans = collector.wait_spans(Duration::from_millis(500), complete);
        if complete(&spans) || Instant::now() >= until {
            break spans;
        }
    };
    let t: Vec<_> = spans.iter().filter(|s| s.trace_id == trace).collect();
    // On a miss, say what came from this process and how many traces
    // arrived. This process's resource has neither host.name nor
    // service.instance.id: it was resolved from `NodeIdentity::default()`
    // with an empty environment and never gets `set_node_identity` (only
    // `serve` does), so it carries just service.name and service.version.
    let diagnostics = || {
        let local: Vec<_> = spans
            .iter()
            .filter(|s| {
                !s.resource.contains_key("host.name")
                    && !s.resource.contains_key("service.instance.id")
            })
            .map(|s| (s.name.as_str(), s.trace_id.as_str()))
            .collect();
        let traces: std::collections::BTreeSet<_> =
            spans.iter().map(|s| s.trace_id.as_str()).collect();
        format!(
            "expected trace {trace}; test-process spans received: {local:?}; {} trace ids received",
            traces.len()
        )
    };
    let find = |what: &str, f: &dyn Fn(&CollectedSpan) -> bool| {
        t.iter()
            .copied()
            .find(|s| f(s))
            .unwrap_or_else(|| panic!("{what} in the trace: {t:#?}\n{}", diagnostics()))
    };
    let client = find("the client span", &|s| s.name == "client");
    assert_eq!(
        client.parent_span_id, test_span_id,
        "client under the test's span"
    );
    let f_rpc = find("node 2's IndexFile rpc", &|s| is_write_on(s, 2));
    assert_eq!(
        f_rpc.parent_span_id, client.span_id,
        "follower rpc <- client"
    );
    assert_eq!(f_rpc.attr("rpc.method"), Some("IndexFile"));
    let fwd = find("the forward span", &|s| s.name == "forward");
    assert_eq!(fwd.parent_span_id, f_rpc.span_id, "forward <- follower rpc");
    assert_eq!(fwd.attr("memory_graph.forwarded_by"), Some("2"));
    assert_eq!(node_of(fwd).as_deref(), Some("2"));
    let l_rpc = find("node 1's IndexFile rpc", &|s| is_write_on(s, 1));
    assert_eq!(l_rpc.parent_span_id, fwd.span_id, "leader rpc <- forward");
    for s in [f_rpc, l_rpc] {
        assert_eq!(s.attr("rpc.system"), Some("grpc"));
        assert_eq!(s.attr("rpc.service"), Some("memory_graph.v1.Write"));
        assert_eq!(s.attr("rpc.grpc.status_code"), Some("0"));
        assert_eq!(s.attr("server.address"), Some("127.0.0.1"));
    }
    let apply = spans
        .iter()
        .find(|a| a.name == "apply" && a.links.iter().any(|l| l.1 == l_rpc.span_id))
        .expect("the leader's apply links to its rpc");
    assert_eq!(node_of(apply).as_deref(), Some("1"));
    let link = apply.links.iter().find(|l| l.1 == l_rpc.span_id).unwrap();
    assert_eq!(link.0, trace, "the link names the request's trace");
    assert_eq!(
        link.2.get("memory_graph.log_index"),
        apply.attributes.get("index"),
        "the link carries the log index"
    );
    // #249: every server span, the very first ones of nodes 1 and 3
    // included, carries its node and the cluster.
    let servers: Vec<_> = spans
        .iter()
        .filter(|s| s.resource.contains_key("host.name") && s.name != "test" && s.name != "client")
        .collect();
    for s in &servers {
        assert!(
            s.resource.contains_key("service.instance.id"),
            "no node id: {s:#?}"
        );
        assert_eq!(
            s.resource.get("memory_graph.cluster"),
            Some(&cluster),
            "cluster: {s:#?}"
        );
    }
    assert!(spans.iter().any(|s| is_rpc_on(s, n3_id)), "node 3 exports");
    assert!(
        !spans
            .iter()
            .any(|s| s.attr("rpc.service") == Some("memory_graph.v1.Raft")),
        "Raft rpc spans are not exported"
    );

    // D8: a stalled collector does not hold up a shutdown (the exporter's
    // flush is bounded; serve's shutdown bound, with room for a slow CI).
    collector.stall();
    assert!(n3.status().is_some(), "serving with a stalled collector");
    let t0 = Instant::now();
    n3.shutdown();
    assert!(
        t0.elapsed() < Duration::from_secs(45),
        "shutdown took {:?} with a stalled collector",
        t0.elapsed()
    );
    collector.release();
    drop((n1, n2));
    guard.shutdown_blocking();
}

/// Index `units` (`(org, dir)`, dirs relative to `root`) through `target`,
/// one `memory-graph index` process per unit, named by its path with `.`.
fn index_units(target: &[&str], root: &Path, units: &[(String, String)]) {
    for (org, unit) in units {
        let dir = root.join(unit);
        let repo = unit.trim_matches('/').replace(['/', '\\'], ".");
        let mut a: Vec<&str> = target.to_vec();
        a.extend([
            "index",
            "--org",
            org,
            "--repo",
            &repo,
            "--no-progress",
            dir.to_str().unwrap(),
        ]);
        ok(&a);
    }
}

/// Poll `probe` every second until it returns `Some`, for at most `limit`.
fn wait_long<T>(what: &str, limit: Duration, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(v) = probe() {
            return v;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {limit:?} waiting for {what}"
        );
        std::thread::sleep(Duration::from_secs(1));
    }
}

impl Node {
    /// Start an existing node from its data directory with no init flag,
    /// on the address it advertised before (`node.json` keeps it).
    fn resume(id: u64, dir: &Path, addr: &str, extra: &[&str]) -> Node {
        let mut c = cmd();
        c.arg("serve")
            .arg("--data-dir")
            .arg(dir)
            .args(["--listen", addr])
            .args(RAFT_TIMING)
            .args(["--min-free-disk", "1"])
            .args(extra);
        let s = start_serve(c, StartOptions::default());
        Node {
            id,
            dir: dir.to_path_buf(),
            child: Some(s.child),
            addr: s.addr,
            mcp: s.mcp,
            metrics: s.metrics,
        }
    }

    fn apply_secs(&self) -> f64 {
        let Some(m) = self.metrics else {
            return 0.0;
        };
        let r = http(m, "GET", "/metrics", &[], b"").unwrap();
        r.body
            .lines()
            .find_map(|l| l.strip_prefix("mg_apply_duration_seconds_sum "))
            .map_or(0.0, |x| x.trim().parse().expect("a number"))
    }
}

/// Issue #108's 20 B extension (`docs/spikes/scale-curve.md`): the scale
/// curve on stores that grow from one checkpoint to the next instead of
/// being rebuilt per point. Each run indexes the units of `MG_GROW_UNITS`
/// (lines `org<TAB>dir`, relative to `MG_SCALE_SOURCE`; the whole list up
/// to this checkpoint) that a target has not indexed yet, into the stores
/// kept in `MG_GROW_DIR` (`state.json` records units done and the time
/// spent per target, so times are cumulative: the same work as indexing the
/// prefix from scratch, less the restarts in between). `MG_GROW_TARGETS`
/// picks the targets, in this order: `embedded` (`index --db`), `one` (a
/// one-node `serve --data-dir` with `--log-keep-entries 0`), `three` (a
/// three-node cluster, ingest through the leader). `MG_GROW_LEARNER=1`
/// times an explicit snapshot and a `--join --standby` learner installing
/// it on `one` at this checkpoint (then removes the learner). The lines
/// printed match `measure_replication_at_scale`'s, for `scale_curve.py`.
#[test]
#[ignore = "measurement for docs/spikes/scale-curve.md; run with --release --ignored"]
fn measure_scale_growing() {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} is required"));
    let root = PathBuf::from(env("MG_SCALE_SOURCE"));
    let dir = PathBuf::from(env("MG_GROW_DIR"));
    std::fs::create_dir_all(&dir).unwrap();
    let units: Vec<(String, String)> = std::fs::read_to_string(env("MG_GROW_UNITS"))
        .unwrap()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| {
            let (o, u) = l.split_once('\t').unwrap_or(("scale", l));
            (o.to_string(), u.to_string())
        })
        .collect();
    let targets = env("MG_GROW_TARGETS");
    let learner = std::env::var("MG_GROW_LEARNER").is_ok_and(|v| v == "1");
    let state_path = dir.join("state.json");
    let mut state: Value = std::fs::read_to_string(&state_path)
        .map(|s| serde_json::from_str(&s).unwrap())
        .unwrap_or_else(|_| json!({}));
    let save = |s: &Value| {
        let tmp = dir.join("state.json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(s).unwrap()).unwrap();
        std::fs::rename(&tmp, &state_path).unwrap();
    };
    let done = |s: &Value, t: &str| s[t]["units"].as_u64().unwrap_or(0) as usize;
    let secs_of = |s: &Value, t: &str| s[t]["secs"].as_f64().unwrap_or(0.0);
    let n = units.len();
    println!("grow: checkpoint at {n} units, targets {targets}");
    let profiling = std::env::var("MG_PROFILE_RAFT").is_ok_and(|v| v == "1");
    let mflags = |extra: &[&'static str]| -> Vec<&'static str> {
        let mut v = extra.to_vec();
        if profiling {
            v.extend(["--metrics-listen", "127.0.0.1:0"]);
        }
        v
    };

    for target in targets.split(',') {
        let from = done(&state, target);
        assert!(
            from <= n,
            "{target} already has {from} units, more than this checkpoint's {n}"
        );
        if target != "embedded" {
            assert!(
                state["embedded_secs_at"][n.to_string()].is_number(),
                "{target}: run embedded to {n} units first (its time is the share's base)"
            );
        }
        let new = &units[from..];
        // One discarded read of the new units (issue #319's warm-up).
        let t = Instant::now();
        let mut warmed = 0u64;
        for (_, u) in new {
            for e in walkdir_files(&root.join(u)) {
                warmed += std::fs::read(&e).map_or(0, |b| b.len() as u64);
            }
        }
        println!(
            "grow: {target}: {} new units, warm-up read {warmed} bytes in {:.1} s",
            new.len(),
            t.elapsed().as_secs_f64()
        );
        match target {
            "embedded" => {
                let db = dir.join("embedded.redb");
                let t = Instant::now();
                index_units(&["--db", db.to_str().unwrap()], &root, new);
                let secs = secs_of(&state, target) + t.elapsed().as_secs_f64();
                state[target] = json!({"units": n, "secs": secs});
                state["embedded_secs_at"][n.to_string()] = json!(secs);
                save(&state);
                let (bytes, files) = units.iter().fold((0u64, 0u64), |a, (_, u)| {
                    let (b, f) = tree_size(&root.join(u));
                    (a.0 + b, a.1 + f)
                });
                println!("source: {bytes} bytes in {files} files, {n} repos");
                let t = Instant::now();
                let local = graph_store::open_store(&db, graph_cli::shipped_extractors()).unwrap();
                println!("reopen: {:.3} s", t.elapsed().as_secs_f64());
                let infos = local.describe(None, None).unwrap();
                let tokens: usize = infos
                    .iter()
                    .flat_map(|r| r.languages.values())
                    .map(|l| l.tokens)
                    .sum();
                let files: usize = infos.iter().map(|r| r.files).sum();
                let langs: std::collections::BTreeSet<&String> =
                    infos.iter().flat_map(|r| r.languages.keys()).collect();
                println!(
                    "indexed: {tokens} tokens, {files} files, languages {langs:?}; db {} B",
                    std::fs::metadata(&db).unwrap().len()
                );
                state["tokens_at"][n.to_string()] = json!(tokens);
                save(&state);
                println!("embedded ingest: {secs:.3} s (grown, cumulative)");
            }
            "one" => {
                let one = dir.join("one");
                let flags = mflags(&["--log-keep-entries", "0"]);
                let mut node = if from == 0 {
                    let mut f = flags.clone();
                    f.push("--bootstrap");
                    let nd = Node::start(1, &one, "127.0.0.1:0", &f);
                    state["one"]["addr"] = json!(nd.addr);
                    nd
                } else {
                    Node::resume(1, &one, state["one"]["addr"].as_str().unwrap(), &flags)
                };
                wait_long("node 1 to lead", Duration::from_secs(600), || {
                    (node.leader() == Some(1)).then_some(())
                });
                let a0 = node.apply_secs();
                let t = Instant::now();
                index_units(&node.server(), &root, new);
                let seg = t.elapsed().as_secs_f64();
                let apply = state["one"]["apply"].as_f64().unwrap_or(0.0) + node.apply_secs() - a0;
                let secs = secs_of(&state, target) + seg;
                state["one"]["units"] = json!(n);
                state["one"]["secs"] = json!(secs);
                state["one"]["apply"] = json!(apply);
                save(&state);
                let emb = state["embedded_secs_at"][n.to_string()].as_f64().unwrap();
                println!("1-node segment: {seg:.3} s for {} units", new.len());
                println!(
                    "1-node ingest via --server: {secs:.3} s ({:.0}% of embedded speed; ADR trigger < 50%)",
                    100.0 * emb / secs
                );
                println!("profile 1-node node 1: encode 0 s, commit 0 s, apply {apply:.3} s (grown, cumulative)");
                if learner {
                    let target_idx = node.applied();
                    let t = Instant::now();
                    let mut attempt = 0;
                    // The explicit snapshot can outlast the server's 600 s
                    // wait at this scale (one build alone can take that long):
                    // keep asking until one covers the applied index; time
                    // from the first request.
                    loop {
                        attempt += 1;
                        let mut child = cmd()
                            .args(["--server", &node.addr, "cluster", "snapshot", "--json"])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .spawn()
                            .unwrap();
                        let covered = loop {
                            let at = node
                                .status()
                                .and_then(|s| s["snapshot_index"].as_u64())
                                .unwrap_or(0);
                            if at >= target_idx {
                                break true;
                            }
                            if child.try_wait().unwrap().is_some() {
                                break false;
                            }
                            assert!(
                                t.elapsed() < Duration::from_secs(12 * 3600),
                                "no snapshot after 12 h"
                            );
                            std::thread::sleep(Duration::from_secs(1));
                        };
                        let _ = child.wait();
                        if covered {
                            break;
                        }
                    }
                    println!(
                        "snapshot request attempts: {attempt} (total {:.3} s)",
                        t.elapsed().as_secs_f64()
                    );
                    println!(
                        "snapshot build: {:.3} s (at or above {target_idx})",
                        t.elapsed().as_secs_f64()
                    );
                    let st = node.status().unwrap();
                    println!(
                        "after snapshot+purge: log_bytes={} store_bytes={}",
                        st["log_bytes"], st["store_bytes"]
                    );
                    let target_idx = node.applied();
                    let id = 100 + state["learners"].as_u64().unwrap_or(0);
                    state["learners"] = json!(id - 99);
                    save(&state);
                    let ldir = dir.join("learner");
                    let _ = std::fs::remove_dir_all(&ldir);
                    let t = Instant::now();
                    let l = Node::start(
                        id,
                        &ldir,
                        "127.0.0.1:0",
                        &["--join", &node.addr, "--standby"],
                    );
                    let joined = t.elapsed().as_secs_f64();
                    wait_long(
                        "the learner to install",
                        Duration::from_secs(12 * 3600),
                        || (l.applied() >= target_idx).then_some(()),
                    );
                    println!(
                        "snapshot transfer + install on a new learner: joined after {joined:.3} s, applied \
                         {target_idx} after {:.3} s",
                        t.elapsed().as_secs_f64()
                    );
                    // Remove it while it still answers, so the next point
                    // does not inherit a dead member.
                    ok(&["--server", &node.addr, "cluster", "remove", &id.to_string()]);
                    drop(l);
                    std::fs::remove_dir_all(&ldir).ok();
                } else {
                    let st = node.status().unwrap();
                    println!(
                        "1-node status: log_bytes={} store_bytes={}",
                        st["log_bytes"], st["store_bytes"]
                    );
                }
                node.shutdown();
            }
            "three" => {
                let dirs: Vec<PathBuf> = (1..=3).map(|i| dir.join(format!("c{i}"))).collect();
                let nodes: Vec<Node> = if from == 0 {
                    let mut f = mflags(&[]);
                    f.push("--bootstrap");
                    let n1 = Node::start(1, &dirs[0], "127.0.0.1:0", &f);
                    wait_for("node 1 to lead", || (n1.leader() == Some(1)).then_some(()));
                    let mut j = mflags(&["--auto-promote"]);
                    j.extend(["--join", n1.addr.as_str()]);
                    let n2 = Node::start(2, &dirs[1], "127.0.0.1:0", &j);
                    let n3 = Node::start(3, &dirs[2], "127.0.0.1:0", &j);
                    wait_for("three voters", || (voters(&n1).len() == 3).then_some(()));
                    state["three"]["addrs"] = json!([n1.addr, n2.addr, n3.addr]);
                    vec![n1, n2, n3]
                } else {
                    let addrs: Vec<String> = state["three"]["addrs"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|a| a.as_str().unwrap().to_string())
                        .collect();
                    (0..3)
                        .map(|i| Node::resume(i as u64 + 1, &dirs[i], &addrs[i], &mflags(&[])))
                        .collect()
                };
                let find_leader = || {
                    let id = wait_long("a leader", Duration::from_secs(600), || {
                        nodes.iter().find_map(|n| n.leader())
                    });
                    (id - 1) as usize
                };
                let mut li = find_leader();
                let t = Instant::now();
                // The client rides out a leader change mid-ingest itself
                // (#410); only a write deadline (exit 4: no leader for that
                // long) is retried here, through the new leader. Files
                // already stored are skipped; the time lost stays in. Any
                // other failure fails the run.
                for (org, unit) in new {
                    let repo = unit.trim_matches('/').replace(['/', '\\'], ".");
                    let dir = root.join(unit);
                    let mut tries = 0;
                    loop {
                        tries += 1;
                        let o = run(&[
                            "--server",
                            &nodes[li].addr,
                            "index",
                            "--org",
                            org,
                            "--repo",
                            &repo,
                            "--no-progress",
                            dir.to_str().unwrap(),
                        ]);
                        if o.status.success() {
                            break;
                        }
                        assert_eq!(
                            o.status.code(),
                            Some(4),
                            "{repo}: index failed: {}",
                            text(&o.stderr)
                        );
                        println!(
                            "3-node index retry: {repo} attempt {tries} failed: {}",
                            text(&o.stderr).lines().last().unwrap_or("")
                        );
                        assert!(tries < 5, "{repo}: index failed {tries} times");
                        std::thread::sleep(Duration::from_secs(5));
                        li = find_leader();
                    }
                }
                let ln = &nodes[li];
                let seg = t.elapsed().as_secs_f64();
                let secs = secs_of(&state, target) + seg;
                state["three"]["units"] = json!(n);
                state["three"]["secs"] = json!(secs);
                save(&state);
                let emb = state["embedded_secs_at"][n.to_string()].as_f64().unwrap();
                println!("3-node segment: {seg:.3} s for {} units", new.len());
                println!(
                    "3-node ingest via the leader: {secs:.3} s ({:.0}% of embedded speed; ADR trigger < 50%)",
                    100.0 * emb / secs
                );
                let c = committed(ln);
                for nd in &nodes {
                    wait_long("followers to apply", Duration::from_secs(6 * 3600), || {
                        (nd.applied() >= c).then_some(())
                    });
                }
                for mut nd in nodes {
                    nd.shutdown();
                }
            }
            other => panic!("unknown target {other}"),
        }
    }
}

/// Every file under `p`, `.git` skipped.
fn walkdir_files(p: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                if e.file_name() != ".git" {
                    stack.push(p);
                }
            } else {
                out.push(p);
            }
        }
    }
    out
}

/// Bytes and files under `p`, `.git` skipped.
fn tree_size(p: &Path) -> (u64, u64) {
    walkdir_files(p).iter().fold((0, 0), |a, f| {
        (a.0 + f.metadata().map_or(0, |m| m.len()), a.1 + 1)
    })
}

/// A voter that lost its data directory and is started with `--join` does
/// not vote before a leader accepted it: its vote would make node 3 the
/// leader, which lacks a write that nodes 1 and 2 acknowledged.
#[test]
fn an_emptied_voter_that_joins_costs_no_acknowledged_write() {
    let d = tempfile::tempdir().unwrap();
    let dir = |i: u64| d.path().join(format!("n{i}"));
    let mut n1 = Node::start(1, &dir(1), "127.0.0.1:0", &["--bootstrap"]);
    wait_for("node 1 to elect itself", || {
        (n1.leader() == Some(1)).then_some(())
    });
    let n1_addr = n1.addr.clone();
    let join = ["--join", n1_addr.as_str(), "--auto-promote"];
    let mut n2 = Node::start(2, &dir(2), "127.0.0.1:0", &join);
    let mut n3 = Node::start(3, &dir(3), "127.0.0.1:0", &join);
    for n in [&n1, &n2, &n3] {
        wait_for("three voters", || (voters(n) == [1, 2, 3]).then_some(()));
    }
    let write = |n: &Node, repo: &str| {
        let src = d.path().join(repo);
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.rs"), format!("pub fn in_{repo}() {{}}\n")).unwrap();
        ok(&[
            "--server",
            &n.addr,
            "index",
            "--org",
            "o",
            "--repo",
            repo,
            "--no-progress",
            src.to_str().unwrap(),
        ]);
    };
    write(&n1, "before");
    wait_applied(&n3, committed(&n1));
    n3.shutdown();
    write(&n1, "acknowledged");
    n2.kill();
    n1.kill();
    std::fs::remove_dir_all(&n2.dir).unwrap();
    n3.restart(&[]);
    let n2_dir = n2.dir.to_str().unwrap().to_string();
    let mut args = vec!["serve", "--data-dir", &n2_dir, "--node-id", "2"];
    args.extend(["--listen", &n2.addr, "--join", &n3.addr]);
    args.extend(["--join-timeout", "6s", "--min-free-disk", "1"]);
    args.extend(RAFT_TIMING);
    let o = run_bounded(&args);
    assert!(!o.status.success());
    let refused = text(&o.stderr);
    n1.restart(&[]);
    wait_for("a leader", || n1.leader().filter(|l| [1, 3].contains(l)));
    write(&n1, "after");
    wait_applied(&n3, committed(&n1));
    for n in [&n1, &n3] {
        let repos = ok(&["--server", &n.addr, "describe", "--read", "local"]);
        for want in ["before", "acknowledged", "after"] {
            assert!(repos.contains(want), "node {}: {want}: {repos}", n.id);
        }
    }
    assert!(refused.contains("could not join"), "{refused}");
}
