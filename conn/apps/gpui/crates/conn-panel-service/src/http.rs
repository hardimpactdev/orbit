//! One session's loopback HTTP/1.1 bridge on `127.0.0.1:<port>` (the rules of
//! `conn-panel-browser`'s `web_bridge.rs`).
//!
//! - Every connection gets one request and `Connection: close`. The head (request line and
//!   headers) is capped at [`MAX_HEAD_BYTES`]: a longer one gets `431`, an ill-formed one `400`.
//!   The head and any body must arrive within [`HttpLimits::read_timeout`] each, measured from
//!   the start, so a client trickling bytes cannot extend it: `408`, then close.
//! - `OPTIONS` preflights admit `http://localhost:*`, `http://127.0.0.1:*`, `http://[::1]:*` and
//!   the mounted origin, without a token.
//! - `GET /panels/<id>/...` serves the session's static files without a token (Chromium loads
//!   them directly); a remote session has none.
//! - Every other route needs `Authorization: Bearer <token>` (compared in constant time) and the
//!   origin rule: no `Origin` (a native caller holding the token) or exactly the mounted origin.
//!   A loopback origin CORS admits is still refused here unless it is the mounted origin.
//! - `GET /health` answers `{"ok":true,"panel":"api"}`. `POST /api/send`, `GET`/`POST
//!   /api/requests`, `GET /conn/events`, the forwarded `POST /conn/rpc`,
//!   `/conn/pull-requests/diff` and `/conn/host-action`, `POST /mcp` ([`crate::mcp`]) and the
//!   Nodes relay's `/api/desktop-nodes/*` ([`crate::nodes`]) are served by `routes`. The Nodes
//!   relay also requires the mounted origin explicitly (no `Origin` is refused) and reads at most
//!   512 bytes of body.
//! - A route that uses the body reads it whole (at most [`MAX_BODY_BYTES`], `413` past it); any
//!   other body is drained before the answer.

use crate::mcp::McpHost;
use crate::nodes::{self, Relay};
use crate::relay::RelayShared;
use crate::requests::{Access, Ambiguous, store_path};
use crate::routes::{self, ForwardRoute};
use crate::sse::SseHub;
use crate::static_files::{self, StaticError, StaticRoot};
use conn_panel_service_proto::{BridgeSessionId, SessionConfig};
use std::collections::HashSet;
use std::fmt;
use std::fs::File;
use std::io::{self, Read as _};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};

/// Cap on the request head (request line and headers).
pub const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Cap on a request body the bridge reads.
pub const MAX_BODY_BYTES: usize = 25 * 1024 * 1024;
/// How long the head, and then the body, may take to arrive.
pub const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a response may take to write.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Connections one session serves at once; more wait for a slot.
const MAX_CONNECTIONS: usize = 128;
pub(crate) const JSON: &str = "application/json; charset=utf-8";

/// The bridge's limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HttpLimits {
    /// Cap on the request head.
    pub max_head_bytes: usize,
    /// How long the head, and then the body, may take to arrive.
    pub read_timeout: Duration,
    /// How long a response may take to write.
    pub write_timeout: Duration,
}

impl Default for HttpLimits {
    fn default() -> Self {
        Self {
            max_head_bytes: MAX_HEAD_BYTES,
            read_timeout: READ_TIMEOUT,
            write_timeout: WRITE_TIMEOUT,
        }
    }
}

/// A session configuration the service refuses.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("invalid session configuration: {0}")]
pub struct ConfigError(pub String);

