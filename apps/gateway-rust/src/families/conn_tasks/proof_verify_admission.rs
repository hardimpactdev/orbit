//! Public admission and worker commit for `POST /api/v1/proof/verify` (`proof.verify`).

use std::net::SocketAddr;

use laravel::{
    axum::{
        body::Bytes,
        extract::{ConnectInfo, FromRequest, Request as HttpRequest},
        http::{HeaderMap, HeaderValue, StatusCode},
        response::{IntoResponse, Response},
    },
    db::AnyTransaction,
    routing::Routing,
};
use serde_json::{Map, Value, json};

use crate::{
    activity_http::{self, Answer, NodeRow, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    engine, firewall, firewall_notices, firewall_swamp,
    public_http::{
        CommandAudit, PublicInput, operation_fingerprint_preserving_fractions,
        replay_operation_answer, required_idempotency_key,
    },
};

const KIND: &str = "proof.verify";
const COMMAND: &str = "proof";
const WORKFLOW: &str = "proof-fleet-verify";
const WORKSPACE_ROOT: &str = "/srv/workspace";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/proof/verify", verify);
    });
}

async fn verify(ConnectInfo(peer): ConnectInfo<SocketAddr>, request: HttpRequest) -> Response {
    let request_id = activity_http::request_id(request.headers());
    let id = request_id.clone();
    laravel::task::spawn(async move {
        let uri = request.uri().clone();
        let mut audit = match CommandAudit::start(COMMAND, &id, peer, &uri, &json!({})).await {
            Ok(audit) => audit,
            Err(error) => return activity_http::gateway_response(COMMAND, &id, Err(error)),
        };
        let headers = request.headers().clone();
        let body = match Bytes::from_request(request, &()).await {
            Ok(body) => body,
            Err(error) => {
                let mut response = error.into_response();
                if audit
                    .finish_gateway(response.status().as_u16(), &Value::Null)
                    .await
                    .is_err()
                {
                    tracing::error!("Proof verify Activity completion failed");
                }
                if let Ok(value) = HeaderValue::from_str(&id) {
                    response.headers_mut().insert("x-orbit-request-id", value);
                }
                return response;
            }
        };
        let input = PublicInput::from_http(&headers, &uri, body);
        audit.record_input(&input.fields);
        let (status, body, _) = prepare(peer, &headers, &input.bytes, &id)
            .await
            .unwrap_or_else(|_| internal());
        if audit.finish_gateway(status.as_u16(), &body).await.is_err() {
            tracing::error!("Proof verify Activity completion failed");
        }
        activity_http::respond(status, &id, body)
    })
    .await
    .unwrap_or_else(|_| {
        let (status, body, _) = internal();
        activity_http::respond(status, &request_id, body)
    })
}

async fn prepare(
    peer: SocketAddr,
    headers: &HeaderMap,
    body: &[u8],
    id: &str,
) -> laravel::Result<Answer> {
    let caller = match activity_http::active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    let mut tx = gateway_db()?.begin().await?;
    if let Some(answer) = qualify(&mut tx, &caller).await? {
        return Ok(answer);
    }
    let key = match required_idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let fingerprint =
        operation_fingerprint_preserving_fractions(Some((caller.id, COMMAND)), "[]", body);
    if let Some(answer) = replay_operation_answer(&mut tx, KIND, key, &fingerprint, id).await? {
        return Ok(answer);
    }
    tx.commit().await?;

    let (command, group) = match parse_body(body) {
        Ok(parsed) => parsed,
        Err(answer) => return Ok(answer),
    };

    Ok(credential_admission::task_deadline::send(
        headers,
        &Request {
            request_id: id.to_owned(),
            caller: caller.id,
            replay: Some(Replay {
                key: key.to_owned(),
                fingerprint,
            }),
            operation: Operation::ProofVerify { command, group },
        },
    )
    .await
    .unwrap_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "proof.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
        )
    }))
}

async fn qualify(tx: &mut AnyTransaction<'_>, caller: &NodeRow) -> laravel::Result<Option<Answer>> {
    if let Some(answer) = activity_http::gateway_access(caller).await? {
        return Ok(Some(answer));
    }
    let enabled = tx
        .query(
            "select 1 from settings where scope_type = 'gateway' and scope_id = 0
             and key = 'extension.tasks.enabled' and not is_secret and value = '1'",
        )
        .scalar::<i64>()
        .await?
        .is_some();
    if !enabled {
        return Ok(Some((
            StatusCode::CONFLICT,
            json!({"status":409, "error":{
                "code":"extension.disabled", "message":"The tasks extension is disabled.", "details":[]
            }}),
            Some("extension.disabled"),
        )));
    }
    Ok(None)
}

