//! Persist the stock removal records for a prepared, single-member destroy.

use laravel::db::AnyTransaction;
use serde_json::Value;

fn conflict() -> laravel::Error {
    laravel::abort_with(409, "instance.removal_conflict")
}

/// Whole-file withdrawal needs an exclusive hold on every rendered Node,
/// including DNS Nodes. A retry that already withdrew the Routes takes none.
pub(super) async fn reserve_nodes(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    input: &Value,
) -> laravel::Result<()> {
    if input["route_withdrawn"] == true {
        return Ok(());
    }
    let Some(rows) = input["route_engine"].as_object() else {
        if input["route_engine"].is_null()
            || input["route_engine"].as_array().is_some_and(Vec::is_empty)
        {
            return Ok(());
        }
        return Err(conflict());
    };
    let mut nodes = Vec::with_capacity(rows.len());
    for (node, row) in rows {
        let id = node
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(conflict)?;
        if row["pool_removed"] == true || !input["route_guards"][node].is_object() {
            return Err(conflict());
        }
        if crate::route_publication::held(tx, id).await? {
            return Err(laravel::abort_with(409, "route.publication_held"));
        }
        nodes.push(id);
    }
    let now = crate::engine::now();
    for id in nodes {
        crate::route_publication::acquire(tx, operation, id, &now).await?;
    }
    Ok(())
}

/// Save the inventory before binding the child Operation. The caller supplies
/// the captured execution intent and holds the outer admission transaction.
pub(super) async fn record(tx: &mut AnyTransaction<'_>, input: &Value) -> laravel::Result<()> {
    let member = input["members"]
        .as_array()
        .filter(|members| members.len() == 1)
        .map(|members| &members[0])
        .ok_or_else(conflict)?;
    let id = input["removal_id"].as_str().ok_or_else(conflict)?;
    let instance = input["instance_id"].as_i64().ok_or_else(conflict)?;
    let project = input["project_id"].as_i64().ok_or_else(conflict)?;
    let node = input["node_id"].as_i64().ok_or_else(conflict)?;
    let digest = input["inventory_digest"].as_str().ok_or_else(conflict)?;
    let name = member["name"].as_str().ok_or_else(conflict)?;
    if input["force"] != true
        || input["unregister"] == true
        || input["name"] != name
        || member["instance_id"] != instance
        || member["project_id"] != project
        || member["node_id"] != node
        || member["position"] != 0
        || member["environment"] != "development"
        || !input["direct_destroy"].is_object()
    {
        return Err(conflict());
    }
    let mut routes: Vec<i64> =
        serde_json::from_value(input["additional_route_ids"].clone()).map_err(|_| conflict())?;
    if let Some(route) = member["route_id"].as_i64() {
        routes.push(route);
    }
    routes.sort_unstable();
    routes.dedup();

    let mut tx = tx.begin().await?;
    let result = tx
        .query(
            "update instances set id=id where id=? and project_id=? and node_id=?
                and name=? and checkout_path is ?",
        )
        .bind(instance)
        .bind(project)
        .bind(node)
        .bind(name)
        .bind(member["checkout_path"].as_str())
        .statement()
        .await?;
    if result.rows_affected() != 1 {
        return Err(conflict());
    }

    let retained = tx
        .query("select status, native_intent, route_withdrawn_at from instance_removals
                where id=? and kind='destroy' and requested_instance_id=? and inventory_digest=? and force=1")
        .bind(id)
        .bind(instance)
        .bind(digest)
        .select_one_as::<(String, String, Option<String>)>()
        .await?;
    if let Some((status, saved, withdrawn)) = retained {
        let saved: Value = serde_json::from_str(&saved).map_err(|_| conflict())?;
        if !matches!(status.as_str(), "failed" | "removing")
            || (input["route_withdrawn"] == true) != withdrawn.is_some()
            || !same_inventory(&saved, input)
            || tx
                .query("select status from instances where id=?")
                .bind(instance)
                .scalar::<String>()
                .await?
                .as_deref()
                != Some("removing")
        {
            return Err(conflict());
        }
        tx.query("update instance_removals set status='removing', failed_step=null, error_code=null, updated_at=? where id=?")
            .bind(crate::engine::now()).bind(id).statement().await?;
        return tx.commit().await;
    }

    let stored_status = member["stored_status"].as_str().ok_or_else(conflict)?;
    if input["route_withdrawn"] == true
        || stored_status == "removing"
        || tx
            .query("select status from instances where id=?")
            .bind(instance)
            .scalar::<String>()
            .await?
            .as_deref()
            != Some(stored_status)
    {
        return Err(conflict());
    }
    let observed = tx
        .query("select route_id from route_targets where instance_id=? order by route_id")
        .bind(instance)
        .select_as::<(i64,)>()
        .await?;
    if !observed
        .into_iter()
        .map(|(id,)| id)
        .eq(routes.iter().copied())
    {
        return Err(conflict());
    }
    let now = crate::engine::now();
    tx.query(
        "insert into instance_removals (id, requested_instance_id, requested_name, kind, force,
            inventory_digest, total, status, current_step, native_intent, created_at, updated_at)
         values (?, ?, ?, 'destroy', 1, ?, 1, 'removing', 'source_preparation', ?, ?, ?)",
    )
    .bind(id)
    .bind(instance)
    .bind(name)
    .bind(digest)
    .bind(input.to_string())
    .bind(&now)
    .bind(&now)
    .statement()
    .await?;
    tx.query(
        "insert into instance_removal_members (instance_removal_id, position, instance_id, project_id, node_id,
            route_id, name, environment, source_layout, repository_identity, checkout_path, root, branch,
            starting_commit, source_commit, common_repository_path, source_identity, linked_worktree_paths,
            source_digest, runtime_published, origin, worktree_inventory, route_ids, created_at, updated_at)
         select ?, 0, ?, ?, ?, json_extract(v,'$.route_id'), ?, 'development', json_extract(v,'$.source_layout'),
            json_extract(v,'$.repository_identity'), json_extract(v,'$.checkout_path'), json_extract(v,'$.root'),
            json_extract(v,'$.branch'), json_extract(v,'$.starting_commit'), json_extract(v,'$.source_commit'),
            json_extract(v,'$.common_repository_path'), json_extract(v,'$.source_identity'),
            json_extract(v,'$.linked_worktree_paths'), json_extract(v,'$.source_digest'),
            json_extract(v,'$.runtime_published'), json_extract(v,'$.origin'),
            json_extract(v,'$.worktree_inventory'), ?, ?, ?
         from (select ? as v)",
    )
    .bind(id)
    .bind(instance)
    .bind(project)
    .bind(node)
    .bind(name)
    .bind(serde_json::to_string(&routes).map_err(|_| conflict())?)
    .bind(&now)
    .bind(&now)
    .bind(member.to_string())
    .statement()
    .await?;
    tx.query("update instances set status='removing', updated_at=? where id=?")
        .bind(&now)
        .bind(instance)
        .statement()
        .await?;
    tx.query(
        "update routes set status='retiring', sites_published=0, updated_at=?
              where id in (select route_id from route_targets where instance_id=?)",
    )
    .bind(&now)
    .bind(instance)
    .statement()
    .await?;
    tx.commit().await
}

