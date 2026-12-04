//! Durable Operation and engine graph for development-container Schedule changes.

use laravel::db::AnyTransaction;
use serde_json::{Map, json};
use uuid::Uuid;

use crate::{engine, firewall_notices::committed_operation};

use super::container::{self, Container, Control, Schedule};

pub struct Admission<'a> {
    pub instance: i64,
    pub node: i64,
    pub caller: i64,
    pub request: &'a str,
    pub key: Option<(&'a str, &'a str)>,
    pub created: bool,
    pub command_sha256: &'a str,
    pub budget_seconds: i64,
}

/// Bind the qualified container Schedule and its start in the admission
/// transaction. The caller owns authorization, readiness, replay and commit,
/// and publishes the start after commit.
pub async fn stage(
    tx: &mut AnyTransaction<'_>,
    schedule: &Schedule<'_>,
    container: &Container<'_>,
    control: Control<'_>,
    admission: Admission<'_>,
) -> laravel::Result<i64> {
    let kind = match control {
        Control::Create { .. } => "schedule.create",
        Control::Enable => "schedule.enable",
        Control::Disable => "schedule.disable",
        Control::Run => "schedule.run",
        Control::Destroy => "schedule.destroy",
    };
    let schedule_id = schedule.id.to_string();
    let fence = format!("schedule:{schedule_id}");
    check_fence(tx, schedule.id, admission.instance).await?;
    let steps = container::steps(schedule, container, control)?;
    let now = engine::now_ms();
    let budget = admission.budget_seconds;
    let deadline = budget
        .checked_mul(1000)
        .and_then(|duration| now.checked_add(duration))
        .filter(|deadline| *deadline > now)
        .ok_or_else(|| laravel::abort_with(500, "schedule.budget_invalid"))?;
    let input = json!({
        "id": schedule_id,
        "node_id": admission.node,
        "caller_node_id": admission.caller,
        "created": admission.created,
        "container_schedule": true,
        "command_hash": admission.command_sha256,
    });
    let op = tx
        .query(
            "insert into operations (operation_version,kind,target_type,target_id,node_id,lock_key,
           input,state,child_versions,status,sequence,attempts,triggered_by,request_id,
           idempotency_key,idempotency_fingerprint,created_at,updated_at)
         values (1,?,'instance_schedules',?,?,?,?,'[]','[]','queued',1,0,'operator',?,?,?,
           datetime('now'),datetime('now')) returning id",
        )
        .bind(kind)
        .bind(admission.instance)
        .bind(admission.node)
        .bind(&fence)
        .bind(input.to_string())
        .bind(admission.request)
        .bind(admission.key.map(|(key, _)| key))
        .bind(admission.key.map(|(_, fingerprint)| fingerprint))
        .insert_returning_id()
        .await?
        .ok_or_else(|| laravel::abort_with(500, "schedule.operation_missing"))?;
    let target = admission.node.to_string();
    let mut previous = json!([]);
    let mut specs = Map::new();
    for (name, mut spec) in steps {
        let action = spec["action"]
            .as_str()
            .ok_or_else(|| laravel::abort_with(500, "schedule.step_invalid"))?;
        let success = if spec.get("expect").is_some() {
            "output"
        } else {
            "applied"
        };
        tx.query(
            "insert into operation_engine_steps (operation_id,name,node_id,action,target,\"after\",
                status,sends,budget_ms,resend_ms,success,created_at,updated_at)
             values (?,?,?,?,?,?,'pending',0,180000,10000,?,datetime('now'),datetime('now'))",
        )
        .bind(op)
        .bind(name)
        .bind(admission.node)
        .bind(action)
        .bind(&target)
        .bind(previous.to_string())
        .bind(success)
        .statement()
        .await?;
        spec["node"] = json!(admission.node);
        specs.insert(name.to_owned(), spec);
        previous = json!([name]);
    }
    let state = json!({"swamp_run_id":format!("engine-{op}"),"engine":{
        "owner":"rust","start_pending":true,"admitted_ms":now,"budget_seconds":budget,
        "deadline_ms":deadline,"receipt_plan":{"kind":kind,"fence":fence,"steps":specs}
    }});
    tx.query("update operations set state=? where id=?")
        .bind(state.to_string())
        .bind(op)
        .statement()
        .await?;
    if kind == "schedule.destroy" {
        tx.query("update schedules set status='removing',failed_step=null,error_code=null,updated_at=datetime('now') where id=?")
            .bind(&schedule_id)
            .statement()
            .await?;
    }
    committed_operation(tx, op, true, true).await?;
    Ok(op)
}

async fn check_fence(
    tx: &mut AnyTransaction<'_>,
    schedule: Uuid,
    instance: i64,
) -> laravel::Result<()> {
    let busy = tx
        .query(
            "select id from operations where status in ('queued','running','waiting')
             and (lock_key in (?,?) or (kind='schedule.install_instance_definitions'
               and json_extract(state,'$.engine.owner')='rust'
               and exists (select 1 from json_each(operations.input,'$.members')
                  where json_extract(value,'$.id')=?))) limit 1",
        )
        .bind(format!("schedule:{schedule}"))
        .bind(format!("instance:{instance}"))
        .bind(schedule.to_string())
        .scalar::<i64>()
        .await?;
    if busy.is_some() {
        return Err(laravel::abort_with(409, "operation.target_busy"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stage_binds_container_steps_and_fences_the_schedule() -> laravel::Result<()> {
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
            for sql in [
                "create table operations (id integer primary key, operation_version integer, kind text, target_type text, target_id integer, node_id integer, lock_key text, input text, state text, child_versions text, status text, sequence integer, attempts integer, triggered_by text, request_id text, idempotency_key text, idempotency_fingerprint text, current_step text, created_at text, updated_at text)",
                "create table operation_engine_steps (operation_id integer, name text, node_id integer, action text, target text, \"after\" text, status text, sends integer, budget_ms integer, resend_ms integer, success text, created_at text, updated_at text)",
                "create table rust_firewall_notices (type text,fleet integer,notice text)",
            ] {
                db.query(sql).statement().await?;
            }
            let schedule = Schedule { id: Uuid::nil(), calendar: "@daily", timeout_seconds: 30 };
            let container = Container {
                project: "orbit", name: "test", directory: "/workspace",
                environment: "/workspace/.env", path: "/usr/bin",
            };
            let mut tx = db.begin().await?;
            let operation = stage(&mut tx, &schedule, &container, Control::Disable, Admission {
                instance: 3, node: 5, caller: 7, request: "request",
                key: Some(("test-key", "fingerprint")), created: false, command_sha256: "digest",
                budget_seconds: 60,
            }).await?;
            let state: String = tx.query("select state from operations where id=?")
                .bind(operation).scalar().await?.unwrap();
            let state: serde_json::Value = serde_json::from_str(&state)?;
            assert_eq!(state["engine"]["start_pending"], true);
            assert_eq!(state["engine"]["receipt_plan"]["steps"]["apply-timer"]["input"]["state"], "stopped");
            assert_eq!(tx.query("select count(*) from operation_engine_steps where operation_id=?")
                .bind(operation).scalar::<i64>().await?, Some(2));
            assert!(check_fence(&mut tx, schedule.id, 3).await.is_err());
            tx.rollback().await?;
            assert_eq!(db.query("select count(*) from operations").scalar::<i64>().await?, Some(0));
            Ok(())
        })
        .await
    }
}
