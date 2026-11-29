use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures_util::future::BoxFuture;
use net_relay::server::{CertConfig, RelayConfig, Server, ServerConfig, TlsConfig, testing};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::*;
use crate::{AllowSet, FrameError, FramedStream, ProtocolHandler, SessionError, StreamPriority, Via};

const ALPN: &[u8] = b"octoii-tunnel/test/frames";
const DEADLINE: Duration = Duration::from_secs(15);

struct Capture(mpsc::UnboundedSender<Session>);

impl ProtocolHandler for Capture {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        let _ = self.0.send(session);
        Box::pin(std::future::ready(()))
    }
}

fn router(allow: AllowSet) -> (Router, mpsc::UnboundedReceiver<Session>) {
    let (send, recv) = mpsc::unbounded_channel();
    (Router::builder().admission_policy(allow).route(ALPN, Capture(send)).build(), recv)
}

fn start(tunnel: &Tunnel, router: Router) -> tokio::task::JoinHandle<()> {
    let tunnel = tunnel.clone();
    tokio::spawn(async move { tunnel.serve(router).await })
}

struct Relay {
    server: Server,
    address: RelayEndpoint,
    roots: Vec<CertificateDer<'static>>,
}

impl Relay {
    async fn start() -> Self {
        let (roots, server_config) = testing::self_signed_tls_certs_and_config();
        let mut config = ServerConfig::default();
        let mut relay = RelayConfig::new((Ipv4Addr::LOCALHOST, 0));
        relay.tls = Some(TlsConfig::new((Ipv4Addr::LOCALHOST, 0), CertConfig::Manual { server_config }));
        config.relay = Some(relay);
        let server = Server::spawn(config).await.expect("start relay");
        let address = format!("https://{}", server.https_addr().expect("TLS listener"))
            .parse()
            .expect("relay address");
        Self { server, address, roots }
    }

    fn tunnel(&self, key: Keypair) -> Builder {
        Tunnel::builder(key)
            .relays(vec![self.address.clone()])
            .trust_roots(self.roots.clone())
            .without_direct_paths()
            .stun(Vec::new())
    }
}

async fn echo_frame(client: &Session, server: &Session) {
    let (send, recv) = client.open_bi_with_priority(StreamPriority::Bulk).await.expect("open stream");
    let mut client_frames = FramedStream::new(send, recv);
    let data = Bytes::from(vec![9; 1024 * 1024]);
    tokio::join!(
        async {
            client_frames.send(data.clone()).await.expect("send frame");
            let echoed = client_frames.recv().await.expect("receive frame").expect("frame");
            assert!(echoed.chunks().count() > 1);
            assert_eq!(echoed.into_bytes(), data);
        },
        async {
            let (send, recv) = server.accept_bi().await.expect("accept stream");
            let mut server_frames = FramedStream::new(send, recv);
            let frame = server_frames.recv().await.expect("receive frame").expect("frame");
            server_frames.send(frame).await.expect("echo frame");
        }
    );
}

