//! A WebRTC data channel carries QUIC packets alongside the relay path.
//! Each platform runs an ICE actor. Signaling uses a separate authenticated QUIC session.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use crate::PeerId;
use bytes::Bytes;
use n0_future::boxed::BoxStream;
use net::address_lookup::{AddressLookup, EndpointData, EndpointInfo, Error as LookupError, Item};
use net::endpoint::transports::{CustomEndpoint, CustomSender, CustomTransport, RecvInfo, Transmit};
use net::{EndpointId, TransportAddr};
use net_base::CustomAddr;
use tokio::sync::{mpsc, oneshot, watch};

#[cfg(target_family = "wasm")]
mod browser;
#[cfg(not(target_family = "wasm"))]
mod native;
mod signaling;
#[cfg(not(target_family = "wasm"))]
mod stun;

pub(crate) use signaling::{Negotiation, SIGNAL_CLOSED, Side};

/// The id of ICE among the endpoint's transports.
pub(crate) const TRANSPORT: u64 = 0x0069_6365;

/// The reserved ALPN for authenticated ICE signaling.
pub const ICE_ALPN: &[u8] = b"octoii-tunnel/ice/v1";

/// The label of the channel the packets go over.
const CHANNEL: &str = "quic";

/// How many received packets wait for the session to take them.
const RECEIVED_AHEAD: usize = 1024;

/// The ICE address of the peer of the key `key`.
#[must_use]
fn addr_of(key: &PeerId) -> CustomAddr {
    CustomAddr::from_parts(TRANSPORT, key.as_bytes())
}

/// The key an ICE address names.
fn key_of(addr: &CustomAddr) -> Option<PeerId> {
    if addr.id() != TRANSPORT {
        return None;
    }
    PeerId::from_bytes(addr.data().try_into().ok()?).ok()
}

/// What the task that holds the ICE state is asked.
enum Order {
    Offer {
        peer: PeerId,
        reply: oneshot::Sender<Result<Described, String>>,
    },
    Answer {
        peer: PeerId,
        offer: String,
        reply: oneshot::Sender<Result<Described, String>>,
    },
    Accept {
        peer: PeerId,
        answer: String,
    },
    Candidate {
        peer: PeerId,
        candidate: String,
    },
    Close {
        peer: PeerId,
    },
    Send {
        peer: PeerId,
        packet: Bytes,
    },
}

/// This side's part of a negotiation with a peer: its description, and each candidate it finds after, as found.
struct Described {
    sdp: String,
    candidates: mpsc::UnboundedReceiver<String>,
}

/// A place's ICE: a handle to the task that holds it.
#[derive(Debug, Clone)]
pub(crate) struct Ice {
    own: PeerId,
    negotiations: Arc<Mutex<HashMap<PeerId, signaling::Active>>>,
    orders: mpsc::UnboundedSender<Order>,
    received: Arc<Mutex<Option<Received>>>,
    open: watch::Receiver<HashSet<PeerId>>,
    outside: watch::Receiver<Vec<SocketAddr>>,
}

/// The packets that came over ICE, each with the key of the peer it came from, till the endpoint binds and takes them.
type Received = mpsc::Receiver<(PeerId, Bytes)>;

/// What the task that holds a place's ICE state is handed: the orders it takes, where it delivers the packets that
/// come, where it tells which peers' channels are open, and where it tells the addresses it is seen at from outside.
struct Agency {
    orders: mpsc::UnboundedReceiver<Order>,
    delivered: mpsc::Sender<(PeerId, Bytes)>,
    opened: watch::Sender<HashSet<PeerId>>,
    told: watch::Sender<Vec<SocketAddr>>,
}

impl Ice {
    /// The ICE of the place of the key `own`, asking the STUN servers `stun` — by their names — where it is seen from
    /// outside: on a machine, a UDP socket bound on each local address it can bind; in a page, the browser's.
    #[must_use]
    pub(crate) fn start(own: PeerId, stun: &[String]) -> Self {
        let (ice, agency) = Self::new(own);
        #[cfg(not(target_family = "wasm"))]
        native::start(agency, stun);
        #[cfg(target_family = "wasm")]
        browser::start(agency, stun);
        ice
    }

    /// The ICE of the place of the key `own`, and what the task that holds its state is handed.
    fn new(own: PeerId) -> (Self, Agency) {
        let (orders, taken) = mpsc::unbounded_channel();
        let (delivered, received) = mpsc::channel(RECEIVED_AHEAD);
        let (opened, open) = watch::channel(HashSet::new());
        let (told, outside) = watch::channel(Vec::new());
        let ice = Self {
            own,
            negotiations: Arc::default(),
            orders,
            received: Arc::new(Mutex::new(Some(received))),
            open,
            outside,
        };
        let agency = Agency {
            orders: taken,
            delivered,
            opened,
            told,
        };
        (ice, agency)
    }

