# `octoii-tunnel` v2 — Implementation Specification

> **Foundations**: Rust Edition `2024`, MSRV `1.100`, `iroh 1.5.0`, `iroh-h3 0.4.0` (in `octoii-tunnel-h3` only), `str0m` (native ICE), `web-sys` WebRTC (`wasm32` ICE), `worker` (`octoii-relay` CF Worker)

---

## 0. Target Workspace Layout

```text
octoii-tunnel/
├── Cargo.toml
├── AGENTS.md                  # DO NOT modify without explicit user confirmation
├── README.md
├── rust-toolchain.toml        # channel = "1.100.0"
├── docs/
│   ├── ARCHITECTURE.md
│   └── IMPLEMENTATION_SPEC.md
└── crates/
    ├── octoii-tunnel/         # Core transport framework (native + iOS + wasm32; ZERO h3/http/tower/tungstenite!)
    ├── octoii-tunnel-h3/      # Optional HTTP/3 + RFC 9220 WebSocket + Tower Service adapter
    ├── octoii-tunnel-tcp/     # Optional allowlisted TCP port-forwarding & raw BytePipe adapter
    ├── octoii-tunnel-wasm/    # Browser WebAssembly SDK (raw streams + optional H3/WS)
    └── octoii-relay/          # Pure blind datagram relay (protocol + CF Worker DO + native self-hosted server/bin)
```

### Mandatory Engineering Rules
1. Follow `AGENTS.md` strictly: Clean Code, small focused functions/modules, explicit error handling, zero boolean flag parameters, KISS & YAGNI, zero compatibility shims, one concept in one place, read like the code around it. **Do NOT edit `AGENTS.md`.**
2. **Zero `h3` / `http` / `tower-service` / `tokio-tungstenite` in `crates/octoii-tunnel/Cargo.toml`**.
3. **Zero `iroh` / `iroh-base` type leakage in public APIs** of `octoii-tunnel`, `octoii-tunnel-tcp`, `octoii-tunnel-wasm` (use framework-owned `PeerId`, `Keypair`, `PeerAddr`, `RelayEndpoint`, `Path`, `Via`, `Session`, `SendStream`, `RecvStream`).
4. **Upgrade to `iroh 1.5.0` & `iroh-h3 0.4.0`**:
   - First test upstream `iroh = "1.5.0"` from `crates.io` directly (removing the old `1.4.1` `[patch.crates-io]` for `iroh*`).
   - Run the ICE multipath test (`without_direct_paths()`) verifying a relayed session dynamically upgrades to `Via::Ice` once ICE opens.
   - If upstream `iroh 1.5.0` passes natively, delete the `iroh` `[patch.crates-io]` entries completely! Only retain a minimal patch if upstream `iroh 1.5.0` demonstrably fails to open a custom-transport path discovered mid-session (document the exact reason and verification log if so).
   - Similarly check `h3` / `iroh-h3 0.4.0` in `octoii-tunnel-h3`: keep the `h3` git rev only if RFC 9220 Extended CONNECT WebSocket still requires it beyond published `h3`.

---

## 1. `crates/octoii-tunnel` (Core Transport Framework)

### 1.1 Identity & Addressing (`identity.rs`)
- `PeerId([u8; 32])`: `Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug, Display, FromStr, Serialize, Deserialize`.
  - `PeerId::from_bytes([u8; 32]) -> Result<Self, KeyError>` (validates valid Ed25519 public key)
  - `PeerId::as_bytes(&self) -> &[u8; 32]`
  - Canonical string formatting & parsing (round-trips cleanly; compatible with `iroh-base` key representation).
- `Keypair`: Ed25519 secret key with `ZeroizeOnDrop` (`Keypair::generate()`, `Keypair::from_bytes([u8; 32])`, `Keypair::to_bytes(&self) -> [u8; 32]`, `Keypair::peer_id(&self) -> PeerId`, native file load/save helper in `key.rs` with `0o600` permissions on Unix).
- `RelayEndpoint { url: Url, quic_port: Option<u16>, admission_token: Option<String> }` (explicit, serializable relay config).
- `PeerAddr { peer: PeerId, relays: Vec<RelayEndpoint>, direct: Vec<SocketAddr> }` with builder helpers (`PeerAddr::new(peer)`, `.with_relay(url)`, `.with_direct(addr)`).
- `Via { Direct, Ice, Relay }` and `Path { pub via: Via, pub rtt: Duration }`.

