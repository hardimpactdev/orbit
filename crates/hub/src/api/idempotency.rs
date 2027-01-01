//! Shared `Idempotency-Key` replay for Operation starts and synchronous Cluster changes.
//!
//! Ported from the old Rust Hub's `src/public_http.rs` (`select_idempotency_key`,
//! `decode_unique_json`, `operation_fingerprint`, `operation_replay`) and
//! the old PHP Hub's `app/Domain/Operations/{OperationIdempotency,OperationRequestFingerprint}.php`:
//!
//! - Validates `Idempotency-Key` (exactly one header, 1 to 128 ASCII chars from `A-Za-z0-9._:-`)
//!   before target lookup or admission.
//! - Scopes keys per authenticated calling node (canonical WireGuard address and node creation time)
//!   and operation kind. WebSocket registry operations (`websocket.*`) also refuse reusing a key
//!   across different WebSocket kinds with `409 websocket.idempotency_conflict`.
//! - Fingerprints the canonicalized request (method, route pattern, sorted target params, sorted
//!   query params, canonicalized JSON body with duplicate top-level key rejection). Endpoints that
//!   accept secrets strip those paths from the plain fingerprint and store a full-body verifier
//!   encrypted with `APP_KEY`.
//! - Replays the stored Operation (`202 Accepted` with its current view) when the key and
//!   fingerprint match, and refuses with `409 operation.idempotency_conflict` when they differ.
//! - Serializes concurrent in-flight requests sharing the same `(caller, key)` so a racing retry
//!   replays the first admission instead of failing with a target conflict.
//! - Stores the key in the transaction that records the Operation (`idb::admitting`). A key that
//!   cannot be stored admits no Operation, and a Hub that stops after the admission still has
//!   the key, so a retry never starts a second Operation.
//! - Keyed Operations are never pruned, so stored keys never expire and survive Hub restarts.

use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use chrono::Utc;
use data_encoding::HEXLOWER;
use futures::StreamExt as _;
use laravel::http::Response;
use laravel::http::{IntoResponse as _, Next, Request, middleware};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{ApiError, ApiResult, accepted, constant_time_eq};
use crate::AppState;
use crate::api::databases::import::DUMP_MAX;
use crate::db::{self, idempotency as idb};
use crate::locks::{Claim, Key, ResourceKind};

/// The HTTP request header carrying an idempotency key.
pub const HEADER: &str = "idempotency-key";

/// Maximum buffered body size for non-streaming endpoints (matches the framework's 2 MiB limit).
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

const INVALID_KEY_MESSAGE: &str =
    "The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -.";
const CONFLICT_MESSAGE: &str =
    "This operation kind already has the Idempotency-Key with another target or input.";
const WEBSOCKET_CONFLICT_MESSAGE: &str =
    "This Idempotency-Key already belongs to another WebSocket registry change.";

/// How an endpoint selects its idempotency scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// One fixed Operation kind for the endpoint.
    Fixed(&'static str),
    /// One synchronous Cluster command and its success status.
    Cluster(&'static str, StatusCode),
    /// `POST /api/v1/database-connections/{}/query`: `write` truthy -> `database.write`; a read starts no Operation and
    /// takes no key.
    DatabaseQuery,
    /// `POST /api/v1/nodes/{}/firewall-rules`: `action == "deny"` -> `firewall.deny`, else `firewall.allow`.
    FirewallRule,
    /// A streaming upload whose handler replays by the upload's SHA-256 against what it stored
    /// (`annotation:screenshot:upload`): a valid key is accepted and never stored, and the body passes unbuffered.
    StoredDigest,
}

impl Scope {
    /// The command's replay scope, or None for a read-only request.
    fn resolve(self, parsed_body: Option<&Value>) -> Option<&'static str> {
        Some(match self {
            Self::Fixed(kind) | Self::Cluster(kind, _) => kind,
            Self::DatabaseQuery => {
                let write = parsed_body
                    .and_then(|v| v.as_object())
                    .and_then(|m| m.get("write"))
                    .is_some_and(|w| {
                        w.as_bool() == Some(true)
                            || w.as_i64() == Some(1)
                            || w.as_str() == Some("1")
                    });
                if !write {
                    return None;
                }
                "database.write"
            }
            Self::StoredDigest => return None,
            Self::FirewallRule => {
                let deny = parsed_body
                    .and_then(|v| v.as_object())
                    .and_then(|m| m.get("action"))
                    .and_then(Value::as_str)
                    == Some("deny");
                if deny {
                    "firewall.deny"
                } else {
                    "firewall.allow"
                }
            }
        })
    }
}

