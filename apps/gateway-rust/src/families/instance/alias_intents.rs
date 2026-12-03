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
use serde_json::{Map, Value, json};

use super::completion::CompleteSource;
use crate::{engine, route_publication};

/// Assemble the completion from its admitted create lineage and the current
/// rendered Process units. Database intent remains pinned to the create.
#[allow(
    dead_code,
    reason = "The Conn public aliases will call this during admission"
)]
pub(crate) fn completion(
    instance: i64,
    source: &CompleteSource,
    processes: Vec<Value>,
    publication: Option<Map<String, Value>>,
) -> laravel::Result<Value> {
    let invalid = || engine::fail("engine.instance_plan_mismatch");
    let original = &source.create_input["direct_provisioning"];
    let mut container = original["container"].clone();
    if !container.is_object()
        || !source.create_input["ssh_execution"].is_object()
        || processes.iter().any(|unit| !unit.is_object())
    {
        return Err(invalid());
    }
    container["processes"] = json!(processes);
    let route = &source.create_input["route_id"];
    let mut intent = json!({
        "instance_id": instance,
        "project_id": source.project_id,
        "node_id": source.node_id,
        "name": source.name,
        "create_operation_id": source.create_operation_id,
        "route_id": route,
        "ssh_execution": source.create_input["ssh_execution"],
        "direct_provisioning": {
            "instance_id": instance,
            "database": original["database"],
            "server_database": original["server_database"],
            "server_valkey": original["server_valkey"],
            "container": container,
        },
    });
    if let Some(publication) = publication {
        if !route.as_i64().is_some_and(|id| id > 0)
            || publication
                .get("route_create")
                .is_none_or(|create| create["route_id"] != *route)
        {
            return Err(invalid());
        }
        let fields = intent.as_object_mut().ok_or_else(invalid)?;
        if publication.keys().any(|name| fields.contains_key(name)) {
            return Err(invalid());
        }
        fields.extend(publication);
    }
    Ok(intent)
}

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

/// Admit `instance.complete` Route publication holds (matches `RoutePublicationHolds::admit`).
/// Returns `Ok(true)` when ready to start now (holds acquired or no Route); returns `Ok(false)` when
/// the Operation was moved to `waiting` with `hold_nodes` and `hold_wait_reason`.
#[allow(
    dead_code,
    reason = "Shared completion publication helper retained for core instance completion"
)]
pub(crate) async fn admit_completion_publication(
    tx: &mut AnyTransaction<'_>,
    operation_id: i64,
    intent: &Value,
) -> laravel::Result<bool> {
    if intent["route_create"].is_null() {
        return Ok(true);
    }
    let mut nodes = BTreeSet::new();
    publishing_nodes(intent, &mut nodes)?;
    if nodes.is_empty() {
        return Ok(true);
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

    let refused = if older_waiter_overlaps(tx, operation_id, &nodes_json, &now).await? {
        Some("waiter_first")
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
        if held { Some("nodes_held") } else { None }
    };

    if let Some(reason) = refused {
        let state = json!({
            "hold_nodes": nodes_vec,
            "hold_wait_reason": reason,
        });
        tx.query(
            "update operations set status='waiting', sequence=sequence+1, state=?, updated_at=? where id=?",
        )
        .bind(state.to_string())
        .bind(&now)
        .bind(operation_id)
        .statement()
        .await?;
        return Ok(false);
    }

    for node in &nodes_vec {
        route_publication::acquire(tx, operation_id, *node, &now).await?;
    }
    Ok(true)
}

/// Acquire all publishing Nodes for an unpublished Route under the caller's
/// writer reservation, before the completion binder checks the holds.
#[allow(
    dead_code,
    reason = "The Conn public aliases will call this during admission"
)]
pub(crate) async fn hold_publication(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    intent: &Value,
) -> laravel::Result<()> {
    if intent["route_create"].is_null() {
        return Ok(());
    }
    let mut nodes = BTreeSet::new();
    publishing_nodes(intent, &mut nodes)?;
    for &node in &nodes {
        if route_publication::held(tx, node).await? {
            return Err(laravel::abort_with(409, "route.publication_held"));
        }
    }
    let now = engine::now();
    for node in nodes {
        route_publication::acquire(tx, operation, node, &now).await?;
    }
    Ok(())
}

