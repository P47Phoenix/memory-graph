//! The connection: endpoint selection, the `Hello` handshake, and the retry
//! policy every RPC goes through.
use crate::auth::AuthChannel as Channel;
use crate::{ClientConfig, ReadMode, RetryConfig};
use graph_proto::error::WireError;
use graph_proto::error::{is_transient_rejection, is_transport_loss};
use graph_proto::pb::admin_client::AdminClient;
use graph_proto::pb::store_client::StoreClient;
use graph_proto::pb::write_client::WriteClient;
use graph_proto::ReadMeta;
use graph_proto::{pb, status_to_store_error, SendVersion, View, PROTOCOL_VERSION};
use graph_store::StoreError;
use rand::Rng;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tonic::service::interceptor::InterceptedService;
use tonic::{Code, Status};

/// What the server said in `Hello`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloInfo {
    pub protocol_version: u32,
    pub server_version: String,
    pub store_format_version: u64,
    pub extractors_hash: String,
    pub node_id: u64,
    pub leader_id: Option<u64>,
    pub leader_addr: Option<String>,
    pub cluster_id: String,
    /// Optional features the server supports (ADR 0011 D6); empty for a
    /// server older than the field.
    pub capabilities: Vec<String>,
    /// The server checks bearer tokens (ADR 0012).
    pub auth_required: bool,
    /// The endpoint that answered.
    pub endpoint: String,
}

impl From<(pb::HelloResponse, String)> for HelloInfo {
    fn from((h, endpoint): (pb::HelloResponse, String)) -> Self {
        Self {
            protocol_version: h.protocol_version,
            server_version: h.server_version,
            store_format_version: h.store_format_version,
            extractors_hash: h.extractors_hash,
            node_id: h.node_id,
            leader_id: h.leader_id,
            leader_addr: h.leader_addr,
            cluster_id: h.cluster_id,
            capabilities: h.capabilities,
            auth_required: h.auth_required,
            endpoint,
        }
    }
}

/// One synchronous call as a `client` span (ADR 0009 D5), a child of the
/// caller's current span. The future runs instrumented with it, so the
/// `SendVersion` interceptor sees it as current and injects its W3C
/// context even though the call runs on the store's own runtime. Without
/// a `tracing-opentelemetry` layer in the process the span exports
/// nothing and nothing is injected.
pub fn traced<F: Future>(fut: F) -> tracing::instrument::Instrumented<F> {
    use tracing::Instrument;
    fut.instrument(tracing::info_span!("client"))
}

/// Drive `fut` to completion on `rt` from synchronous code. Panics when
/// called from inside any tokio runtime: the caller would block a runtime
/// worker (or deadlock a current-thread runtime) waiting on another.
#[track_caller]
pub fn block_on<F: Future>(rt: &tokio::runtime::Runtime, fut: F) -> F::Output {
    if tokio::runtime::Handle::try_current().is_ok() {
        panic!(
            "graph_client::RemoteStore was called from inside a tokio runtime; its Store methods \
             are a synchronous facade that blocks on an owned runtime. Call it from a plain thread \
             (std::thread::spawn or tokio::task::spawn_blocking), not from an async task."
        );
    }
    rt.block_on(fut)
}

/// Which deadline an RPC retries under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Read,
    Write,
}

/// A capability (ADR 0011 D6) the server must list in `Hello` before a
/// call is sent to it, and the error answered when it does not. Checked on
/// every attempt against the `Hello` of the endpoint that attempt goes to,
/// so a call that fails over to an older server (issue #343) is refused
/// with that error instead of reaching it.
#[derive(Debug, Clone, Copy)]
pub struct Requires {
    pub capability: &'static str,
    pub missing: fn() -> StoreError,
}

impl Requires {
    fn met_by(&self, hello: &HelloInfo) -> bool {
        hello.capabilities.iter().any(|c| c == self.capability)
    }
}

/// Where unpinned calls go. The endpoint, its channel and its `Hello` are
/// swapped together under one lock, so no caller ever pairs an endpoint
/// with another server's `Hello`.
struct Active {
    endpoint: String,
    channel: Channel,
    /// This endpoint's `Hello`; `None` right after a switch (rotation or a
    /// `NotLeader` redirect) until the next call verifies it (issue #343).
    hello: Option<Arc<HelloInfo>>,
    /// The last `Hello` verified on any endpoint (what [`Conn::hello`]
    /// reports while the active endpoint is not yet verified).
    last_hello: Arc<HelloInfo>,
    /// Bumped by every switch: a verification installs its `Hello` only if
    /// no other switch happened while it was in flight.
    epoch: u64,
}

/// A snapshot handle's node, with the `Hello` that node answered.
struct Pinned {
    endpoint: String,
    channel: Channel,
    hello: Arc<HelloInfo>,
}

pub struct Conn {
    cfg: ClientConfig,
    active: RwLock<Active>,
    reads: Arc<ReadLog>,
    /// Open snapshot handles and the endpoint each was opened on: a handle
    /// is node-local (ADR 0004 D8), so its reads go there and never rotate.
    pins: Mutex<HashMap<u64, Pinned>>,
}

/// The connect timeout of the first, no-retry pass over several endpoints.
pub const QUICK_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);

/// The [`ReadMeta`] of this connection's reads: the last one, and whether
/// any so far was `stale_possible` (what a CLI command reports).
#[derive(Debug, Default)]
pub struct ReadLog {
    inner: Mutex<ReadLogInner>,
}

#[derive(Debug, Default, Clone, Copy)]
struct ReadLogInner {
    last: Option<ReadMeta>,
    any_stale: bool,
    reads: u64,
    stale_reads: u64,
}

impl ReadLog {
    fn note(&self, m: ReadMeta) {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.last = Some(m);
        g.any_stale |= m.stale_possible;
        g.reads += 1;
        g.stale_reads += u64::from(m.stale_possible);
    }

    /// The meta of the last read that carried one.
    pub fn last(&self) -> Option<ReadMeta> {
        self.snapshot().last
    }

    /// Whether any read so far may have missed acknowledged writes; `None`
    /// before the first read that carried a meta.
    pub fn stale_possible(&self) -> Option<bool> {
        let g = self.snapshot();
        (g.reads > 0).then_some(g.any_stale)
    }

