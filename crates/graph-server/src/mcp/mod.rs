//! MCP over streamable HTTP inside `serve` (ADR 0005 D1/D3/D4, epic story
//! 32): `--mcp-listen <addr>` serves one `/mcp` endpoint, on its own port
//! (the gRPC port must reach peers; this one defaults to loopback), with
//! axum. Off unless the flag is given.
//!
//! The protocol and the tools are [`graph_mcp`]'s; this module is the
//! transport plus the D4 guards:
//! - a non-loopback bind is refused unless `--mcp-allow-remote`, which logs
//!   a warning at every start ([`check_bind`]);
//! - an `Origin` not in `--mcp-allow-origin` (default none) gets 403; a
//!   request without `Origin` (not a browser) passes;
//! - on a loopback bind, a `Host` other than `localhost` or the bound
//!   address (with the bound port, if it names one) gets 403 (DNS
//!   rebinding). A non-loopback bind (`--mcp-allow-remote`) is reached by
//!   whatever names the operator's proxy uses, which this server cannot
//!   know, so it skips the Host check: DNS-rebinding protection then rests
//!   on the Origin allowlist (a browser always sends `Origin` on these
//!   requests) plus the operator's proxy;
//! - a body over [`MAX_BODY_BYTES`] gets 413 (with `Connection: close`,
//!   the rest being unread); 429 and the session and JSON answers come
//!   after the whole body was read. Every connection is closed in stages
//!   ([`linger`], RFC 9112 section 9.6), so an answer given before the body
//!   was read (413, and the 403/404/405 guards) still reaches a client that
//!   is sending it, rather than a TCP reset;
//! - past `--mcp-max-inflight` requests at once, 429 (with `Retry-After`),
//!   decided after the session checks;
//! - a call past [`CALL_DEADLINE`] answers a JSON-RPC error
//!   ([`REQUEST_TIMEOUT`]);
//! - results are cut at 4 MiB with `next_offset` (in `graph-mcp`);
//! - tools are read-only unless `--mcp-allow-writes` (story 33) turns on
//!   `index_path` and `prune`, confined to `--mcp-index-root`; with
//!   `--auth-tokens` they need a `write` token ([`tool_need`]; a `read`
//!   token gets 403), and a write call's deadline is
//!   [`WRITE_CALL_DEADLINE`].
//!
//! Transport: HTTP/1.1 (hyper, with axum's router), one task per
//! connection. `POST /mcp` carries one JSON-RPC message. `initialize`
//! (without a session) opens a session, whose id comes back in
//! `Mcp-Session-Id`; every later message must carry it (400 without, 404
//! for an unknown or ended one). The session holds only the negotiated
//! protocol version; a request naming another one in `MCP-Protocol-Version`
//! gets 400, and one without the header is served with the session's
//! (lenient: clients of 2025-03-26 do not send it). Sessions are bounded
//! by [`MAX_SESSIONS`] (least recently used evicted) and [`SESSION_IDLE`]. A request's answer is `application/json`; a notification or a
//! response gets 202 with no body. `GET /mcp` is 405: v1 has no
//! server-initiated stream and no SSE resumability. `DELETE /mcp` ends the
//! session.
//!
//! Every tool read goes through this node's own Store service in process
//! ([`backend::InProcessStore`]), and every write through its Write service
//! ([`backend::InProcessWriter`]), on the blocking pool.
use crate::server::ShutdownHandle;
use crate::services::store::StoreService;
use crate::services::write::WriteService;
use crate::services::Ctx;
use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use graph_mcp::{McpServer, StoreBackend};
use graph_proto::View;
use graph_store::StoreError;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

pub mod backend;

/// The largest request body accepted; more gets 413 (ADR 0005 D4).
pub const MAX_BODY_BYTES: usize = 1 << 20;
/// Default `--mcp-max-inflight`.
pub const DEFAULT_MAX_INFLIGHT: usize = 16;
/// Default `--mcp-max-connections`: open connections at once; a connection
/// past it is closed as soon as it is accepted, before anything is read.
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;
/// Default `--mcp-header-timeout`: how long a client may take to send a
/// request's headers before the connection is closed (slowloris, #234).
pub const DEFAULT_HEADER_TIMEOUT: Duration = Duration::from_secs(20);
/// The longest the staged close ([`linger`]) runs after a connection that
/// ended in an error with no response written (a header timeout or a parse
/// error): nothing the client sends then needs protecting, so a client
/// trickling bytes must not hold a connection slot for the full linger.
pub(crate) const LINGER_AFTER_ERROR: Duration = Duration::from_secs(2);
/// How long one call may run before it is answered with a timeout.
pub const CALL_DEADLINE: Duration = Duration::from_secs(30);
/// Sessions kept at once; the least recently used is ended when a new one
/// would pass it.
pub const MAX_SESSIONS: usize = 1024;
/// A session unused for this long ends (its next request gets 404).
pub const SESSION_IDLE: Duration = Duration::from_secs(30 * 60);
/// The JSON-RPC error code of a call past [`CALL_DEADLINE`] (the code MCP
/// SDKs use for a request timeout).
pub const REQUEST_TIMEOUT: i64 = -32001;
/// The session header of the streamable HTTP transport.
pub const SESSION_HEADER: &str = "mcp-session-id";
/// The protocol version header of the streamable HTTP transport.
pub const PROTOCOL_HEADER: &str = "mcp-protocol-version";
/// The warning `serve --help` and `docs/mcp.md` box (ADR 0005 D4 item 7).
pub const NO_AUTH_WARNING: &str = "Without serve --auth-tokens the MCP endpoint has no \
     authentication. Anyone who can reach it can read every indexed source token. Keep it on \
     loopback, behind an authenticating proxy, or turn on --auth-tokens (ADR 0012).";

