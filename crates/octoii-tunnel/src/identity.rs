//! Peer identities and the addresses used to reach them.

use std::fmt;
use std::net::SocketAddr;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use url::Url;
use zeroize::ZeroizeOnDrop;

/// The 32-byte representation of an Ed25519 public key.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct PeerId([u8; 32]);

/// A malformed peer key.
#[derive(Debug, thiserror::Error)]
#[error("invalid Ed25519 peer key")]
pub struct KeyError;

impl PeerId {
    /// Validates an Ed25519 public key.
    ///
    /// # Errors
    /// Returns an error if the bytes are not an Ed25519 point.
    pub fn from_bytes(bytes: [u8; 32]) -> Result<Self, KeyError> {
        net::PublicKey::from_bytes(&bytes).map(Self::from_iroh).map_err(|_| KeyError)
    }

    /// The peer's public key bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Returns the Ed25519 public key bytes by value.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; 32] {
        self.0
    }

    pub(crate) fn from_iroh(key: net::PublicKey) -> Self {
        Self(*key.as_bytes())
    }

    pub(crate) fn to_iroh(self) -> Result<net::PublicKey, KeyError> {
        net::PublicKey::from_bytes(self.as_bytes()).map_err(|_| KeyError)
    }
}

#[cfg(feature = "e2ee")]
impl From<octoii_e2ee::DeviceId> for PeerId {
    fn from(device: octoii_e2ee::DeviceId) -> Self {
        Self(device.0)
    }
}

#[cfg(feature = "e2ee")]
impl From<PeerId> for octoii_e2ee::DeviceId {
    fn from(peer: PeerId) -> Self {
        Self(peer.to_bytes())
    }
}

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl FromStr for PeerId {
    type Err = KeyError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value
            .parse()
            .or_else(|_| net::PublicKey::from_z32(value))
            .map(Self::from_iroh)
            .map_err(|_| KeyError)
    }
}

impl Serialize for PeerId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.collect_str(self)
        } else {
            self.0.serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for PeerId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
        } else {
            Self::from_bytes(<[u8; 32]>::deserialize(deserializer)?).map_err(serde::de::Error::custom)
        }
    }
}

/// An Ed25519 keypair backed by a secret seed that is cleared on drop.
#[derive(Clone, ZeroizeOnDrop)]
#[repr(transparent)]
pub struct Keypair([u8; 32]);

impl fmt::Debug for Keypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Keypair").field("peer_id", &self.peer_id()).finish_non_exhaustive()
    }
}

impl Keypair {
    /// Generates a keypair using the operating system or browser RNG.
    #[must_use]
    pub fn generate() -> Self {
        Self(net::SecretKey::generate().to_bytes())
    }

    /// Wraps a 32-byte Ed25519 secret seed.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Borrows the Ed25519 secret seed.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Copies the secret seed out of the keypair.
    #[must_use]
    pub const fn to_bytes(&self) -> [u8; 32] {
        self.0
    }

    /// The public identity of this keypair.
    #[must_use]
    pub fn peer_id(&self) -> PeerId {
        PeerId::from_iroh(self.to_iroh().public())
    }

    pub(crate) fn to_iroh(&self) -> net::SecretKey {
        net::SecretKey::from_bytes(self.as_bytes())
    }
}

/// A relay URL with optional address discovery and admission settings.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayEndpoint {
    pub url: Url,
    pub quic_port: Option<u16>,
    pub admission_token: Option<String>,
}

impl fmt::Debug for RelayEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayEndpoint")
            .field("url", &self.url)
            .field("quic_port", &self.quic_port)
            .finish_non_exhaustive()
    }
}

impl RelayEndpoint {
    /// A relay configured for datagram forwarding.
    #[must_use]
    pub fn new(url: Url) -> Self {
        Self {
            url,
            quic_port: None,
            admission_token: None,
        }
    }

    pub(crate) fn into_config(self) -> net::RelayConfig {
        let quic = self.quic_port.map(net_relay::RelayQuicConfig::new);
        let config = net::RelayConfig::new(self.url.into(), quic);
        match self.admission_token {
            Some(token) => config.with_auth_token(token),
            None => config,
        }
    }
}

impl From<Url> for RelayEndpoint {
    fn from(url: Url) -> Self {
        Self::new(url)
    }
}

impl FromStr for RelayEndpoint {
    type Err = url::ParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Url::parse(value).map(Self::new)
    }
}

/// The known ways to reach a peer with a given identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerAddr {
    pub peer: PeerId,
    pub relays: Vec<RelayEndpoint>,
    pub direct: Vec<SocketAddr>,
    #[serde(default)]
    pub custom: Vec<net_base::CustomAddr>,
}

impl PeerAddr {
    #[must_use]
    pub fn new(peer: PeerId) -> Self {
        Self {
            peer,
            relays: Vec::new(),
            direct: Vec::new(),
            custom: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_relay(mut self, relay: impl Into<RelayEndpoint>) -> Self {
        self.relays.push(relay.into());
        self
    }

    #[must_use]
    pub fn with_direct(mut self, addr: SocketAddr) -> Self {
        self.direct.push(addr);
        self
    }

    /// Adds an address for a registered custom packet transport.
    #[must_use]
    pub fn with_custom(mut self, addr: net_base::CustomAddr) -> Self {
        self.custom.push(addr);
        self
    }

    pub(crate) fn to_iroh(&self) -> Result<net::EndpointAddr, KeyError> {
        let relays = self.relays.iter().map(|relay| net::TransportAddr::Relay(relay.url.clone().into()));
        let direct = self.direct.iter().copied().map(net::TransportAddr::Ip);
        Ok(net::EndpointAddr::from_parts(
            self.peer.to_iroh()?,
            relays
                .chain(direct)
                .chain(self.custom.iter().cloned().map(net::TransportAddr::Custom)),
        ))
    }

    pub(crate) fn from_iroh(addr: net::EndpointAddr) -> Self {
        let mut address = Self::new(PeerId::from_iroh(addr.id));
        for transport in addr.addrs {
            match transport {
                net::TransportAddr::Relay(url) => address.relays.push(RelayEndpoint::new(url.into())),
                net::TransportAddr::Ip(addr) => address.direct.push(addr),
                net::TransportAddr::Custom(addr) if addr.id() != crate::ice::TRANSPORT => address.custom.push(addr),
                _ => {}
            }
        }
        address
    }
}

impl From<PeerId> for PeerAddr {
    fn from(peer: PeerId) -> Self {
        Self::new(peer)
    }
}
