//! What the reads of Operations and Activity say of a task that a record is about: its identifier and title, for those who may
//! read it.

use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};
use uuid::Uuid;

use super::node_access::{from, grant, operator};
use crate::api::tests::{SERVING_IP, SERVING_NODE};
use crate::db::{self, activities};
use crate::operations;

const MINI: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 9);

async fn read(app: &Application, peer: Ipv4Addr, uri: &str) -> Value {
    let (status, body) = from(app, peer, Method::GET, &format!("/api/v1/{uri}")).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    body
}

/// The node `sabre` with the Project `shop`, whose code is `ABC`, and the caller `mini`, which reaches that node and no other.
async fn fleet(app: &Application) -> i64 {
    operator(app, "mini", &MINI.to_string(), "macos").await;
    db::insert_node("sabre", "10.44.0.10", &[], Utc::now())
        .await
        .unwrap();
    grant(app, "sabre", "mini").await;
    let status = db::instances::status::ACTIVE;
    orbit_hub_test_support::instance_on("sabre", "shop", "laravel-app", status).await;
    db::extensions::set("tasks", true).await.unwrap();
    db::sql("UPDATE projects SET code = 'ABC' WHERE slug = 'shop' RETURNING id")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

/// A task as it is stored. One without a number is a subtask of `parent`.
async fn task(project: i64, id: i64, number: Option<i64>, parent: Option<i64>, title: &str) {
    db::sql(
        "INSERT INTO tasks (id, project_id, number, parent_id, position, title, brief, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, iif(?4 IS NULL, NULL, 0), ?5, 'b', 'running', ?6, ?6)",
    )
    .unwrap()
    .bind(id)
    .bind(project)
    .bind(number)
    .bind(parent)
    .bind(title)
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
}

/// A call to `command` that named `target`.
async fn activity(command: &str, target: Option<(&str, &str)>) -> i64 {
    activities::insert(&activities::NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: command.into(),
        method: "POST".into(),
        path: "/api/v1/synthetic".into(),
        status: "succeeded",
        http_status: Some(200),
        error_code: None,
        message: None,
        caller_node: Some(SERVING_NODE.into()),
        caller_ip: None,
        target_node: None,
        target_type: target.map(|(kind, _)| kind.into()),
        target_id: target.map(|(_, id)| id.into()),
        operation_id: None,
        duration_ms: 1,
        properties: json!({}),
        created_at: Utc::now(),
    })
    .await
    .unwrap()
}

/// An Operation on `sabre` and an Activity row, both about task `id`.
async fn records(id: i64) -> (Uuid, i64) {
    let operation = operations::record("sabre", "tasks.check", json!({"task_id": id}));
    let operation = operation.await.unwrap().id;
    let activity = activity("task:start", Some(("task", &id.to_string()))).await;
    (operation, activity)
}

/// What each of the four reads gives as the target of these two records.
async fn targets(app: &Application, (operation, activity): (Uuid, i64)) -> [Value; 4] {
    let row = |body: Value, id: Value| {
        let rows = body["data"].as_array().unwrap().clone();
        rows.into_iter().find(|row| row["id"] == id).unwrap()
    };
    let listed = row(read(app, SERVING_IP, "operations").await, json!(operation));
    let shown = read(app, SERVING_IP, &format!("operations/{operation}")).await;
    let call = row(read(app, SERVING_IP, "activities").await, json!(activity));
    let called = read(app, SERVING_IP, &format!("activities/{activity}")).await;
    // What an Activity row had before stays as it is.
    for row in [&call, &called["data"]] {
        assert_eq!(row["target_type"], "task");
        assert_eq!(row["target_id"], row["target"]["id"].to_string());
    }
    [&listed, &shown["data"], &call, &called["data"]].map(|row| row["target"].clone())
}

