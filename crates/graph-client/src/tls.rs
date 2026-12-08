//! TLS on the wire (ADR 0016): the crypto provider, the PEM checks, and the
//! one connector every gRPC client goes through.
//!
//! * [`provider`] is the only place that names the crypto provider
//!   (rustls-pure: no C, no assembly; TLS 1.3 only; ECDSA P-256/P-384 and
//!   Ed25519 certificates, RSA refused). Swapping it is a one-line change
//!   plus an amendment of ADR 0016.
//! * [`load_identity`] checks a certificate and key the way `serve` refuses
//!   them at start-up (D2): unreadable or empty PEM, RSA anywhere in the
//!   chain, an expired leaf, a key that does not match the certificate.
//! * [`channel_lazy`] / [`connect`] build a tonic `Channel` to an address
//!   (D3). `https://` dials TLS, `http://` plaintext, and a bare
//!   `host:port` follows the caller's mode: TLS when it passes a
//!   [`TlsClient`], plaintext otherwise. The URI handed to tonic stays
//!   `http://` (tonic has no TLS feature); the [`Connector`] dials TCP, sets
//!   `TCP_NODELAY`, runs the handshake (ALPN `h2`) and applies the connect
//!   timeout around both.
//! * A failed handshake, or a server that speaks the other protocol, is a
//!   typed [`TlsFailure`] in the error chain; [`tls_failure`] finds it (by
//!   type, never by message text), and the CLI maps it to exit code 10
//!   (D8).
use std::error::Error as StdError;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hyper_util::rt::TokioIo;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{RootCertStore, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tonic::transport::{Channel, Endpoint, Uri};

/// The ALPN protocol of gRPC (tonic's HTTP/2; grpcurl expects it).
pub const ALPN_H2: &[u8] = b"h2";

/// `serve` warns at start-up when its certificate expires within this.
pub const EXPIRY_WARN: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// What rustls-pure cannot use, said once.
pub const RSA_REFUSED: &str =
    "rustls-pure supports ECDSA P-256/P-384 and Ed25519 only; reissue the certificate";

/// The crypto provider of every TLS connection, server and client (D1).
pub fn provider() -> Arc<CryptoProvider> {
    static P: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    Arc::clone(P.get_or_init(|| Arc::new(rustls_pure::provider())))
}

// ---------------------------------------------------------------------------
// PEM files.

/// Read a PEM file; an unreadable or empty file is an error naming it.
pub fn read_pem(path: &Path) -> Result<Vec<u8>, String> {
    let b = std::fs::read(path).map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    if b.iter().all(u8::is_ascii_whitespace) {
        return Err(format!("`{}` is empty", path.display()));
    }
    Ok(b)
}

/// Every certificate in a PEM file (at least one).
pub fn parse_certs(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let certs = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("not a valid PEM certificate file ({e})"))?;
    if certs.is_empty() {
        return Err("no certificate (`-----BEGIN CERTIFICATE-----`) in it".into());
    }
    Ok(certs)
}

/// The private key of a PEM file (PKCS#8 or SEC1).
pub fn parse_key(pem: &[u8]) -> Result<PrivateKeyDer<'static>, String> {
    PrivateKeyDer::from_pem_slice(pem).map_err(|e| format!("no PEM private key in it ({e})"))
}

// ---------------------------------------------------------------------------
// The few certificate fields the start-up checks need, read with a minimal
// DER walker (no X.509 parser in the tree for this).

/// What the start-up checks read from one certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CertFacts {
    /// notAfter, in seconds since the Unix epoch.
    pub not_after: i64,
    /// The certificate's key or its signature is RSA (or RSA-PSS).
    pub rsa: bool,
}

/// One DER TLV: (tag, contents, rest).
fn tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&len0, rest) = rest.split_first()?;
    let (len, rest) = if len0 < 0x80 {
        (len0 as usize, rest)
    } else {
        let n = (len0 & 0x7f) as usize;
        if n == 0 || n > 4 || rest.len() < n {
            return None;
        }
        let len = rest[..n].iter().fold(0usize, |a, &b| (a << 8) | b as usize);
        (len, &rest[n..])
    };
    if rest.len() < len {
        return None;
    }
    Some((tag, &rest[..len], &rest[len..]))
}

/// `1.2.840.113549.1.1.*`: rsaEncryption, sha*WithRSAEncryption, RSASSA-PSS.
fn oid_is_rsa(oid: &[u8]) -> bool {
    oid.starts_with(&[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01])
}

