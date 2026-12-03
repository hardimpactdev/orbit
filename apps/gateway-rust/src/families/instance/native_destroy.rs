//! Shared admission for the native Instance destroy workflow.

use std::collections::BTreeSet;

use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use crate::{engine, firewall_swamp};

use super::{alias_intents::publishing_nodes, removal_inventory};

/// The captured runtime and Route inputs contain references to execution copies.
/// The privileged worker stores the database intent before assembly.
#[allow(dead_code, reason = "Used by Conn and Task removal admission")]
pub(crate) struct Captured {
    pub ssh_execution: Value,
    pub runtime: Value,
    pub native_processes: Vec<Value>,
    pub teardown: Value,
    pub route_mutations: Value,
    pub execution_secrets: Value,
    pub publication_nodes: Vec<i64>,
    pub database: Value,
}

#[allow(dead_code, reason = "Used by Conn and Task removal admission")]
pub(crate) fn intent(mut envelope: Value, capture: Captured) -> laravel::Result<Value> {
    let invalid = || engine::fail("engine.instance_plan_mismatch");
    let instance = envelope["instance_id"].as_i64().ok_or_else(invalid)?;
    let node = envelope["node_id"].as_i64().ok_or_else(invalid)?;
    let user = capture.ssh_execution["target"]["user"]
        .as_str()
        .ok_or_else(invalid)?;
    if capture.ssh_execution["target"]["node_id"] != node
        || capture.database["owner_instance_id"] != instance
        || !capture.database["intent_id"]
            .as_i64()
            .is_some_and(|id| id > 0)
    {
        return Err(invalid());
    }
    let mut native_runtime = capture.runtime.clone();
    native_runtime
        .as_object_mut()
        .ok_or_else(invalid)?
        .insert("processes".into(), json!(capture.native_processes));
    envelope["environment"] = json!("development");
    let mut seen = BTreeSet::new();
    let participants = std::iter::once(node)
        .chain(capture.publication_nodes.iter().copied())
        .filter(|id| seen.insert(*id))
        .collect::<Vec<_>>();
    envelope["participant_node_ids"] = json!(participants);
    envelope["native_destroy"] = json!({
        "ssh_execution":capture.ssh_execution,"native_runtime":native_runtime,
        "route_mutations":capture.route_mutations,"execution_secrets":capture.execution_secrets,
    });
    envelope["direct_destroy"] = json!({
        "node_id":node,"node_user":user,"runtime":capture.runtime,"teardown":capture.teardown,
        "routes":[],"publication_node_ids":capture.publication_nodes,"database":capture.database,
    });
    envelope["run_budget_seconds"] = json!(container_budget(&envelope)?);
    Ok(envelope)
}