/// The role a tool needs (ADR 0012 D9): the write tools (`index_path`,
/// `prune`; story 33) need [`Role::Write`](crate::auth::Role::Write), every
/// other tool [`Role::Read`](crate::auth::Role::Read). A `read` token on a
/// write tool gets HTTP 403.
pub fn tool_need(name: &str) -> crate::auth::Role {
    if graph_mcp::is_write_tool(name) {
        crate::auth::Role::Write
    } else {
        crate::auth::Role::Read
    }
}

/// The per-call deadline of a write tool (`--mcp-allow-writes`): indexing
/// a directory takes longer than a read.
pub const WRITE_CALL_DEADLINE: Duration = Duration::from_secs(600);

/// Write tool calls running at once on one endpoint; more get 429, so a
/// few long writes cannot take every `--mcp-max-inflight` slot.
pub const MAX_INFLIGHT_WRITES: usize = 2;

/// The 401 of a request without a valid token (ADR 0012 D9).
fn unauthorized() -> Response {
    let mut r = plain(
        StatusCode::UNAUTHORIZED,
        "unauthorized: this endpoint needs `Authorization: Bearer <token>` (serve --auth-tokens)",
    );
    r.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    r
}

/// `--mcp-read`: how the endpoint's tools read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum McpRead {
    /// This node's replica as it is (a follower may lag; `stale_possible`
    /// says when it may).
    #[default]
    Local,
    /// Every read after the read barrier (forwarded to the leader from a
    /// follower); `NoLeader` without a quorum.
    Linearizable,
}

/// The `--mcp-*` flags.
#[derive(Debug, Clone)]
pub struct McpConfig {
    /// `--mcp-listen`; port 0 picks a free one (see `Running::mcp_addr`).
    pub listen: SocketAddr,
    /// `--mcp-allow-remote`: allow a non-loopback `listen`.
    pub allow_remote: bool,
    /// `--mcp-allow-origin`: the browser origins allowed (exact, such as
    /// `http://localhost:6274`); every other `Origin` gets 403.
    pub allow_origins: Vec<String>,
    /// `--mcp-read`.
    pub read: McpRead,
    /// `--mcp-max-inflight`: requests served at once; more get 429.
    pub max_inflight: usize,
    /// `--mcp-max-connections` ([`DEFAULT_MAX_CONNECTIONS`]).
    pub max_connections: usize,
    /// `--mcp-header-timeout` ([`DEFAULT_HEADER_TIMEOUT`]).
    pub header_timeout: Duration,
    /// `--mcp-idle-timeout`: a keep-alive connection with no request in
    /// flight this long is closed. `None` (the default) is the header
    /// timeout, which also bounds that wait: hyper arms its header-read
    /// timer while it waits for the next request head, so a longer idle
    /// timeout could never take effect and is refused ([`check_bind`]).
    pub idle_timeout: Option<Duration>,
    /// The per-call deadline ([`CALL_DEADLINE`]; tests shorten it).
    pub call_timeout: Duration,
    /// `--mcp-allow-writes --mcp-index-root <dir>`: the write tools
    /// (story 33), confined to this directory. `None` (the default): the
    /// endpoint is read-only and the write tools do not exist.
    pub index_root: Option<std::path::PathBuf>,
    /// A write tool's per-call deadline ([`WRITE_CALL_DEADLINE`]).
    pub write_call_timeout: Duration,
    /// The node's own files (its `NodePaths`), which the write tools
    /// never index; `serve` fills it in.
    pub excluded: Vec<std::path::PathBuf>,
    /// Testing only: every call sleeps this long on the blocking pool
    /// first, so a test can hold requests in flight or pass the deadline.
    #[doc(hidden)]
    pub testing_call_delay: Option<Duration>,
    /// A session unused this long ends ([`SESSION_IDLE`]; tests shorten it).
    pub session_idle: Duration,
    /// Testing only: the staged close's bounds ([`Linger::DEFAULT`]), so a
    /// test can check them without waiting the real ones out.
    #[doc(hidden)]
    pub testing_linger: Linger,
}

impl McpConfig {
    pub fn new(listen: SocketAddr) -> Self {
        Self {
            listen,
            allow_remote: false,
            allow_origins: Vec::new(),
            read: McpRead::Local,
            max_inflight: DEFAULT_MAX_INFLIGHT,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            header_timeout: DEFAULT_HEADER_TIMEOUT,
            idle_timeout: None,
            call_timeout: CALL_DEADLINE,
            index_root: None,
            write_call_timeout: WRITE_CALL_DEADLINE,
            excluded: Vec::new(),
            testing_call_delay: None,
            session_idle: SESSION_IDLE,
            testing_linger: Linger::DEFAULT,
        }
    }
}

/// The bounds of the staged close ([`linger`]): it stops reading after
/// `idle` without a byte, after `time` in all, or after `bytes` read.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Linger {
    pub idle: Duration,
    pub time: Duration,
    pub bytes: u64,
}

impl Linger {
    /// 5 s idle, 30 s in all, 64 MiB (nginx's `lingering_timeout` and
    /// `lingering_time` defaults, plus a byte cap).
    pub const DEFAULT: Linger = Linger {
        idle: LINGER_IDLE,
        time: LINGER_TIME,
        bytes: LINGER_BYTES,
    };
}

