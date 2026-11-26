use std::rc::Rc;

use bytes::Bytes;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt as _, StreamExt as _};
use js_sys::Uint8Array;
use octoii_tunnel::Tunnel;
use octoii_tunnel_h3::{ALPN, H3Peer, Message, Socket as TunnelSocket};
use tokio::sync::Mutex;
use wasm_bindgen::prelude::*;

use crate::{Path, failed, open_session};

/// An HTTP/3 session to a peer.
#[wasm_bindgen]
#[derive(Debug)]
pub struct H3Session {
    tunnel: Tunnel,
    peer: H3Peer,
}

/// An HTTP response. Headers alternate between names and values.
#[wasm_bindgen(getter_with_clone)]
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub headers: Vec<String>,
    pub body: Vec<u8>,
}

#[wasm_bindgen]
impl H3Session {
    /// Opens an HTTP/3 session to `peer` through `relay`.
    ///
    /// # Errors
    /// If the relay or peer is invalid, or the HTTP/3 connection fails.
    pub async fn open(relay: String, peer: String) -> Result<Self, JsError> {
        let (tunnel, session) = open_session(&relay, &peer, ALPN).await?;
        let peer = H3Peer::attach(session).await.map_err(failed)?;
        Ok(Self { tunnel, peer })
    }

    /// Sends an HTTP request and returns its response. Headers alternate between names and values.
    ///
    /// # Errors
    /// If the request is invalid or fails.
    pub async fn request(&self, method: String, path: String, headers: Vec<String>, body: Vec<u8>) -> Result<Answer, JsError> {
        let request = with_headers(http::Request::builder().method(method.as_str()).uri(path), &headers)
            .body(Bytes::from(body))
            .map_err(failed)?;
        let response = self.peer.request(request).await.map_err(failed)?;
        let headers = response
            .headers()
            .iter()
            .flat_map(|(name, value)| [name.to_string(), String::from_utf8_lossy(value.as_bytes()).into_owned()])
            .collect();
        Ok(Answer {
            status: response.status().as_u16(),
            headers,
            body: response.into_body().to_vec(),
        })
    }

    /// Opens a WebSocket at `path`. Headers alternate between names and values.
    ///
    /// # Errors
    /// If the headers are invalid or the peer cannot open the WebSocket.
    pub async fn socket(&self, path: String, headers: Vec<String>) -> Result<Socket, JsError> {
        let head = with_headers(http::Request::builder(), &headers).body(()).map_err(failed)?;
        let (sink, messages) = self.peer.websocket(&path, head).await.map_err(failed)?.split();
        Ok(Socket {
            sink: Rc::new(Mutex::new(sink)),
            messages: Rc::new(Mutex::new(messages)),
        })
    }

    /// The current path, if available.
    #[must_use]
    pub fn path(&self) -> Option<Path> {
        self.peer.path().map(Path::from)
    }

    /// The authenticated peer's public key.
    #[must_use]
    pub fn peer(&self) -> String {
        self.peer.peer().to_string()
    }

    /// Closes the session and its streams.
    pub async fn close(&self) {
        self.tunnel.close().await;
    }
}

fn with_headers(mut builder: http::request::Builder, headers: &[String]) -> http::request::Builder {
    for [name, value] in headers.as_chunks::<2>().0 {
        builder = builder.header(name.as_str(), value.as_str());
    }
    builder
}

/// A WebSocket that exchanges text and binary messages with a peer.
#[wasm_bindgen]
#[derive(Debug, Clone)]
pub struct Socket {
    sink: Rc<Mutex<SplitSink<TunnelSocket, Message>>>,
    messages: Rc<Mutex<SplitStream<TunnelSocket>>>,
}

#[wasm_bindgen]
impl Socket {
    /// Sends a text message.
    ///
    /// # Errors
    /// If the message cannot be sent.
    pub async fn send_text(&self, text: String) -> Result<(), JsError> {
        self.sink.lock().await.send(Message::text(text)).await.map_err(failed)
    }

    /// Sends a binary message.
    ///
    /// # Errors
    /// If the message cannot be sent.
    pub async fn send_bytes(&self, bytes: Vec<u8>) -> Result<(), JsError> {
        self.sink.lock().await.send(Message::binary(bytes)).await.map_err(failed)
    }

    /// Reads the next message as a string or `Uint8Array`, or returns `null` if the socket closed.
    ///
    /// # Errors
    /// If the socket fails.
    pub async fn next(&self) -> Result<JsValue, JsError> {
        let mut messages = self.messages.lock().await;
        loop {
            return match messages.next().await {
                Some(Ok(Message::Text(text))) => Ok(JsValue::from_str(text.as_str())),
                Some(Ok(Message::Binary(bytes))) => Ok(Uint8Array::from(bytes.as_ref()).into()),
                Some(Ok(Message::Close(_))) | None => Ok(JsValue::NULL),
                Some(Ok(_)) => continue,
                Some(Err(error)) => Err(failed(error)),
            };
        }
    }

    /// Closes the socket.
    pub async fn close(&self) {
        let _ = self.sink.lock().await.close().await;
    }
}
