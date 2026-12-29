//! `task:history` pages a task's attempts with their stored exports and one availability state each, keeps to the
//! requested task, and needs Hub access.

use laravel::Application;
use orbit_extension::Caller;
use orbit_proto::rpc::TaskHistoryStatus;
use serde_json::{Map, Value, json};

use super::{Args, Authorized, authorize, read};
use crate::archive::history::{Capture, Export, store_child_export, store_export};
use crate::store::sql;
use crate::workflow::wake_tests::Fake;

fn app() -> Application {
    crate::tests::app()
}

async fn run(statement: &'static str) {
    sql(statement).unwrap().statement().await.unwrap();
}

const COMPLETE: Export<'static> = Export {
    messages: r#"[{"id":"m1","kind":"user_message","text":"Fix it"}]"#,
    tool_activity: r#"[{"tool":"bash","status":"completed"}]"#,
    capture: Capture::COMPLETE,
};

/// Task 10 (`completed`) with subtasks 11 and 12:
/// - agent 1, implementer of subtask 11: a first attempt (100, complete) and a correction attempt (101, incomplete,
///   with two child threads);
/// - agent 2, the group's reviewer (`per_task_group`): attempt 102 (complete);
/// - agent 5, implementer of subtask 12: attempt 103, no export.
///
/// Task 20, a sibling task group in the same Project, has its own group-wide reviewer (agent 3) with attempt 200, and
/// task 40, archived, attempt 400 whose export is still stored.
async fn fixture() {
    run("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')").await;
    run("INSERT INTO tasks (id, project_id, number, parent_id, position, title, brief, status, created_at, updated_at, ended_at)
         VALUES (10, 1, 10, NULL, NULL, 't', 'b', 'completed', '2026-12-18 09:00:00+00:00', '2026-12-18 09:00:00+00:00', '2026-12-18 09:30:00+00:00'),
                (11, 1, NULL, 10, 1, 's', 'b', 'done', '2026-12-18 09:00:00+00:00', '2026-12-18 09:00:00+00:00', NULL),
                (12, 1, NULL, 10, 2, 's', 'b', 'done', '2026-12-18 09:00:00+00:00', '2026-12-18 09:00:00+00:00', NULL),
                (20, 1, 20, NULL, NULL, 'u', 'b', 'completed', '2026-12-18 09:00:00+00:00', '2026-12-18 09:00:00+00:00', '2026-12-18 09:30:00+00:00'),
                (40, 1, 40, NULL, NULL, 'v', 'b', 'cancelled', '2026-12-18 09:00:00+00:00', '2026-12-18 09:00:00+00:00', '2026-12-18 09:30:00+00:00')")
    .await;
    run("INSERT INTO task_agents (id, task_id, scope_id, role, scope, provider, model, effort, state, created_at)
         VALUES (1, 10, 11, 'implementer', 'per_subtask', 'codex', 'm', 'high', 'done', 't0'),
                (2, 10, 10, 'reviewer', 'per_task_group', 'claude', 'm', 'high', 'done', 't0'),
                (5, 10, 12, 'implementer', 'per_subtask', 'codex', 'm', 'high', 'done', 't0'),
                (3, 20, 20, 'reviewer', 'per_task_group', 'claude', 'm', 'high', 'done', 't0'),
                (4, 40, 40, 'implementer', 'per_task_group', 'codex', 'm', 'high', 'done', 't0')")
    .await;
    run("INSERT INTO task_agent_conversations (id, agent_id, environment_id, conversation_id, provider, model)
         VALUES (100, 1, 'env', 'first', 'codex', 'm'),
                (101, 1, 'env', 'second', 'codex', 'm'),
                (102, 2, 'env', 'review', 'claude', 'm'),
                (103, 5, 'env', 'other-subtask', 'codex', 'm'),
                (200, 3, 'env', 'sibling', 'claude', 'm'),
                (400, 4, 'env', 'archived', 'codex', 'm')")
    .await;
    for attempt in [100, 102, 200, 400] {
        store_export(attempt, COMPLETE).await.unwrap();
    }
    let omitted = json!({"items": 3, "oversized_items": ["item-9"]});
    store_export(
        101,
        Export {
            messages: "[]",
            tool_activity: "[]",
            capture: Capture {
                envelope_version: 1,
                status: TaskHistoryStatus::Incomplete,
                reason: Some(
                    "item_too_large: an exported entry exceeds the reply budget by itself",
                ),
                omitted: Some(&omitted),
            },
        },
    )
    .await
    .unwrap();
    store_child_export(101, "env", "child-b", COMPLETE)
        .await
        .unwrap();
    store_child_export(101, "env", "child-a", COMPLETE)
        .await
        .unwrap();
    store_child_export(200, "env", "sibling-child", COMPLETE)
        .await
        .unwrap();
    run("UPDATE tasks SET archived_at = '2026-12-18 10:00:00+00:00' WHERE id = 40").await;
}

async fn granted() -> Authorized {
    authorize(
        &Fake::default(),
        &orbit_extension::testing::caller("operator"),
    )
    .await
    .unwrap()
}

fn args(pairs: &Value) -> Args {
    Args::parse(pairs.as_object().unwrap_or(&Map::new())).unwrap()
}

async fn page(task: i64, pairs: Value) -> Value {
    read(granted().await, task, &args(&pairs)).await.unwrap()
}

fn ids(page: &Value) -> Vec<i64> {
    page["data"]["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|attempt| attempt["id"].as_i64().unwrap())
        .collect()
}

/// A task group's attempts, its subtasks' included, page oldest first with an opaque cursor, each with its own
/// availability: complete with its content, incomplete with its reason and omissions, unavailable without an export.
#[laravel::test(app = app)]
async fn task_history_read_pages_every_attempt_of_a_task_group(_app: Application) {
    fixture().await;
    let first = page(10, json!({"limit": 2})).await;
    assert_eq!(ids(&first), [100, 101]);
    let cursor = first["meta"]["next_cursor"].as_str().unwrap().to_owned();
    let second = page(10, json!({"limit": "2", "cursor": cursor})).await;
    assert_eq!(ids(&second), [102, 103]);
    assert_eq!(second["meta"]["next_cursor"], Value::Null);
    assert_eq!(
        page(10, json!({})).await["data"]["attempts"]
            .as_array()
            .unwrap()
            .len(),
        4
    );

    let attempts = &first["data"]["attempts"];
    assert_eq!(first["data"]["task_id"], 10);
    assert_eq!(first["data"]["archived_at"], Value::Null);
    let complete = &attempts[0];
    assert_eq!(complete["agent_id"], 1);
    assert_eq!(complete["role"], "implementer");
    assert_eq!(complete["subtask_id"], 11);
    assert_eq!(complete["conn"]["thread_id"], "first");
    assert_eq!(complete["conn"]["link"], "conn://thread/env/first");
    assert_eq!(complete["history"]["status"], "complete");
    assert_eq!(complete["history"]["reason"], Value::Null);
    assert_eq!(complete["history"]["envelope_version"], 1);
    assert_eq!(complete["history"]["messages"][0]["text"], "Fix it");
    assert_eq!(complete["history"]["tool_activity"][0]["tool"], "bash");
    assert!(complete["history"]["exported_at"].is_string());
    assert_eq!(complete["children"], json!([]));

    let incomplete = &attempts[1];
    assert_eq!(incomplete["history"]["status"], "incomplete");
    assert!(
        incomplete["history"]["reason"]
            .as_str()
            .unwrap()
            .starts_with("item_too_large")
    );
    assert_eq!(
        incomplete["history"]["omitted"]["oversized_items"],
        json!(["item-9"])
    );
    let children = incomplete["children"].as_array().unwrap();
    let threads: Vec<&str> = children
        .iter()
        .map(|child| child["conn"]["thread_id"].as_str().unwrap())
        .collect();
    assert_eq!(threads, ["child-a", "child-b"]);
    assert_eq!(children[0]["history"]["status"], "complete");
    assert_eq!(children[0]["conn"]["link"], "conn://thread/env/child-a");

    let review = &second["data"]["attempts"][0];
    assert_eq!(review["subtask_id"], Value::Null, "a group-wide agent");
    let missing = &second["data"]["attempts"][1];
    assert_eq!(missing["history"]["status"], "unavailable");
    assert_eq!(missing["history"]["messages"], Value::Null);
    assert_eq!(missing["history"]["envelope_version"], Value::Null);
}

/// `attempt` reads one attempt of the task.
#[laravel::test(app = app)]
async fn task_history_read_of_one_attempt(_app: Application) {
    fixture().await;
    let one = page(10, json!({"attempt": 101})).await;
    assert_eq!(ids(&one), [101]);
    assert_eq!(one["meta"]["next_cursor"], Value::Null);
    assert_eq!(
        one["data"]["attempts"][0]["children"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

/// A subtask reads the attempts of its own agents only, as its `task:show` evidence does.
#[laravel::test(app = app)]
async fn task_history_read_of_a_subtask_keeps_to_its_own_agents(_app: Application) {
    fixture().await;
    let own = page(11, json!({})).await;
    assert_eq!(own["data"]["task_id"], 11);
    assert_eq!(ids(&own), [100, 101]);
    assert_eq!(ids(&page(12, json!({})).await), [103]);
}

/// An archived task answers `archived` for every attempt and child thread, whatever is stored, with no content.
#[laravel::test(app = app)]
async fn task_history_read_of_an_archived_task_shows_no_content(_app: Application) {
    fixture().await;
    let archived = page(40, json!({})).await;
    assert!(archived["data"]["archived_at"].is_string(), "{archived}");
    let attempt = &archived["data"]["attempts"][0];
    assert_eq!(attempt["history"]["status"], "archived");
    assert_eq!(attempt["history"]["messages"], Value::Null);
    assert_eq!(attempt["history"]["tool_activity"], Value::Null);
    assert_eq!(attempt["children"], json!([]));
    // The read stays passive: the stored row is untouched.
    let stored = sql("SELECT count(*) FROM task_conversation_exports WHERE conversation_id = 400")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap();
    assert_eq!(stored, Some(1));
}

/// A subtask of an archived task group reads `archived` too.
#[laravel::test(app = app)]
async fn task_history_read_of_an_archived_group_s_subtask(_app: Application) {
    fixture().await;
    run("UPDATE tasks SET archived_at = '2026-12-18 10:00:00+00:00' WHERE id = 10").await;
    let sub = page(11, json!({})).await;
    assert!(sub["data"]["archived_at"].is_string());
    for attempt in sub["data"]["attempts"].as_array().unwrap() {
        assert_eq!(attempt["history"]["status"], "archived");
    }
}

/// Unknown tasks are not found; invalid arguments are refused with every problem named.
#[laravel::test(app = app)]
async fn task_history_read_refuses_unknown_tasks_and_invalid_arguments(_app: Application) {
    fixture().await;
    assert_eq!(
        read(granted().await, 99, &Args::default())
            .await
            .unwrap_err()
            .code,
        "not_found"
    );
    for bad in [
        json!({"limit": 0}),
        json!({"limit": 21}),
        json!({"cursor": "zz"}),
        json!({"attempt": 0}),
        json!({"attempt": "x"}),
        json!({"since": "t0"}),
    ] {
        let refused = Args::parse(bad.as_object().unwrap()).unwrap_err();
        assert_eq!(
            (refused.status, refused.code),
            (422, "validation_failed"),
            "{bad}"
        );
    }
}

/// Only a caller with Hub access reads conversation content.
#[laravel::test(app = app)]
async fn task_history_authorization_needs_hub_access(_app: Application) {
    fixture().await;
    let host = Fake::default();
    for caller in [
        Caller::Unidentified,
        orbit_extension::testing::caller("outsider"),
    ] {
        let refused = authorize(&host, &caller).await.unwrap_err();
        assert_eq!(
            (refused.status, refused.code),
            (403, "node_access.required")
        );
    }
    assert!(
        authorize(&host, &orbit_extension::testing::caller("operator"))
            .await
            .is_ok()
    );
}

/// An attempt of a sibling task group, of the group's own reviewer seen from a subtask, or of another subtask answers
/// `404 not_found`, as an unknown attempt does; a page never holds another task's attempt or child thread, whatever
/// cursor it is given.
#[laravel::test(app = app)]
async fn task_history_authorization_never_reads_another_task_s_attempts(_app: Application) {
    fixture().await;
    for (task, attempt) in [
        (10, 200),
        (20, 100),
        (11, 102),
        (11, 103),
        (12, 100),
        (10, 400),
        (10, 9999),
    ] {
        let refused = read(granted().await, task, &args(&json!({ "attempt": attempt })))
            .await
            .unwrap_err();
        assert_eq!(
            (refused.status, refused.code),
            (404, "not_found"),
            "{task} {attempt}"
        );
    }
    let sibling = page(20, json!({})).await;
    assert_eq!(ids(&sibling), [200]);
    let threads: Vec<&str> = sibling["data"]["attempts"][0]["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|child| child["conn"]["thread_id"].as_str().unwrap())
        .collect();
    assert_eq!(threads, ["sibling-child"]);
    // A cursor from task 10 moves through task 20's own attempts only.
    let cursor = page(10, json!({"limit": 1})).await["meta"]["next_cursor"].clone();
    assert_eq!(ids(&page(20, json!({ "cursor": cursor })).await), [200]);
    for task in [10, 11, 12] {
        let shown = page(task, json!({})).await;
        assert!(!ids(&shown).contains(&200), "{task}");
        assert!(!ids(&shown).contains(&400), "{task}");
    }
}