/// Refuse a non-loopback bind without `--mcp-allow-remote` (ADR 0005 D4),
/// and a zero `--mcp-max-inflight`, `--mcp-max-connections` or timeout.
pub fn check_bind(cfg: &McpConfig) -> Result<(), StoreError> {
    if cfg.max_inflight == 0 {
        return Err(StoreError::Rejected(
            "--mcp-max-inflight must be at least 1".into(),
        ));
    }
    if cfg.max_connections == 0 {
        return Err(StoreError::Rejected(
            "--mcp-max-connections must be at least 1".into(),
        ));
    }
    if cfg.header_timeout.is_zero() || cfg.idle_timeout.is_some_and(|t| t.is_zero()) {
        return Err(StoreError::Rejected(
            "--mcp-header-timeout and --mcp-idle-timeout must be above zero".into(),
        ));
    }
    if let Some(idle) = cfg.idle_timeout.filter(|t| *t > cfg.header_timeout) {
        return Err(StoreError::Rejected(format!(
            "--mcp-idle-timeout ({idle:?}) must not exceed --mcp-header-timeout ({:?}): the \
             header timeout also bounds the wait for the next request on a keep-alive \
             connection, so a longer idle timeout never takes effect",
            cfg.header_timeout
        )));
    }
    if let Some(root) = &cfg.index_root {
        graph_mcp::write::check_index_root(root)
            .map_err(|e| StoreError::Rejected(format!("--mcp-index-root: {e}")))?;
    }
    if !cfg.listen.ip().is_loopback() && !cfg.allow_remote {
        return Err(StoreError::Rejected(format!(
            "--mcp-listen {} is not a loopback address; the MCP endpoint has no authentication \
             (#105), so it listens on loopback only (127.0.0.1, ::1). Pass --mcp-allow-remote \
             to listen there anyway, behind an authenticating proxy",
            cfg.listen
        )));
    }
    Ok(())
}

/// Log the D4 warnings of a start: always the no-auth one when remote
/// listening is allowed (at every start).
pub fn warn_at_start(cfg: &McpConfig, bound: SocketAddr) {
    if cfg.allow_remote {
        let at = if bound.ip().is_unspecified() {
            format!("bound on all interfaces, port {}", bound.port())
        } else {
            format!("at http://{bound}/mcp")
        };
        eprintln!(
            "memory-graph serve: WARNING: --mcp-allow-remote: the MCP endpoint ({at}) may be \
             reachable from other hosts; the Host check is off, so DNS-rebinding protection \
             rests on the Origin allowlist and your proxy. {NO_AUTH_WARNING}"
        );
        tracing::warn!(
            %bound,
            "--mcp-allow-remote: the MCP endpoint may be reachable from other hosts; it has no \
             authentication (#105)"
        );
    }
}

struct Sessions {
    /// Session id -> (negotiated protocol version, last use).
    map: HashMap<String, (&'static str, Instant)>,
}

struct McpState {
    ctx: Arc<Ctx>,
    svc: Arc<StoreService>,
    /// The Write service, for the write tools.
    write_svc: Arc<WriteService>,
    /// `Some` when the write tools are on (`--mcp-allow-writes`).
    index_root: Option<std::path::PathBuf>,
    write_call_timeout: Duration,
    excluded: Vec<std::path::PathBuf>,
    /// [`MAX_INFLIGHT_WRITES`].
    writes_inflight: Arc<Semaphore>,
    view: View,
    bound: SocketAddr,
    allow_origins: Vec<String>,
    inflight: Arc<Semaphore>,
    call_timeout: Duration,
    delay: Option<Duration>,
    sessions: Mutex<Sessions>,
    session_idle: Duration,
}

/// The HTTP peer of an MCP request (a request extension): the key of the
/// per-peer audit window (ADR 0013 D9).
#[derive(Debug, Clone, Copy)]
struct McpPeer(Option<IpAddr>);

/// Serve `/mcp` on `listener` until `shutdown`.
pub async fn serve(listener: TcpListener, cfg: McpConfig, ctx: Arc<Ctx>, shutdown: ShutdownHandle) {
    let tls = ctx.auth.tls().cloned();
    let bound = match listener.local_addr() {
        Ok(a) => a,
        Err(e) => {
            tracing::error!(error = %e, "MCP listener address");
            return;
        }
    };
    let state = Arc::new(McpState {
        svc: Arc::new(StoreService {
            ctx: Arc::clone(&ctx),
        }),
        write_svc: Arc::new(WriteService {
            ctx: Arc::clone(&ctx),
        }),
        index_root: cfg.index_root.clone(),
        write_call_timeout: cfg.write_call_timeout,
        excluded: cfg.excluded.clone(),
        writes_inflight: Arc::new(Semaphore::new(MAX_INFLIGHT_WRITES)),
        ctx,
        view: match cfg.read {
            McpRead::Local => View::Local,
            McpRead::Linearizable => View::Linearizable,
        },
        bound,
        allow_origins: cfg
            .allow_origins
            .iter()
            .map(|o| normalize_origin(o))
            .collect(),
        inflight: Arc::new(Semaphore::new(cfg.max_inflight)),
        call_timeout: cfg.call_timeout,
        delay: cfg.testing_call_delay,
        sessions: Mutex::new(Sessions {
            map: HashMap::new(),
        }),
        session_idle: cfg.session_idle,
    });
    let app = axum::Router::new()
        .route("/mcp", axum::routing::any(handle))
        .fallback(|req: Request| async move {
            close_if_body_unread(req.headers(), StatusCode::NOT_FOUND.into_response())
        })
        .with_state(state);
    let slots = Arc::new(Semaphore::new(cfg.max_connections));
    let limits = ConnLimits {
        header_timeout: cfg.header_timeout,
        idle_timeout: cfg.idle_timeout.unwrap_or(cfg.header_timeout),
        linger: cfg.testing_linger,
    };
    let mut conns = tokio::task::JoinSet::new();
    // ADR 0016 D6: the same certificate as the gRPC listener, its own ALPN
    // (`http/1.1`); the handshake runs in the connection's own task.
    loop {
        let stream = tokio::select! {
            r = listener.accept() => match r {
                Ok((s, _)) => s,
                Err(e) => {
                    // A connection that failed before it was accepted is
                    // the client's; anything else (out of file handles)
                    // gets a pause, as axum::serve does.
                    if !matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionRefused
                    ) {
                        tracing::warn!(error = %e, "MCP endpoint: accept failed");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    continue;
                }
            },
            _ = shutdown.wait() => break,
        };
        // Reap the finished connections as we go.
        while conns.try_join_next().is_some() {}
        // Past --mcp-max-connections: close at once, before reading
        // anything, so a flood of sockets costs no task and no buffer. The
        // slot is held until the connection's staged close ends.
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            tracing::debug!(
                max = cfg.max_connections,
                "MCP endpoint: connection limit reached; closing a new connection"
            );
            drop(stream);
            continue;
        };
        let peer = stream.peer_addr().ok();
        match &tls {
            None => {
                conns.spawn(serve_connection(
                    stream,
                    peer,
                    app.clone(),
                    shutdown.clone(),
                    limits,
                    slot,
                ));
            }
            Some(t) => {
                let (t, app, shutdown) = (Arc::clone(t), app.clone(), shutdown.clone());
                conns.spawn(async move {
                    if let Some(s) =
                        crate::tls::handshake(&t, crate::tls::Alpn::Http1, stream).await
                    {
                        serve_connection(s, peer, app, shutdown, limits, slot).await;
                    }
                });
            }
        }
    }
    drop(listener);
    // The connections are asked to finish the request they are on. This
    // task is spawned detached (`server::start`), so that holds only while
    // the runtime lives: a `serve` process that exits ends them with it.
    while conns.join_next().await.is_some() {}
}

