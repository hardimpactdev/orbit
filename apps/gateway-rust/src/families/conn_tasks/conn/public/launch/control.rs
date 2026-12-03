//! Public launch cancellation. The launch worker owns cleanup after the cancellation is recorded.
use std::net::SocketAddr;
use std::time::Duration;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use laravel::db::AnyTransaction;
use orbit_nats::subjects;
use serde_json::{Value, json};

use crate::activity_http::{
    Answer, active_peer, allows_serving, error, gateway_db, request_id, respond,
};

use super::{SharedInstanceAdmission, access, input, snapshot};

#[derive(laravel::db::FromRow)]
struct Launch {
    node_id: Option<i64>,
    state: Option<String>,
    status: String,
    cancel_requested_at: Option<String>,
}

#[derive(Clone, Copy)]
enum Control {
    Cancel,
    Retry,
}

pub(in crate::families::conn_tasks::conn::public) async fn cancel(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(selector): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(Control::Cancel, peer, selector, headers, body).await
}

pub(in crate::families::conn_tasks::conn::public) async fn retry(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(selector): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(Control::Retry, peer, selector, headers, body).await
}

async fn handle(
    control: Control,
    peer: SocketAddr,
    selector: String,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request_id = request_id(&headers);
    let response_id = request_id.clone();
    laravel::task::spawn(async move {
        let answer = match record(control, peer, &selector, &body, &request_id).await {
            Ok((answer, Some(operation))) => {
                drop(laravel::task::spawn(async move { wake(operation).await }));
                answer
            }
            Ok((answer, None)) => answer,
            Err(_) => {
                tracing::error!(%request_id, "Conn launch control failed");
                unhandled()
            }
        };
        respond(answer.0, &request_id, answer.1)
    })
    .await
    .unwrap_or_else(|_| {
        let (status, body, _) = unhandled();
        respond(status, &response_id, body)
    })
}

async fn record(
    control: Control,
    peer: SocketAddr,
    selector: &str,
    body: &[u8],
    request_id: &str,
) -> laravel::Result<(Answer, Option<i64>)> {
    let refusal = |answer| Ok((answer, None));
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return refusal(answer),
    };
    if !super::super::enabled().await? {
        return refusal(error(
            StatusCode::CONFLICT,
            "extension.disabled",
            "The conn extension is disabled.",
            json!({}),
        ));
    }
    if !super::super::collection_access(caller.id, super::super::active_gateway().await?).await? {
        return refusal(super::super::denied(&caller, None));
    }
    let Some(id) = selector
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0 && id.to_string() == selector)
    else {
        return refusal(super::super::missing());
    };

    let mut tx = gateway_db()?.begin().await?;
    crate::engine::claim(&mut tx, id).await?;
    let Some(launch) = tx
        .query(
            "select node_id, state, status, cancel_requested_at from operations
        where id = ? and kind = 'conn.launch' and target_type = 'conn_profile'
        and target_id = (select conn_profile_id from conn_profile_bindings where node_id = ?)",
        )
        .bind(id)
        .bind(caller.id)
        .select_one_as::<Launch>()
        .await?
    else {
        return refusal(super::super::missing());
    };
    let Some(node) = launch.node_id else {
        return refusal(super::super::missing());
    };
    if !allows_serving(caller.id, node).await? {
        return refusal(super::super::missing());
    }
    let target = match control {
        Control::Cancel => {
            if let Err(answer) = crate::public_http::strict_body(body, &[], false) {
                return refusal(answer);
            }
            None
        }
        Control::Retry => match retry_target(body) {
            Ok(target) => Some(target),
            Err(answer) => return refusal(answer),
        },
    };
    if tx
        .query("select id from nodes where id = ? and wireguard_ip = ? and status = 'active'")
        .bind(caller.id)
        .bind(peer.ip().to_canonical().to_string())
        .scalar::<i64>()
        .await?
        .is_none()
    {
        return refusal(access());
    }
    let mut state: Value = launch
        .state
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    if let Some(target) = target {
        let changed =
            match record_retry(&mut tx, &mut state, id, caller.id, target, request_id).await? {
                Ok(changed) => changed,
                Err(answer) => return refusal(answer),
            };
        let answer = snapshot::response(&mut tx, id, request_id, &SharedInstanceAdmission).await?;
        tx.commit().await?;
        return Ok((answer, changed.then_some(id)));
    }
    if !state["dispatch_committed_at"].is_null() {
        return refusal(error(
            StatusCode::CONFLICT,
            "conn.launch_handoff_committed",
            "The handoff to T3 is committed. Use the thread controls once it is accepted.",
            json!({}),
        ));
    }
    if launch.cancel_requested_at.is_some() {
        let answer = snapshot::response(&mut tx, id, request_id, &SharedInstanceAdmission).await?;
        tx.commit().await?;
        return refusal(answer);
    }
    if crate::engine::TERMINAL.contains(&launch.status.as_str()) {
        return refusal(error(
            StatusCode::CONFLICT,
            "conn.launch_cancel_unavailable",
            "The launch has ended.",
            json!({}),
        ));
    }

    let phase = snapshot::response(&mut tx, id, request_id, &SharedInstanceAdmission).await?;
    if !state.is_object() {
        state = json!({});
    }
    let fields = state.as_object_mut().expect("launch state object");
    fields.remove("launch_retry_requests");
    fields.insert("launch_phase".into(), json!("cancelling"));
    let now = laravel::time::Timestamp::now();
    let at = now.strftime("%Y-%m-%dT%H:%M:%S+00:00").to_string();
    fields.insert(
        "launch_cancellation".into(),
        json!({"node_id": caller.id, "request_id": request_id, "requested_at": at}),
    );
    // PHP encodes an empty stage map as [] after removing the replaced child's stage.
    if state["launch_stages"].as_array().is_some_and(Vec::is_empty) {
        state["launch_stages"] = json!({});
    }
    for (name, fact) in phase.1["data"]["stages"].as_object().into_iter().flatten() {
        if !matches!(fact["status"].as_str(), Some("pending" | "running")) {
            state["launch_stages"][name] = fact.clone();
        }
    }
    state["launch_stages"]["cleanup"] =
        json!({"status": "running", "started_at": at, "finished_at": null, "error": null});
    let now = now.strftime("%Y-%m-%d %H:%M:%S").to_string();
    if let Err(answer) = cancel_queued_wake(&mut tx, id, node, &phase.1["data"], &now).await? {
        return refusal(answer);
    }
    tx.query("update operations set status = 'waiting', cancel_requested_at = ?, started_at = coalesce(started_at, ?),
        error_code = null, state = ?, sequence = sequence + 1, updated_at = ? where id = ?")
        .bind(&now).bind(&now).bind(state.to_string()).bind(&now).bind(id).statement().await?;
    let answer = snapshot::response(&mut tx, id, request_id, &SharedInstanceAdmission).await?;
    tx.commit().await?;
    Ok((answer, Some(id)))
}

