//! Forward named TCP services over an octoii-tunnel session.
//!
//! Each bidirectional stream starts with a one-byte length followed by a service name of 1 to 128 UTF-8 bytes.
//! The server replies with one byte: 0 for success, 1 for an unknown service, or 2 if the local connection failed.
//! After success, the stream carries the TCP bytes in both directions until each side finishes writing.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use octoii_tunnel::{RecvStream, SendStream, Session, SessionError};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};

#[cfg(not(target_family = "wasm"))]
mod native;
#[cfg(not(target_family = "wasm"))]
pub use native::{LocalPortForwarder, TargetLookup, TcpForwardHandler};

pub const ALPN: &[u8] = b"octoii-tunnel/tcp/v1";

const MAX_SERVICE_NAME_LEN: u8 = 128;
const STATUS_OK: u8 = 0;
const STATUS_UNKNOWN_SERVICE: u8 = 1;
const STATUS_CONNECT_FAILED: u8 = 2;

#[derive(Debug, thiserror::Error)]
pub enum TcpTunnelError {
    #[error("the session did not negotiate the TCP tunnel ALPN")]
    WrongAlpn,
    #[error("the service name must be between 1 and 128 UTF-8 bytes")]
    InvalidServiceName,
    #[error("the peer does not offer the requested TCP service")]
    UnknownService,
    #[error("the peer could not connect to the requested TCP service")]
    ConnectFailed,
    #[error("unexpected TCP tunnel response status {0}")]
    InvalidStatus(u8),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug)]
pub struct TcpClient;

impl TcpClient {
    /// Open a byte stream to a service offered by the peer.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid name or ALPN, a rejected service, or a failed stream handshake.
    pub async fn open(session: &Session, service: &str) -> Result<TcpStreamBridge, TcpTunnelError> {
        check_alpn(session)?;
        let length = service_name_len(service)?;
        let (mut send, mut recv) = session.open_bi().await?;
        send.write_u8(length).await?;
        send.write_all(service.as_bytes()).await?;

        match recv.read_u8().await? {
            STATUS_OK => Ok(TcpStreamBridge::new(send, recv)),
            STATUS_UNKNOWN_SERVICE => Err(TcpTunnelError::UnknownService),
            STATUS_CONNECT_FAILED => Err(TcpTunnelError::ConnectFailed),
            status => Err(TcpTunnelError::InvalidStatus(status)),
        }
    }
}

fn check_alpn(session: &Session) -> Result<(), TcpTunnelError> {
    if session.alpn() != ALPN {
        return Err(TcpTunnelError::WrongAlpn);
    }
    Ok(())
}

fn service_name_len(service: &str) -> Result<u8, TcpTunnelError> {
    match u8::try_from(service.len()) {
        Ok(length @ 1..=MAX_SERVICE_NAME_LEN) => Ok(length),
        _ => Err(TcpTunnelError::InvalidServiceName),
    }
}

/// A bidirectional byte stream. Shutting down its writer leaves its reader open.
#[derive(Debug)]
pub struct TcpStreamBridge {
    send: SendStream,
    recv: RecvStream,
}

impl TcpStreamBridge {
    fn new(send: SendStream, recv: RecvStream) -> Self {
        Self { send, recv }
    }
}

impl AsyncRead for TcpStreamBridge {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().recv).poll_read(cx, buf)
    }
}

impl AsyncWrite for TcpStreamBridge {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().send).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().send).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().send).poll_shutdown(cx)
    }
}
