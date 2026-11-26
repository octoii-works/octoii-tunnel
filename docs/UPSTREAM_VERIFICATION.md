# Upstream dependency verification

## Iroh 1.5.0

The first run used crates.io releases of `iroh`, `iroh-base`, and `iroh-relay` at 1.5.0. The existing multipath test disabled direct QUIC paths with `without_direct_paths()`. Both WebRTC data channels opened and the dialer's `AddressLookup` yielded the custom ICE address. The existing QUIC connection still selected Relay at the 10-second deadline. With the 1.5.0 fork pinned at `82a699efd86a4f7194f7dbc1c50d1d7a21650b84`, the same test selected ICE and passed in 0.29 seconds. [Fork revision](https://github.com/octoii-works/iroh/commit/82a699efd86a4f7194f7dbc1c50d1d7a21650b84)

The v2 test reproduced the result with independent QUIC ICE signaling. With the published packages, it observed Relay, both data channel openings, and the discovered address, then timed out after 15 seconds waiting for `watch_path()` to select ICE. With the fork, it observed Relay and then ICE, exchanged a 1 MiB framed message, and verified that revocation closed both directions and released the ICE state. The targeted test passed in 0.40 seconds.

```sh
cargo test -p octoii-tunnel --lib relay_session_moves_to_quic_ice_and_revocation_closes_both_directions -- --nocapture
```

To reproduce the original comparison, use commit `54d0ab2` in a temporary directory. Run the command above with that manifest, then remove the three `iroh*` entries in `[patch.crates-io]` and rerun so Cargo resolves the official registry versions. For the instrumented run, log `Event::ChannelOpen` in `ice/native.rs` and log the address after `Lookup::resolve` observes the open channel in `ice.rs`.

The fork's change opens custom addresses from `AddressLookup` on existing connections. The original workspace pinned matching Iroh packages from the fork for that test. [Custom-path fix](https://github.com/octoii-works/iroh/commit/31b2c7d3f9fa333b8928a761ca7dbcd5dbbab599)

## HTTP/3 Extended CONNECT

A crates.io `h3 0.0.8` probe accepted `connect-udp` and rejected `websocket` in `h3::ext::Protocol::from_str`. The original tests ran against the Hyperium revision that supports `Protocol::WEBSOCKET`. The adapter tests cover the peer SETTINGS requirement, a refused upgrade, and a WebSocket echo over Extended CONNECT. [Hyperium revision](https://github.com/hyperium/h3/tree/43745ad87e95b0c035ac9c547aad467303213425)

## crates.io distribution

The workspace uses registry packages for the two fixes. Applications can install the framework with Cargo's normal dependency resolution.

- `octoii-net 1.5.0` starts with the published `iroh 1.5.0` archive and applies the custom-path patch to `iroh/src/socket/remote_map/remote_state.rs`. It uses the official `iroh-base`, `iroh-dns`, and `iroh-relay` packages at 1.5.0. [Crate and source provenance](https://crates.io/crates/octoii-net/1.5.0)
- `octoii-h3 0.0.8` backports the five-line WebSocket protocol identifier change in `src/ext.rs` to the official release archive. [Crate and source provenance](https://crates.io/crates/octoii-h3/0.0.8) · [Upstream commit](https://github.com/hyperium/h3/commit/154ff8d4eb939cddf8136e45cfb757d7f9e55866)
- `octoii-iroh-h3 0.4.0` builds the upstream HTTP/3 stream adapter against the two registry packages. Its API covers HTTP/3 streams, including RFC 9220 Extended CONNECT. The core tunnel supplies QUIC datagrams through `Session`. [Crate and source provenance](https://crates.io/crates/octoii-iroh-h3/0.4.0)