fn valid_command(value: &str) -> bool {
    let mut parts = value.split(':');
    let Some(first) = parts.next() else {
        return false;
    };
    let rest: Vec<&str> = parts.collect();
    if rest.is_empty() {
        return false;
    }
    let valid_first = first.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && first
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    let valid_rest = rest.iter().all(|part| {
        part.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    });
    valid_first && valid_rest
}

fn valid_runtime_name(value: &str) -> bool {
    (1..=63).contains(&value.len())
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn cases_file(command: &str) -> String {
    let (family, name) = command.split_once(':').unwrap_or((command, ""));
    format!("swamp/proof/{family}/{}.cases.yaml", name.replace(':', "-"))
}

fn parse_body(body: &[u8]) -> Result<(String, Option<i64>), Answer> {
    let trimmed = body.trim_ascii();
    let raw = if trimmed.is_empty() { b"{}" } else { trimmed };
    let map =
        super::super::database::create::object(raw, &["command", "group"]).map_err(|message| {
            activity_http::error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
                "The request data is invalid.",
                json!({"body": [message]}),
            )
        })?;
    let mut errors = Map::new();
    let command = match map.get("command") {
        None | Some(Value::Null) => {
            errors.insert("command".into(), json!(["The command field is required."]));
            None
        }
        Some(Value::String(value)) if value.is_empty() => {
            errors.insert("command".into(), json!(["The command field is required."]));
            None
        }
        Some(Value::String(value)) if valid_command(value) => Some(value.clone()),
        Some(Value::String(_)) => {
            errors.insert(
                "command".into(),
                json!(["The command field format is invalid."]),
            );
            None
        }
        Some(_) => {
            errors.insert(
                "command".into(),
                json!(["The command field must be a string."]),
            );
            None
        }
    };
    let group = match map.get("group") {
        None => None,
        Some(Value::Number(num)) => match num.as_i64() {
            Some(id) if id >= 1 => Some(id),
            Some(_) => {
                errors.insert(
                    "group".into(),
                    json!(["The group field must be at least 1."]),
                );
                None
            }
            None => {
                errors.insert(
                    "group".into(),
                    json!(["The group field must be an integer."]),
                );
                None
            }
        },
        Some(Value::String(raw)) => match raw.parse::<i64>() {
            Ok(id) if id >= 1 && raw.bytes().all(|b| b.is_ascii_digit()) => Some(id),
            Ok(_) if raw.bytes().all(|b| b.is_ascii_digit() || b == b'-') => {
                errors.insert(
                    "group".into(),
                    json!(["The group field must be at least 1."]),
                );
                None
            }
            _ => {
                errors.insert(
                    "group".into(),
                    json!(["The group field must be an integer."]),
                );
                None
            }
        },
        Some(_) => {
            errors.insert(
                "group".into(),
                json!(["The group field must be an integer."]),
            );
            None
        }
    };
    if !errors.is_empty() {
        return Err(activity_http::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(errors),
        ));
    }
    Ok((command.expect("validated command"), group))
}

#[derive(laravel::db::FromRow)]
struct CopyRow {
    instance_id: i64,
    node_id: i64,
    instance_status: String,
    power_state: String,
    incus_project: String,
    container_name: String,
    nested_fleet: bool,
}

