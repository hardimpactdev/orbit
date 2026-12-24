//! `task:archive` deletes every temporary export of a task in one transaction, keeps its durable evidence, repeats
//! without change, refuses tasks that have not ended, and the database refuses exports once a task is archived. It
//! has the Gateway purge the annotations of the task and its subtasks in the same transaction and drains the purged
//! screenshot files only after the commit.

use chrono::Utc;
use laravel::Application;

use std::sync::atomic::Ordering;

use orbit_extension::Refusal;

use super::history::{Capture, Export, store_child_export, store_export};
use super::{Archived, archive_in_transaction};
use crate::store::sql;
use crate::tasks;
use crate::workflow::wake_tests::{Fake, fake};

const EXPORT: Export<'static> = Export {
    messages: r#"[{"itemId":"saved"}]"#,
    tool_activity: "[redacted tool calls]",
    capture: Capture::COMPLETE,
};

/// The test database with the [`Fake`] Host, which records each annotation purge and drain.
fn app() -> Application {
    crate::workflow::wake_tests::app()
}

async fn run(statement: &'static str) {
    sql(statement).unwrap().statement().await.unwrap();
}

async fn count(statement: &'static str, id: i64) -> i64 {
    sql(statement)
        .unwrap()
        .bind(id)
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

async fn text(statement: &'static str, id: i64) -> Option<String> {
    sql(statement)
        .unwrap()
        .bind(id)
        .scalar::<Option<String>>()
        .await
        .unwrap()
        .flatten()
}

/// The exports of task `id`'s conversations, parent and child threads together.
async fn exports(id: i64) -> i64 {
    count(
        "SELECT (SELECT count(*) FROM task_conversation_exports e
                 JOIN task_agent_conversations c ON c.id = e.conversation_id
                 JOIN task_agents a ON a.id = c.agent_id WHERE a.task_id = ?1)
              + (SELECT count(*) FROM task_conversation_child_exports e
                 JOIN task_agent_conversations c ON c.id = e.conversation_id
                 JOIN task_agents a ON a.id = c.agent_id WHERE a.task_id = ?1)",
        id,
    )
    .await
}

