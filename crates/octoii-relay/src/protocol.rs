//! The relay protocol, as a home speaks it: each message a frame — its type, a QUIC varint, then its body. A client is
//! challenged first, and proves the key it claims by signing a key derived from the challenge, as its endpoint does;
//! then every datagram frame it sends is forwarded to the key it names, the key in front rewritten to the sender's and
//! the rest carried as it came, a ping answered with its pong, and a key not here told gone.

use std::collections::HashSet;
use std::fmt::Debug;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::{BufMut, Bytes, BytesMut};
pub use net_base::PublicKey as PeerId;
use net_base::{SecretKey, Signature};
use serde::{Deserialize, Serialize};

/// The subprotocols of the relay's WebSocket, in order of server preference.
pub const PROTOCOLS: [&str; 2] = ["iroh-relay-v2", "iroh-relay-v1"];
/// The path of the relay's WebSocket, and of the probe a client measures its latency by.
pub const RELAY_PATH: &str = "/relay";
pub const PROBE_PATH: &str = "/ping";
/// The path a client checks it is past no captive portal by, answered with no content.
pub const PORTAL_PATH: &str = "/generate_204";
/// The path a home tells the keys on it at, as the host that runs it asks who is there — reached through its own
/// binding of the homes alone, never routed from outside.
pub const PEERS_PATH: &str = "/peers";

/// The frame types a home reads and writes.
mod types {
    pub const SERVER_CHALLENGE: u8 = 0;
    pub const CLIENT_AUTH: u8 = 1;
    pub const SERVER_CONFIRMS_AUTH: u8 = 2;
    pub const SERVER_DENIES_AUTH: u8 = 3;
    pub const CLIENT_TO_RELAY_DATAGRAM: u8 = 4;
    pub const CLIENT_TO_RELAY_DATAGRAM_BATCH: u8 = 5;
    pub const RELAY_TO_CLIENT_DATAGRAM: u8 = 6;
    pub const RELAY_TO_CLIENT_DATAGRAM_BATCH: u8 = 7;
    pub const ENDPOINT_GONE: u8 = 8;
    pub const PING: u8 = 9;
    pub const PONG: u8 = 10;
    #[cfg(any(feature = "native", target_arch = "wasm32"))]
    pub const STATUS: u8 = 13;
}

/// The domain the key a client signs is derived in, from the challenge.
const CHALLENGE_DOMAIN: &str = "iroh-relay handshake v1 challenge signature";

/// The largest relay frame, including its type.
pub const FRAME_BYTES_MAX: usize = 64 * 1024;

const TOKEN_DOMAIN: &[u8] = b"octoii-relay admission v1\0";

/// Encoded length of a relay admission token.
const TOKEN_LEN: usize = 96;

/// Checks admission after the relay has verified the peer's challenge proof.
pub trait AdmissionVerifier: Debug + Send + Sync + 'static {
    fn allows(&self, peer: PeerId, home: &str, token: Option<&str>, unix_seconds: u64) -> bool;
}

/// Restricts which authenticated peers may use a relay home.
#[derive(Debug, Default, Clone)]
pub enum AdmissionPolicy {
    /// Admit any peer that proves ownership of its key.
    #[default]
    Open,
    /// Admit only the keys in the set.
    AllowPeers(HashSet<PeerId>),
    /// Require a signed grant for this peer and home.
    SignedToken { verifying_key: PeerId },
    /// Delegate admission to an application verifier.
    Custom(Arc<dyn AdmissionVerifier>),
}

/// Invalid relay admission settings.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AdmissionConfigError {
    #[error("set only one of ADMISSION_KEY and ALLOWED_PEERS")]
    ConflictingModes,
    #[error("ADMISSION_KEY must be an Ed25519 public key")]
    InvalidAdmissionKey,
    #[error("ALLOWED_PEERS contains an invalid Ed25519 public key")]
    InvalidAllowedPeer,
}

impl AdmissionPolicy {
    /// Parse the relay's `ADMISSION_KEY` and `ALLOWED_PEERS` settings.
    /// Allowlisted public keys may be separated by commas or whitespace.
    ///
    /// # Errors
    /// Returns an error when both settings are present or a key is invalid.
    pub fn from_settings(admission_key: Option<&str>, allowed_peers: Option<&str>) -> Result<Self, AdmissionConfigError> {
        match (admission_key, allowed_peers) {
            (Some(_), Some(_)) => Err(AdmissionConfigError::ConflictingModes),
            (Some(key), None) => Ok(Self::SignedToken {
                verifying_key: key.trim().parse().map_err(|_| AdmissionConfigError::InvalidAdmissionKey)?,
            }),
            (None, Some(peers)) => {
                let peers = peers
                    .split(|ch: char| ch == ',' || ch.is_whitespace())
                    .filter(|peer| !peer.is_empty())
                    .map(|peer| peer.parse().map_err(|_| AdmissionConfigError::InvalidAllowedPeer))
                    .collect::<Result<_, _>>()?;
                Ok(Self::AllowPeers(peers))
            }
            (None, None) => Ok(Self::Open),
        }
    }

