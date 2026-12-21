//! The desktop Nodes relay of one bridged registration (the rules of `conn-panel-browser`'s
//! `nodes_relay.rs`, hosted by the service so a selection and its paired broker connection
//! outlive Commander).
//!
//! - **Target.** The broker and the one selectable `(project_id, instance_id)` come from the
//!   trusted registration alone: the WebSocket endpoint is the registered mounted origin plus
//!   [`NODES_PATH`] (`https` → `wss`, loopback `http` → `ws`, explicit ports kept), and the route
//!   is the registration's [`OrbitRoute`]. A page can name neither.
//! - **Origin.** The broker binds its desktop role to the bridge's own ephemeral origin
//!   (`http://127.0.0.1:<port>`), sent as the WebSocket `Origin` header.
//! - **Gesture.** A target selection needs user input in the panel within
//!   [`GESTURE_WINDOW_MS`] of it, measured on the kernel's monotonic clock
//!   ([`conn_web::monotonic_clock_ms`]) from the moment of the input, never from when its
//!   notice arrived. Each input authorizes one selection.
//! - **Limits.** Control bodies and broker frames are at most [`MAX_CONTROL_BYTES`]; the broker
//!   must connect within [`CONNECT_TIMEOUT`], pair within [`PAIRING`] and keep its lease of
//!   [`LEASE`] with pings.
//! - **Revocation.** [`Relay::revoke`] ends the selection, the pairing, a read in flight and the
//!   broker connection at once.

use crate::overrides::NodesOverrides;
use conn_panel_service_proto::OrbitRoute;
use futures::{SinkExt as _, StreamExt as _};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::tungstenite::{
    Message, client::IntoClientRequest as _, protocol::WebSocketConfig,
};
use tokio_tungstenite::{Connector, connect_async_tls_with_config};
use uuid::Uuid;

/// The fixed broker path under a registered panel's mounted origin.
pub const NODES_PATH: &str = "/__conn/nodes-v1";
/// How long a paired broker keeps its lease without a ping.
pub const LEASE: Duration = Duration::from_secs(8);
/// How long a selection waits for its browser, and a connection for its pairing.
pub const PAIRING: Duration = Duration::from_secs(120);
/// How long the broker connection may take.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Cap on a control request's body and on a broker message or frame.
pub const MAX_CONTROL_BYTES: usize = 512;
/// How long user input authorizes a selection.
pub const GESTURE_WINDOW_MS: u64 = 5_000;
/// Cap on a revocation reason's length.
const MAX_REASON_CHARS: usize = 120;

#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Phase {
    #[default]
    Detached,
    AwaitingBrowser,
    Connecting,
    Offered,
    Ready,
}

/// What `GET /api/desktop-nodes/status` answers.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    state: Phase,
    selection_id: Option<Uuid>,
    browser: Option<Uuid>,
    desktop: Option<Uuid>,
    reason: Option<String>,
    receipt: Option<Value>,
}

impl Status {
    /// Whether a broker connection is being made or held.
    #[must_use]
    pub fn connected(&self) -> bool {
        matches!(
            self.state,
            Phase::Connecting | Phase::Offered | Phase::Ready
        )
    }
}

#[derive(Default)]
struct State {
    /// When the last unused user input happened, on the monotonic clock.
    gesture: Option<u64>,
    selection_deadline: Option<Instant>,
    status: Status,
    stop: Option<oneshot::Sender<()>>,
}

impl State {
    fn detach(&mut self, reason: &str) {
        self.gesture = None;
        self.selection_deadline = None;
        self.stop.take();
        self.status = Status {
            reason: Some(reason.chars().take(MAX_REASON_CHARS).collect()),
            ..Status::default()
        };
    }

    fn expire_selection(&mut self) {
        if self.status.state == Phase::AwaitingBrowser
            && self
                .selection_deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.detach("Selection expired");
        }
    }
}

/// What the registration and the service fixed when the relay was made.
#[derive(Debug, PartialEq, Eq)]
struct Target {
    endpoint: String,
    route: OrbitRoute,
    /// The bridge's own origin, sent to the broker as `Origin`.
    bridge_origin: String,
    nodes_url: String,
}

/// One registration's relay; clones share it.
#[derive(Clone)]
pub struct Relay(Arc<Mutex<State>>, Arc<Target>);

impl std::fmt::Debug for Relay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Relay")
            .field("endpoint", &self.1.endpoint)
            .finish_non_exhaustive()
    }
}

