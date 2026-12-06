# Spike: a pure-Rust rustls crypto provider for TLS on the gRPC wire

Status: evidence for [issue #104](https://github.com/P47Phoenix/memory-graph/issues/104) ([ADR 0004](../adr/0004-client-server-and-replication.md) D1 "no TLS" revisit trigger). Date 2026-12-06. Not a decision. Nothing in the workspace changed: the probes lived under `D:/tmp/104-tls-spike/`, and the real-workspace runs were uncommitted edits, reverted afterwards.

**TL;DR (plain language).**
- **Three providers do a real TLS handshake under tonic 0.14.6, and none of them builds or links ring, aws-lc or any C: rustls-graviola, rustls-pure and rustls-rustcrypto (a pre-release).** Each served `grpc.health.v1` `Check` over TLS on 127.0.0.1 and refused a server certificate it did not trust. [M]
- **As written, `scripts/check-no-c-deps.py` fails all three, and it would fail any rustls setup. This is a false positive.** rustls depends on `rustls-webpki`, and its `alloc` feature names `ring?/alloc` (a *weak* dependency). The lockfile and `cargo metadata`'s `resolve` keep `ring` as a dependency, so the gate flags it. The feature resolver behind `cargo tree` and every real build does not turn it on. `cargo tree -i ring` / `-i aws-lc-sys` print nothing, and no ring artifact is ever compiled. [M]
- **With the gate following only the edges that are switched on, all three pass on all eight gated targets**, both alone and added to graph-server and graph-client in the real workspace. The real workspace without TLS still passes, and the same 9 crates drop out of the check (also weak-dependency phantoms, absent from `cargo tree`). [M]
- **Recommendation: rustls-graviola, with rustls-pure as the fallback.** Graviola is written by rustls's lead author, has 15 releases over two years, adds only 7 crates and about 3 s of clean release build, and uses formally verified assembly (s2n-bignum) for the bignum and curve arithmetic. **It is assembly, though.** It passes the gate because the gate keys on build mechanism (no `cc`, no `links`): the code is Rust `asm!`/`global_asm!` and intrinsics. Issue #104 framed ring and aws-lc as "C/assembly", so whether asm is acceptable is the ADR 0004 owner's call. If it is not, rustls-pure is the only candidate with no asm at all. It is young (first release 2026-10-22), has one maintainer, supports TLS 1.3 only and has no RSA. [E]
- **Fix the gate first, in its own PR**, before any TLS PR. Do not add `ring` to `scripts/c-deps-exceptions.txt`: that would also hide a real ring. [E]

**Labels.** [M] measured on this machine, [E] estimated or judged (method stated). Machine: AMD Ryzen 9 7950X, 63 GB RAM, NVMe SSD, Windows 11 Pro (10.0.26200), rustc 1.99.0, tonic 0.14.6, rustls 0.23.48, tokio-rustls 0.26.6.

## Method

- **Probe.** One scratch binary with a cargo feature per provider. The server binds `127.0.0.1:0` (loopback only). An accept loop runs each `tokio_rustls::TlsAcceptor` handshake in its own task and sends finished streams into tonic's `Server::serve_with_incoming`; the wrapper type implements tonic's `Connected`. The client uses `Endpoint::connect_with_connector` with a `tower::service_fn` that dials TCP, runs the `TlsConnector` handshake and returns `hyper_util::rt::TokioIo<TlsStream>`. Both sides set ALPN `h2`. The service is `tonic-health`. The run records the negotiated version, suite, key-exchange group and ALPN, then calls `Health.Check`. A negative case has the client trust a different CA, and it must fail.
- **Certificates.** For each of ECDSA P-256, ECDSA P-384, Ed25519 and RSA-2048, a self-signed CA and a leaf it signed (`CA:FALSE`, `serverAuth`, SAN `localhost` / `127.0.0.1`), made with Git for Windows' `openssl`. rcgen was not usable: its only signing backends are its `ring` and `aws_lc_rs` features. A plain self-signed `openssl req -x509` cert is also refused by webpki as an end entity (`CaUsedAsEndEntity`, because it carries `CA:TRUE`), hence the CA plus leaf.
- **Gate.** For each provider, a manifest that depends on it directly (not as an optional feature), run through `python scripts/check-no-c-deps.py --manifest-path <dir>/Cargo.toml` (the script already takes `--manifest-path`, so no workspace edit was needed), plus `cargo tree -i ring|aws-lc-sys|aws-lc-rs|cc --target all -e all`. Then the same in the real workspace: rustls (`default-features = false`, `std` + `tls12`), tokio-rustls (`default-features = false`) and the provider were added to `graph-server` and `graph-client`, and the original and patched gates were run along with the tree checks. The edits were reverted.
- **Cross-target.** `cargo check --release --target <t>` of the probe for the eight triples in the gate's `TARGETS`. A check compiles the `asm!` and intrinsics but does not link or run anything.
- **Build time.** Two clean `cargo build --release` runs each, against a baseline probe with the same tonic, tonic-health, tokio and hyper-util and no TLS.
- **Maintenance.** The crates.io API (`/api/v1/crates/<name>` and `/owners`) on 2026-12-06.

## Results

### Handshakes (tonic `Health.Check` over TLS, 127.0.0.1) [M]

The first column of each pair is TLS 1.3, the second TLS 1.2. Every TLS 1.3 success negotiated `TLS13_AES_128_GCM_SHA256` with ALPN `h2`.

| cert | graviola 1.3 | graviola 1.2 | pure 1.3 | pure 1.2 | rustcrypto 1.3 | rustcrypto 1.2 |
|---|---|---|---|---|---|---|
| ECDSA P-256 | OK, X25519MLKEM768 | OK, ECDHE-ECDSA-AES128-GCM, secp384r1 | OK, X25519MLKEM768 | no TLS 1.2 | OK, X25519 | OK, ECDHE-ECDSA-AES128-GCM, X25519 |
| ECDSA P-384 | OK, X25519MLKEM768 | OK, as above | OK, X25519MLKEM768 | no TLS 1.2 | OK, X25519 | OK, as above |
| Ed25519 | OK, X25519MLKEM768 | **fails** (server `HandshakeFailure`) | OK, X25519MLKEM768 | no TLS 1.2 | OK, X25519 | OK |
| RSA-2048 | OK, X25519MLKEM768 | OK, ECDHE-RSA-AES128-GCM, secp384r1 | **refused** (no RSA keys) | no TLS 1.2 | OK, X25519 | OK, ECDHE-RSA-AES128-GCM |
| wrong CA trusted | refused | | refused | | refused | |

What each provider offers [M, from the provider's `CryptoProvider`]:

| | rustls-graviola 0.4.6 | rustls-pure 0.15.6 | rustls-rustcrypto 0.1.0-pre.0 |
|---|---|---|---|
| TLS versions | 1.3, 1.2 | 1.3 only | 1.3, 1.2 |
| TLS 1.3 suites | AES-128-GCM, AES-256-GCM, ChaCha20-Poly1305 | same | same |
| TLS 1.2 suites | ECDHE-{ECDSA,RSA} with AES-GCM / ChaCha20 | none | ECDHE-{ECDSA,RSA} with AES-GCM / ChaCha20 |
| key exchange | X25519MLKEM768, P-384, X25519, P-256 | X25519MLKEM768, X25519, P-256, P-384 | X25519, P-256, P-384 (no post-quantum) |
| certificates | P-256, P-384, Ed25519 (TLS 1.3 only, as observed), RSA | P-256, P-384, Ed25519; RSA refused, and an RSA signature anywhere in a chain refused | P-256, P-384, Ed25519, RSA (via the `rsa` crate, [RUSTSEC-2023-0071](https://rustsec.org/advisories/RUSTSEC-2023-0071)) |

### Gate [M]

| run | original gate | activated-edges gate | `cargo tree -i` ring / aws-lc-sys / aws-lc-rs / cc |
|---|---|---|---|
| `rustls-webpki` alone (`std`, no defaults) | **FAIL: ring** (14 checked) | pass (4) | none |
| probe + graviola | **FAIL: ring** (86) | pass (78) | none |
| probe + pure | **FAIL: ring** (147) | pass (136) | none |
| probe + rustcrypto | **FAIL: ring** (145) | pass (136) | none |
| real workspace today | pass (266) | pass (257) | none |
| real workspace + graviola | **FAIL: ring** (278) | pass (264, **+7**) | none |
| real workspace + pure | **FAIL: ring** (334) | pass (318, **+61**) | none |
| real workspace + rustcrypto | **FAIL: ring** (332) | pass (317, **+60**); `rsa` present | none |

Each run's verdict was the same on all eight targets: x86_64 and aarch64 Linux, gnu and musl; x86_64 and aarch64 Windows MSVC; and x86_64 and aarch64 macOS. The gate's `TARGETS` lists eight triples, a superset of the six release targets. No `-sys` crate other than `windows-sys` (pure Rust, already allowed) appeared.

Why the gate is wrong here: `rustls-webpki` 0.103 declares `ring` and `aws-lc-rs` as optional dependencies, and its `alloc` feature is `["ring?/alloc", ...]`. Cargo's dependency resolver, which writes the lockfile and the `resolve` section of `cargo metadata`, records `ring` as a dependency of `rustls-webpki` once a weak feature names it. Cargo's feature resolver, which decides what is compiled, activates a weak dependency only if something else enables it, and nothing does. So the gate reads `resolve.nodes` and sees ring, while `cargo build` never compiles it: the three probe target dirs contain no `ring`, `aws-lc` or `cc` build output.

The patched gate used here (kept at `D:/tmp/104-tls-spike/check-no-c-deps-activated.py` and `make_patched_gate.py` for the follow-up) changes one thing. Each target's package set is the graph reachable from the workspace members through activated edges only. An edge counts if the dependency is non-optional, or if one of the parent's enabled features (from the same `resolve` node) names it as `name`, `dep:name` or `name/feature`; a weak `name?/feature` alone does not count. On today's workspace it drops 9 crates (borsh, borsh-derive, dyn-clone, proc-macro-crate, ref-cast, ref-cast-impl, schemars, toml_datetime, toml_edit), and `cargo tree -i` prints nothing for each of them either. The verdict is unchanged. An alternative is to build each target's set from `cargo tree --target <t> -e normal,build,dev --prefix none`, which is the feature resolver itself, at the cost of parsing text output. Either way, `test_gate.py` needs a fixture with a weak optional C dependency that must pass, next to a non-optional one that must fail.

### Cross-target compile [M]

`cargo check --release` of the probe succeeded on all eight triples for graviola and for pure. Graviola is `x86_64` and `aarch64` only: its arithmetic and AES/GHASH are `asm!` / intrinsics with no portable fallback, and other architectures do not build. That covers every target we ship. rustls-pure is `#![forbid(unsafe_code)]` in the provider itself; the RustCrypto crates under it pick AES-NI / CLMUL / SHA-NI or their ARM counterparts at run time, with portable fallbacks.

**Graviola's CPU floor.** It requires `aes`, `pclmulqdq`, `bmi1`, `adx`, `avx` and `avx2` on x86_64 (`ssse3` is implied by `avx`), and `aes`, `sha2`, `pmull` and `neon` on aarch64. On a CPU without them it panics: `verify_cpu_features()` asserts on first use. That is most x86_64 CPUs since about 2014, but some hypervisors hide ADX or AVX2 from guests. `graviola::util::is_cpu_supported()` is public (the TLS PR then needs `graviola` as a direct dependency next to `rustls-graviola`), so `serve --tls-cert` and the client should check it at start-up and exit with a clear message instead of panicking during a handshake. A build-time escape (`VALGRIND_BUG_494162`) drops the `adx` requirement, so the floor depends on how the binary was built. [M, from graviola 0.4.6 source]

### Cost and maintenance

| | rustls-graviola | rustls-pure | rustls-rustcrypto |
|---|---|---|---|
| clean release build, probe (baseline 13.6 s, no TLS) [M] | 16.5-17.4 s (**+3-4 s**) | 18.1-18.7 s (+5 s) | 18.9 s (+5 s) |
| crates added to the real workspace [M] | +7 | +61 | +60 |
| `rust-version` [M] | 1.89 (graviola), 1.85 (rustls-graviola) | 1.89 | 1.87 |
| first / latest release [M] | 2024-09-27 / 0.4.6, 2026-12-04 | 2026-10-22 / 0.15.6, 2026-11-30 | 2023-09-13 / 0.1.0-pre.0, 2026-11-09 |
| versions published [M] | 15 (graviola: 17) | 10 | 4, all pre-releases |
| downloads, all time / recent [M] | 620 k / 494 k | 5.5 k / 5.5 k | 480 k / 305 k |
| owners [M] | ctz (rustls lead author) | Gilfeather (single owner) | tarcieri plus the RustCrypto GitHub team |
| audit | none published; bignum, P-256/P-384, X25519 and ML-KEM arithmetic is s2n-bignum / mlkem-native assembly that is formally proven; the rest is not verified | none, and it says so; tested against Wycheproof, OpenSSL, GnuTLS and curl | none; the README itself warns it is incomplete and unverified |
| assembly | yes (Rust `asm!`, no C toolchain) | no | no (RustCrypto runtime-detected intrinsics only) |

The workspace declares no `rust-version`. CI builds with stable (1.99 here), so all three are fine. [M]

## Recommendation

1. **First, a separate PR for the gate.** Follow activated edges, as above, with `test_gate.py` fixtures, and keep the deny-list and the mechanism checks unchanged. Without it, any rustls dependency fails CI. [E]
2. **Provider: rustls-graviola.** It has the smallest footprint, the strongest maintainer, post-quantum hybrid key exchange by default, and ships TLS 1.2 for older clients. TLS 1.3 alone is enough for our own client. Accepting assembly that passes the mechanism gate is a change to ADR 0004's stance and needs an ADR amendment and owner sign-off. Hide the provider behind one `fn tls_provider() -> CryptoProvider` so a swap is a one-line change. [E]
3. **Fallback: rustls-pure** if asm is ruled out. Its limits are acceptable for us because we choose our own certificates: TLS 1.3 only, ECDSA or Ed25519 certificates, and no RSA anywhere in the chain (cert-manager and Let's Encrypt can all issue ECDSA). Its risks are maturity (six weeks old, one maintainer, 5.5 k downloads) and 61 extra crates. [E]
4. **Not rustls-rustcrypto**: it is a pre-release, its own README warns it is incomplete, it has no post-quantum key exchange, and it brings the `rsa` crate with an unfixed timing advisory. [E]

## How tonic would be wired

tonic stays without any `tls*` feature: those pull `tokio-rustls` with its default `ring`/`aws-lc-rs` provider. Add `rustls` (`default-features = false`, `std`, optionally `tls12`), `tokio-rustls` (`default-features = false`) and the provider. Build `ServerConfig` and `ClientConfig` with `builder_with_provider(Arc::new(provider))`. Set `alpn_protocols = [b"h2"]` on both: tonic's HTTP/2 needs it, and grpc clients such as grpcurl expect it.

**Server** (`graph-server`). `server.rs` already serves from `TcpListenerStream::new(listener).map(|t| ConnIo::for_slot(t, ...))` through `serve_with_incoming_shutdown`, with `ConnIo` (`conn.rs`) implementing `Connected` with its own `ConnInfo`. TLS fits there:
- `ConnIo.inner` becomes an enum of a plain `TcpStream` or a `tokio_rustls::server::TlsStream<TcpStream>`, delegating `AsyncRead`/`AsyncWrite`.
- `ConnInfo` keeps the peer address taken from the `TcpStream` before the handshake, so nothing that reads it loses it. It can add the peer certificate chain for mTLS later (ADR 0004 Q1).
- Handshakes must not run inline in the accept stream, or one slow client stalls every other accept. Run each in a task with a timeout (a few seconds), as the probe did, and feed finished streams through a bounded channel; drop failures with a log line and a metric.
- `serve --tls-cert/--tls-key` (PEM) reload by content hash, like the token files (`auth.rs`). A rustls `ResolvesServerCert` behind an `ArcSwap` does that without a restart.
- The same acceptor can front the MCP HTTP listener (`mcp/mod.rs`) and the metrics listener (`observe.rs`); both are plain `TcpListener` loops. Separate flags, decided in the TLS PR.

**Client** (`graph-client` and every internal client). `Endpoint::connect_with_connector` and `connect_with_connector_lazy` take any `tower::Service<Uri>` that returns a hyper `Read + Write` (`TokioIo<TlsStream>`):
- `connect_with_connector` bypasses `Endpoint`'s own TCP dialing, so `tcp_nodelay(true)`, `connect_timeout` and TCP keepalive must be applied inside the connector (`TcpStream::set_nodelay`, a `tokio::time::timeout` around connect plus handshake, `socket2` for keepalive).
- Keep the URI scheme `http://`: without the tls feature, tonic refuses `https://`, while the connector does TLS underneath. Take the TLS server name from `--server` (or a `--tls-server-name` override), not from the URI.
- Every place that builds an `Endpoint` must take the same connector, or a cluster runs half in plaintext. The call sites are `graph-client/src/conn.rs` (`endpoint_for` / `lazy`), `graph-client/src/remote.rs:90`, `graph-server/src/forward.rs:356`, `graph-server/src/join.rs:79`, `graph-server/src/raft/network.rs:251` and `:452` (the Raft `GrpcNetwork`) and `graph-server/src/services/admin.rs:199`. The CLI's holder probe in `graph-cli/src/target.rs` goes through `RemoteStore::connect`, so remote.rs covers it; the only other `Endpoint` is the test helper `graph-server/src/testing/fake_collector.rs`, which stays plaintext. One shared `connect(addr, &TlsClient) -> Channel` helper in graph-client keeps them in step. The auth tests (`tests/auth.rs`) already list every internal client, and the same list is the TLS checklist.
- Client trust: a `--tls-ca` PEM (or `MEMORY_GRAPH_TLS_CA`) into a `RootCertStore`. Platform roots (`rustls-native-certs`) are optional, and for rustls-pure they need an all-ECDSA chain.

**Tests.** rcgen's built-in signing needs ring or aws-lc, so use checked-in PEM fixtures under `testdata/tls/` (ECDSA P-256 plus Ed25519, a CA and leaves for `localhost` / `127.0.0.1`, long expiry, with the openssl commands recorded next to them), or sign with the provider's own key type through rcgen's `SigningKey` trait if that proves small. Every test binds 127.0.0.1 only.

## Not measured

- Handshake and throughput cost against plaintext. A bench in `rpc_bench` belongs in the TLS PR. [E: graviola's ECDSA/X25519 is assembly and fast; rustls-pure's README says its P-256/P-384 are slower than ring's]
- A run on real Linux or macOS. The check compiled on all targets, and the handshakes ran only on Windows x86_64. The TLS PR's CI matrix (ubuntu, macOS, Windows) covers that.
- mTLS and interop with grpcurl or other gRPC stacks.