    fn allows(&self, peer: &PeerId, home: &str, token: Option<&str>, now: u64) -> bool {
        match self {
            Self::Open => true,
            Self::AllowPeers(peers) => peers.contains(peer),
            Self::Custom(verifier) => verifier.allows(*peer, home, token, now),
            Self::SignedToken { verifying_key } => {
                let Some(token) = token.filter(|token| token.len() == TOKEN_LEN) else {
                    return false;
                };
                let mut grant = [0; 72];
                if URL_SAFE_NO_PAD.decode_slice(token, &mut grant) != Ok(grant.len()) {
                    return false;
                }
                let (expires_at, signature) = grant.split_at(8);
                let expires_at = expires_at.try_into().expect("eight expiration bytes");
                let signature = signature.try_into().expect("64 signature bytes");
                u64::from_be_bytes(expires_at) > now
                    && verifying_key
                        .verify(&grant_message(peer, home, expires_at), &Signature::from_bytes(signature))
                        .is_ok()
            }
        }
    }
}

/// Sign a relay admission token for a peer. Use the relay's lowercase URL hostname (without its port) as
/// `home` and a Unix timestamp in seconds as `expires_at`.
///
/// The grant encodes the big-endian expiration and 64-byte Ed25519 signature as unpadded base64url.
/// The signed message concatenates `octoii-relay admission v1\0`, the 32-byte peer key, the 8-byte expiration,
/// and the hostname bytes. The relay checks expiration during the handshake.
#[must_use]
pub fn issue_token(signing_key: &SecretKey, peer: &PeerId, home: &str, expires_at: u64) -> String {
    let expires_at = expires_at.to_be_bytes();
    let signature = signing_key.sign(&grant_message(peer, home, expires_at));
    let mut token = [0; 72];
    token[..8].copy_from_slice(&expires_at);
    token[8..].copy_from_slice(&signature.to_bytes());
    URL_SAFE_NO_PAD.encode(token)
}

fn grant_message(peer: &PeerId, home: &str, expires_at: [u8; 8]) -> Vec<u8> {
    [TOKEN_DOMAIN, peer.as_bytes(), &expires_at, home.as_bytes()].concat()
}

/// Parse the authorization header or browser WebSocket query parameter used by the relay client.
#[cfg(any(feature = "native", target_arch = "wasm32"))]
pub(crate) fn admission_token<'a>(authorization: impl IntoIterator<Item = &'a str>, query: &str) -> Option<String> {
    authorization
        .into_iter()
        .find_map(bearer_token)
        .map(str::to_owned)
        .or_else(|| {
            url::form_urlencoded::parse(query.as_bytes())
                .find(|(name, _)| name == "token")
                .map(|(_, token)| token.into_owned())
        })
        .filter(|token| token.len() <= FRAME_BYTES_MAX)
}

#[cfg(any(feature = "native", target_arch = "wasm32"))]
pub(crate) fn bearer_token(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("Bearer").then_some(token)
}

/// Why a frame was refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Refused {
    #[error("not the frame expected")]
    Unexpected,
    #[error("a frame past its bound")]
    TooLarge,
    #[error("the signature does not prove the key")]
    NotProved,
    #[error("a frame that cannot be read")]
    Malformed,
    #[error("the peer is not admitted")]
    AdmissionDenied,
}

/// A challenge, sent to a client as it comes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Challenge(pub [u8; 16]);

impl Challenge {
    /// A new challenge, of the system's randomness.
    ///
    /// # Panics
    /// Where the system gives no randomness.
    #[must_use]
    pub fn new() -> Self {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).expect("the system gives randomness");
        Self(bytes)
    }

    /// The challenge as its frame.
    #[must_use]
    pub fn frame(&self) -> Bytes {
        let mut out = BytesMut::with_capacity(17);
        out.put_u8(types::SERVER_CHALLENGE);
        out.put_slice(&self.0);
        out.freeze()
    }

    /// The key whose signature proves a client's key.
    fn signed(&self) -> [u8; 32] {
        blake3::derive_key(CHALLENGE_DOMAIN, &self.0)
    }

    /// The key the client's answer `frame` proves it holds.
    ///
    /// # Errors
    /// `Unexpected` for a frame no answer; `Malformed`; `NotProved` where its signature is not of this challenge.
    pub fn verify(&self, frame: &[u8]) -> Result<PeerId, Refused> {
        #[derive(Deserialize)]
        struct ClientAuth {
            public_key: PeerId,
            #[serde(with = "serde_bytes")]
            signature: [u8; 64],
        }
        let (kind, body) = read_frame(frame)?;
        if kind != u64::from(types::CLIENT_AUTH) {
            return Err(Refused::Unexpected);
        }
        let (auth, remaining): (ClientAuth, _) = postcard::take_from_bytes(body).map_err(|_| Refused::Malformed)?;
        if !remaining.is_empty() {
            return Err(Refused::Malformed);
        }
        auth.public_key
            .verify(&self.signed(), &Signature::from_bytes(&auth.signature))
            .map_err(|_| Refused::NotProved)?;
        Ok(auth.public_key)
    }

    /// Verify the challenge answer and the peer's admission to `home`. `now` is Unix time in seconds.
    ///
    /// # Errors
    /// Returns a frame or signature error from `verify`, or `AdmissionDenied` if the policy refuses the peer.
    pub fn authenticate(
        &self,
        frame: &[u8],
        policy: &AdmissionPolicy,
        home: &str,
        token: Option<&str>,
        now: u64,
    ) -> Result<PeerId, Refused> {
        let peer = self.verify(frame)?;
        if policy.allows(&peer, home, token, now) {
            Ok(peer)
        } else {
            Err(Refused::AdmissionDenied)
        }
    }
}

