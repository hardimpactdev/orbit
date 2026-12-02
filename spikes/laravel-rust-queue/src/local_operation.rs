//! Settlement of a bound Gateway plan with no engine steps.
use laravel::db::AnyTransaction;
use serde_json::{Value, json};

pub const METRICS_EXPORTER: &str = "metrics.exporter_preference";
pub const INSTANCE_COMPLETE: &str = "instance.complete_prepared";

pub fn for_kind(kind: &str) -> bool {
    metrics_kind(kind) || kind == "instance.complete"
}

fn metrics_kind(kind: &str) -> bool {
    matches!(kind, "metrics.exporter_enable" | "metrics.exporter_disable")
}

#[derive(laravel::db::FromRow)]
struct Operation {
    kind: String,
    operation_version: i64,
    parent_operation_id: Option<i64>,
    target_type: String,
    target_id: i64,
    node_id: Option<i64>,
    triggered_by: Option<String>,
    lock_key: Option<String>,
    input: String,
    state: String,
    status: String,
    sequence: i64,
    cancel_ms: Option<i64>,
}

fn metrics_result(row: &Operation, state: &Value) -> Option<Value> {
    let node = row.node_id?;
    let input: Value = serde_json::from_str(&row.input).ok()?;
    let enabled = row.kind == "metrics.exporter_enable";
    let preference = if enabled { "enabled" } else { "disabled" };
    (metrics_kind(&row.kind)
        && row.operation_version == 1
        && row.parent_operation_id.is_none()
        && row.target_type == "metrics"
        && row.target_id == node
        && input["exporter_node_id"].as_i64() == Some(node)
        && input["enabled"].as_bool() == Some(enabled)
        && ["metrics_address", "runtime", "service"]
            .iter()
            .all(|&key| input.get(key).is_some_and(Value::is_null))
        && state["engine"]["observed_preference"] == preference)
        .then(|| json!({"node_id": node, "status": preference, "preference_only": true}))
}

