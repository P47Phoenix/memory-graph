//! TLS on the server side (ADR 0016): `serve --tls-cert/--tls-key`
//! (`--tls-client-ca` for mTLS, `--tls-ca` for a cluster node's peers).
//!
//! * [`NodeTls::load`] reads and checks the PEM files before anything is
//!   bound (D2: unreadable or empty, RSA, key mismatch, expired leaf) and
//!   warns when the leaf expires within 30 days. Every refusal is a
//!   [`StoreError::Tls`] (the CLI exits 10).
//! * The files reload by content hash in the auth reload loop (D7): the
//!   server configurations and the peer client configuration sit behind an
//!   `ArcSwap` (a [`Source`]), each new connection takes the current one,
//!   and a bad new set is logged and the old one kept. Open connections are
//!   not re-handshaken. (The whole `ServerConfig` is swapped rather than a
//!   `ResolvesServerCert`: that also covers a reloaded `--tls-client-ca`.)
//! * [`incoming`] accepts on the gRPC listener: each handshake runs in its
//!   own task with a [`HANDSHAKE_TIMEOUT`] and finished streams reach tonic
//!   through a bounded channel, so a slow client never stalls the accept
//!   loop (D7). The MCP listener has a task per connection already and
//!   runs [`handshake`] there.
//! * A client that sends plaintext to a TLS listener gets a TLS alert back
//!   before the close, so it can say "the server speaks TLS" (D8).
use crate::auth::{ParseFn, Reload, Source};
use crate::conn::ServerStream;
use graph_client::tls::{self as ctls, TlsClient};
use graph_store::StoreError;
use rustls::server::WebPkiClientVerifier;
use rustls::ServerConfig;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio_stream::wrappers::ReceiverStream;

/// How long a TLS handshake may take before the connection is dropped.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Handshakes in flight at once on each TLS listener of a node (#403):
/// the gRPC port (`--listen`, which carries Raft and, before the gRPC
/// server starts, the start-up health server) and `--mcp-listen` have a
/// cap each, so idle sockets on one cannot refuse handshakes on the
/// other. A connection over its listener's cap is closed at once
/// (`reason="overload"`), so idle sockets cannot pile up tasks without
/// bound.
pub const MAX_HANDSHAKES: usize = 1024;

/// Finished handshakes waiting for tonic.
const ACCEPT_QUEUE: usize = 64;

/// The `serve` TLS flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsConfig {
    /// `--tls-cert`: the certificate chain (leaf first), PEM.
    pub cert: PathBuf,
    /// `--tls-key`: its private key, PEM (PKCS#8 or SEC1).
    pub key: PathBuf,
    /// `--tls-client-ca`: require client certificates signed by it (mTLS).
    pub client_ca: Option<PathBuf>,
    /// `--tls-ca`: the CA a cluster node trusts when it dials its peers
    /// (else `--tls-client-ca`, else the public roots).
    pub peer_ca: Option<PathBuf>,
    /// [`HANDSHAKE_TIMEOUT`]; shorter in tests.
    pub handshake_timeout: Duration,
    /// [`MAX_HANDSHAKES`], per listener; smaller in tests.
    pub max_handshakes: usize,
}

impl TlsConfig {
    pub fn new(cert: impl Into<PathBuf>, key: impl Into<PathBuf>) -> Self {
        Self {
            cert: cert.into(),
            key: key.into(),
            client_ca: None,
            peer_ca: None,
            handshake_timeout: HANDSHAKE_TIMEOUT,
            max_handshakes: MAX_HANDSHAKES,
        }
    }

    /// Refuse settings that would fail every handshake (#397): a zero
    /// `handshake_timeout` times out at once and a zero `max_handshakes`
    /// leaves no permit. Checked by [`NodeTls::load`].
    pub fn validate(&self) -> Result<(), StoreError> {
        if self.handshake_timeout.is_zero() {
            return Err(StoreError::Tls(
                "the TLS handshake timeout must be greater than zero".into(),
            ));
        }
        if self.max_handshakes == 0 {
            return Err(StoreError::Tls(
                "the TLS handshake cap (max_handshakes) must be at least 1".into(),
            ));
        }
        Ok(())
    }
}

/// The server configurations of one load of the files.
pub(crate) struct ServerTls {
    /// gRPC: ALPN `h2`.
    grpc: Arc<ServerConfig>,
    /// MCP (HTTP/1.1): ALPN `http/1.1`.
    http1: Arc<ServerConfig>,
    not_after: i64,
}

