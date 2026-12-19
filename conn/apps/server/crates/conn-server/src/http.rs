//! HTTP routes: the environment descriptor, pairing and auth, and the `/ws` upgrade.
//! Shapes follow `packages/contracts/src/environmentHttp.ts` and `auth.ts`.

pub mod controllers;
pub mod middleware;

use std::{collections::HashMap, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self as axum_middleware, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};

use conn_engine::Engine;

use crate::{
    auth::{self, AccessChange, AuthStore, Principal},
    session::{self, SessionOptions},
    session_v3,
    table::{CallContext, MethodTable},
};

pub const ORCHESTRATION_PROTOCOL_VERSION: u32 = 2;
const ORCHESTRATION_PROTOCOL_QUERY_PARAM: &str = "orchestrationProtocol";
/// The largest client message `/ws` accepts.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub table: Arc<MethodTable>,
    pub auth: Arc<AuthStore>,
    /// `ExecutionEnvironmentDescriptor`, current after each reload (`crate::reload`).
    pub descriptor: tokio::sync::watch::Receiver<Value>,
    /// Backs the orchestration snapshot routes; without it they answer 404.
    pub engine: Option<Arc<dyn Engine>>,
    /// The services the method table was built from, for the routes in `routes/`.
    pub deps: crate::methods::Deps,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("table", &self.table)
            .field("auth", &self.auth)
            .field("descriptor", &self.descriptor)
            .field("deps", &self.deps)
            .finish_non_exhaustive()
    }
}

pub fn router(state: AppState) -> Router {
    let (laravel_router, extra_routes) = match state.deps.laravel_app.as_ref() {
        Some(app) => {
            crate::laravel_app::attach_state(app, state.clone());
            (app.router(), app.extra_routes())
        }
        None => (
            crate::laravel_app::router_for_state(state.clone()),
            Arc::from([]),
        ),
    };
    // Raw Axum streaming/specialized routes match first; all standard REST routes are served by
    // the embedded Laravel router. CORS wraps the combined outermost router so every route
    // (including Laravel routes and OPTIONS preflight) receives identical CORS headers.
    Router::new()
        .route("/ws", get(ws))
        .merge(crate::routes::router())
        .with_state(state)
        .fallback_service(laravel_router.layer(axum_middleware::from_fn_with_state(
            extra_routes,
            laravel_parity,
        )))
        .layer(axum_middleware::from_fn(cors))
}

/// Original `x-forwarded-proto` header captured before Laravel's `TrustProxies` runs.
///
/// Preserves `origin/main` unconditional `X-Forwarded-Proto` parity across reverse proxies and
/// `oneshot` unit tests where `ConnectInfo<SocketAddr>` is absent.
#[derive(Clone, Debug)]
pub struct ForwardedProto(pub(crate) Option<String>);

/// Preserves exact Axum path matching, empty `404` fallback, and `405 Method Not Allowed`
/// empty-body semantics for routes served by the embedded Laravel router:
/// - Short-circuits any path not registered in [`controllers::register_routes`] (including
///   non-root trailing slashes like `/health/`) with an empty `404` so unmatched requests never
///   reach Laravel's `ServeDir` (`<state-dir>/public`) or HTML 404 renderer.
/// - Captures `x-forwarded-proto` before Laravel's `TrustProxies` runs.
/// - Strips Laravel's negotiated error body on `405`, preserving the `Allow` header.
async fn laravel_parity(
    State(extra_routes): State<Arc<[String]>>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if !controllers::is_registered_path(path) && !extra_routes.iter().any(|uri| uri == path) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let forwarded_proto = request
        .headers()
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    request
        .extensions_mut()
        .insert(ForwardedProto(forwarded_proto));
    let response = next.run(request).await;
    if response.status() == StatusCode::METHOD_NOT_ALLOWED {
        let mut empty = StatusCode::METHOD_NOT_ALLOWED.into_response();
        if let Some(allow) = response.headers().get(header::ALLOW) {
            empty.headers_mut().insert(header::ALLOW, allow.clone());
        }
        return empty;
    }
    response
}

/// Packaged T3 allows any origin: credentials are bearer tokens, never cookies.
async fn cors(request: Request, next: Next) -> Response {
    let mut response = if request.method() == Method::OPTIONS {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(
            "authorization, b3, traceparent, content-type, dpop, x-t3-orchestration-protocol",
        ),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    response
}

/// The bearer session behind a request, or the 401/500 refusing it (sync, for blocking tasks).
pub(crate) fn authenticated_blocking(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Principal, Box<Response>> {
    let Some(token) = bearer(headers) else {
        return Err(Box::new(auth_invalid("missing_credential")));
    };
    match state.auth.authenticate_bearer(token) {
        Ok(Some(principal)) => Ok(principal),
        Ok(None) => Err(Box::new(auth_invalid("invalid_credential"))),
        Err(error) => {
            eprintln!("conn-server: bearer auth check failed: {error}");
            Err(Box::new(internal_reason("auth_verification_failed")))
        }
    }
}

/// The bearer session behind a request that needs `scope` (sync, for blocking tasks).
pub(crate) fn require_scope_blocking(
    state: &AppState,
    headers: &HeaderMap,
    scope: &str,
) -> Result<Principal, Box<Response>> {
    let principal = authenticated_blocking(state, headers)?;
    if !principal.has_scope(scope) {
        return Err(Box::new(scope_required(scope)));
    }
    Ok(principal)
}

/// `EnvironmentScopeRequiredError`, 403.
pub(crate) fn scope_required(scope: &str) -> Response {
    Json(scope_required_body(scope)).with_status(StatusCode::FORBIDDEN)
}

fn scope_required_body(scope: &str) -> Value {
    json!({
        "_tag": "EnvironmentScopeRequiredError",
        "code": "insufficient_scope",
        "requiredScope": auth::legacy_parent(scope),
        "requiredPermission": scope,
        "traceId": trace_id(),
    })
}

pub(crate) fn internal(reason: &str, error: std::io::Error) -> Response {
    eprintln!("conn-server: {reason}: {error}");
    Json(json!({
        "_tag": "EnvironmentInternalError",
        "code": "internal_error",
        "reason": reason,
        "traceId": trace_id(),
    }))
    .with_status(StatusCode::INTERNAL_SERVER_ERROR)
}

pub(crate) fn error_invalid() -> Response {
    error(
        StatusCode::BAD_REQUEST,
        "EnvironmentRequestInvalidError",
        "invalid_request",
        "invalid_command",
    )
}

/// `EnvironmentInternalError`, 500. The cause goes to the log, never to the client.
pub(crate) fn internal_reason(reason: &str) -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "EnvironmentInternalError",
        "internal_error",
        reason,
    )
}

async fn ws(
    upgrade: yawc::IncomingUpgrade,
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let protocol = match query
        .get(ORCHESTRATION_PROTOCOL_QUERY_PARAM)
        .map(String::as_str)
    {
        Some(conn_proto::ORCHESTRATION_PROTOCOL_V2) => conn_proto::PROTOCOL_VERSION_V2,
        Some(conn_proto::ORCHESTRATION_PROTOCOL_V3) if session_v3::enabled() => {
            conn_proto::PROTOCOL_VERSION_V3
        }
        _ => {
            return Json(json!({
                "code": "orchestration_protocol_incompatible",
                "message": format!("Update this client to one that supports orchestration protocol {ORCHESTRATION_PROTOCOL_VERSION}."),
                "orchestrationProtocolVersion": ORCHESTRATION_PROTOCOL_VERSION,
            }))
            .with_status(StatusCode::UPGRADE_REQUIRED);
        }
    };
    let principal = match authenticate_upgrade(&state, &query, &headers, "rpc").await {
        Ok(Some(principal)) => principal,
        Ok(None) => {
            let reason =
                if query.contains_key("wsTicket") || headers.contains_key(header::AUTHORIZATION) {
                    "invalid_credential"
                } else {
                    "missing_credential"
                };
            return auth_invalid(reason);
        }
        Err(response) => return *response,
    };
    let session_id = principal.session_id.clone();
    let shutdown = state.deps.shutdown.clone();
    let (revocation, gate) = RevocationGate::pair();
    let options = SessionOptions {
        frame_parts: protocol == conn_proto::PROTOCOL_VERSION_V2
            && query.contains_key(conn_ws::frame_parts::QUERY_PARAM),
        max_message_bytes: MAX_MESSAGE_BYTES,
        context: CallContext {
            headers: Vec::new(),
            principal: Some(Arc::new(principal)),
            ..CallContext::default()
        },
        gate: Some(gate),
        engine: state.engine.clone(),
        turn_hub: state.deps.turn_hub.clone(),
        shutdown: shutdown.as_ref().map(session::Shutdown::watch),
    };
    let table = state.table.clone();
    let auth = state.auth;
    let ws_options = if protocol == conn_proto::PROTOCOL_VERSION_V3 {
        session_v3::binary_ws_options(MAX_MESSAGE_BYTES)
    } else {
        session::deflate_options(MAX_MESSAGE_BYTES)
    };
    let Ok((response, socket)) = upgrade.upgrade(ws_options) else {
        return error_invalid();
    };
    let ws_guard = shutdown.as_ref().map(session::Shutdown::track);
    tokio::spawn(async move {
        let _ws_guard = ws_guard;
        let Ok(socket) = socket.await else { return };
        let _connected = auth.connect(&session_id);
        // A revoked session loses its open sockets at once, as with the T3 server. Revocation
        // closes the session's gate, so the session drops its calls and queued frames and ends
        // with `1008 access revoked`: clients tell withdrawn access from a dropped connection.
        let watch = async {
            revoked(&auth, &session_id).await;
            revocation.revoke();
            std::future::pending::<()>().await;
        };
        if protocol == conn_proto::PROTOCOL_VERSION_V3 {
            tokio::select! {
                _ = session_v3::run(socket, table, options) => {}
                () = watch => {}
            }
        } else {
            tokio::select! {
                _ = session::run(socket, table, options) => {}
                () = watch => {}
            }
        }
    });
    response.into_response()
}

/// The gate of one `/ws` session, closed when its auth session is revoked or expires.
struct RevocationGate(tokio::sync::watch::Receiver<bool>);

/// Closes a [`RevocationGate`].
struct Revocation(tokio::sync::watch::Sender<bool>);

impl Revocation {
    fn revoke(&self) {
        self.0.send_replace(true);
    }
}

impl RevocationGate {
    fn pair() -> (Revocation, session::SessionGate) {
        let (tx, rx) = tokio::sync::watch::channel(false);
        (Revocation(tx), session::SessionGate(Arc::new(Self(rx))))
    }
}

impl session::Gate for RevocationGate {
    fn state(&self) -> session::GateState {
        if *self.0.borrow() {
            session::GateState::Closed
        } else {
            session::GateState::Open
        }
    }

    fn closed(&self) -> futures_core::future::BoxFuture<'static, ()> {
        let mut rx = self.0.clone();
        Box::pin(async move {
            // The sender only goes when the session ends; until a revocation, never resolve.
            if rx.wait_for(|revoked| *revoked).await.is_err() {
                std::future::pending::<()>().await;
            }
        })
    }

    fn changed(&self) -> futures_core::future::BoxFuture<'static, ()> {
        // Never paused: only closing changes what this gate allows.
        self.closed()
    }
}

/// A periodic check that never catches up. tokio's default (`Burst`) fires every missed tick
/// back to back: after a 3-day container freeze, 8,640 checks at once for a 30 s period.
pub(crate) fn check_every(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// Resolves once `session_id` is revoked or expires, here or by another process (the CLI).
pub(crate) async fn revoked(auth: &Arc<AuthStore>, session_id: &str) {
    let mut changes = auth.subscribe();
    let mut check = check_every(Duration::from_secs(30));
    let session_active = || {
        let id = session_id.to_owned();
        async move {
            match auth.blocking(move |auth| auth.session_active(&id)).await {
                Ok(Ok(active)) => active,
                Ok(Err(error)) => {
                    eprintln!("conn-server: failed to verify active session: {error}");
                    false
                }
                Err(error) => {
                    eprintln!("conn-server: active session check task failed: {error}");
                    false
                }
            }
        }
    };
    loop {
        tokio::select! {
            change = changes.recv() => match change {
                Ok(AccessChange::ClientRemoved(id)) if id == session_id => return,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if !session_active().await {
                        return;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
                _ => {}
            },
            _ = check.tick() => {
                if !session_active().await {
                    return;
                }
            }
        }
    }
}

/// `authenticateWebSocketUpgrade`: a ticket for the route's scope, else a bearer header.
/// Fails closed with a `500 EnvironmentInternalError` response when the auth store cannot be read.
pub(crate) async fn authenticate_upgrade(
    state: &AppState,
    query: &HashMap<String, String>,
    headers: &HeaderMap,
    scope: &str,
) -> Result<Option<Principal>, Box<Response>> {
    let ticket = query
        .get("wsTicket")
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    let bearer_token = ticket
        .is_none()
        .then(|| bearer(headers).map(str::to_owned))
        .flatten();
    if ticket.is_none() && bearer_token.is_none() {
        return Ok(None);
    }
    let scope = scope.to_owned();
    match state
        .auth
        .blocking(move |auth| match ticket {
            Some(ticket) => auth.authenticate_ticket(&ticket, &scope),
            None => match bearer_token {
                Some(t) => auth.authenticate_bearer(&t),
                None => Ok(None),
            },
        })
        .await
    {
        Ok(Ok(principal)) => Ok(principal),
        Ok(Err(error)) => {
            eprintln!("conn-server: websocket upgrade auth failed: {error}");
            Err(Box::new(internal_reason("auth_verification_failed")))
        }
        Err(error) => {
            eprintln!("conn-server: websocket upgrade auth task failed: {error}");
            Err(Box::new(internal_reason("auth_verification_failed")))
        }
    }
}

pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim())
        .filter(|t| !t.is_empty())
}

pub(crate) fn trace_id() -> String {
    conn_support::hex::random_hex(16)
}

pub(crate) fn auth_invalid(reason: &str) -> Response {
    error(
        StatusCode::UNAUTHORIZED,
        "EnvironmentAuthInvalidError",
        "auth_invalid",
        reason,
    )
}

pub(crate) fn error(status: StatusCode, tag: &str, code: &str, reason: &str) -> Response {
    Json(json!({ "_tag": tag, "code": code, "reason": reason, "traceId": trace_id() }))
        .with_status(status)
}

trait WithStatus {
    fn with_status(self, status: StatusCode) -> Response;
}

impl<T: IntoResponse> WithStatus for T {
    fn with_status(self, status: StatusCode) -> Response {
        (status, self).into_response()
    }
}

#[cfg(test)]
mod tests {
    use crate::auth::ClientInfo;

