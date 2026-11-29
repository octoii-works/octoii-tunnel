//! The endpoint, its incoming ALPNs, and the sessions registered for each peer.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use net::endpoint::{Closed, Connection, ConnectionError, Incoming, WeakConnectionHandle, presets};
use net::tls::CaTlsConfig;
use net::{Endpoint, RelayMode};
use rustls_pki_types::CertificateDer;

use crate::ice::{Ice, Negotiation, SIGNAL_CLOSED, Side};
use crate::router::validate_alpn;
use crate::session::selected_path;
use crate::spi::Scheduler;
use crate::{AuthDecision, ICE_ALPN, Keypair, Path, PeerAddr, PeerId, REVOKED_CODE, RelayEndpoint, Router, Session, UNAUTHORIZED_CODE};
use crate::{MultipathPolicy, PacketIo, PathScheduler, RelayDirectory, RelayRouter, TrafficMeter, TrafficTotals, TransportTuning};

/// The default STUN server for ICE candidate discovery.
pub const STUN_SERVER: &str = "stun.cloudflare.com:3478";

const REVOKED: &[u8] = b"peer disconnected";

/// A shared endpoint for direct, relay, and ICE sessions.
#[derive(Debug, Clone)]
pub struct Tunnel(Arc<Bound>);

#[derive(Debug)]
struct Bound {
    endpoint: Endpoint,
    ice: Option<Ice>,
    relay_router: Option<Arc<dyn RelayRouter>>,
    traffic_meter: Option<Arc<dyn TrafficMeter>>,
    peers: Mutex<Peers>,
    serving: tokio::sync::Mutex<()>,
}

type Peers = HashMap<PeerId, HashMap<usize, Tracked>>;

