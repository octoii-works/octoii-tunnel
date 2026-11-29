#![cfg(not(target_family = "wasm"))]

use std::mem::size_of;

use octoii_tunnel::{Keypair, PeerId, key};
use zeroize::ZeroizeOnDrop;

#[test]
fn keypair_and_peer_id_round_trip_the_ed25519_bytes() {
    fn zeroizes_on_drop<T: ZeroizeOnDrop>() {}
    zeroizes_on_drop::<Keypair>();

    let bytes = Keypair::generate().to_bytes();
    let restored = Keypair::from_bytes(bytes);
    assert_eq!(size_of::<Keypair>(), 32);
    assert_eq!(&bytes, restored.as_bytes());
    assert_eq!(bytes, restored.to_bytes());
    let peer = restored.peer_id();
    assert_eq!(size_of::<PeerId>(), 32);
    assert_eq!(peer.to_bytes(), *peer.as_bytes());
    assert_eq!(PeerId::from_bytes(*peer.as_bytes()).expect("valid peer"), peer);
    assert_eq!(peer.to_string().parse::<PeerId>().expect("hex peer"), peer);
    let upstream = net::PublicKey::from_bytes(peer.as_bytes()).expect("valid peer");
    assert_eq!(peer.to_string(), upstream.to_string());
    assert_eq!(upstream.to_z32().parse::<PeerId>().expect("z32 peer"), peer);
    assert!("not an Ed25519 key".parse::<PeerId>().is_err());
    let json = serde_json::to_string(&peer).expect("serialize peer");
    assert_eq!(serde_json::from_str::<PeerId>(&json).expect("deserialize peer"), peer);
    let binary = postcard::to_allocvec(&peer).expect("serialize peer bytes");
    assert_eq!(binary.as_slice(), peer.as_bytes());
    assert_eq!(postcard::from_bytes::<PeerId>(&binary).expect("deserialize peer bytes"), peer);
}

#[test]
fn concurrent_key_file_creation_agrees_on_the_saved_key() {
    let folder = tempfile::tempdir().expect("key folder");
    let path = folder.path().join("var/key");
    let (first, second) = std::thread::scope(|scope| {
        let other = scope.spawn(|| key::load_or_make(&path).expect("other key"));
        let first = key::load_or_make(&path).expect("first key");
        (first, other.join().expect("key thread"))
    });
    assert_eq!(first.peer_id(), second.peer_id());
    assert_eq!(first.to_bytes(), key::load(&path).expect("saved key").to_bytes());
    assert_eq!(
        key::save(&path, &second).expect_err("existing key").kind(),
        std::io::ErrorKind::AlreadyExists
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(std::fs::metadata(&path).expect("key file").permissions().mode() & 0o777, 0o600);
    }
}