fn retry_target(body: &[u8]) -> Result<&'static str, Answer> {
    let fields = crate::public_http::strict_body(body, &["target"], false)?;
    let message = match fields.get("target") {
        Some(Value::String(target)) if target == "launch" => return Ok("launch"),
        Some(Value::String(target)) if target == "application" => return Ok("application"),
        None | Some(Value::Null) => json!(["The target field is required."]),
        Some(Value::String(target)) if target.trim().is_empty() => {
            json!(["The target field is required."])
        }
        Some(Value::Array(target)) if target.is_empty() => json!(["The target field is required."]),
        Some(Value::Object(target)) if target.is_empty() => {
            json!(["The target field is required."])
        }
        Some(Value::String(_)) => json!(["The selected target is invalid."]),
        Some(_) => json!([
            "The target field must be a string.",
            "The selected target is invalid."
        ]),
    };
    Err(input::validation(json!({"target": message})))
}

async fn record_retry(
    tx: &mut AnyTransaction<'_>,
    state: &mut Value,
    id: i64,
    caller: i64,
    target: &str,
    request_id: &str,
) -> laravel::Result<Result<bool, Answer>> {
    if state["launch_retry_requests"].get(target).is_some() {
        return Ok(Ok(false));
    }
    let (_, projection, _) =
        snapshot::response(tx, id, request_id, &SharedInstanceAdmission).await?;
    let action = &projection["data"]["actions"][format!("retry_{target}")];
    if action["available"] != true {
        let details = action["requires"]
            .as_str()
            .map_or_else(|| json!({}), |requires| json!({"requires": requires}));
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "conn.launch_retry_unavailable",
            action["reason"]
                .as_str()
                .unwrap_or("The launch cannot retry this work."),
            details,
        )));
    }
    if !state.is_object() {
        *state = json!({});
    }
    let now = laravel::time::Timestamp::now();
    let at = now.strftime("%Y-%m-%dT%H:%M:%S+00:00").to_string();
    let retry = json!({"id": uuid::Uuid::new_v4().to_string(), "node_id": caller, "request_id": request_id, "requested_at": at});
    state["launch_retry_requests"][target] = retry.clone();
    state["launch_last_retry"][target] = retry;

    let launch = target == "launch";
    if launch {
        state["launch_phase"] = json!(if !state["launch_thread"].is_null() {
            "publishing"
        } else if !state["dispatch_committed_at"].is_null() {
            "dispatching"
        } else {
            "preparing"
        });
    }
    let updated = tx.query("update operations set state = ?, sequence = sequence + 1, updated_at = ?,
        status = case when ? then 'waiting' else status end, error_code = case when ? then null else error_code end where id = ?")
        .bind(state.to_string()).bind(now.strftime("%Y-%m-%d %H:%M:%S").to_string()).bind(launch).bind(launch).bind(id)
        .statement().await;
    match updated {
        Ok(_) => Ok(Ok(true)),
        Err(reason) if reason.to_string().contains("operation.version_retired") => Ok(Err(error(
            StatusCode::CONFLICT,
            "conn.launch_retry_unavailable",
            "The Operation version for this retry has retired.",
            json!({}),
        ))),
        Err(reason) => Err(reason),
    }
}

