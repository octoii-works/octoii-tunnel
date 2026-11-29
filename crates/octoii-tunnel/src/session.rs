//! Multiplexed QUIC streams, datagrams, and path information.

use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt as _;
use net::endpoint::{Connection, ConnectionError, VarInt};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::watch;

use crate::{PathMetrics, PeerId};

/// A session's selected path and its current round-trip estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Path {
    pub via: Via,
    pub rtt: Duration,
}

/// How packets reach the peer on the selected path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Direct,
    Ice,
    Relay,
    /// A registered packet transport, identified by its custom address type.
    Custom(u64),
}

impl Via {
    pub(crate) fn from_transport(addr: &net::TransportAddr) -> Self {
        match addr {
            net::TransportAddr::Ip(_) => Self::Direct,
            net::TransportAddr::Relay(_) => Self::Relay,
            net::TransportAddr::Custom(addr) => Self::from_custom(addr.id()),
            _ => unreachable!("unknown backend transport"),
        }
    }

    pub(crate) fn from_custom(id: u64) -> Self {
        if id == crate::ice::TRANSPORT { Self::Ice } else { Self::Custom(id) }
    }
}

/// Local QUIC send scheduling priority. Higher priorities go first when streams can send.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum StreamPriority {
    Urgent,
    #[default]
    Interactive,
    Bulk,
}

type Source = Box<dyn std::error::Error + Send + Sync>;