/// Checks a shell's session configuration before anything is served with it.
///
/// # Errors
///
/// [`ConfigError`] for an empty or path-like panel id, a remote panel with a static root or
/// entry, an entry without a root (or the reverse), an entry that is not a clean relative path,
/// a static root that is not an absolute directory, or a mounted origin that is not a bare
/// `http(s)://host[:port]` origin.
pub fn validate_config(config: &SessionConfig) -> Result<(), ConfigError> {
    let invalid = |why: &str| Err(ConfigError(why.to_owned()));
    let id = config.panel_id.as_str();
    if id.is_empty()
        || id.len() > 128
        || id == "."
        || id == ".."
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return invalid("the panel id must be 1-128 of [A-Za-z0-9._-]");
    }
    if config.is_remote && (config.static_root.is_some() || config.entry_rel_path.is_some()) {
        return invalid("a remote panel gets no static root or entry");
    }
    match (&config.static_root, &config.entry_rel_path) {
        (None, None) => {}
        (Some(root), Some(entry)) => {
            if !root.is_absolute() {
                return invalid("the static root must be absolute");
            }
            match std::fs::canonicalize(root) {
                Ok(canonical) if canonical.is_dir() => {}
                _ => return invalid("the static root is not a directory"),
            }
            match static_files::clean_relative(entry) {
                Some(segments) if !segments.is_empty() => {}
                _ => return invalid("the entry must be a clean relative path"),
            }
        }
        _ => return invalid("a static root and its entry come together"),
    }
    if let Some(origin) = &config.mounted_origin
        && !is_bare_origin(origin)
    {
        return invalid("the mounted origin must be a bare http(s) origin");
    }
    if let Some(origin) = &config.requests_origin
        && !is_bare_origin(origin)
    {
        return invalid("the requests origin must be a bare http(s) origin");
    }
    if let Some(root) = &config.requests_store_root
        && (!root.is_absolute()
            || root
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir)))
    {
        return invalid("the requests store root must be an absolute path");
    }
    // A release build refuses a store of the session's choosing: fail closed, never fall back.
    crate::overrides::mcp_store_path_for_build(config)
        .map_err(|err| ConfigError(err.to_string()))?;
    if config.nodes_route.is_some_and(|route| !route.is_valid()) {
        return invalid("the Nodes route ids must be positive");
    }
    if let Some(root) = config
        .mcp_context
        .as_ref()
        .and_then(|context| context.workspace_root.as_ref())
        && !root.is_absolute()
    {
        return invalid("the MCP workspace root must be an absolute path");
    }
    Ok(())
}

/// `http://host[:port]` or `https://host[:port]`, nothing more.
fn is_bare_origin(origin: &str) -> bool {
    let Some(rest) = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
    else {
        return false;
    };
    !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
}

/// What a session serves, resolved from its configuration.
#[derive(Debug)]
pub(crate) struct Served {
    /// The configuration, as the shell last set it.
    pub(crate) config: SessionConfig,
    /// The one origin the authenticated routes serve.
    pub(crate) mounted_origin: String,
    /// Origins CORS admits beyond loopback.
    cors_allowed: HashSet<String>,
    static_root: Option<StaticRoot>,
    /// The saved-requests store and the one page origin `/api/requests` serves.
    pub(crate) requests: Option<(Access, String)>,
}

impl Served {
    fn new(config: &SessionConfig, port: u16, previous: Option<&Served>) -> Self {
        let own = format!("http://127.0.0.1:{port}");
        let static_root = match (&config.static_root, &config.entry_rel_path) {
            (Some(root), Some(entry)) if !config.is_remote => Some(StaticRoot {
                root_dir: root.clone(),
                entry_rel_path: entry.clone(),
            }),
            _ => None,
        };
        // The same store keeps its scope and its `used` mark across updates.
        let requests = store_path(config).map(|path| {
            let access = previous
                .and_then(|served| served.requests.as_ref())
                .filter(|(access, _)| access.path == path)
                .map_or_else(|| Access::new(path), |(access, _)| access.clone());
            let origin = config
                .requests_origin
                .clone()
                .unwrap_or_else(|| own.clone());
            (access, origin)
        });
        Self {
            config: config.clone(),
            mounted_origin: config.mounted_origin.clone().unwrap_or(own),
            cors_allowed: config.mounted_origin.iter().cloned().collect(),
            static_root,
            requests,
        }
    }

    /// Whether a page at `origin` is still admitted to the event streams.
    pub(crate) fn admits_events(&self, origin: Option<&str>) -> bool {
        self.config.capabilities.api_send && origin_served(origin, &self.mounted_origin)
    }
}

