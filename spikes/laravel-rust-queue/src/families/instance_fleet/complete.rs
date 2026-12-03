//! Complete the admitted clone through R5 or the bounded signed service graph.
use serde_json::{Value, json};

use super::{claim, end, gateway_db, incompatible, load};
use crate::{engine, families::receipt_plan};

pub(super) const KIND: &str = "instance.complete";
pub(crate) const PLAN: &str = "instance.complete.r5";
pub(crate) const SERVICES_PLAN: &str = "instance.complete.r1";

async fn services_plan(id: i64) -> laravel::Result<bool> {
    let rows = gateway_db()?
        .query("select count(*) from operations where id=? and kind=? and target_type='instance'
            and operation_version=1 and json_extract(state,'$.engine.receipt_plan.kind')=?")
        .bind(id).bind(KIND).bind(KIND).scalar::<i64>().await?;
    Ok(rows == Some(1))
}

pub(super) async fn receipt(node: i64, line: Value) -> laravel::Result<()> {
    let Some((id, _)) = engine::receipt_step(&line)? else { return Ok(()) };
    if services_plan(id).await? {
        receipt_plan::on_receipt(node, line).await?;
    }
    Ok(())
}

fn create_id(input: &Value, target: i64) -> Option<i64> {
    let plan = &input["direct_provisioning"];
    let id = input["create_operation_id"].as_i64().filter(|id| *id > 0)?;
    (plan["instance_id"] == target
        && input.get("route_id").is_some_and(Value::is_null)
        && input["route_create"].is_null()
        && ["database", "server_database", "server_valkey"]
            .iter()
            .all(|key| plan.get(*key).is_some_and(Value::is_null))
        && plan["container"]["processes"]
            .as_array()
            .is_some_and(Vec::is_empty))
    .then_some(id)
}

pub(super) async fn advance(id: i64, deadline: bool) -> laravel::Result<()> {
    if services_plan(id).await? {
        return receipt_plan::advance(id, deadline).await;
    }
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    let Some((row, input, mut state)) = load(&mut tx, id, KIND, PLAN).await? else {
        return Ok(());
    };
    if !state["engine"]["finished_ms"].is_null() || (deadline && row.status == "queued") {
        return Ok(());
    }
    if row.triggered_by.as_deref() != Some(&format!("node:{}", row.node_id))
        || row.lock_key.as_deref() != Some(&format!("instance:{}", row.target_id))
    {
        return Err(incompatible());
    }
    let create = create_id(&input, row.target_id).ok_or_else(incompatible)?;
    let checked = tx.query("select count(*) from operations c where c.id = ?
        and c.kind = 'instance.create' and c.target_type = 'instance' and c.target_id = ?
        and c.node_id = ? and c.status in ('succeeded','failed','cancelled','interrupted')
        and json_extract(c.result, '$.services') = 'seed'
        and json_type(c.input, '$.direct_provisioning.container') = 'object'
        and not exists (select 1 from operations newer where newer.kind = c.kind
            and newer.target_type = c.target_type and newer.target_id = c.target_id and newer.id > c.id)
        and exists (select 1 from instances i join instance_runtimes r on r.instance_id = i.id
            where i.id = c.target_id and i.node_id = c.node_id and r.node_id = c.node_id
            and i.name <> 'default'
            and (i.status = 'source_resolved' or i.status = 'removing')
            and i.starting_commit is not null and r.clone_source_instance_id is not null
            and r.power_state = 'running' and r.incus_project = 'orbit-instances'
            and r.fleet_start_pending = 0)
        and not exists (select 1 from operations f where f.kind = 'instance.fleet'
            and f.target_type = 'instance' and f.target_id = c.target_id
            and f.status in ('queued','running'))
        and not exists (select 1 from route_targets where instance_id = c.target_id)
        and not exists (select 1 from operation_engine_steps where operation_id = ?)")
        .bind(create).bind(row.target_id).bind(row.node_id).bind(id).scalar::<i64>().await?;
    if checked != Some(1) {
        return Err(incompatible());
    }
    claim(&mut tx, id, &row, &mut state).await?;
    let started = state["engine"]["started_ms"]
        .as_i64()
        .ok_or_else(incompatible)?;
    let budget = state["engine"]["budget_seconds"]
        .as_i64()
        .filter(|seconds| *seconds > 0)
        .ok_or_else(incompatible)?;
    state["engine"]["deadline_ms"] = json!(started + 1000 * budget);
    let cancelled = row.cancel_requested_at.is_some();
    end(
        &mut tx,
        id,
        state,
        json!({
            "status": if cancelled { "cancelled" } else { "succeeded" },
            "error_code": cancelled.then_some("operation.cancelled"),
            "result": {"instance_id": row.target_id, "ready": !cancelled}
        }),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_even_an_already_published_route_and_any_work() {
        let input = json!({"create_operation_id": 41, "route_id": null, "direct_provisioning": {
            "instance_id": 7, "database": null, "server_database": null, "server_valkey": null,
            "container": {"processes": []}
        }});
        assert_eq!(create_id(&input, 7), Some(41));
        for (path, value) in [
            ("/route_id", json!(5)),
            ("/direct_provisioning/server_valkey", json!({})),
            ("/direct_provisioning/container/processes", json!([{}])),
        ] {
            let mut changed = input.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert_eq!(create_id(&changed, 7), None);
        }
    }
}