/// The broker endpoint for a registered mounted origin: `wss://` for an `https://` origin,
/// `ws://` for a loopback `http://` dev origin, then the fixed [`NODES_PATH`]. `None` unless
/// `origin` is exactly an origin (no path, query, fragment or credentials) a panel may be
/// registered at.
#[must_use]
pub fn endpoint_for(origin: &str) -> Option<String> {
    if conn_orbit::panels::panel_url_origin(origin).as_deref() != Some(origin) {
        return None;
    }
    let (scheme, authority) = match origin.split_once("://")? {
        ("https", authority) => ("wss", authority),
        ("http", authority) => ("ws", authority),
        _ => return None,
    };
    Some(format!("{scheme}://{authority}{NODES_PATH}"))
}

/// Whether input at `input_ms` still authorizes a selection at `now_ms`: not in the future,
/// and less than [`GESTURE_WINDOW_MS`] ago.
#[must_use]
pub fn gesture_fresh(input_ms: u64, now_ms: u64) -> bool {
    input_ms <= now_ms && now_ms - input_ms < GESTURE_WINDOW_MS
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Selection {
    project_id: u64,
    instance_id: u64,
    browser_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Pair {
    selection_id: Uuid,
    browser_id: Uuid,
}

/// A refused control request: its status and message.
pub type Rejection = (u16, &'static str);
type ReadFuture = Pin<Box<dyn Future<Output = (Value, Value)> + Send>>;

impl Relay {
    /// A relay for one trusted registration: its mounted `origin`, its bound `route`, and the
    /// bridge's own `bridge_origin`. `None` when `origin` cannot name a broker, is the bridge's
    /// own origin, or the route is not positive.
    #[must_use]
    pub fn new(
        origin: &str,
        route: OrbitRoute,
        bridge_origin: &str,
        overrides: &NodesOverrides,
    ) -> Option<Self> {
        if origin == bridge_origin || !route.is_valid() {
            return None;
        }
        let endpoint = endpoint_for(origin)?;
        Some(Self(
            Arc::default(),
            Arc::new(Target {
                endpoint,
                route,
                bridge_origin: bridge_origin.to_owned(),
                nodes_url: overrides.nodes_url.clone(),
            }),
        ))
    }

    /// The broker endpoint this relay connects to.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.1.endpoint
    }

    /// Whether this relay serves exactly `origin`, `route` and `bridge_origin`.
    #[must_use]
    pub fn serves(&self, origin: &str, route: OrbitRoute, bridge_origin: &str) -> bool {
        endpoint_for(origin).as_deref() == Some(self.1.endpoint.as_str())
            && self.1.route == route
            && self.1.bridge_origin == bridge_origin
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// User input in the panel at `input_ms` on the monotonic clock. Recorded only when it is
    /// still fresh at `now_ms`; it keeps its own time, so a late notice never extends it.
    /// Returns whether it was recorded.
    pub fn user_input_at(&self, input_ms: u64, now_ms: u64) -> bool {
        if !gesture_fresh(input_ms, now_ms) {
            return false;
        }
        let mut state = self.state();
        // A newer input replaces an older one, never the other way round.
        state.gesture = Some(state.gesture.map_or(input_ms, |old| old.max(input_ms)));
        true
    }

    /// The relay's status now.
    pub fn status(&self) -> Status {
        let mut state = self.state();
        state.expire_selection();
        state.status.clone()
    }

    /// Ends the gesture, the selection, the pairing, a read in flight and the broker connection.
    pub fn revoke(&self, reason: &str) {
        self.state().detach(reason);
    }

    /// `POST /api/desktop-nodes/{detach,select,pair}` with `body`.
    ///
    /// # Errors
    ///
    /// The status and message the page gets.
    pub fn command(&self, path: &str, body: &[u8]) -> Result<Status, Rejection> {
        self.command_at(path, body, conn_web::monotonic_clock_ms())
    }

    fn command_at(&self, path: &str, body: &[u8], now_ms: u64) -> Result<Status, Rejection> {
        let mut state = self.state();
        state.expire_selection();
        match path {
            "/api/desktop-nodes/detach" => {
                if serde_json::from_slice::<Value>(body).ok() != Some(json!({})) {
                    return Err((400, "Expected an empty object"));
                }
                state.detach("Detached");
            }
            "/api/desktop-nodes/select" => {
                let input: Selection =
                    serde_json::from_slice(body).map_err(|_| (400, "Invalid target selection"))?;
                // Single use: taken whether or not it is still fresh.
                if !state
                    .gesture
                    .take()
                    .is_some_and(|input_ms| gesture_fresh(input_ms, now_ms))
                {
                    return Err((403, "Select a target in the panel"));
                }
                state.stop.take();
                state.selection_deadline = None;
                state.status = Status::default();
                let route = self.1.route;
                if (input.project_id, input.instance_id) != (route.project_id, route.instance_id) {
                    return Err((400, "Unsupported target"));
                }
                let selection = Uuid::new_v4();
                state.selection_deadline = Some(Instant::now() + PAIRING);
                state.status = Status {
                    state: Phase::AwaitingBrowser,
                    selection_id: Some(selection),
                    ..Status::default()
                };
                if let Some(browser) = input.browser_id {
                    self.start(&mut state, selection, browser);
                }
            }
            "/api/desktop-nodes/pair" => {
                let pair: Pair =
                    serde_json::from_slice(body).map_err(|_| (400, "Invalid browser pairing"))?;
                if state.status.state != Phase::AwaitingBrowser
                    || state.status.selection_id != Some(pair.selection_id)
                {
                    return Err((409, "Selection expired or already paired"));
                }
                self.start(&mut state, pair.selection_id, pair.browser_id);
            }
            _ => return Err((404, "Unknown Nodes relay control")),
        }
        Ok(state.status.clone())
    }

    fn start(&self, state: &mut State, selection: Uuid, browser: Uuid) {
        let (stop, cancelled) = oneshot::channel();
        state.stop = Some(stop);
        state.selection_deadline = None;
        state.status.state = Phase::Connecting;
        state.status.browser = Some(browser);
        let relay = self.clone();
        tokio::spawn(async move {
            let reason = session(&relay, selection, browser, cancelled)
                .await
                .err()
                .unwrap_or("Detached");
            relay.update(selection, |s| {
                *s = Status {
                    reason: Some(reason.to_owned()),
                    ..Status::default()
                }
            });
        });
    }

    fn update(&self, id: Uuid, f: impl FnOnce(&mut Status)) -> bool {
        let mut state = self.state();
        if state.status.selection_id != Some(id) {
            return false;
        }
        f(&mut state.status);
        true
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Incoming {
    Hello { id: Uuid },
    Ready {},
    Read { id: Uuid },
    Ping {},
}

fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_CONTROL_BYTES))
        .max_frame_size(Some(MAX_CONTROL_BYTES))
}

async fn session(
    relay: &Relay,
    selection: Uuid,
    browser: Uuid,
    mut stop: oneshot::Receiver<()>,
) -> Result<(), &'static str> {
    let mut request = relay
        .endpoint()
        .into_client_request()
        .map_err(|_| "Invalid relay endpoint")?;
    // The broker binds its desktop role to this actual, ephemeral bridge origin.
    request.headers_mut().insert(
        "Origin",
        relay
            .1
            .bridge_origin
            .parse()
            .map_err(|_| "Invalid bridge origin")?,
    );
    let tls = conn_orbit::gateway::platform_tls_config().map_err(|_| "Desktop TLS unavailable")?;
    let connect = connect_async_tls_with_config(
        request,
        Some(ws_config()),
        false,
        Some(Connector::Rustls(Arc::new(tls))),
    );
    let (socket, _) = tokio::select! {
        biased;
        _ = &mut stop => return Ok(()),
        result = timeout(CONNECT_TIMEOUT, connect) => result
            .map_err(|_| "Connection timed out")?
            .map_err(|_| "Desktop connection failed")?,
    };
    let nodes_url = relay.1.nodes_url.clone();
    run_session(relay, selection, browser, stop, socket, move |id| {
        Box::pin(read_nodes(nodes_url.clone(), id))
    })
    .await
}

async fn run_session<S>(
    relay: &Relay,
    selection: Uuid,
    browser: Uuid,
    mut stop: oneshot::Receiver<()>,
    mut socket: tokio_tungstenite::WebSocketStream<S>,
    mut reader: impl FnMut(Uuid) -> ReadFuture,
) -> Result<(), &'static str>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut phase = Phase::Connecting;
    let mut deadline = Instant::now() + PAIRING;
    let mut read: Option<ReadFuture> = None;
    loop {
        let outgoing = tokio::select! {
            biased;
            _ = &mut stop => {
                let detach = Message::text(r#"{"type":"detach"}"#);
                let _ = timeout(Duration::from_secs(1), socket.send(detach)).await;
                return Ok(());
            }
            () = sleep_until(deadline) => return Err("Session expired"),
            frame = socket.next() => {
                if Instant::now() >= deadline {
                    return Err("Session expired");
                }
                let text = match frame {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Ok(Message::Close(Some(frame)))) => {
                        return Err(match u16::from(frame.code) {
                            4003 => "Wrong session",
                            4004 => "Unknown browser",
                            4008 => "Heartbeat expired",
                            4009 => "Browser already paired",
                            4010 => "Pairing timed out",
                            _ => "Browser disconnected",
                        });
                    }
                    _ => return Err("Browser disconnected"),
                };
                let incoming = serde_json::from_str::<Incoming>(&text)
                    .map_err(|_| "Invalid relay message")?;
                match incoming {
                    Incoming::Hello { id } if phase == Phase::Connecting => {
                        phase = Phase::Offered;
                        let offered = relay.update(selection, |s| {
                            s.state = Phase::Offered;
                            s.desktop = Some(id);
                        });
                        if !offered {
                            return Ok(());
                        }
                        Some(json!({"type":"offer","browser":browser}))
                    }
                    Incoming::Ready {} if phase == Phase::Offered => {
                        phase = Phase::Ready;
                        deadline = Instant::now() + LEASE;
                        if !relay.update(selection, |s| s.state = Phase::Ready) {
                            return Ok(());
                        }
                        None
                    }
                    Incoming::Ping {} if phase == Phase::Ready => {
                        deadline = Instant::now() + LEASE;
                        Some(json!({"type":"pong"}))
                    }
                    Incoming::Read { id } if phase == Phase::Ready && read.is_none() => {
                        if !relay.update(selection, |s| s.receipt = None) {
                            return Ok(());
                        }
                        read = Some(reader(id));
                        None
                    }
                    _ => return Err("Invalid relay sequence"),
                }
            }
            Some((reply, receipt)) = async {
                match read.as_mut() {
                    Some(future) => Some(future.await),
                    None => None,
                }
            }, if read.is_some() => {
                if Instant::now() >= deadline {
                    return Err("Session expired");
                }
                if !relay.update(selection, |s| s.receipt = Some(receipt)) {
                    return Ok(());
                }
                read = None;
                Some(reply)
            }
        };
        if let Some(message) = outgoing {
            tokio::select! {
                biased;
                _ = &mut stop => return Ok(()),
                result = tokio::time::timeout_at(
                    deadline,
                    socket.send(Message::text(message.to_string())),
                ) => result
                    .map_err(|_| "Session expired")?
                    .map_err(|_| "Browser disconnected")?,
            }
        }
    }
}

