//! Private PHP-to-Rust transport. TCP requests always retain their actual socket peer.
use std::fs::{File, OpenOptions};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::ExitCode;

use laravel::Application;
use laravel::axum::{
    self,
    extract::{ConnectInfo, Request, State, connect_info::Connected},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::Response,
};
use tokio::net::UnixListener;

/// Keep the lock for the listener's entire lifetime. After a crash the lock is released
/// by the kernel, allowing the next process to remove just its predecessor's socket.
pub(crate) fn bind_private(path: &Path) -> io::Result<(tokio::net::UnixListener, File)> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("missing socket directory"))?;
    if std::fs::metadata(dir)?.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other("Gateway socket needs a private directory"));
    }
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(lock_path)?;
    lock.try_lock().map_err(io::Error::other)?;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            // A listener from an older release may still be serving without a lock.
            match std::os::unix::net::UnixStream::connect(path) {
                Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(path)?
                }
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "Gateway socket is active",
                    ));
                }
                Err(err) => return Err(err),
            }
        }
        Ok(_) => return Err(io::Error::other("Gateway socket path holds another file")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => (),
        Err(err) => return Err(err),
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok((listener, lock))
}

#[derive(Clone, Copy)]
struct UnixPeer(Option<u32>);

impl Connected<axum::serve::IncomingStream<'_, UnixListener>> for UnixPeer {
    fn connect_info(stream: axum::serve::IncomingStream<'_, UnixListener>) -> Self {
        Self(
            stream
                .io()
                .peer_cred()
                .ok()
                .map(|credentials| credentials.uid()),
        )
    }
}

fn configured_uid(variable: &str) -> io::Result<Option<u32>> {
    match std::env::var(variable) {
        Ok(value) => value.parse().map(Some).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("invalid {variable}"))
        }),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
    }
}

fn listener_rpc(request: &Request) -> bool {
    use axum::http::Method;
    match *request.method() {
        Method::GET => matches!(
            request.uri().path(),
            "/engine/local-plans" | "/engine/signer-fingerprint"
        ),
        Method::POST => matches!(
            request.uri().path(),
            "/engine/bus" | "/engine/analytics-disable" | crate::credential_admission::PATH
        ),
        _ => false,
    }
}

fn allow_php_socket(path: &Path, uid: u32) -> io::Result<()> {
    for (file, access) in [(path, "rw"), (path.parent().unwrap(), "x")] {
        if !std::process::Command::new("/usr/bin/setfacl")
            .args(["-m", &format!("u:{uid}:{access}"), "--"])
            .arg(file)
            .status()?
            .success()
        {
            return Err(io::Error::other("could not grant PHP access to its socket"));
        }
    }
    Ok(())
}

fn notify_ready() -> io::Result<()> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};

    let Some(address) = std::env::var_os("NOTIFY_SOCKET") else {
        return Ok(());
    };
    let address = match address.as_bytes().strip_prefix(b"@") {
        Some(name) => SocketAddr::from_abstract_name(name)?,
        None => SocketAddr::from_pathname(address)?,
    };
    UnixDatagram::unbound()?.send_to_addr(b"READY=1", &address)?;
    Ok(())
}