/// Bind an already recorded completion. Return a start notification only for
/// the signed plan; the native workflow has its own durable start record.
#[allow(
    dead_code,
    reason = "The Conn public aliases will call this during admission"
)]
pub(crate) async fn bind_completion(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    intent: &Value,
    budget_seconds: i64,
    signed_executor_qualified: bool,
) -> laravel::Result<Option<i64>> {
    hold_publication(tx, operation, intent).await?;
    super::admission::bind_prepared(
        tx,
        operation,
        super::admission::PreparedPlan::Complete {
            signed_executor_qualified,
        },
        budget_seconds,
    )
    .await?;
    tx.query("select id from operations where id=? and json_extract(state,'$.engine.owner')='rust'")
        .bind(operation)
        .scalar()
        .await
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_pins_database_lineage_and_takes_current_units() -> laravel::Result<()> {
        let source = CompleteSource {
            create_operation_id: 23,
            project_id: 11,
            node_id: 2,
            name: "work".into(),
            create_input: json!({
                "ssh_execution": {"control_node_id": 1},
                "route_id": 5,
                "direct_provisioning": {
                    "database": {"name": "pinned"},
                    "server_database": {"server_id": 4},
                    "container": {"name": "instance-17", "processes": [{"id": 8}]},
                },
            }),
        };
        let route = json!({"route_id": 5, "publications": [
            {"node_id": 2, "serves_routes": true},
            {"node_id": 3, "serves_routes": false},
            {"node_id": 2, "serves_routes": true},
        ]});
        let publication = Map::from_iter([("route_create".into(), route)]);
        let intent = completion(17, &source, vec![json!({"id": 9})], Some(publication))?;
        assert_eq!(intent["create_operation_id"], 23);
        assert_eq!(
            intent["direct_provisioning"]["server_database"]["server_id"],
            4
        );
        assert_eq!(
            intent["direct_provisioning"]["container"]["processes"],
            json!([{"id": 9}])
        );
        let mut nodes = BTreeSet::new();
        publishing_nodes(&intent["route_create"], &mut nodes)?;
        assert_eq!(nodes, BTreeSet::from([2]));
        let invalid = Map::from_iter([("route_create".into(), json!({"route_id": 6}))]);
        assert!(completion(17, &source, vec![], Some(invalid)).is_err());
        Ok(())
    }
    #[tokio::test]
    async fn publication_conflict_creates_no_partial_holds() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        app.scope(async || {
            let db = crate::activity_http::gateway_db()?;
            for sql in [
                "create table route_publication_holds (node_id integer primary key, operation_id integer, created_at text)",
                "create table route_withdrawal_holds (node_id integer primary key, operation_id integer)",
                "insert into route_withdrawal_holds values (4, 10)",
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            let intent = json!({"route_create": {"publications": [
                {"node_id": 2, "serves_routes": true},
                {"node_id": 4, "serves_routes": true},
            ]}});
            assert!(hold_publication(&mut tx, 20, &intent).await.is_err());
            assert_eq!(
                tx.query("select count(*) from route_publication_holds").scalar::<i64>().await?,
                Some(0)
            );
            tx.query("delete from route_withdrawal_holds").statement().await?;
            hold_publication(&mut tx, 20, &intent).await?;
            assert_eq!(
                tx.query("select count(*) from route_publication_holds where operation_id=20")
                    .scalar::<i64>().await?,
                Some(2)
            );
            tx.rollback().await?;
            assert_eq!(
                db.query("select count(*) from route_publication_holds").scalar::<i64>().await?,
                Some(0)
            );
            Ok(())
        })
        .await
    }
}
