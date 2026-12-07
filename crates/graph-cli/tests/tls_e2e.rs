//! TLS on the wire through the real binary (ADR 0016 D10): a TLS `serve`
//! indexed and searched over `https://`, health the way a container
//! HEALTHCHECK runs it (env variables only), exit 10 for every TLS
//! failure (wrong CA, plaintext either way, a refused identity), and a TLS
//! cluster that forms, replicates and refuses a plaintext joiner.
mod common;

use common::readiness::{start_serve, StartOptions};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_memory-graph");

fn fx(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/tls")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

fn ca() -> &'static str {
    Box::leak(fx("ca-p256.crt").into_boxed_str())
}

fn cmd() -> Command {
    let mut c = Command::new(BIN);
    for v in [
        "MEMORY_GRAPH_SERVER",
        "MEMORY_GRAPH_READ",
        "MEMORY_GRAPH_CONFIG",
        "MEMORY_GRAPH_TLS_CA",
        "MEMORY_GRAPH_TLS_SERVER_NAME",
        "MEMORY_GRAPH_TLS_CLIENT_CERT",
        "MEMORY_GRAPH_TLS_CLIENT_KEY",
        "MEMORY_GRAPH_WRITE_DEADLINE",
    ] {
        c.env_remove(v);
    }
    c.env("MEMORY_GRAPH_LOCK_WAIT_MS", "300");
    c
}

fn run(args: &[&str]) -> Output {
    cmd().args(args).output().unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn ok(args: &[&str]) -> String {
    let o = run(args);
    assert!(o.status.success(), "{args:?}: {}", text(&o));
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn tls_flags() -> Vec<String> {
    vec![
        "--tls-cert".into(),
        fx("server-p256.crt"),
        "--tls-key".into(),
        fx("server-p256.TEST-ONLY.key"),
    ]
}

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A TLS `serve` (`extra` after the TLS flags); its address.
fn serve(target: &[&str], extra: &[&str]) -> (Proc, String) {
    let mut c = cmd();
    c.arg("serve")
        .args(target)
        .args(tls_flags())
        .args(["--listen", "127.0.0.1:0"])
        .args(extra);
    let s = start_serve(
        c,
        StartOptions {
            tls_ca: Some(ca()),
            echo_stderr: false,
            ..StartOptions::default()
        },
    );
    (Proc(s.child), s.addr)
}

#[test]
fn a_tls_server_end_to_end() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("lib.rs"), "fn alpha() { beta(); }\n").unwrap();
    let db = d.path().join("g.redb");
    let (_p, addr) = serve(&["--db", db.to_str().unwrap()], &[]);
    let https = format!("https://{addr}");
    let ca = fx("ca-p256.crt");
    let t = ["--server", &https, "--tls-ca", &ca];
    let mut a = t.to_vec();
    a.extend([
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        "--no-progress",
        src.to_str().unwrap(),
    ]);
    ok(&a);
    let mut a = t.to_vec();
    a.extend(["search", "alpha"]);
    assert!(ok(&a).contains("alpha"));

    // A container HEALTHCHECK: env variables only, by name.
    let o = cmd()
        .env(
            "MEMORY_GRAPH_SERVER",
            format!("https://localhost:{}", port(&addr)),
        )
        .env("MEMORY_GRAPH_TLS_CA", &ca)
        .arg("health")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));

    // Every TLS failure is exit 10, with the fix in the message.
    let exit10 = |args: &[&str], want: &str| {
        let o = run(args);
        assert_eq!(o.status.code(), Some(10), "{args:?}: {}", text(&o));
        assert!(text(&o).contains(want), "{args:?}: {}", text(&o));
    };
    let other = fx("other-ca.crt");
    exit10(
        &["--server", &https, "--tls-ca", &other, "describe"],
        "--tls-ca",
    );
    exit10(&["--server", &addr, "describe"], "https://");
    exit10(&["--server", &addr, "health"], "https://");
    exit10(
        &[
            "--server",
            &https,
            "--tls-ca",
            &ca,
            "--tls-server-name",
            "elsewhere.example",
            "describe",
        ],
        "--tls-server-name",
    );

    // A TLS client against a plaintext server.
    let plain_db = d.path().join("p.redb");
    let mut c = cmd();
    c.args(["serve", "--db"])
        .arg(&plain_db)
        .args(["--listen", "127.0.0.1:0"]);
    let plain = start_serve(
        c,
        StartOptions {
            echo_stderr: false,
            ..StartOptions::default()
        },
    );
    let _plain = Proc(plain.child);
    exit10(
        &[
            "--server",
            &format!("https://{}", plain.addr),
            "--tls-ca",
            &ca,
            "describe",
        ],
        "does not speak TLS",
    );
}

