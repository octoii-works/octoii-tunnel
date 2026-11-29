//! Browser sessions to an authenticated peer, using its relay to connect and ICE to go direct when available.
//! Each session generates an ephemeral key. Use [`TunnelSession`] for raw streams. The default `h3` feature adds
//! `H3Session` for HTTP/3 and WebSocket connections.

#[cfg(feature = "h3")]
mod h3;

#[cfg(feature = "h3")]
pub use h3::{Answer, H3Session, Socket};

use js_sys::Uint8Array;
use octoii_tunnel::{Keypair, Path as TunnelPath, PeerAddr, RecvStream, RelayEndpoint, SendStream, Session, Tunnel, Via};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use wasm_bindgen::prelude::*;

const RECV_CHUNK_BYTES: usize = 64 * 1024;

/// The current path (`direct`, `relay` or `ice`) and its round trip in milliseconds.
#[wasm_bindgen(getter_with_clone)]
#[derive(Debug)]
pub struct Path {
    pub via: String,
    pub rtt_ms: f64,
}

impl From<TunnelPath> for Path {
    fn from(path: TunnelPath) -> Self {
        let via = match path.via {
            Via::Direct => "direct",
            Via::Relay => "relay",
            Via::Ice => "ice",
            Via::Custom(_) => "custom",
        };
        Self {
            via: via.to_owned(),
            rtt_ms: path.rtt.as_secs_f64() * 1000.0,
        }
    }
}

fn failed(error: impl std::fmt::Display) -> JsError {
    JsError::new(&error.to_string())
}

async fn open_session(relay: &str, peer: &str, alpn: &[u8]) -> Result<(Tunnel, Session), JsError> {
    let relay: RelayEndpoint = relay.parse().map_err(failed)?;
    let peer = peer.parse().map_err(failed)?;
    let tunnel = Tunnel::builder(Keypair::generate())
        .relays(vec![relay.clone()])
        .bind()
        .await
        .map_err(failed)?;
    let session = tunnel.connect(PeerAddr::new(peer).with_relay(relay), alpn).await.map_err(failed)?;
    Ok((tunnel, session))
}

/// A raw session to a peer over an application protocol selected by ALPN.
#[wasm_bindgen]
#[derive(Debug)]
pub struct TunnelSession {
    tunnel: Tunnel,
    session: Session,
}

#[wasm_bindgen]
impl TunnelSession {
    /// Connects to `peer` through `relay` using the UTF-8 bytes of `alpn` as the protocol identifier.
    ///
    /// # Errors
    /// If the relay or peer is invalid, or the connection fails.
    pub async fn open(relay: String, peer: String, alpn: String) -> Result<Self, JsError> {
        let (tunnel, session) = open_session(&relay, &peer, alpn.as_bytes()).await?;
        Ok(Self { tunnel, session })
    }

    /// Opens a bidirectional byte stream.
    ///
    /// # Errors
    /// If the session can no longer open new streams.
    pub async fn open_stream(&self) -> Result<RawStream, JsError> {
        let (send, recv) = self.session.open_bi().await.map_err(failed)?;
        Ok(RawStream {
            send: Mutex::new(send),
            recv: Mutex::new(recv),
            closed: CancellationToken::new(),
        })
    }

    /// The current path, if available.
    #[must_use]
    pub fn path(&self) -> Option<Path> {
        self.session.path().map(Path::from)
    }

    /// The authenticated peer's public key.
    #[must_use]
    pub fn peer(&self) -> String {
        self.session.peer().to_string()
    }

    /// Closes the session and its streams.
    pub async fn close(&self) {
        self.tunnel.close().await;
    }
}

/// A bidirectional byte stream. Reads and writes can run concurrently.
#[wasm_bindgen]
#[derive(Debug)]
pub struct RawStream {
    send: Mutex<SendStream>,
    recv: Mutex<RecvStream>,
    closed: CancellationToken,
}

#[wasm_bindgen]
impl RawStream {
    /// Writes every byte to the stream.
    ///
    /// # Errors
    /// If writing fails or the stream is closed.
    pub async fn send(&self, data: Uint8Array) -> Result<(), JsError> {
        let data = data.to_vec();
        self.closed
            .run_until_cancelled(async { self.send.lock().await.write_all(&data).await })
            .await
            .ok_or_else(stream_closed)?
            .map_err(failed)
    }

    /// Reads the next chunk. Chunk boundaries are independent of calls to `send`.
    /// Returns `undefined` at end of stream or after closing this stream.
    ///
    /// # Errors
    /// If the receiving side fails.
    pub async fn recv(&self) -> Result<Option<Uint8Array>, JsError> {
        match self
            .closed
            .run_until_cancelled(async { self.recv.lock().await.read_chunk(RECV_CHUNK_BYTES).await })
            .await
        {
            Some(chunk) => Ok(chunk.map_err(failed)?.map(|bytes| Uint8Array::from(bytes.as_ref()))),
            None => Ok(None),
        }
    }

    /// Tells the peer that all bytes have been sent. The receiving half stays open.
    ///
    /// # Errors
    /// If the sending side cannot be finished.
    pub async fn finish(&self) -> Result<(), JsError> {
        self.closed
            .run_until_cancelled(self.send.lock())
            .await
            .ok_or_else(stream_closed)?
            .finish()
            .map_err(failed)
    }

    /// Aborts both halves, interrupting pending reads and writes.
    pub async fn close(&self) {
        self.closed.cancel();
        let _ = self.send.lock().await.reset(0);
        let _ = self.recv.lock().await.stop(0);
    }
}

fn stream_closed() -> JsError {
    JsError::new("the stream is closed")
}
