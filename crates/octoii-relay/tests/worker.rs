//! Run against a local or deployed Worker with
//! `OCTOII_RELAY=http://127.0.0.1:8791 cargo test -p octoii-relay --test worker -- --ignored`.

#![cfg(not(target_arch = "wasm32"))]

mod support;

use octoii_tunnel::{Keypair, RelayEndpoint};

#[tokio::test]
#[ignore = "needs a relay Worker running at OCTOII_RELAY"]
async fn two_tunnels_exchange_data_through_the_worker() {
    let url = std::env::var("OCTOII_RELAY")
        .expect("OCTOII_RELAY names a relay")
        .parse()
        .expect("relay URL");
    let relay = RelayEndpoint::new(url);
    support::round_trip(Keypair::generate(), relay.clone(), Keypair::generate(), relay).await;
}
