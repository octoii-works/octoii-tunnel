use net_base::SecretKey;
use octoii_relay::protocol::{Challenge, PeerId};
use serde::Serialize;

pub fn answer(challenge: Challenge, key: &SecretKey) -> Vec<u8> {
    #[derive(Serialize)]
    struct ClientAuth {
        public_key: PeerId,
        #[serde(with = "serde_bytes")]
        signature: [u8; 64],
    }

    let digest = blake3::derive_key("iroh-relay handshake v1 challenge signature", &challenge.0);
    let auth = ClientAuth {
        public_key: key.public(),
        signature: key.sign(&digest).to_bytes(),
    };
    let mut frame = vec![1];
    frame.extend(postcard::to_allocvec(&auth).expect("serialize answer"));
    frame
}
