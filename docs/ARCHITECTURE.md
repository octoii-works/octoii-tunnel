# `octoii-tunnel` Architecture — General-Purpose Key-Addressed P2P Transport Framework

> **Wire protocols**: v1 application and ICE ALPNs. The blind relay also supports the upstream iroh-relay v2 subprotocol.
> **Toolchain**: Rust Edition `2024`, MSRV `1.100`, zero backwards-compatibility constraints  
> **Foundation**: `octoii-net 1.5.0` (iroh backend for QUIC + Multipath + Relay + Custom ICE Transport), `str0m` (native WebRTC ICE), browser `RtcPeerConnection` (`wasm32`), Cloudflare Workers Hibernating Durable Objects (`octoii-relay`)

---

## 1. Design Goals & Product Independence

`octoii-tunnel` is a **general-purpose, key-addressed, end-to-end encrypted P2P + Relay + ICE multipath transport framework** for Rust (macOS, iOS, Linux, Windows, and browser WebAssembly).

It is an independent infrastructure pillar alongside `siphon`, `octoii-ai`, and `octara`:
- **Zero product coupling**: `octoii-tunnel` and `octoii-relay` know nothing about Octoii, Siphon, Threads, SyncHub, or application storage.
- **Deep readiness for Octoii v2**: Designed so `octoii-edge`, `octoii-runtime`, `octoii-daemon`, and native Octara macOS/iOS apps plug directly into `octoii-tunnel` with zero friction:
  - Raw 32-byte Ed25519 `PeerId` / `Keypair` interops at zero cost with `siphon_store::DeviceId` / `SigningKey` (eliminating manual X.509 mTLS certificates and public TCP ports for `RemoteExec` and P2P Siphon Sync).
  - First-class connection-level **`AdmissionPolicy`** + **`Tunnel::disconnect(peer)`** maps directly onto dynamic membership lists like Siphon's `DeviceRoster` (instant revocation of active sessions).
  - Reactive **`Session::watch_path()`** feeds live `Direct` / `ICE` / `Relay` + RTT telemetry directly into 120Hz UIs like Octara.
  - Compiles cleanly on **`aarch64-apple-ios`**, **macOS**, **Linux**, **Windows**, and **`wasm32-unknown-unknown`**.

---

## 2. Layered Crate Architecture

```text
┌────────────────────────────────────────────────────────────────────────────┐
│  Optional Protocol Adapters (Thin, Zero Core Coupling)                     │
│  ┌──────────────────────┐  ┌──────────────────────┐  ┌──────────────────┐  │
│  │  octoii-tunnel-h3    │  │  octoii-tunnel-tcp   │  │  App Protocols   │  │
│  │  · HTTP/3 + RFC 9220 │  │  · Named-target TCP  │  │  (Siphon Sync,   │  │
│  │    WebSocket         │  │    port forwarding   │  │   RemoteExec,    │  │
│  │  · Tower Service     │  │  · Raw BytePipe      │  │   custom RPC...) │  │
│  │  · ALPN: "h3"        │  │  · ALPN: ".../tcp/v1"│  │  · Custom ALPNs  │  │
│  └──────────┬───────────┘  └──────────┬───────────┘  └────────┬─────────┘  │
└─────────────┼─────────────────────────┼───────────────────────┼────────────┘
              └─────────────────────────┼───────────────────────┘
                                        ▼
┌────────────────────────────────────────────────────────────────────────────┐
│  Core Transport Framework: `octoii-tunnel` (Native + iOS + wasm32)         │
│  · Framework-owned identity & addressing (zero iroh/h3 API leakage):       │
│      PeerId([u8; 32]), Keypair, PeerAddr, RelayEndpoint, Path, Via         │
│  · `Tunnel`: single bound endpoint sharing UDP/Direct + Relay + ICE        │
│  · Built-in internal ICE signaling protocol (`octoii-tunnel/ice/v1`):      │
│      Trickle SDP/Candidates over a native QUIC bidi stream — ZERO h3/WS!   │
│  · Multi-ALPN `Router` + connection-level `AdmissionPolicy`:                    │
│      - Rejects unauthorized peers before handing off to protocol handlers  │
│      - Tracks active sessions by PeerId for instant `disconnect(peer)`     │
│  · `Session`:                                                              │
│      - `open_bi()` / `accept_bi()` -> `(SendStream, RecvStream)`           │
│        (`AsyncWrite` / `AsyncRead` + chunked zero-copy helpers)            │
│      - `open_uni()` / `accept_uni()`                                       │
│      - `send_datagram()` / `recv_datagram()`                               │
│      - `watch_path()` -> `watch::Receiver<Option<Path>>` (Via + RTT)       │
│      - `close(code, reason)`                                               │
│  · `framing`: bounded length-prefixed binary stream codec for RPC/sync     │
└───────────────────────────────────────┬────────────────────────────────────┘
                                        │
        ┌───────────────────────────────┴───────────────────────────────┐
        ▼                                                               ▼
┌──────────────────────────────────┐   ┌──────────────────────────────────────┐
│  `octoii-tunnel-wasm`            │   │  `octoii-relay` (Pure Blind Relay)   │
│  · Browser JS/TS SDK             │   │  · `protocol`: pure Rust state       │
│  · Raw Session + Stream API      │   │    machine (iroh-relay v1/v2) +      │
│    (any ALPN over WebRTC ICE)    │   │    optional AdmissionPolicy          │
│  · Optional H3Session (HTTP/3    │   │  · `worker`: CF Hibernating DO       │
│    request + WebSocket)          │   │    (/relay, /ping, /generate_204,    │
│                                  │   │     internal /peers)                 │
│                                  │   │  · `native`: self-hostable Tokio +   │
│                                  │   │    Axum WebSocket server & binary    │
└──────────────────────────────────┘   └──────────────────────────────────────┘
```