async fn cancel_queued_wake(
    tx: &mut AnyTransaction<'_>,
    launch: i64,
    node: i64,
    snapshot: &Value,
    now: &str,
) -> laravel::Result<Result<(), Answer>> {
    let (Some(wake), Some(instance)) = (
        snapshot["children"]["wake_operation_id"].as_i64(),
        snapshot["instance_id"].as_i64(),
    ) else {
        return Ok(Ok(()));
    };
    let Some(issued) = tx.query("select
            (coalesce(json_extract(state, '$.executor_order_issued') = 1, 0)
                or (coalesce(json_extract(input, '$.signed_power') = 1, 0)
                    and (json_extract(state, '$.wake_executor_published_at') is not null or executor_accepted_us is not null)))
            and executor_result is null and coalesce(json_extract(state, '$.executor_order_absent') <> 1, 1)
        from operations
        where id = ? and kind = 'instance.wake' and target_type = 'instance' and target_id = ? and node_id = ?
            and status = 'queued' and attempts = 0 and cancel_requested_at is null
            and json_type(state, '$.wake_executor') = 'true' and json_extract(state, '$.swamp_run_id') is null
            and json_extract(state, '$.conn_launch_owner') = ? and coalesce(json_type(state, '$.wake_shared') <> 'true', 1)")
        .bind(wake).bind(instance).bind(node).bind(launch).scalar::<bool>().await?
    else {
        return Ok(Ok(()));
    };
    if issued {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "executor.already_started",
            "The signed power action has started and cannot be cancelled.",
            json!({}),
        )));
    }
    tx.query("update operations set status = 'cancelled', cancel_requested_at = ?, finished_at = ?, error_code = null,
        current_step = null, failed_step = null, lock_key = null, sequence = sequence + 1, updated_at = ? where id = ?")
        .bind(now).bind(now).bind(now).bind(wake).statement().await?;
    Ok(Ok(()))
}

async fn wake(operation: i64) {
    let publish = crate::engine::publish(
        subjects::ENGINE_START.into(),
        crate::engine::headers(&[(
            "Nats-Msg-Id",
            format!("conn-launch-control-{operation}-{}", uuid::Uuid::new_v4()),
        )]),
        json!({"operation": operation}).to_string().into_bytes(),
    );
    if !tokio::time::timeout(Duration::from_secs(2), publish)
        .await
        .is_ok_and(|result| result.is_ok())
    {
        tracing::warn!(operation, "Conn launch control reconciliation wake failed");
    }
}

