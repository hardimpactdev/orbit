//! Task assistance projection for an unsuccessful Instance completion.

use laravel::db::AnyTransaction;
use serde_json::{Value, json};

/// Tasks' concrete projector for Instance cancellation settlement.
pub struct TaskCompletionAssistance {
    pub(crate) request_id: Option<String>,
}

impl crate::families::instance::admission::CompletionFailureAssistance
    for TaskCompletionAssistance
{
    async fn record_completion_failure(
        &self,
        tx: &mut AnyTransaction<'_>,
        failure: crate::families::instance::admission::CompletionFailure,
    ) -> laravel::Result<()> {
        project_completion_failure(tx, failure.operation_id, self.request_id.as_deref()).await?;
        Ok(())
    }
}

#[derive(laravel::db::FromRow)]
struct Completion {
    group_id: i64,
    instance_id: i64,
    requested: bool,
    status: String,
    failed_step: Option<String>,
    error_code: Option<String>,
    result: Option<String>,
}

/// Call after writing the first unsuccessful terminal transition of
/// `instance.complete`, before committing its settlement. The task and Activity
/// updates share that transaction and the copy stays bound for retry.
pub async fn project_completion_failure(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    request_id: Option<&str>,
) -> laravel::Result<bool> {
    let Some(row) = tx
        .query(
            "select t.id as group_id, i.id as instance_id, t.assistance_requested as requested,
                    o.status, o.failed_step, o.error_code, o.result
             from operations o join instances i on i.id=o.target_id
             join tasks t on t.id=i.task_workspace_owner_id
             where o.id=? and o.kind='instance.complete' and o.target_type='instance'
                and o.status in ('failed','cancelled','interrupted')
                and o.error_code is not 'operation.timed_out'
                and o.id=(select max(latest.id) from operations latest
                    where latest.kind=o.kind and latest.target_type=o.target_type and latest.target_id=i.id)
                and i.status='source_resolved'
                and exists(select 1 from instance_runtimes r where r.instance_id=i.id)
                and t.parent_id is null and t.taskable_type='instance' and t.taskable_id=i.id
                and t.status in ('reserved','running','reviewing','settling','waiting_for_review')
                and not (t.assistance_requested and t.assistance_kind is 'direction')",
        )
        .bind(operation)
        .select_one_as::<Completion>()
        .await?
    else {
        return Ok(false);
    };

    let result: Value = row
        .result
        .as_deref()
        .and_then(|value| serde_json::from_str(value).ok())
        .unwrap_or_default();
    let step = row
        .failed_step
        .as_deref()
        .or_else(|| result["failed_step"].as_str())
        .unwrap_or("complete");
    let fallback = format!("operation.{}", row.status);
    let code = row
        .error_code
        .as_deref()
        .or_else(|| result["error_code"].as_str())
        .unwrap_or(&fallback);
    let requires = if result["recovery"]["retry"]["requires"].is_string() {
        " Fix the Project's Process definition first: the retry installs the definitions as they are."
    } else {
        ""
    };
    let reason = format!(
        "The completion of the task copy failed: Operation {operation} ended at step {step} with {code}.{requires} Retry: orbit instance:complete {}.",
        row.instance_id,
    );
    let now = crate::engine::now();
    let change = tx
        .query(
            "update tasks set assistance_requested=1, assistance_kind='failure', assistance_question=null,
                assistance_reason=?, capacity_wait_reason=null, auto_queued_at=null, updated_at=?
             where id=? and (assistance_requested is not 1 or assistance_kind is not 'failure'
                or assistance_question is not null or assistance_reason is not ?)",
        )
        .bind(&reason)
        .bind(&now)
        .bind(row.group_id)
        .bind(&reason)
        .statement()
        .await?;
    if change.rows_affected() == 0 {
        return Ok(false);
    }

    let generated = uuid::Uuid::new_v4().to_string();
    let properties = json!({
        "task_group_id":row.group_id, "kind":"failure", "question":null,
        "reason":crate::sanitizer::redact_text(&reason),
    });
    tx.query(
        r"insert into activity_log
            (log_name,description,subject_type,subject_id,properties,request_id,command,status,created_at,updated_at)
          values ('tasks',?,'App\Models\Task',?,?,?,'task:assistance','completed',?,?)",
    )
    .bind(if row.requested { "assistance changed" } else { "assistance requested" })
    .bind(row.group_id)
    .bind(crate::php_json::encode(&properties))
    .bind(request_id.unwrap_or(&generated))
    .bind(&now)
    .bind(&now)
    .statement()
    .await?;
    if crate::broadcast_stage::enabled() {
        tx.query(
            "insert into rust_broadcast_outbox (event, channel, snapshot)
            select 'task_group.updated', 'orbit',
                json_array(id, status, lines_added, lines_deleted, line_diff)
            from tasks where id = ?",
        )
        .bind(row.group_id)
        .statement()
        .await?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use laravel::config::database::{ConnectionConfig, Database};
    use laravel::db::DatabaseManager;
    use laravel::db::sqlx::sqlite::SqliteConnectOptions;

    use super::*;
    use crate::families::instance::admission::{
        CancellationOutcome, CompleteCancellation, cancel_complete,
    };

    #[tokio::test]
    async fn cancellation_keeps_the_copy_and_projects_assistance_atomically() {
        let directory = tempfile::tempdir().unwrap();
        let db = DatabaseManager::new(&Database::default(), directory.path())
            .connect(ConnectionConfig::sqlite(
                SqliteConnectOptions::new()
                    .filename(directory.path().join("gateway.sqlite"))
                    .create_if_missing(true),
            ))
            .unwrap();
        for sql in [
            "create table tasks (id integer primary key, parent_id integer, taskable_type text, taskable_id integer,
                status text, assistance_requested integer, assistance_kind text, assistance_question text, assistance_reason text,
                capacity_wait_reason text, auto_queued_at text, updated_at text, lines_added integer, lines_deleted integer, line_diff integer)",
            "create table instances (id integer primary key, task_workspace_owner_id integer, status text, failed_step text, error_code text, updated_at text)",
            "create table instance_runtimes (instance_id integer)",
            "create table operations (id integer primary key, kind text, target_type text, target_id integer,
                status text, failed_step text, error_code text, result text, operation_version integer,
                node_id integer, parent_operation_id integer, triggered_by text, lock_key text, state text,
                started_at text, finished_at text, cancel_requested_at text, attempts integer, current_step text,
                sequence integer, updated_at text)",
            "create table route_publication_holds (operation_id integer)",
            "create table route_withdrawal_holds (operation_id integer)",
            "create table activity_log (log_name text, description text, subject_type text, subject_id integer,
                properties text, request_id text, command text, status text, created_at text, updated_at text)",
            "create table rust_broadcast_outbox (event text, channel text, snapshot text)",
            "insert into tasks (id,taskable_type,taskable_id,status,assistance_requested,assistance_kind,
                assistance_reason,capacity_wait_reason,auto_queued_at)
             values (1,'instance',2,'reserved',1,'failure','old failure','waiting','scheduled')",
            "insert into instances (id,task_workspace_owner_id,status) values (2,1,'source_resolved')",
            "insert into instance_runtimes values (2)",
            "insert into operations (id,kind,target_type,target_id,status,operation_version,node_id,lock_key,attempts,sequence)
                values (3,'instance.complete','instance',2,'queued',1,4,'instance:2',0,1)",
        ] {
            db.query(sql).statement().await.unwrap();
        }

        let mut tx = db.begin().await.unwrap();
        let assistance = TaskCompletionAssistance {
            request_id: Some("request".into()),
        };
        let outcome = cancel_complete(&mut tx, 3, CompleteCancellation::Request, &assistance)
            .await
            .unwrap();
        assert_eq!(outcome, CancellationOutcome::Settled);
        assert_eq!(
            tx.query("select status from operations where id = 3")
                .scalar::<String>()
                .await
                .unwrap()
                .as_deref(),
            Some("cancelled")
        );
        assert_eq!(
            tx.query("select count(*) from activity_log")
                .scalar::<i64>()
                .await
                .unwrap(),
            Some(1)
        );
        tx.rollback().await.unwrap();
        assert_eq!(
            db.query("select assistance_reason from tasks")
                .scalar::<String>()
                .await
                .unwrap()
                .as_deref(),
            Some("old failure")
        );
        assert_eq!(
            db.query("select count(*) from activity_log")
                .scalar::<i64>()
                .await
                .unwrap(),
            Some(0)
        );

        let mut tx = db.begin().await.unwrap();
        tx.query("update operations set status='cancelled' where id=3")
            .statement()
            .await
            .unwrap();
        tx.query("update tasks set assistance_kind='direction',assistance_question='What next?'")
            .statement()
            .await
            .unwrap();
        assert!(!project_completion_failure(&mut tx, 3, None).await.unwrap());
        assert_eq!(
            tx.query("select assistance_question from tasks")
                .scalar::<String>()
                .await
                .unwrap()
                .as_deref(),
            Some("What next?")
        );

        tx.query("update tasks set assistance_kind='failure'")
            .statement()
            .await
            .unwrap();
        assert!(
            project_completion_failure(&mut tx, 3, Some("request"))
                .await
                .unwrap()
        );
        assert!(
            !project_completion_failure(&mut tx, 3, Some("request"))
                .await
                .unwrap()
        );
        tx.commit().await.unwrap();

        let group = db.query("select taskable_id,status,assistance_requested,assistance_kind,assistance_question,
            assistance_reason,capacity_wait_reason,auto_queued_at from tasks")
            .select_one_as::<(i64,String,bool,String,Option<String>,String,Option<String>,Option<String>)>()
            .await.unwrap().unwrap();
        assert_eq!(group, (2,"reserved".into(),true,"failure".into(),None,
            "The completion of the task copy failed: Operation 3 ended at step complete with operation.cancelled. Retry: orbit instance:complete 2.".into(),
            None,None));
        let activity = db
            .query("select description,request_id,command from activity_log")
            .select_as::<(String, String, String)>()
            .await
            .unwrap();
        assert_eq!(
            activity,
            vec![(
                "assistance changed".into(),
                "request".into(),
                "task:assistance".into()
            )]
        );
    }
}
