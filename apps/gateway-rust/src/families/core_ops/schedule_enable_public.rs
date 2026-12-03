//! Public Schedule activation across Rust native cron, Swamp workflows,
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

use crate::{
    activity_http::{Answer, active_peer, error, gateway_db, request_id, respond},
    firewall::operation_data,
    firewall_notices::committed_operation,
    public_http::{self, CommandAudit},
    schedule_admission::{
        self, container, container_operation,
        enable_target::{self, Target},
    },
    swamp_schedule,
};

const KIND: &str = "schedule.enable";

#[derive(laravel::db::FromRow)]
struct Schedule {
    name: String,
    target_type: String,
    target_id: i64,
    host_node_id: i64,
    runtime_owner: Option<String>,
    status: String,
    desired_timer_state: String,
    calendar: String,
    command: String,
    timeout_seconds: i64,
}

pub(super) async fn public_enable(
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
    let audit = match CommandAudit::start("schedule:enable", &request, peer, &uri, &json!([])).await
    {
        Ok(audit) => audit,
        Err(failure) => {
            public_http::report_failure(
                &request,
                "schedule:enable",
                status,
                Some("gateway.unhandled"),
                Some(&failure),
            );
            return respond(status, &request, internal().1);
        }
    };
    let (status, body, _) = match public_admit(peer, &id, &headers, &bytes, &request).await {
        Ok(answer) => answer,
        Err(failure) => {
            public_http::report_failure(
                &request,
                "schedule:enable",
                status,
                Some("gateway.unhandled"),
                Some(&failure),
            );
            internal()
        }
    };
    if audit.finish(None, status.as_u16(), &body).await.is_err() {
        tracing::error!("Schedule activate Activity completion failed");
    }
    respond(status, &request, body)
}