/// One HTTP endpoint covered by `Idempotency-Key` replay.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Endpoint {
    pub method: &'static str,
    /// Route URI with every path parameter normalized to `{}`.
    pub path: &'static str,
    pub scope: Scope,
    /// Dot-separated JSON paths stripped from the plain fingerprint and compared via an encrypted verifier.
    pub secret_inputs: &'static [&'static str],
    /// Streaming upload body hashed on the fly instead of buffered in memory (`database:import`).
    pub streaming: bool,
}

const fn endpoint(method: &'static str, path: &'static str, kind: &'static str) -> Endpoint {
    Endpoint {
        method,
        path,
        scope: Scope::Fixed(kind),
        secret_inputs: &[],
        streaming: false,
    }
}

const fn cluster_endpoint(
    method: &'static str,
    path: &'static str,
    kind: &'static str,
    status: StatusCode,
) -> Endpoint {
    Endpoint {
        scope: Scope::Cluster(kind, status),
        ..endpoint(method, path, kind)
    }
}

/// Cluster receipts commit with the corresponding record or Operation.
pub(crate) const CLUSTER_ENDPOINTS: &[Endpoint] = &[
    cluster_endpoint(
        "POST",
        "/api/v1/clusters",
        "cluster.create",
        StatusCode::CREATED,
    ),
    cluster_endpoint(
        "PATCH",
        "/api/v1/clusters/{}",
        "cluster.update",
        StatusCode::OK,
    ),
    cluster_endpoint(
        "DELETE",
        "/api/v1/clusters/{}",
        "cluster.destroy",
        StatusCode::OK,
    ),
    cluster_endpoint(
        "POST",
        "/api/v1/clusters/{}/activate",
        "cluster.activate",
        StatusCode::OK,
    ),
    cluster_endpoint(
        "POST",
        "/api/v1/clusters/{}/deactivate",
        "cluster.deactivate",
        StatusCode::OK,
    ),
    cluster_endpoint(
        "PUT",
        "/api/v1/clusters/{}/nodes/{}",
        "cluster.node_add",
        StatusCode::OK,
    ),
    cluster_endpoint(
        "DELETE",
        "/api/v1/clusters/{}/nodes/{}",
        "cluster.node_remove",
        StatusCode::OK,
    ),
    cluster_endpoint(
        "PUT",
        "/api/v1/clusters/{}/router/{}",
        "cluster.router_set",
        StatusCode::OK,
    ),
    cluster_endpoint(
        "DELETE",
        "/api/v1/clusters/{}/router",
        "cluster.router_unset",
        StatusCode::OK,
    ),
    cluster_endpoint(
        "PUT",
        "/api/v1/clusters/{}/mode",
        "cluster.mode_set",
        StatusCode::OK,
    ),
];

const fn secret_endpoint(
    method: &'static str,
    path: &'static str,
    kind: &'static str,
    secret_inputs: &'static [&'static str],
) -> Endpoint {
    Endpoint {
        method,
        path,
        scope: Scope::Fixed(kind),
        secret_inputs,
        streaming: false,
    }
}

