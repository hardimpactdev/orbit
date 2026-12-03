//! Disable a Node-owned native Schedule through the existing Swamp trigger owner.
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
    let Ok(_guard) = crate::schedule_admission::change_lock::acquire(id).await else {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Operation owns this target.",
            json!({}),
        )));
    };
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    if let Some((key, fingerprint)) = key {
        match crate::public_http::operation_replay(&mut tx, KIND, key, fingerprint).await? {
            Ok(Some(id)) => {
                let data = operation_data(&mut tx, id, true).await?;
                tx.commit().await?;
                return Ok(Ok((data, false)));
            }
            Ok(None) => {}
            Err(answer) => return Ok(Err(answer)),
        }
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

    // End the read transaction before waiting on Swamp, then acquire the
    // writer for the authoritative key check and record mutation.
    tx.commit().await?;
    let native = row.runtime_owner.as_deref() == Some("rust_schedule_v1");
    if !native {
        let response = crate::credential_admission::post(
            crate::swamp_schedule::REMOVE_TRIGGER,
            &id,
            crate::swamp_schedule::REMOVE_TRIGGER_TIMEOUT,
        )
        .await;
        let removed = match response {
            Some(response) if response.status().is_success() => {
                response.json::<bool>().await.unwrap_or(false)
            }
            _ => false,
        };
        if !removed {
            return Ok(Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "swamp.schedule_publish_unavailable",
                "Swamp did not confirm the Schedule workflow change.",
                json!({}),
            )));
        }
    }

    let mut tx = db.begin().await?;
    tx.query("update schedules set id=id where 0")
        .statement()
        .await?;
    if let Some((key, fingerprint)) = key {
        match crate::public_http::operation_replay(&mut tx, KIND, key, fingerprint).await? {
            Ok(Some(id)) => {
                let data = operation_data(&mut tx, id, true).await?;
                tx.commit().await?;
                return Ok(Ok((data, false)));
            }
            Ok(None) => {}
            Err(answer) => return Ok(Err(answer)),
        }
    }
    let command_hash = if native {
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
        hex::encode(Sha256::digest(row.command.as_bytes()))
    };

    let input = json!({
        "id": id, "node_id": row.host_node_id, "caller_node_id": capture.caller_node_id,
        "calendar": row.calendar, "timeout_seconds": row.timeout_seconds,
        "desired": row.desired_timer_state, "command_hash": command_hash,
        "command": {"$secret":"schedule.command","id":row.target_id}
    });
    let op = crate::schedule_admission::native_record::stage(
        &mut tx,
        crate::schedule_admission::native_record::Completed {
            kind: KIND,
            owner: "node_schedules",
            target: row.target_id,
            node: row.host_node_id,
            input: &input,
            request,
            key,
        },
    )
    .await?;
    tx.query("update schedules set desired_timer_state='disabled', updated_at=datetime('now') where id=?")
        .bind(&id).statement().await?;
    let direct_broadcast = crate::broadcast_stage::enabled();
    if direct_broadcast {
        crate::schedule_admission::broadcast::stage_record(&mut tx, &id, false).await?;
    }
    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    Ok(Ok((data, !direct_broadcast)))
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