/// The OID at the start of an AlgorithmIdentifier's contents.
fn alg_oid(alg: &[u8]) -> Option<&[u8]> {
    let (tag, oid, _) = tlv(alg)?;
    (tag == 0x06).then_some(oid)
}

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `YYYY-MM-DD` of seconds since the Unix epoch.
pub fn format_date(secs: i64) -> String {
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// UTCTime (`YYMMDDHHMMSSZ`) or GeneralizedTime (`YYYYMMDDHHMMSSZ`).
fn parse_time(tag: u8, v: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(v).ok()?.strip_suffix('Z')?;
    let num = |a: &str| a.parse::<i64>().ok();
    let (y, rest) = match tag {
        0x17 if s.len() == 12 => {
            let yy = num(&s[..2])?;
            (if yy < 50 { 2000 + yy } else { 1900 + yy }, &s[2..])
        }
        0x18 if s.len() == 14 => (num(&s[..4])?, &s[4..]),
        _ => return None,
    };
    let (mo, d, h, mi, se) = (
        num(&rest[0..2])?,
        num(&rest[2..4])?,
        num(&rest[4..6])?,
        num(&rest[6..8])?,
        num(&rest[8..10])?,
    );
    Some(days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se)
}

/// Read notAfter and the key / signature algorithms of a DER certificate.
pub fn cert_facts(der: &[u8]) -> Result<CertFacts, String> {
    let bad = || "not a valid X.509 certificate".to_string();
    let (t, cert, _) = tlv(der).ok_or_else(bad)?;
    if t != 0x30 {
        return Err(bad());
    }
    let (t, tbs, rest) = tlv(cert).ok_or_else(bad)?;
    if t != 0x30 {
        return Err(bad());
    }
    let (_, sig_alg, _) = tlv(rest).ok_or_else(bad)?;
    let mut rsa = alg_oid(sig_alg).is_some_and(oid_is_rsa);
    let mut r = tbs;
    // [0] version (optional), serial, signature, issuer, validity.
    if r.first() == Some(&0xA0) {
        r = tlv(r).ok_or_else(bad)?.2;
    }
    for _ in 0..3 {
        r = tlv(r).ok_or_else(bad)?.2;
    }
    let (_, validity, rest) = tlv(r).ok_or_else(bad)?;
    let (_, _, v) = tlv(validity).ok_or_else(bad)?;
    let (tag, na, _) = tlv(v).ok_or_else(bad)?;
    let not_after = parse_time(tag, na).ok_or_else(bad)?;
    // subject, then subjectPublicKeyInfo { algorithm, key }.
    let rest = tlv(rest).ok_or_else(bad)?.2;
    let (_, spki, _) = tlv(rest).ok_or_else(bad)?;
    let (_, alg, _) = tlv(spki).ok_or_else(bad)?;
    rsa |= alg_oid(alg).is_some_and(oid_is_rsa);
    Ok(CertFacts { not_after, rsa })
}

fn unix_now(now: SystemTime) -> i64 {
    now.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The warning `serve` prints when its certificate expires within
/// [`EXPIRY_WARN`] of `now` (D2); `None` otherwise.
pub fn expiry_warning(not_after: i64, now: SystemTime) -> Option<String> {
    let left = not_after - unix_now(now);
    (left < EXPIRY_WARN.as_secs() as i64).then(|| {
        format!(
            "the certificate expires on {} (in {} days); replace the PEM files (they are \
             reloaded without a restart)",
            format_date(not_after),
            left.max(0) / 86_400
        )
    })
}

// ---------------------------------------------------------------------------
// A certificate chain and its key, checked.

/// A certificate chain and its private key, checked by [`load_identity`].
pub struct Identity {
    pub chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    /// The leaf's notAfter (seconds since the Unix epoch).
    pub not_after: i64,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print key material.
        f.debug_struct("Identity")
            .field("chain", &self.chain.len())
            .field("not_after", &format_date(self.not_after))
            .finish_non_exhaustive()
    }
}

impl Clone for Identity {
    fn clone(&self) -> Self {
        Self {
            chain: self.chain.clone(),
            key: self.key.clone_key(),
            not_after: self.not_after,
        }
    }
}

impl Identity {
    pub fn key(&self) -> PrivateKeyDer<'static> {
        self.key.clone_key()
    }
}

