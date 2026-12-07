# ADR 0016: TLS on the gRPC wire

**Status:** Proposed (2026-12-07). Answers issue [#104](https://github.com/P47Phoenix/memory-graph/issues/104). Amends [ADR 0004](0004-client-server-and-replication.md) D1 ("gRPC without TLS; a sidecar terminates TLS") and closes its TLS revisit trigger. Builds on [ADR 0012](0012-authentication.md) (tokens, cluster secret, `--insecure-transport`) and the provider spike [docs/spikes/tls-provider.md](../spikes/tls-provider.md) (PR #393), plus the gate fix of PR #394.

## In plain words

1. Today memory-graph speaks plain gRPC. Tokens, the cluster secret and all data cross the network in clear text unless a proxy or mesh adds TLS.
2. This ADR adds TLS inside the binary, still pure Rust: rustls with the **rustls-pure** crypto provider (no C, no assembly).
3. A server turns it on with `serve --tls-cert <pem> --tls-key <pem>`. A client turns it on with an `https://` address.
4. Cluster nodes talk to each other over TLS too. A cluster is all TLS or all plaintext, never mixed.
5. With TLS on, a non-loopback listener no longer needs `--insecure-transport`.
6. The price: TLS 1.3 only, and ECDSA (P-256/P-384) or Ed25519 certificates only. **RSA certificates are refused**, anywhere in the chain.

## Context

- ADR 0004 D1 shipped gRPC without TLS because every rustls provider then needed ring or aws-lc (C and assembly), which `scripts/check-no-c-deps.py` forbids. #104 was deferred until a pure-Rust provider passed the gate.
- The spike found three providers that complete a tonic handshake with no C. The owner chose **rustls-pure** over rustls-graviola (smaller, but Rust `asm!`), to keep the "no C, no assembly" stance of ADR 0004 intact.
- rustls-pure 0.15.6: TLS 1.3 only; AES-GCM and ChaCha20 suites; X25519MLKEM768, X25519, P-256, P-384 key exchange; P-256, P-384 and Ed25519 certificates; RSA refused. Cost measured in the spike: **+61 crates, about +5 s** of clean release build.
- The gate false positive (a weak `ring?/alloc` edge in rustls-webpki) is fixed by PR #394: the gate now reads only crates cargo compiles. `cargo tree -i ring` / `-i aws-lc-sys` still must print nothing (`test_gate.py`).
- Wiring points on main today:
  - Server: `server.rs` feeds `TcpListenerStream::new(listener).map(|t| ConnIo::for_slot(t, ..))` into `serve_with_incoming_shutdown`; `ConnIo` (`conn.rs`) implements tonic's `Connected`.
  - Clients build a tonic `Endpoint` in seven places: `graph-client/src/conn.rs` (`endpoint_for`), `graph-client/src/remote.rs:90`, `graph-server/src/forward.rs:356`, `join.rs:79`, `raft/network.rs:251` and `:452`, `services/admin.rs:199`. The CLI reaches a server only through `RemoteStore`. `testing/fake_collector.rs` stays plaintext.
  - ADR 0012 D4: `server::check_transport` refuses, with auth on, any non-loopback `--listen`, `--advertise`, `--update-advertise`, `--mcp-listen` or `--metrics-listen` unless `--insecure-transport` is given (then it warns).

## Decisions

### D1. Provider and build

- rustls with `default-features = false` (`std` only; no `tls12`, which rustls-pure cannot use anyway), tokio-rustls with `default-features = false`, and rustls-pure. tonic keeps **no** `tls*` feature (those pull ring/aws-lc).
- **Always compiled in**, no cargo feature. +61 crates and ~5 s is small next to the workspace (~260 crates), and one build means one test matrix and no "this binary has no TLS" support case. A feature can be added later if a size-sensitive user asks.
- The provider lives behind one function, `graph_server::tls::provider() -> CryptoProvider` (or in a small shared module both server and client use). Swapping to graviola or another pure-Rust provider later is a one-line change plus this ADR's amendment.

### D2. Server flags

- `serve --tls-cert <pem> --tls-key <pem>`: both or neither (clap `requires`). Only one given is a usage error.
- `--tls-client-ca <pem>` (requires `--tls-cert`): turns on mTLS; every client must present a cert that chains to it. Without it, client certs are not requested.
- Start-up loads and checks both files before binding. It refuses, with the file name and a plain reason: an unreadable or empty PEM, a key that does not match the cert, an **RSA key or an RSA signature in the chain** ("rustls-pure supports ECDSA P-256/P-384 and Ed25519 only; reissue the certificate"), and an expired leaf.
- ALPN `h2` is set on server and client (tonic needs it; grpcurl expects it).

### D3. Client

- `https://host:port` in `--server` / `MEMORY_GRAPH_SERVER` selects TLS; `http://` or a bare `host:port` stays plaintext, as today. The TLS server name is the host of that address; `--tls-server-name` overrides it (for an IP address that is not in the cert).
- Trust: `--tls-ca <pem>` / `MEMORY_GRAPH_TLS_CA`. Without it, the **webpki-roots** bundle (pure data, no code) is used, so a public ECDSA certificate (for example Let's Encrypt ECDSA) works out of the box. No `rustls-native-certs`: corporate stores are mostly RSA, which rustls-pure cannot use anyway.
- mTLS: `--tls-client-cert <pem> --tls-client-key <pem>` / `MEMORY_GRAPH_TLS_CLIENT_CERT` and `_KEY`, both or neither.
- Flag wins over env, as for `--server` and `--token-file`.
- Mechanics: tonic is given `Endpoint::connect_with_connector(_lazy)` with a connector that dials TCP, runs the rustls handshake and returns `TokioIo<TlsStream>`. The URI handed to tonic stays `http://`. The connector applies what `Endpoint` no longer does: `set_nodelay`, the connect timeout around connect **plus** handshake, and TCP keepalive.
- One helper in graph-client (`connect(addr, &TlsClient) -> Channel`) replaces all seven `Endpoint` sites, so no path can stay plaintext by accident. `tests/auth.rs`' list of internal clients is the checklist.

### D4. Cluster

- A node with `--tls-cert` dials peers (Raft, forwarding, join, admin) over TLS, trusting `--tls-client-ca` if given, else `--tls-ca`, else its own cert's issuer chain as given in `--tls-cert`. It presents its own cert as client identity when the peer asks (mTLS).
- `--advertise` and `--update-advertise` may carry the scheme. On a TLS node a bare `host:port` advertise is stored as `https://host:port`; an explicit `http://` advertise on a TLS node is refused at start-up, and so is `https://` on a plaintext node.
- **A mixed cluster is refused.** The scheme is part of each member's stored address, so a TLS node never dials a plaintext peer. A joiner's scheme must match the leader's: `Admin.Join` refuses a joiner whose advertise scheme differs from the leader's own with `FailedPrecondition` ("cluster is TLS; restart the joiner with --tls-cert"), and the joiner exits 10 (D8). Below that, a plaintext dial of a TLS port fails the handshake and the reverse fails HTTP/2, so a misconfigured node cannot replicate either way.
- Turning TLS on for an existing cluster is a rolling restart of every node with the flags plus an advertise update; documented in the cluster guide, not automated.

### D5. ADR 0012 (auth)

- Tokens, roles, the cluster secret and their content-hash reload are unchanged. TLS protects them on the wire; it does not replace them. A client cert does **not** authenticate a principal in this ADR (ADR 0004 Q1 leaves cert identity for later).
- `check_transport` treats a listener served with TLS as secure: with `--tls-cert`, `--listen` and the advertised addresses no longer need `--insecure-transport`. `--metrics-listen` stays plaintext (D6) and still needs it when exposed with auth on. The warning text then names only the remaining plaintext listeners.

### D6. MCP and metrics listeners

- `--mcp-listen` (ADR 0005, HTTP) is **in scope**: it uses the same certificate and the same acceptor, and becomes `https://`. It carries bearer tokens, so leaving it plaintext would keep the hole TLS closes. A separate cert is not offered.
- `--metrics-listen` is **out of scope**: it carries no secrets, Prometheus scrapers usually sit on the same network, and it is easy to bind to loopback. A later issue can add it.

### D7. Reload, handshake timeout

- **Cert and key reload by content hash**, like the token files: the same watcher re-reads the PEMs, and a rustls `ResolvesServerCert` behind an `ArcSwap` serves the new pair to new connections. A bad new pair is logged and the old one kept. `--tls-client-ca` reloads the same way. Clients (and peer dialing) re-read their PEMs on each new connection. Reason: short-lived certs (cert-manager, ACME) must rotate without a Raft restart.
- **Handshakes never run in the accept loop.** Each accepted TCP stream gets its own task with a **10 s** handshake timeout; finished streams go to tonic through a bounded channel. A failed or timed-out handshake is dropped with a debug log and a counter (`tls_handshake_failures_total{reason}`). `ConnInfo` keeps the peer address taken before the handshake.

### D8. Exit code

- New exit code **10 `TLS`** in `graph-cli/src/target.rs`: `serve` refused its TLS settings (D2, D4), or a client could not complete a handshake because the server's certificate was not trusted, did not match the name, or the server asked for a client cert it did not get. Reusing 5 (`PROTOCOL`) would hide the most common setup mistake behind a version error; 7 (`TELEMETRY_CONFIG`) set the precedent of one code per config family.
- A plaintext client talking to a TLS server (or the reverse) is detected and reported as such ("server speaks TLS; use https://") and also exits 10.

### D9. Tests

- **Fixtures**: rcgen cannot sign without ring/aws-lc, so PEMs are checked in under `testdata/tls/`: a CA and leaves (SAN `localhost`, `127.0.0.1`) for ECDSA P-256 and Ed25519, a second unrelated CA, a client cert, an expired leaf and an RSA-2048 leaf. Valid for 100 years. `scripts/gen-tls-fixtures.sh` regenerates them with `openssl` and is the record of how they were made. Keys are test-only and say so in the file name.
- Cases (all bind 127.0.0.1 only):
  - `serve_e2e` over TLS: index, search, `--server https://`, with and without auth, and no `--insecure-transport` needed.
  - `cluster_e2e` over TLS: form, replicate, forward a write, join, fail over; a plaintext joiner refused with exit 10.
  - Client trusting the wrong CA: refused, exit 10. Plaintext client vs TLS server and the reverse: clear message, exit 10.
  - Start-up refusals: RSA cert, mismatched key, only `--tls-cert`, `http://` advertise on a TLS node.
  - mTLS: no client cert refused; right one accepted. MCP over `https://` (`mcp_rmcp_e2e` gains a TLS case if rmcp's client allows it without its own TLS stack; else a raw HTTP/1.1 over rustls test).
  - Cert reload: replace the PEMs, a new connection sees the new cert, an old connection keeps working. A slow client that never finishes a handshake does not block another client.
  - `conformance::run_all` against a `RemoteStore` over TLS.
- Gate: `check-no-c-deps.py` and `cargo tree -i ring` / `aws-lc-sys` stay clean (CI already runs both).

### D10. Docs

- `docs/guide/` server, cluster and Docker guides: flags, env, making an ECDSA cert with openssl or cert-manager, rolling TLS onto a cluster, exit code 10. `docs/security.md`: TLS is now the first choice, a sidecar the alternative. `docs/mcp.md`: `https://` MCP. README and CLAUDE.md: the new flags and exit code. ADR 0004 gets an amendment note pointing here.

## Consequences

- Network deployments no longer need a sidecar or `--insecure-transport`. The default stays plaintext on loopback, so nothing changes for a local user.
- +61 crates and ~5 s of clean build for every build (D1).
- Every internal client goes through one connector; future clients must too (enforced by the helper and the auth test list).
- Users with RSA-only PKI must reissue ECDSA certs or keep a sidecar.

## Residual risk

- **rustls-pure maturity**: first release 2026-10-22, one maintainer, no audit (it says so), about 5.5 k downloads. Mitigation: it is tested against Wycheproof, OpenSSL, GnuTLS and curl; the provider sits behind one function (D1) so graviola or a later RustCrypto provider can replace it; a sidecar still works with TLS off. Pin the version and review its updates like any security dependency.
- **TLS 1.3 only**: every client must speak 1.3. Our own client does; grpcurl and current gRPC stacks do. Old proxies may not.
- **No RSA**: some corporate PKIs issue RSA only. Mitigation: ECDSA from cert-manager, Let's Encrypt, or a private CA; or a sidecar.
- **No OCSP or CRL checking**: revocation is by rotation (short-lived certs, D7 reload) and by removing a CA from `--tls-client-ca`.
- **Performance unmeasured**: rustls-pure's P-256/P-384 are slower than ring's. Connections are long-lived, so handshakes are rare; the TLS PR adds a TLS case to `rpc_bench` and records it.
- **Untested on real Linux/macOS** until the TLS PR's CI matrix runs it.