fn same_inventory(saved: &Value, current: &Value) -> bool {
    fn fields(input: &Value) -> impl Iterator<Item = (&String, &Value)> {
        input.as_object().into_iter().flatten().filter(|(key, _)| {
            !matches!(
                key.as_str(),
                "after_operation_id" | "route_withdrawn" | "run_budget_seconds" | "rust_destroy"
            )
        })
    }

    fields(saved).count() == fields(current).count()
        && fields(saved).all(|(key, value)| current.get(key) == Some(value))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn stale_routes_refuse_and_retry_keeps_the_saved_inventory() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        app.scope(async || {
            let db = crate::activity_http::gateway_db()?;
            for schema in [
                "create table instances(id integer primary key, project_id integer, node_id integer,
                    name text, checkout_path text, status text, updated_at text)",
                "create table routes(id integer primary key, status text, sites_published integer, updated_at text)",
                "create table route_targets(route_id integer, instance_id integer)",
                "create table route_publication_holds(node_id integer primary key, operation_id integer, created_at text, lease_until text)",
                "create table route_withdrawal_holds(node_id integer, operation_id integer, created_at text)",
                "create table operations(id integer primary key, target_id integer, node_id integer,
                    input text, triggered_by text, state text, kind text, operation_version integer,
                    target_type text, status text, started_at text, cancel_requested_at text,
                    lock_key text, parent_operation_id integer, child_versions text, sequence integer,
                    attempts integer, request_id text, created_at text, updated_at text,
                    error_code text, finished_at text, idempotency_key text, idempotency_fingerprint text,
                    write_nodes text)",
                "create table operation_engine_steps(operation_id integer)",
                "create table rust_firewall_starts(operation_id integer primary key)",
                "create table instance_removals(id text primary key, requested_instance_id integer, requested_name text,
                    kind text, force integer, inventory_digest text, total integer, status text, current_step text,
                    native_intent text, created_at text, updated_at text, failed_step text, error_code text,
                    route_withdrawn_at text)",
                "create table instance_removal_members(instance_removal_id text, position integer, instance_id integer,
                    project_id integer, node_id integer, route_id integer, name text, environment text,
                    source_layout text, repository_identity text, checkout_path text, root text, branch text,
                    starting_commit text, source_commit text, common_repository_path text, source_identity text,
                    linked_worktree_paths text, source_digest text, runtime_published integer, origin text,
                    worktree_inventory text, route_ids text, created_at text, updated_at text)",
                "insert into instances values (41,2,3,'task-1','/checkout','active',null)",
                "insert into routes values (7,'active',1,null)",
                "insert into route_targets values (7,41)",
            ] {
                db.query(schema).statement().await?;
            }

            let input = json!({
                "removal_id":"admitted", "instance_id":41, "project_id":2, "node_id":3,
                "inventory_digest":"saved", "force":true, "name":"task-1", "additional_route_ids":[], "direct_destroy":{"node_id":3},
                "route_engine":{"3":{"caddy":{}},"4":{"dns":{}}},"route_guards":{"3":{},"4":{}},
                "members":[{"position":0,"instance_id":41,"project_id":2,"node_id":3,"name":"task-1",
                    "environment":"development","stored_status":"active","route_id":7,"checkout_path":"/checkout",
                    "source_layout":"clone","linked_worktree_paths":[],"source_digest":"pending","runtime_published":true}]
            });
            let mut tx = db.begin().await?;
            tx.query("insert into route_withdrawal_holds(node_id,operation_id) values (4,8)").statement().await?;
            assert!(reserve_nodes(&mut tx, 9, &input).await.is_err());
            assert_eq!(tx.query("select count(*) from route_publication_holds").scalar::<i64>().await?, Some(0));
            tx.query("delete from route_withdrawal_holds").statement().await?;
            reserve_nodes(&mut tx, 9, &input).await?;
            assert_eq!(tx.query("select count(*) from route_publication_holds where operation_id=9").scalar::<i64>().await?, Some(2));
            let mut stale = input.clone();
            stale["members"][0]["route_id"] = Value::Null;
            assert!(record(&mut tx, &stale).await.is_err());
            let mut native = input.clone();
            native.as_object_mut().unwrap().remove("route_engine");
            use super::super::admission::{PreparedPlan, bind_prepared, record_native_destroy};
            use super::super::native_destroy::{Captured, intent};
            let capture = || Captured {
                ssh_execution: json!({"target":{"node_id":3,"user":"agent"}}),
                runtime: json!({"processes":[],"schedules":[]}),
                native_processes: vec![],
                teardown: json!([]),
                route_mutations: json!({"restore":{"routes":[{"route_id":7,"publications":[
                    {"node_id":5,"serves_routes":true}
                ]}]}}),
                execution_secrets: json!({}),
                publication_nodes: vec![5],
                database: json!({"intent_id":17,"owner_instance_id":41,"connection_ids":[100]}),
            };
            let envelope = native;
            let native = intent(envelope.clone(), capture())?;
            assert_eq!(native["run_budget_seconds"], 1110);
            let mut changed = native.clone();
            changed["members"][0]["route_id"] = Value::Null;
            assert!(record_native_destroy(&mut tx, &changed, "proof", None).await.is_err());
            assert_eq!(tx.query("select count(*) from operations").scalar::<i64>().await?, Some(0));
            let operation = super::super::alias_intents::destruction::record(
                &mut tx, envelope, capture(), 2, "request", "destroy-key", "fingerprint"
            ).await?;
            assert_eq!(tx.query("select idempotency_key,idempotency_fingerprint,triggered_by,
                json_extract(state,'$.conn_destroy_caller_node_id') from operations where id=? and lock_key is null")
                .bind(operation).select_one_as::<(String,String,String,i64)>().await?,
                Some(("destroy-key".into(),"fingerprint".into(),"node:2".into(),2)));
            assert!(bind_prepared(&mut tx, operation, PreparedPlan::NativeDestroy, 1110).await.is_err());
            assert_eq!(tx.query("select json_extract(state,'$.swamp_start.workflow') from operations where id=?")
                .bind(operation)
                .scalar::<String>().await?.as_deref(), Some("operation-instance-destroy"));
            assert_eq!(tx.query("select operation_id from rust_firewall_starts").scalar::<i64>().await?, Some(operation));
            assert_eq!(tx.query("select operation_id from route_withdrawal_holds where node_id=5").scalar::<i64>().await?, Some(operation));
            tx.rollback().await?;
            assert_eq!(db.query("select count(*) from instance_removals").scalar::<i64>().await?, Some(0));
            assert_eq!(db.query("select count(*) from rust_firewall_starts").scalar::<i64>().await?, Some(0));
            assert_eq!(db.query("select count(*) from operations").scalar::<i64>().await?, Some(0));
            assert_eq!(db.query("select count(*) from route_withdrawal_holds").scalar::<i64>().await?, Some(0));

            let mut tx = db.begin().await?;
            tx.query("insert into operations(id,kind,node_id,status,input,state) values
                (10,'instance.destroy',3,'running','{\"instance_id\":105}','{}'),
                (11,'route.update',5,'waiting','{}','{\"hold_nodes\":[5]}')")
                .statement().await?;
            let operation = record_native_destroy(&mut tx, &native, "proof", None).await?;
            assert_eq!(tx.query("select status,json_extract(state,'$.hold_wait_reason') from operations where id=?")
                .bind(operation).select_one_as::<(String,String)>().await?,
                Some(("waiting".into(),"waiter_first".into())));
            assert_eq!(tx.query("select count(*) from rust_firewall_starts").scalar::<i64>().await?, Some(0));
            tx.rollback().await?;

            let mut tx = db.begin().await?;
            tx.query("insert into operations(id,kind,node_id,status,input,state) values
                (10,'instance.destroy',3,'running','{\"instance_id\":105}','{}')")
                .statement().await?;
            let operation = record_native_destroy(&mut tx, &native, "proof", None).await?;
            assert_eq!(tx.query("select json_extract(state,'$.hold_wait_reason') from operations where id=?")
                .bind(operation).scalar::<String>().await?.as_deref(), Some("instance_slot"));
            tx.rollback().await?;

            let mut tx = db.begin().await?;
            tx.query("insert into operations(id,kind,node_id,status,input,state) values
                (10,'instance.destroy',3,'running','{\"instance_id\":106,\"native_destroy\":{\"route_mutations\":{\"restore\":{\"routes\":[{\"route_id\":23}]}}}}','{}')")
                .statement().await?;
            tx.query("insert into route_withdrawal_holds(node_id,operation_id) values (5,10)")
                .statement().await?;
            let operation = record_native_destroy(&mut tx, &native, "proof", None).await?;
            assert_eq!(tx.query("select json_extract(state,'$.hold_wait_reason') from operations where id=?")
                .bind(operation).scalar::<String>().await?.as_deref(), Some("removal_slot"));
            tx.rollback().await?;

            let mut tx = db.begin().await?;
            record(&mut tx, &input).await?;
            tx.commit().await?;
            assert_eq!(db.query("select status from instances").scalar::<String>().await?.as_deref(), Some("removing"));
            assert_eq!(db.query("select status from routes").scalar::<String>().await?.as_deref(), Some("retiring"));
            assert_eq!(db.query("select route_ids from instance_removal_members").scalar::<String>().await?.as_deref(), Some("[7]"));

            let mut tx = db.begin().await?;
            tx.query("update instance_removals set status='failed', error_code='test.failure'").statement().await?;
            let mut changed = input.clone();
            changed["direct_destroy"]["node_id"] = json!(4);
            assert!(record(&mut tx, &changed).await.is_err());
            let mut retry = input.clone();
            retry["route_withdrawn"] = json!(true);
            assert!(record(&mut tx, &retry).await.is_err());
            tx.query("update instance_removals set route_withdrawn_at='2026-01-01 00:00:00'")
                .statement().await?;
            assert!(record(&mut tx, &input).await.is_err());
            record(&mut tx, &retry).await?;
            tx.commit().await?;
            assert_eq!(db.query("select count(*) from instance_removal_members").scalar::<i64>().await?, Some(1));
            assert_eq!(
                db.query("select status from instance_removals where error_code is null").scalar::<String>().await?.as_deref(),
                Some("removing")
            );
            Ok(())
        }).await
    }
}