/// Check a certificate chain and key (D2). The reasons are plain and do
/// not name the files; callers add the flag and path.
pub fn load_identity(cert_pem: &[u8], key_pem: &[u8], now: SystemTime) -> Result<Identity, String> {
    let chain = parse_certs(cert_pem).map_err(|e| format!("certificate: {e}"))?;
    let mut not_after = 0;
    for (i, c) in chain.iter().enumerate() {
        let f = cert_facts(c).map_err(|e| format!("certificate: {e}"))?;
        if f.rsa {
            let which = if i == 0 {
                "the certificate".to_string()
            } else {
                format!("certificate {} of the chain", i + 1)
            };
            return Err(format!(
                "{which} uses RSA (an RSA key or an RSA signature): {RSA_REFUSED}"
            ));
        }
        if i == 0 {
            not_after = f.not_after;
        }
    }
    if not_after <= unix_now(now) {
        return Err(format!(
            "the certificate expired on {}",
            format_date(not_after)
        ));
    }
    let key = parse_key(key_pem).map_err(|e| format!("key: {e}"))?;
    let signing = provider()
        .key_provider
        .load_private_key(key.clone_key())
        .map_err(|e| match e {
            rustls::Error::General(m) => format!("key: {m}"),
            other => format!("key: {other}"),
        })?;
    key_matches(&chain[0], signing.as_ref())?;
    Ok(Identity {
        chain,
        key,
        not_after,
    })
}

/// Whether `key` belongs to `cert`: sign a probe and verify it with the
/// certificate's public key (rustls-pure keys do not expose their public
/// half, so rustls' own `keys_match` cannot tell).
fn key_matches(
    cert: &CertificateDer<'_>,
    key: &dyn rustls::sign::SigningKey,
) -> Result<(), String> {
    const SCHEMES: [SignatureScheme; 3] = [
        SignatureScheme::ECDSA_NISTP256_SHA256,
        SignatureScheme::ECDSA_NISTP384_SHA384,
        SignatureScheme::ED25519,
    ];
    let mismatch = || "the key does not match the certificate".to_string();
    let signer = key.choose_scheme(&SCHEMES).ok_or_else(mismatch)?;
    let msg = b"memory-graph: does this key belong to this certificate?";
    let sig = signer
        .sign(msg)
        .map_err(|e| format!("key: cannot sign ({e})"))?;
    let ee = webpki::EndEntityCert::try_from(cert)
        .map_err(|e| format!("certificate: not usable ({e:?})"))?;
    let scheme = signer.scheme();
    let p = provider();
    let ok = p
        .signature_verification_algorithms
        .mapping
        .iter()
        .filter(|(s, _)| *s == scheme)
        .flat_map(|(_, algs)| algs.iter())
        .any(|a| ee.verify_signature(*a, msg, &sig).is_ok());
    if ok {
        Ok(())
    } else {
        Err(mismatch())
    }
}

/// The trust anchors of a CA file (`--tls-ca`, `--tls-client-ca`). RSA
/// certificates in it are skipped (rustls-pure cannot verify with them); a
/// file with nothing else is refused.
pub fn roots_from_pem(pem: &[u8]) -> Result<RootCertStore, String> {
    roots_from_pem_counted(pem).map(|(r, _)| r)
}

/// [`roots_from_pem`], with how many RSA certificates were skipped (the
/// callers warn about them).
pub fn roots_from_pem_counted(pem: &[u8]) -> Result<(RootCertStore, usize), String> {
    let certs = parse_certs(pem)?;
    let mut roots = RootCertStore::empty();
    let mut skipped = 0;
    for c in certs {
        if cert_facts(&c)?.rsa {
            skipped += 1;
            continue;
        }
        roots
            .add(c)
            .map_err(|e| format!("not a usable CA certificate ({e})"))?;
    }
    if roots.is_empty() {
        return Err(format!("every certificate in it uses RSA: {RSA_REFUSED}"));
    }
    Ok((roots, skipped))
}

/// The warning for `skipped` RSA certificates left out of a CA file.
pub fn rsa_skipped_warning(skipped: usize) -> Option<String> {
    (skipped > 0).then(|| {
        format!(
            "{skipped} RSA certificate(s) in it skipped: {RSA_REFUSED}; servers signed by them \
             will not be trusted"
        )
    })
}

/// The public roots (webpki-roots), the client's trust without `--tls-ca`.
pub fn public_roots() -> RootCertStore {
    RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    }
}

/// A client configuration: TLS 1.3, ALPN `h2`, these roots, and `identity`
/// as the client certificate when a server asks for one (mTLS).
pub fn client_config(
    roots: RootCertStore,
    identity: Option<&Identity>,
) -> Result<Arc<rustls::ClientConfig>, String> {
    let b = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots);
    let mut c = match identity {
        Some(id) => b
            .with_client_auth_cert(id.chain.clone(), id.key())
            .map_err(|e| format!("client certificate: {e}"))?,
        None => b.with_no_client_auth(),
    };
    c.alpn_protocols = vec![ALPN_H2.to_vec()];
    Ok(Arc::new(c))
}

// ---------------------------------------------------------------------------
// The client side.

type ConfigFn = dyn Fn() -> Arc<rustls::ClientConfig> + Send + Sync;