pub fn serve(app: io::Result<Application>, path: &Path, forward_peer: bool) -> ExitCode {
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .and_then(|rt| {
            rt.block_on(async {
                let trusted_uid = configured_uid("ORBIT_RUST_PHP_UID")?.unwrap_or_else(crate::unix_descriptor::owner);
                let listener_uid = if forward_peer { None } else { configured_uid("ORBIT_RUST_LISTENER_UID")? };
                let app = app?;
                app.boot().await.map_err(io::Error::other)?;
                let (listener, _lock) = bind_private(path)?;
                if forward_peer && trusted_uid != crate::unix_descriptor::owner() {
                    allow_php_socket(path, trusted_uid)?;
                }
                // SQLite removes its WAL and SHM on last close. Keep the listener's bind mounts
                // attached to the live files for the lifetime of the managed worker.
                let _store = if listener_uid.is_some() {
                    Some(app.scope(async || {
                        crate::activity_http::gateway_db()?.typed::<laravel::db::sqlx::Sqlite>()?.acquire().await
                    }).await.map_err(io::Error::other)?)
                } else { None };
                let recovery = if forward_peer {
                    None
                } else {
                    Some(
                        app.scope(async || laravel::task::spawn(crate::engine::recover_worker_runs()))
                            .await,
                    )
                };
                if !forward_peer {
                    app.scope(async || laravel::task::spawn(crate::families::core_ops::vault_public::drain_copies()))
                        .await;
                }
                if !forward_peer && std::env::var_os("ORBIT_RUST_SWAMP_ENVIRONMENT").is_some() {
                    app.scope(async || laravel::task::spawn(async move {
                        let Ok(transport) = laravel::resolve::<orbit_gateway::swamp_vault::VaultTransport>().await else {
                            tracing::error!("The Swamp execution copy transport is unavailable");
                            return;
                        };
                        let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
                        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        loop {
                            tick.tick().await;
                            if crate::swamp_execution_copies::drain(&transport).await.is_err() {
                                tracing::error!("The Swamp execution copy handoff drain failed");
                            }
                        }
                    })).await;
                }
                if !forward_peer && crate::broadcast_stage::enabled() {
                    app.scope(async || laravel::task::spawn(crate::record_broadcast::drain()))
                        .await;
                }
                let mut router = app.clone().into_router();
                if forward_peer {
                    router = router
                        .layer(middleware::from_fn_with_state(app, public_body_limit))
                        .layer(middleware::from_fn(original_peer));
                }
                let router = router.layer(middleware::from_fn(
                    move |ConnectInfo(peer): ConnectInfo<UnixPeer>,
                          request: Request,
                          next: Next| async move {
                        if peer.0 != Some(trusted_uid)
                            && !(listener_uid.is_some() && peer.0 == listener_uid && listener_rpc(&request)) {
                            return Err(StatusCode::FORBIDDEN);
                        }
                        Ok(next.run(request).await)
                    },
                ));
                notify_ready()?;
                let server = axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<UnixPeer>(),
                );
                if let Some(recovery) = recovery {
                    tokio::select! {
                        result = server => result,
                        result = recovery => Err(io::Error::other(format!("engine recovery stopped: {result:?}"))),
                    }
                } else {
                    server.await
                }
            })
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("private Gateway listener: {error}");
            ExitCode::FAILURE
        }
    }
}

/// The relay supplies its FPM pool's post_max_size after checking the original request.
async fn public_body_limit(
    State(app): State<Application>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let limit = request
        .headers_mut()
        .remove("x-orbit-ingress-body-limit")
        .map(|value| value.to_str().ok()?.parse::<usize>().ok())
        .unwrap_or(Some(64 * 1024 * 1024))
        .ok_or(StatusCode::BAD_REQUEST)?;
    let limit = if limit == 0 { usize::MAX } else { limit };
    request
        .extensions_mut()
        .insert(laravel::http::middleware::LimitBody::bytes(limit));
    request
        .extensions_mut()
        .insert(laravel::http::middleware::LimitUploads::bytes(limit));

    let command = request.headers_mut().remove("x-orbit-ingress-command");
    let id = crate::activity_http::request_id(request.headers());
    let method = request.method().clone();
    let uri = request.uri().clone();
    let declared_size = request
        .headers()
        .get("content-length")
        .and_then(|length| length.to_str().ok()?.parse::<usize>().ok());
    if declared_size.is_none_or(|size| size <= limit) {
        let response = next.run(request).await;
        // A handler that has already finished its Activity returns its correlated response.
        if response.status() != StatusCode::PAYLOAD_TOO_LARGE
            || response.headers().contains_key("x-orbit-request-id")
        {
            return Ok(response);
        }
    }

    let answer = crate::public_http::payload_too_large();
    let Some(command) = command else {
        return Ok(crate::activity_http::respond(answer.0, &id, answer.1));
    };
    let command = command.to_str().map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(app
        .scope(async || {
            crate::public_http::CommandAudit::refuse_unparsed(
                command, &id, peer, &method, &uri, answer,
            )
            .await
        })
        .await)
}

/// Only the Unix listener can set this extension. PHP audits the request and fingerprints
/// its original bytes before forwarding the input parsed by the public Gateway.
#[derive(Clone)]
pub struct PhpIngress {
    pub fingerprint: Option<String>,
}

