//! HTTP/3 and RFC 9220 WebSocket support over an `octoii-tunnel` session.

mod body;
mod peer;
mod serve;
pub mod socket;
mod stream;

pub use body::Body;
pub use peer::{H3Error, H3Peer, connect_h3};
pub use serve::{H3Handler, OnConnect, Remote};
pub use socket::{Message, Socket};
pub use stream::Stream;

/// The ALPN for HTTP/3 sessions.
pub const ALPN: &[u8] = b"h3";