/// How a client dials TLS: the rustls configuration (read at every new
/// connection, so a server node's reloaded CA or certificate applies to its
/// next connection, D7) and an optional server-name override
/// (`--tls-server-name`).
#[derive(Clone)]
pub struct TlsClient {
    config: Arc<ConfigFn>,
    server_name: Option<String>,
}

impl std::fmt::Debug for TlsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsClient")
            .field("server_name", &self.server_name)
            .finish_non_exhaustive()
    }
}

/// The client's TLS flags (`--tls-ca`, `--tls-server-name`,
/// `--tls-client-cert`, `--tls-client-key`, or their env variables).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlsOptions {
    pub ca: Option<PathBuf>,
    pub server_name: Option<String>,
    pub client_cert: Option<PathBuf>,
    pub client_key: Option<PathBuf>,
}

impl TlsClient {
    /// A fixed configuration.
    pub fn new(config: Arc<rustls::ClientConfig>) -> Self {
        Self::dynamic(move || Arc::clone(&config))
    }

    /// A configuration read at every new connection.
    pub fn dynamic(f: impl Fn() -> Arc<rustls::ClientConfig> + Send + Sync + 'static) -> Self {
        Self {
            config: Arc::new(f),
            server_name: None,
        }
    }

    /// Verify every server as `name` instead of the host it is dialled at.
    pub fn with_server_name(mut self, name: Option<String>) -> Self {
        self.server_name = name;
        self
    }

    pub fn server_name(&self) -> Option<&str> {
        self.server_name.as_deref()
    }

    /// The public roots and no client certificate.
    pub fn public() -> Self {
        Self::new(client_config(public_roots(), None).expect("TLS 1.3 is supported"))
    }

    /// From the client's flags: the CA file (else the public roots), the
    /// client certificate and key (both or neither), the name override.
    pub fn from_options(o: &TlsOptions) -> Result<Self, String> {
        let roots = match &o.ca {
            Some(p) => roots_from_pem_counted(&read_pem(p).map_err(|e| format!("--tls-ca {e}"))?)
                .map(|(r, n)| {
                    if let Some(w) = rsa_skipped_warning(n) {
                        eprintln!("warning: --tls-ca `{}`: {w}", p.display());
                    }
                    r
                })
                .map_err(|e| format!("--tls-ca `{}`: {e}", p.display()))?,
            None => public_roots(),
        };
        let identity = match (&o.client_cert, &o.client_key) {
            (Some(c), Some(k)) => {
                let cp = read_pem(c).map_err(|e| format!("--tls-client-cert {e}"))?;
                let kp = read_pem(k).map_err(|e| format!("--tls-client-key {e}"))?;
                Some(load_identity(&cp, &kp, SystemTime::now()).map_err(|e| {
                    format!(
                        "--tls-client-cert `{}` / --tls-client-key `{}`: {e}",
                        c.display(),
                        k.display()
                    )
                })?)
            }
            (None, None) => None,
            _ => {
                return Err(
                    "--tls-client-cert and --tls-client-key go together (both or neither)".into(),
                )
            }
        };
        if let Some(n) = &o.server_name {
            ServerName::try_from(n.clone())
                .map_err(|_| format!("--tls-server-name `{n}` is not a valid DNS name or IP"))?;
        }
        Ok(Self::new(client_config(roots, identity.as_ref())?)
            .with_server_name(o.server_name.clone()))
    }
}

/// The scheme an address names, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Http,
    Https,
}

/// `Some(Https)` for `https://...`, `Some(Http)` for `http://...` (any
/// case), `None` for a bare `host:port`.
pub fn scheme_of(addr: &str) -> Option<Scheme> {
    let lower = addr.get(..8).unwrap_or(addr).to_ascii_lowercase();
    if lower.starts_with("https://") {
        Some(Scheme::Https)
    } else if lower.starts_with("http://") {
        Some(Scheme::Http)
    } else {
        None
    }
}

/// The `host:port` of an address, without scheme or trailing `/`.
pub fn host_port(addr: &str) -> &str {
    let a = match scheme_of(addr) {
        Some(Scheme::Https) => &addr[8..],
        Some(Scheme::Http) => &addr[7..],
        None => addr,
    };
    a.trim_end_matches('/')
}

/// The host of a `host:port` (an IPv6 literal without its brackets).
pub fn host_of(host_port: &str) -> &str {
    if let Some(rest) = host_port.strip_prefix('[') {
        return rest.split_once(']').map_or(rest, |(h, _)| h);
    }
    host_port.rsplit_once(':').map_or(host_port, |(h, _)| h)
}

/// Whether `addr` is dialled with TLS: its scheme, else the caller's mode.
pub fn uses_tls(addr: &str, tls: Option<&TlsClient>) -> bool {
    match scheme_of(addr) {
        Some(Scheme::Https) => true,
        Some(Scheme::Http) => false,
        None => tls.is_some(),
    }
}