### 1.2 Authorization & Session Lifecycle (`auth.rs`, `router.rs`, `session.rs`, `tunnel.rs`)
- `AuthDecision`: `Allow | Deny(String)`.
- `AdmissionPolicy: Send + Sync + 'static`:
  - `fn authorize(&self, peer: PeerId, alpn: &[u8]) -> AuthDecision;` (sync fast-path; zero allocation on allow).
  - Built-in implementations: `AllowAll`, `AllowSet` (thread-safe dynamic allowlist with `insert`/`remove`/`replace`).
- `ProtocolHandler: Send + Sync + 'static`:
  - `fn handle(&self, session: Session) -> BoxFuture<'static, ()>;`
- `Router` & `RouterBuilder`:
  - `Router::builder().authorizer(auth).route(alpn, handler).build()`
  - Automatically registers the internal ICE signaling ALPN (`ICE_ALPN = b"octoii-tunnel/ice/v1"`) when ICE is enabled, gated by the **same `AdmissionPolicy`** (so unauthenticated peers cannot trigger ICE offers or exhaust WebRTC state!).
  - `Tunnel::serve(&self, router: Router)` runs accept loop until `Tunnel::close()`, spawning accepted sessions and tracking live sessions in an internal peer table (`Arc<Mutex<HashMap<PeerId, Vec<WeakSession>>>>`).
  - `Tunnel::disconnect(&self, peer: PeerId)` immediately closes all active outbound & inbound sessions for `peer` with an explicit application close code (`REVOKED_CODE`) AND instructs the ICE actor to drop `peer`'s WebRTC state.
  - `Tunnel::connected_peers(&self) -> Vec<(PeerId, Option<Path>)>`.
- `Builder` (`Tunnel::builder(keypair)`):
  - `.relays(Vec<RelayEndpoint>)`
  - `.stun(Vec<String>)` / `.without_ice()` (explicit opt-out for LAN-only / deterministic tests; no boolean flag!)
  - `.without_direct_paths()` (for ICE/Relay tests)
  - `.alpns(Vec<Vec<u8>>)` (or auto-derived from `Router`!)
  - `.trust_roots(Vec<CertificateDer>)` (custom CA roots for self-hosted relays without leaking `iroh::tls::CaTlsConfig`)
  - `.bind().await -> Result<Tunnel, TunnelError>`
- `Tunnel::connect(&self, addr: impl Into<PeerAddr>, alpn: &[u8]) -> Result<Session, TunnelError>`:
  - Dials `addr` with `alpn`, tracks the session under `peer_id`, and (when ICE is enabled) triggers per-peer deduplicated ICE negotiation over `ICE_ALPN` in the background.
- `Session` (`Clone`, `Debug`, `Send + Sync`):
  - `peer(&self) -> PeerId`
  - `alpn(&self) -> &[u8]`
  - `path(&self) -> Option<Path>`
  - `watch_path(&self) -> watch::Receiver<Option<Path>>` (emits live `Direct` / `Ice` / `Relay` + RTT updates!)
  - `open_bi(&self) -> Result<(SendStream, RecvStream), SessionError>`
  - `accept_bi(&self) -> Result<(SendStream, RecvStream), SessionError>`
  - `open_uni(&self) -> Result<SendStream, SessionError>`
  - `accept_uni(&self) -> Result<RecvStream, SessionError>`
  - `send_datagram(&self, data: Bytes) -> Result<(), SessionError>`
  - `recv_datagram(&self) -> Result<Bytes, SessionError>`
  - `close(&self, code: u32, reason: &[u8])` / `closed(&self).await`
  - `SendStream` implements `tokio::io::AsyncWrite` + `write_all`/`finish`/`reset`; `RecvStream` implements `tokio::io::AsyncRead` + `read_to_end`/`stop`.
- `framing.rs`:
  - `FramedStream` wrapping `(SendStream, RecvStream)` with explicit `max_frame_len: usize` (default 1 MiB, configurable up to e.g. 16 MiB), 4-byte big-endian length prefix, `send(&mut self, frame: &[u8])`, `recv(&mut self) -> Result<Option<Bytes>, FrameError>`. Clean, zero-boilerplate primitive for Siphon Sync & `RemoteExec`!