/// Every Operation-starting endpoint under `/api/v1`. Verified against `docs/openapi.json` by test.
pub(crate) const ENDPOINTS: &[Endpoint] = &[
    endpoint("POST", "/api/v1/vpn/converge", crate::vpn::KIND),
    endpoint("POST", "/api/v1/tasks/{}/start", "tasks.provision"),
    endpoint("POST", "/api/v1/tasks/{}/turns", "tasks.turn"),
    endpoint("POST", "/api/v1/tasks/{}/finish", "tasks.finish"),
    endpoint("POST", "/api/v1/tasks/{}/cancel", "tasks.cancel"),
    endpoint("POST", "/api/v1/tasks/{}/complete", "tasks.complete"),
    endpoint(
        "POST",
        "/api/v1/tasks/{}/request-changes",
        "tasks.request_changes",
    ),
    endpoint(
        "POST",
        "/api/v1/tasks/{}/resolve-conflicts",
        "tasks.resolve_conflicts",
    ),
    endpoint("POST", "/api/v1/tasks/{}/wake", "tasks.wake"),
    endpoint("POST", "/api/v1/tasks/{}/step", "tasks.step"),
    endpoint("POST", "/api/v1/tasks/{}/park", "tasks.park"),
    endpoint("PUT", "/api/v1/ci/runners/{}", "ci.runners_reconcile"),
    endpoint("POST", "/api/v1/ci/scaleset/proof", "ci.scaleset_proof"),
    endpoint(
        "POST",
        "/api/v1/ci/scaleset/proof/cleanup",
        "ci.scaleset_proof_cleanup",
    ),
    endpoint(
        "POST",
        "/api/v1/ci/scaleset/macos-native",
        "ci.scaleset_macos_native",
    ),
    secret_endpoint(
        "PUT",
        "/api/v1/vault",
        "vault.setup",
        &[
            "url",
            "account",
            "client_id",
            "client_secret",
            "master_password",
            "collection_id",
        ],
    ),
    endpoint("POST", "/api/v1/vault/sync", "vault.sync"),
    endpoint("DELETE", "/api/v1/vault", "vault.teardown"),
    endpoint("POST", "/api/v1/analytics", "analytics.enable"),
    endpoint("DELETE", "/api/v1/analytics", "analytics.disable"),
    endpoint("POST", "/api/v1/analytics/update", "analytics.update"),
    endpoint("POST", "/api/v1/metrics", "metrics.enable"),
    endpoint("DELETE", "/api/v1/metrics", "metrics.disable"),
    endpoint(
        "PUT",
        "/api/v1/metrics/exporters/{}",
        "metrics.exporter_enable",
    ),
    endpoint(
        "DELETE",
        "/api/v1/metrics/exporters/{}",
        "metrics.exporter_disable",
    ),
    endpoint(
        "POST",
        "/api/v1/metrics/credentials/reset",
        "metrics.credentials_reset",
    ),
    endpoint("POST", "/api/v1/hub/releases", crate::hub_release::KIND),
    endpoint(
        "POST",
        "/api/v1/hub/releases/{}/rollback",
        crate::hub_release::KIND,
    ),
    // Nodes & roles & converge & Caddy & firewall
    endpoint("POST", "/api/v1/nodes", "node.add"),
    endpoint("DELETE", "/api/v1/nodes/{}", "node.remove"),
    endpoint("DELETE", "/api/v1/nodes/{}/agent", "node.agent_remove"),
    endpoint("POST", "/api/v1/nodes/{}/roles", "node.role_add"),
    endpoint("DELETE", "/api/v1/nodes/{}/roles/{}", "node.role_remove"),
    endpoint("POST", "/api/v1/nodes/{}/actions", "node.action"),
    endpoint(
        "POST",
        "/api/v1/nodes/{}/roles/{}/relocate",
        "node.role_relocate",
    ),
    endpoint("POST", "/api/v1/nodes/{}/converge", "node.converge"),
    endpoint("POST", "/api/v1/nodes/converge", "node.converge"),
    endpoint(
        "POST",
        "/api/v1/nodes/{}/maintenance/run",
        crate::node_maintenance::KIND,
    ),
    endpoint("POST", "/api/v1/nodes/{}/pools/expand", "node.pool_expand"),
    endpoint(
        "POST",
        "/api/v1/providers/check",
        crate::provider_check::KIND,
    ),
    Endpoint {
        method: "POST",
        path: "/api/v1/nodes/{}/firewall-rules",
        scope: Scope::FirewallRule,
        secret_inputs: &[],
        streaming: false,
    },
    endpoint(
        "DELETE",
        "/api/v1/nodes/{}/firewall-rules/{}",
        "firewall.remove",
    ),
    endpoint(
        "PUT",
        "/api/v1/nodes/{}/firewall-access",
        orbit_hub_core::operations::kinds::firewall::ACCESS,
    ),
    endpoint(
        "POST",
        "/api/v1/nodes/{}/ufw/retire",
        orbit_hub_core::operations::kinds::firewall::UFW_RETIRE,
    ),
    // Instances
    endpoint(
        "POST",
        "/api/v1/instances/{}/analytics",
        "instance_analytics.enable",
    ),
    endpoint(
        "DELETE",
        "/api/v1/instances/{}/analytics",
        "instance_analytics.disable",
    ),
    endpoint("POST", "/api/v1/instances", "instance.create"),
    endpoint("DELETE", "/api/v1/instances/{}", "instance.destroy"),
    endpoint("POST", "/api/v1/instances/{}/deploy", "instance.deploy"),
    endpoint("POST", "/api/v1/instances/{}/setup", "instance.setup"),
    secret_endpoint(
        "POST",
        "/api/v1/instances/{}/exec",
        orbit_proto::action::INSTANCE_EXEC,
        &["command"],
    ),
    endpoint(
        "POST",
        "/api/v1/instances/{}/mailpit/setup",
        orbit_proto::action::INSTANCE_MAILPIT_SETUP,
    ),
    endpoint("POST", "/api/v1/instances/{}/clone", "instance.clone"),
    endpoint("POST", "/api/v1/instances/{}/rollback", "instance.rollback"),
    endpoint("POST", "/api/v1/instances/{}/sleep", "instance.sleep"),
    endpoint("POST", "/api/v1/instances/{}/wake", "instance.wake"),
    endpoint(
        "POST",
        "/api/v1/instances/{}/replicas",
        orbit_proto::action::INSTANCE_REPLICA,
    ),
    endpoint("POST", "/api/v1/instances/{}/transfer", "instance.transfer"),
    endpoint("POST", "/api/v1/instances/{}/rename", "route.update"),
    endpoint(
        "PUT",
        "/api/v1/instances/{}/database-connections/{}",
        "instance.database_add",
    ),
    endpoint(
        "DELETE",
        "/api/v1/instances/{}/database-connections/{}",
        "instance.database_remove",
    ),
    endpoint(
        "DELETE",
        "/api/v1/instances/{}/node-service-targets/{}",
        crate::api::instances::node_services::DETACH,
    ),
    endpoint(
        "PUT",
        "/api/v1/instances/{}/websocket-apps/{}",
        "instance.websocket_add",
    ),
    endpoint(
        "DELETE",
        "/api/v1/instances/{}/websocket-apps/{}",
        "instance.websocket_remove",
    ),
    secret_endpoint(
        "PUT",
        "/api/v1/instances/{}/environment/{}",
        "instance.sync_environment",
        &["value"],
    ),
    endpoint(
        "POST",
        "/api/v1/instances/{}/environment/sync",
        "instance.sync_environment",
    ),
    // Routes
    endpoint("POST", "/api/v1/routes", "route.create"),
    endpoint("POST", "/api/v1/routes/converge", "route.caddy_converge"),
    endpoint("PATCH", "/api/v1/routes/{}", "route.update"),
    endpoint("DELETE", "/api/v1/routes/{}", "route.destroy"),
    endpoint("PUT", "/api/v1/routes/{}/target", "route.target_set"),
    endpoint("POST", "/api/v1/routes/{}/cache/purge", "route.cache_purge"),
    endpoint(
        "POST",
        "/api/v1/routes/{}/cache/token/rotate",
        "route.cache_token_rotate",
    ),
    endpoint(
        "PUT",
        "/api/v1/routes/{}/certificate",
        "route.certificate_set",
    ),
    // Databases
    endpoint("POST", "/api/v1/database-servers", "database_server.create"),
    endpoint(
        "DELETE",
        "/api/v1/database-servers/{}",
        "database_server.destroy",
    ),
    endpoint(
        "POST",
        "/api/v1/database-servers/{}/transfer",
        "database_server.transfer",
    ),
    endpoint(
        "POST",
        "/api/v1/database-servers/{}/restart",
        "database_server.restart",
    ),
    endpoint("POST", "/api/v1/database-connections", "database.create"),
    secret_endpoint(
        "POST",
        "/api/v1/database-connections/register",
        "database.register",
        &["password"],
    ),
    endpoint(
        "DELETE",
        "/api/v1/database-connections/{}",
        "database.destroy",
    ),
    endpoint(
        "DELETE",
        "/api/v1/database-connections/{}/test-pool/leases/{}",
        "database.test_pool_release",
    ),
    endpoint(
        "POST",
        "/api/v1/database-connections/{}/test-pool/cleanup",
        "database.test_pool_cleanup",
    ),
    secret_endpoint(
        "POST",
        "/api/v1/database-connections/{}/users",
        "database_user.create",
        &["password"],
    ),
    Endpoint {
        method: "POST",
        path: "/api/v1/database-connections/{}/query",
        scope: Scope::DatabaseQuery,
        secret_inputs: &["sql"],
        streaming: false,
    },
    Endpoint {
        method: "POST",
        path: "/api/v1/database-connections/{}/import",
        scope: Scope::Fixed("database.import"),
        secret_inputs: &[],
        streaming: true,
    },
    // Annotations
    Endpoint {
        method: "PUT",
        path: "/api/v1/annotations/{}/screenshot",
        scope: Scope::StoredDigest,
        secret_inputs: &[],
        streaming: true,
    },
    // Projects
    endpoint("POST", "/api/v1/projects/{}/source", "project.detect"),
    // WebSocket apps
    endpoint("POST", "/api/v1/websocket-apps", "websocket.app_create"),
    endpoint(
        "DELETE",
        "/api/v1/websocket-apps/{}",
        "websocket.app_destroy",
    ),
    endpoint(
        "POST",
        "/api/v1/websocket-apps/{}/rotate",
        "websocket.app_rotate",
    ),
    endpoint("POST", "/api/v1/websocket-sync", "websocket.sync"),
    // Processes
    secret_endpoint(
        "POST",
        "/api/v1/processes",
        "process.create",
        &["environment", "command", "health_check.command"],
    ),
    secret_endpoint(
        "PATCH",
        "/api/v1/processes/{}",
        "process.update",
        &["environment", "command", "health_check.command"],
    ),
    endpoint("DELETE", "/api/v1/processes/{}", "process.destroy"),
    endpoint("POST", "/api/v1/processes/{}/start", "process.start"),
    endpoint("POST", "/api/v1/processes/{}/stop", "process.stop"),
    endpoint("POST", "/api/v1/processes/{}/restart", "process.restart"),
    // Schedules
    secret_endpoint("POST", "/api/v1/schedules", "schedule.create", &["command"]),
    endpoint("DELETE", "/api/v1/schedules/{}", "schedule.destroy"),
    endpoint("POST", "/api/v1/schedules/{}/enable", "schedule.enable"),
    endpoint("POST", "/api/v1/schedules/{}/disable", "schedule.disable"),
    endpoint("POST", "/api/v1/schedules/{}/run", "schedule.run"),
    // Tools & APT repositories
    endpoint("POST", "/api/v1/tools", "tool.install"),
    endpoint("POST", "/api/v1/tools/{}/update", "tool.update"),
    endpoint("DELETE", "/api/v1/tools/{}", "tool.remove"),
    endpoint("POST", "/api/v1/nodes/{}/tools/converge", "tool.converge"),
    secret_endpoint(
        "POST",
        "/api/v1/apt-repositories",
        "tool.apt_repository_add",
        &["definition.auth"],
    ),
    endpoint(
        "DELETE",
        "/api/v1/apt-repositories/{}",
        "tool.apt_repository_remove",
    ),
];

