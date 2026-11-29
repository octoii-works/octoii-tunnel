//! Connection admission using an authenticated `octoii-e2ee` device roster.

use ed25519_dalek::VerifyingKey;
use octoii_e2ee::{AuthError, DeviceRoster, Permission};

use crate::{AdmissionPolicy, AuthDecision, PeerId};

/// Admits QUIC peers granted a permission in a verified roster snapshot.
#[derive(Debug)]
pub struct E2eeAuthorizer {
    roster: DeviceRoster,
    required: Permission,
}

impl E2eeAuthorizer {
    /// Verifies the roster signature against the configured authority. The caller selects
    /// the current trusted roster for this tunnel, including its scope and revision.
    ///
    /// # Errors
    /// Returns an error for a malformed roster or invalid signature.
    pub fn new(roster: DeviceRoster, authority: &VerifyingKey, required: Permission) -> Result<Self, AuthError> {
        roster.verify_signature(authority)?;
        Ok(Self { roster, required })
    }
}

impl AdmissionPolicy for E2eeAuthorizer {
    fn authorize(&self, peer: PeerId, _alpn: &[u8]) -> AuthDecision {
        if self
            .roster
            .devices
            .get(&peer.into())
            .is_some_and(|entry| entry.permissions.contains(&self.required))
        {
            AuthDecision::Allow
        } else {
            AuthDecision::Deny("peer lacks the required roster permission".into())
        }
    }
}
