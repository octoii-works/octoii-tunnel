use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::{Buf, Bytes};
use h3::error::StreamError;
use h3::quic::{RecvStream, SendStream};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream, ReadBuf};
use tokio::sync::oneshot;

const PIPE_BYTES: usize = 64 * 1024;

/// The bidirectional byte stream of a successful extended CONNECT.
#[derive(Debug)]
pub struct Stream {
    pipe: DuplexStream,
    _on_drop: oneshot::Sender<()>,
}

impl AsyncRead for Stream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buffer: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_read(cx, buffer)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.pipe).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_shutdown(cx)
    }
}

pub(crate) trait Sending: Send + 'static {
    fn send(&mut self, bytes: Bytes) -> impl Future<Output = Result<(), StreamError>> + Send;
    fn finish(&mut self) -> impl Future<Output = Result<(), StreamError>> + Send;
}

pub(crate) trait Receiving: Send + 'static {
    fn receive(&mut self) -> impl Future<Output = Result<Option<Bytes>, StreamError>> + Send;
}

impl<S: SendStream<Bytes> + Send + 'static> Sending for h3::server::RequestStream<S, Bytes> {
    fn send(&mut self, bytes: Bytes) -> impl Future<Output = Result<(), StreamError>> + Send {
        self.send_data(bytes)
    }

    fn finish(&mut self) -> impl Future<Output = Result<(), StreamError>> + Send {
        h3::server::RequestStream::finish(self)
    }
}

impl<S: RecvStream + Send + 'static> Receiving for h3::server::RequestStream<S, Bytes> {
    async fn receive(&mut self) -> Result<Option<Bytes>, StreamError> {
        Ok(self.recv_data().await?.map(|mut data| data.copy_to_bytes(data.remaining())))
    }
}

impl<S: SendStream<Bytes> + Send + 'static> Sending for h3::client::RequestStream<S, Bytes> {
    fn send(&mut self, bytes: Bytes) -> impl Future<Output = Result<(), StreamError>> + Send {
        self.send_data(bytes)
    }

    fn finish(&mut self) -> impl Future<Output = Result<(), StreamError>> + Send {
        h3::client::RequestStream::finish(self)
    }
}

impl<S: RecvStream + Send + 'static> Receiving for h3::client::RequestStream<S, Bytes> {
    async fn receive(&mut self) -> Result<Option<Bytes>, StreamError> {
        Ok(self.recv_data().await?.map(|mut data| data.copy_to_bytes(data.remaining())))
    }
}

pub(crate) fn bridge(send: impl Sending, receive: impl Receiving, keep_alive: impl Send + 'static) -> Stream {
    let (pipe, transport) = tokio::io::duplex(PIPE_BYTES);
    let (read, write) = tokio::io::split(transport);
    let (on_drop, dropped) = oneshot::channel();
    n0_future::task::spawn(async move {
        let _keep_alive = keep_alive;
        let upload = upload(send, read);
        let download = async {
            // After the socket is dropped, queued writes still drain before sending FIN.
            tokio::select! {
                _ = dropped => Ok(()),
                result = download(receive, write) => result,
            }
        };
        let _ = tokio::try_join!(upload, download);
    });
    Stream { pipe, _on_drop: on_drop }
}

async fn upload(mut send: impl Sending, mut read: impl AsyncRead + Unpin) -> io::Result<()> {
    let mut buffer = vec![0; PIPE_BYTES];
    loop {
        let length = read.read(&mut buffer).await?;
        if length == 0 {
            return send.finish().await.map_err(io::Error::other);
        }
        send.send(Bytes::copy_from_slice(&buffer[..length]))
            .await
            .map_err(io::Error::other)?;
    }
}

async fn download(mut receive: impl Receiving, mut write: impl AsyncWrite + Unpin) -> io::Result<()> {
    while let Some(bytes) = receive.receive().await.map_err(io::Error::other)? {
        if write.write_all(&bytes).await.is_err() {
            // The application closed its read side. Let the upload finish independently.
            return Ok(());
        }
    }
    write.shutdown().await
}