impl Default for Challenge {
    fn default() -> Self {
        Self::new()
    }
}

/// The frame that tells a client its key is proved.
#[must_use]
pub fn confirmed() -> Bytes {
    Bytes::from_static(&[types::SERVER_CONFIRMS_AUTH])
}

/// The frame that tells a client it is denied, and why.
#[must_use]
pub fn denied(reason: &str) -> Bytes {
    #[derive(Serialize)]
    struct ServerDeniesAuth<'a> {
        reason: &'a str,
    }
    let mut out = vec![types::SERVER_DENIES_AUTH];
    out.extend(postcard::to_allocvec(&ServerDeniesAuth { reason }).unwrap_or_default());
    out.into()
}

/// The frame that tells a client the key `gone` is not here.
#[must_use]
pub fn gone(gone: &PeerId) -> Bytes {
    let mut out = BytesMut::with_capacity(33);
    out.put_u8(types::ENDPOINT_GONE);
    out.put_slice(gone.as_bytes());
    out.freeze()
}

/// The v2 status sent before closing a connection displaced by the same peer.
#[cfg(any(feature = "native", target_arch = "wasm32"))]
pub(crate) fn displaced(protocol: &str) -> Option<Bytes> {
    (protocol == PROTOCOLS[0]).then(|| Bytes::from_static(&[types::STATUS, 1]))
}

fn read_frame(frame: &[u8]) -> Result<(u64, &[u8]), Refused> {
    if frame.len() > FRAME_BYTES_MAX {
        return Err(Refused::TooLarge);
    }
    let first = *frame.first().ok_or(Refused::Malformed)?;
    let tag_len = 1 << (first >> 6);
    let (tag, body) = frame.split_at_checked(tag_len).ok_or(Refused::Malformed)?;
    let kind = tag[1..]
        .iter()
        .fold(u64::from(first & 0x3f), |value, byte| (value << 8) | u64::from(*byte));
    Ok((kind, body))
}

/// What a home does with a frame a proved client sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// Sends `frame` to the client of the key `to`.
    Forward { to: PeerId, frame: Bytes },
    /// Answers the sender with `frame`.
    Answer(Bytes),
}

/// What a home does with the frame `frame` the client of the key `from` sent.
///
/// # Errors
/// `TooLarge`; `Malformed` for a datagram with no key, or a ping of no 8 bytes; `Unexpected` for a frame a client
/// does not send once proved.
pub fn route(from: &PeerId, frame: &[u8]) -> Result<Route, Refused> {
    let (kind, body) = read_frame(frame)?;
    let kind = u8::try_from(kind).map_err(|_| Refused::Unexpected)?;
    match kind {
        types::CLIENT_TO_RELAY_DATAGRAM | types::CLIENT_TO_RELAY_DATAGRAM_BATCH => {
            let (key, rest) = body.split_first_chunk::<32>().ok_or(Refused::Malformed)?;
            let to = PeerId::from_bytes(key).map_err(|_| Refused::Malformed)?;
            let metadata_len = if kind == types::CLIENT_TO_RELAY_DATAGRAM { 1 } else { 3 };
            if rest.len() < metadata_len {
                return Err(Refused::Malformed);
            }
            let mut out = BytesMut::with_capacity(frame.len());
            out.put_u8(if kind == types::CLIENT_TO_RELAY_DATAGRAM {
                types::RELAY_TO_CLIENT_DATAGRAM
            } else {
                types::RELAY_TO_CLIENT_DATAGRAM_BATCH
            });
            out.put_slice(from.as_bytes());
            out.put_slice(rest);
            Ok(Route::Forward { to, frame: out.freeze() })
        }
        types::PING if body.len() == 8 => {
            let mut out = BytesMut::with_capacity(9);
            out.put_u8(types::PONG);
            out.put_slice(body);
            Ok(Route::Answer(out.freeze()))
        }
        types::PING => Err(Refused::Malformed),
        _ => Err(Refused::Unexpected),
    }
}
