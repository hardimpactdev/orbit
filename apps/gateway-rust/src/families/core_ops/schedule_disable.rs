//! Disable a Node-owned native Schedule through the existing Swamp trigger owner.
use std::{process::Stdio, time::Duration};

use laravel::axum::{
    Extension, Json,
    extract::Path,
    http::{HeaderMap, HeaderValue, StatusCode},
    response::Response,
};
use laravel::db::AnyTransaction;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    activity_http::{Answer, error, gateway_db, request_id, respond},
    firewall::operation_data,
    firewall_ingress::PhpIngress,
    firewall_notices::committed_operation,
};

const KIND: &str = "schedule.disable";

/// PHP supplies this after route binding, access checks and empty-body validation.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Capture {
    caller_node_id: Option<i64>,
    operation_version: i64,
}

#[derive(laravel::db::FromRow)]
struct Schedule {
    target_type: String,
    target_id: i64,
    host_node_id: i64,
    trigger: String,
    runtime_owner: Option<String>,
    status: String,
    desired_timer_state: String,
    calendar: String,
    command: String,
    timeout_seconds: i64,
    platform: Option<String>,
    node_status: Option<String>,
    wireguard_ip: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Replay {
    id: i64,
    fingerprint: Option<String>,
}

pub(super) async fn disable(
    Extension(ingress): Extension<PhpIngress>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(capture): Json<Capture>,
) -> Response {
    let request = request_id(&headers);
    let key = headers
        .get("idempotency-key")
        .and_then(|key| key.to_str().ok())
        .zip(ingress.fingerprint.as_deref());
    let mut relay_record = false;
    let (status, body, _) = match admit(id, capture, key, &request).await {
        Ok(Ok((data, relay))) => {
            relay_record = relay;
            (
                StatusCode::ACCEPTED,
                json!({"data":data,"meta":{"request_id":request}}),
                None,
            )
        }
        Ok(Err(answer)) => answer,
        Err(_) => {
            tracing::error!("Schedule disable admission failed");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        }
    };
    let mut response = respond(status, &request, body);
    if relay_record {
        response
            .headers_mut()
            .insert("x-orbit-schedule-changed", HeaderValue::from_static("1"));
    }
    response
}

async fn admit(
    id: Uuid,
    capture: Capture,
    key: Option<(&str, &str)>,
    request: &str,
) -> laravel::Result<Result<(Value, bool), Answer>> {
    let mut tx = gateway_db()?.begin().await?;
    // Serialize the private handler's replay and trigger change with SQLite mutation.
    tx.query("update schedules set id=id where 0")
        .statement()
        .await?;
    if let Some((key, fingerprint)) = key
        && let Some(replay) = tx
            .query(
                "select id, idempotency_fingerprint as fingerprint from operations
            where kind=? and idempotency_key=?
            union all select operation_id as id, fingerprint from operation_idempotency_aliases
            where kind=? and key=? limit 1",
            )
            .bind(KIND)
            .bind(key)
            .bind(KIND)
            .bind(key)
            .select_one_as::<Replay>()
            .await?
    {
        if replay.fingerprint.as_deref() != Some(fingerprint) {
            return Ok(Err(error(
                StatusCode::CONFLICT,
                "operation.idempotency_conflict",
                "This operation kind already has the Idempotency-Key with another target or input.",
                json!({}),
            )));
        }
        let data = operation_data(&mut tx, replay.id, true).await?;
        tx.commit().await?;
        return Ok(Ok((data, false)));
    }

    let id = id.to_string();
    let row = tx
        .query(
            "select s.target_type, s.target_id, s.host_node_id, s.trigger, s.runtime_owner, s.status,
        s.desired_timer_state, s.calendar, s.command, s.timeout_seconds,
        n.platform, n.status as node_status, n.wireguard_ip
        from schedules s left join nodes n on n.id=s.target_id where s.id=?",
        )
        .bind(&id)
        .select_one_as::<Schedule>()
        .await?;
    let Some(row) = row else {
        return Ok(Err(error(
            StatusCode::NOT_FOUND,
            "resource.not_found",
            "The requested resource was not found.",
            json!({}),
        )));
    };
    if row.trigger != "swamp" || row.status != "active" {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "schedule.state_invalid",
            "Only an active native Schedule can be disabled.",
            json!({}),
        )));
    }
    if row.target_type != r"App\Models\Node" || row.node_status.is_none() {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "schedule.target_invalid",
            "The Schedule target is invalid.",
            json!({}),
        )));
    }
    if row.platform.as_deref() != Some("linux") {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "schedule.platform_unsupported",
            "Schedules require a Linux node.",
            json!({}),
        )));
    }
    if row.target_id != row.host_node_id
        || row.node_status.as_deref() != Some("active")
        || row.wireguard_ip.as_deref().is_none_or(str::is_empty)
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "schedule.target_unavailable",
            "The Schedule target is unavailable.",
            json!({}),
        )));
    }
    if capture.operation_version != 1 {
        return Ok(Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "operation.version_unavailable",
            "This Gateway does not have the pinned Operation handler.",
            json!({}),
        )));
    }

    let command_hash = if row.runtime_owner.as_deref() == Some("rust_schedule_v1") {
        let Some(command_hash) = remove_native_trigger(&mut tx, &id).await? else {
            return Ok(Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "swamp.schedule_publish_unavailable",
                "The Schedule runtime is unavailable.",
                json!({}),
            )));
        };
        command_hash
    } else {
        if !remove_trigger(&id).await {
            return Ok(Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "swamp.schedule_publish_unavailable",
                "Swamp did not confirm the Schedule workflow change.",
                json!({}),
            )));
        }
        hex::encode(Sha256::digest(row.command.as_bytes()))
    };

    let input = json!({
        "id": id, "node_id": row.host_node_id, "caller_node_id": capture.caller_node_id,
        "calendar": row.calendar, "timeout_seconds": row.timeout_seconds,
        "desired": row.desired_timer_state, "command_hash": command_hash,
        "command": {"$secret":"schedule.command","id":row.target_id}
    });
    let op = tx.query("insert into operations (operation_version,kind,target_type,target_id,node_id,
        input,state,child_versions,status,sequence,attempts,triggered_by,request_id,
        idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,?,'node_schedules',?,?,?,'[]','[]','queued',1,0,'operator',?,?,?,datetime('now'),datetime('now')) returning id")
        .bind(KIND).bind(row.target_id).bind(row.host_node_id).bind(input.to_string()).bind(request)
        .bind(key.map(|(key, _)| key)).bind(key.map(|(_, fingerprint)| fingerprint))
        .insert_returning_id().await?.ok_or_else(|| laravel::abort_with(500, "Schedule disable Operation missing"))?;
    committed_operation(&mut tx, op, true, true).await?;
    tx.query("update operations set status='succeeded', sequence=2, result='{\"ready\":true}',
        state=json_object('swamp_start',json_object('key','operation:' || id,'workflow','operation-schedule-control')),
        started_at=datetime('now'), finished_at=datetime('now') where id=?")
        .bind(op).statement().await?;
    committed_operation(&mut tx, op, false, true).await?;
    tx.query("update schedules set desired_timer_state='disabled', updated_at=datetime('now') where id=?")
        .bind(&id).statement().await?;
    let direct_broadcast = crate::broadcast_stage::enabled();
    if direct_broadcast {
        stage_schedule_update(&mut tx, &id).await?;
    }
    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    Ok(Ok((data, !direct_broadcast)))
}

