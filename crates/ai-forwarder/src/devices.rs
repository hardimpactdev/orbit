//! The services door's device routes: how an agent in a Linux Instance uses the devices of a Mac it cannot reach.
//!
//! - `GET /api/v1/devices/nodes` answers the Macs the Instance's agents may use ([`node_devices_list`]).
//! - `POST /api/v1/devices/nodes/{node}` takes one [`Request`] and answers its [`Reply`], the frames of the Mac's own
//!   device relay ([`device_relay`]). Nothing else passes: the door parses and writes every frame itself.
//!
//! The door asks the Hub for an `agent` token before every operation, as the host node with its proof and the
//! authenticated Instance's ID. The Hub's answer is both the permission for that operation and the only source of the
//! Mac's address. The door spends a token to open a connection and drops the token of an operation on an open session.
//! No answer to the Instance holds a token or an address.
//!
//! A session lives on the connection that opened it, so the door keeps that connection and gives the Instance an ID of
//! its own for it. A refusal by the Hub ends the Instance's sessions on that Mac.

use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use futures::{SinkExt as _, StreamExt as _};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{
    Method, Request as HttpRequest, StatusCode, Uri,
    body::Bytes,
    header::{self, HeaderValue},
};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use orbit_hub_operations::{
    device_relay::{self, DeviceScope, RelayError, Reply, Request},
    node_devices_list, node_devices_token,
};
use orbit_hub_shared_operations::Reply as HubReply;
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot},
    time::Instant,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message, client::IntoClientRequest as _, error::Error as SocketError,
        protocol::WebSocketConfig,
    },
};

use crate::NODE_PROOF;

const ROOT: &str = "/api/v1/devices/nodes";
/// The largest request an Instance sends: one [`Request`] with its text.
pub(crate) const MAX_REQUEST: usize = 64 * 1024;
/// The largest frame a Mac answers: a screenshot.
const MAX_FRAME: usize = 32 * 1024 * 1024;
const MAX_HUB_ANSWER: usize = 1024 * 1024;
const HUB_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
/// Opening a session can boot the device first.
const SESSION_TIMEOUT: Duration = Duration::from_mins(5);
/// How long a session stays open without an operation.
const IDLE: Duration = Duration::from_mins(30);
const MAX_SESSIONS: usize = 8;

/// A request the device routes admit.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DeviceRoute {
    /// The Macs the Instance's agents may use.
    Nodes,
    /// One operation on the named Mac.
    Operate(String),
}

/// Admits the two device routes in origin form, without a query.
pub(crate) fn route(method: &Method, uri: &Uri) -> Option<DeviceRoute> {
    if uri.authority().is_some() || uri.query().is_some() {
        return None;
    }
    let rest = uri.path().strip_prefix(ROOT)?;
    match (method, rest.strip_prefix('/')) {
        (&Method::GET, None) if rest.is_empty() => Some(DeviceRoute::Nodes),
        (&Method::POST, Some(node))
            if (1..=63).contains(&node.len())
                && node
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') =>
        {
            Some(DeviceRoute::Operate(node.to_owned()))
        }
        _ => None,
    }
}

/// Why the door answers no reply: the status and stable code it answers instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refused(pub(crate) StatusCode, pub(crate) &'static str);

const INVALID: Refused = Refused(StatusCode::BAD_REQUEST, "devices.request_invalid");
const LIMIT: Refused = Refused(StatusCode::TOO_MANY_REQUESTS, "devices.session_limit");
const HUB: Refused = Refused(StatusCode::BAD_GATEWAY, "devices.hub_unavailable");
const RELAY: Refused = Refused(StatusCode::BAD_GATEWAY, "devices.relay_unavailable");

/// Who the door acts for: the authenticated Instance, and how to reach the Hub as its host.
pub(crate) struct Caller {
    pub(crate) instance: i64,
    pub(crate) origin: SocketAddr,
    pub(crate) proof: HeaderValue,
}

/// The device routes' state: the sessions Instances hold open.
pub(crate) struct Devices {
    hub: Client<HttpConnector, Full<Bytes>>,
    sessions: Sessions,
    port: u16,
}

impl Devices {
    pub(crate) fn new() -> Self {
        Self::at(device_relay::PORT)
    }