#[laravel::test(app = crate::app::testing)]
async fn every_read_names_a_task_by_its_identifier_and_title(app: Application) {
    let project = fleet(&app).await;
    task(project, 40, Some(12), None, "Name the tasks").await;
    task(project, 41, None, Some(40), "A historical subtask").await;
    let (named, unnumbered, missing) = (records(40).await, records(41).await, records(99).await);

    let expected = json!({"type": "task", "id": 40, "name": "ABC-12", "title": "Name the tasks"});
    assert_eq!(
        targets(&app, named).await,
        [(); 4].map(|()| expected.clone())
    );
    let nameless = |id: i64| [(); 4].map(|()| json!({"type": "task", "id": id, "name": null}));
    assert_eq!(targets(&app, unnumbered).await, nameless(41));
    assert_eq!(targets(&app, missing).await, nameless(99));

    // Nobody may read a task while the extension is off.
    db::extensions::set("tasks", false).await.unwrap();
    assert_eq!(targets(&app, named).await, nameless(40));
    db::extensions::set("tasks", true).await.unwrap();

    // The next task gets the ID of the last one that was deleted. What was done to that one is not about it.
    task(project, 50, Some(13), None, "Gone").await;
    let old = records(50).await;
    db::sql("DELETE FROM tasks WHERE id = 50")
        .unwrap()
        .delete()
        .await
        .unwrap();
    assert_eq!(targets(&app, old).await, nameless(50));
    task(project, 50, Some(14), None, "Next").await;
    assert_eq!(targets(&app, old).await, nameless(50));
    let next = json!({"type": "task", "id": 50, "name": "ABC-14", "title": "Next"});
    assert_eq!(
        targets(&app, records(50).await).await,
        [(); 4].map(|()| next.clone())
    );
}

/// `operation:list` is the one read of the four that admits a caller without Hub access, and `task:show` admits none.
#[laravel::test(app = crate::app::testing)]
async fn a_reader_learns_no_name_of_a_task_that_it_may_not_read(app: Application) {
    let shop = fleet(&app).await;
    db::insert_node("shark", "10.44.0.11", &[], Utc::now())
        .await
        .unwrap();
    let status = db::instances::status::ACTIVE;
    orbit_hub_test_support::instance_on("shark", "secret", "laravel-app", status).await;
    let secret = db::projects::get_project("secret").await.unwrap().unwrap();
    task(shop, 40, Some(12), None, "Synthetic title").await;
    task(secret.id, 41, Some(12), None, "Synthetic title").await;
    let mut all = Vec::new();
    for id in [40, 41] {
        all.push(records(id).await);
    }

    let listed = read(&app, MINI, "operations").await;
    let rows = listed["data"].as_array().unwrap();
    let found: Vec<&Value> = rows.iter().map(|row| &row["target"]).collect();
    let nameless = |id: i64| json!({"type": "task", "id": id, "name": null});
    assert_eq!(found, [&nameless(41), &nameless(40)]);
    for (operation, activity) in &all {
        for uri in [
            "tasks/40".to_owned(),
            format!("operations/{operation}"),
            "activities".into(),
            format!("activities/{activity}"),
        ] {
            let (status, body) = from(&app, MINI, Method::GET, &format!("/api/v1/{uri}")).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
            assert!(!body.to_string().contains("Synthetic"), "{uri}: {body}");
        }
    }

    // With Hub access the same caller reads tasks, and their names.
    grant(&app, SERVING_NODE, "mini").await;
    let listed = read(&app, MINI, "operations").await;
    for (row, code) in [(0, secret.code.as_str()), (1, "ABC")] {
        let target = &listed["data"][row]["target"];
        assert_eq!(target["name"], format!("{code}-12"));
        assert_eq!(target["title"], "Synthetic title");
    }
}

/// Only a task has a title, and `operation:show` and Activity say nothing new of anything else.
#[laravel::test(app = crate::app::testing)]
async fn other_targets_stay_as_they_are(app: Application) {
    let project = fleet(&app).await;
    // A task with the ID of the Project.
    task(project, project, Some(1), None, "Another").await;
    for (kind, input, name) in [
        ("project.detect", json!({"project_id": project}), "shop"),
        ("node.converge", json!({"roles": []}), "sabre"),
    ] {
        let id = operations::record("sabre", kind, input).await.unwrap().id;
        let row = read(&app, SERVING_IP, "operations?limit=1").await["data"][0].clone();
        assert_eq!(row["id"], json!(id));
        assert_eq!(row["target"]["name"], name);
        assert!(row["target"].get("title").is_none(), "{row}");
        let shown = read(&app, SERVING_IP, &format!("operations/{id}")).await;
        assert!(shown["data"].get("target").is_none(), "{shown}");
    }
    let number = project.to_string();
    for target in [
        Some(("project", number.as_str())),
        Some(("node", "sabre")),
        // A call may name a task that cannot be one.
        Some(("task", "x")),
        None,
    ] {
        let id = activity("synthetic:call", target).await;
        let row = read(&app, SERVING_IP, "activities?limit=1").await["data"][0].clone();
        let shown = read(&app, SERVING_IP, &format!("activities/{id}")).await;
        for row in [&row, &shown["data"]] {
            assert_eq!(row["id"], id);
            assert_eq!(row["target_type"], json!(target.map(|(kind, _)| kind)));
            assert_eq!(row["target_id"], json!(target.map(|(_, id)| id)));
            assert!(row.get("target").is_none(), "{row}");
        }
    }
}

