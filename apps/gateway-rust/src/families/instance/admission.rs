//! Instance capability checks shared by admission and worker revalidation.

use std::time::Duration;

use laravel::db::AnyTransaction;
use orbit_nats::machine::NodeCapabilities;
use serde_json::{Map, Value, json};

#[allow(
    unused_imports,
    reason = "Conn and Tasks use these interfaces from their dependent branches"
)]
pub(crate) use super::completion::{
    CancellationOutcome, CompleteCancellation, CompleteSource, CompletionFailure,
    CompletionFailureAssistance, cancel_complete, prepare_complete,
};
#[allow(
    unused_imports,
    reason = "Downstream family callers import these admission functions"
)]
pub(crate) use super::default_readiness::{ReadyDefault, default_for_conn, ready_default};
use crate::engine::{ensure_node, node_report};
use crate::public_http::strict_body;

/// The capability report can arrive before the Node starts consuming orders.
pub(crate) async fn signed_power_available(node: i64, action: &str) -> laravel::Result<bool> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let report = node_report(node).await?;
        if !serde_json::from_value::<NodeCapabilities>(report)
            .is_ok_and(|report| report.actions.iter().any(|name| name == action))
        {
            return Ok(false);
        }

        ensure_node(node).await?;
        Ok(true)
    })
    .await
    .map_err(std::io::Error::other)?
}

pub(crate) async fn registration_protection_available(node: i64) -> laravel::Result<bool> {
    node_supports(node, "file.ensure_metadata", &["file.ensure"]).await
}

pub(crate) async fn environment_import_available(node: i64) -> laravel::Result<bool> {
    node_supports(
        node,
        "file.read_sealed_guard",
        &["account.read", "file.read"],
    )
    .await
}

async fn node_supports(node: i64, feature: &str, actions: &[&str]) -> laravel::Result<bool> {
    let report = serde_json::from_value::<NodeCapabilities>(node_report(node).await?)
        .map_err(|_| laravel::abort_with(503, "engine.instance_plan_mismatch"))?;
    Ok(report.features.iter().any(|name| name == feature)
        && actions.iter().all(|action| {
            report.actions.iter().any(|name| name == action)
                && report.node_targets.iter().any(|name| name == action)
        }))
}

pub(crate) fn registration_protection_order(input: &Value) -> Option<Value> {
    let path = input["application"].as_str()?;
    let checkout = input["checkout"].as_str()?;
    let user = input["user"].as_str()?;
    if input["protect_environment"] != true
        || input["run_setup"] != false
        || !input.get("setup").is_some_and(Value::is_null)
        || !input["members"].as_array().is_some_and(Vec::is_empty)
        || !input.get("route_id").is_some_and(Value::is_null)
        || !input["route_create"].is_null()
        || input["facts"]["registered"] != true
        || !(path == checkout
            || path
                .strip_prefix(checkout)
                .is_some_and(|suffix| suffix.starts_with('/')))
        || !path.strip_prefix('/').is_some_and(|path| {
            path.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
            })
        })
    {
        return None;
    }
    Some(json!({
        "state": "metadata", "path": format!("{path}/.env"),
        "owner": {"user": user, "group": "orbit-env", "mode": "0640"}
    }))
}

/// Check the reserved checkout identity within the caller's write transaction.
pub(crate) async fn registration_reservation_matches(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    node: i64,
    input: &Value,
) -> laravel::Result<bool> {
    let invalid = || laravel::abort_with(503, "engine.instance_plan_mismatch");
    let matches = tx
        .query(
            "select count(*) from instances i join nodes n on i.node_id=n.id
             where i.id=? and i.status='reserved' and i.node_id=? and i.project_id=?
             and i.registration_request_id=? and i.registration_source_digest is ?
             and i.checkout_path=? and n.user=?",
        )
        .bind(instance)
        .bind(node)
        .bind(input["project_id"].as_i64().ok_or_else(invalid)?)
        .bind(input["registration_id"].as_str().ok_or_else(invalid)?)
        .bind(input["source_digest"].as_str())
        .bind(input["checkout"].as_str().ok_or_else(invalid)?)
        .bind(input["user"].as_str().ok_or_else(invalid)?)
        .scalar::<i64>()
        .await?;
    Ok(matches == Some(1))
}

