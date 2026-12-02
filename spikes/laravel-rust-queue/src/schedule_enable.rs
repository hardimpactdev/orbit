//! Private admission and the timer evidence contract for a retained Schedule.
use std::net::SocketAddr;

use laravel::axum::{
    Extension, Json,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use orbit_executor_core::action::Action;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    activity_http::{Answer, active_peer, allows_serving, error, gateway_db, request_id, respond},
    engine, firewall_ingress::PhpIngress, firewall_notices,
    route_engine::{self, Step},
};

pub const KIND: &str = "schedule.enable";
pub const STEP: &str = "timer";
pub const ACTION: &str = "systemd.unit.ensure";
pub const RETIRED: &str = "schedule.ensure_timer";
const BUDGET_MS: i64 = 60_000;
const RESEND_MS: i64 = 10_000;
// Allow an order's strict systemd calls to finish before the first calendar slot.
const FIRE_MARGIN_MS: i64 = 120_000;

#[derive(Deserialize)]
pub struct Capture {
    input: Value,
    instance: i64,
    operation_version: i64,
}

pub async fn admit(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(schedule): Path<String>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    Json(capture): Json<Capture>,
) -> Response {
    let request = request_id(&headers);
    let key = headers.get("idempotency-key").and_then(|value| value.to_str().ok());
    let keyed = key.zip(ingress.fingerprint.as_deref());
    let (status, body, _) = match admit_once(&schedule, peer, capture, keyed, &request).await {
        Ok(Ok((id, admitted))) => {
            if admitted && let Err(error) = engine::publish_start(id).await {
                tracing::warn!(operation = id, %error, "Schedule start delivery was not confirmed");
            }
            (StatusCode::ACCEPTED, json!({"operation": id}), None)
        }
        Ok(Err(answer)) => answer,
        Err(failure) => {
            tracing::error!(%failure, "Schedule admission failed");
            error(StatusCode::SERVICE_UNAVAILABLE, "schedule.gateway_unavailable",
                "The Gateway could not admit the Schedule enable.", json!({}))
        }
    };
    respond(status, &request, body)
}