---

## 3. Core Architectural Principles

### 3.1 Protocol-Agnostic Core, Multi-ALPN Multiplexing
- A single `Tunnel` binds one local keypair, one relay connection, and one ICE transport, and multiplexes arbitrary protocols via ALPN (`Router`).
- `octoii-tunnel` core has **zero** dependency on `h3`, `iroh-h3`, `http`, `http-body`, `tower-service`, or `tokio-tungstenite`.
- Every protocol adapter (`octoii-tunnel-h3`, `octoii-tunnel-tcp`, or any downstream application protocol like Siphon Sync / `RemoteExec`) is implemented purely on top of `Tunnel`, `Router`, `ProtocolHandler`, and `Session`.

### 3.2 Native QUIC ICE Signaling (`octoii-tunnel/ice/v1`)
- Previously ICE signaling ran over an HTTP/3 Extended CONNECT WebSocket (`/.octoii/ice`), coupling ICE permanently to HTTP/3.
- ICE negotiation runs over a dedicated internal QUIC ALPN **`octoii-tunnel/ice/v1`** (one lightweight framed bidirectional stream carrying SDP Offer/Answer + trickled ICE candidates):
  - Works identically whether the user's application speaks raw QUIC streams, TCP port forwarding, HTTP/3, or custom binary RPC;
  - Works identically between Native ↔ Native (`str0m`) and Browser (`RtcPeerConnection`) ↔ Native (`str0m`);
  - Automatically registered on `Router` when ICE is enabled (and respects the exact same `AdmissionPolicy` so unauthorized peers cannot exhaust ICE/WebRTC state!).
  - When `Tunnel::connect(addr, alpn)` opens an application session, ICE negotiation kicks off asynchronously in the background via the same `Tunnel` (deduplicated per `PeerId` so opening multiple ALPNs to the same peer only negotiates one ICE data channel!).

### 3.3 Clean Public API Boundary (No Upstream Leakage)
- Application protocols use the core transport types:
  - `PeerId([u8; 32])` (display/parse in canonical hex or z32/base32 compatible with Ed25519 keys, plus `from_bytes` / `as_bytes`)
  - `Keypair` (Ed25519 secret key wrapper with `ZeroizeOnDrop`, `from_bytes` / `to_bytes` / `generate` / `peer_id`)
  - `PeerAddr`, `RelayEndpoint`, `Path`, `Via`
  - `Session`, `SendStream`, `RecvStream`, `FramedStream`
  - `AdmissionPolicy`, `AuthDecision`, `Router`, `ProtocolHandler`
- The HTTP/3 adapter and packet I/O integrations use explicit backend interfaces.

### 3.4 Connection-Level Authorization & Instant Revocation
- `AdmissionPolicy` runs immediately when an incoming QUIC connection completes handshake:
  - Evaluates `(peer: PeerId, alpn: &[u8]) -> AuthDecision` (`Allow` | `Deny(reason)`).
  - Denied connections are closed immediately with a standard application error code before any stream is accepted or any ICE offer is processed.
- `Tunnel` maintains a live registry of active sessions indexed by `PeerId`:
  - `tunnel.disconnect(peer)` closes all live sessions for `peer` immediately and tears down its ICE state.
  - `tunnel.connected_peers()` exposes live peer/path snapshots for diagnostics and UI.

