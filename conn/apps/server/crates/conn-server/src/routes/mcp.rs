//! `/mcp`: the upstream tool server that agents and Swamp call (`crates/conn-mcp`). This file
//! authenticates the caller and hands the request to the service.
//!
//! Credentials, in order:
//! - an agent token `McpService::issue_thread_credential` issued for a thread;
//! - an MCP OAuth client session (`crate::oauth`) of an outside agent, at the access it was
//!   approved with, narrowed by `Conn-Mode-Limit`. A stored peer link's session is refused;
//! - an environment bearer session (the desktop, `conn-server auth session issue`, a session the Orbit
//!   Hub holds) with `orchestration:read`. With `orchestration:operate` it may start
//!   threads in any runtime mode, as it already may over `/ws`; without, it is read-only. A
//!   session an ordinary pairing code granted is refused (`auth::may_enter`). The upstream server
//!   takes only MCP OAuth clients here; see `crates/conn-mcp/README.md`, "Auth". A session the
//!   Orbit Hub holds for another environment's Node, on a host (`orbit-held-session`) or an
//!   instance (`orbit-held-<UUID>`, `auth::is_hub_held_subject`), names its sender thread and is
//!   governed by its Orbit grant rather than the Linked environments setting.

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use conn_mcp::{Caller, ClientCaller, McpConfig, McpService, PeerSender};
use serde_json::json;

use crate::{AppState, methods::Deps};

pub fn router() -> Router<AppState> {
    Router::new().route(
        "/mcp",
        any(mcp).layer(DefaultBodyLimit::max(conn_mcp::MAX_MCP_BODY_BYTES)),
    )
}

/// The service for these deps, or `None` without an engine and environment. `listen_address`
/// is where the server listens: the URL in every agent credential.
pub fn service(deps: &Deps, listen_address: SocketAddr) -> Option<Arc<McpService>> {
    config(deps, listen_address).map(McpService::new)
}

pub(super) fn config(deps: &Deps, listen_address: SocketAddr) -> Option<McpConfig> {
    let engine = deps.engine.clone()?;
    let environment = deps.environment.clone()?;
    let descriptor = environment.descriptor();
    let providers = deps.providers.clone();
    let defaults = environment.clone();
    let directory = environment.clone();
    let refresh_deps = deps.clone();
    Some(McpConfig {
        listen_address,
        refresh_provider: Some(Arc::new(move |id| {
            let deps = refresh_deps.clone();
            Box::pin(async move {
                crate::methods::provider::refresh(&deps, Some(&id)).await;
            })
        })),
        files: deps.files.clone(),
        features: deps.features.to_mcp(),
        worktrees: Some(conn_mcp::WorktreeConfig {
            directory: Arc::new(move || crate::host::worktrees_dir(&directory)),
            settings: Arc::new(move || serde_json::Value::Object(defaults.settings.raw())),
            terminals: deps.terminals.clone(),
            hub: deps.vcs.hub.clone(),
        }),
        engine,
        environment_id: environment.environment_id().to_owned(),
        label: {
            let environment = environment.clone();
            conn_mcp::Label::live(move || environment.label())
        },
        server_version: descriptor["serverVersion"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        platform: descriptor["platform"].clone(),
        providers: Arc::new(move || {
            let deps = Deps {
                providers: providers.clone(),
                ..Deps::default()
            };
            crate::methods::provider::server_providers(
                &deps,
                &conn_support::time::iso_from_ms(conn_support::time::now_ms()),
            )
        }),
        peers: deps
            .peers
            .clone()
            .map(|p| Arc::new(crate::peers::McpPeers(p)) as Arc<dyn conn_mcp::Peers>),
        settings: Some(settings_port(environment.clone())),
        pull_requests: crate::methods::pull_requests::mcp_host(deps),
        clone_repository: Some(crate::methods::source_control::clone_host(deps)),
        thread_filings: deps.thread_filings.clone(),
    })
}

/// The settings file as it stands (sparse: only what differs from the defaults).
fn full_settings(environment: &crate::environment::Environment) -> conn_mcp::SettingsMap {
    environment.settings.raw()
}

fn settings_port(environment: Arc<crate::environment::Environment>) -> conn_mcp::SettingsPort {
    let reader = environment.clone();
    conn_mcp::SettingsPort {
        read: Arc::new(move || full_settings(&reader)),
        update: Arc::new(move |patch| {
            let environment = environment.clone();
            Box::pin(async move {
                let writer = environment.clone();
                tokio::task::spawn_blocking(move || writer.settings.update_server(patch))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| format!("{e:?}"))?;
                Ok(full_settings(&environment))
            })
        }),
    }
}

