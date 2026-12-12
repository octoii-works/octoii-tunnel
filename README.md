# Octoii Tunnel

Octoii Tunnel is a project for connecting applications across devices over end-to-end encrypted links.

## Scope

This repository will deliver two components that share a versioned relay protocol.

- **Tunnel SDK** lets applications connect to a peer by identity, open reliable streams, and negotiate optional datagrams.
- **Relay Server** forwards encrypted traffic when peers cannot connect directly. Operators will be able to run their own relay.

Applications own their payload formats and authorization policies. The tunnel operates at the application layer without creating a virtual network interface.

## Status

Planning stage. No SDK or server is available from this repository yet. The [archived Rust implementation](https://github.com/octoii-works/octoii-tunnel.archive) remains available for reference.

## License

[MIT](LICENSE)