/// Why handshakes failed (`tls_handshake_failures_total{reason}`).
pub const FAILURE_REASONS: [&str; 5] = [
    "timeout",
    "plaintext",
    "certificate",
    "handshake",
    "overload",
];

/// A node's TLS state: the server side and the client side it dials its
/// peers with, both reloadable.
pub struct NodeTls {
    server: Source<ServerTls>,
    /// The client side, for a cluster node only (a `--db` server dials no
    /// peers, and does not reload a trust it never uses).
    peer: Option<Source<Arc<rustls::ClientConfig>>>,
    failures: [AtomicU64; FAILURE_REASONS.len()],
    /// The handshake cap of the gRPC port (ALPN h2) and of the MCP
    /// listener (ALPN http/1.1): one each, [`MAX_HANDSHAKES`].
    grpc_handshakes: Arc<tokio::sync::Semaphore>,
    http1_handshakes: Arc<tokio::sync::Semaphore>,
    timeout: Duration,
}

impl std::fmt::Debug for NodeTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeTls").finish_non_exhaustive()
    }
}

/// D2: RSA roots in a CA file are skipped (rustls-pure cannot verify
/// them); say how many, on every load and reload.
fn warn_rsa_skipped(flag: &str, p: &std::path::Path, skipped: usize) {
    if let Some(w) = ctls::rsa_skipped_warning(skipped) {
        eprintln!("memory-graph serve: WARNING: {}: {w}", label(flag, p));
        tracing::warn!(file = %p.display(), flag, skipped, "RSA CA certificates skipped");
    }
}

fn label(flag: &str, p: &std::path::Path) -> String {
    format!("{flag} `{}`", p.display())
}

fn server_parser(cfg: &TlsConfig) -> ParseFn<ServerTls> {
    let (cert, key, ca) = (cfg.cert.clone(), cfg.key.clone(), cfg.client_ca.clone());
    Box::new(move |files: &[Vec<u8>]| {
        let id = ctls::load_identity(&files[0], &files[1], SystemTime::now()).map_err(|e| {
            format!(
                "{} / {}: {e}",
                label("--tls-cert", &cert),
                label("--tls-key", &key)
            )
        })?;
        // On every load and reload: a renewed certificate that is close
        // to expiry is worth the same warning as one at start.
        if let Some(w) = ctls::expiry_warning(id.not_after, SystemTime::now()) {
            tracing::warn!(cert = %cert.display(), warning = %w, "TLS certificate expires soon");
        }
        let build = |alpn: &[u8]| -> Result<Arc<ServerConfig>, String> {
            let b = ServerConfig::builder_with_provider(ctls::provider())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(|e| e.to_string())?;
            let b = match (&ca, files.get(2)) {
                (Some(p), Some(pem)) => {
                    let (roots, skipped) = ctls::roots_from_pem_counted(pem)
                        .map_err(|e| format!("{}: {e}", label("--tls-client-ca", p)))?;
                    warn_rsa_skipped("--tls-client-ca", p, skipped);
                    let v = WebPkiClientVerifier::builder_with_provider(
                        Arc::new(roots),
                        ctls::provider(),
                    )
                    .build()
                    .map_err(|e| format!("{}: {e}", label("--tls-client-ca", p)))?;
                    b.with_client_cert_verifier(v)
                }
                _ => b.with_no_client_auth(),
            };
            let mut c = b
                .with_single_cert(id.chain.clone(), id.key())
                .map_err(|e| format!("{}: {e}", label("--tls-cert", &cert)))?;
            c.alpn_protocols = vec![alpn.to_vec()];
            Ok(Arc::new(c))
        };
        Ok(ServerTls {
            grpc: build(ctls::ALPN_H2)?,
            http1: build(b"http/1.1")?,
            not_after: id.not_after,
        })
    })
}

fn peer_parser(cfg: &TlsConfig, ca: Option<PathBuf>) -> ParseFn<Arc<rustls::ClientConfig>> {
    let (cert, key) = (cfg.cert.clone(), cfg.key.clone());
    Box::new(move |files: &[Vec<u8>]| {
        let id = ctls::load_identity(&files[0], &files[1], SystemTime::now()).map_err(|e| {
            format!(
                "{} / {}: {e}",
                label("--tls-cert", &cert),
                label("--tls-key", &key)
            )
        })?;
        let roots = match (&ca, files.get(2)) {
            (Some(p), Some(pem)) => {
                let (r, skipped) = ctls::roots_from_pem_counted(pem)
                    .map_err(|e| format!("{}: {e}", label("--tls-ca", p)))?;
                warn_rsa_skipped("--tls-ca", p, skipped);
                r
            }
            _ => ctls::public_roots(),
        };
        ctls::client_config(roots, Some(&id))
    })
}

