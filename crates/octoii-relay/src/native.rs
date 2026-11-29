//! Self-hosted relay for plain HTTP or a TLS-terminating reverse proxy.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::extract::{ConnectInfo, State};
use axum::http::header::{ACCESS_CONTROL_ALLOW_ORIGIN, AUTHORIZATION, HOST};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use bytes::Bytes;
use subtle::ConstantTimeEq as _;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::protocol::{self, AdmissionPolicy, Challenge, PeerId, Route};

const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
const SEND_QUEUE: usize = 64;

/// Records relay protocol bytes accepted into a recipient's send queue.
pub trait TrafficMeter: fmt::Debug + Send + Sync + 'static {
    fn record_forward(&self, home: &str, from: PeerId, to: PeerId, bytes: usize);
}

/// Admission, accounting, and diagnostics settings for a native relay.
#[derive(Default)]
pub struct Config {
    pub admission: AdmissionPolicy,
    pub traffic_meter: Option<Arc<dyn TrafficMeter>>,
    /// A Bearer token required for `/peers` when configured. Otherwise only loopback callers can list peers.
    /// Set this when a local reverse proxy forwards the diagnostics route.
    pub admin_token: Option<String>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config").field("admission", &self.admission).finish_non_exhaustive()
    }
}

/// Run a relay on an already-bound listener. Close its active connections and wait for them once `shutdown` resolves.
///
/// # Errors
/// Returns errors from the HTTP server.
pub async fn serve(listener: TcpListener, config: Config, shutdown: impl Future<Output = ()> + Send + 'static) -> io::Result<()> {
    let relay = Arc::new(Relay {
        config,
        clients: Mutex::default(),
        shutdown: CancellationToken::new(),
        sockets: TaskTracker::new(),
    });
    let app = Router::new()
        .route(protocol::RELAY_PATH, get(websocket))
        .route(protocol::PROBE_PATH, get(|| async { ([(ACCESS_CONTROL_ALLOW_ORIGIN, "*")], "") }))
        .route(protocol::PORTAL_PATH, get(|| async { StatusCode::NO_CONTENT }))
        .route(protocol::PEERS_PATH, get(peers))
        .with_state(relay.clone());
    let stop = relay.shutdown.clone();
    let result = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async move {
            shutdown.await;
            stop.cancel();
        })
        .await;
    relay.shutdown.cancel();
    relay.sockets.close();
    relay.sockets.wait().await;
    result
}

struct Relay {
    config: Config,
    clients: Mutex<HashMap<String, HashMap<PeerId, Client>>>,
    shutdown: CancellationToken,
    sockets: TaskTracker,
}

struct Client {
    sender: mpsc::Sender<Bytes>,
    displaced: CancellationToken,
}

struct Registration<'a> {
    relay: &'a Relay,
    home: &'a str,
    peer: PeerId,
    sender: mpsc::Sender<Bytes>,
}

impl Relay {
    fn register<'a>(&'a self, home: &'a str, peer: PeerId, client: Client) -> Registration<'a> {
        let sender = client.sender.clone();
        let mut homes = self.clients.lock().expect("relay clients mutex");
        let clients = homes.entry(home.to_owned()).or_default();
        if let Some(previous) = clients.insert(peer, client) {
            previous.displaced.cancel();
        }
        Registration {
            relay: self,
            home,
            peer,
            sender,
        }
    }
}

impl Registration<'_> {
    fn forward(&self, to: &PeerId, frame: Bytes) -> Option<Bytes> {
        let homes = self.relay.clients.lock().expect("relay clients mutex");
        let peers = homes.get(self.home)?;
        let current = peers.get(&self.peer)?;
        if !current.sender.same_channel(&self.sender) {
            return None;
        }
        if let Some(target) = peers.get(to) {
            // UDP datagrams may be dropped when a recipient's send queue fills.
            let bytes = frame.len();
            let queued = target.sender.try_send(frame).is_ok();
            drop(homes);
            if queued && let Some(meter) = &self.relay.config.traffic_meter {
                meter.record_forward(self.home, self.peer, *to, bytes);
            }
            None
        } else {
            Some(protocol::gone(to))
        }
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut homes = self.relay.clients.lock().expect("relay clients mutex");
        let Some(peers) = homes.get_mut(self.home) else {
            return;
        };
        if peers
            .get(&self.peer)
            .is_some_and(|current| current.sender.same_channel(&self.sender))
        {
            peers.remove(&self.peer);
            if peers.is_empty() {
                homes.remove(self.home);
            }
        }
    }
}

fn home_name(uri: &Uri, headers: &HeaderMap) -> Option<String> {
    let authority = uri
        .authority()
        .cloned()
        .or_else(|| headers.get(HOST)?.to_str().ok()?.parse::<Authority>().ok())?;
    Some(url::Host::parse(authority.host()).ok()?.to_string())
}