/// `/api/v1/nodes/{node}` -> `/api/v1/nodes/{}`.
pub(crate) fn normalize(uri: &str) -> String {
    uri.split('/')
        .map(|s| {
            if s.starts_with('{') && s.ends_with('}') {
                "{}"
            } else {
                s
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn find_endpoint(method: &str, uri: &str) -> Option<&'static Endpoint> {
    let path = normalize(uri);
    ENDPOINTS
        .iter()
        .chain(CLUSTER_ENDPOINTS)
        .find(|e| e.method == method && e.path == path)
}

/// Validates `Idempotency-Key` header values (ported from Orbit's `select_idempotency_key`).
pub(crate) fn select_idempotency_key<'a>(
    mut values: impl Iterator<Item = &'a str>,
) -> ApiResult<Option<&'a str>> {
    let Some(key) = values.next() else {
        return Ok(None);
    };
    if values.next().is_none() && idb::is_valid_key(key) {
        return Ok(Some(key));
    }
    Err(ApiError::validation("Idempotency-Key", INVALID_KEY_MESSAGE))
}

fn header_key(headers: &HeaderMap) -> ApiResult<Option<&str>> {
    select_idempotency_key(
        headers
            .get_all(HEADER)
            .iter()
            .map(|value| value.to_str().unwrap_or_default()),
    )
}

/// SHA-256 hex digest of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    HEXLOWER.encode(&Sha256::digest(bytes))
}