### 1.3 Native QUIC ICE Signaling (`ice.rs`, `ice/native.rs`, `ice/browser.rs`, `ice/stun.rs`)
- Replace HTTP/3 WebSocket (`/.octoii/ice`) with a tiny binary signaling protocol over `ICE_ALPN = b"octoii-tunnel/ice/v1"`:
  - Framed messages (postcard or compact tagged binary, strictly size-bounded e.g. 64 KiB max per message):
    - `IceSignal::Offer(String)`
    - `IceSignal::Answer(String)`
    - `IceSignal::Candidate(String)`
  - Dialer opens a single `ICE_ALPN` connection (deduplicated per `PeerId`), opens 1 bidi stream, sends `Offer`, awaits `Answer`, and concurrently trickles `Candidate`s in both directions until the ICE data channel opens or stream closes.
  - Works identically on Native (`str0m`) and Browser (`wasm32` `RtcPeerConnection`), with ZERO dependency on `h3` or `tokio-tungstenite`.
  - Add `Order::Close { peer: PeerId }` so `Tunnel::disconnect(peer)` cleanly reaps `str0m` / `RtcPeerConnection` state for revoked/closed peers (fixing any state leak!).

---

## 2. `crates/octoii-tunnel-h3` (Optional HTTP/3 + RFC 9220 WebSocket Adapter)

- Built cleanly on `octoii-tunnel` (`ALPN = b"h3"`):
  - **Client**: `H3Peer::attach(session: Session) -> Result<H3Peer, H3Error>` (and convenience `connect_h3(&tunnel, addr)`):
    - `request(&self, req: Request<Bytes>) -> Result<Response<Bytes>, H3Error>`
    - `websocket(&self, path: &str, head: Request<()>) -> Result<WebSocketStream, H3Error>`
    - `path(&self) -> Option<Path>` / `watch_path()` / `peer() -> PeerId`
  - **Server**: `H3Handler::new(service)` implementing `octoii_tunnel::ProtocolHandler`:
    - Serves any `tower_service::Service<Request<Body>, Response = Response<B>, Error = Infallible>`
    - Injects `Remote(PeerId)` and `OnConnect` (for RFC 9220 Extended CONNECT WebSocket upgrade) into `request.extensions()`.
    - Plugs into `Router::builder().route(octoii_tunnel_h3::ALPN, H3Handler::new(service))` right alongside binary ALPNs!
  - Keeps `socket` helpers (`client`/`server` WebSocket framing via `tokio-tungstenite`) strictly inside `octoii-tunnel-h3`.

---

## 3. `crates/octoii-tunnel-tcp` (Allowlisted TCP Forwarding & BytePipe Adapter)

- Built cleanly on `octoii-tunnel` (`ALPN = b"octoii-tunnel/tcp/v1"`):
  - **Security invariant**: NEVER allow the remote client to supply an arbitrary IP/port! Server maps **named services** (`BTreeMap<String, SocketAddr>`, e.g. `"postgres" -> 127.0.0.1:5432`, `"preview" -> 127.0.0.1:3000`) with explicit allowlist validation.
  - Tiny handshake header on each QUIC bidi stream: length-prefixed service name (UTF-8, max 128 bytes) → server responds with 1-byte status (`0 = Ok`, `1 = UnknownService`, `2 = ConnectFailed`) → full-duplex `tokio::io::copy_bidirectional` with proper half-close (`shutdown()`).
  - **Server**: `TcpForwardHandler::new(targets: BTreeMap<String, SocketAddr>)` implementing `octoii_tunnel::ProtocolHandler` (also supports dynamic target lookup trait for hot-adding preview ports!).
  - **Client**:
    - `TcpClient::open(session: &Session, service: &str) -> Result<TcpStreamBridge, TcpTunnelError>` (implements `AsyncRead + AsyncWrite`)
    - `LocalPortForwarder::bind(listen: SocketAddr, session: Session, service: String)` exposing `local_addr()` and forwarding each incoming local TCP client over a dedicated QUIC bidi stream concurrently with graceful shutdown.
  - Compiles on native targets (`#[cfg(not(target_family = "wasm"))]`); `BytePipe` / stream traits stay portable.

---

## 4. `crates/octoii-tunnel-wasm` (Browser WebAssembly SDK)

- Clean JS/TS bindings built on `octoii-tunnel` + `octoii-tunnel-h3`:
  - **Raw Stream API** (new, unlocks Siphon Sync / custom binary protocols from browsers & `octara-host-web`!):
    - `TunnelSession::open(relay: String, peer: String, alpn: String) -> Result<TunnelSession, JsError>`
    - `open_stream() -> Result<RawStream, JsError>` (`send(Uint8Array)`, `recv() -> Option<Uint8Array>`, `finish()`, `close()`)
    - `path() -> Option<Path>` (`via`, `rtt_ms`), `peer() -> String`, `close()`
  - **HTTP/3 + WebSocket API** (preserved cleanly via `octoii-tunnel-h3`):
    - `H3Session::open(relay: String, peer: String)` → `request(method, path, headers, body)`, `socket(path, headers)`, `path()`, `peer()`, `close()`.

