use laravel::{
    axum::{
        http::{StatusCode, header},
        response::{IntoResponse, Response},
    },
    db::AnyTransaction,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::activity_http::{self, Answer, NodeRow, error, gateway_db};

use super::{instance_admission::stage_group, task_operation_stop};

#[derive(laravel::db::FromRow)]
struct Candidate {
    status: String,
    group_status: String,
    instance: Option<i64>,
}

async fn candidate(
    store: &mut AnyTransaction<'_>,
    group: i64,
    task: i64,
) -> laravel::Result<Option<Candidate>> {
    store
        .query(
            "select child.status, parent.status as group_status, parent.taskable_id as instance
             from tasks child join tasks parent on parent.id=child.parent_id
             where child.id=? and child.type is not 'work' and parent.id=? and parent.parent_id is null",
        )
        .bind(task)
        .bind(group)
        .select_one_as()
        .await
}

fn ended(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled")
}

fn missing() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!([]),
    )
}

fn not_running(message: &str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "tasks.subtask_not_running",
        message,
        json!([]),
    )
}

pub(crate) async fn admit(
    caller: i64,
    group: i64,
    task: i64,
    id: &str,
) -> laravel::Result<Response> {
    let reply = |(status, body, _): Answer| activity_http::respond(status, id, body);
    let store = gateway_db()?;
    let Some(caller) = store
        .query("select id,name from nodes where id=? and status='active'")
        .bind(caller)
        .select_one_as::<NodeRow>()
        .await?
    else {
        return Ok(reply(error(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "The caller is not an active WireGuard peer.",
            json!([]),
        )));
    };
    let mut snapshot = store.begin().await?;
    if candidate(&mut snapshot, group, task).await?.is_none() {
        return Ok(reply(missing()));
    }
    snapshot.commit().await?;
    if let Some(answer) = activity_http::gateway_access(&caller).await? {
        return Ok(reply(answer));
    }
    let enabled = store
        .query(
            "select 1 from settings where scope_type='gateway' and scope_id=0
         and key='extension.tasks.enabled' and not is_secret and value='1'",
        )
        .scalar::<i64>()
        .await?
        .is_some();
    if !enabled {
        return Ok(reply(error(
            StatusCode::CONFLICT,
            "extension.disabled",
            "The tasks extension is disabled.",
            json!([]),
        )));
    }
    if let Some(refusal) = task_operation_stop::stop_open(group, Some(task)).await? {
        return Ok(reply(refusal));
    }
    let mut snapshot = store.begin().await?;
    let Some(before) = candidate(&mut snapshot, group, task).await? else {
        return Ok(reply(missing()));
    };
    snapshot.commit().await?;
    if ended(&before.group_status)
        || !matches!(before.status.as_str(), "todo" | "running" | "reviewing")
    {
        return Ok(reply(not_running(
            "Only a todo, running, or reviewing subtask in an open group can be cancelled.",
        )));
    }

    let mut tx = store.begin().await?;
    tx.query("update tasks set id=id where 0")
        .statement()
        .await?;
    let Some(current) = candidate(&mut tx, group, task).await? else {
        return Ok(reply(missing()));
    };
    if current.status != before.status
        || current.instance != before.instance
        || ended(&current.group_status)
    {
        return Ok(reply(not_running(
            "The subtask or group changed while Orbit stopped it, so its new state stands.",
        )));
    }

    let data = record(&mut tx, group, task, id, &crate::engine::now()).await?;
    let body = crate::php_json::encode_ordered(&Envelope {
        data,
        meta: Meta { request_id: id },
    })?;
    crate::credential_admission::task_deadline::commit(tx).await?;
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE.as_str(), "application/json"),
            ("x-orbit-request-id", id),
        ],
        body,
    )
        .into_response())
}

#[derive(Serialize)]
struct Envelope<'a> {
    data: TaskData,
    meta: Meta<'a>,
}

#[derive(Serialize)]
struct Meta<'a> {
    request_id: &'a str,
}

async fn record(
    tx: &mut AnyTransaction<'_>,
    group: i64,
    task: i64,
    id: &str,
    now: &str,
) -> laravel::Result<TaskData> {
    resolve_assistance(tx, group, task, id, now).await?;
    tx.query(
        "update task_checks set status='cancelled',finished_at=?,updated_at=?
         where task_id=? and status='running'",
    )
    .bind(now)
    .bind(now)
    .bind(task)
    .statement()
    .await?;
    tx.query(
        "update tasks set status='cancelled',completion_summary='Cancelled by operator.',
         settled_at=coalesce(settled_at,?),updated_at=? where id=?",
    )
    .bind(now)
    .bind(now)
    .bind(task)
    .statement()
    .await?;
    tx.query(
        "update task_questions set status='superseded',answer='Subtask cancelled.',
         answered_at=?,updated_at=? where subtask_id=? and status in ('open','escalated')",
    )
    .bind(now)
    .bind(now)
    .bind(task)
    .statement()
    .await?;
    stage_group(tx, group, false).await?;
    TaskData::read(tx, task).await
}

