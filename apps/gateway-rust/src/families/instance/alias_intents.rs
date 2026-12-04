//! Shared intent capture for public Instance aliases.

use std::collections::BTreeSet;
pub(crate) mod attachments;
pub(crate) mod branch;
pub(crate) mod clone_environment;
pub(crate) mod container;
pub(crate) mod create_request;
pub(crate) mod destruction;
pub(crate) mod placement;
pub(crate) mod route;

use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use crate::{engine, route_publication};

/// Collect every Node whose files a Route write touches (matches PHP `RouteWriteNodes::of`).
pub(crate) fn write_nodes(input: &Value) -> Vec<i64> {
    fn collect(value: &Value, nodes: &mut BTreeSet<i64>) {
        match value {
            Value::Object(fields) => {
                for (key, child) in fields {
                    if matches!(
                        key.as_str(),
                        "site_nodes" | "edge_nodes" | "retire_nodes" | "dns_node_ids"
                    ) && let Some(items) = child.as_array()
                    {
                        for item in items.iter().filter_map(Value::as_i64) {
                            nodes.insert(item);
                        }
                    } else if key == "publications"
                        && let Some(items) = child.as_array()
                    {
                        for item in items {
                            if item["serves_routes"] == true
                                && let Some(node) = item["node_id"].as_i64()
                            {
                                nodes.insert(node);
                            }
                        }
                    } else if key == "dns"
                        && let Some(items) = child.as_array()
                    {
                        for item in items {
                            if let Some(node) = item["node_id"].as_i64() {
                                nodes.insert(node);
                            }
                        }
                    }
                    collect(child, nodes);
                }
            }
            Value::Array(items) => {
                for child in items {
                    collect(child, nodes);
                }
            }
            _ => {}
        }
    }
    let mut nodes = BTreeSet::new();
    collect(input, &mut nodes);
    nodes.into_iter().collect()
}

/// Refuse a Route write while an open engine-run Route update or destroy writes one of its Nodes
/// (matches PHP `RouteWriteNodes::refuseBesideEngine`).
pub(crate) async fn refuse_beside_engine_route_write(
    tx: &mut AnyTransaction<'_>,
    input: &Value,
) -> laravel::Result<Option<crate::activity_http::Answer>> {
    let nodes = write_nodes(input);
    if nodes.is_empty() {
        return Ok(None);
    }
    let nodes_json = serde_json::to_string(&nodes)?;
    let blocking = tx
        .query(
            "select o.id from operations o
             where o.kind in ('route.update','route.destroy')
               and o.status not in ('succeeded','failed','cancelled','interrupted')
               and json_extract(o.state,'$.engine.owner') = 'rust'
               and exists (
                   select 1 from json_each(o.write_nodes) w
                   join json_each(?) t on t.value = w.value
                   where w.type = 'integer'
               )
             order by o.id limit 1",
        )
        .bind(&nodes_json)
        .scalar::<i64>()
        .await?;
    Ok(blocking.map(|operation_id| {
        crate::activity_http::error(
            laravel::axum::http::StatusCode::CONFLICT,
            "route.publication_held",
            "An engine-run Route update writes a Node of this Route write.",
            json!({"operation_id": operation_id}),
        )
    }))
}

async fn older_waiter_overlaps(
    tx: &mut AnyTransaction<'_>,
    operation_id: i64,
    nodes_json: &str,
    now: &str,
) -> laravel::Result<bool> {
    let exists = tx
        .query(
            "with open_removals as (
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
             target_nodes as (select value node_id from json_each(?))
             select 1 from operations w where w.id < ?
               and w.kind in ('instance.create','instance.complete','instance.destroy','instance.unregister',
                 'instance.clone','instance.transfer','instance.migrate','instance.restore',
                 'route.create','route.update','route.destroy','route.target_set')
               and w.status='waiting' and json_extract(w.state,'$.swamp_run_id') is null
               and not exists(select 1 from operations p where p.id=json_extract(w.input,'$.after_operation_id')
                 and p.status in ('queued','running','waiting'))
               and w.id not in (select id from waiting_slots)
               and exists(select 1 from json_each(w.state,'$.hold_nodes') n
                 join target_nodes t on t.node_id=n.value where n.type='integer')
             limit 1",
        )
        .bind(now)
        .bind(nodes_json)
        .bind(operation_id)
        .scalar::<i64>()
        .await?;
    Ok(exists.is_some())
}

