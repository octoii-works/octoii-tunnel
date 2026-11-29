//! Shared ALPN dispatch for a tunnel.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use futures_util::future::BoxFuture;

use crate::{AdmissionPolicy, ICE_ALPN, Session, TunnelError};

/// Runs an application protocol on an authenticated incoming session.
pub trait ProtocolHandler: Send + Sync + 'static {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()>;
}

/// The protocols and connection policy served by a tunnel.
#[derive(Clone)]
pub struct Router {
    pub(crate) admission_policy: Option<Arc<dyn AdmissionPolicy>>,
    pub(crate) routes: BTreeMap<Vec<u8>, Arc<dyn ProtocolHandler>>,
}

impl fmt::Debug for Router {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Router").field("alpns", &self.routes.keys()).finish_non_exhaustive()
    }
}

impl Router {
    #[must_use]
    pub fn builder() -> RouterBuilder {
        RouterBuilder(Self {
            admission_policy: None,
            routes: BTreeMap::new(),
        })
    }

    pub(crate) fn alpns(&self) -> Vec<Vec<u8>> {
        self.routes.keys().cloned().collect()
    }
}

/// Registers ALPN handlers and an admission policy.
#[derive(Debug)]
pub struct RouterBuilder(Router);

impl RouterBuilder {
    #[must_use]
    pub fn admission_policy(mut self, admission_policy: impl AdmissionPolicy) -> Self {
        self.0.admission_policy = Some(Arc::new(admission_policy));
        self
    }

    /// Registers the handler for an application ALPN.
    ///
    /// # Panics
    /// Panics if the identifier is not 1 to 255 bytes or is reserved for ICE signaling.
    #[must_use]
    pub fn route(mut self, alpn: impl AsRef<[u8]>, handler: impl ProtocolHandler) -> Self {
        let alpn = alpn.as_ref();
        validate_alpn(alpn).expect("valid application ALPN");
        self.0.routes.insert(alpn.to_vec(), Arc::new(handler));
        self
    }

    #[must_use]
    pub fn build(self) -> Router {
        self.0
    }
}

pub(crate) fn validate_alpn(alpn: &[u8]) -> Result<(), TunnelError> {
    if alpn == ICE_ALPN {
        return Err(TunnelError::ReservedAlpn);
    }
    if !(1..=255).contains(&alpn.len()) {
        return Err(TunnelError::InvalidAlpn);
    }
    Ok(())
}