/// Capture the Node Schedule DTO while the updated row is still locked.
async fn stage_schedule_update(tx: &mut AnyTransaction<'_>, id: &str) -> laravel::Result<()> {
    tx.query(
        "insert into rust_broadcast_outbox(event, channel, snapshot)
         select 'schedule.updated', 'orbit', json_object(
            'id', id, 'target_type', 'node', 'target_id', target_id, 'name', name,
            'calendar', calendar, 'command', command, 'timeout_seconds', timeout_seconds,
            'desired_timer_state', desired_timer_state, 'status', status, 'failed_step', failed_step,
            'error_code', error_code, 'last_run_at', strftime('%Y-%m-%dT%H:%M:%S',last_run_at)||'+00:00',
            'last_run_status', last_run_status
         ) from schedules where id=?",
    )
    .bind(id)
    .statement()
    .await?;
    Ok(())
}

/// Disarm a Gateway-owned cron definition without cancelling its admitted fires.
async fn remove_native_trigger(
    tx: &mut AnyTransaction<'_>,
    id: &str,
) -> laravel::Result<Option<String>> {
    let digest: Option<String> = tx
        .query("select command_sha256 from schedule_native_definitions where schedule_id = ?")
        .bind(id)
        .scalar()
        .await?;
    if digest.is_none() {
        return Ok(None);
    }
    tx.query("delete from schedule_native_triggers where schedule_id = ?")
        .bind(id)
        .statement()
        .await?;
    Ok(digest)
}

async fn remove_trigger(id: &str) -> bool {
    // Serve takes the same workflow.trigger.remove control request as the stock Gateway.
    // Require explicit server transport so a missing configuration cannot edit a local checkout.
    let (Some(server), Some(token)) = (
        std::env::var_os("SWAMP_SERVE_URL").filter(|value| !value.is_empty()),
        std::env::var_os("SWAMP_SERVER_TOKEN_FILE").filter(|value| !value.is_empty()),
    ) else {
        return false;
    };
    let mut command = tokio::process::Command::new("swamp");
    command
        .args([
            "workflow",
            "trigger",
            "remove",
            &format!("schedule-{id}"),
            "--quiet",
            "--no-telemetry",
            "--server",
        ])
        .arg(server)
        .arg("--token-file")
        .arg(token)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    matches!(tokio::time::timeout(Duration::from_secs(10), command.status()).await,
        Ok(Ok(status)) if status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_disable_disarms_only_the_bound_trigger() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        app.scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table schedule_native_definitions (schedule_id text, command_sha256 text)",
                "create table schedule_native_triggers (schedule_id text)",
                "create table schedule_native_fires (schedule_id text, operation_id integer)",
                "insert into schedule_native_definitions values ('mine','digest')",
                "insert into schedule_native_triggers values ('mine'),('another')",
                "insert into schedule_native_fires values ('mine', 4)",
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            assert!(remove_native_trigger(&mut tx, "another").await?.is_none());
            assert_eq!(
                remove_native_trigger(&mut tx, "mine").await?.as_deref(),
                Some("digest")
            );
            tx.commit().await?;
            assert_eq!(
                db.query("select schedule_id from schedule_native_triggers")
                    .scalar::<String>()
                    .await?
                    .as_deref(),
                Some("another")
            );
            assert_eq!(
                db.query("select operation_id from schedule_native_fires")
                    .scalar::<i64>()
                    .await?,
                Some(4)
            );
            Ok(())
        })
        .await
    }
}