/// Decodes JSON while rejecting duplicate top-level keys (ported from Orbit's `decode_unique_json`).
pub use orbit_hub_core::api::decode_unique_json;

/// Recursively sorts JSON object keys for canonical serialization.
fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), canonical(&map[k])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

/// Removes a dot-separated field path from a JSON object (ported from `OperationRequestFingerprint`).
fn strip_secret_path(value: &mut Value, path: &str) {
    let mut keys = path.split('.').peekable();
    let mut current = value;
    while let Some(key) = keys.next() {
        let Value::Object(map) = current else {
            return;
        };
        if keys.peek().is_none() {
            map.remove(key);
            return;
        }
        let Some(next) = map.get_mut(key) else {
            return;
        };
        current = next;
    }
}

fn sorted_query(query: Option<&str>) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = query
        .unwrap_or_default()
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (k.to_owned(), v.to_owned())
        })
        .collect();
    pairs.sort();
    pairs
}

#[derive(Serialize)]
struct FingerprintPayload<'a> {
    method: &'a str,
    route: &'a str,
    target: &'a BTreeMap<String, String>,
    query: &'a [(String, String)],
    input: &'a str,
}

fn compute_digest(
    method: &str,
    route: &str,
    target: &BTreeMap<String, String>,
    query: &[(String, String)],
    input: &str,
) -> String {
    let payload = FingerprintPayload {
        method,
        route,
        target,
        query,
        input,
    };
    let encoded = serde_json::to_vec(&payload).expect("fingerprint payload serializes");
    sha256_hex(&encoded)
}