/// `Conn-Mode-Limit: <runtimeMode>/<interactionMode>`: `Some(None)` when absent, `None` when
/// malformed.
fn mode_limit(headers: &HeaderMap) -> Option<Option<(&'static str, &'static str)>> {
    let Some(value) = headers.get("conn-mode-limit") else {
        return Some(None);
    };
    let text = value.to_str().ok()?.trim();
    let mut parts = text.split('/');
    let (runtime, interaction) = (parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let runtime = [
        "approval-required",
        "auto-accept-edits",
        "auto",
        "full-access",
    ]
    .into_iter()
    .find(|m| *m == runtime)?;
    let interaction = ["default", "plan"]
        .into_iter()
        .find(|m| *m == interaction)?;
    Some(Some((runtime, interaction)))
}

/// `withSenderThread`: `Conn-Sender-Thread: <environmentId>/<threadId>/<title>`, each
/// URI-encoded, from a linked client. A malformed header only loses the name.
fn sender_thread(headers: &HeaderMap) -> Option<PeerSender> {
    let text = headers.get("conn-sender-thread")?.to_str().ok()?.trim();
    let mut parts = text.split('/');
    let (environment, thread, title) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let decode = conn_files::assets::decode_component;
    let (environment_id, thread_id) = (decode(environment)?, decode(thread)?);
    if environment_id.trim().is_empty() || thread_id.trim().is_empty() {
        return None;
    }
    Some(PeerSender {
        environment_id,
        thread_id,
        title: decode(title)?,
    })
}

/// Only a peer link's session, or another environment's Orbit held session, names a thread
/// there; any other caller's header is ignored, however broad its scopes.
fn sender_thread_of(client: &ClientCaller, headers: &HeaderMap) -> Option<PeerSender> {
    client
        .names_remote_thread()
        .then(|| sender_thread(headers))
        .flatten()
}

fn json_refusal(status: StatusCode, error: &str, message: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        axum::Json(json!({"error": error, "message": message})),
    )
        .into_response()
}

async fn mcp(
    State(state): State<AppState>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(service) = state.deps.mcp.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let token = bearer(&headers);
    let caller = match token.and_then(|t| service.resolve_thread_token(t)) {
        Some(thread) => Some(Caller::Thread(thread)),
        // The auth store may reread `app.sqlite`: blocking work, off the runtime thread.
        None => match token.map(str::to_owned) {
            Some(token) => {
                let auth = state.auth.clone();
                match tokio::task::spawn_blocking(move || client_caller(&auth, &token)).await {
                    Ok(Ok(caller)) => caller,
                    Ok(Err(error)) => {
                        eprintln!("conn-server: mcp auth verification failed: {error}");
                        return crate::http::internal_reason("auth_verification_failed");
                    }
                    Err(error) => {
                        eprintln!("conn-server: mcp auth task failed: {error}");
                        return crate::http::internal_reason("auth_verification_failed");
                    }
                }
            }
            None => None,
        },
    };
    let Some(caller) = caller else {
        // No OAuth here, so no `resource_metadata`: an agent must never start a sign-in.
        let challenge = if token.is_some() {
            "Bearer error=\"invalid_token\""
        } else {
            "Bearer"
        };
        return (
            StatusCode::UNAUTHORIZED,
            [
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                (
                    header::WWW_AUTHENTICATE,
                    HeaderValue::from_static(challenge),
                ),
            ],
            axum::Json(json!({
                "error": "invalid_mcp_credential",
                "message": "A valid Conn MCP credential is required.",
            })),
        )
            .into_response();
    };
    // The transport allows no browser origin, refused before anything else, as upstream does.
    let caller = match caller {
        Caller::Client(mut client) if !headers.contains_key(header::ORIGIN) => {
            let Some(limit) = mode_limit(&headers) else {
                return json_refusal(
                    StatusCode::BAD_REQUEST,
                    "invalid_mode_limit",
                    "Conn-Mode-Limit must be <runtimeMode>/<interactionMode>, e.g. auto/default.",
                );
            };
            client.narrowed = limit;
            client.sender_thread = sender_thread_of(&client, &headers);
            // Stored peer-link sessions never get here: authentication refuses them
            // (`auth::may_enter`). Orbit-held sessions are authorized by Orbit's grant.
            Caller::Client(client)
        }
        other => other,
    };
    {
        let reply = service.handle(caller, &method, &headers, &body).await;
        let mut response = Response::new(reply.body.map_or_else(Body::empty, Body::from));
        *response.status_mut() = reply.status;
        for (name, value) in reply.headers {
            if let Ok(value) = HeaderValue::from_str(&value) {
                response.headers_mut().insert(name, value);
            }
        }
        if let Some(uds_path) = &state.deps.mcp_uds_path
            && let Ok(value) = HeaderValue::from_str(uds_path)
        {
            response.headers_mut().insert(
                axum::http::HeaderName::from_static(crate::acp_mcp_bridge::MCP_UDS_HEADER),
                value,
            );
        }
        response
    }
}

