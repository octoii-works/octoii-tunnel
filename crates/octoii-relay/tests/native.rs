#![cfg(all(feature = "native", not(target_arch = "wasm32")))]

mod support;
#[path = "support/wire.rs"]
mod wire;

use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::header::{HOST, SEC_WEBSOCKET_PROTOCOL};
use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use net_base::SecretKey;
use octoii_relay::native::{self, Config};
use octoii_relay::protocol::{self, AdmissionPolicy, Challenge, PeerId};
use octoii_tunnel::{Keypair, RelayEndpoint};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use url::Url;

struct Relay {
    url: Url,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
}

impl Relay {
    async fn start(config: Config) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind relay");
        let url = format!("http://{}", listener.local_addr().expect("listen address"))
            .parse()
            .expect("relay URL");
        let (shutdown, stop) = oneshot::channel();
        let task = tokio::spawn(native::serve(listener, config, async move {
            let _ = stop.await;
        }));
        Self { url, shutdown, task }
    }

    async fn stop(self) {
        self.shutdown.send(()).expect("signal shutdown");
        timeout(Duration::from_secs(2), self.task)
            .await
            .expect("server stopped")
            .expect("server task")
            .expect("server result");
    }

    async fn get(&self, path: &str, token: Option<&str>) -> String {
        let mut stream = TcpStream::connect(self.url.socket_addrs(|| None).expect("relay address").as_slice())
            .await
            .expect("connect to relay HTTP");
        let authority = self.url.authority();
        let mut request = format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n");
        if let Some(token) = token {
            write!(request, "Authorization: Bearer {token}\r\n").expect("format authorization header");
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await.expect("request sent");
        let mut response = String::new();
        stream.read_to_string(&mut response).await.expect("response read");
        response
    }
}

fn expiration() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("system time").as_secs() + 60
}

fn endpoint(url: Url, issuer: &SecretKey, key: &Keypair) -> RelayEndpoint {
    let peer = PeerId::from_bytes(key.peer_id().as_bytes()).expect("valid public key");
    let token = protocol::issue_token(issuer, &peer, url.host_str().expect("relay host"), expiration());
    let mut endpoint = RelayEndpoint::new(url);
    endpoint.admission_token = Some(token);
    endpoint
}

