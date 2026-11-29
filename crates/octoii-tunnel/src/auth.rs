//! Connection-level authorization for incoming sessions.

use std::collections::HashSet;
use std::sync::{Arc, PoisonError, RwLock};

use crate::PeerId;

/// Close code sent when authorization denies an incoming connection.
pub const UNAUTHORIZED_CODE: u32 = 0x6f63_0001;
/// Close code sent when an active peer is disconnected.
pub const REVOKED_CODE: u32 = 0x6f63_0002;

/// The result of checking a peer's authenticated identity and negotiated ALPN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthDecision {
    Allow,
    Deny(String),
}

/// Authorizes a connection before the router or ICE reads any streams.
pub trait AdmissionPolicy: Send + Sync + 'static {
    fn authorize(&self, peer: PeerId, alpn: &[u8]) -> AuthDecision;
}

impl<T: AdmissionPolicy + ?Sized> AdmissionPolicy for Arc<T> {
    fn authorize(&self, peer: PeerId, alpn: &[u8]) -> AuthDecision {
        (**self).authorize(peer, alpn)
    }
}

/// Allows every authenticated peer.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllowAll;

impl AdmissionPolicy for AllowAll {
    fn authorize(&self, _peer: PeerId, _alpn: &[u8]) -> AuthDecision {
        AuthDecision::Allow
    }
}

/// A mutable allowlist shared by all its clones.
#[derive(Debug, Clone, Default)]
pub struct AllowSet(Arc<RwLock<HashSet<PeerId>>>);

impl AllowSet {
    #[must_use]
    pub fn new(peers: impl IntoIterator<Item = PeerId>) -> Self {
        Self(Arc::new(RwLock::new(peers.into_iter().collect())))
    }

    #[must_use]
    pub fn insert(&self, peer: PeerId) -> bool {
        self.0.write().unwrap_or_else(PoisonError::into_inner).insert(peer)
    }

    #[must_use]
    pub fn remove(&self, peer: PeerId) -> bool {
        self.0.write().unwrap_or_else(PoisonError::into_inner).remove(&peer)
    }

    pub fn replace(&self, peers: impl IntoIterator<Item = PeerId>) {
        let peers = peers.into_iter().collect();
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = peers;
    }
}

impl AdmissionPolicy for AllowSet {
    fn authorize(&self, peer: PeerId, _alpn: &[u8]) -> AuthDecision {
        if self.0.read().unwrap_or_else(PoisonError::into_inner).contains(&peer) {
            AuthDecision::Allow
        } else {
            AuthDecision::Deny("peer is not allowed".into())
        }
    }
}
