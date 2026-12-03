//! Public Schedule removal across Rust native cron, Swamp workflows,
//! development containers, and retained Node-timer schedules.

use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, OriginalUri, Path},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::activity_target::{Subject, Target as ActivityTarget};
use crate::{
    activity_http::{Answer, active_peer, error, gateway_db, request_id, respond},
    firewall::operation_data,
    firewall_notices::committed_operation,
    public_http::{self, CommandAudit},
    schedule_admission::{
        self, container, container_operation,
        destroy_target::{self, Target},
    },
    swamp_schedule,
};

const KIND: &str = "schedule.destroy";

#[derive(laravel::db::FromRow)]
struct Schedule {
    target_type: String,
    target_id: i64,
    host_node_id: i64,
    runtime_owner: Option<String>,
    status: String,
    calendar: String,
    command: String,
    timeout_seconds: i64,
}

#[derive(laravel::db::FromRow)]
struct NativeDefinition {
    revision: String,
    material_revision: String,
    last_fire_sequence: i64,
}

pub(super) async fn public_destroy(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    OriginalUri(uri): OriginalUri,
    Path(id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let request = request_id(&headers);
    let status = StatusCode::INTERNAL_SERVER_ERROR;
    let internal = || {
        error(
            status,
            "gateway.unhandled",
            "The gateway could not complete the request.",
            json!({}),
        )
    };
    let audit = match CommandAudit::start_for(
        "schedule:destroy",
        &request,
        peer,
        &laravel::axum::http::Method::DELETE,
        &uri,
        &json!([]),
    )
    .await
    {
        Ok(audit) => audit,
        Err(failure) => {
            public_http::report_failure(
                &request,
                "schedule:destroy",
                status,
                Some("gateway.unhandled"),
                Some(&failure),
            );
            return respond(status, &request, internal().1);
        }
    };
    let mut subject = None;
    let (status, body, _) =
        match public_admit(peer, &id, &headers, &bytes, &request, &mut subject).await {
            Ok(answer) => answer,
            Err(failure) => {
                public_http::report_failure(
                    &request,
                    "schedule:destroy",
                    status,
                    Some("gateway.unhandled"),
                    Some(&failure),
                );
                internal()
            }
        };
    if audit
        .finish_subject(subject, status.as_u16(), &body)
        .await
        .is_err()
    {
        tracing::error!("Schedule destroy Activity completion failed");
    }
    respond(status, &request, body)
}

async fn public_admit(
    peer: SocketAddr,
    route_id: &str,
    headers: &HeaderMap,
    bytes: &[u8],
    request: &str,
    subject: &mut Option<Subject>,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if let Err(answer) = super::reject_multipart(headers) {
        return Ok(answer);
    }
    let Ok(id) = Uuid::parse_str(route_id) else {
        return Ok(not_found());
    };
    if id.to_string() != route_id {
        return Ok(not_found());
    }

    let guarded = match schedule_admission::change_lock::acquire(id).await {
        Ok(guard) => guard,
        Err(_) => return Ok(busy()),
    };
    let identity =
        match public_http::operation_identity(headers, bytes, &json!({"schedule": route_id})) {
            Ok(identity) => identity,
            Err(answer) => return Ok(answer),
        };
    let destroy_key = identity.as_ref().map(|value| value.key.as_str());

    let mut tx = gateway_db()?.begin().await?;
    if let Err(answer) =
        schedule_admission::check(&mut tx, &caller, Some(route_id), destroy_key, &Value::Null)
            .await?
    {
        return Ok(answer);
    }
    if let Some(identity) = &identity
        && let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request).await?
    {
        return Ok(answer);
    }
    if let Err(answer) = schedule_admission::request::empty(bytes) {
        return Ok(answer);
    }
    tx.commit().await?;

    if let Some(bound) = ActivityTarget::Schedule(route_id).subject().await {
        *subject = Some(bound);
    }
    let target = match destroy_target::fetch(id, caller.id).await {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };
    let key = identity
        .as_ref()
        .map(|value| (value.key.as_str(), value.fingerprint.as_str()));

    let answer = match target {
        Target::Cron => admit_cron(id, caller.id, key, request).await?,
        Target::Swamp { published } => admit_swamp(id, caller.id, key, request, published).await?,
        Target::Container {
            project,
            name,
            directory,
            environment,
            path,
            budget_seconds,
        } => {
            admit_container(
                id,
                caller.id,
                key,
                request,
                &project,
                &name,
                &directory,
                &environment,
                &path,
                budget_seconds,
            )
            .await?
        }
        Target::NodeSwamp {
            owner,
            node_id,
            target_id,
            workflow,
            operation_input,
            fence_key,
        } => {
            admit_node_swamp(
                id,
                key,
                request,
                &owner,
                node_id,
                target_id,
                &workflow,
                &operation_input,
                &fence_key,
            )
            .await?
        }
    };
    drop(guarded);
    Ok(answer)
}