/// How long a connection the server is done with keeps reading (and
/// discarding) what the client still sends, at most, before it is closed
/// ([`linger`]).
pub(crate) const LINGER_TIME: Duration = Duration::from_secs(30);
/// How long [`linger`] waits for the client's next bytes before it closes.
pub(crate) const LINGER_IDLE: Duration = Duration::from_secs(5);
/// The most [`linger`] reads and discards from one connection.
pub(crate) const LINGER_BYTES: u64 = 64 << 20;
/// [`linger`]'s read buffer: small, since thousands of connections may
/// linger at once and each holds one.
const LINGER_BUF: usize = 8 << 10;

/// The per-connection bounds of [`serve_connection`].
#[derive(Debug, Clone, Copy)]
struct ConnLimits {
    header_timeout: Duration,
    idle_timeout: Duration,
    linger: Linger,
}

/// Requests in flight on one connection, and when the last one finished:
/// the keep-alive idle timeout counts from there while none is in flight.
struct Activity {
    inflight: std::sync::atomic::AtomicUsize,
    last_done: Mutex<tokio::time::Instant>,
}

impl Activity {
    /// When the connection's idle timeout passes, or `None` while a request
    /// is in flight.
    fn idle_deadline(&self, idle: Duration) -> Option<tokio::time::Instant> {
        if self.inflight.load(Ordering::SeqCst) > 0 {
            return None;
        }
        let last = *self
            .last_done
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Some(last + idle)
    }
}

/// Marks one request in flight on an [`Activity`] until dropped.
struct InFlight(Arc<Activity>);

