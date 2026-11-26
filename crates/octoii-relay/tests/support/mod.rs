use std::time::Duration;

use futures_util::future::BoxFuture;
use octoii_tunnel::{Keypair, ProtocolHandler, RelayEndpoint, Router, Session, Tunnel, Via};
use tokio::time::timeout;

const ALPN: &[u8] = b"octoii-relay/test-echo";
const ECHO_BYTES: usize = 256 * 1024;

struct Echo;

impl ProtocolHandler for Echo {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let (mut send, mut recv) = session.accept_bi().await.expect("accept stream");
            let bytes = recv.read_to_end(ECHO_BYTES).await.expect("read request");
            send.write_all(&bytes).await.expect("write reply");
            send.finish().expect("finish reply");
            let _ = session.closed().await;
        })
    }
}

pub async fn round_trip(machine_key: Keypair, machine_relay: RelayEndpoint, device_key: Keypair, device_relay: RelayEndpoint) {
    timeout(Duration::from_secs(20), async {
        let machine = bind(machine_key, machine_relay).await;
        let device = bind(device_key, device_relay).await;
        tokio::join!(machine.online(), device.online());
        let addr = machine.addr();
        let serving = machine.clone();
        let server = tokio::spawn(async move {
            let router = Router::builder().route(ALPN, Echo).build();
            serving.serve(router).await;
        });
        let session = device.connect(addr, ALPN).await.expect("connect through relay");
        let (mut send, mut recv) = session.open_bi().await.expect("open stream");
        let bytes = vec![3; ECHO_BYTES];
        send.write_all(&bytes).await.expect("write request");
        send.finish().expect("finish request");
        let echoed = recv.read_to_end(ECHO_BYTES).await.expect("read reply");
        assert_eq!(echoed, bytes);
        assert_eq!(session.path().map(|path| path.via), Some(Via::Relay));

        device.close().await;
        machine.close().await;
        server.await.expect("server stopped");
    })
    .await
    .expect("echo over relay completed");
}

async fn bind(keypair: Keypair, relay: RelayEndpoint) -> Tunnel {
    Tunnel::builder(keypair)
        .relays(vec![relay])
        .alpns(vec![ALPN.to_vec()])
        .without_direct_paths()
        .without_ice()
        .bind()
        .await
        .expect("bind tunnel")
}
