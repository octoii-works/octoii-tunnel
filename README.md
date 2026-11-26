# octoii-tunnel

A general-purpose, key-addressed, end-to-end encrypted P2P + Relay + ICE multipath QUIC transport framework in Rust (macOS, iOS, Linux, Windows, and browser WebAssembly).

- `crates/octoii-tunnel` — protocol-agnostic QUIC transport core: Ed25519 `PeerId`/`Keypair`, single-endpoint multi-ALPN `Router`, connection-level `Authorizer` & instant `disconnect(peer)`, `Session` streams & datagrams, live `watch_path()` telemetry, bounded binary `FramedStream`, and built-in QUIC ICE signaling (`octoii-tunnel/ice/v1`) over native `str0m` and browser WebRTC.
- `crates/octoii-tunnel-h3` — optional HTTP/3 + RFC 9220 WebSocket + `tower::Service` adapter over `octoii-tunnel`.
- `crates/octoii-tunnel-tcp` — optional allowlisted named-service TCP port forwarding & raw byte-stream bridge over `octoii-tunnel`.
- `crates/octoii-tunnel-wasm` — browser WebAssembly SDK exposing raw streams and optional HTTP/3 + WebSocket sessions.
- `crates/octoii-relay` — pure zero-trust blind datagram relay (`iroh-relay` protocol + optional `AdmissionPolicy`), deployable as a Cloudflare Workers Hibernating Durable Object or a self-hosted native server.

## Documentation

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — Layered v2 architecture, protocol-agnostic core, decoupled QUIC ICE, admission/revocation, and Octoii integration pattern.
- [docs/IMPLEMENTATION_SPEC.md](docs/IMPLEMENTATION_SPEC.md) — Crate-by-crate engineering specification, `iroh 1.5.0` target, and cross-platform verification checklist.