impl InFlight {
    fn start(a: &Arc<Activity>) -> Self {
        a.inflight.fetch_add(1, Ordering::SeqCst);
        InFlight(Arc::clone(a))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        *self
            .0
            .last_done
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = tokio::time::Instant::now();
        self.0.inflight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One HTTP/1.1 connection: hyper serves it, and the TCP connection is then
/// closed in stages ([`linger`]) rather than at once. Headers must arrive
/// within `header_timeout` (hyper's timer), and a keep-alive connection with
/// no request in flight for `idle_timeout` is closed (#234). `_slot` is the
/// connection's `--mcp-max-connections` permit, held to the end.
async fn serve_connection<S>(
    stream: S,
    peer: Option<SocketAddr>,
    app: axum::Router,
    shutdown: ShutdownHandle,
    limits: ConnLimits,
    _slot: tokio::sync::OwnedSemaphorePermit,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use hyper_util::rt::{TokioIo, TokioTimer};
    use tower_service::Service;
    let activity = Arc::new(Activity {
        inflight: std::sync::atomic::AtomicUsize::new(0),
        last_done: Mutex::new(tokio::time::Instant::now()),
    });
    let svc_activity = Arc::clone(&activity);
    let peer = McpPeer(peer.map(|a| a.ip()));
    let svc = hyper::service::service_fn(move |mut req: Request<hyper::body::Incoming>| {
        let mut app = app.clone();
        req.extensions_mut().insert(peer);
        let busy = InFlight::start(&svc_activity);
        // `busy` drops when the response head is ready, not when its body
        // has been written; that is safe because the idle timeout closes
        // with `graceful_shutdown`, which lets a body in progress finish.
        // Boxed: `poll_without_shutdown` wants an `Unpin` future.
        Box::pin(async move {
            let r = app.call(req.map(Body::new)).await;
            drop(busy);
            r
        })
    });
    let mut conn = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_timeout)
        .serve_connection(TokioIo::new(stream), svc);
    let mut stopping = false;
    let served = loop {
        // While no request is in flight, wake at the idle deadline; while
        // one is, check again one idle period later.
        let wake = activity
            .idle_deadline(limits.idle_timeout)
            .unwrap_or_else(|| tokio::time::Instant::now() + limits.idle_timeout);
        let done = tokio::select! {
            r = std::future::poll_fn(|cx| conn.poll_without_shutdown(cx)) => Some(r),
            _ = shutdown.wait(), if !stopping => None,
            () = tokio::time::sleep_until(wake), if !stopping => {
                match activity.idle_deadline(limits.idle_timeout) {
                    Some(d) if d <= tokio::time::Instant::now() => None,
                    _ => continue,
                }
            }
        };
        match done {
            Some(r) => break r,
            None => {
                // Shutdown or idle: finish the request in progress (if
                // any), then close.
                stopping = true;
                std::pin::Pin::new(&mut conn).graceful_shutdown();
            }
        }
    };
    let mut bounds = limits.linger;
    if let Err(e) = served {
        tracing::debug!(error = %e, "MCP connection ended with an error");
        // A header timeout or parse error: no response of ours is waiting
        // in the client's buffers for the staged close to protect (#231
        // needs it after a refusal, which ends without an error), so keep
        // it short and free the slot.
        bounds.time = bounds.time.min(LINGER_AFTER_ERROR);
        bounds.idle = bounds.idle.min(LINGER_AFTER_ERROR);
    }
    // The IO back from hyper, which neither shut it down nor closed it:
    // the response it wrote is flushed.
    let stream = conn.into_parts().io.into_inner();
    if !shutdown.is_triggered() {
        tokio::select! {
            () = linger(stream, bounds) => {}
            _ = shutdown.wait() => {}
        }
    }
}

/// Close `stream` in stages (RFC 9112 section 9.6, "Tear-down"): send FIN
/// (half-close), then read and discard whatever the client still sends
/// until it closes too, `bounds.idle` passes without a byte, `bounds.time`
/// passes, or `bounds.bytes` were read ([`Linger::DEFAULT`]: 5 s, 30 s,
/// 64 MiB); only then close.
///
/// A server that closes a socket with unread bytes in its receive buffer,
/// or that receives more after the close, sends a TCP reset, and the reset
/// can destroy its own last response in the client's buffers before the
/// client reads it (#224): a 413 for a body the server refused before
/// reading it, a 403/404/405 answered before the body was read, all arrived
/// as `ECONNRESET`/`WSAECONNABORTED` instead. Reading the rest first leaves
/// nothing unread at the close.
async fn linger<S>(mut stream: S, bounds: Linger)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if stream.shutdown().await.is_err() {
        return;
    }
    let deadline = tokio::time::Instant::now() + bounds.time;
    let mut buf = vec![0u8; LINGER_BUF];
    let mut read = 0u64;
    while read < bounds.bytes {
        let idle = tokio::time::Instant::now() + bounds.idle;
        match tokio::time::timeout_at(idle.min(deadline), stream.read(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => read += n as u64,
            // EOF (the client closed), an error, or out of time.
            _ => return,
        }
    }
}

fn normalize_origin(o: &str) -> String {
    o.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn plain(status: StatusCode, msg: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!("{msg}\n"),
    )
        .into_response()
}

/// `r` with `Connection: close` (an early answer whose body was not read).
fn closing(mut r: Response) -> Response {
    r.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    r
}

/// `r` with `Connection: close` when the request declares a body (a
/// non-zero `Content-Length`, or any `Transfer-Encoding`) that this answer
/// leaves unread, so a pooling client does not send its next request on a
/// connection the server will not read again.
fn close_if_body_unread(headers: &HeaderMap, r: Response) -> Response {
    let declared = headers.contains_key(header::TRANSFER_ENCODING)
        || headers
            .get(header::CONTENT_LENGTH)
            .is_some_and(|v| v.to_str().map_or(true, |v| v.trim() != "0"));
    if declared {
        closing(r)
    } else {
        r
    }
}

/// Whether a body read failed on the size limit (not on the transport).
fn is_length_limit(e: &axum::Error) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(x) = cur {
        if x.to_string().contains("length limit exceeded") {
            return true;
        }
        cur = x.source();
    }
    false
}