/// Record the claim and its zero-step result. The PHP subscriber still owns terminal projection.
async fn claim_completion(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    row: &Operation,
    mut state: Value,
    deadline_event: bool,
    deadline_ms: i64,
    pending: bool,
) -> laravel::Result<()> {
    let invalid = || super::engine::fail("engine.local_plan_mismatch");
    let node = row.node_id.ok_or_else(invalid)?;
    let input: Value = serde_json::from_str(&row.input).map_err(|_| invalid())?;
    let create = input["create_operation_id"].as_i64().ok_or_else(invalid)?;
    let engine = &state["engine"];
    let fence = format!("instance:{}", row.target_id);
    let caller = format!("node:{node}");
    if row.kind != "instance.complete"
        || row.operation_version != 1
        || row.parent_operation_id.is_some()
        || row.target_type != "instance"
        || row.triggered_by.as_deref() != Some(caller.as_str())
        || input["instance_id"].as_i64() != Some(row.target_id)
        || input["node_id"].as_i64() != Some(node)
        || engine["create_operation_id"].as_i64() != Some(create)
        || !input.get("route_id").is_some_and(Value::is_null)
        || !state["conn_launch_owner"].is_null()
        || !state["swamp_start"].is_null()
    {
        return Err(invalid());
    }
    if terminal(&row.status) {
        return Ok(());
    }
    let plan = &input["direct_provisioning"];
    if !pending
        || row.lock_key.as_deref() != Some(fence.as_str())
        || plan["instance_id"].as_i64() != Some(row.target_id)
        || !["database", "server_database", "server_valkey"]
            .iter()
            .all(|&key| plan[key].is_null())
        || !plan["container"]["processes"]
            .as_array()
            .is_some_and(Vec::is_empty)
    {
        return Err(invalid());
    }
    let outcome = json!({"operation_id": id, "instance_id": row.target_id, "node_id": node, "create_operation_id": create, "ready": true});
    if row.status == "running" && engine["outcome"] == outcome {
        return Ok(());
    }
    if row.status != "queued" || !engine["outcome"].is_null() || !engine["started_ms"].is_null() {
        return Err(invalid());
    }
    if deadline_event || row.cancel_ms.is_some() {
        return Ok(());
    }
    let valid_create = tx.query("select id from operations where id = ? and kind = 'instance.create'
        and target_type = 'instance' and target_id = ? and node_id = ? and parent_operation_id is null
        and status in ('succeeded','failed','cancelled','interrupted')
        and json_extract(result,'$.services') = 'seed'
        and json_type(input,'$.direct_provisioning.container') = 'object'
        and json_extract(state,'$.conn_launch_owner') is null and json_extract(input,'$.conn_launch_operation_id') is null")
        .bind(create).bind(row.target_id).bind(node).scalar::<i64>().await?;
    if valid_create != Some(create) {
        return Err(invalid());
    }
    let run_seconds = engine["run_budget_seconds"]
        .as_i64()
        .filter(|seconds| *seconds == 1800)
        .ok_or_else(invalid)?;
    let started = super::engine::now_ms();
    if started >= deadline_ms {
        return Ok(());
    }
    state["engine"]["started_ms"] = json!(started);
    state["engine"]["finished_ms"] = json!(super::engine::now_ms());
    state["engine"]["deadline_ms"] = json!(started + run_seconds * 1000);
    state["engine"]["budget_seconds"] = json!(run_seconds);
    state["engine"]["outcome"] = outcome;

    let updated = tx.query("update operations set status = 'running', state = ?,
        started_at = strftime('%Y-%m-%d %H:%M:%f', ? / 1000.0, 'unixepoch'),
        dispatched_at = datetime(? / 1000, 'unixepoch'), updated_at = datetime(? / 1000, 'unixepoch'), sequence = sequence + 1
        where id = ? and sequence = ? and status = 'queued' and lock_key = ? and started_at is null and cancel_requested_at is null")
        .bind(state.to_string()).bind(started).bind(started).bind(started).bind(id).bind(row.sequence).bind(fence)
        .statement().await?;
    if updated.rows_affected() != 1 {
        return Err(super::engine::fail("engine.local_settlement_unconfirmed"));
    }
    super::firewall_notices::operation(tx, id, false, true).await
}

fn terminal(status: &str) -> bool {
    matches!(status, "succeeded" | "failed" | "cancelled" | "interrupted")
}

enum Outcome {
    Succeeded,
    Cancelled,
    TimedOut,
}

fn outcome(
    deadline_event: bool,
    cancel_ms: Option<i64>,
    deadline_ms: i64,
    now: i64,
) -> Option<Outcome> {
    if cancel_ms.is_some_and(|cancel| cancel < deadline_ms) {
        Some(Outcome::Cancelled)
    } else if now >= deadline_ms {
        Some(Outcome::TimedOut)
    } else if !deadline_event {
        Some(Outcome::Succeeded)
    } else {
        None
    }
}

/// The caller has claimed the SQLite writer. A lost event can retry this same plan without a step or another admission.
pub async fn settle(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    deadline_event: bool,
) -> laravel::Result<()> {
    let invalid = || super::engine::fail("engine.local_plan_mismatch");
    let row = tx.query("select kind, operation_version, parent_operation_id, target_type, target_id, node_id, triggered_by, lock_key,
        input, state, status, sequence, cast(round(unixepoch(cancel_requested_at, 'subsec') * 1000) as integer) as cancel_ms
        from operations where id = ?")
        .bind(id).select_one_as::<Operation>().await?.ok_or_else(invalid)?;
    let mut state: Value = serde_json::from_str(&row.state).map_err(|_| invalid())?;
    if state["engine"]["owner"] != "rust" || state["swamp_run_id"] != format!("engine-{id}") {
        return Err(invalid());
    }
    let deadline_ms = state["engine"]["deadline_ms"]
        .as_i64()
        .filter(|ms| *ms > 0)
        .ok_or_else(invalid)?;
    let budget = state["engine"]["budget_seconds"]
        .as_i64()
        .filter(|seconds| *seconds > 0)
        .ok_or_else(invalid)?;
    let pending = state["engine"]["start_pending"]
        .as_bool()
        .ok_or_else(invalid)?;
    let result = match state["engine"]["local_plan"].as_str() {
        Some(INSTANCE_COMPLETE) => {
            return claim_completion(tx, id, &row, state, deadline_event, deadline_ms, pending)
                .await;
        }
        Some(METRICS_EXPORTER) => metrics_result(&row, &state).ok_or_else(invalid)?,
        _ => return Err(invalid()),
    };
    if terminal(&row.status) {
        return Ok(());
    }
    if row.status != "queued" || !pending {
        return Err(invalid());
    }

    let started_ms = super::engine::now_ms();
    let finished_ms = super::engine::now_ms();
    let (status, error, result, start, cancel) = match outcome(
        deadline_event,
        row.cancel_ms,
        deadline_ms,
        finished_ms,
    ) {
        Some(Outcome::Succeeded) => ("succeeded", None, Some(result), Some(started_ms), None),
        Some(Outcome::Cancelled) => ("cancelled", None, None, None, None),
        Some(Outcome::TimedOut) => {
            let code = "operation.timed_out";
            state["native_failure"] = json!({"detail": format!("The Operation exceeded its {budget}-second run budget.")});
            (
                "failed",
                Some(code),
                Some(json!({"error_code": code})),
                None,
                Some(finished_ms),
            )
        }
        None => return Ok(()),
    };
    state["engine"]["start_pending"] = json!(false);
    state["engine"]["started_ms"] = json!(start);
    state["engine"]["finished_ms"] = json!(finished_ms);
    let updated = tx.query("update operations set status = ?, error_code = ?, result = ?, state = ?,
        started_at = datetime(? / 1000, 'unixepoch'), finished_at = datetime(? / 1000, 'unixepoch'),
        cancel_requested_at = coalesce(cancel_requested_at, datetime(? / 1000, 'unixepoch')),
        current_step = null, failed_step = null, lock_key = null, sequence = sequence + 1,
        updated_at = datetime(? / 1000, 'unixepoch')
        where id = ? and sequence = ? and status = 'queued' and json_extract(state, '$.engine.start_pending') = 1")
        .bind(status).bind(error).bind(result.map(|result| result.to_string())).bind(state.to_string())
        .bind(start).bind(finished_ms).bind(cancel).bind(finished_ms).bind(id).bind(row.sequence)
        .statement().await?;
    if updated.rows_affected() != 1 {
        return Err(super::engine::fail("engine.local_settlement_unconfirmed"));
    }
    super::firewall_notices::operation(tx, id, false, true).await
}
