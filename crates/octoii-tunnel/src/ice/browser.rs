//! The browser runs WebRTC ICE, gathers candidates, and routes QUIC packets over a data channel for each peer.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::rc::Rc;

use bytes::Bytes;
use js_sys::{Array, ArrayBuffer, Promise, Reflect, Uint8Array};
use tokio::sync::{mpsc, watch};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::prelude::{Closure, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    MessageEvent, RtcConfiguration, RtcDataChannel, RtcDataChannelEvent, RtcDataChannelInit, RtcDataChannelState, RtcDataChannelType,
    RtcIceCandidateInit, RtcIceServer, RtcPeerConnection, RtcPeerConnectionIceEvent, RtcSdpType, RtcSessionDescriptionInit,
};

use crate::PeerId;

use super::{Agency, CHANNEL, Described, Order};

/// How much a channel may hold unsent before a packet is let go of, as a full socket buffer drops one.
const BUFFERED_MAX: u32 = 1 << 20;

/// Starts the task that holds a page's ICE, handed `agency`, the browser asking the STUN servers `stun` — by their
/// names — where the page is seen from outside.
pub(super) fn start(agency: Agency, stun: &[String]) {
    let servers: Vec<String> = stun.iter().map(|name| format!("stun:{name}")).collect();
    wasm_bindgen_futures::spawn_local(run(agency, servers));
}

/// A peer's connection, its channel, and the handlers the browser calls, kept as long as it is.
struct Peering {
    connection: RtcPeerConnection,
    channel: Rc<OnceCell<Channel>>,
    _on_candidate: Closure<dyn FnMut(RtcPeerConnectionIceEvent)>,
    _on_channel: Closure<dyn FnMut(RtcDataChannelEvent)>,
}

impl Peering {
    fn new(peer: PeerId, servers: &[String], agency: &Agency) -> Result<(Self, mpsc::UnboundedReceiver<String>), String> {
        let connection = RtcPeerConnection::new_with_configuration(&configuration(servers)).map_err(|error| why(&error))?;
        let (found, candidates) = mpsc::unbounded_channel();
        let on_candidate = candidate_handler(agency.told.clone(), found);
        connection.set_onicecandidate(Some(on_candidate.as_ref().unchecked_ref()));

        let channel = Rc::new(OnceCell::new());
        let incoming = Rc::clone(&channel);
        let opened = agency.opened.clone();
        let delivered = agency.delivered.clone();
        let on_channel = Closure::new(move |event: RtcDataChannelEvent| {
            let channel = event.channel();
            if channel.label() != CHANNEL || incoming.get().is_some() {
                channel.close();
                return;
            }
            let _ = incoming.set(Channel::attach(channel, peer, &opened, &delivered));
        });
        connection.set_ondatachannel(Some(on_channel.as_ref().unchecked_ref()));

        Ok((
            Self {
                connection,
                channel,
                _on_candidate: on_candidate,
                _on_channel: on_channel,
            },
            candidates,
        ))
    }
}

impl Drop for Peering {
    fn drop(&mut self) {
        self.connection.set_onicecandidate(None);
        self.connection.set_ondatachannel(None);
        if let Some(channel) = self.channel.get() {
            channel.detach();
        }
        self.connection.close();
    }
}

/// Takes the orders of the page's ICE, one at a time, as their one owner.
async fn run(mut agency: Agency, servers: Vec<String>) {
    let mut peers = HashMap::new();
    while let Some(order) = agency.orders.recv().await {
        match order {
            Order::Offer { peer, reply } => {
                let described = offer(peer, &servers, &agency).await;
                let _ = reply.send(remember(&mut peers, peer, described));
            }
            Order::Answer { peer, offer, reply } => {
                let described = answer(peer, &servers, &agency, &offer).await;
                let _ = reply.send(remember(&mut peers, peer, described));
            }
            Order::Accept { peer, answer } => {
                if let Some(peering) = peers.get(&peer) {
                    let _ = set_remote_description(&peering.connection, RtcSdpType::Answer, &answer).await;
                }
            }
            Order::Candidate { peer, candidate } => {
                if let Some(peering) = peers.get(&peer) {
                    let _ = add_candidate(&peering.connection, &candidate).await;
                }
            }
            Order::Close { peer } => {
                peers.remove(&peer);
                agency.opened.send_if_modified(|open| open.remove(&peer));
            }
            Order::Send { peer, packet } => {
                if let Some(channel) = peers.get(&peer).and_then(|peering| peering.channel.get()) {
                    channel.send(&packet);
                }
            }
        }
    }
}

fn remember(peers: &mut HashMap<PeerId, Peering>, peer: PeerId, result: Result<(Peering, Described), String>) -> Result<Described, String> {
    let (peering, described) = result?;
    peers.insert(peer, peering);
    Ok(described)
}

async fn offer(peer: PeerId, servers: &[String], agency: &Agency) -> Result<(Peering, Described), String> {
    let (peering, candidates) = Peering::new(peer, servers, agency)?;
    let init = RtcDataChannelInit::new();
    init.set_ordered(false);
    init.set_max_retransmits(0);
    let connection = &peering.connection;
    let channel = connection.create_data_channel_with_data_channel_dict(CHANNEL, &init);
    let _ = peering
        .channel
        .set(Channel::attach(channel, peer, &agency.opened, &agency.delivered));
    let sdp = set_local_description(connection, RtcSdpType::Offer, connection.create_offer()).await?;
    Ok((peering, Described { sdp, candidates }))
}

