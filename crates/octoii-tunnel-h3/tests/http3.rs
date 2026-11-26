#![cfg(not(target_family = "wasm"))]

use std::convert::Infallible;
use std::future::{Ready, ready};
use std::time::Duration;

use bytes::Bytes;
use futures_util::future::BoxFuture;
use futures_util::{SinkExt as _, StreamExt as _};
use h3::error::StreamError;
use http::header::{CONNECTION, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL, SEC_WEBSOCKET_VERSION};
use http::{HeaderValue, Method, Request, Response, StatusCode};
use http_body::Body as _;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt as _, Full};
use octoii_tunnel::{Keypair, ProtocolHandler, Router, Session, Tunnel, Via};
use octoii_tunnel_h3::{ALPN, Body, H3Error, H3Handler, Message, OnConnect, Remote, connect_h3, socket};
use tokio::task::JoinHandle;

type ResponseBody = UnsyncBoxBody<Bytes, StreamError>;

fn full(body: Bytes) -> ResponseBody {
    Full::new(body).map_err(|error| match error {}).boxed_unsync()
}

fn handle(mut request: Request<Body>) -> Ready<Result<Response<ResponseBody>, Infallible>> {
    let remote = request.extensions().get::<Remote>().expect("authenticated remote");
    let mut response = Response::new(full(Bytes::new()));
    match request.uri().path() {
        "/who" => {
            assert_eq!(request.uri().query(), Some("format=key"));
            *response.body_mut() = full(Bytes::from(remote.0.to_string()));
        }
        "/echo" => *response.body_mut() = request.into_body().boxed_unsync(),
        "/early" => *response.status_mut() = StatusCode::PAYLOAD_TOO_LARGE,
        "/ws" | "/refused" => {
            assert_eq!(request.method(), Method::CONNECT);
            assert_eq!(request.headers()[SEC_WEBSOCKET_VERSION], "13");
            assert!(!request.headers().contains_key(CONNECTION));
            assert!(!request.headers().contains_key(SEC_WEBSOCKET_KEY));
            assert!(request.body().is_end_stream());
            let connect = request.extensions_mut().remove::<OnConnect>().expect("upgrade offer");
            if request.uri().path() == "/refused" {
                *response.status_mut() = StatusCode::FORBIDDEN;
                tokio::spawn(async move { assert!(connect.stream().await.is_none()) });
            } else {
                response
                    .headers_mut()
                    .insert(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static("echo"));
                tokio::spawn(async move {
                    let mut socket = socket::server(connect.stream().await.expect("upgraded stream")).await;
                    while let Some(message) = socket.next().await {
                        let message = message.expect("read a WebSocket frame");
                        if message.is_close() {
                            socket.flush().await.expect("acknowledge close");
                            break;
                        }
                        socket.send(message).await.expect("echo frame");
                    }
                });
            }
        }
        _ => *response.status_mut() = StatusCode::NOT_FOUND,
    }
    ready(Ok(response))
}

async fn place() -> Tunnel {
    Tunnel::builder(Keypair::generate())
        .without_ice()
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .expect("bind tunnel")
}

fn serve(tunnel: &Tunnel, handler: impl ProtocolHandler) -> JoinHandle<()> {
    let router = Router::builder().route(ALPN, handler).build();
    let tunnel = tunnel.clone();
    tokio::spawn(async move { tunnel.serve(router).await })
}

#[tokio::test]
async fn streams_http_bodies_and_upgrades_websockets_over_a_tunnel() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let machine = place().await;
        let device = place().await;
        let server = serve(&machine, H3Handler::new(tower::service_fn(handle)));
        let peer = connect_h3(&device, machine.addr()).await.expect("connect HTTP/3");
        assert_eq!(peer.peer(), machine.addr().peer);
        peer.watch_path()
            .wait_for(|path| path.is_some_and(|path| path.via == Via::Direct))
            .await
            .expect("watch the selected direct path");
        assert_eq!(peer.path().map(|path| path.via), Some(Via::Direct));

        let request = Request::get("/who?format=key").body(Bytes::new()).expect("GET");
        let response = peer.request(request).await.expect("GET response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.into_body(), Bytes::from(device.addr().peer.to_string()));

        let big = Bytes::from(vec![7; 8 << 20]);
        let request = Request::post("/echo").body(big.clone()).expect("POST");
        let response = peer.request(request).await.expect("streamed echo response");
        assert_eq!(response.into_body(), big);

        let request = Request::post("/early").body(big).expect("POST");
        let response = peer.request(request).await.expect("early response");
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let head = Request::new(());
        assert!(matches!(
            peer.websocket("/refused", head).await,
            Err(H3Error::Refused(StatusCode::FORBIDDEN))
        ));
        let head = Request::builder()
            .header(CONNECTION, "upgrade")
            .header(SEC_WEBSOCKET_KEY, "unused")
            .header(SEC_WEBSOCKET_PROTOCOL, "echo")
            .body(())
            .expect("WebSocket head");
        let mut websocket = peer.websocket("/ws", head).await.expect("upgrade WebSocket");
        drop(peer);

        for message in [Message::text("ping"), Message::binary(vec![1; 300 * 1024])] {
            websocket.send(message.clone()).await.expect("send WebSocket message");
            assert_eq!(websocket.next().await.expect("WebSocket reply").expect("read reply"), message);
        }
        websocket.close(None).await.expect("send close frame");
        assert!(
            websocket
                .next()
                .await
                .expect("WebSocket close reply")
                .expect("read close")
                .is_close()
        );
        drop(websocket);

        device.close().await;
        machine.close().await;
        server.await.expect("server stopped");
    })
    .await
    .expect("HTTP/3 exchanges finished in time");
}

struct HttpOnly;

impl ProtocolHandler for HttpOnly {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let mut connection = h3::server::builder()
                .build::<_, Bytes>(iroh_h3::Connection::new(session.iroh_connection().clone()))
                .await
                .expect("start HTTP/3 without extended CONNECT");
            if let Ok(Some(resolver)) = connection.accept().await {
                let (request, mut stream) = resolver.resolve_request().await.expect("HTTP request");
                assert_eq!(request.method(), Method::GET);
                stream.send_response(Response::new(())).await.expect("send response");
                stream.finish().await.expect("finish response");
            }
            session.closed().await;
        })
    }
}

#[tokio::test]
async fn requires_peer_settings_for_extended_connect() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let machine = place().await;
        let device = place().await;
        let server = serve(&machine, HttpOnly);
        let peer = connect_h3(&device, machine.addr()).await.expect("connect HTTP/3");

        assert!(matches!(
            peer.websocket("/ws", Request::new(())).await,
            Err(H3Error::ConnectUnsupported)
        ));
        let request = Request::get("/").body(Bytes::new()).expect("GET");
        assert_eq!(peer.request(request).await.expect("HTTP response").status(), StatusCode::OK);

        device.close().await;
        machine.close().await;
        server.await.expect("server stopped");
    })
    .await
    .expect("HTTP settings were processed in time");
}