fn json_reply(status: StatusCode, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// `(name, port)` of a `Host` header value; `None` if malformed.
fn split_host(v: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = v.strip_prefix('[') {
        let (name, after) = rest.split_once(']')?;
        return match after {
            "" => Some((name, None)),
            p => Some((name, Some(p.strip_prefix(':')?.parse().ok()?))),
        };
    }
    match v.rsplit_once(':') {
        Some((name, port)) => Some((name, Some(port.parse().ok()?))),
        None => Some((v, None)),
    }
}

/// Whether `host` is the bound loopback name or address (ADR 0005 D4).
pub fn host_allowed(host: &str, bound: SocketAddr) -> bool {
    let Some((name, port)) = split_host(host.trim()) else {
        return false;
    };
    if port.is_some_and(|p| p != bound.port()) {
        return false;
    }
    if name.eq_ignore_ascii_case("localhost") {
        return true;
    }
    name.parse::<IpAddr>().is_ok_and(|ip| ip == bound.ip())
}

impl McpState {
    /// The D4 header checks; `Some` is the refusal.
    fn guard(&self, headers: &HeaderMap) -> Option<Response> {
        if self.bound.ip().is_loopback() {
            let ok = headers
                .get(header::HOST)
                .and_then(|h| h.to_str().ok())
                .is_some_and(|h| host_allowed(h, self.bound));
            if !ok {
                return Some(plain(
                    StatusCode::FORBIDDEN,
                    "forbidden: the Host header must name this loopback endpoint (localhost or its address)",
                ));
            }
        }
        if let Some(origin) = headers.get(header::ORIGIN) {
            let o = origin.to_str().map(normalize_origin).unwrap_or_default();
            if !self.allow_origins.contains(&o) {
                return Some(plain(
                    StatusCode::FORBIDDEN,
                    "forbidden: this Origin is not allowed (serve --mcp-allow-origin)",
                ));
            }
        }
        None
    }

    fn new_session(&self, protocol: &'static str) -> String {
        let id = format!("{:032x}", rand::random::<u128>());
        let now = Instant::now();
        let idle = self.session_idle;
        let mut s = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        s.map
            .retain(|_, (_, used)| now.duration_since(*used) < idle);
        while s.map.len() >= MAX_SESSIONS {
            // The least recently used goes first.
            let Some(lru) = s
                .map
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            s.map.remove(&lru);
        }
        s.map.insert(id.clone(), (protocol, now));
        id
    }

    /// The session's protocol version, marking it used now; `None` for an
    /// unknown, ended or idle-expired one.
    fn session(&self, id: &str) -> Option<&'static str> {
        let now = Instant::now();
        let mut s = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let (protocol, used) = s.map.get_mut(id)?;
        if now.duration_since(*used) >= self.session_idle {
            s.map.remove(id);
            return None;
        }
        *used = now;
        Some(*protocol)
    }

    fn end_session(&self, id: &str) -> bool {
        let mut s = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        s.map.remove(id).is_some()
    }
}

fn server_name() -> (&'static str, &'static str) {
    ("memory-graph", crate::SERVER_VERSION)
}