/// The endpoint and connector for `addr` (see the module docs).
pub fn endpoint(
    addr: &str,
    tls: Option<&TlsClient>,
    connect_timeout: Duration,
) -> Result<(Endpoint, Connector), String> {
    let hp = host_port(addr);
    let tls = uses_tls(addr, tls).then(|| tls.cloned().unwrap_or_else(TlsClient::public));
    let ep = Endpoint::from_shared(format!("http://{hp}"))
        .map_err(|e| format!("bad endpoint `{addr}`: {e}"))?
        .connect_timeout(connect_timeout)
        .tcp_nodelay(true);
    let tls = tls.map(|t| {
        let name = t
            .server_name
            .clone()
            .unwrap_or_else(|| host_of(hp).to_string());
        (t, name)
    });
    let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
    http.enforce_http(false);
    http.set_nodelay(true);
    http.set_connect_timeout(Some(connect_timeout));
    Ok((
        ep,
        Connector {
            tls,
            timeout: connect_timeout,
            http,
        },
    ))
}

/// A lazily connecting channel to `addr`.
pub fn channel_lazy(
    addr: &str,
    tls: Option<&TlsClient>,
    connect_timeout: Duration,
) -> Result<Channel, String> {
    let (ep, c) = endpoint(addr, tls, connect_timeout)?;
    Ok(ep.connect_with_connector_lazy(c))
}

/// Connect to `addr` now. A [`TlsFailure`] is in the error's chain when
/// the handshake failed ([`tls_failure`]).
pub async fn connect(
    addr: &str,
    tls: Option<&TlsClient>,
    connect_timeout: Duration,
) -> Result<Channel, ConnectError> {
    let (ep, c) = endpoint(addr, tls, connect_timeout).map_err(ConnectError::BadAddress)?;
    ep.connect_with_connector(c)
        .await
        .map_err(ConnectError::Transport)
}

/// Why [`connect`] failed.
#[derive(Debug)]
pub enum ConnectError {
    BadAddress(String),
    Transport(tonic::transport::Error),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadAddress(m) => f.write_str(m),
            Self::Transport(e) => match tls_failure(e) {
                Some(t) => f.write_str(&t),
                None => {
                    // tonic's own text is only "transport error"; the cause
                    // is in the chain.
                    write!(f, "{e}")?;
                    let mut s = e.source();
                    while let Some(c) = s {
                        write!(f, ": {c}")?;
                        s = c.source();
                    }
                    Ok(())
                }
            },
        }
    }
}

impl StdError for ConnectError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::BadAddress(_) => None,
            Self::Transport(e) => Some(e),
        }
    }
}

impl ConnectError {
    /// The TLS failure in the chain, if that is why.
    pub fn tls(&self) -> Option<String> {
        tls_failure(self)
    }
}

/// A TLS failure (D8). It travels inside an `io::Error` through hyper and
/// tonic; [`tls_failure`] finds it again by type.
#[derive(Debug, Clone)]
pub enum TlsFailure {
    /// A plaintext client got TLS bytes back: the server speaks TLS.
    ServerSpeaksTls,
    /// A TLS client got non-TLS bytes back: the server speaks plaintext.
    ServerSpeaksPlaintext,
    /// The handshake failed.
    Handshake(rustls::Error),
    /// The host (or `--tls-server-name`) is not a valid TLS server name.
    BadName(String),
}

impl std::fmt::Display for TlsFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use rustls::{AlertDescription as A, CertificateError as C, Error as E};
        match self {
            Self::ServerSpeaksTls => f.write_str(
                "the server speaks TLS; use an https:// address (with --tls-ca if its CA is \
                 private)",
            ),
            Self::ServerSpeaksPlaintext => f.write_str(
                "the server does not speak TLS; use an http:// address, or start it with \
                 --tls-cert and --tls-key",
            ),
            Self::BadName(n) => write!(
                f,
                "`{n}` is not a valid TLS server name; pass --tls-server-name with a name the \
                 server's certificate covers"
            ),
            Self::Handshake(e) => match e {
                E::InvalidCertificate(C::UnknownIssuer) => f.write_str(
                    "the server's certificate is not signed by a CA this client trusts; pass \
                     --tls-ca (or MEMORY_GRAPH_TLS_CA) with the CA that issued it",
                ),
                E::InvalidCertificate(C::NotValidForName)
                | E::InvalidCertificate(C::NotValidForNameContext { .. }) => f.write_str(
                    "the server's certificate does not cover the host dialled; connect by a \
                     name it covers or pass --tls-server-name (MEMORY_GRAPH_TLS_SERVER_NAME)",
                ),
                E::InvalidCertificate(C::Expired)
                | E::InvalidCertificate(C::ExpiredContext { .. }) => {
                    f.write_str("the server's certificate has expired")
                }
                E::InvalidCertificate(c) => {
                    write!(f, "the server's certificate was refused: {c:?}")
                }
                E::AlertReceived(A::CertificateRequired) | E::NoCertificatesPresented => f
                    .write_str(
                        "the server requires a client certificate; pass --tls-client-cert and \
                         --tls-client-key",
                    ),
                E::AlertReceived(A::BadCertificate | A::UnknownCA | A::CertificateUnknown) => f
                    .write_str(
                        "the server refused this client's certificate (not signed by a CA it \
                         trusts)",
                    ),
                E::AlertReceived(A::HandshakeFailure) => f.write_str(
                    "the TLS handshake failed (the server may require a client certificate, or \
                     no algorithm was in common: TLS 1.3 with ECDSA or Ed25519 only)",
                ),
                other => write!(f, "the TLS handshake failed: {other}"),
            },
        }
    }
}