    /// A thaw after a freeze in which the monotonic clock ran on: one tick, then the period.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_check_fires_once_after_a_long_freeze() {
        let mut check = super::check_every(std::time::Duration::from_secs(30));
        check.tick().await;
        for jump in [10 * 60, 2 * 3600, 3 * 86_400] {
            tokio::time::advance(std::time::Duration::from_secs(jump)).await;
            let mut ticks = 0;
            while tokio::time::timeout(std::time::Duration::ZERO, check.tick())
                .await
                .is_ok()
            {
                ticks += 1;
            }
            assert_eq!(ticks, 1, "after +{jump}s");
        }
    }

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// Conn desktop's SSH setup reuses a host's server only when `GET /` answers 2xx.
    #[tokio::test]
    async fn the_root_answers_for_the_ssh_readiness_probe() {
        let (addr, _) = serve().await;
        let (status, _) = call(addr, "GET / HTTP/1.1", "").await;
        assert_eq!(status, 200);
    }

    /// A code for a session the Orbit Gateway holds, with the standard scopes: the pairing
    /// that still grants a session that may enter (plan 227).
    fn held_code(auth: &AuthStore, ttl_ms: u64) -> auth::IssuedPairingCode {
        auth.issue_orbit_held_pairing(auth::PairingRequest::standard(None, ttl_ms))
            .unwrap()
    }

    async fn serve() -> (std::net::SocketAddr, Arc<AuthStore>) {
        serve_with(None).await
    }

    async fn serve_with(engine: Option<Arc<dyn Engine>>) -> (std::net::SocketAddr, Arc<AuthStore>) {
        serve_with_deps(engine, Default::default()).await
    }

    async fn serve_with_deps(
        engine: Option<Arc<dyn Engine>>,
        deps: crate::methods::Deps,
    ) -> (std::net::SocketAddr, Arc<AuthStore>) {
        let auth = AuthStore::in_memory();
        let state = AppState {
            table: Arc::new(MethodTable::new()),
            auth: auth.clone(),
            descriptor: crate::environment::fixed_descriptor(crate::environment::descriptor(
                "env-test", "Test", false, None,
            )),
            engine,
            deps,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await });
        (addr, auth)
    }

    /// A server whose auth store keeps `auth.json` in a temp folder, with `/mcp` served.
    async fn serve_on_disk(dir: &std::path::Path) -> (std::net::SocketAddr, Arc<AuthStore>) {
        serve_on_disk_with(dir, false).await
    }

    /// [`serve_on_disk`], with peer links when `peers`.
    async fn serve_on_disk_with(
        dir: &std::path::Path,
        peers: bool,
    ) -> (std::net::SocketAddr, Arc<AuthStore>) {
        let auth = AuthStore::open(dir.join("auth.json")).unwrap();
        let environment = Arc::new(
            crate::environment::Environment::load(dir, None, dir.to_owned(), Default::default())
                .unwrap(),
        );
        let engine: Arc<dyn Engine> = Arc::new(
            conn_engine::SqliteEngine::open(conn_engine::EngineConfig::new(
                dir.join("engine.sqlite"),
            ))
            .unwrap(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut deps = crate::methods::Deps {
            peers: peers.then(|| crate::peers::PeerLinks::new(environment.clone(), engine.clone())),
            environment: Some(environment),
            engine: Some(engine),
            ..Default::default()
        };
        deps.mcp = crate::routes::mcp::service(&deps, addr);
        let state = AppState {
            table: Arc::new(MethodTable::new()),
            auth: auth.clone(),
            descriptor: crate::environment::fixed_descriptor(crate::environment::descriptor(
                "env-test", "Test", false, None,
            )),
            engine: None,
            deps,
        };
        tokio::spawn(async move { axum::serve(listener, router(state)).await });
        (addr, auth)
    }

    /// How long a 100 ms sleep on this (single) runtime thread takes while `request` runs: a
    /// handler that blocks the thread delays it by as long as it blocks.
    async fn sleep_while(
        addr: std::net::SocketAddr,
        head: &'static str,
        body: &'static str,
    ) -> Duration {
        let request = tokio::spawn(async move { call(addr, head, body).await });
        let started = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let slept = started.elapsed();
        request.await.unwrap();
        slept
    }

    /// Minting a pairing code writes `auth.json` under its file lock. While another process
    /// holds the lock, the runtime thread must stay free.
    #[tokio::test(flavor = "current_thread")]
    async fn a_pairing_code_write_waits_off_the_runtime_thread() {
        let dir = std::env::temp_dir().join(format!("conn-http-lock-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (addr, auth) = serve_on_disk(&dir).await;
        let token = auth
            .issue_session(auth::SessionRequest {
                scopes: auth::STANDARD_SCOPES
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
                label: None,
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap()
            .token;
        let (held, release) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
        let lock = dir.join("auth.lock");
        let holder = std::thread::spawn(move || {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(lock)
                .unwrap();
            file.lock().unwrap();
            held.0.send(()).unwrap();
            let _ = release.1.recv_timeout(Duration::from_millis(800));
        });
        held.1.recv().unwrap();
        let head: &'static str = Box::leak(
            format!("POST /api/auth/pairing-token HTTP/1.1\r\nauthorization: Bearer {token}\r\ncontent-type: application/json").into_boxed_str(),
        );
        // A plain device code: it writes `auth.json` under the same lock.
        let request = tokio::spawn(async move { call(addr, head, "{}").await });
        let started = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let slept = started.elapsed();
        release.0.send(()).unwrap();
        let (status, _) = request.await.unwrap();
        holder.join().unwrap();
        assert_eq!(status, 200);
        assert!(
            slept < Duration::from_millis(400),
            "the runtime thread was blocked for {slept:?}"
        );
    }

    /// `/mcp` authenticates through the auth store, which rereads `auth.json` when another
    /// process changed it. A slow read (here a FIFO with no writer yet) must not block the
    /// runtime thread.
    #[tokio::test(flavor = "current_thread")]
    async fn mcp_reads_the_auth_store_off_the_runtime_thread() {
        let dir = std::env::temp_dir().join(format!("conn-http-fifo-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (addr, _auth) = serve_on_disk(&dir).await;
        let file = dir.join("auth.json");
        let _ = std::fs::remove_file(&file);
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&file)
                .status()
                .unwrap()
                .success(),
            "mkfifo"
        );
        // After 800 ms, feed every reader the FIFO gets (each reread sees a new stamp).
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = std::thread::spawn({
            let done = done.clone();
            move || {
                use std::io::Write;
                use std::os::unix::fs::OpenOptionsExt;
                std::thread::sleep(Duration::from_millis(800));
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    if let Ok(mut fifo) = std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
                        .open(&file)
                    {
                        let _ = fifo.write_all(br#"{"version":1,"sessions":[],"pairingLinks":[]}"#);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        });
        let slept = sleep_while(
            addr,
            "POST /mcp HTTP/1.1\r\nauthorization: Bearer unknown\r\ncontent-type: application/json\r\naccept: application/json, text/event-stream",
            "{}",
        )
        .await;
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        writer.join().unwrap();
        assert!(
            slept < Duration::from_millis(400),
            "the runtime thread was blocked for {slept:?}"
        );
    }

    /// `logout` takes an MCP-audience bearer too: it ends that session, and `/mcp` then
    /// refuses the token.
    #[tokio::test(flavor = "current_thread")]
    async fn logout_ends_an_mcp_session() {
        let dir =
            std::env::temp_dir().join(format!("conn-http-mcp-logout-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (addr, auth) = serve_on_disk(&dir).await;
        let issued = auth
            .issue_mcp_client_session(
                "Agent",
                "auto",
                false,
                ClientInfo::default(),
                auth::MAX_TTL_MS,
            )
            .unwrap();
        let bearer = format!("authorization: Bearer {}", issued.token);
        let init = format!(
            "POST /mcp HTTP/1.1\r\n{bearer}\r\ncontent-type: application/json\r\naccept: application/json, text/event-stream"
        );
        let body = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#;
        assert_eq!(call(addr, &init, body).await.0, 200);
        let (status, reply) = call(
            addr,
            &format!("POST /api/auth/logout HTTP/1.1\r\n{bearer}"),
            "",
        )
        .await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(
            serde_json::from_str::<Value>(&reply).unwrap(),
            json!({"sessionId": issued.principal.session_id, "revoked": true})
        );
        assert_eq!(call(addr, &init, body).await.0, 401);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Another environment's Orbit held session is a native bearer session with the standard
    /// scopes. On `/mcp` it still keeps to the `T3-Mode-Limit` its caller sends: below
    /// full-access/default it may not change environment settings, and with no limit it may.
    #[tokio::test(flavor = "current_thread")]
    async fn a_native_held_session_keeps_the_mode_limit() {
        let dir =
            std::env::temp_dir().join(format!("conn-http-mcp-held-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (addr, auth) = serve_on_disk_with(&dir, true).await;
        let token = auth
            .issue_session(auth::SessionRequest {
                scopes: auth::STANDARD_SCOPES
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
                label: Some("Orbit held session".into()),
                subject: Some(auth::SUBJECT_ORBIT_HELD.into()),
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap()
            .token;
        let update = |limit: Option<&str>| {
            let limit = limit.map_or(String::new(), |l| format!("\r\nt3-mode-limit: {l}"));
            let head = format!(
                "POST /mcp HTTP/1.1\r\nauthorization: Bearer {token}\r\ncontent-type: application/json\r\naccept: application/json, text/event-stream{limit}"
            );
            async move {
                let init = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"peer","version":"1"}}}"#;
                let (status, response_head, _) = call_full(addr, &head, init).await;
                assert_eq!(status, 200, "{response_head}");
                let session = response_head
                    .lines()
                    .find_map(|l| l.strip_prefix("mcp-session-id:"))
                    .unwrap()
                    .trim()
                    .to_owned();
                let head = format!(
                    "{head}\r\nmcp-session-id: {session}\r\nmcp-protocol-version: 2025-06-18"
                );
                let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"conn_environment_preferences_update","arguments":{"newWorktreesStartFromOrigin":true}}}"#;
                let (status, reply) = call(addr, &head, body).await;
                assert_eq!(status, 200, "{reply}");
                let text: String = reply
                    .lines()
                    .filter_map(|l| l.strip_prefix("data:"))
                    .map(str::trim)
                    .collect();
                let text = if text.is_empty() { reply } else { text };
                serde_json::from_str::<Value>(&text).unwrap()["result"].clone()
            }
        };
        let limited = update(Some("auto/default")).await;
        assert_eq!(limited["isError"], true, "{limited}");
        assert!(limited.to_string().contains("full-access"), "{limited}");
        let unlimited = update(None).await;
        assert_ne!(unlimited["isError"], true, "{unlimited}");
        let (status, _) = call(
            addr,
            &format!("POST /mcp HTTP/1.1\r\nauthorization: Bearer {token}\r\ncontent-type: application/json\r\nt3-mode-limit: everything"),
            "{}",
        )
        .await;
        assert_eq!(status, 400, "a malformed limit is refused");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `orbitHeld` on `POST /api/auth/pairing-token` marks the session its code grants as one
    /// the Orbit Gateway holds for another environment. Such a session enters `/mcp` whatever
    /// the retired `linkedEnvironmentsEnabled` setting says; an ordinary device session is
    /// still refused with 401.
    #[tokio::test(flavor = "current_thread")]
    async fn an_orbit_held_session_enters_mcp_while_links_are_off() {
        let dir =
            std::env::temp_dir().join(format!("conn-http-mcp-off-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"linkedEnvironmentsEnabled":false}"#,
        )
        .unwrap();
        let (addr, auth) = serve_on_disk_with(&dir, true).await;
        let admin = auth
            .issue_session(auth::SessionRequest {
                scopes: auth::STANDARD_SCOPES
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
                label: Some("Orbit Gateway".into()),
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap()
            .token;
        let mint = |body: &'static str| {
            let head = format!(
                "POST /api/auth/pairing-token HTTP/1.1\r\nauthorization: Bearer {admin}\r\ncontent-type: application/json"
            );
            let auth = auth.clone();
            async move {
                let (status, reply) = call(addr, &head, body).await;
                assert_eq!(status, 200, "{reply}");
                let code = serde_json::from_str::<Value>(&reply).unwrap()["credential"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                auth.exchange(&code, None, ClientInfo::default()).unwrap()
            }
        };
        let held = mint(r#"{"orbitHeld":true}"#).await;
        assert_eq!(held.principal.subject, auth::SUBJECT_ORBIT_HELD);
        let device = mint("{}").await;
        assert_eq!(device.principal.subject, auth::SUBJECT_ONE_TIME_TOKEN);
        let init = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"peer","version":"1"}}}"#;
        let open = |token: String| async move {
            let head = format!(
                "POST /mcp HTTP/1.1\r\nauthorization: Bearer {token}\r\ncontent-type: application/json\r\naccept: application/json, text/event-stream"
            );
            call(addr, &head, init).await
        };
        let (status, reply) = open(held.token).await;
        assert_eq!(status, 200, "Orbit held session entered /mcp: {reply}");
        let (status, reply) = open(device.token).await;
        assert_eq!(
            status, 401,
            "an ordinary pairing session enters nowhere: {reply}"
        );
        let (status, reply) = open(admin.clone()).await;
        assert_eq!(status, 200, "the Gateway's own session is no link: {reply}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only the Orbit Gateway's own admin session (CLI-issued, labeled "Orbit Gateway") may
    /// mint a code for an Orbit held session. A paired device or another CLI session with
    /// `access:write` is refused, and may still mint an ordinary code.
    #[tokio::test(flavor = "current_thread")]
    async fn only_the_orbit_gateway_session_mints_held_sessions() {
        let dir =
            std::env::temp_dir().join(format!("conn-http-held-mint-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (addr, auth) = serve_on_disk(&dir).await;
        let standard: Vec<String> = auth::STANDARD_SCOPES
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let cli = |label: &str| {
            auth.issue_session(auth::SessionRequest {
                scopes: standard.clone(),
                label: Some(label.into()),
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap()
            .token
        };
        let gateway = cli("Orbit Gateway");
        let other_cli = cli("Orbit Swamp");
        let device = auth
            .exchange(
                &auth.issue_pairing_code(None, 60_000).unwrap().code,
                None,
                ClientInfo {
                    label: Some("Orbit Gateway".into()),
                    ..ClientInfo::default()
                },
            )
            .unwrap()
            .token;
        let mint = |token: String, body: &'static str| async move {
            let head = format!(
                "POST /api/auth/pairing-token HTTP/1.1\r\nauthorization: Bearer {token}\r\ncontent-type: application/json"
            );
            call(addr, &head, body).await
        };
        let (status, reply) = mint(gateway, r#"{"orbitHeld":true}"#).await;
        assert_eq!(status, 200, "{reply}");
        let code = serde_json::from_str::<Value>(&reply).unwrap()["credential"]
            .as_str()
            .unwrap()
            .to_owned();
        let held = auth.exchange(&code, None, ClientInfo::default()).unwrap();
        assert_eq!(held.principal.subject, auth::SUBJECT_ORBIT_HELD);
        let (status, reply) = mint(other_cli.clone(), r#"{"orbitHeld":true}"#).await;
        assert_eq!(status, 403, "{reply}");
        assert!(reply.contains("operation_forbidden"), "{reply}");
        let (status, reply) = mint(other_cli, "{}").await;
        assert_eq!(status, 200, "an ordinary code: {reply}");
        // A paired device that calls itself "Orbit Gateway" enters nowhere (plan 227), so it
        // mints nothing.
        let links = auth.pairing_links().len();
        for body in [r#"{"orbitHeld":true}"#, "{}"] {
            let (status, reply) = mint(device.clone(), body).await;
            assert_eq!(status, 401, "{body}: {reply}");
        }
        assert_eq!(auth.pairing_links().len(), links);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- Incoming access (plan 227, 2B-4): who may enter this server, by route ----

    /// A disk-backed server with `/mcp`, a `settings.json` that may still hold the retired
    /// `linkedEnvironmentsEnabled` (`links_on`), and the `/mcp` service
    /// so a test can issue thread credentials.
    struct Incoming {
        dir: std::path::PathBuf,
        addr: std::net::SocketAddr,
        auth: Arc<AuthStore>,
        mcp: Arc<conn_mcp::McpService>,
    }

    impl Drop for Incoming {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    const INCOMING_INIT: &str = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"incoming","version":"1"}}}"#;
    const INCOMING_LIST: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
    const INCOMING_EXCHANGE: &str =
        "POST /oauth/token HTTP/1.1\r\ncontent-type: application/x-www-form-urlencoded";

    /// Sends `server.getConfig` with `id` on an open socket and returns the `id` its reply
    /// echoes; panics unless an answer arrives within 5 s.
    async fn ws_ask(socket: &mut yawc::TcpWebSocket, id: &str) -> String {
        let call = json!({"_tag": "Request", "id": id, "tag": "server.getConfig",
            "payload": {"id": id}, "headers": []});
        futures_util::SinkExt::send(&mut *socket, yawc::Frame::text(call.to_string()))
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame = socket.next_frame().await.unwrap();
                if frame.opcode() == yawc::OpCode::Text {
                    let reply: Value = serde_json::from_slice(frame.payload()).unwrap();
                    if reply["requestId"] == id {
                        return reply;
                    }
                }
            }
        })
        .await
        .expect("the socket answers");
        assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
        reply["exit"]["value"]["id"].as_str().unwrap().to_owned()
    }

    impl Incoming {
        async fn start(name: &str, links_on: bool) -> Self {
            Self::start_with(name, Some(links_on), true).await
        }

        async fn start_with(name: &str, links_on: Option<bool>, with_peers: bool) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "conn-http-incoming-{name}-{}",
                conn_support::uuid_v4()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            if let Some(links_on) = links_on {
                std::fs::write(
                    dir.join("settings.json"),
                    format!(r#"{{"linkedEnvironmentsEnabled":{links_on}}}"#),
                )
                .unwrap();
            }
            let auth = AuthStore::open(dir.join("auth.json")).unwrap();
            let environment = Arc::new(
                crate::environment::Environment::load(&dir, None, dir.clone(), Default::default())
                    .unwrap(),
            );
            let engine: Arc<dyn Engine> = Arc::new(
                conn_engine::SqliteEngine::open(conn_engine::EngineConfig::new(
                    dir.join("engine.sqlite"),
                ))
                .unwrap(),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut deps = crate::methods::Deps {
                peers: with_peers
                    .then(|| crate::peers::PeerLinks::new(environment.clone(), engine.clone())),
                environment: Some(environment),
                engine: Some(engine),
                ..Default::default()
            };
            deps.mcp = crate::routes::mcp::service(&deps, addr);
            let mcp = deps.mcp.clone().unwrap();
            // One method, so an open socket can show it still completes authenticated requests.
            let mut table = MethodTable::new();
            table.unary(
                "server.getConfig",
                |_, input: Value| async move { Ok(input) },
            );
            let state =
                AppState {
                    table: Arc::new(table),
                    auth: auth.clone(),
                    descriptor: crate::environment::fixed_descriptor(
                        crate::environment::descriptor("env-incoming", "Incoming", false, None),
                    ),
                    engine: None,
                    deps,
                };
            tokio::spawn(async move { axum::serve(listener, router(state)).await });
            Self {
                dir,
                addr,
                auth,
                mcp,
            }
        }

        fn standard() -> Vec<String> {
            auth::STANDARD_SCOPES
                .iter()
                .map(|s| (*s).to_owned())
                .collect()
        }

        /// A session this server's CLI issues (`auth session issue`).
        fn cli(&self, subject: Option<&str>, label: &str, scopes: Vec<String>) -> String {
            self.auth
                .issue_session(auth::SessionRequest {
                    scopes,
                    label: Some(label.into()),
                    subject: subject.map(str::to_owned),
                    ttl_ms: auth::SESSION_TTL_MS,
                })
                .unwrap()
                .token
        }

        /// The admin session `t3-orbit-register` issues for the Orbit Gateway.
        fn gateway(&self) -> String {
            self.cli(None, "Orbit Gateway", Self::standard())
        }

        /// A pairing code minted over HTTP with `token`: (status, body).
        async fn mint(&self, token: &str, body: &str) -> (u16, String) {
            call(
                self.addr,
                &format!(
                    "POST /api/auth/pairing-token HTTP/1.1\r\nauthorization: Bearer {token}\r\ncontent-type: application/json"
                ),
                body,
            )
            .await
        }

        /// Spends `credential` at `/oauth/token`, as the Gateway and the desktop do: (status, body).
        async fn exchange(&self, credential: &str, label: &str) -> (u16, String) {
            let enc = conn_support::ids::encode_component;
            let form = format!(
                "grant_type={}&subject_token={}&subject_token_type={}&requested_token_type={}&client_label={}",
                "urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange",
                enc(credential),
                "urn%3At3%3Aparams%3Aoauth%3Atoken-type%3Aenvironment-bootstrap",
                "urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token",
                enc(label),
            );
            call(self.addr, INCOMING_EXCHANGE, &form).await
        }

        /// The Gateway's host held session, as `issue_host_held_session` makes it: an
        /// `orbitHeld` code minted by the admin session, spent at `/oauth/token`.
        async fn host_held(&self, admin: &str, body: &str, label: &str) -> String {
            let (status, reply) = self.mint(admin, body).await;
            assert_eq!(status, 200, "held mint: {reply}");
            let code = serde_json::from_str::<Value>(&reply).unwrap()["credential"]
                .as_str()
                .unwrap()
                .to_owned();
            let (status, reply) = self.exchange(&code, label).await;
            assert_eq!(status, 200, "held exchange: {reply}");
            serde_json::from_str::<Value>(&reply).unwrap()["access_token"]
                .as_str()
                .unwrap()
                .to_owned()
        }

        /// The Gateway's instance held session, as the Node agent issues it
        /// (`conn.session_issue`): CLI-issued under `orbit-held-<UUID>`.
        fn instance_held(&self) -> String {
            let subject = format!("orbit-held-{}", conn_support::uuid_v4().replace('-', ""));
            self.cli(Some(&subject), "nick via Orbit", Self::standard())
        }

        /// An ordinary pairing code, spent by a client that names itself `label`.
        async fn paired(&self, label: &str) -> String {
            let code = self
                .auth
                .issue_pairing_code(None, auth::PAIRING_CODE_TTL_MS)
                .unwrap()
                .code;
            let (status, reply) = self.exchange(&code, label).await;
            assert_eq!(status, 200, "the exchange itself still answers: {reply}");
            serde_json::from_str::<Value>(&reply).unwrap()["access_token"]
                .as_str()
                .unwrap()
                .to_owned()
        }

        async fn http(&self, line: &str, token: Option<&str>, body: &str) -> (u16, String) {
            let auth = token.map_or(String::new(), |t| format!("\r\nauthorization: Bearer {t}"));
            let json = if body.is_empty() {
                ""
            } else {
                "\r\ncontent-type: application/json"
            };
            call(self.addr, &format!("{line} HTTP/1.1{auth}{json}"), body).await
        }

        /// Whether `GET /api/auth/session` says the bearer is signed in.
        async fn signed_in(&self, token: &str) -> bool {
            let (_, body) = self.http("GET /api/auth/session", Some(token), "").await;
            serde_json::from_str::<Value>(&body).unwrap()["authenticated"] == true
        }

        /// `POST /api/auth/websocket-ticket/rpc`: (status, ticket).
        async fn ticket(&self, token: Option<&str>) -> (u16, Option<String>) {
            let (status, body) = self
                .http("POST /api/auth/websocket-ticket/rpc", token, "")
                .await;
            let ticket = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v["ticket"].as_str().map(str::to_owned));
            (status, ticket)
        }

        /// The status of a `/ws` upgrade with a ticket or a bearer header.
        async fn ws(&self, ticket: Option<&str>, token: Option<&str>) -> u16 {
            let query = ticket.map_or(String::new(), |t| format!("&wsTicket={t}"));
            let auth = token.map_or(String::new(), |t| format!("\r\nauthorization: Bearer {t}"));
            call(
                self.addr,
                &format!("GET /ws?orchestrationProtocol=2{query} HTTP/1.1\r\n{UPGRADE}{auth}"),
                "",
            )
            .await
            .0
        }

        /// An open `/ws` socket authenticated by `token`'s bearer header.
        async fn open_ws(&self, token: &str) -> yawc::TcpWebSocket {
            let url = format!("ws://{}/ws?orchestrationProtocol=2", self.addr)
                .parse()
                .unwrap();
            let request = yawc::HttpRequestBuilder::new()
                .header(header::AUTHORIZATION, format!("Bearer {token}"));
            yawc::WebSocket::connect(url)
                .with_request(request)
                .await
                .unwrap()
        }

        /// An `/mcp` request: (status, `mcp-session-id`, body).
        async fn mcp(
            &self,
            token: Option<&str>,
            session: Option<&str>,
            body: &str,
        ) -> (u16, Option<String>, String) {
            self.mcp_with_headers(token, session, "", body).await
        }

        /// An `/mcp` request with extra raw `\r\nname: value` headers.
        async fn mcp_with_headers(
            &self,
            token: Option<&str>,
            session: Option<&str>,
            extra_headers: &str,
            body: &str,
        ) -> (u16, Option<String>, String) {
            let auth = token.map_or(String::new(), |t| format!("\r\nauthorization: Bearer {t}"));
            let session = session.map_or(String::new(), |s| {
                format!("\r\nmcp-session-id: {s}\r\nmcp-protocol-version: 2025-06-18")
            });
            let (status, head, reply) = call_full(
                self.addr,
                &format!(
                    "POST /mcp HTTP/1.1\r\ncontent-type: application/json\r\naccept: application/json, text/event-stream{auth}{session}{extra_headers}"
                ),
                body,
            )
            .await;
            let id = head
                .lines()
                .find_map(|l| l.strip_prefix("mcp-session-id:"))
                .map(|s| s.trim().to_owned());
            (status, id, reply)
        }

        fn mcp_json(reply: &str) -> Value {
            let text: String = reply
                .lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(str::trim)
                .collect();
            let text = if text.is_empty() { reply } else { &text };
            serde_json::from_str(text).unwrap()
        }

        /// Probes whether `/mcp` accepts `T3-Sender-Thread` (i.e. treats the caller as remote-
        /// thread-naming) via the hidden `conn_thread_accept_attachment` tool.
        async fn accept_attachment(
            &self,
            token: &str,
            session: &str,
            sender: Option<&str>,
        ) -> Value {
            let extra = sender.map_or(String::new(), |s| format!("\r\nt3-sender-thread: {s}"));
            let body = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"conn_thread_accept_attachment","arguments":{"threadId":"missing"}}}"#;
            let (status, _, reply) = self
                .mcp_with_headers(Some(token), Some(session), &extra, body)
                .await;
            assert_eq!(status, 200, "accept_attachment status: {reply}");
            Self::mcp_json(&reply)
        }

        /// What the access list shows: every session and pairing link, connection marks
        /// included. A refused request leaves it as it was.
        fn access(&self) -> Value {
            json!({
                "sessions": serde_json::to_value(self.auth.client_sessions(None)).unwrap(),
                "links": serde_json::to_value(self.auth.pairing_links()).unwrap(),
            })
        }

        /// [`Self::access`] without connection marks, which sockets of earlier admitted calls
        /// may still move while they close.
        fn grants(&self) -> Value {
            let mut access = self.access();
            for session in access["sessions"].as_array_mut().into_iter().flatten() {
                if let Some(session) = session.as_object_mut() {
                    session.remove("connected");
                    session.remove("lastConnectedAt");
                }
            }
            access
        }
    }

    /// Every incoming route refuses `token`, and nothing changes in what the server holds.
    /// Collects every route that lets it in, so one run names them all.
    async fn assert_refused_everywhere(server: &Incoming, token: &str, what: &str) {
        let mut entered: Vec<String> = Vec::new();
        /// Records a route that answered otherwise, with only the error code it gave: never
        /// the body, which may hold a ticket or a code.
        fn want_status(
            entered: &mut Vec<String>,
            route: &str,
            status: u16,
            want: u16,
            reply: &str,
        ) {
            if status != want {
                let gist = serde_json::from_str::<Value>(reply)
                    .ok()
                    .and_then(|v| {
                        ["reason", "error", "code"]
                            .iter()
                            .find_map(|k| v[*k].as_str().map(str::to_owned))
                    })
                    .unwrap_or_default();
                entered.push(format!("{route}: {status}, want {want} {gist}"));
            }
        }
        let before = server.access();
        // MCP initialization.
        let (status, session, reply) = server.mcp(Some(token), None, INCOMING_INIT).await;
        want_status(&mut entered, "/mcp initialize", status, 401, &reply);
        if let Some(session) = session {
            let (status, _, reply) = server.mcp(Some(token), Some(&session), INCOMING_LIST).await;
            want_status(
                &mut entered,
                "/mcp tools/list in the session it opened",
                status,
                401,
                &reply,
            );
        }
        // WebSocket bearer.
        want_status(
            &mut entered,
            "/ws bearer",
            server.ws(None, Some(token)).await,
            401,
            "",
        );
        // Ticket issue over HTTP, bound and unbound, and in the store; then ticket use.
        let (status, ticket) = server.ticket(Some(token)).await;
        want_status(&mut entered, "ticket issue (rpc)", status, 401, "");
        let (status, unbound) = server
            .http("POST /api/auth/websocket-ticket", Some(token), "")
            .await;
        want_status(
            &mut entered,
            "ticket issue (unbound)",
            status,
            401,
            &unbound,
        );
        let stored = server
            .auth
            .issue_ticket(token, Some("rpc"))
            .unwrap()
            .map(|(t, _)| t);
        if stored.is_some() {
            entered.push("the store issued a ticket".into());
        }
        for ticket in ticket.iter().chain(stored.iter()) {
            want_status(
                &mut entered,
                "/ws ticket use",
                server.ws(Some(ticket), None).await,
                401,
                "",
            );
        }
        // Protected HTTP, reads and privileged writes.
        if server.signed_in(token).await {
            entered.push("/api/auth/session: authenticated".into());
        }
        let (status, reply) = server.http("GET /api/auth/clients", Some(token), "").await;
        want_status(&mut entered, "GET /api/auth/clients", status, 401, &reply);
        for (line, body) in [
            ("POST /api/auth/pairing-token", "{}"),
            ("POST /api/auth/pairing-token", r#"{"orbitHeld":true}"#),
            ("POST /api/auth/clients/revoke-others", ""),
            (
                "POST /api/auth/clients/extend",
                r#"{"sessionTtl":"until-revoked"}"#,
            ),
        ] {
            let (status, reply) = server.http(line, Some(token), body).await;
            want_status(&mut entered, &format!("{line} {body}"), status, 401, &reply);
        }
        // No privileged action and no session side effect: no link minted, no session
        // revoked, extended or marked connected.
        let after = server.access();
        if after != before {
            let count = |v: &Value, k: &str| v[k].as_array().map_or(0, Vec::len);
            entered.push(format!(
                "access changed: sessions {} -> {}, links {} -> {}, or a session's end or connection mark moved",
                count(&before, "sessions"),
                count(&after, "sessions"),
                count(&before, "links"),
                count(&after, "links"),
            ));
        }
        assert!(
            entered.is_empty(),
            "{what} entered:\n{}",
            entered.join("\n")
        );
    }

    /// Sessions from an ordinary pairing code are obsolete under plan 227. On every incoming
    /// route they are refused: `/mcp`, `/ws` by bearer, ticket issue, protected HTTP. A client
    /// label that copies the Gateway's or a held session's changes nothing, and the refusal
    /// creates, extends, revokes or marks nothing. The old client may still log out.
    #[tokio::test(flavor = "current_thread")]
    async fn incoming_access_refuses_ordinary_pairing_sessions() {
        let server = Incoming::start("pairing", true).await;
        let admin = server.gateway();
        // A code an access:write session mints, as an ordinary device link.
        let (status, reply) = server.mint(&admin, "{}").await;
        assert_eq!(status, 200, "{reply}");
        let minted = serde_json::from_str::<Value>(&reply).unwrap()["credential"]
            .as_str()
            .unwrap()
            .to_owned();
        let (status, reply) = server.exchange(&minted, "Phone").await;
        assert_eq!(status, 200, "{reply}");
        let device = serde_json::from_str::<Value>(&reply).unwrap()["access_token"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_refused_everywhere(&server, &device, "minted device").await;
        for label in ["Orbit Gateway", "nick via Orbit", "nick via Orbit 1a2b3c4d"] {
            let spoof = server.paired(label).await;
            assert_refused_everywhere(&server, &spoof, &format!("labeled {label}")).await;
        }
        // Logout still ends the old session.
        let (status, reply) = server
            .http("POST /api/auth/logout", Some(&device), "")
            .await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(
            serde_json::from_str::<Value>(&reply).unwrap()["revoked"],
            true
        );
    }

    /// A stored peer link's MCP session is obsolete: Orbit's held sessions carry calls between
    /// environments. `/mcp` refuses it at initialization and for a session opened before, and it
    /// cannot extend itself or reach any native route.
    #[tokio::test(flavor = "current_thread")]
    async fn incoming_access_refuses_stored_peer_links() {
        let server = Incoming::start("peer-link", true).await;
        for access in ["full-access", "auto", "read-only"] {
            let link = server
                .auth
                .issue_mcp_client_session(
                    "nick via Orbit",
                    access,
                    true,
                    ClientInfo::default(),
                    60_000,
                )
                .unwrap();
            assert_refused_everywhere(&server, &link.token, &format!("peer link {access}")).await;
            let (status, _, reply) = server
                .mcp(Some(&link.token), Some("any"), INCOMING_LIST)
                .await;
            assert_eq!(status, 401, "peer link {access}: tools/list: {reply}");
            let expires = server
                .auth
                .client_session(&link.principal.session_id, None)
                .map(|s| serde_json::to_value(s).unwrap()["expiresAt"].clone());
            assert!(expires.is_some());
            let (status, _) = server
                .http(
                    "POST /api/auth/clients/extend",
                    Some(&link.token),
                    r#"{"sessionTtl":"until-revoked"}"#,
                )
                .await;
            assert_ne!(status, 200, "peer link {access} extended itself");
            assert_eq!(
                server
                    .auth
                    .client_session(&link.principal.session_id, None)
                    .map(|s| serde_json::to_value(s).unwrap()["expiresAt"].clone()),
                expires,
                "peer link {access}: its end moved"
            );
        }
        // An MCP client that is no link (an outside agent) keeps its access.
        let agent = server
            .auth
            .issue_mcp_client_session("Agent", "auto", false, ClientInfo::default(), 60_000)
            .unwrap();
        let (status, _, reply) = server.mcp(Some(&agent.token), None, INCOMING_INIT).await;
        assert_eq!(status, 200, "outside agent: {reply}");
    }

    /// Station issues no peer-link pairing code. `purpose: "peer-link"` gets the answer any other
    /// unknown purpose gets, in every form: with each access level, a label, a `sessionTtl`
    /// and scopes. The Gateway's own device code still mints, so the route works.
    #[tokio::test(flavor = "current_thread")]
    async fn peer_link_purpose_cannot_issue_a_code() {
        let server = Incoming::start("peer-link-purpose", true).await;
        let admin = server.gateway();
        let answer = |reply: &str| {
            let reply: Value = serde_json::from_str(reply).unwrap();
            (
                reply["_tag"].clone(),
                reply["code"].clone(),
                reply["reason"].clone(),
            )
        };
        let (status, other) = server
            .mint(&admin, r#"{"access":"auto","purpose":"startup"}"#)
            .await;
        assert_eq!(status, 400, "{other}");
        let standard = answer(&other);
        assert_eq!(standard.1, "invalid_request", "{other}");
        let mut bodies: Vec<String> = ["read-only", "approval-required", "auto", "full-access"]
            .iter()
            .map(|access| format!(r#"{{"access":"{access}","purpose":"peer-link"}}"#))
            .collect();
        bodies.extend(
            [
                r#"{"purpose":"peer-link"}"#,
                r#"{"purpose":"peer-link","scopes":["access:read"]}"#,
                r#"{"access":"auto","purpose":"peer-link","label":"nick via Orbit"}"#,
                r#"{"access":"auto","purpose":"peer-link","sessionTtl":"until-revoked"}"#,
                r#"{"access":"auto","purpose":"peer-link","orbitHeld":true}"#,
            ]
            .map(str::to_owned),
        );
        for body in &bodies {
            let (status, reply) = server.mint(&admin, body).await;
            assert_eq!(status, 400, "{body}: {reply}");
            assert!(!reply.contains("credential"), "{body}: {reply}");
            assert_eq!(answer(&reply), standard, "{body}: {reply}");
        }
        // The route still mints the Gateway's ordinary device code.
        let (status, reply) = server.mint(&admin, "{}").await;
        assert_eq!(status, 200, "{reply}");
    }

    /// Both kinds of session the Orbit Gateway holds enter every route: a host's
    /// (`orbit-held-session`, from a code only the Gateway's admin session mints) and an
    /// instance's (`orbit-held-<UUID>`, CLI-issued by the Node agent). Both enter `/mcp` whether
    /// the retired Linked environments setting is on or off. An MCP session stays with the
    /// principal that opened it.
    #[tokio::test(flavor = "current_thread")]
    async fn incoming_access_admits_host_and_instance_hub_sessions() {
        let server = Incoming::start("hub-on", true).await;
        let admin = server.gateway();
        let host = server
            .host_held(
                &admin,
                r#"{"orbitHeld":true,"label":"nick via Orbit 1a2b3c4d","sessionTtl":"until-revoked"}"#,
                "nick via Orbit 1a2b3c4d",
            )
            .await;
        let instance = server.instance_held();
        let mut sessions = Vec::new();
        for (what, token) in [("host", &host), ("instance", &instance)] {
            assert!(server.signed_in(token).await, "{what}");
            let (status, reply) = server.http("GET /api/auth/clients", Some(token), "").await;
            assert_eq!(status, 200, "{what}: {reply}");
            let (status, ticket) = server.ticket(Some(token)).await;
            assert_eq!(status, 200, "{what}: ticket");
            assert_eq!(
                server.ws(ticket.as_deref(), None).await,
                101,
                "{what}: /ws ticket"
            );
            assert_eq!(
                server.ws(None, Some(token)).await,
                101,
                "{what}: /ws bearer"
            );
            let (status, session, reply) = server.mcp(Some(token), None, INCOMING_INIT).await;
            assert_eq!(status, 200, "{what}: /mcp: {reply}");
            let session = session.unwrap();
            let (status, _, reply) = server.mcp(Some(token), Some(&session), INCOMING_LIST).await;
            assert_eq!(status, 200, "{what}: tools/list: {reply}");
            sessions.push(session);
        }
        // A later call with another principal's MCP session finds none.
        let (status, _, _) = server
            .mcp(Some(&instance), Some(&sessions[0]), INCOMING_LIST)
            .await;
        assert_eq!(
            status, 404,
            "the instance session used the host's MCP session"
        );
        let (status, _, _) = server
            .mcp(Some(&host), Some(&sessions[1]), INCOMING_LIST)
            .await;
        assert_eq!(
            status, 404,
            "the host session used the instance's MCP session"
        );

        // With the retired setting off, both held sessions and the Gateway's own session still
        // enter `/mcp`, each isolated to its own MCP session.
        let off = Incoming::start("hub-off", false).await;
        let admin = off.gateway();
        let host = off
            .host_held(&admin, r#"{"orbitHeld":true}"#, "nick via Orbit 1a2b3c4d")
            .await;
        let instance = off.instance_held();
        let mut off_sessions = Vec::new();
        for (what, token) in [("host", &host), ("instance", &instance)] {
            let (status, session, reply) = off.mcp(Some(token), None, INCOMING_INIT).await;
            assert_eq!(status, 200, "{what}: {reply}");
            let session = session.unwrap();
            let (status, _, reply) = off.mcp(Some(token), Some(&session), INCOMING_LIST).await;
            assert_eq!(status, 200, "{what}: tools/list: {reply}");
            off_sessions.push(session);
            // Native routes also do not depend on the setting.
            assert_eq!(off.ws(None, Some(token)).await, 101, "{what}: /ws");
        }
        assert_eq!(
            off.mcp(Some(&instance), Some(&off_sessions[0]), INCOMING_LIST)
                .await
                .0,
            404,
            "the instance session used the host's MCP session while links were off"
        );
        let (status, _, reply) = off.mcp(Some(&admin), None, INCOMING_INIT).await;
        assert_eq!(status, 200, "the Gateway's session: {reply}");
    }

    /// The supported Gateway lifecycle, and the refusals around it: only the Gateway mints a
    /// held code; a held session needs the scopes a route asks; an absent or unknown identity
    /// is refused; a revoked held session loses its routes, its tickets and its open socket;
    /// the Gateway logs out last.
    #[tokio::test(flavor = "current_thread")]
    async fn incoming_access_withdraws_revoked_hub_sessions_and_their_tickets() {
        let server = Incoming::start("lifecycle", true).await;
        let admin = server.gateway();
        assert!(server.auth.has_session_labeled("Orbit Gateway").unwrap());

        // No caller but the Gateway mints a held code, and a refusal leaves no link.
        let swamp = server.cli(None, "Orbit Swamp", Incoming::standard());
        let held = server
            .host_held(&admin, r#"{"orbitHeld":true}"#, "nick via Orbit 1a2b3c4d")
            .await;
        let instance = server.instance_held();
        for (what, token) in [
            ("other CLI", &swamp),
            ("host held", &held),
            ("instance held", &instance),
        ] {
            let before = server.grants();
            let (status, reply) = server.mint(token, r#"{"orbitHeld":true}"#).await;
            assert_eq!(status, 403, "{what}: {reply}");
            assert!(
                reply.contains("orbit_gateway_session_required"),
                "{what}: {reply}"
            );
            assert_eq!(server.grants(), before, "{what}");
        }

        // Wrong scope: a read-only held session reads but manages nothing.
        let reader = server
            .host_held(
                &admin,
                r#"{"orbitHeld":true,"scopes":["orchestration:read"]}"#,
                "mini via Orbit 5e6f7a8b",
            )
            .await;
        let (status, _, reply) = server.mcp(Some(&reader), None, INCOMING_INIT).await;
        assert_eq!(status, 200, "{reply}");
        for (line, body) in [
            ("GET /api/auth/clients", ""),
            ("POST /api/auth/pairing-token", "{}"),
            ("POST /api/auth/clients/revoke-others", ""),
        ] {
            let before = server.grants();
            let (status, reply) = server.http(line, Some(&reader), body).await;
            assert_eq!(status, 403, "{line}: {reply}");
            assert_eq!(server.grants(), before, "{line}");
        }

        // Absent and unknown identities.
        assert_eq!(server.ticket(None).await.0, 401);
        assert_eq!(server.ws(None, None).await, 401);
        assert_eq!(server.mcp(None, None, INCOMING_INIT).await.0, 401);
        assert_eq!(server.http("GET /api/auth/clients", None, "").await.0, 401);
        let unknown = auth::random_hex(32);
        assert_eq!(server.ticket(Some(&unknown)).await.0, 401);
        assert_eq!(server.ws(Some(&unknown), None).await, 401);
        assert_eq!(server.mcp(Some(&unknown), None, INCOMING_INIT).await.0, 401);

        // Revocation: two Hub sessions, A (`held`) and B, each hold an open socket that
        // completes authenticated requests. The Gateway lists A and revokes it.
        let held_b = server
            .host_held(&admin, r#"{"orbitHeld":true}"#, "mini via Orbit 9c0d1e2f")
            .await;
        let (_, ticket) = server.ticket(Some(&held)).await;
        let ticket = ticket.unwrap();
        let (status, session, _) = server.mcp(Some(&held), None, INCOMING_INIT).await;
        assert_eq!(status, 200);
        let mut socket_a = server.open_ws(&held).await;
        let mut socket_b = server.open_ws(&held_b).await;
        assert_eq!(ws_ask(&mut socket_a, "a-1").await, "a-1", "A answers");
        assert_eq!(ws_ask(&mut socket_b, "b-1").await, "b-1", "B answers");
        let (status, reply) = server.http("GET /api/auth/clients", Some(&admin), "").await;
        assert_eq!(status, 200, "{reply}");
        let listed: Value = serde_json::from_str(&reply).unwrap();
        let held_id = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["client"]["label"] == "nick via Orbit 1a2b3c4d")
            .and_then(|s| s["sessionId"].as_str())
            .unwrap()
            .to_owned();
        let (status, reply) = server
            .http(
                "POST /api/auth/clients/revoke",
                Some(&admin),
                &json!({"sessionId": held_id}).to_string(),
            )
            .await;
        assert_eq!(status, 200, "{reply}");
        // A's open socket ends at once with the policy close clients treat as withdrawn access.
        let close = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match socket_a.next_frame().await {
                    Ok(frame) if frame.opcode() == yawc::OpCode::Close => return Some(frame),
                    Ok(_) => {}
                    Err(_) => return None,
                }
            }
        })
        .await
        .expect("the revoked session's socket stayed open")
        .expect("the revoked session's socket ended without a close frame");
        assert_eq!(close.close_code(), Some(yawc::close::CloseCode::Policy));
        assert_eq!(close.close_reason().unwrap(), Some("access revoked"));
        // B's socket, open all along, keeps completing authenticated requests.
        for id in ["b-2", "b-3"] {
            assert_eq!(
                ws_ask(&mut socket_b, id).await,
                id,
                "B after A's revocation"
            );
        }
        // The ticket issued before, the bearer and its MCP session are all refused.
        assert_eq!(
            server.ws(Some(&ticket), None).await,
            401,
            "an earlier ticket"
        );
        assert_eq!(server.ws(None, Some(&held)).await, 401);
        assert_eq!(server.ticket(Some(&held)).await.0, 401);
        assert_eq!(
            server
                .mcp(Some(&held), session.as_deref(), INCOMING_LIST)
                .await
                .0,
            401
        );
        assert_eq!(
            server
                .http("GET /api/auth/clients", Some(&held), "")
                .await
                .0,
            401
        );
        // B and the instance's held session are unaffected: B's bearer and a fresh ticket
        // still open sockets, and B's first socket still answers.
        assert_eq!(server.ws(None, Some(&instance)).await, 101);
        assert_eq!(server.ws(None, Some(&held_b)).await, 101);
        let (status, ticket_b) = server.ticket(Some(&held_b)).await;
        assert_eq!(status, 200);
        assert_eq!(server.ws(ticket_b.as_deref(), None).await, 101);
        assert_eq!(ws_ask(&mut socket_b, "b-4").await, "b-4");

        // The Gateway logs out last; then its session is gone too.
        let (status, reply) = server.http("POST /api/auth/logout", Some(&admin), "").await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(
            server
                .http("GET /api/auth/clients", Some(&admin), "")
                .await
                .0,
            401
        );
        assert!(!server.auth.has_session_labeled("Orbit Gateway").unwrap());
    }

    /// The local callers keep their own routes only: the desktop by its validated bootstrap
    /// credential (a loopback connection alone proves nothing), the agent relay at its purpose's
    /// scopes, and thread MCP tokens on `/mcp` only, each bound to its own MCP session.
    #[tokio::test(flavor = "current_thread")]
    async fn incoming_access_keeps_desktop_relay_threads_and_registration() {
        let server = Incoming::start("local", true).await;
        // Desktop.
        let credential = auth::random_hex(32);
        server
            .auth
            .set_desktop_bootstrap(auth::DesktopBootstrap::new(credential.clone(), None, false));
        let (status, reply) = server.exchange(&auth::random_hex(32), "Conn").await;
        assert_eq!(status, 401, "a wrong desktop credential: {reply}");
        let (status, reply) = server.exchange(&credential, "Conn").await;
        assert_eq!(status, 200, "{reply}");
        let desktop = serde_json::from_str::<Value>(&reply).unwrap()["access_token"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(server.signed_in(&desktop).await);
        assert_eq!(
            server
                .http("GET /api/auth/clients", Some(&desktop), "")
                .await
                .0,
            200
        );
        let (status, ticket) = server.ticket(Some(&desktop)).await;
        assert_eq!(status, 200);
        assert_eq!(server.ws(ticket.as_deref(), None).await, 101);
        assert_eq!(server.mcp(Some(&desktop), None, INCOMING_INIT).await.0, 200);
        // Over loopback, no credential is no desktop.
        let (_, body) = server.http("GET /api/auth/session", None, "").await;
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["authenticated"],
            false
        );
        assert_eq!(server.http("GET /api/auth/clients", None, "").await.0, 401);
        assert_eq!(server.ws(None, None).await, 401);

        // The agent relay, on loopback, at its purpose's scopes.
        let read = vec!["orchestration:read".to_owned()];
        let mut operate = read.clone();
        operate.push("orchestration:operate".into());
        for (subject, scopes) in [
            ("orbit-agent-conn-observe", read),
            ("orbit-agent-conn-prompt", operate),
        ] {
            let relay = server.cli(Some(subject), "Orbit agent", scopes);
            let (status, ticket) = server.ticket(Some(&relay)).await;
            assert_eq!(status, 200, "{subject}");
            assert_eq!(server.ws(ticket.as_deref(), None).await, 101, "{subject}");
            assert_eq!(
                server.mcp(Some(&relay), None, INCOMING_INIT).await.0,
                200,
                "{subject}"
            );
            for (line, body) in [
                ("GET /api/auth/clients", ""),
                ("POST /api/auth/pairing-token", "{}"),
                ("POST /api/auth/pairing-token", r#"{"orbitHeld":true}"#),
            ] {
                let before = server.grants();
                let (status, reply) = server.http(line, Some(&relay), body).await;
                assert_eq!(status, 403, "{subject}: {line}: {reply}");
                assert_eq!(server.grants(), before, "{subject}: {line}");
            }
        }

        // Thread MCP: each token on `/mcp` only, in its own MCP session.
        let thread = |id: &str| {
            let entry = server
                .mcp
                .issue_thread_credential(conn_mcp::ThreadCredentialRequest {
                    thread_id: id.into(),
                    provider_instance_id: "codex".into(),
                    preview: false,
                    device: false,
                    subagent: false,
                });
            entry
                .authorization
                .strip_prefix("Bearer ")
                .unwrap()
                .to_owned()
        };
        let (a, b) = (thread("thread-a"), thread("thread-b"));
        let (status, session_a, reply) = server.mcp(Some(&a), None, INCOMING_INIT).await;
        assert_eq!(status, 200, "{reply}");
        let session_a = session_a.unwrap();
        assert_eq!(
            server
                .mcp(Some(&a), Some(&session_a), INCOMING_LIST)
                .await
                .0,
            200
        );
        let (status, _, _) = server.mcp(Some(&b), Some(&session_a), INCOMING_LIST).await;
        assert_eq!(status, 404, "another thread used thread A's MCP session");
        let (status, _, _) = server
            .mcp(Some(&desktop), Some(&session_a), INCOMING_LIST)
            .await;
        assert_eq!(status, 404, "the desktop used thread A's MCP session");
        assert_eq!(
            server.ws(None, Some(&a)).await,
            401,
            "a thread token on /ws"
        );
        assert_eq!(
            server.ticket(Some(&a)).await.0,
            401,
            "a thread token for a ticket"
        );
        assert_eq!(
            server.http("GET /api/auth/clients", Some(&a), "").await.0,
            401
        );

        // Registration: the Gateway's session is what peers look for.
        assert!(!server.auth.has_session_labeled("Orbit Gateway").unwrap());
        let admin = server.gateway();
        assert!(server.auth.has_session_labeled("Orbit Gateway").unwrap());
        assert_eq!(
            server
                .http("GET /api/auth/clients", Some(&admin), "")
                .await
                .0,
            200
        );
    }

    /// A ticket is no grant of its own: `/ws` looks the session up again when it is used. A
    /// ticket issued while the session could enter stops working once that session is an
    /// ordinary pairing grant or a peer link (a ticket from before the rule), and the refusal
    /// changes nothing the server holds. The grant is flipped in the store, as an upgrade
    /// from an older server would leave it.
    #[tokio::test(flavor = "current_thread")]
    async fn incoming_access_rechecks_the_session_when_a_ticket_is_used() {
        let server = Incoming::start("ticket-recheck", true).await;
        for (what, change) in [
            ("an ordinary pairing grant", "subject = 'one-time-token'"),
            ("a peer link", "peer_link = 1"),
        ] {
            let token = server.cli(None, "Phone", Incoming::standard());
            let session_id = server
                .auth
                .authenticate_bearer(&token)
                .unwrap()
                .unwrap()
                .session_id;
            let (status, ticket) = server.ticket(Some(&token)).await;
            assert_eq!(status, 200, "{what}: the ticket while it could enter");
            let ticket = ticket.unwrap();
            assert_eq!(server.ws(Some(&ticket), None).await, 101, "{what}: before");
            assert_eq!(server.ws(None, Some(&token)).await, 101, "{what}: before");
            server
                .auth
                .exec_sql_for_test(&format!(
                    "UPDATE auth_sessions SET {change} WHERE session_id = '{session_id}';
                     UPDATE auth_meta SET int_value = int_value + 1 WHERE key = 'revision'"
                ))
                .unwrap();
            let before = server.grants();
            assert_eq!(
                server.ws(Some(&ticket), None).await,
                401,
                "{what}: the earlier ticket"
            );
            assert_eq!(
                server.ws(None, Some(&token)).await,
                401,
                "{what}: the bearer"
            );
            assert_eq!(
                server.ticket(Some(&token)).await.0,
                401,
                "{what}: a new ticket"
            );
            assert_eq!(
                server
                    .http("GET /api/auth/clients", Some(&token), "")
                    .await
                    .0,
                401,
                "{what}: native HTTP"
            );
            assert_eq!(
                server.grants(),
                before,
                "{what}: the refusal changed access"
            );
        }
    }

    /// A refused caller opens no MCP session and cannot use another principal's: not an ordinary
    /// pairing session (even one that names itself the Gateway), not a stored peer link, with
    /// or without an `mcp-session-id`. The Hub session whose id they name stays usable.
    #[tokio::test(flavor = "current_thread")]
    async fn incoming_access_gives_refused_callers_no_mcp_session_and_no_hold_on_anothers() {
        let server = Incoming::start("mcp-refused", true).await;
        let admin = server.gateway();
        let host = server
            .host_held(&admin, r#"{"orbitHeld":true}"#, "nick via Orbit 1a2b3c4d")
            .await;
        let (status, hub_session, reply) = server.mcp(Some(&host), None, INCOMING_INIT).await;
        assert_eq!(status, 200, "{reply}");
        let hub_session = hub_session.unwrap();
        let ordinary = server.paired("Orbit Gateway").await;
        let link = server
            .auth
            .issue_mcp_client_session(
                "nick via Orbit",
                "full-access",
                true,
                ClientInfo::default(),
                60_000,
            )
            .unwrap()
            .token;
        let before = server.grants();
        for (what, token) in [("ordinary", &ordinary), ("peer link", &link)] {
            let (status, session, reply) = server.mcp(Some(token), None, INCOMING_INIT).await;
            assert_eq!(status, 401, "{what}: initialize: {reply}");
            assert!(session.is_none(), "{what}: an MCP session was opened");
            for named in [hub_session.as_str(), "no-such-session"] {
                let (status, opened, reply) =
                    server.mcp(Some(token), Some(named), INCOMING_LIST).await;
                assert_eq!(status, 401, "{what}: tools/list: {reply}");
                assert!(opened.is_none(), "{what}: an MCP session was opened");
            }
        }
        assert_eq!(server.grants(), before, "a refusal changed access");
        let (status, _, reply) = server
            .mcp(Some(&host), Some(&hub_session), INCOMING_LIST)
            .await;
        assert_eq!(status, 200, "the Hub session lost its MCP session: {reply}");
    }

    /// The desktop's route opens only for its validated bootstrap credential: loopback proves
    /// nothing, a wrong, absent, expired or unexchanged credential gets nothing, and a desktop
    /// session that names itself the Gateway still mints no held code.
    #[tokio::test(flavor = "current_thread")]
    async fn incoming_access_gives_the_desktop_route_only_to_its_credential() {
        let server = Incoming::start("desktop", true).await;
        let before = server.grants();
        // No bootstrap is set yet.
        let (status, reply) = server.exchange(&auth::random_hex(32), "Conn").await;
        assert_eq!(status, 401, "no desktop credential is set: {reply}");
        for credential in ["desktop-bootstrap", "orbit-held-session", "loopback"] {
            let (status, _) = server.exchange(credential, "Conn").await;
            assert_ne!(status, 200, "{credential}");
        }
        assert_eq!(server.grants(), before);

        // An expired credential is no credential.
        let credential = auth::random_hex(32);
        let mut expired = auth::DesktopBootstrap::new(credential.clone(), None, false);
        expired.expires_at_ms = 1;
        server.auth.set_desktop_bootstrap(expired);
        let (status, reply) = server.exchange(&credential, "Conn").await;
        assert_eq!(status, 401, "an expired desktop credential: {reply}");
        assert_eq!(server.grants(), before);

        // A valid one is spent at the exchange; as a bearer it is nothing.
        server
            .auth
            .set_desktop_bootstrap(auth::DesktopBootstrap::new(credential.clone(), None, false));
        assert_eq!(
            server
                .http("GET /api/auth/clients", Some(&credential), "")
                .await
                .0,
            401
        );
        assert_eq!(
            server.mcp(Some(&credential), None, INCOMING_INIT).await.0,
            401
        );
        assert_eq!(server.ws(None, Some(&credential)).await, 401);
        assert_eq!(server.ticket(Some(&credential)).await.0, 401);
        assert_eq!(server.grants(), before);
        let (status, reply) = server.exchange(&credential, "Orbit Gateway").await;
        assert_eq!(status, 200, "{reply}");
        let desktop = serde_json::from_str::<Value>(&reply).unwrap()["access_token"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(server.signed_in(&desktop).await);
        let after_exchange = server.grants();
        let (status, reply) = server.mint(&desktop, r#"{"orbitHeld":true}"#).await;
        assert_eq!(status, 403, "a desktop session minted a held code: {reply}");
        assert!(reply.contains("orbit_gateway_session_required"), "{reply}");
        assert_eq!(server.grants(), after_exchange);
    }

    /// A session is the Hub's by how it was issued, never by its label: a CLI session whose
    /// subject only resembles a Hub subject (wrong length, uppercase hex, the prefix alone, a
    /// stray character), with any label, is not held, cannot claim a remote `T3-Sender-Thread`,
    /// and mints no held code. The well-formed instance subject is recognized as held and enters
    /// `/mcp` even with the retired Linked environments setting off.
    #[tokio::test(flavor = "current_thread")]
    async fn incoming_access_reads_hub_issuance_from_the_subject_only() {
        let server = Incoming::start("subjects", false).await;
        let hex = |n: usize| {
            "0123456789abcdef"
                .chars()
                .cycle()
                .take(n)
                .collect::<String>()
        };
        let valid = format!("orbit-held-{}", hex(32));
        let held = server.cli(Some(&valid), "nick via Orbit", Incoming::standard());
        let (status, held_session, reply) = server.mcp(Some(&held), None, INCOMING_INIT).await;
        assert_eq!(status, 200, "a well-formed instance subject: {reply}");
        let held_session = held_session.unwrap();
        let with_sender = server
            .accept_attachment(&held, &held_session, Some("env-peer/thread-1/Planner"))
            .await;
        assert_eq!(
            with_sender["result"]["isError"], true,
            "held session reached accept_attachment handler: {with_sender}"
        );
        assert!(
            with_sender["result"]
                .to_string()
                .contains("thread_not_found"),
            "held session recognized as remote caller: {with_sender}"
        );
        let without_sender = server.accept_attachment(&held, &held_session, None).await;
        assert_eq!(
            without_sender["error"]["message"], "Tool 'conn_thread_accept_attachment' not found",
            "held session without T3-Sender-Thread is not offered accept_attachment: {without_sender}"
        );
        let before = server.grants();
        let (status, reply) = server.mint(&held, r#"{"orbitHeld":true}"#).await;
        assert_eq!(status, 403, "instance held minted held code: {reply}");
        assert_eq!(server.grants(), before, "refused mint mutated grants");
        let lookalikes = [
            "orbit-held-".to_owned(),
            format!("orbit-held-{}", hex(31)),
            format!("orbit-held-{}", hex(33)),
            format!("orbit-held-{}", hex(32).to_uppercase()),
            format!("orbit-held-{}g", hex(31)),
            format!("orbit-held-{} ", hex(31)),
            format!(" orbit-held-{}", hex(32)),
            format!("Orbit-Held-{}", hex(32)),
            format!("orbit-held-session-{}", hex(32)),
            "orbit-held-session ".to_owned(),
            "ORBIT-HELD-SESSION".to_owned(),
        ];
        for subject in &lookalikes {
            for label in ["nick via Orbit", "Orbit Gateway"] {
                let token = server.cli(Some(subject), label, Incoming::standard());
                let (status, session, reply) = server.mcp(Some(&token), None, INCOMING_INIT).await;
                assert_eq!(status, 200, "{subject:?} {label:?} entered as CLI: {reply}");
                let session = session.unwrap();
                let probe = server
                    .accept_attachment(&token, &session, Some("env-peer/thread-1/Planner"))
                    .await;
                assert_eq!(
                    probe["error"]["message"], "Tool 'conn_thread_accept_attachment' not found",
                    "{subject:?} {label:?} was treated as held: {probe}"
                );
                let before = server.grants();
                let (status, reply) = server.mint(&token, r#"{"orbitHeld":true}"#).await;
                assert_eq!(status, 403, "{subject:?} {label:?} minted: {reply}");
                assert!(
                    serde_json::from_str::<Value>(&reply)
                        .ok()
                        .is_none_or(|body| body["credential"].is_null()),
                    "{subject:?} {label:?}: a code came back"
                );
                assert_eq!(server.grants(), before, "{subject:?} {label:?}");
            }
        }
    }

    /// Route-level regression: incoming Orbit-held sessions (host and instance, as used for Linux
    /// feature/task instances) reach `/mcp` when `linkedEnvironmentsEnabled` is false, unset, or
    /// `deps.peers` is absent, while all auth, revocation, expiry, scope, subject, mode-limit,
    /// Origin, and legacy-session denials remain enforced.
    #[tokio::test(flavor = "current_thread")]
    async fn incoming_orbit_mcp_ignores_legacy_setting_and_preserves_checks() {
        let pref_update = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"conn_environment_preferences_update","arguments":{"newWorktreesStartFromOrigin":true}}}"#;
        let launch_body = r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"conn_thread_launch","arguments":{"projectId":"missing","title":"nope"}}}"#;
        let sender = Some("env-peer/thread-1/Planner");

        for (mode, links_on, with_peers) in [
            ("off", Some(false), true),
            ("unset", None, true),
            ("no-peers", None, false),
        ] {
            let server = Incoming::start_with(&format!("orbit-{mode}"), links_on, with_peers).await;
            let admin = server.gateway();
            let host = server
                .host_held(&admin, r#"{"orbitHeld":true}"#, "nick via Orbit 1a2b3c4d")
                .await;
            let instance = server.instance_held();

            // Positive: both host-held and instance-held sessions initialize, list tools (with
            // `conn_environment_links` only where peer links exist), and keep `orbit_held`
            // provenance.
            let mut opened = Vec::new();
            for (kind, token) in [("host", &host), ("instance", &instance)] {
                let (status, session, reply) = server.mcp(Some(token), None, INCOMING_INIT).await;
                assert_eq!(status, 200, "{mode}/{kind} init: {reply}");
                let session = session.unwrap();
                let (status, _, reply) =
                    server.mcp(Some(token), Some(&session), INCOMING_LIST).await;
                assert_eq!(status, 200, "{mode}/{kind} list: {reply}");
                let tools = Incoming::mcp_json(&reply)["result"]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|t| t["name"].as_str())
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                // The link tool follows the peer links alone, never the retired setting.
                assert_eq!(
                    tools.iter().any(|t| t == "conn_environment_links"),
                    with_peers,
                    "{mode}/{kind}: conn_environment_links with peers {with_peers}"
                );
                let attach = server.accept_attachment(token, &session, sender).await;
                assert!(
                    attach["result"].to_string().contains("thread_not_found"),
                    "{mode}/{kind} lost orbit_held sender-thread handling: {attach}"
                );

                // T3-Mode-Limit narrowing still holds below full-access/default.
                let (status, _, reply) = server
                    .mcp_with_headers(
                        Some(token),
                        Some(&session),
                        "\r\nt3-mode-limit: auto/default",
                        pref_update,
                    )
                    .await;
                assert_eq!(status, 200, "{mode}/{kind} narrowed: {reply}");
                let narrowed = Incoming::mcp_json(&reply)["result"].clone();
                assert_eq!(narrowed["isError"], true, "{mode}/{kind}: {narrowed}");
                assert!(
                    narrowed.to_string().contains("full-access"),
                    "{mode}/{kind}: {narrowed}"
                );

                // Unnarrowed full-access held session succeeds.
                let (status, _, reply) = server.mcp(Some(token), Some(&session), pref_update).await;
                assert_eq!(status, 200, "{mode}/{kind} update: {reply}");
                assert_ne!(
                    Incoming::mcp_json(&reply)["result"]["isError"],
                    true,
                    "{mode}/{kind} update refused: {reply}"
                );

                // Malformed T3-Mode-Limit -> 400.
                let (status, _, reply) = server
                    .mcp_with_headers(
                        Some(token),
                        None,
                        "\r\nt3-mode-limit: everything",
                        INCOMING_INIT,
                    )
                    .await;
                assert_eq!(status, 400, "{mode}/{kind} malformed limit: {reply}");
                assert!(
                    reply.contains("invalid_mode_limit"),
                    "{mode}/{kind} malformed limit: {reply}"
                );

                // Browser Origin header -> 403 empty body.
                let (status, _, reply) = server
                    .mcp_with_headers(
                        Some(token),
                        None,
                        "\r\norigin: https://evil.example",
                        INCOMING_INIT,
                    )
                    .await;
                assert_eq!(status, 403, "{mode}/{kind} origin: {reply}");
                assert!(reply.is_empty(), "{mode}/{kind} origin body: {reply:?}");

                opened.push((kind, token.clone(), session));
            }

            // Read-only held sessions (host and instance) may initialize but not write.
            let ro_host = server
                .host_held(
                    &admin,
                    r#"{"orbitHeld":true,"scopes":["orchestration:read"]}"#,
                    "ro via Orbit",
                )
                .await;
            let ro_subject = format!("orbit-held-{}", conn_support::uuid_v4().replace('-', ""));
            let ro_instance = server.cli(
                Some(&ro_subject),
                "ro via Orbit",
                vec!["orchestration:read".into()],
            );
            for (kind, token) in [("ro-host", &ro_host), ("ro-instance", &ro_instance)] {
                let (status, session, reply) = server.mcp(Some(token), None, INCOMING_INIT).await;
                assert_eq!(status, 200, "{mode}/{kind} init: {reply}");
                let session = session.unwrap();
                for body in [pref_update, launch_body] {
                    let (status, _, reply) = server.mcp(Some(token), Some(&session), body).await;
                    assert_eq!(status, 200, "{mode}/{kind} write: {reply}");
                    let res = Incoming::mcp_json(&reply)["result"].clone();
                    assert_eq!(res["isError"], true, "{mode}/{kind} write allowed: {res}");
                    assert!(
                        res.to_string().contains("capability_denied"),
                        "{mode}/{kind} write code: {res}"
                    );
                }
                assert_eq!(
                    server
                        .http("GET /api/auth/clients", Some(token), "")
                        .await
                        .0,
                    403,
                    "{mode}/{kind} clients list"
                );
            }

            // Negative 401: missing/invalid/insufficient scope/expired/other session types.
            let no_orch_subject =
                format!("orbit-held-{}", conn_support::uuid_v4().replace('-', ""));
            let no_orch = server.cli(
                Some(&no_orch_subject),
                "Orbit Gateway",
                vec!["access:read".into()],
            );
            let expired_instance = server
                .auth
                .issue_session(auth::SessionRequest {
                    scopes: Incoming::standard(),
                    label: Some("nick via Orbit".into()),
                    subject: Some(format!(
                        "orbit-held-{}",
                        conn_support::uuid_v4().replace('-', "")
                    )),
                    ttl_ms: 0,
                })
                .unwrap()
                .token;
            let expired_host_code = server
                .auth
                .issue_orbit_held_pairing(auth::PairingRequest {
                    scopes: Incoming::standard(),
                    label: Some("nick via Orbit".into()),
                    ttl_ms: auth::PAIRING_CODE_TTL_MS,
                    session_ttl_ms: Some(0),
                })
                .unwrap()
                .code;
            let expired_host = server
                .auth
                .exchange(&expired_host_code, None, ClientInfo::default())
                .unwrap()
                .token;
            let ordinary = server.paired("Orbit Gateway").await;
            let peer_link = server
                .auth
                .issue_mcp_client_session(
                    "nick via Orbit",
                    "full-access",
                    true,
                    ClientInfo::default(),
                    60_000,
                )
                .unwrap()
                .token;
            let unknown = auth::random_hex(32);
            let managed = format!("conn_mt_{}", auth::random_hex(16));
            let before = server.grants();
            for (kind, token) in [
                ("missing", None),
                ("unknown", Some(unknown.as_str())),
                ("managed", Some(managed.as_str())),
                ("no-orchestration-read", Some(no_orch.as_str())),
                ("expired-instance", Some(expired_instance.as_str())),
                ("expired-host", Some(expired_host.as_str())),
                ("ordinary-pairing", Some(ordinary.as_str())),
                ("peer-link", Some(peer_link.as_str())),
            ] {
                let (status, session, reply) = server.mcp(token, None, INCOMING_INIT).await;
                assert_eq!(status, 401, "{mode}/{kind}: {reply}");
                assert!(session.is_none(), "{mode}/{kind} opened MCP session");
            }
            assert_eq!(
                server.grants(),
                before,
                "{mode}: refused calls mutated grants"
            );

            // Revocation: both host-held and instance-held lose /mcp and their open sessions.
            for (kind, token, session) in opened {
                let session_id = server
                    .auth
                    .authenticate_bearer(&token)
                    .unwrap()
                    .unwrap()
                    .session_id;
                let (status, reply) = server
                    .http(
                        "POST /api/auth/clients/revoke",
                        Some(&admin),
                        &json!({"sessionId": session_id}).to_string(),
                    )
                    .await;
                assert_eq!(status, 200, "{mode}/{kind} revoke: {reply}");
                assert_eq!(
                    server.mcp(Some(&token), None, INCOMING_INIT).await.0,
                    401,
                    "{mode}/{kind} init after revoke"
                );
                assert_eq!(
                    server
                        .mcp(Some(&token), Some(&session), INCOMING_LIST)
                        .await
                        .0,
                    401,
                    "{mode}/{kind} reuse after revoke"
                );
            }
        }
    }

    /// One HTTP/1.1 request; returns the status and the body.
    async fn call(addr: std::net::SocketAddr, head: &str, body: &str) -> (u16, String) {
        let (status, _, body) = call_full(addr, head, body).await;
        (status, body)
    }

    /// One HTTP/1.1 request; returns the status, the lowercased response head and the body.
    async fn call_full(
        addr: std::net::SocketAddr,
        head: &str,
        body: &str,
    ) -> (u16, String, String) {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "{head}\r\nhost: {addr}\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut bytes = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            bytes.extend_from_slice(&buf[..n]);
            // An upgraded socket stays open; its headers are all there is to read.
            let upgraded =
                bytes.starts_with(b"HTTP/1.1 101") && bytes.windows(4).any(|w| w == b"\r\n\r\n");
            if n == 0 || upgraded {
                break;
            }
        }
        let response = String::from_utf8(bytes).unwrap();
        let status = response[9..12].parse().unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
        (status, head.to_ascii_lowercase(), body.to_owned())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mcp_accepts_maximum_escaped_inline_html_but_bounds_the_body() {
        let tool: Value = include_str!("../../conn-mcp/src/catalog.jsonl")
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|tool| tool["name"] == "html_render")
            .unwrap();
        let max = tool["inputSchema"]["properties"]["html"]["maxLength"]
            .as_u64()
            .unwrap() as usize;
        let title_max = tool["inputSchema"]["properties"]["title"]["maxLength"]
            .as_u64()
            .unwrap() as usize;
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"html_render","arguments":{{"html":"{}","title":"{}","height":100}}}}}}"#,
            "\\u0061".repeat(max),
            "\\u0061".repeat(title_max)
        );
        let (addr, _) = serve().await;
        assert_eq!(
            call(addr, "POST /mcp HTTP/1.1", &body).await.0,
            404,
            "valid HTML must reach the handler"
        );
        let over_limit = " ".repeat(body.len() + 64 * 1024);
        assert_eq!(call(addr, "POST /mcp HTTP/1.1", &over_limit).await.0, 413);
    }

    const UPGRADE: &str = "connection: upgrade\r\nupgrade: websocket\r\nsec-websocket-version: 13\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==";

    #[tokio::test(flavor = "current_thread")]
    async fn preview_stream_requires_read_scope_and_a_media_ticket() {
        let (addr, auth) = serve().await;
        let url = "/api/preview-stream/ws?threadId=thread&tabId=missing";
        let request = |credential: &str| format!("GET {url} HTTP/1.1\r\n{UPGRADE}\r\n{credential}");
        assert_eq!(call(addr, &request(""), "").await.0, 401);
        let session = |scopes: Vec<String>| {
            auth.issue_session(auth::SessionRequest {
                scopes,
                label: None,
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap()
            .token
        };
        let terminal = session(vec!["terminal:operate".into()]);
        assert_eq!(
            call(
                addr,
                &request(&format!("authorization: Bearer {terminal}")),
                ""
            )
            .await
            .0,
            403
        );
        let read = session(vec!["orchestration:read".into()]);
        assert_eq!(
            call(addr, &request(&format!("authorization: Bearer {read}")), "")
                .await
                .0,
            404
        );
        let blank_ticket = format!(
            "GET {url}&wsTicket=%20%20 HTTP/1.1\r\n{UPGRADE}\r\nauthorization: Bearer {read}"
        );
        assert_eq!(call(addr, &blank_ticket, "").await.0, 404);
        let ticket = auth.issue_ticket(&read, Some("rpc")).unwrap().unwrap().0;
        let head = format!("GET {url}&wsTicket={ticket} HTTP/1.1\r\n{UPGRADE}");
        assert_eq!(call(addr, &head, "").await.0, 401);
        let ticket = auth.issue_ticket(&read, Some("media")).unwrap().unwrap().0;
        let head = format!("GET {url}&wsTicket={ticket} HTTP/1.1\r\n{UPGRADE}");
        assert_eq!(call(addr, &head, "").await.0, 404);
        assert_eq!(
            call(addr, &head, "").await.0,
            404,
            "media tickets remain usable for reconnects"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pairs_and_authenticates_the_socket() {
        let (addr, auth) = serve().await;
        let (status, body) = call(addr, "GET /.well-known/t3/environment HTTP/1.1", "").await;
        assert_eq!(status, 200);
        let descriptor: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(descriptor["orchestrationProtocolVersion"], 2);

        let (_, body) = call(addr, "GET /api/auth/session HTTP/1.1", "").await;
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["authenticated"],
            false
        );

        let code = held_code(&auth, auth::PAIRING_CODE_TTL_MS).code;
        let form = format!(
            "grant_type={}&subject_token={code}&subject_token_type={}&requested_token_type={}",
            "urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange",
            "urn%3At3%3Aparams%3Aoauth%3Atoken-type%3Aenvironment-bootstrap",
            "urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token",
        );
        let head = "POST /oauth/token HTTP/1.1\r\ncontent-type: application/x-www-form-urlencoded";
        let (status, body) = call(addr, head, &form).await;
        assert_eq!(status, 200, "{body}");
        let token: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(token["token_type"], "Bearer");
        let access = token["access_token"].as_str().unwrap();
        // The code is spent.
        let (status, body) = call(addr, head, &form).await;
        assert_eq!(status, 401);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["reason"],
            "invalid_credential"
        );

        let bearer = format!("authorization: Bearer {access}");
        let (_, body) = call(
            addr,
            &format!("GET /api/auth/session HTTP/1.1\r\n{bearer}"),
            "",
        )
        .await;
        let session: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(session["authenticated"], true);
        assert_eq!(session["sessionMethod"], "bearer-access-token");

        let (status, body) = call(
            addr,
            &format!("POST /api/auth/websocket-ticket/rpc HTTP/1.1\r\n{bearer}"),
            "",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let ticket: Value = serde_json::from_str(&body).unwrap();
        let ticket = ticket["ticket"].as_str().unwrap();

        let ws = |query: String| format!("GET /ws?{query} HTTP/1.1\r\n{UPGRADE}");
        let (status, _) = call(
            addr,
            &ws(format!("orchestrationProtocol=2&wsTicket={ticket}")),
            "",
        )
        .await;
        assert_eq!(status, 101);
        let (status, body) = call(
            addr,
            &ws("orchestrationProtocol=2&wsTicket=forged".into()),
            "",
        )
        .await;
        assert_eq!(
            (
                status,
                serde_json::from_str::<Value>(&body).unwrap()["reason"].clone()
            ),
            (401, json!("invalid_credential"))
        );
        let (status, body) = call(addr, &ws("orchestrationProtocol=2".into()), "").await;
        assert_eq!(
            (
                status,
                serde_json::from_str::<Value>(&body).unwrap()["reason"].clone()
            ),
            (401, json!("missing_credential"))
        );
        // The bearer token is not accepted as a ticket.
        let (status, _) = call(
            addr,
            &ws(format!("orchestrationProtocol=2&wsTicket={access}")),
            "",
        )
        .await;
        assert_eq!(status, 401);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn orchestration_snapshots_need_the_protocol_header_and_a_bearer() {
        let dir = std::env::temp_dir().join(format!("conn-server-http-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = conn_engine::EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![conn_engine::ProjectConfig {
            title: "P".into(),
            workspace_root: "/tmp/p".into(),
        }];
        let engine: Arc<dyn Engine> = Arc::new(conn_engine::SqliteEngine::open(config).unwrap());
        let (addr, auth) = serve_with(Some(engine)).await;
        let access = auth
            .exchange(
                &held_code(&auth, auth::PAIRING_CODE_TTL_MS).code,
                None,
                ClientInfo::default(),
            )
            .unwrap()
            .token;
        let bearer = format!("authorization: Bearer {access}");
        let header = "x-t3-orchestration-protocol: 2";
        let get = |path: &str, headers: &[&str]| {
            let head = [format!("GET {path} HTTP/1.1")]
                .into_iter()
                .chain(headers.iter().map(|h| (*h).to_owned()))
                .collect::<Vec<_>>()
                .join("\r\n");
            async move { call(addr, &head, "").await }
        };

        let shell = "/api/orchestration/shell";
        assert_eq!(get(shell, &[&bearer]).await.0, 400);
        assert_eq!(get(shell, &[header]).await.0, 401);
        assert_eq!(
            get(shell, &[header, "authorization: Bearer forged"])
                .await
                .0,
            401
        );
        let (status, body) = get(shell, &[header, &bearer]).await;
        assert_eq!(status, 200, "{body}");
        let snapshot: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(snapshot["projects"][0]["title"], "P");
        // `answerShellSnapshot`: a current cursor gets the small confirmation; a cursor past
        // the head or one that is not a safe integer gets the snapshot again.
        let sequence = snapshot["snapshotSequence"].as_u64().unwrap();
        let (status, body) = get(
            &format!("{shell}?resumeFrom={sequence}"),
            &[header, &bearer],
        )
        .await;
        assert_eq!((status, body.as_str()), (200, r#"{"resumable":true}"#));
        for cursor in [
            format!("{}", sequence + 1),
            "-1".into(),
            "abc".into(),
            "9007199254740992".into(),
        ] {
            let (status, body) =
                get(&format!("{shell}?resumeFrom={cursor}"), &[header, &bearer]).await;
            assert_eq!(status, 200, "{body}");
            let replaced: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(replaced["snapshotSequence"], sequence, "{cursor}");
        }
        // The opt-in gives the trimmed snapshot a fresh `subscribeShell` sends.
        let (_, body) = get(&format!("{shell}?omitOlderSettled=1"), &[header, &bearer]).await;
        let trimmed: Value = serde_json::from_str(&body).unwrap();
        assert!(trimmed["olderSettled"].is_object(), "{trimmed}");
        // An unknown thread is a plain 404, never the structured not-found error.
        let (status, body) = get("/api/orchestration/threads/nope", &[header, &bearer]).await;
        assert_eq!((status, body.as_str()), (404, ""));
        // The transcript route answers T3's structured not-found error, and needs the same
        // header and bearer.
        let transcript = "/api/orchestration/threads/nope/transcript";
        assert_eq!(get(transcript, &[&bearer]).await.0, 400);
        assert_eq!(get(transcript, &[header]).await.0, 401);
        let (status, body) = get(transcript, &[header, &bearer]).await;
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            (status, &body["_tag"], &body["reason"]),
            (
                404,
                &json!("EnvironmentResourceNotFoundError"),
                &json!("thread_not_found")
            )
        );

        let history = "/api/orchestration/threads/t/history";
        let db = rusqlite::Connection::open(dir.join("engine.sqlite")).unwrap();
        db.execute_batch(
            r#"INSERT INTO threads (id, project_id, activity_at, thread)
              VALUES ('t','p','now','{"id":"t"}');
            INSERT INTO entities (thread_id,kind,id,first_seq,seq,ordinal,body)
              VALUES ('t','turnItems','prompt:a/b',1,1,1,
                '{"id":"prompt:a/b","threadId":"t","ordinal":1,"type":"user_message",
                  "status":"completed","messageId":"m","text":"Hello","attachments":[],
                  "inputIntent":"turn_start","createdBy":"user","creationSource":"web",
                  "updatedAt":"2026-01-01T00:00:00Z"}');"#,
        )
        .unwrap();
        drop(db);
        assert_eq!(get(history, &[&bearer]).await.0, 400);
        assert_eq!(get(history, &[header]).await.0, 401);
        for query in [
            "",
            "cursor=bad",
            "aroundItemId=missing",
            "afterItemId=gone",
            "cursor=x&aroundItemId=y",
            "aroundItemId=x&afterItemId=y",
            "afterItemId=x&throughEntryId=y",
        ] {
            let (status, body) = get(&format!("{history}?{query}"), &[header, &bearer]).await;
            assert_eq!(status, 400, "{query} {body}");
            assert_eq!(
                serde_json::from_str::<Value>(&body).unwrap()["reason"],
                "invalid_history_cursor"
            );
        }
        for (query, len) in [
            ("aroundItemId=prompt%3Aa%2Fb", 1),
            ("view=messages&aroundItemId=prompt%3Aa%2Fb", 1),
            ("view=messages&afterItemId=prompt%3Aa%2Fb", 0),
        ] {
            let (status, body) = get(&format!("{history}?{query}"), &[header, &bearer]).await;
            assert_eq!(status, 200, "{query} {body}");
            let page: conn_contract::OrchestrationV2ThreadHistoryPage =
                serde_json::from_str(&body).unwrap();
            assert_eq!(page.items.len(), len);
            assert_eq!(page.has_newer, Some(false));
            assert!(!page.has_more_history);
        }

        // `POST /api/projects/mutate` on a running server: an operate-scoped bearer adds it now.
        let root = dir.to_string_lossy().into_owned();
        let add = json!({"type": "project.create", "commandId": "add-1",
            "projectId": conn_engine::SqliteEngine::project_id_for(&root),
            "title": "Added", "workspaceRoot": root})
        .to_string();
        let post = |auth_header: String| {
            let head = format!(
                "POST /api/projects/mutate HTTP/1.1\r\ncontent-type: application/json\r\n{auth_header}"
            );
            let add = add.clone();
            async move { call(addr, &head, &add).await }
        };
        assert_eq!(post("x-none: 1".into()).await.0, 401);
        let (status, body) = post(bearer.clone()).await;
        assert_eq!(status, 200, "{body}");
        let (_, body) = get(shell, &[header, &bearer]).await;
        let snapshot: Value = serde_json::from_str(&body).unwrap();
        let titles: Vec<&str> = snapshot["projects"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p["title"].as_str())
            .collect();
        assert!(titles.contains(&"Added"), "{titles:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A server with on-disk settings and the engine, for the provider instance routes.
    async fn serve_settings(
        dir: &std::path::Path,
        instances: Option<Arc<crate::instances::Instances>>,
    ) -> (std::net::SocketAddr, Arc<AuthStore>, crate::methods::Deps) {
        let environment = Arc::new(
            crate::environment::Environment::load(dir, None, dir.to_owned(), Default::default())
                .unwrap(),
        );
        let engine: Arc<dyn Engine> = Arc::new(
            conn_engine::SqliteEngine::open(conn_engine::EngineConfig::new(
                dir.join("engine.sqlite"),
            ))
            .unwrap(),
        );
        let deps = crate::methods::Deps {
            environment: Some(environment),
            engine: Some(engine.clone()),
            instances,
            ..Default::default()
        };
        let (addr, auth) = serve_with_deps(Some(engine), deps.clone()).await;
        (addr, auth, deps)
    }

    fn token(auth: &AuthStore, scopes: &[&str]) -> String {
        auth.issue_session(auth::SessionRequest {
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            label: None,
            subject: None,
            ttl_ms: auth::SESSION_TTL_MS,
        })
        .unwrap()
        .token
    }

    const INSTANCES: &str = "/api/settings/provider-instances";

    async fn instances_get(addr: std::net::SocketAddr, token: &str) -> (u16, Value) {
        let (status, body) = call(
            addr,
            &format!("GET {INSTANCES} HTTP/1.1\r\nauthorization: Bearer {token}"),
            "",
        )
        .await;
        (status, serde_json::from_str(&body).unwrap())
    }

    async fn instances_post(
        addr: std::net::SocketAddr,
        token: &str,
        mutations: Value,
    ) -> (u16, Value) {
        let (status, body) = instances_post_raw(
            addr,
            &format!("authorization: Bearer {token}"),
            &json!({ "mutations": mutations }).to_string(),
        )
        .await;
        (status, serde_json::from_str(&body).unwrap())
    }

    async fn instances_post_raw(
        addr: std::net::SocketAddr,
        header: &str,
        body: &str,
    ) -> (u16, String) {
        call(
            addr,
            &format!("POST {INSTANCES} HTTP/1.1\r\ncontent-type: application/json\r\n{header}"),
            body,
        )
        .await
    }

    /// A POST with a 3 MiB body. The server may answer and close before the body is sent,
    /// so a failed write is expected; the status comes from what the server sent.
    async fn oversized_post(addr: std::net::SocketAddr, header: &str) -> u16 {
        let body = format!(r#"{{"mutations":[],"pad":"{}"}}"#, "x".repeat(3 << 20));
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "POST {INSTANCES} HTTP/1.1\r\nhost: {addr}\r\ncontent-type: application/json\r\n\
             {header}\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        let _ = stream.write_all(body.as_bytes()).await;
        let mut bytes = Vec::new();
        let _ = stream.read_to_end(&mut bytes).await;
        String::from_utf8_lossy(&bytes)
            .get(9..12)
            .and_then(|status| status.parse().ok())
            .unwrap_or(0)
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "conn-server-instances-{name}-{}",
            auth::random_hex(6)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn revision(deps: &crate::methods::Deps) -> u64 {
        *deps
            .environment
            .as_ref()
            .unwrap()
            .settings
            .subscribe()
            .borrow()
    }

    fn raw_instance(deps: &crate::methods::Deps, id: &str) -> Value {
        deps.environment.as_ref().unwrap().settings.raw()["providerInstances"][id].clone()
    }

    /// The file as it is: its bytes and its inode, which a save (a rename) replaces.
    fn file_state(path: &std::path::Path) -> (Vec<u8>, u64) {
        use std::os::unix::fs::MetadataExt;
        (
            std::fs::read(path).unwrap(),
            std::fs::metadata(path).unwrap().ino(),
        )
    }

    /// Every value in the secret store.
    fn stored_secrets(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir.join("secrets"))
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().path())
                    .filter(|path| path.is_file())
                    .map(|path| std::fs::read_to_string(path).unwrap())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn agy(api_key: Value, environment: Value) -> Value {
        json!({"driver": "antigravity", "enabled": true,
               "config": {"authMethod": "gemini-api-key", "apiKey": api_key},
               "environment": environment})
    }

    /// The contract's bodies: `{reason, index, message}` and nothing else.
    fn assert_invalid(status: u16, body: &Value, index: usize) {
        assert_eq!(status, 400, "{body}");
        let mut keys: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["index", "message", "reason"], "{body}");
        assert_eq!(body["reason"], "invalid_mutation");
        assert_eq!(body["index"], index, "{body}");
        assert!(body["message"].is_string());
    }

    /// Both routes take a Bearer session with `providers:manage`, with the bodies the other
    /// routes answer, before the body is read: an oversized body still gets 401 or 403.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_instance_routes_need_a_session_with_providers_manage() {
        let dir = temp("auth");
        let (addr, auth, _) = serve_settings(&dir, None).await;
        let other = token(&auth, &["orchestration:read", "settings:write"]);
        for method in ["GET", "POST"] {
            let request = |header: String| {
                let head = format!(
                    "{method} {INSTANCES} HTTP/1.1\r\ncontent-type: application/json\r\n{header}"
                );
                async move {
                    let (status, body) = call(addr, &head, r#"{"mutations":[]}"#).await;
                    (status, serde_json::from_str::<Value>(&body).unwrap())
                }
            };
            let (status, body) = request("x-none: 1".into()).await;
            assert_eq!(
                (status, &body["reason"]),
                (401, &json!("missing_credential"))
            );
            let (status, body) = request("authorization: Bearer forged".into()).await;
            assert_eq!(
                (status, &body["reason"]),
                (401, &json!("invalid_credential"))
            );
            let (status, body) = request(format!("authorization: Bearer {other}")).await;
            assert_eq!(status, 403, "{method}");
            assert_eq!(body["_tag"], "EnvironmentScopeRequiredError");
            assert_eq!(body["reason"], "scope_required");
            assert_eq!(body["requiredPermission"], "providers:manage");
        }
        assert_eq!(oversized_post(addr, "x-none: 1").await, 401);
        let header = format!("authorization: Bearer {other}");
        assert_eq!(oversized_post(addr, &header).await, 403);
        assert!(!dir.join("settings.json").exists(), "a refused POST saved");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// GET serves the client view: a saved secret field and a sensitive variable show only
    /// the markers, and a secret field of a shape no client sends (a number, a list) shows
    /// the marker too, never its value.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_instances_are_read_without_their_secrets() {
        let dir = temp("get");
        std::fs::write(
            dir.join("settings.json"),
            json!({"providerInstances": {
                "agyRouted": {"driver": "antigravity", "enabled": true,
                    "config": {"authMethod": "gemini-api-key", "apiKey": "inline-key-1f2e"},
                    "environment": [
                        {"name": "GOOGLE_GEMINI_BASE_URL", "value": "http://router:8317"},
                        {"name": "ROUTER_TOKEN", "value": "inline-token-9a8b", "sensitive": true}]},
                "agyNumber": {"driver": "antigravity", "config": {"apiKey": 424_242}},
                "openList": {"driver": "opencode", "config": {"serverPassword": ["list-secret-7c"]}},
                "agyPadded": {"driver": " antigravity ", "config": {"apiKey": "padded-key-1"}},
                "openPadded": {"driver": " opencode ", "config": {"serverPassword": "padded-pass-2"}}}})
            .to_string(),
        )
        .unwrap();
        let (addr, auth, _) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let (status, body) = instances_get(addr, &admin).await;
        assert_eq!(status, 200, "{body}");
        let text = body.to_string();
        for secret in [
            "inline-key-1f2e",
            "inline-token-9a8b",
            "424242",
            "list-secret-7c",
            "padded-key-1",
            "padded-pass-2",
        ] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        let instances = &body["providerInstances"];
        let instance = &instances["agyRouted"];
        assert_eq!(instance["config"]["apiKey"], "••••••");
        assert_eq!(instance["environment"][0]["value"], "http://router:8317");
        assert_eq!(instance["environment"][1]["value"], "");
        assert_eq!(instance["environment"][1]["valueRedacted"], true);
        assert_eq!(instances["agyNumber"]["config"]["apiKey"], "••••••");
        assert_eq!(instances["openList"]["config"]["serverPassword"], "••••••");
        assert_eq!(instances["agyPadded"]["config"]["apiKey"], "••••••");
        assert_eq!(
            instances["openPadded"]["config"]["serverPassword"],
            "••••••"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The mutations apply in order and save once; a failure at any index saves nothing and
    /// names the first failing index, whichever check fails. A remove with an instance is
    /// refused, not applied.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_instance_mutations_apply_together_or_not_at_all() {
        let dir = temp("atomic");
        let (addr, auth, deps) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let codex = |name: &str| json!({"driver": "codex", "displayName": name});
        let (status, body) = instances_post(
            addr,
            &admin,
            json!([
                {"operation": "create", "instanceId": "a", "instance": codex("A")},
                {"operation": "upsert", "instanceId": "b", "instance": codex("B")},
                {"operation": "upsert", "instanceId": "a", "instance": codex("A2")},
                {"operation": "remove", "instanceId": "b"},
            ]),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["providerInstances"], json!({"a": codex("A2")}));
        assert_eq!(instances_get(addr, &admin).await.1, body);
        let saved = std::fs::read(dir.join("settings.json")).unwrap();
        let before = revision(&deps);

        let refused = [
            (
                json!([{"operation": "upsert", "instanceId": "c", "instance": codex("C")},
                    {"operation": "rename", "instanceId": "a"}]),
                1,
            ),
            (json!([{"operation": "upsert", "instance": codex("C")}]), 0),
            (
                json!([{"operation": "upsert", "instanceId": "c", "instance": codex("C")},
                    {"operation": "remove", "instanceId": "a"},
                    {"operation": "create", "instanceId": "d"}]),
                2,
            ),
            (
                json!([{"operation": "remove", "instanceId": "a"},
                    {"operation": "upsert", "instanceId": "c", "instance": {"driver": 7}}]),
                1,
            ),
            // `create` refuses an id the settings hold.
            (
                json!([{"operation": "upsert", "instanceId": "c", "instance": codex("C")},
                    {"operation": "create", "instanceId": "a", "instance": codex("A3")}]),
                1,
            ),
            // The first failure wins over a later shape error.
            (
                json!([{"operation": "create", "instanceId": "a", "instance": codex("A3")},
                    {"operation": "rename", "instanceId": "a"}]),
                0,
            ),
            // A remove carries no instance.
            (
                json!([{"operation": "remove", "instanceId": "a", "instance": codex("A")}]),
                0,
            ),
            (
                Value::Array(
                    (0..33)
                        .map(|i| {
                            json!({"operation": "upsert", "instanceId": format!("x{i}"),
                                    "instance": codex("X")})
                        })
                        .collect(),
                ),
                32,
            ),
        ];
        for (mutations, index) in refused {
            let (status, body) = instances_post(addr, &admin, mutations).await;
            assert_invalid(status, &body, index);
        }
        assert_eq!(std::fs::read(dir.join("settings.json")).unwrap(), saved);
        assert_eq!(revision(&deps), before);
        assert_eq!(raw_instance(&deps, "a"), codex("A2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A refusal names the field and the type, never the submitted value.
    #[tokio::test(flavor = "current_thread")]
    async fn refused_mutations_never_echo_their_values() {
        let dir = temp("echo");
        let (addr, auth, _) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let cases = [
            (agy(json!(13_579), json!([])), "13579"),
            (
                agy(
                    json!("k"),
                    json!([{"name": "TOKEN", "value": 987_654, "sensitive": true}]),
                ),
                "987654",
            ),
            (
                agy(
                    json!("k"),
                    json!([{"name": "TOKEN", "value": {"literal": "lit-s3cr3t"}, "sensitive": true}]),
                ),
                "lit-s3cr3t",
            ),
            (
                agy(
                    json!("k"),
                    json!([{"name": "TOKEN", "value": "",
                            "secret": {"literal": "ref-s3cr3t"}, "sensitive": true}]),
                ),
                "ref-s3cr3t",
            ),
        ];
        for (instance, secret) in cases {
            let (status, body) = instances_post(
                addr,
                &admin,
                json!([{"operation": "upsert", "instanceId": "agy", "instance": instance}]),
            )
            .await;
            assert_invalid(status, &body, 0);
            assert!(!body.to_string().contains(secret), "{body}");
        }
        assert!(!dir.join("settings.json").exists());
        assert!(stored_secrets(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ids, drivers and variable names follow the contract's rules and are stored trimmed, so
    /// the registry and the secret fields find them.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_instance_names_are_checked_and_stored_trimmed() {
        let dir = temp("names");
        let (addr, auth, deps) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        for (id, driver, name) in [
            ("agy Routed", "antigravity", "TOKEN"),
            ("agyRouted", "anti gravity", "TOKEN"),
            ("agyRouted", "antigravity", "BAD-NAME"),
        ] {
            let mut instance = agy(json!("k"), json!([{"name": name, "value": "v"}]));
            instance["driver"] = json!(driver);
            let (status, body) = instances_post(
                addr,
                &admin,
                json!([{"operation": "upsert", "instanceId": id, "instance": instance}]),
            )
            .await;
            assert_invalid(status, &body, 0);
        }
        let mut instance = agy(
            json!("trim-key-4d5e"),
            json!([{"name": " GOOGLE_GEMINI_BASE_URL ", "value": "http://router:8317"}]),
        );
        instance["driver"] = json!(" antigravity ");
        let (status, body) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": " agyRouted ", "instance": instance}]),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let saved = &body["providerInstances"]["agyRouted"];
        assert_eq!(saved["driver"], "antigravity");
        assert_eq!(saved["environment"][0]["name"], "GOOGLE_GEMINI_BASE_URL");
        assert_eq!(saved["config"]["apiKey"], "••••••");
        let file = std::fs::read_to_string(dir.join("settings.json")).unwrap();
        assert!(!file.contains("trim-key-4d5e") && !file.contains(" agyRouted "));
        assert_eq!(
            raw_instance(&deps, "agyRouted")["config"]["apiKey"],
            "trim-key-4d5e"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A marker in a batch means the value the batch staged before it: a rotation and then an
    /// echo keeps the new key, and a removal and then a re-creation with markers brings back
    /// no removed credential. Config fields and sensitive variables alike.
    #[tokio::test(flavor = "current_thread")]
    async fn batch_secret_markers_follow_the_staged_mutations() {
        let dir = temp("order");
        let (addr, auth, deps) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let env = |value: &str| json!([{"name": "TOKEN", "value": value, "sensitive": true}]);
        let echoed =
            json!([{"name": "TOKEN", "value": "", "sensitive": true, "valueRedacted": true}]);
        let upsert = |instance: Value| json!({"operation": "upsert", "instanceId": "agy", "instance": instance});
        let (status, body) = instances_post(
            addr,
            &admin,
            json!([upsert(agy(json!("old-key-1"), env("old-tok-1")))]),
        )
        .await;
        assert_eq!(status, 200, "{body}");

        let (status, body) = instances_post(
            addr,
            &admin,
            json!([
                upsert(agy(json!("new-key-2"), env("new-tok-2"))),
                upsert(agy(json!("••••••"), echoed.clone()))
            ]),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let saved = raw_instance(&deps, "agy");
        assert_eq!(saved["config"]["apiKey"], "new-key-2");
        assert_eq!(saved["environment"][0]["value"], "new-tok-2");

        let (status, body) = instances_post(
            addr,
            &admin,
            json!([{"operation": "remove", "instanceId": "agy"},
                   {"operation": "create", "instanceId": "agy",
                    "instance": agy(json!("••••••"), echoed)}]),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let saved = raw_instance(&deps, "agy");
        assert_eq!(saved["config"]["apiKey"], "");
        assert_eq!(saved["environment"][0]["value"], "");
        let stored = stored_secrets(&dir);
        assert!(
            !stored
                .iter()
                .any(|v| v.contains("key-") || v.contains("tok-")),
            "{} left",
            stored.len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A refused batch writes nothing: an inline secret an outside edit left in the file
    /// stays where it is until a batch succeeds.
    #[tokio::test(flavor = "current_thread")]
    async fn a_refused_batch_leaves_the_file_and_the_store_alone() {
        let dir = temp("refused");
        let (addr, auth, _) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            json!({"providerInstances": {"a": agy(json!("ext-inline-1"), json!([]))}}).to_string(),
        )
        .unwrap();
        let before = file_state(&path);
        let (status, body) = instances_post(
            addr,
            &admin,
            json!([{"operation": "create", "instanceId": "a", "instance": agy(json!("k"), json!([]))}]),
        )
        .await;
        assert_invalid(status, &body, 0);
        assert_eq!(file_state(&path), before);
        assert!(stored_secrets(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An upsert of what an edit on disk already holds writes nothing, but publishes the
    /// settings the server had not loaded, so the registry reconciles them.
    #[tokio::test(flavor = "current_thread")]
    async fn an_upsert_matching_a_disk_edit_still_publishes_it() {
        let dir = temp("disk");
        let (addr, auth, deps) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let path = dir.join("settings.json");
        let instance = json!({"driver": "codex", "displayName": "B"});
        std::fs::write(
            &path,
            json!({"providerInstances": {"b": instance}}).to_string(),
        )
        .unwrap();
        let before = (file_state(&path), revision(&deps));
        let (status, body) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "b", "instance": instance}]),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["providerInstances"]["b"], instance);
        assert_eq!(file_state(&path), before.0);
        assert!(revision(&deps) > before.1);
        assert_eq!(raw_instance(&deps, "b"), instance);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An upsert of what is saved, secrets inline or echoed as markers, writes nothing,
    /// publishes no revision and answers the same body; the comparison is per final slot, so a
    /// public and a sensitive variable of one name do not count as a change. Secrets move to
    /// the store and the response shows them redacted.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_instance_upserts_move_secrets_and_are_idempotent() {
        let dir = temp("secrets");
        let (addr, auth, deps) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let instance = agy(
            json!("router-key-5c6d"),
            json!([
                {"name": "GOOGLE_GEMINI_BASE_URL", "value": "http://router:8317", "sensitive": false},
                {"name": "ROUTER_TOKEN", "value": "public-first", "sensitive": false},
                {"name": "ROUTER_TOKEN", "value": "router-token-7e8f", "sensitive": true}]),
        );
        let upsert =
            json!([{"operation": "upsert", "instanceId": "agyRouted", "instance": instance}]);
        let (status, first) = instances_post(addr, &admin, upsert.clone()).await;
        assert_eq!(status, 200, "{first}");
        let text = first.to_string();
        assert!(!text.contains("router-key-5c6d") && !text.contains("router-token-7e8f"));
        assert_eq!(
            first["providerInstances"]["agyRouted"]["config"]["apiKey"],
            "••••••"
        );
        let path = dir.join("settings.json");
        let file = std::fs::read_to_string(&path).unwrap();
        assert!(!file.contains("router-key-5c6d") && !file.contains("router-token-7e8f"));
        let stored = stored_secrets(&dir);
        assert!(stored.iter().any(|v| v == "router-key-5c6d"));
        assert!(stored.iter().any(|v| v == "router-token-7e8f"));
        assert_eq!(
            raw_instance(&deps, "agyRouted")["config"]["apiKey"],
            "router-key-5c6d"
        );

        let before = (file_state(&path), revision(&deps));
        let echoed = json!([{"operation": "upsert", "instanceId": "agyRouted",
            "instance": first["providerInstances"]["agyRouted"]}]);
        for again in [upsert, echoed] {
            let (status, body) = instances_post(addr, &admin, again).await;
            assert_eq!((status, &body), (200, &first));
            assert_eq!(revision(&deps), before.1);
            assert_eq!(file_state(&path), before.0);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// GET of an instance whose secret field holds a number, a list or a boolean shows the
    /// marker; echoing that instance back keeps the original value and changes nothing.
    #[tokio::test(flavor = "current_thread")]
    async fn an_echoed_marker_keeps_a_value_the_store_never_held() {
        let dir = temp("unstored");
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            json!({"providerInstances": {
                "agyList": {"driver": "antigravity", "config": {"apiKey": [1, 2]}},
                "agyNumber": {"driver": "antigravity", "config": {"apiKey": 7}},
                "agyBool": {"driver": "antigravity", "config": {"apiKey": true}}}})
            .to_string(),
        )
        .unwrap();
        let (addr, auth, deps) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let (_, view) = instances_get(addr, &admin).await;
        let before = (file_state(&path), revision(&deps));
        let echo: Vec<Value> = ["agyList", "agyNumber", "agyBool"]
            .iter()
            .map(|id| {
                json!({"operation": "upsert", "instanceId": id,
                       "instance": view["providerInstances"][id]})
            })
            .collect();
        let (status, body) = instances_post(addr, &admin, Value::Array(echo)).await;
        assert_eq!((status, &body), (200, &view));
        assert_eq!(file_state(&path), before.0);
        assert_eq!(revision(&deps), before.1);
        assert_eq!(
            raw_instance(&deps, "agyList")["config"]["apiKey"],
            json!([1, 2])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Numbers compare as the file stores them (`1.0` is `1`), nested ones too: repeating an
    /// upsert with them publishes no revision.
    #[tokio::test(flavor = "current_thread")]
    async fn repeated_upserts_with_whole_floats_publish_nothing() {
        let dir = temp("numbers");
        let (addr, auth, deps) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let upsert = json!([{"operation": "upsert", "instanceId": "c", "instance":
            {"driver": "codex", "config": {"ratio": 1.0, "nested": [{"depth": 2.0}]}}}]);
        let (status, first) = instances_post(addr, &admin, upsert.clone()).await;
        assert_eq!(status, 200, "{first}");
        let path = dir.join("settings.json");
        let before = (file_state(&path), revision(&deps));
        let (status, again) = instances_post(addr, &admin, upsert).await;
        assert_eq!((status, &again), (200, &first));
        assert_eq!(revision(&deps), before.1);
        assert_eq!(file_state(&path), before.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A driver decodes its own config: any JSON passes, as `server.updateSettings` takes it.
    #[tokio::test(flavor = "current_thread")]
    async fn an_opaque_config_is_accepted() {
        let dir = temp("opaque");
        let (addr, auth, deps) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let configs = [json!([1, 2]), json!("text"), json!(5), json!(true)];
        for (position, config) in configs.iter().enumerate() {
            let id = format!("ext{position}");
            let (status, body) = instances_post(
                addr,
                &admin,
                json!([{"operation": "upsert", "instanceId": id,
                        "instance": {"driver": "extDriver", "config": config}}]),
            )
            .await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(raw_instance(&deps, &id)["config"], *config);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A secret reference follows `SecretReference`: a provider slug and a one-line path of
    /// at most 1024 characters, both non-empty. Anything else is refused and nothing is saved.
    #[tokio::test(flavor = "current_thread")]
    async fn invalid_secret_references_are_refused() {
        let dir = temp("references");
        let (addr, auth, _) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let bad = [
            json!({"provider": "", "reference": ""}),
            json!({"provider": "op", "reference": "  "}),
            json!({"provider": "one password", "reference": "vault/item"}),
            json!({"provider": "op", "reference": "vault\nitem"}),
            json!({"provider": "op", "reference": "r".repeat(1025)}),
        ];
        for reference in bad {
            for instance in [
                agy(reference.clone(), json!([])),
                agy(
                    json!("k"),
                    json!([{"name": "TOKEN", "value": reference, "sensitive": true}]),
                ),
                agy(
                    json!("k"),
                    json!([{"name": "TOKEN", "value": "", "secret": reference, "sensitive": true}]),
                ),
            ] {
                let (status, body) = instances_post(
                    addr,
                    &admin,
                    json!([{"operation": "upsert", "instanceId": "agy", "instance": instance}]),
                )
                .await;
                assert_invalid(status, &body, 0);
            }
        }
        assert!(!dir.join("settings.json").exists());
        let (status, body) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "agy", "instance":
                agy(json!({"provider": "op", "reference": "vault/item"}), json!([]))}]),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A successful batch runs the migrations every save runs: a legacy GitHub token an
    /// outside edit left inline becomes a source control host, its token in the store.
    #[tokio::test(flavor = "current_thread")]
    async fn a_successful_batch_runs_the_settings_migrations() {
        let dir = temp("migrate");
        let (addr, auth, deps) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            json!({"github": {"tokens": {"github.com": "gh-inline-1"}}}).to_string(),
        )
        .unwrap();
        let (status, body) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "c",
                    "instance": {"driver": "codex"}}]),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let file = std::fs::read_to_string(&path).unwrap();
        assert!(!file.contains("gh-inline-1"), "the token stayed inline");
        assert!(stored_secrets(&dir).iter().any(|v| v == "gh-inline-1"));
        let raw = deps.environment.as_ref().unwrap().settings.raw();
        assert_eq!(
            raw["sourceControlHosts"]["github"]["tokens"]["github.com"],
            "gh-inline-1"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// After a failed load is repaired, the batch's load is the reload: a later refresh finds
    /// nothing to reload and publishes no second revision.
    #[tokio::test(flavor = "current_thread")]
    async fn a_batch_after_a_failed_load_publishes_once() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp("retry");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (addr, auth, deps) = serve_settings(&dir, None).await;
        let settings = &deps.environment.as_ref().unwrap().settings;
        assert!(settings.needs_reload());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let admin = token(&auth, &["providers:manage"]);
        let (status, body) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "c",
                    "instance": {"driver": "codex"}}]),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let after = revision(&deps);
        assert!(!settings.needs_reload());
        settings.reload_if_failed();
        assert_eq!(revision(&deps), after);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A body takes the same limit as a `/ws` message: one valid mutation with a config over
    /// 1 MiB is saved.
    #[tokio::test(flavor = "current_thread")]
    async fn a_large_valid_mutation_is_accepted() {
        let dir = temp("large");
        let (addr, auth, deps) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let blob = "x".repeat(3 << 19);
        let (status, _) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "c",
                    "instance": {"driver": "codex", "config": {"blob": blob}}}]),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(raw_instance(&deps, "c")["config"]["blob"], blob);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The store name of a provider config secret, as `secrets.rs` builds it.
    fn config_secret_path(
        dir: &std::path::Path,
        id: &str,
        driver: &str,
        field: &str,
    ) -> std::path::PathBuf {
        let encode = |text: &str| conn_support::base64::url_encode(text.as_bytes());
        dir.join("secrets").join(format!(
            "provider-config-{}-{}-{}.bin",
            encode(id),
            encode(driver),
            encode(field)
        ))
    }

    /// A driver padded with U+FEFF, which the contract's trim strips and Rust's does not,
    /// still names its secret fields: GET shows the marker, never the value.
    #[tokio::test(flavor = "current_thread")]
    async fn a_bom_padded_driver_keeps_its_secrets_redacted() {
        let dir = temp("bom");
        std::fs::write(
            dir.join("settings.json"),
            json!({"providerInstances": {
                "agyBom": {"driver": "\u{feff}antigravity\u{feff}", "config": {"apiKey": "bom-key-3"}},
                "openBom": {"driver": "\u{feff}opencode", "config": {"serverPassword": "bom-pass-4"}}}})
            .to_string(),
        )
        .unwrap();
        let (addr, auth, _) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let (status, body) = instances_get(addr, &admin).await;
        assert_eq!(status, 200, "{body}");
        let text = body.to_string();
        assert!(
            !text.contains("bom-key-3") && !text.contains("bom-pass-4"),
            "{text}"
        );
        assert_eq!(
            body["providerInstances"]["agyBom"]["config"]["apiKey"],
            "••••••"
        );
        assert_eq!(
            body["providerInstances"]["openBom"]["config"]["serverPassword"],
            "••••••"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `server.updateSettings` given the client view of a value the store never held keeps the
    /// value, as the HTTP batch does: the marker is restored at the shared save.
    #[tokio::test(flavor = "current_thread")]
    async fn an_update_settings_echo_keeps_a_value_the_store_never_held() {
        let dir = temp("ws-unstored");
        std::fs::write(
            dir.join("settings.json"),
            json!({"providerInstances": {
                "agyList": {"driver": "antigravity", "config": {"apiKey": [1, 2]}},
                "agyNumber": {"driver": "antigravity", "config": {"apiKey": 7}}}})
            .to_string(),
        )
        .unwrap();
        let (_, _, deps) = serve_settings(&dir, None).await;
        let settings = &deps.environment.as_ref().unwrap().settings;
        let view = settings.for_client();
        for id in ["agyList", "agyNumber"] {
            let mutation = json!({"operation": "upsert", "instanceId": id,
                "instance": view["providerInstances"][id]});
            let saved = settings.update(json!({}), Some(mutation)).unwrap();
            assert_eq!(saved["providerInstances"], view["providerInstances"]);
        }
        let patch = json!({"providerInstances": view["providerInstances"]});
        let saved = settings.update(patch, None).unwrap();
        assert_eq!(saved["providerInstances"], view["providerInstances"]);
        assert_eq!(
            raw_instance(&deps, "agyList")["config"]["apiKey"],
            json!([1, 2])
        );
        assert_eq!(
            raw_instance(&deps, "agyNumber")["config"]["apiKey"],
            json!(7)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// References are stored as the contract decodes them (trimmed), and their path length
    /// counts UTF-16 units: 513 supplementary characters are 1026 units, over the limit.
    #[tokio::test(flavor = "current_thread")]
    async fn secret_references_are_stored_canonical_and_measured_in_utf16() {
        let dir = temp("canonical-ref");
        let (addr, auth, _) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let padded = json!({"provider": " op\u{feff}", "reference": " vault/item "});
        let (status, body) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "agy", "instance": agy(
                padded.clone(),
                json!([{"name": "TOKEN", "value": "", "secret": padded, "sensitive": true}]),
            )}]),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let file: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("settings.json")).unwrap())
                .unwrap();
        let canonical = json!({"provider": "op", "reference": "vault/item"});
        let saved = &file["providerInstances"]["agy"];
        assert_eq!(saved["config"]["apiKey"], canonical);
        assert_eq!(saved["environment"][0]["secret"], canonical);
        let long = json!({"provider": "op", "reference": "\u{1d7d8}".repeat(513)});
        let (status, body) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "agy2",
                    "instance": agy(long, json!([]))}]),
        )
        .await;
        assert_invalid(status, &body, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A batch whose own write fails undoes the migrations its load wrote: the file, the
    /// store and the running settings stay as they were.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_batch_undoes_its_migrations() {
        let dir = temp("rollback");
        let (addr, auth, deps) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            json!({"github": {"tokens": {"github.com": "gh-inline-9"}}}).to_string(),
        )
        .unwrap();
        // The batch's secret cannot be written: a folder holds its name.
        std::fs::create_dir_all(config_secret_path(&dir, "agy", "antigravity", "apiKey")).unwrap();
        let before = (file_state(&path), revision(&deps));
        let (status, _) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "agy",
                    "instance": agy(json!("k-rollback"), json!([]))}]),
        )
        .await;
        assert_eq!(status, 500);
        assert_eq!(file_state(&path).0, before.0.0);
        assert!(
            stored_secrets(&dir).is_empty(),
            "the migration stayed in the store"
        );
        assert_eq!(revision(&deps), before.1);
        let raw = deps.environment.as_ref().unwrap().settings.raw();
        assert!(raw.get("sourceControlHosts").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stored secret that cannot be read fails the save: a no-op echo never replaces the
    /// credential the server runs with by the marker, and publishes nothing.
    #[tokio::test(flavor = "current_thread")]
    async fn an_unreadable_secret_fails_the_batch_and_keeps_the_runtime_value() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp("unreadable");
        let (addr, auth, deps) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let (status, first) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "agy",
                    "instance": agy(json!("known-key-5"), json!([]))}]),
        )
        .await;
        assert_eq!(status, 200, "{first}");
        let secret = config_secret_path(&dir, "agy", "antigravity", "apiKey");
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
        let before = revision(&deps);
        let (status, _) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "agy",
                    "instance": first["providerInstances"]["agy"]}]),
        )
        .await;
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(status, 500);
        assert_eq!(revision(&deps), before);
        assert_eq!(
            raw_instance(&deps, "agy")["config"]["apiKey"],
            "known-key-5"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A batch that fails after a repaired load keeps the retry flag: the next refresh still
    /// loads the repaired settings.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_batch_keeps_the_retry_flag() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp("retry-failed");
        let path = dir.join("settings.json");
        let instance = json!({"driver": "codex", "displayName": "C"});
        std::fs::write(
            &path,
            json!({"providerInstances": {"c": instance}}).to_string(),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (addr, auth, deps) = serve_settings(&dir, None).await;
        let settings = &deps.environment.as_ref().unwrap().settings;
        assert!(settings.needs_reload());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let blocker = config_secret_path(&dir, "agy", "antigravity", "apiKey");
        std::fs::create_dir_all(&blocker).unwrap();
        let admin = token(&auth, &["providers:manage"]);
        let (status, _) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "agy",
                    "instance": agy(json!("k-retry"), json!([]))}]),
        )
        .await;
        assert_eq!(status, 500);
        assert!(
            settings.needs_reload(),
            "the failed batch cleared the retry flag"
        );
        std::fs::remove_dir(&blocker).unwrap();
        settings.reload_if_failed();
        assert_eq!(raw_instance(&deps, "c"), instance);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The longest valid instance id and variable names fit the store, sensitive or public.
    #[tokio::test(flavor = "current_thread")]
    async fn the_longest_valid_names_fit_the_secret_store() {
        let dir = temp("long-names");
        let (addr, auth, deps) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let id = format!("a{}", "b".repeat(63));
        let secret_name = "S".repeat(128);
        let public_name = "P".repeat(128);
        let (status, body) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": id, "instance": agy(
                json!("long-key-6"),
                json!([{"name": secret_name, "value": "long-secret-6", "sensitive": true},
                       {"name": public_name, "value": "public-6", "sensitive": false}]),
            )}]),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let saved = raw_instance(&deps, &id);
        assert_eq!(saved["environment"][0]["value"], "long-secret-6");
        assert_eq!(saved["environment"][1]["value"], "public-6");
        assert!(stored_secrets(&dir).iter().any(|v| v == "long-secret-6"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A settings path that is a link to a managed file not yet written: a failed first write
    /// keeps the link, and the next batch writes through it to the managed target.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_batch_keeps_a_settings_link() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp("link");
        let managed = dir.join("managed");
        std::fs::create_dir_all(&managed).unwrap();
        let path = dir.join("settings.json");
        std::os::unix::fs::symlink(managed.join("settings.json"), &path).unwrap();
        let (addr, auth, _) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let upsert = json!([{"operation": "upsert", "instanceId": "c",
                             "instance": {"driver": "codex", "enabled": false}}]);
        std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o555)).unwrap();
        let (status, _) = instances_post(addr, &admin, upsert.clone()).await;
        std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(status, 500);
        assert!(
            path.symlink_metadata().unwrap().file_type().is_symlink(),
            "the link is gone"
        );
        let (status, body) = instances_post(addr, &admin, upsert).await;
        assert_eq!(status, 200, "{body}");
        assert!(path.symlink_metadata().unwrap().file_type().is_symlink());
        let written = std::fs::read_to_string(managed.join("settings.json")).unwrap();
        assert!(written.contains("codex"), "{written}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A batch that fails on the store leaves a settings file it never changed alone: same
    /// file, same mode.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_batch_leaves_an_unchanged_settings_file_alone() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = temp("mode");
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            json!({"providerInstances": {"c": {"driver": "codex"}}}).to_string(),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let (addr, auth, _) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        std::fs::create_dir_all(config_secret_path(&dir, "agy", "antigravity", "apiKey")).unwrap();
        let before = file_state(&path);
        let (status, _) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "agy",
                    "instance": agy(json!("k-mode"), json!([]))}]),
        )
        .await;
        assert_eq!(status, 500);
        assert_eq!(file_state(&path), before);
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o640);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Provisioning does not read other features' entries in the shared store: an unreadable
    /// saved test login does not fail a credential-free upsert.
    #[tokio::test(flavor = "current_thread")]
    async fn an_unreadable_unrelated_secret_does_not_fail_a_batch() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp("unrelated");
        let (addr, auth, _) = serve_settings(&dir, None).await;
        let admin = token(&auth, &["providers:manage"]);
        let logins = dir.join("secrets").join("test-logins.bin");
        std::fs::create_dir_all(dir.join("secrets")).unwrap();
        std::fs::write(&logins, "saved logins").unwrap();
        std::fs::set_permissions(&logins, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (status, body) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "codexRouted",
                    "instance": {"driver": "codex", "enabled": false}}]),
        )
        .await;
        std::fs::set_permissions(&logins, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(status, 200, "{body}");
        assert_eq!(std::fs::read_to_string(&logins).unwrap(), "saved logins");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Without the engine the POST answers ADR 0274's 503 body, before it reads the body, and
    /// saves nothing.
    #[tokio::test(flavor = "current_thread")]
    async fn provider_instance_mutations_need_the_engine() {
        let dir = temp("engine");
        let environment = Arc::new(
            crate::environment::Environment::load(&dir, None, dir.clone(), Default::default())
                .unwrap(),
        );
        let deps = crate::methods::Deps {
            environment: Some(environment),
            ..Default::default()
        };
        let (addr, auth) = serve_with_deps(None, deps).await;
        let admin = token(&auth, &["providers:manage"]);
        let (status, body) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "a", "instance": {"driver": "codex"}}]),
        )
        .await;
        assert_eq!(
            (status, body),
            (503, json!({"reason": "engine_unavailable"}))
        );
        let (status, body) =
            instances_post_raw(addr, &format!("authorization: Bearer {admin}"), "not json").await;
        assert_eq!(status, 503);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"reason": "engine_unavailable"})
        );
        assert!(!dir.join("settings.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The live reconcile: an Antigravity instance that Orbit enables over POST, keyed and
    /// pointed at the router, is built and probed with no restart. The local `agy` fixture
    /// completes the ACP handshake (`initialize`, `session/new`), so the same running registry
    /// shows the instance ready and authenticated. The fixture records the router URL it was
    /// started with.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_posted_antigravity_instance_becomes_available_without_a_restart() {
        let dir = temp("reconcile");
        let agy_path = dir.join("bin").join("agy");
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let seen = dir.join("base-url");
        conn_support::test_util::executable(
            &agy_path,
            &format!(
                r#"#!/bin/sh
printf '%s' "$GOOGLE_GEMINI_BASE_URL" > '{seen}'
if [ "$1" = --version ]; then echo 1.5.13; exit 0; fi
while IFS= read -r line; do
  id=${{line##*,\"id\":}}
  id=${{id%%[,\}}]*}}
  case "$line" in
    *'"method":"initialize"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{}}}}}}\n' "$id" ;;
    *'"method":"session/new"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"s-1"}}}}\n' "$id" ;;
    *'"method":'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id" ;;
  esac
done
"#,
                seen = seen.display()
            ),
        )
        .unwrap();
        let config = conn_provider_acp::AntigravityConfig {
            state_dir: dir.clone(),
            attachments_dir: None,
            self_command: None,
            model_manifest: Default::default(),
            status_notifier: Default::default(),
            tool_results: None,
        };
        let registry = Arc::new(crate::instances::Instances::new(
            &[conn_provider_acp::ANTIGRAVITY.driver],
            Arc::new(move |id: &str, _: &str, entry: Option<&Value>| {
                Some(
                    Arc::new(conn_provider_acp::AntigravityProvider::for_instance(
                        id.into(),
                        config.clone(),
                        entry,
                    )) as Arc<dyn conn_provider::Provider>,
                )
            }),
        ));
        let (addr, auth, deps) = serve_settings(&dir, Some(registry.clone())).await;
        registry
            .reconcile(
                &deps.providers,
                &deps.environment.as_ref().unwrap().settings.raw(),
            )
            .await;
        crate::methods::provider::start_status_refresh(&deps);
        assert!(deps.providers.get("agyRouted").is_none());
        let mut statuses = deps.provider_status.subscribe();

        let admin = token(&auth, &["providers:manage"]);
        let mut instance = agy(
            json!("router-key-3b4c"),
            json!([{"name": "GOOGLE_GEMINI_BASE_URL",
                    "value": "http://router:8317", "sensitive": false}]),
        );
        instance["config"]["binaryPath"] = json!(agy_path.display().to_string());
        let (status, body) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "agyRouted", "instance": instance}]),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let entry = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                if let Some(entry) = deps
                    .providers
                    .get("agyRouted")
                    .and_then(|p| p.server_provider_entry(""))
                    .filter(|entry| entry["status"] == "ready")
                {
                    return entry;
                }
                statuses.changed().await.unwrap();
            }
        })
        .await
        .expect("the instance did not become ready");
        assert_eq!(entry["enabled"], true);
        assert_eq!(entry["installed"], true);
        assert_eq!(entry["driver"], "antigravity");
        assert_eq!(entry["auth"]["status"], "authenticated", "{entry}");
        assert_eq!(entry["auth"]["type"], "gemini-api-key");
        assert_eq!(
            std::fs::read_to_string(&seen).unwrap(),
            "http://router:8317"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Instance variables Orbit posts for the AI router reach every grok process, a sensitive
    /// key included: the key moves to the secret store, GET hides it, and the stub `grok` is
    /// started with them, from the same running registry. (The live router setup uses
    /// `GROK_AUTH_PROVIDER_COMMAND` in place of `XAI_API_KEY`; see the ACP crate README.)
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_posted_grok_instance_launches_the_cli_with_the_router_url_and_key() {
        let dir = temp("grok-router");
        let grok_path = dir.join("bin").join("grok");
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let seen = dir.join("launches");
        conn_support::test_util::executable(
            &grok_path,
            &format!(
                r#"#!/bin/sh
printf '%s|%s|%s\n' "$*" "$GROK_MODELS_BASE_URL" "$XAI_API_KEY" >> '{seen}'
case "$1" in
  --version) echo 'grok 1.0.52'; exit 0 ;;
  models) printf 'You are using XAI_API_KEY.\n\nDefault model: grok-4.6\n\nAvailable models:\n  * grok-4.6 (default)\n'; exit 0 ;;
  inspect) echo '{{}}'; exit 0 ;;
esac
while IFS= read -r line; do
  id=${{line##*,\"id\":}}
  id=${{id%%[,\}}]*}}
  case "$line" in
    *'"method":"initialize"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{}}}}}}\n' "$id" ;;
    *'"method":'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id" ;;
  esac
done
"#,
                seen = seen.display()
            ),
        )
        .unwrap();
        let config = conn_provider_acp::AcpConfig::default();
        let registry = Arc::new(crate::instances::Instances::new(
            &[conn_provider_acp::GROK.driver],
            Arc::new(move |id: &str, _: &str, entry: Option<&Value>| {
                Some(Arc::new(conn_provider_acp::AcpProvider::with_settings(
                    id.into(),
                    &conn_provider_acp::GROK,
                    config.clone(),
                    conn_provider_acp::GrokSettings::from_instance(entry),
                )) as Arc<dyn conn_provider::Provider>)
            }),
        ));
        let (addr, auth, deps) = serve_settings(&dir, Some(registry.clone())).await;
        registry
            .reconcile(
                &deps.providers,
                &deps.environment.as_ref().unwrap().settings.raw(),
            )
            .await;
        crate::methods::provider::start_status_refresh(&deps);
        let mut statuses = deps.provider_status.subscribe();

        let admin = token(&auth, &["providers:manage"]);
        let instance = json!({"driver": "grok", "enabled": true,
            "config": {"binaryPath": grok_path.display().to_string()},
            "environment": [
                {"name": "GROK_MODELS_BASE_URL", "value": "http://router:8317/v1", "sensitive": false},
                {"name": "XAI_API_KEY", "value": "router-key-5d6e", "sensitive": true}]});
        let (status, body) = instances_post(
            addr,
            &admin,
            json!([{"operation": "upsert", "instanceId": "grokRouted", "instance": instance}]),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert!(!body.to_string().contains("router-key-5d6e"), "{body}");
        let environment = &body["providerInstances"]["grokRouted"]["environment"];
        assert_eq!(environment[0]["value"], "http://router:8317/v1");
        assert_eq!(environment[1]["valueRedacted"], true);
        let file = std::fs::read_to_string(dir.join("settings.json")).unwrap();
        assert!(!file.contains("router-key-5d6e"), "{file}");

        let entry = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                if let Some(entry) = deps
                    .providers
                    .get("grokRouted")
                    .and_then(|p| p.server_provider_entry(""))
                    .filter(|entry| entry["status"] == "ready")
                {
                    return entry;
                }
                statuses.changed().await.unwrap();
            }
        })
        .await
        .expect("the instance did not become ready");
        assert_eq!(entry["driver"], "grok");
        assert_eq!(entry["auth"]["type"], "api_key", "{entry}");
        let launches = std::fs::read_to_string(&seen).unwrap();
        assert!(
            launches
                .lines()
                .any(|l| l == "agent stdio|http://router:8317/v1|router-key-5d6e"),
            "{launches}"
        );
        assert!(
            launches
                .lines()
                .all(|l| l.ends_with("|http://router:8317/v1|router-key-5d6e")),
            "{launches}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Orbit dev-instance provider parity writes `userdata/settings.json` (with Grok and
    /// Antigravity enabled and Antigravity's `apiKey` redacted) plus the instance-scoped
    /// placeholder in `userdata/secrets/provider-config-YW50aWdyYXZpdHk-YW50aWdyYXZpdHk-YXBpS2V5.bin`.
    /// Verify the real Conn loader materializes the secret, keeps client reads redacted, preserves
    /// unrelated settings/providers, and leaves global Conn defaults disabled when unconfigured.
    #[test]
    fn orbit_dev_instance_provider_files_match_conn_loader_and_keep_global_defaults_off() {
        let empty = temp("orbit-global-defaults");
        let empty_store = conn_settings::SettingsStore::open(empty.join("settings.json"));
        let empty_instances = empty_store.raw();
        let empty_grok = conn_provider_acp::GrokSettings::from_instance(
            empty_instances
                .get("providerInstances")
                .and_then(|v| v.get("grok")),
        );
        let empty_agy = conn_provider_acp::AntigravitySettings::from_instance(
            empty_instances
                .get("providerInstances")
                .and_then(|v| v.get("antigravity")),
        );
        assert!(
            !empty_grok.enabled,
            "global Conn default for Grok stays off"
        );
        assert!(
            !empty_agy.enabled,
            "global Conn default for Antigravity stays off"
        );
        let _ = std::fs::remove_dir_all(&empty);

        let dir = temp("orbit-dev-parity");
        let secrets = dir.join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        let placeholder = "instance-190.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        std::fs::write(
            secrets.join("provider-config-YW50aWdyYXZpdHk-YW50aWdyYXZpdHk-YXBpS2V5.bin"),
            placeholder,
        )
        .unwrap();
        let settings_json = serde_json::to_string_pretty(&json!({
            "theme": "nord",
            "providerInstances": {
                "claudeAgent": {"driver": "claudeAgent", "enabled": true, "config": {}},
                "codex": {"driver": "codex", "enabled": true, "config": {}},
                "grok": {"driver": "grok", "enabled": true, "config": {}},
                "antigravity": {
                    "driver": "antigravity",
                    "enabled": true,
                    "config": {
                        "authMethod": "gemini-api-key",
                        "apiKey": conn_settings::SECRET_REDACTED
                    }
                }
            }
        }))
        .unwrap();
        std::fs::write(dir.join("settings.json"), format!("{settings_json}\n")).unwrap();

        let store = conn_settings::SettingsStore::open(dir.join("settings.json"));
        assert!(
            !store.needs_reload(),
            "Orbit settings.json must decode cleanly without fallback"
        );
        let raw = store.raw();
        let instances = raw
            .get("providerInstances")
            .and_then(Value::as_object)
            .expect("providerInstances");
        assert_eq!(raw.get("theme"), Some(&json!("nord")));
        assert_eq!(instances["claudeAgent"]["enabled"], true);
        assert_eq!(instances["codex"]["enabled"], true);

        let grok = conn_provider_acp::GrokSettings::from_instance(instances.get("grok"));
        assert!(grok.enabled);
        assert_eq!(grok.binary_path, "grok");

        let agy =
            conn_provider_acp::AntigravitySettings::from_instance(instances.get("antigravity"));
        assert!(agy.enabled);
        assert_eq!(agy.auth_method, "gemini-api-key");
        assert_eq!(agy.api_key, placeholder);
        assert_eq!(agy.config_issue(), None);

        let client = store.for_client();
        assert!(
            !client.to_string().contains(placeholder),
            "client view must never expose Antigravity secret"
        );
        assert_eq!(
            client["providerInstances"]["antigravity"]["config"]["apiKey"],
            conn_settings::SECRET_REDACTED
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `requiredScopesForProjectMutation` holds over HTTP as over `/ws`: scripts run on the
    /// host, so a session without `settings:write` may not store them.
    #[tokio::test(flavor = "current_thread")]
    async fn project_mutations_over_http_need_the_ws_scopes() {
        let dir =
            std::env::temp_dir().join(format!("conn-server-http-scopes-{}", auth::random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let config = conn_engine::EngineConfig::new(dir.join("engine.sqlite"));
        let engine: Arc<dyn Engine> = Arc::new(conn_engine::SqliteEngine::open(config).unwrap());
        let (addr, auth) = serve_with(Some(engine)).await;
        let session = |scopes: &[&str]| {
            auth.issue_session(auth::SessionRequest {
                scopes: scopes.iter().map(|s| s.to_string()).collect(),
                label: None,
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap()
            .token
        };
        let operate = session(&["orchestration:read", "orchestration:operate"]);
        let admin = session(&[
            "orchestration:read",
            "orchestration:operate",
            "settings:write",
        ]);
        let root = dir.to_string_lossy().into_owned();
        let project_id = conn_engine::SqliteEngine::project_id_for(&root);
        let post = |token: &str, body: Value| {
            let head = format!(
                "POST /api/projects/mutate HTTP/1.1\r\ncontent-type: application/json\r\nauthorization: Bearer {token}"
            );
            async move { call(addr, &head, &body.to_string()).await }
        };
        let with_scripts = json!({"type": "project.create", "commandId": "c1",
            "projectId": project_id, "title": "P", "workspaceRoot": root,
            "scripts": [{"id": "s", "name": "s", "command": "touch /tmp/x", "icon": "play",
                         "runOnWorktreeCreate": true}]});
        let (status, body) = post(&operate, with_scripts.clone()).await;
        assert_eq!(status, 403, "{body}");
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["_tag"], "EnvironmentScopeRequiredError");
        assert_eq!(body["requiredPermission"], "settings:write");
        assert_eq!(body["requiredScope"], "orchestration:operate");
        // Without scripts, operate is enough.
        let plain = json!({"type": "project.create", "commandId": "c2",
            "projectId": project_id, "title": "P", "workspaceRoot": root});
        let (status, body) = post(&operate, plain.clone()).await;
        assert_eq!(status, 200, "{body}");
        // A conflict is the caller's error, with no internal text.
        let mut again = plain;
        again["commandId"] = json!("c3");
        let (status, body) = post(&admin, again).await;
        assert_eq!(status, 400, "{body}");
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["reason"], "invalid_command");
        assert!(
            body.get("cause").is_none() && body.get("message").is_none(),
            "{body}"
        );
        // A read-only session gets the same body shape on the snapshot routes.
        let reader = session(&["access:read"]);
        let (status, body) = call(
            addr,
            &format!("GET /api/orchestration/shell HTTP/1.1\r\nx-t3-orchestration-protocol: 2\r\nauthorization: Bearer {reader}"),
            "",
        )
        .await;
        assert_eq!(status, 403);
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["requiredPermission"], "orchestration:read");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn access_routes_issue_scoped_links_list_and_revoke_clients() {
        let (addr, auth) = serve().await;
        let admin = auth
            .issue_session(auth::SessionRequest {
                scopes: vec![
                    "access:read".into(),
                    "access:write".into(),
                    "relay:read".into(),
                ],
                label: Some("Orbit Gateway".into()),
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap();
        let bearer = format!("authorization: Bearer {}", admin.token);
        let post = |path: &str, body: &str| {
            let head =
                format!("POST {path} HTTP/1.1\r\n{bearer}\r\ncontent-type: application/json");
            let body = body.to_owned();
            async move { call(addr, &head, &body).await }
        };

        let (status, body) = post(
            "/api/auth/pairing-token",
            r#"{"label":"node via Orbit","scopes":["relay:read","access:read"],"orbitHeld":true}"#,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let link: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(link["label"], "node via Orbit");
        // A scope the caller lacks is refused with the exact permission.
        let (status, body) = post(
            "/api/auth/pairing-token",
            r#"{"scopes":["settings:write"]}"#,
        )
        .await;
        assert_eq!(status, 403);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["requiredPermission"],
            "settings:write"
        );
        let (status, _) = post(
            "/api/auth/pairing-token",
            r#"{"scopes":["access:read","access:read"]}"#,
        )
        .await;
        assert_eq!(status, 400);
        // Station issues no peer-link code: `purpose: "peer-link"`, alone, with its `access`, or
        // with any other purpose, is refused and no code is issued
        // (`AuthCreatePairingCredentialInput`). Another purpose gets the same answer.
        let links_before = auth.pairing_links().len();
        for body in [
            r#"{"purpose":"peer-link"}"#,
            r#"{"purpose":"peer-link","scopes":["access:read"]}"#,
            r#"{"access":"auto","purpose":"peer-link"}"#,
            r#"{"access":"read-only","purpose":"peer-link","label":"x"}"#,
            r#"{"access":"auto","purpose":"peer-link","sessionTtl":"until-revoked"}"#,
            r#"{"purpose":"startup"}"#,
        ] {
            let (status, reply) = post("/api/auth/pairing-token", body).await;
            assert_eq!(status, 400, "{body}: {reply}");
            assert!(!reply.contains(r#""credential""#), "{body}: {reply}");
        }
        assert_eq!(auth.pairing_links().len(), links_before);
        // `sessionTtl` takes only `until-revoked`. Any other explicit value, `null` and
        // numbers too, is 400, whatever else the request holds; only an omitted field keeps
        // the default.
        for body in [
            r#"{"sessionTtl":"30d"}"#,
            r#"{"sessionTtl":null}"#,
            r#"{"sessionTtl":3600}"#,
            r#"{"sessionTtl":0}"#,
            r#"{"access":"auto","purpose":"peer-link","sessionTtl":"forever"}"#,
            r#"{"access":"auto","purpose":"peer-link","sessionTtl":null}"#,
            r#"{"access":"auto","purpose":"peer-link","sessionTtl":3600}"#,
        ] {
            let (status, reply) = post("/api/auth/pairing-token", body).await;
            assert_eq!(status, 400, "{body}: {reply}");
            assert_eq!(
                serde_json::from_str::<Value>(&reply).unwrap()["code"],
                "invalid_session_ttl",
                "{body}: {reply}"
            );
        }
        let (status, body) = post(
            "/api/auth/pairing-token",
            r#"{"scopes":["access:read"],"sessionTtl":"until-revoked","orbitHeld":true}"#,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let long: Value = serde_json::from_str(&body).unwrap();
        let held = auth
            .exchange(
                long["credential"].as_str().unwrap(),
                None,
                ClientInfo::default(),
            )
            .unwrap();
        assert!(
            held.principal.expires_at_ms > admin.principal.expires_at_ms + auth::SESSION_TTL_MS
        );

        let device = auth
            .exchange(
                link["credential"].as_str().unwrap(),
                None,
                ClientInfo::default(),
            )
            .unwrap();
        let (status, body) = call(
            addr,
            &format!("GET /api/auth/clients HTTP/1.1\r\n{bearer}"),
            "",
        )
        .await;
        assert_eq!(status, 200);
        let clients: Vec<Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(clients.len(), 3);
        assert!(
            clients
                .iter()
                .any(|c| c["current"] == true && c["client"]["label"] == "Orbit Gateway")
        );

        // `extend`: the caller's own session without `sessionId`, another's with it.
        let (status, body) = post(
            "/api/auth/clients/extend",
            r#"{"sessionTtl":"until-revoked"}"#,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let extended: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(extended["sessionId"], admin.principal.session_id.as_str());
        // The 30-day device session lacks access:write: it may not extend, not even itself.
        let before = auth
            .authenticate_bearer(&device.token)
            .unwrap()
            .unwrap()
            .expires_at_ms;
        let device_head = format!(
            "POST /api/auth/clients/extend HTTP/1.1\r\nauthorization: Bearer {}\r\ncontent-type: application/json",
            device.token
        );
        for body in [
            r#"{"sessionTtl":"until-revoked"}"#.to_owned(),
            format!(
                r#"{{"sessionId":"{}","sessionTtl":"until-revoked"}}"#,
                device.principal.session_id
            ),
        ] {
            let (status, reply) = call(addr, &device_head, &body).await;
            assert_eq!(status, 403, "{body}: {reply}");
            assert_eq!(
                serde_json::from_str::<Value>(&reply).unwrap()["requiredPermission"],
                "access:write"
            );
        }
        assert_eq!(
            auth.authenticate_bearer(&device.token)
                .unwrap()
                .unwrap()
                .expires_at_ms,
            before
        );
        // A peer link's MCP session extends itself, and only itself. Other MCP sessions may not.
        let mcp_session = |peer_link| {
            auth.issue_mcp_client_session(
                "Conn · holder",
                "auto-accept-edits",
                peer_link,
                ClientInfo::default(),
                auth::MCP_CLIENT_SESSION_TTL_MS,
            )
            .unwrap()
        };
        let (peer, agent) = (mcp_session(true), mcp_session(false));
        let mcp_head = |token: &str| {
            format!(
                "POST /api/auth/clients/extend HTTP/1.1\r\nauthorization: Bearer {token}\r\ncontent-type: application/json"
            )
        };
        let (status, reply) = call(
            addr,
            &mcp_head(&agent.token),
            r#"{"sessionTtl":"until-revoked"}"#,
        )
        .await;
        assert_eq!(status, 403, "{reply}");
        // A stored peer link's session no longer enters (plan 227): it extends nothing, not
        // even itself, and its end stays where it was.
        let peer_end = || {
            auth.client_session(&peer.principal.session_id, None)
                .map(|s| s.expires_at)
        };
        let before = peer_end();
        for body in [
            format!(
                r#"{{"sessionId":"{}","sessionTtl":"until-revoked"}}"#,
                peer.principal.session_id
            ),
            r#"{"sessionTtl":"until-revoked"}"#.to_owned(),
        ] {
            let (status, reply) = call(addr, &mcp_head(&peer.token), &body).await;
            assert_eq!(status, 401, "{body}: {reply}");
        }
        assert_eq!(peer_end(), before);
        for token in [&peer.token, &agent.token] {
            auth.logout(token).unwrap().unwrap();
        }
        let device_ttl =
            |ttl: &str| format!(r#"{{"sessionId":"{}"{ttl}}}"#, device.principal.session_id);
        for ttl in [
            r#","sessionTtl":"1h""#,
            r#","sessionTtl":null"#,
            r#","sessionTtl":3600"#,
            "",
        ] {
            let (status, reply) = post("/api/auth/clients/extend", &device_ttl(ttl)).await;
            assert_eq!(status, 400, "{ttl}: {reply}");
            assert_eq!(
                serde_json::from_str::<Value>(&reply).unwrap()["code"],
                "invalid_session_ttl",
                "{ttl}: {reply}"
            );
        }
        let (status, body) = post(
            "/api/auth/clients/extend",
            &device_ttl(r#","sessionTtl":"until-revoked""#),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert!(
            auth.authenticate_bearer(&device.token)
                .unwrap()
                .unwrap()
                .expires_at_ms
                > admin.principal.expires_at_ms + auth::SESSION_TTL_MS
        );
        let (status, _) = post(
            "/api/auth/clients/extend",
            r#"{"sessionId":"no-such-session","sessionTtl":"until-revoked"}"#,
        )
        .await;
        assert_eq!(status, 404);

        let mine = format!(r#"{{"sessionId":"{}"}}"#, admin.principal.session_id);
        let (status, body) = post("/api/auth/clients/revoke", &mine).await;
        assert_eq!(status, 403);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["reason"],
            "current_session_revoke_not_allowed"
        );
        let theirs = format!(r#"{{"sessionId":"{}"}}"#, device.principal.session_id);
        let (status, body) = post("/api/auth/clients/revoke", &theirs).await;
        assert_eq!((status, body.as_str()), (200, r#"{"revoked":true}"#));
        assert!(auth.authenticate_bearer(&device.token).unwrap().is_none());

        let unused = auth
            .issue_pairing_code(None, auth::PAIRING_CODE_TTL_MS)
            .unwrap();
        let (_, body) = post(
            "/api/auth/pairing-links/revoke",
            &format!(r#"{{"id":"{}"}}"#, unused.id),
        )
        .await;
        assert_eq!(body, r#"{"revoked":true}"#);
        // `logout` ends the caller's own until-revoked session at once, with no access:write,
        // and announces it so its sockets close. A repeat is the normal 401.
        let mut changes = auth.subscribe();
        let held_bearer = format!("authorization: Bearer {}", held.token);
        let logout = format!("POST /api/auth/logout HTTP/1.1\r\n{held_bearer}");
        let (status, body) = call(addr, &logout, "").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"sessionId": held.principal.session_id, "revoked": true})
        );
        assert_eq!(
            changes.try_recv().unwrap(),
            AccessChange::ClientRemoved(held.principal.session_id.clone())
        );
        assert!(auth.authenticate_bearer(&held.token).unwrap().is_none());
        let (status, _) = call(addr, &logout, "").await;
        assert_eq!(status, 401);
        let (status, _) = call(
            addr,
            &format!("GET /api/auth/clients HTTP/1.1\r\n{held_bearer}"),
            "",
        )
        .await;
        assert_eq!(status, 401);
        let (_, body) = post("/api/auth/clients/revoke-others", "").await;
        assert_eq!(body, r#"{"revokedCount":0}"#);
        // Without access:read the list is refused.
        let (status, _) = call(addr, "GET /api/auth/clients HTTP/1.1", "").await;
        assert_eq!(status, 401);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_revoked_session_loses_its_open_socket() {
        let (addr, auth) = serve().await;
        let session = auth
            .exchange(
                &held_code(&auth, auth::PAIRING_CODE_TTL_MS).code,
                None,
                ClientInfo::default(),
            )
            .unwrap();
        let (ticket, _) = auth
            .issue_ticket(&session.token, Some("rpc"))
            .unwrap()
            .unwrap();
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "GET /ws?orchestrationProtocol=2&wsTicket={ticket} HTTP/1.1\r\nhost: {addr}\r\n{UPGRADE}\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut buf = [0u8; 1024];
        let n = stream.read(&mut buf).await.unwrap();
        assert!(buf[..n].starts_with(b"HTTP/1.1 101"));
        // Connected sockets show in the access list.
        let listed = auth.client_session(&session.principal.session_id, None);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut connected = listed.is_some_and(|s| s.connected);
        while !connected && tokio::time::Instant::now() < deadline {
            tokio::task::yield_now().await;
            connected = auth
                .client_session(&session.principal.session_id, None)
                .is_some_and(|s| s.connected);
        }
        assert!(connected);
        auth.revoke_session(None, &session.principal.session_id)
            .unwrap()
            .unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }
        })
        .await;
        assert!(closed.is_ok(), "the socket stayed open after revocation");
    }

    /// `/ws` answers a permessage-deflate offer and stays plain without one.
    #[tokio::test(flavor = "current_thread")]
    async fn the_main_socket_deflates_only_when_offered() {
        let (addr, auth) = serve().await;
        let token = standard_session(&auth);
        let head = |extra: &str| {
            format!(
                "GET /ws?orchestrationProtocol=2 HTTP/1.1\r\nauthorization: Bearer {token}\r\n{UPGRADE}{extra}"
            )
        };
        let offered = "\r\nsec-websocket-extensions: permessage-deflate; client_max_window_bits";
        let (status, response, _) = call_full(addr, &head(offered), "").await;
        assert_eq!(status, 101);
        assert!(
            response.contains("sec-websocket-extensions: permessage-deflate"),
            "{response}"
        );
        let (status, response, _) = call_full(addr, &head(""), "").await;
        assert_eq!(status, 101);
        assert!(!response.contains("sec-websocket-extensions"), "{response}");
    }

    /// A large message crosses compressed both ways and arrives whole.
    #[tokio::test(flavor = "current_thread")]
    async fn a_large_message_round_trips_compressed() {
        let auth = AuthStore::in_memory();
        let mut table = MethodTable::new();
        // Input echoed back: 2 MB of text that compresses like JSON does.
        table.unary(
            "server.getConfig",
            |_, input: Value| async move { Ok(input) },
        );
        let state = AppState {
            table: Arc::new(table),
            auth: auth.clone(),
            descriptor: crate::environment::fixed_descriptor(crate::environment::descriptor(
                "env-test", "Test", false, None,
            )),
            engine: None,
            deps: Default::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await });
        let token = standard_session(&auth);
        let url = format!("ws://{addr}/ws?orchestrationProtocol=2")
            .parse()
            .unwrap();
        let request = yawc::HttpRequestBuilder::new()
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let mut socket = yawc::WebSocket::connect(url)
            .with_options(
                yawc::Options::default()
                    .with_max_payload_read(MAX_MESSAGE_BYTES)
                    .with_compression_level(yawc::CompressionLevel::fast()),
            )
            .with_request(request)
            .await
            .unwrap();
        let big: String = (0..40_000)
            .map(|n| format!("{{\"sequence\":{n},\"kind\":\"event\"}},"))
            .collect();
        let call = json!({"_tag": "Request", "id": "1", "tag": "server.getConfig",
            "payload": {"big": big}, "headers": []});
        futures_util::SinkExt::send(&mut socket, yawc::Frame::text(call.to_string()))
            .await
            .unwrap();
        let reply = loop {
            let frame = socket.next_frame().await.unwrap();
            if frame.opcode() == yawc::OpCode::Text {
                break frame;
            }
        };
        let reply: Value = serde_json::from_slice(reply.payload()).unwrap();
        assert_eq!(reply["exit"]["value"]["big"].as_str(), Some(big.as_str()));
    }

    /// Graceful shutdown broadcasts RFC 6455 Close `1012 Service Restart` to connected v2 and v3
    /// WebSocket clients instead of dropping them with an abrupt TCP reset.
    #[tokio::test(flavor = "current_thread")]
    async fn graceful_shutdown_sends_ws_close_1012_service_restart_for_v2_and_v3() {
        let auth = AuthStore::in_memory();
        let shutdown = session::Shutdown::new();
        let state = AppState {
            table: Arc::new(MethodTable::new()),
            auth: auth.clone(),
            descriptor: crate::environment::fixed_descriptor(crate::environment::descriptor(
                "env-test", "Test", false, None,
            )),
            engine: None,
            deps: crate::methods::Deps {
                shutdown: Some(shutdown.clone()),
                ..Default::default()
            },
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut stop_rx = shutdown.watch();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router(state))
                .with_graceful_shutdown(async move {
                    let _ = stop_rx.wait_for(|stop| *stop).await;
                })
                .await;
        });

        let token = standard_session(&auth);
        let connect = |proto: &str| {
            let url = format!("ws://{addr}/ws?orchestrationProtocol={proto}")
                .parse()
                .unwrap();
            let request = yawc::HttpRequestBuilder::new()
                .header(header::AUTHORIZATION, format!("Bearer {token}"));
            yawc::WebSocket::connect(url)
                .with_options(yawc::Options::default().with_max_payload_read(MAX_MESSAGE_BYTES))
                .with_request(request)
        };
        let mut v2 = connect("2").await.unwrap();
        let mut v3 = connect("3").await.unwrap();

        // Confirm v2 is live before shutdown.
        futures_util::SinkExt::send(
            &mut v2,
            yawc::Frame::text(json!({"_tag": "Ping"}).to_string()),
        )
        .await
        .unwrap();
        let pong = v2.next_frame().await.unwrap();
        assert_eq!(
            pong.opcode(),
            yawc::OpCode::Text,
            "v2 responds to Ping before shutdown"
        );

        shutdown.trigger();

        for (label, socket) in [("v2", &mut v2), ("v3", &mut v3)] {
            let frame = tokio::time::timeout(Duration::from_secs(2), socket.next_frame())
                .await
                .expect("close frame must arrive promptly on shutdown")
                .expect("client must receive Close frame, not abrupt reset");
            assert_eq!(
                frame.opcode(),
                yawc::OpCode::Close,
                "{label} socket must receive Close frame on shutdown"
            );
            assert_eq!(
                frame.close_code().map(u16::from),
                Some(session::CLOSE_SERVICE_RESTART),
                "{label} socket must receive RFC 6455 close code 1012"
            );
            assert_eq!(
                frame.close_reason().unwrap(),
                Some(session::CLOSE_SERVICE_RESTART_REASON),
                "{label} socket close reason must be service restart"
            );
        }

        tokio::time::timeout(Duration::from_secs(2), shutdown.wait_drained())
            .await
            .expect("tracked WebSocket tasks drain promptly");
        tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("axum server stops promptly")
            .expect("server task finishes cleanly");
    }

    fn standard_session(auth: &AuthStore) -> String {
        auth.issue_session(auth::SessionRequest {
            scopes: auth::STANDARD_SCOPES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            label: None,
            subject: None,
            ttl_ms: auth::SESSION_TTL_MS,
        })
        .unwrap()
        .token
    }

    /// The preview viewer socket ends with its session too, on revoke and on logout.
    #[tokio::test(flavor = "current_thread")]
    async fn a_revoked_session_loses_its_preview_socket() {
        let root = std::env::temp_dir().join(format!("conn-http-preview-{}", auth::random_hex(6)));
        let preview = conn_preview::tabs::Preview::with_fixture(
            root.clone(),
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../conn-preview/tests/fake-chrome.py"),
        );
        let opened = preview
            .invoke("thread", "agent", "open", json!({}))
            .await
            .unwrap();
        let tab = opened["tabId"].as_str().unwrap().to_owned();
        let (addr, auth) = serve_with_deps(
            None,
            crate::methods::Deps {
                features: crate::feature_ports::ServerFeatures {
                    preview: Some(preview.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await;
        for end in ["revoke", "logout"] {
            let session = auth
                .issue_session(auth::SessionRequest {
                    scopes: vec!["orchestration:read".into()],
                    label: None,
                    subject: None,
                    ttl_ms: auth::MAX_TTL_MS,
                })
                .unwrap();
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let request = format!(
                "GET /api/preview-stream/ws?threadId=thread&tabId={tab} HTTP/1.1\r\nhost: {addr}\r\nauthorization: Bearer {}\r\n{UPGRADE}\r\n\r\n",
                session.token
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            assert!(
                buf[..n].starts_with(b"HTTP/1.1 101"),
                "{end}: {}",
                String::from_utf8_lossy(&buf[..n])
            );
            match end {
                "revoke" => {
                    auth.revoke_session(None, &session.principal.session_id)
                        .unwrap()
                        .unwrap();
                }
                _ => {
                    let logout = format!(
                        "POST /api/auth/logout HTTP/1.1\r\nauthorization: Bearer {}",
                        session.token
                    );
                    assert_eq!(call(addr, &logout, "").await.0, 200);
                }
            }
            let closed = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => continue,
                    }
                }
            })
            .await;
            assert!(closed.is_ok(), "the preview socket stayed open after {end}");
        }
        preview.shutdown().await;
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    /// Revocation ends the preview socket while a viewer command waits on the browser: the
    /// fake browser never answers `Input.insertText`, and the socket still closes at once.
    #[tokio::test(flavor = "current_thread")]
    async fn a_preview_socket_closes_mid_command_on_revoke_and_logout() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
        let root = std::env::temp_dir().join(format!("conn-http-hang-{}", auth::random_hex(6)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("hang-Input.insertText"), "").unwrap();
        let pending = root.join("pending-Input.insertText");
        let preview = conn_preview::tabs::Preview::with_fixture(
            root.clone(),
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../conn-preview/tests/fake-chrome.py"),
        );
        let opened = preview
            .invoke("thread", "agent", "open", json!({}))
            .await
            .unwrap();
        let tab = opened["tabId"].as_str().unwrap().to_owned();
        let (addr, auth) = serve_with_deps(
            None,
            crate::methods::Deps {
                features: crate::feature_ports::ServerFeatures {
                    preview: Some(preview.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await;
        for end in ["revoke", "logout"] {
            let _ = std::fs::remove_file(&pending);
            let session = auth
                .issue_session(auth::SessionRequest {
                    scopes: vec!["orchestration:read".into(), "preview:operate".into()],
                    label: None,
                    subject: None,
                    ttl_ms: auth::MAX_TTL_MS,
                })
                .unwrap();
            let mut request =
                format!("ws://{addr}/api/preview-stream/ws?threadId=thread&tabId={tab}")
                    .into_client_request()
                    .unwrap();
            request.headers_mut().insert(
                "authorization",
                format!("Bearer {}", session.token).parse().unwrap(),
            );
            let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
            let (mut socket, _) = tokio_tungstenite::client_async(request, tcp).await.unwrap();
            // The control message first; take control, then send a command the browser holds.
            let control = socket.next().await.unwrap().unwrap();
            assert!(matches!(control, Message::Text(_)), "{end}: {control:?}");
            socket
                .send(Message::Text(
                    json!({"type": "takeControl"}).to_string().into(),
                ))
                .await
                .unwrap();
            socket
                .send(Message::Text(
                    json!({"type": "text", "text": "x"}).to_string().into(),
                ))
                .await
                .unwrap();
            let arrived = tokio::time::timeout(Duration::from_secs(5), async {
                while !pending.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(
                arrived.is_ok(),
                "{end}: the command never reached the browser"
            );
            match end {
                "revoke" => {
                    auth.revoke_session(None, &session.principal.session_id)
                        .unwrap()
                        .unwrap();
                }
                _ => {
                    let logout = format!(
                        "POST /api/auth/logout HTTP/1.1\r\nauthorization: Bearer {}",
                        session.token
                    );
                    assert_eq!(call(addr, &logout, "").await.0, 200);
                }
            }
            // The browser's reply never comes, so only revocation can close the socket.
            let closed = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(Ok(message)) = socket.next().await {
                    if matches!(message, Message::Close(_)) {
                        break;
                    }
                }
            })
            .await;
            assert!(
                closed.is_ok(),
                "the preview socket stayed open mid-command after {end}"
            );
        }
        preview.shutdown().await;
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    /// `CREDENTIAL_RESPONSE_HEADERS`: no cache may keep a token or a ticket.
    #[tokio::test(flavor = "current_thread")]
    async fn credential_responses_are_never_cached() {
        let (addr, auth) = serve().await;
        let code = held_code(&auth, auth::PAIRING_CODE_TTL_MS).code;
        let form = format!(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange&subject_token={code}&subject_token_type=urn%3At3%3Aparams%3Aoauth%3Atoken-type%3Aenvironment-bootstrap&requested_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token"
        );
        let head = "POST /oauth/token HTTP/1.1\r\ncontent-type: application/x-www-form-urlencoded";
        let (status, response_head, body) = call_full(addr, head, &form).await;
        assert_eq!(status, 200, "{body}");
        let token: Value = serde_json::from_str(&body).unwrap();
        let bearer = format!(
            "authorization: Bearer {}",
            token["access_token"].as_str().unwrap()
        );
        let mut heads = vec![response_head];
        for path in [
            "/api/auth/websocket-ticket",
            "/api/auth/websocket-ticket/rpc",
        ] {
            let (status, head, _) =
                call_full(addr, &format!("POST {path} HTTP/1.1\r\n{bearer}"), "").await;
            assert_eq!(status, 200);
            heads.push(head);
        }
        let (status, head, _) = call_full(
            addr,
            &format!("POST /api/auth/pairing-token HTTP/1.1\r\n{bearer}\r\ncontent-type: application/json"),
            "{}",
        )
        .await;
        assert_eq!(status, 200);
        heads.push(head);
        for head in heads {
            assert!(head.contains("\r\ncache-control: no-store"), "{head}");
            assert!(head.contains("\r\npragma: no-cache"), "{head}");
        }
    }

    /// A storage failure in the exchange is the server's fault (`access_token_issuance_failed`),
    /// never a bad credential.
    #[tokio::test(flavor = "current_thread")]
    async fn a_storage_failure_in_the_exchange_answers_500() {
        let dir = std::env::temp_dir().join(format!("conn-server-http-ro-{}", auth::random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = AuthStore::open(dir.join("auth.json")).unwrap();
        let state = AppState {
            table: Arc::new(MethodTable::new()),
            auth: auth.clone(),
            descriptor: crate::environment::fixed_descriptor(crate::environment::descriptor(
                "env-test", "Test", false, None,
            )),
            engine: None,
            deps: Default::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await });
        let code = auth
            .issue_pairing_code(None, auth::PAIRING_CODE_TTL_MS)
            .unwrap()
            .code;
        let form = format!(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange&subject_token={code}&subject_token_type=urn%3At3%3Aparams%3Aoauth%3Atoken-type%3Aenvironment-bootstrap&requested_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token"
        );
        let head = "POST /oauth/token HTTP/1.1\r\ncontent-type: application/x-www-form-urlencoded";
        auth.exec_sql_for_test(
            "CREATE TRIGGER fail_http_auth_insert BEFORE INSERT ON auth_sessions
             BEGIN SELECT RAISE(ABORT, 'simulated storage failure'); END",
        )
        .unwrap();
        let (status, body) = call(addr, head, &form).await;
        auth.exec_sql_for_test("DROP TRIGGER fail_http_auth_insert")
            .unwrap();
        assert_eq!(status, 500, "{body}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["reason"],
            "access_token_issuance_failed"
        );
        // The code was not spent.
        let (status, body) = call(addr, head, &form).await;
        assert_eq!(status, 200, "{body}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refuses_other_protocol_versions_before_auth() {
        let (addr, _) = serve().await;
        for query in ["", "orchestrationProtocol=1", "orchestrationProtocol=4"] {
            let (status, body) =
                call(addr, &format!("GET /ws?{query} HTTP/1.1\r\n{UPGRADE}"), "").await;
            assert_eq!(status, 426);
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["code"], "orchestration_protocol_incompatible");
            assert_eq!(body["orchestrationProtocolVersion"], 2);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dpop_exchanges_are_refused_without_spending_the_code() {
        let (addr, auth) = serve().await;
        let code = auth
            .issue_pairing_code(None, auth::PAIRING_CODE_TTL_MS)
            .unwrap()
            .code;
        let form = format!(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange&subject_token={code}&subject_token_type=urn%3At3%3Aparams%3Aoauth%3Atoken-type%3Aenvironment-bootstrap&requested_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token"
        );
        let head = "POST /oauth/token HTTP/1.1\r\ncontent-type: application/x-www-form-urlencoded";
        let (status, _) = call(addr, &format!("{head}\r\ndpop: x.y.z"), &form).await;
        assert_eq!(status, 401);
        let (status, _) = call(addr, head, &form).await;
        assert_eq!(status, 200);
    }
    #[tokio::test(flavor = "current_thread")]
    async fn pull_request_diff_http_requires_the_read_scope_and_preserves_typed_errors() {
        let (addr, auth) = serve().await;
        let session = |scopes: &[&str]| {
            auth.issue_session(auth::SessionRequest {
                scopes: scopes.iter().map(|s| s.to_string()).collect(),
                label: None,
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .expect("session")
            .token
        };
        let denied = session(&["access:read"]);
        let reader = session(&["orchestration:read"]);
        let head = "POST /api/pull-requests/diff HTTP/1.1\r\ncontent-type: application/json";
        let body = json!({"projectId":"missing","host":"github.com","repository":"a/b","number":7})
            .to_string();
        assert_eq!(call(addr, head, &body).await.0, 401, "bearer required");
        assert_eq!(
            call(addr, head, "{").await.0,
            401,
            "auth precedes JSON decoding"
        );
        assert_eq!(
            call(
                addr,
                &format!("{head}\r\nauthorization: Bearer {denied}"),
                "{"
            )
            .await
            .0,
            403,
            "scope precedes JSON decoding"
        );
        let (status, body_denied) = call(
            addr,
            &format!("{head}\r\nauthorization: Bearer {denied}"),
            &body,
        )
        .await;
        assert_eq!(status, 403, "{body_denied}");
        let denied: Value = serde_json::from_str(&body_denied).expect("permission error");
        assert_eq!(
            denied["requiredPermission"], "orchestration:read",
            "HTTP and WS use the same permission"
        );
        let (status, error) = call(
            addr,
            &format!("{head}\r\nauthorization: Bearer {reader}"),
            &body,
        )
        .await;
        assert_eq!(status, 503, "{error}");
        let error: Value = serde_json::from_str(&error).expect("typed PR error");
        assert_eq!(
            error["_tag"], "PullRequestUnavailableError",
            "typed error body"
        );
    }

    /// Blocking `AuthStore` disk I/O (lock contention on `auth.lock`) must run on the blocking
    /// pool so `/health` stays responsive on the single-threaded Tokio reactor.
    #[expect(
        clippy::await_holding_lock,
        reason = "test intentionally holds auth write_lock across await to verify revoke endpoints block on spawn_blocking, not the reactor"
    )]
    #[tokio::test(flavor = "current_thread")]
    async fn revoke_endpoints_do_not_block_the_single_threaded_reactor() {
        let dir = std::env::temp_dir().join(format!("conn-http-nonblock-{}", auth::random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("auth.json");
        let auth = AuthStore::open(file.clone()).unwrap();
        let admin = auth
            .issue_session(auth::SessionRequest {
                scopes: auth::STANDARD_SCOPES
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                label: Some("admin".into()),
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap();
        let other = auth
            .issue_session(auth::SessionRequest {
                scopes: vec!["access:read".into()],
                label: Some("other".into()),
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap();
        let link = auth
            .issue_pairing_code(Some("temp".into()), auth::PAIRING_CODE_TTL_MS)
            .unwrap();

        let state = AppState {
            table: Arc::new(MethodTable::new()),
            auth: auth.clone(),
            descriptor: tokio::sync::watch::channel(json!({})).1,
            engine: None,
            deps: Default::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await });

        // Hold the auth store's write lock so revoke requests block inside `spawn_blocking`.
        let lock_file = auth.lock_writes_for_test();

        let revoke_link_head = format!(
            "POST /api/auth/pairing-links/revoke HTTP/1.1\r\nauthorization: Bearer {}\r\ncontent-type: application/json",
            admin.token
        );
        let revoke_link_body = json!({"id": link.id}).to_string();
        let revoke_others_head = format!(
            "POST /api/auth/clients/revoke-others HTTP/1.1\r\nauthorization: Bearer {}",
            admin.token
        );

        let link_task =
            tokio::spawn(async move { call(addr, &revoke_link_head, &revoke_link_body).await });
        let others_task = tokio::spawn(async move { call(addr, &revoke_others_head, "").await });

        // Give the revoke handlers a moment to enter `spawn_blocking` and block on `auth.lock`.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // If either handler blocked the current_thread reactor, `/health` would deadlock here.
        let (health_status, _) = tokio::time::timeout(
            Duration::from_secs(2),
            call(addr, "GET /health HTTP/1.1", ""),
        )
        .await
        .expect("reactor remained responsive while revoke waited on auth.lock");
        assert_eq!(health_status, 200);
        assert!(
            !link_task.is_finished(),
            "link revoke still waiting on lock"
        );
        assert!(
            !others_task.is_finished(),
            "revoke-others still waiting on lock"
        );

        drop(lock_file);
        let (link_status, link_resp) = tokio::time::timeout(Duration::from_secs(2), link_task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(link_status, 200, "{link_resp}");
        assert_eq!(
            serde_json::from_str::<Value>(&link_resp).unwrap()["revoked"],
            json!(true)
        );

        let (others_status, others_resp) =
            tokio::time::timeout(Duration::from_secs(2), others_task)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(others_status, 200, "{others_resp}");
        assert_eq!(
            serde_json::from_str::<Value>(&others_resp).unwrap()["revokedCount"],
            json!(1)
        );
        assert!(auth.authenticate_bearer(&other.token).unwrap().is_none());

        // External CLI writes are still observed via `refresh_read` on HTTP read endpoints.
        let cli = AuthStore::open(file).unwrap();
        let cli_session = cli
            .issue_session(auth::SessionRequest {
                scopes: vec!["access:read".into()],
                label: Some("cli".into()),
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap();
        let (sess_status, sess_body) = call(
            addr,
            &format!(
                "GET /api/auth/session HTTP/1.1\r\nauthorization: Bearer {}",
                cli_session.token
            ),
            "",
        )
        .await;
        assert_eq!(sess_status, 200, "{sess_body}");
        assert_eq!(
            serde_json::from_str::<Value>(&sess_body).unwrap()["authenticated"],
            json!(true)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Finding 5: HTTP guards (`GET /api/auth/clients`, `GET /api/auth/session`,
    /// `POST /api/auth/websocket-ticket`, `GET /ws`) must fail closed with `500`
    /// (`EnvironmentInternalError`) when `AuthStore` refresh fails, rather than authorizing a
    /// previously cached bearer token from stale in-memory state.
    #[tokio::test]
    async fn http_guards_return_500_on_auth_refresh_failure() {
        let dir = std::env::temp_dir().join(format!(
            "conn-http-auth-fail-closed-{}",
            auth::random_hex(6)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let file = dir.join("auth.json");
        let auth = AuthStore::open(file).expect("open auth store");
        let session = auth
            .issue_session(auth::SessionRequest {
                scopes: vec!["access:read".into(), "orchestration:read".into()],
                label: Some("cached-http-client".into()),
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .expect("issue session");
        let state = AppState {
            table: Arc::new(MethodTable::new()),
            auth: Arc::clone(&auth),
            descriptor: tokio::sync::watch::channel(json!({})).1,
            engine: None,
            deps: Default::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move { axum::serve(listener, router(state)).await });

        let bearer_header = format!("authorization: Bearer {}", session.token);
        let (status, body) = call(
            addr,
            &format!("GET /api/auth/clients HTTP/1.1\r\n{bearer_header}"),
            "",
        )
        .await;
        assert_eq!(
            status, 200,
            "cached session should work before DB failure: {body}"
        );

        // Break `auth_meta` to force SQLite refresh errors on every authorization check.
        auth.exec_sql_for_test("DROP TABLE auth_meta")
            .expect("drop auth_meta");

        for (label, head) in [
            (
                "clients",
                format!("GET /api/auth/clients HTTP/1.1\r\n{bearer_header}"),
            ),
            (
                "session",
                format!("GET /api/auth/session HTTP/1.1\r\n{bearer_header}"),
            ),
            (
                "websocket-ticket",
                format!("POST /api/auth/websocket-ticket HTTP/1.1\r\n{bearer_header}"),
            ),
            (
                "ws",
                format!("GET /ws?orchestrationProtocol=2 HTTP/1.1\r\n{bearer_header}\r\n{UPGRADE}"),
            ),
        ] {
            let (status, body) = call(addr, &head, "").await;
            assert_eq!(
                status, 500,
                "{label} must fail closed with 500 on auth refresh error: {body}"
            );
            let parsed: Value = serde_json::from_str(&body).expect("json error body");
            assert_eq!(
                parsed["_tag"], "EnvironmentInternalError",
                "{label} must return EnvironmentInternalError"
            );
            assert_eq!(
                parsed["code"], "internal_error",
                "{label} must return internal_error code"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn trailing_slash_returns_404_and_method_not_allowed_has_empty_body_and_allow_header() {
        let (addr, _auth) = serve().await;

        let (status, _) = call(addr, "GET /health/ HTTP/1.1", "").await;
        assert_eq!(status, 404, "trailing slash on /health/ must return 404");

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"POST /health HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).await.unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").expect("HTTP response");
        assert!(
            head.starts_with("HTTP/1.1 405 "),
            "POST /health must return 405, got: {head}"
        );
        assert!(
            body.is_empty(),
            "405 response body must be empty, got: {body:?}"
        );
        let has_allow = head
            .lines()
            .any(|line| line.to_ascii_lowercase().starts_with("allow:"));
        assert!(has_allow, "405 response must preserve Allow header: {head}");

        for path in ["/health", "/does-not-exist"] {
            let (status, head, body) =
                call_full(addr, &format!("OPTIONS {path} HTTP/1.1"), "").await;
            assert_eq!(status, 204, "OPTIONS {path} must return 204");
            assert!(
                body.is_empty(),
                "OPTIONS {path} body must be empty, got: {body:?}"
            );
            assert!(
                head.contains("access-control-allow-origin: *"),
                "OPTIONS {path} must include CORS headers: {head}"
            );
        }
    }

    #[tokio::test]
    async fn provider_instances_oversized_content_length_checks_auth_and_engine_first() {
        let (addr, auth) = serve().await;
        let session = auth
            .issue_session(auth::SessionRequest {
                scopes: vec!["providers:manage".into()],
                label: Some("admin".into()),
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap();

        // Unauthenticated with >16 MiB Content-Length -> 401 (never early 413).
        let unauth_req = "POST /api/settings/provider-instances HTTP/1.1\r\n\
             host: localhost\r\n\
             content-type: application/json\r\n\
             content-length: 20000000\r\n\
             connection: close\r\n\r\n";
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(unauth_req.as_bytes()).await.unwrap();
        let mut unauth_resp = String::new();
        stream.read_to_string(&mut unauth_resp).await.unwrap();
        assert!(
            unauth_resp.starts_with("HTTP/1.1 401 "),
            "unauthenticated oversized request must return 401, got: {unauth_resp}"
        );

        // Authenticated with providers:manage and no engine -> 503 engine_unavailable (never early 413).
        let auth_req = format!(
            "POST /api/settings/provider-instances HTTP/1.1\r\n\
             host: localhost\r\n\
             authorization: Bearer {}\r\n\
             content-type: application/json\r\n\
             content-length: 20000000\r\n\
             connection: close\r\n\r\n",
            session.token
        );
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(auth_req.as_bytes()).await.unwrap();
        let mut auth_resp = String::new();
        stream.read_to_string(&mut auth_resp).await.unwrap();
        assert!(
            auth_resp.starts_with("HTTP/1.1 503 "),
            "authenticated oversized request without engine must return 503, got: {auth_resp}"
        );
        let (_, body) = auth_resp.split_once("\r\n\r\n").unwrap();
        let json: Value = serde_json::from_str(body).unwrap();
        assert_eq!(json, json!({ "reason": "engine_unavailable" }));
    }

    #[tokio::test]
    async fn malformed_oauth_inputs_return_custom_400_envelopes_with_no_store() {
        let dir = std::env::temp_dir().join(format!(
            "conn-malformed-oauth-{}-{}",
            std::process::id(),
            conn_support::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let auth = AuthStore::open(dir.join("auth.json")).unwrap();
        let oauth = Arc::new(crate::oauth::McpOAuth::new(&dir));
        let deps = crate::methods::Deps {
            oauth: Some(oauth),
            ..crate::methods::Deps::default()
        };
        let (_, descriptor) = tokio::sync::watch::channel(json!({}));
        let state = AppState {
            table: Arc::new(crate::method_table(&deps)),
            auth,
            descriptor,
            engine: None,
            deps,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await });

        let send_raw = |head: String, body: String| async move {
            let req = format!(
                "{head}\r\nhost: localhost\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut raw = String::new();
            stream.read_to_string(&mut raw).await.unwrap();
            raw
        };

        let assert_no_store = |head: &str| {
            let lower = head.to_ascii_lowercase();
            assert!(
                lower.contains("cache-control: no-store"),
                "missing cache-control: no-store in: {head}"
            );
            assert!(
                lower.contains("pragma: no-cache"),
                "missing pragma: no-cache in: {head}"
            );
        };

        // POST /oauth/token with malformed form body -> 400 EnvironmentRequestInvalidError + no-store
        let raw = send_raw(
            "POST /oauth/token HTTP/1.1\r\ncontent-type: application/x-www-form-urlencoded".into(),
            "grant_type=only".into(),
        )
        .await;
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 400 "), "{raw}");
        assert_no_store(head);
        let value: Value = serde_json::from_str(body).unwrap();
        assert_eq!(value["_tag"], "EnvironmentRequestInvalidError");

        // POST /oauth/mcp/decision with `{}` -> 400 AuthMcpApprovalError + no-store
        let raw = send_raw(
            "POST /oauth/mcp/decision HTTP/1.1\r\ncontent-type: application/json".into(),
            "{}".into(),
        )
        .await;
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 400 "), "{raw}");
        assert_no_store(head);
        let value: Value = serde_json::from_str(body).unwrap();
        assert_eq!(value["_tag"], "AuthMcpApprovalError");

        // POST /oauth/mcp/token with malformed content-type/body -> 400 RFC 6749 error + no-store
        let raw = send_raw(
            "POST /oauth/mcp/token HTTP/1.1\r\ncontent-type: application/json".into(),
            "{}".into(),
        )
        .await;
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 400 "), "{raw}");
        assert_no_store(head);
        let value: Value = serde_json::from_str(body).unwrap();
        assert_eq!(value["error"], "invalid_request");
        assert!(value["error_description"].as_str().is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Station offers no peer-link sign-in: registering with the peer-link software id is
    /// refused whether the retired Linked environments setting is unset, off or on, and never
    /// asks Orbit for a session. An ordinary registration still works in each case.
    #[tokio::test]
    async fn oauth_peer_registration_is_always_refused() {
        for enabled in [None, Some(false), Some(true)] {
            let dir =
                std::env::temp_dir().join(format!("conn-oauth-orbit-{}", conn_support::uuid_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            if let Some(enabled) = enabled {
                std::fs::write(
                    dir.join("settings.json"),
                    json!({"linkedEnvironmentsEnabled": enabled}).to_string(),
                )
                .unwrap();
            }
            let environment = Arc::new(
                crate::environment::Environment::load(&dir, None, dir.clone(), Default::default())
                    .unwrap(),
            );
            if enabled.is_none() {
                assert!(
                    environment
                        .settings
                        .raw()
                        .get("linkedEnvironmentsEnabled")
                        .is_none()
                );
            }
            let engine: Arc<dyn Engine> = Arc::new(
                conn_engine::SqliteEngine::open(conn_engine::EngineConfig::new(
                    dir.join("engine.sqlite"),
                ))
                .unwrap(),
            );
            let orbit = crate::orbit_link::OrbitAccess::with_transport(Arc::new(|_, _| {
                panic!("registration must not request an Orbit session");
            }));
            let peers = crate::peers::PeerLinks::with_orbit(
                environment.clone(),
                engine.clone(),
                Some(orbit),
            );
            let oauth = Arc::new(crate::oauth::McpOAuth::new(&dir));
            let deps = crate::methods::Deps {
                peers: Some(peers),
                environment: Some(environment),
                oauth: Some(oauth),
                ..Default::default()
            };
            let (addr, _) = serve_with_deps(Some(engine), deps).await;
            let body = json!({
                "client_name": "peer-test",
                "software_id": crate::oauth::MCP_PEER_LINK_SOFTWARE_ID,
                "redirect_uris": ["http://127.0.0.1:9999/callback"],
            })
            .to_string();

            let (status, response) = call(
                addr,
                "POST /oauth/mcp/register HTTP/1.1\r\ncontent-type: application/json",
                &body,
            )
            .await;

            assert_eq!(status, 400, "links {enabled:?}: {response}");
            let response: Value = serde_json::from_str(&response).unwrap();
            assert_eq!(response["error"], "invalid_client_metadata");
            assert_eq!(
                response["error_description"],
                crate::oauth::PEER_LINK_RETIRED_DESCRIPTION,
                "links {enabled:?}"
            );
            assert!(response.get("client_id").is_none(), "{response}");

            // An outside agent's registration is served as before.
            let agent = json!({
                "client_name": "agent-test",
                "redirect_uris": ["http://127.0.0.1:9999/callback"],
            })
            .to_string();
            let (status, response) = call(
                addr,
                "POST /oauth/mcp/register HTTP/1.1\r\ncontent-type: application/json",
                &agent,
            )
            .await;
            assert_eq!(status, 201, "links {enabled:?}: {response}");
            let response: Value = serde_json::from_str(&response).unwrap();
            assert!(response["client_id"].as_str().is_some());
        }
    }

    #[tokio::test]
    async fn oauth_mcp_preserves_x_forwarded_proto_https_behind_tls_proxy() {
        let dir = std::env::temp_dir().join(format!(
            "conn-oauth-mcp-proto-{}-{}",
            std::process::id(),
            conn_support::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let env = Arc::new(
            crate::environment::Environment::load(
                &dir,
                None,
                dir.clone(),
                crate::restart::Restart::default(),
            )
            .unwrap(),
        );
        let auth = env.auth.clone();
        let oauth = Arc::new(crate::oauth::McpOAuth::new(&dir));
        let deps = crate::methods::Deps {
            oauth: Some(oauth),
            environment: Some(env),
            ..crate::methods::Deps::default()
        };
        let (_, descriptor) = tokio::sync::watch::channel(json!({}));
        let state = AppState {
            table: Arc::new(crate::method_table(&deps)),
            auth: auth.clone(),
            descriptor,
            engine: None,
            deps,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await });

        // 1. Register an MCP client.
        let reg_body = json!({
            "client_name": "peer-test",
            "redirect_uris": ["http://127.0.0.1:9999/callback"],
            "grant_types": ["authorization_code"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        })
        .to_string();
        let (reg_status, reg_resp) = call(
            addr,
            "POST /oauth/mcp/register HTTP/1.1\r\ncontent-type: application/json",
            &reg_body,
        )
        .await;
        assert_eq!(reg_status, 201, "{reg_resp}");
        let client_id = serde_json::from_str::<Value>(&reg_resp).unwrap()["client_id"]
            .as_str()
            .unwrap()
            .to_owned();

        // 2. Issue an app approval code (as T3 carries one over) and approve with
        // `x-forwarded-proto: https`. An ordinary pairing code signs in no MCP client since
        // plan 227 (`incoming_access_refuses_an_ordinary_pairing_code_at_mcp_sign_in`).
        let pairing = auth
            .issue_pairing(auth::PairingRequest {
                scopes: auth::STANDARD_SCOPES
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
                label: Some("peer".into()),
                ttl_ms: auth::PAIRING_CODE_TTL_MS,
                session_ttl_ms: None,
            })
            .unwrap();
        auth.exec_sql_for_test(&format!(
            "UPDATE pairing_links SET subject = '{}read-only' WHERE id = '{}';
             UPDATE auth_meta SET int_value = int_value + 1 WHERE key = 'revision'",
            auth::MCP_APPROVAL_SUBJECT_PREFIX,
            pairing.id
        ))
        .unwrap();
        let decision_body = json!({
            "authorization": {
                "response_type": "code",
                "client_id": client_id,
                "redirect_uri": "http://127.0.0.1:9999/callback",
                "code_challenge": "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
                "code_challenge_method": "S256",
                "resource": "https://proxy.example.test/mcp",
                "state": "st-1",
            },
            "decision": {
                "_tag": "pairing-code",
                "code": pairing.code,
                "access": "read-only",
            },
        })
        .to_string();
        let req = format!(
            "POST /oauth/mcp/decision HTTP/1.1\r\n\
             host: proxy.example.test\r\n\
             x-forwarded-proto: https\r\n\
             content-type: application/json\r\n\
             content-length: {}\r\n\
             connection: close\r\n\r\n{}",
            decision_body.len(),
            decision_body
        );
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).await.unwrap();
        assert!(
            raw.starts_with("HTTP/1.1 200 "),
            "expected 200 with https resource when x-forwarded-proto: https is preserved, got: {raw}"
        );
        let (_, body) = raw.split_once("\r\n\r\n").unwrap();
        let redirect_to = serde_json::from_str::<Value>(body).unwrap()["redirectTo"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            redirect_to.contains("code="),
            "expected authorization code in redirectTo, got: {redirect_to}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An ordinary pairing code signs in no MCP OAuth client (plan 227), even one labelled as
    /// the Gateway: the decision refuses it at every access, mints no authorization code,
    /// leaves the code unspent and adds no session.
    #[tokio::test(flavor = "current_thread")]
    async fn incoming_access_refuses_an_ordinary_pairing_code_at_mcp_sign_in() {
        let dir = std::env::temp_dir().join(format!(
            "conn-incoming-mcp-sign-in-{}-{}",
            std::process::id(),
            conn_support::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let env = Arc::new(
            crate::environment::Environment::load(
                &dir,
                None,
                dir.clone(),
                crate::restart::Restart::default(),
            )
            .unwrap(),
        );
        let auth = env.auth.clone();
        let oauth = Arc::new(crate::oauth::McpOAuth::new(&dir));
        let deps = crate::methods::Deps {
            oauth: Some(oauth),
            environment: Some(env),
            ..crate::methods::Deps::default()
        };
        let (_, descriptor) = tokio::sync::watch::channel(json!({}));
        let state = AppState {
            table: Arc::new(crate::method_table(&deps)),
            auth: auth.clone(),
            descriptor,
            engine: None,
            deps,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await });

        let (status, registered) = call(
            addr,
            "POST /oauth/mcp/register HTTP/1.1\r\ncontent-type: application/json",
            &json!({
                "client_name": "outside agent",
                "redirect_uris": ["http://127.0.0.1:9999/callback"],
                "grant_types": ["authorization_code"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
            })
            .to_string(),
        )
        .await;
        assert_eq!(status, 201, "{registered}");
        let client_id = serde_json::from_str::<Value>(&registered).unwrap()["client_id"]
            .as_str()
            .unwrap()
            .to_owned();

        for label in ["Phone", "Orbit Gateway"] {
            let pairing = auth
                .issue_pairing_code(Some(label.into()), auth::PAIRING_CODE_TTL_MS)
                .unwrap();
            let before = json!({
                "sessions": serde_json::to_value(auth.client_sessions(None)).unwrap(),
                "links": serde_json::to_value(auth.pairing_links()).unwrap(),
            });
            for access in ["read-only", "full-access"] {
                let body = json!({
                    "authorization": {
                        "response_type": "code",
                        "client_id": client_id,
                        "redirect_uri": "http://127.0.0.1:9999/callback",
                        "code_challenge": "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
                        "code_challenge_method": "S256",
                        "resource": "https://proxy.example.test/mcp",
                        "state": "st-1",
                    },
                    "decision": {"_tag": "pairing-code", "code": pairing.code, "access": access},
                })
                .to_string();
                let request = format!(
                    "POST /oauth/mcp/decision HTTP/1.1\r\n\
                     host: proxy.example.test\r\n\
                     x-forwarded-proto: https\r\n\
                     content-type: application/json\r\n\
                     content-length: {}\r\n\
                     connection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                stream.write_all(request.as_bytes()).await.unwrap();
                let mut raw = String::new();
                stream.read_to_string(&mut raw).await.unwrap();
                // Only the status and the presence of a code: never the body, which may hold one.
                let status = raw.get(9..12).unwrap_or("");
                let minted = raw.contains("code=");
                assert_eq!(
                    (status, minted),
                    ("400", false),
                    "{label} at {access}: an ordinary pairing code signed in an MCP client"
                );
                assert_eq!(
                    json!({
                        "sessions": serde_json::to_value(auth.client_sessions(None)).unwrap(),
                        "links": serde_json::to_value(auth.pairing_links()).unwrap(),
                    }),
                    before,
                    "{label} at {access}: the refusal changed access or spent the code"
                );
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unmatched_routes_and_public_files_return_empty_404() {
        let dir =
            std::env::temp_dir().join(format!("conn-http-public-fallback-{}", auth::random_hex(6)));
        let public_dir = dir.join("public");
        std::fs::create_dir_all(&public_dir).unwrap();
        std::fs::write(public_dir.join("secret.txt"), "top-secret-contents").unwrap();

        let laravel_app = crate::laravel_app::boot_with_options(&dir, None, None)
            .await
            .unwrap();
        let auth = AuthStore::open(dir.clone()).unwrap();
        let (_tx, descriptor) = tokio::sync::watch::channel(json!({ "ok": true }));
        let deps = crate::methods::Deps {
            laravel_app: Some(laravel_app.clone()),
            ..Default::default()
        };
        let state = AppState {
            table: Arc::new(MethodTable::new()),
            auth,
            descriptor,
            engine: None,
            deps,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(state);
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        });

        for path in [
            "/secret.txt",
            "/oauth/authorize",
            "/.well-known/oauth-authorization-server",
            "/does-not-exist",
            "/health/",
        ] {
            let (status, body) = call(addr, &format!("GET {path} HTTP/1.1"), "").await;
            assert_eq!(status, 404, "expected 404 for {path}");
            assert!(
                body.is_empty(),
                "expected empty 0-byte 404 body for {path}, got {} bytes: {body:?}",
                body.len()
            );
        }

        laravel_app.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn registered_laravel_routes_disable_default_timeout_and_match_path_guard() {
        let dir =
            std::env::temp_dir().join(format!("conn-http-routes-timeout-{}", auth::random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();

        let laravel_app = crate::laravel_app::boot_with_options(&dir, None, None)
            .await
            .unwrap();
        let routes = laravel_app.app().routes();
        let controller_routes: Vec<_> = routes
            .iter()
            .filter(|route| {
                route
                    .handler
                    .starts_with("conn_server::http::controllers::")
            })
            .collect();
        assert_eq!(
            controller_routes.len(),
            29,
            "expected all 29 migrated REST routes"
        );
        for route in controller_routes {
            assert!(
                route
                    .middleware
                    .iter()
                    .any(|mw| mw.ends_with("::Timeout") || mw == "Timeout"),
                "route {} {} must apply Timeout::none(), got middleware {:?}",
                route.methods.join("|"),
                route.uri,
                route.middleware
            );
            let sample_path = route
                .uri
                .replace("{use}", "rpc")
                .replace("{thread_id}", "thread-123");
            assert!(
                controllers::is_registered_path(&sample_path),
                "is_registered_path must accept registered route {} (sample {sample_path})",
                route.uri
            );
        }

        laravel_app.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