#[derive(Debug)]
struct Tracked {
    connection: WeakConnectionHandle,
    kind: SessionKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionKind {
    Application,
    Signaling,
}

/// An error binding the endpoint or dialing a peer.
#[derive(Debug, thiserror::Error)]
pub enum TunnelError {
    #[error(transparent)]
    InvalidPeerKey(#[from] crate::KeyError),
    #[error("could not discover home relays: {0}")]
    RelayDiscovery(#[source] std::io::Error),
    #[error("could not bind the endpoint: {0}")]
    Bind(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("could not connect to the peer: {0}")]
    Connect(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("ALPN must be 1 to 255 bytes")]
    InvalidAlpn,
    #[error("the ICE signaling ALPN is reserved")]
    ReservedAlpn,
}

/// Configuration for a tunnel that has yet to bind.
#[derive(Debug)]
pub struct Builder {
    key: Keypair,
    relays: RelaySource,
    relay_router: Option<Arc<dyn RelayRouter>>,
    path_scheduler: Arc<dyn net::endpoint::transports::PathSelector>,
    packet_io: Vec<Arc<dyn PacketIo>>,
    transport_tuning: Option<TransportTuning>,
    traffic_meter: Option<Arc<dyn TrafficMeter>>,
    trust: Option<Vec<CertificateDer<'static>>>,
    #[cfg(not(target_family = "wasm"))]
    direct: bool,
    stun: Option<Vec<String>>,
    alpns: Vec<Vec<u8>>,
}

#[derive(Debug)]
enum RelaySource {
    Static(Vec<RelayEndpoint>),
    Directory(Box<dyn RelayDirectory>),
}

impl Builder {
    /// Configures the endpoint's home relays and their local admission credentials.
    #[must_use]
    pub fn relays(mut self, relays: Vec<RelayEndpoint>) -> Self {
        self.relays = RelaySource::Static(relays);
        self
    }

    /// Discovers home relays and their local credentials at bind time.
    #[must_use]
    pub fn relay_directory(mut self, directory: impl RelayDirectory) -> Self {
        self.relays = RelaySource::Directory(Box::new(directory));
        self
    }

    /// Configures per-peer relay routing for outgoing sessions.
    #[must_use]
    pub fn relay_router(mut self, router: impl RelayRouter) -> Self {
        self.relay_router = Some(Arc::new(router));
        self
    }

    /// Sets the policy for selecting an open path on a live connection.
    #[must_use]
    pub fn path_scheduler(mut self, scheduler: impl PathScheduler) -> Self {
        self.path_scheduler = Arc::new(Scheduler(scheduler));
        self
    }

    /// Registers a custom transport for encrypted QUIC packets.
    #[must_use]
    pub fn packet_io(mut self, packet_io: impl PacketIo) -> Self {
        self.packet_io.push(Arc::new(packet_io));
        self
    }

    /// Sets the endpoint's QUIC transport and congestion configuration.
    #[must_use]
    pub fn transport_tuning(mut self, tuning: TransportTuning) -> Self {
        self.transport_tuning = Some(tuning);
        self
    }

    /// Enables final per-session traffic accounting.
    #[must_use]
    pub fn traffic_meter(mut self, meter: impl TrafficMeter) -> Self {
        self.traffic_meter = Some(Arc::new(meter));
        self
    }

    /// Uses these certificate authorities to verify relay TLS.
    #[must_use]
    pub fn trust_roots(mut self, roots: Vec<CertificateDer<'static>>) -> Self {
        self.trust = Some(roots);
        self
    }

    /// Configures the STUN servers used by ICE. An empty list gathers host candidates only.
    #[must_use]
    pub fn stun(mut self, stun: Vec<String>) -> Self {
        self.stun = Some(stun);
        self
    }

    /// Disables the WebRTC transport and the reserved signaling protocol.
    #[must_use]
    pub fn without_ice(mut self) -> Self {
        self.stun = None;
        self
    }

    /// Disables native QUIC-over-UDP paths. Relay and ICE paths remain available.
    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub fn without_direct_paths(mut self) -> Self {
        self.direct = false;
        self
    }

    /// Sets the incoming application ALPNs advertised from the moment the endpoint binds.
    #[must_use]
    pub fn alpns(mut self, alpns: Vec<Vec<u8>>) -> Self {
        self.alpns = alpns;
        self
    }

    /// Advertises the router's ALPNs from the moment the endpoint binds.
    #[must_use]
    pub fn router(self, router: &Router) -> Self {
        self.alpns(router.alpns())
    }

    /// Binds the endpoint and starts its transports.
    ///
    /// # Errors
    /// Returns an error for an invalid application ALPN or if the endpoint cannot bind.
    pub async fn bind(self) -> Result<Tunnel, TunnelError> {
        for alpn in &self.alpns {
            validate_alpn(alpn)?;
        }
        let key = self.key.to_iroh();
        let local = PeerId::from_iroh(key.public());
        let relays = match self.relays {
            RelaySource::Static(relays) => relays,
            RelaySource::Directory(directory) => directory.discover(local).await.map_err(TunnelError::RelayDiscovery)?,
        };
        let relay_mode = if relays.is_empty() {
            RelayMode::Disabled
        } else {
            RelayMode::Custom(relays.into_iter().map(RelayEndpoint::into_config).collect())
        };
        let ice = self.stun.map(|stun| Ice::start(local, &stun));
        let mut builder = Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .alpns(with_ice_alpn(self.alpns, ice.as_ref()))
            .relay_mode(relay_mode)
            .path_selector(self.path_scheduler);
        if let Some(tuning) = self.transport_tuning {
            builder = builder.transport_config(tuning);
        }
        for packet_io in self.packet_io {
            builder = builder.add_custom_transport(packet_io);
        }
        if let Some(roots) = self.trust {
            builder = builder.ca_tls_config(CaTlsConfig::custom_roots(roots));
        }
        #[cfg(not(target_family = "wasm"))]
        if !self.direct {
            builder = builder.clear_ip_transports();
        }
        if let Some(ice) = &ice {
            builder = builder.add_custom_transport(Arc::new(ice.clone())).address_lookup(ice.lookup());
        }
        let endpoint = builder.bind().await.map_err(|error| TunnelError::Bind(Box::new(error)))?;
        Ok(Tunnel(Arc::new(Bound {
            endpoint,
            ice,
            relay_router: self.relay_router,
            traffic_meter: self.traffic_meter,
            peers: Mutex::default(),
            serving: tokio::sync::Mutex::new(()),
        })))
    }
}

impl Tunnel {
    #[must_use]
    pub fn builder(key: Keypair) -> Builder {
        Builder {
            key,
            relays: RelaySource::Static(Vec::new()),
            relay_router: None,
            path_scheduler: Arc::new(Scheduler(MultipathPolicy)),
            packet_io: Vec::new(),
            transport_tuning: None,
            traffic_meter: None,
            trust: None,
            #[cfg(not(target_family = "wasm"))]
            direct: true,
            stun: Some(vec![STUN_SERVER.to_owned()]),
            alpns: Vec::new(),
        }
    }

    #[must_use]
    pub fn peer_id(&self) -> PeerId {
        PeerId::from_iroh(self.0.endpoint.id())
    }

    /// Returns the endpoint's current relay and direct addresses for sharing with other peers.
    #[must_use]
    pub fn addr(&self) -> PeerAddr {
        PeerAddr::from_iroh(self.0.endpoint.addr())
    }

    /// Returns the server-reflexive addresses gathered by ICE.
    #[must_use]
    pub fn seen_from_outside(&self) -> Vec<SocketAddr> {
        self.0.ice.as_ref().map_or_else(Vec::new, Ice::seen_from_outside)
    }

    /// Waits for the endpoint to come online at its home relay.
    pub async fn online(&self) {
        self.0.endpoint.online().await;
    }

    /// Dials a session for an application protocol and starts ICE signaling in the background.
    ///
    /// # Errors
    /// Returns an error if the ALPN is invalid or the peer cannot be reached.
    pub async fn connect(&self, addr: impl Into<PeerAddr>, alpn: &[u8]) -> Result<Session, TunnelError> {
        validate_alpn(alpn)?;
        let mut addr = addr.into();
        if let Some(router) = &self.0.relay_router {
            router.route(addr.peer, &mut addr.relays);
        }
        let addr = addr.to_iroh()?;
        let connection = self
            .0
            .endpoint
            .connect(addr.clone(), alpn)
            .await
            .map_err(|error| TunnelError::Connect(Box::new(error)))?;
        let session = Session::new(connection);
        let negotiation = {
            let mut peers = self.0.peers();
            self.0.track(&mut peers, &session, SessionKind::Application);
            self.0.ice.as_ref().and_then(|ice| ice.negotiate(session.peer(), Side::Offer))
        };
        if let Some(negotiation) = negotiation {
            self.offer(addr, negotiation);
        }
        Ok(session)
    }

    fn offer(&self, addr: net::EndpointAddr, negotiation: Negotiation) {
        let endpoint = self.0.endpoint.clone();
        let bound = Arc::downgrade(&self.0);
        n0_future::task::spawn(async move {
            let connection = tokio::select! {
                () = negotiation.cancelled() => return,
                connection = endpoint.connect(addr, ICE_ALPN) => connection,
            };
            let (Ok(connection), Some(bound)) = (connection, bound.upgrade()) else {
                return;
            };
            let session = Session::new(connection);
            {
                let mut peers = bound.peers();
                if !negotiation.is_current() {
                    session.close(SIGNAL_CLOSED, b"ICE signaling cancelled");
                    return;
                }
                bound.track(&mut peers, &session, SessionKind::Signaling);
            }
            drop(bound);
            drop(endpoint);
            negotiation.run(session).await;
        });
    }

    /// Runs the router until the endpoint closes.
    pub async fn serve(&self, router: Router) {
        let _serving = self.0.serving.lock().await;
        self.0.endpoint.set_alpns(with_ice_alpn(router.alpns(), self.0.ice.as_ref()));
        let router = Arc::new(router);
        while let Some(incoming) = self.0.endpoint.accept().await {
            let tunnel = self.clone();
            let router = Arc::clone(&router);
            n0_future::task::spawn(async move { tunnel.accept(&router, incoming).await });
        }
    }

    async fn accept(&self, router: &Router, incoming: Incoming) {
        let Ok(connection) = incoming.await else { return };
        let session = Session::new(connection);
        let negotiation = {
            let peer = session.peer();
            let mut peers = self.0.peers();
            if let Some(policy) = &router.admission_policy
                && let AuthDecision::Deny(reason) = policy.authorize(peer, session.alpn())
            {
                session.close(UNAUTHORIZED_CODE, reason.as_bytes());
                return;
            }
            if session.alpn() == ICE_ALPN {
                let Some(negotiation) = self.0.ice.as_ref().and_then(|ice| ice.negotiate(peer, Side::Answer)) else {
                    session.close(SIGNAL_CLOSED, b"ICE signaling unavailable");
                    return;
                };
                self.0.track(&mut peers, &session, SessionKind::Signaling);
                Some(negotiation)
            } else {
                self.0.track(&mut peers, &session, SessionKind::Application);
                None
            }
        };
        if let Some(negotiation) = negotiation {
            negotiation.run(session).await;
        } else if let Some(handler) = router.routes.get(session.alpn()) {
            handler.handle(session).await;
        }
    }

    /// Closes all live sessions with this peer and cancels its ICE state.
    pub fn disconnect(&self, peer: PeerId) {
        self.0.disconnect(&mut self.0.peers(), peer);
    }

    /// Takes a peer and selected-path snapshot of the live connections.
    #[must_use]
    pub fn connected_peers(&self) -> Vec<(PeerId, Option<Path>)> {
        let peers = self.0.peers();
        let mut connected: Vec<_> = peers
            .iter()
            .filter_map(|(&peer, sessions)| {
                let mut live = sessions.values().filter_map(Tracked::live);
                let first = live.next()?;
                let path = std::iter::once(first)
                    .chain(live)
                    .filter_map(|connection| selected_path(&connection))
                    .min_by_key(|path| path.rtt);
                Some((peer, path))
            })
            .collect();
        connected.sort_unstable_by_key(|&(peer, _)| peer);
        connected
    }

    /// Closes the endpoint and cancels all ICE signaling.
    pub async fn close(&self) {
        self.0.endpoint.close().await;
        self.0.peers().clear();
        if let Some(ice) = &self.0.ice {
            ice.close_all();
        }
    }
}

impl Bound {
    fn peers(&self) -> MutexGuard<'_, Peers> {
        self.peers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn track(self: &Arc<Self>, peers: &mut Peers, session: &Session, kind: SessionKind) {
        let peer = session.peer();
        let id = session.connection.stable_id();
        let handle = session.connection.weak_handle();
        peers.entry(peer).or_default().insert(
            id,
            Tracked {
                connection: handle.clone(),
                kind,
            },
        );
        let bound = Arc::downgrade(self);
        let closed = handle.closed();
        let accounting = self
            .traffic_meter
            .as_ref()
            .map(|meter| (Arc::clone(meter), session.alpn().to_vec()));
        n0_future::task::spawn(async move {
            let closed = closed.await;
            if let Some(bound) = bound.upgrade() {
                bound.remove(peer, id, closed.as_ref());
            }
            if let (Some((meter, alpn)), Some(closed)) = (accounting, closed) {
                meter.record(
                    peer,
                    &alpn,
                    TrafficTotals {
                        sent_bytes: closed.stats.udp_tx.bytes,
                        received_bytes: closed.stats.udp_rx.bytes,
                    },
                );
            }
            drop(handle);
        });
    }

    fn disconnect(&self, peers: &mut Peers, peer: PeerId) {
        if let Some(sessions) = peers.remove(&peer) {
            for tracked in sessions.into_values() {
                tracked.close(REVOKED_CODE, REVOKED);
            }
        }
        if let Some(ice) = &self.ice {
            ice.close(peer);
        }
    }

    fn remove(&self, peer: PeerId, id: usize, close: Option<&Closed>) {
        let mut peers = self.peers();
        let Some(sessions) = peers.get_mut(&peer) else { return };
        let Some(tracked) = sessions.remove(&id) else { return };
        // The signaling connection still carries revocation if an application session loses its ICE transport
        // before it can send a QUIC close packet.
        if tracked.kind == SessionKind::Signaling
            && matches!(
                close.map(|close| &close.reason),
                Some(ConnectionError::ApplicationClosed(reason)) if reason.error_code.into_inner() == u64::from(REVOKED_CODE)
            )
        {
            self.disconnect(&mut peers, peer);
            return;
        }
        if tracked.kind == SessionKind::Application && !sessions.values().any(|tracked| tracked.kind == SessionKind::Application) {
            if let Some(ice) = &self.ice {
                ice.close(peer);
            }
            for tracked in sessions.drain().map(|(_, tracked)| tracked) {
                tracked.close(SIGNAL_CLOSED, b"last application session closed");
            }
        }
        if sessions.is_empty() {
            peers.remove(&peer);
        }
    }
}

impl Drop for Bound {
    fn drop(&mut self) {
        if let Some(ice) = &self.ice {
            ice.close_all();
        }
    }
}

impl Tracked {
    fn live(&self) -> Option<Connection> {
        self.connection.upgrade().filter(|conn| conn.close_reason().is_none())
    }

    fn close(self, code: u32, reason: &[u8]) {
        if let Some(connection) = self.connection.upgrade() {
            connection.close(net::endpoint::VarInt::from_u32(code), reason);
        }
    }
}

fn with_ice_alpn(mut alpns: Vec<Vec<u8>>, ice: Option<&Ice>) -> Vec<Vec<u8>> {
    if ice.is_some() {
        alpns.push(ICE_ALPN.to_vec());
    }
    alpns
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests;