/// Computes `(public_fingerprint, optional_secret_verifier)` for a buffered request body.
pub(crate) fn request_fingerprints(
    endpoint: &Endpoint,
    target: &BTreeMap<String, String>,
    query: &[(String, String)],
    bytes: &[u8],
    parsed: Option<&Value>,
) -> (String, Option<String>) {
    let has_secrets = !endpoint.secret_inputs.is_empty();
    let empty = bytes.iter().all(u8::is_ascii_whitespace);

    let public_input = if empty {
        String::new()
    } else if let Some(value) = parsed {
        if has_secrets {
            let mut redacted = value.clone();
            for path in endpoint.secret_inputs {
                strip_secret_path(&mut redacted, path);
            }
            serde_json::to_string(&canonical(&redacted)).expect("JSON value serializes")
        } else {
            serde_json::to_string(&canonical(value)).expect("JSON value serializes")
        }
    } else if has_secrets {
        // Never hash unparsed bytes that may carry secrets into the plain fingerprint column.
        "invalid-json".to_owned()
    } else {
        format!("invalid-json:{}", sha256_hex(bytes))
    };

    let public = compute_digest(endpoint.method, endpoint.path, target, query, &public_input);

    let verifier = if has_secrets {
        let full_input = if empty {
            String::new()
        } else if let Some(value) = parsed {
            serde_json::to_string(&canonical(value)).expect("JSON value serializes")
        } else {
            format!("invalid-json:{}", sha256_hex(bytes))
        };
        Some(compute_digest(
            endpoint.method,
            endpoint.path,
            target,
            query,
            &full_input,
        ))
    } else {
        None
    };

    (public, verifier)
}

fn stream_fingerprint(
    endpoint: &Endpoint,
    target: &BTreeMap<String, String>,
    query: &[(String, String)],
    body_sha256: &str,
) -> String {
    let input = format!("stream:{body_sha256}");
    compute_digest(endpoint.method, endpoint.path, target, query, &input)
}

/// Holds `(caller, key)` while one request with it is admitted: a concurrent request with the same key waits on the lock
/// map until the first is recorded, then replays or refuses it. `None` in a tool run of the Hub, which has no state
/// and serves no request.
async fn acquire_key(caller: &str, key: &str) -> Option<Claim> {
    let state = laravel::container::resolve::<AppState>().await.ok()?;
    // A NUL never appears in a header value, so it separates caller from key.
    let lock = Key::new(ResourceKind::IdempotencyKey, format!("{caller}\0{key}"));
    state.locks.claim([lock], None).await.ok()
}

fn conflict_error() -> ApiError {
    ApiError::conflict("operation.idempotency_conflict", CONFLICT_MESSAGE)
}

fn websocket_conflict_error() -> ApiError {
    ApiError::conflict("websocket.idempotency_conflict", WEBSOCKET_CONFLICT_MESSAGE)
}

fn matches_record(record: &idb::Record, fingerprint: &str, secret_verifier: Option<&str>) -> bool {
    if record.fingerprint != fingerprint {
        return false;
    }
    match (&record.secret_verifier, secret_verifier) {
        (Some(saved), Some(given)) => constant_time_eq(saved.as_str().as_bytes(), given.as_bytes()),
        (None, None) => true,
        _ => false,
    }
}

async fn replay_operation(id: Uuid) -> ApiResult<axum::response::Response> {
    let op = db::get_operation(id).await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "stored idempotency operation is missing",
        )
    })?;
    Ok(accepted(op))
}

async fn hash_stream_body(body: Body) -> ApiResult<String> {
    let mut stream = body.into_data_stream();
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "database.import_upload_failed",
                "the dump upload ended before the body was complete",
            )
        })?;
        total = total.saturating_add(chunk.len() as u64);
        if total > DUMP_MAX {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "database.import_too_large",
                format!("a dump holds 1 to {DUMP_MAX} bytes"),
            ));
        }
        hasher.update(&chunk);
    }
    Ok(HEXLOWER.encode(&hasher.finalize()))
}