async fn handle(State(st): State<Arc<McpState>>, req: Request) -> Response {
    if let Some(refused) = st.guard(req.headers()) {
        return close_if_body_unread(req.headers(), refused);
    }
    // ADR 0012 D9: with auth on, every request needs a client token (the
    // Origin and Host checks above still apply first).
    let role = if st.ctx.auth.enabled() {
        match st.ctx.auth.mcp_role(req.headers()) {
            Some(r) => Some(r),
            None => return close_if_body_unread(req.headers(), unauthorized()),
        }
    } else {
        None
    };
    // ADR 0013 PR 2: the tool's in-process service calls run with the token
    // as their caller (and the HTTP peer, for the per-peer audit window),
    // so the services decide every tool exactly as a gRPC call of that
    // token, once: reads by the read rule, `index_path`/`prune` per repo;
    // a follower forwards the principal to the leader. `None` with auth off.
    let peer = req.extensions().get::<McpPeer>().and_then(|p| p.0);
    let caller = st.ctx.auth.mcp_caller(req.headers(), peer);
    let session = req
        .headers()
        .get(SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    match *req.method() {
        Method::POST => {}
        Method::DELETE => {
            let r = match session {
                None => plain(StatusCode::BAD_REQUEST, "DELETE needs an Mcp-Session-Id"),
                Some(id) if st.end_session(&id) => StatusCode::OK.into_response(),
                Some(_) => plain(StatusCode::NOT_FOUND, "no such session"),
            };
            return close_if_body_unread(req.headers(), r);
        }
        _ => {
            // GET (a server-initiated SSE stream) is not offered in v1.
            let mut r = plain(
                StatusCode::METHOD_NOT_ALLOWED,
                "this endpoint takes POST (and DELETE to end a session)",
            );
            r.headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("POST, DELETE"));
            return close_if_body_unread(req.headers(), r);
        }
    }
    let too_long = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|n| n > MAX_BODY_BYTES as u64);
    let protocol_header = req
        .headers()
        .get(PROTOCOL_HEADER)
        .map(|v| v.to_str().unwrap_or("").to_string());
    if too_long {
        // The body is left unread: the connection must not be reused.
        return closing(plain(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body over 1 MiB",
        ));
    }
    // The whole body is read before any other answer (429 included), so a
    // refusal reaches a client still sending instead of a reset.
    let body: Body = req.into_body();
    let bytes = match to_bytes(body, MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(e) if is_length_limit(&e) => {
            return closing(plain(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body over 1 MiB",
            ))
        }
        Err(e) => {
            return closing(plain(
                StatusCode::BAD_REQUEST,
                &format!("reading the request body failed: {e}"),
            ))
        }
    };
    let parsed: Option<Value> = serde_json::from_slice(&bytes).ok();
    let method = parsed
        .as_ref()
        .and_then(|v| v.get("method"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let has_id = parsed.as_ref().is_some_and(|v| v.get("id").is_some());
    let (name, version) = server_name();

    if parsed.is_none() || method.as_deref() == Some("initialize") {
        // Parse errors and `initialize` need no store and no session.
        let mut server = McpServer::new(NoBackend, name, version);
        let reply = server.handle_bytes(&bytes);
        let Some(reply) = reply else {
            return StatusCode::ACCEPTED.into_response();
        };
        if parsed.is_none() {
            return json_reply(StatusCode::BAD_REQUEST, reply);
        }
        let mut r = json_reply(StatusCode::OK, reply);
        if let Some(v) = server.protocol_version() {
            let id = st.new_session(v);
            r.headers_mut().insert(
                SESSION_HEADER,
                HeaderValue::from_str(&id).expect("hex is a valid header value"),
            );
        }
        return r;
    }

    let Some(id) = session else {
        return plain(
            StatusCode::BAD_REQUEST,
            "missing Mcp-Session-Id: send initialize first",
        );
    };
    let Some(protocol) = st.session(&id) else {
        return plain(
            StatusCode::NOT_FOUND,
            "unknown or ended MCP session: initialize again",
        );
    };
    // A missing MCP-Protocol-Version is accepted (the session's version
    // applies); one naming another version is refused.
    if let Some(h) = protocol_header {
        if h != protocol {
            return plain(
                StatusCode::BAD_REQUEST,
                &format!("MCP-Protocol-Version {h:?} is not this session's ({protocol})"),
            );
        }
    }
    let tool = (method.as_deref() == Some("tools/call")).then(|| {
        let n = parsed
            .as_ref()
            .and_then(|v| v.pointer("/params/name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        tool_label(n)
    });
    if let (Some(role), Some(n)) = (
        role,
        parsed
            .as_ref()
            .filter(|_| tool.is_some())
            .and_then(|v| v.pointer("/params/name"))
            .and_then(Value::as_str),
    ) {
        let need = tool_need(n);
        if !role.covers(need) {
            return plain(
                StatusCode::FORBIDDEN,
                &format!(
                    "forbidden: this tool needs a token with the `{}` role",
                    need.as_str()
                ),
            );
        }
    }
    // Taken only now: a request with a bad session gets its own error.
    let Ok(permit) = Arc::clone(&st.inflight).try_acquire_owned() else {
        if let Some(t) = &tool {
            st.ctx.raft.obs.observe_mcp_call(t, "refused");
        }
        let mut r = plain(
            StatusCode::TOO_MANY_REQUESTS,
            "too many MCP requests in flight (serve --mcp-max-inflight); retry",
        );
        r.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        return r;
    };
    // ADR 0009 D5/D9: one `mcp.tools_call` span per tool call, with the
    // tool's (bounded) label and the outcome; never its arguments.
    let span = match &tool {
        Some(t) => tracing::info_span!(
            "mcp.tools_call",
            memory_graph.tool = %t,
            outcome = tracing::field::Empty,
        ),
        None => tracing::Span::none(),
    };
    let is_write = parsed
        .as_ref()
        .filter(|_| tool.is_some())
        .and_then(|v| v.pointer("/params/name"))
        .and_then(Value::as_str)
        .is_some_and(graph_mcp::is_write_tool);
    let write_permit = if is_write && st.index_root.is_some() {
        match Arc::clone(&st.writes_inflight).try_acquire_owned() {
            Ok(p) => Some(p),
            Err(_) => {
                drop(permit);
                if let Some(t) = &tool {
                    st.ctx.raft.obs.observe_mcp_call(t, "refused");
                }
                let mut r = plain(
                    StatusCode::TOO_MANY_REQUESTS,
                    "too many MCP write calls in flight; retry",
                );
                r.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
                return r;
            }
        }
    } else {
        None
    };
    let call_timeout = if is_write {
        st.write_call_timeout
    } else {
        st.call_timeout
    };
    // ADR 0013 D5: hide the write tools the token has no permit for
    // anywhere (still callable, and refused by their own check).
    let hidden: Vec<String> = {
        let compute = || {
            [
                ("index_path", graph_authz::Action::Index),
                ("prune", graph_authz::Action::Prune),
            ]
            .into_iter()
            .filter(|(_, a)| !st.ctx.auth.any_permit(*a))
            .map(|(t, _)| t.to_string())
            .collect()
        };
        match &caller {
            Some(c) => crate::auth::CALLER.sync_scope(c.clone(), compute),
            None => compute(),
        }
    };
    let rt = tokio::runtime::Handle::current();
    let svc = Arc::clone(&st.svc);
    let write_svc = Arc::clone(&st.write_svc);
    let index_root = st.index_root.clone();
    let excluded = st.excluded.clone();
    let view = st.view;
    let delay = st.delay;
    let work = tokio::task::spawn_blocking(move || {
        // Held until the read really ends, past a timed-out answer too, so
        // `--mcp-max-inflight` bounds the blocking work.
        let _permit = permit;
        let _write_permit = write_permit;
        if let Some(d) = delay {
            std::thread::sleep(d);
        }
        let store = backend::InProcessStore::new(svc, rt.clone(), view).with_caller(caller.clone());
        let stale = store.stale_counter();
        let mut backend = StoreBackend::remote(
            Box::new(store),
            Box::new(move || stale.load(Ordering::SeqCst)),
        );
        if let Some(root) = index_root {
            let writer = backend::InProcessWriter::new(write_svc, rt).with_caller(caller);
            match graph_mcp::WriteAccess::new(&root, Box::new(writer)) {
                Ok(w) => backend = backend.with_writes(w.with_excluded(excluded)),
                // The root was checked at start; if it is gone now, the
                // write tools are left out of this call (an unknown tool).
                Err(e) => tracing::warn!(error = %e, "MCP index root"),
            }
        }
        let backend = backend.with_hidden(hidden);
        let mut server = McpServer::resumed(backend, name, version, protocol)
            .expect("a session holds a supported version");
        server.handle_bytes(&bytes)
    });
    let outcome = {
        use tracing::Instrument;
        tokio::time::timeout(call_timeout, work)
            .instrument(span.clone())
            .await
    };
    let reply = match outcome {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "MCP call failed");
            if let Some(t) = &tool {
                st.ctx.raft.obs.observe_mcp_call(t, "internal");
                span.record("outcome", "internal");
            }
            let id = parsed.as_ref().and_then(|v| v.get("id")).cloned();
            return json_reply(
                StatusCode::OK,
                rpc_error(id, graph_mcp::INTERNAL_ERROR, "internal error"),
            );
        }
        Err(_) => {
            if let Some(t) = &tool {
                st.ctx.raft.obs.observe_mcp_call(t, "timeout");
                span.record("outcome", "timeout");
            }
            if !has_id {
                return StatusCode::ACCEPTED.into_response();
            }
            let id = parsed.as_ref().and_then(|v| v.get("id")).cloned();
            return json_reply(
                StatusCode::OK,
                rpc_error(
                    id,
                    REQUEST_TIMEOUT,
                    &if is_write {
                        format!(
                            "the call did not finish within {} s (the endpoint's per-call deadline); it may still complete, and retrying it is safe",
                            call_timeout.as_secs_f64()
                        )
                    } else {
                        // #412: say how to make the read cheaper.
                        format!(
                            "the call did not finish within {} s (the endpoint's per-call deadline); {}",
                            call_timeout.as_secs_f64(),
                            graph_mcp::TIMEOUT_HINT
                        )
                    },
                ),
            );
        }
    };
    let Some(reply) = reply else {
        return StatusCode::ACCEPTED.into_response();
    };
    if let Some(t) = &tool {
        let outcome = call_outcome(&reply);
        st.ctx.raft.obs.observe_mcp_call(t, outcome);
        span.record("outcome", outcome);
    }
    json_reply(StatusCode::OK, reply)
}

fn rpc_error(id: Option<Value>, code: i64, message: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(Value::Null),
        "error": {"code": code, "message": message}
    })
    .to_string()
}