async fn websocket(State(relay): State<Arc<Relay>>, uri: Uri, headers: HeaderMap, upgrade: WebSocketUpgrade) -> Response {
    let Some(home) = home_name(&uri, &headers) else {
        return (StatusCode::BAD_REQUEST, "missing or invalid relay hostname").into_response();
    };
    let upgrade = upgrade
        .protocols(protocol::PROTOCOLS)
        .max_frame_size(protocol::FRAME_BYTES_MAX)
        .max_message_size(protocol::FRAME_BYTES_MAX);
    let Some(version) = upgrade.selected_protocol().and_then(|value| value.to_str().ok()).map(str::to_owned) else {
        return (StatusCode::BAD_REQUEST, "unsupported relay WebSocket protocol").into_response();
    };
    let authorization = headers.get_all(AUTHORIZATION).iter().filter_map(|value| value.to_str().ok());
    let token = protocol::admission_token(authorization, uri.query().unwrap_or_default());
    let task = relay.sockets.token();
    upgrade.on_upgrade(move |socket| async move {
        let _task = task;
        client(socket, &relay, &home, &version, token.as_deref()).await;
    })
}

async fn authenticate(socket: &mut WebSocket, relay: &Relay, home: &str, token: Option<&str>) -> Option<PeerId> {
    let challenge = Challenge::new();
    socket.send(Message::Binary(challenge.frame())).await.ok()?;
    let answer = loop {
        match socket.recv().await?.ok()? {
            Message::Binary(answer) => break answer,
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Close(_) | Message::Text(_) => return None,
        }
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    match challenge.authenticate(&answer, &relay.config.admission, home, token, now) {
        Ok(peer) => Some(peer),
        Err(error) => {
            let _ = socket.send(Message::Binary(protocol::denied(&error.to_string()))).await;
            close(socket, close_code::POLICY, "authentication denied").await;
            None
        }
    }
}

async fn client(mut socket: WebSocket, relay: &Relay, home: &str, version: &str, token: Option<&str>) {
    let peer = tokio::select! {
        biased;
        () = relay.shutdown.cancelled() => {
            close(&mut socket, close_code::AWAY, "relay shutting down").await;
            return;
        }
        result = timeout(AUTH_TIMEOUT, authenticate(&mut socket, relay, home, token)) => match result {
            Ok(Some(peer)) => peer,
            _ => return,
        }
    };
    let (sender, receiver) = mpsc::channel(SEND_QUEUE);
    let displaced = CancellationToken::new();
    let registration = relay.register(
        home,
        peer,
        Client {
            sender,
            displaced: displaced.clone(),
        },
    );
    tokio::select! {
        biased;
        () = relay.shutdown.cancelled() => {
            drop(registration);
            close(&mut socket, close_code::AWAY, "relay shutting down").await;
        }
        () = displaced.cancelled() => {
            drop(registration);
            let _ = timeout(CLOSE_TIMEOUT, async {
                if let Some(frame) = protocol::displaced(version) {
                    let _ = socket.send(Message::Binary(frame)).await;
                }
                close(&mut socket, close_code::NORMAL, "peer reconnected").await;
            }).await;
        }
        () = carry(&mut socket, &registration, receiver) => {}
    }
}

async fn carry(socket: &mut WebSocket, registration: &Registration<'_>, mut receiver: mpsc::Receiver<Bytes>) {
    if socket.send(Message::Binary(protocol::confirmed())).await.is_err() {
        return;
    }
    loop {
        let reply = tokio::select! {
            frame = receiver.recv() => frame,
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Binary(frame))) => match protocol::route(&registration.peer, &frame) {
                    Ok(Route::Forward { to, frame }) => registration.forward(&to, frame),
                    Ok(Route::Answer(frame)) => Some(frame),
                    Err(_) => None,
                },
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => None,
            },
        };
        if let Some(frame) = reply
            && socket.send(Message::Binary(frame)).await.is_err()
        {
            return;
        }
    }
}

async fn close(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let _ = timeout(
        CLOSE_TIMEOUT,
        socket.send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        }))),
    )
    .await;
}

async fn peers(State(relay): State<Arc<Relay>>, ConnectInfo(caller): ConnectInfo<SocketAddr>, uri: Uri, headers: HeaderMap) -> Response {
    let authorized = match &relay.config.admin_token {
        Some(expected) => {
            !expected.is_empty()
                && headers
                    .get_all(AUTHORIZATION)
                    .iter()
                    .filter_map(|header| header.to_str().ok())
                    .filter_map(protocol::bearer_token)
                    .any(|token| bool::from(expected.as_bytes().ct_eq(token.as_bytes())))
        }
        None => caller.ip().to_canonical().is_loopback(),
    };
    if !authorized {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(home) = home_name(&uri, &headers) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let homes = relay.clients.lock().expect("relay clients mutex");
    let mut peers: Vec<_> = homes
        .get(&home)
        .into_iter()
        .flat_map(|peers| peers.keys().map(ToString::to_string))
        .collect();
    peers.sort_unstable();
    Json(peers).into_response()
}