fn port(addr: &str) -> &str {
    addr.rsplit(':').next().unwrap()
}

#[test]
fn serve_refuses_bad_tls_settings() {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("g.redb");
    let db = db.to_str().unwrap();
    let serve_with = |flags: &[String]| -> Output {
        cmd()
            .args(["serve", "--db", db, "--listen", "127.0.0.1:0"])
            .args(flags)
            .output()
            .unwrap()
    };
    let pair = |c: &str, k: &str| vec!["--tls-cert".into(), fx(c), "--tls-key".into(), fx(k)];
    // Only one of the pair: a usage error.
    let o = serve_with(&["--tls-cert".into(), fx("server-p256.crt")]);
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));
    for (flags, want) in [
        (pair("rsa.crt", "rsa.TEST-ONLY.key"), "RSA"),
        (pair("server-p256.crt", "server2-p256.TEST-ONLY.key"), "key"),
        (
            pair("expired-p256.crt", "expired-p256.TEST-ONLY.key"),
            "expired",
        ),
        (
            [
                tls_flags(),
                vec!["--advertise".into(), "http://127.0.0.1:1".into()],
            ]
            .concat(),
            "names plaintext",
        ),
    ] {
        let o = serve_with(&flags);
        assert_eq!(o.status.code(), Some(10), "{flags:?}: {}", text(&o));
        assert!(text(&o).contains(want), "{flags:?}: {}", text(&o));
    }
    // A cluster node needs a CA to verify its peers with.
    let o = cmd()
        .arg("serve")
        .arg("--data-dir")
        .arg(d.path().join("n1"))
        .args(["--bootstrap", "--listen", "127.0.0.1:0"])
        .args(tls_flags())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(10), "{}", text(&o));
    assert!(text(&o).contains("--tls-ca"), "{}", text(&o));
}

/// Wait for `probe` (a hard limit), panicking with `what`.
fn wait_for(what: &str, mut probe: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while !probe() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_tls_cluster_forms_replicates_and_refuses_a_plaintext_joiner() {
    let d = tempfile::tempdir().unwrap();
    let ca = fx("ca-p256.crt");
    let dir = |i: u32| -> PathBuf { d.path().join(format!("n{i}")) };
    let node = |i: u32, extra: &[&str]| {
        let mut args = vec!["--data-dir", dir(i).to_str().unwrap()]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
        args.extend(["--node-id".into(), i.to_string()]);
        args.extend(["--tls-ca".into(), ca.clone()]);
        args.extend(["--min-free-disk".into(), "1".into()]);
        args.extend(extra.iter().map(|s| s.to_string()));
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        serve(&refs, &[])
    };
    let (n1, a1) = node(1, &["--bootstrap"]);
    let h1 = format!("https://{a1}");
    let t1 = ["--server", h1.as_str(), "--tls-ca", ca.as_str()];
    wait_for("node 1 to lead", || {
        let mut a = t1.to_vec();
        a.extend(["cluster", "leader"]);
        run(&a).status.success()
    });
    // A joiner given the bare address dials it with its own (TLS) scheme.
    let (_n2, a2) = node(2, &["--join", &a1, "--auto-promote"]);
    let h2 = format!("https://{a2}");
    let t2 = ["--server", h2.as_str(), "--tls-ca", ca.as_str()];
    let (_n3, _a3) = node(3, &["--join", &a1, "--auto-promote"]);
    wait_for("three voters", || {
        let mut a = t1.to_vec();
        a.extend(["cluster", "status", "--json"]);
        let o = run(&a);
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&o.stdout) else {
            return false;
        };
        v["members"]
            .as_array()
            .is_some_and(|m| m.iter().filter(|m| m["role"] == "voter").count() == 3)
    });

    let src = d.path().join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("lib.rs"), "fn gamma() {}\n").unwrap();
    // A write through the follower is forwarded to the leader over TLS.
    let mut a = t2.to_vec();
    a.extend([
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        "--no-progress",
        src.to_str().unwrap(),
    ]);
    ok(&a);
    wait_for("node 1 to have the write", || {
        let mut a = t1.to_vec();
        a.extend(["search", "gamma"]);
        let o = run(&a);
        o.status.success() && String::from_utf8_lossy(&o.stdout).contains("gamma")
    });

    // A plaintext node cannot join a TLS cluster: terminal, exit 10.
    let t0 = Instant::now();
    let o = cmd()
        .arg("serve")
        .arg("--data-dir")
        .arg(dir(4))
        .args(["--node-id", "4", "--listen", "127.0.0.1:0", "--join", &a1])
        .args(["--min-free-disk", "1", "--join-timeout", "60s"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(10), "{}", text(&o));
    assert!(text(&o).contains("TLS"), "{}", text(&o));
    assert!(
        t0.elapsed() < Duration::from_secs(30),
        "the refusal was retried for {:?}",
        t0.elapsed()
    );

    // Fail over: kill the leader; the survivors elect one over TLS and
    // take a write through node 2.
    drop(n1);
    wait_for("a new leader", || {
        let mut a = t2.to_vec();
        a.extend(["cluster", "leader", "--json"]);
        let o = run(&a);
        serde_json::from_slice::<serde_json::Value>(&o.stdout)
            .ok()
            .and_then(|v| v["leader_id"].as_u64())
            .is_some_and(|id| id != 1)
    });
    std::fs::write(src.join("more.rs"), "fn delta() {}\n").unwrap();
    let mut a = t2.to_vec();
    a.extend([
        "--write-deadline",
        "60s",
        "index",
        "--org",
        "o",
        "--repo",
        "r",
        "--no-progress",
        src.to_str().unwrap(),
    ]);
    ok(&a);
    let mut a = t2.to_vec();
    a.extend(["search", "delta"]);
    assert!(ok(&a).contains("delta"));
}