impl NodeTls {
    /// Read and check the files (D2, refused before anything is bound).
    /// `clustered`: a `--data-dir` or `--join` node, which must have a CA
    /// to verify its peers with (D4).
    pub fn load(cfg: &TlsConfig, clustered: bool) -> Result<Arc<Self>, StoreError> {
        cfg.validate()?;
        if clustered && cfg.peer_ca.is_none() && cfg.client_ca.is_none() {
            return Err(StoreError::Tls(
                "a TLS cluster node needs --tls-ca (or --tls-client-ca) to verify its peers".into(),
            ));
        }
        let mut paths = vec![cfg.cert.as_path(), cfg.key.as_path()];
        if let Some(ca) = &cfg.client_ca {
            paths.push(ca.as_path());
        }
        let server = Source::load_with("TLS certificate", &paths, server_parser(cfg), false)
            .map_err(StoreError::Tls)?;
        let peer = if clustered {
            let peer_ca = cfg.peer_ca.clone().or_else(|| cfg.client_ca.clone());
            let mut paths = vec![cfg.cert.as_path(), cfg.key.as_path()];
            if let Some(ca) = &peer_ca {
                paths.push(ca.as_path());
            }
            Some(
                Source::load_with(
                    "TLS peer trust",
                    &paths,
                    peer_parser(cfg, peer_ca.clone()),
                    false,
                )
                .map_err(StoreError::Tls)?,
            )
        } else {
            None
        };
        let me = Arc::new(Self {
            server,
            peer,
            failures: Default::default(),
            grpc_handshakes: Arc::new(tokio::sync::Semaphore::new(cfg.max_handshakes)),
            http1_handshakes: Arc::new(tokio::sync::Semaphore::new(cfg.max_handshakes)),
            timeout: cfg.handshake_timeout,
        });
        if let Some(w) = ctls::expiry_warning(me.server.current().not_after, SystemTime::now()) {
            eprintln!(
                "memory-graph serve: WARNING: --tls-cert `{}`: {w}",
                cfg.cert.display()
            );
        }
        Ok(me)
    }

    /// Re-read the files (the auth reload loop). The two results are
    /// separate because the two sets are: the server side (certificate,
    /// key, client CA) and the peer side (certificate, key, `--tls-ca`)
    /// each keep their last good load on their own, so a broken
    /// `--tls-ca` cannot take the listener down, nor a broken client CA
    /// the dials. The peer side is `None` on a `--db` server.
    pub fn reload_now(&self) -> (Reload, Option<Reload>) {
        (self.server.reload(), self.peer.as_ref().map(Source::reload))
    }

    pub(crate) fn grpc_config(&self) -> Arc<ServerConfig> {
        Arc::clone(&self.server.current().grpc)
    }

    pub(crate) fn http1_config(&self) -> Arc<ServerConfig> {
        Arc::clone(&self.server.current().http1)
    }

    /// The client this node dials its peers with (D4): TLS, its own
    /// certificate as client identity, the CA as loaded at each dial.
    pub fn peer_client(self: &Arc<Self>) -> TlsClient {
        if self.peer.is_none() {
            return TlsClient::public();
        }
        let me = Arc::clone(self);
        TlsClient::dynamic(move || {
            Arc::clone(
                &me.peer
                    .as_ref()
                    .expect("a cluster node's peer trust")
                    .current(),
            )
        })
    }

