//! Transport extension points for path selection, relays, packet I/O, and accounting.

use std::fmt::Debug;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use futures_util::future::BoxFuture;
use net::endpoint::PathStats;
use net::endpoint::transports::{FourTuple, PathSelection, PathSelectionContext, PathSelector};

use crate::{PeerId, RelayEndpoint, Via};

/// Backend-facing packet I/O and QUIC tuning types.
pub mod backend {
    pub use net::endpoint::QuicTransportConfig as TransportTuning;
    pub use net::endpoint::transports::{CustomEndpoint, CustomSender, CustomTransport as PacketIo, RecvInfo, Transmit};
    pub use net_base::CustomAddr;
    pub use noq_udp::RecvMeta;
}

/// A snapshot of one open QUIC path. Counters are cumulative for that path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PathMetrics {
    pub via: Via,
    pub selected: bool,
    pub local_ip: Option<IpAddr>,
    pub remote_socket: Option<SocketAddr>,
    pub rtt: Duration,
    pub sent_packets: u64,
    pub lost_packets: u64,
    pub congestion_window: u64,
    pub bandwidth_bps: Option<u64>,
}

impl PathMetrics {
    pub(crate) fn from_stats(
        via: Via,
        selected: bool,
        local_ip: Option<IpAddr>,
        remote_socket: Option<SocketAddr>,
        stats: &PathStats,
    ) -> Self {
        Self {
            via,
            selected,
            local_ip,
            remote_socket,
            rtt: stats.rtt,
            sent_packets: stats.sent_packets,
            lost_packets: stats.lost_packets,
            congestion_window: stats.cwnd,
            bandwidth_bps: stats.bandwidth_estimate,
        }
    }
}

/// Ranks open paths by preference. Lower keys win, and ties keep the selected path.
/// Called synchronously by the transport. Implementations should return promptly.
pub trait PathScheduler: Debug + Send + Sync + 'static {
    fn rank(&self, path: &PathMetrics) -> (u32, Duration);
}

/// Prefers direct UDP, then ICE, then relay. Within a tier, the current path
/// keeps a 5 ms RTT advantage to avoid switching on small fluctuations.
#[derive(Debug, Default, Clone, Copy)]
pub struct MultipathPolicy;

impl PathScheduler for MultipathPolicy {
    fn rank(&self, path: &PathMetrics) -> (u32, Duration) {
        let tier = match path.via {
            Via::Direct | Via::Custom(_) => 0,
            Via::Ice => 1,
            Via::Relay => 2,
        };
        let rtt = if path.selected {
            path.rtt.saturating_sub(Duration::from_millis(5))
        } else {
            path.rtt
        };
        (tier, rtt)
    }
}

#[derive(Debug)]
pub(crate) struct Scheduler<S>(pub S);

impl<S: PathScheduler> PathSelector for Scheduler<S> {
    fn select(&self, ctx: &PathSelectionContext<'_>) -> PathSelection {
        let mut result = PathSelection::none();
        let best = ctx
            .paths()
            .filter_map(|path| {
                let network = path.network_path();
                let selected = ctx.current() == Some(network);
                let (via, local_ip, remote_socket) = match network {
                    FourTuple::Ip { local, remote } => (Via::Direct, *local, Some(*remote)),
                    FourTuple::Relay { .. } => (Via::Relay, None, None),
                    FourTuple::Custom { remote, .. } => (Via::from_custom(remote.id()), None, None),
                };
                let metrics = PathMetrics::from_stats(via, selected, local_ip, remote_socket, &path.stats()?);
                Some(((self.0.rank(&metrics), !selected), path))
            })
            .min_by_key(|(rank, _)| *rank);
        if let Some((_, best)) = best {
            result.set(&best);
        }
        result
    }
}

/// Discovers home relays and their local credentials when a tunnel binds.
pub trait RelayDirectory: Debug + Send + Sync + 'static {
    fn discover(&self, local: PeerId) -> BoxFuture<'_, io::Result<Vec<RelayEndpoint>>>;
}

/// Edits the relay candidates for a peer before an application dial and its ICE signaling dial.
/// The backend races the supplied addresses and may reuse previously learned paths.
pub trait RelayRouter: Debug + Send + Sync + 'static {
    fn route(&self, peer: PeerId, relays: &mut Vec<RelayEndpoint>);
}

/// QUIC datagram payload byte totals across the session's paths, including QUIC overhead
/// and retransmissions. The outer UDP/IP or relay framing is excluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrafficTotals {
    pub sent_bytes: u64,
    pub received_bytes: u64,
}

/// Receives one final traffic snapshot per admitted or locally opened session.
/// The callback runs outside the peer registry lock and should return promptly.
pub trait TrafficMeter: Debug + Send + Sync + 'static {
    fn record(&self, peer: PeerId, alpn: &[u8], totals: TrafficTotals);
}
