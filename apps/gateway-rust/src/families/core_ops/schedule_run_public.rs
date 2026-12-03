//! Public Schedule manual run across development containers, deferred migrations,
//! Rust receipt-bound transient invocations, and Swamp workflows.

use std::net::SocketAddr;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, OriginalUri, Path},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::activity_target::{Subject, Target as ActivityTarget};
use crate::{
    activity_http::{Answer, active_peer, error, gateway_db, request_id, respond},
    credential_admission::{self, Operation, Replay, Request},
    firewall::operation_data,
    firewall_notices::committed_operation,
    public_http::{self, CommandAudit},
    schedule_admission::{
        self, container, container_operation,
        run_target::{self, Target},
    },
};

const KIND: &str = "schedule.run";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TransientRunInput {
    pub(crate) schedule_id: Uuid,
    pub(crate) owner: String,
    pub(crate) node_id: i64,
    pub(crate) target_id: i64,
    pub(crate) operation_input: Value,
    pub(crate) boot_id: String,
    pub(crate) user: String,
    pub(crate) uid: i64,
    pub(crate) gid: i64,
    pub(crate) shell: String,
    pub(crate) working_directory: String,
    pub(crate) login_shell: bool,
    pub(crate) profile_sha256: String,
    pub(crate) recipient_digest: String,
    pub(crate) recipient_public_b64: String,
    pub(crate) budget_seconds: i64,
    pub(crate) native_cron: bool,
}

#[derive(laravel::db::FromRow)]
struct Schedule {
    target_id: i64,
    host_node_id: i64,
    status: String,
    calendar: String,
    command: String,
    timeout_seconds: i64,
}