    /// How many reads so far carried `stale_possible`: a long-lived caller
    /// (`memory-graph mcp`) compares it before and after one call to know
    /// whether that call's reads may have missed acknowledged writes.
    pub fn stale_reads(&self) -> u64 {
        self.snapshot().stale_reads
    }

    fn snapshot(&self) -> ReadLogInner {
        *self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// No message size limit on either direction: a `FileBytes` may carry a
/// file up to the store's 4 GiB cap and a `Children` answer a large file.
const NO_LIMIT: usize = usize::MAX;

/// A lazily connecting channel to `addr` that carries `cfg`'s credentials,
/// through the one connector (ADR 0016 D3): `https://` or a bare address
/// of a TLS connection (`cfg.tls`) dials TLS.
fn lazy(addr: &str, connect_timeout: Duration, cfg: &ClientConfig) -> Result<Channel, StoreError> {
    Ok(Channel::new(
        crate::tls::channel_lazy(addr, cfg.tls.as_ref(), connect_timeout)
            .map_err(StoreError::Rejected)?,
        cfg.credentials.as_ref(),
    ))
}

/// ADR 0016 D3: one transport per connection. Any `https://` endpoint makes
/// it TLS (the public roots unless `cfg.tls` says otherwise), and every
/// bare address the servers hand back (a leader, a member) is then dialled
/// with TLS too; a mix of `https://` and `http://` endpoints is refused.
fn settle_transport(mut cfg: ClientConfig) -> Result<ClientConfig, StoreError> {
    use crate::tls::{scheme_of, Scheme, TlsClient};
    let https = cfg
        .endpoints
        .iter()
        .any(|e| scheme_of(e) == Some(Scheme::Https));
    if https && cfg.tls.is_none() {
        cfg.tls = Some(TlsClient::public());
    }
    let http = cfg
        .endpoints
        .iter()
        .any(|e| scheme_of(e) == Some(Scheme::Http));
    if http && cfg.tls.is_some() {
        return Err(StoreError::Rejected(
            "the server endpoints mix TLS (https://) and plaintext (http://); a cluster is all \
             one or the other"
                .into(),
        ));
    }
    Ok(cfg)
}

/// A status without a typed detail from the transport layer (connection
/// refused, reset) is `UNAVAILABLE`; a connection lost under a call in
/// flight (the server died mid-stream) is `UNKNOWN` "transport error" (a
/// bare `UNKNOWN`, e.g. a handler panic, is not),
/// `CANCELLED` or `DEADLINE_EXCEEDED`. Both name the endpoint, and neither
/// is ever a protocol error.
fn map_status(endpoint: &str, s: &Status) -> StoreError {
    // ADR 0016 D8: a TLS failure under the call, found by type.
    if let Some(m) = crate::tls::tls_failure(s) {
        return StoreError::Tls(format!("server {endpoint}: {m}"));
    }
    if s.details().is_empty() {
        if s.code() == Code::Unavailable {
            return StoreError::Storage(format!("server {endpoint} unavailable: {}", s.message()));
        }
        if is_transport_loss(s.code(), s.message()) {
            return StoreError::Storage(format!(
                "server {endpoint} connection lost: {}",
                s.message()
            ));
        }
    }
    status_to_store_error(s)
}

/// Whether a failed call may be retried: `UNAVAILABLE` always (a typed
/// `Locked`, or the transport), and for a write also a detail-less
/// transport loss (every write is idempotent on a retry of the same
/// request, ADR 0004 D2/D7, so a write that did land is safe to resend).
fn retryable(kind: Kind, s: &Status) -> bool {
    if crate::tls::tls_failure(s).is_some() {
        // Final: retrying cannot fix a certificate (ADR 0016 D8).
        return false;
    }
    s.code() == Code::Unavailable
        || (kind == Kind::Write
            && s.details().is_empty()
            && is_transport_loss(s.code(), s.message()))
}

/// Whether a read that lost its connection (the node died under it: a
/// detail-less transport loss) moves to the next endpoint and is resent:
/// only with several endpoints configured (with one, the loss is reported
/// at once, as before). A read has no effect, so the resend is safe.
/// Reads under a snapshot handle never do (pinned: the handle exists only
/// on its node).
fn read_moves_on(kind: Kind, endpoints: usize, s: &Status) -> bool {
    kind == Kind::Read
        && endpoints > 1
        && s.details().is_empty()
        && is_transport_loss(s.code(), s.message())
}

/// Whether a write was refused only for now (a typed transient refusal,
/// issue #225: `Admin.Remove`'s quorum guard while a new leader has not yet
/// matched a peer that is up). Retried until the write deadline, which then
/// reports the refusal itself, not `NoLeader`: a leader answered, and the
/// voter it cannot reach is the reason.
fn transient_refusal(kind: Kind, s: &Status) -> bool {
    kind == Kind::Write && is_transient_rejection(s)
}

/// The longest pause between two attempts of a transiently refused write:
/// what clears it (a new leader's first append to a peer, a heartbeat to a
/// voter that came back) takes a heartbeat or two, not the full back-off.
const TRANSIENT_RETRY_MAX: Duration = Duration::from_millis(250);

/// Consecutive `NotLeader` switches after which the client backs off
/// before the next one (two nodes naming each other as leader during an
/// election would otherwise ping-pong with no delay).
const SWITCHES_BEFORE_BACKOFF: u32 = 2;

/// How many times one write's deadline is restarted after a long attempt
/// that a leader change cut short (issue #410): enough for a long `Index`
/// stream to ride out several leader changes, not unbounded.
const MAX_WRITE_EXTENSIONS: u32 = 16;

/// Whether a failed write attempt restarts the write deadline (issue
/// #410): it ran at least half the deadline and ended on a `NotLeader`
/// redirect or a detail-less lost connection (the leader stepped down or
/// died while serving it). Never on `NoLeader` or any other answer.
fn extends_deadline(
    kind: Kind,
    st: &Status,
    wire: &WireError,
    took: Duration,
    budget: Duration,
) -> bool {
    if kind != Kind::Write || took < budget / 2 || crate::tls::tls_failure(st).is_some() {
        return false;
    }
    match wire {
        WireError::NotLeader { .. } => true,
        WireError::NoLeader { .. } => false,
        _ => st.details().is_empty() && is_transport_loss(st.code(), st.message()),
    }
}

/// The delay before following a `NotLeader` redirect: none for the first
/// switch in a row, jittered from the second on.
fn switch_delay(retry: &RetryConfig, consecutive_switches: u32, attempt: u32) -> Duration {
    if consecutive_switches >= SWITCHES_BEFORE_BACKOFF {
        jitter(retry, attempt)
    } else {
        Duration::ZERO
    }
}

fn jitter(retry: &RetryConfig, attempt: u32) -> Duration {
    let exp = retry.base.saturating_mul(1u32 << attempt.min(16));
    let cap = exp.min(retry.cap);
    let half = cap / 2;
    let extra = cap.saturating_sub(half);
    let ms = rand::thread_rng().gen_range(0..=extra.as_millis().max(1) as u64);
    half + Duration::from_millis(ms)
}

/// A channel whose every call carries the `mg-protocol-version` header.
pub type VersionedChannel = InterceptedService<Channel, SendVersion>;

pub fn store_client(ch: Channel) -> StoreClient<VersionedChannel> {
    StoreClient::with_interceptor(ch, SendVersion)
        .max_decoding_message_size(NO_LIMIT)
        .max_encoding_message_size(NO_LIMIT)
}

pub fn write_client(ch: Channel) -> WriteClient<VersionedChannel> {
    WriteClient::with_interceptor(ch, SendVersion)
        .max_decoding_message_size(NO_LIMIT)
        .max_encoding_message_size(NO_LIMIT)
}

pub fn admin_client(ch: Channel) -> AdminClient<VersionedChannel> {
    AdminClient::with_interceptor(ch, SendVersion)
        .max_decoding_message_size(NO_LIMIT)
        .max_encoding_message_size(NO_LIMIT)
}

pub fn health_client(ch: Channel) -> tonic_health::pb::health_client::HealthClient<Channel> {
    tonic_health::pb::health_client::HealthClient::new(ch)
}

impl Conn {
    /// Connect to the first endpoint that answers `Hello` with the right
    /// protocol version.
    pub async fn connect(cfg: ClientConfig) -> Result<Conn, StoreError> {
        if cfg.endpoints.is_empty() {
            return Err(StoreError::Rejected("no server endpoint given".into()));
        }
        let cfg = settle_transport(cfg)?;
        let mut last = None;
        // With several endpoints, one quick pass (no retries) first, so a
        // dead node early in the list costs one refused connect, not the
        // whole retry budget; then the retrying pass.
        // The quick pass also connects with a short timeout
        // (`QUICK_CONNECT_TIMEOUT`): a refused connect to a dead local port
        // can take ~2 s on Windows (SYN retries), a black-holed one the
        // whole connect timeout.
        let quick = cfg.endpoints.len() > 1;
        let passes: &[bool] = if quick { &[false, true] } else { &[true] };
        for &retry in passes {
            for ep in cfg.endpoints.clone() {
                let timeout = if retry {
                    cfg.connect_timeout
                } else {
                    cfg.connect_timeout.min(QUICK_CONNECT_TIMEOUT)
                };
                let channel = lazy(&ep, timeout, &cfg)?;
                match Self::hello_on(&ep, &channel, &cfg, retry).await {
                    Ok(h) => {
                        let hello = Arc::new(HelloInfo::from((h, ep.clone())));
                        // Later calls get the full connect timeout.
                        let channel = if retry {
                            channel
                        } else {
                            lazy(&ep, cfg.connect_timeout, &cfg)?
                        };
                        return Ok(Conn {
                            cfg,
                            active: RwLock::new(Active {
                                endpoint: ep,
                                channel,
                                hello: Some(Arc::clone(&hello)),
                                last_hello: hello,
                                epoch: 0,
                            }),
                            reads: Arc::default(),
                            pins: Mutex::default(),
                        });
                    }
                    Err(e) => {
                        tracing::debug!(endpoint = %ep, error = %e, "hello failed");
                        // A protocol mismatch or an auth refusal is
                        // definitive for that server; an unreachable
                        // endpoint means try the next.
                        if matches!(
                            e,
                            StoreError::Protocol(_)
                                | StoreError::Unauthenticated(_)
                                | StoreError::PermissionDenied { .. }
                                | StoreError::Tls(_)
                        ) {
                            return Err(e);
                        }
                        last = Some(e);
                    }
                }
            }
        }
        Err(last.unwrap_or_else(|| StoreError::Rejected("no server endpoint given".into())))
    }

    async fn hello_on(
        endpoint: &str,
        channel: &Channel,
        cfg: &ClientConfig,
        retry: bool,
    ) -> Result<pb::HelloResponse, StoreError> {
        let mut client = store_client(channel.clone());
        let deadline = Instant::now() + cfg.retry.budget;
        let mut attempt = 0u32;
        loop {
            let r = client.hello(hello_request(cfg)).await;
            match r {
                Ok(resp) => return check_hello(resp.into_inner(), cfg),
                // Also when the connection was lost under the call, as by a
                // server that has finished starting and hands its listener
                // over (issue #485): a `Hello` has no effect, so it is safe
                // to send again.
                Err(st)
                    if retry
                        && (st.code() == Code::Unavailable
                            || is_transport_loss(st.code(), st.message()))
                        && st.details().is_empty()
                        && crate::tls::tls_failure(&st).is_none() =>
                {
                    let delay = jitter(&cfg.retry, attempt);
                    if Instant::now() + delay > deadline {
                        return Err(map_status(endpoint, &st));
                    }
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                Err(st) => return Err(map_status(endpoint, &st)),
            }
        }
    }

    /// The `Hello` of the active endpoint, or, right after a switch that
    /// no call has verified yet, the last one verified (its `endpoint`
    /// says which server it came from). Informational only: what a call
    /// requires is checked per attempt ([`Requires`]).
    pub fn hello(&self) -> Arc<HelloInfo> {
        let a = self
            .active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(a.hello.as_ref().unwrap_or(&a.last_hello))
    }

    pub fn config(&self) -> &ClientConfig {
        &self.cfg
    }

    /// The read metas this connection received (shared).
    pub fn read_log(&self) -> Arc<ReadLog> {
        Arc::clone(&self.reads)
    }

    /// Record a streamed read's meta (taken from its response headers).
    pub fn note(&self, m: Option<ReadMeta>) {
        if let Some(m) = m {
            self.reads.note(m);
        }
    }

    /// A read's answer: records its `mg-read-meta` header, if any.
    pub fn answer<T>(&self, r: tonic::Response<T>) -> T {
        if let Some(m) = ReadMeta::from_metadata(r.metadata()) {
            self.reads.note(m);
        }
        r.into_inner()
    }

    /// Move to the configured endpoint after the active one (with more
    /// than one configured): a dead or leaderless node does not hold the
    /// client when another may answer. A call resent to another endpoint
    /// after its transport was lost is safe: a read has no effect, and
    /// every write is idempotent on a resend of the same request (ADR 0004
    /// D2/D7). Reads under a snapshot handle never rotate (see
    /// [`pin`](Self::pin)).
    ///
    /// `from_epoch` is the epoch of the active endpoint the failed attempt
    /// used: the rotation happens only if no other switch happened since
    /// (a compare-and-swap), so several callers failing on the same node
    /// at once move the connection one step, not back and forth.
    fn rotate(&self, from_epoch: u64) {
        let eps = &self.cfg.endpoints;
        if eps.len() < 2 {
            return;
        }
        let mut a = self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if a.epoch != from_epoch {
            return;
        }
        let next = eps
            .iter()
            .position(|e| *e == a.endpoint)
            .map_or(0, |i| (i + 1) % eps.len());
        if let Ok(channel) = lazy(&eps[next], self.cfg.connect_timeout, &self.cfg) {
            switch_locked(&mut a, &eps[next], channel);
        }
    }

    /// The active endpoint (where unpinned calls go now).
    pub fn active_endpoint(&self) -> String {
        self.channel().0
    }

    /// Pin snapshot handle `id` to the node it was opened on: the one
    /// that answered `hello` (its reads are checked against it).
    pub fn pin(&self, id: u64, hello: Arc<HelloInfo>) -> Result<(), StoreError> {
        let (cur, ch) = self.channel();
        let endpoint = hello.endpoint.clone();
        let channel = if cur == endpoint {
            ch
        } else {
            lazy(&endpoint, self.cfg.connect_timeout, &self.cfg)?
        };
        self.pins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id,
                Pinned {
                    endpoint,
                    channel,
                    hello,
                },
            );
        Ok(())
    }

    /// Forget snapshot handle `id`'s pin (it was closed).
    pub fn unpin(&self, id: u64) {
        self.pins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    }

    /// The endpoint, channel and `Hello` snapshot handle `id` is pinned to.
    fn pinned(&self, id: u64) -> Option<Target> {
        self.pins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .map(|p| Target {
                endpoint: p.endpoint.clone(),
                channel: p.channel.clone(),
                hello: Some(Arc::clone(&p.hello)),
                epoch: 0,
            })
    }

    /// Run a read of `view`: [`call`](Self::call) with `Kind::Read`, except
    /// that a snapshot view goes to the node its handle was opened on and
    /// never moves (the handle exists only there).
    pub async fn read_call<T, F, Fut>(&self, view: View, f: F) -> Result<T, StoreError>
    where
        F: Fn(Channel) -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        self.read_call_requiring(view, None, f).await
    }

    /// [`read_call`](Self::read_call), sent only to a server whose `Hello`
    /// lists `requires` (checked on every attempt).
    pub async fn read_call_requiring<T, F, Fut>(
        &self,
        view: View,
        requires: Option<Requires>,
        f: F,
    ) -> Result<T, StoreError>
    where
        F: Fn(Channel) -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        let pin = match view {
            View::Snapshot(id) => self.pinned(id),
            View::Local | View::Linearizable => None,
        };
        self.call_at(Kind::Read, pin, requires, f)
            .await
            .map(|(v, _)| v)
    }

