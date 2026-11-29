//! Exchanges SDP and ICE candidates on the reserved QUIC ALPN.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{Described, Ice, Order};
use bytes::Bytes;

use crate::{Frame, FramedStream, PeerId, Session, StreamPriority};

const SIGNAL_LIMIT: usize = 64 * 1024;
const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const SIGNAL_CLOSED: u32 = 0x6f63_0003;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Side {
    Offer,
    Answer,
}

#[derive(Debug)]
pub(super) struct Active {
    side: Side,
    token: Arc<CancellationToken>,
}

/// The single signaling task permitted to change the ICE actor's state for this peer.
#[derive(Debug)]
pub(crate) struct Negotiation {
    ice: Ice,
    peer: PeerId,
    side: Side,
    token: Arc<CancellationToken>,
}

impl Ice {
    pub(crate) fn negotiate(&self, peer: PeerId, side: Side) -> Option<Negotiation> {
        let mut active = self.negotiations.lock().expect("ICE negotiations lock");
        if let Some(previous) = active.get(&peer) {
            match (previous.side, side) {
                // Simultaneous offers converge on the connection initiated by the lower key.
                (Side::Offer, Side::Answer) if peer < self.own => self.end(peer, previous),
                _ => return None,
            }
        }
        let token = Arc::new(CancellationToken::new());
        active.insert(
            peer,
            Active {
                side,
                token: Arc::clone(&token),
            },
        );
        Some(Negotiation {
            ice: self.clone(),
            peer,
            side,
            token,
        })
    }

    pub(crate) fn close(&self, peer: PeerId) {
        let mut active = self.negotiations.lock().expect("ICE negotiations lock");
        if let Some(finished) = active.remove(&peer) {
            self.end(peer, &finished);
        }
    }

    pub(crate) fn close_all(&self) {
        let mut active = self.negotiations.lock().expect("ICE negotiations lock");
        for (peer, finished) in active.drain() {
            self.end(peer, &finished);
        }
    }

    fn end(&self, peer: PeerId, finished: &Active) {
        finished.token.cancel();
        let _ = self.orders.send(Order::Close { peer });
    }
}

impl Negotiation {
    pub(crate) async fn cancelled(&self) {
        self.token.cancelled().await;
    }

    pub(crate) fn is_current(&self) -> bool {
        !self.token.is_cancelled()
    }

    pub(crate) async fn run(self, session: Session) {
        tokio::select! {
            () = self.cancelled() => {}
            _ = session.closed() => {}
            _ = self.exchange(&session) => {}
        }
        session.close(SIGNAL_CLOSED, b"ICE signaling ended");
    }

    fn order(&self, order: Order) -> Option<()> {
        // Serialize actor orders with revocation and replacement. A superseded task cannot change the new ICE state.
        let _active = self.ice.negotiations.lock().expect("ICE negotiations lock");
        if !self.is_current() {
            return None;
        }
        self.ice.orders.send(order).ok()
    }

    async fn exchange(&self, session: &Session) -> Option<()> {
        let (mut stream, local) = n0_future::time::timeout(SETUP_TIMEOUT, self.describe(session)).await.ok()??;
        let mut candidates = std::pin::pin!(self.trickle(&mut stream, local));
        let mut opened = self.ice.open.clone();
        n0_future::time::timeout(SETUP_TIMEOUT, async {
            tokio::select! {
                _ = &mut candidates => None,
                open = opened.wait_for(|peers| peers.contains(&self.peer)) => open.ok().map(|_| ()),
            }
        })
        .await
        .ok()??;
        tokio::select! {
            result = candidates => result,
            _ = opened.wait_for(|peers| !peers.contains(&self.peer)) => None,
        }
    }

    async fn describe(&self, session: &Session) -> Option<(FramedStream, mpsc::UnboundedReceiver<String>)> {
        let peer = self.peer;
        let (reply, described) = oneshot::channel();
        let (send, recv) = match self.side {
            Side::Offer => session.open_bi_with_priority(StreamPriority::Urgent).await.ok()?,
            Side::Answer => {
                let (send, recv) = session.accept_bi().await.ok()?;
                send.set_priority(StreamPriority::Urgent).ok()?;
                (send, recv)
            }
        };
        let mut stream = FramedStream::with_max_frame_len(send, recv, SIGNAL_LIMIT).ok()?;
        let candidates = match self.side {
            Side::Offer => {
                self.order(Order::Offer { peer, reply })?;
                let Described { sdp, candidates } = described.await.ok()?.ok()?;
                IceSignal::Offer(sdp).send(&mut stream).await?;
                let IceSignal::Answer(answer) = IceSignal::recv(&mut stream).await? else {
                    return None;
                };
                self.order(Order::Accept { peer, answer })?;
                candidates
            }
            Side::Answer => {
                let IceSignal::Offer(offer) = IceSignal::recv(&mut stream).await? else {
                    return None;
                };
                self.order(Order::Answer { peer, offer, reply })?;
                let Described { sdp, candidates } = described.await.ok()?.ok()?;
                IceSignal::Answer(sdp).send(&mut stream).await?;
                candidates
            }
        };
        // Descriptions are sent before candidates. Any already gathered candidates remain queued.
        Some((stream, candidates))
    }

    async fn trickle(&self, stream: &mut FramedStream, mut local: mpsc::UnboundedReceiver<String>) -> Option<()> {
        loop {
            tokio::select! {
                found = local.recv() => IceSignal::Candidate(found?).send(stream).await?,
                signal = IceSignal::recv(stream) => {
                    let IceSignal::Candidate(candidate) = signal? else {
                        return None;
                    };
                    self.order(Order::Candidate { peer: self.peer, candidate })?;
                }
            }
        }
    }
}

impl Drop for Negotiation {
    fn drop(&mut self) {
        let mut active = self.ice.negotiations.lock().expect("ICE negotiations lock");
        if self.is_current()
            && let Some(finished) = active.remove(&self.peer)
        {
            self.ice.end(self.peer, &finished);
        }
    }
}

enum IceSignal {
    Offer(String),
    Answer(String),
    Candidate(String),
}

impl IceSignal {
    async fn send(self, stream: &mut FramedStream) -> Option<()> {
        let (kind, text) = match self {
            Self::Offer(text) => (1, text),
            Self::Answer(text) => (2, text),
            Self::Candidate(text) => (3, text),
        };
        let frame: Frame = [Bytes::copy_from_slice(&[kind]), Bytes::from(text)].into_iter().collect();
        stream.send(frame).await.ok()
    }

    async fn recv(stream: &mut FramedStream) -> Option<Self> {
        let frame = stream.recv().await.ok()??.into_bytes();
        let (kind, text) = frame.split_first()?;
        let text = str::from_utf8(text).ok()?.to_owned();
        match kind {
            1 => Some(Self::Offer(text)),
            2 => Some(Self::Answer(text)),
            3 => Some(Self::Candidate(text)),
            _ => None,
        }
    }
}