/// Handle to the local multiplexed UDS server for `acp-mcp-bridge`. Cleans up the socket file on drop.
#[cfg(unix)]
#[derive(Debug)]
pub struct UdsServerHandle {
    path: std::path::PathBuf,
    task: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
impl UdsServerHandle {
    pub fn abort(self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
impl Drop for UdsServerHandle {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Starts the multiplexed Unix Domain Socket listener for `acp-mcp-bridge` on `path`.
/// Every accepted bridge connection runs concurrent in-flight MCP requests over a single persistent
/// socket, calling the exact same authentication and `McpService::handle` pipeline as HTTP `/mcp`.
#[cfg(unix)]
pub fn start_uds_server(
    state: AppState,
    path: std::path::PathBuf,
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
) -> Option<UdsServerHandle> {
    use std::os::unix::fs::PermissionsExt;

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(&path);
    let listener = match tokio::net::UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!(
                "conn-server: could not bind MCP UDS {}: {error}",
                path.display()
            );
            return None;
        }
    };
    // Restrict socket to the owning user so other local users cannot reach `/mcp`.
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    let cleanup_path = path.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop_rx.wait_for(|stop| *stop) => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let state = state.clone();
                    tokio::spawn(async move {
                        serve_uds_connection(state, stream).await;
                    });
                }
            }
        }
        let _ = std::fs::remove_file(&cleanup_path);
    });
    Some(UdsServerHandle { path, task })
}

#[cfg(unix)]
async fn serve_uds_connection(state: AppState, stream: tokio::net::UnixStream) {
    use crate::acp_mcp_bridge::{UdsRequest, UdsResponse, read_uds_frame, write_uds_frame};

    const MAX_INFLIGHT_PER_BRIDGE: usize = 64;

    let (mut read_half, mut write_half) = stream.into_split();
    let (write_tx, mut write_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(128);
    let writer = tokio::spawn(async move {
        while let Some(frame) = write_rx.recv().await {
            if write_uds_frame(&mut write_half, &frame).await.is_err() {
                return;
            }
        }
    });

    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_INFLIGHT_PER_BRIDGE));
    let mut tasks = tokio::task::JoinSet::new();
    while let Ok(Some(bytes)) = read_uds_frame(&mut read_half).await {
        let Ok(req) = serde_json::from_slice::<UdsRequest>(&bytes) else {
            continue;
        };
        let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
            break;
        };
        let state = state.clone();
        let write_tx = write_tx.clone();
        tasks.spawn(async move {
            let _permit = permit;
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            headers.insert(
                header::ACCEPT,
                HeaderValue::from_static("application/json, text/event-stream"),
            );
            if let Ok(v) = HeaderValue::from_str(&req.auth) {
                headers.insert(header::AUTHORIZATION, v);
            }
            if let Some(sid) = &req.sid
                && let Ok(v) = HeaderValue::from_str(sid)
            {
                headers.insert(axum::http::HeaderName::from_static("mcp-session-id"), v);
            }
            if let Some(ver) = &req.ver
                && let Ok(v) = HeaderValue::from_str(ver)
            {
                headers.insert(
                    axum::http::HeaderName::from_static("mcp-protocol-version"),
                    v,
                );
            }
            let response = mcp(State(state), Method::POST, headers, Bytes::from(req.body)).await;
            let status = response.status().as_u16();
            let sid = response
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let ct = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let body_bytes =
                axum::body::to_bytes(response.into_body(), conn_mcp::MAX_MCP_BODY_BYTES)
                    .await
                    .unwrap_or_default();
            let resp = UdsResponse {
                seq: req.seq,
                status,
                sid,
                ct,
                body: String::from_utf8_lossy(&body_bytes).into_owned(),
            };
            if let Ok(encoded) = serde_json::to_vec(&resp) {
                let _ = write_tx.send(encoded).await;
            }
        });
        while tasks.try_join_next().is_some() {}
    }
    while tasks.join_next().await.is_some() {}
    drop(write_tx);
    let _ = writer.await;
}

