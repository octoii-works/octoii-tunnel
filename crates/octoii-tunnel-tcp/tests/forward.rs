#![cfg(not(target_family = "wasm"))]

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use octoii_tunnel::{Keypair, Router, Session, Tunnel};
use octoii_tunnel_tcp::{ALPN, LocalPortForwarder, TargetLookup, TcpClient, TcpForwardHandler, TcpTunnelError};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

const LOCAL: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
const DEADLINE: Duration = Duration::from_secs(10);

struct Tunnels {
    machine: Tunnel,
    device: Tunnel,
    session: Session,
}

impl Tunnels {
    async fn start(handler: TcpForwardHandler) -> Self {
        let machine = Tunnel::builder(Keypair::generate())
            .without_ice()
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .expect("bind the TCP service tunnel");
        let device = Tunnel::builder(Keypair::generate())
            .without_ice()
            .bind()
            .await
            .expect("bind the client tunnel");
        let serving = machine.clone();
        let router = Router::builder().route(ALPN, handler).build();
        tokio::spawn(async move { serving.serve(router).await });
        let mut addr = machine.addr();
        addr.relays.clear();
        for direct in &mut addr.direct {
            let loopback = if direct.is_ipv4() {
                Ipv4Addr::LOCALHOST.into()
            } else {
                Ipv6Addr::LOCALHOST.into()
            };
            *direct = SocketAddr::new(loopback, direct.port());
        }
        let session = device.connect(addr, ALPN).await.expect("connect the tunnels over loopback UDP");
        Self { machine, device, session }
    }

    async fn close(self) {
        self.device.close().await;
        self.machine.close().await;
    }
}

#[tokio::test]
async fn local_forwarder_drains_concurrent_connections_and_propagates_fin() {
    tokio::time::timeout(DEADLINE, async {
        let origin = TcpListener::bind(LOCAL).await.expect("bind the origin");
        let handler = TcpForwardHandler::new(BTreeMap::from([("echo".into(), origin.local_addr().unwrap())]));
        let tunnels = Tunnels::start(handler).await;
        let forwarder = LocalPortForwarder::bind(LOCAL, tunnels.session.clone(), "echo".into())
            .await
            .expect("bind the local forwarder");
        let addr = forwarder.local_addr();
        let client_one = TcpStream::connect(addr).await.expect("connect the first local client");
        let client_two = TcpStream::connect(addr).await.expect("connect the second local client");

        // Both sockets must reach the origin while their write halves are still open.
        let (origin_one, _) = origin.accept().await.expect("accept the first forwarded connection");
        let (origin_two, _) = origin.accept().await.expect("accept the second forwarded connection");
        let shutdown = forwarder.shutdown();
        tokio::pin!(shutdown);
        assert!(futures_util::poll!(&mut shutdown).is_pending(), "shutdown drains open connections");

        tokio::join!(
            send_and_read_echo(client_one, b"first client"),
            send_and_read_echo(client_two, b"second client"),
            echo_after_fin(origin_one),
            echo_after_fin(origin_two),
        );
        shutdown.await.expect("finish graceful shutdown");
        assert!(TcpStream::connect(addr).await.is_err(), "shutdown closed the listener");
        tunnels.close().await;
    })
    .await
    .expect("finish forwarding within the deadline");
}

async fn send_and_read_echo(mut stream: TcpStream, request: &[u8]) {
    stream.write_all(request).await.expect("write the request");
    stream.shutdown().await.expect("send the request FIN");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("read the echo and its FIN");
    assert_eq!(response, request);
}

async fn echo_after_fin(mut stream: TcpStream) {
    let mut request = Vec::new();
    stream
        .read_to_end(&mut request)
        .await
        .expect("read the request and its FIN at the origin");
    stream.write_all(&request).await.expect("echo after the request FIN");
    stream.shutdown().await.expect("send the response FIN");
}

