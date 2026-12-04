//! Shared Instance completion admission checks and cancellation projection.

use std::future::Future;

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};
use crate::engine;

#[allow(
    dead_code,
    reason = "The dependent Conn admission constructs the completion intent"
)]
pub(crate) struct CompleteSource {
    pub(crate) create_operation_id: i64,
    pub(crate) project_id: i64,
    pub(crate) node_id: i64,
    pub(crate) name: String,
    pub(crate) create_input: Value,
}

#[derive(laravel::db::FromRow)]
struct ClonePlacement {
    project_id: i64,
    node_id: i64,
    name: String,
    status: String,
    starting_commit: Option<String>,
    clone_source: Option<i64>,
}

#[derive(laravel::db::FromRow)]
struct Create {
    id: i64,
    status: String,
    input: String,
}

fn unavailable(message: &str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "instance.complete_unavailable",
        message,
        json!({}),
    )
}

fn terminal(status: &str) -> bool {
    matches!(status, "succeeded" | "failed" | "cancelled" | "interrupted")
}

/// Check completion admission under the caller's writer reservation. The caller authenticates the
/// request, establishes the runtime contribution's registration, captures current Process and
/// Route intent, and records the Operation using the returned create lineage.
#[allow(
    dead_code,
    reason = "Conn consumes completion admission from its dependent branch"
)]
pub(crate) async fn prepare_complete(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    runtime_registered: bool,
) -> laravel::Result<Result<CompleteSource, Answer>> {
    let Some(placement) = tx
        .query(
            "select i.project_id, i.node_id, i.name, i.status, i.starting_commit,
                r.clone_source_instance_id as clone_source
         from instances i left join instance_runtimes r on r.instance_id=i.id where i.id=?",
        )
        .bind(instance)
        .select_one_as::<ClonePlacement>()
        .await?
    else {
        return Ok(Err(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        )));
    };
    if placement.clone_source.is_none() {
        return Ok(Err(unavailable("Only a container clone can be completed.")));
    }
    if placement.status != "source_resolved" || placement.starting_commit.is_none() {
        return Ok(Err(unavailable(&format!(
            "Instance [{}] is {}; only a clone whose create checked out its workspace can be completed.",
            placement.name, placement.status
        ))));
    }
    if !runtime_registered {
        return Ok(Err(unavailable(&format!(
            "The T3 server of Instance [{}] is not registered.",
            placement.name
        ))));
    }

    let create = tx.query(
        "select id, status, input from operations where kind='instance.create' and target_type='instance'
         and target_id=? order by id desc limit 1",
    ).bind(instance).select_one_as::<Create>().await?;
    if let Some(create) = create.filter(|row| terminal(&row.status)) {
        let input: Value = serde_json::from_str(&create.input)
            .map_err(|_| engine::fail("engine.instance_plan_mismatch"))?;
        if input["direct_provisioning"]["container"].is_object() {
            return Ok(Ok(CompleteSource {
                create_operation_id: create.id,
                project_id: placement.project_id,
                node_id: placement.node_id,
                name: placement.name,
                create_input: input,
            }));
        }
    }
    Ok(Err(unavailable(
        "The clone has no ended create to complete.",
    )))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CompletionFailure {
    pub(crate) operation_id: i64,
    pub(crate) instance_id: i64,
    pub(crate) task_group_id: i64,
    pub(crate) failed_step: &'static str,
    pub(crate) error_code: &'static str,
}

/// Tasks owns task-group status, the reciprocal workspace binding, and assistance precedence.
/// Its implementation reads and writes through the supplied transaction.
pub(crate) trait CompletionFailureAssistance {
    fn record_completion_failure(
        &self,
        tx: &mut AnyTransaction<'_>,
        failure: CompletionFailure,
    ) -> impl Future<Output = laravel::Result<()>> + Send;
}