/// An MCP OAuth client at its approved access, else a native bearer session with its scopes.
/// Blocking: the auth store may reread `app.sqlite`.
fn client_caller(
    auth: &crate::auth::AuthStore,
    token: &str,
) -> Result<Option<Caller>, crate::auth::AuthError> {
    if let Some(client) = auth.authenticate_mcp_client(token)? {
        return Ok(Some(Caller::Client(ClientCaller {
            session_id: client.session_id,
            max_runtime_mode: crate::auth::MCP_ACCESS_LEVELS
                .iter()
                .copied()
                .find(|level| *level == client.access && *level != "read-only"),
            label: client.label,
            linked: client.peer_link,
            narrowed: None,
            sender_thread: None,
            scopes: None,
            orbit_held: false,
            task_relay: false,
        })));
    }
    let Some(principal) = auth.authenticate_bearer(token)? else {
        return Ok(None);
    };
    Ok(principal.has_scope("orchestration:read").then(|| {
        Caller::Client(ClientCaller {
            session_id: principal.session_id.clone(),
            max_runtime_mode: principal
                .has_scope("orchestration:operate")
                .then_some("full-access"),
            scopes: Some(principal.scopes.clone()),
            orbit_held: principal.hub_held(),
            task_relay: principal.subject == "orbit-agent-conn-prompt"
                && principal.has_scope("orchestration:operate"),
            ..ClientCaller::default()
        })
    }))
}

