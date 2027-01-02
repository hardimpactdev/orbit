//! A page of `task:list` costs the same queries whatever it holds, those of the real Host included.

use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_extension::Host;
use serde_json::{Value, json};

use super::linux_placement::{
    add_active_task_copy, add_default, add_linux_node, create_project, waiting_task,
};
use super::{T, ready};
use crate::api::tests::{SERVING_NODE, TestState, call, next_task_number};
use crate::db;

const ROWS: usize = 100;
const NODE: &str = "beast";
const BRIEF: &str =
    "## Problem\n- Broken\n## Expected outcome\n- Works\n## Guardrails\n- Keep the cart";

async fn conn(instance: i64, port: i64) {
    db::sql(
        "INSERT INTO conn_environments (instance_id, node, port, url, environment_id, created_at, updated_at)
         VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), ?3, 'https://conn.test', 'env-' || ?1, 't', 't')",
    )
    .unwrap()
    .bind(instance)
    .bind(NODE)
    .bind(port)
    .statement()
    .await
    .unwrap();
}

async fn agent(task: i64, instance: i64) {
    db::sql(
        "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, environment_id,
                                  conversation_id, created_at)
         VALUES (?1, ?1, 'implementer', 'per_task_group', 'codex', 'm', 'high', 'idle', 'env-' || ?2, 'c', 't')",
    )
    .unwrap()
    .bind(task)
    .bind(instance)
    .statement()
    .await
    .unwrap();
}

/// A task of `project` with a runner the Mac pool would have to serve, or an interactive one.
async fn insert(project: i64, status: &str, interactive: bool) -> i64 {
    db::sql(
        "INSERT INTO tasks (project_id, number, title, brief, status, created_at, updated_at, objectives, mode,
                            runner_node, runner_template)
         VALUES (?1, ?2, 'Row', ?3, ?4, ?5, ?5, ?6, CASE WHEN ?7 THEN 'interactive' END,
                 CASE WHEN ?7 THEN NULL ELSE ?8 END, CASE WHEN ?7 THEN NULL ELSE 'base' END) RETURNING id",
    )
    .unwrap()
    .bind(project)
    .bind(next_task_number(project).await)
    .bind(BRIEF)
    .bind(status)
    .bind(db::ts(Utc::now()))
    .bind(super::review().to_string())
    .bind(interactive)
    .bind(NODE)
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap()
}

/// An interactive task with a live preview whose last wake Operation still runs.
async fn interactive(project: i64, instance: i64, name: &str, suffix: &str) -> i64 {
    let task = insert(project, "running", true).await;
    let domain = format!("{name}.{suffix}");
    let wake = uuid::Uuid::new_v4().to_string();
    for (statement, value) in [
        ("UPDATE instances SET domain = ?3 WHERE id = ?1 AND ?2 > 0", &domain),
        (
            "INSERT INTO routes (domain, publication, node, instance_id, status, created_at, updated_at)
             SELECT ?3, 'private', node, id, 'active', created_at, updated_at FROM instances WHERE id = ?1 AND ?2 > 0",
            &domain,
        ),
        (
            "INSERT INTO operations (id, node, kind, params, status, created_at)
             SELECT ?3, (SELECT id FROM nodes WHERE name = 'beast'), 'tasks.wake', '{}', 'running', '2026-12-01T00:00:00Z' WHERE ?1 > 0 AND ?2 > 0",
            &wake,
        ),
        (
            "INSERT INTO task_instances (task_id, name, instance_id, wake_operation_id)
             SELECT ?2, name, id, ?3 FROM instances WHERE id = ?1",
            &wake,
        ),
    ] {
        db::sql(statement)
            .unwrap()
            .bind(instance)
            .bind(task)
            .bind(value.clone())
            .statement()
            .await
            .unwrap();
    }
    task
}

/// A todo task whose requested start waits for a blocker that has not completed.
async fn blocked(project: i64) {
    let blocker = insert(project, "backlog", false).await;
    let task = insert(project, "todo", false).await;
    for statement in [
        "INSERT INTO task_dependencies (task_id, blocker_id, position) VALUES (?1, ?2, 0)",
        "INSERT INTO task_start_queue (task_id, name, start_requested_at, waiting_code, waiting_message, waiting_since)
         SELECT ?1, 'start-' || ?1, created_at, 'tasks.blocked', 'Waiting', created_at FROM tasks WHERE id = ?2",
    ] {
        db::sql(statement)
            .unwrap()
            .bind(task)
            .bind(blocker)
            .statement()
            .await
            .unwrap();
    }
}