#[derive(Serialize)]
struct Row {
    name: String,
    state: String,
}

fn display_rows(body: &str) -> Option<Vec<Row>> {
    let value: Value = serde_json::from_str(body).ok()?;
    let rows = value.get("data")?.as_array()?;
    if rows.len() > 2048 {
        return None;
    }
    rows.iter()
        .map(|node| {
            let name = node["name"].as_str()?;
            let state = node["agent"]["state"]
                .as_str()
                .or_else(|| node["status"].as_str())?;
            if [name, state]
                .iter()
                .any(|v| v.is_empty() || v.encode_utf16().count() > 256)
            {
                return None;
            }
            Some(Row {
                name: name.to_owned(),
                state: state.to_owned(),
            })
        })
        .collect()
}

async fn read_nodes(url: String, id: Uuid) -> (Value, Value) {
    let request = conn_api_client::ApiRequest {
        method: "GET".into(),
        url,
        headers: vec![conn_api_client::ApiHeader::new(
            "Accept",
            "application/json",
        )],
        body: None,
        timeout_ms: Some(15_000),
    };
    let result = conn_api_client::send_without_redirects(&request).await;
    if result.status == 200
        && result.error.is_none()
        && !result.truncated
        && let Some(rows) = display_rows(&result.body)
        && let Ok(payload) = serde_json::to_vec(&(id, &rows))
    {
        let digest = format!("{:x}", Sha256::digest(payload));
        return (
            json!({"type":"result","id":id,"rows":rows}),
            json!({"id":id,"count":rows.len(),"digest":digest}),
        );
    }
    let code = if matches!(result.status, 401 | 403) {
        "denied"
    } else {
        "read_failed"
    };
    (
        json!({"type":"error","id":id,"code":code}),
        json!({"id":id,"code":code}),
    )
}

#[cfg(test)]
#[path = "nodes_tests.rs"]
mod tests;
