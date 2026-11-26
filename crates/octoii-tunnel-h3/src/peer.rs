use std::borrow::Cow;
use std::future::poll_fn;

use bytes::{BufMut as _, Bytes, BytesMut};
use h3::ConnectionState as _;
use h3::client::{RequestStream, SendRequest};
use h3::error::{Code, ConnectionError, StreamError};
use h3::ext::Protocol;
use http::header::SEC_WEBSOCKET_PROTOCOL;
use http::{Method, Request, Response, StatusCode, Uri};
use octoii_tunnel::{Path, PeerAddr, PeerId, Session, Tunnel, TunnelError};
use tokio::sync::watch;

use crate::socket::{self, Socket};
use crate::{ALPN, stream};

type ConnectSupport = Result<bool, ConnectionError>;

/// An HTTP/3 client attached to an established tunnel session.
#[derive(Clone)]
pub struct H3Peer {
    session: Session,
    requests: SendRequest<iroh_h3::OpenStreams, Bytes>,
    connect_support: watch::Receiver<Option<ConnectSupport>>,
}

impl std::fmt::Debug for H3Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("H3Peer").field("peer", &self.peer()).finish_non_exhaustive()
    }
}

/// Failure to attach an HTTP/3 client, exchange a request, or open a WebSocket.
#[derive(Debug, thiserror::Error)]
pub enum H3Error {
    #[error(transparent)]
    Tunnel(#[from] TunnelError),
    #[error("expected the h3 ALPN")]
    WrongAlpn,
    #[error(transparent)]
    Connection(#[from] ConnectionError),
    #[error(transparent)]
    Stream(#[from] StreamError),
    #[error(transparent)]
    Request(#[from] http::Error),
    #[error("HTTP/3 driver stopped before receiving peer settings")]
    DriverStopped,
    #[error("the peer does not support extended CONNECT")]
    ConnectUnsupported,
    #[error("the peer refused the WebSocket with {0}")]
    Refused(StatusCode),
    #[error("the peer returned invalid WebSocket negotiation headers")]
    InvalidWebSocketResponse,
}

/// Dials `addr` with the HTTP/3 ALPN and attaches an HTTP/3 client.
///
/// # Errors
/// Returns an error if the tunnel cannot reach the peer or HTTP/3 setup fails.
pub async fn connect_h3(tunnel: &Tunnel, addr: impl Into<PeerAddr>) -> Result<H3Peer, H3Error> {
    H3Peer::attach(tunnel.connect(addr, ALPN).await?).await
}

impl H3Peer {
    /// Starts an HTTP/3 client on an established `h3` session.
    ///
    /// # Errors
    /// Returns an error if the session negotiated another ALPN or HTTP/3 setup fails.
    pub async fn attach(session: Session) -> Result<Self, H3Error> {
        if session.alpn() != ALPN {
            return Err(H3Error::WrongAlpn);
        }
        let (driver, requests) = h3::client::builder()
            .build::<_, _, Bytes>(iroh_h3::Connection::new(session.iroh_connection().clone()))
            .await?;
        let (settings, connect_support) = watch::channel(None);
        n0_future::task::spawn(drive(driver, settings));
        Ok(Self {
            session,
            requests,
            connect_support,
        })
    }

    /// Returns the authenticated peer's key.
    #[must_use]
    pub fn peer(&self) -> PeerId {
        self.session.peer()
    }

    /// Returns the current path and its round-trip time.
    #[must_use]
    pub fn path(&self) -> Option<Path> {
        self.session.path()
    }

    /// Subscribes to changes in the current path and its round-trip time.
    #[must_use]
    pub fn watch_path(&self) -> watch::Receiver<Option<Path>> {
        self.session.watch_path()
    }

    /// Sends a request to the peer's path and buffers its response body.
    ///
    /// # Errors
    /// Returns an error if the request or response fails.
    pub async fn request(&self, request: Request<Bytes>) -> Result<Response<Bytes>, H3Error> {
        let (mut parts, body) = request.into_parts();
        let path = parts.uri.path_and_query().map_or("/", http::uri::PathAndQuery::as_str);
        parts.uri = self.uri(path)?;
        let stream = self.requests.clone().send_request(Request::from_parts(parts, ())).await?;
        exchange(stream, body).await
    }

    /// Opens an RFC 9220 WebSocket at the given path, using headers from `head`.
    ///
    /// # Errors
    /// Returns an error if the request fails, the peer does not support extended CONNECT, or the peer refuses the upgrade.
    pub async fn websocket(&self, path: &str, head: Request<()>) -> Result<Socket, H3Error> {
        let (mut parts, ()) = head.into_parts();
        parts.method = Method::CONNECT;
        parts.uri = self.uri(path)?;
        parts.extensions.insert(Protocol::WEBSOCKET);
        socket::prepare_headers(&mut parts.headers);
        let offered: Vec<_> = parts.headers.get_all(SEC_WEBSOCKET_PROTOCOL).iter().cloned().collect();

        let support = self
            .connect_support
            .clone()
            .wait_for(Option::is_some)
            .await
            .map_err(|_| H3Error::DriverStopped)?
            .clone()
            .ok_or(H3Error::DriverStopped)??;
        if !support {
            return Err(H3Error::ConnectUnsupported);
        }

        let mut stream = self.requests.clone().send_request(Request::from_parts(parts, ())).await?;
        let response = final_response(&mut stream).await?;
        if !response.status().is_success() {
            return Err(H3Error::Refused(response.status()));
        }
        socket::validate_response(response.headers(), &offered)?;
        let (send, receive) = stream.split();
        Ok(socket::client(stream::bridge(send, receive, self.clone())).await)
    }

    fn uri(&self, path: &str) -> Result<Uri, http::Error> {
        Uri::builder()
            .scheme("https")
            .authority(self.peer().to_string())
            .path_and_query(path)
            .build()
    }
}

async fn drive(mut driver: h3::client::Connection<iroh_h3::Connection, Bytes>, settings: watch::Sender<Option<ConnectSupport>>) {
    let mut settings = Some(settings);
    let error = poll_fn(|cx| {
        let polled = driver.poll_close(cx);
        // h3 returns owned defaults until the server's SETTINGS arrive.
        if let Cow::Borrowed(peer) = driver.settings()
            && let Some(settings) = settings.take()
        {
            settings.send_replace(Some(Ok(peer.enable_extended_connect())));
        }
        polled
    })
    .await;
    if let Some(settings) = settings {
        settings.send_replace(Some(Err(error)));
    }
}

async fn exchange(stream: RequestStream<iroh_h3::BidiStream<Bytes>, Bytes>, body: Bytes) -> Result<Response<Bytes>, H3Error> {
    let (mut send, mut receive) = stream.split();
    let upload = async {
        if !body.is_empty() {
            send.send_data(body).await?;
        }
        send.finish().await
    };
    let download = async {
        let head = final_response(&mut receive).await?;
        read_body(&mut receive, head).await
    };
    tokio::pin!(download);
    tokio::select! {
        upload_result = upload => {
            // A peer can stop reading as soon as it sends an early response.
            let response = download.await;
            match (response, upload_result) {
                (Err(H3Error::Stream(_)), Err(error)) => Err(error.into()),
                (response, _) => response,
            }
        }
        response = &mut download => {
            send.stop_stream(Code::H3_REQUEST_CANCELLED);
            response
        }
    }
}

async fn final_response<T: h3::quic::RecvStream>(stream: &mut RequestStream<T, Bytes>) -> Result<Response<()>, StreamError> {
    loop {
        let response = stream.recv_response().await?;
        if !response.status().is_informational() || response.status() == StatusCode::SWITCHING_PROTOCOLS {
            return Ok(response);
        }
    }
}

async fn read_body<T: h3::quic::RecvStream>(stream: &mut RequestStream<T, Bytes>, head: Response<()>) -> Result<Response<Bytes>, H3Error> {
    let mut body = BytesMut::new();
    while let Some(data) = stream.recv_data().await? {
        body.put(data);
    }
    // Drain the trailer section and finish receiving the HTTP message.
    stream.recv_trailers().await?;
    Ok(head.map(|()| body.freeze()))
}
