//! Authenticated loopback HTTP bridge & static asset server for web-hosted panels in `conn-app`.
//!
//! Lazily started on `127.0.0.1:0` only when a web panel actually mounts.
//! - Static files for registered add-on directories are served under `GET /panels/<id>/<rel_path>`
//!   (and `GET /panels/<id>/` -> `entry`), with strict canonical path containment inside the
//!   add-on's root directory.
//! - Bridge API endpoints (`/health`, `/api/send`, `/api/requests`, `/conn/*`, `/mcp`, the Nodes
//!   relay) require a per-session 256-bit hex bearer token (`Authorization: Bearer <token>`).
//!   One switch, `api.send`, grants the whole bridge: `/api/send`, the allowed Conn calls and
//!   streams under `/conn/*`, host actions and `/mcp`. Older capability names grant nothing.
//! - Every bridge endpoint applies one origin rule: a request is served when it carries no
//!   `Origin` (native callers and agent tools) or when its `Origin` is the panel's mounted origin,
//!   the registered address the page runs at (the bridge's own origin for bundled files). Any
//!   other origin is refused, even with a valid token. The Nodes relay additionally requires the
//!   mounted origin explicitly, and exists only for a bridged registration that binds an Orbit
//!   Project and Instance route (see [`NodesTarget`]).
//! - `GET`/`POST /api/requests` read and write the saved requests of the host's current project,
//!   only for a bridge the host gave a requests store (the bundled API Client).
//! - CORS preflights admit `http://localhost:*`, `http://127.0.0.1:*` and the mounted origin while
//!   blocking arbitrary web origins; the origin rule above decides the actual request.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::net::{Ipv4Addr, TcpListener as StdTcpListener};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

/// Cap on the request head (request line + headers).
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Cap on a `POST /api/send` JSON body (accommodates large request payloads).
const MAX_BODY_BYTES: usize = 25 * 1024 * 1024;
/// Cap on one served static asset file.
const MAX_STATIC_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// Timeout for reading headers or body bytes from a local panel client.
const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Single generic bridge capability allowing a panel to relay HTTP requests via `POST /api/send`.
pub const CAPABILITY_API_SEND: &str = "api.send";

/// Static directory registration for one web-panel add-on.
#[derive(Clone, Debug)]
pub struct StaticAddonRoot {
    /// Canonical root directory of the add-on on disk.
    pub root_dir: PathBuf,
    /// Validated relative path to the add-on's HTML entrypoint (e.g. `"dist/index.html"`).
    pub entry_rel_path: String,
}

/// The Nodes relay target a trusted panel registration binds: the origin the registration
/// mounts the panel at (the relay's WebSocket endpoint is this origin plus `/__conn/nodes-v1`)
/// and the Orbit Project and Instance route the row names. Set by the host from the
/// registration, never from the page or a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodesTarget {
    pub origin: String,
    pub route: super::addons::OrbitRoute,
}

/// Configuration for a [`WebBridge`] instance.
#[derive(Clone, Debug, Default)]
pub struct WebBridgeConfig {
    /// The desktop Nodes relay target, for a bridged registration that binds a route. The bridge
    /// starts the relay only when this origin is its mounted origin and it holds the switch.
    pub nodes: Option<NodesTarget>,
    /// Registered add-on static roots keyed by add-on id.
    pub static_roots: HashMap<String, StaticAddonRoot>,
    /// The bridge switch (`{"api.send"}`) when granted, else empty.
    pub capabilities: HashSet<String>,
    /// The registered origin the panel is mounted at (e.g. `https://orbit-panel.test`), when it
    /// is not the bridge's own loopback origin. It is the only `Origin` the bridge serves; CORS
    /// also admits it. Empty means the bridge's own origin; more than one entry serves no origin.
    pub allowed_origins: HashSet<String>,
    /// The saved-requests file this bridge may read and write, keyed by the panel's registration
    /// id. Set by the host for a panel that holds the bridge switch, never from a manifest.
    pub requests_store: Option<PathBuf>,
    /// The page origin allowed to call `/api/requests` (the configured dev origin); `None` means
    /// the bridge's own origin, which serves the bundled files.
    pub requests_origin: Option<String>,
    /// Optional channel receiving `(method, url, response)` for every `/api/send` call made by a
    /// bridged panel's authorized origin (with `requests_store`), feeding the docked debug toolbar.
    #[cfg(feature = "panel-api")]
    pub api_response_tx:
        Option<tokio::sync::mpsc::Sender<(String, String, conn_api_client::ApiResponse)>>,
    /// Live host handles (thread `Connection`, Orbit Tasks NATS runtime, host-action channel)
    /// wired for every panel that holds the bridge switch.
    pub host_runtime: Option<super::web_host_bridge::HostBridgeRuntime>,
    /// The Orbit Hub as this desktop knows it, for the `/api/send` refusals; the desktop's Hub
    /// configuration by default.
    #[cfg(feature = "panel-api")]
    pub hub: Arc<super::api_send_guard::HubIdentity>,
}

/// A newly opened API page must read after pages already closing on the same store.
#[cfg(feature = "panel-api")]
static CLOSING_REQUESTS: Mutex<Vec<(PathBuf, watch::Receiver<()>)>> = Mutex::new(Vec::new());

/// The project whose saved requests a bridge may reach, as the host last set it.
#[cfg_attr(
    not(feature = "panel-api"),
    expect(dead_code, reason = "Saved requests require panel-api")
)]
#[derive(Debug, Default)]
struct RequestsScope {
    current: Option<String>,
    /// Projects this host has shown: a write that flushes after a switch may still land there.
    held: HashMap<String, String>,
}

#[cfg_attr(
    not(feature = "panel-api"),
    expect(dead_code, reason = "Saved-request routes require panel-api")
)]
#[derive(Clone)]
struct RequestsAccess {
    #[cfg(feature = "panel-api")]
    preceding_closes: Vec<watch::Receiver<()>>,
    path: PathBuf,
    origin: String,
    scope: Arc<Mutex<RequestsScope>>,
    /// Set once the authorized page reads or writes its saved requests. Only such a page gets
    /// the close handshake; a bridged panel that never used them closes at once.
    used: Arc<std::sync::atomic::AtomicBool>,
}

struct BridgeState {
    #[cfg(feature = "panel-api")]
    nodes: Option<(super::nodes_relay::Relay, String)>,
    expected_token: Arc<str>,
    /// The web MCP panel's host, present when the panel holds an `mcp.*` capability.
    #[cfg(feature = "panel-mcp")]
    mcp: Option<conn_mcp_client::bridge::McpBridge>,
    static_roots: HashMap<String, StaticAddonRoot>,
    capabilities: HashSet<String>,
    allowed_origins: HashSet<String>,
    /// The one `Origin` this bridge serves; see [`mounted_origin`].
    mounted_origin: Option<String>,
    #[cfg_attr(
        not(feature = "panel-api"),
        expect(dead_code, reason = "Saved-request routes require panel-api")
    )]
    requests: Option<RequestsAccess>,
    #[cfg(feature = "panel-api")]
    api_response_tx:
        Option<tokio::sync::mpsc::Sender<(String, String, conn_api_client::ApiResponse)>>,
    host: Option<super::web_host_bridge::HostBridgeState>,
    #[cfg(feature = "panel-api")]
    hub: Arc<super::api_send_guard::HubIdentity>,
    /// The `/api/send` client: no redirects, and no host name that resolves to the Hub.
    #[cfg(feature = "panel-api")]
    relay: std::sync::OnceLock<Result<conn_api_client::ApiClient, String>>,
}

/// Authoritative MCP storage scope for the shown thread, distinguishing an explicit
/// authenticated General owner from an owner-qualified project and from unresolved ownership.
#[cfg(feature = "panel-mcp")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum McpEditorScope {
    /// Ownership or environment confirmation is not yet established; editor binding is cleared.
    #[default]
    Unresolved,
    /// Explicitly authenticated owner without a project ID; binds the native `"default"` bucket with
    /// no workspace root.
    General,
    /// Explicitly authenticated user or linked project; binds its `<env>:<project_id>` bucket.
    Project(String),
    Scratch(String),
}

/// Loopback HTTP bridge bound to `127.0.0.1:0`. Dropping it signals clean shutdown.
pub struct WebBridge {
    #[cfg(feature = "panel-api")]
    pub(super) nodes: Option<super::nodes_relay::Relay>,
    port: u16,
    token: String,
    shutdown: Option<watch::Sender<bool>>,
    #[cfg(feature = "panel-mcp")]
    mcp: Option<conn_mcp_client::bridge::McpBridge>,
    #[cfg(feature = "panel-api")]
    requests_access: Option<RequestsAccess>,
}

impl fmt::Debug for WebBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebBridge")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl WebBridge {
    /// Binds an ephemeral loopback port with default `"api.send"` capability and no static roots.
    #[cfg(all(any(test, feature = "test-support"), feature = "panel-api"))]
    pub fn start() -> io::Result<Self> {
        let mut capabilities = HashSet::new();
        capabilities.insert(CAPABILITY_API_SEND.to_owned());
        Self::start_with_config(WebBridgeConfig {
            capabilities,
            ..WebBridgeConfig::default()
        })
    }

    /// Binds an ephemeral loopback port with explicit static add-on roots and capabilities,
    /// spawning the accept loop on [`conn_ui::RT`].
    pub fn start_with_config(config: WebBridgeConfig) -> io::Result<Self> {
        let token = random_token_hex()?;
        let std_listener = StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = std_listener.local_addr()?.port();
        std_listener.set_nonblocking(true)?;

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let listener = {
            let _guard = conn_ui::RT.enter();
            TcpListener::from_std(std_listener)?
        };
        #[cfg(feature = "panel-mcp")]
        let mcp = start_mcp_bridge(&config.capabilities);
        #[cfg(feature = "panel-mcp")]
        let mcp_for_drop = mcp.clone();
        let own_origin = format!("http://127.0.0.1:{port}");
        let mounted_origin = mounted_origin(&config.allowed_origins, &own_origin);
        // The relay follows the registration's bridge grant: the switch, a route the
        // registration binds, and its registered origin as this bridge's one mounted origin. The
        // bridge's own loopback origin serves bundled files and never names a broker.
        #[cfg(feature = "panel-api")]
        let nodes = config
            .nodes
            .as_ref()
            .filter(|_| config.capabilities.contains(CAPABILITY_API_SEND))
            .filter(|target| {
                target.origin != own_origin
                    && mounted_origin.as_deref() == Some(target.origin.as_str())
            })
            .and_then(|target| super::nodes_relay::Relay::new(&target.origin, target.route));
        let host = config
            .host_runtime
            .map(|rt| super::web_host_bridge::HostBridgeState::new(mounted_origin.clone(), rt));
        let requests = config.requests_store.map(|path| RequestsAccess {
            #[cfg(feature = "panel-api")]
            preceding_closes: CLOSING_REQUESTS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(store, close)| store == &path && close.has_changed().is_ok())
                .map(|(_, close)| close.clone())
                .collect(),
            path,
            origin: config.requests_origin.unwrap_or(own_origin),
            scope: Arc::new(Mutex::new(RequestsScope::default())),
            used: Arc::default(),
        });
        #[cfg(feature = "panel-api")]
        let requests_access = requests.clone();
        let state = Arc::new(BridgeState {
            #[cfg(feature = "panel-api")]
            nodes: nodes
                .clone()
                .map(|relay| (relay, format!("http://127.0.0.1:{port}"))),
            expected_token: Arc::from(token.as_str()),
            #[cfg(feature = "panel-mcp")]
            mcp,
            static_roots: config.static_roots,
            capabilities: config.capabilities,
            allowed_origins: config.allowed_origins,
            mounted_origin,
            requests,
            #[cfg(feature = "panel-api")]
            api_response_tx: config.api_response_tx,
            host,
            #[cfg(feature = "panel-api")]
            hub: config.hub,
            #[cfg(feature = "panel-api")]
            relay: std::sync::OnceLock::new(),
        });

        conn_ui::RT.spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _peer)) => {
                                let state = Arc::clone(&state);
                                let conn_shutdown = shutdown_rx.clone();
                                tokio::spawn(handle_connection(stream, state, conn_shutdown));
                            }
                            Err(_) => {
                                tokio::time::sleep(Duration::from_millis(25)).await;
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            #[cfg(feature = "panel-api")]
            nodes,
            port,
            token,
            shutdown: Some(shutdown_tx),
            #[cfg(feature = "panel-mcp")]
            mcp: mcp_for_drop,
            #[cfg(feature = "panel-api")]
            requests_access,
        })
    }

    #[cfg(feature = "panel-api")]
    pub(super) fn begin_requests_close(&self) -> Option<watch::Sender<()>> {
        let access = self
            .requests_access
            .as_ref()
            .filter(|access| access.used.load(std::sync::atomic::Ordering::Acquire))?;
        let (done, receiver) = watch::channel(());
        let mut active = CLOSING_REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
        active.retain(|(_, close)| close.has_changed().is_ok());
        active.push((access.path.clone(), receiver));
        Some(done)
    }

    /// Keep the page's project ID on the wire and resolve its storage key on the host.
    #[cfg(feature = "panel-api")]
    pub fn set_requests_scope(&self, project: Option<&conn_api_client::store::ApiProjectScope>) {
        let Some(access) = &self.requests_access else {
            return;
        };
        let mut scope = access
            .scope
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        scope.current = project.and_then(|project| {
            if let Err(error) = project.migrate_legacy(&access.path) {
                log::warn!("could not migrate saved API requests: {error}");
                scope.held.remove(&project.project);
                return None;
            }
            scope
                .held
                .insert(project.project.clone(), project.key().to_owned());
            Some(project.project.clone())
        });
    }

    /// Authoritative MCP editor scope for the shown thread, distinguishing an explicit
    /// authenticated General owner from an owner-qualified project and from unresolved ownership.
    #[cfg(feature = "panel-mcp")]
    pub fn set_mcp_context(
        &self,
        context: &super::web_panel::WebPanelContext,
        scope: &McpEditorScope,
        linked: bool,
        owner_environment: Option<&str>,
    ) {
        if let Some(mcp) = &self.mcp {
            match scope {
                McpEditorScope::Unresolved => {
                    mcp.clear_config_context();
                }
                McpEditorScope::General => {
                    mcp.set_config_context(&context.owner_key, None, None);
                }
                McpEditorScope::Project(key) | McpEditorScope::Scratch(key) => {
                    if linked
                        && !owner_environment.is_some_and(|env| {
                            key.strip_prefix(env)
                                .is_some_and(|rest| rest.starts_with(':'))
                        })
                    {
                        mcp.clear_config_context();
                        return;
                    }
                    let root = context
                        .mcp
                        .workspace_root
                        .as_deref()
                        .filter(|_| !linked && matches!(scope, McpEditorScope::Project(_)))
                        .map(Path::new);
                    mcp.set_config_context(&context.owner_key, Some(key.as_str()), root);
                }
            }
        }
    }

    #[cfg(feature = "panel-mcp")]
    pub fn set_mcp_editor_visible(&self, visible: bool) {
        if let Some(mcp) = &self.mcp {
            mcp.set_config_visible(visible);
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Base URL of this bridge (`http://127.0.0.1:<port>`).
    #[must_use]
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Per-session 32-byte hex bearer token (64 hex chars).
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }
}

