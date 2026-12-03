//! Group cancellation admission on the credential worker.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::json;

use crate::{
    activity_http::{self, Answer, NodeRow, error, gateway_db},
    credential_admission::{Replay, task_final_review},
    engine, firewall_notices,
};

use super::{
    instance_admission::stage_group,
    task_copy_cancel::{Cancellation, CopyCancellation},
    task_execution_lock,
    task_live_cancel::LiveCancel,
    task_operation_stop,
};

const KIND: &str = "tasks.cancel";

#[derive(laravel::db::FromRow)]
struct Group {
    project: i64,
    taskable: Option<i64>,
    status: String,
    pr_url: Option<String>,
}

async fn group_row(tx: &mut AnyTransaction<'_>, group: i64) -> laravel::Result<Option<Group>> {
    tx.query(
        "select project_id as project, taskable_id as taskable, status, pr_url
         from tasks where parent_id is null and id=?",
    )
    .bind(group)
    .select_one_as()
    .await
}

pub(crate) async fn admit(
    caller: i64,
    group: i64,
    replay: Replay,
    id: &str,
    discard: bool,
) -> laravel::Result<Answer> {
    let store = gateway_db()?;
    let Some(caller) = store
        .query("select id, name from nodes where id=? and status='active'")
        .bind(caller)
        .select_one_as::<NodeRow>()
        .await?
    else {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "The caller is not an active WireGuard peer.",
            json!([]),
        ));
    };
    if let Some(answer) = activity_http::gateway_access(&caller).await? {
        return Ok(answer);
    }
    if let Some(answer) = extension_refusal().await? {
        return Ok(answer);
    }
    admit_for_caller(&caller, group, replay, id, discard, None).await
}

pub(super) async fn admit_for_caller(
    caller: &NodeRow,
    group: i64,
    replay: Replay,
    id: &str,
    discard: bool,
    warm_id: Option<i64>,
) -> laravel::Result<Answer> {
    let (triggered_by, op_request_id) = if warm_id.is_some() {
        ("proof-pool", None)
    } else {
        (caller.name.as_str(), Some(id))
    };
    let store = gateway_db()?;
    let mut snapshot = store.begin().await?;
    if let Some(answer) = replay_answer(&mut snapshot, &replay, id).await? {
        return Ok(answer);
    }
    let Some(initial) = group_row(&mut snapshot, group).await? else {
        return Ok(missing());
    };
    snapshot.commit().await?;
    let live = match initial.taskable {
        Some(instance) => LiveCancel::read(group, initial.project, instance).await?,
        None => None,
    };
    let Some(_execution) = task_execution_lock::acquire(group, false).await? else {
        return Ok(refuse(
            "tasks.workspace_waiting",
            "Another admitted task operation is still recording its result.",
        ));
    };
    let mut snapshot = store.begin().await?;
    if let Some(answer) = replay_answer(&mut snapshot, &replay, id).await? {
        return Ok(answer);
    }
    let Some(row) = group_row(&mut snapshot, group).await? else {
        return Ok(missing());
    };
    if let Some(answer) = existing_cancel(&mut snapshot, group).await? {
        return Ok(answer);
    }
    if let Some(refusal) = eligibility(&row) {
        return Ok(refusal);
    }
    snapshot.commit().await?;

    let review = task_final_review::assert_on_origin(group).await?;
    if review.0 != StatusCode::OK {
        return Ok(review);
    }
    if let Some(copy) = &live {
        if row.taskable != Some(copy.container.instance_id) || row.project != copy.owner.project {
            return Ok(workspace_refused());
        }
        if let Some(refusal) = copy.preflight(discard).await? {
            return Ok(refusal);
        }
    } else if row.taskable.is_some() {
        return Ok(workspace_refused());
    }
    if let Some(refusal) = task_operation_stop::stop_open(group, None).await? {
        return Ok(refusal);
    }
    let mut snapshot = store.begin().await?;
    if let Some(refusal) = holder(&mut snapshot, group).await? {
        return Ok(refusal);
    }
    snapshot.commit().await?;
    let live = if let Some(copy) = live {
        match copy.prepare(caller.id, id).await? {
            Ok(prepared) => Some((copy, prepared)),
            Err(refusal) => return Ok(refusal),
        }
    } else {
        None
    };

    let mut tx = store.begin().await?;
    tx.query("update tasks set id=id where 0")
        .statement()
        .await?;
    if let Some(answer) = replay_answer(&mut tx, &replay, id).await? {
        return Ok(answer);
    }
    if let Some(answer) = existing_cancel(&mut tx, group).await? {
        return Ok(answer);
    }
    if let Some(refusal) = holder(&mut tx, group).await? {
        return Ok(refusal);
    }
    let Some(current) = group_row(&mut tx, group).await? else {
        return Ok(missing());
    };
    if let Some(refusal) = eligibility(&current) {
        return Ok(refusal);
    }
    if current.taskable != row.taskable || current.project != row.project {
        return Ok(workspace_refused());
    }
    // A proof can take the row during preflight. Recheck under the same writer
    // that admits the destroy, so a taken copy cannot be discarded.
    if let Some(warm) = warm_id
        && tx
            .query(
                "select id from proof_warm_copies where id=? and task_id=? and dropped_at is null",
            )
            .bind(warm)
            .bind(group)
            .scalar::<i64>()
            .await?
            .is_none()
    {
        return Ok(workspace_refused());
    }
    if let Some((copy, prepared)) = live {
        let cancel = CopyCancellation {
            owner: copy.owner,
            instance: copy.container.instance_id,
            node: copy.container.node,
            caller: triggered_by,
            request_id: op_request_id,
            key: &replay.key,
            fingerprint: &replay.fingerprint,
            workspace: &copy.workspace,
        };
        let answer = match copy.record(&mut tx, prepared, cancel).await? {
            Ok(Cancellation::Admitted { operation, .. } | Cancellation::Replay { operation }) => {
                if let Some(warm) = warm_id {
                    let now = engine::now();
                    tx.query("update proof_warm_copies set dropped_at=?, updated_at=? where id=?")
                        .bind(&now)
                        .bind(&now)
                        .bind(warm)
                        .statement()
                        .await?;
                }
                operation_answer(&mut tx, operation, id).await?
            }
            Ok(Cancellation::IdempotencyConflict) => refuse(
                "operation.idempotency_conflict",
                "This operation kind already has the Idempotency-Key with another target or input.",
            ),
            Ok(Cancellation::Busy { operation }) => busy(operation),
            Err(refusal) => refusal,
        };
        crate::credential_admission::task_deadline::commit(tx).await?;
        return Ok(answer);
    }
    let node = tx.query("select node_id from node_roles where role='swamp' and status in ('active','provisioning') limit 1")
        .scalar::<i64>().await?.ok_or_else(|| engine::fail("tasks.cancel.swamp_missing"))?;
    let answer = record_empty(
        &mut tx,
        group,
        &current,
        node,
        triggered_by,
        &replay,
        id,
        op_request_id,
    )
    .await?;
    crate::credential_admission::task_deadline::commit(tx).await?;
    Ok(answer)
}