impl StdError for TlsFailure {}

/// The `io::Error` a [`TlsFailure`] travels in. It sits one level down
/// (as the source of [`Carrier`]): h2 reports an I/O error's *source*, and
/// `io::Error::source` skips the wrapped error itself, so a failure stored
/// directly would drop out of the chain.
fn io_tls(f: TlsFailure) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, Carrier(f))
}

#[derive(Debug)]
struct Carrier(TlsFailure);

impl std::fmt::Display for Carrier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl StdError for Carrier {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.0)
    }
}

/// The TLS failure in an error chain, rendered; `None` when the error is
/// not about TLS (refused, reset, timed out before the handshake).
pub fn tls_failure(e: &(dyn StdError + 'static)) -> Option<String> {
    let mut cur = Some(e);
    while let Some(err) = cur {
        if let Some(f) = err.downcast_ref::<TlsFailure>() {
            return Some(f.to_string());
        }
        if let Some(r) = err.downcast_ref::<rustls::Error>() {
            return Some(TlsFailure::Handshake(r.clone()).to_string());
        }
        // `io::Error::source` skips the wrapped error itself.
        if let Some(inner) = err.downcast_ref::<io::Error>().and_then(io::Error::get_ref) {
            if let Some(m) = tls_failure(inner) {
                return Some(m);
            }
        }
        cur = err.source();
    }
    None
}

/// The connector tonic dials through (see the module docs).
#[derive(Clone)]
pub struct Connector {
    tls: Option<(TlsClient, String)>,
    timeout: Duration,
    /// The TCP dial: hyper-util's, as tonic's own `Endpoint` uses (happy
    /// eyeballs over the resolved addresses, `TCP_NODELAY`, the timeout).
    http: hyper_util::client::legacy::connect::HttpConnector,
}

impl tower_service::Service<Uri> for Connector {
    type Response = TokioIo<ClientStream>;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<Self::Response>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let tls = self.tls.clone();
        let timeout = self.timeout;
        let mut http = self.http.clone();
        Box::pin(async move {
            // One deadline over the TCP connect and the handshake.
            tokio::time::timeout(timeout, async move {
                let tcp = tower_service::Service::call(&mut http, uri)
                    .await
                    .map_err(io::Error::other)?
                    .into_inner();
                dial(tcp, tls).await
            })
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect timed out"))?
            .map(TokioIo::new)
        })
    }
}

async fn dial(tcp: TcpStream, tls: Option<(TlsClient, String)>) -> io::Result<ClientStream> {
    let Some((t, name)) = tls else {
        let s = Primed::prime(Sniff::new(tcp, None)).await.map_err(|e| {
            if e.kind() == io::ErrorKind::InvalidData {
                io_tls(TlsFailure::ServerSpeaksTls)
            } else {
                e
            }
        })?;
        return Ok(ClientStream::Plain(s));
    };
    let server_name =
        ServerName::try_from(name.clone()).map_err(|_| io_tls(TlsFailure::BadName(name)))?;
    let first = Arc::new(AtomicU16::new(0));
    let watched = Sniff::new(tcp, Some(Arc::clone(&first)));
    let handshake_failed = |e: io::Error| {
        let b = first.load(Ordering::Relaxed);
        // TLS records start with content type 20..=23.
        if b != 0 && !(0x114..=0x117).contains(&b) {
            return io_tls(TlsFailure::ServerSpeaksPlaintext);
        }
        match e.get_ref().and_then(|i| i.downcast_ref::<rustls::Error>()) {
            Some(r) => io_tls(TlsFailure::Handshake(r.clone())),
            None => e,
        }
    };
    let s = tokio_rustls::TlsConnector::from((t.config)())
        .connect(server_name, watched)
        .await
        .map_err(handshake_failed)?;
    // In TLS 1.3 a server refuses a client certificate (or the lack of
    // one) only after the client finished its side of the handshake: the
    // alert arrives with the first read. Prime the connection so that
    // refusal fails the connect, typed, rather than a later h2 read.
    let s = Primed::prime(s).await.map_err(handshake_failed)?;
    Ok(ClientStream::Tls(Box::new(s)))
}