/// Task 10 (`completed`) with subtask 11: an implementer of the subtask with a first attempt and a correction
/// attempt (conversations 100, 101; 101 with a child thread), a reviewer of the task (conversation 102), a check, a
/// delivery receipt and a pull request. Task 20 (`cancelled`) has conversation 200 with an export of its own.
async fn fixture() {
    run("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')").await;
    run("INSERT INTO tasks (id, project_id, number, parent_id, position, title, brief, status, created_at, updated_at, ended_at)
         VALUES (10, 1, 10, NULL, NULL, 't', 'b', 'completed', '2026-12-18 09:00:00+00:00', '2026-12-18 10:00:00+00:00', '2026-12-18 09:30:00+00:00'),
                (11, 1, NULL, 10, 1, 's', 'b', 'done', '2026-12-18 09:00:00+00:00', '2026-12-18 09:00:00+00:00', NULL),
                (20, 1, 20, NULL, NULL, 'u', 'b', 'cancelled', '2026-12-18 09:00:00+00:00', '2026-12-18 09:00:00+00:00', '2026-12-18 09:30:00+00:00'),
                (30, 1, 30, NULL, NULL, 'v', 'b', 'running', '2026-12-18 09:00:00+00:00', '2026-12-18 09:00:00+00:00', NULL)")
    .await;
    run("INSERT INTO task_agents (id, task_id, scope_id, role, scope, provider, model, effort, state, created_at)
         VALUES (1, 10, 11, 'implementer', 'subtask', 'codex', 'm', 'high', 'done', 't0'),
                (2, 10, 10, 'reviewer', 'task', 'claude', 'm', 'high', 'done', 't0'),
                (3, 20, 20, 'implementer', 'task', 'codex', 'm', 'high', 'done', 't0'),
                (4, 30, 30, 'implementer', 'task', 'codex', 'm', 'high', 'running', 't0')")
    .await;
    run("INSERT INTO task_agent_conversations
            (id, agent_id, environment_id, conversation_id, provider, model, usage, line_diff)
         VALUES (100, 1, 'env', 'first', 'codex', 'm', '{\"u\":1}', '{\"d\":1}'),
                (101, 1, 'env', 'second', 'codex', 'm', '{\"u\":2}', '{\"d\":2}'),
                (102, 2, 'env', 'review', 'claude', 'm', '{\"u\":3}', NULL),
                (200, 3, 'env', 'other', 'codex', 'm', NULL, NULL),
                (300, 4, 'env', 'live', 'codex', 'm', NULL, NULL)")
    .await;
    run("INSERT INTO task_checks (task_id, work_id, handoff_id, operation_id, kind, commit_sha, status, safe_summary, created_at)
         VALUES (10, 11, 1, 'op-1', 'delivery', 'abc', 'passed', 'ok', 't0')")
    .await;
    run("INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
         VALUES (10, 11, 1, 'run-1', 'delivery', 'abc', '{\"findings\":[]}', 't0')")
    .await;
    run("INSERT INTO task_publications (task_id, pull_request) VALUES (10, '{\"number\":7}')")
        .await;
    for conversation in [100, 101, 102, 200, 300] {
        store_export(conversation, EXPORT).await.unwrap();
    }
    store_child_export(101, "env", "child-1", EXPORT)
        .await
        .unwrap();
    store_child_export(101, "env", "child-2", EXPORT)
        .await
        .unwrap();
}

async fn archive(id: i64) -> orbit_extension::HostResult<Archived> {
    let host = fake("awake").await;
    tasks::transaction(archive_in_transaction(&*host, id, Utc::now())).await
}

/// The Task IDs of each annotation purge the Host was asked for, in order.
async fn purges() -> Vec<Vec<i64>> {
    fake("awake")
        .await
        .annotation_purges
        .lock()
        .unwrap()
        .clone()
}

async fn drains() -> usize {
    fake("awake").await.annotation_drains.load(Ordering::SeqCst)
}

/// One export per conversation, a disjoint snapshot cannot erase it; an incomplete one gives way to a complete one in place;
/// child threads apart; a deleted conversation takes its exports with it; content never sits in
/// `task_agent_conversations`.
#[laravel::test(app = app)]
async fn task_history_storage_keeps_one_export_per_conversation_apart_from_metadata(
    _app: Application,
) {
    fixture().await;
    assert_eq!(exports(10).await, 5);
    let newer = Export {
        messages: r#"[{"itemId":"newer"}]"#,
        tool_activity: "[]",
        capture: Capture::COMPLETE,
    };
    assert!(
        !store_export(100, newer).await.unwrap(),
        "a complete export is kept"
    );
    assert_eq!(exports(10).await, 5);
    let messages = async || {
        text(
            "SELECT messages FROM task_conversation_exports WHERE conversation_id = ?1",
            100,
        )
        .await
    };
    assert_eq!(messages().await.as_deref(), Some(r#"[{"itemId":"saved"}]"#));
    run("UPDATE task_conversation_exports SET status = 'incomplete', reason = 'r' WHERE conversation_id = 100").await;
    let fuller = Export {
        messages: r#"[{"itemId":"saved"},{"itemId":"newer"}]"#,
        ..newer
    };
    assert!(store_export(100, fuller).await.unwrap());
    assert_eq!(exports(10).await, 5);
    assert_eq!(messages().await.as_deref(), Some(fuller.messages));
    run("DELETE FROM task_agent_conversations WHERE id = 101").await;
    assert_eq!(exports(10).await, 2);
}

/// Once a task is archived the database itself refuses every export write, parent or child, insert or update.
#[laravel::test(app = app)]
async fn task_history_storage_refuses_exports_once_archived(_app: Application) {
    fixture().await;
    run("UPDATE tasks SET archived_at = 't2' WHERE id = 20").await;
    let refused = store_export(200, EXPORT).await.unwrap_err();
    assert_eq!(refused.code, "tasks.archived");
    let refused = store_child_export(200, "env", "child", EXPORT)
        .await
        .unwrap_err();
    assert_eq!(refused.code, "tasks.archived");
    let update =
        sql("UPDATE task_conversation_exports SET messages = 'x' WHERE conversation_id = 200")
            .unwrap()
            .statement()
            .await;
    assert!(update.is_err(), "the update guard refuses");
    // Other tasks still take exports.
    store_export(100, EXPORT).await.unwrap();
}

/// Archiving deletes every agent's, subtask's, attempt's and child thread's export, and nothing durable.
#[laravel::test(app = app)]
async fn task_archive_purges_every_attempt_and_child_thread_and_keeps_evidence(_app: Application) {
    fixture().await;
    assert_eq!(archive(10).await.unwrap(), Archived::Now);
    assert_eq!(exports(10).await, 0);
    assert_eq!(exports(20).await, 1, "another task's history stays");
    assert_eq!(
        purges().await,
        vec![vec![10, 11]],
        "the Gateway purges the annotations of the task and its subtask"
    );
    let row = tasks::find(10).await.unwrap();
    assert!(row.archived_at.is_some());
    assert_eq!(row.status, "completed");
    assert_eq!(
        count(
            "SELECT count(*) FROM task_agent_conversations c JOIN task_agents a ON a.id = c.agent_id
             WHERE a.task_id = ?1 AND c.usage IS NOT NULL",
            10
        )
        .await,
        3
    );
    assert_eq!(
        text(
            "SELECT line_diff FROM task_agent_conversations WHERE id = ?1",
            101
        )
        .await
        .as_deref(),
        Some("{\"d\":2}")
    );
    for durable in [
        "SELECT count(*) FROM task_checks WHERE task_id = ?1 AND commit_sha = 'abc'",
        "SELECT count(*) FROM task_handoffs WHERE task_id = ?1 AND commit_sha = 'abc'",
        "SELECT count(*) FROM task_publications WHERE task_id = ?1",
        "SELECT count(*) FROM tasks WHERE parent_id = ?1",
    ] {
        assert_eq!(count(durable, 10).await, 1, "{durable}");
    }
}

/// Repeating `task:archive` returns the first result: `archived_at` keeps its value.
#[laravel::test(app = app)]
async fn task_archive_repeats_without_change(_app: Application) {
    fixture().await;
    assert_eq!(archive(20).await.unwrap(), Archived::Now);
    let first = tasks::find(20).await.unwrap();
    assert_eq!(archive(20).await.unwrap(), Archived::Already);
    let again = tasks::find(20).await.unwrap();
    assert_eq!(again.archived_at, first.archived_at);
    assert_eq!(again.updated_at, first.updated_at);
    // The Gateway's purge repeats without change, so a repeat asks for it again.
    assert_eq!(purges().await, vec![vec![20], vec![20]]);
}

/// A task that has not ended and a subtask are refused, and nothing changes.
#[laravel::test(app = app)]
async fn task_archive_refuses_active_tasks_and_subtasks(_app: Application) {
    fixture().await;
    assert_eq!(archive(30).await.unwrap_err().code, "tasks.not_archivable");
    assert_eq!(
        archive(11).await.unwrap_err().code,
        "tasks.subtask_lifecycle"
    );
    assert_eq!(archive(99).await.unwrap_err().code, "not_found");
    assert!(tasks::find(30).await.unwrap().archived_at.is_none());
    assert_eq!(exports(30).await, 1);
    assert_eq!(exports(10).await, 5);
    assert!(
        purges().await.is_empty(),
        "a refused archive purges nothing"
    );
}

/// A Gateway that refuses the annotation purge rolls back the whole archive: the task is not archived and its history
/// stays whole.
#[laravel::test(app = app)]
async fn task_archive_rolls_back_when_the_annotation_purge_fails(_app: Application) {
    fixture().await;
    let host = fake("awake").await;
    *host.annotation_purge_refusal.lock().unwrap() =
        Some(Refusal::new(503, "database.unavailable", "down"));
    assert_eq!(archive(10).await.unwrap_err().code, "database.unavailable");
    assert!(tasks::find(10).await.unwrap().archived_at.is_none());
    assert_eq!(exports(10).await, 5);
    *host.annotation_purge_refusal.lock().unwrap() = None;
    assert_eq!(archive(10).await.unwrap(), Archived::Now);
    assert_eq!(purges().await, vec![vec![10, 11]]);
}

/// `task:archive` drains the purged screenshot files once its transaction commits, never inside it. A drain that fails
/// leaves the files queued in the Gateway for its next drain and startup, so the archive still succeeds. A refused
/// archive drains nothing.
#[laravel::test(app = app)]
async fn task_archive_drains_the_annotation_purge_after_the_commit(_app: Application) {
    fixture().await;
    let host: std::sync::Arc<Fake> = fake("awake").await;
    super::archive(&*host, 10).await.unwrap();
    assert!(tasks::find(10).await.unwrap().archived_at.is_some());
    assert_eq!(purges().await, vec![vec![10, 11]]);
    assert_eq!(drains().await, 1);

    *host.annotation_drain_refusal.lock().unwrap() =
        Some(Refusal::new(503, "database.unavailable", "down"));
    super::archive(&*host, 20).await.unwrap();
    assert!(tasks::find(20).await.unwrap().archived_at.is_some());
    assert_eq!(drains().await, 2);

    assert_eq!(
        super::archive(&*host, 30).await.unwrap_err().code,
        "tasks.not_archivable"
    );
    assert_eq!(drains().await, 2, "a refused archive drains nothing");
}

/// A purge that fails part-way rolls back the whole archive: the task is not archived and its history stays whole.
#[laravel::test(app = app)]
async fn task_archive_rolls_back_when_the_purge_fails(_app: Application) {
    fixture().await;
    // The child threads go first; the parent exports then fail.
    run(
        "CREATE TEMP TRIGGER injected BEFORE DELETE ON task_conversation_exports
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .await;
    assert!(archive(10).await.is_err());
    assert!(tasks::find(10).await.unwrap().archived_at.is_none());
    assert_eq!(exports(10).await, 5);
    run("DROP TRIGGER injected").await;
    assert_eq!(archive(10).await.unwrap(), Archived::Now);
    assert_eq!(exports(10).await, 0);
}

/// An export racing the archive either lands first and is purged, or is refused: none survives the archive.
#[laravel::test(app = app)]
async fn task_archive_races_a_late_export(_app: Application) {
    fixture().await;
    let (archived, exported) =
        tokio::join!(archive(20), store_child_export(200, "env", "late", EXPORT));
    assert_eq!(archived.unwrap(), Archived::Now);
    if let Err(refused) = exported {
        assert_eq!(refused.code, "tasks.archived");
    }
    assert_eq!(exports(20).await, 0);
    // After the archive, every export is refused.
    assert_eq!(
        store_export(200, EXPORT).await.unwrap_err().code,
        "tasks.archived"
    );
    assert_eq!(exports(20).await, 0);
}

/// Each export keeps its capture metadata: the envelope version, `complete` or `incomplete` with the reason and the
/// omitted items, replaced with the export. An incomplete capture without a reason, an unknown status or a non-JSON
/// omission is refused.
#[laravel::test(app = app)]
async fn task_history_storage_keeps_the_capture_metadata(_app: Application) {
    use orbit_proto::rpc::TaskHistoryStatus;
    fixture().await;
    let metadata = async |table: &'static str| -> (i64, String, Option<String>, Option<String>) {
        let statement = match table {
            "parent" => {
                "SELECT envelope_version, status, reason, omitted FROM task_conversation_exports
                 WHERE conversation_id = ?1"
            }
            _ => {
                "SELECT envelope_version, status, reason, omitted FROM task_conversation_child_exports
                 WHERE conversation_id = ?1 AND child_thread_id = 'child-1'"
            }
        };
        let rows = sql(statement).unwrap().bind(101).select().await.unwrap();
        let row = &rows[0];
        (
            row.try_get(0).unwrap(),
            row.try_get(1).unwrap(),
            row.try_get(2).unwrap(),
            row.try_get(3).unwrap(),
        )
    };
    assert_eq!(metadata("parent").await, (1, "complete".into(), None, None));
    // A complete capture is never replaced by a partial one; start over from no export.
    run("DELETE FROM task_conversation_exports WHERE conversation_id = 101").await;
    run("DELETE FROM task_conversation_child_exports WHERE conversation_id = 101").await;
    let omitted = serde_json::json!({"items": 2});
    let partial = Export {
        messages: "[]",
        tool_activity: "[]",
        capture: Capture {
            envelope_version: 1,
            status: TaskHistoryStatus::Incomplete,
            reason: Some("conn.unavailable: Conn did not answer the task history request"),
            omitted: Some(&omitted),
        },
    };
    store_export(101, partial).await.unwrap();
    store_child_export(101, "env", "child-1", partial)
        .await
        .unwrap();
    for table in ["parent", "child"] {
        let (version, status, reason, omitted) = metadata(table).await;
        assert_eq!((version, status.as_str()), (1, "incomplete"));
        assert!(reason.unwrap().starts_with("conn.unavailable"));
        assert_eq!(omitted.as_deref(), Some("{\"items\":2}"));
    }
    let unexplained = Export {
        capture: Capture {
            reason: None,
            ..partial.capture
        },
        ..partial
    };
    assert_eq!(
        store_export(100, unexplained).await.unwrap_err().code,
        "validation_failed"
    );
    assert_eq!(
        store_child_export(100, "env", "child-9", unexplained)
            .await
            .unwrap_err()
            .code,
        "validation_failed"
    );
    for refused in [
        "UPDATE task_conversation_exports SET status = 'archived' WHERE conversation_id = 100",
        "UPDATE task_conversation_exports SET omitted = 'not json' WHERE conversation_id = 100",
        "UPDATE task_conversation_exports SET envelope_version = 0 WHERE conversation_id = 100",
        "UPDATE task_conversation_child_exports SET status = 'incomplete', reason = NULL WHERE conversation_id = 101",
    ] {
        assert!(
            sql(refused).unwrap().statement().await.is_err(),
            "{refused}"
        );
    }
    assert_eq!(metadata("parent").await.1, "incomplete");
}

/// The archive guards cover the metadata columns too: once archived, no status, reason or omission changes.
#[laravel::test(app = app)]
async fn task_history_storage_refuses_metadata_updates_once_archived(_app: Application) {
    fixture().await;
    run("UPDATE tasks SET archived_at = 't2' WHERE id = 20").await;
    for refused in [
        "UPDATE task_conversation_exports SET status = 'incomplete', reason = 'late' WHERE conversation_id = 200",
        "UPDATE task_conversation_exports SET omitted = '{}' WHERE conversation_id = 200",
        "UPDATE task_conversation_exports SET envelope_version = 2 WHERE conversation_id = 200",
    ] {
        let error = sql(refused).unwrap().statement().await.unwrap_err();
        assert!(
            error.to_string().contains("tasks.archived"),
            "{refused}: {error}"
        );
    }
}

#[laravel::test(app = app)]
async fn task_archive_objective_upgrade_preserves_historical_group_and_snapshot(_app: Application) {
    fixture().await;
    run(r#"UPDATE tasks SET deliverables='[{"id":"read","type":"review","description":"Inspect"}]' WHERE id IN (10,11)"#).await;
    run(r#"UPDATE task_publications SET pull_request='{"number":7,"url":"https://github.com/acme/shop/pull/7","commit":"1111111111111111111111111111111111111111"}' WHERE task_id=10"#).await;
    run("UPDATE task_agent_conversations SET usage=NULL, line_diff=NULL WHERE agent_id IN (1,2)")
        .await;
    run("UPDATE task_agents SET scope='per_subtask' WHERE id=1").await;
    run("UPDATE task_agents SET scope='per_task_group' WHERE id=2").await;
    crate::brief_review::record(10, Utc::now()).await.unwrap();
    archive(10).await.unwrap();
    let snapshot = "SELECT snapshot FROM task_brief_versions WHERE task_id=?1";
    let before = text(snapshot, 10).await.unwrap();
    let task = tasks::show(10).await.unwrap();
    assert_eq!(task["subtasks"][0]["deliverables"][0]["id"], "read");
    let agents = crate::workflow::list(10).await.unwrap();
    assert_eq!(agents[0]["scope"], "per_subtask");
    assert_eq!(agents[1]["scope"], "per_task_group");
    for _ in 0..2 {
        crate::objective::run_upgrade().await;
        assert_eq!(text(snapshot, 10).await.as_ref(), Some(&before));
        assert_eq!(tasks::show(10).await.unwrap(), task);
        assert_eq!(crate::workflow::list(10).await.unwrap(), agents);
        assert_eq!(
            text("SELECT receipt FROM task_handoffs WHERE task_id=?1", 10)
                .await
                .as_deref(),
            Some(r#"{"findings":[]}"#)
        );
    }
}
