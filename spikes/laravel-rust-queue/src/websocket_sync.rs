//! Only the ordinary PHP Gateway can submit Sync admission through the private socket.
use laravel::axum::extract::Extension;
use laravel::axum::http::{HeaderMap, StatusCode};
use laravel::axum::response::Response;
use laravel::db::AnyTransaction;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::activity_http::{gateway_db, request_id, respond};
use crate::firewall_ingress::PhpIngress;
use crate::{firewall, firewall_notices};

const KIND: &str = "websocket.sync";
const VERSION_DEPRECATED: &str = "operation.version_deprecated";

#[derive(Deserialize)]
pub(crate) struct Sync {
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
}

#[derive(laravel::db::FromRow)]
struct OperationKey {
    id: i64,
    fingerprint: Option<String>,
}

type Refusal = (StatusCode, &'static str);

pub(crate) async fn admit(
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    laravel::axum::Json(sync): laravel::axum::Json<Sync>,
) -> Response {
    let request_id = request_id(&headers);
    let keyed = ingress.fingerprint.as_deref();
    if keyed.is_some()
        && headers
            .get("idempotency-key")
            .and_then(|key| key.to_str().ok())
            != Some(sync.registry_key.as_str())
    {
        return respond(
            StatusCode::BAD_REQUEST,
            &request_id,
            json!({"error": {"code": "gateway.unhandled"}}),
        );
    }

    let (status, body) = match admit_sync(&sync, keyed).await {
        Ok(Ok(data)) => (StatusCode::ACCEPTED, json!({"data": data})),
        Ok(Err((status, code))) => (status, json!({"error": {"code": code}})),
        Err(error) if error.to_string().contains(VERSION_DEPRECATED) => (
            StatusCode::CONFLICT,
            json!({"error": {"code": VERSION_DEPRECATED}}),
        ),
        Err(error) => {
            tracing::error!(%error, %request_id, "WebSocket Sync admission failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": {"code": "gateway.unhandled"}}),
            )
        }
    };
    respond(status, &request_id, body)
}

async fn admit_sync(
    sync: &Sync,
    fingerprint: Option<&str>,
) -> laravel::Result<Result<Value, Refusal>> {
    let mut tx = gateway_db()?.begin().await?;
    // Take the same writer as PHP before either authoritative key lookup or the version read.
    tx.query("update websocket_registry set revision = revision where id = 1")
        .statement()
        .await?;
    let (id, replayed) = match record(&mut tx, sync, fingerprint).await? {
        Ok(admission) => admission,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let data = firewall::operation_data(&mut tx, id, replayed).await?;
    if replayed {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(Ok(data))
}

async fn replay(tx: &mut AnyTransaction<'_>, key: &str) -> laravel::Result<Option<OperationKey>> {
    let operation = tx
        .query("select id, idempotency_fingerprint as fingerprint from operations where kind = ? and idempotency_key = ?")
        .bind(KIND)
        .bind(key)
        .select_one_as::<OperationKey>()
        .await?;
    if operation.is_some() {
        return Ok(operation);
    }

    tx.query("select o.id, a.fingerprint from operation_idempotency_aliases a join operations o on o.id = a.operation_id
              where a.kind = ? and a.key = ?")
        .bind(KIND)
        .bind(key)
        .select_one_as::<OperationKey>()
        .await
}

async fn record(
    tx: &mut AnyTransaction<'_>,
    sync: &Sync,
    fingerprint: Option<&str>,
) -> laravel::Result<Result<(i64, bool), Refusal>> {
    if let Some(fingerprint) = fingerprint
        && let Some(previous) = replay(tx, &sync.registry_key).await?
    {
        return Ok(if previous.fingerprint.as_deref() == Some(fingerprint) {
            Ok((previous.id, true))
        } else {
            Err((StatusCode::CONFLICT, "operation.idempotency_conflict"))
        });
    }

    let previous = tx
        .query("select id, kind, app_name, epoch, revision from websocket_registry_operations where actor_node_id = ? and idempotency_key = ?")
        .bind(sync.actor_node_id)
        .bind(sync.registry_key.as_str())
        .select_one_as::<RegistryReceipt>()
        .await?;
    let (registry_id, epoch, revision) = if let Some(previous) = previous {
        if previous.kind != "sync" || previous.app_name.is_some() {
            return Ok(Err((
                StatusCode::CONFLICT,
                "websocket.idempotency_conflict",
            )));
        }
        (previous.id, previous.epoch, previous.revision)
    } else {
        let version = tx
            .query("select epoch, revision from websocket_registry where id = 1")
            .select_one_as::<RegistryVersion>()
            .await?;
        let Some(version) = version else {
            return Ok(Err((StatusCode::NOT_FOUND, "http.404")));
        };
        let id = uuid::Uuid::new_v4().to_string();
        tx.query("insert into websocket_registry_operations
                  (id, actor_node_id, idempotency_key, kind, epoch, revision, result, created_at, updated_at)
                  values (?, ?, ?, 'sync', ?, ?, '[]', datetime('now'), datetime('now'))")
            .bind(id.as_str())
            .bind(sync.actor_node_id)
            .bind(sync.registry_key.as_str())
            .bind(version.epoch.as_str())
            .bind(version.revision)
            .statement()
            .await?;
        (id, version.epoch, version.revision)
    };

    let gateway = tx.query("select n.id from nodes n where n.status = 'active' and exists
                            (select 1 from node_roles r where r.node_id = n.id and r.role = 'gateway' and r.status = 'active')
                            order by n.id limit 1")
        .scalar::<i64>()
        .await?;
    let Some(gateway) = gateway else {
        return Ok(Err((StatusCode::CONFLICT, "websocket.gateway_missing")));
    };
    if sync.version_deprecated {
        return Ok(Err((StatusCode::CONFLICT, VERSION_DEPRECATED)));
    }

    let input = json!({
        "registry_operation_id": registry_id, "epoch": epoch, "revision": revision,
        "app": [], "caller_node_id": sync.actor_node_id,
    });
    // PHP StartWebSocketOperationAction leaves operations.request_id unset. The public
    // envelope and command Activity carry the request ID.
    let id = tx.query("insert into operations
                       (operation_version, kind, target_type, target_id, node_id, input, state, child_versions,
                        status, sequence, attempts, triggered_by, idempotency_key, idempotency_fingerprint, created_at, updated_at)
                       values (?, ?, 'websocket_sync', ?, ?, ?, '[]', '[]',
                               'queued', 1, 0, 'operator', ?, ?, datetime('now'), datetime('now')) returning id")
        .bind(sync.operation_version)
        .bind(KIND)
        .bind(revision)
        .bind(gateway)
        .bind(input.to_string())
        .bind(fingerprint.map(|_| sync.registry_key.as_str()))
        .bind(fingerprint)
        .insert_returning_id()
        .await?
        .ok_or_else(|| laravel::abort_with(500, "WebSocket Sync Operation missing after insert"))?;
    firewall_notices::operation(tx, id, true, true).await?;
    Ok(Ok((id, false)))
}
