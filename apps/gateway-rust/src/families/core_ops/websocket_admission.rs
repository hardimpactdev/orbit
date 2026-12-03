//! Registry admission from the ordinary authenticated PHP Gateway over its private socket.
use laravel::axum::extract::rejection::JsonRejection;
use std::net::SocketAddr;

use laravel::axum::body::Bytes;
use laravel::axum::extract::{ConnectInfo, Extension, Path};
use laravel::axum::http::{HeaderMap, Method, StatusCode, Uri};
use laravel::axum::response::{IntoResponse, Response};
use laravel::db::AnyTransaction;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::activity_http::{
    Answer, active_peer, error, gateway_access, gateway_db, request_id, respond,
};
use crate::firewall_ingress::PhpIngress;
use crate::public_http::{CommandAudit, PublicInput};
use crate::{firewall, firewall_notices};

const VERSION_DEPRECATED: &str = "operation.version_deprecated";

#[derive(Clone, Copy)]
enum Change<'a> {
    Sync,
    Destroy(&'a str),
    Create(&'a str, Option<&'a PreparedApp>),
    Rotate(&'a str, Option<&'a str>),
}

impl<'a> Change<'a> {
    fn kind(self) -> &'static str {
        match self {
            Self::Sync => "websocket.sync",
            Self::Destroy(_) => "websocket.app_destroy",
            Self::Create(..) => "websocket.app_create",
            Self::Rotate(..) => "websocket.app_rotate",
        }
    }

    fn registry_kind(self) -> &'static str {
        match self {
            Self::Sync => "sync",
            Self::Destroy(_) => "destroy",
            Self::Create(..) => "create",
            Self::Rotate(..) => "rotate",
        }
    }

    fn name(self) -> Option<&'a str> {
        match self {
            Self::Sync => None,
            Self::Destroy(name) | Self::Create(name, _) | Self::Rotate(name, _) => Some(name),
        }
    }

    fn target_type(self) -> &'static str {
        match self {
            Self::Sync => "websocket_sync",
            Self::Destroy(_) | Self::Create(..) | Self::Rotate(..) => "websocket_revision",
        }
    }

    fn matches(self, receipt: &RegistryReceipt) -> bool {
        receipt.kind == self.registry_kind() && receipt.app_name.as_deref() == self.name()
    }

    fn carries_ciphertext(self) -> bool {
        matches!(self, Self::Create(..) | Self::Rotate(..))
    }
}

#[derive(Deserialize)]
pub(crate) struct Request {
    actor_node_id: i64,
    registry_key: String,
    operation_version: i64,
    version_deprecated: bool,
}

#[derive(Deserialize)]
pub(crate) struct CreateRequest {
    #[serde(flatten)]
    admission: Request,
    name: String,
    prepared_app: Option<PreparedApp>,
}

#[derive(Deserialize)]
pub(crate) struct RotateRequest {
    #[serde(flatten)]
    admission: Request,
    secret_ciphertext: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreparedApp {
    app_id: String,
    key: String,
    secret_ciphertext: String,
}

#[derive(laravel::db::FromRow)]
struct RegistryVersion {
    epoch: String,
    revision: i64,
}

#[derive(laravel::db::FromRow)]
struct RegistryReceipt {
    id: String,
    kind: String,
    app_name: Option<String>,
    epoch: String,
    revision: i64,
    credential_generation: Option<i64>,
    result: String,
}

impl RegistryReceipt {
    fn input(&self, actor_node_id: i64, app: Value) -> Value {
        json!({
            "registry_operation_id": self.id, "epoch": self.epoch, "revision": self.revision,
            "app": app, "caller_node_id": actor_node_id,
        })
    }