#[allow(
    dead_code,
    reason = "The dependent Conn routes submit these transitions"
)]
pub(crate) enum CompleteCancellation<'a> {
    Request,
    /// The caller verified the terminal cancellation receipt for this bound run.
    Confirmed {
        run_id: &'a str,
        started_ms: i64,
        finished_ms: i64,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CancellationOutcome {
    Requested,
    Settled,
    AlreadyTerminal,
}

#[derive(laravel::db::FromRow)]
struct Completion {
    target_id: i64,
    node_id: i64,
    parent_operation_id: Option<i64>,
    triggered_by: Option<String>,
    lock_key: Option<String>,
    status: String,
    started_at: Option<String>,
    cancel_requested_at: Option<String>,
    attempts: i64,
    state: Option<String>,
    result: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct CopyState {
    status: String,
    owner: Option<i64>,
    has_runtime: bool,
}

/// Record a request or settle a verified cancellation after the caller takes SQLite’s write reservation.
/// Roll back the transaction on error. A requested cancellation of a claimed run keeps its
/// fence. The caller forwards that request after commit and supplies its confirmed receipt later.
#[allow(
    dead_code,
    reason = "Conn consumes completion cancellation from its dependent branch"
)]
pub(crate) async fn cancel_complete(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    cancellation: CompleteCancellation<'_>,
    tasks: &impl CompletionFailureAssistance,
) -> laravel::Result<CancellationOutcome> {
    let invalid = || engine::fail("engine.instance_plan_mismatch");
    let row = tx.query(
        "select target_id, node_id, parent_operation_id, triggered_by, lock_key, status, started_at,
                cancel_requested_at, attempts, state, result
         from operations where id=? and kind='instance.complete' and target_type='instance' and operation_version=1",
    ).bind(operation).select_one_as::<Completion>().await?.ok_or_else(invalid)?;
    if terminal(&row.status) {
        return Ok(CancellationOutcome::AlreadyTerminal);
    }
    if row.lock_key.as_deref() != Some(&format!("instance:{}", row.target_id))
        || !matches!(row.status.as_str(), "queued" | "running" | "waiting")
    {
        return Err(invalid());
    }
    let mut state: Value =
        serde_json::from_str(row.state.as_deref().unwrap_or("{}")).map_err(|_| invalid())?;
    if state.is_null() || state.as_array().is_some_and(Vec::is_empty) {
        state = json!({});
    }
    if !state.is_object() {
        return Err(invalid());
    }
    let bound = state["swamp_run_id"].as_str();
    let unclaimed_rust = row.parent_operation_id.is_none()
        && row.triggered_by.as_deref() == Some(&format!("node:{}", row.node_id))
        && row.started_at.is_none()
        && bound == Some(&format!("engine-{operation}"))
        && state["engine"]["owner"] == "rust"
        && state["engine"]["instance_plan"] == crate::families::instance_fleet::complete::PLAN
        && state["engine"]["start_pending"] == true
        && state["engine"]["started_ms"].is_null();
    let unstarted = (unclaimed_rust || (state["swamp_run_id"].is_null() && row.attempts == 0))
        && !(row.status == "running" && !state["swamp_start"].is_null());
    let receipt_times = match cancellation {
        CompleteCancellation::Request if !unstarted => {
            if row.cancel_requested_at.is_none() {
                tx.query("update operations set cancel_requested_at=datetime('now'), sequence=sequence+1,
                          updated_at=datetime('now') where id=?")
                    .bind(operation).statement().await?;
            }
            return Ok(CancellationOutcome::Requested);
        }
        CompleteCancellation::Request => None,
        CompleteCancellation::Confirmed {
            run_id,
            started_ms,
            finished_ms,
        } => {
            if bound != Some(run_id) || started_ms <= 0 || finished_ms < started_ms {
                return Err(invalid());
            }
            state["native_failure"] = Value::Null;
            Some((started_ms, finished_ms))
        }
    };
    let copy = tx
        .query(
            "select status, task_workspace_owner_id as owner,
                exists(select 1 from instance_runtimes where instance_id=i.id) as has_runtime
         from instances i where id=?",
        )
        .bind(row.target_id)
        .select_one_as::<CopyState>()
        .await?
        .ok_or_else(invalid)?;
    let mut result = if receipt_times.is_some() {
        json!({"instance_id": row.target_id, "ready": false})
    } else {
        row.result
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| invalid())?
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}))
    };
    if copy.status != "removing" {
        tx.query("update instances set failed_step='complete', error_code='operation.cancelled', updated_at=datetime('now') where id=?")
            .bind(row.target_id).statement().await?;
        result["recovery"] = json!({
            "state":"retained_for_retry",
            "retry":{"command":"instance:complete","instance_id":row.target_id,"new_idempotency_key":true},
            "destroy":{"command":"instance:destroy","instance_id":row.target_id,"available":true,"options":{"yes":true,"force":true}}
        });
    }

    tx.query(
        "update operations set status='cancelled', cancel_requested_at=coalesce(cancel_requested_at,datetime('now')),
            started_at=coalesce(started_at,datetime(? / 1000,'unixepoch')),
            finished_at=coalesce(datetime(? / 1000,'unixepoch'),datetime('now')),
            lock_key=null, current_step=null, failed_step=null, error_code=?, result=?, state=?,
            sequence=sequence+1, updated_at=datetime('now') where id=?",
    )
    .bind(receipt_times.map(|times| times.0))
    .bind(receipt_times.map(|times| times.1))
    .bind(receipt_times.map(|_| "operation.cancelled"))
    .bind(if receipt_times.is_none() && copy.status == "removing" {
        row.result
    } else {
        Some(result.to_string())
    })
    .bind(state.to_string())
    .bind(operation)
    .statement()
    .await?;
    tx.query("delete from route_publication_holds where operation_id=?")
        .bind(operation)
        .statement()
        .await?;
    tx.query("delete from route_withdrawal_holds where operation_id=?")
        .bind(operation)
        .statement()
        .await?;

    if let Some(task_group_id) = copy.owner.filter(|_| copy.status == "source_resolved" && copy.has_runtime)
        && tx.query("select id from operations where kind='instance.complete' and target_type='instance'
                     and target_id=? order by id desc limit 1")
            .bind(row.target_id).scalar::<i64>().await? == Some(operation)
    {
        tasks.record_completion_failure(tx, CompletionFailure {
            operation_id: operation,
            instance_id: row.target_id,
            task_group_id,
            failed_step: "complete",
            error_code: "operation.cancelled",
        }).await?;
    }
    Ok(CancellationOutcome::Settled)
}

