//! Key-addressed QUIC sessions over direct, relay, and ICE paths.

mod auth;
#[cfg(feature = "e2ee")]
mod e2ee;
pub mod framing;
mod ice;
mod identity;
#[cfg(not(target_family = "wasm"))]
pub mod key;
mod router;
mod session;
mod spi;
mod tunnel;

pub use auth::{AdmissionPolicy, AllowAll, AllowSet, AuthDecision, REVOKED_CODE, UNAUTHORIZED_CODE};
#[cfg(feature = "e2ee")]
pub use e2ee::E2eeAuthorizer;
pub use framing::{Frame, FrameError, FramedStream};
pub use ice::ICE_ALPN;
pub use identity::{KeyError, Keypair, PeerAddr, PeerId, RelayEndpoint};
pub use router::{ProtocolHandler, Router, RouterBuilder};
pub use rustls_pki_types::CertificateDer;
pub use session::{Path, RecvStream, SendStream, Session, SessionError, StreamPriority, Via};
pub use tunnel::{Builder, STUN_SERVER, Tunnel, TunnelError};

pub use spi::backend::{PacketIo, TransportTuning};
pub use spi::{MultipathPolicy, PathMetrics, PathScheduler, RelayDirectory, RelayRouter, TrafficMeter, TrafficTotals, backend};