/// The HTTP/2 client connection preface (RFC 9113 3.4).
const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// A connection the connector has already spoken on: it sent the HTTP/2
/// preface and read the server's first byte, so a server that answers in
/// the wrong protocol (or refuses the client's certificate) fails the
/// *connect*, with its type. A failed read inside hyper would lose it:
/// h2 keeps an I/O error only as its kind and text. Hyper then writes the
/// preface again (those bytes are swallowed) and reads the byte replayed.
pub struct Primed<S> {
    inner: S,
    /// The byte read before hyper had the stream.
    pending: Option<u8>,
    /// How much of hyper's own preface is still to swallow.
    skip_write: usize,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Primed<S> {
    /// Send the preface and read the first byte. A plaintext peer's first
    /// byte that starts a TLS record (an alert or a handshake) is
    /// `InvalidData`.
    async fn prime(mut inner: S) -> io::Result<Self> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        inner.write_all(H2_PREFACE).await?;
        inner.flush().await?;
        let mut b = [0u8; 1];
        let n = inner.read(&mut b).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the server closed the connection before it answered",
            ));
        }
        Ok(Self {
            inner,
            pending: Some(b[0]),
            skip_write: H2_PREFACE.len(),
        })
    }

    /// Swallow the part of `b` that is hyper's copy of the preface already
    /// sent; `Some(n)` when `n` bytes were swallowed.
    fn swallow(&mut self, b: &[u8]) -> Option<io::Result<usize>> {
        if self.skip_write == 0 || b.is_empty() {
            return None;
        }
        let done = H2_PREFACE.len() - self.skip_write;
        let n = self.skip_write.min(b.len());
        if b[..n] != H2_PREFACE[done..done + n] {
            return Some(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the HTTP/2 client did not start with the connection preface",
            )));
        }
        self.skip_write -= n;
        Some(Ok(n))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for Primed<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if let Some(b) = self.pending {
            if buf.remaining() > 0 {
                buf.put_slice(&[b]);
                self.pending = None;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for Primed<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        b: &[u8],
    ) -> Poll<io::Result<usize>> {
        if let Some(r) = self.swallow(b) {
            return Poll::Ready(r);
        }
        Pin::new(&mut self.inner).poll_write(cx, b)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.skip_write > 0 {
            let first = bufs
                .iter()
                .find(|b| !b.is_empty())
                .map_or(&[][..], |b| &**b);
            return self.poll_write(cx, first);
        }
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// A TCP stream that records the first byte the server sends (TLS mode:
/// a failed handshake against a plaintext server says so); a plaintext
/// connection reports a TLS record there as `InvalidData`.
pub struct Sniff {
    inner: TcpStream,
    /// Where the first byte goes (`0x100 | byte`), TLS mode.
    first: Option<Arc<AtomicU16>>,
    seen: bool,
}

impl Sniff {
    fn new(inner: TcpStream, first: Option<Arc<AtomicU16>>) -> Self {
        Self {
            inner,
            first,
            seen: false,
        }
    }
}

impl AsyncRead for Sniff {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = r {
            if !self.seen {
                if let Some(&b) = buf.filled().get(before) {
                    self.seen = true;
                    match &self.first {
                        Some(f) => f.store(0x100 | u16::from(b), Ordering::Relaxed),
                        None if b == 0x15 || b == 0x16 => {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "the server speaks TLS",
                            )));
                        }
                        None => {}
                    }
                }
            }
        }
        r
    }
}

impl AsyncWrite for Sniff {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        b: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, b)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// What the [`Connector`] hands tonic: plaintext or TLS over TCP.
pub enum ClientStream {
    Plain(Primed<Sniff>),
    Tls(Box<Primed<tokio_rustls::client::TlsStream<Sniff>>>),
}