pub(crate) async fn commit(
    id: &str,
    caller: i64,
    replay: Option<Replay>,
    command: String,
    group: Option<i64>,
) -> laravel::Result<Answer> {
    let Some(replay) = replay else {
        return Ok(internal());
    };
    let Some(group_id) = group else {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "proof.group_required",
            "Name the task group whose copy runs the proof: orbit proof COMMAND --group=<id>.",
        ));
    };

    // Check top-level group existence before locking.
    {
        let mut tx = gateway_db()?.begin().await?;
        let Some(actor) = tx
            .query("select id, name from nodes where id = ? and status = 'active'")
            .bind(caller)
            .select_one_as::<NodeRow>()
            .await?
        else {
            return Ok(error(
                StatusCode::FORBIDDEN,
                "peer.identity_unknown",
                "The caller is not an active WireGuard peer.",
            ));
        };
        if let Some(answer) = qualify(&mut tx, &actor).await? {
            return Ok(answer);
        }
        if let Some(answer) =
            replay_operation_answer(&mut tx, KIND, &replay.key, &replay.fingerprint, id).await?
        {
            return Ok(answer);
        }
        let exists = tx
            .query("select 1 from tasks where id = ? and parent_id is null")
            .bind(group_id)
            .scalar::<i64>()
            .await?
            .is_some();
        if !exists {
            return Ok(error(
                StatusCode::NOT_FOUND,
                "tasks.group_missing",
                &format!("Task group [{group_id}] does not exist."),
            ));
        }
        crate::credential_admission::task_deadline::commit(tx).await?;
    }

    let Some(_execution) = super::task_execution_lock::acquire(group_id, true).await? else {
        return Ok(error(
            StatusCode::CONFLICT,
            "tasks.workspace_waiting",
            "Another admitted task operation is still recording its result.",
        ));
    };

    // Phase 1: Validate copy readiness and fetch PHP container/fleet capture outside DB write lock.
    let copy = {
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) =
            replay_operation_answer(&mut tx, KIND, &replay.key, &replay.fingerprint, id).await?
        {
            return Ok(answer);
        }
        if let Some(holder) = tx
            .query(
                "select id from operations
                 where target_type = 'task_group' and target_id = ?
                   and kind != 'tasks.cancel'
                   and status not in ('succeeded', 'failed', 'cancelled', 'interrupted')
                 order by id limit 1",
            )
            .bind(group_id)
            .scalar::<i64>()
            .await?
        {
            return Ok(activity_http::error(
                StatusCode::CONFLICT,
                "operation.target_busy",
                "Another operation on this task group has not ended.",
                json!({"operation_id": holder}),
            ));
        }
        let status = tx
            .query("select status from tasks where id = ? and parent_id is null")
            .bind(group_id)
            .scalar::<String>()
            .await?;
        if status.is_none() {
            return Ok(error(
                StatusCode::NOT_FOUND,
                "tasks.group_missing",
                &format!("Task group [{group_id}] does not exist."),
            ));
        }
        if status
            .as_deref()
            .is_some_and(|s| matches!(s, "completed" | "failed" | "cancelled"))
        {
            return Ok(error(
                StatusCode::CONFLICT,
                "tasks.group_closed",
                "This task group has ended.",
            ));
        }
        let Some(copy) = tx
            .query(
                r"select i.id as instance_id, i.node_id, i.status as instance_status,
                         r.power_state, r.incus_project, r.container_name, p.nested_fleet
                  from tasks t
                  join instances i on t.taskable_type in ('instance', 'App\Models\Instance')
                      and i.id = t.taskable_id and i.task_workspace_owner_id = t.id and i.project_id = t.project_id
                  join instance_runtimes r on r.instance_id = i.id and r.node_id = i.node_id
                  join projects p on p.id = t.project_id
                  where t.id = ?",
            )
            .bind(group_id)
            .select_one_as::<CopyRow>()
            .await?
        else {
            return Ok(error(
                StatusCode::CONFLICT,
                "tasks.no_workspace",
                "The group has no task copy.",
            ));
        };
        if !copy.nested_fleet {
            return Ok(error(
                StatusCode::CONFLICT,
                "proof.wrong_project",
                "Proof cases in a task copy need a Project with a nested fleet.",
            ));
        }
        if let Some(refusal) = super::task_sync_admission::check_copy_readiness(
            &mut tx,
            copy.instance_id,
            &copy.instance_status,
            &copy.power_state,
        )
        .await?
        {
            return Ok(refusal);
        }
        if let Some(refusal) = super::task_sync_admission::unended_turn(&mut tx, group_id).await? {
            return Ok(refusal);
        }
        if !valid_runtime_name(&copy.incus_project) || !valid_runtime_name(&copy.container_name) {
            return Ok(error(
                StatusCode::CONFLICT,
                "tasks.no_workspace",
                "The task copy has no valid recorded container.",
            ));
        }
        crate::credential_admission::task_deadline::commit(tx).await?;
        copy
    };

    let capture_bytes = crate::route_publication::contributions::provider(
        "instance-container-intent",
        Some(copy.instance_id),
        "proof.container_unavailable",
    )
    .await?;
    let capture: Value = serde_json::from_slice(&capture_bytes)
        .map_err(|_| engine::fail("proof.container_unavailable"))?;
    let fleet = capture.get("fleet").cloned().unwrap_or(Value::Null);
    let container = capture.get("container").cloned().unwrap_or(Value::Null);
    if fleet.is_null() || container.is_null() {
        return Ok(error(
            StatusCode::CONFLICT,
            "proof.copy_fleet_missing",
            "The task copy is not a clone that keeps its nested fleet, so the proof has no fleet to reset.",
        ));
    }

    // Phase 2: Commit Operation under WRITER lock.
    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    tx.query("update tasks set id=id where 0")
        .statement()
        .await?;
    let Some(actor) = tx
        .query("select id, name from nodes where id = ? and status = 'active'")
        .bind(caller)
        .select_one_as::<NodeRow>()
        .await?
    else {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "The caller is not an active WireGuard peer.",
        ));
    };
    if let Some(answer) =
        replay_operation_answer(&mut tx, KIND, &replay.key, &replay.fingerprint, id).await?
    {
        return Ok(answer);
    }
    if let Some(holder) = tx
        .query(
            "select id from operations
             where target_type = 'task_group' and target_id = ?
               and kind != 'tasks.cancel'
               and status not in ('succeeded', 'failed', 'cancelled', 'interrupted')
             order by id limit 1",
        )
        .bind(group_id)
        .scalar::<i64>()
        .await?
    {
        return Ok(activity_http::error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another operation on this task group has not ended.",
            json!({"operation_id": holder}),
        ));
    }
    let ssh = match firewall_swamp::ssh_input(&mut tx, copy.node_id).await? {
        Ok(value) => value,
        Err(answer) => return Ok(answer),
    };
    let intent = json!({
        "group_id": group_id,
        "instance_id": copy.instance_id,
        "node_id": copy.node_id,
        "command": command,
        "file": cases_file(&command),
        "checkout_path": WORKSPACE_ROOT,
        "ssh_execution": ssh,
        "copy": {"project": copy.incus_project, "name": copy.container_name},
        "restore_first": true,
        "final_restore": false,
        "container": container,
        "fleet": fleet,
    });
    let now = engine::now();
    let operation = tx
        .query(
            "insert into operations
             (operation_version, kind, target_type, target_id, node_id, input, state, status,
              sequence, attempts, triggered_by, request_id, idempotency_key, idempotency_fingerprint,
              created_at, updated_at)
             values (1, ?, 'task_group', ?, ?, ?, '[]', 'queued', 1, 0, ?, ?, ?, ?, ?, ?)
             returning id",
        )
        .bind(KIND)
        .bind(group_id)
        .bind(copy.node_id)
        .bind(intent.to_string())
        .bind(actor.name)
        .bind(id)
        .bind(replay.key)
        .bind(replay.fingerprint)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| engine::fail("proof.verify.operation_missing"))?;
    firewall_swamp::start(&mut tx, operation, copy.node_id, Some(WORKFLOW)).await?;
    if crate::broadcast_stage::enabled() {
        tx.query("update operations set state=json_set(state,'$.swamp_start.broadcast','rust') where id=?")
            .bind(operation)
            .statement()
            .await?;
    }
    firewall_notices::operation(&mut tx, operation, true, true).await?;
    let data = firewall::operation_data(&mut tx, operation, false).await?;
    crate::credential_admission::task_deadline::commit(tx).await?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": id}}),
        None,
    ))
}

fn error(status: StatusCode, code: &'static str, message: &str) -> Answer {
    activity_http::error(status, code, message, json!({}))
}

fn internal() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "The gateway could not complete the request.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_proof_verify_commands_and_cases_paths() {
        assert_eq!(
            parse_body(br#"{"command":"firewall:allow","group":42}"#).expect("valid"),
            ("firewall:allow".to_owned(), Some(42))
        );
        assert_eq!(
            parse_body(br#"{"command":"database:user:create"}"#).expect("valid without group"),
            ("database:user:create".to_owned(), None)
        );
        assert_eq!(
            cases_file("database:user:create"),
            "swamp/proof/database/user-create.cases.yaml"
        );
        assert_eq!(
            parse_body(br#"{"command":"bad"}"#).unwrap_err().0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            parse_body(br#"{"command":"firewall:allow","group":0}"#)
                .unwrap_err()
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            parse_body(br#"{"command":"firewall:allow","extra":1}"#)
                .unwrap_err()
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(valid_runtime_name("orbit-instances-nested"));
        assert!(!valid_runtime_name("-leading-dash"));
    }
}