    /// Admits a relay on `port` only.
    fn at(port: u16) -> Self {
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(Duration::from_secs(5)));
        Self {
            hub: Client::builder(TokioExecutor::new()).build(connector),
            sessions: Sessions::default(),
            port,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_relay(port: u16) -> Self {
        Self::at(port)
    }

    /// The Macs `caller`'s agents may use, as the Hub filters them.
    pub(crate) async fn nodes(&self, caller: &Caller) -> Result<Vec<u8>, Refused> {
        let (status, body) = self
            .ask_hub(caller, Method::GET, node_devices_list::OPERATION.path)
            .await?;
        match node_devices_list::decode(status, &body) {
            Ok(HubReply::Answer(nodes)) => {
                serde_json::to_vec(&node_devices_list::to_body(&nodes)).map_err(|_| HUB)
            }
            Ok(HubReply::Refusal(code, _)) => Err(refusal(code)),
            Err(_) => Err(HUB),
        }
    }

    /// Runs the one operation in `body` on `node`.
    pub(crate) async fn operate(
        &self,
        caller: &Caller,
        node: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, Refused> {
        let request: Request = serde_json::from_slice(body).map_err(|_| INVALID)?;
        let grant = match self.grant(caller, node).await {
            Ok(grant) => grant,
            Err(GrantError::Refused(refused)) => {
                self.sessions.end(caller.instance, node);
                tracing::warn!(
                    instance = caller.instance,
                    node,
                    code = refused.1,
                    "device operation refused"
                );
                return Err(refused);
            }
            Err(GrantError::Unavailable) => return Err(HUB),
        };
        let reply = match &request {
            Request::Inventory {} => {
                let mut relay = Relay::connect(&grant).await?;
                let reply = relay.ask(&request).await?;
                relay.close().await;
                reply
            }
            Request::Session { .. } => {
                let key = Key {
                    instance: caller.instance,
                    node: node.to_owned(),
                    endpoint: grant.endpoint,
                };
                self.open(key, &grant, &request).await?
            }
            Request::Action { session_id, .. }
            | Request::Screenshot { session_id }
            | Request::Close { session_id } => {
                let session_id = session_id.clone();
                let key = Key {
                    instance: caller.instance,
                    node: node.to_owned(),
                    endpoint: grant.endpoint,
                };
                self.on_session(&key, &session_id, request).await?
            }
        };
        serde_json::to_vec(&reply).map_err(|_| RELAY)
    }

    async fn open(&self, key: Key, grant: &Grant, request: &Request) -> Result<Reply, Refused> {
        if !self.sessions.has_room(key.instance) {
            return Err(LIMIT);
        }
        let mut relay = Relay::connect(grant).await?;
        match relay.ask(request).await? {
            Reply::Session {
                session_id,
                width,
                height,
            } => Ok(Reply::Session {
                session_id: self.sessions.hold(key, session_id, relay)?,
                width,
                height,
            }),
            refused => Ok(refused),
        }
    }

    async fn on_session(
        &self,
        key: &Key,
        session_id: &str,
        mut request: Request,
    ) -> Result<Reply, Refused> {
        let missing = Reply::Error {
            error: RelayError::SessionNotFound,
        };
        let Some((relay_id, commands)) = self.sessions.find(key, session_id) else {
            return Ok(missing);
        };
        if let Request::Action { session_id, .. }
        | Request::Screenshot { session_id }
        | Request::Close { session_id } = &mut request
        {
            *session_id = relay_id;
        }
        let (reply, answered) = oneshot::channel();
        if commands.send(Command { request, reply }).await.is_err() {
            return Ok(missing);
        }
        // A session that ends first drops the command unanswered.
        answered.await.unwrap_or(Ok(missing))
    }

    /// The Hub's permission for one operation of `caller` on `node`, and what a new connection needs.
    async fn grant(&self, caller: &Caller, node: &str) -> Result<Grant, GrantError> {
        let path = format!(
            "{}?scope={}",
            node_devices_token::OPERATION.path.replace("{node}", node),
            DeviceScope::Agent.as_str()
        );
        let (status, body) = self
            .ask_hub(caller, Method::POST, &path)
            .await
            .map_err(|_| GrantError::Unavailable)?;
        match node_devices_token::decode(status, &body) {
            Ok(HubReply::Answer(answer)) => {
                let mut bearer = HeaderValue::from_str(&format!("Bearer {}", answer.token))
                    .map_err(|_| GrantError::Unavailable)?;
                bearer.set_sensitive(true);
                Ok(Grant {
                    bearer,
                    endpoint: endpoint(&answer.url, self.port).ok_or(GrantError::Unavailable)?,
                })
            }
            Ok(HubReply::Refusal(code, _)) => Err(GrantError::Refused(refusal(code))),
            Err(_) => Err(GrantError::Unavailable),
        }
    }

    /// One Hub request with nothing of the guest's in it but the authenticated Instance and the checked path.
    async fn ask_hub(
        &self,
        caller: &Caller,
        method: Method,
        path: &str,
    ) -> Result<(u16, Bytes), Refused> {
        let request = HttpRequest::builder()
            .method(method)
            .uri(format!("http://{}{path}", caller.origin))
            .header(NODE_PROOF, caller.proof.clone())
            .header("x-orbit-instance", caller.instance)
            .body(Full::default())
            .map_err(|_| HUB)?;
        let exchange = async {
            let response = self.hub.request(request).await.map_err(|_| HUB)?;
            let status = response.status().as_u16();
            let body = Limited::new(response.into_body(), MAX_HUB_ANSWER)
                .collect()
                .await
                .map_err(|_| HUB)?;
            Ok((status, body.to_bytes()))
        };
        tokio::time::timeout(HUB_TIMEOUT, exchange)
            .await
            .map_err(|_| HUB)?
    }
}

/// A Hub refusal as the door passes it on: its status and code, never its details, which name nodes.
fn refusal(code: &'static orbit_hub_shared_operations::ErrorCode) -> Refused {
    StatusCode::from_u16(code.status).map_or(HUB, |status| Refused(status, code.code))
}

enum GrantError {
    /// The Hub does not allow the operation now.
    Refused(Refused),
    /// The Hub gave no answer the operation documents.
    Unavailable,
}

struct Grant {
    bearer: HeaderValue,
    endpoint: SocketAddr,
}

/// The relay the Hub names: plain HTTP to an IPv4 address on the relay's own port, and nothing more.
fn endpoint(url: &str, port: u16) -> Option<SocketAddr> {
    let (address, named) = url.strip_prefix("http://")?.split_once(':')?;
    let address: Ipv4Addr = address.parse().ok()?;
    (named.parse() == Ok(port)).then(|| (address, port).into())
}

/// One authenticated connection to a Mac's device relay.
struct Relay {
    socket: WebSocketStream<TcpStream>,
}

impl Relay {
    async fn connect(grant: &Grant) -> Result<Self, Refused> {
        let mut request = format!("ws://{}{}", grant.endpoint, device_relay::PATH)
            .into_client_request()
            .map_err(|_| RELAY)?;
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, grant.bearer.clone());
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME))
            .max_frame_size(Some(MAX_FRAME));
        let connect = async {
            let stream = TcpStream::connect(grant.endpoint).await?;
            stream.set_nodelay(true)?;
            tokio_tungstenite::client_async_with_config(request, stream, Some(config)).await
        };
        // The error could quote the handshake, so only that it failed leaves here.
        match tokio::time::timeout(CONNECT_TIMEOUT, connect).await {
            Ok(Ok((socket, _))) => Ok(Self { socket }),
            Ok(Err(_)) | Err(_) => Err(RELAY),
        }
    }

    /// Sends `request` and reads its reply. After an error the connection is out of step and must end.
    async fn ask(&mut self, request: &Request) -> Result<Reply, Refused> {
        let limit = match request {
            Request::Session { .. } => SESSION_TIMEOUT,
            _ => REPLY_TIMEOUT,
        };
        let exchange = async {
            let text = serde_json::to_string(request).map_err(|_| RELAY)?;
            self.socket
                .send(Message::text(text))
                .await
                .map_err(|_| RELAY)?;
            loop {
                match self.socket.next().await {
                    Some(Ok(Message::Text(text))) => {
                        return serde_json::from_str(text.as_str())
                            .ok()
                            .filter(|reply| answers(request, reply))
                            .ok_or(RELAY);
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    _ => return Err(RELAY),
                }
            }
        };
        tokio::time::timeout(limit, exchange)
            .await
            .map_err(|_| RELAY)?
    }

    async fn close(mut self) {
        let _: Result<Result<(), SocketError>, _> =
            tokio::time::timeout(Duration::from_secs(1), self.socket.close(None)).await;
    }
}