#[derive(Default, Eq, PartialEq, laravel::db::FromRow)]
pub(super) struct Assistance {
    pub(super) requested: bool,
    pub(super) kind: Option<String>,
    pub(super) question: Option<String>,
    pub(super) reason: Option<String>,
}

async fn resolve_assistance(
    tx: &mut AnyTransaction<'_>,
    group: i64,
    task: i64,
    request_id: &str,
    now: &str,
) -> laravel::Result<()> {
    let select = "select assistance_requested as requested, assistance_kind as kind,
                  assistance_question as question, assistance_reason as reason from tasks";
    let query = laravel::db::sqlx::AssertSqlSafe(format!("{select} where id=?"));
    let child = tx
        .query(query)
        .bind(task)
        .select_one_as::<Assistance>()
        .await?
        .ok_or_else(|| crate::engine::fail("tasks.subtask_missing"))?;
    let clear = Assistance::default();
    if child != clear {
        apply_assistance(tx, task, group, &child, &clear, request_id, now).await?;
    }
    if child.requested {
        let query = laravel::db::sqlx::AssertSqlSafe(format!("{select} where id=?"));
        let parent = tx
            .query(query)
            .bind(group)
            .select_one_as::<Assistance>()
            .await?;
        if parent.as_ref() == Some(&child) {
            let query = laravel::db::sqlx::AssertSqlSafe(format!(
                "{select} where parent_id=? and assistance_requested order by position,id limit 1"
            ));
            let mut next = tx
                .query(query)
                .bind(group)
                .select_one_as::<Assistance>()
                .await?
                .unwrap_or_default();
            if next.kind.as_deref() != Some("direction") {
                next.question = None;
            }
            if next != child && next.kind.as_deref() != Some("observation") {
                apply_assistance(tx, group, group, &child, &next, request_id, now).await?;
            }
        }
    }
    Ok(())
}

pub(super) async fn reconcile_group_assistance(
    tx: &mut AnyTransaction<'_>,
    group: i64,
    request_id: &str,
    now: &str,
) -> laravel::Result<()> {
    let Some(previous) = tx
        .query(
            "select assistance_requested as requested, assistance_kind as kind,
         assistance_question as question, assistance_reason as reason from tasks where id=?",
        )
        .bind(group)
        .select_one_as::<Assistance>()
        .await?
    else {
        return Err(crate::engine::fail("tasks.cancel.group_missing"));
    };
    let next = if previous.kind.as_deref() == Some("removal_failure") {
        Assistance {
            requested: true,
            kind: previous.kind.clone(),
            question: None,
            reason: previous.reason.clone(),
        }
    } else {
        Assistance {
            reason: previous.reason.clone(),
            ..Assistance::default()
        }
    };
    if previous != next {
        apply_assistance(tx, group, group, &previous, &next, request_id, now).await?;
    }
    Ok(())
}

pub(super) async fn apply_assistance(
    tx: &mut AnyTransaction<'_>,
    task: i64,
    group: i64,
    previous: &Assistance,
    next: &Assistance,
    request_id: &str,
    now: &str,
) -> laravel::Result<()> {
    tx.query(
        "update tasks set assistance_requested=?,assistance_kind=?,assistance_question=?,
         assistance_reason=?,updated_at=?,
         capacity_wait_reason=case when parent_id is null and ? then null else capacity_wait_reason end,
         auto_queued_at=case when parent_id is not null then auto_queued_at
             when ? then null when status='todo' and mode='automatic' and taskable_id is null
             then strftime('%Y-%m-%d %H:%M:%f','now') || '000' else auto_queued_at end
         where id=?",
    )
    .bind(next.requested)
    .bind(&next.kind)
    .bind(&next.question)
    .bind(&next.reason)
    .bind(now)
    .bind(next.requested)
    .bind(next.requested)
    .bind(task)
    .statement()
    .await?;
    if previous.requested || next.requested {
        let description = if !previous.requested {
            "assistance requested"
        } else if next.requested {
            "assistance changed"
        } else {
            "assistance cleared"
        };
        let properties = json!({
            "task_group_id":group, "kind":next.kind,
            "question":next.question.as_deref().map(crate::sanitizer::redact_text),
            "reason":next.reason.as_deref().map(crate::sanitizer::redact_text),
        });
        tx.query(
            r"insert into activity_log
            (log_name,description,subject_type,subject_id,properties,request_id,command,status,created_at,updated_at)
            values ('tasks',?,'App\Models\Task',?,?,?,'task:assistance','completed',?,?)",
        )
        .bind(description)
        .bind(task)
        .bind(crate::php_json::encode(&properties))
        .bind(request_id)
        .bind(now)
        .bind(now)
        .statement()
        .await?;
    }
    Ok(())
}