impl Drop for WebBridge {
    fn drop(&mut self) {
        #[cfg(feature = "panel-api")]
        if let Some(nodes) = &self.nodes {
            nodes.revoke("Panel closed");
        }
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(true);
        }
        #[cfg(feature = "panel-mcp")]
        if let Some(mcp) = self.mcp.take() {
            conn_ui::RT.spawn(async move { mcp.disconnect_all().await });
        }
    }
}

/// A host for the panel's MCP actions when it holds the bridge switch. Its sessions are its
/// own; saved servers are persisted in the shared `mcp.json` store and read on each action.
#[cfg(feature = "panel-mcp")]
fn start_mcp_bridge(capabilities: &HashSet<String>) -> Option<conn_mcp_client::bridge::McpBridge> {
    use conn_mcp_client::bridge::McpBridge;
    if !super::web_host_bridge::bridge_enabled(capabilities) {
        return None;
    }
    let (sessions, mut events) = conn_mcp_client::McpSessions::new();
    let path = conn_mcp_client::disk::store_path()?;
    let read_path = path.clone();
    let bridge = McpBridge::new(
        sessions,
        Arc::new(move || {
            conn_mcp_client::store::McpServerStore::load_from_file(&read_path).unwrap_or_default()
        }),
    )
    .with_config_file(path);
    // The channel is bounded, so it is always drained; tool-list changes and closes reach the
    // bridge's state. The observer holds no session, so the loop ends with the bridge.
    let observe = bridge.event_observer();
    conn_ui::RT.spawn(async move {
        while let Some(event) = events.recv().await {
            observe(&event);
        }
    });
    Some(bridge)
}

/// 32 random bytes from the OS CSPRNG (`/dev/urandom`), formatted as 64 lowercase hex characters.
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
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Relays one `/api/send` request without following a redirect. The request carries what the page
/// wrote and nothing the desktop holds.
#[cfg(feature = "panel-api")]
async fn relay_api_send(
    state: &BridgeState,
    request: &conn_api_client::ApiRequest,
) -> conn_api_client::ApiResponse {
    let client = state.relay.get_or_init(|| {
        conn_api_client::ApiClient::without_redirects_guarded(state.hub.address_guard())
            .map_err(|error| error.to_string())
    });
    match client {
        Ok(client) => client.send(request).await,
        Err(error) => conn_api_client::ApiResponse::failure(&request.url, error.clone(), 0.0),
    }
}

/// The one page origin a bridge serves: the registered origin the panel is mounted at, or the
/// bridge's own loopback origin when the panel's files come from the bridge. A configuration naming
/// several origins is ambiguous, so it serves none.
fn mounted_origin(allowed_origins: &HashSet<String>, own_origin: &str) -> Option<String> {
    let mut origins = allowed_origins.iter();
    match (origins.next(), origins.next()) {
        (None, _) => Some(own_origin.to_owned()),
        (Some(origin), None) => Some(origin.clone()),
        (Some(_), Some(_)) => None,
    }
}

/// The bridge's origin rule: no `Origin` (a native caller or agent tool holding the token), or
/// exactly the mounted origin. `Origin: null`, other ports and other hosts are refused.
fn origin_served(origin: Option<&str>, mounted_origin: Option<&str>) -> bool {
    origin.is_none_or(|origin| mounted_origin == Some(origin))
}

/// Returns `true` for `http://localhost[:port]`, `http://127.0.0.1[:port]`, `http://[::1][:port]`,
/// or an explicit origin granted to this panel's bridge (`extra_allowed`).
fn is_allowed_origin(origin: &str, extra_allowed: &HashSet<String>) -> bool {
    if extra_allowed.contains(origin) {
        return true;
    }
    let Some(rest) = origin.strip_prefix("http://") else {
        return false;
    };
    let host_port = if let Some(after_v6) = rest.strip_prefix("[::1]") {
        after_v6
    } else if let Some(after_local) = rest.strip_prefix("localhost") {
        after_local
    } else if let Some(after_ip) = rest.strip_prefix("127.0.0.1") {
        after_ip
    } else {
        return false;
    };
    if host_port.is_empty() {
        return true;
    }
    let Some(port_str) = host_port.strip_prefix(':') else {
        return false;
    };
    !port_str.is_empty()
        && port_str.bytes().all(|b| b.is_ascii_digit())
        && port_str.parse::<u16>().is_ok()
}

fn cors_headers(origin: Option<&str>, extra_allowed: &HashSet<String>) -> String {
    match origin {
        Some(orig) if is_allowed_origin(orig, extra_allowed) => format!(
            "Access-Control-Allow-Origin: {orig}\r\n\
             Vary: Origin\r\n\
             Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
             Access-Control-Allow-Headers: Authorization, Content-Type\r\n\
             Access-Control-Max-Age: 600\r\n"
        ),
        _ => String::new(),
    }
}

pub(super) fn build_http_response(
    status_code: u16,
    reason: &str,
    content_type: Option<&str>,
    cors: &str,
    body: &[u8],
) -> Vec<u8> {
    let ct_line = match content_type {
        Some(ct) => format!("Content-Type: {ct}\r\n"),
        None => String::new(),
    };
    let head = format!(
        "HTTP/1.1 {status_code} {reason}\r\n\
         {ct_line}\
         {cors}\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let mut out = Vec::with_capacity(head.len() + body.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(body);
    out
}

pub(super) fn json_error_body(message: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "error": message }))
        .unwrap_or_else(|_| b"{\"error\":\"internal error\"}".to_vec())
}

/// Maps a file extension to an accurate HTTP `Content-Type` header value.
#[must_use]
pub fn content_type_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs" | "cjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Percent-decodes a URL path segment/subpath into UTF-8. Returns `None` on malformed `%` escapes
/// or invalid UTF-8.
fn percent_decode_path(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

enum StaticLookupError {
    Forbidden,
    NotFound,
}

/// Validates a decoded relative URL path for traversal and resolves it inside `root.root_dir`.
fn resolve_static_file(
    root: &StaticAddonRoot,
    raw_rel: &str,
) -> Result<PathBuf, StaticLookupError> {
    let canonical_root =
        fs::canonicalize(&root.root_dir).map_err(|_| StaticLookupError::NotFound)?;

    let rel_str = if raw_rel.is_empty() {
        root.entry_rel_path.clone()
    } else {
        let decoded = percent_decode_path(raw_rel).ok_or(StaticLookupError::Forbidden)?;
        if decoded.contains('\0') || decoded.contains('\\') || decoded.starts_with('/') {
            return Err(StaticLookupError::Forbidden);
        }
        let mut clean_segments = Vec::new();
        for component in Path::new(&decoded).components() {
            match component {
                Component::Normal(seg) => {
                    let s = seg.to_str().ok_or(StaticLookupError::Forbidden)?;
                    clean_segments.push(s.to_owned());
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(StaticLookupError::Forbidden);
                }
            }
        }
        if clean_segments.is_empty() {
            root.entry_rel_path.clone()
        } else {
            clean_segments.join("/")
        }
    };

    let check_candidate = |candidate: PathBuf| -> Result<PathBuf, StaticLookupError> {
        let canonical = match fs::canonicalize(&candidate) {
            Ok(path) => path,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(StaticLookupError::NotFound);
            }
            Err(_) => return Err(StaticLookupError::Forbidden),
        };
        if !canonical.starts_with(&canonical_root) {
            return Err(StaticLookupError::Forbidden);
        }
        let meta = fs::metadata(&canonical).map_err(|_| StaticLookupError::NotFound)?;
        if !meta.is_file() {
            return Err(StaticLookupError::NotFound);
        }
        if meta.len() > MAX_STATIC_FILE_BYTES {
            return Err(StaticLookupError::Forbidden);
        }
        Ok(canonical)
    };

    match check_candidate(canonical_root.join(&rel_str)) {
        Ok(path) => Ok(path),
        Err(StaticLookupError::Forbidden) => Err(StaticLookupError::Forbidden),
        Err(StaticLookupError::NotFound) => {
            // Also resolve relative to the entry file's directory (e.g. `dist/`) when
            // `GET /panels/<id>/` served `dist/index.html` and the page loads `./assets/...`.
            if let Some(entry_parent) = Path::new(&root.entry_rel_path)
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                check_candidate(canonical_root.join(entry_parent).join(&rel_str))
            } else {
                Err(StaticLookupError::NotFound)
            }
        }
    }
}

async fn serve_static_panel_request(
    path: &str,
    cors: &str,
    static_roots: &HashMap<String, StaticAddonRoot>,
) -> Vec<u8> {
    let Some(rest) = path.strip_prefix("/panels/") else {
        return build_http_response(
            404,
            "Not Found",
            Some("application/json; charset=utf-8"),
            cors,
            &json_error_body("Not found"),
        );
    };
    let (addon_id, rel_path) = match rest.split_once('/') {
        Some((id, rel)) => (id, rel),
        None => (rest, ""),
    };
    if addon_id.is_empty() {
        return build_http_response(
            404,
            "Not Found",
            Some("application/json; charset=utf-8"),
            cors,
            &json_error_body("Not found"),
        );
    }
    let Some(root) = static_roots.get(addon_id) else {
        return build_http_response(
            404,
            "Not Found",
            Some("application/json; charset=utf-8"),
            cors,
            &json_error_body("Unknown panel add-on"),
        );
    };

    let resolved = match resolve_static_file(root, rel_path) {
        Ok(file_path) => file_path,
        Err(StaticLookupError::Forbidden) => {
            return build_http_response(
                403,
                "Forbidden",
                Some("application/json; charset=utf-8"),
                cors,
                &json_error_body("Forbidden"),
            );
        }
        Err(StaticLookupError::NotFound) => {
            return build_http_response(
                404,
                "Not Found",
                Some("application/json; charset=utf-8"),
                cors,
                &json_error_body("Not found"),
            );
        }
    };

    match tokio::fs::read(&resolved).await {
        Ok(bytes) => {
            let ct = content_type_for_path(&resolved);
            build_http_response(200, "OK", Some(ct), cors, &bytes)
        }
        Err(_) => build_http_response(
            404,
            "Not Found",
            Some("application/json; charset=utf-8"),
            cors,
            &json_error_body("Not found"),
        ),
    }
}

struct ParsedHead {
    method: String,
    path: String,
    origin: Option<String>,
    authorization: Option<String>,
    content_length: usize,
    body_prefix: Vec<u8>,
}

