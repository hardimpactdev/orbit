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

/// Validate an import request using the raw body, as ImportInstanceEnvironmentRequest does.
pub(super) fn environment_import_fields(
    body: &[u8],
) -> Result<Map<String, Value>, (&'static str, &'static str)> {
    let fields = strict_object(body, &["replace"]).map_err(|message| ("body", message))?;
    if fields
        .get("replace")
        .is_some_and(|value| !value.is_boolean())
    {
        return Err(("replace", "The replace field must be true or false."));
    }
    Ok(fields)
}

/// The command-specific Activity input projection in the PHP Gateway.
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
        "env:import" => environment_import_fields(body).unwrap_or_default(),
        "instance:destroy" => strict_body(body, &["force"], false)
            .ok()
            .filter(|fields| fields.get("force").is_none_or(Value::is_boolean))
            .unwrap_or_default(),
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
    Complete,
    Sleep,
    Wake,
}

/// Bind a prepared plan to an existing queued, fenced Instance Operation in the writer
/// transaction. The caller owns request validation, placement, idempotency, and the post-commit
/// start notification. The selected worker's narrower plan requirements still apply.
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
        PreparedPlan::Destroy { .. } => "instance.destroy",
        PreparedPlan::Complete => "instance.complete",
        PreparedPlan::Sleep => "instance.sleep",
        PreparedPlan::Wake => "instance.wake",
    };
    let invalid = || engine::fail("engine.instance_plan_mismatch");
    let row = tx
        .query(
            "select target_id, node_id, input, triggered_by, state from operations
         where id=? and kind=? and operation_version=1 and target_type='instance'
           and status='queued' and started_at is null and cancel_requested_at is null
           and lock_key='instance:' || target_id
           and (kind='instance.create' or parent_operation_id is null)
           and not exists(select 1 from operation_engine_steps where operation_id=?)",
        )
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
        PreparedPlan::Complete => {
            if input["instance_id"] != row.target_id
                || input["node_id"] != row.node_id
                || row.triggered_by.as_deref() != Some(&format!("node:{}", row.node_id))
                || !instance_fleet::complete::matches_prepared(
                    tx,
                    &input,
                    row.target_id,
                    row.node_id,
                    operation,
                )
                .await?
            {
                return Err(invalid());
            }
            worker["instance_plan"] = json!(instance_fleet::complete::PLAN);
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
            } else {
                worker["refresh_conn_threads"] = json!(true);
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
            assert_eq!(tx.query("select json_extract(state,'$.engine.refresh_conn_threads') from operations where id=1")
                .scalar::<i64>().await?, Some(1));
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

    #[test]
    fn import_distinguishes_body_errors_from_strict_boolean_errors() {
        for body in [
            br#"{"replace":null}"#.as_slice(),
            br#"{"replace":0}"#,
            br#"{"replace":"1"}"#,
        ] {
            assert_eq!(
                super::environment_import_fields(body),
                Err(("replace", "The replace field must be true or false."))
            );
        }
        let duplicate = br#"{"replace":false,"replace":true}"#;
        assert_eq!(
            super::environment_import_fields(duplicate),
            Err((
                "body",
                "The request body contains duplicate top-level keys."
            ))
        );
        assert_eq!(
            super::environment_import_fields(br#"{"replace":true}"#).unwrap()["replace"],
            true
        );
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