/// Admit a clone `instance.create` Route publication (matches `ClonePublication` + `RoutePublicationHolds::admit`).
/// Returns `Ok(None)` when published with holds acquired (or no Route); returns `Ok(Some(reason))` when deferred
/// (and strips the publication keys from `input`).
pub(crate) async fn admit_clone_create_publication(
    tx: &mut AnyTransaction<'_>,
    operation_id: i64,
    input: &mut Value,
) -> laravel::Result<Option<&'static str>> {
    if input["route_create"].is_null() {
        return Ok(None);
    }
    let mut nodes = BTreeSet::new();
    publishing_nodes(input, &mut nodes)?;
    if nodes.is_empty() {
        return Ok(None);
    }
    let nodes_vec: Vec<i64> = nodes.into_iter().collect();
    let nodes_json = serde_json::to_string(&nodes_vec)?;
    let now = engine::now();
    tx.query(
        "delete from route_publication_holds
         where lease_until is not null and datetime(lease_until) < datetime(?)
           and node_id in (select value from json_each(?))",
    )
    .bind(&now)
    .bind(&nodes_json)
    .statement()
    .await?;

    let shares_nodes = ["php_files", "dns", "ingress", "lan"].iter().all(|key| {
        input["route_create"][key].is_null()
            || input["route_create"][key]
                .as_array()
                .is_some_and(Vec::is_empty)
    });

    let refused = if older_waiter_overlaps(tx, operation_id, &nodes_json, &now).await? {
        Some("waiter_first")
    } else if shares_nodes {
        let exclusive = tx
            .query(
                "select 1 from route_publication_holds
                 where operation_id <> ? and node_id in (select value from json_each(?)) limit 1",
            )
            .bind(operation_id)
            .bind(&nodes_json)
            .scalar::<i64>()
            .await?
            .is_some();
        if exclusive {
            Some("nodes_held")
        } else {
            let full = tx
                .query(
                    "select 1 from route_withdrawal_holds
                     where operation_id <> ? and node_id in (select value from json_each(?))
                     group by node_id having count(*) >= 8 limit 1",
                )
                .bind(operation_id)
                .bind(&nodes_json)
                .scalar::<i64>()
                .await?
                .is_some();
            if full {
                Some("share_cap")
            } else {
                for node in &nodes_vec {
                    tx.query(
                        "insert or ignore into route_withdrawal_holds (node_id,operation_id,created_at)
                         values (?,?,?)",
                    )
                    .bind(*node)
                    .bind(operation_id)
                    .bind(&now)
                    .statement()
                    .await?;
                }
                None
            }
        }
    } else {
        let held = tx
            .query(
                "select 1 from route_publication_holds
                   where operation_id <> ? and node_id in (select value from json_each(?))
                 union all
                 select 1 from route_withdrawal_holds
                   where operation_id <> ? and node_id in (select value from json_each(?))
                 limit 1",
            )
            .bind(operation_id)
            .bind(&nodes_json)
            .bind(operation_id)
            .bind(&nodes_json)
            .scalar::<i64>()
            .await?
            .is_some();
        if held {
            Some("nodes_held")
        } else {
            for node in &nodes_vec {
                route_publication::acquire(tx, operation_id, *node, &now).await?;
            }
            None
        }
    };

    if let Some(reason) = refused {
        if let Some(obj) = input.as_object_mut() {
            for key in [
                "route_create",
                "route_lifecycle",
                "certificates",
                "execution_secrets",
                "mode",
            ] {
                obj.remove(key);
            }
            let node_id = obj.get("node_id").and_then(Value::as_i64).unwrap_or(0);
            obj.insert("participant_node_ids".into(), json!([node_id]));
            if let Some(dp) = obj
                .get_mut("direct_provisioning")
                .and_then(Value::as_object_mut)
            {
                dp.insert("route".into(), Value::Null);
            }
        }
        return Ok(Some(reason));
    }
    Ok(None)
}

pub(super) fn publishing_nodes(value: &Value, nodes: &mut BTreeSet<i64>) -> laravel::Result<()> {
    match value {
        Value::Object(fields) => {
            if let Some(publications) = fields.get("publications").and_then(Value::as_array) {
                for publication in publications
                    .iter()
                    .filter(|publication| publication["serves_routes"] == true)
                {
                    let node = publication["node_id"]
                        .as_i64()
                        .filter(|id| *id > 0)
                        .ok_or_else(|| engine::fail("engine.instance_plan_mismatch"))?;
                    nodes.insert(node);
                }
            }
            for child in fields.values() {
                publishing_nodes(child, nodes)?;
            }
        }
        Value::Array(children) => {
            for child in children {
                publishing_nodes(child, nodes)?;
            }
        }
        _ => {}
    }
    Ok(())
}