pub(super) fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim())
        .filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(value: &str) -> Option<PeerSender> {
        let mut headers = HeaderMap::new();
        headers.insert("conn-sender-thread", HeaderValue::from_str(value).unwrap());
        sender_thread(&headers)
    }

    #[test]
    fn the_sender_header_decodes_as_upstream_writes_it() {
        let enc = conn_support::ids::encode_component;
        let header = ["env-a", "thread:1", "Fix a/b 🚀"].map(enc).join("/");
        assert_eq!(
            parse(&header),
            Some(PeerSender {
                environment_id: "env-a".into(),
                thread_id: "thread:1".into(),
                title: "Fix a/b 🚀".into(),
            })
        );
        assert_eq!(
            parse("env-a/thread-1/").map(|s| s.title),
            Some(String::new())
        );
        for bad in [
            "env-a/thread-1",
            "env-a/thread-1/t/extra",
            "env-a/%zz/t",
            "/thread-1/t",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    /// The auth gate: a stored peer link's MCP session no longer enters (plan 227), and an MCP
    /// client that is no link names no sender.
    #[test]
    fn a_peer_link_session_is_refused_and_an_agent_names_no_sender() {
        let dir = std::env::temp_dir().join(format!(
            "conn-server-mcp-sender-{}",
            crate::auth::random_hex(6)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = crate::auth::AuthStore::open(dir.join("auth.json")).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "conn-sender-thread",
            HeaderValue::from_static("env-a/thread-1/Planner"),
        );
        let link = auth
            .issue_mcp_client_session("Peer", "auto", true, Default::default(), 60_000)
            .unwrap();
        assert_eq!(client_caller(&auth, &link.token), Ok(None));
        let agent = auth
            .issue_mcp_client_session("Agent", "auto", false, Default::default(), 60_000)
            .unwrap();
        let Ok(Some(Caller::Client(client))) = client_caller(&auth, &agent.token) else {
            panic!("an MCP client")
        };
        assert!(!client.linked);
        assert_eq!(sender_thread_of(&client, &headers), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A session the Orbit Hub holds for another environment's Node names its sender: a
    /// host's (CLI-issued as `orbit-held-session`, or from a stored historical held code) and an
    /// instance's (CLI-issued under `orbit-held-<UUID>`). Another CLI session does not, whatever its label, and an ordinary
    /// device session no longer enters (plan 227).
    #[test]
    fn only_an_orbit_held_native_session_names_a_sender() {
        let dir = std::env::temp_dir().join(format!(
            "conn-server-mcp-native-sender-{}",
            crate::auth::random_hex(6)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = crate::auth::AuthStore::open(dir.join("auth.json")).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "conn-sender-thread",
            HeaderValue::from_static("env-a/thread-1/Planner"),
        );
        let scopes: Vec<String> = ["orchestration:read", "orchestration:operate"]
            .map(str::to_owned)
            .to_vec();
        let pairing = || crate::auth::PairingRequest {
            scopes: scopes.clone(),
            label: None,
            ttl_ms: 60_000,
            session_ttl_ms: None,
        };
        let held = auth.seed_orbit_held_pairing_for_test(pairing()).unwrap();
        let device = auth.issue_pairing(pairing()).unwrap();
        let cli = |subject: Option<String>, label: &str| {
            auth.issue_session(crate::auth::SessionRequest {
                scopes: scopes.clone(),
                label: Some(label.to_owned()),
                subject,
                ttl_ms: 60_000,
            })
            .unwrap()
            .token
        };
        let exchange = |code: &str| auth.exchange(code, None, Default::default()).unwrap().token;
        assert_eq!(client_caller(&auth, &exchange(&device.code)), Ok(None));
        let instance = format!("orbit-held-{}", conn_support::uuid_v4().replace('-', ""));
        for (token, names) in [
            (exchange(&held.code), true),
            (
                cli(
                    Some(crate::auth::SUBJECT_ORBIT_HELD.into()),
                    "nick via Orbit",
                ),
                true,
            ),
            (cli(Some(instance), "nick via Orbit"), true),
            (cli(None, "nick via Orbit"), false),
            (cli(Some("orbit-held-x".into()), "Orbit Hub"), false),
        ] {
            let Ok(Some(Caller::Client(client))) = client_caller(&auth, &token) else {
                panic!("a native client")
            };
            assert!(!client.linked);
            assert_eq!(client.orbit_held, names);
            assert_eq!(client.max_runtime_mode, Some("full-access"));
            assert_eq!(
                sender_thread_of(&client, &headers).map(|s| s.thread_id),
                names.then(|| "thread-1".to_owned()),
                "orbit held {names}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn uds_server_enforces_owner_mode_routes_requests_and_cleans_up() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "conn-server-mcp-uds-{}",
            crate::auth::random_hex(6)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("mcp-bridge.sock");
        let auth = crate::auth::AuthStore::open(dir.join("auth.json")).unwrap();
        let (_desc_tx, descriptor) = tokio::sync::watch::channel(serde_json::json!({}));
        let state = AppState {
            table: Arc::new(crate::MethodTable::new()),
            auth,
            descriptor,
            engine: None,
            deps: Deps::default(),
        };
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let handle = start_uds_server(state, sock.clone(), stop_rx).expect("bind UDS");
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "MCP UDS socket must be owner-only (0600)");

        let mut stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
        let req = crate::acp_mcp_bridge::UdsRequest {
            seq: 7,
            auth: "Bearer invalid".into(),
            sid: None,
            ver: None,
            body: r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#.into(),
        };
        let encoded = serde_json::to_vec(&req).unwrap();
        crate::acp_mcp_bridge::write_uds_frame(&mut stream, &encoded)
            .await
            .unwrap();
        let raw_resp = crate::acp_mcp_bridge::read_uds_frame(&mut stream)
            .await
            .unwrap()
            .expect("response frame");
        let resp: crate::acp_mcp_bridge::UdsResponse = serde_json::from_slice(&raw_resp).unwrap();
        assert_eq!(resp.seq, 7);
        // Without McpService attached, routes::mcp returns 404 identically to HTTP /mcp.
        assert_eq!(resp.status, 404);

        drop(stream);
        let _ = stop_tx.send(true);
        handle.abort();
        assert!(!sock.exists(), "socket file must be removed on shutdown");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
