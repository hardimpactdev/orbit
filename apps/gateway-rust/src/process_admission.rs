//! Bind a qualified Process receipt plan to a running Instance registration.
use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use crate::{
    engine,
    route_engine::{self, Step},
};

#[derive(laravel::db::FromRow)]
struct Registration {
    node_id: i64,
    lock_key: String,
    state: String,
}

/// Bind the prepared member steps under the registration's existing Process fence.
/// The caller holds the writer transaction and publishes the start after commit.
pub async fn admit_registration_member(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    process: i64,
    native_run: uuid::Uuid,
    deadline_ms: i64,
    steps: &[(String, Value)],
) -> laravel::Result<()> {
    let invalid = || engine::fail("engine.native_member_invalid");
    let fence = format!("process:{process}");
    let row = tx
        .query(
            "select node_id, lock_key, state from operations
             where id = ? and kind = 'instance.register' and status = 'running'
                 and cancel_requested_at is null and lock_key = ?
                 and json_extract(input, '$.rust_process_member') = ?
                 and exists (select 1 from processes p join instances i on i.id = p.owner_id
                     where p.id = ? and p.owner_type = 'instance' and i.id = operations.target_id
                         and i.node_id = operations.node_id)",
        )
        .bind(operation)
        .bind(&fence)
        .bind(process)
        .bind(process)
        .select_one_as::<Registration>()
        .await?
        .ok_or_else(invalid)?;
    let admitted_ms = engine::now_ms();
    let mut state: Value = serde_json::from_str(&row.state).map_err(|_| invalid())?;
    if state["swamp_run_id"] != native_run.to_string()
        || state.get("engine").is_some()
        || deadline_ms <= admitted_ms
        || steps.is_empty()
    {
        return Err(invalid());
    }

    let target = row.node_id.to_string();
    let mut graph = Vec::with_capacity(steps.len());
    let mut prepared = serde_json::Map::new();
    for (name, spec) in steps {
        let action = spec["action"].as_str().ok_or_else(invalid)?;
        if !spec["input"].is_object()
            || !matches!(
                action,
                "account.read"
                    | "file.ensure"
                    | "file.read"
                    | "systemd.manager.ensure"
                    | "systemd.unit.ensure"
                    | "systemd.unit.read"
            )
            || spec.get("node").is_some_and(|node| *node != row.node_id)
            || spec.get("target").is_some_and(|value| *value != target)
        {
            return Err(invalid());
        }
        let after = graph
            .last()
            .map(|step: &Step| step.name.clone())
            .into_iter()
            .collect();
        graph.push(Step {
            name: name.clone(),
            node_id: row.node_id,
            action: action.to_owned(),
            target: target.clone(),
            after,
            budget_ms: spec["budget_ms"].as_i64().unwrap_or(180_000),
            resend_ms: spec["resend_ms"].as_i64().unwrap_or(10_000),
        });
        let mut spec = spec.clone();
        spec["node"] = json!(row.node_id);
        prepared.insert(name.clone(), spec);
    }
    route_engine::bind_steps(tx, operation, &graph).await?;
    state["engine"] = json!({
        "owner": "rust",
        "start_pending": true,
        "admitted_ms": admitted_ms,
        "started_ms": admitted_ms,
        "deadline_ms": deadline_ms,
        "budget_seconds": (deadline_ms - admitted_ms - 1) / 1000 + 1,
        "receipt_plan": {
            "kind": "instance.register",
            "fence": row.lock_key,
            "steps": prepared,
            "native_run": native_run.to_string(),
        },
    });
    tx.query("update operations set state = ? where id = ?")
        .bind(state.to_string())
        .bind(operation)
        .statement()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity_http::gateway_db;

    #[tokio::test]
    async fn binds_only_the_registrations_process_and_native_run() -> laravel::Result<()> {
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
                "create table instances (id integer, node_id integer)",
                "create table processes (id integer, owner_id integer, owner_type text)",
                "create table operations (id integer, kind text, status text, node_id integer, target_id integer,
                    lock_key text, state text, input text, cancel_requested_at text)",
                "create table operation_engine_steps (operation_id integer, name text, node_id integer,
                    action text, target text, after text, status text, sends integer, budget_ms integer,
                    resend_ms integer, on_failure integer, optional integer, created_at text, updated_at text)",
                "insert into instances values (9,2)",
                "insert into processes values (7,9,'instance'), (8,10,'instance')",
            ] {
                db.query(schema).statement().await?;
            }
            let run = uuid::Uuid::new_v4();
            db.query(
                "insert into operations values (1,'instance.register','running',2,9,'process:7',?,?,null)",
            )
            .bind(json!({"swamp_run_id": run.to_string()}).to_string())
            .bind(json!({"rust_process_member": 7}).to_string())
            .statement()
            .await?;
            let steps = [("check-unit".to_owned(), json!({
                "action": "systemd.unit.read",
                "input": {"unit": "example.service"}
            }))];
            let mut tx = db.begin().await?;
            let deadline = engine::now_ms() + 60_000;
            assert!(admit_registration_member(&mut tx, 1, 8, run, deadline, &steps).await.is_err());
            assert!(admit_registration_member(&mut tx, 1, 7, uuid::Uuid::new_v4(), deadline, &steps).await.is_err());
            admit_registration_member(&mut tx, 1, 7, run, deadline, &steps).await?;
            assert!(admit_registration_member(&mut tx, 1, 7, run, deadline, &steps).await.is_err());
            tx.commit().await?;
            assert_eq!(db.query("select count(*) from operation_engine_steps")
                .scalar::<i64>().await?, Some(1));
            assert_eq!(db.query("select json_extract(state, '$.engine.receipt_plan.native_run') from operations")
                .scalar::<String>().await?, Some(run.to_string()));
            Ok(())
        }).await
    }
}