pub(crate) fn container_budget(envelope: &Value) -> laravel::Result<usize> {
    let invalid = || engine::fail("engine.instance_plan_mismatch");
    let database = &envelope["direct_destroy"]["database"];
    let has_databases = ["servers", "sqlite", "connection_ids"]
        .into_iter()
        .any(|key| {
            database[key]
                .as_array()
                .is_some_and(|values| !values.is_empty())
        });
    let routes = envelope["members"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .filter(|member| member["route_id"].is_i64())
        .count()
        + envelope["additional_route_ids"]
            .as_array()
            .ok_or_else(invalid)?
            .len();
    Ok(600 + 330 * routes + if has_databases { 180 } else { 0 })
}

/// Persist the stock removal ledger and admit or wait using the same tables
/// PHP uses for publication. The stock promoter starts waiting native rows.
pub(super) async fn bind(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    node: i64,
    input: &Value,
) -> laravel::Result<()> {
    removal_inventory::record(tx, input).await?;
    let mut nodes = BTreeSet::new();
    if input["route_withdrawn"] != true {
        publishing_nodes(input, &mut nodes)?;
    }
    let nodes = serde_json::to_string(&nodes)?;
    let reason = wait_reason(tx, id, &nodes, input).await?;
    if let Some(reason) = reason {
        let mut state = json!({
            "hold_nodes":serde_json::from_str::<Value>(&nodes)?,
            "hold_wait_reason":reason,
        });
        if crate::broadcast_stage::enabled() {
            state["swamp_start"]["broadcast"] = json!("rust");
        }
        tx.query("update operations set status='waiting',sequence=sequence+1,state=?,updated_at=? where id=?")
            .bind(state.to_string()).bind(engine::now()).bind(id).statement().await?;
        return Ok(());
    }

    tx.query(
        "insert into route_withdrawal_holds (node_id,operation_id,created_at)
              select value,?,? from json_each(?)",
    )
    .bind(id)
    .bind(engine::now())
    .bind(&nodes)
    .statement()
    .await?;
    firewall_swamp::start(tx, id, node, Some("operation-instance-destroy")).await?;
    if crate::broadcast_stage::enabled() {
        tx.query("update operations set state=json_set(state,'$.swamp_start.broadcast','rust') where id=?")
            .bind(id).statement().await?;
    }
    Ok(())
}

async fn wait_reason(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    nodes: &str,
    input: &Value,
) -> laravel::Result<Option<String>> {
    let after = input["after_operation_id"].as_i64();
    let now = engine::now();
    tx.query(
        "with current as (select id,node_id,input from operations where id=?),
         target_nodes as (select value node_id from json_each(?)),
         open_removals as (
           select id,node_id, json_extract(input,'$.instance_id') % 64 slot from operations
           where kind in ('instance.destroy','instance.unregister')
             and (status in ('queued','running','waiting') or (
               status='failed' and error_code='operation.timed_out'
                 and json_extract(state,'$.engine.receipt_outcome') is null
                 and (lock_key is not null or (
                   json_type(state,'$.native_timeout') in ('array','object')
                     and json_extract(state,'$.native_timeout.native_terminal_status') is null
                     and json_extract(state,'$.native_cancel_confirmed_at') is null
                     and datetime(finished_at)>datetime(?,'-15 minutes')
                 ))
             ))
         ),
         waiting_slots as (
           select waiter.id from open_removals waiter
             join open_removals older on older.id<waiter.id and older.node_id=waiter.node_id and older.slot=waiter.slot
         ),
         sharers as (
           select h.node_id,o.kind,o.input from route_withdrawal_holds h
           left join operations o on o.id=h.operation_id
           where h.operation_id<>? and h.node_id in (select node_id from target_nodes)
         )
         select case
           when exists(select 1 from operations where id=? and status in ('queued','running','waiting'))
             then 'after_operation'
           when exists (
             select 1 from operations w,current c where w.id<c.id
               and w.kind in ('instance.create','instance.complete','instance.destroy','instance.unregister',
                 'instance.clone','instance.transfer','instance.migrate','instance.restore',
                 'route.create','route.update','route.destroy','route.target_set')
               and w.status='waiting' and json_extract(w.state,'$.swamp_run_id') is null
               and not exists(select 1 from operations p where p.id=json_extract(w.input,'$.after_operation_id')
                 and p.status in ('queued','running','waiting'))
               and w.id not in (select id from waiting_slots)
               and exists(select 1 from json_each(w.state,'$.hold_nodes') n
                 join target_nodes t on t.node_id=n.value where n.type='integer')
           ) then 'waiter_first'
           when exists(select 1 from current where id in (select id from waiting_slots)) then 'instance_slot'
           when exists(select 1 from route_publication_holds h,current c
             where h.operation_id<>c.id and h.node_id in (select node_id from target_nodes)
               and (h.lease_until is null or datetime(h.lease_until)>=datetime(?))) then 'nodes_held'
           when exists(select 1 from sharers group by node_id having count(*)>=8) then 'share_cap'
           when exists(select 1 from sharers where kind in ('instance.destroy','instance.unregister')
             group by node_id having count(*)>=4) then 'removal_cap'
           when exists(select 1 from sharers s,current c where s.kind in ('instance.destroy','instance.unregister')
             and json_extract(s.input,'$.native_destroy.route_mutations.restore.routes[0].route_id') % 16
              = json_extract(c.input,'$.native_destroy.route_mutations.restore.routes[0].route_id') % 16)
             then 'removal_slot'
         end",
    )
    .bind(id)
    .bind(nodes)
    .bind(&now)
    .bind(id)
    .bind(after)
    .bind(&now)
    .scalar::<Option<String>>()
    .await
    .map(Option::flatten)
}