#[middleware]
pub async fn handle(request: Request, next: Next) -> laravel::http::Response {
    let Some(route) = request
        .current_route()
        .map(|r| (r.uri().to_owned(), r.params().to_vec()))
    else {
        return next.run(request).await;
    };
    let mut http = request.into_http();
    let Some(endpoint) = find_endpoint(http.method().as_str(), &route.0) else {
        return next.run(Request::from_http(http)).await;
    };

    // A replay can return without dispatching to the extension's route middleware.
    if http.headers().contains_key(HEADER)
        && let Some(extension) =
            super::operation(http.method(), &route.0).and_then(|op| op.extension)
    {
        match db::extensions::is_enabled(extension).await {
            Ok(true) => {}
            Ok(false) => return super::extensions::disabled(extension).into_response(),
            Err(error) => return ApiError::from(error).into_response(),
        }
    }

    let key = match header_key(http.headers()) {
        Ok(Some(key)) => key.to_owned(),
        Ok(None) => return next.run(Request::from_http(http)).await,
        Err(err) => return err.into_response(),
    };

    let Some(caller) = http.extensions().get::<crate::access::Caller>() else {
        return ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
        )
        .into_response();
    };
    let caller = caller.idempotency_scope.clone();
    let target: BTreeMap<String, String> = route.1.into_iter().collect();
    let query = sorted_query(http.uri().query());

    if endpoint.streaming {
        return handle_streaming(endpoint, http, next, caller, key, target, query).await;
    }

    let body = std::mem::take(http.body_mut());
    let bytes = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "request body exceeds limit",
            )
            .into_response();
        }
    };
    *http.body_mut() = Body::from(bytes.clone());

    let parsed = if bytes.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        decode_unique_json(&bytes)
    };
    // A body that repeats a top-level key has no one meaning: the fingerprint and the handler could read different
    // values. Refuse it before any lookup, so the handler never runs it unguarded.
    if parsed.is_none()
        && serde_json::from_slice::<Value>(&bytes).is_ok_and(|value| value.is_object())
    {
        return ApiError::validation("body", "The JSON body repeats a top-level key.")
            .into_response();
    }
    let Some(scope) = endpoint.scope.resolve(parsed.as_ref()) else {
        return next.run(Request::from_http(http)).await;
    };
    let (fingerprint, secret_verifier) =
        request_fingerprints(endpoint, &target, &query, &bytes, parsed.as_ref());

    let _guard = acquire_key(&caller, &key).await;

    if let Scope::Cluster(_, status) = endpoint.scope {
        let receipt = idb::ClusterKey {
            caller,
            scope,
            key,
            fingerprint,
        };
        match receipt.find().await {
            Ok(Some((saved, response))) if saved == receipt.fingerprint => {
                if let Some(id) =
                    super::accepted_operation_id(&response).and_then(|id| id.parse().ok())
                {
                    return match replay_operation(id).await {
                        Ok(response) => laravel::http::Response::from_http(response),
                        Err(err) => err.into_response(),
                    };
                }
                return (status, axum::Json(response)).into_response();
            }
            Ok(Some(_)) => {
                return ApiError::conflict(
                    "cluster.idempotency_conflict",
                    "This Cluster command already has the Idempotency-Key with another target or input.",
                )
                .into_response();
            }
            Ok(None) => {
                http.extensions_mut().insert(receipt);
                return next.run(Request::from_http(http)).await;
            }
            Err(err) => return ApiError::from(err).into_response(),
        }
    }

    match idb::find(&caller, scope, &key).await {
        Ok(Some(existing)) => {
            if matches_record(&existing, &fingerprint, secret_verifier.as_deref()) {
                let replay = if scope == crate::hub_release::KIND {
                    let request_id = http
                        .extensions()
                        .get::<super::audit::RequestId>()
                        .expect("audit middleware assigned the request ID");
                    super::hub_releases::replay(existing.operation_id, request_id).await
                } else {
                    replay_operation(existing.operation_id).await
                };
                return match replay {
                    Ok(res) => laravel::http::Response::from_http(res),
                    Err(err) => err.into_response(),
                };
            }
            return conflict_error().into_response();
        }
        Ok(None) => {
            if scope.starts_with("websocket.") {
                match idb::has_other_websocket_key(&caller, &key, scope).await {
                    Ok(true) => return websocket_conflict_error().into_response(),
                    Ok(false) => {}
                    Err(err) => return ApiError::from(err).into_response(),
                }
            }
        }
        Err(err) => return ApiError::from(err).into_response(),
    }

    let receipt = Receipt {
        caller,
        scope,
        key,
        secret_verifier,
    };
    let known = fingerprint.clone();
    let fingerprint_of = move |_: &Value| Some(known.clone());
    receipt
        .admit(next, http, fingerprint_of, move |body| {
            super::accepted_operation_id(body)
                .and_then(|id| id.parse().ok())
                .map(|id| (id, fingerprint))
        })
        .await
}