impl PhpIngress {
    fn from_headers(headers: &HeaderMap) -> Result<Self, StatusCode> {
        let fingerprint = headers
            .get("x-orbit-ingress-fingerprint")
            .map(|value| value.to_str())
            .transpose()
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        if fingerprint.is_some() != headers.contains_key("idempotency-key") {
            return Err(StatusCode::BAD_REQUEST);
        }
        if fingerprint
            .is_some_and(|hash| hash.len() != 64 || !hash.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        let fingerprint = fingerprint.map(str::to_owned);
        Ok(Self { fingerprint })
    }
}

async fn original_peer(mut request: Request, next: Next) -> Result<Response, StatusCode> {
    if request
        .headers()
        .get_all("x-orbit-ingress-peer")
        .iter()
        .count()
        != 1
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let ip: IpAddr = request
        .headers_mut()
        .remove("x-orbit-ingress-peer")
        .and_then(|value| value.to_str().ok()?.parse().ok())
        .ok_or(StatusCode::BAD_REQUEST)?;
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(ip, 0)));
    let path = request.uri().path();
    let public_write = request.method() == laravel::axum::http::Method::POST
        && [
            (
                "/api/v1/nodes/",
                &[
                    "firewall-rules/allow",
                    "firewall-rules/deny",
                    "firewall-rules/remove",
                    "executor/proof",
                    "ssh-access/converge",
                ][..],
            ),
            ("/api/v1/database-connections/", &["query", "import"][..]),
            (
                "/api/v1/projects/",
                &["maintenance/inspect", "maintenance/routine", "pr-merge"][..],
            ),
            ("/api/v1/fleet/nodes/", &["peer-dns"][..]),
        ]
        .iter()
        .any(|(prefix, actions)| {
            path.strip_prefix(prefix)
                .and_then(|path| path.split_once('/'))
                .is_some_and(|(_, action)| actions.contains(&action))
        });

    let public_tool = (request.method() == laravel::axum::http::Method::DELETE
        && path
            .strip_prefix("/api/v1/apt-repositories/")
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())))
        || (std::env::var_os("ORBIT_RUST_LISTEN_SOCKET").is_some()
            && public_tool_route(request.method(), path));
    let public_release = request.method() == laravel::axum::http::Method::POST
        && (path == "/api/v1/gateway/releases"
            || path
                .strip_prefix("/api/v1/gateway/releases/")
                .and_then(|path| path.strip_suffix("/rollback"))
                .is_some_and(|release| {
                    release.len() == 12
                        && release
                            .bytes()
                            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                }));
    let public_websocket = match *request.method() {
        laravel::axum::http::Method::POST => {
            let path = request.uri().path();
            matches!(path, "/api/v1/websocket-sync" | "/api/v1/websocket-apps")
                || path
                    .strip_prefix("/api/v1/websocket-apps/")
                    .and_then(|path| path.strip_suffix("/rotate"))
                    .is_some_and(|app| !app.is_empty() && !app.contains('/'))
        }
        laravel::axum::http::Method::DELETE => request
            .uri()
            .path()
            .strip_prefix("/api/v1/websocket-apps/")
            .is_some_and(|app| !app.is_empty() && !app.contains('/')),
        _ => false,
    };
    let public_database_user = std::env::var_os("ORBIT_RUST_LISTEN_SOCKET").is_some()
        && request.method() == axum::http::Method::POST
        && path
            .strip_prefix("/api/v1/database-connections/")
            .and_then(|path| path.split_once('/'))
            .is_some_and(|(connection, action)| !connection.is_empty() && action == "users");
    let public_database_server = std::env::var_os("ORBIT_RUST_LISTEN_SOCKET").is_some()
        && ((request.method() == axum::http::Method::POST && path == "/api/v1/database-servers")
            || (matches!(
                *request.method(),
                axum::http::Method::PATCH | axum::http::Method::DELETE
            ) && path
                .strip_prefix("/api/v1/database-servers/")
                .is_some_and(|slug| !slug.is_empty() && !slug.contains('/'))));
    let public_vault = std::env::var_os("ORBIT_RUST_LISTEN_SOCKET").is_some()
        && matches!(
            (request.method(), path),
            (
                &axum::http::Method::PUT | &axum::http::Method::DELETE,
                "/api/v1/vault"
            ) | (&axum::http::Method::POST, "/api/v1/vault/sync")
        );
    let public_database_connection = std::env::var_os("ORBIT_RUST_LISTEN_SOCKET").is_some()
        && public_database_connection_write(request.method(), path);
    let public_node_roles = std::env::var_os("ORBIT_RUST_LISTEN_SOCKET").is_some()
        && public_node_role_route(request.method(), path);
    let public_cluster_router = std::env::var_os("ORBIT_RUST_LISTEN_SOCKET").is_some()
        && public_cluster_router_route(request.method(), path);
    let public_fleet = std::env::var_os("ORBIT_RUST_LISTEN_SOCKET").is_some()
        && request.method() == axum::http::Method::POST
        && matches!(
            path,
            "/api/v1/fleet/rollout"
                | "/api/v1/fleet/reboot"
                | "/api/v1/fleet/cli/converge"
                | "/api/v1/fleet/conn-server/rollout"
        );
    let public_analytics_metrics = request.method() == laravel::axum::http::Method::POST
        && matches!(
            path,
            "/api/v1/metrics/credentials/reset" | "/api/v1/analytics/update"
        );
    let public_conn_held_session = matches!(
        *request.method(),
        laravel::axum::http::Method::GET | laravel::axum::http::Method::HEAD
    ) && request
        .uri()
        .path()
        .strip_prefix("/api/v1/conn/environments/")
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(environment, action)| !environment.is_empty() && action == "session");
    let public_conn_launch = request.method() == laravel::axum::http::Method::POST
        && (request.uri().path() == "/api/v1/conn/launches"
            || request
                .uri()
                .path()
                .strip_prefix("/api/v1/conn/launches/")
                .and_then(|path| path.split_once('/'))
                .is_some_and(|(operation, action)| {
                    !operation.is_empty() && matches!(action, "cancel" | "retry")
                }));
    let public_conn_cancel = request.method() == laravel::axum::http::Method::POST
        && request
            .uri()
            .path()
            .strip_prefix("/api/v1/conn/operations/")
            .and_then(|path| path.split_once('/'))
            .is_some_and(|(operation, action)| !operation.is_empty() && action == "cancel");
    let public_conn_provider = request.method() == laravel::axum::http::Method::POST
        && request
            .uri()
            .path()
            .strip_prefix("/api/v1/conn/environments/")
            .and_then(|path| path.split_once('/'))
            .is_some_and(|(environment, action)| {
                !environment.is_empty()
                    && matches!(
                        action,
                        "sessions/cleanup" | "pairings" | "pairings/revoke" | "renew"
                    )
            });
    let public_conn_instance_alias = request.method() == laravel::axum::http::Method::POST
        && (request
            .uri()
            .path()
            .strip_prefix("/api/v1/conn/projects/")
            .and_then(|path| path.split_once('/'))
            .is_some_and(|(project, action)| !project.is_empty() && action == "instances")
            || request
                .uri()
                .path()
                .strip_prefix("/api/v1/conn/instances/")
                .and_then(|path| path.split_once('/'))
                .is_some_and(|(instance, action)| !instance.is_empty() && action == "destroy"));
    if !public_write
        && !public_websocket
        && !public_analytics_metrics
        && !public_conn_held_session
        && !public_conn_cancel
        && !public_conn_launch
        && !public_conn_instance_alias
        && !public_conn_provider
        && !public_database_user
        && !public_database_server
        && !public_vault
        && !public_database_connection
        && !public_node_roles
        && !public_cluster_router
        && !public_fleet
        && !public_tool
        && !public_release
    {
        let ingress = PhpIngress::from_headers(request.headers())?;
        request.extensions_mut().insert(ingress);
    }
    // In the disposable workflow, attribute a completed request independently of PHP.
    let observed = std::env::var_os("SPIKE_TRACE_FAMILY_INGRESS").map(|_| {
        (
            request.method().to_string(),
            request.uri().path().to_owned(),
        )
    });
    let response = next.run(request).await;
    if let Some((method, path)) = observed {
        let row = serde_json::json!([method, path, ip, response.status().as_u16()]);
        eprintln!("family-ingress {row}");
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn private_socket_restarts_after_a_crash_without_replacing_a_live_worker_or_unrelated_file()
     {
        let dir = std::env::temp_dir().join(format!("orbit-worker-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("worker.sock");
        let live = bind_private(&path).unwrap();
        assert!(bind_private(&path).is_err());
        assert!(std::os::unix::net::UnixStream::connect(&path).is_ok());
        drop(live);
        assert!(path.exists());
        drop(bind_private(&path).unwrap());
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "keep").unwrap();
        assert!(bind_private(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn listener_may_read_the_workers_public_signer_fingerprint() {
        let request = Request::get("/engine/signer-fingerprint")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(listener_rpc(&request));
        let event = Request::post("/engine/event")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(!listener_rpc(&event));
    }

    #[test]
    fn only_a_keyed_private_handoff_supplies_the_public_requests_fingerprint() {
        let mut headers = HeaderMap::new();
        let digest = "bc".repeat(32);
        assert!(
            PhpIngress::from_headers(&headers)
                .unwrap()
                .fingerprint
                .is_none()
        );
        headers.insert("idempotency-key", "same-write".parse().unwrap());
        assert!(PhpIngress::from_headers(&headers).is_err());
        headers.insert("x-orbit-ingress-fingerprint", "invalid".parse().unwrap());
        assert!(PhpIngress::from_headers(&headers).is_err());
        headers.insert("x-orbit-ingress-fingerprint", digest.parse().unwrap());
        let ingress = PhpIngress::from_headers(&headers).unwrap();
        assert_eq!(ingress.fingerprint.as_deref(), Some(digest.as_str()));
        headers.remove("idempotency-key");
        assert!(PhpIngress::from_headers(&headers).is_err());
    }
}

fn public_database_connection_write(method: &axum::http::Method, path: &str) -> bool {
    use axum::http::Method;

    (*method == Method::POST && path == "/api/v1/database-connections")
        || (matches!(*method, Method::PATCH | Method::DELETE)
            && path
                .strip_prefix("/api/v1/database-connections/")
                .is_some_and(|slug| !slug.is_empty() && !slug.contains('/')))
}

fn public_node_role_route(method: &axum::http::Method, path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/v1/nodes/") else {
        return false;
    };
    let Some((node, tail)) = rest.split_once('/') else {
        return false;
    };
    if node.is_empty() || !node.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    match *method {
        axum::http::Method::POST => {
            tail == "roles"
                || tail
                    .strip_prefix("roles/")
                    .and_then(|s| s.strip_suffix("/relocate"))
                    .is_some_and(|role| !role.is_empty() && !role.contains('/'))
        }
        axum::http::Method::DELETE => tail
            .strip_prefix("roles/")
            .is_some_and(|role| !role.is_empty() && !role.contains('/')),
        _ => false,
    }
}

fn public_cluster_router_route(method: &axum::http::Method, path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/v1/clusters/") else {
        return false;
    };
    let Some((cluster, tail)) = rest.split_once('/') else {
        return false;
    };
    if cluster.is_empty() || !cluster.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match *method {
        axum::http::Method::PUT => tail
            .strip_prefix("router/")
            .is_some_and(|node| !node.is_empty() && node.bytes().all(|b| b.is_ascii_digit())),
        axum::http::Method::DELETE => tail == "router",
        _ => false,
    }
}

fn public_tool_route(method: &axum::http::Method, path: &str) -> bool {
    match *method {
        axum::http::Method::POST => {
            matches!(path, "/api/v1/apt-repositories" | "/api/v1/tools")
                || path
                    .strip_prefix("/api/v1/tools/")
                    .and_then(|rest| rest.strip_suffix("/update"))
                    .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
                || path
                    .strip_prefix("/api/v1/nodes/")
                    .and_then(|rest| rest.strip_suffix("/tools/converge"))
                    .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        }
        axum::http::Method::DELETE => path
            .strip_prefix("/api/v1/tools/")
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())),
        _ => false,
    }
}

#[cfg(test)]
mod database_connection_tests {
    use super::*;
    use axum::http::Method;

    #[test]
    fn public_database_writes_do_not_require_a_php_ingress_fingerprint() {
        let collection = "/api/v1/database-connections";
        let record = "/api/v1/database-connections/work";
        assert!(public_database_connection_write(&Method::POST, collection));
        assert!(public_database_connection_write(&Method::PATCH, record));
        assert!(public_database_connection_write(&Method::DELETE, record));
        assert!(!public_database_connection_write(&Method::GET, record));
        assert!(!public_database_connection_write(
            &Method::DELETE,
            "/api/v1/database-connections/work/users"
        ));
    }
}
