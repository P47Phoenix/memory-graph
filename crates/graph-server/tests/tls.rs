//! TLS on the wire (ADR 0016) against an in-process server: a TLS
//! `RemoteStore`, mTLS, certificate reload, the start-up refusals, a
//! plaintext client, and a slow handshake that does not stall accepts.
use graph_client::tls::{self as ctls, TlsClient, TlsOptions};
use graph_client::{ClientConfig, RemoteStore};
use graph_server::testing::TestServer;
use graph_server::tls::TlsConfig;
use graph_store::{Store, StoreError, StoreRead};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

mod support;
use support::{cert, key};

fn tls_server(db: &Path, tls: TlsConfig) -> Result<TestServer, StoreError> {
    TestServer::try_start_with(db, vec![], |cfg| cfg.tls = Some(tls))
}

fn client(ts: &TestServer, opts: TlsOptions) -> Result<RemoteStore, StoreError> {
    let mut cfg = ClientConfig::new(format!("https://{}", ts.endpoint()));
    cfg.tls = Some(TlsClient::from_options(&opts).expect("client TLS options"));
    cfg.connect_timeout = Duration::from_secs(5);
    RemoteStore::connect(cfg)
}

fn trusting(ca: &str) -> TlsOptions {
    TlsOptions {
        ca: Some(cert(ca)),
        ..TlsOptions::default()
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// [`graph_server::testing::tcp_connect`], as a tokio stream.
fn tokio_tcp(addr: std::net::SocketAddr) -> tokio::net::TcpStream {
    let s = graph_server::testing::tcp_connect(addr).unwrap();
    s.set_nonblocking(true).unwrap();
    tokio::net::TcpStream::from_std(s).unwrap()
}

/// The leaf certificate a fresh TLS connection to `addr` is shown.
fn served_leaf(addr: std::net::SocketAddr) -> Vec<u8> {
    runtime().block_on(async {
        let roots = ctls::roots_from_pem(&std::fs::read(cert("ca-p256")).unwrap()).unwrap();
        let cfg = ctls::client_config(roots, None).unwrap();
        let tcp = tokio_tcp(addr);
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let s = tokio_rustls::TlsConnector::from(cfg)
            .connect(name, tcp)
            .await
            .expect("handshake");
        s.get_ref().1.peer_certificates().unwrap()[0].to_vec()
    })
}

fn leaf_of(name: &str) -> Vec<u8> {
    ctls::parse_certs(&std::fs::read(cert(name)).unwrap()).unwrap()[0].to_vec()
}

#[test]
fn a_tls_server_answers_a_tls_client() {
    let d = tempfile::tempdir().unwrap();
    let ts = tls_server(
        &d.path().join("g.redb"),
        TlsConfig::new(cert("server-p256"), key("server-p256")),
    )
    .unwrap();
    let c = client(&ts, trusting("ca-p256")).unwrap();
    c.index_bytes("o", "r", "a.rs", b"fn alpha() {}", None)
        .unwrap();
    let repos = c.describe(None, None).unwrap();
    assert_eq!(repos.len(), 1, "{repos:?}");
    // An Ed25519 identity works too.
    let d2 = tempfile::tempdir().unwrap();
    let ts2 = tls_server(
        &d2.path().join("g.redb"),
        TlsConfig::new(cert("server-ed25519"), key("server-ed25519")),
    )
    .unwrap();
    client(&ts2, trusting("ca-ed25519"))
        .unwrap()
        .describe(None, None)
        .unwrap();
}

#[test]
fn a_wrong_ca_or_a_plaintext_client_is_a_tls_error() {
    let d = tempfile::tempdir().unwrap();
    let ts = tls_server(
        &d.path().join("g.redb"),
        TlsConfig::new(cert("server-p256"), key("server-p256")),
    )
    .unwrap();
    match client(&ts, trusting("other-ca")) {
        Err(StoreError::Tls(m)) => assert!(m.contains("--tls-ca"), "{m}"),
        other => panic!("expected a TLS error, got {:?}", other.err()),
    }
    let mut plain = ClientConfig::new(ts.endpoint());
    plain.connect_timeout = Duration::from_secs(5);
    match RemoteStore::connect(plain) {
        Err(StoreError::Tls(m)) => assert!(m.contains("https://"), "{m}"),
        other => panic!("expected a TLS error, got {:?}", other.err()),
    }
    let failures = ts.running().unwrap().auth().tls_failure_counts();
    let n = |r: &str| failures.iter().find(|(k, _)| *k == r).unwrap().1;
    assert!(n("plaintext") >= 1, "{failures:?}");
    assert!(n("certificate") + n("handshake") >= 1, "{failures:?}");
}

#[test]
fn mtls_needs_a_client_certificate_from_the_ca() {
    let d = tempfile::tempdir().unwrap();
    let mut tls = TlsConfig::new(cert("server-p256"), key("server-p256"));
    tls.client_ca = Some(cert("ca-p256"));
    let ts = tls_server(&d.path().join("g.redb"), tls).unwrap();
    assert!(
        matches!(client(&ts, trusting("ca-p256")), Err(StoreError::Tls(_))),
        "no client certificate"
    );
    let with = |name: &str| TlsOptions {
        client_cert: Some(cert(name)),
        client_key: Some(key(name)),
        ..trusting("ca-p256")
    };
    assert!(
        matches!(client(&ts, with("other-client")), Err(StoreError::Tls(_))),
        "a client certificate from another CA"
    );
    client(&ts, with("client-p256"))
        .unwrap()
        .describe(None, None)
        .unwrap();
}

#[test]
fn a_reloaded_certificate_serves_new_connections_and_old_ones_keep_working() {
    let d = tempfile::tempdir().unwrap();
    let (c, k) = (d.path().join("tls.crt"), d.path().join("tls.key"));
    std::fs::copy(cert("server-p256"), &c).unwrap();
    std::fs::copy(key("server-p256"), &k).unwrap();
    let ts = tls_server(&d.path().join("g.redb"), TlsConfig::new(&c, &k)).unwrap();
    let old = client(&ts, trusting("ca-p256")).unwrap();
    old.describe(None, None).unwrap();
    assert_eq!(served_leaf(ts.addr()), leaf_of("server-p256"));

    std::fs::copy(cert("server2-p256"), &c).unwrap();
    std::fs::copy(key("server2-p256"), &k).unwrap();
    ts.running().unwrap().auth().reload_now();
    assert_eq!(served_leaf(ts.addr()), leaf_of("server2-p256"));
    old.describe(None, None)
        .expect("the old connection survives");
    client(&ts, trusting("ca-p256"))
        .unwrap()
        .describe(None, None)
        .unwrap();

    // A broken pair on disk keeps the last good one.
    std::fs::copy(key("server-p256"), &k).unwrap();
    ts.running().unwrap().auth().reload_now();
    assert_eq!(served_leaf(ts.addr()), leaf_of("server2-p256"));
}

#[test]
fn bad_identities_are_refused_at_start() {
    let d = tempfile::tempdir().unwrap();
    let refused = |c: &str, k: &str, want: &str| match tls_server(
        &d.path().join("g.redb"),
        TlsConfig::new(cert(c), key(k)),
    ) {
        Err(StoreError::Tls(m)) => assert!(m.contains(want), "{c}/{k}: {m}"),
        Err(e) => panic!("{c}/{k}: not a TLS error: {e}"),
        Ok(_) => panic!("{c}/{k}: started"),
    };
    refused("rsa", "rsa", "RSA");
    refused("server-p256", "server2-p256", "key");
    refused("expired-p256", "expired-p256", "expired");
    // A P-256 leaf whose chain carries an RSA intermediate.
    refused("chain-rsa-int", "leaf-under-rsa", "RSA");
    // An ECDSA-signed P-256 leaf (clean on its own) under a P-256
    // intermediate that an RSA CA signed: only the chain check sees it.
    refused(
        "chain-rsa-mid",
        "leaf-under-p256-int",
        "certificate 2 of the chain",
    );
}

#[test]
fn the_expiry_warning_window_is_thirty_days() {
    let id = ctls::load_identity(
        &std::fs::read(cert("server-p256")).unwrap(),
        &std::fs::read(key("server-p256")).unwrap(),
        SystemTime::now(),
    )
    .unwrap();
    let at = |secs: i64| SystemTime::UNIX_EPOCH + Duration::from_secs(secs as u64);
    assert!(ctls::expiry_warning(id.not_after, at(id.not_after - 29 * 86_400)).is_some());
    assert!(ctls::expiry_warning(id.not_after, at(id.not_after - 31 * 86_400)).is_none());
}

/// Connections that never send a ClientHello do not hold up others: each
/// handshake has its own task (and a 10 s limit).
#[test]
fn a_slow_handshake_does_not_stall_accepts() {
    let d = tempfile::tempdir().unwrap();
    let ts = tls_server(
        &d.path().join("g.redb"),
        TlsConfig::new(cert("server-p256"), key("server-p256")),
    )
    .unwrap();
    // More silent connections than the accept queue holds.
    let silent: Vec<std::net::TcpStream> = (0..100)
        .map(|_| graph_server::testing::tcp_connect(ts.addr()).unwrap())
        .collect();
    let t0 = Instant::now();
    client(&ts, trusting("ca-p256"))
        .unwrap()
        .describe(None, None)
        .unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "a client waited {:?} behind silent connections",
        t0.elapsed()
    );
    drop(silent);
}

/// Handshakes are capped (ADR 0016 D7): connections over the cap are
/// closed and counted `overload`, silent ones are dropped after the
/// handshake timeout and counted `timeout`, and a real client connects
/// once the silent ones have timed out.
#[test]
fn handshakes_are_capped_and_timed_out() {
    let d = tempfile::tempdir().unwrap();
    let mut tls = TlsConfig::new(cert("server-p256"), key("server-p256"));
    tls.handshake_timeout = Duration::from_millis(500);
    tls.max_handshakes = 4;
    let ts = tls_server(&d.path().join("g.redb"), tls).unwrap();
    let silent: Vec<std::net::TcpStream> = (0..12)
        .map(|_| graph_server::testing::tcp_connect(ts.addr()).unwrap())
        .collect();
    let count = |r: &str| {
        let f = ts.running().unwrap().auth().tls_failure_counts();
        f.iter().find(|(k, _)| *k == r).unwrap().1
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while (count("overload") < 1 || count("timeout") < 4) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(count("overload") >= 1, "overload {}", count("overload"));
    assert!(count("timeout") >= 4, "timeout {}", count("timeout"));
    client(&ts, trusting("ca-p256"))
        .unwrap()
        .describe(None, None)
        .unwrap();
    drop(silent);
}

/// `--mcp-listen` serves HTTPS with the same certificate (ADR 0016 D8),
/// ALPN `http/1.1`; plaintext HTTP to it is not answered.
#[test]
fn mcp_is_served_over_https_with_the_same_certificate() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let d = tempfile::tempdir().unwrap();
    let ts = TestServer::try_start_with(&d.path().join("g.redb"), vec![], |cfg| {
        cfg.tls = Some(TlsConfig::new(cert("server-p256"), key("server-p256")));
        cfg.mcp = Some(graph_server::mcp::McpConfig::new(
            "127.0.0.1:0".parse().unwrap(),
        ));
    })
    .unwrap();
    let mcp = ts.running().unwrap().mcp_addr.expect("mcp bound");
    let reply = runtime().block_on(async {
        let roots = ctls::roots_from_pem(&std::fs::read(cert("ca-p256")).unwrap()).unwrap();
        let mut cfg = (*ctls::client_config(roots, None).unwrap()).clone();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let tcp = tokio_tcp(mcp);
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut s = tokio_rustls::TlsConnector::from(Arc::new(cfg))
            .connect(name, tcp)
            .await
            .expect("handshake");
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;
        let req = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost:{}\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            mcp.port(),
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out).await;
        String::from_utf8_lossy(&out).into_owned()
    });
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert!(reply.contains("protocolVersion"), "{reply}");
    use std::io::{Read, Write};
    let mut plain = graph_server::testing::tcp_connect(mcp).unwrap();
    plain
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let _ = plain.write_all(b"GET /mcp HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let mut buf = Vec::new();
    let _ = plain.read_to_end(&mut buf);
    assert!(
        !buf.starts_with(b"HTTP/"),
        "{:?}",
        String::from_utf8_lossy(&buf)
    );
}

/// Each TLS listener has its own handshake cap (#403): idle sockets that
/// fill the MCP listener's cap do not refuse a handshake on the gRPC port
/// (which also carries Raft).
#[test]
fn a_full_mcp_handshake_cap_does_not_block_grpc() {
    let d = tempfile::tempdir().unwrap();
    let ts = TestServer::try_start_with(&d.path().join("g.redb"), vec![], |cfg| {
        let mut tls = TlsConfig::new(cert("server-p256"), key("server-p256"));
        tls.max_handshakes = 2;
        tls.handshake_timeout = Duration::from_secs(60);
        cfg.tls = Some(tls);
        cfg.mcp = Some(graph_server::mcp::McpConfig::new(
            "127.0.0.1:0".parse().unwrap(),
        ));
    })
    .unwrap();
    let mcp = ts.running().unwrap().mcp_addr.expect("mcp bound");
    let count = |r: &str| {
        let f = ts.running().unwrap().auth().tls_failure_counts();
        f.iter().find(|(k, _)| *k == r).unwrap().1
    };
    // Silent sockets: they hold the MCP cap (for the 60 s timeout).
    let silent: Vec<std::net::TcpStream> = (0..6)
        .map(|_| graph_server::testing::tcp_connect(mcp).unwrap())
        .collect();
    let deadline = Instant::now() + Duration::from_secs(20);
    while count("overload") < 4 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    // 6 sockets, a cap of 2: 4 refused, 2 hold the cap.
    assert_eq!(count("overload"), 4, "the MCP cap is full");
    let before = count("overload");
    client(&ts, trusting("ca-p256"))
        .expect("a gRPC handshake while the MCP cap is full")
        .describe(None, None)
        .unwrap();
    assert_eq!(count("overload"), before, "no gRPC connection was refused");
    drop(silent);
}