async fn load_schedule(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: &str,
) -> laravel::Result<Option<Schedule>> {
    tx.query(
        "select target_type, target_id, host_node_id, runtime_owner, status,
            calendar, command, timeout_seconds
         from schedules where id=?",
    )
    .bind(id)
    .select_one_as::<Schedule>()
    .await
}

fn owner_for(target_type: &str) -> &'static str {
    if target_type == r"App\Models\Node" || target_type == "node" {
        "node_schedules"
    } else {
        "instance_schedules"
    }
}

async fn load_definition(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: &str,
) -> laravel::Result<Option<NativeDefinition>> {
    tx.query(
        "select revision, material_revision, last_fire_sequence
         from schedule_native_definitions where schedule_id=?",
    )
    .bind(id)
    .select_one_as::<NativeDefinition>()
    .await
}

async fn mark_remove_failed(id: &str, code: &str) -> laravel::Result<()> {
    gateway_db()?
        .query(
            "update schedules set failed_step='remove', error_code=?, updated_at=datetime('now')
             where id=? and status='removing'",
        )
        .bind(code)
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

async fn admit_cron(
    id: Uuid,
    caller_node_id: i64,
    key: Option<(&str, &str)>,
    request: &str,
) -> laravel::Result<Answer> {
    let id_str = id.to_string();
    let db = gateway_db()?;

    // Phase 1: mark removing and disarm trigger.
    let mut tx = db.begin().await?;
    tx.query("update schedules set id=id where 0")
        .statement()
        .await?;
    if let Some((key, fingerprint)) = key {
        match public_http::operation_replay(&mut tx, KIND, key, fingerprint).await? {
            Ok(Some(op)) => {
                let data = operation_data(&mut tx, op, true).await?;
                tx.commit().await?;
                return Ok(accepted(data, request));
            }
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }
    let Some(row) = load_schedule(&mut tx, &id_str).await? else {
        return Ok(not_found());
    };
    if row.runtime_owner.as_deref() != Some("rust_schedule_v1")
        || load_definition(&mut tx, &id_str).await?.is_none()
    {
        return Ok(unavailable_runtime());
    }
    tx.query(
        "update schedules set status='removing', failed_step=null, error_code=null, updated_at=datetime('now') where id=?",
    )
    .bind(&id_str)
    .statement()
    .await?;
    tx.query("delete from schedule_native_triggers where schedule_id=?")
        .bind(&id_str)
        .statement()
        .await?;
    tx.commit().await?;

    // Phase 2: confirm retirement, purge material/definition, record operation, delete schedule.
    let mut tx = db.begin().await?;
    tx.query("update schedules set id=id where 0")
        .statement()
        .await?;
    if let Some((key, fingerprint)) = key {
        match public_http::operation_replay(&mut tx, KIND, key, fingerprint).await? {
            Ok(Some(op)) => {
                let data = operation_data(&mut tx, op, true).await?;
                tx.commit().await?;
                return Ok(accepted(data, request));
            }
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }
    let Some(current) = load_schedule(&mut tx, &id_str).await? else {
        return Ok(not_found());
    };
    let Some(def) = load_definition(&mut tx, &id_str).await? else {
        return Ok(unavailable_runtime());
    };
    let armed: Option<String> = tx
        .query("select schedule_id from schedule_native_effective where schedule_id=?")
        .bind(&id_str)
        .scalar()
        .await?;
    let unsealed_fire: Option<i64> = tx
        .query(
            "select fire.operation_id from schedule_native_fires fire
             join operations operation on fire.operation_id = operation.id
             where fire.schedule_id = ?
               and operation.finished_at is null
               and json_extract(operation.state, '$.engine.finished_ms') is null
               and json_extract(operation.state, '$.engine.receipt_plan.steps.start.input.stdin.ciphertext') is null
             limit 1",
        )
        .bind(&id_str)
        .scalar()
        .await?;
    if current.status != "removing" || armed.is_some() || unsealed_fire.is_some() {
        drop(tx);
        mark_remove_failed(&id_str, "schedule.remove_failed").await?;
        return Ok(remove_failed("The Schedule retirement is unconfirmed."));
    }
    let mismatched_material: Option<String> = tx
        .query(
            "select revision from schedule_native_material where schedule_id=? and revision!=? limit 1",
        )
        .bind(&id_str)
        .bind(&def.material_revision)
        .scalar()
        .await?;
    if mismatched_material.is_some() {
        drop(tx);
        mark_remove_failed(&id_str, "schedule.remove_failed").await?;
        return Ok(remove_failed("The Schedule material revision changed."));
    }
    tx.query("delete from schedule_native_material where schedule_id=? and revision=?")
        .bind(&id_str)
        .bind(&def.material_revision)
        .statement()
        .await?;
    tx.query("delete from schedule_native_definitions where schedule_id=? and revision=?")
        .bind(&id_str)
        .bind(&def.revision)
        .statement()
        .await?;
    for sql in [
        "select schedule_id from schedule_native_material where schedule_id=? limit 1",
        "select schedule_id from schedule_native_definitions where schedule_id=? limit 1",
        "select schedule_id from schedule_native_triggers where schedule_id=? limit 1",
    ] {
        let leftover: Option<String> = tx.query(sql).bind(&id_str).scalar().await?;
        if leftover.is_some() {
            drop(tx);
            mark_remove_failed(&id_str, "schedule.remove_failed").await?;
            return Ok(remove_failed("The Schedule retirement is unconfirmed."));
        }
    }
    let last_fire: Option<i64> = tx
        .query(
            "select operation_id from schedule_native_fires where schedule_id=? and sequence=? limit 1",
        )
        .bind(&id_str)
        .bind(def.last_fire_sequence)
        .scalar()
        .await?;

    let input = json!({
        "id": id_str,
        "node_id": current.host_node_id,
        "caller_node_id": caller_node_id,
        "cascade": false,
    });
    let op = schedule_admission::native_record::stage(
        &mut tx,
        schedule_admission::native_record::Completed {
            kind: KIND,
            owner: owner_for(&current.target_type),
            target: current.target_id,
            node: current.host_node_id,
            input: &input,
            request,
            key,
        },
    )
    .await?;
    let retirement = json!({
        "definition_revision": def.revision,
        "material_revision": def.material_revision,
        "last_fire_sequence": def.last_fire_sequence,
        "last_fire_operation": last_fire,
    });
    tx.query(
        "update operations set state=json_set(coalesce(state,'{}'), '$.schedule_retirement', json(?)) where id=?",
    )
    .bind(retirement.to_string())
    .bind(op)
    .statement()
    .await?;
    if crate::broadcast_stage::enabled() {
        schedule_admission::broadcast::stage_deletion(&mut tx, &id_str).await?;
    }
    tx.query("delete from schedules where id=?")
        .bind(&id_str)
        .statement()
        .await?;
    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    Ok(accepted(data, request))
}

async fn admit_swamp(
    id: Uuid,
    caller_node_id: i64,
    key: Option<(&str, &str)>,
    request: &str,
    published: bool,
) -> laravel::Result<Answer> {
    let id_str = id.to_string();
    let db = gateway_db()?;

    let mut tx = db.begin().await?;
    tx.query("update schedules set id=id where 0")
        .statement()
        .await?;
    if let Some((key, fingerprint)) = key {
        match public_http::operation_replay(&mut tx, KIND, key, fingerprint).await? {
            Ok(Some(op)) => {
                let data = operation_data(&mut tx, op, true).await?;
                tx.commit().await?;
                return Ok(accepted(data, request));
            }
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }
    let Some(row) = load_schedule(&mut tx, &id_str).await? else {
        return Ok(not_found());
    };
    tx.query(
        "update schedules set status='removing', failed_step=null, error_code=null, updated_at=datetime('now') where id=?",
    )
    .bind(&id_str)
    .statement()
    .await?;
    tx.commit().await?;

    let response = crate::credential_admission::post(
        swamp_schedule::CONTROL,
        &swamp_schedule::Control::Destroy {
            schedule: id,
            published,
        },
        swamp_schedule::CONTROL_TIMEOUT,
    )
    .await;
    if !response.is_some_and(|reply| reply.status().is_success()) {
        mark_remove_failed(&id_str, "swamp.schedule_publish_unavailable").await?;
        return Ok(publish_unavailable());
    }

    let mut tx = db.begin().await?;
    tx.query("update schedules set id=id where 0")
        .statement()
        .await?;
    if let Some((key, fingerprint)) = key {
        match public_http::operation_replay(&mut tx, KIND, key, fingerprint).await? {
            Ok(Some(op)) => {
                let data = operation_data(&mut tx, op, true).await?;
                tx.commit().await?;
                return Ok(accepted(data, request));
            }
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }
    let input = json!({
        "id": id_str,
        "node_id": row.host_node_id,
        "caller_node_id": caller_node_id,
        "cascade": false,
    });
    let op = schedule_admission::native_record::stage(
        &mut tx,
        schedule_admission::native_record::Completed {
            kind: KIND,
            owner: owner_for(&row.target_type),
            target: row.target_id,
            node: row.host_node_id,
            input: &input,
            request,
            key,
        },
    )
    .await?;
    if crate::broadcast_stage::enabled() {
        schedule_admission::broadcast::stage_deletion(&mut tx, &id_str).await?;
    }
    tx.query("delete from schedules where id=?")
        .bind(&id_str)
        .statement()
        .await?;
    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    Ok(accepted(data, request))
}

#[allow(clippy::too_many_arguments)]
async fn admit_container(
    id: Uuid,
    caller_node_id: i64,
    key: Option<(&str, &str)>,
    request: &str,
    project: &str,
    name: &str,
    directory: &str,
    environment: &str,
    path: &str,
    budget_seconds: i64,
) -> laravel::Result<Answer> {
    let id_str = id.to_string();
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    tx.query("update schedules set id=id where 0")
        .statement()
        .await?;
    if let Some((key, fingerprint)) = key {
        match public_http::operation_replay(&mut tx, KIND, key, fingerprint).await? {
            Ok(Some(op)) => {
                let data = operation_data(&mut tx, op, true).await?;
                tx.commit().await?;
                return Ok(accepted(data, request));
            }
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }
    let Some(row) = load_schedule(&mut tx, &id_str).await? else {
        return Ok(not_found());
    };
    let op = match container_operation::stage(
        &mut tx,
        &container::Schedule {
            id,
            calendar: &row.calendar,
            timeout_seconds: row.timeout_seconds,
        },
        &container::Container {
            project,
            name,
            directory,
            environment,
            path,
        },
        container::Control::Destroy,
        container_operation::Admission {
            instance: row.target_id,
            node: row.host_node_id,
            caller: caller_node_id,
            request,
            key,
            created: false,
            command_sha256: &hex::encode(Sha256::digest(row.command.as_bytes())),
            budget_seconds,
        },
    )
    .await
    {
        Ok(op) => op,
        Err(err) if err.to_string().contains("operation.target_busy") => return Ok(busy()),
        Err(err) => return Err(err),
    };
    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    crate::engine_worker::request_start(op).await;
    Ok(accepted(data, request))
}

#[allow(clippy::too_many_arguments)]
async fn admit_node_swamp(
    id: Uuid,
    key: Option<(&str, &str)>,
    request: &str,
    owner: &str,
    node_id: i64,
    target_id: i64,
    workflow: &str,
    operation_input: &Value,
    fence_key: &str,
) -> laravel::Result<Answer> {
    let id_str = id.to_string();
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    tx.query("update schedules set id=id where 0")
        .statement()
        .await?;
    if let Some((key, fingerprint)) = key {
        match public_http::operation_replay(&mut tx, KIND, key, fingerprint).await? {
            Ok(Some(op)) => {
                let data = operation_data(&mut tx, op, true).await?;
                tx.commit().await?;
                return Ok(accepted(data, request));
            }
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }
    if load_schedule(&mut tx, &id_str).await?.is_none() {
        return Ok(not_found());
    }
    let fence_busy: Option<i64> = tx
        .query(
            "select id from operations where status in ('queued','running','waiting')
             and lock_key=? limit 1",
        )
        .bind(fence_key)
        .scalar()
        .await?;
    if fence_busy.is_some() {
        return Ok(busy());
    }
    let op = tx
        .query(
            "insert into operations (operation_version,kind,target_type,target_id,node_id,
                input,state,child_versions,status,sequence,attempts,triggered_by,request_id,
                idempotency_key,idempotency_fingerprint,created_at,updated_at)
             values (1,?,?,?,?,?,'[]','[]','queued',1,0,'operator',?,?,?,datetime('now'),datetime('now')) returning id",
        )
        .bind(KIND)
        .bind(owner)
        .bind(target_id)
        .bind(node_id)
        .bind(operation_input.to_string())
        .bind(request)
        .bind(key.map(|(k, _)| k))
        .bind(key.map(|(_, f)| f))
        .insert_returning_id()
        .await?
        .ok_or_else(|| laravel::abort_with(500, "schedule.operation_missing"))?;
    committed_operation(&mut tx, op, true, true).await?;
    let state = json!({"swamp_start": {"key": format!("operation:{op}"), "workflow": workflow}});
    public_http::stage_native_start(&mut tx, op, &state).await?;
    tx.query(
        "update schedules set status='removing', failed_step=null, error_code=null, updated_at=datetime('now') where id=?",
    )
    .bind(&id_str)
    .statement()
    .await?;
    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    Ok(accepted(data, request))
}

fn accepted(data: Value, request: &str) -> Answer {
    (
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request}}),
        None,
    )
}

fn not_found() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!({}),
    )
}

fn busy() -> Answer {
    error(
        StatusCode::CONFLICT,
        "operation.target_busy",
        "Another Operation owns this target.",
        json!({}),
    )
}

fn unavailable_runtime() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "swamp.schedule_publish_unavailable",
        "The Schedule runtime is unavailable.",
        json!({}),
    )
}