#[tokio::test]
async fn v2_tunnels_transfer_data_through_native_relay_with_signed_admission() {
    let issuer = SecretKey::generate();
    let relay = Relay::start(Config {
        admission: AdmissionPolicy::SignedToken {
            verifying_key: issuer.public(),
        },
        traffic_meter: None,
        admin_token: None,
    })
    .await;
    let machine = Keypair::generate();
    let device = Keypair::generate();
    let machine_endpoint = endpoint(relay.url.clone(), &issuer, &machine);
    let device_endpoint = endpoint(relay.url.clone(), &issuer, &device);
    support::round_trip(machine, machine_endpoint, device, device_endpoint).await;
    relay.stop().await;
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn prove(relay: &Relay, key: &SecretKey, token: Option<&str>, home: Option<&str>) -> (Socket, Bytes) {
    let mut url = relay.url.join(protocol::RELAY_PATH).expect("relay URL");
    url.set_scheme("ws").expect("WebSocket scheme");
    if let Some(token) = token {
        url.query_pairs_mut().append_pair("token", token);
    }
    let mut request = url.as_str().into_client_request().expect("WebSocket request");
    request
        .headers_mut()
        .insert(SEC_WEBSOCKET_PROTOCOL, "iroh-relay-v1, iroh-relay-v2".parse().expect("protocols"));
    if let Some(home) = home {
        request.headers_mut().insert(HOST, home.parse().expect("hostname"));
    }
    let (mut socket, headers) = connect_async(request).await.expect("WebSocket upgrade");
    assert_eq!(headers.headers().get(SEC_WEBSOCKET_PROTOCOL).expect("subprotocol"), "iroh-relay-v2");
    let frame = binary(&mut socket).await;
    assert_eq!(frame[0], 0);
    let challenge = Challenge(frame[1..].try_into().expect("challenge length"));
    socket
        .send(Message::Binary(wire::answer(challenge, key).into()))
        .await
        .expect("send proof");
    let result = binary(&mut socket).await;
    (socket, result)
}

async fn binary(socket: &mut Socket) -> Bytes {
    match socket.next().await.expect("relay reply").expect("read from relay") {
        Message::Binary(frame) => frame,
        other => panic!("expected binary frame, received {other:?}"),
    }
}

#[tokio::test]
async fn native_relay_admits_query_tokens_displaces_and_shuts_down() {
    timeout(Duration::from_secs(10), async {
        let issuer = SecretKey::generate();
        let relay = Relay::start(Config {
            admission: AdmissionPolicy::SignedToken {
                verifying_key: issuer.public(),
            },
            traffic_meter: None,
            admin_token: Some("diagnostics-test".into()),
        })
        .await;
        let key = SecretKey::generate();
        let home = relay.url.host_str().expect("relay host");
        let token = protocol::issue_token(&issuer, &key.public(), home, expiration());
        let (mut previous, accepted) = prove(&relay, &key, Some(&token), None).await;
        assert_eq!(accepted, protocol::confirmed());
        let (_, rejected) = prove(&relay, &key, Some(&token), Some("wrong.example")).await;
        assert_eq!(rejected, protocol::denied("the peer is not admitted"));
        let (_, rejected) = prove(&relay, &key, None, None).await;
        assert_eq!(rejected, protocol::denied("the peer is not admitted"));

        let (mut current, accepted) = prove(&relay, &key, Some(&token), None).await;
        assert_eq!(accepted, protocol::confirmed());
        assert_eq!(binary(&mut previous).await, Bytes::from_static(&[13, 1]));
        assert!(matches!(previous.next().await, Some(Ok(Message::Close(_)))));
        assert!(relay.get(protocol::PEERS_PATH, None).await.starts_with("HTTP/1.1 403 Forbidden"));
        let peers = relay.get(protocol::PEERS_PATH, Some("diagnostics-test")).await;
        assert!(peers.ends_with(&format!("[\"{}\"]", key.public())));
        let ping = relay.get(protocol::PROBE_PATH, None).await;
        assert!(ping.starts_with("HTTP/1.1 200 OK"));
        assert!(ping.contains("access-control-allow-origin: *"));
        assert!(relay.get(protocol::PORTAL_PATH, None).await.starts_with("HTTP/1.1 204 No Content"));

        relay.stop().await;
        assert!(matches!(current.next().await, Some(Ok(Message::Close(_)))));
    })
    .await
    .expect("relay lifecycle");
}

#[cfg(feature = "e2ee")]
#[tokio::test]
async fn signed_request_admission_binds_peer_home_and_nonce() {
    use std::sync::Arc;

    use ed25519_dalek::SigningKey;
    use octoii_e2ee::{DeviceId, DeviceRoster, Permission, PersonalVerifier, RosterDevice, ScopeId, ScopeKeyMode, SignedRequest};
    use octoii_relay::e2ee::{RELAY_ADMISSION_ACTION, SignedRequestAdmission, encode_admission_token, relay_admission_digest};

    timeout(Duration::from_secs(10), async {
        let key = SecretKey::generate();
        let scope = ScopeId([1; 16]);
        let writer = DeviceId(*key.public().as_bytes());
        let authority = SigningKey::from_bytes(&[42; 32]);
        let mut roster = DeviceRoster::new(scope, 0, 3, ScopeKeyMode::Derived);
        roster.devices.insert(
            writer,
            RosterDevice {
                agreement_key: [0; 32],
                permissions: [Permission::Read].into(),
            },
        );
        roster.sign(&authority).expect("sign roster");
        let mut verifier = PersonalVerifier::new(authority.verifying_key());
        let auth_ref = verifier.install_roster(roster).expect("install trusted roster");
        let relay = Relay::start(Config {
            admission: AdmissionPolicy::Custom(Arc::new(SignedRequestAdmission::new(verifier, scope, Permission::Read, 30_000, 32))),
            ..Config::default()
        })
        .await;
        let home = relay.url.host_str().expect("relay host");
        let now_ms = (expiration() - 60) * 1000;
        let mut request = SignedRequest {
            version: SignedRequest::VERSION,
            scope_id: scope,
            key_epoch: 3,
            auth_ref: Some(auth_ref),
            action: RELAY_ADMISSION_ACTION,
            timestamp_ms: now_ms - 60_000,
            nonce: [4; 16],
            payload_digest: relay_admission_digest(home),
            writer,
            signature: [0; 64],
        };
        let signer = SigningKey::from_bytes(&key.to_bytes());
        let denied = protocol::denied("the peer is not admitted");
        request.sign(&signer).expect("sign expired request");
        let expired = encode_admission_token(&request).expect("expired credential");
        assert_eq!(prove(&relay, &key, Some(&expired), None).await.1, denied);
        request.timestamp_ms = now_ms;
        request.sign(&signer).expect("sign request");
        let token = encode_admission_token(&request).expect("credential");
        let mut forged = request.clone();
        forged.signature[0] ^= 1;
        let forged_token = encode_admission_token(&forged).expect("forged credential");
        assert_eq!(prove(&relay, &key, Some(&forged_token), None).await.1, denied);
        assert_eq!(prove(&relay, &key, Some(&token), Some("wrong.example")).await.1, denied);
        assert_eq!(prove(&relay, &SecretKey::generate(), Some(&token), None).await.1, denied);

        let ((_, first), (_, second)) = tokio::join!(prove(&relay, &key, Some(&token), None), prove(&relay, &key, Some(&token), None));
        let confirmed = protocol::confirmed();
        assert!((first == confirmed && second == denied) || (second == confirmed && first == denied));
        request.nonce = [5; 16];
        request.sign(&signer).expect("sign fresh request");
        let fresh = encode_admission_token(&request).expect("fresh credential");
        assert_eq!(prove(&relay, &key, Some(&fresh), None).await.1, confirmed);
        relay.stop().await;
    })
    .await
    .expect("signed request admission within deadline");
}