/// Whether `reply` is one the relay may send to `request`.
fn answers(request: &Request, reply: &Reply) -> bool {
    matches!(
        (request, reply),
        (_, Reply::Error { .. })
            | (Request::Inventory {}, Reply::Inventory { .. })
            | (Request::Session { .. }, Reply::Session { .. })
            | (Request::Screenshot { .. }, Reply::Screenshot { .. })
            | (
                Request::Action { .. } | Request::Close { .. },
                Reply::Done {}
            )
    )
}

/// Whose session it is and where it runs. All three must match for an operation to reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Key {
    instance: i64,
    node: String,
    endpoint: SocketAddr,
}

struct Session {
    key: Key,
    /// The relay's name for the session, unique on its own connection only.
    relay_id: String,
    commands: mpsc::Sender<Command>,
}

struct Command {
    request: Request,
    reply: oneshot::Sender<Result<Reply, Refused>>,
}

/// The open sessions by the ID their Instance holds. Removing one ends its connection.
#[derive(Clone, Default)]
struct Sessions(Arc<Mutex<HashMap<String, Session>>>);

impl Sessions {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Session>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn has_room(&self, instance: i64) -> bool {
        room(&self.lock(), instance)
    }

    /// Keeps `relay` for its session and returns the ID the Instance uses.
    fn hold(&self, key: Key, relay_id: String, relay: Relay) -> Result<String, Refused> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let (commands, received) = mpsc::channel(1);
        {
            let mut open = self.lock();
            // Another open may have taken the last place meanwhile.
            if !room(&open, key.instance) {
                return Err(LIMIT);
            }
            open.insert(
                id.clone(),
                Session {
                    key,
                    relay_id,
                    commands,
                },
            );
        }
        let (sessions, held) = (self.clone(), id.clone());
        tokio::spawn(async move {
            serve(relay, received).await;
            sessions.lock().remove(&held);
        });
        Ok(id)
    }

    fn find(&self, key: &Key, id: &str) -> Option<(String, mpsc::Sender<Command>)> {
        self.lock()
            .get(id)
            .filter(|session| session.key == *key)
            .map(|session| (session.relay_id.clone(), session.commands.clone()))
    }

    /// Ends every session of `instance` on `node`.
    fn end(&self, instance: i64, node: &str) {
        self.lock()
            .retain(|_, session| session.key.instance != instance || session.key.node != node);
    }
}

