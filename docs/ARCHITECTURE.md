# `octoii-tunnel` v2 Architecture — General-Purpose Key-Addressed P2P Transport Framework

> **Status**: Finalized v2.0 Architecture Specification  
> **Toolchain**: Rust Edition `2024`, MSRV `1.100`, zero backwards-compatibility constraints  
> **Foundation**: `iroh 1.5.0` (QUIC + Multipath + Relay + Custom ICE Transport), `str0m` (native WebRTC ICE), browser `RtcPeerConnection` (`wasm32`), Cloudflare Workers Hibernating Durable Objects (`octoii-relay`)

---

## 1. Design Goals & Product Independence

`octoii-tunnel` is a **general-purpose, key-addressed, end-to-end encrypted P2P + Relay + ICE multipath transport framework** for Rust (macOS, iOS, Linux, Windows, and browser WebAssembly).

It is an independent infrastructure pillar alongside `siphon`, `octoii-ai`, and `octara`:
- **Zero product coupling**: `octoii-tunnel` and `octoii-relay` know nothing about Octoii, Siphon, Threads, SyncHub, or application storage.
- **Deep readiness for Octoii v2**: Designed so `octoii-edge`, `octoii-runtime`, `octoii-daemon`, and native Octara macOS/iOS apps plug directly into `octoii-tunnel` with zero friction:
  - Raw 32-byte Ed25519 `PeerId` / `Keypair` interops at zero cost with `siphon_store::DeviceId` / `SigningKey` (eliminating manual X.509 mTLS certificates and public TCP ports for `RemoteExec` and P2P Siphon Sync).
  - First-class connection-level **`Authorizer`** + **`Tunnel::disconnect(peer)`** maps directly onto dynamic membership lists like Siphon's `DeviceRoster` (instant revocation of active sessions).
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
│  · Multi-ALPN `Router` + connection-level `Authorizer`:                    │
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
- In v2, ICE negotiation runs over a dedicated internal QUIC ALPN **`octoii-tunnel/ice/v1`** (one lightweight framed bidirectional stream carrying SDP Offer/Answer + trickled ICE candidates):
  - Works identically whether the user's application speaks raw QUIC streams, TCP port forwarding, HTTP/3, or custom binary RPC;
  - Works identically between Native ↔ Native (`str0m`) and Browser (`RtcPeerConnection`) ↔ Native (`str0m`);
  - Automatically registered on `Router` when ICE is enabled (and respects the exact same `Authorizer` so unauthorized peers cannot exhaust ICE/WebRTC state!).
  - When `Tunnel::connect(addr, alpn)` opens an application session, ICE negotiation kicks off asynchronously in the background via the same `Tunnel` (deduplicated per `PeerId` so opening multiple ALPNs to the same peer only negotiates one ICE data channel!).

### 3.3 Clean Public API Boundary (No Upstream Leakage)
- Downstream consumers depend solely on `octoii-tunnel`'s own types:
  - `PeerId([u8; 32])` (display/parse in canonical hex or z32/base32 compatible with Ed25519 keys, plus `from_bytes` / `as_bytes`)
  - `Keypair` (Ed25519 secret key wrapper with `ZeroizeOnDrop`, `from_bytes` / `to_bytes` / `generate` / `peer_id`)
  - `PeerAddr`, `RelayEndpoint`, `Path`, `Via`
  - `Session`, `SendStream`, `RecvStream`, `FramedStream`
  - `Authorizer`, `AuthDecision`, `Router`, `ProtocolHandler`
- `iroh` / `iroh-base` remain strictly internal implementation details (with an optional crate-internal or feature-gated escape hatch only for `octoii-tunnel-h3` if needed by `iroh-h3`), allowing seamless upgrades to upstream `iroh` without breaking downstream crates.

### 3.4 Connection-Level Authorization & Instant Revocation
- `Authorizer` runs immediately when an incoming QUIC connection completes handshake:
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
   - `protocol.rs`: pure Rust `iroh-relay-v2` / `v1` framing, challenge-response key proof, and optional **`AdmissionPolicy`** (open, static `PeerId` allowlist, or HMAC/Ed25519-signed relay admission token in WebSocket query/header so public relays cannot be abused by strangers!).
   - `worker.rs`: Cloudflare Workers Hibernating Durable Object (`Home`), zero in-memory state across hibernation, `/relay`, `/ping` (CORS), `/generate_204`, internal-only `/peers`.
   - `native.rs` + `octoii-relay` binary: self-hostable Tokio + Axum WebSocket relay server running the exact same `protocol.rs` state machine for VPS / on-prem deployments without Cloudflare.

---

## 4. Upstream `iroh 1.5.0` Strategy

- Target **`iroh = "1.5.0"`**, **`iroh-base = "1.5.0"`**, **`iroh-relay = "1.5.0"`**, and **`iroh-h3 = "0.4.0"`** from `crates.io`.
- Validate directly with the ICE multipath integration test (`without_direct_paths()`) whether upstream `iroh 1.5.0` opens custom-transport paths dynamically when `AddressLookup` yields an ICE address on an already-connected relayed session:
  - If upstream `iroh 1.5.0` passes natively: **remove the `octoii-works/iroh` git patch completely** and depend purely on public `crates.io`!
  - If upstream `iroh 1.5.0` still lacks dynamic custom-transport path opening on an existing session: document the exact gap clearly and keep the minimal rebase patch isolated cleanly in `[patch.crates-io]`.

---

## 5. How Octoii v2 Integrates `octoii-tunnel` (Reference Pattern)

Because `octoii-tunnel` stays 100% generic, `octoii-edge` integrates it in ~100 lines:
- Identity: `Keypair::from_bytes(signing_key.to_bytes())` → `PeerId` equals `siphon_store::DeviceId` bit-for-bit.
- Admission: `struct RosterAuthorizer(Arc<dyn AuthVerifier>)` implements `octoii_tunnel::Authorizer`; `LocalProfile::revoke_device` calls `tunnel.disconnect(peer_id)`.
- Protocols on one `Tunnel`:
  - `b"octoii/sync/v1"` → Siphon `SyncFrame` over `FramedStream` (LAN/ICE direct peer sync)
  - `b"octoii/exec/v1"` → `siphon-sandbox::RemoteFrame` over `FramedStream` (replaces manual TCP + X.509 mTLS!)
  - `b"octoii/live/v1"` → ephemeral `LiveEnvelope` / PTY stream over `open_uni` / `datagram`
  - `b"h3"` (optional via `octoii-tunnel-h3`) → local preview / web access
- Telemetry: `session.watch_path()` surfaces live `Direct` / `ICE` / `Relay` + RTT directly into Octara `0.0.2`.