async fn read_request_head(stream: &mut TcpStream) -> Option<ParsedHead> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0_u8; 2048];
    let split_pos = loop {
        let read = tokio::time::timeout(READ_TIMEOUT, stream.read(&mut chunk))
            .await
            .ok()?
            .ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HEAD_BYTES {
            return None;
        }
    };

    let head_str = std::str::from_utf8(&buf[..split_pos]).ok()?;
    let mut lines = head_str.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?;
    let path = target.split('?').next().unwrap_or(target).to_owned();

    let mut origin = None;
    let mut authorization = None;
    let mut content_length = 0_usize;

    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let lower = name.trim().to_ascii_lowercase();
        let trimmed = value.trim();
        match lower.as_str() {
            "origin" => origin = Some(trimmed.to_owned()),
            "authorization" => authorization = Some(trimmed.to_owned()),
            "content-length" => {
                content_length = trimmed.parse::<usize>().ok()?;
            }
            _ => {}
        }
    }

    let body_prefix = buf[split_pos + 4..].to_vec();
    Some(ParsedHead {
        method,
        path,
        origin,
        authorization,
        content_length,
        body_prefix,
    })
}

pub(super) async fn read_exact_body_bytes(
    stream: &mut TcpStream,
    prefix: Vec<u8>,
    content_length: usize,
) -> Option<Vec<u8>> {
    if content_length > MAX_BODY_BYTES {
        return None;
    }
    let mut body = prefix;
    if body.len() >= content_length {
        body.truncate(content_length);
        return Some(body);
    }
    body.reserve(content_length - body.len());
    let mut chunk = [0_u8; 8192];
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(chunk.len());
        let read = tokio::time::timeout(READ_TIMEOUT, stream.read(&mut chunk[..to_read]))
            .await
            .ok()?
            .ok()?;
        if read == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some(body)
}

#[cfg(any(feature = "panel-api", feature = "panel-mcp"))]
async fn read_exact_body(
    stream: &mut TcpStream,
    prefix: Vec<u8>,
    content_length: usize,
) -> Option<Vec<u8>> {
    read_exact_body_bytes(stream, prefix, content_length).await
}

/// `POST /mcp`: one [`conn_mcp_client::bridge::McpBridgeAction`], answered with its
/// [`conn_mcp_client::bridge::McpBridgeReply`]. 403 when the panel does not hold the bridge.
#[cfg(feature = "panel-mcp")]
async fn handle_mcp_action(
    stream: &mut TcpStream,
    body_prefix: Vec<u8>,
    content_length: usize,
    state: &BridgeState,
    cors: &str,
) -> Vec<u8> {
    let json = Some("application/json; charset=utf-8");
    let Some(mcp) = &state.mcp else {
        return build_http_response(
            403,
            "Forbidden",
            json,
            cors,
            &json_error_body("Missing capability: api.send"),
        );
    };
    if content_length > MAX_BODY_BYTES {
        return build_http_response(
            413,
            "Payload Too Large",
            json,
            cors,
            &json_error_body("Request payload too large"),
        );
    }
    let Some(raw_body) = read_exact_body(stream, body_prefix, content_length).await else {
        return build_http_response(
            400,
            "Bad Request",
            json,
            cors,
            &json_error_body("Incomplete request body"),
        );
    };
    let action = match serde_json::from_slice::<conn_mcp_client::bridge::McpBridgeAction>(&raw_body)
    {
        Ok(action) => action,
        Err(_) => {
            return build_http_response(
                400,
                "Bad Request",
                json,
                cors,
                &json_error_body("Invalid MCP action"),
            );
        }
    };
    let reply = mcp.dispatch(action).await;
    let body = serde_json::to_vec(&reply)
        .unwrap_or_else(|_| json_error_body("Failed to serialize response"));
    build_http_response(200, "OK", json, cors, &body)
}

async fn handle_connection(
    mut stream: TcpStream,
    state: Arc<BridgeState>,
    shutdown_rx: watch::Receiver<bool>,
) {
    let Some(head) = read_request_head(&mut stream).await else {
        return;
    };

    let origin_ref = head.origin.as_deref();
    let cors = cors_headers(origin_ref, &state.allowed_origins);

    // CORS preflight does not include Authorization.
    if head.method == "OPTIONS" {
        let response = if let Some(orig) = origin_ref
            && !is_allowed_origin(orig, &state.allowed_origins)
        {
            build_http_response(
                403,
                "Forbidden",
                Some("application/json; charset=utf-8"),
                "",
                &json_error_body("Origin not allowed"),
            )
        } else {
            build_http_response(204, "No Content", None, &cors, &[])
        };
        let _ = stream.write_all(&response).await;
        let _ = stream.shutdown().await;
        return;
    }

    // Static add-on assets under `/panels/<id>/...` are loaded directly by Chromium without
    // bearer headers; path containment is enforced strictly inside the registered add-on root.
    if head.method == "GET" && head.path.starts_with("/panels/") {
        let response = serve_static_panel_request(&head.path, &cors, &state.static_roots).await;
        let _ = stream.write_all(&response).await;
        let _ = stream.shutdown().await;
        return;
    }

    // Authenticate bearer token on every non-static, non-OPTIONS endpoint.
    let authorized = head
        .authorization
        .as_deref()
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|provided| {
            constant_time_eq(provided.as_bytes(), state.expected_token.as_bytes())
        });

    if !authorized {
        let response = build_http_response(
            401,
            "Unauthorized",
            Some("application/json; charset=utf-8"),
            &cors,
            &json_error_body("Unauthorized"),
        );
        let _ = stream.write_all(&response).await;
        let _ = stream.shutdown().await;
        return;
    }

    // One origin rule for every bridge endpoint: a page elsewhere gets nothing, even holding
    // a leaked token.
    if !origin_served(origin_ref, state.mounted_origin.as_deref()) {
        let response = build_http_response(
            403,
            "Forbidden",
            Some("application/json; charset=utf-8"),
            &cors,
            &json_error_body("Origin not allowed"),
        );
        let _ = stream.write_all(&response).await;
        let _ = stream.shutdown().await;
        return;
    }

    if head.method == "GET" && head.path == "/conn/events" {
        if let Some(host) = state.host.as_ref() {
            super::web_host_bridge::handle_conn_events_sse(
                &mut stream,
                head.origin.as_deref(),
                &state.capabilities,
                host,
                shutdown_rx,
                &cors,
            )
            .await;
            return;
        }
        let response = build_http_response(
            403,
            "Forbidden",
            Some("application/json; charset=utf-8"),
            &cors,
            &json_error_body("Missing capability: api.send"),
        );
        let _ = stream.write_all(&response).await;
        let _ = stream.shutdown().await;
        return;
    }

    let response = match (head.method.as_str(), head.path.as_str()) {
        ("POST", "/conn/rpc") => match state.host.as_ref() {
            Some(host) => {
                super::web_host_bridge::handle_conn_rpc(
                    &mut stream,
                    head.origin.as_deref(),
                    head.body_prefix,
                    head.content_length,
                    &state.capabilities,
                    host,
                    &cors,
                )
                .await
            }
            None => build_http_response(
                403,
                "Forbidden",
                Some("application/json; charset=utf-8"),
                &cors,
                &json_error_body("Missing capability: api.send"),
            ),
        },
        ("POST", "/conn/pull-requests/diff") => match state.host.as_ref() {
            Some(host) => {
                super::web_host_bridge::handle_conn_pull_request_diff(
                    &mut stream,
                    head.origin.as_deref(),
                    head.body_prefix,
                    head.content_length,
                    &state.capabilities,
                    host,
                    &cors,
                )
                .await
            }
            None => build_http_response(
                403,
                "Forbidden",
                Some("application/json; charset=utf-8"),
                &cors,
                &json_error_body("Missing capability: api.send"),
            ),
        },
        ("POST", "/conn/host-action") => match state.host.as_ref() {
            Some(host) => {
                super::web_host_bridge::handle_conn_host_action(
                    &mut stream,
                    head.origin.as_deref(),
                    head.body_prefix,
                    head.content_length,
                    &state.capabilities,
                    host,
                    &cors,
                )
                .await
            }
            None => build_http_response(
                403,
                "Forbidden",
                Some("application/json; charset=utf-8"),
                &cors,
                &json_error_body("Missing capability: api.send"),
            ),
        },
        #[cfg(feature = "panel-api")]
        (method, path) if path.starts_with("/api/desktop-nodes/") => {
            let result = async {
                let (relay, local) = state
                    .nodes
                    .as_ref()
                    .ok_or((403, "Nodes relay grant required"))?;
                // Stricter than the bridge-wide rule: the Nodes relay acts for the mounted panel
                // page only, so it also refuses a request that sends no `Origin`.
                if !origin_ref.is_some_and(|o| state.mounted_origin.as_deref() == Some(o)) {
                    return Err((403, "Mounted panel origin required"));
                }
                match (method, path) {
                    ("GET", "/api/desktop-nodes/status") => Ok(relay.status()),
                    ("POST", _) if head.content_length <= 512 => {
                        let body =
                            read_exact_body(&mut stream, head.body_prefix, head.content_length)
                                .await
                                .ok_or((400, "Incomplete request"))?;
                        relay.command(path, &body, local)
                    }
                    ("POST", _) => Err((413, "Request too large")),
                    _ => Err((404, "Unknown Nodes relay control")),
                }
            }
            .await;
            match result {
                Ok(status) => build_http_response(
                    200,
                    "OK",
                    Some("application/json"),
                    &cors,
                    &serde_json::to_vec(&status)
                        .unwrap_or_else(|_| json_error_body("Failed to serialize status")),
                ),
                Err((code, message)) => build_http_response(
                    code,
                    "Rejected",
                    Some("application/json"),
                    &cors,
                    &json_error_body(message),
                ),
            }
        }
        ("GET", "/health") => {
            let body = serde_json::to_vec(&serde_json::json!({
                "ok": true,
                "panel": "api",
            }))
            .unwrap_or_else(|_| b"{\"ok\":true}".to_vec());
            build_http_response(
                200,
                "OK",
                Some("application/json; charset=utf-8"),
                &cors,
                &body,
            )
        }
        ("POST", "/api/send") => {
            if !state.capabilities.contains(CAPABILITY_API_SEND) {
                build_http_response(
                    403,
                    "Forbidden",
                    Some("application/json; charset=utf-8"),
                    &cors,
                    &json_error_body("Missing capability: api.send"),
                )
            } else if head.content_length > MAX_BODY_BYTES {
                build_http_response(
                    413,
                    "Payload Too Large",
                    Some("application/json; charset=utf-8"),
                    &cors,
                    &json_error_body("Request payload too large"),
                )
            } else {
                #[cfg(feature = "panel-api")]
                {
                    match read_exact_body(&mut stream, head.body_prefix, head.content_length).await
                    {
                        None => build_http_response(
                            400,
                            "Bad Request",
                            Some("application/json; charset=utf-8"),
                            &cors,
                            &json_error_body("Incomplete request body"),
                        ),
                        Some(raw_body) => {
                            match serde_json::from_slice::<conn_api_client::ApiRequest>(&raw_body) {
                                Err(err) => build_http_response(
                                    400,
                                    "Bad Request",
                                    Some("application/json; charset=utf-8"),
                                    &cors,
                                    &json_error_body(&format!("Invalid request payload: {err}")),
                                ),
                                Ok(mut api_request) => 'send: {
                                    if let Err(refusal) =
                                        super::api_send_guard::screen(&mut api_request, &state.hub)
                                            .await
                                    {
                                        break 'send build_http_response(
                                            403,
                                            "Forbidden",
                                            Some("application/json; charset=utf-8"),
                                            &cors,
                                            &json_error_body(&refusal.to_string()),
                                        );
                                    }
                                    let api_response = relay_api_send(&state, &api_request).await;
                                    if let Some(access) = &state.requests
                                        && origin_ref.is_none_or(|o| o == access.origin)
                                        && let Some(tx) = &state.api_response_tx
                                    {
                                        let _ = tx.try_send((
                                            api_request.method.clone(),
                                            api_request.url.clone(),
                                            api_response.clone(),
                                        ));
                                    }
                                    let body =
                                        serde_json::to_vec(&api_response).unwrap_or_else(|_| {
                                            json_error_body("Failed to serialize response")
                                        });
                                    build_http_response(
                                        200,
                                        "OK",
                                        Some("application/json; charset=utf-8"),
                                        &cors,
                                        &body,
                                    )
                                }
                            }
                        }
                    }
                }
                #[cfg(not(feature = "panel-api"))]
                {
                    let _ = head.body_prefix;
                    build_http_response(
                        501,
                        "Not Implemented",
                        Some("application/json; charset=utf-8"),
                        &cors,
                        &json_error_body("API client is not enabled in this build"),
                    )
                }
            }
        }
        ("POST", "/mcp") => {
            #[cfg(feature = "panel-mcp")]
            {
                handle_mcp_action(
                    &mut stream,
                    head.body_prefix,
                    head.content_length,
                    &state,
                    &cors,
                )
                .await
            }
            #[cfg(not(feature = "panel-mcp"))]
            {
                let _ = head.body_prefix;
                build_http_response(
                    501,
                    "Not Implemented",
                    Some("application/json; charset=utf-8"),
                    &cors,
                    &json_error_body("MCP is not enabled in this build"),
                )
            }
        }
        #[cfg(feature = "panel-api")]
        ("GET" | "POST", "/api/requests") if state.requests.is_some() => {
            let is_get = head.method == "GET";
            handle_requests(
                &mut stream,
                head.origin.as_deref(),
                is_get,
                head.content_length,
                head.body_prefix,
                &state,
                &cors,
            )
            .await
        }
        _ => build_http_response(
            404,
            "Not Found",
            Some("application/json; charset=utf-8"),
            &cors,
            &json_error_body("Not found"),
        ),
    };

    let _ = stream.write_all(&response).await;
    let _ = stream.shutdown().await;
}