fn assert_closed(error: &SessionError, expected: u32) {
    assert!(
        matches!(error, SessionError::ApplicationClosed { code, .. } if *code == u64::from(expected)),
        "{error:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_session_moves_to_quic_ice_and_revocation_closes_both_directions() {
    timeout(DEADLINE, async {
        let relay = Relay::start().await;
        let machine_key = Keypair::generate();
        let device_key = Keypair::generate();
        let allowed = AllowSet::new([device_key.peer_id()]);
        let (machine_router, mut accepted) = router(allowed.clone());
        let (device_router, mut reversed) = router(AllowSet::new([machine_key.peer_id()]));
        let machine = relay
            .tunnel(machine_key)
            .router(&machine_router)
            .bind()
            .await
            .expect("bind machine");
        let device = relay.tunnel(device_key).router(&device_router).bind().await.expect("bind device");
        let machine_task = start(&machine, machine_router);
        let device_task = start(&device, device_router);
        tokio::join!(machine.online(), device.online());

        let client = device.connect(machine.addr(), ALPN).await.expect("connect on relay");
        let mut paths = client.watch_path();
        let initial = paths.borrow_and_update().expect("initial path");
        println!("initial path: {initial:?}");
        assert_eq!(initial.via, Via::Relay);
        let server = accepted.recv().await.expect("router accepts");
        let ice_path = *paths
            .wait_for(|path| path.is_some_and(|path| path.via == Via::Ice))
            .await
            .expect("watch path");
        println!("updated path: {ice_path:?}");
        echo_frame(&client, &server).await;
        println!("1 MiB framed echo completed on ICE");
        assert_eq!(client.path().map(|path| path.via), Some(Via::Ice));

        let outgoing = machine.connect(device.addr(), ALPN).await.expect("reverse session");
        let remote = reversed.recv().await.expect("reverse handler");
        let (mut send, mut recv) = client.open_bi().await.expect("open live stream");
        send.write_all(b"live").await.expect("write live stream");
        let (_response, mut request) = server.accept_bi().await.expect("accept live stream");
        assert_eq!(
            request.read_chunk(4).await.expect("read live stream"),
            Some(Bytes::from_static(b"live"))
        );
        let mut ice = machine.0.ice.as_ref().expect("ICE enabled").open_peers();
        ice.wait_for(|peers| peers.contains(&device.peer_id()))
            .await
            .expect("ICE actor open");

        assert!(allowed.remove(device.peer_id()));
        machine.disconnect(device.peer_id());
        assert_eq!(machine.connected_peers(), []);
        let read = timeout(Duration::from_secs(2), recv.read_chunk(1))
            .await
            .expect("revocation reached remote stream");
        assert!(read.is_err(), "active stream was interrupted");
        let _ = client.closed().await;
        let _ = timeout(Duration::from_secs(2), remote.closed())
            .await
            .expect("reverse peer saw revocation");
        let _ = timeout(Duration::from_secs(2), outgoing.closed())
            .await
            .expect("local outbound session closed");
        paths.wait_for(Option::is_none).await.expect("closed path update");
        ice.wait_for(|peers| !peers.contains(&device.peer_id()))
            .await
            .expect("ICE actor released peer");
        println!("revocation closed inbound and outbound sessions and released ICE state");

        device.close().await;
        machine.close().await;
        machine_task.await.expect("machine router closed");
        device_task.await.expect("device router closed");
        relay.server.shutdown().await.expect("relay closed");
    })
    .await
    .expect("routed and revoked within deadline");
}

#[tokio::test(flavor = "multi_thread")]
async fn authorization_runs_before_application_and_ice_handlers() {
    timeout(DEADLINE, async {
        let relay = Relay::start().await;
        let (router, mut accepted) = router(AllowSet::default());
        let machine = relay
            .tunnel(Keypair::generate())
            .router(&router)
            .bind()
            .await
            .expect("bind machine");
        let device = relay.tunnel(Keypair::generate()).bind().await.expect("bind device");
        let task = start(&machine, router);
        machine.online().await;

        let connection = device.connect(machine.addr(), ALPN).await.expect("TLS handshake");
        assert_closed(&connection.closed().await, UNAUTHORIZED_CODE);

        let signaling = device
            .0
            .endpoint
            .connect(machine.addr().to_iroh().expect("valid endpoint address"), ICE_ALPN)
            .await
            .expect("ICE TLS handshake");
        assert_closed(&Session::new(signaling).closed().await, UNAUTHORIZED_CODE);
        assert!(accepted.try_recv().is_err(), "application handler was never called");
        assert_eq!(machine.connected_peers(), []);
        assert!(machine.0.ice.as_ref().expect("ICE enabled").open_peers().borrow().is_empty());

        device.close().await;
        machine.close().await;
        task.await.expect("router closed");
        relay.server.shutdown().await.expect("relay closed");
    })
    .await
    .expect("authorization within deadline");
}

#[derive(Debug, Clone)]
struct TestRelayDirectory(RelayEndpoint);

impl RelayDirectory for TestRelayDirectory {
    fn discover(&self, _local: PeerId) -> BoxFuture<'_, std::io::Result<Vec<RelayEndpoint>>> {
        Box::pin(async { Ok(vec![self.0.clone()]) })
    }
}