async fn answer(peer: PeerId, servers: &[String], agency: &Agency, offer: &str) -> Result<(Peering, Described), String> {
    let (peering, candidates) = Peering::new(peer, servers, agency)?;
    let connection = &peering.connection;
    set_remote_description(connection, RtcSdpType::Offer, offer).await?;
    let sdp = set_local_description(connection, RtcSdpType::Answer, connection.create_answer()).await?;
    Ok((peering, Described { sdp, candidates }))
}

async fn set_local_description(connection: &RtcPeerConnection, kind: RtcSdpType, description: Promise) -> Result<String, String> {
    let description = JsFuture::from(description).await.map_err(|error| why(&error))?;
    let sdp = Reflect::get(&description, &"sdp".into())
        .map_err(|error| why(&error))?
        .as_string()
        .ok_or("missing SDP in the local description")?;
    let init = RtcSessionDescriptionInit::new(kind);
    init.set_sdp(&sdp);
    JsFuture::from(connection.set_local_description(&init))
        .await
        .map_err(|error| why(&error))?;
    Ok(sdp)
}

async fn set_remote_description(connection: &RtcPeerConnection, kind: RtcSdpType, sdp: &str) -> Result<(), String> {
    let init = RtcSessionDescriptionInit::new(kind);
    init.set_sdp(sdp);
    JsFuture::from(connection.set_remote_description(&init))
        .await
        .map(|_| ())
        .map_err(|error| why(&error))
}

/// A connection's configuration: the STUN servers `servers`, by their URLs.
fn configuration(servers: &[String]) -> RtcConfiguration {
    let configuration = RtcConfiguration::new();
    let list = Array::new();
    for url in servers {
        let server = RtcIceServer::new();
        server.set_urls(&JsValue::from_str(url));
        list.push(&server);
    }
    configuration.set_ice_servers(&list);
    configuration
}

fn candidate_handler(
    told: watch::Sender<Vec<SocketAddr>>,
    found: mpsc::UnboundedSender<String>,
) -> Closure<dyn FnMut(RtcPeerConnectionIceEvent)> {
    Closure::new(move |event: RtcPeerConnectionIceEvent| {
        let Some(candidate) = event.candidate().map(|candidate| candidate.candidate()) else {
            return;
        };
        if candidate.is_empty() {
            return;
        }
        if let Some(seen) = seen_from_outside(&candidate) {
            told.send_if_modified(|told| {
                let new = !told.contains(&seen);
                if new {
                    told.push(seen);
                }
                new
            });
        }
        let _ = found.send(candidate);
    })
}

struct Channel {
    socket: RtcDataChannel,
    _on_open: Closure<dyn FnMut()>,
    _on_close: Closure<dyn FnMut()>,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
}

impl Channel {
    fn attach(
        socket: RtcDataChannel,
        peer: PeerId,
        opened: &watch::Sender<HashSet<PeerId>>,
        delivered: &mpsc::Sender<(PeerId, Bytes)>,
    ) -> Self {
        socket.set_binary_type(RtcDataChannelType::Arraybuffer);
        let opening = opened.clone();
        let on_open = Closure::new(move || {
            opening.send_if_modified(|open| open.insert(peer));
        });
        socket.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        let closing = opened.clone();
        let on_close = Closure::new(move || {
            closing.send_if_modified(|open| open.remove(&peer));
        });
        socket.set_onclose(Some(on_close.as_ref().unchecked_ref()));
        let delivered = delivered.clone();
        let on_message = Closure::new(move |event: MessageEvent| {
            let Ok(data) = event.data().dyn_into::<ArrayBuffer>() else { return };
            let packet = Bytes::from(Uint8Array::new(&data).to_vec());
            let _ = delivered.try_send((peer, packet));
        });
        socket.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        if socket.ready_state() == RtcDataChannelState::Open {
            opened.send_if_modified(|open| open.insert(peer));
        }
        Self {
            socket,
            _on_open: on_open,
            _on_close: on_close,
            _on_message: on_message,
        }
    }

    fn detach(&self) {
        self.socket.set_onopen(None);
        self.socket.set_onclose(None);
        self.socket.set_onmessage(None);
    }

    fn send(&self, packet: &[u8]) {
        if self.socket.ready_state() == RtcDataChannelState::Open && self.socket.buffered_amount() < BUFFERED_MAX {
            let _ = self.socket.send_with_u8_array(packet);
        }
    }
}

/// The address a server-reflexive candidate `candidate` says the page is seen at.
fn seen_from_outside(candidate: &str) -> Option<SocketAddr> {
    let fields: Vec<&str> = candidate.split_whitespace().collect();
    let kind = fields.iter().position(|field| *field == "typ")?;
    if fields.get(kind + 1) != Some(&"srflx") {
        return None;
    }
    let ip = fields.get(4)?.parse().ok()?;
    let port = fields.get(5)?.parse().ok()?;
    Some(SocketAddr::new(ip, port))
}

/// Adds the peer's candidate `candidate` — an attribute's value, as `candidate:…` — to `connection`.
async fn add_candidate(connection: &RtcPeerConnection, candidate: &str) -> Result<(), String> {
    let init = RtcIceCandidateInit::new(candidate);
    init.set_sdp_m_line_index(Some(0));
    let added = connection.add_ice_candidate_with_opt_rtc_ice_candidate_init(Some(&init));
    JsFuture::from(added).await.map(|_| ()).map_err(|error| why(&error))
}

/// What a browser's error says.
fn why(error: &JsValue) -> String {
    error.as_string().unwrap_or_else(|| format!("{error:?}"))
}
