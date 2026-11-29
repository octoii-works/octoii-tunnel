# octoii-tunnel

A general-purpose, key-addressed, end-to-end encrypted P2P + Relay + ICE multipath QUIC transport framework in Rust (macOS, iOS, Linux, Windows, and browser WebAssembly).

- `crates/octoii-tunnel` — protocol-agnostic QUIC transport core: Ed25519 `PeerId`/`Keypair`, single-endpoint multi-ALPN `Router`, connection-level `AdmissionPolicy` & instant `disconnect(peer)`, `Session` streams & datagrams, live `watch_path()` telemetry, bounded binary `FramedStream`, and built-in QUIC ICE signaling (`octoii-tunnel/ice/v1`) over native `str0m` and browser WebRTC.
- `crates/octoii-tunnel-h3` — optional HTTP/3 + RFC 9220 WebSocket + `tower::Service` adapter over `octoii-tunnel`.
- `crates/octoii-tunnel-tcp` — optional allowlisted named-service TCP port forwarding & raw byte-stream bridge over `octoii-tunnel`.
- `crates/octoii-tunnel-wasm` — browser WebAssembly SDK exposing raw streams and optional HTTP/3 + WebSocket sessions.
- `crates/octoii-relay` — pure zero-trust blind datagram relay (`iroh-relay` protocol + optional `AdmissionPolicy`), deployable as a Cloudflare Workers Hibernating Durable Object or a self-hosted native server.

## Install from crates.io

Add the core with `cargo add octoii-tunnel`. The HTTP/3, TCP, and browser adapters are available as `octoii-tunnel-h3`, `octoii-tunnel-tcp`, and `octoii-tunnel-wasm`.

## Local relay

Run `cargo run -p octoii-relay` to start the native relay at `http://127.0.0.1:3340`. Set `BIND_ADDR` to change the listener. Set either `ALLOWED_PEERS` to a list of public keys or `ADMISSION_KEY` to the public key that verifies signed grants. The Worker uses the same admission settings.

The native listener serves HTTP and WebSocket directly and can sit behind a TLS-terminating reverse proxy. `ADMIN_TOKEN` requires a Bearer token for `/peers`. With no admin token, the native relay restricts that route to loopback clients.

## Documentation

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — Layered v2 architecture, protocol-agnostic core, decoupled QUIC ICE, admission/revocation, and Octoii integration pattern.
- [docs/IMPLEMENTATION_SPEC.md](docs/IMPLEMENTATION_SPEC.md) — Crate-by-crate engineering specification, `iroh 1.5.0` target, and cross-platform verification checklist.
- [docs/UPSTREAM_VERIFICATION.md](docs/UPSTREAM_VERIFICATION.md) — Upstream test results and the crates.io compatibility dependencies.

## License

The framework is distributed under the [MIT License](LICENSE).