    /// The read deadline (the retry budget, `--read-deadline`), sent as a
    /// read's `grpc-timeout` where the server bounds its work by it
    /// (`SearchSymbols`, ADR 0011 D3).
    pub fn read_deadline(&self) -> Duration {
        self.cfg.retry.budget
    }

    /// The read view for this connection's configured mode.
    pub fn view(&self) -> View {
        match self.cfg.read_mode {
            ReadMode::Local => View::Local,
            ReadMode::Linearizable => View::Linearizable,
        }
    }

    fn channel(&self) -> (String, Channel) {
        let a = self
            .active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (a.endpoint.clone(), a.channel.clone())
    }

    /// The active endpoint, its channel and its `Hello` (if verified), read
    /// together under one lock.
    fn target(&self) -> Target {
        let a = self
            .active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Target {
            endpoint: a.endpoint.clone(),
            channel: a.channel.clone(),
            hello: a.hello.clone(),
            epoch: a.epoch,
        }
    }

    /// Make `addr` the active endpoint. Its `Hello` is unknown until the
    /// next attempt verifies it ([`verify`](Self::verify)): no RPC is sent
    /// here, so a switch never fails over again by itself.
    fn switch_to(&self, addr: &str) -> Result<(), StoreError> {
        let channel = lazy(addr, self.cfg.connect_timeout, &self.cfg)?;
        let mut a = self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        switch_locked(&mut a, addr, channel);
        Ok(())
    }