### 3.5 First-Batch Protocol Adapters
1. **`octoii-tunnel-h3`**:
   - Full HTTP/3 client (`H3Peer::request`, `H3Peer::websocket`) and server (`H3Handler` wrapping any `tower_service::Service<Request<Body>>`) over `ALPN = b"h3"`.
   - Preserves `Remote(PeerId)`, streaming `Body`, and RFC 9220 Extended CONNECT WebSocket (`OnConnect` + `Socket`).
2. **`octoii-tunnel-tcp`**:
   - Server-side `TcpForwardHandler` (`ALPN = b"octoii-tunnel/tcp/v1"`) with **explicit allowlist of named services or target `SocketAddr`s** (never an open arbitrary-destination SSRF proxy!).
   - Client-side `TcpTunnelClient::dial(service)` -> raw `AsyncRead + AsyncWrite` stream, plus `LocalTcpBridge::bind(listen_addr, session, service)` forwarding each accepted local TCP connection over its own QUIC bidi stream with full half-close propagation.
3. **`octoii-tunnel-wasm`**:
   - Browser WebAssembly SDK exposing both:
     - Generic raw stream API (`TunnelClient` → `open_session(relay, peer, alpn)` → `open_stream()` / `send` / `recv` / `path()`), AND
     - HTTP/3 + WebSocket convenience API (`H3Session::open(relay, peer)` → `request()` / `socket()`) built on `octoii-tunnel-h3`.
4. **`octoii-relay`** (Pure Blind Datagram Relay):
   - `protocol.rs`: pure Rust `iroh-relay-v2` / `v1` framing, challenge-response key proof, and optional **`AdmissionPolicy`** (open, static `PeerId` allowlist, or Ed25519-signed relay admission token in WebSocket query/header so public relays cannot be abused by strangers!).
   - `worker.rs`: Cloudflare Workers Hibernating Durable Object (`Home`), zero in-memory state across hibernation, `/relay`, `/ping` (CORS), `/generate_204`, internal-only `/peers`.
   - `native.rs` + `octoii-relay` binary: self-hostable Tokio + Axum WebSocket relay server running the exact same `protocol.rs` state machine for VPS / on-prem deployments without Cloudflare.

---

## 4. Transport extension interfaces

Applications can use one or more of these interfaces through `Tunnel::builder` and `Router::builder`. Static relay
configuration and the default I/O stack work without a plugin. Metering uses the existing connection-close task and reads
the statistics supplied by QUIC.

| SPI | Integration | Default |
| --- | --- | --- |
| `PathScheduler::rank(&self, &PathMetrics) -> (u32, Duration)` | `Builder::path_scheduler` ranks open QUIC paths. `Session::path_metrics()` snapshots RTT, loss, congestion window, bandwidth estimates, and direct interface addresses. `watch_path()` observes the selected path. | `MultipathPolicy` prefers direct UDP, ICE, then relay. The selected path gets a 5 ms advantage among paths in the same tier. |
| `RelayDirectory::discover(&self, local: PeerId) -> BoxFuture<'_, io::Result<Vec<RelayEndpoint>>>` and `RelayRouter::route(&self, peer: PeerId, relays: &mut Vec<RelayEndpoint>)` | `Builder::relay_directory` loads home relays and credentials before bind. `Builder::relay_router` supplies relay hints for application and ICE signaling dials. Previously learned routes remain eligible for reuse. | `Builder::relays` accepts static URLs, and dials use the relay hints supplied in `PeerAddr`. |
| `PacketIo::bind(&self) -> io::Result<Box<dyn CustomEndpoint>>` and `TransportTuning` | `Builder::packet_io` registers an encrypted packet transport with batched receive/send support and custom addresses. `Builder::transport_tuning` configures QUIC including the congestion-controller factory. | Native backend UDP, browser ICE, and default QUIC tuning. |
| `AdmissionPolicy::authorize(&self, peer: PeerId, alpn: &[u8]) -> AuthDecision` and `TrafficMeter::record(&self, peer: PeerId, alpn: &[u8], totals: TrafficTotals)` | `RouterBuilder::admission_policy` checks the authenticated identity before dispatch or ICE negotiation. `Builder::traffic_meter` receives final QUIC datagram byte totals per session. | Authenticated peers are admitted by default. `AllowSet` provides an explicit allowlist, including an empty set that denies all peers. Metering is opt-in. |

The packet I/O and tuning signatures are backend-native and exposed under `octoii_tunnel::backend` for direct
integration. The crate pins the backend version to keep those signatures aligned. Exchange custom addresses through the
application and attach them with `PeerAddr::with_custom`. A native extension can replace the default IP transport by
combining `packet_io` with `without_direct_paths`. The backend uses the smallest segmentation limit across registered
transports, so a GSO deployment can use `without_ice` when its custom transport handles connectivity. The path scheduler ranks existing paths and the
backend activates one application path at a time. Prewarming and redundant transmission across paths require additional
backend capabilities. Relay backbone forwarding is the responsibility of a relay deployment.