/// The metrics label of a tool name: a known tool, or `unknown` (a client
/// cannot grow the label set).
fn tool_label(name: &str) -> String {
    let known = graph_mcp::listed_tools(true)
        .iter()
        .any(|t| t["name"] == name);
    if known {
        name.to_string()
    } else {
        "unknown".into()
    }
}

/// `ok`, `error` (an `isError` result) or `rejected` (a JSON-RPC error).
fn call_outcome(reply: &str) -> &'static str {
    match serde_json::from_str::<Value>(reply) {
        Ok(v) if v.get("error").is_some() => "rejected",
        Ok(v) if v.pointer("/result/isError") == Some(&Value::Bool(true)) => "error",
        Ok(_) => "ok",
        Err(_) => "rejected",
    }
}

/// `initialize` and parse errors touch no store.
struct NoBackend;

impl graph_mcp::McpBackend for NoBackend {
    fn read(&self, _: &graph_mcp::ToolCall) -> Result<Value, graph_mcp::ToolError> {
        Err(graph_mcp::ToolError::Store(StoreError::Protocol(
            "no session".into(),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn host_check_accepts_only_the_bound_loopback_name_or_address() {
        let b = at("127.0.0.1:7071");
        for ok in ["127.0.0.1:7071", "127.0.0.1", "localhost:7071", "LOCALHOST"] {
            assert!(host_allowed(ok, b), "{ok}");
        }
        for bad in [
            "evil.example:7071",
            "127.0.0.1:7072",
            "127.0.0.2:7071",
            "localhost:80",
            "localhost.evil.example",
            "",
            "127.0.0.1:x",
            "[::1]:7071",
        ] {
            assert!(!host_allowed(bad, b), "{bad}");
        }
        let v6 = at("[::1]:9000");
        assert!(host_allowed("[::1]:9000", v6));
        assert!(host_allowed("[::1]", v6));
        assert!(host_allowed("localhost:9000", v6));
        assert!(!host_allowed("127.0.0.1:9000", v6));
        assert!(!host_allowed("[::1]x", v6));
    }

    #[test]
    fn a_non_loopback_bind_needs_allow_remote() {
        for a in ["0.0.0.0:0", "10.1.2.3:7071", "[::]:0"] {
            let mut c = McpConfig::new(at(a));
            let e = check_bind(&c).unwrap_err().to_string();
            assert!(e.contains("--mcp-allow-remote"), "{e}");
            c.allow_remote = true;
            check_bind(&c).unwrap();
        }
        for a in ["127.0.0.1:0", "127.0.0.9:7071", "[::1]:0"] {
            check_bind(&McpConfig::new(at(a))).unwrap();
        }
        let mut c = McpConfig::new(at("127.0.0.1:0"));
        c.max_inflight = 0;
        assert!(check_bind(&c).is_err());
    }

    #[test]
    fn outcomes_and_labels() {
        assert_eq!(call_outcome(r#"{"error":{"code":-32602}}"#), "rejected");
        assert_eq!(call_outcome(r#"{"result":{"isError":true}}"#), "error");
        assert_eq!(call_outcome(r#"{"result":{"isError":false}}"#), "ok");
        assert_eq!(tool_label("search"), "search");
        assert_eq!(tool_label("drop_tables"), "unknown");
    }
}
