//! Relay admission using a device-signed, single-use request.

use std::fmt;
use std::sync::Mutex;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use octoii_e2ee::{
    AuthVerifier, DeviceId, E2eeError, Permission, RequestContext, RequestReplayGuard, ScopeId, SignedRequest, VerifiedActor,
};

use crate::{AdmissionVerifier, PeerId};

/// Action code for relay admission. The digest also binds the relay protocol domain and home.
pub const RELAY_ADMISSION_ACTION: u8 = 1;

// SignedRequest v1 with a 32-byte roster reference.
const MAX_REQUEST_BYTES: usize = 207;
const MAX_TOKEN_BYTES: usize = (MAX_REQUEST_BYTES * 4).div_ceil(3);

/// Computes the operation digest for the relay's canonical hostname (without a port).
#[must_use]
pub fn relay_admission_digest(home: &str) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"octoii-relay/v1/signed-request/admission\0");
    hasher.update(home.as_bytes());
    *hasher.finalize().as_bytes()
}

/// Encodes a signed request for the relay's Bearer header or admission query parameter.
///
/// # Errors
/// Returns an error if the request cannot be encoded.
pub fn encode_admission_token(request: &SignedRequest) -> Result<String, E2eeError> {
    Ok(URL_SAFE_NO_PAD.encode(request.encode()?))
}

/// Validates admission against a scope and records nonces atomically in a bounded,
/// in-memory replay guard. Share one instance across listeners in the same verification
/// domain. Issue a fresh signed request for each relay connection.
pub struct SignedRequestAdmission<A> {
    verifier: A,
    scope: ScopeId,
    required: Permission,
    replay: Mutex<RequestReplayGuard>,
}

impl<A: AuthVerifier> SignedRequestAdmission<A> {
    /// Configures admission with a trusted verifier, an inclusive clock skew in milliseconds,
    /// and the maximum number of unexpired accepted nonces. The relay clock has second granularity.
    pub fn new(verifier: A, scope: ScopeId, required: Permission, max_skew_ms: u64, capacity: usize) -> Self {
        Self {
            verifier,
            scope,
            required,
            replay: Mutex::new(RequestReplayGuard::new(max_skew_ms, capacity)),
        }
    }
}

impl<A> fmt::Debug for SignedRequestAdmission<A> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SignedRequestAdmission")
            .field("scope", &self.scope)
            .field("required", &self.required)
            .finish_non_exhaustive()
    }
}

impl<A: AuthVerifier + Send + Sync + 'static> AdmissionVerifier for SignedRequestAdmission<A> {
    fn allows(&self, peer: PeerId, home: &str, token: Option<&str>, unix_seconds: u64) -> bool {
        let Some(token) = token.filter(|token| token.len() <= MAX_TOKEN_BYTES) else {
            return false;
        };
        let mut bytes = [0; MAX_REQUEST_BYTES];
        let Ok(len) = URL_SAFE_NO_PAD.decode_slice(token, &mut bytes) else {
            return false;
        };
        let Ok(request) = SignedRequest::decode(&bytes[..len]) else {
            return false;
        };
        let writer = DeviceId(*peer.as_bytes());
        let expected = RequestContext {
            scope_id: self.scope,
            required: self.required,
            action: RELAY_ADMISSION_ACTION,
            payload_digest: relay_admission_digest(home),
        };
        if request.writer != writer
            || request.scope_id != expected.scope_id
            || request.action != expected.action
            || request.payload_digest != expected.payload_digest
        {
            return false;
        }
        let Some(now_ms) = unix_seconds.checked_mul(1000) else {
            return false;
        };
        let Ok(mut replay) = self.replay.lock() else { return false };
        let actor = VerifiedActor {
            device_id: writer,
            scope_id: self.scope,
        };
        replay
            .verify_and_record(&self.verifier, &request, &expected, now_ms)
            .is_ok_and(|verified| verified == actor)
    }
}