/// The body of `POST /api/requests`: the scope the panel read, and that project's requests.
#[cfg(feature = "panel-api")]
#[derive(serde::Deserialize)]
struct SaveRequests {
    scope: String,
    /// What the panel last read or saved for this scope; edits merge against it by request id.
    #[serde(default)]
    base: Option<conn_api_client::store::ApiProjectRequests>,
    project: conn_api_client::store::ApiProjectRequests,
}

/// `GET` returns `{ scope, project }` for the host's current project (`scope: null` when
/// projectless). `POST` replaces one project's requests, only for a project this host has shown,
/// so a panel can neither pick another project nor write under a scope it was never given.
#[cfg(feature = "panel-api")]
async fn handle_requests(
    stream: &mut TcpStream,
    origin: Option<&str>,
    is_get: bool,
    content_length: usize,
    body_prefix: Vec<u8>,
    state: &BridgeState,
    cors: &str,
) -> Vec<u8> {
    let json = Some("application/json; charset=utf-8");
    let Some(access) = state.requests.as_ref() else {
        return build_http_response(404, "Not Found", json, cors, &json_error_body("Not found"));
    };
    // Only the authorized page: another loopback origin holding a leaked token gets nothing.
    if origin.is_some_and(|origin| origin != access.origin) {
        return build_http_response(
            403,
            "Forbidden",
            json,
            cors,
            &json_error_body("Origin not allowed"),
        );
    }
    access
        .used
        .store(true, std::sync::atomic::Ordering::Release);
    if is_get {
        for close in &access.preceding_closes {
            let _ = close.clone().changed().await;
        }
        let (current, key) = {
            let scope = access
                .scope
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let key = scope
                .current
                .as_ref()
                .and_then(|id| scope.held.get(id))
                .cloned();
            (scope.current.clone(), key)
        };
        let project = key
            .as_deref()
            .and_then(|key| conn_api_client::store::read_project_from_file(&access.path, key));
        let body = serde_json::to_vec(&serde_json::json!({ "scope": current, "project": project }))
            .unwrap_or_else(|_| json_error_body("Failed to serialize requests"));
        return build_http_response(200, "OK", json, cors, &body);
    }
    if content_length > MAX_BODY_BYTES {
        return build_http_response(
            413,
            "Payload Too Large",
            json,
            cors,
            &json_error_body("Request payload too large"),
        );
    }
    let Some(raw) = read_exact_body(stream, body_prefix, content_length).await else {
        return build_http_response(
            400,
            "Bad Request",
            json,
            cors,
            &json_error_body("Incomplete request body"),
        );
    };
    let save = match serde_json::from_slice::<SaveRequests>(&raw) {
        Ok(save) => save,
        Err(err) => {
            return build_http_response(
                400,
                "Bad Request",
                json,
                cors,
                &json_error_body(&format!("Invalid requests payload: {err}")),
            );
        }
    };
    let held = access
        .scope
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .held
        .get(&save.scope)
        .cloned();
    let Some(key) = held else {
        return build_http_response(
            409,
            "Conflict",
            json,
            cors,
            &json_error_body("Requests scope is not this panel's project"),
        );
    };
    match conn_api_client::store::write_project_to_file(
        &access.path,
        &key,
        save.base.as_ref(),
        save.project,
    ) {
        Ok(merged) => {
            let body = serde_json::to_vec(&serde_json::json!({ "ok": true, "project": merged }))
                .unwrap_or_else(|_| json_error_body("Failed to serialize requests"));
            build_http_response(200, "OK", json, cors, &body)
        }
        Err(err) => build_http_response(
            500,
            "Internal Server Error",
            json,
            cors,
            &json_error_body(&format!("Could not save requests: {err}")),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(feature = "panel-mcp")]
    #[test]
    fn mcp_settings_endpoint_requires_the_bridge_a_visible_owner_and_its_project() {
        use conn_mcp_client::{McpSessions, bridge::McpBridge, store::McpServerStore};
        use serde_json::json;
        let dir = tempfile::tempdir().expect("isolated native store");
        let path = dir.path().join("mcp.json");
        let read_path = path.clone();
        let (sessions, _events) = McpSessions::new();
        let mcp = McpBridge::new(
            sessions,
            Arc::new(move || McpServerStore::load_from_file(&read_path).unwrap_or_default()),
        )
        .with_config_file(path.clone());
        mcp.set_config_context("local:A", Some("p"), Some(dir.path()));
        let host = WebBridge {
            #[cfg(feature = "panel-api")]
            nodes: None,
            port: 0,
            token: String::new(),
            shutdown: None,
            #[cfg(feature = "panel-api")]
            requests_access: None,
            mcp: Some(mcp.clone()),
        };
        let mut state = BridgeState {
            #[cfg(feature = "panel-api")]
            nodes: None,
            expected_token: random_token_hex().expect("test token").into(),
            mcp: None,
            static_roots: HashMap::new(),
            allowed_origins: HashSet::new(),
            mounted_origin: None,
            capabilities: HashSet::new(),
            requests: None,
            #[cfg(feature = "panel-api")]
            api_response_tx: None,
            host: None,
            #[cfg(feature = "panel-api")]
            hub: Arc::default(),
            #[cfg(feature = "panel-api")]
            relay: std::sync::OnceLock::new(),
        };
        async fn post(state: &BridgeState, body: serde_json::Value) -> (u16, serde_json::Value) {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("test listener");
            let addr = listener.local_addr().expect("listen address");
            let server = async {
                let (stream, _) = listener.accept().await.expect("test connection");
                let (_shutdown_tx, shutdown_rx) = watch::channel(false);
                handle_connection(
                    stream,
                    Arc::new(BridgeState {
                        #[cfg(feature = "panel-api")]
                        nodes: None,
                        expected_token: state.expected_token.clone(),
                        mcp: state.mcp.clone(),
                        static_roots: state.static_roots.clone(),
                        capabilities: state.capabilities.clone(),
                        allowed_origins: state.allowed_origins.clone(),
                        mounted_origin: state.mounted_origin.clone(),
                        requests: None,
                        #[cfg(feature = "panel-api")]
                        api_response_tx: None,
                        host: None,
                        #[cfg(feature = "panel-api")]
                        hub: Arc::default(),
                        #[cfg(feature = "panel-api")]
                        relay: std::sync::OnceLock::new(),
                    }),
                    shutdown_rx,
                )
                .await;
            };
            let client = async {
                let res = reqwest::Client::new()
                    .post(format!("http://{addr}/mcp"))
                    .bearer_auth(state.expected_token.as_ref())
                    .json(&body)
                    .send()
                    .await
                    .expect("bridge response");
                (res.status().as_u16(), res.json().await.expect("JSON reply"))
            };
            tokio::join!(server, client).1
        }
        let change = json!({"action":"configureServer","ownerKey":"local:A","projectKey":"p","change":{"op":"create"}});
        conn_ui::RT.block_on(async {
            // A panel without the bridge has no MCP host at all.
            assert_eq!(post(&state, change.clone()).await.0, 403);
            state.mcp = Some(mcp.clone());
            state.capabilities.insert(CAPABILITY_API_SEND.into());
            assert!(
                post(&state, change.clone()).await.1["error"].is_string(),
                "hidden editor denied"
            );
            assert!(!path.exists(), "refused updates leave the store absent");
            mcp.set_config_visible(true);
            let (status, response) = post(&state, change.clone()).await;
            assert_eq!(status, 200);
            assert!(
                response["error"].is_null() && response["result"]["servers"][0]["selected"] == true
            );
            let context = crate::web_panel::WebPanelContext {
                settings: None,
                owner_key: "linked:B".into(),
                environment_id: None,
                thread_id: Some("B".into()),
                project_id: Some("linked:p".into()),
                #[cfg(feature = "panel-api")]
                requests_scope: None,
                workspace_root: Some(dir.path().to_str().expect("test path").into()),
                mcp: Default::default(),
            };
            fs::write(dir.path().join(".mcp.json"), r#"{"mcpServers":{"local-only":{"command":"fixture"}}}"#).expect("local fixture");
            let config = |owner: &str, project: &str| json!({"action":"serverConfig","ownerKey":owner,"projectKey":project});
            let local = post(&state, config("local:A","p")).await.1;
            let source_id = local["result"]["imports"][0]["id"].as_str().expect("local import");
            host.set_mcp_context(
                &context,
                &McpEditorScope::Project("linked:p".into()),
                true,
                Some("linked"),
            );
            let linked = post(&state, config("linked:B", "linked:p")).await.1;
            assert_eq!(linked["result"]["imports"], json!([]));
            let import = json!({"action":"configureServer","ownerKey":"linked:B","projectKey":"linked:p","change":{"op":"import","serverId":source_id}});
            assert!(post(&state, import).await.1["error"].is_string());
            host.set_mcp_context(
                &context,
                &McpEditorScope::Project("linked:p".into()),
                true,
                Some("unrelated"),
            );
            assert!(post(&state, config("linked:B", "linked:p")).await.1["error"].is_string());
            // Confirmed linked General binds the native "default" bucket with no workspace root.
            let linked_general = crate::web_panel::WebPanelContext {
                settings: None,
                owner_key: "linked:G".into(),
                environment_id: None,
                thread_id: Some("G".into()),
                project_id: None,
                workspace_root: None,
                #[cfg(feature = "panel-api")]
                requests_scope: None,
                mcp: Default::default(),
            };
            host.set_mcp_context(&linked_general, &McpEditorScope::General, true, Some("linked"));
            let gen_cfg = post(&state, config("linked:G", "default")).await.1;
            assert_eq!(gen_cfg["result"]["imports"], json!([]));
            // Unresolved primary ownership clears editor binding and refuses "default".
            let unresolved = crate::web_panel::WebPanelContext {
                settings: None,
                owner_key: "local:U".into(),
                environment_id: None,
                thread_id: Some("U".into()),
                project_id: None,
                workspace_root: None,
                #[cfg(feature = "panel-api")]
                requests_scope: None,
                mcp: Default::default(),
            };
            host.set_mcp_context(&unresolved, &McpEditorScope::Unresolved, false, None);
            assert!(post(&state, config("local:U", "default")).await.1["error"].is_string());
            assert!(
                post(&state, change).await.1["error"].is_string(),
                "old owner denied"
            );
        });
        let store = McpServerStore::load_from_file(&path).expect("native store");
        assert_eq!(store.project("p").expect("saved project").servers.len(), 1);
        assert!(
            store.project("linked:p").is_none(),
            "no cross-environment writes"
        );
    }

    #[test]
    fn allowed_origin_matches_only_local_loopback_hosts() {
        let empty = HashSet::new();
        assert!(
            is_allowed_origin("http://localhost:5181", &empty),
            "localhost with port is allowed"
        );
        assert!(
            is_allowed_origin("http://127.0.0.1:5181", &empty),
            "127.0.0.1 with port is allowed"
        );
        assert!(
            is_allowed_origin("http://localhost", &empty),
            "bare localhost is allowed"
        );
        assert!(
            is_allowed_origin("http://[::1]:5181", &empty),
            "IPv6 loopback is allowed"
        );
        assert!(
            !is_allowed_origin("http://localhost.evil.com:5181", &empty),
            "lookalike host is rejected"
        );
        assert!(
            !is_allowed_origin("https://example.com", &empty),
            "remote https origin is rejected"
        );
        assert!(
            !is_allowed_origin("http://127.0.0.1:99999", &empty),
            "out-of-range port is rejected"
        );

        let mut orbit_origin = HashSet::new();
        orbit_origin.insert("https://orbit-panel.test".to_owned());
        assert!(
            is_allowed_origin("https://orbit-panel.test", &orbit_origin),
            "explicitly registered Orbit panel origin is allowed"
        );
        assert!(
            !is_allowed_origin("https://other.test", &orbit_origin),
            "other origins remain rejected"
        );
    }

    /// Whether `raw` addresses the Hub by one of the names in the desktop's Hub configuration.
    #[cfg(feature = "panel-api")]
    fn targets_orbit_gateway_host(raw: &str) -> bool {
        let hub = super::super::api_send_guard::HubIdentity::fixed(
            &[conn_desktop::orbit::gateway::DEFAULT_ORBIT_GATEWAY_URL],
            &[],
        );
        url::Url::parse(raw.trim())
            .ok()
            .and_then(|url| url.host_str().map(|host| hub.is_name(host)))
            .unwrap_or(false)
    }

    /// Screens a relayed request against the desktop's Hub names, as `/api/send` does.
    #[cfg(feature = "panel-api")]
    fn prepare_api_send_request(api_request: &mut conn_api_client::ApiRequest) {
        let hub = super::super::api_send_guard::HubIdentity::fixed(
            &[conn_desktop::orbit::gateway::DEFAULT_ORBIT_GATEWAY_URL],
            &[],
        );
        conn_ui::RT
            .block_on(super::super::api_send_guard::screen(api_request, &hub))
            .expect("not a Hub credential endpoint");
    }

    #[cfg(feature = "panel-api")]
    #[test]
    fn orbit_gateway_requests_drop_routing_headers() {
        use super::super::api_send_guard::strip_hub_routing_headers as strip_orbit_gateway_routing_headers;
        use conn_api_client::ApiHeader;
        let mut headers = vec![
            ApiHeader::new("Accept", "application/json"),
            ApiHeader::new(" Host ", "evil.example"),
            ApiHeader::new(":authority", "evil.example"),
            ApiHeader::new("Origin", "https://orbit-panel.test"),
            ApiHeader::new("Referer", "https://orbit-panel.test/"),
            ApiHeader::new("Forwarded", "host=evil.example"),
            ApiHeader::new("X-Forwarded-Host", "evil.example"),
            ApiHeader::new("x-forwarded-for", "10.0.0.1"),
            ApiHeader::new("X-Request-Id", "abc"),
        ];
        strip_orbit_gateway_routing_headers(&mut headers);
        let names: Vec<&str> = headers.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["Accept", "X-Request-Id"]);
    }

    #[cfg(feature = "panel-api")]
    #[test]
    fn targets_orbit_gateway_host_matches_only_gateway_orbit() {
        assert!(
            targets_orbit_gateway_host("https://gateway.orbit/api/v1/nodes"),
            "canonical gateway.orbit host matches"
        );
        assert!(
            targets_orbit_gateway_host("https://GATEWAY.ORBIT/api/v1/tasks"),
            "uppercase gateway.orbit host matches"
        );
        assert!(
            targets_orbit_gateway_host("https://gateway.orbit./api/v1/nodes"),
            "trailing-dot gateway.orbit FQDN matches"
        );
        assert!(
            !targets_orbit_gateway_host("https://metrics.orbit/api/datasources"),
            "other .orbit services do not match"
        );
        assert!(
            !targets_orbit_gateway_host("https://evil.gateway.orbit/api/v1/nodes"),
            "subdomains of gateway.orbit do not match"
        );
        assert!(
            !targets_orbit_gateway_host("https://example.com/api/v1/nodes"),
            "external hosts do not match"
        );
    }

    #[cfg(feature = "panel-api")]
    #[test]
    fn prepare_api_send_request_disables_redirects_and_strips_headers_only_for_gateway() {
        use conn_api_client::{ApiHeader, ApiRequest};

        let sample_headers = || {
            vec![
                ApiHeader::new("Accept", "application/json"),
                ApiHeader::new("Host", "evil.example"),
                ApiHeader::new("Origin", "https://orbit-panel.test"),
                ApiHeader::new("X-Forwarded-For", "10.0.0.1"),
            ]
        };

        for url in [
            "https://gateway.orbit/api/v1/tasks",
            "https://GATEWAY.ORBIT/api/v1/nodes",
            "https://gateway.orbit./api/v1/nodes",
        ] {
            let mut req = ApiRequest {
                method: "GET".to_owned(),
                url: url.to_owned(),
                headers: sample_headers(),
                body: None,
                timeout_ms: None,
            };
            // No relayed request follows a redirect (`api_send_guard_tests` proves it per status).
            prepare_api_send_request(&mut req);
            let names: Vec<&str> = req.headers.iter().map(|h| h.name.as_str()).collect();
            assert_eq!(
                names,
                ["Accept"],
                "{url}: gateway.orbit requests must strip routing headers"
            );
        }

        for url in [
            "https://metrics.orbit/api/datasources",
            "https://example.com/redirect",
            "http://127.0.0.1:5181/ping",
        ] {
            let mut req = ApiRequest {
                method: "GET".to_owned(),
                url: url.to_owned(),
                headers: sample_headers(),
                body: None,
                timeout_ms: None,
            };
            // Redirects are no longer followed for any target either; headers stay as written.
            prepare_api_send_request(&mut req);
            let names: Vec<&str> = req.headers.iter().map(|h| h.name.as_str()).collect();
            assert_eq!(
                names,
                ["Accept", "Host", "Origin", "X-Forwarded-For"],
                "{url}: non-gateway targets keep caller headers untouched"
            );
        }
    }

    #[test]
    fn content_types_match_common_web_assets() {
        assert_eq!(
            content_type_for_path(Path::new("index.html")),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path(Path::new("assets/app.js")),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path(Path::new("assets/app.css")),
            "text/css; charset=utf-8"
        );
        assert_eq!(
            content_type_for_path(Path::new("logo.svg")),
            "image/svg+xml"
        );
        assert_eq!(content_type_for_path(Path::new("icon.png")), "image/png");
        assert_eq!(
            content_type_for_path(Path::new("manifest.json")),
            "application/json; charset=utf-8"
        );
        assert_eq!(content_type_for_path(Path::new("font.woff2")), "font/woff2");
    }

    #[test]
    fn web_bridge_serves_static_addon_files_and_blocks_traversal() {
        let temp = TempDir::new().expect("tempdir");
        let outside_secret = temp.path().join("secret.txt");
        fs::write(&outside_secret, "TOP SECRET").expect("write secret");

        let addon_root = temp.path().join("my-addon");
        fs::create_dir_all(addon_root.join("dist/assets")).expect("create dist/assets");
        fs::write(
            addon_root.join("dist/index.html"),
            "<!doctype html><h1>Hello Addon</h1>",
        )
        .expect("write index.html");
        fs::write(
            addon_root.join("dist/assets/main.js"),
            "console.log('addon');",
        )
        .expect("write main.js");
        fs::write(addon_root.join("dist/assets/style.css"), "body{margin:0;}")
            .expect("write style.css");

        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_secret, addon_root.join("dist/leak.txt"))
            .expect("create escaping symlink");

        let mut static_roots = HashMap::new();
        static_roots.insert(
            "my-addon".to_owned(),
            StaticAddonRoot {
                root_dir: fs::canonicalize(&addon_root).expect("canonical root"),
                entry_rel_path: "dist/index.html".to_owned(),
            },
        );
        let bridge = WebBridge::start_with_config(WebBridgeConfig {
            static_roots,
            ..WebBridgeConfig::default()
        })
        .expect("start bridge");

        let result: Result<(), String> = conn_ui::RT.block_on(async {
            let client = reqwest::Client::new();

            // 1. GET /panels/<id>/ -> serves entry HTML
            let root_res = client
                .get(format!("{}/panels/my-addon/", bridge.url()))
                .send()
                .await
                .map_err(|e| format!("root fetch failed: {e}"))?;
            assert_eq!(root_res.status().as_u16(), 200);
            assert_eq!(
                root_res
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok()),
                Some("text/html; charset=utf-8")
            );
            let html = root_res.text().await.map_err(|e| e.to_string())?;
            assert!(html.contains("Hello Addon"));

            // 2. GET /panels/<id>/dist/assets/main.js -> JS content-type
            let js_res = client
                .get(format!(
                    "{}/panels/my-addon/dist/assets/main.js",
                    bridge.url()
                ))
                .send()
                .await
                .map_err(|e| format!("js fetch failed: {e}"))?;
            assert_eq!(js_res.status().as_u16(), 200);
            assert_eq!(
                js_res
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok()),
                Some("application/javascript; charset=utf-8")
            );

            // 3. Relative-to-entry asset lookup: /panels/<id>/assets/style.css -> dist/assets/style.css
            let css_res = client
                .get(format!("{}/panels/my-addon/assets/style.css", bridge.url()))
                .send()
                .await
                .map_err(|e| format!("css fetch failed: {e}"))?;
            assert_eq!(css_res.status().as_u16(), 200);
            assert_eq!(
                css_res
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok()),
                Some("text/css; charset=utf-8")
            );

            // 4. Raw HTTP traversal attempts (bypassing client URL normalization) -> 403
            for bad_path in [
                "/panels/my-addon/../../secret.txt",
                "/panels/my-addon/%2e%2e/secret.txt",
            ] {
                let mut raw_stream = TcpStream::connect((Ipv4Addr::LOCALHOST, bridge.port))
                    .await
                    .map_err(|e| format!("raw connect failed: {e}"))?;
                let req = format!(
                    "GET {bad_path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
                );
                raw_stream
                    .write_all(req.as_bytes())
                    .await
                    .map_err(|e| format!("raw write failed: {e}"))?;
                let mut resp_bytes = Vec::new();
                raw_stream
                    .read_to_end(&mut resp_bytes)
                    .await
                    .map_err(|e| format!("raw read failed: {e}"))?;
                let resp_str = String::from_utf8_lossy(&resp_bytes);
                assert!(
                    resp_str.starts_with("HTTP/1.1 403 "),
                    "traversal path `{bad_path}` must return 403, got: {resp_str}"
                );
            }

            // 5. Symlink escaping root -> 403
            #[cfg(unix)]
            {
                let symlink_res = client
                    .get(format!("{}/panels/my-addon/dist/leak.txt", bridge.url()))
                    .send()
                    .await
                    .map_err(|e| format!("symlink fetch failed: {e}"))?;
                assert_eq!(
                    symlink_res.status().as_u16(),
                    403,
                    "symlink escaping add-on root must return 403"
                );
            }

            // 6. Unknown add-on -> 404
            let unknown_res = client
                .get(format!("{}/panels/does-not-exist/", bridge.url()))
                .send()
                .await
                .map_err(|e| format!("unknown fetch failed: {e}"))?;
            assert_eq!(unknown_res.status().as_u16(), 404);

            // 7. POST /api/send with valid bearer token but missing `api.send` capability -> 403
            let no_cap_res = client
                .post(format!("{}/api/send", bridge.url()))
                .header("Authorization", format!("Bearer {}", bridge.token()))
                .json(&serde_json::json!({
                    "method": "GET",
                    "url": "http://127.0.0.1:1/",
                    "headers": [],
                    "body": null
                }))
                .send()
                .await
                .map_err(|e| format!("no-cap send failed: {e}"))?;
            assert_eq!(
                no_cap_res.status().as_u16(),
                403,
                "missing api.send capability must return 403"
            );

            Ok(())
        });

        assert!(result.is_ok(), "static server test failed: {result:?}");
    }

    #[cfg(feature = "panel-api")]
    #[test]
    fn web_bridge_auth_and_local_http_execution() {
        let Ok(bridge) = WebBridge::start() else {
            panic!("web bridge should bind loopback");
        };
        assert_eq!(
            bridge.token().len(),
            64,
            "32 random bytes encode as 64 hex chars"
        );

        let result: Result<(), String> = conn_ui::RT.block_on(async {
            let client = reqwest::Client::new();
            let health_url = format!("{}/health", bridge.url());
            let send_url = format!("{}/api/send", bridge.url());

            // 1. Missing bearer token -> 401
            let unauth = client
                .get(&health_url)
                .send()
                .await
                .map_err(|e| format!("unauth health failed: {e}"))?;
            assert_eq!(
                unauth.status().as_u16(),
                401,
                "missing bearer token must return 401"
            );

            // 2. Wrong bearer token -> 401
            let wrong = client
                .post(&send_url)
                .header("Authorization", "Bearer deadbeef")
                .header("Origin", "http://localhost:5181")
                .json(&serde_json::json!({
                    "method": "GET",
                    "url": "http://127.0.0.1:1/",
                    "headers": [],
                    "body": null
                }))
                .send()
                .await
                .map_err(|e| format!("wrong-token request failed: {e}"))?;
            assert_eq!(
                wrong.status().as_u16(),
                401,
                "wrong bearer token must return 401"
            );
            assert_eq!(
                wrong
                    .headers()
                    .get("access-control-allow-origin")
                    .and_then(|v| v.to_str().ok()),
                Some("http://localhost:5181"),
                "allowed origin receives CORS header even on 401"
            );

            // 3. Valid bearer token on /health -> 200
            let health = client
                .get(&health_url)
                .header("Authorization", format!("Bearer {}", bridge.token()))
                .send()
                .await
                .map_err(|e| format!("auth health failed: {e}"))?;
            assert_eq!(
                health.status().as_u16(),
                200,
                "valid bearer token on /health returns 200"
            );

            // 4. Spin up a local echo target server and execute a real POST /api/send through conn-api-client
            let target_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .map_err(|e| format!("target bind failed: {e}"))?;
            let target_port = target_listener
                .local_addr()
                .map_err(|e| format!("target addr failed: {e}"))?
                .port();

            let target_task = tokio::spawn(async move {
                if let Ok((mut sock, _)) = target_listener.accept().await {
                    let mut req_buf = [0_u8; 4096];
                    let _ = sock.read(&mut req_buf).await;
                    let payload = r#"{"greeting":"hello from local target"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\n\
                         Content-Type: application/json\r\n\
                         X-Spike-Echo: ok\r\n\
                         Content-Length: {}\r\n\
                         Connection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            });

            // The bridge serves its own page origin; another loopback port is refused.
            let send_res = client
                .post(&send_url)
                .header("Authorization", format!("Bearer {}", bridge.token()))
                .header("Origin", bridge.url())
                .json(&serde_json::json!({
                    "method": "GET",
                    "url": format!("http://127.0.0.1:{target_port}/ping"),
                    "headers": [{ "name": "Accept", "value": "application/json" }],
                    "body": null
                }))
                .send()
                .await
                .map_err(|e| format!("bridge /api/send failed: {e}"))?;

            assert_eq!(
                send_res.status().as_u16(),
                200,
                "valid token on /api/send returns 200"
            );
            let parsed: conn_api_client::ApiResponse = send_res
                .json()
                .await
                .map_err(|e| format!("decode ApiResponse failed: {e}"))?;
            assert_eq!(parsed.error, None, "no transport error");
            assert_eq!(parsed.status, 200, "target HTTP 200 propagated");
            assert_eq!(
                parsed.body, r#"{"greeting":"hello from local target"}"#,
                "target response body matches"
            );
            assert_eq!(
                parsed.header("x-spike-echo"),
                Some("ok"),
                "target response headers preserved"
            );

            let _ = target_task.await;
            Ok(())
        });

        assert!(result.is_ok(), "bridge test failed: {result:?}");
    }

    #[cfg(feature = "panel-api")]
    #[test]
    fn nodes_relay_requires_the_registered_target_bearer_origin_and_capability() {
        use super::super::addons::OrbitRoute;
        // Neither `orbit` nor the old panel-dev instance: the registration alone decides.
        let origin = "https://fleet-tools.example.test:8443";
        let route = OrbitRoute {
            project_id: 31,
            instance_id: 502,
        };
        let target = |origin: &str| NodesTarget {
            origin: origin.to_owned(),
            route,
        };
        for (nodes, has_grant, permitted) in [
            (Some(target(origin)), true, true),
            // No route bound by the registration: no relay.
            (None, true, false),
            // Unbridged: the registration does not hold the switch.
            (Some(target(origin)), false, false),
            // A target origin that is not the bridge's mounted origin.
            (Some(target("https://elsewhere.test")), true, false),
        ] {
            let bridge = WebBridge::start_with_config(WebBridgeConfig {
                nodes,
                capabilities: if has_grant {
                    HashSet::from([CAPABILITY_API_SEND.to_owned()])
                } else {
                    HashSet::new()
                },
                allowed_origins: HashSet::from([origin.to_owned()]),
                ..WebBridgeConfig::default()
            })
            .unwrap();
            conn_ui::RT.block_on(async {
                let client = reqwest::Client::new();
                let url = format!("{}/api/desktop-nodes", bridge.url());
                let get =
                    |origin: &str| client.get(format!("{url}/status")).header("Origin", origin);
                assert_eq!(get(origin).send().await.unwrap().status(), 401);
                assert_eq!(
                    get("https://elsewhere.test")
                        .bearer_auth(bridge.token())
                        .send()
                        .await
                        .unwrap()
                        .status(),
                    403
                );
                assert_eq!(
                    client
                        .get(format!("{url}/status"))
                        .bearer_auth(bridge.token())
                        .send()
                        .await
                        .unwrap()
                        .status(),
                    403
                );
                let r = get(origin)
                    .bearer_auth(bridge.token())
                    .send()
                    .await
                    .unwrap();
                if !permitted {
                    assert_eq!(r.status(), 403);
                    assert!(bridge.nodes.is_none());
                    return;
                }
                assert_eq!(
                    bridge.nodes.as_ref().unwrap().endpoint(),
                    "wss://fleet-tools.example.test:8443/__conn/nodes-v1"
                );
                assert_eq!(
                    r.json::<serde_json::Value>().await.unwrap()["state"],
                    "detached"
                );
                let select = || {
                    client
                        .post(format!("{url}/select"))
                        .header("Origin", origin)
                        .bearer_auth(bridge.token())
                        .json(&serde_json::json!({"projectId":31,"instanceId":502}))
                };
                assert_eq!(select().send().await.unwrap().status(), 403);
                // A page cannot pick the broker or another Project or Instance.
                for body in [
                    serde_json::json!({"projectId":89,"instanceId":4197}),
                    serde_json::json!({"projectId":31,"instanceId":503}),
                    serde_json::json!({"projectId":31,"instanceId":502,"url":"wss://evil.test/__conn/nodes-v1"}),
                    serde_json::json!({"projectId":31,"instanceId":502,"endpoint":"wss://evil.test"}),
                ] {
                    bridge.nodes.as_ref().unwrap().user_input();
                    let refused = client
                        .post(format!("{url}/select"))
                        .header("Origin", origin)
                        .bearer_auth(bridge.token())
                        .json(&body)
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(refused.status(), 400, "{body}");
                }
                bridge.nodes.as_ref().unwrap().user_input();
                assert_eq!(
                    select()
                        .send()
                        .await
                        .unwrap()
                        .json::<serde_json::Value>()
                        .await
                        .unwrap()["state"],
                    "awaitingBrowser"
                );
                let detach = || {
                    client
                        .post(format!("{url}/detach"))
                        .header("Origin", origin)
                        .bearer_auth(bridge.token())
                };
                for invalid in ["", "null", "[]", r#"{"extra":true}"#, "{broken"] {
                    assert_eq!(detach().body(invalid).send().await.unwrap().status(), 400);
                }
                assert_eq!(
                    detach()
                        .body(" ".repeat(513))
                        .send()
                        .await
                        .unwrap()
                        .status(),
                    413
                );
                assert_eq!(
                    get(origin)
                        .bearer_auth(bridge.token())
                        .send()
                        .await
                        .unwrap()
                        .json::<serde_json::Value>()
                        .await
                        .unwrap()["state"],
                    "awaitingBrowser"
                );
                let detached = detach().body("{}").send().await.unwrap();
                assert_eq!(detached.status(), 200);
                let status = detached.json::<serde_json::Value>().await.unwrap();
                assert_eq!(status["state"], "detached");
                assert_eq!(status["reason"], "Detached");
                assert!(status["selectionId"].is_null());
            });
        }
    }

    #[cfg(feature = "panel-api")]
    #[test]
    fn profile_panel_api_send_relays_any_url_from_registered_https_origin() {
        use crate::addons::{
            PULL_REQUEST_ADDON_ID, addon_from_orbit_panel, load_profile_addons, set_test_panels_dir,
        };
        use crate::web_panel::WebPanelConfig;
        use conn_desktop::orbit::OrbitPanelDescriptor;

        let descriptor = OrbitPanelDescriptor {
            id: "orbit".to_owned(),
            name: "Orbit".to_owned(),
            icon: Some("orbit".to_owned()),
            url: "https://orbit-panel.test".to_owned(),
            preview_url: None,
            orbit_project: Some("orbit-panel".to_owned()),
            orbit_project_id: None,
            orbit_instance_id: None,
            needs_project: false,
            platforms: Vec::new(),
            // During rollout, rows may declare both `api.send` and the retired `orbit.gateway`.
            capabilities: vec![CAPABILITY_API_SEND.to_owned(), "orbit.gateway".to_owned()],
            webmcp: false,
            tools: Vec::new(),
        };
        let addon = addon_from_orbit_panel(&descriptor).expect("orbit profile panel");
        let panel_cfg = WebPanelConfig::for_addon(&addon);
        let bridge_cfg = panel_cfg.bridge_config();
        assert_eq!(
            bridge_cfg.capabilities,
            HashSet::from([CAPABILITY_API_SEND.to_owned()]),
            "profile panel keeps api.send and ignores retired orbit.gateway"
        );
        assert!(
            bridge_cfg
                .allowed_origins
                .contains("https://orbit-panel.test"),
            "registered HTTPS origin must be allowed by CORS"
        );
        let bridge =
            WebBridge::start_with_config(bridge_cfg).expect("start profile api.send bridge");

        // Set up the hosted Pull requests registration synchronously on the test thread so thread-local
        // dir guards never cross async boundaries.
        let tasks_temp = TempDir::new().expect("tempdir");
        let tasks_bridge = {
            let _user_guard = set_test_panels_dir(tasks_temp.path().join("empty-user"));
            let tasks_descriptor = OrbitPanelDescriptor {
                id: PULL_REQUEST_ADDON_ID.to_owned(),
                name: "Pull requests".to_owned(),
                icon: None,
                url: "https://pull-requests.orbit.test".to_owned(),
                preview_url: None,
                orbit_project: None,
                orbit_project_id: None,
                orbit_instance_id: None,
                needs_project: false,
                platforms: Vec::new(),
                capabilities: vec![CAPABILITY_API_SEND.to_owned()],
                webmcp: true,
                tools: Vec::new(),
            };
            let addons = load_profile_addons(None, std::slice::from_ref(&tasks_descriptor));
            let tasks_addon = addons
                .iter()
                .find(|a| a.manifest.id == PULL_REQUEST_ADDON_ID)
                .expect("hosted pull requests addon");
            assert!(tasks_addon.synced && !tasks_addon.bundled);
            let tasks_bridge_cfg = WebPanelConfig::for_addon(tasks_addon).bridge_config();
            assert!(
                tasks_bridge_cfg.capabilities.contains(CAPABILITY_API_SEND),
                "the hosted pull requests panel must hold api.send"
            );
            WebBridge::start_with_config(tasks_bridge_cfg).expect("start pull requests bridge")
        };

        let result: Result<(), String> = conn_ui::RT.block_on(async {
            let client = reqwest::Client::new();
            let send_url = format!("{}/api/send", bridge.url());

            // 1. CORS preflight accepts the panel's registered HTTPS origin and rejects others.
            let ok_preflight = client
                .request(reqwest::Method::OPTIONS, &send_url)
                .header("Origin", "https://orbit-panel.test")
                .send()
                .await
                .map_err(|e| format!("ok preflight failed: {e}"))?;
            assert_eq!(
                ok_preflight.status().as_u16(),
                204,
                "registered HTTPS origin preflight must succeed"
            );
            assert_eq!(
                ok_preflight
                    .headers()
                    .get("access-control-allow-origin")
                    .and_then(|v| v.to_str().ok()),
                Some("https://orbit-panel.test"),
                "registered HTTPS origin must receive ACAO header"
            );

            let bad_preflight = client
                .request(reqwest::Method::OPTIONS, &send_url)
                .header("Origin", "https://evil.test")
                .send()
                .await
                .map_err(|e| format!("bad preflight failed: {e}"))?;
            assert_eq!(
                bad_preflight.status().as_u16(),
                403,
                "unregistered origin preflight must be rejected"
            );

            // 2. Relaying to both metrics.orbit and gateway.orbit is permitted (never 403).
            for target_url in [
                "https://metrics.orbit/api/datasources",
                "https://gateway.orbit/api/v1/nodes",
            ] {
                let res = client
                    .post(&send_url)
                    .header("Authorization", format!("Bearer {}", bridge.token()))
                    .header("Origin", "https://orbit-panel.test")
                    .json(&serde_json::json!({
                        "method": "GET",
                        "url": target_url,
                        "headers": [],
                        "body": null,
                        "timeoutMs": 500
                    }))
                    .send()
                    .await
                    .map_err(|e| format!("send to {target_url} failed: {e}"))?;
                assert_eq!(
                    res.status().as_u16(),
                    200,
                    "api.send must relay {target_url} without 403"
                );
                assert_eq!(
                    res.headers()
                        .get("access-control-allow-origin")
                        .and_then(|v| v.to_str().ok()),
                    Some("https://orbit-panel.test"),
                    "relayed response must carry CORS header for registered HTTPS origin"
                );
                let _parsed: conn_api_client::ApiResponse = res
                    .json()
                    .await
                    .map_err(|e| format!("decode ApiResponse for {target_url}: {e}"))?;
            }

            // 3. A profile row declaring nothing or only the retired `orbit.gateway` gets 403.
            for (label, caps) in [
                ("empty", Vec::new()),
                ("retired-only", vec!["orbit.gateway".to_owned()]),
            ] {
                let mut denied_desc = descriptor.clone();
                denied_desc.capabilities = caps.clone();
                let denied_addon =
                    addon_from_orbit_panel(&denied_desc).expect("denied profile panel");
                let denied_cfg = WebPanelConfig::for_addon(&denied_addon);
                assert!(
                    !denied_cfg.needs_bridge(),
                    "{label}: panel without api.send must not need a bridge"
                );
                assert!(
                    denied_cfg.bridge_config().capabilities.is_empty(),
                    "{label}: panel without api.send must hold zero capabilities"
                );
                let denied_bridge = WebBridge::start_with_config(WebBridgeConfig {
                    capabilities: caps.into_iter().collect(),
                    allowed_origins: HashSet::from(["https://orbit-panel.test".to_owned()]),
                    ..WebBridgeConfig::default()
                })
                .expect("start denied bridge");
                let denied_res = client
                    .post(format!("{}/api/send", denied_bridge.url()))
                    .header("Authorization", format!("Bearer {}", denied_bridge.token()))
                    .header("Origin", "https://orbit-panel.test")
                    .json(&serde_json::json!({
                        "method": "GET",
                        "url": "https://gateway.orbit/api/v1/nodes",
                        "headers": [],
                        "body": null,
                        "timeoutMs": 500
                    }))
                    .send()
                    .await
                    .map_err(|e| format!("{label} send failed: {e}"))?;
                assert_eq!(
                    denied_res.status().as_u16(),
                    403,
                    "{label}: /api/send must return 403 without api.send"
                );
            }

            // 4. The hosted Tasks panel declares `api.send` and reaches Gateway through /api/send
            // from its registered origin.
            let tasks_res = client
                .post(format!("{}/api/send", tasks_bridge.url()))
                .header("Authorization", format!("Bearer {}", tasks_bridge.token()))
                .header("Origin", "https://pull-requests.orbit.test")
                .json(&serde_json::json!({
                    "method": "GET",
                    "url": "https://gateway.orbit/api/v1/tasks",
                    "headers": [],
                    "body": null,
                    "timeoutMs": 500
                }))
                .send()
                .await
                .map_err(|e| format!("tasks gateway send failed: {e}"))?;
            assert_eq!(
                tasks_res.status().as_u16(),
                200,
                "the hosted tasks panel must reach https://gateway.orbit/api/v1/tasks without 403"
            );

            Ok(())
        });

        assert!(
            result.is_ok(),
            "profile api.send bridge test failed: {result:?}"
        );
    }

    #[cfg(feature = "panel-api")]
    #[test]
    fn reopened_api_reads_after_the_closing_page_saves() {
        let temp = TempDir::new().unwrap();
        let config = WebBridgeConfig {
            requests_store: Some(temp.path().join("requests.json")),
            ..Default::default()
        };
        let scope =
            conn_api_client::store::ApiProjectScope::new("primary", "project", true).unwrap();
        let open = || {
            let bridge = WebBridge::start_with_config(config.clone()).unwrap();
            bridge.set_requests_scope(Some(&scope));
            bridge
        };
        let old = open();
        assert!(
            old.begin_requests_close().is_none(),
            "a page that never used its saved requests closes at once"
        );
        conn_ui::RT.block_on(async {
            reqwest::Client::new()
                .get(format!("{}/api/requests", old.url()))
                .bearer_auth(old.token())
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
        });
        let closing = old.begin_requests_close().unwrap();
        let new = open();
        conn_ui::RT.block_on(async {
            // reqwest's total timeout starts at `send()`, so a test thread stalled under parallel
            // load must not turn the pending read below into an early timeout error. A ceiling,
            // not a sleep: the 50 ms check still proves the read waits for the closing page.
            let client = reqwest::Client::builder().timeout(Duration::from_secs(15)).build().unwrap();
            let read = client.get(format!("{}/api/requests", new.url())).bearer_auth(new.token()).send();
            tokio::pin!(read);
            assert!(tokio::time::timeout(Duration::from_millis(50), &mut read).await.is_err());
            let project = serde_json::json!({
                "requests": [{"id":"last","url":"https://last.test","method":"POST","headers":[],"body":"last edit"}],
                "selectedId":"last"
            });
            client.post(format!("{}/api/requests", old.url()))
                .bearer_auth(old.token())
                .json(&serde_json::json!({"scope":"project","project":project}))
                .send().await.unwrap().error_for_status().unwrap();
            drop((old, closing));
            let saved = read.await.unwrap().json::<serde_json::Value>().await.unwrap();
            assert_eq!(saved["project"], project);
        });
    }

    #[cfg(feature = "panel-api")]
    #[test]
    fn requests_reach_only_the_hosts_project_and_only_with_a_requests_store() {
        use conn_api_client::store::{ApiRequestStore, read_project_from_file};
        let temp = TempDir::new().expect("tempdir");
        let path = temp.path().join("api-requests.json");
        // An upgraded profile: the native panel's file, keyed by project id, as it was saved.
        let native = r#"{"state":{"byProjectKey":{"proj-a":{"requests":[{"id":"req00001","method":"POST","url":"https://a.test/items","headers":[{"id":"hdr00001","name":"Accept","value":"application/json","enabled":true}],"body":"{}"}],"selectedId":"req00001"},"proj-b":{"requests":[{"id":"req00002","method":"GET","url":"https://b.test/","headers":[],"body":""}],"selectedId":"req00002"}}},"version":1}"#;
        fs::write(&path, native).expect("seed native file");

        let mut capabilities = HashSet::new();
        capabilities.insert(CAPABILITY_API_SEND.to_owned());
        let trusted = WebBridge::start_with_config(WebBridgeConfig {
            capabilities: capabilities.clone(),
            requests_store: Some(path.clone()),
            ..WebBridgeConfig::default()
        })
        .expect("trusted bridge");
        let linked = WebBridge::start_with_config(WebBridgeConfig {
            capabilities: capabilities.clone(),
            requests_store: Some(path.clone()),
            ..WebBridgeConfig::default()
        })
        .expect("linked bridge");
        let foreign = WebBridge::start_with_config(WebBridgeConfig {
            capabilities,
            ..WebBridgeConfig::default()
        })
        .expect("foreign bridge");
        let primary = |project: &str| {
            conn_api_client::store::ApiProjectScope::new("primary", project, true).unwrap()
        };
        foreign.set_requests_scope(Some(&primary("proj-a")));

        let result: Result<(), String> = conn_ui::RT.block_on(async {
            let client = reqwest::Client::new();
            let get = |bridge: &WebBridge, token: &str| {
                client
                    .get(format!("{}/api/requests", bridge.url()))
                    .header("Authorization", format!("Bearer {token}"))
                    .send()
            };
            let post = |bridge: &WebBridge, body: serde_json::Value| {
                client
                    .post(format!("{}/api/requests", bridge.url()))
                    .header("Authorization", format!("Bearer {}", bridge.token()))
                    .json(&body)
                    .send()
            };
            let status = |r: Result<reqwest::Response, reqwest::Error>| {
                r.map(|r| r.status().as_u16()).map_err(|e| e.to_string())
            };

            // A bridge without a requests store (any other add-on) has no such endpoint.
            if status(get(&foreign, foreign.token()).await)? != 404 {
                return Err("foreign bridge read saved requests".into());
            }
            // A wrong token is refused.
            if status(get(&trusted, "0".repeat(64).as_str()).await)? != 401 {
                return Err("wrong token read saved requests".into());
            }
            // Projectless: no scope, no requests.
            let body: serde_json::Value = get(&trusted, trusted.token())
                .await
                .map_err(|e| e.to_string())?
                .json()
                .await
                .map_err(|e| e.to_string())?;
            if body != serde_json::json!({ "scope": null, "project": null }) {
                return Err(format!("projectless read {body}"));
            }

            let other_origin = client
                .get(format!("{}/api/requests", trusted.url()))
                .header("Authorization", format!("Bearer {}", trusted.token()))
                .header("Origin", "http://127.0.0.1:5182")
                .send()
                .await;
            if status(other_origin)? != 403 {
                return Err("another loopback origin read saved requests".into());
            }

            // The linked page opens first, with the very same project ID as the primary.
            let linked_scope = conn_api_client::store::ApiProjectScope::new("other", "proj-a", false).unwrap();
            linked.set_requests_scope(Some(&linked_scope));
            let linked_get = || async {
                get(&linked, linked.token()).await.unwrap().json::<serde_json::Value>().await.unwrap()
            };
            assert_eq!(linked_get().await, serde_json::json!({"scope":"proj-a","project":null}));
            let linked_request = serde_json::json!({
                "requests":[{"id":"linked-id","method":"POST","url":"https://linked.test",
                    "headers":[{"id":"h","name":"Authorization","value":"linked-only","enabled":true}],
                    "body":"linked body"}],"selectedId":"linked-id"
            });
            assert_eq!(status(post(&linked, serde_json::json!({"scope":"proj-a","project":linked_request})).await)?, 200);

            trusted.set_requests_scope(Some(&primary("proj-a")));
            let body: serde_json::Value = get(&trusted, trusted.token())
                .await
                .map_err(|e| e.to_string())?
                .json()
                .await
                .map_err(|e| e.to_string())?;
            if body["scope"] != "proj-a" || body["project"]["requests"][0]["id"] != "req00001" {
                return Err(format!("existing request not visible: {body}"));
            }

            assert_eq!(body["project"]["requests"][0]["headers"][0]["value"], "application/json");
            assert_eq!(body["project"]["requests"][0]["body"], "{}");
            assert!(read_project_from_file(&path, "proj-a").is_none());
            // A project this host never showed cannot be written.
            let stray = serde_json::json!({ "scope": "proj-b", "project": { "requests": [], "selectedId": null } });
            if status(post(&trusted, stray.clone()).await)? != 409 {
                return Err("wrote a project the host never showed".into());
            }

            let mut edited = body["project"].clone();
            edited["requests"][0]["url"] = "https://a.test/items/edited".into();
            let save = serde_json::json!({ "scope": "proj-a", "project": edited });
            // Switch away first: the flush for the project just left still lands there.
            trusted.set_requests_scope(Some(&primary("proj-b")));
            if status(post(&trusted, save).await)? != 200 {
                return Err("flush after switch refused".into());
            }
            let body: serde_json::Value = get(&trusted, trusted.token())
                .await
                .map_err(|e| e.to_string())?
                .json()
                .await
                .map_err(|e| e.to_string())?;
            if body["scope"] != "proj-b" || body["project"]["requests"][0]["id"] != "req00002" {
                return Err(format!("scopes bled: {body}"));
            }
            assert_eq!(linked_get().await["project"], linked_request);
            Ok(())
        });
        assert!(result.is_ok(), "requests bridge test failed: {result:?}");

        let a = read_project_from_file(&path, primary("proj-a").key()).expect("proj-a kept");
        assert_eq!(a.requests[0].id, "req00001", "request id preserved");
        assert_eq!(
            a.requests[0].url, "https://a.test/items/edited",
            "edit saved"
        );
        assert_eq!(
            a.requests[0].headers[0].id, "hdr00001",
            "header row id preserved"
        );
        let reread =
            ApiRequestStore::from_persisted_json(&fs::read_to_string(&path).expect("read"))
                .expect("still the native format");
        assert_eq!(
            reread.by_project_key.len(),
            3,
            "two primary projects and one linked project"
        );
    }

    #[cfg(feature = "panel-api")]
    #[test]
    fn api_send_notifies_toolbar_only_when_requests_store_is_trusted() {
        use std::io::{Read as _, Write as _};

        // Tiny local HTTP echo server so `/api/send` stays 100% offline.
        let target_listener =
            std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind local echo server");
        let target_port = target_listener.local_addr().expect("echo addr").port();
        let target_thread = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = target_listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let reply = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
            }
        });

        let result: Result<(), String> = conn_ui::RT.block_on(async {
            let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
            let store_path = dir.path().join("api-requests.json");
            let mut caps = HashSet::new();
            caps.insert(CAPABILITY_API_SEND.to_owned());

            // 1. Trusted bundled api-addon (`requests_store: Some(...)`) emits toolbar receipts.
            let (trusted_tx, mut trusted_rx) = tokio::sync::mpsc::channel(4);
            let trusted = WebBridge::start_with_config(WebBridgeConfig {
                capabilities: caps.clone(),
                requests_store: Some(store_path),
                api_response_tx: Some(trusted_tx),
                ..WebBridgeConfig::default()
            })
            .map_err(|e| e.to_string())?;

            // 2. Untrusted foreign/external panel (`requests_store: None`) must NEVER emit receipts.
            let (untrusted_tx, mut untrusted_rx) = tokio::sync::mpsc::channel(4);
            let untrusted = WebBridge::start_with_config(WebBridgeConfig {
                capabilities: caps,
                requests_store: None,
                api_response_tx: Some(untrusted_tx),
                ..WebBridgeConfig::default()
            })
            .map_err(|e| e.to_string())?;

            let client = reqwest::Client::new();
            let payload = serde_json::json!({
                "method": "GET",
                "url": format!("http://127.0.0.1:{target_port}/ping"),
                "headers": [],
                "body": null
            });

            let res1 = client
                .post(format!("http://127.0.0.1:{}/api/send", trusted.port))
                .bearer_auth(trusted.token())
                .json(&payload)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if res1.status() != 200 {
                return Err(format!("trusted /api/send status {}", res1.status()));
            }
            let (method, url, resp) = trusted_rx
                .try_recv()
                .map_err(|_| "trusted api-addon should emit toolbar response".to_owned())?;
            assert_eq!(method, "GET");
            assert_eq!(url, format!("http://127.0.0.1:{target_port}/ping"));
            assert_eq!(resp.status, 200);

            let res2 = client
                .post(format!("http://127.0.0.1:{}/api/send", untrusted.port))
                .bearer_auth(untrusted.token())
                .json(&payload)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if res2.status() != 200 {
                return Err(format!("untrusted /api/send status {}", res2.status()));
            }
            assert!(
                untrusted_rx.try_recv().is_err(),
                "untrusted bridge without requests_store must never feed the docked toolbar"
            );

            drop(trusted);
            drop(untrusted);
            Ok(())
        });
        let _ = target_thread.join();
        assert!(
            result.is_ok(),
            "api_send toolbar trust test failed: {result:?}"
        );
    }

    /// Sends one request and returns its status code, reading only the status line so an
    /// event stream need not end.
    #[cfg(feature = "panel-api")]
    async fn raw_status(
        port: u16,
        (method, path, body): (&str, &str, Option<&str>),
        token: Option<&str>,
        origin: Option<&str>,
    ) -> u16 {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .expect("connect bridge");
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n");
        if let Some(token) = token {
            req.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if let Some(origin) = origin {
            req.push_str(&format!("Origin: {origin}\r\n"));
        }
        let body = body.unwrap_or("");
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ));
        stream
            .write_all(req.as_bytes())
            .await
            .expect("write request");
        let mut head = Vec::new();
        let mut chunk = [0_u8; 512];
        while !head.windows(2).any(|w| w == b"\r\n") {
            let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
                .await
                .expect("bridge answers in time")
                .expect("read response");
            assert!(read > 0, "bridge closed before a status line");
            head.extend_from_slice(&chunk[..read]);
        }
        let line = String::from_utf8_lossy(&head);
        line.split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("no status in {line}"))
    }

    /// Every bridge endpoint follows one origin rule on the actual request: no `Origin` with a
    /// valid token, or the registered HTTPS origin the panel is mounted at. The bridge holds every
    /// grant, so only the origin decides.
    #[cfg(all(feature = "panel-api", feature = "panel-mcp"))]
    #[test]
    fn every_bridge_endpoint_serves_only_the_mounted_registered_origin_or_no_origin() {
        use crate::web_host_bridge::{HostBridgeRuntime, HostBridgeState};
        use conn_mcp_client::{McpSessions, bridge::McpBridge, store::McpServerStore};

        const MOUNTED: &str = "https://panel.orbit.test";
        let dir = tempfile::tempdir().expect("isolated stores");
        let mcp_path = dir.path().join("mcp.json");
        let (sessions, _events) = McpSessions::new();
        let mcp = McpBridge::new(
            sessions,
            Arc::new(move || McpServerStore::load_from_file(&mcp_path).unwrap_or_default()),
        );
        let (_conn_tx, conn_rx) = watch::channel(None);
        let (action_tx, _action_rx) = tokio::sync::mpsc::channel(32);
        let token = random_token_hex().expect("test token");
        let capabilities = HashSet::from([CAPABILITY_API_SEND.to_owned()]);
        let allowed_origins = HashSet::from([MOUNTED.to_owned()]);

        conn_ui::RT.block_on(async {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("bridge listener");
            let port = listener.local_addr().expect("bridge address").port();
            let own_origin = format!("http://127.0.0.1:{port}");
            let mounted = mounted_origin(&allowed_origins, &own_origin);
            assert_eq!(mounted.as_deref(), Some(MOUNTED));
            let state = Arc::new(BridgeState {
                nodes: Some((
                    super::super::nodes_relay::Relay::new(
                        MOUNTED,
                        super::super::addons::OrbitRoute {
                            project_id: 1,
                            instance_id: 2,
                        },
                    )
                    .expect("relay"),
                    own_origin,
                )),
                expected_token: Arc::from(token.as_str()),
                mcp: Some(mcp),
                static_roots: HashMap::new(),
                capabilities,
                allowed_origins: allowed_origins.clone(),
                mounted_origin: mounted.clone(),
                requests: Some(RequestsAccess {
                    preceding_closes: Vec::new(),
                    path: dir.path().join("api-requests.json"),
                    origin: MOUNTED.to_owned(),
                    scope: Arc::new(Mutex::new(RequestsScope::default())),
                    used: Arc::default(),
                }),
                api_response_tx: None,
                host: Some(HostBridgeState::new(
                    mounted,
                    HostBridgeRuntime {
                        connection: Some(conn_rx),
                        orbit_tasks: None,
                        host_action_tx: Some(action_tx),
                    },
                )),
                #[cfg(feature = "panel-api")]
                hub: Arc::default(),
                #[cfg(feature = "panel-api")]
                relay: std::sync::OnceLock::new(),
            });
            let (_shutdown_tx, shutdown_rx) = watch::channel(false);
            let server = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(handle_connection(
                        stream,
                        Arc::clone(&state),
                        shutdown_rx.clone(),
                    ));
                }
            });

            let diff = r#"{"projectId":"p1","host":"github.com","repository":"nckrtl/conn","number":715,"page":0,"pageSize":25}"#;
            // (request, status when served). Every endpoint serves a token holder that sends no
            // Origin, except the Nodes relay, which requires the mounted origin explicitly.
            let endpoints = [
                (("GET", "/health", None), 200),
                (("POST", "/api/send", Some("{")), 400),
                (("GET", "/api/requests", None), 200),
                (
                    (
                        "POST",
                        "/conn/rpc",
                        Some(r#"{"method":"server.getConfig","payload":{}}"#),
                    ),
                    503,
                ),
                (("POST", "/conn/pull-requests/diff", Some(diff)), 503),
                (
                    (
                        "POST",
                        "/conn/host-action",
                        Some(r#"{"action":"openExternal","url":"https://github.com/nckrtl/conn/pull/1"}"#),
                    ),
                    200,
                ),
                (("GET", "/conn/events", None), 200),
                (("POST", "/mcp", Some(r#"{"action":"servers"}"#)), 200),
                (("GET", "/api/desktop-nodes/status", None), 200),
            ];
            let other_loopback = format!("http://127.0.0.1:{}", port.wrapping_add(1).max(1));
            for (request, served) in endpoints {
                let endpoint = request.1;
                let no_origin = if endpoint.starts_with("/api/desktop-nodes/") {
                    403
                } else {
                    served
                };
                for (label, token, origin, expected) in [
                    ("mounted registered origin", Some(token.as_str()), Some(MOUNTED), served),
                    ("no Origin, valid token", Some(token.as_str()), None, no_origin),
                    (
                        "different HTTPS origin",
                        Some(token.as_str()),
                        Some("https://other.orbit.test"),
                        403,
                    ),
                    (
                        "loopback on another port",
                        Some(token.as_str()),
                        Some(other_loopback.as_str()),
                        403,
                    ),
                    ("Origin: null", Some(token.as_str()), Some("null"), 403),
                    ("no Origin, missing token", None, None, 401),
                    ("no Origin, wrong token", Some("0".repeat(64).as_str()), None, 401),
                ] {
                    assert_eq!(
                        raw_status(port, request, token, origin).await,
                        expected,
                        "{endpoint}: {label}"
                    );
                }
            }
            server.abort();
        });
    }

    /// A profile row registers both its `url` and its `dev.url`, but a mounted panel's bridge
    /// serves only the one it is mounted at: a page at the other origin is refused.
    #[cfg(feature = "panel-api")]
    #[test]
    fn a_panel_mounted_at_one_registered_origin_refuses_the_other() {
        use crate::addons::{load_profile_addons, set_test_panels_dir};
        use crate::web_panel::WebPanelConfig;

        const URL: &str = "https://panel.orbit.test";
        const DEV: &str = "http://localhost:5173";
        let temp = TempDir::new().expect("tempdir");
        let _user = set_test_panels_dir(temp.path().to_owned());
        let row = |preview: Option<&str>| {
            let mut row = serde_json::json!({
                "id": "panel", "driver": "orbit", "url": URL,
                "dev": { "url": DEV }, "capabilities": [CAPABILITY_API_SEND]
            });
            if let Some(preview) = preview {
                row["previewUrl"] = preview.into();
            }
            let section = conn_desktop::orbit::parse_profile_panels(
                &serde_json::json!({"schema":2,"items":[row]}),
            )
            .expect("profile panels");
            load_profile_addons(Some(&section), &section.orbit_descriptors())
                .into_iter()
                .find(|addon| addon.manifest.id == "panel")
                .expect("profile panel")
        };
        for (preview, mounted, other) in [(None, URL, DEV), (Some(DEV), DEV, URL)] {
            let addon = row(preview);
            assert_eq!(
                addon.registered_origins(),
                HashSet::from([URL.to_owned(), DEV.to_owned()])
            );
            let config = WebPanelConfig::for_addon(&addon);
            assert_eq!(config.credential_origin(None).as_deref(), Some(mounted));
            let bridge =
                WebBridge::start_with_config(config.bridge_config()).expect("start bridge");
            conn_ui::RT.block_on(async {
                let send = ("POST", "/api/send", Some("{"));
                let token = Some(bridge.token());
                assert_eq!(
                    raw_status(bridge.port(), send, token, Some(mounted)).await,
                    400
                );
                assert_eq!(raw_status(bridge.port(), send, token, None).await, 400);
                assert_eq!(
                    raw_status(bridge.port(), send, token, Some(other)).await,
                    403,
                    "mounted at {mounted}, a page at {other} is refused"
                );
                assert_eq!(
                    raw_status(bridge.port(), send, token, Some(&bridge.url())).await,
                    403,
                    "the bridge's own origin is not this panel's"
                );
            });
        }
    }

    #[test]
    fn mounted_origin_is_the_single_registered_origin_or_the_bridge_itself() {
        let own = "http://127.0.0.1:4000";
        assert_eq!(mounted_origin(&HashSet::new(), own).as_deref(), Some(own));
        let one = HashSet::from(["https://panel.orbit.test".to_owned()]);
        assert_eq!(
            mounted_origin(&one, own).as_deref(),
            Some("https://panel.orbit.test")
        );
        let two = HashSet::from(["https://a.test".to_owned(), "https://b.test".to_owned()]);
        assert_eq!(mounted_origin(&two, own), None);
        assert!(origin_served(None, None));
        assert!(origin_served(Some(own), Some(own)));
        for refused in [
            "null",
            "",
            "http://127.0.0.1:4001",
            "https://127.0.0.1:4000",
        ] {
            assert!(!origin_served(Some(refused), Some(own)), "{refused}");
        }
        assert!(!origin_served(Some(own), None));
    }

    /// The panel network policy admits exactly the origin a started bridge serves and the bridge's
    /// own loopback origin: the page's network allowlist and the bridge's `Origin` rule agree, and
    /// neither admits another loopback port.
    #[test]
    fn the_panel_network_policy_matches_the_bridge_origin_and_its_mounted_origin() {
        use super::super::web_panel::{PanelNetworkPolicy, PanelRequestKind, WebPanelConfig};

        let hosted = WebPanelConfig {
            id: "fleet-tools".to_owned(),
            label: "Fleet tools".to_owned(),
            external_url: Some("https://fleet-tools.example.test:8443/app".to_owned()),
            is_preview_route: false,
            static_root: None,
            capabilities: vec![CAPABILITY_API_SEND.to_owned()],
            registered_origins: HashSet::from(["https://fleet-tools.example.test:8443".to_owned()]),
            requests_store: None,
            orbit_route: None,
        };
        let mut bundled = hosted.clone();
        bundled.external_url = None;
        bundled.registered_origins.clear();
        bundled.static_root = Some(StaticAddonRoot {
            root_dir: std::path::PathBuf::from("/tmp/fleet-tools"),
            entry_rel_path: "index.html".to_owned(),
        });
        for config in [hosted, bundled] {
            let bridge_config = config.bridge_config();
            let bridge = WebBridge::start_with_config(bridge_config.clone()).expect("bridge");
            let served = mounted_origin(&bridge_config.allowed_origins, &bridge.url());
            let policy = PanelNetworkPolicy::for_panel(&config, Some(&bridge.url()));
            assert_eq!(policy.bridge_origin(), Some(bridge.url().as_str()));
            assert_eq!(policy.mounted_origin(), served.as_deref());
            let mounted = policy.mounted_origin().expect("a mounted origin");
            assert!(origin_served(Some(mounted), served.as_deref()));
            assert!(policy.allows(
                PanelRequestKind::Fetch,
                &format!("{}/api/send", bridge.url())
            ));
            let other_port = format!("http://127.0.0.1:{}", bridge.port.wrapping_add(1));
            assert!(!policy.allows(PanelRequestKind::Fetch, &format!("{other_port}/api/send")));
            assert!(!origin_served(Some(&other_port), served.as_deref()));
        }
    }
}