/// The command-specific Activity input projection in the PHP Gateway.
#[allow(
    dead_code,
    reason = "The Instance public routes select this projection at cutover"
)]
pub(crate) fn activity_input(command: &str, body: &[u8]) -> Option<Value> {
    let fields = match command {
        "instance:register" => strict_body(
            body,
            &[
                "source_path",
                "project_id",
                "project_name",
                "project_slug",
                "default_branch",
                "instance_name",
                "root",
                "domain",
            ],
            false,
        )
        .map(|mut fields| {
            fields.remove("source_path");
            fields
        })
        .unwrap_or_default(),
        "env:import" | "instance:destroy" => {
            let key = if command == "env:import" {
                "replace"
            } else {
                "force"
            };
            strict_body(body, &[key], false)
                .ok()
                .filter(|fields| fields.get(key).is_none_or(Value::is_boolean))
                .unwrap_or_default()
        }
        "instance:setup" | "instance:deploy" => Map::new(),
        _ => return None,
    };
    Some(if fields.is_empty() {
        json!([])
    } else {
        crate::sanitizer::sanitize_properties(fields)
    })
}

/// Plans supported by the Instance workers. The caller captures the operation input and any
/// publication or placement holds before binding the corresponding plan.
#[allow(
    dead_code,
    reason = "Conn and Tasks use this interface from their dependent branches"
)]
pub(crate) enum PreparedPlan<'a> {
    Create {
        steps: &'a Value,
    },
    Destroy {
        steps: &'a [crate::route_engine::Step],
    },
    NativeDestroy,
    Complete {
        signed_executor_qualified: bool,
    },
    Sleep,
    Wake,
}

/// Record the destroy child with the stock Instance fence and no request
/// idempotency key. The enclosing Task Operation owns replay for the pair.
#[allow(
    dead_code,
    reason = "The Task lifecycle admission calls this with its prepared intent"
)]
pub(crate) async fn record_native_destroy(
    tx: &mut AnyTransaction<'_>,
    input: &Value,
    caller: &str,
    request_id: Option<&str>,
) -> laravel::Result<i64> {
    record_destroy(tx, input, caller, request_id, None).await
}

pub(super) struct ConnDestroyKey<'a> {
    pub caller_node: i64,
    pub key: &'a str,
    pub fingerprint: &'a str,
}