impl AsyncRead for ClientStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ClientStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, b: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, b),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, b),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write_vectored(cx, bufs),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write_vectored(cx, bufs),
        }
    }
    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Plain(s) => s.is_write_vectored(),
            Self::Tls(s) => s.is_write_vectored(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_round_trip() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(format_date(0), "1970-01-01");
        assert_eq!(
            format_date(days_from_civil(2126, 12, 7) * 86_400),
            "2126-12-07"
        );
        assert_eq!(
            format_date(days_from_civil(2000, 2, 29) * 86_400 + 5),
            "2000-02-29"
        );
        assert_eq!(
            parse_time(0x17, b"491231235959Z"),
            Some(days_from_civil(2049, 12, 31) * 86_400 + 86_399)
        );
        assert_eq!(
            parse_time(0x17, b"500101000000Z"),
            Some(days_from_civil(1950, 1, 1) * 86_400)
        );
        assert_eq!(
            parse_time(0x18, b"21261207000000Z"),
            Some(days_from_civil(2126, 12, 7) * 86_400)
        );
        assert_eq!(parse_time(0x18, b"2126120700000Z"), None);
    }

    #[test]
    fn expiry_warning_window() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let n = 1_000_000_000i64;
        assert!(expiry_warning(n + 29 * 86_400, now).is_some());
        assert!(expiry_warning(n + 31 * 86_400, now).is_none());
        let w = expiry_warning(n + 10 * 86_400 + 5, now).unwrap();
        assert!(w.contains("in 10 days"), "{w}");
    }

    #[test]
    fn schemes_and_hosts() {
        assert_eq!(scheme_of("https://h:1"), Some(Scheme::Https));
        assert_eq!(scheme_of("HTTPS://h:1"), Some(Scheme::Https));
        assert_eq!(scheme_of("http://h:1"), Some(Scheme::Http));
        assert_eq!(scheme_of("h:1"), None);
        assert_eq!(host_port("https://h:1/"), "h:1");
        assert_eq!(host_of("h:1"), "h");
        assert_eq!(host_of("[::1]:7000"), "::1");
        assert!(uses_tls("h:1", Some(&TlsClient::public())));
        assert!(!uses_tls("h:1", None));
        assert!(!uses_tls("http://h:1", Some(&TlsClient::public())));
        assert!(uses_tls("https://h:1", None));
    }

    fn fixture(name: &str) -> Vec<u8> {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/tls")
            .join(name);
        read_pem(&p).unwrap()
    }

    fn identity(cert: &str, key: &str) -> Result<Identity, String> {
        load_identity(&fixture(cert), &fixture(key), SystemTime::now())
    }

    #[test]
    fn identities_are_checked() {
        let id = identity("server-p256.crt", "server-p256.TEST-ONLY.key").unwrap();
        assert!(format_date(id.not_after).starts_with("21"), "100 years");
        identity("server-ed25519.crt", "server-ed25519.TEST-ONLY.key").unwrap();
        let e = identity("rsa.crt", "rsa.TEST-ONLY.key").unwrap_err();
        assert!(e.contains("RSA") && e.contains("reissue"), "{e}");
        let e = identity("server-p256.crt", "rsa.TEST-ONLY.key").unwrap_err();
        assert!(e.contains("RSA"), "{e}");
        let e = identity("server-p256.crt", "server2-p256.TEST-ONLY.key").unwrap_err();
        assert!(e.contains("does not match"), "{e}");
        let e = identity("server-p256.crt", "server-ed25519.TEST-ONLY.key").unwrap_err();
        assert!(e.contains("does not match"), "{e}");
        let e = identity("expired-p256.crt", "expired-p256.TEST-ONLY.key").unwrap_err();
        assert!(e.contains("expired on 2020-01-02"), "{e}");
        let e = load_identity(
            b"junk",
            &fixture("server-p256.TEST-ONLY.key"),
            SystemTime::now(),
        )
        .unwrap_err();
        assert!(e.contains("no certificate"), "{e}");
        let e = load_identity(&fixture("server-p256.crt"), b"junk", SystemTime::now()).unwrap_err();
        assert!(e.contains("key"), "{e}");
        assert!(roots_from_pem(&fixture("ca-p256.crt")).is_ok());
        assert!(roots_from_pem(&fixture("rsa.crt"))
            .unwrap_err()
            .contains("RSA"));
    }

    #[test]
    fn der_walker_refuses_garbage() {
        assert!(cert_facts(b"").is_err());
        assert!(cert_facts(&[0x30, 0x84, 0xff, 0xff, 0xff, 0xff]).is_err());
        assert!(cert_facts(&[0x30, 0x02, 0x30, 0x00]).is_err());
    }

    #[test]
    fn tls_failure_found_through_io_errors() {
        let inner = io_tls(TlsFailure::ServerSpeaksTls);
        let outer = io::Error::other(inner);
        assert!(tls_failure(&outer).unwrap().contains("https://"));
        let r = io::Error::new(
            io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
        );
        assert!(tls_failure(&r).unwrap().contains("--tls-ca"));
        assert!(tls_failure(&io::Error::from(io::ErrorKind::ConnectionRefused)).is_none());
    }
}