Both tunnel and relay admission run after proof of key ownership. A native relay accepts a custom
`AdmissionVerifier::allows(peer, home, token, unix_seconds)` through `AdmissionPolicy::Custom`, and an optional
`native::TrafficMeter::record_forward(home, from, to, bytes)` counts successfully queued relay protocol bytes.
The Worker retains environment-configured admission.

### QUIC stream priorities and framed payloads

`Session::open_bi_with_priority(StreamPriority)` and `open_uni_with_priority(StreamPriority)` set local send
priority before data is queued. `SendStream::set_priority(StreamPriority)` also configures the response half of an
accepted bidirectional stream. `Urgent`, `Interactive`, and `Bulk` map to QUIC priorities `1`, `0`, and `-1`.
ICE signaling uses `Urgent` in both directions. QUIC schedules eligible urgent stream data ahead of bulk data on
the same connection. Flow control, congestion, datagrams, and other ALPN connections use their own transport rules.

`FramedStream::send` accepts a single `Bytes` or a fragmented `Frame`. `recv` yields an owned `Frame` of
`Bytes` slices, and `Frame::chunks()` lets an application read or forward them in order. The four-byte big-endian
length prefix stays unchanged. Only `Frame::into_bytes()` coalesces a fragmented payload. The decoder bounds both
payload length and retained fragment count.

`PeerId` and `Keypair` expose the 32-byte Ed25519 public key and secret seed via `as_bytes` and `to_bytes`.
Importing a peer key validates it, and the backend derives its signing key at bind. The transport can be adopted
independently of `octoii-e2ee`.

### Optional signed-roster and relay admission

Enable `octoii-tunnel/e2ee` for byte-for-byte `PeerId` and `octoii_e2ee::DeviceId` conversions and
`E2eeAuthorizer::new(roster, authority, required_permission)`. Conversion preserves the raw key bytes and dialing
validates the Ed25519 key before contacting the peer. Install the authorizer with `RouterBuilder::admission_policy`.
The authorizer verifies the roster authority's signature and checks the already authenticated QUIC identity against
the roster's device permissions. Supply the current trusted roster snapshot for the scope. QUIC handshake admission
uses the peer key, while `AuthVerifier` evaluates signed objects.

Enable `octoii-relay/e2ee` to configure
`AdmissionPolicy::Custom(Arc::new(SignedRequestAdmission::new(verifier, scope, permission, max_skew_ms, capacity)))`.
Sign a `SignedRequest` with the connecting device key, `RELAY_ADMISSION_ACTION`, the digest from
`relay_admission_digest(canonical_hostname)`, and a fresh random 16-byte nonce. The relay compares the request writer
to the challenge-proven peer ID, verifies authorization and freshness, and consumes the nonce under a lock.
`encode_admission_token` produces the base64url credential for the Bearer header or WebSocket query.

Issue a fresh credential for each relay connection, including reconnects. Replay state is bounded and shared by
connections using the same verifier instance. Deployments that need replay protection across replicas or restarts
need shared, persistent nonce storage. This integration is configured programmatically. The stock native binary
and Worker continue to load their existing admission modes from environment settings.

---

## 5. How Octoii Integrates `octoii-tunnel` (Reference Pattern)

Because `octoii-tunnel` stays 100% generic, `octoii-edge` integrates it in ~100 lines:
- Identity: `Keypair::from_bytes(signing_key.to_bytes())` → `PeerId` equals `siphon_store::DeviceId` bit-for-bit.
- Admission: `struct RosterAuthorizer(Arc<dyn AuthVerifier>)` implements `octoii_tunnel::AdmissionPolicy`; `LocalProfile::revoke_device` calls `tunnel.disconnect(peer_id)`.
- Protocols on one `Tunnel`:
  - `b"octoii/sync/v1"` → Siphon `SyncFrame` over `FramedStream` (LAN/ICE direct peer sync)
  - `b"octoii/exec/v1"` → `siphon-sandbox::RemoteFrame` over `FramedStream` (replaces manual TCP + X.509 mTLS!)
  - `b"octoii/live/v1"` → ephemeral `LiveEnvelope` / PTY stream over `open_uni` / `datagram`
  - `b"h3"` (optional via `octoii-tunnel-h3`) → local preview / web access
- Telemetry: `session.watch_path()` surfaces live `Direct` / `ICE` / `Relay` + RTT directly into Octara `0.0.2`.