pub(super) async fn record_destroy(
    tx: &mut AnyTransaction<'_>,
    input: &Value,
    caller: &str,
    request_id: Option<&str>,
    conn: Option<ConnDestroyKey<'_>>,
) -> laravel::Result<i64> {
    let invalid = || crate::engine::fail("engine.instance_plan_mismatch");
    let instance = input["instance_id"].as_i64().ok_or_else(invalid)?;
    let node = input["node_id"].as_i64().ok_or_else(invalid)?;
    let budget = input["run_budget_seconds"].as_i64().ok_or_else(invalid)?;
    let write_nodes =
        serde_json::to_string(&super::alias_intents::write_nodes(input)).map_err(|_| invalid())?;
    let now = crate::engine::now();
    let mut child = tx.begin().await?;
    let operation = child
        .query("insert into operations
            (kind,operation_version,child_versions,target_type,target_id,node_id,lock_key,input,write_nodes,state,
             status,sequence,attempts,triggered_by,request_id,created_at,updated_at)
            values ('instance.destroy',1,'[]','instance',?,?,null,?,?,'[]','queued',1,0,?,?,?,?) returning id")
        .bind(instance)
        .bind(node)
        .bind(input.to_string())
        .bind(write_nodes)
        .bind(caller)
        .bind(request_id)
        .bind(&now)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(invalid)?;
    bind_prepared(&mut child, operation, PreparedPlan::NativeDestroy, budget).await?;
    if let Some(conn) = conn {
        child
            .query(
                "update operations set idempotency_key=?,idempotency_fingerprint=?,
                state=json_set(state,'$.conn_destroy_caller_node_id',?) where id=?",
            )
            .bind(conn.key)
            .bind(conn.fingerprint)
            .bind(conn.caller_node)
            .bind(operation)
            .statement()
            .await?;
    }
    crate::firewall_notices::operation(&mut child, operation, true, true).await?;
    child.commit().await?;
    Ok(operation)
}

/// Bind a prepared plan to an existing queued, fenced Instance Operation in the writer
/// transaction. The caller owns request validation, placement, idempotency and publication holds.
/// Publish the engine start after commit when the Operation has an engine owner. A completion
/// that needs the native workflow records its start in the durable Gateway queue here.
#[allow(
    dead_code,
    reason = "Conn and Tasks use this interface from their dependent branches"
)]
pub(crate) async fn bind_prepared(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    plan: PreparedPlan<'_>,
    budget_seconds: i64,
) -> laravel::Result<()> {
    use crate::{engine, families::instance_fleet, route_engine};

    #[derive(laravel::db::FromRow)]
    struct Queued {
        target_id: i64,
        node_id: i64,
        input: String,
        triggered_by: Option<String>,
        state: String,
    }

    let kind = match plan {
        PreparedPlan::Create { .. } => "instance.create",
        PreparedPlan::Destroy { .. } | PreparedPlan::NativeDestroy => "instance.destroy",
        PreparedPlan::Complete { .. } => "instance.complete",
        PreparedPlan::Sleep => "instance.sleep",
        PreparedPlan::Wake => "instance.wake",
    };
    let invalid = || engine::fail("engine.instance_plan_mismatch");
    let sql = if matches!(plan, PreparedPlan::NativeDestroy) {
        "select target_id, node_id, input, triggered_by, state from operations
         where id=? and kind=? and operation_version=1 and target_type='instance'
           and status='queued' and started_at is null and cancel_requested_at is null
           and (lock_key is null or lock_key='instance:' || target_id)
           and (kind='instance.create' or parent_operation_id is null)
           and not exists(select 1 from operation_engine_steps where operation_id=?)"
    } else {
        "select target_id, node_id, input, triggered_by, state from operations
         where id=? and kind=? and operation_version=1 and target_type='instance'
           and status='queued' and started_at is null and cancel_requested_at is null
           and lock_key='instance:' || target_id
           and (kind='instance.create' or parent_operation_id is null)
           and not exists(select 1 from operation_engine_steps where operation_id=?)"
    };
    let row = tx
        .query(sql)
        .bind(operation)
        .bind(kind)
        .bind(operation)
        .select_one_as::<Queued>()
        .await?
        .ok_or_else(invalid)?;
    let input: Value = serde_json::from_str(&row.input).map_err(|_| invalid())?;
    let mut state: Value = serde_json::from_str(&row.state).map_err(|_| invalid())?;
    if (state.as_array().is_some_and(Vec::is_empty)) || state.is_null() {
        state = json!({});
    }
    let metadata = state.as_object_mut().ok_or_else(invalid)?;
    if metadata.contains_key("engine") || metadata.contains_key("swamp_run_id") {
        return Err(invalid());
    }
    let now = engine::now_ms();
    let deadline = budget_seconds
        .checked_mul(1000)
        .and_then(|ms| now.checked_add(ms))
        .filter(|deadline| *deadline > now)
        .ok_or_else(invalid)?;
    let mut worker = json!({
        "owner":"rust", "start_pending":true, "admitted_ms":now,
        "budget_seconds":budget_seconds, "deadline_ms":deadline,
    });
    match plan {
        PreparedPlan::NativeDestroy => {
            if !metadata.is_empty()
                || input["instance_id"] != row.target_id
                || input["node_id"] != row.node_id
                || !input["rust_destroy"].is_null()
                || !(input["route_engine"].is_null()
                    || input["route_engine"].as_array().is_some_and(Vec::is_empty))
                || !input["native_destroy"]["ssh_execution"].is_object()
                || !input["direct_destroy"]["database"]["intent_id"].is_i64()
                || input["run_budget_seconds"] != budget_seconds
            {
                return Err(invalid());
            }
            // Inventory and the durable start commit with the Task Operation.
            // The native binder takes shared publication holds or records the wait.
            let mut start = tx.begin().await?;
            super::native_destroy::bind(&mut start, operation, row.node_id, &input).await?;
            return start.commit().await;
        }
        PreparedPlan::Create { steps } => {
            let rows = steps
                .as_array()
                .filter(|rows| !rows.is_empty())
                .ok_or_else(invalid)?;
            if !input["rust_create"].is_object() {
                return Err(invalid());
            }
            let mut graph = Vec::with_capacity(rows.len());
            let mut specs = serde_json::Map::new();
            for row in rows {
                let name = row["name"].as_str().ok_or_else(invalid)?;
                let mode = row["mode"].as_str().ok_or_else(invalid)?;
                if !matches!(mode, "local" | "read" | "output" | "applied") {
                    return Err(invalid());
                }
                let after = serde_json::from_value(row["after"].clone()).map_err(|_| invalid())?;
                graph.push(route_engine::Step {
                    name: name.into(),
                    node_id: row["node"].as_i64().ok_or_else(invalid)?,
                    action: row["action"].as_str().ok_or_else(invalid)?.into(),
                    target: row["target"].as_str().ok_or_else(invalid)?.into(),
                    after,
                    budget_ms: row["budget_ms"].as_i64().ok_or_else(invalid)?,
                    resend_ms: row["resend_ms"].as_i64().ok_or_else(invalid)?,
                });
                let mut spec = row.clone();
                spec["create"] = json!(mode);
                spec["input"] = json!({});
                specs.insert(name.into(), spec);
            }
            route_engine::bind_steps(tx, operation, &graph).await?;
            for (name, spec) in &specs {
                if spec["create"] == "output" {
                    tx.query("update operation_engine_steps set success='output' where operation_id=? and name=?")
                        .bind(operation).bind(name).statement().await?;
                }
            }
            worker["receipt_plan"] = json!({
                "kind":kind, "fence":format!("instance:{}",row.target_id), "steps":specs
            });
        }
        PreparedPlan::Destroy { steps } => {
            let token = instance_fleet::instance_destroy::PLAN;
            if input["rust_destroy"] != token
                || !instance_fleet::instance_destroy::matches_admitted_clone(
                    &input,
                    row.target_id,
                    row.node_id,
                )
            {
                return Err(invalid());
            }
            route_engine::bind_steps(tx, operation, steps).await?;
            worker["plan"] = json!(token);
        }
        PreparedPlan::Complete {
            signed_executor_qualified,
        } => {
            if metadata.contains_key("swamp_start")
                || input["instance_id"] != row.target_id
                || input["node_id"] != row.node_id
            {
                return Err(invalid());
            }
            if signed_executor_qualified
                && row.triggered_by.as_deref() == Some(&format!("node:{}", row.node_id))
                && instance_fleet::complete::matches_prepared(
                    tx,
                    &input,
                    row.target_id,
                    row.node_id,
                    operation,
                )
                .await?
            {
                worker["instance_plan"] = json!(instance_fleet::complete::PLAN);
            } else {
                let caller = row
                    .triggered_by
                    .as_deref()
                    .and_then(|value| value.strip_prefix("node:"))
                    .and_then(|value| value.parse::<i64>().ok())
                    .filter(|value| *value > 0)
                    .ok_or_else(invalid)?;
                super::completion::check_native_retry(
                    tx,
                    operation,
                    row.target_id,
                    row.node_id,
                    caller,
                    &input,
                )
                .await?;
                metadata.insert("swamp_start".into(), json!({
                    "key":format!("operation:{operation}"),"workflow":"operation-instance-complete"
                }));
                tx.query("update operations set state=?, updated_at=datetime('now') where id=?")
                    .bind(state.to_string())
                    .bind(operation)
                    .statement()
                    .await?;
                return crate::firewall_swamp::enqueue_start(tx, operation).await;
            }
        }
        PreparedPlan::Sleep | PreparedPlan::Wake => {
            let wake = matches!(plan, PreparedPlan::Wake);
            let name = if wake { "wake" } else { "sleep" };
            if !instance_fleet::matches_power_intent(&input, row.target_id, row.node_id, wake) {
                return Err(invalid());
            }
            if wake {
                let boot = metadata
                    .get("swamp_start")
                    .filter(|boot| boot.is_object())
                    .ok_or_else(invalid)?
                    .clone();
                metadata.insert("executor_native_swamp_start".into(), boot);
            }
            route_engine::bind_steps(
                tx,
                operation,
                &[route_engine::Step {
                    name: name.into(),
                    node_id: row.node_id,
                    action: name.into(),
                    target: row.target_id.to_string(),
                    after: Vec::new(),
                    budget_ms: if wake { 36_000 } else { 90_000 },
                    resend_ms: 1000,
                }],
            )
            .await?;
        }
    }

    metadata.remove("swamp_start");
    metadata.insert("swamp_run_id".into(), json!(format!("engine-{operation}")));
    metadata.insert("engine".into(), worker);
    tx.query(
        "update operations set state=?, sequence=sequence+1, updated_at=datetime('now') where id=?",
    )
    .bind(state.to_string())
    .bind(operation)
    .statement()
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn binds_power_and_ordered_create_steps_without_committing_the_callers_transaction()
    -> laravel::Result<()> {
        use crate::activity_http::gateway_db;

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
            let db = gateway_db()?;
            for schema in [
                "create table operations (id integer primary key, kind text, operation_version integer,
                 target_type text, target_id integer, node_id integer, parent_operation_id integer,
                 status text, started_at text, cancel_requested_at text, lock_key text, input text, triggered_by text,
                 state text, sequence integer, updated_at text)",
                "create table operation_engine_steps (operation_id integer, name text, node_id integer,
                 action text, target text, after text, status text, sends integer, budget_ms integer,
                 resend_ms integer, on_failure integer, optional integer, success text, created_at text, updated_at text)",
            ] {
                db.query(schema).statement().await?;
            }
            let mut tx = db.begin().await?;
            let sleep = json!({"signed_power":true,"route":true,"rust_sleep":{
                "schema":1,"operation_version":1,"node_id":2,"instance_id":3,"runtime_id":4,
                "project":"orbit-instances","container":"instance-3","t3_server":false,
                "marker":"/data/caddy/orbit/hibernation/app-instance-3.asleep"
            }});
            for (id, kind, input) in [(1, "instance.sleep", sleep), (2, "instance.create", json!({"rust_create":{}}))] {
                tx.query("insert into operations values (?, ?, 1, 'instance', 3, 2, null, 'queued', null, null,
                          'instance:3', ?, null, '{}', 1, null)")
                    .bind(id).bind(kind).bind(input.to_string()).statement().await?;
            }
            bind_prepared(&mut tx, 1, PreparedPlan::Sleep, 150).await?;
            assert!(bind_prepared(&mut tx, 1, PreparedPlan::Sleep, 150).await.is_err());
            let rows = json!([
                {"name":"z","node":2,"action":"file.read","target":"2","after":[],"budget_ms":1000,"resend_ms":100,"mode":"output"},
                {"name":"a","node":2,"action":"file.read","target":"2","after":["z"],"budget_ms":1000,"resend_ms":100,"mode":"read"},
            ]);
            bind_prepared(&mut tx, 2, PreparedPlan::Create { steps: &rows }, 150).await?;
            assert_eq!(tx.query("select count(*) from operation_engine_steps").scalar::<i64>().await?, Some(3));
            assert_eq!(tx.query("select json_extract(state,'$.swamp_run_id') from operations where id=2")
                .scalar::<String>().await?.as_deref(), Some("engine-2"));
            tx.rollback().await?;
            assert_eq!(db.query("select count(*) from operation_engine_steps").scalar::<i64>().await?, Some(0));
            Ok(())
        }).await
    }

    #[tokio::test]
    async fn queues_the_directed_access_retry_with_its_database_process_and_route_plans()
    -> laravel::Result<()> {
        use crate::activity_http::gateway_db;

        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        application.scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table nodes(id integer,name text,status text)",
                "create table node_roles(node_id integer,role text,status text)",
                "create table node_access(consumer_node_id integer,serving_node_id integer)",
                "create table settings(scope_type text,scope_id integer,key text,is_secret integer,value text)",
                "create table instances(id integer,project_id integer,node_id integer,name text,status text,starting_commit text)",
                "create table instance_runtimes(instance_id integer,clone_source_instance_id integer,node_id integer,power_state text,incus_project text,fleet_start_pending integer)",
                "create table operations (id integer primary key, kind text, operation_version integer,
                    target_type text, target_id integer, node_id integer, parent_operation_id integer,
                    status text, started_at text, cancel_requested_at text, lock_key text, input text,
                    triggered_by text, state text, sequence integer, updated_at text, result text)",
                "create table operation_engine_steps(operation_id integer)",
                "create table routes(id integer,sites_published boolean)",
                "create table route_targets(route_id integer,instance_id integer)",
                "create table route_publication_holds(operation_id integer,node_id integer)",
                "create table rust_firewall_starts(operation_id integer primary key)",
                "insert into nodes values(2,'owner','active'),(3,'caller','active')",
                "insert into node_access values(2,3),(2,2)",
                "insert into instances values(4,5,2,'retry','source_resolved','commit')",
                "insert into instance_runtimes values(4,6,2,'running','orbit-instances',0)",
                "insert into routes values(7,0)",
                "insert into route_targets values(7,4)",
            ] {
                db.query(sql).statement().await?;
            }
            let ssh = json!({"target":{"user":"orbit"}});
            let database = json!({"connection_id":15});
            let server_database = json!({"server_id":8});
            let create = json!({"route_id":7,"ssh_execution":ssh,"direct_provisioning":{
                "container":{"project":"orbit-instances","name":"instance-4","processes":[]},
                "database":database,"server_database":server_database,"server_valkey":null
            }});
            db.query("insert into operations(id,kind,operation_version,target_type,target_id,node_id,status,input)
                values(10,'instance.create',1,'instance',4,2,'failed',?)")
                .bind(create.to_string()).statement().await?;
            let retry = json!({"instance_id":4,"project_id":5,"node_id":2,"name":"retry",
                "create_operation_id":10,"route_id":7,"ssh_execution":ssh,
                "route_create":{"route_id":7,"publications":[{"serves_routes":true,"node_id":2}]},
                "direct_provisioning":{"instance_id":4,"container":{"project":"orbit-instances","name":"instance-4",
                    "processes":[{"id":11,"name":"orbit-process-11-worker.service"}]},
                    "database":database,"server_database":server_database,"server_valkey":null}
            });
            db.query("insert into operations values(12,'instance.complete',1,'instance',4,2,null,'queued',
                null,null,'instance:4',?,'node:3','{}',1,null,null)")
                .bind(retry.to_string()).statement().await?;

            const QUALIFIED: PreparedPlan<'static> = PreparedPlan::Complete { signed_executor_qualified: true };
            let mut denied = db.begin().await?;
            assert!(bind_prepared(&mut denied, 12, QUALIFIED, 120).await.is_err());
            denied.rollback().await?;
            db.query("insert into node_access values(3,2)").statement().await?;
            let mut tx = db.begin().await?;
            assert!(bind_prepared(&mut tx, 12, QUALIFIED, 120).await.is_err());
            tx.query("insert into route_publication_holds values(12,2)").statement().await?;
            let mut changed = retry.clone();
            changed["direct_provisioning"]["server_database"]["server_id"] = json!(999);
            tx.query("update operations set input=? where id=12").bind(changed.to_string()).statement().await?;
            assert!(bind_prepared(&mut tx, 12, QUALIFIED, 120).await.is_err());
            tx.query("update operations set input=? where id=12").bind(retry.to_string()).statement().await?;
            bind_prepared(&mut tx, 12, QUALIFIED, 120).await?;
            assert_eq!(tx.query("select operation_id from rust_firewall_starts").scalar::<i64>().await?, Some(12));
            assert_eq!(tx.query("select json_extract(state,'$.swamp_start.workflow') from operations where id=12")
                .scalar::<String>().await?.as_deref(), Some("operation-instance-complete"));
            assert!(tx.query("select json_extract(state,'$.engine.owner') from operations where id=12")
                .scalar::<Option<String>>().await?.flatten().is_none());
            assert!(bind_prepared(&mut tx, 12, QUALIFIED, 120).await.is_err());
            tx.rollback().await?;
            assert_eq!(db.query("select count(*) from rust_firewall_starts").scalar::<i64>().await?, Some(0));
            // The same owning Node and locally eligible clone must use the native
            // workflow when engine selection or executor support did not qualify.
            let mut seed = retry;
            seed["route_id"] = Value::Null;
            seed.as_object_mut().unwrap().remove("route_create");
            seed["direct_provisioning"]["database"] = Value::Null;
            seed["direct_provisioning"]["server_database"] = Value::Null;
            seed["direct_provisioning"]["container"]["processes"] = json!([]);
            let mut seed_create = create;
            seed_create["route_id"] = Value::Null;
            seed_create["direct_provisioning"]["database"] = Value::Null;
            seed_create["direct_provisioning"]["server_database"] = Value::Null;
            for signed_executor_qualified in [false, true] {
                let mut tx = db.begin().await?;
                tx.query("delete from route_targets").statement().await?;
                tx.query("update operations set input=?, result=? where id=10")
                    .bind(seed_create.to_string()).bind(r#"{"services":"seed"}"#).statement().await?;
                tx.query("update operations set input=?, triggered_by='node:2' where id=12")
                    .bind(seed.to_string()).statement().await?;
                bind_prepared(&mut tx, 12, PreparedPlan::Complete { signed_executor_qualified }, 120).await?;
                let state = tx.query("select state from operations where id=12").scalar::<String>().await?.unwrap();
                let state: Value = serde_json::from_str(&state)?;
                let starts = tx.query("select count(*) from rust_firewall_starts").scalar::<i64>().await?;
                if signed_executor_qualified {
                    assert_eq!(state["engine"]["owner"], "rust");
                    assert_eq!(state["swamp_run_id"], "engine-12");
                    assert_eq!(starts, Some(0));
                } else {
                    assert!(state["engine"].is_null());
                    assert_eq!(state["swamp_start"]["workflow"], "operation-instance-complete");
                    assert_eq!(starts, Some(1));
                }
                tx.rollback().await?;
            }
            Ok(())
        }).await
    }

    #[test]
    fn instance_activity_omits_paths_and_rejects_unexpected_or_non_boolean_input() {
        for (command, raw, expected) in [
            (
                "instance:register",
                r#"{"project_id":2,"source_path":"/private/from-body"}"#,
                json!({"project_id":2}),
            ),
            ("instance:register", r#"{"setup":false}"#, json!([])),
            ("env:import", r#"{"replace":"1"}"#, json!([])),
            (
                "env:import",
                r#"{"replace":false}"#,
                json!({"replace":false}),
            ),
            (
                "instance:destroy",
                r#"{"force":true,"token":"value"}"#,
                json!([]),
            ),
        ] {
            assert_eq!(activity_input(command, raw.as_bytes()), Some(expected));
        }
        assert_eq!(activity_input("firewall:allow", b"{}"), None);
    }
}