/// The rows of `query` and every SQL statement its request ran, sorted.
async fn read(
    s: &TestState,
    log: &Mutex<Option<Vec<String>>>,
    query: &str,
) -> (Vec<Value>, Vec<String>) {
    *log.lock().unwrap() = Some(Vec::new());
    let (status, body) = call(s, Method::GET, &format!("{T}?{query}"), None).await;
    let mut statements = log.lock().unwrap().take().unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    statements.sort_unstable();
    (body["data"].as_array().unwrap().clone(), statements)
}

#[laravel::test(app = super::linux_placement::linux_app)]
async fn a_page_of_0_1_and_100_rows_runs_the_same_queries(app: Application) {
    let (s, project) = ready(&app).await;
    let other = create_project(&s, "other").await;
    let empty = create_project(&s, "empty").await;
    add_linux_node(&s, NODE, "10.44.0.5", None, true).await;
    for mac in ["mac-1", "mac-2"] {
        add_linux_node(&s, mac, "10.44.0.6", None, true).await;
        db::sql("UPDATE nodes SET platform = 'macos' WHERE name = ?1")
            .unwrap()
            .bind(mac)
            .statement()
            .await
            .unwrap();
    }
    db::access::add_grant(SERVING_NODE, NODE, Utc::now())
        .await
        .unwrap();
    let default = add_default(project, NODE).await;
    let suffix = app.resolve::<dyn Host>().await.domain_suffix().to_owned();
    for (i, port) in (0..ROWS).zip(40_000..) {
        let copy = add_active_task_copy(project, default, NODE, &format!("active-{i}")).await;
        agent(waiting_task(project, copy).await, copy).await;
        conn(copy, port).await;
        let name = format!("edit-{i}");
        let copy = add_active_task_copy(project, default, NODE, &name).await;
        interactive(project, copy, &name, &suffix).await;
        blocked(project).await;
        // Rows of one page name different Projects.
        insert([project, other][i % 2], "backlog", false).await;
        insert([project, other][i % 2], "completed", false).await;
    }
    // One parked task waits for its node's slots.
    let (deferred, copy) = (
        json!({
            "code": "instance.task_capacity_reached",
            "message": "Linux task node beast has 2 of its 2 task slots taken and the wake needs 1.",
            "since": "2026-12-30T08:00:00Z",
        }),
        "active-0",
    );
    db::sql(
        "UPDATE task_instances SET wake_requested_at = ?2, wake_waiting_code = ?3, wake_waiting_message = ?4,
             wake_waiting_since = ?2 WHERE name = ?1",
    )
    .unwrap()
    .bind(copy)
    .bind(deferred["since"].as_str().unwrap())
    .bind(deferred["code"].as_str().unwrap())
    .bind(deferred["message"].as_str().unwrap())
    .statement()
    .await
    .unwrap();
    let log = Arc::new(Mutex::new(None::<Vec<String>>));
    let sink = Arc::clone(&log);
    laravel::db::listen(move |query| {
        if let Some(statements) = sink.lock().unwrap().as_mut() {
            statements.push(query.sql.clone());
        }
    });

    // The Activity log records only the first of repeated reads.
    read(&s, &log, "limit=1").await;
    for (filter, field, expected) in [
        (
            "lane=in_progress&mode=autopilot",
            "/hub/conn_server",
            json!("usable"),
        ),
        (
            "lane=in_progress&mode=manual",
            "/hub/instance_state",
            json!("waking"),
        ),
        ("lane=backlog", "/todo_readiness/ready", json!(true)),
        ("lane=done", "/status", json!("completed")),
    ] {
        for view in ["", "&view=summary"] {
            let (one, few) = read(&s, &log, &format!("{filter}{view}&limit=1")).await;
            let (rows, many) = read(&s, &log, &format!("{filter}{view}&limit={ROWS}")).await;
            assert_eq!((one.len(), rows.len()), (1, ROWS));
            for row in &rows {
                assert_eq!(row.pointer(field), Some(&expected), "{filter}{view}");
            }
            // Every row has the field, set for the one wake that waits only.
            let waits: Vec<_> = rows
                .iter()
                .map(|row| (row.get("wake_waiting").unwrap(), row))
                .filter(|(waiting, _)| !waiting.is_null())
                .collect();
            if filter.ends_with("mode=autopilot") {
                let [(waiting, row)] = waits[..] else {
                    panic!("{filter}{view}: {} rows wait for a wake", waits.len());
                };
                assert_eq!(*waiting, deferred);
                assert_eq!(row["start_waiting"], Value::Null);
                assert_eq!(row["hub"]["instance_state"], "waking");
                let shown = super::show(&s, &row["id"]).await;
                assert_eq!(shown["wake_waiting"], deferred, "{shown}");
            } else {
                assert!(waits.is_empty(), "{filter}{view}");
            }
            assert!(few.iter().any(|sql| sql.contains("pull_requests")));
            assert_eq!(few, many, "{filter}{view}");
        }
    }
    // The whole board: the newest task is completed, and only the larger page holds a blocked start, an approval to
    // correct, a bound copy and a Mac runner to admit. Neither its limit nor its rows change what it asks.
    for view in ["", "view=summary&"] {
        let (one, few) = read(&s, &log, &format!("{view}limit=1")).await;
        let (rows, many) = read(&s, &log, &format!("{view}limit={ROWS}")).await;
        assert_eq!(one[0]["status"], "completed");
        assert_eq!(rows.len(), ROWS);
        for (field, value) in [
            ("/start_waiting/code", json!("tasks.blocked")),
            ("/status", json!("waiting_for_review")),
            ("/hub/conn_server", json!("usable")),
            ("/hub/instance_state", json!("waking")),
            ("/todo_readiness/ready", json!(true)),
            ("/status", json!("completed")),
        ] {
            assert!(
                rows.iter().any(|row| row.pointer(field) == Some(&value)),
                "{view}{field}"
            );
        }
        assert_eq!(few, many, "{view}");
        // Nor does an empty board, or an empty lane before its first task.
        for (lane, limit) in [("", 1), ("", ROWS), ("lane=todo&", 1), ("lane=todo&", ROWS)] {
            let query = format!("{view}{lane}project_id={empty}&limit={limit}");
            let (rows, none) = read(&s, &log, &query).await;
            assert_eq!(rows.len(), 0);
            assert_eq!(none, few, "{query}");
        }
        // Only the page selection differs for Done. Loading its rows costs the same queries.
        let (_, done) = read(&s, &log, &format!("{view}lane=done&limit=1")).await;
        let without_page = |mut statements: Vec<String>, order: &str| {
            let at = statements
                .iter()
                .position(|sql| {
                    sql.starts_with("SELECT id, project_id, parent_id, position, title,")
                        && sql.contains(order)
                })
                .unwrap();
            statements.remove(at);
            statements
        };
        assert_eq!(
            without_page(few, "ORDER BY id DESC LIMIT"),
            without_page(done, "ORDER BY done_key DESC, id DESC LIMIT"),
            "{view}"
        );
    }
    let (rows, _) = read(&s, &log, "lane=in_progress&mode=manual&limit=1").await;
    assert_eq!(
        rows[0]["interactive"]["preview"]["url"],
        format!("https://edit-{}.{suffix}", ROWS - 1)
    );
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn done_cursor_continues_an_http_summary_in_the_full_mcp_list(app: Application) {
    let (s, project) = ready(&app).await;
    let other = create_project(&s, "other").await;
    let latest = insert(project, "completed", false).await;
    let older = insert(other, "cancelled", false).await;
    db::sql(
        "UPDATE tasks SET ended_at = CASE WHEN id = ?1 THEN '2026-12-30 08:36:00+00:00'
             ELSE '2026-12-30 08:07:00+00:00' END WHERE id IN (?1, ?2)",
    )
    .unwrap()
    .bind(latest)
    .bind(older)
    .statement()
    .await
    .unwrap();

    let (status, page) = call(
        &s,
        Method::GET,
        &format!("{T}?lane=done&view=summary&limit=1"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["data"][0]["id"], latest);
    let cursor = page["meta"]["next_cursor"].as_str().unwrap();
    let (next, error) = super::tool(
        &s,
        "task-list",
        json!({"lane":"done","limit":1,"cursor":cursor}),
    )
    .await;
    assert!(!error, "{next}");
    assert_eq!(next["data"][0]["id"], older);
    assert_eq!(next["meta"]["next_cursor"], Value::Null);
    assert_eq!(next["meta"]["lane_counts"]["done"], 2);
    let (status, body) = call(
        &s,
        Method::GET,
        &format!("{T}?lane=open&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(super::code(&body), "validation_failed");
}
