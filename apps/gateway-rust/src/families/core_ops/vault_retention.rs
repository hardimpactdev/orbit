//! Local custody cleanup and admission for an explicit keep-items request.
use laravel::{
    axum::{
        Extension, Json,
        http::{HeaderMap, StatusCode},
        response::Response,
    },
    db::AnyTransaction,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    activity_http::{Answer, error, gateway_db, request_id, respond},
    firewall::operation_data,
    firewall_ingress::PhpIngress,
    firewall_notices::committed_operation,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Capture {
    keep_items: bool,
    configuration_revision: Option<String>,
    gateway_id: Option<i64>,
    operation_version: Option<i64>,
}

#[derive(laravel::db::FromRow)]
struct Replay {
    id: i64,
    fingerprint: Option<String>,
}

pub(crate) async fn retain(
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    Json(capture): Json<Capture>,
) -> Response {
    let request = request_id(&headers);
    let keyed = headers
        .get("idempotency-key")
        .and_then(|key| key.to_str().ok())
        .zip(ingress.fingerprint.as_deref());
    let (status, body, _) = match admit(capture, keyed).await {
        Ok(Ok(data)) => (
            StatusCode::ACCEPTED,
            json!({"data":data,"meta":{"request_id":request}}),
            None,
        ),
        Ok(Err(answer)) => answer,
        Err(failure) if failure.to_string().contains("operation.version_deprecated") => error(
            StatusCode::CONFLICT,
            "operation.version_deprecated",
            "This Gateway cannot admit the selected Operation version.",
            json!({}),
        ),
        Err(_) => {
            tracing::error!("Vault retention admission failed");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        }
    };
    respond(status, &request, body)
}

async fn admit(
    capture: Capture,
    keyed: Option<(&str, &str)>,
) -> laravel::Result<Result<Value, Answer>> {
    if !capture.keep_items {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "request.invalid",
            "The Vault retention handler requires keep_items=true.",
            json!({}),
        )));
    }

    let mut tx = gateway_db()?.begin().await?;
    // Take SQLite's writer reservation before reading the replay, configuration or family lock.
    tx.query("update settings set id=id where 0")
        .statement()
        .await?;
    if let Some((key, fingerprint)) = keyed
        && let Some(existing) = tx
            .query(
                "select id, idempotency_fingerprint as fingerprint from operations
            where kind='vault.teardown' and idempotency_key=?
            union all select operation_id as id, fingerprint from operation_idempotency_aliases
            where kind='vault.teardown' and key=? limit 1",
            )
            .bind(key)
            .bind(key)
            .select_one_as::<Replay>()
            .await?
    {
        if existing.fingerprint.as_deref() != Some(fingerprint) {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "operation.idempotency_conflict",
                "This operation kind already has the Idempotency-Key with another target or input.",
                json!({}),
            )));
        }
        let data = operation_data(&mut tx, existing.id, true).await?;
        tx.commit().await?;
        return Ok(Ok(data));
    }

    let stored = tx.query("select cast(is_secret as text) || ':' || value from settings
        where scope_type='gateway' and scope_id=0 and key='vault.configuration' and value is not null")
        .scalar::<String>().await?;
    let revision = stored.map(|value| hex::encode(Sha256::digest(value.as_bytes())));
    if revision.is_none() || revision != capture.configuration_revision {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "vault.not_configured",
            "Vaultwarden is not set up.",
            json!({}),
        )));
    }

    let gateway = tx
        .query(
            "select n.id from nodes n where n.status='active' and exists (
        select 1 from node_roles r where r.node_id=n.id and r.role='gateway' and r.status='active'
    ) order by n.id limit 1",
        )
        .scalar::<i64>()
        .await?;
    let Some(gateway) = gateway.filter(|id| Some(*id) == capture.gateway_id) else {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "vault.gateway_missing",
            "Vault needs one active Gateway Node.",
            json!({}),
        )));
    };
    let Some(version) = capture.operation_version.filter(|version| *version == 1) else {
        return Ok(Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "operation.version_unavailable",
            "This Gateway does not have the pinned Operation handler.",
            json!({}),
        )));
    };
    let lock = format!("vault:{gateway}");
    if tx
        .query("select id from operations where lock_key=?")
        .bind(&lock)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "vault.sync_busy",
            "Another setup, sync or teardown is running.",
            json!({}),
        )));
    }

    let at = laravel::time::Timestamp::now()
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string();
    let operation = tx.query("insert into operations (operation_version,kind,target_type,target_id,node_id,lock_key,
        input,state,child_versions,status,sequence,attempts,triggered_by,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (?,'vault.teardown','vault',?,?,?,'{\"intent\":{\"keep_items\":true}}','[]','[]','queued',1,0,'operator',?,?,?,?) returning id")
        .bind(version).bind(gateway).bind(gateway).bind(&lock)
        .bind(keyed.map(|(key, _)| key)).bind(keyed.map(|(_, fingerprint)| fingerprint))
        .bind(&at).bind(&at).insert_returning_id().await?
        .ok_or_else(|| laravel::abort_with(500, "Vault retention admission did not create an Operation"))?;
    committed_operation(&mut tx, operation, true, true).await?;

    clear_local_custody(&mut tx, operation).await?;

    tx.query("update operations set status='succeeded', sequence=2, lock_key=null,
        result='{\"outcome\":\"succeeded\",\"data\":{\"backend\":\"absent\"}}',started_at=?,finished_at=?,updated_at=? where id=?")
        .bind(&at).bind(&at).bind(&at).bind(operation).statement().await?;
    committed_operation(&mut tx, operation, false, true).await?;
    let data = operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    Ok(Ok(data))
}

pub(super) async fn clear_local_custody(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
) -> laravel::Result<()> {
    tx.query("delete from vault_items").statement().await?;
    // Keep recoverable interrupted snapshots as PHP's VaultOperationSecrets does.
    tx.query("delete from settings where scope_type='gateway' and scope_id=0 and (
        key in ('vault.configuration','vault.last_synced_at','vault.last_verified_at','vault.last_error')
        or (key like 'vault.operation.%' and not exists (
            select 1 from operations where kind like 'vault.%' and status not in ('succeeded','failed','cancelled')
                and id<>? and settings.key='vault.operation.' || operations.id)))")
        .bind(operation).statement().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn keep_items_releases_local_custody_and_preserves_pending_snapshots()
    -> laravel::Result<()> {
        use laravel::{
            config::database::{ConnectionConfig, Database},
            db::DatabaseManager,
        };
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        for statement in [
            "create table operations (id integer primary key, kind text, status text)",
            "create table settings (scope_type text, scope_id integer, key text, value text)",
            "create table vault_items (id integer primary key)",
            "insert into vault_items values (1)",
            "insert into operations values (1,'vault.teardown','queued'), (2,'vault.sync','cancelled'),
             (3,'vault.setup','failed'), (4,'vault.sync','succeeded'), (5,'vault.setup','queued'),
             (6,'vault.sync','running'), (7,'vault.teardown','waiting'), (8,'vault.sync','interrupted')",
            "insert into settings values
             ('gateway',0,'vault.configuration','fixture'), ('gateway',0,'vault.last_synced_at','fixture'),
             ('gateway',0,'vault.last_verified_at','fixture'), ('gateway',0,'vault.last_error','fixture'),
             ('gateway',0,'other.setting','fixture'), ('node',1,'vault.operation.2','fixture'),
             ('gateway',0,'vault.operation.9','orphan fixture')",
            "insert into settings
             select 'gateway',0,'vault.operation.' || id,'snapshot fixture' from operations",
        ] {
            tx.query(statement).statement().await?;
        }

        clear_local_custody(&mut tx, 1).await?;

        assert_eq!(
            tx.query("select id from vault_items")
                .scalar::<i64>()
                .await?,
            None
        );
        let settings = tx
            .query("select key, value from settings order by scope_type, key")
            .select_as::<(String, String)>()
            .await?;
        assert_eq!(
            settings
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect::<Vec<_>>(),
            [
                ("other.setting", "fixture"),
                ("vault.operation.5", "snapshot fixture"),
                ("vault.operation.6", "snapshot fixture"),
                ("vault.operation.7", "snapshot fixture"),
                ("vault.operation.8", "snapshot fixture"),
                ("vault.operation.2", "fixture"),
            ],
        );
        Ok(())
    }
}