/// A keyed request's receipt, before its handler ran.
struct Receipt {
    caller: String,
    scope: &'static str,
    key: String,
    secret_verifier: Option<String>,
}

impl Receipt {
    /// Runs the handler and stores the receipt with the Operation it records, in one transaction
    /// (`idb::admitting`). `fingerprint_of` gives the request's fingerprint from that Operation's
    /// input. `answered` reads the Operation and the fingerprint from a `202` answer: a handler
    /// that answers with an Operation it did not record in this task gets its receipt here.
    async fn admit(
        self,
        next: Next,
        http: axum::http::Request<Body>,
        fingerprint_of: impl Fn(&Value) -> Option<String> + Send + Sync + 'static,
        answered: impl FnOnce(&Value) -> Option<(Uuid, String)>,
    ) -> Response {
        // Encrypted before the handler runs: a verifier that cannot be stored admits nothing.
        let verifier = match &self.secret_verifier {
            Some(verifier) => match db::encrypt(verifier.clone()).await {
                Ok(verifier) => Some(verifier),
                Err(err) => return ApiError::from(err).into_response(),
            },
            None => None,
        };
        let pending = idb::Pending {
            caller: self.caller.clone(),
            scope: self.scope,
            key: self.key.clone(),
            fingerprint: Box::new(fingerprint_of),
            secret_verifier: verifier,
        };
        let (response, admitted) =
            idb::admitting(pending, next.run(Request::from_http(http))).await;
        let response = response.into_http();
        if response.status() != StatusCode::ACCEPTED {
            return Response::from_http(response);
        }
        let (parts, stream) = response.into_parts();
        let bytes = axum::body::to_bytes(stream, usize::MAX)
            .await
            .unwrap_or_default();
        if let Ok(body) = serde_json::from_slice::<Value>(&bytes)
            && let Some((operation_id, fingerprint)) = answered(&body)
            && admitted != Some(operation_id)
        {
            let record = idb::NewRecord {
                caller: &self.caller,
                scope: self.scope,
                key: &self.key,
                fingerprint: &fingerprint,
                secret_verifier: self.secret_verifier.as_deref(),
                operation_id,
            };
            if let Err(err) = idb::store(&record, Utc::now()).await {
                tracing::error!(%err, scope = self.scope, %operation_id, "store idempotency key");
                return unrecorded(operation_id).into_response();
            }
        }
        Response::from_http(axum::http::Response::from_parts(parts, Body::from(bytes)))
    }
}

/// The answer when an Operation started and its key was not stored: the caller must not take the
/// key as stored and send the request again.
fn unrecorded(operation_id: Uuid) -> ApiError {
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        format!(
            "Operation {operation_id} started, but its Idempotency-Key was not stored. \
             Read the Operation; do not send the request again."
        ),
    )
}

async fn handle_streaming(
    endpoint: &'static Endpoint,
    mut http: axum::http::Request<Body>,
    next: Next,
    caller: String,
    key: String,
    target: BTreeMap<String, String>,
    query: Vec<(String, String)>,
) -> laravel::http::Response {
    let Some(scope) = endpoint.scope.resolve(None) else {
        return next.run(Request::from_http(http)).await;
    };
    let _guard = acquire_key(&caller, &key).await;

    match idb::find(&caller, scope, &key).await {
        Ok(Some(existing)) => {
            let body = std::mem::take(http.body_mut());
            let body_sha256 = match hash_stream_body(body).await {
                Ok(hash) => hash,
                Err(err) => return err.into_response(),
            };
            let fp = stream_fingerprint(endpoint, &target, &query, &body_sha256);
            if matches_record(&existing, &fp, None) {
                return match replay_operation(existing.operation_id).await {
                    Ok(res) => laravel::http::Response::from_http(res),
                    Err(err) => err.into_response(),
                };
            }
            return conflict_error().into_response();
        }
        Ok(None) => {}
        Err(err) => return ApiError::from(err).into_response(),
    }

    // The upload is hashed while the handler reads it: the Operation's input holds the hash.
    let fingerprint = move |input: &Value| {
        let dump_sha256 = input["dump"]["sha256"].as_str()?;
        Some(stream_fingerprint(endpoint, &target, &query, dump_sha256))
    };
    let receipt = Receipt {
        caller,
        scope,
        key,
        secret_verifier: None,
    };
    let fingerprint_of = fingerprint.clone();
    receipt
        .admit(next, http, fingerprint_of, move |body| {
            let id = body["data"]["id"].as_str()?.parse().ok()?;
            Some((id, fingerprint(&body["data"]["input"])?))
        })
        .await
}