/// Check a completion that installs services through the native workflow.
/// The caller has captured the current Process plan and reserved publication Nodes.
pub(super) async fn check_native_retry(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    instance: i64,
    node: i64,
    caller: i64,
    input: &Value,
) -> laravel::Result<()> {
    let invalid = || engine::fail("engine.instance_plan_mismatch");
    let active = tx
        .query("select exists(select 1 from nodes where id=? and status='active')")
        .bind(caller)
        .scalar::<bool>()
        .await?
        .unwrap_or_default();
    if !active || !crate::activity_http::allows_serving(caller, node).await? {
        return Err(laravel::abort_with(403, "node_access.required"));
    }

    // Public admission has already checked the runtime contribution's registration.
    let Ok(source) = prepare_complete(tx, instance, true).await? else {
        return Err(invalid());
    };
    let plan = &input["direct_provisioning"];
    let original = &source.create_input["direct_provisioning"];
    let mut container = original["container"].clone();
    let processes = plan["container"]["processes"]
        .as_array()
        .ok_or_else(invalid)?;
    if processes.iter().any(|process| !process.is_object()) {
        return Err(invalid());
    }
    container["processes"] = json!(processes);
    if source.node_id != node
        || input["create_operation_id"] != source.create_operation_id
        || input["project_id"] != source.project_id
        || input["name"] != source.name
        || input["ssh_execution"] != source.create_input["ssh_execution"]
        || !input["ssh_execution"].is_object()
        || input["route_id"] != source.create_input["route_id"]
        || plan["instance_id"] != instance
        || plan["container"] != container
        || ["database", "server_database", "server_valkey"]
            .iter()
            .any(|key| plan[*key] != original[*key])
    {
        return Err(invalid());
    }

    if let Some(route) = input["route_id"].as_i64() {
        let published = tx.query("select r.sites_published from routes r
            where r.id=? and exists(select 1 from route_targets t where t.route_id=r.id and t.instance_id=?)")
            .bind(route).bind(instance).scalar::<bool>().await?.ok_or_else(invalid)?;
        if (published && !input["route_create"].is_null())
            || (!published && input["route_create"]["route_id"] != route)
        {
            return Err(invalid());
        }
    } else if !input["route_id"].is_null() || !input["route_create"].is_null() {
        return Err(invalid());
    }
    let missing_holds = tx
        .query(
            "select exists(
        select 1 from json_tree(?) as entry
        join json_each(case when entry.type='array' then entry.value else '[]' end) as publication
        where entry.key='publications' and entry.type='array'
        and json_extract(publication.value,'$.serves_routes')=1
        and not exists(select 1 from route_publication_holds h
            where h.operation_id=? and h.node_id=json_extract(publication.value,'$.node_id')))",
        )
        .bind(input.to_string())
        .bind(operation)
        .scalar::<bool>()
        .await?
        .unwrap_or_default();
    if missing_holds {
        return Err(laravel::abort_with(409, "route.publication_held"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity_http::gateway_db;

    struct Tasks;

    impl CompletionFailureAssistance for Tasks {
        async fn record_completion_failure(
            &self,
            tx: &mut AnyTransaction<'_>,
            failure: CompletionFailure,
        ) -> laravel::Result<()> {
            let code = tx
                .query("select error_code from instances where id=?")
                .bind(failure.instance_id)
                .scalar::<String>()
                .await?;
            assert_eq!(code.as_deref(), Some(failure.error_code));
            let status = tx
                .query("select status from operations where id=?")
                .bind(failure.operation_id)
                .scalar::<String>()
                .await?;
            assert_eq!(status.as_deref(), Some("cancelled"));
            assert_eq!(failure.failed_step, "complete");
            tx.query("insert into task_assistance values (?, ?)")
                .bind(failure.task_group_id)
                .bind(failure.operation_id)
                .statement()
                .await?;
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancellation_keeps_the_copy_and_commits_assistance_with_the_terminal_operation()
    -> laravel::Result<()> {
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
                "create table instances(id integer primary key, project_id integer, node_id integer, name text,
                    status text, starting_commit text, task_workspace_owner_id integer, failed_step text, error_code text, updated_at text)",
                "create table instance_runtimes(instance_id integer, clone_source_instance_id integer)",
                "create table operations(id integer primary key, kind text, target_type text, operation_version integer,
                    target_id integer, node_id integer, parent_operation_id integer, triggered_by text, lock_key text,
                    status text, started_at text, cancel_requested_at text, attempts integer, state text, result text,
                    finished_at text, current_step text, failed_step text, error_code text, sequence integer, updated_at text, input text)",
                "create table task_assistance(task_group_id integer, operation_id integer unique)",
                "create table route_publication_holds(operation_id integer)",
                "create table route_withdrawal_holds(operation_id integer)",
                "insert into instances values (4,1,2,'copy','source_resolved','commit',9,null,null,null)",
                "insert into instance_runtimes values (4,7)",
                "insert into operations (id,kind,target_type,operation_version,target_id,node_id,status,input)
                    values (10,'instance.create','instance',1,4,2,'succeeded','{\"direct_provisioning\":{\"container\":{}}}')",
                "insert into operations (id,kind,target_type,operation_version,target_id,node_id,lock_key,status,attempts,state,sequence)
                    values (11,'instance.complete','instance',1,4,2,'instance:4','queued',0,'{}',1)",
                "insert into route_publication_holds values (11)",
            ] {
                db.query(sql).statement().await?;
            }

            let mut tx = db.begin().await?;
            let source = prepare_complete(&mut tx, 4, true).await?.unwrap();
            assert_eq!(source.create_operation_id, 10);
            assert_eq!((source.project_id, source.node_id, source.name.as_str()), (1, 2, "copy"));
            assert!(source.create_input["direct_provisioning"]["container"].is_object());
            assert!(prepare_complete(&mut tx, 4, false).await?.is_err());
            assert_eq!(cancel_complete(&mut tx, 11, CompleteCancellation::Request, &Tasks).await?, CancellationOutcome::Settled);
            let retry = tx.query("select json_extract(result,'$.recovery.retry.command') from operations where id=11")
                .scalar::<String>().await?;
            assert_eq!(retry.as_deref(), Some("instance:complete"));
            assert_eq!(tx.query("select status from instances where id=4").scalar::<String>().await?.as_deref(), Some("source_resolved"));
            assert_eq!(tx.query("select count(*) from instance_runtimes").scalar::<i64>().await?, Some(1));
            assert_eq!(tx.query("select count(*) from task_assistance").scalar::<i64>().await?, Some(1));
            assert_eq!(tx.query("select count(*) from route_publication_holds").scalar::<i64>().await?, Some(0));
            tx.rollback().await?;

            assert_eq!(db.query("select count(*) from task_assistance").scalar::<i64>().await?, Some(0));
            assert_eq!(db.query("select status from operations where id=11").scalar::<String>().await?.as_deref(), Some("queued"));
            db.query("update operations set status='running', started_at=datetime('now'),
                      state='{\"swamp_run_id\":\"native-run\"}' where id=11").statement().await?;
            let mut tx = db.begin().await?;
            assert_eq!(cancel_complete(&mut tx, 11, CompleteCancellation::Request, &Tasks).await?, CancellationOutcome::Requested);
            assert_eq!(tx.query("select lock_key from operations where id=11").scalar::<String>().await?.as_deref(), Some("instance:4"));
            assert_eq!(tx.query("select count(*) from task_assistance").scalar::<i64>().await?, Some(0));

            let receipt = |run_id| CompleteCancellation::Confirmed { run_id, started_ms: 1_000, finished_ms: 2_000 };
            assert!(cancel_complete(&mut tx, 11, receipt("wrong-run"), &Tasks).await.is_err());
            assert_eq!(cancel_complete(&mut tx, 11, receipt("native-run"), &Tasks).await?, CancellationOutcome::Settled);
            assert_eq!(cancel_complete(&mut tx, 11, receipt("native-run"), &Tasks).await?, CancellationOutcome::AlreadyTerminal);
            tx.commit().await?;
            assert_eq!(db.query("select task_group_id from task_assistance").scalar::<i64>().await?, Some(9));
            Ok(())
        }).await
    }
}