    /// Send `Hello` once (no retry, no rotation) to `t`'s endpoint, bounded
    /// by `deadline` (with a small floor): a node that accepts the
    /// connection but never answers fails the attempt with a detail-less
    /// `DEADLINE_EXCEEDED`, which the retry loop handles like any lost
    /// call. `Err(Ok(status))`: the RPC failed, and the caller treats the
    /// status like a failed call's (retry, rotate, or report, within the
    /// same deadline); `Err(Err(e))`: the server answered but is unusable
    /// (another protocol version, or it refused the credential), final for
    /// this call as at connect.
    async fn hello_once(
        &self,
        t: &Target,
        deadline: Instant,
    ) -> Result<Arc<HelloInfo>, Result<Status, StoreError>> {
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .max(HELLO_TIMEOUT_FLOOR);
        let mut req = tonic::Request::new(hello_request(&self.cfg));
        req.set_timeout(wait);
        let mut client = store_client(t.channel.clone());
        let resp = match tokio::time::timeout(wait, client.hello(req)).await {
            Ok(r) => r.map_err(Ok)?,
            Err(_) => {
                return Err(Ok(Status::deadline_exceeded(format!(
                    "Hello to {} timed out",
                    t.endpoint
                ))))
            }
        };
        let h = check_hello(resp.into_inner(), &self.cfg).map_err(Err)?;
        Ok(Arc::new(HelloInfo::from((h, t.endpoint.clone()))))
    }