---

## 5. `crates/octoii-relay` (Pure Blind Relay: Protocol + CF Worker + Self-Hosted Native)

- **`protocol.rs`** (100% pure Rust, shared by CF Worker & native server):
  - Preserves full `iroh-relay-v2` / `v1` binary framing, `Challenge`, `verify`, `route`, `confirmed`, `denied`, `gone`, `FRAME_BYTES_MAX`.
  - Adds optional **`AdmissionPolicy`**:
    - `AdmissionPolicy::Open` (default for local dev/tests)
    - `AdmissionPolicy::AllowPeers(HashSet<PeerId>)` (only listed Ed25519 keys may authenticate)
    - `AdmissionPolicy::SignedToken { verifying_key: PeerId }` (verifies a signed, expiring Ed25519 admission grant token carried in the WebSocket upgrade header/query, binding `(peer_id, home, expires_at)` — zero shared secrets, stateless verification across CF DO hibernation!).
- **`worker.rs`** (`#[cfg(target_arch = "wasm32")]`):
  - Cloudflare Workers Hibernating Durable Object `Home` supporting `/relay`, `/ping` (CORS), `/generate_204`, internal `/peers`, plus optional env-configured `AdmissionPolicy` (`ADMISSION_KEY` or `ALLOWED_PEERS`).
- **`native.rs`** + **`src/bin/octoii-relay.rs`** (`#[cfg(not(target_arch = "wasm32"))]`, behind `native` feature enabled by default on non-wasm or bin):
  - Self-hostable Tokio + Axum WebSocket server running the **exact same `protocol.rs`** state machine + `AdmissionPolicy`, `/relay`, `/ping`, `/generate_204`, `/peers` (loopback/admin only), clean shutdown, and connection displacement when the same `PeerId` reconnects!
  - Enables full local end-to-end tests of `octoii-tunnel` + `octoii-relay` without requiring Cloudflare Wrangler!

---

## 6. Verification Checklist (Before Local Completion)

1. **`cargo test --workspace`** — 100% green, covering:
   - Core multi-ALPN `Router`: one `Tunnel` simultaneously serving custom binary ALPN (`FramedStream`), `octoii-tunnel-h3` (`h3`), `octoii-tunnel-tcp` (`tcp/v1`), and internal `octoii-tunnel/ice/v1`!
   - `AdmissionPolicy` & instant revocation: unauthorized `PeerId` rejected before handler runs; authorized peer connects, streams data, then `tunnel.disconnect(peer_id)` immediately terminates active streams & drops ICE state!
   - Native QUIC ICE multipath upgrade (`without_direct_paths()`): session starts on `Via::Relay`, negotiates ICE over `octoii-tunnel/ice/v1` (with ZERO HTTP/3!), upgrades to `Via::Ice`, and `watch_path()` observes the transition!
   - `octoii-tunnel-h3`: HTTP/3 GET/POST streaming bodies + RFC 9220 WebSocket echo + `Remote(PeerId)` verification.
   - `octoii-tunnel-tcp`: local loopback port forwarder → QUIC bidi stream → allowlisted TCP echo server (including concurrent connections & half-close), AND strict rejection of unlisted service names!
   - `octoii-relay`: pure protocol tests + `AdmissionPolicy` (open / allowlist / signed expiring token rejection & acceptance) + real native `octoii-relay` server loopback test with `octoii-tunnel` dialing through it!
   - `octoii-tunnel` `PeerId` / `Keypair` `[u8; 32]` round-trip & zeroize tests.
2. **`cargo clippy --workspace --all-targets -- -D warnings`** — zero warnings.
3. **Wasm check**: `cargo check -p octoii-tunnel -p octoii-tunnel-h3 -p octoii-tunnel-wasm -p octoii-relay --target wasm32-unknown-unknown` — passes cleanly.
4. **iOS check**: `cargo check -p octoii-tunnel -p octoii-tunnel-tcp --target aarch64-apple-ios --lib` — passes cleanly (report clearly if any upstream crate has an iOS-specific feature constraint and handle cleanly via target-specific Cargo cfg).
5. **`cargo fmt --all -- --check` & `git diff --check`** — passes cleanly.
6. **Dependency & boundary audit**:
   - Zero `h3`/`http`/`tower-service`/`tokio-tungstenite` in `crates/octoii-tunnel/Cargo.toml`;
   - Zero `AGENTS.md` modifications;
   - Clean local milestone commits on `main` (do **NOT** `git push`; report back for controller review first!).