    /// Where this place is seen from outside, as STUN servers said: the addresses a peer behind another NAT reaches it
    /// at, where its own NAT lets it.
    #[must_use]
    pub(crate) fn seen_from_outside(&self) -> Vec<SocketAddr> {
        self.outside.borrow().clone()
    }

    #[cfg(test)]
    pub(crate) fn open_peers(&self) -> watch::Receiver<HashSet<PeerId>> {
        self.open.clone()
    }
}

impl CustomTransport for Ice {
    fn bind(&self) -> std::io::Result<Box<dyn CustomEndpoint>> {
        let received = self
            .received
            .lock()
            .map_err(|_| std::io::Error::other("ICE's lock was poisoned"))?
            .take()
            .ok_or_else(|| std::io::Error::other("ICE is bound already"))?;
        let own = addr_of(&self.own);
        Ok(Box::new(Bound {
            own: own.clone(),
            local: n0_watcher::Watchable::new(vec![own]),
            orders: self.orders.clone(),
            received,
        }))
    }
}

/// ICE as the endpoint holds it once bound.
#[derive(Debug)]
struct Bound {
    own: CustomAddr,
    local: n0_watcher::Watchable<Vec<CustomAddr>>,
    orders: mpsc::UnboundedSender<Order>,
    received: mpsc::Receiver<(PeerId, Bytes)>,
}

impl std::fmt::Debug for Order {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Order")
    }
}

impl CustomEndpoint for Bound {
    fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<CustomAddr>> {
        self.local.watch()
    }

    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(Sender {
            orders: self.orders.clone(),
        })
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context,
        bufs: &mut [std::io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        recv_infos: &mut [RecvInfo],
    ) -> Poll<std::io::Result<usize>> {
        let mut filled = 0;
        while filled < bufs.len() {
            let next = if filled == 0 {
                match self.received.poll_recv(cx) {
                    Poll::Ready(Some(next)) => next,
                    Poll::Ready(None) => return Poll::Ready(Err(std::io::Error::other("ICE is stopped"))),
                    Poll::Pending => return Poll::Pending,
                }
            } else {
                match self.received.try_recv() {
                    Ok(next) => next,
                    Err(_) => break,
                }
            };
            let (peer, packet) = next;
            let count = packet.len().min(bufs[filled].len());
            bufs[filled][..count].copy_from_slice(&packet[..count]);
            let mut meta = noq_udp::RecvMeta::default();
            meta.len = count;
            meta.stride = count;
            metas[filled] = meta;
            recv_infos[filled] = RecvInfo::new(addr_of(&peer), Some(self.own.clone()));
            filled += 1;
        }
        Poll::Ready(Ok(filled))
    }
}

/// What sends the session's packets over ICE.
#[derive(Debug)]
struct Sender {
    orders: mpsc::UnboundedSender<Order>,
}

impl CustomSender for Sender {
    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
        key_of(addr).is_some()
    }

    fn poll_send(
        &self,
        _cx: &mut Context,
        dst: &CustomAddr,
        _src: Option<&CustomAddr>,
        transmit: &Transmit<'_>,
    ) -> Poll<std::io::Result<()>> {
        let Some(peer) = key_of(dst) else {
            return Poll::Ready(Err(std::io::Error::other("no ICE address")));
        };
        let size = transmit.segment_size.unwrap_or(transmit.contents.len()).max(1);
        for packet in transmit.contents.chunks(size) {
            let _ = self.orders.send(Order::Send {
                peer,
                packet: Bytes::copy_from_slice(packet),
            });
        }
        Poll::Ready(Ok(()))
    }
}

/// The address lookup that tells a dialler a peer's ICE address once their channel is open.
#[derive(Debug, Clone)]
pub(crate) struct Lookup(pub(crate) watch::Receiver<HashSet<PeerId>>);

impl Ice {
    pub(crate) fn lookup(&self) -> Lookup {
        Lookup(self.open.clone())
    }
}

impl AddressLookup for Lookup {
    fn resolve(&self, endpoint_id: EndpointId) -> Option<BoxStream<Result<Item, LookupError>>> {
        let mut open = self.0.clone();
        let found = async move {
            let peer = PeerId::from_iroh(endpoint_id);
            open.wait_for(|open| open.contains(&peer)).await.ok()?;
            let data = EndpointData::new(vec![TransportAddr::Custom(addr_of(&peer))]);
            Some(Ok(Item::new(EndpointInfo::from_parts(endpoint_id, data), "ice", None)))
        };
        Some(Box::pin(futures_util::StreamExt::filter_map(
            futures_util::stream::once(found),
            std::future::ready,
        )))
    }
}
