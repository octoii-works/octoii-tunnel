# octoii-relay

A blind datagram relay for key-addressed peer-to-peer connections. The relay authenticates peer keys and forwards encrypted datagrams.

Install and run the native relay:

```sh
cargo install octoii-relay --locked
octoii-relay
```

The default listener is `http://127.0.0.1:3340`. Set `BIND_ADDR` to change it. The native server speaks HTTP and WebSocket and can run behind a TLS-terminating proxy.

Set `ALLOWED_PEERS` to a comma- or whitespace-separated list of Ed25519 public keys, or set `ADMISSION_KEY` to the public key that verifies signed grants. When neither is set, every peer that proves ownership of its key may relay traffic.

The `/peers` diagnostics endpoint accepts loopback connections by default. Setting `ADMIN_TOKEN` requires a Bearer token instead.

The crate also supports a Cloudflare Workers Hibernating Durable Object and exports its relay protocol. See the [workspace documentation](https://github.com/octoii-works/octoii-tunnel) for both deployment targets.
