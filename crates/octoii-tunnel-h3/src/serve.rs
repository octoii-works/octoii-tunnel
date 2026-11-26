use std::convert::Infallible;
use std::future::poll_fn;
use std::sync::{Arc, Mutex};

use bytes::{Buf as _, Bytes};
use futures_util::future::BoxFuture;
use h3::error::{Code, StreamError};
use h3::ext::Protocol;
use http::header::{CONTENT_LENGTH, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_VERSION};
use http::{HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::BodyExt as _;
use octoii_tunnel::{PeerId, ProtocolHandler, Session};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tower_service::Service;

use crate::ALPN;
use crate::body::{Body, Receive};
use crate::socket::{WEBSOCKET_VERSION, valid_request};
use crate::stream::{Stream, bridge};

type SendHalf = h3::server::RequestStream<iroh_h3::SendStream<Bytes>, Bytes>;

/// The authenticated peer from which the request came.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Remote(pub PeerId);

/// A pending RFC 9220 upgrade. Its stream is handed to the first caller after a successful response.
#[derive(Debug, Clone)]
pub struct OnConnect(Arc<Mutex<Option<oneshot::Receiver<Stream>>>>);

impl OnConnect {
    /// Waits for the stream. Call from a separate task so the service can return the response.
    /// Returns `None` if the request was refused, the session closed, or another caller took the stream.
    pub async fn stream(self) -> Option<Stream> {
        let receiver = self.0.lock().ok()?.take()?;
        receiver.await.ok()
    }
}

/// Serves a Tower service over the HTTP/3 ALPN.
#[derive(Debug)]
pub struct H3Handler<S> {
    service: Arc<AsyncMutex<S>>,
}

impl<S> H3Handler<S> {
    /// Wraps the service so it can be registered with the tunnel router.
    pub fn new(service: S) -> Self {
        Self {
            service: Arc::new(AsyncMutex::new(service)),
        }
    }
}

impl<S, B> ProtocolHandler for H3Handler<S>
where
    S: Service<Request<Body>, Response = Response<B>, Error = Infallible> + Send + 'static,
    S::Future: Send + 'static,
    B: http_body::Body + Send + 'static,
    B::Data: Send,
{
    fn handle(&self, session: Session) -> BoxFuture<'static, ()> {
        Box::pin(serve(session, self.service.clone()))
    }
}

async fn serve<S, B>(session: Session, service: Arc<AsyncMutex<S>>)
where
    S: Service<Request<Body>, Response = Response<B>, Error = Infallible> + Send + 'static,
    S::Future: Send + 'static,
    B: http_body::Body + Send + 'static,
    B::Data: Send,
{
    if session.alpn() != ALPN {
        session.close(0, b"expected the h3 ALPN");
        return;
    }
    let connection = h3::server::builder()
        .enable_extended_connect(true)
        .build::<_, Bytes>(iroh_h3::Connection::new(session.iroh_connection().clone()))
        .await;
    let Ok(mut http) = connection else { return };
    while let Ok(Some(resolver)) = http.accept().await {
        let service = service.clone();
        let session = session.clone();
        n0_future::task::spawn(async move {
            if let Ok((request, stream)) = resolver.resolve_request().await {
                let (send, receive) = stream.split();
                let _ = answer(request, send, receive, session, &service).await;
            }
        });
    }
}

async fn answer<S, B>(
    request: Request<()>,
    mut send: SendHalf,
    receive: Receive,
    session: Session,
    service: &AsyncMutex<S>,
) -> Result<(), StreamError>
where
    S: Service<Request<Body>, Response = Response<B>, Error = Infallible>,
    B: http_body::Body,
{
    if request.method() != Method::CONNECT {
        let response = call(service, request.map(|()| Body::streaming(receive)), session.peer()).await;
        let (head, body) = response.into_parts();
        send.send_response(Response::from_parts(head, ())).await?;
        return send_body(send, body).await;
    }

    if request.extensions().get::<Protocol>() != Some(&Protocol::WEBSOCKET) {
        return reject(send, StatusCode::NOT_IMPLEMENTED).await;
    }
    if !valid_request(request.headers()) {
        return reject(send, StatusCode::BAD_REQUEST).await;
    }

    let (connected, upgraded) = oneshot::channel();
    let mut request = request.map(|()| Body::empty());
    request.extensions_mut().insert(OnConnect(Arc::new(Mutex::new(Some(upgraded)))));
    let response = call(service, request, session.peer()).await;
    let (mut head, body) = response.into_parts();
    if head.status.is_success() {
        head.headers.remove(CONTENT_LENGTH);
        head.headers.remove(SEC_WEBSOCKET_ACCEPT);
        send.send_response(Response::from_parts(head, ())).await?;
        let _ = connected.send(bridge(send, receive, session));
        return Ok(());
    }
    drop(connected);
    drop(receive);
    send.send_response(Response::from_parts(head, ())).await?;
    send_body(send, body).await
}

async fn call<S, B>(service: &AsyncMutex<S>, mut request: Request<Body>, peer: PeerId) -> Response<B>
where
    S: Service<Request<Body>, Response = Response<B>, Error = Infallible>,
{
    request.extensions_mut().insert(Remote(peer));
    let response = {
        let mut service = service.lock().await;
        let Ok(()) = poll_fn(|cx| service.poll_ready(cx)).await;
        service.call(request)
    };
    let Ok(response) = response.await;
    response
}

async fn send_body<B: http_body::Body>(mut send: SendHalf, body: B) -> Result<(), StreamError> {
    let mut body = std::pin::pin!(body.map_err(drop));
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            send.stop_stream(Code::H3_INTERNAL_ERROR);
            return Ok(());
        };
        match frame.into_data() {
            Ok(mut data) => send.send_data(data.copy_to_bytes(data.remaining())).await?,
            Err(frame) => {
                if let Ok(trailers) = frame.into_trailers() {
                    send.send_trailers(trailers).await?;
                    break;
                }
            }
        }
    }
    send.finish().await
}

async fn reject(mut send: SendHalf, status: StatusCode) -> Result<(), StreamError> {
    let mut response = Response::new(());
    *response.status_mut() = status;
    if status == StatusCode::BAD_REQUEST {
        response
            .headers_mut()
            .insert(SEC_WEBSOCKET_VERSION, HeaderValue::from_static(WEBSOCKET_VERSION));
    }
    send.send_response(response).await?;
    send.finish().await
}
