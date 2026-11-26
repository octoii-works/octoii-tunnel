//! Serves a trial of raw streams, HTTP/3 requests, and WebSocket connections through the relay named by `RELAY`.
//! Set `PACKAGE` to the generated wasm-bindgen package and open the printed URL.

use std::convert::Infallible;
use std::path::PathBuf;

use axum::routing::{get, post};
use bytes::Bytes;
use futures_util::future::BoxFuture;
use futures_util::{SinkExt as _, StreamExt as _};
use http::{Method, Request, Response};
use http_body_util::{BodyExt as _, Full};
use octoii_tunnel::{Keypair, ProtocolHandler, RelayEndpoint, Router, Session, Tunnel};
use octoii_tunnel_h3::{ALPN, Body, H3Handler, OnConnect, socket};
use tokio_util::sync::CancellationToken;

const RAW_ALPN: &str = "octoii-tunnel/trial/v1";

struct RawEcho;

impl ProtocolHandler for RawEcho {
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            while let Ok((mut send, mut recv)) = session.accept_bi().await {
                tokio::spawn(async move {
                    if let Err(error) = tokio::io::copy(&mut recv, &mut send).await {
                        eprintln!("raw echo: {error}");
                        let _ = send.reset(0);
                    } else if let Err(error) = send.finish() {
                        eprintln!("raw echo finish: {error}");
                    }
                });
            }
        })
    }
}

async fn answer(mut request: Request<Body>) -> Result<Response<Full<Bytes>>, Infallible> {
    if request.method() == Method::CONNECT {
        let connect = request.extensions_mut().remove::<OnConnect>().expect("a stream to come");
        tokio::spawn(async move {
            let Some(stream) = connect.stream().await else { return };
            let mut socket = socket::server(stream).await;
            while let Some(Ok(message)) = socket.next().await {
                if message.is_close() || socket.send(message).await.is_err() {
                    break;
                }
            }
        });
        return Ok(Response::new(Full::default()));
    }
    let body = match request.uri().path() {
        "/who" => Bytes::from_static(b"the machine"),
        _ => request
            .into_body()
            .collect()
            .await
            .map_or_default(http_body_util::Collected::to_bytes),
    };
    Ok(Response::new(Full::new(body)))
}

#[tokio::main]
async fn main() {
    let relay: RelayEndpoint = std::env::var("RELAY").expect("RELAY names a relay").parse().expect("a URL");
    let router = Router::builder()
        .route(ALPN, H3Handler::new(tower::service_fn(answer)))
        .route(RAW_ALPN.as_bytes(), RawEcho)
        .build();
    let machine = Tunnel::builder(Keypair::generate())
        .relays(vec![relay.clone()])
        .router(&router)
        .bind()
        .await
        .expect("bound");
    machine.online().await;
    let serving = machine.clone();
    tokio::spawn(async move { serving.serve(router).await });
    let package = PathBuf::from(std::env::var("PACKAGE").expect("PACKAGE names the bound package"));
    let page = include_str!("trial/index.html")
        .replace("{relay}", relay.url.as_str())
        .replace("{machine}", &machine.peer_id().to_string())
        .replace("{raw_alpn}", RAW_ALPN);
    let reported = CancellationToken::new();
    let report = reported.clone();
    let router = axum::Router::new()
        .route("/", get(move || async move { axum::response::Html(page) }))
        .route(
            "/package/{file}",
            get(move |axum::extract::Path(file): axum::extract::Path<String>| {
                let path = package.join(&file);
                async move {
                    let wasm = std::path::Path::new(&file)
                        .extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("wasm"));
                    let kind = if wasm { "application/wasm" } else { "text/javascript" };
                    let bytes = tokio::fs::read(path).await.unwrap_or_default();
                    ([(http::header::CONTENT_TYPE, kind)], bytes)
                }
            }),
        )
        .route(
            "/report",
            post(move |body: String| async move {
                println!("report: {body}");
                report.cancel();
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:8794").await.expect("bound");
    println!("open http://127.0.0.1:8794/");
    axum::serve(listener, router)
        .with_graceful_shutdown(reported.cancelled_owned())
        .await
        .expect("served");
    machine.close().await;
}