#[derive(laravel::db::FromRow)]
struct OperationKey {
    id: i64,
    fingerprint: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Placement {
    command: String,
    checkout_path: String,
    root: Option<String>,
    source_is_laravel: Option<bool>,
}

async fn admit_once(
    schedule: &str,
    peer: SocketAddr,
    capture: Capture,
    keyed: Option<(&str, &str)>,
    request: &str,
) -> laravel::Result<Result<(i64, bool), Answer>> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(Err(answer)),
    };
    let input = capture.input;
    let node = input["node_id"].as_i64().unwrap_or_default();
    let instance = capture.instance;
    if node < 1 || instance < 1 || !canonical_uuid(schedule) || input["id"] != schedule
        || input["caller_node_id"] != caller.id || input["created"] != false
        || !input["production_control"].is_null() || !input["container"].is_null()
    {
        return Ok(Err(changed()));
    }
    if !allows_serving(caller.id, node).await? {
        return Ok(Err(error(StatusCode::FORBIDDEN, "node_access.required", "Node access is required.", json!({}))));
    }

    let _writer = engine::WRITER.lock().await;
    let mut tx = gateway_db()?.begin().await?;
    // Take the SQLite writer on the same owner the ordinary Schedule admission locks.
    tx.query("update instances set id=id where id=?").bind(instance).statement().await?;
    if let Some((key, fingerprint)) = keyed
        && let Some(previous) = tx
            .query("select id, idempotency_fingerprint as fingerprint from operations where kind=? and idempotency_key=?
                    union all select operation_id, fingerprint from operation_idempotency_aliases where kind=? and key=? limit 1")
            .bind(KIND).bind(key).bind(KIND).bind(key).select_one_as::<OperationKey>().await?
    {
        if previous.fingerprint.as_deref() != Some(fingerprint) {
            return Ok(Err(error(StatusCode::CONFLICT, "operation.idempotency_conflict",
                "This operation kind already has the Idempotency-Key with another target or input.", json!({}))));
        }
        return Ok(Ok((previous.id, false)));
    }

    let lock = fence(schedule);
    if tx.query("select id from operations where status in ('queued','running','waiting') and
        (lock_key=? or (target_type='instance_schedules' and target_id=? and kind like 'schedule.%'
          and json_extract(input,'$.id')=?)) limit 1")
        .bind(&lock).bind(instance).bind(schedule).scalar::<i64>().await?.is_some()
    {
        return Ok(Err(error(StatusCode::CONFLICT, "operation.target_busy", "Another Operation acts on this target.", json!({}))));
    }

    let current = tx.query(r"select s.command, i.checkout_path, coalesce(i.root,p.root) as root, i.source_is_laravel
        from schedules s join instances i on i.id=s.target_id join projects p on p.id=i.project_id
        join nodes n on n.id=i.node_id
        where s.id=? and s.target_id=? and s.host_node_id=? and s.target_type='instance' and s.trigger='node'
        and s.status='active' and s.desired_timer_state='disabled' and s.last_run_at is null
        and s.calendar=? and s.timeout_seconds=? and i.node_id=s.host_node_id
        and i.status='active' and i.provisioning_step='active'
        and n.status='active' and n.platform='linux' and coalesce(n.wireguard_ip,'')<>''
        and n.user=? and exists (select 1 from node_roles where node_id=n.id and role='app-dev' and status='active')
        and not exists (select 1 from node_roles where node_id=n.id and role='app-prod')
        and not exists (select 1 from instance_runtimes where instance_id=i.id)
        and not exists (select 1 from operations where kind='instance.migrate' and target_type='instance'
            and target_id=i.id and status in ('queued','running','waiting'))
        and not exists (select 1 from operations where kind in ('schedule.enable','schedule.run') and json_extract(input,'$.id')=s.id)
        and exists (select 1 from node_facts f, json_each(f.data,'$.accounts') a
            where f.node_id=n.id and f.kind='accounts' and f.subject=''
            and json_extract(a.value,'$.user')=n.user and json_extract(a.value,'$.group')=?
            and json_extract(a.value,'$.home')=? and json_extract(a.value,'$.shell')=?)")
        .bind(schedule).bind(instance).bind(node)
        .bind(input["calendar"].as_str()).bind(input["timeout_seconds"].as_i64()).bind(input["user"].as_str())
        .bind(input["group"].as_str()).bind(input["home"].as_str()).bind(input["shell"].as_str())
        .select_one_as::<Placement>().await?;
    let Some(current) = current else { return Ok(Err(changed())) };
    let command_hash = hex::encode(Sha256::digest(current.command.as_bytes()));
    if input["command_hash"] != command_hash || input["desired"] != "disabled" || input["login_shell"] != true
        || input["command"] != json!({"$secret":"schedule.command","id":instance})
        || input["working_directory"] != current.working_directory()
        || !future_at(&input, engine::now_ms())
    {
        return Ok(Err(changed()));
    }

    let at = laravel::time::Timestamp::now().strftime("%Y-%m-%d %H:%M:%S").to_string();
    let operation = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,lock_key,input,state,child_versions,
         status,sequence,attempts,triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (?,?,'instance_schedules',?,?,?,?,'[]','[]','queued',1,0,'operator',?,?,?,?,?) returning id")
        .bind(capture.operation_version).bind(KIND).bind(instance).bind(node).bind(&lock).bind(input.to_string())
        .bind(request).bind(keyed.map(|(key,_)| key)).bind(keyed.map(|(_,fingerprint)| fingerprint))
        .bind(&at).bind(&at).insert_returning_id().await?
        .ok_or_else(|| laravel::abort_with(500, "schedule.operation_missing"))?;
    let mut step = Step::host(STEP, node, Action::SystemdUnitEnsure, vec![], BUDGET_MS, RESEND_MS);
    step.target = format!("{node}:schedule-{schedule}");
    route_engine::bind(&mut tx, operation, &[step]).await?;
    tx.query("update operation_engine_steps set success='output' where operation_id=?")
        .bind(operation).statement().await?;
    firewall_notices::operation(&mut tx, operation, true, true).await?;
    tx.commit().await?;
    Ok(Ok((operation, true)))
}

impl Placement {
    fn working_directory(&self) -> String {
        if self.source_is_laravel != Some(true) {
            return self.checkout_path.clone();
        }
        let root = self.root.as_deref().unwrap_or_default();
        let root = root.strip_suffix("/public").unwrap_or(root);
        let checkout = self.checkout_path.trim_end_matches('/');
        if matches!(root, "" | "." | "public") {
            checkout.to_owned()
        } else {
            format!("{checkout}/{root}")
        }
    }
}

fn changed() -> Answer {
    error(StatusCode::CONFLICT, "schedule.target_unavailable", "The Schedule target is unavailable.", json!({}))
}

fn canonical_uuid(id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id)
}

pub fn fence(schedule: &str) -> String {
    format!("schedule:{schedule}")
}

pub fn future_at(input: &Value, at_ms: i64) -> bool {
    let Some(calendar) = input["calendar"].as_str().and_then(|calendar| calendar.strip_suffix(" UTC")) else {
        return false;
    };
    let Ok(fire) = format!("{calendar}Z").parse::<laravel::time::Timestamp>() else {
        return false;
    };
    fire.strftime("%Y-%m-%d %H:%M:%S").to_string() == calendar && fire.as_millisecond() > at_ms + FIRE_MARGIN_MS
}

pub fn order_input(step: &Step, input: &Value) -> laravel::Result<Value> {
    let id = input["id"].as_str().filter(|id| canonical_uuid(id))
        .ok_or_else(|| laravel::abort_with(422, "schedule.input_invalid"))?;
    if step.name != STEP || step.action != ACTION || input["node_id"] != step.node_id
        || step.target != format!("{}:schedule-{id}", step.node_id)
    {
        return Err(laravel::abort_with(422, "schedule.input_invalid"));
    }
    Ok(json!({"unit":format!("orbit-schedule-{id}.timer"),"enabled":true,"state":"running",
        "budget_ms":20_000,"strict":true,"report":true}))
}

pub fn evidence(output: &str) -> bool {
    serde_json::from_str::<Value>(output).is_ok_and(|read| {
        read["unit_file_state"] == "enabled" && read["active_state"] == "active"
            && read["changes"].as_i64().is_some() && read["next_elapse"].is_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_future_one_shot_calendar_qualifies() {
        let future = json!({"calendar":"2030-01-03 08:00:00 UTC"});
        let at = "2030-01-03T07:57:59Z".parse::<laravel::time::Timestamp>().unwrap().as_millisecond();
        assert!(future_at(&future, at));
        assert!(!future_at(&future, at + 1_000));
        assert!(!future_at(&json!({"calendar":"*-*-* 08:00:00 UTC"}), at));
        assert!(!future_at(&json!({"calendar":"2030-02-31 08:00:00 UTC"}), at));
    }

    #[test]
    fn only_the_bound_timer_can_report_schedule_enable() -> laravel::Result<()> {
        let id = "b622def1-2dfb-4eaf-bf79-9267fc938b7f";
        let input = json!({"id":id,"node_id":2});
        let mut step = Step::host(STEP, 2, Action::SystemdUnitEnsure, vec![], BUDGET_MS, RESEND_MS);
        step.target = format!("2:schedule-{id}");
        assert_eq!(order_input(&step, &input)?, json!({"unit":format!("orbit-schedule-{id}.timer"),
            "enabled":true,"state":"running","budget_ms":20000,"strict":true,"report":true}));
        assert!(order_input(&step, &json!({"id":id,"node_id":3})).is_err());
        assert!(evidence(r#"{"unit_file_state":"enabled","active_state":"active","changes":2,"next_elapse":""}"#));
        assert!(!evidence(r#"{"unit_file_state":"enabled","active_state":"active","changes":2}"#));
        assert!(!evidence(r#"{"unit_file_state":"enabled","active_state":"active","changes":"2","next_elapse":""}"#));
        Ok(())
    }
}