fn room(open: &HashMap<String, Session>, instance: i64) -> bool {
    open.values()
        .filter(|session| session.key.instance == instance)
        .count()
        < MAX_SESSIONS
}

/// Runs a session's operations in order until it is closed, refused, idle or its connection ends. It reads the
/// connection between operations too, so a Mac that ends it is noticed and its pings are answered.
async fn serve(mut relay: Relay, mut commands: mpsc::Receiver<Command>) {
    let mut idle = Instant::now() + IDLE;
    loop {
        let command = tokio::select! {
            command = commands.recv() => command,
            frame = relay.socket.next() => match frame {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                _ => None,
            },
            () = tokio::time::sleep_until(idle) => None,
        };
        let Some(Command { request, reply }) = command else {
            break;
        };
        let answer = relay.ask(&request).await;
        let ended = answer.is_err()
            || matches!(
                (&request, &answer),
                (Request::Close { .. }, Ok(Reply::Done {}))
            );
        let _ = reply.send(answer);
        if ended {
            break;
        }
        idle = Instant::now() + IDLE;
    }
    relay.close().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn admitted(method: &str, uri: &str) -> Option<DeviceRoute> {
        route(&method.parse().unwrap(), &uri.parse().unwrap())
    }

    #[test]
    fn devices_forwarder_admits_exactly_its_two_routes() {
        assert_eq!(admitted("GET", ROOT), Some(DeviceRoute::Nodes));
        assert_eq!(
            admitted("POST", "/api/v1/devices/nodes/mini_2"),
            Some(DeviceRoute::Operate("mini_2".into()))
        );
        for (method, uri) in [
            ("POST", ROOT),
            ("GET", "/api/v1/devices/nodes/"),
            ("GET", "/api/v1/devices/nodes/mini"),
            ("GET", "/api/v1/devices/nodesmini"),
            ("GET", "/api/v1/devices/nodes?limit=1"),
            ("POST", "/api/v1/devices/nodes/mini?scope=operate"),
            ("POST", "/api/v1/devices/nodes/mini/token"),
            ("POST", "/api/v1/devices/nodes/.."),
            ("POST", "/api/v1/devices/nodes/%6dini"),
            ("POST", "/api/v1/devices/nodes/mini:3790"),
            ("POST", "http://10.0.0.9:3790/api/v1/devices/nodes/mini"),
            ("GET", "http://hub.orbit/api/v1/devices/nodes"),
            ("POST", "/api/v1/nodes/mini/devices/token"),
            ("GET", "/api/v1/nodes"),
            ("GET", device_relay::PATH),
        ] {
            assert_eq!(admitted(method, uri), None, "{method} {uri}");
        }
    }

    #[test]
    fn devices_forwarder_dials_only_a_relay_address() {
        assert_eq!(
            endpoint("http://10.44.0.9:3790", 3790),
            Some("10.44.0.9:3790".parse().unwrap())
        );
        for url in [
            "http://10.44.0.9",
            "http://10.44.0.9:80",
            "https://10.44.0.9:3790",
            "http://mini:3790",
            "http://10.44.0.9:3790/v1",
            "http://user@10.44.0.9:3790",
            "http://[::1]:3790",
        ] {
            assert_eq!(endpoint(url, 3790), None, "{url}");
        }
    }
}