async fn public_admit(
    peer: SocketAddr,
    route_id: &str,
    headers: &HeaderMap,
    bytes: &[u8],
    request: &str,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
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
    let mut tx = gateway_db()?.begin().await?;
    if let Err(answer) =
        schedule_admission::check(&mut tx, &caller, Some(route_id), None, &Value::Null).await?
    {
        return Ok(answer);
    }
    let identity =
        match public_http::operation_identity(headers, bytes, &json!({"schedule": route_id})) {
            Ok(identity) => identity,
            Err(answer) => return Ok(answer),
        };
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

    let target = match enable_target::fetch(id, caller.id).await {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };
    let key = identity
        .as_ref()
        .map(|value| (value.key.as_str(), value.fingerprint.as_str()));

    let answer = match target {
        Target::Cron => admit_cron(id, caller.id, key, request).await?,
        Target::SwampTrigger => admit_swamp_trigger(id, caller.id, key, request).await?,
        Target::SwampPublish {
            node_id,
            target_type,
            user,
            working_directory,
            shell,
            login_shell,
            container,
            production_control,
            ssh_execution,
        } => {
            admit_swamp_publish(
                id,
                caller.id,
                key,
                request,
                node_id,
                &target_type,
                &user,
                &working_directory,
                &shell,
                login_shell,
                container,
                production_control,
                ssh_execution,
            )
            .await?
        }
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
        Target::HostControl {
            node_id,
            target_type,
            operation_input,
            fence_key,
        } => {
            admit_host_control(
                id,
                key,
                request,
                node_id,
                &target_type,
                &operation_input,
                &fence_key,
            )
            .await?
        }
        Target::NodeSwamp {
            node_id,
            target_type,
            workflow,
            operation_input,
            fence_key,
        } => {
            admit_node_swamp(
                id,
                key,
                request,
                node_id,
                &target_type,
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
        "select name, target_type, target_id, host_node_id, runtime_owner, status,
            desired_timer_state, calendar, command, timeout_seconds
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

async fn admit_cron(
    id: Uuid,
    caller_node_id: i64,
    key: Option<(&str, &str)>,
    request: &str,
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
    if row.status != "active" || row.runtime_owner.as_deref() != Some("rust_schedule_v1") {
        return Ok(error(
            StatusCode::CONFLICT,
            "schedule.state_invalid",
            "Only an active native Schedule can change its trigger.",
            json!({}),
        ));
    }
    let command_hash: Option<String> = tx
        .query("select command_sha256 from schedule_native_definitions where schedule_id=?")
        .bind(&id_str)
        .scalar()
        .await?;
    let Some(command_hash) = command_hash else {
        return Ok(unavailable_runtime());
    };
    if schedule_admission::trigger::arm(&mut tx, &id_str, &row.calendar)
        .await
        .is_err()
    {
        return Ok(unavailable_runtime());
    }
    let input = json!({
        "id": id_str,
        "node_id": row.host_node_id,
        "caller_node_id": caller_node_id,
        "calendar": row.calendar,
        "timeout_seconds": row.timeout_seconds,
        "desired": row.desired_timer_state,
        "command_hash": command_hash,
        "command": {"$secret": "schedule.command", "id": row.target_id},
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
    tx.query(
        "update schedules set desired_timer_state='enabled', updated_at=datetime('now') where id=?",
    )
    .bind(&id_str)
    .statement()
    .await?;
    let armed: Option<String> = tx
        .query("select schedule_id from schedule_native_effective where schedule_id=?")
        .bind(&id_str)
        .scalar()
        .await?;
    if armed.is_none() {
        return Ok(unavailable_runtime());
    }
    if crate::broadcast_stage::enabled() {
        schedule_admission::broadcast::stage_record(&mut tx, &id_str, false).await?;
    }
    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    Ok(accepted(data, request))
}

async fn admit_swamp_trigger(
    id: Uuid,
    caller_node_id: i64,
    key: Option<(&str, &str)>,
    request: &str,
) -> laravel::Result<Answer> {
    let id_str = id.to_string();
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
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
    tx.commit().await?;

    let response = crate::credential_admission::post(
        swamp_schedule::CONTROL,
        &swamp_schedule::Control::SetTrigger {
            schedule: id,
            calendar: row.calendar.clone(),
        },
        swamp_schedule::CONTROL_TIMEOUT,
    )
    .await;
    match response {
        Some(response) if response.status().is_success() => {}
        Some(response) if response.status() == StatusCode::UNPROCESSABLE_ENTITY => {
            return Ok(calendar_invalid());
        }
        _ => return Ok(publish_unavailable()),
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
    let command_hash = hex::encode(Sha256::digest(row.command.as_bytes()));
    let input = json!({
        "id": id_str,
        "node_id": row.host_node_id,
        "caller_node_id": caller_node_id,
        "calendar": row.calendar,
        "timeout_seconds": row.timeout_seconds,
        "desired": row.desired_timer_state,
        "command_hash": command_hash,
        "command": {"$secret": "schedule.command", "id": row.target_id},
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
    tx.query(
        "update schedules set desired_timer_state='enabled', updated_at=datetime('now') where id=?",
    )
    .bind(&id_str)
    .statement()
    .await?;
    if crate::broadcast_stage::enabled() {
        schedule_admission::broadcast::stage_record(&mut tx, &id_str, false).await?;
    }
    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    Ok(accepted(data, request))
}

#[allow(clippy::too_many_arguments)]
async fn admit_swamp_publish(
    id: Uuid,
    caller_node_id: i64,
    key: Option<(&str, &str)>,
    request: &str,
    node_id: i64,
    target_type: &str,
    user: &str,
    working_directory: &str,
    shell: &str,
    login_shell: bool,
    container: Option<Value>,
    production_control: Option<Value>,
    ssh_execution: Value,
) -> laravel::Result<Answer> {
    let id_str = id.to_string();
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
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
    tx.commit().await?;

    let owner = owner_for(target_type);
    let command_hash = hex::encode(Sha256::digest(row.command.as_bytes()));
    let content = super::schedule_create::build_workflow_content(
        &id_str,
        &row.name,
        owner,
        row.target_id,
        node_id,
        &command_hash,
        row.timeout_seconds,
        user,
        working_directory,
        shell,
        login_shell,
        container,
        production_control,
        ssh_execution,
    );
    let response = crate::credential_admission::post(
        swamp_schedule::CONTROL,
        &swamp_schedule::Control::Publish {
            schedule: id,
            workflow: None,
            content,
            command: row.command.clone(),
            calendar: Some(row.calendar.clone()),
        },
        swamp_schedule::CONTROL_TIMEOUT,
    )
    .await;
    let workflow_id = match response {
        Some(response) if response.status().is_success() => response
            .json::<Value>()
            .await
            .ok()
            .and_then(|value| value["workflow"].as_str().map(str::to_owned)),
        Some(response) if response.status() == StatusCode::UNPROCESSABLE_ENTITY => {
            return Ok(calendar_invalid());
        }
        _ => None,
    };
    let Some(workflow_id) = workflow_id else {
        return Ok(publish_unavailable());
    };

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
        "calendar": row.calendar,
        "timeout_seconds": row.timeout_seconds,
        "desired": row.desired_timer_state,
        "command_hash": command_hash,
        "command": {"$secret": "schedule.command", "id": row.target_id},
    });
    let op = schedule_admission::native_record::stage(
        &mut tx,
        schedule_admission::native_record::Completed {
            kind: KIND,
            owner,
            target: row.target_id,
            node: row.host_node_id,
            input: &input,
            request,
            key,
        },
    )
    .await?;
    tx.query(
        "update schedules set swamp_workflow_id=?, desired_timer_state='enabled', updated_at=datetime('now') where id=?",
    )
    .bind(&workflow_id)
    .bind(&id_str)
    .statement()
    .await?;
    if crate::broadcast_stage::enabled() {
        schedule_admission::broadcast::stage_record(&mut tx, &id_str, false).await?;
    }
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
        container::Control::Enable,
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
    if crate::engine::publish_start(op).await.is_err() {
        tracing::warn!(op, "Schedule start publication is pending");
    }
    Ok(accepted(data, request))
}

async fn check_schedule_fence(
    tx: &mut laravel::db::AnyTransaction<'_>,
    fence_key: &str,
) -> laravel::Result<bool> {
    let busy: Option<i64> = tx
        .query(
            "select id from operations where status in ('queued','running','waiting')
             and lock_key=? limit 1",
        )
        .bind(fence_key)
        .scalar()
        .await?;
    Ok(busy.is_some())
}

async fn admit_host_control(
    id: Uuid,
    key: Option<(&str, &str)>,
    request: &str,
    node_id: i64,
    target_type: &str,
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
    let Some(row) = load_schedule(&mut tx, &id_str).await? else {
        return Ok(not_found());
    };
    if check_schedule_fence(&mut tx, fence_key).await? {
        return Ok(busy());
    }
    let op = tx
        .query(
            "insert into operations (operation_version,kind,target_type,target_id,node_id,lock_key,
                input,state,child_versions,status,sequence,attempts,triggered_by,request_id,
                idempotency_key,idempotency_fingerprint,created_at,updated_at)
             values (1,?,?,?,?,?,?,'[]','[]','queued',1,0,'operator',?,?,?,datetime('now'),datetime('now')) returning id",
        )
        .bind(KIND)
        .bind(target_type)
        .bind(row.target_id)
        .bind(node_id)
        .bind(fence_key)
        .bind(operation_input.to_string())
        .bind(request)
        .bind(key.map(|(k, _)| k))
        .bind(key.map(|(_, f)| f))
        .insert_returning_id()
        .await?
        .ok_or_else(|| laravel::abort_with(500, "schedule.operation_missing"))?;
    let step_target = format!("{node_id}:schedule-{id_str}");
    tx.query(
        "insert into operation_engine_steps (operation_id,name,node_id,action,target,\"after\",
            status,sends,budget_ms,resend_ms,on_failure,optional,success,created_at,updated_at)
         values (?,?,?,?,?,'[]','pending',0,60000,10000,0,0,'output',datetime('now'),datetime('now'))",
    )
    .bind(op)
    .bind(super::schedule_enable::STEP)
    .bind(node_id)
    .bind(super::schedule_enable::ACTION)
    .bind(&step_target)
    .statement()
    .await?;
    let state = json!({
        "swamp_run_id": format!("engine-{op}"),
        "engine": {
            "started_ms": crate::engine::now_ms(),
            "finished_ms": null,
            "owner": "rust",
            "plan": "schedule.first-timer-enable",
        },
    });
    tx.query("update operations set state=? where id=?")
        .bind(state.to_string())
        .bind(op)
        .statement()
        .await?;
    committed_operation(&mut tx, op, true, true).await?;
    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    if crate::engine::publish_start(op).await.is_err() {
        tracing::warn!(op, "Schedule start publication is pending");
    }
    Ok(accepted(data, request))
}

#[allow(clippy::too_many_arguments)]
async fn admit_node_swamp(
    id: Uuid,
    key: Option<(&str, &str)>,
    request: &str,
    node_id: i64,
    target_type: &str,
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
    let Some(row) = load_schedule(&mut tx, &id_str).await? else {
        return Ok(not_found());
    };
    if check_schedule_fence(&mut tx, fence_key).await? {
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
        .bind(target_type)
        .bind(row.target_id)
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

fn calendar_invalid() -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "schedule.calendar_invalid",
        "The Schedule calendar expression was rejected by Swamp.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cron_enable_arms_trigger_records_operation_and_stages_broadcast() -> laravel::Result<()>
    {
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
                "create table schedules (id text primary key, name text, target_type text, target_id integer, host_node_id integer, trigger text, runtime_owner text, status text, desired_timer_state text, calendar text, command text, timeout_seconds integer, failed_step text, error_code text, last_run_at text, last_run_status text, updated_at text)",
                "create table schedule_native_definitions (schedule_id text primary key, revision text, material_revision text, command_sha256 text, trigger_epoch integer)",
                "create table schedule_native_material (schedule_id text, revision text, wrapped_key text, content text)",
                "create table schedule_native_lease (id integer primary key, epoch integer, expires_at integer)",
                "create table schedule_native_triggers (schedule_id text primary key, definition_revision text, epoch integer, enabled_after integer, cursor integer, next_due integer)",
                "create view schedule_native_effective as select * from schedule_native_triggers",
                "create table nodes (id integer primary key, name text)",
                "create table operations (id integer primary key autoincrement, operation_version integer, kind text, target_type text, target_id integer, node_id integer, parent_operation_id integer, lock_key text, input text, state text, child_versions text, result text, status text, sequence integer, attempts integer, triggered_by text, request_id text, idempotency_key text, idempotency_fingerprint text, current_step text, failed_step text, error_code text, started_at text, finished_at text, cancel_requested_at text, created_at text, updated_at text)",
                "create table operation_idempotency_aliases (operation_id integer, kind text, key text, fingerprint text)",
                "create table rust_firewall_notices (type text, fleet integer, notice text)",
                "create table rust_broadcast_outbox (id integer primary key autoincrement, event text, channel text, snapshot text)",
                "insert into nodes values (2, 'app-dev')",
                "insert into schedules values ('11111111-1111-4111-8111-111111111111','nightly','App\\Models\\Node',2,2,'swamp','rust_schedule_v1','active','disabled','@daily','',120,null,null,null,null,datetime('now'))",
                "insert into schedule_native_definitions values ('11111111-1111-4111-8111-111111111111','rev1','mat1','abc123',1)",
                "insert into schedule_native_lease values (1,1,unixepoch()+3600)",
            ] {
                db.query(sql).statement().await?;
            }
            let id = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
            let (status, body, _) = admit_cron(id, 2, Some(("k1", "fp1")), "req-1").await?;
            assert_eq!(status, StatusCode::ACCEPTED);
            assert_eq!(body["data"]["kind"], "schedule.enable");
            assert_eq!(body["data"]["status"], "succeeded");
            assert_eq!(
                db.query("select desired_timer_state from schedules where id=?")
                    .bind(id.to_string())
                    .scalar::<String>()
                    .await?
                    .as_deref(),
                Some("enabled")
            );
            assert_eq!(
                db.query("select epoch from schedule_native_triggers where schedule_id=?")
                    .bind(id.to_string())
                    .scalar::<i64>()
                    .await?,
                Some(2)
            );
            // Replay returns same operation id.
            let (replay_status, replay_body, _) =
                admit_cron(id, 2, Some(("k1", "fp1")), "req-2").await?;
            assert_eq!(replay_status, StatusCode::ACCEPTED);
            assert_eq!(replay_body["data"]["id"], body["data"]["id"]);
            Ok(())
        })
        .await
    }
}