    /// [`hello_once`](Self::hello_once) to `t`, the active endpoint, and
    /// install the answer as its `Hello` unless another switch happened
    /// meanwhile (`t.epoch` is no longer the active one). `replace`: also
    /// over an already verified `Hello` (a fresh check of a cached one);
    /// otherwise only while it is still unverified.
    async fn verify(
        &self,
        t: &Target,
        deadline: Instant,
        replace: bool,
    ) -> Result<Arc<HelloInfo>, Result<Status, StoreError>> {
        let hello = self.hello_once(t, deadline).await?;
        let mut a = self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if a.epoch == t.epoch && (replace || a.hello.is_none()) {
            if a.last_hello.cluster_id != hello.cluster_id {
                tracing::warn!(
                    endpoint = %t.endpoint,
                    from = %a.last_hello.cluster_id,
                    to = %hello.cluster_id,
                    "the new endpoint belongs to another cluster"
                );
            }
            a.hello = Some(Arc::clone(&hello));
            a.last_hello = Arc::clone(&hello);
        }
        Ok(hello)
    }

    /// A `Hello` refused definitively (`e`: another protocol version, or a
    /// refused credential) ends this call with `e`; unpinned and with
    /// several endpoints, the connection first moves past that node, so a
    /// long-lived client's next call tries the next one instead of staying
    /// on it.
    fn refused(&self, pinned: bool, epoch: u64, e: StoreError) -> StoreError {
        if !pinned {
            self.rotate(epoch);
        }
        e
    }

    /// Run `f` (which builds and awaits one RPC on the channel it is
    /// given), retrying `UNAVAILABLE` (and, for a write, a lost connection)
    /// with jittered back-off within the budget (`Kind::Read`: the retry
    /// budget; `Kind::Write`: the write deadline), switching endpoint on a
    /// `NotLeader` that names the leader (with back-off from the second
    /// switch in a row), waiting `retry_after_ms` on `NoLeader`, and
    /// resending a write refused transiently (issue #225) to the same
    /// endpoint.
    ///
    /// A write attempt that ran at least half the write deadline and was
    /// then cut short by a leader change (a `NotLeader` redirect or a lost
    /// connection; never `NoLeader`) starts a full deadline again, up to
    /// `MAX_WRITE_EXTENSIONS` times (issue #410).
    ///
    /// A write that exhausts its deadline on a retryable error answers
    /// `NoLeader` (exit code 4 in the CLI): no leader accepted it in time,
    /// whether the server was unreachable, lost mid-call or electing. One
    /// that exhausts it on a transient refusal answers that refusal.
    pub async fn call<T, F, Fut>(&self, kind: Kind, f: F) -> Result<T, StoreError>
    where
        F: Fn(Channel) -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        self.call_at(kind, None, None, f).await.map(|(v, _)| v)
    }

    /// [`call`](Self::call), sent only to a server whose `Hello` lists
    /// `requires`: checked on every attempt against the endpoint that
    /// attempt goes to, so a failover to an older server answers
    /// `requires.missing` and never sends the request there.
    pub async fn call_requiring<T, F, Fut>(
        &self,
        kind: Kind,
        requires: Requires,
        f: F,
    ) -> Result<T, StoreError>
    where
        F: Fn(Channel) -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        self.call_at(kind, None, Some(requires), f)
            .await
            .map(|(v, _)| v)
    }

    /// Send `f` once to the active endpoint: no retry, no endpoint
    /// rotation, no resend after a lost connection (for a long, non-
    /// idempotent-looking call such as `Admin.UploadSnapshot`, whose server
    /// forwards to the leader itself). It may reach an active endpoint
    /// whose `Hello` is not yet verified after a switch; no call sent this
    /// way requires a capability.
    pub async fn call_once<T, F, Fut>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(Channel) -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        let (endpoint, channel) = self.channel();
        f(channel).await.map_err(|st| map_status(&endpoint, &st))
    }

    /// [`call`](Self::call), also returning the `Hello` of the endpoint
    /// that answered (its `endpoint` names it).
    /// `pin`: send only there (a snapshot handle's node): no rotation, no
    /// `NotLeader` switch, `UNAVAILABLE` retried on the same endpoint.
    /// `requires`: see [`call_requiring`](Self::call_requiring).
    ///
    /// After a switch the first attempt sends `Hello` to the new endpoint
    /// before the call itself (issue #343). That `Hello` is one RPC of the
    /// same loop: when it fails, its status is handled exactly like a
    /// failed call's (so it may rotate again), and the loop stays bounded
    /// by the one deadline of this call; nothing recurses.
    pub(crate) async fn call_at<T, F, Fut>(
        &self,
        kind: Kind,
        pin: Option<Target>,
        requires: Option<Requires>,
        f: F,
    ) -> Result<(T, Arc<HelloInfo>), StoreError>
    where
        F: Fn(Channel) -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        let budget = match kind {
            Kind::Read => self.cfg.retry.budget,
            Kind::Write => self.cfg.write_deadline,
        };
        let mut deadline = Instant::now() + budget;
        let mut attempt = 0u32;
        let mut switches = 0u32;
        let mut extended = 0u32;
        loop {
            let started = Instant::now();
            let t = pin.clone().unwrap_or_else(|| self.target());
            let endpoint = t.endpoint.clone();
            let epoch = t.epoch;
            let pinned = pin.is_some();
            let st = 'attempt: {
                let mut fresh = false;
                let mut hello = match &t.hello {
                    Some(h) => Arc::clone(h),
                    None => match self.verify(&t, deadline, false).await {
                        Ok(h) => {
                            fresh = true;
                            h
                        }
                        Err(Ok(st)) => break 'attempt st,
                        Err(Err(e)) => return Err(self.refused(pinned, epoch, e)),
                    },
                };
                if let Some(r) = requires {
                    if !fresh && !r.met_by(&hello) {
                        // A cached `Hello` may describe a server that has
                        // since stopped (the endpoint now answers nothing)
                        // or been replaced: ask once more before refusing,
                        // so a dead endpoint fails over instead. Cost:
                        // while the server really lacks the capability,
                        // each such call pays one extra Hello round trip
                        // before it is refused.
                        let again = if pinned {
                            self.hello_once(&t, deadline).await
                        } else {
                            self.verify(&t, deadline, true).await
                        };
                        hello = match again {
                            Ok(h) => h,
                            Err(Ok(st)) => break 'attempt st,
                            Err(Err(e)) => return Err(self.refused(pinned, epoch, e)),
                        };
                    }
                    if !r.met_by(&hello) {
                        return Err((r.missing)());
                    }
                }
                match f(t.channel).await {
                    Ok(v) => return Ok((v, hello)),
                    Err(st) => st,
                }
            };
            let wire = WireError::from(&st);
            if pin.is_some() {
                if !retryable(kind, &st) || matches!(wire, WireError::NoLeader { .. }) {
                    return Err(map_status(&endpoint, &st));
                }
                let delay = jitter(&self.cfg.retry, attempt);
                if Instant::now() + delay > deadline {
                    return Err(deadline_error(kind, &endpoint, &st, &self.cfg.retry));
                }
                tokio::time::sleep(delay).await;
                attempt += 1;
                continue;
            }
            // Issue #410: a long write attempt (at least half the deadline)
            // that a leader change cut short starts a full deadline again,
            // so it is resent through the new leader instead of failing on
            // a deadline it used up while being served (an `Index` stream's
            // committed entries are skipped on the resend, by fingerprint).
            // Only after progress was possible: the attempt ended on a
            // `NotLeader` redirect or a lost connection, never on `NoLeader`
            // (a minority leader after its quorum-loss window, a failed
            // forward), so a leaderless cluster still fails on time. At most
            // `MAX_WRITE_EXTENSIONS` times.
            if extends_deadline(kind, &st, &wire, started.elapsed(), budget)
                && extended < MAX_WRITE_EXTENSIONS
            {
                deadline = deadline.max(Instant::now() + budget);
                extended += 1;
            }
            let delay = match &wire {
                WireError::NotLeader {
                    leader_addr: Some(addr),
                    ..
                } => {
                    if Instant::now() >= deadline {
                        return Err(deadline_error(kind, &endpoint, &st, &self.cfg.retry));
                    }
                    self.switch_to(addr)?;
                    switches += 1;
                    switch_delay(&self.cfg.retry, switches, attempt)
                }
                WireError::NoLeader { retry_after_ms } => {
                    switches = 0;
                    self.rotate(epoch);
                    Duration::from_millis(*retry_after_ms)
                        .clamp(self.cfg.retry.base, self.cfg.retry.cap)
                }
                _ if retryable(kind, &st) || read_moves_on(kind, self.cfg.endpoints.len(), &st) => {
                    switches = 0;
                    self.rotate(epoch);
                    jitter(&self.cfg.retry, attempt)
                }
                // The leader (asked directly or through a forward) refused
                // for now only (issue #225): the same request, to the same
                // endpoint, shortly.
                _ if transient_refusal(kind, &st) => {
                    switches = 0;
                    jitter(&self.cfg.retry, attempt).min(TRANSIENT_RETRY_MAX)
                }
                _ => return Err(map_status(&endpoint, &st)),
            };
            if Instant::now() + delay > deadline {
                return Err(deadline_error(kind, &endpoint, &st, &self.cfg.retry));
            }
            tracing::debug!(endpoint = %endpoint, error = %st, ?delay, attempt, "retrying");
            tokio::time::sleep(delay).await;
            attempt += 1;
        }
    }
}

