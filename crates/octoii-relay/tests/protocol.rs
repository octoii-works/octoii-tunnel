#[path = "support/wire.rs"]
mod wire;

use bytes::Bytes;
use net_base::SecretKey;
use octoii_relay::protocol::{self, AdmissionPolicy, Challenge, Refused, Route};
use wire::answer;

#[test]
fn relay_forwards_datagrams_and_batches_without_reading_their_payload() {
    let from = SecretKey::from_bytes(&[1; 32]).public();
    let to = SecretKey::from_bytes(&[2; 32]).public();
    for (tag, next_tag, body) in [(4, 6, &[0, 1, 2, 3][..]), (5, 7, &[0, 0, 2, 1, 2, 3][..])] {
        let mut frame = vec![tag];
        frame.extend_from_slice(to.as_bytes());
        frame.extend_from_slice(body);
        let Route::Forward { to: addressee, frame: out } = protocol::route(&from, &frame).expect("forwarded") else {
            panic!("expected a forwarded datagram");
        };
        assert_eq!(addressee, to);
        assert_eq!(out[0], next_tag);
        assert_eq!(&out[1..33], from.as_bytes());
        assert_eq!(&out[33..], body);
    }
    assert_eq!(
        protocol::route(&from, &vec![0; protocol::FRAME_BYTES_MAX + 1]),
        Err(Refused::TooLarge)
    );
    assert_eq!(protocol::route(&from, &[9, 1]), Err(Refused::Malformed));
    let pong = Route::Answer(Bytes::from_static(&[10, 1, 2, 3, 4, 5, 6, 7, 8]));
    assert_eq!(protocol::route(&from, &[9, 1, 2, 3, 4, 5, 6, 7, 8]), Ok(pong.clone()));
    assert_eq!(protocol::route(&from, &[0x40, 9, 1, 2, 3, 4, 5, 6, 7, 8]), Ok(pong));
}

#[test]
fn open_and_allowlist_require_a_valid_challenge_proof() {
    let challenge = Challenge([4; 16]);
    let key = SecretKey::from_bytes(&[1; 32]);
    let peer = key.public();
    let frame = answer(challenge, &key);
    let home = "relay.example";
    let open = AdmissionPolicy::default();
    let allowlist = AdmissionPolicy::AllowPeers([peer].into());
    let empty = AdmissionPolicy::from_settings(None, Some("")).expect("empty allowlist");
    assert_eq!(challenge.authenticate(&frame, &open, home, None, 0), Ok(peer));
    assert_eq!(challenge.authenticate(&frame, &allowlist, home, None, 0), Ok(peer));
    assert_eq!(challenge.authenticate(&frame, &empty, home, None, 0), Err(Refused::AdmissionDenied));
    assert_eq!(
        Challenge([5; 16]).authenticate(&frame, &open, home, None, 0),
        Err(Refused::NotProved)
    );
    assert_eq!(challenge.verify(&[1, 0]), Err(Refused::Malformed));
}

#[test]
fn signed_grant_binds_peer_home_and_expiration() {
    let challenge = Challenge([4; 16]);
    let peer_key = SecretKey::from_bytes(&[1; 32]);
    let issuer = SecretKey::from_bytes(&[2; 32]);
    let other_peer = SecretKey::from_bytes(&[3; 32]);
    let peer = peer_key.public();
    let frame = answer(challenge, &peer_key);
    let wrong_frame = answer(challenge, &other_peer);
    let home = "relay.example";
    let token = protocol::issue_token(&issuer, &peer, home, 10);
    let wrong_signer = protocol::issue_token(&other_peer, &peer, home, 10);
    let mut tampered = token.as_bytes().to_owned();
    tampered[40] = if tampered[40] == b'A' { b'B' } else { b'A' };
    let tampered = std::str::from_utf8(&tampered).expect("ASCII token");
    let policy = AdmissionPolicy::SignedToken {
        verifying_key: issuer.public(),
    };

    assert_eq!(challenge.authenticate(&frame, &policy, home, Some(&token), 9), Ok(peer));
    for (frame, home, token, now) in [
        (&frame, home, None, 9),
        (&frame, home, Some(token.as_str()), 10),
        (&frame, "other.example", Some(token.as_str()), 9),
        (&wrong_frame, home, Some(token.as_str()), 9),
        (&frame, home, Some(wrong_signer.as_str()), 9),
        (&frame, home, Some(tampered), 9),
        (&frame, home, Some("malformed"), 9),
    ] {
        assert_eq!(
            challenge.authenticate(frame, &policy, home, token, now),
            Err(Refused::AdmissionDenied)
        );
    }
}