    fn app_result(&self, name: &str, change: Change<'_>) -> laravel::Result<Value> {
        let result: Value = serde_json::from_str(&self.result).map_err(|_| inconsistent())?;
        let rotating = matches!(change, Change::Rotate(..));
        let fields = if rotating { 6 } else { 5 };
        let valid = result.as_object().is_some_and(|app| {
            app.len() == fields
                && app
                    .get("id")
                    .and_then(Value::as_i64)
                    .is_some_and(|id| id > 0)
                && app.get("name").and_then(Value::as_str) == Some(name)
                && ["app_id", "key"].into_iter().all(|field| {
                    app.get(field)
                        .and_then(Value::as_str)
                        .is_some_and(|v| !v.is_empty())
                })
                && app
                    .get("instance_ids")
                    .and_then(Value::as_array)
                    .is_some_and(|ids| {
                        if matches!(change, Change::Destroy(_)) {
                            ids.is_empty()
                        } else {
                            ids.iter().all(|id| id.as_i64().is_some_and(|id| id > 0))
                        }
                    })
                && (!rotating || valid_rollout(&result))
        });
        let valid_generation = if rotating {
            self.credential_generation
                .is_some_and(|generation| generation >= 2)
        } else {
            self.credential_generation.is_none()
        };
        if !valid
            || !valid_generation
            || self.revision < 1
            || uuid::Uuid::parse_str(&self.id).is_err()
            || uuid::Uuid::parse_str(&self.epoch).is_err()
        {
            return Err(inconsistent());
        }
        Ok(result)
    }
}

fn valid_rollout(result: &Value) -> bool {
    result["instance_rollout"]
        .as_object()
        .is_some_and(|rollout| rollout.len() == 4)
        && result["instance_rollout"]["state"] == "configuration_stored"
        && result["instance_rollout"]["instance_ids"] == result["instance_ids"]
        && result["instance_rollout"]["requires_env_sync"] == true
        && result["instance_rollout"]["requires_reload"] == true
}

#[derive(laravel::db::FromRow)]
struct App {
    id: i64,
    name: String,
    app_id: String,
    key: String,
}

enum RegistryIntent {
    Recorded(RegistryReceipt),
    Issued(RegistryReceipt),
    Observe(RegistryVersion),
    Remove(App),
}

#[derive(laravel::db::FromRow)]
struct OperationKey {
    id: i64,
    fingerprint: Option<String>,
}

type Refusal = (StatusCode, &'static str);
const NOT_FOUND: Refusal = (StatusCode::NOT_FOUND, "http.404");
const RESERVED: Refusal = (StatusCode::CONFLICT, "websocket.app_reserved");
const IN_USE: Refusal = (StatusCode::CONFLICT, "websocket.app_in_use");
const ATTACHMENTS_CHANGED: Refusal = (StatusCode::CONFLICT, "websocket.attachments_changed");
const KEY_CONFLICT: Refusal = (StatusCode::CONFLICT, "operation.idempotency_conflict");
const REGISTRY_KEY_CONFLICT: Refusal = (StatusCode::CONFLICT, "websocket.idempotency_conflict");
const NAME_INVALID: Refusal = (StatusCode::UNPROCESSABLE_ENTITY, "validation.failed");
const APP_LIMIT: Refusal = (StatusCode::CONFLICT, "websocket.app_limit");

pub(crate) async fn create(
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    body: Result<laravel::axum::Json<CreateRequest>, JsonRejection>,
) -> Response {
    // Axum's rejection can describe values in the private body. Return a fixed error.
    let Ok(laravel::axum::Json(request)) = body else {
        return respond(
            StatusCode::BAD_REQUEST,
            &request_id(&headers),
            json!({"error": {"code": "gateway.unhandled"}}),
        );
    };
    respond_to_admission(
        Change::Create(&request.name, request.prepared_app.as_ref()),
        &request.admission,
        &headers,
        ingress.fingerprint.as_deref(),
    )
    .await
}

pub(crate) async fn rotate(
    Extension(ingress): Extension<PhpIngress>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Result<laravel::axum::Json<RotateRequest>, JsonRejection>,
) -> Response {
    let Ok(laravel::axum::Json(request)) = body else {
        return respond(
            StatusCode::BAD_REQUEST,
            &request_id(&headers),
            json!({"error": {"code": "gateway.unhandled"}}),
        );
    };
    respond_to_admission(
        Change::Rotate(&name, request.secret_ciphertext.as_deref()),
        &request.admission,
        &headers,
        ingress.fingerprint.as_deref(),
    )
    .await
}

pub(crate) async fn public_sync(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    public_http(None, peer, uri, headers, body).await
}

pub(crate) async fn public_destroy(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(name): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    public_http(Some(name), peer, uri, headers, body).await
}

async fn public_http(
    name: Option<String>,
    peer: SocketAddr,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    laravel::task::spawn(async move {
        let request_id = request_id(&headers);
        let input = PublicInput::from_http(&headers, &uri, body);
        let (change, command, method) = match &name {
            Some(name) => (
                Change::Destroy(name),
                "websocket:app:destroy",
                Method::DELETE,
            ),
            None => (Change::Sync, "websocket:sync", Method::POST),
        };
        let audit =
            CommandAudit::start(command, &request_id, peer, &method, &uri, &input.fields).await;
        let (status, body, _) = match audit.as_ref() {
            Ok(_) => public_admit(change, command, peer, &headers, &input.bytes)
                .await
                .unwrap_or_else(|_| {
                    public_error(StatusCode::INTERNAL_SERVER_ERROR, "gateway.unhandled")
                }),
            Err(_) => public_error(StatusCode::INTERNAL_SERVER_ERROR, "gateway.unhandled"),
        };
        if let Ok(audit) = audit
            && let Err(error) = audit.finish(None, status.as_u16(), &body).await
        {
            tracing::error!(%error, "Activity completion failed");
        }
        let mut body = body;
        if status.is_success() {
            body["meta"] = json!({"request_id": request_id});
        }
        respond(status, &request_id, body)
    })
    .await
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn public_admit(
    change: Change<'_>,
    command: &str,
    peer: SocketAddr,
    headers: &HeaderMap,
    content: &[u8],
) -> laravel::Result<Answer> {
    let actor = match active_peer(peer).await? {
        Ok(actor) => actor,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = gateway_access(&actor).await? {
        return Ok(answer);
    }
    let mut keys = headers.get_all("idempotency-key").iter();
    let (registry_key, fingerprint) = if let Some(key) = keys.next() {
        let key = key.to_str().unwrap_or_default();
        if keys.next().is_some()
            || !(1..=128).contains(&key.len())
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
        {
            return Ok(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
                "The request data is invalid.",
                json!({"Idempotency-Key": ["The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -."]}),
            ));
        }
        use sha2::Digest as _;
        let target = change
            .name()
            .map_or_else(|| json!([]), |name| json!({"websocket_app": name}));
        let identity = format!(
            r#"{{"caller_node_id":{},"command":{},"target":{},"input":{}}}"#,
            actor.id,
            crate::php_json::encode(&json!(command)),
            crate::php_json::encode(&target),
            crate::php_json::encode(&json!(crate::public_http::fingerprint_input(content))),
        );
        (
            key.to_owned(),
            Some(hex::encode(sha2::Sha256::digest(identity))),
        )
    } else {
        (uuid::Uuid::new_v4().to_string(), None)
    };
    let request = Request {
        actor_node_id: actor.id,
        registry_key,
        operation_version: 1,
        version_deprecated: false,
    };
    Ok(
        match admit(change, &request, fingerprint.as_deref()).await? {
            Ok(data) => (StatusCode::ACCEPTED, json!({"data": data}), None),
            Err((status, code)) => public_error(status, code),
        },
    )
}

fn public_error(status: StatusCode, code: &'static str) -> Answer {
    let message = match code {
        "http.404" => "Resource not found.",
        "websocket.app_reserved" => "The gateway app is reserved.",
        "websocket.app_in_use" => "Remove the app from each Instance first.",
        "websocket.gateway_missing" => "A registry change requires an active Gateway Node.",
        "websocket.idempotency_conflict" => "This operation key belongs to another change.",
        "operation.idempotency_conflict" => {
            "This operation kind already has the Idempotency-Key with another target or input."
        }
        _ => "The gateway could not complete the request.",
    };
    error(status, code, message, json!({}))
}

pub(crate) fn trace_attachment_queries() {
    laravel::db::listen(|query| {
        if query.connection == "gateway"
            && query.read
            && query.sql.contains("from websocket_app_targets")
        {
            eprintln!("websocket-attachment-select");
        }
    });
}

/// Scoped fixture instrumentation. Record categories without SQL or bindings.
pub(crate) fn trace_rotate_queries() {
    laravel::db::listen(|query| {
        if query.connection != "gateway" {
            return;
        }
        let sql = query.sql.trim_start();
        let category = if sql.starts_with("select") {
            if sql.contains("from websocket_app_targets") {
                "target"
            } else if sql.contains("from websocket_apps") {
                "app"
            } else if sql.contains("from websocket_registry_operations") {
                "registry-receipt-read"
            } else if sql.contains("idempotency") {
                "generic-replay-read"
            } else if sql.contains("from operations o") {
                "operation-serialization"
            } else if sql.contains("from nodes n") {
                "gateway-read"
            } else {
                return;
            }
        } else if sql.starts_with("pragma foreign_keys") {
            "foreign-key-readiness"
        } else if sql.starts_with("update websocket_apps") {
            "replacement-write"
        } else if sql.starts_with("update websocket_registry set revision = revision + 1") {
            "revision-write-returning"
        } else if sql.starts_with("update websocket_registry set revision = revision where") {
            "registry-writer"
        } else if sql.starts_with("insert into websocket_registry_operations") {
            "registry-receipt-write"
        } else if sql.starts_with("insert into operations") {
            "operation-write"
        } else if sql.starts_with("insert into rust_firewall_notices") {
            "notice-write"
        } else {
            return;
        };
        eprintln!("websocket-rotate-sql {category}");
    });
}

async fn respond_to_admission(
    change: Change<'_>,
    request: &Request,
    headers: &HeaderMap,
    fingerprint: Option<&str>,
) -> Response {
    let request_id = request_id(headers);
    let received_key = headers
        .get("idempotency-key")
        .and_then(|key| key.to_str().ok());
    if (fingerprint.is_some() && received_key != Some(request.registry_key.as_str()))
        || (!matches!(change, Change::Sync)
            && (fingerprint.is_none() || request.operation_version != 1))
    {
        return respond(
            StatusCode::BAD_REQUEST,
            &request_id,
            json!({"error": {"code": "gateway.unhandled"}}),
        );
    }

    let (status, body) = match admit(change, request, fingerprint).await {
        Ok(Ok(data)) => (StatusCode::ACCEPTED, json!({"data": data})),
        Ok(Err((status, code))) => (status, json!({"error": {"code": code}})),
        Err(error) if error.to_string().contains(VERSION_DEPRECATED) => (
            StatusCode::CONFLICT,
            json!({"error": {"code": VERSION_DEPRECATED}}),
        ),
        Err(error) => {
            if change.carries_ciphertext() {
                tracing::error!(%request_id, kind = change.kind(), "WebSocket credential transaction failed");
            } else {
                tracing::error!(%error, %request_id, kind = change.kind(), "WebSocket admission failed");
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": {"code": "gateway.unhandled"}}),
            )
        }
    };
    respond(status, &request_id, body)
}

async fn admit(
    change: Change<'_>,
    request: &Request,
    fingerprint: Option<&str>,
) -> laravel::Result<Result<Value, Refusal>> {
    let mut tx = gateway_db()?.begin().await?;
    // Take the stock writer before any authoritative receipt, app, or attachment read.
    tx.query("update websocket_registry set revision = revision where id = 1")
        .statement()
        .await?;
    if change.carries_ciphertext()
        && tx.query("pragma foreign_keys").scalar::<i64>().await? != Some(1)
    {
        tx.rollback().await?;
        return Ok(Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "websocket.gateway_unavailable",
        )));
    }
    match record(&mut tx, change, request, fingerprint).await? {
        Ok((data, false)) => {
            tx.commit().await?;
            Ok(Ok(data))
        }
        Ok((data, true)) => {
            tx.rollback().await?;
            Ok(Ok(data))
        }
        Err(refusal) => {
            tx.rollback().await?;
            Ok(Err(refusal))
        }
    }
}

async fn replay(
    tx: &mut AnyTransaction<'_>,
    kind: &str,
    key: &str,
    fingerprint: Option<&str>,
) -> laravel::Result<Option<Result<i64, Refusal>>> {
    let Some(fingerprint) = fingerprint else {
        return Ok(None);
    };
    let direct = tx.query("select id, idempotency_fingerprint as fingerprint from operations where kind = ? and idempotency_key = ?")
        .bind(kind).bind(key).select_one_as::<OperationKey>().await?;
    let found = match direct {
        Some(operation) => Some(operation),
        None => tx.query("select o.id, a.fingerprint from operation_idempotency_aliases a join operations o on o.id = a.operation_id
                          where a.kind = ? and a.key = ?")
            .bind(kind).bind(key).select_one_as::<OperationKey>().await?,
    };
    Ok(found.map(|row| {
        if row.fingerprint.as_deref() == Some(fingerprint) {
            Ok(row.id)
        } else {
            Err(KEY_CONFLICT)
        }
    }))
}

async fn intent(
    tx: &mut AnyTransaction<'_>,
    change: Change<'_>,
    request: &Request,
) -> laravel::Result<Result<RegistryIntent, Refusal>> {
    let previous = tx
        .query(
            "select id, kind, app_name, epoch, revision, credential_generation, result from websocket_registry_operations
                            where actor_node_id = ? and idempotency_key = ?",
        )
        .bind(request.actor_node_id)
        .bind(request.registry_key.as_str())
        .select_one_as::<RegistryReceipt>()
        .await?;
    if let Some(previous) = previous {
        return Ok(if change.matches(&previous) {
            Ok(RegistryIntent::Recorded(previous))
        } else {
            Err(REGISTRY_KEY_CONFLICT)
        });
    }

    match change {
        Change::Sync => {
            let version = tx
                .query("select epoch, revision from websocket_registry where id = 1")
                .select_one_as::<RegistryVersion>()
                .await?;
            Ok(version.map(RegistryIntent::Observe).ok_or(NOT_FOUND))
        }
        Change::Destroy(name) | Change::Rotate(name, _) => {
            let app = tx
                .query("select id, name, app_id, key from websocket_apps where name = ?")
                .bind(name)
                .select_one_as::<App>()
                .await?;
            let Some(app) = app else {
                return Ok(Err(NOT_FOUND));
            };
            if app.name == "gateway" {
                return Ok(Err(RESERVED));
            }
            // This one observation both guards the delete and supplies the empty instance_ids.
            let attached = tx
                .query("select 1 from websocket_app_targets where websocket_app_id = ? limit 1")
                .bind(app.id)
                .scalar::<i64>()
                .await?;
            if attached.is_some() {
                return Ok(Err(if matches!(change, Change::Destroy(_)) {
                    IN_USE
                } else {
                    ATTACHMENTS_CHANGED
                }));
            }
            if let Change::Rotate(_, ciphertext) = change {
                let ciphertext = ciphertext
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        laravel::abort_with(500, "WebSocket replacement material unavailable")
                    })?;
                let generation = tx.query("update websocket_apps set secret = ?, credential_generation = credential_generation + 1,
                                            updated_at = datetime('now') where id = ? returning credential_generation")
                    .bind(ciphertext).bind(app.id).scalar::<i64>().await?.ok_or_else(inconsistent)?;
                let version = advance_registry(tx).await?;
                let result = json!({
                    "id": app.id, "name": app.name, "app_id": app.app_id, "key": app.key, "instance_ids": [],
                    "instance_rollout": {
                        "state": "configuration_stored", "instance_ids": [],
                        "requires_env_sync": true, "requires_reload": true,
                    },
                });
                let receipt =
                    store_registry(tx, change, request, version, result, Some(generation)).await?;
                return Ok(Ok(RegistryIntent::Issued(receipt)));
            }
            Ok(Ok(RegistryIntent::Remove(app)))
        }
        Change::Create(name, prepared) => {
            if name == "gateway"
                || name.len() > 63
                || !name.split('-').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                })
            {
                return Ok(Err(NAME_INVALID));
            }
            if tx
                .query("select 1 from websocket_apps where name = ? limit 1")
                .bind(name)
                .scalar::<i64>()
                .await?
                .is_some()
            {
                return Ok(Err(NAME_INVALID));
            }
            if tx
                .query("select count(*) from websocket_apps")
                .scalar::<i64>()
                .await?
                .is_some_and(|count| count >= 10_000)
            {
                return Ok(Err(APP_LIMIT));
            }
            let prepared = prepared
                .filter(|app| {
                    [&app.app_id, &app.key].into_iter().all(|id| {
                        id.len() == 20 && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
                    }) && !app.secret_ciphertext.is_empty()
                })
                .ok_or_else(|| laravel::abort_with(500, "WebSocket app material unavailable"))?;
            // The default bind is redacted by laravel-rust, including in QueryInfo and errors.
            let id = tx
                .query(
                    "insert into websocket_apps (name, app_id, key, secret, created_at, updated_at)
                               values (?, ?, ?, ?, datetime('now'), datetime('now')) returning id",
                )
                .bind(name)
                .bind(prepared.app_id.as_str())
                .bind(prepared.key.as_str())
                .bind(prepared.secret_ciphertext.as_str())
                .insert_returning_id()
                .await?
                .ok_or_else(inconsistent)?;
            let version = advance_registry(tx).await?;
            let result = json!({"id": id, "name": name, "app_id": prepared.app_id, "key": prepared.key, "instance_ids": []});
            let receipt = store_registry(tx, change, request, version, result, None).await?;
            Ok(Ok(RegistryIntent::Issued(receipt)))
        }
    }
}