/// The error for a call whose budget ran out on a retryable status: for a
/// write, `NoLeader` (exit 4 in the CLI), also when the last answer was a
/// `NotLeader` redirect (issue #410: no leader accepted the write in time,
/// whichever node answered last), unless it was refused transiently: then
/// that refusal; for a read, the mapped status.
fn deadline_error(kind: Kind, endpoint: &str, st: &Status, retry: &RetryConfig) -> StoreError {
    let mapped = map_status(endpoint, st);
    match (kind, mapped) {
        (Kind::Write, e) if transient_refusal(kind, st) => e,
        (Kind::Write, e) => {
            tracing::warn!(endpoint, error = %e, "write deadline exhausted");
            StoreError::NoLeader {
                retry_after_ms: retry.cap.as_millis() as u64,
            }
        }
        (Kind::Read, e) => e,
    }
}

/// Where one attempt goes: the active endpoint (with its `Hello`, `None`
/// until verified after a switch) or a snapshot handle's pinned node.
#[derive(Clone)]
pub(crate) struct Target {
    endpoint: String,
    channel: Channel,
    hello: Option<Arc<HelloInfo>>,
    epoch: u64,
}

/// The shortest wait for a re-`Hello` even when the call's deadline has
/// (nearly) passed: the loop's own deadline check ends the call after it.
const HELLO_TIMEOUT_FLOOR: Duration = Duration::from_millis(50);

/// Make `addr` (on `channel`) the active endpoint, with its `Hello`
/// unverified and a new epoch, in the caller's one write lock.
fn switch_locked(a: &mut Active, addr: &str, channel: Channel) {
    tracing::info!(from = %a.endpoint, to = %addr, "switching endpoint");
    a.endpoint = addr.to_string();
    a.channel = channel;
    a.hello = None;
    a.epoch += 1;
}

fn hello_request(cfg: &ClientConfig) -> pb::HelloRequest {
    pb::HelloRequest {
        protocol_version: PROTOCOL_VERSION,
        client_version: cfg.client_version.clone(),
    }
}