    fn note_failure(&self, reason: &'static str) {
        if let Some(i) = FAILURE_REASONS.iter().position(|r| *r == reason) {
            self.failures[i].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// `tls_handshake_failures_total` by reason, in [`FAILURE_REASONS`]
    /// order.
    pub fn failures(&self) -> [u64; FAILURE_REASONS.len()] {
        std::array::from_fn(|i| self.failures[i].load(Ordering::Relaxed))
    }
}

/// A fatal `protocol_version` alert: what a plaintext client gets back.
const PLAINTEXT_ALERT: [u8; 7] = [0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x46];

/// Which listener a handshake is for (its ALPN).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Alpn {
    H2,
    Http1,
}

/// One server handshake, bounded by [`HANDSHAKE_TIMEOUT`]; failures are
/// counted and logged at debug.
pub(crate) async fn handshake(
    tls: &NodeTls,
    alpn: Alpn,
    tcp: TcpStream,
) -> Option<tokio_rustls::server::TlsStream<TcpStream>> {
    let peer = tcp.peer_addr().ok();
    let cap = match alpn {
        Alpn::H2 => &tls.grpc_handshakes,
        Alpn::Http1 => &tls.http1_handshakes,
    };
    let Ok(_permit) = Arc::clone(cap).try_acquire_owned() else {
        tracing::debug!(?peer, "too many TLS handshakes in flight; closing");
        tls.note_failure("overload");
        return None;
    };
    let r = tokio::time::timeout(tls.timeout, handshake_inner(tls, alpn, tcp)).await;
    let reason = match r {
        Ok(Ok(s)) => return Some(s),
        Ok(Err((reason, why))) => {
            tracing::debug!(?peer, reason, error = %why, "TLS handshake failed");
            reason
        }
        Err(_) => {
            tracing::debug!(?peer, "TLS handshake timed out");
            "timeout"
        }
    };
    tls.note_failure(reason);
    None
}

async fn handshake_inner(
    tls: &NodeTls,
    alpn: Alpn,
    mut tcp: TcpStream,
) -> Result<tokio_rustls::server::TlsStream<TcpStream>, (&'static str, String)> {
    // A TLS client's first byte is a handshake record (22).
    let mut b = [0u8; 1];
    match tcp.peek(&mut b).await {
        Ok(0) => return Err(("handshake", "closed before a byte".into())),
        Ok(_) if b[0] != 0x16 => {
            let _ = tcp.write_all(&PLAINTEXT_ALERT).await;
            let _ = tcp.shutdown().await;
            return Err(("plaintext", "a plaintext client".into()));
        }
        Ok(_) => {}
        Err(e) => return Err(("handshake", e.to_string())),
    }
    let cfg = match alpn {
        Alpn::H2 => tls.grpc_config(),
        Alpn::Http1 => tls.http1_config(),
    };
    tokio_rustls::TlsAcceptor::from(cfg)
        .accept(tcp)
        .await
        .map_err(|e| {
            let reason = match e.get_ref().and_then(|i| i.downcast_ref::<rustls::Error>()) {
                Some(
                    rustls::Error::InvalidCertificate(_)
                    | rustls::Error::NoCertificatesPresented
                    | rustls::Error::AlertReceived(_),
                ) => "certificate",
                _ => "handshake",
            };
            (reason, e.to_string())
        })
}

/// What [`incoming`] yields: a finished TLS stream and the peer address
/// taken before the handshake.
pub(crate) type Accepted = (ServerStream, Option<SocketAddr>);

/// Accept on `listener`; each handshake in its own task (see the module
/// docs). The accept task ends when the returned stream is dropped.
pub(crate) fn incoming(
    listener: TcpListener,
    tls: Arc<NodeTls>,
) -> ReceiverStream<std::io::Result<Accepted>> {
    let (tx, rx) = tokio::sync::mpsc::channel(ACCEPT_QUEUE);
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                r = listener.accept() => r,
                () = tx.closed() => return,
            };
            let (tcp, peer) = match accepted {
                Ok(x) => x,
                Err(e) => {
                    if !matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionRefused
                    ) {
                        tracing::warn!(error = %e, "accept failed");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    continue;
                }
            };
            let _ = tcp.set_nodelay(true);
            let (tx, tls) = (tx.clone(), Arc::clone(&tls));
            tokio::spawn(async move {
                if let Some(s) = handshake(&tls, Alpn::H2, tcp).await {
                    let _ = tx
                        .send(Ok((ServerStream::Tls(Box::new(s)), Some(peer))))
                        .await;
                }
            });
        }
    });
    ReceiverStream::new(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(cfg: &TlsConfig, want: &str) {
        match cfg.validate() {
            Err(StoreError::Tls(m)) => assert!(m.contains(want), "{m}"),
            other => panic!("not refused: {other:?}"),
        }
        // Before any file is read: these paths do not exist.
        match NodeTls::load(cfg, false) {
            Err(StoreError::Tls(m)) => assert!(m.contains(want), "{m}"),
            other => panic!("load not refused: {other:?}"),
        }
    }

    #[test]
    fn zero_timeout_or_cap_is_refused() {
        let ok = TlsConfig::new("/nonexistent/cert.pem", "/nonexistent/key.pem");
        assert!(ok.validate().is_ok());
        let mut c = ok.clone();
        c.handshake_timeout = Duration::ZERO;
        refused(&c, "timeout");
        let mut c = ok.clone();
        c.max_handshakes = 0;
        refused(&c, "max_handshakes");
        let mut c = ok;
        c.handshake_timeout = Duration::from_millis(1);
        c.max_handshakes = 1;
        assert!(c.validate().is_ok());
    }
}
