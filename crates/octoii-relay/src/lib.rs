//! Blind WebSocket datagram relay with peer authentication and optional admission.

#[cfg(feature = "e2ee")]
pub mod e2ee;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub mod native;
pub mod protocol;
#[cfg(target_arch = "wasm32")]
pub mod worker;

pub use protocol::{AdmissionPolicy, AdmissionVerifier, PeerId};
