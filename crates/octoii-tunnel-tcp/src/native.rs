use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use octoii_tunnel::{ProtocolHandler, RecvStream, SendStream, Session};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::{JoinHandle, JoinSet};

use crate::{
    MAX_SERVICE_NAME_LEN, STATUS_CONNECT_FAILED, STATUS_OK, STATUS_UNKNOWN_SERVICE, TcpClient, TcpStreamBridge, TcpTunnelError, check_alpn,
    service_name_len,
};

const INVALID_REQUEST_CODE: u32 = 1;

/// Resolve a service against local configuration. Returning `None` denies the request.
pub trait TargetLookup: Send + Sync + 'static {
    fn lookup(&self, service: &str) -> Option<SocketAddr>;
}

impl TargetLookup for BTreeMap<String, SocketAddr> {
    fn lookup(&self, service: &str) -> Option<SocketAddr> {
        self.get(service).copied()
    }
}

/// Serves an explicit allowlist of TCP targets over the TCP tunnel ALPN.
pub struct TcpForwardHandler {
    targets: Arc<dyn TargetLookup>,
}

impl fmt::Debug for TcpForwardHandler {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("TcpForwardHandler").finish_non_exhaustive()
    }
}

impl TcpForwardHandler {
    #[must_use]
    pub fn new(targets: BTreeMap<String, SocketAddr>) -> Self {
        Self::with_lookup(targets)
    }

    /// Use a dynamic allowlist backed by local configuration.
    #[must_use]
    pub fn with_lookup(targets: impl TargetLookup) -> Self {
        Self {
            targets: Arc::new(targets),
        }
    }
}

impl ProtocolHandler for TcpForwardHandler {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        let targets = Arc::clone(&self.targets);
        Box::pin(async move {
            let mut streams = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = session.accept_bi() => {
                        let Ok((send, recv)) = accepted else { break };
                        let targets = Arc::clone(&targets);
                        streams.spawn(forward_incoming(send, recv, targets));
                    }
                    completed = streams.join_next(), if !streams.is_empty() => report_completion(completed),
                }
            }
        })
    }
}

async fn forward_incoming(mut send: SendStream, mut recv: RecvStream, targets: Arc<dyn TargetLookup>) -> io::Result<()> {
    let mut name = [0; MAX_SERVICE_NAME_LEN as usize];
    let service = match read_service(&mut recv, &mut name).await {
        Ok(service) => service,
        Err(error) => {
            let _ = send.reset(INVALID_REQUEST_CODE);
            let _ = recv.stop(INVALID_REQUEST_CODE);
            return Err(error);
        }
    };
    let Some(target) = targets.lookup(service) else {
        return reject(&mut send, STATUS_UNKNOWN_SERVICE).await;
    };
    let mut socket = match TcpStream::connect(target).await {
        Ok(socket) => socket,
        Err(error) => {
            reject(&mut send, STATUS_CONNECT_FAILED).await?;
            return Err(error);
        }
    };

    send.write_u8(STATUS_OK).await?;
    let mut bridge = TcpStreamBridge::new(send, recv);
    copy_bidirectional(&mut bridge, &mut socket).await?;
    Ok(())
}

async fn read_service<'a>(recv: &mut RecvStream, buf: &'a mut [u8; MAX_SERVICE_NAME_LEN as usize]) -> io::Result<&'a str> {
    let length = recv.read_u8().await?;
    if !(1..=MAX_SERVICE_NAME_LEN).contains(&length) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid TCP service name length"));
    }
    let name = &mut buf[..usize::from(length)];
    recv.read_exact(name).await?;
    str::from_utf8(name).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

async fn reject(send: &mut SendStream, status: u8) -> io::Result<()> {
    send.write_u8(status).await?;
    send.shutdown().await
}

/// Listens locally and opens a TCP tunnel stream for each accepted connection.
/// Dropping the forwarder stops accepting new connections and lets accepted connections finish.
#[derive(Debug)]
pub struct LocalPortForwarder {
    addr: SocketAddr,
    stop: oneshot::Sender<()>,
    task: JoinHandle<io::Result<()>>,
}

impl LocalPortForwarder {
    /// Start forwarding connections to `service` until shut down.
    ///
    /// # Errors
    ///
    /// Returns an error if the listener fails to bind or the name or session is invalid.
    pub async fn bind(listen: SocketAddr, session: Session, service: String) -> Result<Self, TcpTunnelError> {
        check_alpn(&session)?;
        service_name_len(&service)?;
        let listener = TcpListener::bind(listen).await?;
        let addr = listener.local_addr()?;
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(forward_local(listener, session, Arc::from(service), stopped));
        Ok(Self { addr, stop, task })
    }

    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stop accepting new connections and wait until accepted connections finish forwarding.
    ///
    /// # Errors
    ///
    /// Returns an error if the listener or its task failed.
    pub async fn shutdown(self) -> io::Result<()> {
        let _ = self.stop.send(());
        self.task.await.map_err(io::Error::other)?
    }
}

async fn forward_local(listener: TcpListener, session: Session, service: Arc<str>, mut stopped: oneshot::Receiver<()>) -> io::Result<()> {
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = &mut stopped => break,
            completed = streams.join_next(), if !streams.is_empty() => report_completion(completed),
            accepted = listener.accept() => {
                let (mut socket, _) = accepted?;
                let session = session.clone();
                let service = Arc::clone(&service);
                streams.spawn(async move {
                    let mut bridge = TcpClient::open(&session, &service).await.map_err(io::Error::other)?;
                    copy_bidirectional(&mut socket, &mut bridge).await?;
                    Ok(())
                });
            }
        }
    }

    drop(listener);
    while let Some(completed) = streams.join_next().await {
        report_completion(Some(completed));
    }
    Ok(())
}

fn report_completion(completed: Option<Result<io::Result<()>, tokio::task::JoinError>>) {
    match completed {
        Some(Ok(Err(error))) => tracing::debug!(%error, "TCP forwarding failed"),
        Some(Err(error)) => tracing::warn!(%error, "TCP forwarding task failed"),
        _ => {}
    }
}