fn publish_unavailable() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "swamp.schedule_publish_unavailable",
        "Swamp did not confirm the Schedule workflow change.",
        json!({}),
    )
}

fn remove_failed(message: &str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "schedule.remove_failed",
        message,
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cron_destroy_retires_material_records_retirement_and_supports_replay()
    -> laravel::Result<()> {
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
                "create table nodes (id integer primary key, name text)",
                "create table schedules (id text primary key, name text, target_type text, target_id integer, host_node_id integer, trigger text, runtime_owner text, status text, desired_timer_state text, calendar text, command text, timeout_seconds integer, failed_step text, error_code text, updated_at text)",
                "create table schedule_native_definitions (schedule_id text primary key, revision text, material_revision text, command_sha256 text, trigger_epoch integer, last_fire_sequence integer)",
                "create table schedule_native_material (schedule_id text, revision text, wrapped_key text, content text)",
                "create table schedule_native_triggers (schedule_id text primary key, definition_revision text, epoch integer)",
                "create view schedule_native_effective as select * from schedule_native_triggers",
                "create table schedule_native_fires (schedule_id text, sequence integer, operation_id integer)",
                "create table operations (id integer primary key autoincrement, operation_version integer, kind text, target_type text, target_id integer, node_id integer, parent_operation_id integer, lock_key text, input text, state text, child_versions text, result text, status text, sequence integer, attempts integer, triggered_by text, request_id text, idempotency_key text, idempotency_fingerprint text, current_step text, failed_step text, error_code text, started_at text, finished_at text, cancel_requested_at text, created_at text, updated_at text)",
                "create table operation_idempotency_aliases (operation_id integer, kind text, key text, fingerprint text)",
                "create table rust_firewall_notices (type text, fleet integer, notice text)",
                "create table rust_broadcast_outbox (id integer primary key autoincrement, event text, channel text, snapshot text)",
                "insert into nodes values (2, 'app-dev')",
                "insert into schedules values ('55555555-5555-4555-8555-555555555555','nightly','App\\Models\\Node',2,2,'swamp','rust_schedule_v1','active','enabled','@daily','',120,null,null,datetime('now'))",
                "insert into schedule_native_definitions values ('55555555-5555-4555-8555-555555555555','def-rev','mat-rev','abc',1,2)",
                "insert into schedule_native_material values ('55555555-5555-4555-8555-555555555555','mat-rev','wk','ct')",
                "insert into schedule_native_triggers values ('55555555-5555-4555-8555-555555555555','def-rev',1)",
                "insert into schedule_native_fires values ('55555555-5555-4555-8555-555555555555',2,99)",
            ] {
                db.query(sql).statement().await?;
            }
            let id = Uuid::parse_str("55555555-5555-4555-8555-555555555555").unwrap();
            let (status, body, _) = admit_cron(id, 2, Some(("del-k1", "del-fp1")), "req-1").await?;
            assert_eq!(status, StatusCode::ACCEPTED);
            assert_eq!(body["data"]["kind"], "schedule.destroy");
            assert_eq!(body["data"]["status"], "succeeded");
            assert_eq!(
                db.query("select count(*) from schedules where id=?")
                    .bind(id.to_string())
                    .scalar::<i64>()
                    .await?,
                Some(0)
            );
            assert_eq!(
                db.query("select count(*) from schedule_native_material")
                    .scalar::<i64>()
                    .await?,
                Some(0)
            );
            assert_eq!(
                db.query("select json_extract(state, '$.schedule_retirement.last_fire_operation') from operations where id=?")
                    .bind(body["data"]["id"].as_i64().unwrap())
                    .scalar::<i64>()
                    .await?,
                Some(99)
            );
            // Post-deletion replay returns same operation.
            let (replay_status, replay_body, _) =
                admit_cron(id, 2, Some(("del-k1", "del-fp1")), "req-2").await?;
            assert_eq!(replay_status, StatusCode::ACCEPTED);
            assert_eq!(replay_body["data"]["id"], body["data"]["id"]);
            Ok(())
        })
        .await
    }
}
