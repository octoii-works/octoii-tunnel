#![cfg(all(feature = "native", not(target_arch = "wasm32")))]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::{Request, Response};
use bytes::{Buf as _, Bytes};
use futures_util::future::BoxFuture;
use http_body_util::Full;
use octoii_relay::native::{self, Config};
use octoii_tunnel::{
    AdmissionPolicy, AuthDecision, FramedStream, ICE_ALPN, Keypair, Path, PeerId, ProtocolHandler, RelayEndpoint, Router, Session, Tunnel,
    Via,
};
use octoii_tunnel_h3::{Body, H3Handler, Remote, connect_h3};
use octoii_tunnel_tcp::{TcpClient, TcpForwardHandler};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};
use tokio::time::timeout;
use tower::service_fn;

const RAW: &[u8] = b"octoii-tunnel/test/raw";

struct CountSignaling {
    peer: PeerId,
    ice: Arc<AtomicUsize>,
}

impl AdmissionPolicy for CountSignaling {
    fn authorize(&self, peer: PeerId, alpn: &[u8]) -> AuthDecision {
        if peer != self.peer {
            return AuthDecision::Deny("unexpected peer".into());
        }
        if alpn == ICE_ALPN {
            self.ice.fetch_add(1, Ordering::Relaxed);
        }
        AuthDecision::Allow
    }
}

struct EchoFrames;

impl ProtocolHandler for EchoFrames {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let (send, recv) = session.accept_bi().await.expect("accept raw stream");
            let mut stream = FramedStream::new(send, recv);
            let frame = stream.recv().await.expect("receive raw frame").expect("frame");
            stream.send(frame).await.expect("echo raw frame");
            stream.finish().expect("finish raw stream");
            let _ = session.closed().await;
        })
    }
}

async fn over_ice(mut paths: watch::Receiver<Option<Path>>) {
    paths
        .wait_for(|path| path.is_some_and(|path| path.via == Via::Ice))
        .await
        .expect("watch ICE path");
}

async fn raw_round_trip(session: &Session) {
    let (send, recv) = session.open_bi().await.expect("open raw stream");
    let mut framed = FramedStream::new(send, recv);
    framed.send(Bytes::from_static(b"framed")).await.expect("send raw frame");
    let answer = framed.recv().await.expect("read raw response").expect("raw response");
    assert_eq!(answer.into_bytes(), b"framed"[..]);
}

async fn tcp_round_trip(session: &Session) {
    let mut stream = TcpClient::open(session, "echo").await.expect("open allowed TCP service");
    stream.write_all(b"TCP").await.expect("write TCP request");
    stream.shutdown().await.expect("half-close TCP");
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.expect("read TCP echo");
    assert_eq!(answer, b"TCP");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_tunnel_routes_raw_h3_tcp_and_ice_over_the_native_relay() {
    timeout(Duration::from_secs(15), run_framework())
        .await
        .expect("end-to-end deadline");
}

async fn run_framework() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind relay");
    let endpoint: RelayEndpoint = format!("http://{}", listener.local_addr().expect("relay address"))
        .parse()
        .expect("relay endpoint");
    let (stop, stopped) = oneshot::channel();
    let relay = tokio::spawn(native::serve(listener, Config::default(), async move {
        let _ = stopped.await;
    }));

    let target = TcpListener::bind("127.0.0.1:0").await.expect("bind TCP target");
    let service = TcpForwardHandler::new(BTreeMap::from([("echo".into(), target.local_addr().expect("TCP address"))]));
    let echo = tokio::spawn(async move {
        let (mut socket, _) = target.accept().await.expect("accept forwarded TCP");
        let mut bytes = Vec::new();
        socket.read_to_end(&mut bytes).await.expect("read TCP up to FIN");
        socket.write_all(&bytes).await.expect("echo TCP after FIN");
        socket.shutdown().await.expect("close TCP response");
    });

    let key = Keypair::generate();
    let peer = key.peer_id();
    let http = service_fn(move |request: Request<Body>| async move {
        assert_eq!(request.extensions().get::<Remote>().expect("HTTP remote").0, peer);
        let body = Bytes::from_static(b"HTTP/").chain(Bytes::from_static(b"3"));
        Ok::<_, Infallible>(Response::new(Full::new(body)))
    });
    let ice = Arc::new(AtomicUsize::new(0));
    let router = Router::builder()
        .admission_policy(CountSignaling {
            peer,
            ice: Arc::clone(&ice),
        })
        .route(RAW, EchoFrames)
        .route(octoii_tunnel_h3::ALPN, H3Handler::new(http))
        .route(octoii_tunnel_tcp::ALPN, service)
        .build();
    let tunnel = |key| {
        Tunnel::builder(key)
            .relays(vec![endpoint.clone()])
            .without_direct_paths()
            .stun(Vec::new())
    };
    let machine = tunnel(Keypair::generate()).router(&router).bind().await.expect("bind machine");
    let client = tunnel(key).bind().await.expect("bind client");
    let serving = machine.clone();
    let server = tokio::spawn(async move { serving.serve(router).await });
    machine.online().await;
    let addr = machine.addr();
    let (raw, h3, tcp) = tokio::join!(
        client.connect(addr.clone(), RAW),
        connect_h3(&client, addr.clone()),
        client.connect(addr, octoii_tunnel_tcp::ALPN),
    );
    let raw = raw.expect("connect raw ALPN");
    let h3 = h3.expect("connect HTTP/3 ALPN");
    let tcp = tcp.expect("connect TCP ALPN");

    tokio::join!(over_ice(raw.watch_path()), over_ice(h3.watch_path()), over_ice(tcp.watch_path()));
    assert_eq!(
        ice.load(Ordering::Relaxed),
        1,
        "the peer shares one ICE negotiation across the three ALPNs"
    );
    tokio::join!(
        raw_round_trip(&raw),
        async {
            let request = Request::get("/").body(Bytes::new()).expect("build HTTP request");
            let response = h3.request(request).await.expect("HTTP response");
            assert_eq!(response.into_body(), b"HTTP/3"[..]);
        },
        tcp_round_trip(&tcp),
    );

    client.close().await;
    machine.close().await;
    server.await.expect("router stopped");
    echo.await.expect("TCP target finished");
    stop.send(()).expect("signal relay");
    relay.await.expect("relay task").expect("relay stopped");
}