pub(super) async fn public_run(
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
    let audit = match CommandAudit::start("schedule:run", &request, peer, &uri, &json!([])).await {
        Ok(audit) => audit,
        Err(failure) => {
            public_http::report_failure(
                &request,
                "schedule:run",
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
                    "schedule:run",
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
        tracing::error!("Schedule run Activity completion failed");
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
    if let Some(bound) = ActivityTarget::Schedule(route_id).subject().await {
        *subject = Some(bound);
    }
    if let Err(answer) = super::reject_multipart(headers) {
        return Ok(answer);
    }
    let Ok(id) = Uuid::parse_str(route_id) else {
        return Ok(not_found());
    };
    if id.to_string() != route_id {
        return Ok(not_found());
    }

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

    let target = match run_target::fetch(id, caller.id).await {
        Ok(target) => target,
        Err(answer) => return Ok(answer),
    };
    let key = identity
        .as_ref()
        .map(|value| (value.key.as_str(), value.fingerprint.as_str()));

    match target {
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
            .await
        }
        Target::DeferredMigration {
            migration_id,
            node_id,
            target_id,
        } => {
            admit_deferred(
                id,
                caller.id,
                key,
                request,
                migration_id,
                node_id,
                target_id,
            )
            .await
        }
        Target::RustTransient {
            owner,
            node_id,
            target_id,
            operation_input,
            boot_id,
            user,
            uid,
            gid,
            shell,
            working_directory,
            login_shell,
            profile_sha256,
            recipient_digest,
            recipient_public_b64,
            budget_seconds,
            native_cron,
        } => {
            let reply = credential_admission::send(&Request {
                request_id: request.to_owned(),
                caller: caller.id,
                replay: identity.map(|value| Replay {
                    key: value.key,
                    fingerprint: value.fingerprint,
                }),
                operation: Operation::ScheduleTransientRun {
                    input: TransientRunInput {
                        schedule_id: id,
                        owner,
                        node_id,
                        target_id,
                        operation_input,
                        boot_id,
                        user,
                        uid,
                        gid,
                        shell,
                        working_directory,
                        login_shell,
                        profile_sha256,
                        recipient_digest,
                        recipient_public_b64,
                        budget_seconds,
                        native_cron,
                    },
                },
            })
            .await;
            Ok(reply.unwrap_or_else(unavailable_runtime))
        }
        Target::SwampRun {
            owner,
            node_id,
            target_id,
            workflow,
            operation_input,
            fence_key,
        } => {
            admit_swamp_run(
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
            .await
        }
    }
}

/// Runs inside the private key-holding engine worker via credential_admission.
pub(crate) async fn commit_transient(
    request: &str,
    replay: Option<Replay>,
    input: TransientRunInput,
) -> laravel::Result<Answer> {
    let id_str = input.schedule_id.to_string();
    let key = replay
        .as_ref()
        .map(|value| (value.key.as_str(), value.fingerprint.as_str()));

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
    if row.status != "active" {
        return Ok(error(
            StatusCode::CONFLICT,
            "schedule.state_invalid",
            "The Schedule cannot run in its current state.",
            json!({}),
        ));
    }
    if row.host_node_id != input.node_id {
        return Ok(error(
            StatusCode::CONFLICT,
            "schedule.target_unavailable",
            "The Schedule placement changed before admission.",
            json!({}),
        ));
    }
    let fence_busy: Option<i64> = tx
        .query(
            "select id from operations where status in ('queued','running','waiting')
             and lock_key=? limit 1",
        )
        .bind(format!("schedule:{id_str}"))
        .scalar()
        .await?;
    if fence_busy.is_some() {
        return Ok(busy());
    }

    let command = if input.native_cron {
        let Some(opened) = crate::schedule_material::open_stored(&mut tx, &id_str).await? else {
            return Ok(unavailable_runtime());
        };
        opened
    } else {
        Zeroizing::new(row.command.clone())
    };
    let expected_hash = input.operation_input["command_hash"]
        .as_str()
        .unwrap_or_default();
    let actual_hash = hex::encode(Sha256::digest(command.as_bytes()));
    if actual_hash != expected_hash {
        return Ok(error(
            StatusCode::CONFLICT,
            "schedule.target_unavailable",
            "The Schedule command changed before admission.",
            json!({}),
        ));
    }

    let mut launch_bytes = [0_u8; 16];
    if getrandom::fill(&mut launch_bytes).is_err() {
        return Ok(unavailable_runtime());
    }
    let launch = hex::encode(launch_bytes);
    let fence = format!("schedule-run:{launch}");

    let op = tx
        .query(
            "insert into operations (operation_version,kind,target_type,target_id,node_id,lock_key,
                input,state,child_versions,status,sequence,attempts,triggered_by,request_id,
                idempotency_key,idempotency_fingerprint,created_at,updated_at)
             values (1,?,?,?,?,?,?,'[]','[]','queued',1,0,'operator',?,?,?,datetime('now'),datetime('now')) returning id",
        )
        .bind(KIND)
        .bind(&input.owner)
        .bind(input.target_id)
        .bind(input.node_id)
        .bind(&fence)
        .bind(input.operation_input.to_string())
        .bind(request)
        .bind(key.map(|(k, _)| k))
        .bind(key.map(|(_, f)| f))
        .insert_returning_id()
        .await?
        .ok_or_else(|| laravel::abort_with(500, "schedule.operation_missing"))?;

    let unit = format!("orbit-schedule-run-{launch}.service");
    let mut start_input = json!({
        "unit": unit,
        "launch_id": launch,
        "boot_id": input.boot_id,
        "profile": if input.login_shell { "schedule-login" } else { "schedule-nonlogin" },
        "profile_sha256": input.profile_sha256,
        "account": {
            "user": input.user,
            "uid": input.uid,
            "gid": input.gid,
            "shell": input.shell,
        },
        "working_directory": input.working_directory,
        "runtime_seconds": row.timeout_seconds,
        "journal_identifier": format!("orbit-schedule-{id_str}"),
        "budget_ms": 3000,
        "stdin": {
            "recipient": input.recipient_digest,
            "command_sha256": expected_hash,
            "ciphertext": Value::Null,
        },
    });
    let sealed_envelope = json!({
        "context": {
            "action": "systemd.transient.exec.start",
            "step": format!("{op}:start"),
            "node": input.node_id.to_string(),
            "input": start_input,
        },
        "command": command.as_str(),
    });
    let plain = Zeroizing::new(serde_json::to_vec(&sealed_envelope)?);
    let Ok(sealed_b64) = orbit_executor_core::seal::seal(&input.recipient_public_b64, &plain)
    else {
        return Ok(unavailable_runtime());
    };
    start_input["stdin"]["ciphertext"] = json!({
        "blob": {
            "base64": STANDARD.encode(sealed_b64.as_bytes()),
        }
    });

    let steps = json!({
        "start": {
            "action": "systemd.transient.exec.start",
            "node": input.node_id,
            "input": start_input,
            "receipt_expect": {"boot_id": input.boot_id, "launch_id": launch},
        },
        "observe": {
            "action": "systemd.transient.exec.read",
            "node": input.node_id,
            "input": {"unit": unit, "launch_id": launch, "boot_id": input.boot_id, "budget_ms": 3000},
            "expect": {"launch_id": launch},
            "cleanup_after": "start",
            "resend_ms": 1000,
        },
        "retire": {
            "action": "systemd.transient.exec.stop",
            "node": input.node_id,
            "input": {"unit": unit, "launch_id": launch, "boot_id": input.boot_id, "budget_ms": 8000},
            "receipt_expect": {"state": "stopped"},
            "cleanup_after": "observe",
            "when": {
                "step": "observe",
                "expect": {"launch_id": launch},
                "expect_one_of": {"state": ["running", "exited", "timed_out", "signalled"]},
            },
            "input_from": {"step": "observe", "field": "invocation_id", "target": "invocation_id"},
        },
    });

    let target_str = input.node_id.to_string();
    for (name, action, after, resend_ms) in [
        ("start", "systemd.transient.exec.start", "[]", 10_000_i64),
        (
            "observe",
            "systemd.transient.exec.read",
            r#"["start"]"#,
            1_000_i64,
        ),
        (
            "retire",
            "systemd.transient.exec.stop",
            r#"["observe"]"#,
            10_000_i64,
        ),
    ] {
        tx.query(
            "insert into operation_engine_steps (operation_id,name,node_id,action,target,\"after\",
                status,sends,budget_ms,resend_ms,optional,success,created_at,updated_at)
             values (?,?,?,?,?,?,'pending',0,180000,?,0,'output',datetime('now'),datetime('now'))",
        )
        .bind(op)
        .bind(name)
        .bind(input.node_id)
        .bind(action)
        .bind(&target_str)
        .bind(after)
        .bind(resend_ms)
        .statement()
        .await?;
    }

    let now = crate::engine::now_ms();
    let budget = input.budget_seconds.max(1);
    let deadline = now + budget * 1000;
    let state = json!({
        "swamp_run_id": format!("engine-{op}"),
        "engine": {
            "owner": "rust",
            "start_pending": true,
            "admitted_ms": now,
            "budget_seconds": budget,
            "deadline_ms": deadline,
            "receipt_plan": {
                "kind": KIND,
                "fence": fence,
                "steps": steps,
            },
        },
    });
    tx.query("update operations set state=? where id=?")
        .bind(state.to_string())
        .bind(op)
        .statement()
        .await?;

    if input.native_cron {
        let updated = tx
            .query(
                "update schedule_native_definitions set last_fire_sequence=last_fire_sequence+1 where schedule_id=?",
            )
            .bind(&id_str)
            .statement()
            .await?;
        if updated.rows_affected() != 1 {
            return Ok(unavailable_runtime());
        }
        let seq: Option<i64> = tx
            .query("select last_fire_sequence from schedule_native_definitions where schedule_id=?")
            .bind(&id_str)
            .scalar()
            .await?;
        let Some(seq) = seq else {
            return Ok(unavailable_runtime());
        };
        tx.query(
            "insert into schedule_native_fires (schedule_id,sequence,trigger_epoch,due_at,operation_id,disposition)
             values (?,?,null,null,?,'admitted')",
        )
        .bind(&id_str)
        .bind(seq)
        .bind(op)
        .statement()
        .await?;
    }

    committed_operation(&mut tx, op, true, true).await?;
    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    if crate::engine::publish_start(op).await.is_err() {
        tracing::warn!(op, "Schedule run start publication is pending");
    }
    Ok(accepted(data, request))
}

async fn load_schedule(
    tx: &mut laravel::db::AnyTransaction<'_>,
    id: &str,
) -> laravel::Result<Option<Schedule>> {
    tx.query(
        "select target_id, host_node_id, status, calendar, command, timeout_seconds
         from schedules where id=?",
    )
    .bind(id)
    .select_one_as::<Schedule>()
    .await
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
        container::Control::Run,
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

async fn admit_deferred(
    id: Uuid,
    caller_node_id: i64,
    key: Option<(&str, &str)>,
    request: &str,
    migration_id: i64,
    node_id: i64,
    target_id: i64,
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
    let input = json!({
        "id": id_str,
        "caller_node_id": caller_node_id,
        "deferred_instance_migration": migration_id,
    });
    let op = tx
        .query(
            "insert into operations (operation_version,kind,target_type,target_id,node_id,
                input,state,child_versions,status,sequence,attempts,triggered_by,request_id,
                idempotency_key,idempotency_fingerprint,created_at,updated_at)
             values (1,?,'instance_schedules',?,?,?,'[]','[]','waiting',2,0,'operator',?,?,?,datetime('now'),datetime('now')) returning id",
        )
        .bind(KIND)
        .bind(target_id)
        .bind(node_id)
        .bind(input.to_string())
        .bind(request)
        .bind(key.map(|(k, _)| k))
        .bind(key.map(|(_, f)| f))
        .insert_returning_id()
        .await?
        .ok_or_else(|| laravel::abort_with(500, "schedule.operation_missing"))?;
    committed_operation(&mut tx, op, true, true).await?;
    let data = operation_data(&mut tx, op, false).await?;
    tx.commit().await?;
    Ok(accepted(data, request))
}

#[allow(clippy::too_many_arguments)]
async fn admit_swamp_run(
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
    let Some(row) = load_schedule(&mut tx, &id_str).await? else {
        return Ok(not_found());
    };
    if row.status != "active" {
        return Ok(error(
            StatusCode::CONFLICT,
            "schedule.state_invalid",
            "The Schedule cannot run in its current state.",
            json!({}),
        ));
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