async fn holder(tx: &mut AnyTransaction<'_>, group: i64) -> laravel::Result<Option<Answer>> {
    let owner = tx
        .query("select id from operations where lock_key=?")
        .bind(format!("task_group:{group}"))
        .scalar::<i64>()
        .await?;
    Ok(owner.map(|owner| busy(Some(owner))))
}

fn busy(operation: Option<i64>) -> Answer {
    error(
        StatusCode::CONFLICT,
        "operation.target_busy",
        "Another Operation owns this target.",
        operation.map_or_else(|| json!([]), |operation| json!({"operation_id":operation})),
    )
}

fn workspace_refused() -> Answer {
    refuse(
        "tasks.workspace_ownership_refused",
        "This cancel cannot end the group's workspace: a task copy ends with task:cancel, and task VM workspaces are removed.",
    )
}

pub(super) async fn extension_refusal() -> laravel::Result<Option<Answer>> {
    let enabled = gateway_db()?
        .query(
            "select 1 from settings where scope_type='gateway' and scope_id=0
         and key='extension.tasks.enabled' and not is_secret and value='1'",
        )
        .scalar::<i64>()
        .await?
        .is_some();
    Ok((!enabled).then(|| {
        (
            StatusCode::CONFLICT,
            json!({"status":409,"error":{"code":"extension.disabled",
            "message":"The tasks extension is disabled.","details":[]}}),
            Some("extension.disabled"),
        )
    }))
}

fn eligibility(row: &Group) -> Option<Answer> {
    ((row.status == "completed" && row.taskable.is_none())
        || (matches!(row.status.as_str(), "settling" | "waiting_for_review")
            && row
                .pr_url
                .as_deref()
                .is_some_and(|url| !url.is_empty() && url != "0")))
    .then(|| {
        refuse(
            "tasks.not_cancellable",
            "A completed group or a settling group with a PR cannot be cancelled.",
        )
    })
}