#[derive(Serialize, laravel::db::FromRow)]
pub(super) struct TaskData {
    id: i64,
    parent_id: i64,
    position: i64,
    title: String,
    brief: String,
    #[serde(serialize_with = "serialize_deliverables")]
    deliverables: Option<String>,
    pub(super) status: String,
    implementer_agent_thread_id: Option<i64>,
    tokens: Option<i64>,
    line_diff: Option<i64>,
    lines_added: Option<i64>,
    lines_deleted: Option<i64>,
    duration_ms: Option<i64>,
    questions: i64,
    escalations: i64,
    r#type: String,
    completion_summary: Option<String>,
    #[db(json)]
    check: Option<CheckData>,
    assistance_requested: bool,
    assistance_kind: Option<String>,
    assistance_question: Option<String>,
    assistance_reason: Option<String>,
    fixup_problem: Option<String>,
}

impl TaskData {
    pub(super) async fn read(tx: &mut AnyTransaction<'_>, task: i64) -> laravel::Result<Self> {
        tx.query(
            "select id,parent_id,position,title,brief,deliverables,status,implementer_agent_thread_id,
             tokens,line_diff,lines_added,lines_deleted,duration_ms,coalesce(questions,0) as questions,
             coalesce(escalations,0) as escalations,coalesce(type,'implementation') as type,completion_summary,assistance_requested,
             assistance_kind,assistance_question,assistance_reason,fixup_problem,
             (select json_object('id',id,'kind',kind,'status',status,
                'started_at',strftime('%Y-%m-%dT%H:%M:%S+00:00',started_at),
                'finished_at',strftime('%Y-%m-%dT%H:%M:%S+00:00',finished_at),
                'exit_code',exit_code,'changed_paths',changed_paths,'failed_step',failed_step,
                'output',output,'commit_sha',commit_sha)
              from task_checks where task_id=tasks.id order by id desc limit 1) as 'check'
             from tasks where id=?",
        ).bind(task).select_one_as().await?
            .ok_or_else(|| crate::engine::fail("tasks.subtask_missing"))
    }
}

#[derive(Deserialize, Serialize)]
struct CheckData {
    id: i64,
    kind: String,
    status: String,
    started_at: String,
    finished_at: Option<String>,
    exit_code: Option<i64>,
    #[serde(serialize_with = "serialize_list")]
    changed_paths: Option<String>,
    failed_step: Option<String>,
    output: Option<String>,
    commit_sha: Option<String>,
}

fn serialize_list<S: serde::Serializer>(
    stored: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    list(stored).serialize(serializer)
}

fn list(stored: &Option<String>) -> Vec<Value> {
    stored
        .as_deref()
        .and_then(|value| serde_json::from_str(value).ok())
        .unwrap_or_default()
}

fn serialize_deliverables<S: serde::Serializer>(
    stored: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let items = list(stored);
    let normalized = items
        .iter()
        .filter(|value| value.is_object() || value.is_array())
        .map(Deliverable)
        .collect::<Vec<_>>();
    normalized.serialize(serializer)
}

struct Deliverable<'a>(&'a Value);

impl Serialize for Deliverable<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let text = |key, default| self.0[key].as_str().unwrap_or(default);
        let kind = match text("type", "review") {
            "file" => "file",
            "command" => "command",
            _ => "review",
        };
        let mut entry = serializer.serialize_map(None)?;
        entry.serialize_entry("id", text("id", ""))?;
        entry.serialize_entry("type", kind)?;
        entry.serialize_entry("description", text("description", ""))?;
        match kind {
            "file" => {
                entry.serialize_entry("path", text("path", ""))?;
                entry.serialize_entry("change", text("change", "any"))?;
            }
            "command" => {
                entry.serialize_entry("command", text("command", ""))?;
                entry.serialize_entry("directory", text("directory", "."))?;
                if let Some(flag) = self.0.get("fails_on_base") {
                    entry.serialize_entry("fails_on_base", &(flag == true))?;
                }
                if let Some(paths) = self.0.get("paths") {
                    let paths = paths
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>();
                    entry.serialize_entry("paths", &paths)?;
                }
            }
            _ => {}
        }
        entry.end()
    }
}

#[cfg(test)]
mod tests {
    use laravel::config::database::{ConnectionConfig, Database};
    use laravel::db::DatabaseManager;
    use laravel::db::sqlx::sqlite::SqliteConnectOptions;

    use super::*;