async fn record(
    tx: &mut AnyTransaction<'_>,
    change: Change<'_>,
    request: &Request,
    fingerprint: Option<&str>,
) -> laravel::Result<Result<(Value, bool), Refusal>> {
    let kind = change.kind();
    let key = request.registry_key.as_str();
    if matches!(change, Change::Sync | Change::Destroy(_))
        && let Some(previous) = replay(tx, kind, key, fingerprint).await?
    {
        return match previous {
            Ok(id) => Ok(Ok((firewall::operation_data(tx, id, true).await?, true))),
            Err(refusal) => Ok(Err(refusal)),
        };
    }

    let pending = match intent(tx, change, request).await? {
        Ok(pending) => pending,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let gateway = tx.query("select n.id from nodes n where n.status = 'active' and exists
                            (select 1 from node_roles r where r.node_id = n.id and r.role = 'gateway' and r.status = 'active')
                            order by n.id limit 1")
        .scalar::<i64>().await?;
    let Some(gateway) = gateway else {
        return Ok(Err((StatusCode::CONFLICT, "websocket.gateway_missing")));
    };

    if let Some(name) = change.name()
        && let Some(previous) = replay(tx, kind, key, fingerprint).await?
    {
        let id = match previous {
            Ok(id) => id,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let data = firewall::operation_data(tx, id, true).await?;
        let receipt = match pending {
            RegistryIntent::Recorded(receipt) => receipt,
            // A generic alias can refer to an Operation stored under a different registry key.
            _ => {
                let registry_id = data
                    .pointer("/input/registry_operation_id")
                    .and_then(Value::as_str)
                    .ok_or_else(inconsistent)?;
                tx.query("select id, kind, app_name, epoch, revision, credential_generation, result from websocket_registry_operations
                          where id = ? and actor_node_id = ?")
                    .bind(registry_id).bind(request.actor_node_id).select_one_as::<RegistryReceipt>().await?
                    .ok_or_else(inconsistent)?
            }
        };
        validate_app(&data, id, request, change, name, &receipt)?;
        return Ok(Ok((data, true)));
    }
    if request.version_deprecated {
        return Ok(Err((StatusCode::CONFLICT, VERSION_DEPRECATED)));
    }

    let receipt = write_registry(tx, change, request, pending).await?;
    let app = match change {
        Change::Sync => json!([]),
        Change::Destroy(name) | Change::Create(name, _) | Change::Rotate(name, _) => {
            receipt.app_result(name, change)?
        }
    };
    let input = receipt.input(request.actor_node_id, app);
    // Stock leaves operations.request_id unset. The public envelope and Activity retain it.
    let id = tx.query("insert into operations
                       (operation_version, kind, target_type, target_id, node_id, input, state, child_versions,
                        status, sequence, attempts, triggered_by, idempotency_key, idempotency_fingerprint, created_at, updated_at)
                       values (?, ?, ?, ?, ?, ?, '[]', '[]',
                               'queued', 1, 0, 'operator', ?, ?, datetime('now'), datetime('now')) returning id")
        .bind(request.operation_version).bind(kind).bind(change.target_type()).bind(receipt.revision).bind(gateway)
        .bind(input.to_string()).bind(fingerprint.map(|_| key)).bind(fingerprint).insert_returning_id().await?
        .ok_or_else(inconsistent)?;
    let data = firewall::operation_data(tx, id, false).await?;
    if let Some(name) = change.name() {
        validate_app(&data, id, request, change, name, &receipt)?;
    }
    firewall_notices::operation(tx, id, true, true).await?;
    Ok(Ok((data, false)))
}

async fn write_registry(
    tx: &mut AnyTransaction<'_>,
    change: Change<'_>,
    request: &Request,
    pending: RegistryIntent,
) -> laravel::Result<RegistryReceipt> {
    let (version, result) = match pending {
        RegistryIntent::Recorded(receipt) | RegistryIntent::Issued(receipt) => return Ok(receipt),
        RegistryIntent::Observe(version) => (version, json!([])),
        RegistryIntent::Remove(app) => {
            let deleted = tx
                .query("delete from websocket_apps where id = ?")
                .bind(app.id)
                .statement()
                .await?;
            if deleted.rows_affected() != 1 {
                return Err(inconsistent());
            }
            let version = advance_registry(tx).await?;
            (
                version,
                json!({"id": app.id, "name": app.name, "app_id": app.app_id, "key": app.key, "instance_ids": []}),
            )
        }
    };
    store_registry(tx, change, request, version, result, None).await
}

async fn advance_registry(tx: &mut AnyTransaction<'_>) -> laravel::Result<RegistryVersion> {
    tx.query("update websocket_registry set revision = revision + 1 where id = 1 returning epoch, revision")
        .select_one_as::<RegistryVersion>().await?.ok_or_else(inconsistent)
}

async fn store_registry(
    tx: &mut AnyTransaction<'_>,
    change: Change<'_>,
    request: &Request,
    version: RegistryVersion,
    result: Value,
    generation: Option<i64>,
) -> laravel::Result<RegistryReceipt> {
    let receipt = tx.query("insert into websocket_registry_operations
              (id, actor_node_id, idempotency_key, kind, app_name, epoch, revision, credential_generation, result, created_at, updated_at)
              values (?, ?, ?, ?, ?, ?, ?, ?, ?, datetime('now'), datetime('now'))
              returning id, kind, app_name, epoch, revision, credential_generation, result")
        .bind(uuid::Uuid::new_v4().to_string()).bind(request.actor_node_id).bind(request.registry_key.as_str())
        .bind(change.registry_kind()).bind(change.name()).bind(version.epoch.as_str())
        .bind(version.revision).bind(generation).bind(result.to_string())
        .select_one_as::<RegistryReceipt>().await?.ok_or_else(inconsistent)?;
    if receipt.credential_generation != generation {
        return Err(inconsistent());
    }
    Ok(receipt)
}

fn inconsistent() -> laravel::Error {
    laravel::abort_with(500, "inconsistent WebSocket admission receipt")
}

fn validate_app(
    data: &Value,
    id: i64,
    request: &Request,
    change: Change<'_>,
    name: &str,
    receipt: &RegistryReceipt,
) -> laravel::Result<()> {
    let result = receipt.app_result(name, change)?;
    if !change.matches(receipt)
        || id < 1
        || data["id"] != id
        || data["kind"] != change.kind()
        || data["target_type"] != change.target_type()
        || data["target_id"] != receipt.revision
        || data["input"] != receipt.input(request.actor_node_id, result)
    {
        return Err(inconsistent());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn malformed_create_payload_does_not_echo_credential_material() {
        use laravel::axum::{
            body::{Body, to_bytes},
            extract::FromRequest,
            http::Request,
        };

        let request = Request::builder()
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"prepared_app":{"secret_ciphertext":"private-material"}}"#,
            ))
            .unwrap();
        let rejection = laravel::axum::Json::<CreateRequest>::from_request(request, &()).await;
        assert!(rejection.is_err());
        let reply = create(
            Extension(PhpIngress { fingerprint: None }),
            HeaderMap::new(),
            rejection,
        )
        .await;
        assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(reply.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"error":{"code":"gateway.unhandled"}})
        );
    }
}