#[tokio::test]
async fn origin_can_finish_its_write_half_before_the_client() {
    tokio::time::timeout(DEADLINE, async {
        let listener = TcpListener::bind(LOCAL).await.expect("bind the origin");
        let handler = TcpForwardHandler::new(BTreeMap::from([("greeting".into(), listener.local_addr().unwrap())]));
        let tunnels = Tunnels::start(handler).await;
        let mut bridge = TcpClient::open(&tunnels.session, "greeting").await.expect("open the service");
        let (mut origin, _) = listener.accept().await.expect("accept the forwarded connection");

        origin.write_all(b"hello").await.expect("write the greeting");
        origin.shutdown().await.expect("send the origin FIN");
        let mut greeting = Vec::new();
        bridge.read_to_end(&mut greeting).await.expect("read the greeting and its FIN");
        assert_eq!(greeting, b"hello");

        bridge.write_all(b"goodbye").await.expect("reply after the origin FIN");
        bridge.shutdown().await.expect("send the client FIN");
        let mut reply = Vec::new();
        origin.read_to_end(&mut reply).await.expect("read the reply and its FIN");
        assert_eq!(reply, b"goodbye");
        tunnels.close().await;
    })
    .await
    .expect("finish both directions within the deadline");
}

#[derive(Clone, Default)]
struct DynamicTargets(Arc<RwLock<BTreeMap<String, SocketAddr>>>);

impl TargetLookup for DynamicTargets {
    fn lookup(&self, service: &str) -> Option<SocketAddr> {
        self.0.read().unwrap().get(service).copied()
    }
}

#[tokio::test]
async fn names_are_resolved_against_current_server_configuration() {
    tokio::time::timeout(DEADLINE, async {
        let listener = TcpListener::bind(LOCAL).await.expect("bind the origin");
        let origin = listener.local_addr().unwrap();
        let targets = DynamicTargets::default();
        let tunnels = Tunnels::start(TcpForwardHandler::with_lookup(targets.clone())).await;

        for name in ["preview", &origin.to_string()] {
            assert!(matches!(
                TcpClient::open(&tunnels.session, name).await,
                Err(TcpTunnelError::UnknownService)
            ));
        }

        targets.0.write().unwrap().insert("preview".into(), origin);
        targets.0.write().unwrap().insert("unreachable".into(), LOCAL);
        assert!(matches!(
            TcpClient::open(&tunnels.session, "unreachable").await,
            Err(TcpTunnelError::ConnectFailed)
        ));
        let mut bridge = TcpClient::open(&tunnels.session, "preview")
            .await
            .expect("open a newly added service");
        let (mut origin_connection, _) = listener.accept().await.expect("accept the forwarded connection");
        targets.0.write().unwrap().remove("preview");
        assert!(matches!(
            TcpClient::open(&tunnels.session, "preview").await,
            Err(TcpTunnelError::UnknownService)
        ));
        bridge.shutdown().await.expect("close the existing stream's write half");
        assert_eq!(origin_connection.read(&mut [0]).await.expect("receive the FIN"), 0);
        origin_connection.shutdown().await.expect("close the origin's write half");
        assert_eq!(bridge.read(&mut [0]).await.expect("receive the response FIN"), 0);

        tunnels.close().await;
    })
    .await
    .expect("resolve named targets within the deadline");
}

#[tokio::test]
async fn malformed_names_are_rejected_per_stream() {
    tokio::time::timeout(DEADLINE, async {
        let listener = TcpListener::bind(LOCAL).await.expect("bind the origin");
        let longest_name = "é".repeat(64);
        let handler = TcpForwardHandler::new(BTreeMap::from([(longest_name.clone(), listener.local_addr().unwrap())]));
        let tunnels = Tunnels::start(handler).await;
        let session = &tunnels.session;

        for name in ["", &format!("{longest_name}a")] {
            assert!(matches!(
                TcpClient::open(session, name).await,
                Err(TcpTunnelError::InvalidServiceName)
            ));
        }

        for header in [&[129][..], &[1, 0xff]] {
            let (mut send, mut recv) = session.open_bi().await.expect("open a raw request stream");
            send.write_all(header).await.expect("send malformed service name");
            assert!(recv.read_u8().await.is_err(), "the server resets the malformed stream");
        }

        let _bridge = TcpClient::open(session, &longest_name).await.expect("open a 128-byte UTF-8 name");
        tunnels.close().await;
    })
    .await
    .expect("reject malformed names within the deadline");
}
