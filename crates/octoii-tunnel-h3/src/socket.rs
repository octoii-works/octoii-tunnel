//! WebSocket framing for RFC 9220 streams.

use http::header::{CONNECTION, HOST, SEC_WEBSOCKET_EXTENSIONS, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL, SEC_WEBSOCKET_VERSION, UPGRADE};
use http::{HeaderMap, HeaderName, HeaderValue};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::Role;

pub use tokio_tungstenite::tungstenite::Message;

use crate::{H3Error, Stream};

pub(crate) const WEBSOCKET_VERSION: &str = "13";

/// A framed WebSocket over the tunnel.
pub type Socket = WebSocketStream<Stream>;

/// Starts client-side framing on an upgraded stream.
pub async fn client(stream: Stream) -> Socket {
    WebSocketStream::from_raw_socket(stream, Role::Client, None).await
}

/// Starts server-side framing on a stream delivered by [`crate::OnConnect`].
pub async fn server(stream: Stream) -> Socket {
    WebSocketStream::from_raw_socket(stream, Role::Server, None).await
}

pub(crate) fn prepare_headers(headers: &mut HeaderMap) {
    for name in [CONNECTION, UPGRADE, HOST, SEC_WEBSOCKET_KEY] {
        headers.remove(name);
    }
    headers.insert(SEC_WEBSOCKET_VERSION, HeaderValue::from_static(WEBSOCKET_VERSION));
}

pub(crate) fn valid_request(headers: &HeaderMap) -> bool {
    let mut versions = headers.get_all(SEC_WEBSOCKET_VERSION).iter();
    versions.next().is_some_and(|version| version == WEBSOCKET_VERSION)
        && versions.next().is_none()
        && !headers.contains_key(CONNECTION)
        && !headers.contains_key(UPGRADE)
}

pub(crate) fn validate_response(headers: &HeaderMap, offered: &[HeaderValue]) -> Result<(), H3Error> {
    if headers.contains_key(SEC_WEBSOCKET_EXTENSIONS) {
        return Err(H3Error::InvalidWebSocketResponse);
    }
    let mut selected = headers.get_all(SEC_WEBSOCKET_PROTOCOL).iter();
    let Some(protocol) = selected.next() else { return Ok(()) };
    let protocol = protocol.to_str().map_err(|_| H3Error::InvalidWebSocketResponse)?;
    let requested = offered
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(|header| header.split(','))
        .any(|name| name.trim() == protocol);
    if selected.next().is_some() || HeaderName::from_bytes(protocol.as_bytes()).is_err() || !requested {
        return Err(H3Error::InvalidWebSocketResponse);
    }
    Ok(())
}