/// `count` tasks, of which the last 200 have an Operation and an Activity row each.
async fn many(project: i64, count: i64) {
    for statement in [
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
         INSERT INTO tasks (id, project_id, number, title, brief, status, created_at, updated_at)
         SELECT i, ?1, i, 'Task ' || i, 'b', 'completed', '2026-12-01 00:00:00+00:00', '2026-12-01 00:00:00+00:00' FROM n",
        "INSERT INTO operations (id, node, kind, params, status, created_at)
         SELECT printf('%08x-0000-4000-8000-000000000000', id), (SELECT id FROM nodes WHERE name = 'sabre'), 'tasks.check',
             json_object('task_id', id), 'running', '2026-12-02 00:00:00+00:00'
         FROM tasks WHERE project_id = ?1 AND id > ?2 - 200 ORDER BY id",
        "INSERT INTO activities (request_id, command, method, path, status, target_type, target_id, duration_ms, properties, created_at)
         SELECT 'synthetic', 'task:start', 'POST', '/', 'succeeded', 'task', id, 1, '{}', '2026-12-02 00:00:00+00:00'
         FROM tasks WHERE project_id = ?1 AND id > ?2 - 200 ORDER BY id",
    ] {
        let statement = db::sql(statement).unwrap().bind(project).bind(count);
        statement.statement().await.unwrap();
    }
}

#[laravel::test(app = crate::app::testing)]
async fn a_page_of_200_tasks_finds_their_names_in_one_query(app: Application) {
    let project = fleet(&app).await;
    many(project, 300).await;
    let statements = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&statements);
    laravel::db::listen(move |query| seen.lock().unwrap().push(query.sql.clone()));
    for uri in ["operations?limit=200", "activities?limit=200"] {
        statements.lock().unwrap().clear();
        let body = read(&app, SERVING_IP, uri).await;
        let ran = std::mem::take(&mut *statements.lock().unwrap());
        let rows = body["data"].as_array().unwrap();
        assert_eq!(rows.len(), 200, "{uri}");
        for (row, id) in rows.iter().zip((101..=300).rev()) {
            assert_eq!(
                row["target"],
                json!({"type": "task", "id": id, "name": format!("ABC-{id}"), "title": format!("Task {id}")})
            );
        }
        let names: Vec<&String> = ran
            .iter()
            .filter(|sql| sql.contains("FROM tasks"))
            .collect();
        assert_eq!(names.len(), 1, "{uri}: {ran:#?}");
        // It reads the tasks of the page, and no others.
        let explain = format!("EXPLAIN QUERY PLAN {}", names[0]).into_boxed_str();
        let plan = db::sql(Box::leak(explain)).unwrap().bind("[]");
        let plan = plan.select().await.unwrap();
        let plan: Vec<String> = plan.iter().map(|row| row.try_get(3).unwrap()).collect();
        assert!(
            plan.iter()
                .any(|step| step.contains("SEARCH t USING INTEGER PRIMARY KEY")),
            "{plan:#?}"
        );
    }
}

/// The time that the names add to a page of 200 on a Hub with 20,000 tasks. Run it on its own with `--ignored --nocapture`.
#[laravel::test(app = crate::app::testing)]
#[ignore = "measures wall-clock time"]
async fn names_add_a_few_milliseconds_to_a_page_of_200(app: Application) {
    let project = fleet(&app).await;
    many(project, 20_000).await;
    for uri in ["operations?limit=200", "activities?limit=200"] {
        let mut medians = Vec::new();
        for named in [false, true] {
            db::extensions::set("tasks", named).await.unwrap();
            let mut times = Vec::new();
            for _ in 0..30 {
                let began = Instant::now();
                let body = read(&app, SERVING_IP, uri).await;
                times.push(began.elapsed());
                assert_eq!(body["data"][199]["target"]["name"].is_string(), named);
            }
            times.sort();
            medians.push(times[times.len() / 2]);
        }
        println!(
            "{uri}: {:?} without names, {:?} with them",
            medians[0], medians[1]
        );
        let added = medians[1].saturating_sub(medians[0]);
        assert!(added < Duration::from_millis(5), "{uri}: {added:?}");
    }
}
