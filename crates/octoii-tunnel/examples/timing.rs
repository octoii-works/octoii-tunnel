//! Measures the time to connect and exchange framed messages through a local relay.

use bytes::Bytes;
use std::net::Ipv4Addr;
use std::time::Instant;

use futures_util::future::BoxFuture;
use net_relay::server::{RelayConfig, Server, ServerConfig};
use octoii_tunnel::{FramedStream, Keypair, ProtocolHandler, RelayEndpoint, Router, Session, Tunnel};

const ALPN: &[u8] = b"octoii-tunnel/example/echo";

struct Echo;

impl ProtocolHandler for Echo {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let Ok((send, recv)) = session.accept_bi().await else { return };
            let mut stream = FramedStream::new(send, recv);
            while let Ok(Some(frame)) = stream.recv().await {
                if stream.send(frame).await.is_err() {
                    return;
                }
            }
        })
    }
}

#[tokio::main]
async fn main() {
    let mut relay = ServerConfig::default();
    relay.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
    let relay = Server::spawn(relay).await.expect("start relay");
    let url = format!("http://{}", relay.http_addr().expect("HTTP listener"));
    let endpoint: RelayEndpoint = url.parse().expect("relay endpoint");
    let router = Router::builder().route(ALPN, Echo).build();
    let builder = || {
        Tunnel::builder(Keypair::generate())
            .relays(vec![endpoint.clone()])
            .without_ice()
            .without_direct_paths()
    };

    let started = Instant::now();
    let machine = builder().router(&router).bind().await.expect("bind machine");
    machine.online().await;
    println!("machine online {:?}", started.elapsed());
    let serving = machine.clone();
    let server = tokio::spawn(async move { serving.serve(router).await });

    let started = Instant::now();
    let device = builder().bind().await.expect("bind device");
    let session = device.connect(machine.addr(), ALPN).await.expect("connect");
    println!("device bound and connected {:?}", started.elapsed());

    let (send, recv) = session.open_bi().await.expect("open stream");
    let mut stream = FramedStream::new(send, recv);
    for message in [b"first", b"again"] {
        let started = Instant::now();
        stream.send(Bytes::from_static(message)).await.expect("send");
        assert_eq!(stream.recv().await.expect("receive").expect("echo").into_bytes(), &message[..]);
        println!("framed round trip {:?}", started.elapsed());
    }

    device.close().await;
    machine.close().await;
    server.await.expect("router");
    relay.shutdown().await.expect("relay shutdown");
}