    #[tokio::test]
    async fn cancellation_returns_the_latest_check_and_transfers_shared_assistance() {
        let directory = tempfile::tempdir().unwrap();
        let db = DatabaseManager::new(&Database::default(), directory.path())
            .connect(ConnectionConfig::sqlite(
                SqliteConnectOptions::new()
                    .filename(directory.path().join("gateway.sqlite"))
                    .create_if_missing(true),
            ))
            .unwrap();
        let mut tx = db.begin().await.unwrap();

        tx.query(
            "create table tasks (
                id integer primary key, parent_id integer, position integer, title text, brief text,
                deliverables text, status text, implementer_agent_thread_id integer, tokens integer,
                line_diff integer, lines_added integer, lines_deleted integer, duration_ms integer,
                questions integer, escalations integer, type text, completion_summary text,
                assistance_requested integer not null default 0, assistance_kind text,
                assistance_question text, assistance_reason text, fixup_problem text,
                taskable_id integer, settled_at text, updated_at text, mode text,
                capacity_wait_reason text, auto_queued_at text)",
        )
        .statement()
        .await
        .unwrap();
        tx.query(
            "create table task_checks (
                id integer primary key, task_id integer, kind text, status text, started_at text,
                finished_at text, updated_at text, exit_code integer, changed_paths text,
                failed_step text, output text, commit_sha text)",
        )
        .statement()
        .await
        .unwrap();
        tx.query(
            "create table task_questions (subtask_id integer, status text, answer text,
                answered_at text, updated_at text)",
        )
        .statement()
        .await
        .unwrap();
        tx.query(
            "create table activity_log (log_name text, description text, subject_type text,
                subject_id integer,properties text,request_id text,command text,status text,
                created_at text, updated_at text)",
        )
        .statement()
        .await
        .unwrap();
        tx.query("create table rust_broadcast_outbox (event text,channel text,snapshot text)")
            .statement()
            .await
            .unwrap();

        tx.query(
            "insert into tasks
                (id,parent_id,position,status,title,brief,assistance_requested,assistance_kind,
                 assistance_question,assistance_reason,deliverables)
             values (1,null,null,'running','Group','',1,'direction','Choose?','first',null),
                    (2,1,1,'running','Original','',1,'direction','Choose?','first',?),
                    (3,1,2,'todo','Sibling','',1,'failure',null,'next',null)",
        )
        .bind(r#"[{"type":"command","command":"php -l example.php","paths":["example.php",1]}]"#)
        .statement()
        .await
        .unwrap();
        tx.query(
            "insert into task_checks (id,task_id,kind,status,started_at,changed_paths)
             values (1,2,'handoff','running','2027-01-03 02:05:06','[\"example.php\"]')",
        )
        .statement()
        .await
        .unwrap();
        tx.query("insert into task_questions (subtask_id,status) values (2,'open'),(3,'open')")
            .statement()
            .await
            .unwrap();

        let data = record(&mut tx, 1, 2, "request", "2027-01-03 02:07:08")
            .await
            .unwrap();
        let body = crate::php_json::encode_ordered(&Envelope {
            data,
            meta: Meta {
                request_id: "request",
            },
        })
        .unwrap();
        // Captured with Laravel's TaskData::fromModel and response()->json().
        assert_eq!(
            body,
            concat!(
                r#"{"data":{"id":2,"parent_id":1,"position":1,"title":"Original","brief":"","deliverables":"#,
                r#"[{"id":"","type":"command","description":"","command":"php -l example.php","directory":".","paths":["example.php"]}],"#,
                r#""status":"cancelled","implementer_agent_thread_id":null,"tokens":null,"line_diff":null,"lines_added":null,"lines_deleted":null,"#,
                r#""duration_ms":null,"questions":0,"escalations":0,"type":"implementation","completion_summary":"Cancelled by operator.","#,
                r#""check":{"id":1,"kind":"handoff","status":"cancelled","started_at":"2027-01-03T02:05:06+00:00","finished_at":"2027-01-03T02:07:08+00:00","#,
                r#""exit_code":null,"changed_paths":["example.php"],"failed_step":null,"output":null,"commit_sha":null},"#,
                r#""assistance_requested":false,"assistance_kind":null,"assistance_question":null,"assistance_reason":null,"fixup_problem":null},"meta":{"request_id":"request"}}"#,
            )
        );
        assert_eq!(
            tx.query("select assistance_reason from tasks where id=1")
                .scalar::<String>()
                .await
                .unwrap()
                .as_deref(),
            Some("next"),
        );
        assert_eq!(
            tx.query("select subtask_id,status from task_questions order by subtask_id")
                .select_as::<(i64, String)>()
                .await
                .unwrap(),
            vec![(2, "superseded".to_owned()), (3, "open".to_owned())],
        );
        assert_eq!(
            tx.query("select description from activity_log where request_id='request' order by subject_id")
                .select_as::<(String,)>().await.unwrap(),
            vec![("assistance changed".to_owned(),),("assistance cleared".to_owned(),)],
        );
    }
}