/// Whether a server's `Hello` answer is usable: the same protocol version
/// (else `Protocol`, CLI exit 5), and not trimmed for a missing or refused
/// credential (ADR 0012 D7, else `Unauthenticated`).
fn check_hello(h: pb::HelloResponse, cfg: &ClientConfig) -> Result<pb::HelloResponse, StoreError> {
    if h.protocol_version != PROTOCOL_VERSION {
        return Err(StoreError::Protocol(format!(
            "server speaks protocol version {}, this client speaks {PROTOCOL_VERSION}",
            h.protocol_version
        )));
    }
    // ADR 0012 D7: a trimmed answer (no server version) means the server
    // did not accept this client's credential, or it sent none.
    if h.auth_required && h.server_version.is_empty() {
        return Err(StoreError::Unauthenticated(
            if cfg.credentials.is_none() {
                "server requires a token: set --token-file or MEMORY_GRAPH_TOKEN_FILE"
            } else {
                "the token was refused"
            }
            .into(),
        ));
    }
    Ok(h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_loss_is_never_protocol_and_is_retryable_only_for_writes() {
        let st = Status::unknown("transport error");
        let e = map_status("h:1", &st);
        assert!(
            matches!(e, StoreError::Storage(ref m) if m == "server h:1 connection lost: transport error"),
            "{e:?}"
        );
        assert!(retryable(Kind::Write, &st));
        assert!(!retryable(Kind::Read, &st));
        assert!(retryable(Kind::Read, &Status::unavailable("refused")));
        // A typed detail is the server's own answer, not a lost connection.
        let typed: Status = graph_proto::WireError::Store(StoreError::Storage("x".into())).into();
        assert!(!retryable(Kind::Write, &typed));
    }

    #[test]
    fn a_read_moves_on_after_a_transport_loss_only_with_several_endpoints() {
        let lost = Status::cancelled("operation was canceled");
        assert!(read_moves_on(Kind::Read, 3, &lost));
        assert!(read_moves_on(
            Kind::Read,
            2,
            &Status::unknown("transport error")
        ));
        assert!(
            !read_moves_on(Kind::Read, 1, &lost),
            "one endpoint: reported at once"
        );
        assert!(
            !read_moves_on(Kind::Write, 3, &lost),
            "writes: `retryable` decides"
        );
        let typed: Status = graph_proto::WireError::Store(StoreError::Storage("x".into())).into();
        assert!(
            !read_moves_on(Kind::Read, 3, &typed),
            "the server's own answer"
        );
        assert!(!read_moves_on(
            Kind::Read,
            3,
            &Status::unknown("handler panicked")
        ));
    }

    #[test]
    fn a_write_deadline_is_no_leader_and_a_read_deadline_is_the_status() {
        let r = RetryConfig::default();
        let st = Status::unavailable("tcp connect error");
        assert!(matches!(
            deadline_error(Kind::Write, "h:1", &st, &r),
            StoreError::NoLeader { .. }
        ));
        assert!(matches!(
            deadline_error(Kind::Write, "h:1", &Status::unknown("transport error"), &r),
            StoreError::NoLeader { .. }
        ));
        assert!(matches!(
            deadline_error(Kind::Read, "h:1", &st, &r),
            StoreError::Storage(ref m) if m.contains("server h:1 unavailable")
        ));
        // Issue #410: a redirect still pending when the deadline runs out
        // is the write deadline too (exit 4), not a bare `NotLeader`.
        let redirect: Status = graph_proto::WireError::Store(StoreError::NotLeader {
            leader_id: Some(2),
            leader_addr: Some("h:2".into()),
        })
        .into();
        assert!(matches!(
            deadline_error(Kind::Write, "h:1", &redirect, &r),
            StoreError::NoLeader { .. }
        ));
    }

    /// Issue #410: only a long write attempt cut short by a leader change
    /// (a redirect or a lost connection) restarts the deadline; `NoLeader`
    /// (a minority leader, a failed forward), a fast failure, a read or a
    /// final error never do.
    #[test]
    fn only_a_long_write_cut_short_by_a_leader_change_extends_the_deadline() {
        let b = Duration::from_secs(2);
        let long = Duration::from_secs(1);
        let short = Duration::from_millis(999);
        let ext =
            |kind, st: Status, took| extends_deadline(kind, &st, &WireError::from(&st), took, b);
        let redirect = || -> Status {
            graph_proto::WireError::Store(StoreError::NotLeader {
                leader_id: Some(2),
                leader_addr: Some("h:2".into()),
            })
            .into()
        };
        let no_leader = || -> Status {
            graph_proto::WireError::NoLeader {
                retry_after_ms: 100,
            }
            .into()
        };
        let lost = || Status::unknown("transport error");
        assert!(ext(Kind::Write, redirect(), long));
        assert!(ext(Kind::Write, lost(), long));
        assert!(!ext(Kind::Write, no_leader(), long), "a minority leader");
        assert!(!ext(Kind::Write, redirect(), short), "a fast failure");
        assert!(!ext(Kind::Write, lost(), short), "a fast failure");
        assert!(!ext(Kind::Read, redirect(), long), "a read");
        let final_: Status = graph_proto::WireError::Store(StoreError::Rejected("x".into())).into();
        assert!(!ext(Kind::Write, final_, long));
    }

    /// Issue #225: a transient refusal is retried for writes only, and a
    /// write deadline that runs out on one reports the refusal itself.
    #[test]
    fn a_transient_refusal_is_retried_and_then_reported_as_is() {
        let r = RetryConfig::default();
        let st = graph_proto::error::transient_rejection("would drop below quorum".into());
        assert!(transient_refusal(Kind::Write, &st));
        assert!(!transient_refusal(Kind::Read, &st));
        assert!(!retryable(Kind::Write, &st), "not by the UNAVAILABLE rule");
        let plain: Status = graph_proto::WireError::Store(StoreError::Rejected("x".into())).into();
        assert!(!transient_refusal(Kind::Write, &plain), "a final refusal");
        assert!(matches!(
            deadline_error(Kind::Write, "h:1", &st, &r),
            StoreError::Rejected(ref m) if m == "would drop below quorum"
        ));
    }

    #[test]
    fn leader_switches_back_off_from_the_second_in_a_row() {
        let r = RetryConfig {
            base: Duration::from_millis(50),
            cap: Duration::from_millis(400),
            budget: Duration::from_secs(5),
        };
        assert_eq!(switch_delay(&r, 1, 0), Duration::ZERO);
        assert!(switch_delay(&r, 2, 1) >= Duration::from_millis(50));
        assert!(switch_delay(&r, 5, 3) >= Duration::from_millis(200));
    }

    #[test]
    fn jitter_grows_and_caps() {
        let r = RetryConfig {
            base: Duration::from_millis(50),
            cap: Duration::from_millis(400),
            budget: Duration::from_secs(5),
        };
        for attempt in 0..10 {
            let d = jitter(&r, attempt);
            let exp = (50u64 << attempt).min(400);
            assert!(
                d.as_millis() as u64 >= exp / 2 && d.as_millis() as u64 <= exp,
                "{attempt}: {d:?}"
            );
        }
    }

    /// A `Conn` on `endpoints` (the first active, with a placeholder
    /// verified `Hello`) that has sent nothing. Needs a runtime context
    /// (a lazy channel spawns its worker there).
    fn offline_conn(endpoints: &[&str]) -> Conn {
        let mut cfg = ClientConfig::new(endpoints[0]);
        cfg.endpoints = endpoints.iter().map(|e| e.to_string()).collect();
        let hello = Arc::new(HelloInfo {
            protocol_version: PROTOCOL_VERSION,
            server_version: "test".into(),
            store_format_version: 0,
            extractors_hash: String::new(),
            node_id: 1,
            leader_id: None,
            leader_addr: None,
            cluster_id: "placeholder".into(),
            capabilities: Vec::new(),
            auth_required: false,
            endpoint: endpoints[0].into(),
        });
        let channel = lazy(endpoints[0], cfg.connect_timeout, &cfg).unwrap();
        Conn {
            active: RwLock::new(Active {
                endpoint: endpoints[0].into(),
                channel,
                hello: Some(Arc::clone(&hello)),
                last_hello: hello,
                epoch: 0,
            }),
            cfg,
            reads: Arc::default(),
            pins: Mutex::default(),
        }
    }

    /// Issue #343 review: a rotation is a compare-and-swap on the epoch the
    /// failed attempt used, so many callers failing on the same node at
    /// once move the connection exactly one step (not a -> b -> a), and the
    /// new endpoint starts unverified.
    #[test]
    fn concurrent_failures_on_one_epoch_rotate_once() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let eps = ["127.0.0.1:1", "127.0.0.1:2", "127.0.0.1:3"];
        let c = Arc::new(rt.block_on(async { offline_conn(&eps) }));
        let e0 = c.target().epoch;
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let (c, barrier, handle) =
                    (Arc::clone(&c), Arc::clone(&barrier), rt.handle().clone());
                std::thread::spawn(move || {
                    let _g = handle.enter();
                    barrier.wait();
                    c.rotate(e0);
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let t = c.target();
        assert_eq!(t.endpoint, eps[1]);
        assert_eq!(t.epoch, e0 + 1);
        assert!(t.hello.is_none(), "the new endpoint is unverified");
        let _g = rt.enter();
        c.rotate(e0);
        assert_eq!(c.active_endpoint(), eps[1], "a stale epoch moves nothing");
        c.rotate(t.epoch);
        assert_eq!(c.active_endpoint(), eps[2]);
        c.rotate(c.target().epoch);
        assert_eq!(c.active_endpoint(), eps[0], "wraps around");
    }

    /// Issue #343 review: a re-`Hello` that answers after another switch
    /// (its target's epoch is stale) installs nothing; one for the current
    /// epoch installs its answer.
    #[test]
    fn a_stale_verification_installs_nothing() {
        let d = tempfile::tempdir().unwrap();
        let ts = graph_server::testing::TestServer::start(
            &d.path().join("g.redb"),
            vec![Box::new(graph_lang_rust::RustExtractor)],
        );
        let live = ts.endpoint();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let c = offline_conn(&["127.0.0.1:1", &live]);
            let deadline = Instant::now() + Duration::from_secs(10);
            c.switch_to(&live).unwrap();
            let stale = c.target();
            c.switch_to(&live).unwrap();
            let h = c.verify(&stale, deadline, false).await.unwrap();
            assert_eq!(h.endpoint, live);
            assert!(c.target().hello.is_none(), "stale: nothing installed");
            assert_eq!(c.hello().cluster_id, "placeholder");
            let current = c.target();
            c.verify(&current, deadline, false).await.unwrap();
            let installed = c.target().hello.expect("installed");
            assert_eq!(installed.endpoint, live);
            assert_eq!(c.hello().endpoint, live);
        });
    }

    /// Issue #343 review: a fresh check of a cached `Hello` (`replace`)
    /// overwrites the one stored for the current epoch.
    #[test]
    fn a_fresh_verification_replaces_a_cached_hello() {
        let d = tempfile::tempdir().unwrap();
        let ts = graph_server::testing::TestServer::start(
            &d.path().join("g.redb"),
            vec![Box::new(graph_lang_rust::RustExtractor)],
        );
        let live = ts.endpoint();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let c = offline_conn(&[&live, "127.0.0.1:1"]);
            let cached = c.target();
            assert_eq!(cached.hello.as_ref().unwrap().cluster_id, "placeholder");
            let deadline = Instant::now() + Duration::from_secs(10);
            let fresh = c.verify(&cached, deadline, true).await.unwrap();
            let stored = c.target().hello.expect("still verified");
            assert!(
                Arc::ptr_eq(&stored, &fresh),
                "the cached Hello was replaced"
            );
            assert_ne!(stored.cluster_id, "placeholder");
            assert_eq!(c.hello().endpoint, live);
        });
    }

    #[test]
    fn endpoints_accept_host_port_or_uri() {
        let t = Duration::from_secs(1);
        assert!(crate::tls::endpoint("127.0.0.1:7000", None, t).is_ok());
        assert!(crate::tls::endpoint("http://h:1", None, t).is_ok());
        assert!(crate::tls::endpoint("https://h:1", None, t).is_ok());
        assert!(crate::tls::endpoint("not a uri", None, t).is_err());
        let mut cfg = ClientConfig::new("https://a:1");
        cfg.endpoints.push("b:2".into());
        assert!(settle_transport(cfg).unwrap().tls.is_some());
        let mut cfg = ClientConfig::new("https://a:1");
        cfg.endpoints.push("http://b:2".into());
        assert!(settle_transport(cfg).is_err());
        assert!(settle_transport(ClientConfig::new("a:1"))
            .unwrap()
            .tls
            .is_none());
    }
}