fn unhandled() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "The gateway could not complete the request.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_accepts_only_the_documented_targets() {
        assert_eq!(retry_target(br#"{"target":"launch"}"#), Ok("launch"));
        assert_eq!(
            retry_target(br#"{"target":"application"}"#),
            Ok("application")
        );
        let missing = retry_target(br#"{"target":[]}"#).unwrap_err();
        assert_eq!(
            missing.1["error"]["details"]["target"],
            json!(["The target field is required."])
        );
        let unknown = retry_target(br#"{"target":"workspace"}"#).unwrap_err();
        assert_eq!(
            unknown.1["error"]["details"]["target"],
            json!(["The selected target is invalid."])
        );
        let duplicate = retry_target(br#"{"target":"launch","target":"application"}"#).unwrap_err();
        assert_eq!(
            duplicate.1["error"]["details"]["body"],
            json!(["The request body contains duplicate top-level keys."])
        );
    }

    fn application(file: &tempfile::NamedTempFile) -> laravel::Application {
        let url = format!("sqlite://{}", file.path().display());
        laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create()
    }

    const OPERATIONS: &str = "create table operations (id integer primary key, kind text, target_type text, target_id integer,
        node_id integer, status text, attempts integer, cancel_requested_at text, state text, input text,
        executor_accepted_us integer, executor_result text, finished_at text, error_code text, current_step text,
        failed_step text, lock_key text, sequence integer, updated_at text, started_at text, created_at text,
        result text, triggered_by text)";

    #[tokio::test]
    async fn cancellation_accepts_empty_php_stages_after_replacement() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        application(&file).scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table nodes (id integer primary key, name text, wireguard_ip text, status text)",
                "insert into nodes values (2,'device','10.44.0.2','active')",
                "create table node_roles (node_id integer, role text, status text)",
                "insert into node_roles values (2,'gateway','active')",
                "create table conn_profile_bindings (node_id integer, conn_profile_id integer)",
                "insert into conn_profile_bindings values (2,6)",
                "create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer)",
                "insert into settings values ('gateway',0,'extension.conn.enabled','1',0)",
                OPERATIONS,
            ] {
                db.query(sql).statement().await?;
            }
            for (launch, child, kind, key) in [
                (1, 3, "instance.create", "create_operation_id"),
                (2, 4, "instance.wake", "wake_operation_id"),
            ] {
                // PHP removes the workspace stage when it admits the replacement child.
                let state = json!({"launch_stages": [], "launch_instance_id": 9,
                    "launch_children": {key: {"id": child, "owned": true}}, "launch_retry_requests": []});
                db.query("insert into operations (id,kind,target_type,target_id,node_id,status,attempts,sequence,input,state)
                    values (?, 'conn.launch','conn_profile',6,2,'waiting',1,5,'{}',?)")
                    .bind(launch).bind(state.to_string()).statement().await?;
                db.query("insert into operations (id,kind,target_type,target_id,node_id,status,attempts,sequence,input,state)
                    values (?,?,'instance',9,2,'queued',0,1,'{}',?)")
                    .bind(child).bind(kind).bind(json!({"conn_launch_owner": launch, "wake_executor": true}).to_string())
                    .statement().await?;

                let cancel_request = || cancel(ConnectInfo("10.44.0.2:0".parse().unwrap()),
                    Path(launch.to_string()), HeaderMap::new(), Bytes::new());
                for _ in 0..2 {
                    let response = cancel_request().await;
                    assert_eq!(response.status(), StatusCode::ACCEPTED);
                    let body = laravel::axum::body::to_bytes(response.into_body(), 65536).await.unwrap();
                    let reply: Value = serde_json::from_slice(&body)?;
                    assert_eq!(reply["data"]["phase"], "cancelling");
                    assert_eq!(reply["data"]["stages"]["cleanup"]["status"], "running");
                }
                let (state, sequence): (String, i64) = db.query("select state, sequence from operations where id = ?")
                    .bind(launch).select_one_as().await?.unwrap();
                let state: Value = serde_json::from_str(&state)?;
                assert_eq!(state["launch_stages"]["cleanup"]["status"], "running");
                assert_eq!(state["launch_children"][key]["id"], child);
                assert!(state.get("launch_retry_requests").is_none());
                assert_eq!(sequence, 6);
                let child_status: String = db.query("select status from operations where id = ?")
                    .bind(child).scalar().await?.unwrap();
                assert_eq!(child_status, if kind == "instance.wake" { "cancelled" } else { "queued" });
            }
            Ok(())
        }).await
    }

    #[tokio::test]
    async fn cancellation_stops_only_its_unstarted_dedicated_wake() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        application(&file).scope(async || {
            let db = gateway_db()?;
            db.query(OPERATIONS).statement().await?;
            db.query(r#"insert into operations (id,kind,target_type,target_id,node_id,status,attempts,state,input,lock_key,sequence)
                values (4,'instance.wake','instance',9,2,'queued',0,'{"wake_executor":true,"conn_launch_owner":11,"wake_shared":true}',
                    '{"signed_power":true}', 'instance:9',1)"#).statement().await?;
            let mut tx = db.begin().await?;
            let snapshot = json!({"instance_id": 9, "children": {"wake_operation_id": 4}});
            let at = "2026-03-16 12:00:00";
            assert!(cancel_queued_wake(&mut tx, 11, 2, &snapshot, at).await?.is_ok());
            assert_eq!(tx.query("select status from operations where id = 4").scalar::<String>().await?.as_deref(), Some("queued"));
            tx.query("update operations set state = json_remove(state,'$.wake_shared'), executor_accepted_us = 42 where id = 4")
                .statement().await?;
            let refusal = cancel_queued_wake(&mut tx, 11, 2, &snapshot, at).await?.unwrap_err();
            assert_eq!(refusal.2, Some("executor.already_started"));
            tx.query("update operations set executor_accepted_us = null where id = 4").statement().await?;
            assert!(cancel_queued_wake(&mut tx, 11, 2, &snapshot, at).await?.is_ok());
            assert_eq!(tx.query("select status from operations where id = 4").scalar::<String>().await?.as_deref(), Some("cancelled"));
            Ok(())
        }).await
    }
}