impl RelayRouter for TestRelayDirectory {
    fn route(&self, _peer: PeerId, relays: &mut Vec<RelayEndpoint>) {
        relays.push(self.0.clone());
    }
}

#[derive(Debug)]
struct Meter(mpsc::UnboundedSender<(PeerId, Vec<u8>, TrafficTotals)>);

impl TrafficMeter for Meter {
    fn record(&self, peer: PeerId, alpn: &[u8], totals: TrafficTotals) {
        self.0.send((peer, alpn.to_vec(), totals)).expect("meter receiver");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stream_and_datagram_interfaces_preserve_bounds_and_fin() {
    timeout(DEADLINE, async {
        let relay = Relay::start().await;
        let device_key = Keypair::generate();
        let (router, mut accepted) = router(AllowSet::new([device_key.peer_id()]));
        let machine = relay
            .tunnel(Keypair::generate())
            .router(&router)
            .bind()
            .await
            .expect("bind machine");
        let directory = TestRelayDirectory(relay.address.clone());
        let (meter, mut accounting) = mpsc::unbounded_channel();
        let device = relay
            .tunnel(device_key)
            .relay_directory(directory.clone())
            .relay_router(directory)
            .transport_tuning(TransportTuning::default())
            .traffic_meter(Meter(meter))
            .without_ice()
            .bind()
            .await
            .expect("bind client");
        let task = start(&machine, router);
        machine.online().await;
        device.online().await;
        assert_eq!(device.addr().relays[0].url, relay.address.url);
        let client = device.connect(machine.peer_id(), ALPN).await.expect("connect using relay router");
        let server = accepted.recv().await.expect("accept connection");
        assert_eq!(client.alpn(), ALPN);
        assert_eq!(server.peer(), device.peer_id());

        let mut outgoing = client
            .open_uni_with_priority(StreamPriority::Urgent)
            .await
            .expect("open unidirectional stream");
        outgoing.write_chunk(Bytes::from_static(b"uni")).await.expect("write chunk");
        outgoing.finish().expect("FIN");
        let mut incoming = server.accept_uni().await.expect("accept unidirectional stream");
        assert_eq!(incoming.read_to_end(3).await.expect("read to FIN"), b"uni");
        client.send_datagram(Bytes::from_static(b"unreliable")).expect("send datagram");
        assert_eq!(server.recv_datagram().await.expect("receive datagram"), b"unreliable"[..]);

        let (mut raw, _) = client.open_bi().await.expect("open stream for malformed frame");
        raw.write_all(&5u32.to_be_bytes()).await.expect("write length");
        let (send, recv) = server.accept_bi().await.expect("accept stream");
        let mut framed = FramedStream::with_max_frame_len(send, recv, 4).expect("bounded frames");
        assert!(matches!(framed.recv().await, Err(FrameError::TooLarge { len: 5, limit: 4 })));
        assert!(matches!(
            framed.send(Bytes::from_static(b"12345")).await,
            Err(FrameError::TooLarge { len: 5, limit: 4 })
        ));

        assert!(client.path_metrics().iter().any(|path| path.via == Via::Relay));
        device.close().await;
        let (peer, alpn, totals) = accounting.recv().await.expect("session totals");
        assert_eq!(peer, machine.peer_id());
        assert_eq!(alpn, ALPN);
        assert!(totals.sent_bytes >= 3 && totals.received_bytes > 0);
        assert!(accounting.try_recv().is_err());
        machine.close().await;
        task.await.expect("router closed");
        relay.server.shutdown().await.expect("relay closed");
    })
    .await
    .expect("streams and datagrams within deadline");
}

#[derive(Debug)]
struct UnavailablePacketIo(Arc<AtomicBool>);

impl PacketIo for UnavailablePacketIo {
    fn bind(&self) -> std::io::Result<Box<dyn crate::backend::CustomEndpoint>> {
        self.0.store(true, Ordering::Relaxed);
        Err(std::io::Error::other("test packet I/O unavailable"))
    }
}

#[tokio::test]
async fn packet_io_bind_errors_reach_the_tunnel_builder() {
    let called = Arc::new(AtomicBool::new(false));
    let error = Tunnel::builder(Keypair::generate())
        .without_direct_paths()
        .without_ice()
        .packet_io(UnavailablePacketIo(Arc::clone(&called)))
        .bind()
        .await
        .expect_err("custom packet I/O failed");
    assert!(matches!(error, TunnelError::Bind(_)));
    assert!(called.load(Ordering::Relaxed));
}

#[cfg(feature = "e2ee")]
#[tokio::test]
async fn signed_roster_admits_only_granted_handshake_peers() {
    use ed25519_dalek::SigningKey;
    use octoii_e2ee::{DeviceId, DeviceRoster, Permission, RosterDevice, ScopeId, ScopeKeyMode};

    timeout(DEADLINE, async {
        let relay = Relay::start().await;
        let device_key = Keypair::generate();
        let peer = device_key.peer_id();
        let device_id = DeviceId::from(peer);
        assert_eq!(PeerId::from(device_id), peer);

        let authority = SigningKey::from_bytes(&[42; 32]);
        let mut roster = DeviceRoster::new(ScopeId([1; 16]), 0, 0, ScopeKeyMode::Derived);
        roster.devices.insert(
            device_id,
            RosterDevice {
                agreement_key: [0; 32],
                permissions: [Permission::Read].into(),
            },
        );
        assert!(crate::E2eeAuthorizer::new(roster.clone(), &authority.verifying_key(), Permission::Read).is_err());
        roster.sign(&authority).expect("sign roster");
        let policy = crate::E2eeAuthorizer::new(roster, &authority.verifying_key(), Permission::Read).expect("verified roster");

        let (send, mut accepted) = mpsc::unbounded_channel();
        let routes = Router::builder().admission_policy(policy).route(ALPN, Capture(send)).build();
        let machine = relay
            .tunnel(Keypair::generate())
            .without_ice()
            .router(&routes)
            .bind()
            .await
            .expect("bind server");
        let device = relay.tunnel(device_key).without_ice().bind().await.expect("bind listed peer");
        let outsider = relay.tunnel(Keypair::generate()).without_ice().bind().await.expect("bind outsider");
        let task = start(&machine, routes);
        machine.online().await;

        let session = outsider.connect(machine.addr(), ALPN).await.expect("unlisted TLS handshake");
        assert_closed(&session.closed().await, UNAUTHORIZED_CODE);
        assert!(accepted.try_recv().is_err());
        let allowed = device.connect(machine.addr(), ALPN).await.expect("listed TLS handshake");
        assert_eq!(accepted.recv().await.expect("accepted listed peer").peer(), peer);

        let invalid = (0..=u8::MAX)
            .map(|byte| [byte; 32])
            .find(|bytes| PeerId::from_bytes(*bytes).is_err())
            .expect("invalid key bytes");
        let unvalidated = PeerId::from(DeviceId(invalid));
        assert_eq!(DeviceId::from(unvalidated), DeviceId(invalid));
        assert!(matches!(
            device.connect(unvalidated, ALPN).await,
            Err(TunnelError::InvalidPeerKey(_))
        ));

        drop(allowed);
        outsider.close().await;
        device.close().await;
        machine.close().await;
        task.await.expect("router stopped");
        relay.server.shutdown().await.expect("relay stopped");
    })
    .await
    .expect("roster admission within deadline");
}
