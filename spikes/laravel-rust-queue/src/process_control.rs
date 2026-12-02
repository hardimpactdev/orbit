//! Private admission and signed orders for Node-owned host Process controls.
use std::net::SocketAddr;

use laravel::axum::{
    Extension, Json,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use orbit_executor_core::{
    action::Action, executor::ORDER_EXPIRED, journal::{DONE_RETENTION_MS, Outcome},
    order::MAX_EXPIRY_AHEAD_MS, receipt::Line,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    activity_http::{Answer, active_peer, allows_serving, error, gateway_db, request_id, respond},
    engine, firewall,
    firewall_ingress::PhpIngress,
    route_engine::{self, Step},
};

pub const START: &str = "process.start";
pub const STOP: &str = "process.stop";
pub const RESTART: &str = "process.restart";
pub const READ_STEP: &str = "read";
const RESTART_STEP: &str = "restart";

pub fn for_kind(kind: &str) -> bool {
    matches!(kind, START | STOP | RESTART)
}

#[derive(Deserialize)]
pub struct Capture {
    input: Value,
    operation_version: i64,
    record_name: String,
    updated_at: Option<String>,
}

pub async fn admit(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path((process, verb)): Path<(i64, String)>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    Json(capture): Json<Capture>,
) -> Response {
    let kind = match verb.as_str() {
        "start" => START,
        "stop" => STOP,
        "restart" => RESTART,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let request = request_id(&headers);
    let key = headers.get("idempotency-key").and_then(|value| value.to_str().ok());
    let keyed = key.zip(ingress.fingerprint.as_deref());
    let (status, body, _) = match admit_once(kind, process, peer, capture, keyed, &request).await {
        Ok(Ok(Some((data, added)))) => {
            if let Some(operation) = added
                && let Err(error) = engine::publish_start(operation).await
            {
                tracing::warn!(operation, %error, "Process start delivery was not confirmed");
            }
            (StatusCode::ACCEPTED, json!({"data":data,"meta":{"request_id":request}}), None)
        }
        Ok(Ok(None)) => return StatusCode::NO_CONTENT.into_response(),
        Ok(Err(answer)) => answer,
        Err(failure) => {
            tracing::error!(kind, process, %failure, "Process admission failed");
            error(StatusCode::SERVICE_UNAVAILABLE, "process.gateway_unavailable",
                "The Gateway could not admit the Process control.", json!({}))
        }
    };
    respond(status, &request, body)
}

#[derive(laravel::db::FromRow)]
struct OperationKey {
    id: i64,
    fingerprint: Option<String>,
}

async fn admit_once(
    kind: &str,
    process: i64,
    peer: SocketAddr,
    capture: Capture,
    keyed: Option<(&str, &str)>,
    request: &str,
) -> laravel::Result<Result<Option<(Value, Option<i64>)>, Answer>> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(Err(answer)),
    };
    let input = capture.input;
    let node = input["node_id"].as_i64().unwrap_or_default();
    if node < 1 || process < 1 || input["process_id"] != process || input["caller_node_id"] != caller.id
        || input["on_demand"] != false || input["runtime"] != "systemd" || input["variant"] != "systemd"
        || !input["vite"].is_null() || !input["container"].is_null()
        || (kind == RESTART && !input["production_control"].is_null())
    {
        return Ok(Ok(None));
    }
    if !allows_serving(caller.id, node).await? {
        return Ok(Err(error(StatusCode::FORBIDDEN, "node_access.required", "Node access is required.", json!({}))));
    }

    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    // Take SQLite's writer before rechecking the captured record, replay and fence.
    tx.query("update processes set id=id where id=?").bind(process).statement().await?;
    if let Some((key, fingerprint)) = keyed
        && let Some(previous) = tx
            .query("select id, idempotency_fingerprint as fingerprint from operations where kind=? and idempotency_key=?
                    union all select operation_id, fingerprint from operation_idempotency_aliases where kind=? and key=? limit 1")
            .bind(kind).bind(key).bind(kind).bind(key).select_one_as::<OperationKey>().await?
    {
        if previous.fingerprint.as_deref() != Some(fingerprint) {
            return Ok(Err(error(StatusCode::CONFLICT, "operation.idempotency_conflict",
                "This operation kind already has the Idempotency-Key with another target or input.", json!({}))));
        }
        return Ok(Ok(Some((firewall::operation_data(&mut tx, previous.id, true).await?, None))));
    }

    let eligible = tx.query(r"select p.id from processes p join nodes n on n.id=p.owner_id
        where p.id=? and p.owner_id=? and p.owner_type='App\Models\Node' and p.runtime='systemd'
          and p.source_definition_id is null and p.updated_at is ? and p.name=? and p.desired_state=?
          and p.name not in ('horizon','schedule-work')
          and coalesce(json_extract(p.runtime_config,'$.preset'),'') not in ('vite','vp-dev')
          and not (json_extract(p.runtime_config,'$.command[1]') is 'artisan'
                   and json_extract(p.runtime_config,'$.command[2]') is 'horizon')
          and n.status='active' and n.platform='linux' and coalesce(n.wireguard_ip,'')<>''
          and exists (select 1 from node_roles where node_id=n.id and role='app-dev' and status='active')
          and not exists (select 1 from node_roles where node_id=n.id and role='app-prod')")
        .bind(process).bind(node).bind(capture.updated_at).bind(&capture.record_name)
        .bind(input["desired"].as_str()).scalar::<i64>().await?;
    if eligible != Some(process) {
        return Ok(Ok(None));
    }
    if kind == RESTART && tx.query("select id from instance_node_service_targets where process_id=?
        union all select route_id from route_custom_proxies where process_id=? limit 1")
        .bind(process).bind(process).scalar::<i64>().await?.is_some()
    {
        return Ok(Ok(None));
    }
    let upgrading = tx.query("select id from operations where kind='process.upgrade' and target_type='process'
        and target_id=? and status in ('queued','running','waiting') limit 1")
        .bind(process).scalar::<i64>().await?.is_some();
    if upgrading {
        return Ok(Err(busy(&format!("An upgrade holds Process [{}].", capture.record_name))));
    }
    let lock = format!("process:{process}");
    let held = tx.query("select id from operations where lock_key=? and status in ('queued','running','waiting') limit 1")
        .bind(&lock).scalar::<i64>().await?.is_some();
    if held {
        return Ok(Err(busy("Another Operation owns this target.")));
    }
    let conflict = tx.query("select id from operations where status in ('queued','running','waiting') and
       ((target_type='process' and target_id=?)
        or (target_type='node' and target_id=? and kind in ('node.remove','node.role_remove'))
        or (kind='database_server.destroy' and json_extract(input,'$.process_id')=?)) limit 1")
        .bind(process).bind(node).bind(process).scalar::<i64>().await?.is_some();
    if conflict {
        return Ok(Err(busy("Another Operation acts on this target.")));
    }

    let at = engine::now();
    let operation = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,lock_key,input,state,child_versions,
         status,sequence,attempts,triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (?,?,'process',?,?,?,?,'[]','[]','queued',1,0,'operator',?,?,?,?,?) returning id")
        .bind(capture.operation_version).bind(kind).bind(process).bind(node).bind(lock).bind(input.to_string())
        .bind(request).bind(keyed.map(|(key,_)| key)).bind(keyed.map(|(_,fingerprint)| fingerprint))
        .bind(&at).bind(&at).insert_returning_id().await?
        .ok_or_else(|| laravel::abort_with(500, "process.operation_missing"))?;
    tx.query("update processes set status='provisioning', failed_step=null, error_code=null, updated_at=? where id=?")
        .bind(&at).bind(process).statement().await?;
    route_engine::bind(&mut tx, operation, &plan(kind, node, process)).await?;
    let answer = firewall::operation_data(&mut tx, operation, false).await?;
    tx.commit().await?;
    Ok(Ok(Some((answer, Some(operation)))))
}

fn busy(message: &str) -> Answer {
    error(StatusCode::CONFLICT, "operation.target_busy", message, json!({}))
}

fn plan(kind: &str, node: i64, process: i64) -> Vec<Step> {
    let mut steps = if kind == RESTART {
        vec![
            Step::host(READ_STEP, node, Action::SystemdUnitRead, vec![], 60_000, 15_000),
            Step::host(RESTART_STEP, node, Action::SystemdUnitRestart, vec![READ_STEP.into()], 120_000, 15_000),
        ]
    } else {
        vec![Step::host("converge", node, Action::SystemdUnitEnsure, vec![], 120_000, 15_000)]
    };
    for step in &mut steps {
        step.target = format!("{node}:process-{process}");
    }
    steps
}

pub fn order_input(kind: &str, input: &Value) -> laravel::Result<Value> {
    let unit = input["name"].as_str().filter(|name| !name.is_empty())
        .ok_or_else(|| laravel::abort_with(422, "process.unit_missing"))?;
    let running = kind == START;
    let mut order = json!({"unit":unit,"enabled":running,"state":if running {"running"} else {"stopped"},
        "budget_ms":20_000,"strict":true});
    if !running {
        order["final_stop"] = json!(true);
    }
    Ok(order)
}

pub fn restart_input(step: &str, input: &Value, read: Option<&str>) -> laravel::Result<Value> {
    let unit = input["name"].as_str().filter(|name| !name.is_empty())
        .ok_or_else(|| laravel::abort_with(422, "process.unit_missing"))?;
    match step {
        READ_STEP => Ok(json!({"unit":unit,"budget_ms":20_000,"replay":"first"})),
        RESTART_STEP => {
            let invocation = read.and_then(read_invocation)
                .ok_or_else(|| laravel::abort_with(422, "engine.order_invalid"))?;
            Ok(json!({"unit":unit,"budget_ms":20_000,"parity":true,"enabled":true,
                "expect_invocation":invocation,"call_ms":60_000,"polls":30,"poll_ms":1_000}))
        }
        _ => Err(laravel::abort_with(422, "engine.order_invalid")),
    }
}

fn read_invocation(stdout: &str) -> Option<String> {
    let data: Value = serde_json::from_str(stdout).ok()?;
    let fields = ["active_state", "invocation_id", "load_state", "unit_file_state"];
    if data.as_object()?.len() != fields.len() || !fields.iter().all(|field| data[*field].is_string()) {
        return None;
    }
    data["invocation_id"].as_str().map(str::to_owned)
}

fn replacement_verified(stdout: &str, read: Option<&str>) -> bool {
    let Some(pinned) = read.and_then(read_invocation) else { return false };
    let Ok(data) = serde_json::from_str::<Value>(stdout) else { return false };
    data.as_object().is_some_and(|fields| fields.len() == 2)
        && data["invocation_id"].as_str().is_some_and(|id| !id.is_empty() && id != pinned)
        && matches!(data["restarted"].as_str(), Some("now" | "already" | "recovered"))
}

pub fn within_replay_window(first_expiry: Option<i64>, next_expiry: i64) -> bool {
    first_expiry.is_none_or(|first| next_expiry <= first - MAX_EXPIRY_AHEAD_MS as i64 + DONE_RETENTION_MS as i64)
}

pub enum Receipt<'a> {
    Applied(u64),
    Output(&'a str),
    Failed(&'a str),
    Ignore,
}

/// An expired or unverifiable delivery leaves the step fenced until a terminal result arrives.
pub fn fenced_receipt<'a>(line: &'a Line, operation: &str, action: &str, target: &str, read: Option<&str>) -> Receipt<'a> {
    let reply = match line {
        Line::Ran(ran) => &ran.reply,
        Line::Refused(refused) if refused.reason == "replayed_nonce" => {
            let Some(Some(first)) = &refused.first else { return Receipt::Ignore };
            &first.reply
        }
        Line::Unrun(unrun) if unrun.operation.as_ref().is_some_and(|id| id.as_str() == operation)
            && unrun.action.is_some_and(|a| a.to_string() == action)
            && unrun.target.as_ref().is_some_and(|t| t.to_string() == target) => {
            return terminal_failure(&unrun.code);
        }
        _ => return Receipt::Ignore,
    };
    if reply.operation.as_str() != operation || reply.action.to_string() != action || reply.target.to_string() != target {
        return Receipt::Ignore;
    }
    match &reply.outcome {
        Outcome::Applied { changes } if reply.action == Action::SystemdUnitEnsure => Receipt::Applied((*changes).into()),
        Outcome::Output { stdout } if match reply.action {
            Action::SystemdUnitRead => read_invocation(stdout).is_some(),
            Action::SystemdUnitRestart => replacement_verified(stdout, read),
            _ => false,
        } => Receipt::Output(stdout),
        Outcome::Failed { code, .. } => terminal_failure(code),
        Outcome::Done | Outcome::Applied { .. } | Outcome::Output { .. } => Receipt::Failed("engine.receipt_invalid"),
        _ => Receipt::Ignore,
    }
}

fn terminal_failure(code: &str) -> Receipt<'_> {
    if code == ORDER_EXPIRED || code.starts_with("blob.") {
        Receipt::Ignore
    } else {
        Receipt::Failed(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_converge_orders_keep_the_plain_final_stop() -> laravel::Result<()> {
        let intent = json!({"name":"orbit-process-1-chart-worker.service"});
        let start = order_input(START, &intent)?;
        assert_eq!(start, json!({"unit":intent["name"],"enabled":true,"state":"running","budget_ms":20000,"strict":true}));
        let stop = order_input(STOP, &intent)?;
        assert_eq!(stop, json!({"unit":intent["name"],"enabled":false,"state":"stopped","budget_ms":20000,"strict":true,"final_stop":true}));
        Ok(())
    }

    #[test]
    fn only_a_matched_terminal_receipt_settles_a_published_process() {
        let mut wire = json!({"operation":"4:converge","action":"systemd.unit.ensure","target":"2:process-1",
            "status":"applied","changes":2,"repeat":false,"node_clock_ms":1});
        let read = |wire| serde_json::from_value::<Line>(wire).expect("executor line");
        let receipt = |value| {
            let line = read(value);
            match fenced_receipt(&line, "4:converge", "systemd.unit.ensure", "2:process-1", None) {
                Receipt::Applied(changes) => changes.to_string(),
                Receipt::Output(_) => "output".to_owned(),
                Receipt::Ignore => "ignore".to_owned(),
                Receipt::Failed(code) => code.to_owned(),
            }
        };
        assert_eq!(receipt(wire.clone()), "2");
        wire["target"] = json!("2:process-2");
        assert_eq!(receipt(wire.clone()), "ignore");
        wire["target"] = json!("2:process-1");
        wire["status"] = json!("failed");
        wire["code"] = json!(ORDER_EXPIRED);
        assert_eq!(receipt(wire.clone()), "ignore");
        wire["code"] = json!("unit.stop_failed");
        assert_eq!(receipt(wire.clone()), "unit.stop_failed");
        wire["status"] = json!("done");
        assert_eq!(receipt(wire), "engine.receipt_invalid");
    }

    #[test]
    fn restart_pins_only_the_persisted_read_and_requires_a_replacement() -> laravel::Result<()> {
        let intent = json!({"name":"orbit-process-1-chart-worker.service"});
        let graph = plan(RESTART, 2, 1);
        assert_eq!((graph[0].name.as_str(), graph[0].budget_ms, graph[0].resend_ms), ("read", 60_000, 15_000));
        assert_eq!((graph[1].name.as_str(), graph[1].budget_ms, graph[1].resend_ms), ("restart", 120_000, 15_000));
        assert_eq!(graph[1].after, ["read"]);
        assert!(graph.iter().all(|step| step.target == "2:process-1"));

        let pin = r#"{"load_state":"loaded","active_state":"active","unit_file_state":"enabled","invocation_id":"old"}"#;
        assert_eq!(restart_input("read", &intent, None)?, json!({"unit":intent["name"],"budget_ms":20000,"replay":"first"}));
        assert!(restart_input("restart", &intent, None).is_err());
        assert_eq!(restart_input("restart", &intent, Some(pin))?, json!({"unit":intent["name"],"budget_ms":20000,
            "parity":true,"enabled":true,"expect_invocation":"old","call_ms":60000,"polls":30,"poll_ms":1000}));
        let evidence = |step: &Step, output: &str, read: Option<&str>| {
            let operation = format!("4:{}", step.name);
            let line = serde_json::from_value::<Line>(json!({"operation":operation,"action":step.action,"target":step.target,
                "status":"output","stdout":output,"repeat":false,"node_clock_ms":1})).expect("executor line");
            matches!(fenced_receipt(&line, &operation, &step.action, &step.target, read), Receipt::Output(body) if body == output)
        };
        assert!(evidence(&graph[0], pin, None));
        assert!(!evidence(&graph[0], r#"{"invocation_id":"old"}"#, None));
        for mode in ["now", "already", "recovered"] {
            let replacement = json!({"invocation_id":"new","restarted":mode}).to_string();
            assert!(evidence(&graph[1], &replacement, Some(pin)));
            assert!(!evidence(&graph[1], &replacement, None));
        }
        for invalid in [r#"{"invocation_id":"old","restarted":"now"}"#, r#"{"invocation_id":"","restarted":"now"}"#,
            r#"{"invocation_id":"new","restarted":"skipped"}"#] {
            assert!(!evidence(&graph[1], invalid, Some(pin)));
        }
        Ok(())
    }
}