/// An error opening, using, or closing a session or stream.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("peer closed the session ({code})")]
    ApplicationClosed { code: u64, reason: Bytes },
    #[error("connection failed: {0}")]
    Connection(#[source] Source),
    #[error("stream failed: {0}")]
    Stream(#[source] Source),
    #[error("datagram failed: {0}")]
    Datagram(#[source] Source),
}

impl SessionError {
    fn connection(error: ConnectionError) -> Self {
        match error {
            ConnectionError::ApplicationClosed(close) => Self::ApplicationClosed {
                code: close.error_code.into_inner(),
                reason: close.reason,
            },
            _ => Self::Connection(Box::new(error)),
        }
    }

    fn stream(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Stream(Box::new(error))
    }
}

/// An authenticated QUIC session for a single ALPN.
#[derive(Debug, Clone)]
pub struct Session {
    pub(crate) connection: Connection,
    path_watch: Arc<OnceLock<watch::Receiver<Option<Path>>>>,
}

impl Session {
    pub(crate) fn new(connection: Connection) -> Self {
        Self {
            connection,
            path_watch: Arc::new(OnceLock::new()),
        }
    }

    #[must_use]
    pub fn peer(&self) -> PeerId {
        PeerId::from_iroh(self.connection.remote_id())
    }

    #[must_use]
    pub fn alpn(&self) -> &[u8] {
        self.connection.alpn()
    }

    #[must_use]
    pub fn path(&self) -> Option<Path> {
        selected_path(&self.connection)
    }

    /// Takes a metrics snapshot of the open paths.
    #[must_use]
    pub fn path_metrics(&self) -> Vec<PathMetrics> {
        self.connection
            .paths()
            .iter()
            .map(|path| {
                let remote = path.remote_addr();
                let remote_socket = match remote {
                    net::TransportAddr::Ip(addr) => Some(*addr),
                    _ => None,
                };
                let local_ip = match path.local_addr() {
                    net::endpoint::LocalTransportAddr::Ip(ip) => *ip,
                    _ => None,
                };
                PathMetrics::from_stats(
                    Via::from_transport(remote),
                    path.is_selected(),
                    local_ip,
                    remote_socket,
                    &path.stats(),
                )
            })
            .collect()
    }

    /// Subscribes to the selected path and its RTT. Path changes are event-driven and RTT is sampled periodically.
    #[must_use]
    pub fn watch_path(&self) -> watch::Receiver<Option<Path>> {
        self.path_watch.get_or_init(|| watch_selected_path(&self.connection)).clone()
    }

    /// Opens a bidirectional stream. The peer can accept it once data or a FIN is sent.
    ///
    /// # Errors
    /// Returns an error if the session is closed.
    pub async fn open_bi(&self) -> Result<(SendStream, RecvStream), SessionError> {
        let (send, recv) = self.connection.open_bi().await.map_err(SessionError::connection)?;
        Ok((SendStream(send), RecvStream(recv)))
    }

    /// Opens a bidirectional stream and prioritizes its local send half.
    ///
    /// # Errors
    /// Returns an error if the stream cannot be opened or configured.
    pub async fn open_bi_with_priority(&self, priority: StreamPriority) -> Result<(SendStream, RecvStream), SessionError> {
        let (send, recv) = self.open_bi().await?;
        send.set_priority(priority)?;
        Ok((send, recv))
    }

    /// Accepts the next incoming bidirectional stream.
    ///
    /// # Errors
    /// Returns an error if the session is closed.
    pub async fn accept_bi(&self) -> Result<(SendStream, RecvStream), SessionError> {
        let (send, recv) = self.connection.accept_bi().await.map_err(SessionError::connection)?;
        Ok((SendStream(send), RecvStream(recv)))
    }

    /// Opens a unidirectional send stream.
    ///
    /// # Errors
    /// Returns an error if the session is closed.
    pub async fn open_uni(&self) -> Result<SendStream, SessionError> {
        self.connection.open_uni().await.map(SendStream).map_err(SessionError::connection)
    }

    /// Opens a unidirectional stream with the given send priority.
    ///
    /// # Errors
    /// Returns an error if the stream cannot be opened or configured.
    pub async fn open_uni_with_priority(&self, priority: StreamPriority) -> Result<SendStream, SessionError> {
        let send = self.open_uni().await?;
        send.set_priority(priority)?;
        Ok(send)
    }

    /// Accepts the next incoming unidirectional stream.
    ///
    /// # Errors
    /// Returns an error if the session is closed.
    pub async fn accept_uni(&self) -> Result<RecvStream, SessionError> {
        self.connection.accept_uni().await.map(RecvStream).map_err(SessionError::connection)
    }

    /// Queues a QUIC datagram for transmission without retransmission.
    ///
    /// # Errors
    /// Returns an error if it cannot be queued, for example if it is too large for the path.
    pub fn send_datagram(&self, data: Bytes) -> Result<(), SessionError> {
        self.connection
            .send_datagram(data)
            .map_err(|error| SessionError::Datagram(Box::new(error)))
    }

    /// Receives the next datagram.
    ///
    /// # Errors
    /// Returns an error if the session is closed.
    pub async fn recv_datagram(&self) -> Result<Bytes, SessionError> {
        self.connection.read_datagram().await.map_err(SessionError::connection)
    }

    /// Closes the connection and all its streams.
    pub fn close(&self, code: u32, reason: &[u8]) {
        self.connection.close(VarInt::from_u32(code), reason);
    }

    /// Waits for the session to close and returns its close reason.
    pub async fn closed(&self) -> SessionError {
        SessionError::connection(self.connection.closed().await)
    }

    /// Access for the HTTP/3 adapter's QUIC driver.
    #[cfg(feature = "h3-transport")]
    #[doc(hidden)]
    #[must_use]
    pub fn iroh_connection(&self) -> &Connection {
        &self.connection
    }
}

pub(crate) fn selected_path(connection: &Connection) -> Option<Path> {
    if connection.close_reason().is_some() {
        return None;
    }
    let paths = connection.paths();
    let selected = paths.iter().find(net::endpoint::Path::is_selected)?;
    let via = Via::from_transport(selected.remote_addr());
    Some(Path { via, rtt: selected.rtt() })
}

fn watch_selected_path(connection: &Connection) -> watch::Receiver<Option<Path>> {
    let mut events = connection.path_events();
    let weak = connection.weak_handle();
    let (publish, watch) = watch::channel(selected_path(connection));
    n0_future::task::spawn(async move {
        loop {
            tokio::select! {
                () = publish.closed() => return,
                event = events.next() => {
                    if event.is_none() {
                        publish.send_replace(None);
                        return;
                    }
                }
                () = n0_future::time::sleep(Duration::from_millis(100)) => {}
            }
            let path = weak.upgrade().as_ref().and_then(selected_path);
            publish.send_if_modified(|previous| std::mem::replace(previous, path) != path);
        }
    });
    watch
}

/// The writing half of a QUIC stream.
#[derive(Debug)]
pub struct SendStream(net::endpoint::SendStream);

impl SendStream {
    /// Sets local send priority. Set it before writing to prioritize the first bytes.
    /// Priority shares the connection's flow-control and congestion budgets.
    ///
    /// # Errors
    /// Returns an error if the send stream is closed.
    pub fn set_priority(&self, priority: StreamPriority) -> Result<(), SessionError> {
        let priority = match priority {
            StreamPriority::Urgent => 1,
            StreamPriority::Interactive => 0,
            StreamPriority::Bulk => -1,
        };
        self.0.set_priority(priority).map_err(SessionError::stream)
    }

    pub(crate) async fn write_chunks(&mut self, chunks: &mut [Bytes]) -> Result<(), SessionError> {
        self.0.write_all_chunks(chunks).await.map_err(SessionError::stream)
    }

    /// Sends the entire byte slice.
    ///
    /// # Errors
    /// Returns an error if the stream cannot be written.
    pub async fn write_all(&mut self, data: &[u8]) -> Result<(), SessionError> {
        self.0.write_all(data).await.map_err(SessionError::stream)
    }

    /// Sends a reference-counted byte buffer without copying its data.
    ///
    /// # Errors
    /// Returns an error if the stream cannot be written.
    pub async fn write_chunk(&mut self, data: Bytes) -> Result<(), SessionError> {
        self.0.write_chunk(data).await.map_err(SessionError::stream)
    }

    /// Sends FIN after queued data. The receive half remains open.
    ///
    /// # Errors
    /// Returns an error if the stream cannot be finished.
    pub fn finish(&mut self) -> Result<(), SessionError> {
        self.0.finish().map_err(SessionError::stream)
    }

    /// Abandons unsent data and stops this half of the stream.
    ///
    /// # Errors
    /// Returns an error if the stream is already closed.
    pub fn reset(&mut self, code: u32) -> Result<(), SessionError> {
        self.0.reset(VarInt::from_u32(code)).map_err(SessionError::stream)
    }
}

impl AsyncWrite for SendStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<std::io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.0), cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.0), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.0), cx)
    }
}

/// The reading half of a QUIC stream.
#[derive(Debug)]
pub struct RecvStream(net::endpoint::RecvStream);

impl RecvStream {
    /// Reads the next chunk in order, without copying its data. Returns None at FIN.
    ///
    /// # Errors
    /// Returns an error if the stream is reset or the session is closed.
    pub async fn read_chunk(&mut self, max: usize) -> Result<Option<Bytes>, SessionError> {
        self.0.read_chunk(max).await.map_err(SessionError::stream)
    }

    /// Collects the rest of the stream up to the given byte limit.
    ///
    /// # Errors
    /// Returns an error if more than the limit arrives or the stream cannot be read.
    pub async fn read_to_end(&mut self, limit: usize) -> Result<Vec<u8>, SessionError> {
        self.0.read_to_end(limit).await.map_err(SessionError::stream)
    }

    /// Discards incoming bytes and asks the peer to stop sending on this stream.
    ///
    /// # Errors
    /// Returns an error if the stream is already closed.
    pub fn stop(&mut self, code: u32) -> Result<(), SessionError> {
        self.0.stop(VarInt::from_u32(code)).map_err(SessionError::stream)
    }
}

impl AsyncRead for RecvStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.0), cx, buf)
    }
}