async fn existing_cancel(
    tx: &mut AnyTransaction<'_>,
    group: i64,
) -> laravel::Result<Option<Answer>> {
    let owner = tx.query(
        "select json_extract(result,'$.destroy_operation_id') from operations
         where kind in ('tasks.cancel','tasks.maintenance_finish') and target_type='task_group' and target_id=?
         and status not in ('succeeded','failed','cancelled','interrupted') order by id limit 1",
    ).bind(group).select_one_as::<(Option<i64>,)>().await?;
    Ok(owner.map(|(destroy,)| {
        error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Task cancellation already owns this group.",
            destroy.map_or_else(|| json!([]), |operation| json!({"operation_id":operation})),
        )
    }))
}

#[allow(clippy::too_many_arguments)]
async fn record_empty(
    tx: &mut AnyTransaction<'_>,
    group: i64,
    row: &Group,
    node: i64,
    caller: &str,
    replay: &Replay,
    request: &str,
    op_request_id: Option<&str>,
) -> laravel::Result<Answer> {
    let now = engine::now();
    let input = json!({"group_id":group,"project_id":row.project,"instance_id":null});
    let result = json!({"group_id":group,"instance_id":null,"released":true});
    let operation = tx.query(
        "insert into operations
            (operation_version,child_versions,kind,target_type,target_id,node_id,lock_key,input,state,status,
             sequence,attempts,triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
         values (1,'[]','tasks.cancel','task_group',?,?,?,?,'[]','queued',1,0,?,?,?,?,?,?) returning id",
    ).bind(group).bind(node).bind(format!("task_group:{group}")).bind(input.to_string())
        .bind(caller).bind(op_request_id).bind(&replay.key).bind(&replay.fingerprint).bind(&now).bind(&now)
        .insert_returning_id().await?.ok_or_else(|| engine::fail("tasks.cancel.operation_missing"))?;
    firewall_notices::operation(tx, operation, true, true).await?;
    let mut state = json!({"swamp_start":{"key":format!("operation:{operation}"),"workflow":"operation-task-cancel"}});
    if crate::broadcast_stage::enabled() {
        state["swamp_start"]["broadcast"] = json!("rust");
    }
    tx.query(
        "update operations set status='succeeded',sequence=2,result=?,state=?,started_at=?,finished_at=?,
         updated_at=?,lock_key=null where id=?",
    ).bind(result.to_string()).bind(state.to_string()).bind(&now).bind(&now).bind(&now).bind(operation)
        .statement().await?;
    firewall_notices::operation(tx, operation, false, true).await?;
    settle_group(tx, group, row.status != "cancelled", request, &now).await?;
    operation_answer(tx, operation, request).await
}

async fn settle_group(
    tx: &mut AnyTransaction<'_>,
    group: i64,
    status_changed: bool,
    request: &str,
    now: &str,
) -> laravel::Result<()> {
    let changed = tx.query(
        "update tasks set status='cancelled',taskable_type=null,taskable_id=null,settled_at=?,reserved_at=null,
         capacity_wait_reason=null,auto_queued_at=null,updated_at=?,
         ended_at=case when status='cancelled' then ended_at else coalesce(ended_at,?) end
         where id=?",
    ).bind(now).bind(now).bind(now).bind(group).statement().await?;
    if changed.rows_affected() != 1 {
        return Err(engine::fail("tasks.cancel.group_missing"));
    }
    if status_changed {
        super::task_subtask_cancel::reconcile_group_assistance(tx, group, request, now).await?;
        tx.query("update task_questions set status='superseded',answer='Task cancelled.',answered_at=?,updated_at=?
              where task_id=? and status in ('open','escalated')")
        .bind(now).bind(now).bind(group).statement().await?;
    }
    tx.query(
        "update tasks set status='cancelled',settled_at=?,updated_at=?
              where parent_id=? and status not in ('completed','failed','cancelled')",
    )
    .bind(now)
    .bind(now)
    .bind(group)
    .statement()
    .await?;
    stage_group(tx, group, false).await
}

pub(super) async fn replay_answer(
    tx: &mut AnyTransaction<'_>,
    replay: &Replay,
    request: &str,
) -> laravel::Result<Option<Answer>> {
    match crate::public_http::operation_replay(tx, KIND, &replay.key, &replay.fingerprint).await? {
        Ok(None) => Ok(None),
        Ok(Some(id)) => operation_answer(tx, id, request).await.map(Some),
        Err(mut answer) => {
            answer.1["error"]["details"] = json!([]);
            Ok(Some(answer))
        }
    }
}

async fn operation_answer(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    request: &str,
) -> laravel::Result<Answer> {
    let row = tx.query(
        "select id,kind,target_type,target_id,node_id,input,state,result,status,sequence,current_step,
         failed_step,error_code,attempts,triggered_by,cancel_requested_at,started_at,finished_at,created_at,
         null as caller_node_name from operations where id=?",
    ).bind(operation).select_one_as::<crate::operation_show::OperationRow>().await?
        .ok_or_else(|| engine::fail("tasks.cancel.operation_missing"))?;
    Ok((
        StatusCode::ACCEPTED,
        json!({"data":crate::operation_show::summary(&row),"meta":{"request_id":request}}),
        None,
    ))
}

fn refuse(code: &'static str, message: &str) -> Answer {
    error(StatusCode::CONFLICT, code, message, json!([]))
}

fn missing() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!([]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::config::database::{ConnectionConfig, Database};
    use laravel::db::DatabaseManager;
    use laravel::db::sqlx::sqlite::SqliteConnectOptions;

    #[tokio::test]
    async fn cancellation_without_a_copy_settles_and_replays_the_same_operation() {
        let directory = tempfile::tempdir().unwrap();
        let db = DatabaseManager::new(&Database::default(), directory.path())
            .connect(ConnectionConfig::sqlite(
                SqliteConnectOptions::new()
                    .filename(directory.path().join("gateway.sqlite"))
                    .create_if_missing(true),
            ))
            .unwrap();
        let mut tx = db.begin().await.unwrap();
        for sql in [
            "create table tasks (id integer primary key, project_id integer, parent_id integer,
             taskable_id integer, taskable_type text, status text, pr_url text, settled_at text,
             reserved_at text, capacity_wait_reason text, auto_queued_at text, updated_at text,
             ended_at text, assistance_requested integer default 0, assistance_kind text,
             assistance_question text, assistance_reason text, lines_added integer, lines_deleted integer,
             line_diff integer)",
            "create table task_questions (task_id integer, status text, answer text,
             answered_at text, updated_at text)",
            "create table operations (id integer primary key, operation_version integer, child_versions text,
             kind text, target_type text, target_id integer, node_id integer, lock_key text unique,
             input text, state text, status text, sequence integer, attempts integer, triggered_by text,
             request_id text, idempotency_key text, idempotency_fingerprint text, created_at text,
             updated_at text, result text, started_at text, finished_at text, current_step text,
             failed_step text, error_code text, cancel_requested_at text)",
            "create table operation_idempotency_aliases (kind text, key text, operation_id integer, fingerprint text)",
            "create table rust_firewall_notices (type text, fleet integer, notice text)",
            "create table rust_broadcast_outbox (event text, channel text, snapshot text)",
            "insert into tasks (id, project_id, parent_id, status)
             values (10,2,null,'todo'),(11,null,10,'running'),(12,null,10,'completed')",
            "insert into task_questions (task_id,status) values (10,'open')",
        ] {
            tx.query(sql).statement().await.unwrap();
        }
        let row = group_row(&mut tx, 10).await.unwrap().unwrap();
        let replay = Replay {
            key: "cancel-10".to_owned(),
            fingerprint: "original".to_owned(),
        };
        let (status, body, _) = record_empty(
            &mut tx,
            10,
            &row,
            3,
            "gateway",
            &replay,
            "first",
            Some("first"),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(
            body["data"]["input"],
            json!({"group_id":10,"project_id":2,"instance_id":null})
        );
        assert_eq!(
            body["data"]["result"],
            json!({"group_id":10,"instance_id":null,"released":true})
        );
        assert_eq!(body["data"]["status"], "succeeded");
        assert_eq!(body["data"]["steps"], json!([]));
        assert_eq!(body["data"]["poll_after_seconds"], serde_json::Value::Null);
        let (_, second, _) = replay_answer(&mut tx, &replay, "second")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(body["data"], second["data"]);
        assert_eq!(second["meta"]["request_id"], "second");
        let conflict = Replay {
            fingerprint: "different".to_owned(),
            ..replay
        };
        assert_eq!(
            replay_answer(&mut tx, &conflict, "third")
                .await
                .unwrap()
                .unwrap()
                .1["error"]["code"],
            "operation.idempotency_conflict",
        );
        let tasks = tx
            .query("select id,status from tasks order by id")
            .select_as::<(i64, String)>()
            .await
            .unwrap();
        assert_eq!(
            tasks,
            vec![
                (10, "cancelled".to_owned()),
                (11, "cancelled".to_owned()),
                (12, "completed".to_owned())
            ]
        );
        assert_eq!(
            tx.query("select status from task_questions")
                .scalar::<String>()
                .await
                .unwrap()
                .as_deref(),
            Some("superseded")
        );
        assert_eq!(
            tx.query("select count(*) from operations")
                .scalar::<i64>()
                .await
                .unwrap(),
            Some(1)
        );
    }
}