/// One session's state its bridge and the core share.
pub(crate) struct SessionShared {
    pub(crate) session_id: BridgeSessionId,
    port: u16,
    token: Arc<str>,
    served: RwLock<Arc<Served>>,
    pub(crate) sse: SseHub,
    pub(crate) relay: Arc<RelayShared>,
    /// Whether the active shell holds the session.
    attached: AtomicBool,
    /// The MCP host while the session holds the bridge switch.
    mcp: RwLock<Option<McpHost>>,
    /// The Nodes relay of a trusted registration route.
    nodes: RwLock<Option<Relay>>,
}

impl SessionShared {
    /// What the session serves now.
    pub(crate) fn served(&self) -> Arc<Served> {
        Arc::clone(&self.served.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Whether the active shell holds the session.
    pub(crate) fn attached(&self) -> bool {
        self.attached.load(Ordering::Acquire)
    }

    /// The MCP host, if the session has one.
    pub(crate) fn mcp(&self) -> Option<McpHost> {
        self.mcp
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The Nodes relay, if the session has one.
    pub(crate) fn nodes(&self) -> Option<Relay> {
        self.nodes
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// A running bridge. Dropping it stops the bridge and every connection it serves.
pub struct BridgeServer {
    shared: Arc<SessionShared>,
    task: JoinHandle<()>,
}

impl fmt::Debug for BridgeServer {
    // The bearer token never reaches a log.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeServer")
            .field("session_id", &self.shared.session_id)
            .field("port", &self.shared.port)
            .field("token", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl BridgeServer {
    /// Binds `127.0.0.1:0` and serves `config` (checked with [`validate_config`] first) with a
    /// fresh 256-bit token. Call inside a Tokio runtime.
    ///
    /// # Errors
    ///
    /// The error from reading the token's random bytes or binding.
    pub(crate) async fn start(
        config: &SessionConfig,
        limits: HttpLimits,
        session_id: BridgeSessionId,
        relay: Arc<RelayShared>,
    ) -> io::Result<Self> {
        let token: Arc<str> = random_token_hex()?.into();
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let port = listener.local_addr()?.port();
        let served = Served::new(config, port, None);
        if let Some((access, _)) = &served.requests {
            access.apply(config.requests_scope.as_ref(), &relay.stores);
        }
        let shared = Arc::new(SessionShared {
            session_id,
            port,
            token,
            served: RwLock::new(Arc::new(served)),
            sse: SseHub::default(),
            relay,
            attached: AtomicBool::new(true),
            mcp: RwLock::new(None),
            nodes: RwLock::new(None),
        });
        let task = tokio::spawn(serve(listener, Arc::clone(&shared), limits));
        Ok(Self { shared, task })
    }

    /// The bridge's port on `127.0.0.1`.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.shared.port
    }

    /// The bearer token, 64 lowercase hex digits.
    #[must_use]
    pub fn bearer_token(&self) -> &str {
        &self.shared.token
    }

    pub(crate) fn shared(&self) -> &SessionShared {
        &self.shared
    }

    /// The bridge's own origin, `http://127.0.0.1:<port>`.
    #[must_use]
    pub fn own_origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.shared.port)
    }

    /// Records whether the active shell holds the session.
    pub(crate) fn set_attached(&self, attached: bool) {
        self.shared.attached.store(attached, Ordering::Release);
    }

    /// Replaces the MCP host; returns the one it replaced, for its teardown.
    pub(crate) fn replace_mcp(&self, host: Option<McpHost>) -> Option<McpHost> {
        std::mem::replace(
            &mut *self
                .shared
                .mcp
                .write()
                .unwrap_or_else(PoisonError::into_inner),
            host,
        )
    }

    /// Replaces the Nodes relay; returns the one it replaced.
    pub(crate) fn replace_nodes(&self, relay: Option<Relay>) -> Option<Relay> {
        std::mem::replace(
            &mut *self
                .shared
                .nodes
                .write()
                .unwrap_or_else(PoisonError::into_inner),
            relay,
        )
    }

    /// Whether `config` may replace the current one: a project id the session holds is never
    /// re-keyed under another environment.
    ///
    /// # Errors
    ///
    /// [`Ambiguous`] when it would be.
    pub fn check_update(&self, config: &SessionConfig) -> Result<(), Ambiguous> {
        let served = self.shared.served();
        match (&served.requests, store_path(config)) {
            (Some((access, _)), Some(path)) if access.path == path => {
                access.check(config.requests_scope.as_ref())
            }
            _ => Ok(()),
        }
    }

    /// Serves `config` from the next request on, keeping the port and token (check it with
    /// [`BridgeServer::check_update`] first). Event streams whose page it no longer admits end.
    pub fn update(&self, config: &SessionConfig) {
        let mut slot = self
            .shared
            .served
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let served = Served::new(config, self.shared.port, Some(&slot));
        let scope_changed = slot.config.requests_scope != config.requests_scope
            || match (&slot.requests, &served.requests) {
                (Some((old, _)), Some((new, _))) => !Arc::ptr_eq(&old.scope, &new.scope),
                _ => true,
            };
        if scope_changed && let Some((access, _)) = &served.requests {
            access.apply(config.requests_scope.as_ref(), &self.shared.relay.stores);
        }
        let served = Arc::new(served);
        *slot = Arc::clone(&served);
        drop(slot);
        self.shared
            .sse
            .retain(|origin| served.admits_events(origin));
    }

    /// Whether the page has read or written its saved requests; if so, registers the bounded
    /// wait other pages on the store keep for its last save.
    pub(crate) fn begin_requests_close(&self) -> bool {
        let served = self.shared.served();
        let Some((access, _)) = served.requests.as_ref().filter(|(access, _)| access.used()) else {
            return false;
        };
        self.shared
            .relay
            .stores
            .begin_close(&access.path, self.shared.session_id);
        true
    }
}

impl Drop for BridgeServer {
    fn drop(&mut self) {
        // The connection tasks live in the accept task's `JoinSet`, which aborts them as it drops.
        self.task.abort();
        if let Some(relay) = self.replace_nodes(None) {
            relay.revoke("Panel closed");
        }
        // The core tears the host down before it drops the bridge; this only fences one it
        // did not reach.
        if let Some(host) = self.replace_mcp(None) {
            host.revoke();
        }
        self.shared.sse.retain(|_| false);
        self.shared.relay.stores.end_close(self.shared.session_id);
    }
}

/// 32 random bytes from the OS CSPRNG (`/dev/urandom`), as 64 lowercase hex digits.
fn random_token_hex() -> io::Result<String> {
    let mut bytes = [0_u8; 32];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn serve(listener: TcpListener, shared: Arc<SessionShared>, limits: HttpLimits) {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut connections = JoinSet::new();
    loop {
        while connections.try_join_next().is_some() {}
        let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
            return;
        };
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(_) => {
                // Out of descriptors, most likely: let a connection finish first.
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            }
        };
        let shared = Arc::clone(&shared);
        connections.spawn(async move {
            let _slot = slot;
            handle_connection(stream, &shared, limits).await;
        });
    }
}

/// A parsed request head.
#[derive(Debug)]
struct Head {
    method: String,
    /// The path, without the query.
    path: String,
    origin: Option<String>,
    authorization: Option<String>,
    content_length: usize,
    /// Body bytes that arrived with the head.
    body_prefix: Vec<u8>,
}

/// Why a head was not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeadError {
    /// The client left first.
    Closed,
    /// `431`.
    TooLarge,
    /// `400`.
    Malformed,
    /// `501`.
    Unsupported,
}

async fn read_head(stream: &mut TcpStream, max_head: usize) -> Result<Head, HeadError> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 4096];
    let end = loop {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|_| HeadError::Closed)?;
        if read == 0 {
            return Err(HeadError::Closed);
        }
        // Look again from just before the new bytes, in case the terminator straddles them.
        let from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buf[from..].windows(4).position(|w| w == b"\r\n\r\n") {
            let end = from + pos + 4;
            if end > max_head {
                return Err(HeadError::TooLarge);
            }
            break end;
        }
        if buf.len() >= max_head {
            return Err(HeadError::TooLarge);
        }
    };
    let text = std::str::from_utf8(&buf[..end - 4]).map_err(|_| HeadError::Malformed)?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().ok_or(HeadError::Malformed)?;
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(HeadError::Malformed);
    };
    if method.is_empty()
        || !method.bytes().all(|b| b.is_ascii_uppercase())
        || !target.starts_with('/')
        || !version.starts_with("HTTP/1.")
    {
        return Err(HeadError::Malformed);
    }
    let path = target.split('?').next().unwrap_or(target).to_owned();
    let mut origin = None;
    let mut authorization = None;
    let mut content_length: Option<usize> = None;
    for line in lines {
        let (name, value) = line.split_once(':').ok_or(HeadError::Malformed)?;
        if name.is_empty() || name.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err(HeadError::Malformed);
        }
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "origin" => origin = Some(value.to_owned()),
            "authorization" => authorization = Some(value.to_owned()),
            "content-length" => {
                let length = value.parse::<usize>().map_err(|_| HeadError::Malformed)?;
                if content_length.is_some_and(|known| known != length) {
                    return Err(HeadError::Malformed);
                }
                content_length = Some(length);
            }
            "transfer-encoding" => return Err(HeadError::Unsupported),
            _ => {}
        }
    }
    Ok(Head {
        method: method.to_owned(),
        path,
        origin,
        authorization,
        content_length: content_length.unwrap_or(0),
        body_prefix: buf.split_off(end),
    })
}

