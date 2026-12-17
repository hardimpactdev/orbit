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
static CHECK_CANCELLED: tokio::sync::Notify = tokio::sync::Notify::const_new();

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
    let mut shown = show(&s, &task["id"]).await;
    assert_eq!(
        shown.as_object_mut().unwrap().remove("hub").unwrap(),
        json!({
            "power": "unknown", "setup": "unknown", "station": "unknown", "available_actions": ["cancel"],
            "review_approval_id": null,
        })
    );
    assert_eq!(shown, *task);
    update(
        &s,
        &task["id"],
        json!({"brief": READY, "deliverables": command()}),
    )
    .await;
    let ready = show(&s, &task["id"]).await;
    assert_eq!(ready["todo_readiness"]["ready"], true);
    assert_eq!(
        ready["hub"]["available_actions"],
        json!(["move_to_todo", "cancel"])
    );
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
async fn tasks_check_is_internal_but_its_project_command_can_be_set_and_cleared(app: Application) {
    let (s, _) = ready(&app).await;
    let project = "/api/v1/projects/shop";
    let (_, body) = call(&s, Method::GET, project, None).await;
    assert_eq!(body["data"].get("task_check"), Some(&Value::Null));
    for (command, expected) in [
        (json!("composer check"), StatusCode::OK),
        (json!(" "), StatusCode::UNPROCESSABLE_ENTITY),
        (Value::Null, StatusCode::OK),
    ] {
        let (status, body) = call(
            &s,
            Method::PATCH,
            project,
            Some(json!({"task_check": command})),
        )
        .await;
        assert_eq!(status, expected, "{body}");
        if status == StatusCode::OK {
            assert_eq!(body["data"].get("task_check"), Some(&command));
        }
    }
    for path in ["check", "check/cancel"] {
        let (status, body) = call(&s, Method::POST, &format!("{T}/1/{path}"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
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

async fn assert_recovery(s: &TestState, task: &Value) {
    let (shown, error) = tool(s, "task-show", json!({"task": task})).await;
    assert!(!error, "{shown}");
    assert_eq!(shown["data"], show(s, task).await);
    let (listed, error) = tool(s, "task-list", json!({})).await;
    assert!(!error, "{listed}");
    let (status, http) = call(s, Method::GET, T, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed, http);
    assert!(listed["data"].as_array().unwrap().contains(&shown["data"]));
    assert_eq!(shown["data"]["hub"]["station"], "unknown");
    assert_eq!(
        shown["data"]["hub"]["available_actions"],
        json!(["start", "cancel"])
    );
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn task_recovery_before_a_conversation_requires_authority_and_instance_identity(
    app: Application,
) {
    let (s, project) = ready(&app).await;
    let task = todo_task(&s, project).await;
    let id = task.as_i64().unwrap();
    let now = chrono::Utc::now();
    let instance = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: crate::api::tests::SERVING_NODE.into(),
            worker_node: None,
            name: "work".into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::new(),
        },
        now,
    )
    .await
    .unwrap();
    db::instances::restrict_guest(instance.id).await.unwrap();
    db::instances::set_status(instance.id, "active", now)
        .await
        .unwrap();
    db::sql("UPDATE tasks SET status = 'running' WHERE id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    assert_eq!(show(&s, &task).await["hub"]["available_actions"], json!([]));
    db::sql("INSERT INTO task_instances (task_id, name, instance_id) VALUES (?1, 'work', ?2)")
        .unwrap()
        .bind(id)
        .bind(instance.id)
        .statement()
        .await
        .unwrap();
    assert_recovery(&s, &task).await;
    db::sql("UPDATE task_instances SET name = 'other' WHERE task_id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    assert_eq!(show(&s, &task).await["hub"]["available_actions"], json!([]));
    db::insert_node("outsider", "10.44.0.81", &[], now)
        .await
        .unwrap();
    db::access::set_address("outsider", Some("10.44.0.81"))
        .await
        .unwrap();
    for (method, suffix) in [(Method::GET, ""), (Method::POST, "/cancel")] {
        let response = s
            .app
            .request(method, format!("{T}/{task}{suffix}"))
            .with_ip(std::net::Ipv4Addr::new(10, 44, 0, 81))
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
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
    assert_eq!(shown["data"], show(&s, &id).await);
    assert_eq!(shown["data"]["hub"]["available_actions"], json!(["cancel"]));
    let (listed, _) = tool(&s, "task-list", json!({"project_id": project})).await;
    assert_eq!(listed["data"][0], shown["data"]);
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

async fn lifecycle_done(
    app: &Application,
    operation: &Value,
    kind: &str,
) -> orbit_extension::OperationFacts {
    assert_eq!(operation["kind"], kind, "{operation}");
    let id = operation["id"].as_str().unwrap().parse().unwrap();
    app.resolve::<dyn orbit_extension::Host>()
        .await
        .wait_operation(id, std::time::Duration::from_secs(10))
        .await
        .unwrap()
}

async fn last_check() -> uuid::Uuid {
    db::sql("SELECT id FROM operations WHERE kind = 'tasks.check' ORDER BY rowid DESC LIMIT 1")
        .unwrap()
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap()
        .parse()
        .unwrap()
}

async fn settle_check(app: &Application, id: uuid::Uuid) -> db::Operation {
    app.resolve::<dyn orbit_extension::Host>()
        .await
        .wait_operation(id, std::time::Duration::from_secs(10))
        .await
        .unwrap();
    db::get_operation(id).await.unwrap().unwrap()
}

/// Waits for any background `park::schedule` attempt (and its refused `instance.sleep_frozen`
/// Operation, if started) to settle so subsequent pull-count assertions and synchronous steps
/// observe an awake, unlocked Instance.
async fn settle_refused_park(app: &Application, instance: i64) {
    crate::extensions::settle_background().await;
    if let Ok(Some(op)) =
        db::latest_instance_operation(instance, orbit_proto::action::INSTANCE_SLEEP_FROZEN).await
        && matches!(op.status, db::Status::Queued | db::Status::Running)
    {
        let _ = app
            .resolve::<dyn orbit_extension::Host>()
            .await
            .wait_operation(op.id, std::time::Duration::from_secs(10))
            .await;
    }
}

async fn tasks_check_gate(app: &Application, s: &TestState, project: i64, node: &str) {
    use orbit_proto::{
        action,
        conn::{Event, Observation, ReceiptFile},
        rpc::{self, Call},
    };

    const CANDIDATE: &str = "fedcba9876543210fedcba9876543210fedcba98";
    let agent = s.bus.agent().unwrap();
    for (command, expected) in [
        ("composer check", db::Status::Succeeded),
        ("exit 7", db::Status::Failed),
        ("missing candidate", db::Status::Failed),
        ("sleep 600", db::Status::Cancelled),
    ] {
        let (status, config) = call(
            s,
            Method::PATCH,
            "/api/v1/projects/shop",
            Some(json!({"task_check": command})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{config}");
        assert_eq!(config["data"]["task_check"], command);
        let (status, body) = create(s, json!({
            "project_id": project, "title": "Checked delivery", "status": "todo", "brief": READY,
            "deliverables": self::command(),
        })).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let task = &body["data"]["id"];
        let (status, start) = call(s, Method::POST, &format!("{T}/{task}/start"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{start}");
        assert_eq!(
            lifecycle_done(app, &start["data"], "tasks.provision")
                .await
                .status,
            orbit_extension::OperationStatus::Succeeded
        );
        let instance = show(s, task).await["instance_id"].as_u64().unwrap();
        let turns = || {
            agent
                .runs()
                .into_iter()
                .filter(|r| r.kind == rpc::kind::TASK_TURN && r.params["instance_id"] == instance)
                .collect::<Vec<_>>()
        };
        let initial = turns().pop().unwrap();
        let delivery = Observation {
            instance_id: instance,
            event_id: format!("delivery-{instance}"),
            thread_id: format!("agent-{instance}"),
            project_id: "project".into(),
            delegated: false,
            occurred_at: chrono::Utc::now(),
            initial: false,
            event: Event::TurnFinished {
                run_id: initial.params["request_id"].as_str().unwrap().into(),
            },
        };
        let receipt = ReceiptFile::Present(
            json!({
                "candidate_commit": CANDIDATE,
                "check_results": [{"command": "echo self-report", "status": "passed"}],
                "verification_summary": "The implementer reports success.",
            })
            .to_string(),
        );
        agent.hold_kind(action::INSTANCE_CHECK);
        let run = initial.params["request_id"].as_str().unwrap();
        for _ in 0..2 {
            crate::api::tests::finish_run(node, &delivery, run, receipt.clone()).await;
        }
        agent.wait_for_held_receipt().await;
        let check_id = last_check().await;
        assert_eq!(
            db::get_operation(check_id).await.unwrap().unwrap().status,
            db::Status::Running
        );
        let orders: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::INSTANCE_CHECK && r.params["instance_id"] == instance)
            .collect();
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].node, node);
        let branch = db::instances::get(i64::try_from(instance).unwrap())
            .await
            .unwrap()
            .unwrap()
            .branch
            .expect("a task instance follows its task branch");
        assert_eq!(
            orders[0].params,
            json!({
                "instance_id": instance, "candidate_commit": CANDIDATE,
                "application": "/srv/workspace", "command": command, "branch": branch,
            })
        );
        assert_eq!(turns().len(), 1);
        assert_eq!(show(s, task).await["status"], "running");

        let path = format!("{T}/{task}/cancel");
        if expected == db::Status::Cancelled {
            let (status, cancel) = call(s, Method::POST, &path, None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{cancel}");
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                CHECK_CANCELLED.notified(),
            )
            .await
            .unwrap();
            assert!(
                db::instances::get(i64::try_from(instance).unwrap())
                    .await
                    .unwrap()
                    .is_some()
            );
            assert_eq!(agent.runs().last().unwrap().kind, rpc::CancelOrder::KIND);
            assert_eq!(
                agent.runs().last().unwrap().params,
                json!({"id": orders[0].order, "kind": action::INSTANCE_CHECK})
            );
            s.bus.release_held();
            assert_eq!(settle_check(app, check_id).await.status, expected);
            assert_eq!(
                lifecycle_done(app, &cancel["data"], "tasks.cancel")
                    .await
                    .status,
                orbit_extension::OperationStatus::Succeeded
            );
            assert_eq!(show(s, task).await["status"], "cancelled");
            assert_eq!(turns().len(), 1);
            continue;
        }

        s.bus.release_held();
        let check = settle_check(app, check_id).await;
        assert_eq!(check.status, expected);
        let turns = turns();
        let shown = show(s, task).await;
        match command {
            "composer check" => {
                assert_eq!(shown["status"], "reviewing");
                assert_eq!(turns.len(), 2);
                assert_eq!(turns[1].params["target"]["type"], "new");
                let (_, agents) = call(s, Method::GET, &format!("{T}/{task}/agents"), None).await;
                assert!(agents["data"].as_array().unwrap().iter().any(|agent| {
                    agent["role"] == "reviewer"
                        && agent["conn"]["thread_id"] == format!("reviewer-{instance}")
                }));
                let prompt = turns[1].params["prompt"].as_str().unwrap();
                assert!(
                    prompt.contains(&format!("Independently review checked commit {CANDIDATE}"))
                );
            }
            "exit 7" => {
                assert_eq!(shown["status"], "running");
                assert_eq!(check.error_code.as_deref(), Some("tasks.check_failed"));
                assert_eq!(turns.len(), 2);
                assert_eq!(turns[1].params["target"]["thread_id"], delivery.thread_id);
                let prompt = turns[1].params["prompt"].as_str().unwrap();
                assert!(
                    prompt.contains("exited with code 7") && prompt.contains("assertion failed")
                );
            }
            "missing candidate" => {
                assert_eq!(turns.len(), 1);
                assert_eq!(shown["attention"]["reason"], "check_failed");
                settle_refused_park(app, i64::try_from(instance).unwrap()).await;
            }
            _ => unreachable!(),
        }
        let (status, cancel) = call(s, Method::POST, &path, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{cancel}");
        assert_eq!(
            lifecycle_done(app, &cancel["data"], "tasks.cancel")
                .await
                .status,
            orbit_extension::OperationStatus::Succeeded
        );
    }
}

#[laravel::test(app = crate::app::testing)]
async fn task_lifecycle_checks_admission_and_retries_cancellation_without_a_container(
    app: Application,
) {
    use orbit_extension::OperationStatus;

    let (s, project) = ready(&app).await;
    let (_, body) = create(
        &s,
        json!({"project_id": project, "title": "Plan", "brief": "Draft"}),
    )
    .await;
    let id = &body["data"]["id"];
    for (action, expected) in [
        ("start", "tasks.not_ready"),
        ("complete", "tasks.not_completable"),
    ] {
        let (status, body) = call(&s, Method::POST, &format!("{T}/{id}/{action}"), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(code(&body), expected);
    }
    for _ in 0..2 {
        let (status, body) = call(&s, Method::POST, &format!("{T}/{id}/cancel"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = lifecycle_done(&app, &body["data"], "tasks.cancel").await;
        assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
        assert_eq!(show(&s, id).await["status"], "cancelled");
    }
}

async fn provisions() -> i64 {
    db::sql("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.provision'")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

/// The newest `tasks.provision` Operation.
async fn last_provision() -> db::Operation {
    let id = db::sql(
        "SELECT id FROM operations WHERE kind = 'tasks.provision' ORDER BY rowid DESC LIMIT 1",
    )
    .unwrap()
    .scalar::<String>()
    .await
    .unwrap()
    .unwrap();
    db::get_operation(id.parse().unwrap())
        .await
        .unwrap()
        .unwrap()
}

/// Waits until every copy-admission signal sent so far was handled, then until no start, cancel or resume holds the
/// task, so the resume a signal started has ended.
async fn task_settled(app: &Application, task: &Value) {
    orbit_gateway_core::extensions::copy_admission_signals_settled().await;
    let host = app.resolve::<dyn orbit_extension::Host>().await;
    drop(host.lock("tasks", &task.to_string()).await.unwrap());
}

const C1: &str = "1111111111111111111111111111111111111111";
const C2: &str = "2222222222222222222222222222222222222222";
const C3: &str = "3333333333333333333333333333333333333333";

/// The tasks extension on, an app-dev node, and Project `slug`'s active default with seed `C1`. Answers the default
/// and its Project.
///
/// The Project and its tasks are numbered from `ids + 1` ([`ids_from`]): resume workers are keyed by task ID in the
/// test process, so each resume test takes its own range and a parallel test's task never shares one of its IDs.
async fn waiting_fixture(s: &TestState, slug: &str, ids: i64) -> (i64, i64) {
    for extension in ["ai-router", "tasks"] {
        let path = format!("/api/v1/extensions/{extension}/enable");
        let (status, body) = call(s, Method::POST, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    ids_from(ids, "project").await;
    ids_from(ids, "task").await;
    let now = chrono::Utc::now();
    db::insert_node("dev", "10.44.0.5", &["app-dev".into()], now)
        .await
        .unwrap();
    db::set_role("dev", "app-dev", "active", now).await.unwrap();
    let default =
        orbit_gateway_test_support::instance_on("dev", slug, "laravel-app", "active").await;
    db::instances::set_seed(default, &format!("seed-{C1}"), C1, now)
        .await
        .unwrap();
    let project = db::instances::get(default)
        .await
        .unwrap()
        .unwrap()
        .project_id;
    assert_eq!(project, ids + 1, "the resume test's own Project ID");
    (default, project)
}

async fn todo_task(s: &TestState, project: i64) -> Value {
    let (status, body) = create(
        s,
        json!({"project_id": project, "title": "Fix", "status": "todo", "brief": READY, "deliverables": command()}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["id"].clone()
}

async fn start_task(app: &Application, s: &TestState, id: &Value, body: Option<Value>) -> Value {
    let (status, body) = call(s, Method::POST, &format!("{T}/{id}/start"), body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(app, &body["data"], "tasks.provision").await;
    assert_eq!(
        done.status,
        orbit_extension::OperationStatus::Succeeded,
        "{done:?}"
    );
    db::get_operation(done.id)
        .await
        .unwrap()
        .unwrap()
        .result
        .unwrap()
}

async fn reserved(id: &Value) -> Option<String> {
    db::sql("SELECT name FROM task_instances WHERE task_id = ?1")
        .unwrap()
        .bind(id.as_i64().unwrap())
        .scalar::<String>()
        .await
        .unwrap()
}

/// Asserts the task still waits on a requested start, with no attention.
async fn still_waiting(s: &TestState, id: &Value) {
    let task = show(s, id).await;
    assert_eq!(task["status"], "todo", "{task}");
    assert_eq!(
        task["start_waiting"]["code"], "instance.default_seed_in_flight",
        "{task}"
    );
    assert_eq!(task["needs_attention"], false, "{task}");
}

/// Asserts the resumed start cloned the reserved name; no node answers the copy, so the request ends with
/// `start_failed` and is not retried.
async fn resumed_into_failed_copy(s: &TestState, project: i64, id: &Value, name: &str) {
    assert!(
        db::instances::by_name(project, name)
            .await
            .unwrap()
            .is_some(),
        "the resumed start cloned the reserved name"
    );
    let task = show(s, id).await;
    assert_eq!(task["start_waiting"], Value::Null, "{task}");
    assert_eq!(task["attention"]["reason"], "start_failed", "{task}");
}

/// A deploy of the default that holds it, as an admitted `instance.deploy` does.
async fn running_deploy(default: i64) -> db::Operation {
    crate::operations::record(
        "dev",
        crate::operations::instances::DEPLOY,
        json!({"instance_id": default}),
    )
    .await
    .unwrap()
}

/// Ends `deploy` as `instance.deploy` does: its history row, the seed it took, then the Operation's outcome.
async fn deploy_ends(default: i64, deploy: &db::Operation, commit: &str, succeeded: bool) {
    use crate::db::deployments as ddb;
    let operation = deploy.id.to_string();
    ddb::open(
        &ddb::Start {
            instance_id: default,
            operation: &operation,
            kind: ddb::kind::DEPLOY,
            origin: ddb::origin::AUTOMATIC,
            branch: Some("main"),
            commit: Some(commit),
            from_commit: Some(C1),
        },
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let finish = ddb::Finish {
        succeeded,
        failed_step: (!succeeded).then(|| "steps".into()),
        error_code: (!succeeded).then(|| "deployment.step_failed".into()),
        ..ddb::Finish::default()
    };
    ddb::finish(&operation, &finish, chrono::Utc::now())
        .await
        .unwrap();
    if succeeded {
        db::instances::set_seed(
            default,
            &format!("seed-{commit}"),
            commit,
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    }
    let mut done = deploy.clone();
    done.status = if succeeded {
        db::Status::Succeeded
    } else {
        db::Status::Failed
    };
    db::finish_operation(&done).await.unwrap();
}

/// A start refused because the default is refreshing waits without a lock, survives a restart, ignores untouched
/// and cancelled tasks, and resumes on the signal the deploy's end sends; a different failure then ends the request.
#[laravel::test(app = crate::app::testing)]
async fn a_start_waits_for_the_default_refresh_and_resumes_once(app: Application) {
    use orbit_extension::OperationStatus;

    let s = state(&app).await;
    let (default, project) = waiting_fixture(&s, "refresh", 1000).await;
    let deploy = running_deploy(default).await;
    let (waiting, untouched, cancelled) = (
        todo_task(&s, project).await,
        todo_task(&s, project).await,
        todo_task(&s, project).await,
    );

    // The start waits: its Operation succeeds, names the wait, and leaves the task todo without a lock.
    let result = start_task(&app, &s, &waiting, Some(json!({"max_requests": 7}))).await;
    assert_eq!(
        result["waiting"]["code"], "instance.default_seed_in_flight",
        "{result}"
    );
    still_waiting(&s, &waiting).await;
    let task = show(&s, &waiting).await;
    assert_eq!(task["instance_id"], Value::Null);
    let since = task["start_waiting"]["since"].clone();
    assert_eq!(task["hub"]["available_actions"], json!(["start", "cancel"]));
    let name = reserved(&waiting).await.unwrap();
    let (status, body) = update(&s, &waiting, json!({"status": "backlog"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "tasks.provisioning");

    // A repeated start is admitted, keeps the one reserved copy and the first wait time.
    start_task(&app, &s, &waiting, None).await;
    assert_eq!(reserved(&waiting).await.as_deref(), Some(name.as_str()));
    assert_eq!(show(&s, &waiting).await["start_waiting"]["since"], since);

    // A waiting start that is cancelled is gone for good.
    start_task(&app, &s, &cancelled, None).await;
    let (status, body) = call(&s, Method::POST, &format!("{T}/{cancelled}/cancel"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(&app, &body["data"], "tasks.cancel").await;
    assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
    assert_eq!(reserved(&cancelled).await, None);
    assert_eq!(provisions().await, 3);

    // At Gateway start the requested start tries once more; the deploy still runs, so it keeps waiting.
    crate::extensions::reconcile_runtime("tasks").await;
    task_settled(&app, &waiting).await;
    assert_eq!(provisions().await, 4);
    still_waiting(&s, &waiting).await;
    // The resumed Operation records its result like a requested start.
    let resumed = last_provision().await;
    assert_eq!(resumed.status, db::Status::Succeeded, "{resumed:?}");
    let result = resumed.result.unwrap();
    assert_eq!(result["task_id"], waiting, "{result}");
    assert_eq!(
        result["waiting"]["code"], "instance.default_seed_in_flight",
        "{result}"
    );

    // The deploy ends (automatic deployment is off): its signal resumes only the requested start.
    deploy_ends(default, &deploy, C2, true).await;
    task_settled(&app, &waiting).await;
    assert_eq!(provisions().await, 5);
    resumed_into_failed_copy(&s, project, &waiting, &name).await;
    let resumed = last_provision().await;
    assert_eq!(resumed.status, db::Status::Failed, "{resumed:?}");
    assert_eq!(
        resumed.error_code.as_deref(),
        Some("tasks.instance_operation_failed")
    );
    // A later signal neither retries the failure nor picks up a task nobody started.
    db::instances::set_auto_deploy(default, true, 0, chrono::Utc::now())
        .await
        .unwrap();
    task_settled(&app, &waiting).await;
    assert_eq!(provisions().await, 5);
    let untouched = show(&s, &untouched).await;
    assert_eq!(untouched["status"], "todo");
    assert_eq!(untouched["start_waiting"], Value::Null);
    assert_eq!(reserved(&untouched["id"]).await, None);
}

fn task_source_app() -> Application {
    crate::app::testing_with(|state| {
        state.github_api = "https://api.github.test".into();
    })
}

/// Under automatic deployment the deploy's own signal comes before the tick that reads the branch again: the start
/// re-parks as catching up, and the tick's `up_to_date` reopens it. A later merge whose automatic deploy fails keeps a
/// new start waiting through every tick, and the deploy that recovers resumes it; no failure is retried.
#[laravel::test(app = task_source_app)]
async fn automatic_deployment_ticks_reopen_waiting_starts(app: Application) {
    use crate::operations::auto_deploy::tick_one_at;
    use laravel::http::client;

    let s = state(&app).await;
    let (default, project) = waiting_fixture(&s, "shop", 2000).await;
    orbit_gateway_test_support::github::store_app(orbit_gateway_test_support::github::TEST_KEY)
        .await;
    let token = || {
        json!({
            "token": "ghs_contents",
            "expires_at": (chrono::Utc::now() + chrono::Duration::minutes(59)).to_rfc3339(),
            "permissions": {"contents": "read", "metadata": "read"},
        })
    };
    let head = |sha: &str| json!({"object": {"sha": sha, "type": "commit"}});
    let _http = client::fake()
        .with(
            "api.github.test/repos/a/shop/installation",
            json!({"id": 8}),
        )
        .with("api.github.test/app/installations/8/access_tokens", token())
        .with(
            "api.github.test/repos/a/shop/git/ref/heads/main",
            client::sequence()
                .push(head(C2))
                .push(head(C3))
                .push(head(C3)),
        )
        .with(
            "api.github.test/repos/a/shop/compare/*",
            json!({"status": "ahead"}),
        )
        .with(
            "api.github.test/repos/a/shop/commits?*",
            json!([{"sha": C3, "parents": [{"sha": C2}]}, {"sha": C2, "parents": [{"sha": C1}]}]),
        );
    db::instances::set_auto_deploy(default, true, 0, chrono::Utc::now())
        .await
        .unwrap();
    let tick = || async {
        let i = db::instances::get(default).await.unwrap().unwrap();
        tick_one_at(&s, &i, chrono::Utc::now()).await.unwrap();
        db::instances::get(default)
            .await
            .unwrap()
            .unwrap()
            .auto_deploy
            .state
            .unwrap()["result"]
            .clone()
    };

    // Merge C2: the tick's admitted deploy runs (held here, so it can succeed without a node).
    let deploy = running_deploy(default).await;
    db::instances::set_auto_deploy_state(
        default,
        &json!({"result": "deploying", "commit": C2}),
        true,
    )
    .await
    .unwrap();
    let first = todo_task(&s, project).await;
    start_task(&app, &s, &first, None).await;
    let name = reserved(&first).await.unwrap();
    still_waiting(&s, &first).await;

    // The deploy's signal wins: the tick still says `deploying`, so the start re-parks as catching up.
    deploy_ends(default, &deploy, C2, true).await;
    task_settled(&app, &first).await;
    assert_eq!(provisions().await, 2);
    still_waiting(&s, &first).await;
    let parked = last_provision().await.result.unwrap();
    assert_eq!(parked["task_id"], first, "{parked}");
    assert_eq!(
        parked["waiting"]["code"], "instance.default_seed_in_flight",
        "{parked}"
    );

    // The tick reads the branch again: `up_to_date` is a public change, and its signal resumes the start.
    assert_eq!(tick().await, "up_to_date");
    task_settled(&app, &first).await;
    assert_eq!(provisions().await, 3);
    resumed_into_failed_copy(&s, project, &first, &name).await;

    // Merge C3: the tick admits a real deploy, which fails on the silent node.
    let second = todo_task(&s, project).await;
    let started = tick().await;
    assert_eq!(started, "started", "the tick deploys the new head");
    let op = db::sql(
        "SELECT id FROM operations WHERE kind = 'instance.deploy' ORDER BY rowid DESC LIMIT 1",
    )
    .unwrap()
    .scalar::<String>()
    .await
    .unwrap()
    .unwrap();
    start_task(&app, &s, &second, None).await;
    let name = reserved(&second).await.unwrap();
    app.resolve::<dyn orbit_extension::Host>()
        .await
        .wait_operation(op.parse().unwrap(), std::time::Duration::from_secs(10))
        .await
        .unwrap();
    task_settled(&app, &second).await;
    still_waiting(&s, &second).await;
    // Ticks after the failure change their public result, and the failed refresh keeps the start waiting.
    let after_failure = tick().await;
    assert_ne!(after_failure, "started");
    task_settled(&app, &second).await;
    still_waiting(&s, &second).await;
    // Every resume after the failure re-parked: the failed refresh is never bypassed.
    let parked = last_provision().await.result.unwrap();
    assert_eq!(parked["task_id"], second, "{parked}");
    assert_eq!(
        parked["waiting"]["code"], "instance.default_seed_in_flight",
        "{parked}"
    );
    assert!(
        db::instances::by_name(project, &name)
            .await
            .unwrap()
            .is_none()
    );

    // A deploy of the default that succeeds recovers the seed, and its signal resumes the start.
    let deploy = running_deploy(default).await;
    deploy_ends(default, &deploy, C3, true).await;
    task_settled(&app, &second).await;
    resumed_into_failed_copy(&s, project, &second, &name).await;
    // The first task's failure was never retried.
    assert_eq!(
        show(&s, &first).await["attention"]["reason"],
        "start_failed"
    );
}

/// The tick may report the seed current before the deploy's holds are released: that signal re-parks the start as
/// refreshing, and the deploy's end resumes it. A signal that comes while a start still holds its task, before the
/// wait is recorded, is not lost: the resume waits for the task and reads it again.
#[laravel::test(app = crate::app::testing)]
async fn reversed_timing_and_a_signal_during_the_refusal_still_resume(app: Application) {
    let s = state(&app).await;
    let (default, project) = waiting_fixture(&s, "reverse", 3000).await;
    db::instances::set_auto_deploy(default, true, 0, chrono::Utc::now())
        .await
        .unwrap();
    let deploy = running_deploy(default).await;
    db::instances::set_auto_deploy_state(
        default,
        &json!({"result": "deploying", "commit": C2}),
        true,
    )
    .await
    .unwrap();
    let waiting = todo_task(&s, project).await;
    start_task(&app, &s, &waiting, None).await;
    let name = reserved(&waiting).await.unwrap();

    // The tick turns `up_to_date` while the deploy still holds the default: admission still refuses.
    db::instances::set_seed(default, &format!("seed-{C2}"), C2, chrono::Utc::now())
        .await
        .unwrap();
    db::instances::set_auto_deploy_state(
        default,
        &json!({"result": "up_to_date", "commit": C2}),
        true,
    )
    .await
    .unwrap();
    task_settled(&app, &waiting).await;
    assert_eq!(provisions().await, 2);
    still_waiting(&s, &waiting).await;

    // A second start is mid-flight: requested and holding its task, its refusal not yet recorded.
    let racing = todo_task(&s, project).await;
    let racing_id = racing.as_i64().unwrap();
    db::sql("INSERT INTO task_instances (task_id, name, start_requested_at) VALUES (?1, ?2, ?3)")
        .unwrap()
        .bind(racing_id)
        .bind(format!("task-{racing_id}-race"))
        .bind(chrono::Utc::now().to_rfc3339())
        .statement()
        .await
        .unwrap();
    let held = app
        .resolve::<dyn orbit_extension::Host>()
        .await
        .lock("tasks", &racing.to_string())
        .await
        .unwrap();

    // The deploy ends: its signal resumes the waiting start, and the racing one's resume waits for its task.
    deploy_ends(default, &deploy, C2, true).await;
    let host = app.resolve::<dyn orbit_extension::Host>().await;
    drop(host.lock("tasks", &waiting.to_string()).await.unwrap());
    db::sql("UPDATE task_instances SET waiting_code = 'instance.default_seed_in_flight', waiting_message = 'refreshing', waiting_since = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(racing_id)
        .bind(chrono::Utc::now().to_rfc3339())
        .statement()
        .await
        .unwrap();
    drop(held);
    task_settled(&app, &waiting).await;
    task_settled(&app, &racing).await;
    resumed_into_failed_copy(&s, project, &waiting, &name).await;
    resumed_into_failed_copy(&s, project, &racing, &format!("task-{racing_id}-race")).await;
}

#[laravel::test(app = crate::app::testing)]
async fn tasks_reconcile_interrupted_check_and_publication(app: Application) {
    let (s, project) = ready(&app).await;
    let node = "tasks-restart";
    db::insert_node(node, "10.44.0.49", &[], chrono::Utc::now())
        .await
        .unwrap();
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let check = crate::operations::record(node, "tasks.check", json!({}))
        .await
        .unwrap();
    let publish = crate::operations::record(node, "tasks.publish", json!({}))
        .await
        .unwrap();
    let mut cases = Vec::new();
    for (status, step, mode, operation, reason) in [
        (
            "running",
            json!({"Checking": {"handoff": 1, "commit": commit, "operation": check.id}}),
            None,
            None,
            Some("check_failed"),
        ),
        (
            "waiting_for_review",
            json!({"Approved": commit}),
            Some("pr_when_done"),
            Some(publish.id),
            Some("publish_failed"),
        ),
        (
            "waiting_for_review",
            json!({"Approved": commit}),
            Some("review_before_pr"),
            None,
            None,
        ),
    ] {
        let (_, body) = create(&s, json!({
            "project_id": project, "title": "Restart fixture", "brief": "Check the task", "pr_mode": mode,
        })).await;
        let task = body["data"]["id"].as_i64().unwrap();
        db::sql("UPDATE tasks SET status = ?2 WHERE id = ?1")
            .unwrap()
            .bind(task)
            .bind(status)
            .statement()
            .await
            .unwrap();
        db::sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)").unwrap()
            .bind(task)
            .bind(json!({
                "work": task,
                "orchestration": {"implementer_agent": "per_subtask", "reviewer_agent": "per_subtask"},
                "step": step, "checked_mode": mode, "publish_operation": operation,
            }).to_string())
            .statement().await.unwrap();
        cases.push((json!(task), reason));
    }

    crate::extensions::reconcile_runtime("tasks").await;
    for (task, _) in &cases {
        assert_eq!(show(&s, task).await["needs_attention"], false);
    }

    let state = app.resolve::<crate::AppState>().await;
    crate::operations::resume(&state).await.unwrap();
    crate::extensions::reconcile_runtime("tasks").await;
    for (task, reason) in cases {
        let task = show(&s, &task).await;
        assert_eq!(task["needs_attention"], reason.is_some(), "{task}");
        assert_eq!(task["attention"]["reason"].as_str(), reason, "{task}");
    }
}

/// Uses the Gateway's real JetStream guard store and a sealed in-process node.
#[laravel::test(app = crate::app::testing_mcp)]
async fn tasks_agent_list_agrees_over_http_and_mcp(app: Application) {
    let (state, project) = ready(&app).await;
    let (status, task) = create(
        &state,
        json!({
            "project_id": project, "title": "Fix checkout", "brief": "Draft the fix."
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{task}");
    let id = &task["data"]["id"];
    let (status, body) = call(&state, Method::GET, &format!("{T}/{id}/agents"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"data": []}));
    let (result, error) = tool(&state, "task-agent-list", json!({"task": id})).await;
    assert!(!error, "{result}");
    assert_eq!(result, body);
    let (status, _) = call(&state, Method::GET, &format!("{T}/99999/agents"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn tasks_model_prices_are_effective_dated_over_http_and_mcp(app: Application) {
    let (state, _) = ready(&app).await;
    let path = "/api/v1/model-prices";
    let mut price = json!({
        "model": "test-model", "effective_from": "2026-01-01T04:00:00+04:00",
        "input": 2, "cached_input": 0.5, "cache_creation": 4, "output": 8
    });
    let (created, error) = tool(&state, "model-price-create", price.clone()).await;
    assert!(!error, "{created}");
    assert_eq!(
        created["data"]["effective_from"],
        "2026-01-01T00:00:00.000000000Z"
    );
    price["effective_from"] = json!("2026-01-01T00:00:00Z");
    let (status, duplicate) = call(&state, Method::POST, path, Some(price.clone())).await;
    assert_eq!(status, StatusCode::CONFLICT, "{duplicate}");
    price["effective_from"] = json!("2099-01-01T00:00:00Z");
    price["input"] = json!(10);
    let (status, later) = call(&state, Method::POST, path, Some(price.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{later}");
    let (status, listed) = call(
        &state,
        Method::GET,
        &format!("{path}?model=test-model"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["data"], json!([later["data"], created["data"]]));
    let (mcp, error) = tool(&state, "model-price-list", json!({"model":"test-model"})).await;
    assert!(!error, "{mcp}");
    assert_eq!(listed, mcp);
    price["output"] = json!(-1);
    let (status, body) = call(&state, Method::POST, path, Some(price)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

fn usage_sample(thread: &str, sample: u64, cost: Option<f64>) -> Value {
    let totals = json!({
        "inputTokens": 1000 * sample, "cachedInputTokens": 300 * sample,
        "cacheCreationTokens": 100 * sample, "outputTokens": 200 * sample,
        "reasoningTokens": 50 * sample, "otherInputTokens": 0, "otherOutputTokens": 0,
        "turns": sample,
    });
    let mut model = totals.clone();
    model["provider"] = json!("codex");
    model["model"] = json!("test-model");
    json!({
        "threadId": thread, "totals": totals, "models": [model], "turnsWithoutUsage": 0,
        "costUsd": cost, "costSource": if cost.is_some() { "provider_reported" } else { "unreported" },
    })
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_tasks_provision_and_teardown_use_the_seed_receipt_bootstrap_and_guard() {
    use futures::StreamExt as _;
    use orbit_extension::OperationStatus;
    use orbit_proto::{
        action,
        conn::{self, Event, Observation, ReceiptFile},
        rpc::{self, Call},
    };
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        time::Duration,
    };

    let live = crate::nats_auth::tests::Live::start(&[]).await;
    const NODE: &str = "tasks-dev";
    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    let nats = live.gateway.clone();
    static REFUSE_TURN: AtomicBool = AtomicBool::new(false);
    static PULLS: AtomicU64 = AtomicU64::new(0);
    let app = crate::app::testing_mcp_with(move |state| {
        state.nats = nats.clone();
        let agent = crate::bus::fake::Agent::new(|kind, params| {
            if kind == rpc::CancelOrder::KIND {
                CHECK_CANCELLED.notify_one();
                return Ok(json!(rpc::CancelOrderReply::Signaled));
            }
            let id = params["instance_id"].as_i64().unwrap();
            Ok(match kind {
                rpc::kind::TASK_TURN if REFUSE_TURN.swap(false, Ordering::SeqCst) => {
                    return Err(orbit_proto::ActionError::coded(
                        "conn.unavailable",
                        "No conversation.",
                    ));
                }
                rpc::kind::TASK_TURN => json!({
                    "thread_id": if params["target"]["title"].as_str().is_some_and(|title| title.starts_with("Reviewer agent")) {
                        format!("reviewer-{id}")
                    } else {
                        format!("agent-{id}")
                    },
                    "run_id": params["request_id"],
                }),
                rpc::kind::TASK_METRICS => {
                    let thread = params["thread_id"].as_str().unwrap();
                    let sample = PULLS.fetch_add(1, Ordering::SeqCst) + 1;
                    json!({
                        "usage": {"Ok": usage_sample(thread, sample, None)},
                        "line_diff": {"Ok": {"threadId": thread, "turns": sample, "files": 1,
                            "additions": sample * 3, "deletions": 1}}
                    })
                }
                action::INSTANCE_CREATE => json!({
                    "container": format!("instance-{id}"),
                    "address": "10.253.0.21",
                    "branch": params["branch"],
                    "commit": COMMIT,
                    "conn": {"environment_id": format!("env-{id}")},
                    "started": [],
                    "phases": {},
                }),
                action::INSTANCE_CHECK => match params["command"].as_str() {
                    Some("exit 7") => json!({"exit_code": 7, "output": "assertion failed"}),
                    Some("missing candidate") => {
                        return Err(orbit_proto::ActionError::coded(
                            "instance.check_candidate_unavailable",
                            "Commit is absent.",
                        ));
                    }
                    Some("sleep 600") => return Err(rpc::cancelled()),
                    _ => json!({"exit_code": 0, "output": "ok"}),
                },
                action::INSTANCE_SLEEP_FROZEN => {
                    // This fixture tests synchronous recovery and exact `TASK_METRICS` pull counts
                    // across `turn_failed` / `missing_receipt` without parking; behave like a node
                    // whose agent refuses freeze-sleep so the Instance stays awake.
                    return Err(orbit_proto::ActionError::from(format!(
                        "unknown action kind: {kind}"
                    ))
                    .with_code("action.unknown"));
                }
                action::INSTANCE_DESTROY | action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS => {
                    json!({})
                }
                _ => panic!("unexpected task order {kind}"),
            })
        });
        state.bus =
            Arc::new(crate::bus::Bus::new(nats.clone(), &state.subject_prefix).with_agent(agent));
    });
    app.scope(async || {
        let (s, project) = ready(&app).await;
        s.bus.setup().await.unwrap();
        let publisher = {
            let state = app.resolve::<crate::AppState>().await;
            laravel::task::spawn(crate::realtime::run((*state).clone()))
        };
        let now = chrono::Utc::now();
        db::insert_node(NODE, "10.44.0.42", &["app-dev".into()], now)
            .await
            .unwrap();
        db::access::set_address(NODE, Some("10.44.0.42"))
            .await
            .unwrap();
        db::set_role(NODE, "app-dev", "active", now).await.unwrap();
        crate::presence::test_seen(NODE, "0.1.0", now)
            .await
            .unwrap();
        let agent = s.bus.agent().unwrap();
        db::record_seal_key(NODE, &agent.seal_key(NODE))
            .await
            .unwrap();
        let seed = db::instances::insert(
            &db::instances::NewInstance {
                project_id: project,
                node: NODE.into(),
                worker_node: None,
                name: "default".into(),
                branch: Some("main".into()),
                root: None,
                domain: None,
                source_instance_id: None,
                environment: serde_json::Map::new(),
            },
            now,
        )
        .await
        .unwrap();
        let snapshot = format!("seed-{COMMIT}");
        db::instances::set_seed(seed.id, &snapshot, COMMIT, now)
            .await
            .unwrap();
        db::instances::set_status(seed.id, "active", now)
            .await
            .unwrap();
        assert!(
            db::github::instance_repository(NODE, seed.id)
                .await
                .unwrap()
                .is_some()
        );
        for (ending, final_status) in [("cancel", "cancelled"), ("complete", "completed")] {
            let mut brief = json!({
                "project_id": project, "title": "Fix checkout", "status": "todo", "brief": READY,
                "pr_mode": "review_before_pr",
            });
            if ending == "cancel" {
                brief["subtasks"] = json!([
                    {"title": "First change", "brief": "**Slice:** the cart", "deliverables": command()},
                    {"title": "Second change", "brief": "**Slice:** the total", "deliverables": command()},
                ]);
            } else {
                brief["deliverables"] = command();
            }
            let (status, body) = create(&s, brief).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            let task = &body["data"]["id"];
            REFUSE_TURN.store(ending == "complete", Ordering::SeqCst);
            let (started, error) = tool(
                &s,
                "task-start",
                json!({
                    "task": task, "allowed_models": ["gpt-6.2-sol", "claude-opus-5-5"], "max_requests": 2,
                }),
            )
            .await;
            assert!(!error, "{started}");
            let done = lifecycle_done(&app, &started["operation"], "tasks.provision").await;
            assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
            if ending == "cancel" {
                let before_idle = PULLS.load(Ordering::SeqCst);
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(65)).await;
                tokio::task::yield_now().await;
                tokio::time::resume();
                assert_eq!(PULLS.load(Ordering::SeqCst), before_idle, "idle tasks make no periodic usage calls");
            }
            if ending == "complete" {
                let instance = show(&s, task).await["instance_id"].as_i64().unwrap();
                settle_refused_park(&app, instance).await;
                assert_recovery(&s, task).await;
                assert_eq!(show(&s, task).await["attention"]["reason"], "turn_failed");
                let (agents, error) = tool(&s, "task-agent-list", json!({"task": task})).await;
                assert!(!error);
                assert!(agents["data"][0]["conn"]["thread_id"].is_null());
                start_task(&app, &s, task, None).await;
            }
            let record = show(&s, task).await;
            assert_eq!(record["status"], "running");
            assert!(record["started_at"].is_string());
            if ending == "cancel" {
                assert_eq!(record["subtasks"][0]["status"], "running");
                assert_eq!(record["subtasks"][1]["status"], "todo");
            }
            let instance = record["instance_id"].as_i64().unwrap();
            let cloned = db::instances::get(instance).await.unwrap().unwrap();
            assert_eq!(cloned.source_instance_id, Some(seed.id));
            assert_eq!(cloned.node, NODE);
            assert!(
                db::github::instance_repository(NODE, instance)
                    .await
                    .unwrap()
                    .is_none()
            );

            let runs = agent.runs();
            let create = runs
                .iter()
                .find(|r| r.kind == action::INSTANCE_CREATE && r.params["instance_id"] == instance)
                .unwrap();
            assert_eq!(
                create.params["source"],
                json!({"instance_id": seed.id, "snapshot": snapshot})
            );
            assert_eq!(create.params["seed"], false);
            let files: Vec<orbit_proto::instance::AgentHomeFile> =
                serde_json::from_value(create.params["agent_home_files"].clone()).unwrap();
            assert_eq!(files.len(), 2);
            assert_eq!(files[0].path, ".orbit/receipt/SKILL.md");
            assert!(files[0].content.contains("candidate_commit"));
            assert!(!files[0].executable);
            assert_eq!(files[1].path, ".orbit/orbit-receipt");
            assert!(files[1].content.starts_with("#!"));
            assert!(files[1].executable);

            let kv = async_nats::jetstream::new(s.nats.clone())
                .get_key_value(orbit_ai_forwarder::bucket(&s.subject_prefix))
                .await
                .unwrap();
            let key = format!("task.instance-{instance}");
            let entry = kv.get(&key).await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&entry).unwrap()["guard"],
                json!({"allowed_models": ["claude-opus-5-5", "gpt-6.2-sol"], "max_requests": 2})
            );
            if ending == "cancel" {
                let path = format!("{T}/{task}/start");
                let (status, refused) = call(&s, Method::POST, &path, Some(json!({
                    "allowed_models": ["gpt-6.2-sol"], "max_requests": 5,
                }))).await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
                assert!(refused.to_string().contains("claude-opus-5-5"));
                assert_eq!(kv.get(&key).await.unwrap().unwrap(), entry);

                let (status, retry) = call(&s, Method::POST, &path, Some(json!({
                    "allowed_models": ["gpt-6.2-sol", "claude-opus-5-5", "extra-model"],
                    "max_requests": 5,
                }))).await;
                assert_eq!(status, StatusCode::ACCEPTED, "{retry}");
                let done = lifecycle_done(&app, &retry["data"], "tasks.provision").await;
                assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
                let updated = kv.get(&key).await.unwrap().unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&updated).unwrap()["guard"],
                    json!({"allowed_models": ["claude-opus-5-5", "extra-model", "gpt-6.2-sol"], "max_requests": 5})
                );
                let (status, retry) = call(&s, Method::POST, &path, None).await;
                assert_eq!(status, StatusCode::ACCEPTED, "{retry}");
                let done = lifecycle_done(&app, &retry["data"], "tasks.provision").await;
                assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
                assert_eq!(kv.get(&key).await.unwrap().unwrap(), updated);
            }

            let initial = runs
                .iter().rev()
                .find(|r| r.kind == rpc::kind::TASK_TURN && r.params["instance_id"] == instance)
                .unwrap();
            assert_eq!(initial.params["target"]["type"], "new");
            let initial_prompt = initial.params["prompt"].as_str().unwrap();
            assert!(
                initial_prompt.contains("Fix checkout")
                    && initial_prompt.contains("~/.orbit/receipt/SKILL.md")
            );
            if ending == "cancel" {
                assert!(initial_prompt.contains("Subtask: First change"));
                assert!(!initial_prompt.contains("Second change"));
            }
            let run = initial.params["request_id"].as_str().unwrap().to_owned();

            let (status, http) = call(&s, Method::GET, &format!("{T}/{task}/agents"), None).await;
            assert_eq!(status, StatusCode::OK, "{http}");
            let record = &http["data"][0];
            assert_eq!(record["role"], "implementer");
            assert_eq!(record["state"], "working");
            assert_eq!(record["scope"], "per_subtask");
            assert_eq!(
                record["conn"]["link"],
                format!("conn://thread/env-{instance}/agent-{instance}")
            );
            let (listed, error) = tool(&s, "task-agent-list", json!({"task": task})).await;
            assert!(!error, "{listed}");
            assert_eq!(listed, http);

            if ending == "cancel" {
                assert_recovery(&s, task).await;
                db::access::add_grant(crate::api::tests::SERVING_NODE, NODE, chrono::Utc::now()).await.unwrap();
            }
            let (shown, error) = tool(&s, "task-show", json!({"task": task})).await;
            assert!(!error);
            assert_eq!(shown["data"], show(&s, task).await);
            assert_eq!(shown["data"]["hub"], json!({
                "power": "awake", "setup": "ready", "station": "usable", "available_actions": ["start", "cancel"], "review_approval_id": null,
            }));
            if ending == "complete" {
                let now = chrono::Utc::now();
                db::instances::set_power(instance, "asleep", now).await.unwrap();
                let sleeping = show(&s, task).await;
                assert_eq!(sleeping["hub"], json!({
                    "power": "asleep", "setup": "ready", "station": "unavailable", "available_actions": ["start", "cancel"], "review_approval_id": null,
                }));
                assert_eq!(db::instances::get(instance).await.unwrap().unwrap().power, "asleep");
                db::instances::set_power(instance, "awake", now).await.unwrap();
                for setup in ["creating", "failed"] {
                    db::instances::set_status(instance, setup, now).await.unwrap();
                    let pending = show(&s, task).await;
                    assert_eq!(pending["hub"]["setup"], "not_ready");
                    assert_eq!(pending["hub"]["available_actions"], json!(["start", "cancel"]));
                }
                db::instances::set_status(instance, "active", now).await.unwrap();
                db::conn::set_environment_id(instance, "another-environment", now).await.unwrap();
                let stale = show(&s, task).await;
                assert_eq!(stale["hub"]["station"], "unknown");
                assert_eq!(stale["hub"]["available_actions"], json!(["start", "cancel"]));
                db::conn::set_environment_id(instance, &format!("env-{instance}"), now).await.unwrap();
                crate::presence::test_seen(NODE, "0.1.0", now - chrono::Duration::minutes(1)).await.unwrap();
                assert_recovery(&s, task).await;
                crate::presence::test_seen(NODE, "0.1.0", chrono::Utc::now()).await.unwrap();
            }

            let observation = |id: &str, event| Observation {
                instance_id: u64::try_from(instance).unwrap(),
                event_id: format!("{instance}-{id}"),
                thread_id: format!("agent-{instance}"),
                project_id: "project".into(),
                delegated: false,
                occurred_at: chrono::Utc::now(),
                initial: false,
                event,
            };
            // The run ends, then the agent's work settles with the run's receipt file.
            let finish = async |id: &str, run: &str, receipt: ReceiptFile| {
                let envelope = observation(id, Event::TurnFinished { run_id: run.into() });
                crate::api::tests::finish_run(NODE, &envelope, run, receipt).await;
            };

            let mut receipt_run = run.clone();
            if ending == "cancel" {
                let state = app.resolve::<crate::AppState>().await;
                let observer = laravel::task::spawn(
                    async move { crate::conn_relay::observations(&state).await.unwrap() },
                );
                let subject = format!("{}.events.task.updated", s.subject_prefix);
                let mut events = s.nats.subscribe(subject).await.unwrap();
                s.nats.flush().await.unwrap();
                let input = observation(
                    "input",
                    Event::Input {
                        request_id: "question".into(),
                        run_id: Some(run.clone()),
                    },
                );
                crate::conn_relay::observed("another-node", &input)
                    .await
                    .unwrap();
                assert_eq!(show(&s, task).await["needs_attention"], false);
                async_nats::jetstream::new(s.nats.clone())
                    .publish(
                        conn::observation_subject(&s.subject_prefix, NODE),
                        serde_json::to_vec(&input).unwrap().into(),
                    )
                    .await
                    .unwrap()
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(5), async {
                    while let Some(message) = events.next().await {
                        let event: Value = serde_json::from_slice(&message.payload).unwrap();
                        if event["id"] == *task
                            && event["data"]["attention"]["reason"] == "agent_question"
                        {
                            return;
                        }
                    }
                    panic!("task event subscription ended");
                })
                .await
                .expect("the committed attention change is published");
                observer.abort();
                assert_eq!(
                    show(&s, task).await["attention"]["reason"],
                    "agent_question"
                );

                for (id, event, attention) in [
                    (
                        "approval",
                        Event::Approval {
                            request_id: "approval".into(),
                            run_id: Some(run.clone()),
                        },
                        Some("approval"),
                    ),
                    (
                        "clear-approval",
                        Event::Cleared {
                            request_id: "approval".into(),
                        },
                        Some("agent_question"),
                    ),
                    (
                        "clear-question",
                        Event::Cleared {
                            request_id: "question".into(),
                        },
                        None,
                    ),
                ] {
                    crate::conn_relay::observed(NODE, &observation(id, event))
                        .await
                        .unwrap();
                    assert_eq!(
                        show(&s, task).await["attention"]["reason"].as_str(),
                        attention
                    );
                }

                for _ in 0..2 {
                    finish("missing", &run, ReceiptFile::Missing).await;
                }
                let prompts: Vec<_> = agent
                    .runs()
                    .into_iter()
                    .filter(|r| {
                        r.kind == rpc::kind::TASK_TURN && r.params["instance_id"] == instance
                    })
                    .collect();
                assert_eq!(prompts.len(), 2);
                let nudge = &prompts[1].params;
                assert_eq!(
                    nudge["target"],
                    json!({"type": "existing", "thread_id": format!("agent-{instance}")})
                );
                assert!(
                    nudge["prompt"]
                        .as_str()
                        .unwrap()
                        .contains("without a valid delivery receipt")
                );
                receipt_run = nudge["request_id"].as_str().unwrap().to_owned();
                finish("invalid", &receipt_run, ReceiptFile::Present("{}".into())).await;
                assert_eq!(
                    show(&s, task).await["attention"]["reason"],
                    "missing_receipt"
                );
                settle_refused_park(&app, instance).await;
                assert_eq!(
                    agent
                        .runs()
                        .into_iter()
                        .filter(|r| r.kind == rpc::kind::TASK_TURN)
                        .count(),
                    2
                );
            } else {
                let failed = observation("failed", Event::TurnFailed {
                    run_id: run,
                    error_class: Some("provider".into()),
                    error_code: None,
                });
                crate::conn_relay::observed(NODE, &failed).await.unwrap();
                assert_eq!(show(&s, task).await["attention"]["reason"], "turn_failed");
                settle_refused_park(&app, instance).await;
            }
            let valid = ReceiptFile::Present(
                json!({
                    "candidate_commit": COMMIT,
                    "check_results": [{"command": "cargo test", "status": "passed"}],
                    "verification_summary": "Checkout passed.",
                })
                .to_string(),
            );
            let before_finish = PULLS.load(Ordering::SeqCst);
            if ending == "cancel" {
                // After `missing_receipt` the agent writes the receipt in a later run of the
                // turn; that work's settle names the later run as Conn's result.
                let envelope = observation("valid", Event::TurnFinished { run_id: receipt_run.clone() });
                crate::api::tests::settle_run(NODE, &envelope, &receipt_run, &format!("{receipt_run}:wake"), valid).await;
            } else {
                finish("valid", &receipt_run, valid).await;
            }
            let finished_at = PULLS.load(Ordering::SeqCst);
            // The handoff at the settle pulls once; a `turn_finished` of the accepted run once more.
            assert_eq!(
                finished_at,
                before_finish + if ending == "cancel" { 1 } else { 2 },
                "turn_finished and the handoff at the settle bypass the freshness window"
            );
            assert_eq!(settle_check(&app, last_check().await).await.status, db::Status::Succeeded);
            let (status, listed) = call(&s, Method::GET, &format!("{T}/{task}/agents"), None).await;
            assert_eq!(status, StatusCode::OK, "{listed}");
            assert_eq!(listed["data"][0]["usage"]["totals"]["turns"], finished_at);
            assert_eq!(listed["data"][0]["line_diff"]["additions"], finished_at * 3);
            assert_eq!(show(&s, task).await["needs_attention"], false);

            let review = agent.runs().into_iter().find(|r| {
                r.kind == rpc::kind::TASK_TURN
                    && r.params["instance_id"] == instance
                    && r.params["target"]["title"].as_str().is_some_and(|title| title.starts_with("Reviewer agent"))
            }).unwrap();
            let review_run = review.params["request_id"].as_str().unwrap();
            let mut approval = observation("review", Event::TurnFinished { run_id: review_run.into() });
            approval.thread_id = format!("reviewer-{instance}");
            let before_review = PULLS.load(Ordering::SeqCst);
            crate::api::tests::finish_run(NODE, &approval, review_run, ReceiptFile::Present(json!({
                "commit": COMMIT, "verdict": "approved", "blocking_findings": [],
                "title": "Fix checkout", "body": "The check passed."
            }).to_string())).await;
            if ending == "complete" {
                // The reviewer's run ended, then its handoff at work_settled: one pull each.
                assert_eq!(PULLS.load(Ordering::SeqCst), before_review + 2);
                assert_eq!(show(&s, task).await["status"], "waiting_for_review");
                // Start teardown with an already-published review so this fixture only needs Conn and the node.
                db::sql("INSERT INTO task_publications (task_id, pull_request) VALUES (?1, ?2)")
                    .unwrap()
                    .bind(task.as_i64().unwrap())
                    .bind(json!({"number": 1, "url": "https://github.com/acme/shop/pull/1", "commit": COMMIT}).to_string())
                    .statement()
                    .await
                    .unwrap();
            } else {
                // The reviewer's run ended (one pull), then the approval refreshed both agents.
                assert_eq!(PULLS.load(Ordering::SeqCst), before_review + 3);
                let work_id = record["subtask_id"].as_i64().unwrap();
                let (_, completed_agents) = call(&s, Method::GET, &format!("{T}/{work_id}/agents"), None).await;
                assert_eq!(show(&s, &json!(work_id)).await["status"], "completed");
                let completed_agents = completed_agents["data"].as_array().unwrap();
                assert_eq!(completed_agents.len(), 2);
                for completed in completed_agents {
                    let turns = completed["usage"]["totals"]["turns"].as_u64().unwrap();
                    assert!(turns > before_review);
                    assert_eq!(completed["line_diff"]["additions"], turns * 3);
                }
                // Simulate a restart after writing the guard but before marking the task provisioned.
                for sql in [
                    "UPDATE task_instances SET instance_id = NULL WHERE task_id = ?1",
                    "UPDATE tasks SET status = 'todo', started_at = NULL WHERE id = ?1",
                ] {
                    db::sql(sql)
                        .unwrap()
                        .bind(task.as_i64().unwrap())
                        .statement()
                        .await
                        .unwrap();
                }
            }
            if ending == "complete" {
                db::instances::set_power(instance, "asleep", chrono::Utc::now()).await.unwrap();
                let (shown, error) = tool(&s, "task-show", json!({"task": task})).await;
                assert!(!error);
                assert_eq!(shown["data"], show(&s, task).await);
                assert_eq!(shown["data"]["hub"]["station"], "unavailable");
                assert_eq!(shown["data"]["hub"]["available_actions"], json!(["complete", "cancel"]));
                assert_eq!(db::instances::get(instance).await.unwrap().unwrap().power, "asleep");
                // Final usage sampling during teardown needs a reachable Instance.
                db::instances::set_power(instance, "awake", chrono::Utc::now()).await.unwrap();
            } else {
                assert_recovery(&s, task).await;
            }
            let before = show(&s, task).await;
            let (agents, error) = tool(&s, "task-agent-list", json!({"task": task})).await;
            assert!(!error);
            if ending == "complete" {
                assert_eq!(before["instance_id"], instance);
                assert_eq!(before["hub"]["available_actions"], json!(["complete", "cancel"]));
                assert_eq!(agents["data"].as_array().unwrap().len(), 2);
            }
            let before_end = PULLS.load(Ordering::SeqCst);
            let mut ended_at = Value::Null;
            for _ in 0..2 {
                let (status, body) =
                    call(&s, Method::POST, &format!("{T}/{task}/{ending}"), None).await;
                assert_eq!(status, StatusCode::ACCEPTED, "{body}");
                let done = lifecycle_done(&app, &body["data"], "tasks.cancel").await;
                assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
                assert!(db::instances::get(instance).await.unwrap().is_none());
                assert!(kv.get(&key).await.unwrap().is_none());
                let record = show(&s, task).await;
                assert_eq!(record["status"], final_status);
                assert_eq!(record["hub"]["available_actions"], json!([]));
                assert_eq!(record["hub"]["station"], "unknown");
                for key in ["id", "project", "title", "brief", "deliverables", "pull_request", "started_at"] {
                    assert_eq!(record[key], before[key], "{key}");
                }
                let (after, error) = tool(&s, "task-agent-list", json!({"task": task})).await;
                assert!(!error);
                let (_, http) = call(&s, Method::GET, &format!("{T}/{task}/agents"), None).await;
                assert_eq!(after, http);
                let rows = after["data"].as_array().unwrap();
                assert_eq!(rows.len(), agents["data"].as_array().unwrap().len());
                for (i, row) in rows.iter().enumerate() {
                    assert_eq!(row["id"], agents["data"][i]["id"]);
                    assert_eq!(row["conn"], agents["data"][i]["conn"]);
                    assert!(row["conn"]["thread_id"].is_string());
                }
                assert!(record["instance_id"].is_null());
                assert!(record["ended_at"].is_string());
                if !ended_at.is_null() {
                    assert_eq!(record["ended_at"], ended_at);
                }
                ended_at = record["ended_at"].clone();
            }
            if ending == "complete" {
                assert_eq!(PULLS.load(Ordering::SeqCst), before_end + 2);
                let (_, final_agents) = call(&s, Method::GET, &format!("{T}/{task}/agents"), None).await;
                let final_agents = final_agents["data"].as_array().unwrap();
                assert_eq!(final_agents.len(), 2);
                for completed in final_agents {
                    let turns = completed["usage"]["totals"]["turns"].as_u64().unwrap();
                    assert!(turns > before_end);
                    assert_eq!(completed["line_diff"]["additions"], turns * 3);
                }
            }
            let destroys = agent
                .runs()
                .into_iter()
                .filter(|r| {
                    r.kind == action::INSTANCE_DESTROY && r.params["instance_id"] == instance
                })
                .count();
            assert_eq!(destroys, 1);
            for (sql, count) in [
                ("SELECT COUNT(*) FROM task_handoffs WHERE task_id = ?1", 2),
                ("SELECT COUNT(*) FROM task_agents WHERE task_id = ?1", if ending == "cancel" { 3 } else { 2 }),
            ] {
                assert_eq!(
                    db::sql(sql)
                        .unwrap()
                        .bind(task.as_i64().unwrap())
                        .scalar::<i64>()
                        .await
                        .unwrap(),
                    Some(count)
                );
            }
        }
        tasks_check_gate(&app, &s, project, NODE).await;
        assert!(db::instances::get(seed.id).await.unwrap().is_some());
        publisher.abort();
    })
    .await;
}

#[path = "tasks_conn_relay_tests.rs"]
mod conn_relay;

#[path = "tasks_publish_tests.rs"]
mod publish;

#[path = "tasks_runner_tests.rs"]
mod runner;

#[path = "tasks_project_conversion_tests.rs"]
mod project_conversion;

#[path = "tasks_vm_queue_tests.rs"]
mod vm_queue;

#[path = "tasks_linux_placement_tests.rs"]
mod linux_placement;

#[path = "tasks_interactive_tests.rs"]
mod interactive;

#[path = "tasks_request_changes_tests.rs"]
mod request_changes;

#[path = "tasks_merged_tests.rs"]
mod merged;
#[path = "tasks_model_set_tests.rs"]
mod model_set;

/// A promotion or a rollback replaces the default whose seed gate holds requested starts: once the swap commits, the
/// copy-admission signal resumes them through normal admission against the new default. Here the promoted nested
/// default's refresh failed, so a start waits; rolling back to the plain default it replaced resumes the start, which
/// clones the reserved name from that default, while a todo task nobody started stays untouched.
#[laravel::test(app = crate::app::testing)]
async fn a_promotion_or_rollback_resumes_starts_its_old_default_held(app: Application) {
    let s = state(&app).await;
    let (plain, project) = waiting_fixture(&s, "swap", SWAP_IDS).await;
    let now = chrono::Utc::now();
    let staged = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: "dev".into(),
            worker_node: None,
            name: "swap-base".into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::new(),
        },
        now,
    )
    .await
    .unwrap()
    .id;
    db::instances::set_status(staged, "active", now)
        .await
        .unwrap();
    db::instances::set_seed(staged, &format!("seed-{C2}"), C2, now)
        .await
        .unwrap();
    db::nested_fleets::mark(staged, true).await.unwrap();
    let (status, body) = promote_instance(&s, staged).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The node hosts nested copies, so the start reaches the seed gate: the new default's refresh failed.
    let settings = orbit_proto::RoleSettings {
        nested_fleet: Some(true),
        ..orbit_proto::RoleSettings::default()
    };
    db::node_settings::set_settings("dev", &settings)
        .await
        .unwrap();
    s.node_states.record(
        orbit_proto::state::NodeState {
            apt_auto_upgrades_disabled: None,
            fleet_root_ca_sha256: None,
            reboot_required: false,
            kernel: None,
            time: None,
            dns: None,
            wireguard_peer: None,
            instance_power: Default::default(),
            node: "dev".into(),
            observed_at: chrono::Utc::now(),
            tool_names: Default::default(),
            roles: std::collections::BTreeMap::from([(
                "app-dev".into(),
                orbit_proto::state::RoleState {
                    planned: "p".into(),
                    applied: Some("p".into()),
                    drift: vec![],
                },
            )]),
            tools: Default::default(),
            settings: "s".into(),
            reserved: Default::default(),
            role_settings: Some(settings.digest()),
            pki: None,
            runtimes: None,
            station: None,
            bridge_address: None,
            apt_repositories: Default::default(),
            firewall: None,
            tool_updates: Default::default(),
            tool_updates_checked_at: None,
        },
        chrono::Utc::now(),
    );
    deploy_ends(staged, &running_deploy(staged).await, C3, false).await;
    let (waiting, untouched) = (todo_task(&s, project).await, todo_task(&s, project).await);
    assert_eq!(waiting, SWAP_IDS + 1);
    let result = start_task(&app, &s, &waiting, None).await;
    assert_eq!(
        result["waiting"]["code"], "instance.default_seed_in_flight",
        "{result}"
    );
    task_settled(&app, &waiting).await;
    still_waiting(&s, &waiting).await;
    let name = reserved(&waiting).await.unwrap();
    let before = provisions().await;

    // The rollback: the plain default comes back, and its commit sends the signal.
    let (status, body) = promote_instance(&s, plain).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    task_settled(&app, &waiting).await;
    assert_eq!(provisions().await, before + 1, "the start resumed once");
    resumed_into_failed_copy(&s, project, &waiting, &name).await;
    let copy = db::instances::by_name(project, &name)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        copy.source_instance_id,
        Some(plain),
        "cloned from the default it found"
    );
    let untouched = show(&s, &untouched).await;
    assert_eq!(untouched["start_waiting"], Value::Null);
    assert_eq!(reserved(&untouched["id"]).await, None);
}

/// A Linux start whose copy core created before a restart cut it off, while a promotion meanwhile made a default with
/// another `root` the Project's default, on live NATS: after the restart the resumed start finds its restricted copy
/// under the reserved name, binds it once from its recorded placement and succeeded create, and starts one implementer
/// without a second create order or `start_failed`.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn interrupted_start_replays_after_default_promotion() {
    use orbit_extension::{OperationStatus, RestrictedClone};
    use orbit_proto::{action, instance::AgentHomeFile, rpc};
    use std::sync::Arc;

    let live = crate::nats_auth::tests::Live::start(&[]).await;
    const NODE: &str = "tasks-promoted";
    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    let nats = live.gateway.clone();
    let app = crate::app::testing_mcp_with(move |state| {
        state.nats = nats.clone();
        let agent = crate::bus::fake::Agent::new(|kind, params| {
            let id = params["instance_id"].as_i64().unwrap_or_default();
            Ok(match kind {
                rpc::kind::TASK_TURN => {
                    json!({"thread_id": format!("agent-{id}"), "run_id": params["request_id"]})
                }
                rpc::kind::TASK_METRICS => json!({}),
                action::INSTANCE_CREATE => json!({
                    "container": format!("instance-{id}"),
                    "address": "10.253.0.22",
                    "branch": params["branch"],
                    "commit": COMMIT,
                    "conn": {"environment_id": format!("env-{id}")},
                    "started": [],
                    "phases": {},
                }),
                action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS => json!({}),
                _ => panic!("unexpected task order {kind}"),
            })
        });
        state.bus =
            Arc::new(crate::bus::Bus::new(nats.clone(), &state.subject_prefix).with_agent(agent));
    });
    app.scope(async || {
        let (s, project) = ready(&app).await;
        s.bus.setup().await.unwrap();
        let now = chrono::Utc::now();
        db::insert_node(NODE, "10.44.0.43", &["app-dev".into()], now)
            .await
            .unwrap();
        db::access::set_address(NODE, Some("10.44.0.43"))
            .await
            .unwrap();
        db::set_role(NODE, "app-dev", "active", now).await.unwrap();
        crate::presence::test_seen(NODE, "0.1.0", now)
            .await
            .unwrap();
        let agent = s.bus.agent().unwrap();
        db::record_seal_key(NODE, &agent.seal_key(NODE))
            .await
            .unwrap();
        let branch = db::projects::get_project_by_id(project)
            .await
            .unwrap()
            .unwrap()
            .default_branch;
        // The default every copy so far came from records no root; the staged default has `root: "public"`.
        let mut defaults = Vec::new();
        for (name, root, commit) in [("default", None, COMMIT), ("shop-base", Some("public"), C2)] {
            let i = db::instances::insert(
                &db::instances::NewInstance {
                    project_id: project,
                    node: NODE.into(),
                    worker_node: None,
                    name: name.into(),
                    branch: branch.clone(),
                    root: root.map(str::to_owned),
                    domain: None,
                    source_instance_id: None,
                    environment: serde_json::Map::new(),
                },
                now,
            )
            .await
            .unwrap();
            db::instances::set_seed(i.id, &format!("seed-{commit}"), commit, now)
                .await
                .unwrap();
            db::instances::set_status(i.id, "active", now)
                .await
                .unwrap();
            defaults.push(i.id);
        }
        let [old, staged] = defaults[..] else {
            unreachable!()
        };
        db::nested_fleets::mark(staged, true).await.unwrap();

        let task = todo_task(&s, project).await;
        let task_id = task.as_i64().unwrap();
        let name = format!("task-{task_id}-0123456789abcdef0123456789abcdef");
        // Core creates the start's copy as provisioning sends it, with the receipt bootstrap; the restart comes before
        // the task records it.
        let files: Vec<AgentHomeFile> = [
            (".orbit/receipt/SKILL.md", "receipt", false),
            (".orbit/orbit-receipt", "#!/bin/sh\n", true),
        ]
        .into_iter()
        .map(|(path, content, executable)| AgentHomeFile {
            path: path.into(),
            content: content.into(),
            executable,
        })
        .collect();
        let host = app.resolve::<dyn orbit_extension::Host>().await;
        let (copy, created) = host
            .instance_clone(RestrictedClone {
                project,
                name: name.clone(),
                files: files.clone(),
                runner: None,
                preview: false,
            })
            .await
            .unwrap();
        let created = host
            .wait_operation(created.id, std::time::Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(created.status, OperationStatus::Succeeded, "{created:?}");
        let made = db::instances::get(copy).await.unwrap().unwrap();
        assert_eq!(made.status, "active");
        assert_eq!(made.root, None);
        assert_eq!(made.source_instance_id, Some(old));
        assert_eq!(made.branch.as_deref(), Some(name.as_str()));
        let creates = |id: i64| {
            agent
                .runs()
                .iter()
                .filter(|r| r.kind == action::INSTANCE_CREATE && r.params["instance_id"] == id)
                .count()
        };
        assert_eq!(creates(copy), 1);

        let (status, body) = promote_instance(&s, staged).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        orbit_gateway_core::extensions::copy_admission_signals_settled().await;
        let promoted = db::instances::by_name(project, "default")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(promoted.id, staged);
        assert_eq!(promoted.node, made.node);
        assert_eq!(promoted.root.as_deref(), Some("public"));
        assert_ne!(
            promoted.root, made.root,
            "the promotion changed the default's root"
        );

        // What provisioning persisted before the restart: the reserved name and the requested start, no Instance.
        db::sql(
            "INSERT INTO task_instances (task_id, name, start_requested_at) VALUES (?1, ?2, ?3)",
        )
        .unwrap()
        .bind(task_id)
        .bind(&name)
        .bind(now.to_rfc3339())
        .statement()
        .await
        .unwrap();
        assert_eq!(reserved(&task).await.as_deref(), Some(name.as_str()));
        let before = provisions().await;

        let state = app.resolve::<crate::AppState>().await;
        crate::operations::resume(&state).await.unwrap();
        crate::extensions::reconcile_runtime("tasks").await;
        task_settled(&app, &task).await;

        assert_eq!(
            provisions().await,
            before + 1,
            "the interrupted start resumed once"
        );
        let provision = last_provision().await;
        assert_eq!(provision.status, db::Status::Succeeded, "{provision:?}");
        let record = show(&s, &task).await;
        assert_eq!(record["status"], "running", "{record}");
        assert_eq!(record["instance_id"], copy, "{record}");
        assert_eq!(record["needs_attention"], false, "{record}");
        assert_eq!(record["start_waiting"], Value::Null, "{record}");
        let bound = db::sql("SELECT COUNT(*) FROM task_instances WHERE instance_id = ?1")
            .unwrap()
            .bind(copy)
            .scalar::<i64>()
            .await
            .unwrap();
        assert_eq!(bound, Some(1), "bound once");
        assert_eq!(creates(copy), 1, "no second create order");
        let turns = agent
            .runs()
            .iter()
            .filter(|r| r.kind == rpc::kind::TASK_TURN && r.params["instance_id"] == copy)
            .count();
        assert_eq!(turns, 1, "one implementer");
        let kept = db::instances::get(copy).await.unwrap().unwrap();
        assert_eq!(
            (
                kept.node.as_str(),
                kept.root.as_deref(),
                kept.source_instance_id
            ),
            (NODE, None, Some(old))
        );
        assert_eq!(kept.branch, made.branch);
        let latest = db::latest_instance_operation(copy, "instance.create")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            latest.id, created.id,
            "the succeeded create stays the copy's"
        );
        assert_eq!(
            serde_json::from_value::<Vec<AgentHomeFile>>(latest.input["agent_home_files"].clone())
                .unwrap(),
            files
        );
    })
    .await;
}

async fn promote_instance(s: &TestState, id: i64) -> (StatusCode, Value) {
    call(
        s,
        Method::POST,
        &format!("/api/v1/instances/{id}/promote"),
        None,
    )
    .await
}

/// Where [`a_promotion_or_rollback_resumes_starts_its_old_default_held`] numbers its Project and tasks.
const SWAP_IDS: i64 = 4000;

/// Makes the next `table` row (`project` or `task`) take ID `base + 1`: SQLite gives an `INTEGER PRIMARY KEY` row the
/// largest ID plus one, so a placeholder at `base` moves every later row past it. The placeholder Project is generic,
/// and the placeholder task is a backlog task of it, so no start, resume or signal ever reads them.
async fn ids_from(base: i64, table: &str) {
    let now = chrono::Utc::now().to_rfc3339();
    let statement = match table {
        "project" => db::sql(
            "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
             VALUES (?1, 'ids', 'ids-placeholder', 'IDS', 'generic', 'none', ?2, ?2)",
        ),
        _ => db::sql(
            "INSERT INTO tasks (id, project_id, title, brief, status, created_at, updated_at)
             VALUES (?1, ?1, 'ids', '', 'backlog', ?2, ?2)",
        ),
    };
    statement
        .unwrap()
        .bind(base)
        .bind(now)
        .statement()
        .await
        .unwrap();
}