/// Auth over TLS (ADR 0016 D5): with `--auth-tokens` and TLS, a
/// non-loopback `--advertise` needs no `--insecure-transport`, and a
/// token over `https://` is accepted (no token: exit 8).
#[test]
fn auth_over_tls_needs_no_insecure_transport() {
    let d = tempfile::tempdir().unwrap();
    let tokens = d.path().join("tokens.toml");
    let o = cmd()
        .args([
            "auth",
            "new-token",
            "--id",
            "ci",
            "--role",
            "write",
            "--append",
        ])
        .arg(&tokens)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let token_file = d.path().join("ci.token");
    std::fs::write(&token_file, String::from_utf8_lossy(&o.stdout).trim()).unwrap();
    let db = d.path().join("g.redb");
    let (_p, addr) = serve(
        &["--db", db.to_str().unwrap()],
        &[
            "--auth-tokens",
            tokens.to_str().unwrap(),
            // Not loopback: refused without TLS unless --insecure-transport.
            "--advertise",
            "10.0.0.1:7000", // wildcard-ok: an advertised address, nothing binds it
        ],
    );
    let https = format!("https://{addr}");
    let ca = fx("ca-p256.crt");
    let o = run(&["--server", &https, "--tls-ca", &ca, "describe"]);
    assert_eq!(o.status.code(), Some(8), "{}", text(&o));
    ok(&[
        "--server",
        &https,
        "--tls-ca",
        &ca,
        "--token-file",
        token_file.to_str().unwrap(),
        "describe",
    ]);
}

/// A TLS node cannot join a plaintext cluster either: exit 10, at once.
#[test]
fn a_tls_joiner_is_refused_by_a_plaintext_cluster() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cmd();
    c.arg("serve")
        .arg("--data-dir")
        .arg(d.path().join("n1"))
        .args(["--node-id", "1", "--bootstrap", "--listen", "127.0.0.1:0"])
        .args(["--min-free-disk", "1"]);
    let s = start_serve(
        c,
        StartOptions {
            echo_stderr: false,
            ..StartOptions::default()
        },
    );
    let _n1 = Proc(s.child);
    let t0 = Instant::now();
    let o = cmd()
        .arg("serve")
        .arg("--data-dir")
        .arg(d.path().join("n2"))
        .args([
            "--node-id",
            "2",
            "--listen",
            "127.0.0.1:0",
            "--join",
            &s.addr,
        ])
        .args(["--min-free-disk", "1", "--join-timeout", "60s"])
        .args(tls_flags())
        .args(["--tls-ca", &fx("ca-p256.crt")])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(10), "{}", text(&o));
    assert!(text(&o).contains("does not speak TLS"), "{}", text(&o));
    assert!(t0.elapsed() < Duration::from_secs(30), "{:?}", t0.elapsed());
}

/// The image's HEALTHCHECK (`memory-graph health` with no server) asks
/// 127.0.0.1:7000, over https:// when a TLS CA or server name is set in
/// the environment.
#[test]
fn health_with_no_server_asks_the_default_address() {
    let o = cmd().arg("health").output().unwrap();
    assert!(
        o.status.success() || text(&o).contains("server 127.0.0.1:7000"),
        "{}",
        text(&o)
    );
    let o = cmd()
        .env("MEMORY_GRAPH_TLS_CA", fx("ca-p256.crt"))
        .arg("health")
        .output()
        .unwrap();
    assert!(
        o.status.success() || text(&o).contains("https://127.0.0.1:7000"),
        "{}",
        text(&o)
    );
}
