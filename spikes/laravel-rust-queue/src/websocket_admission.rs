//! Registry admission from the ordinary authenticated PHP Gateway over its private socket.
use laravel::axum::extract::{Extension, Path};
use laravel::axum::http::{HeaderMap, StatusCode};
use laravel::axum::response::Response;
use laravel::db::AnyTransaction;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::activity_http::{gateway_db, request_id, respond};
use crate::firewall_ingress::PhpIngress;
use crate::{firewall, firewall_notices};

const VERSION_DEPRECATED: &str = "operation.version_deprecated";

#[derive(Clone, Copy)]
enum Change<'a> {
    Sync,
    Destroy(&'a str),
}

impl<'a> Change<'a> {
    fn kind(self) -> &'static str {
        match self {
            Self::Sync => "websocket.sync",
            Self::Destroy(_) => "websocket.app_destroy",
        }
    }

    fn registry_kind(self) -> &'static str {
        match self {
            Self::Sync => "sync",
            Self::Destroy(_) => "destroy",
        }
    }

    fn name(self) -> Option<&'a str> {
        match self {
            Self::Sync => None,
            Self::Destroy(name) => Some(name),
        }
    }

    fn target_type(self) -> &'static str {
        match self {
            Self::Sync => "websocket_sync",
            Self::Destroy(_) => "websocket_revision",
        }
    }

    fn matches(self, receipt: &RegistryReceipt) -> bool {
        receipt.kind == self.registry_kind() && receipt.app_name.as_deref() == self.name()
    }
}

#[derive(Deserialize)]
pub(crate) struct Request {
    actor_node_id: i64,
    registry_key: String,
    operation_version: i64,
    version_deprecated: bool,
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
    result: String,
}

impl RegistryReceipt {
    fn input(&self, actor_node_id: i64, app: Value) -> Value {
        json!({
            "registry_operation_id": self.id, "epoch": self.epoch, "revision": self.revision,
            "app": app, "caller_node_id": actor_node_id,
        })
    }

    fn destroy_result(&self, name: &str) -> laravel::Result<Value> {
        let result: Value = serde_json::from_str(&self.result).map_err(|_| inconsistent())?;
        let valid = result.as_object().is_some_and(|app| {
            app.len() == 5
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
                    .is_some_and(Vec::is_empty)
        });
        if !valid
            || self.revision < 1
            || uuid::Uuid::parse_str(&self.id).is_err()
            || uuid::Uuid::parse_str(&self.epoch).is_err()
        {
            return Err(inconsistent());
        }
        Ok(result)
    }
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
const KEY_CONFLICT: Refusal = (StatusCode::CONFLICT, "operation.idempotency_conflict");
const REGISTRY_KEY_CONFLICT: Refusal = (StatusCode::CONFLICT, "websocket.idempotency_conflict");

pub(crate) async fn sync(
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    laravel::axum::Json(request): laravel::axum::Json<Request>,
) -> Response {
    respond_to_admission(
        Change::Sync,
        &request,
        &headers,
        ingress.fingerprint.as_deref(),
    )
    .await
}

pub(crate) async fn destroy(
    Extension(ingress): Extension<PhpIngress>,
    Path(name): Path<String>,
    headers: HeaderMap,
    laravel::axum::Json(request): laravel::axum::Json<Request>,
) -> Response {
    respond_to_admission(
        Change::Destroy(&name),
        &request,
        &headers,
        ingress.fingerprint.as_deref(),
    )
    .await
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
        || (matches!(change, Change::Destroy(_))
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
            tracing::error!(%error, %request_id, kind = change.kind(), "WebSocket admission failed");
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
            "select id, kind, app_name, epoch, revision, result from websocket_registry_operations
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
        Change::Destroy(name) => {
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
            Ok(if attached.is_some() {
                Err(IN_USE)
            } else {
                Ok(RegistryIntent::Remove(app))
            })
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
    if matches!(change, Change::Sync)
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

    if let Change::Destroy(name) = change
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
                tx.query("select id, kind, app_name, epoch, revision, result from websocket_registry_operations
                          where id = ? and actor_node_id = ?")
                    .bind(registry_id).bind(request.actor_node_id).select_one_as::<RegistryReceipt>().await?
                    .ok_or_else(inconsistent)?
            }
        };
        validate_destroy(&data, id, request, name, &receipt)?;
        return Ok(Ok((data, true)));
    }
    if request.version_deprecated {
        return Ok(Err((StatusCode::CONFLICT, VERSION_DEPRECATED)));
    }

    let receipt = write_registry(tx, change, request, pending).await?;
    let app = match change {
        Change::Sync => json!([]),
        Change::Destroy(name) => receipt.destroy_result(name)?,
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
    if let Change::Destroy(name) = change {
        validate_destroy(&data, id, request, name, &receipt)?;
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
        RegistryIntent::Recorded(receipt) => return Ok(receipt),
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
            let version = tx.query("update websocket_registry set revision = revision + 1 where id = 1 returning epoch, revision")
                .select_one_as::<RegistryVersion>().await?.ok_or_else(inconsistent)?;
            (
                version,
                json!({"id": app.id, "name": app.name, "app_id": app.app_id, "key": app.key, "instance_ids": []}),
            )
        }
    };
    let receipt = RegistryReceipt {
        id: uuid::Uuid::new_v4().to_string(),
        kind: change.registry_kind().to_owned(),
        app_name: change.name().map(str::to_owned),
        epoch: version.epoch,
        revision: version.revision,
        result: result.to_string(),
    };
    tx.query("insert into websocket_registry_operations
              (id, actor_node_id, idempotency_key, kind, app_name, epoch, revision, result, created_at, updated_at)
              values (?, ?, ?, ?, ?, ?, ?, ?, datetime('now'), datetime('now'))")
        .bind(receipt.id.as_str()).bind(request.actor_node_id).bind(request.registry_key.as_str())
        .bind(receipt.kind.as_str()).bind(receipt.app_name.as_deref()).bind(receipt.epoch.as_str())
        .bind(receipt.revision).bind(receipt.result.as_str()).statement().await?;
    Ok(receipt)
}

fn inconsistent() -> laravel::Error {
    laravel::abort_with(500, "inconsistent WebSocket admission receipt")
}

fn validate_destroy(
    data: &Value,
    id: i64,
    request: &Request,
    name: &str,
    receipt: &RegistryReceipt,
) -> laravel::Result<()> {
    let change = Change::Destroy(name);
    let result = receipt.destroy_result(name)?;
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