/// Reads the whole body within `timeout` from now; `None` when it did not arrive in time or
/// the client left.
async fn read_body(stream: &mut TcpStream, head: &Head, timeout: Duration) -> Option<Vec<u8>> {
    let mut body = head.body_prefix.clone();
    body.truncate(head.content_length);
    let read = async {
        let mut chunk = vec![0_u8; 64 * 1024];
        while body.len() < head.content_length {
            let want = (head.content_length - body.len()).min(chunk.len());
            match stream.read(&mut chunk[..want]).await {
                Ok(0) | Err(_) => return false,
                Ok(read) => body.extend_from_slice(&chunk[..read]),
            }
        }
        true
    };
    if tokio::time::timeout(timeout, read).await.unwrap_or(false) {
        Some(body)
    } else {
        None
    }
}

/// Reads and discards what is left of the body, within `timeout` from now. `false` when it did
/// not arrive in time or the client left.
async fn drain_body(stream: &mut TcpStream, mut left: usize, timeout: Duration) -> bool {
    let drain = async {
        let mut chunk = [0_u8; 8192];
        while left > 0 {
            let want = left.min(chunk.len());
            match stream.read(&mut chunk[..want]).await {
                Ok(0) | Err(_) => return false,
                Ok(read) => left -= read,
            }
        }
        true
    };
    tokio::time::timeout(timeout, drain).await.unwrap_or(false)
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

pub(crate) fn response(
    status: u16,
    content_type: Option<&str>,
    cors: &str,
    body: &[u8],
) -> Vec<u8> {
    let content_type =
        content_type.map_or_else(String::new, |ct| format!("Content-Type: {ct}\r\n"));
    let head = format!(
        "HTTP/1.1 {status} {}\r\n{content_type}{cors}Content-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        reason(status),
        body.len()
    );
    let mut out = Vec::with_capacity(head.len() + body.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(body);
    out
}

pub(crate) fn json_error(status: u16, cors: &str, message: &str) -> Vec<u8> {
    let body = serde_json::to_vec(&serde_json::json!({ "error": message }))
        .unwrap_or_else(|_| b"{\"error\":\"internal error\"}".to_vec());
    response(status, Some(JSON), cors, &body)
}

/// `http://localhost[:port]`, `http://127.0.0.1[:port]`, `http://[::1][:port]`, or an origin
/// in `extra`.
fn is_allowed_origin(origin: &str, extra: &HashSet<String>) -> bool {
    if extra.contains(origin) {
        return true;
    }
    let Some(rest) = origin.strip_prefix("http://") else {
        return false;
    };
    let port = ["[::1]", "localhost", "127.0.0.1"]
        .iter()
        .find_map(|host| rest.strip_prefix(host));
    match port {
        None => false,
        Some("") => true,
        Some(port) => port.strip_prefix(':').is_some_and(|digits| {
            !digits.is_empty()
                && digits.bytes().all(|b| b.is_ascii_digit())
                && digits.parse::<u16>().is_ok()
        }),
    }
}

fn cors_headers(origin: Option<&str>, extra: &HashSet<String>) -> String {
    match origin {
        Some(origin) if is_allowed_origin(origin, extra) => format!(
            "Access-Control-Allow-Origin: {origin}\r\n\
             Vary: Origin\r\n\
             Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
             Access-Control-Allow-Headers: Authorization, Content-Type\r\n\
             Access-Control-Max-Age: 600\r\n"
        ),
        _ => String::new(),
    }
}

/// The bridge's origin rule: no `Origin`, or exactly the mounted origin. `Origin: null`, other
/// ports, other hosts and other loopback origins are refused.
pub(crate) fn origin_served(origin: Option<&str>, mounted_origin: &str) -> bool {
    origin.is_none_or(|origin| origin == mounted_origin)
}

/// An authenticated route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Health,
    ApiSend,
    Requests { get: bool },
    Events,
    Forward(ForwardRoute),
    Mcp,
    Nodes,
    NotFound,
}

impl Route {
    fn of(method: &str, path: &str) -> Self {
        match (method, path) {
            ("GET", "/health") => Self::Health,
            ("POST", "/api/send") => Self::ApiSend,
            ("GET", "/api/requests") => Self::Requests { get: true },
            ("POST", "/api/requests") => Self::Requests { get: false },
            ("GET", "/conn/events") => Self::Events,
            ("POST", "/conn/rpc") => Self::Forward(ForwardRoute::Rpc),
            ("POST", "/conn/pull-requests/diff") => Self::Forward(ForwardRoute::PullRequestDiff),
            ("POST", "/conn/host-action") => Self::Forward(ForwardRoute::HostAction),
            ("POST", "/mcp") => Self::Mcp,
            (_, path) if path.starts_with("/api/desktop-nodes/") => Self::Nodes,
            _ => Self::NotFound,
        }
    }

    /// Whether the route reads the body.
    fn reads_body(self) -> bool {
        matches!(
            self,
            Self::ApiSend | Self::Requests { get: false } | Self::Forward(_)
        )
    }
}

async fn handle_connection(mut stream: TcpStream, shared: &SessionShared, limits: HttpLimits) {
    let head = match tokio::time::timeout(
        limits.read_timeout,
        read_head(&mut stream, limits.max_head_bytes),
    )
    .await
    {
        Err(_) => Err(408),
        Ok(Err(HeadError::Closed)) => return,
        Ok(Err(HeadError::TooLarge)) => Err(431),
        Ok(Err(HeadError::Malformed)) => Err(400),
        Ok(Err(HeadError::Unsupported)) => Err(501),
        Ok(Ok(head)) => Ok(head),
    };
    let response = match head {
        Err(status) => json_error(status, "", reason(status)),
        Ok(head) => match respond(&mut stream, &head, shared, limits).await {
            Some(response) => response,
            // An event stream: answered and closed already.
            None => return,
        },
    };
    let _ = tokio::time::timeout(limits.write_timeout, async {
        let _ = stream.write_all(&response).await;
        let _ = stream.shutdown().await;
    })
    .await;
}

async fn respond(
    stream: &mut TcpStream,
    head: &Head,
    shared: &SessionShared,
    limits: HttpLimits,
) -> Option<Vec<u8>> {
    let served = shared.served();
    let origin = head.origin.as_deref();
    let cors = cors_headers(origin, &served.cors_allowed);
    if head.content_length > MAX_BODY_BYTES {
        return Some(json_error(413, &cors, "Request payload too large"));
    }
    let authorized = head
        .authorization
        .as_deref()
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|provided| constant_time_eq(provided.as_bytes(), shared.token.as_bytes()));
    let route = Route::of(&head.method, &head.path);
    let admitted = authorized
        && origin_served(origin, &served.mounted_origin)
        && head.method != "OPTIONS"
        && !(head.method == "GET" && head.path.starts_with("/panels/"));
    // The Nodes relay's own gate comes before its body: a grant, then the mounted origin.
    let nodes_gate =
        (admitted && route == Route::Nodes).then(|| routes::nodes_gate(shared, &served, origin));
    let reads_body = match route {
        Route::Mcp => served.config.capabilities.api_send && shared.mcp().is_some(),
        Route::Nodes => {
            head.method == "POST"
                && head.content_length <= nodes::MAX_CONTROL_BYTES
                && matches!(nodes_gate, Some(Ok(_)))
        }
        route => route.reads_body(),
    };
    // Read the body a route uses; drain any other, so closing never resets a client still
    // writing, and a body that stalls gets `408` like a head (`400` for `/mcp` and the Nodes
    // relay, whose clients expect it).
    let body = if admitted && reads_body {
        match read_body(stream, head, limits.read_timeout).await {
            Some(body) => body,
            None if route == Route::Mcp => {
                return Some(json_error(400, &cors, "Incomplete request body"));
            }
            None if route == Route::Nodes => {
                return Some(json_error(400, &cors, "Incomplete request"));
            }
            None => return Some(json_error(408, &cors, "Request Timeout")),
        }
    } else {
        let left = head.content_length.saturating_sub(head.body_prefix.len());
        if left > 0 && !drain_body(stream, left, limits.read_timeout).await {
            return Some(json_error(408, &cors, "Request Timeout"));
        }
        Vec::new()
    };

    if head.method == "OPTIONS" {
        return Some(match origin {
            Some(origin) if !is_allowed_origin(origin, &served.cors_allowed) => {
                json_error(403, "", "Origin not allowed")
            }
            _ => response(204, None, &cors, &[]),
        });
    }
    if head.method == "GET" && head.path.starts_with("/panels/") {
        return Some(serve_static(&head.path, &cors, &served).await);
    }
    if !authorized {
        return Some(json_error(401, &cors, "Unauthorized"));
    }
    if !origin_served(origin, &served.mounted_origin) {
        return Some(json_error(403, &cors, "Origin not allowed"));
    }
    let request = routes::Request {
        shared,
        served: &served,
        origin,
        cors: &cors,
    };
    Some(match route {
        Route::Health => {
            let body = serde_json::to_vec(&serde_json::json!({ "ok": true, "panel": "api" }))
                .unwrap_or_else(|_| b"{\"ok\":true}".to_vec());
            response(200, Some(JSON), &cors, &body)
        }
        Route::ApiSend => routes::api_send(&request, &body).await,
        Route::Requests { get } => routes::requests(&request, get, &body).await,
        // `None` once the stream was served and closed.
        Route::Events => return routes::events(stream, &request).await,
        Route::Forward(kind) => routes::forward(&request, kind, &body).await,
        Route::Mcp => routes::mcp(&request, &body).await,
        Route::Nodes => match nodes_gate {
            Some(gate) => routes::nodes(
                &request,
                &head.method,
                &head.path,
                head.content_length,
                gate,
                &body,
            ),
            None => json_error(403, &cors, "Nodes relay grant required"),
        },
        Route::NotFound => json_error(404, &cors, "Not found"),
    })
}

async fn serve_static(path: &str, cors: &str, served: &Served) -> Vec<u8> {
    let rest = path.strip_prefix("/panels/").unwrap_or_default();
    let (panel_id, rel) = rest.split_once('/').unwrap_or((rest, ""));
    let Some(root) = served
        .static_root
        .as_ref()
        .filter(|_| !panel_id.is_empty() && panel_id == served.config.panel_id)
    else {
        return json_error(404, cors, "Unknown panel add-on");
    };
    let root = root.clone();
    let rel = rel.to_owned();
    let found = tokio::task::spawn_blocking(move || -> Result<(PathBuf, Vec<u8>), StaticError> {
        let file = static_files::resolve(&root, &rel)?;
        let bytes = static_files::read(&file)?;
        Ok((file, bytes))
    })
    .await
    .unwrap_or(Err(StaticError::NotFound));
    match found {
        Ok((file, bytes)) => response(
            200,
            Some(static_files::content_type_for_path(&file)),
            cors,
            &bytes,
        ),
        Err(StaticError::Forbidden) => json_error(403, cors, "Forbidden"),
        Err(StaticError::NotFound) => json_error(404, cors, "Not found"),
    }
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;
