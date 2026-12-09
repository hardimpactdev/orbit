//! The tasks extension behind its switch, over the API and MCP, on the Gateway's own schema: task records, the todo
//! brief contract, needs_attention, the task_orchestration Project setting and the Project destroy hook.

use axum::http::{Method, StatusCode};
use laravel::Application;
use laravel::testing::MakesHttpRequests;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, state};
use crate::db;

const T: &str = "/api/v1/tasks";

const READY: &str = "**Problem:**\n- It is broken.\n\n**Expected outcome:**\n- It works.\n\n**Guardrails:**\n- Must hold: nothing else changes.";

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

fn command() -> Value {
    json!([{"id": "tests", "type": "command", "description": "Tests pass.", "command": "cargo test"}])
}

fn review() -> Value {
    json!([{"id": "look", "type": "review", "description": "Reads well."}])
}

/// A test Gateway with Tasks and its dependency enabled and one Project.
async fn ready(app: &Application) -> (TestState, i64) {
    let s = state(app).await;
    for slug in ["ai-router", "tasks"] {
        let path = format!("/api/v1/extensions/{slug}/enable");
        let (status, body) = call(&s, Method::POST, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = call(
        &s,
        Method::POST,
        "/api/v1/projects",
        Some(json!({
            "slug": "shop",
            "type": "laravel-app",
            "repository_url": "https://github.com/acme/shop.git",
            "root": "public",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    (s, body["data"]["id"].as_i64().unwrap())
}

async fn create(s: &TestState, body: Value) -> (StatusCode, Value) {
    call(s, Method::POST, T, Some(body)).await
}

async fn update(s: &TestState, id: &Value, body: Value) -> (StatusCode, Value) {
    call(s, Method::PATCH, &format!("{T}/{id}"), Some(body)).await
}

async fn show(s: &TestState, id: &Value) -> Value {
    let (status, body) = call(s, Method::GET, &format!("{T}/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"].clone()
}

#[laravel::test(app = crate::app::testing)]
async fn the_routes_answer_409_while_the_switch_is_off(app: Application) {
    let s = state(&app).await;
    let (status, body) = call(&s, Method::GET, T, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "extension.disabled");
    // Enabling refuses while ai-router is off.
    let (status, body) = call(&s, Method::POST, "/api/v1/extensions/tasks/enable", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "extension.dependency_disabled");
    assert_eq!(body["error"]["details"]["dependency"], "ai-router");
}

#[laravel::test(app = crate::app::testing)]
async fn a_backlog_task_shows_its_full_record_and_readiness(app: Application) {
    let (s, project) = ready(&app).await;
    let (status, body) = create(
        &s,
        json!({"project_id": project, "title": "Add a table", "brief": "Draft.", "issue": 12, "deliverables": review()}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let task = &body["data"];
    assert_eq!(task["status"], "backlog");
    assert_eq!(task["parent_id"], Value::Null);
    assert_eq!(
        task["project"],
        json!({"id": project, "slug": "shop", "name": "shop", "code": "SHO"})
    );
    assert_eq!(task["issue"], 12);
    assert_eq!(task["needs_attention"], false);
    assert_eq!(task["attention"], Value::Null);
    assert_eq!(task["deliverables"], review());
    assert_eq!(task["subtasks"], json!([]));
    assert_eq!(task["ready_at"], Value::Null);
    assert!(task["created_at"].is_string() && task["updated_at"].is_string());
    let readiness = &task["todo_readiness"];
    assert_eq!(readiness["ready"], false);
    let codes: Vec<&str> = readiness["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["code"].as_str().unwrap())
        .collect();
    assert_eq!(
        codes,
        [
            "tasks.brief_invalid",
            "tasks.brief_invalid",
            "tasks.brief_invalid",
            "tasks.command_deliverable_required"
        ]
    );
    assert_eq!(show(&s, &task["id"]).await, *task);
}

#[laravel::test(app = crate::app::testing)]
async fn moving_to_todo_follows_the_todo_brief_contract(app: Application) {
    let (s, project) = ready(&app).await;
    let (_, body) = create(
        &s,
        json!({"project_id": project, "title": "Fix it", "brief": "Draft.", "deliverables": review()}),
    )
    .await;
    let id = body["data"]["id"].clone();

    let (status, body) = update(&s, &id, json!({"status": "todo"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&body), "tasks.brief_invalid");
    assert!(body["error"]["details"]["required_template"].is_string());

    let (status, body) = update(&s, &id, json!({"brief": READY, "status": "todo"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&body), "tasks.command_deliverable_required");
    // The refused move changed nothing.
    assert_eq!(show(&s, &id).await["brief"], "Draft.");

    let (status, body) = update(
        &s,
        &id,
        json!({"brief": READY, "deliverables": command(), "status": "todo"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = &body["data"];
    assert_eq!(task["status"], "todo");
    assert_eq!(task["todo_readiness"], Value::Null);
    assert!(task["ready_at"].is_string());

    // Out of backlog, the title and brief are fixed and only backlog and todo are set here.
    let (status, body) = update(&s, &id, json!({"title": "New"})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "tasks.not_in_backlog")
    );
    let (status, body) = update(&s, &id, json!({"status": "running"})).await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "tasks.status_move_refused"
        )
    );
    // A todo task's own deliverables still change, but never to a list without proof.
    let (status, body) = update(&s, &id, json!({"deliverables": review()})).await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "tasks.command_deliverable_required"
        )
    );
    let (status, _) = update(&s, &id, json!({"status": "backlog"})).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = update(&s, &id, json!({"driving_mode": "manual"})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed")
    );
    let (status, body) = update(&s, &id, json!({})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "tasks.update_required")
    );
}

#[laravel::test(app = crate::app::testing)]
async fn a_task_has_no_subtask_or_two_or_more(app: Application) {
    let (s, project) = ready(&app).await;
    let one = json!({"project_id": project, "title": "Split", "brief": READY, "status": "todo",
        "subtasks": [{"title": "a", "brief": "x"}]});
    let (status, body) = create(&s, one).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "tasks.one_subtask")
    );

    let (status, body) = create(
        &s,
        json!({"project_id": project, "title": "Split", "brief": READY, "deliverables": command(),
            "subtasks": [{"title": "a", "brief": "x"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let two = json!({"project_id": project, "title": "Split", "brief": READY, "status": "todo", "subtasks": [
        {"title": "First", "brief": "**Slice:** the table", "deliverables": command()},
        {"title": "Second", "brief": "**Slice:** the page", "deliverables": command()},
    ]});
    let (status, body) = create(&s, two).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let task = &body["data"];
    assert_eq!(task["deliverables"], Value::Null);
    let subtasks = task["subtasks"].as_array().unwrap();
    assert_eq!(subtasks.len(), 2);
    assert_eq!(subtasks[0]["position"], 1);
    assert_eq!(subtasks[1]["title"], "Second");
    assert_eq!(subtasks[1]["status"], "todo");
    assert_eq!(subtasks[1]["parent_id"], task["id"]);
    assert_eq!(subtasks[1]["deliverables"][0]["directory"], ".");

    // A subtask added after backlog follows the contract.
    let (status, body) = create(
        &s,
        json!({"parent_id": task["id"], "title": "Third", "brief": "no slice", "deliverables": command()}),
    )
    .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "tasks.brief_invalid")
    );
    let (status, body) = create(
        &s,
        json!({"parent_id": task["id"], "title": "Third", "brief": "**Slice:** more", "deliverables": command()}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["position"], 3);
    assert_eq!(body["data"]["project"]["slug"], "shop");

    // A todo subtask of a task out of backlog still moves within the todo tail; it is not deleted and its status
    // is the Gateway's.
    let third = body["data"]["id"].clone();
    let (status, body) = update(&s, &third, json!({"position": 1})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(show(&s, &task["id"]).await["subtasks"][0]["title"], "Third");
    let (status, body) = call(&s, Method::DELETE, &format!("{T}/{third}"), None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "tasks.not_in_backlog")
    );
    let (status, body) = update(&s, &third, json!({"status": "running"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[laravel::test(app = crate::app::testing)]
async fn subtasks_reorder_and_destroy_in_backlog(app: Application) {
    let (s, project) = ready(&app).await;
    let (_, body) = create(
        &s,
        json!({"project_id": project, "title": "Three", "brief": "Draft.", "subtasks": [
            {"title": "a", "brief": "x"}, {"title": "b", "brief": "x"}, {"title": "c", "brief": "x"},
        ]}),
    )
    .await;
    let task = body["data"].clone();
    let ids: Vec<Value> = task["subtasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].clone())
        .collect();
    let (status, _) = update(&s, &ids[2], json!({"position": 1, "title": "c!"})).await;
    assert_eq!(status, StatusCode::OK);
    let titles = |t: &Value| -> Vec<String> {
        t["subtasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| format!("{}{}", s["position"], s["title"].as_str().unwrap()))
            .collect()
    };
    assert_eq!(titles(&show(&s, &task["id"]).await), ["1c!", "2a", "3b"]);
    let (status, body) = update(&s, &ids[0], json!({"position": 9})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, body) = call(&s, Method::DELETE, &format!("{T}/{}", ids[1]), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["title"], "b");
    assert_eq!(titles(&show(&s, &task["id"]).await), ["1c!", "2a"]);

    let (status, body) = call(&s, Method::DELETE, &format!("{T}/{}", task["id"]), None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "tasks.not_a_subtask")
    );
    let (status, body) = call(&s, Method::GET, &format!("{T}/999"), None).await;
    assert_eq!((status, code(&body)), (StatusCode::NOT_FOUND, "not_found"));
}

#[laravel::test(app = crate::app::testing)]
async fn own_deliverables_and_subtasks_exclude_each_other(app: Application) {
    let (s, project) = ready(&app).await;
    let (_, body) = create(
        &s,
        json!({"project_id": project, "title": "Own", "brief": "Draft.", "deliverables": command()}),
    )
    .await;
    let id = body["data"]["id"].clone();
    let (status, body) = create(&s, json!({"parent_id": id, "title": "Sub", "brief": "x"})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "tasks.own_work")
    );
    // An empty list of its own gives way to the first subtask.
    let (status, _) = update(&s, &id, json!({"deliverables": []})).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = create(&s, json!({"parent_id": id, "title": "Sub", "brief": "x"})).await;
    assert_eq!(status, StatusCode::CREATED);
    let task = show(&s, &id).await;
    assert_eq!(task["deliverables"], Value::Null);
    assert_eq!(task["subtasks"].as_array().unwrap().len(), 1);
    let (status, body) = update(&s, &id, json!({"deliverables": command()})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "tasks.deliverables_locked")
    );
}

#[laravel::test(app = crate::app::testing)]
async fn create_checks_every_field(app: Application) {
    let (s, project) = ready(&app).await;
    let (status, body) = create(
        &s,
        json!({"project_id": "x", "title": " ", "status": "running", "mode": "automatic",
            "deliverables": [{"id": "Bad", "type": "file", "description": "d"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&body), "validation_failed");
    let fields = body["error"]["details"]["fields"].as_object().unwrap();
    for field in [
        "project_id",
        "title",
        "brief",
        "status",
        "mode",
        "deliverables.0.id",
        "deliverables.0.path",
        "deliverables.0.change",
    ] {
        assert!(fields.contains_key(field), "{field}: {body}");
    }
    let (status, body) = create(&s, json!({"project_id": 999, "title": "t", "brief": "b"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Project 999 not found")
    );
    db::sql("UPDATE projects SET source_access = 'gh_cli' WHERE id = ?1")
        .unwrap()
        .bind(project)
        .statement()
        .await
        .unwrap();
    let (status, body) = create(
        &s,
        json!({"project_id": project, "title": "t", "brief": "b"}),
    )
    .await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "tasks.github_app_required"
        )
    );
}

#[laravel::test(app = crate::app::testing)]
async fn the_list_filters_on_project_status_and_needs_attention_and_pages(app: Application) {
    let (s, project) = ready(&app).await;
    let mut ids = Vec::new();
    for title in ["one", "two", "three"] {
        let (_, body) = create(
            &s,
            json!({"project_id": project, "title": title, "brief": "b"}),
        )
        .await;
        ids.push(body["data"]["id"].as_i64().unwrap());
    }
    db::sql(
        "UPDATE tasks SET attention_reason = 'turn_failed', attention_message = 'The turn failed.',
             attention_since = '2026-12-07 10:00:00.000+00:00' WHERE id = ?1",
    )
    .unwrap()
    .bind(ids[1])
    .statement()
    .await
    .unwrap();

    let (status, body) = call(&s, Method::GET, &format!("{T}?needs_attention=true"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["data"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], ids[1]);
    assert_eq!(rows[0]["needs_attention"], true);
    assert_eq!(
        rows[0]["attention"],
        json!({"reason": "turn_failed", "message": "The turn failed.", "since": "2026-12-07T10:00:00Z"})
    );
    let (_, body) = call(&s, Method::GET, &format!("{T}?needs_attention=false"), None).await;
    assert_eq!(body["data"].as_array().unwrap().len(), 2);

    let (_, page) = call(
        &s,
        Method::GET,
        &format!("{T}?project_id={project}&status=backlog&limit=2"),
        None,
    )
    .await;
    let first: Vec<i64> = page["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    assert_eq!(first, [ids[2], ids[1]]);
    let cursor = page["meta"]["next_cursor"].as_str().unwrap();
    let (_, next) = call(
        &s,
        Method::GET,
        &format!("{T}?limit=2&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(next["data"][0]["id"], ids[0]);
    assert_eq!(next["meta"]["next_cursor"], Value::Null);

    let (_, none) = call(&s, Method::GET, &format!("{T}?status=todo"), None).await;
    assert_eq!(none["data"], json!([]));
    let (status, body) = call(&s, Method::GET, &format!("{T}?status=settling"), None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed")
    );
}

#[laravel::test(app = crate::app::testing)]
async fn task_orchestration_is_a_project_setting_of_the_extension(app: Application) {
    let (s, _) = ready(&app).await;
    let p = "/api/v1/projects/shop";
    let (_, body) = call(&s, Method::GET, p, None).await;
    assert_eq!(
        body["data"]["task_orchestration"],
        json!({"implementer_agent": "per_subtask", "reviewer_agent": "per_task_group"})
    );
    let (status, body) = call(
        &s,
        Method::PATCH,
        p,
        Some(json!({"task_orchestration": {"reviewer_agent": "per_subtask"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["task_orchestration"],
        json!({"implementer_agent": "per_subtask", "reviewer_agent": "per_subtask"})
    );
    let (status, body) = call(
        &s,
        Method::PATCH,
        p,
        Some(json!({"task_orchestration": {"reviewer_agent": "per_turn"}})),
    )
    .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed")
    );
    // A Project field and the setting change together.
    let (status, body) = call(
        &s,
        Method::PATCH,
        p,
        Some(json!({"name": "Shop", "task_orchestration": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "Shop");
    assert_eq!(
        body["data"]["task_orchestration"]["reviewer_agent"],
        "per_task_group"
    );

    // While the switch is off the setting is hidden and refused.
    db::extensions::set("tasks", false).await.unwrap();
    let (_, body) = call(&s, Method::GET, p, None).await;
    assert!(body["data"].get("task_orchestration").is_none(), "{body}");
    let (status, body) = call(
        &s,
        Method::PATCH,
        p,
        Some(json!({"task_orchestration": null})),
    )
    .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "extension.disabled")
    );
}

#[laravel::test(app = crate::app::testing)]
async fn a_project_with_open_tasks_stays_and_one_without_takes_its_history(app: Application) {
    let (s, project) = ready(&app).await;
    let (_, body) = create(
        &s,
        json!({"project_id": project, "title": "Open", "brief": "b", "subtasks": [
            {"title": "a", "brief": "x"}, {"title": "b", "brief": "x"}]}),
    )
    .await;
    let id = body["data"]["id"].as_i64().unwrap();
    let (status, body) = call(
        &s,
        Method::PATCH,
        "/api/v1/projects/shop",
        Some(json!({"task_orchestration": {"reviewer_agent": "per_subtask"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The hook runs whatever the switch says.
    db::extensions::set("tasks", false).await.unwrap();
    let (status, body) = call(&s, Method::DELETE, "/api/v1/projects/shop", None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "project.has_task_groups")
    );
    db::sql("UPDATE tasks SET status = 'cancelled' WHERE id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    let (status, body) = call(&s, Method::DELETE, "/api/v1/projects/shop", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for sql in [
        "SELECT COUNT(*) FROM tasks",
        "SELECT COUNT(*) FROM task_project_settings",
    ] {
        assert_eq!(
            db::sql(sql).unwrap().scalar::<i64>().await.unwrap(),
            Some(0),
            "{sql}"
        );
    }
}

async fn tool(s: &TestState, name: &str, arguments: Value) -> (Value, bool) {
    let res = s
        .app
        .request(Method::POST, "/mcp")
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}}))
        .await;
    let reply: Value = serde_json::from_str(&res.text()).unwrap();
    assert_eq!(res.status(), StatusCode::OK, "{name}: {reply}");
    let result = &reply["result"];
    (
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap(),
        result["isError"].as_bool().unwrap(),
    )
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn the_mcp_tools_answer_the_api_json(app: Application) {
    let (s, project) = ready(&app).await;
    let (created, error) = tool(
        &s,
        "task-create",
        json!({"project_id": project, "title": "Tool", "brief": "b", "deliverables": command()}),
    )
    .await;
    assert!(!error, "{created}");
    let id = created["data"]["id"].clone();
    let (shown, _) = tool(&s, "task-show", json!({"task": id})).await;
    assert_eq!(shown, created);
    let (listed, _) = tool(&s, "task-list", json!({"project_id": project})).await;
    assert_eq!(listed["data"][0], created["data"]);
    assert_eq!(listed["meta"]["next_cursor"], Value::Null);
    let (filtered, error) = tool(&s, "task-list", json!({"needs_attention": true})).await;
    assert!(!error, "{filtered}");
    assert_eq!(filtered["data"], json!([]));
    let (updated, _) = tool(&s, "task-update", json!({"task": id, "title": "Renamed"})).await;
    assert_eq!(updated["data"]["title"], "Renamed");
    let (refused, error) = tool(&s, "task-destroy", json!({"task": id})).await;
    assert!(error);
    assert_eq!(refused["status"], 409);
    assert_eq!(refused["error"]["code"], "tasks.not_a_subtask");
}
