//! A machine's home on Cloudflare: a Durable Object per machine, named by the host the machine is reached at, holding
//! the sockets of the machine and of the devices that reach it, hibernating between their messages. Each socket's
//! attachment keeps where it stands — the challenge it was sent, till it proved its key; then its key — so the home
//! needs no memory of its own across hibernation; a key that comes again displaces the socket it had. A home tells the
//! keys on it to the host that runs it, which asks through its own binding.

use serde::{Deserialize, Serialize};
use worker::{
    Context, Date, DurableObject, Env, Method, Request, Response, Result, State, WebSocket, WebSocketIncomingMessage, WebSocketPair,
    durable_object, event, js_sys::Reflect,
};

use crate::protocol::{self, AdmissionPolicy, Challenge, PeerId, Route};

/// The binding of the homes' namespace, as the Worker's configuration names it.
pub const HOMES: &str = "HOMES";

/// Where a socket stands, as its attachment keeps it.
#[derive(Serialize, Deserialize)]
enum Standing {
    Challenged(Pending),
    // Hibernating sockets attached before this Worker version use this tag.
    Proved([u8; 32]),
    ProvedV2([u8; 32]),
    Closed,
}

impl Standing {
    fn proved_peer(&self) -> Option<(&[u8; 32], &'static str)> {
        match self {
            Self::Proved(peer) => Some((peer, protocol::PROTOCOLS[1])),
            Self::ProvedV2(peer) => Some((peer, protocol::PROTOCOLS[0])),
            Self::Challenged(_) | Self::Closed => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Pending {
    challenge: Challenge,
    home: String,
    token: Option<String>,
    version: String,
}

/// A machine's home.
#[durable_object]
pub struct Home {
    state: State,
    policy: Result<AdmissionPolicy>,
}

impl std::fmt::Debug for Home {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Home").finish_non_exhaustive()
    }
}

impl Home {
    /// The socket of the key `key`, where it is here.
    fn socket_of(&self, key: &PeerId) -> Option<(WebSocket, &'static str)> {
        self.state.get_websockets().into_iter().find_map(|socket| {
            let standing: Standing = socket.deserialize_attachment().ok().flatten()?;
            let (peer, version) = standing.proved_peer()?;
            (peer == key.as_bytes()).then_some((socket, version))
        })
    }

    /// The keys proved on this home now, as their text.
    fn peers(&self) -> Vec<String> {
        let mut peers: Vec<_> = self
            .state
            .get_websockets()
            .into_iter()
            .filter_map(|socket| {
                let standing: Standing = socket.deserialize_attachment().ok().flatten()?;
                let (peer, _) = standing.proved_peer()?;
                PeerId::from_bytes(peer).ok().map(|peer| peer.to_string())
            })
            .collect();
        peers.sort_unstable();
        peers
    }

    /// Takes the client of `socket`'s answer to its challenge: its key proved, and any socket it had before closed.
    fn prove(&self, socket: &WebSocket, pending: &Pending, frame: &[u8]) -> Result<()> {
        let policy = self.policy()?;
        let now = Date::now().as_millis() / 1000;
        let key = match pending
            .challenge
            .authenticate(frame, policy, &pending.home, pending.token.as_deref(), now)
        {
            Ok(key) => key,
            Err(error) => {
                socket.serialize_attachment(Standing::Closed)?;
                socket.send_with_bytes(protocol::denied(&error.to_string()))?;
                return socket.close(Some(1008), Some("authentication denied"));
            }
        };
        if let Some((previous, previous_version)) = self.socket_of(&key) {
            previous.serialize_attachment(Standing::Closed)?;
            if let Some(frame) = protocol::displaced(previous_version) {
                let _ = previous.send_with_bytes(frame);
            }
            let _ = previous.close(Some(1000), Some("peer reconnected"));
        }
        let peer = *key.as_bytes();
        let standing = if pending.version == protocol::PROTOCOLS[0] {
            Standing::ProvedV2(peer)
        } else {
            Standing::Proved(peer)
        };
        socket.serialize_attachment(standing)?;
        socket.send_with_bytes(protocol::confirmed())
    }

    fn policy(&self) -> Result<&AdmissionPolicy> {
        self.policy.as_ref().map_err(|error| error.to_string().into())
    }

    /// Carries the frame `frame` the client of `from` sent: to the key it names, or back to it.
    fn carried(&self, socket: &WebSocket, from: &PeerId, frame: &[u8]) -> Result<()> {
        match protocol::route(from, frame) {
            Ok(Route::Forward { to, frame }) => match self.socket_of(&to) {
                Some((target, _)) => target.send_with_bytes(frame),
                None => socket.send_with_bytes(protocol::gone(&to)),
            },
            Ok(Route::Answer(frame)) => socket.send_with_bytes(frame),
            Err(_) => Ok(()),
        }
    }
}

fn admission_policy(env: &Env) -> Result<AdmissionPolicy> {
    let setting = |name| {
        let value = Reflect::get(env, &wasm_bindgen::JsValue::from_str(name))?;
        if value.is_undefined() {
            return Ok(None);
        }
        value
            .as_string()
            .map(Some)
            .ok_or_else(|| worker::Error::RustError(format!("{name} must be a string")))
    };
    let admission_key = setting("ADMISSION_KEY")?;
    let allowed_peers = setting("ALLOWED_PEERS")?;
    AdmissionPolicy::from_settings(admission_key.as_deref(), allowed_peers.as_deref()).map_err(|error| error.to_string().into())
}

#[expect(clippy::unused_async_trait_impl, reason = "the runtime calls each handler as async")]
impl DurableObject for Home {
    fn new(state: State, env: Env) -> Self {
        Self {
            state,
            policy: admission_policy(&env),
        }
    }

    async fn fetch(&self, request: Request) -> Result<Response> {
        if request.method() != Method::Get {
            return Response::error("method not allowed", 405);
        }
        match request.path().as_str() {
            protocol::PEERS_PATH => return Response::from_json(&self.peers()),
            protocol::PROBE_PATH => return probe(),
            protocol::PORTAL_PATH => return Ok(Response::empty()?.with_status(204)),
            protocol::RELAY_PATH => {}
            _ => return Response::error("no such path", 404),
        }
        let headers = request.headers();
        if !headers.get("Upgrade")?.is_some_and(|value| value.eq_ignore_ascii_case("websocket")) {
            return Response::error("expected WebSocket upgrade", 400);
        }
        let offered = headers.get("Sec-WebSocket-Protocol")?.unwrap_or_default();
        let Some(chosen) = protocol::PROTOCOLS
            .into_iter()
            .find(|protocol| offered.split(',').any(|offer| offer.trim() == *protocol))
        else {
            return Response::error("unsupported relay WebSocket protocol", 400);
        };
        self.policy()?;
        let home = self
            .state
            .id()
            .name()
            .ok_or_else(|| worker::Error::RustError("the relay home must be named".into()))?;
        let url = request.url()?;
        let authorization = headers.get("Authorization")?;
        let token = protocol::admission_token(authorization.as_deref(), url.query().unwrap_or_default());
        let pair = WebSocketPair::new()?;
        self.state.accept_web_socket(&pair.server);
        let challenge = Challenge::new();
        pair.server.serialize_attachment(Standing::Challenged(Pending {
            challenge,
            home,
            token,
            version: chosen.into(),
        }))?;
        pair.server.send_with_bytes(challenge.frame())?;
        let response = Response::from_websocket(pair.client)?;
        response.headers().set("Sec-WebSocket-Protocol", chosen)?;
        Ok(response)
    }

    async fn websocket_message(&self, socket: WebSocket, message: WebSocketIncomingMessage) -> Result<()> {
        let WebSocketIncomingMessage::Binary(frame) = message else {
            return Ok(());
        };
        let Ok(standing) = socket.deserialize_attachment::<Standing>() else {
            return socket.close(Some(1008), Some("invalid connection attachment"));
        };
        match standing {
            Some(Standing::Challenged(pending)) => self.prove(&socket, &pending, &frame),
            Some(Standing::Proved(peer) | Standing::ProvedV2(peer)) => match PeerId::from_bytes(&peer) {
                Ok(from) => self.carried(&socket, &from, &frame),
                Err(_) => socket.close(Some(1011), Some("invalid attached peer")),
            },
            Some(Standing::Closed) | None => Ok(()),
        }
    }

    async fn websocket_close(&self, socket: WebSocket, code: usize, reason: String, _clean: bool) -> Result<()> {
        match code {
            1006 => Ok(()),
            1005 | 1015 => socket.close(None, None::<&str>),
            code => socket.close(u16::try_from(code).ok(), Some(reason)),
        }
    }

    async fn websocket_error(&self, _socket: WebSocket, _error: worker::Error) -> Result<()> {
        Ok(())
    }
}

fn probe() -> Result<Response> {
    let response = Response::ok("")?;
    response.headers().set("access-control-allow-origin", "*")?;
    Ok(response)
}

/// The relay's Worker: a client's WebSocket at `/relay` handed to the home of the host it came to, the probe at
/// `/ping` answered at once — to a page of any origin, as a browser measures its way to the relay by it — and
/// `/generate_204` with no content, so a client knows it is past no captive portal.
#[event(fetch)]
async fn fetch(request: Request, env: Env, _context: Context) -> Result<Response> {
    let url = request.url()?;
    match url.path() {
        protocol::RELAY_PATH => {
            let host = url.host_str().unwrap_or_default().to_owned();
            let home = env.durable_object(HOMES)?.id_from_name(&host)?.get_stub()?;
            home.fetch_with_request(request).await
        }
        protocol::PROBE_PATH => probe(),
        protocol::PORTAL_PATH => Ok(Response::empty()?.with_status(204)),
        _ => Response::error("no such path", 404),
    }
}
