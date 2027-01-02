//! The tasks extension behind its switch, over the API and MCP, on the Hub's own schema: task records, the todo
//! brief contract, needs_attention, ordered objectives and the Project destroy hook.

use axum::http::{Method, StatusCode};
use laravel::Application;
use laravel::testing::MakesHttpRequests;
use serde_json::{Value, json};

use crate::api::tests::{TestState, admission_signals_settled, call, state, task_settled};
use crate::db;

const T: &str = "/api/v1/tasks";

const READY: &str = "**Problem:**\n- It is broken.\n\n**Expected outcome:**\n- It works.\n\n**Guardrails:**\n- Must hold: nothing else changes.";
static CHECK_CANCELLED: tokio::sync::Notify = tokio::sync::Notify::const_new();

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

fn check_answer(params: &Value, exit_code: i64, output: &str) -> Value {
    let results = params["objectives"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|_| exit_code == 0)
        .map(|item| json!({
            "id": item["id"], "status": "passed", "seconds": 0.1, "exit_code": 0, "output": "verified tests"
        }))
        .collect::<Vec<_>>();
    json!({"exit_code":exit_code,"output":output,"objective_results":results})
}

fn command() -> Value {
    json!([{"id":"tests","position":1,"title":"Tests pass.","directory":".","verify_command":"cargo test"}])
}

fn review() -> Value {
    json!([{"id":"look","position":1,"title":"Review","verify_note":"Reads well.","checked":false}])
}

/// A test Hub with Tasks and its dependency enabled and one Project.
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
    let project = body["data"]["id"].as_i64().unwrap();
    on_autopilot(project).await;
    (s, project)
}

/// Makes `autopilot` the mode of the Project's new tasks, for tests of what Orbit does by itself.
async fn on_autopilot(project: i64) {
    db::sql(
        "INSERT INTO task_project_settings (project_id, task_mode, updated_at) VALUES (?1, 'autopilot', '')
         ON CONFLICT (project_id) DO UPDATE SET task_mode = excluded.task_mode",
    )
    .unwrap()
    .bind(project)
    .statement()
    .await
    .unwrap();
}

async fn create(s: &TestState, body: Value) -> (StatusCode, Value) {
    call(s, Method::POST, T, Some(body)).await
}

async fn update(s: &TestState, id: &Value, body: Value) -> (StatusCode, Value) {
    call(s, Method::PATCH, &format!("{T}/{id}"), Some(body)).await
}

/// Approves the current brief version of top-level task `id` with `task:brief-review`, and answers the task.
async fn approve(s: &TestState, id: &Value) -> Value {
    let version = show(s, id).await["brief_review"]["version"].clone();
    let (status, body) = call(
        s,
        Method::POST,
        &format!("{T}/{id}/brief-reviews"),
        Some(json!({"version": version, "verdict": "approved", "reviewer": "test-reviewer"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"].clone()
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
        json!({"project_id": project, "title": "Add a table", "brief": "Draft.", "issue": 12, "objectives":review()}),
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
    assert_eq!(task["objectives"], review());
    assert!(task["deliverables"].is_null());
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
        ]
    );
    assert_eq!(
        task["brief_review"],
        json!({"version": 1, "state": "pending", "verdict": null})
    );
    let mut shown = show(&s, &task["id"]).await;
    assert_eq!(
        shown.as_object_mut().unwrap().remove("evidence").unwrap(),
        json!({"checks": [], "deliveries": [], "reviews": [], "findings": [], "unrelated_defects": [], "conversations": [], "usage": null})
    );
    // A task that never published has no published revisions; the show-only list is still there.
    assert_eq!(
        shown
            .as_object_mut()
            .unwrap()
            .remove("delivery_revisions")
            .unwrap(),
        json!([])
    );
    assert_eq!(
        shown.as_object_mut().unwrap().remove("hub").unwrap(),
        json!({
            "power": "unknown", "setup": "unknown", "conn_server": "unknown", "instance_state": "unassigned",
            "instance_id": null, "available_actions": ["cancel"], "head_sha": null, "review_approval_id": null,
        })
    );
    assert_eq!(
        shown.as_object_mut().unwrap().remove("interventions"),
        Some(json!([]))
    );
    assert_eq!(shown, *task);
    update(
        &s,
        &task["id"],
        json!({"brief": READY, "objectives":command()}),
    )
    .await;
    // The brief contract holds, but the edited brief is version 2 and no one approved it.
    let pending = show(&s, &task["id"]).await;
    assert_eq!(pending["brief_review"]["version"], 2);
    assert_eq!(
        pending["todo_readiness"],
        json!({"ready":true, "issues":[]})
    );
    assert_eq!(
        pending["hub"]["available_actions"],
        json!(["move_to_todo", "cancel"])
    );
    let ready = approve(&s, &task["id"]).await;
    assert_eq!(ready["brief_review"]["state"], "approved");
    assert_eq!(
        ready["brief_review"]["verdict"]["reviewer"],
        "test-reviewer"
    );
    assert_eq!(
        ready["todo_readiness"],
        json!({"ready": true, "issues": []})
    );
    assert_eq!(
        ready["hub"]["available_actions"],
        json!(["move_to_todo", "cancel"])
    );
}

#[laravel::test(app = crate::app::testing)]
async fn queued_task_edit_changes_requested_is_advisory(app: Application) {
    let (s, project) = ready(&app).await;
    let (_, body) = create(
        &s,
        json!({"project_id": project, "title": "Fix it", "brief": "Draft.", "objectives":review()}),
    )
    .await;
    let id = body["data"]["id"].clone();

    let (status, body) = update(&s, &id, json!({"status": "todo"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&body), "tasks.brief_invalid");
    assert!(body["error"]["details"]["required_template"].is_string());

    let (status, body) = update(
        &s,
        &id,
        json!({"brief": READY,"status":"todo","objectives":[]}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&body), "validation_failed");
    // The refused move changed nothing.
    assert_eq!(show(&s, &id).await["brief"], "Draft.");

    let (status, body) = update(&s, &id, json!({"brief": READY, "objectives":command()})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // A verdict on a version that is no longer current is refused and stores nothing.
    let (status, body) = call(
        &s,
        Method::POST,
        &format!("{T}/{id}/brief-reviews"),
        Some(json!({"version": 1, "verdict": "approved", "reviewer": "test-reviewer"})),
    )
    .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "tasks.brief_review_stale"),
        "{body}"
    );
    // A reviewer cannot speak for the Hub.
    let (status, body) = call(
        &s,
        Method::POST,
        &format!("{T}/{id}/brief-reviews"),
        Some(json!({"version": 2, "verdict": "approved", "reviewer": "system:create_ready"})),
    )
    .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"),
        "{body}"
    );
    // The operator may proceed with a structurally valid brief despite findings.
    let (status, body) = call(
        &s,
        Method::POST,
        &format!("{T}/{id}/brief-reviews"),
        Some(json!({"version": 2, "verdict": "changes_requested", "reviewer": "test-reviewer", "findings": "Name the file."})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["brief_review"]["state"], "changes_requested");
    let (status, body) = call(
        &s,
        Method::PATCH,
        &format!("{T}/{id}"),
        Some(json!({"status": "todo"})),
    )
    .await;
    assert_eq!(body["data"]["brief_review"]["state"], "changes_requested");
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = &body["data"];
    assert_eq!(task["status"], "todo");
    assert_eq!(task["todo_readiness"], Value::Null);
    assert!(task["ready_at"].is_string());

    // Entering todo started the task: until its start ends or the task is cancelled, it takes no change and does not
    // move back to backlog.
    auto_start(&app).await;
    for change in [
        json!({"title": "New"}),
        json!({"status": "backlog"}),
        json!({"objectives":command()}),
    ] {
        let (status, body) = update(&s, &id, change).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "tasks.provisioning"),
            "{body}"
        );
    }

    // An unreserved task remains editable.
    let unqueued = todo_task(&s, project).await;
    let (status, body) = update(&s, &unqueued, json!({"title": "New"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["title"], "New");
    let (status, body) = update(&s, &unqueued, json!({"status": "running"})).await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "tasks.status_move_refused"
        )
    );
    let (status, body) = update(&s, &unqueued, json!({"objectives":[]})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed")
    );
    let (status, _) = update(&s, &unqueued, json!({"status": "backlog"})).await;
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

/// Reproduce pre-cutover history directly. No write operation accepts a child.
async fn historical_child(parent: &Value, position: i64) -> Value {
    let id = db::sql(
        r#"INSERT INTO tasks(project_id,parent_id,position,status,title,brief,created_at,updated_at,deliverables)
           SELECT project_id,id,?2,'todo','Sub','Saved work',created_at,updated_at,
               '[{"type":"review","id":"look","description":"Inspect"}]' FROM tasks WHERE id=?1 RETURNING id"#,
    )
    .unwrap()
    .bind(parent.as_i64().unwrap())
    .bind(position)
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    json!(id)
}

async fn history_fixture(s: &TestState, project: i64) -> Value {
    let task = backlog_task(s, project).await;
    for position in 1..=2 {
        historical_child(&task, position).await;
    }
    json!({"data":show(s,&task).await})
}

#[laravel::test(app = crate::app::testing)]
async fn task_objective_rejects_removed_fields_atomically(app: Application) {
    let (s, project) = ready(&app).await;
    let id = backlog_task(&s, project).await;
    let before = show(&s, &id).await;
    for status in ["backlog", "todo"] {
        let base = json!({"project_id":project,"title":"Rejected","brief":READY,"status":status});
        assert_eq!(
            create(&s, base.clone()).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        for field in ["parent_id", "subtasks", "deliverables", "objectives"] {
            for value in [Value::Null, json!([]), id.clone()] {
                for mixed in [true, false] {
                    let mut request = base.clone();
                    let mut patch = json!({"title":"Changed","blocked_by":[]});
                    for body in [&mut request, &mut patch] {
                        if mixed {
                            body["objectives"] = command();
                        }
                        body[field] = value.clone();
                    }
                    for (response, body) in
                        [create(&s, request).await, update(&s, &id, patch).await]
                    {
                        assert_eq!(response, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
                        assert!(
                            body["error"]["details"]["fields"][field].is_array(),
                            "{body}"
                        );
                    }
                }
            }
        }
    }
    assert_eq!(show(&s, &id).await, before);
    assert_eq!(
        call(&s, Method::GET, T, None).await.1["data"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(provisions().await, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn create_checks_every_field(app: Application) {
    let (s, project) = ready(&app).await;
    let (status, body) = create(
        &s,
        json!({"project_id": "x", "title": " ", "status": "running", "mode": "automatic",
 "objectives":[{"id":"Bad","position":0,"title":""}]}),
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
        "objectives.0.id",
        "objectives.0.position",
        "objectives.0.title",
    ] {
        assert!(fields.contains_key(field), "{field}: {body}");
    }
    let (status, body) = create(
        &s,
        json!({"project_id": 999, "title": "t", "brief":"b","objectives":command()}),
    )
    .await;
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
        json!({"project_id": project, "title": "t", "brief":"b","objectives":command()}),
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
            json!({"project_id": project, "title": title, "brief":"b","objectives":command()}),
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
        json!({"reason": "turn_failed", "message": "The turn failed.", "since": "2026-12-07T10:00:00Z", "failure": null})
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
    for invalid in [
        "status=settling",
        "view=other",
        "lane=running",
        "status=todo&lane=open",
    ] {
        let (status, body) = call(&s, Method::GET, &format!("{T}?{invalid}"), None).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"),
            "{invalid}"
        );
    }
}

/// Activity and update times on show, the default list and the summary list.
async fn activity_of(s: &TestState, id: &Value) -> [(Value, Value); 3] {
    let task = show(s, id).await;
    let listed = async |url: &str| {
        let (status, list) = call(s, Method::GET, url, None).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        list["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == *id)
            .unwrap()
            .clone()
    };
    [
        task,
        listed(T).await,
        listed(&format!("{T}?view=summary")).await,
    ]
    .map(|view| (view["last_activity_at"].clone(), view["updated_at"].clone()))
}

/// Without a workflow, `last_activity_at` on `task:show` and `task:list` is the latest `updated_at` of the task and
/// its subtasks, compared as times rather than text. A subtask's newer change moves its task's `last_activity_at`, never
/// its `updated_at`.
#[laravel::test(app = crate::app::testing)]
async fn last_activity_at_is_the_latest_change_of_the_task_and_its_subtasks(app: Application) {
    let (s, project) = ready(&app).await;
    let body = history_fixture(&s, project).await;
    let id = body["data"]["id"].clone();
    let subtasks: Vec<i64> = body["data"]["subtasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_i64().unwrap())
        .collect();
    assert_eq!(body["data"]["last_activity_at"], body["data"]["updated_at"]);
    let link = format!(
        "[{}](orbit://task/{})",
        body["data"]["title"].as_str().expect("title"),
        body["data"]["id"]
    );
    assert_eq!(body["data"]["link"], link);
    let set = |task: i64, at: &'static str| async move {
        db::sql("UPDATE tasks SET updated_at = ?2 WHERE id = ?1")
            .unwrap()
            .bind(task)
            .bind(at)
            .statement()
            .await
            .unwrap();
    };

    // As text, `10:00:00Z` sorts after `10:00:00.500Z`.
    set(id.as_i64().unwrap(), "2026-12-07 10:00:00+00:00").await;
    set(subtasks[0], "2026-12-07T10:00:00Z").await;
    set(subtasks[1], "2026-12-07 10:00:00.5+00:00").await;
    for (activity, updated) in activity_of(&s, &id).await {
        assert_eq!(activity, "2026-12-07T10:00:00.500Z");
        assert_eq!(updated, "2026-12-07T10:00:00Z");
    }

    set(subtasks[0], "2026-12-07 10:30:00.250+00:00").await;
    for (activity, updated) in activity_of(&s, &id).await {
        assert_eq!(activity, "2026-12-07T10:30:00.250Z");
        assert_eq!(updated, "2026-12-07T10:00:00Z");
    }

    // The task's own newer change leads again.
    set(id.as_i64().unwrap(), "2026-12-07 11:00:00.000+00:00").await;
    for (activity, updated) in activity_of(&s, &id).await {
        assert_eq!(activity, "2026-12-07T11:00:00Z");
        assert_eq!(updated, activity);
    }
}

#[laravel::test(app = crate::app::testing)]
async fn task_objective_removed_project_setting_is_rejected(app: Application) {
    let (s, _) = ready(&app).await;
    let p = "/api/v1/projects/shop";
    let (_, body) = call(&s, Method::GET, p, None).await;
    assert!(body["data"].get("task_orchestration").is_none());
    for value in [Value::Null, json!({"reviewer_agent":"per_subtask"})] {
        let (status, body) = call(
            &s,
            Method::PATCH,
            p,
            Some(json!({"task_orchestration":value})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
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
    let body = history_fixture(&s, project).await;
    let id = body["data"]["id"].as_i64().unwrap();
    db::sql("UPDATE task_project_settings SET implementer_agent = 'per_subtask', reviewer_agent = 'per_task_group'
         WHERE project_id = ?1")
        .unwrap()
        .bind(project)
        .statement()
        .await
        .unwrap();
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

/// `task:start` guidance is published with its limit in the served document and the MCP tool, and refused the same way
/// over both when it is invalid or no implementer turn can use it.
#[laravel::test(app = crate::app::testing_mcp)]
async fn task_start_guidance_is_published_and_refused_over_http_and_mcp(app: Application) {
    let (s, project) = ready(&app).await;
    let (status, document) = call(&s, Method::GET, "/api/v1/openapi.json", None).await;
    assert_eq!(status, StatusCode::OK);
    let start = &document["paths"]["/api/v1/tasks/{task}/start"]["post"];
    let served = &start["requestBody"]["content"]["application/json"]["schema"];
    let listed = s
        .app
        .request(Method::POST, "/mcp")
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .await;
    let listed: Value = serde_json::from_str(&listed.text()).unwrap();
    let tool_input = &listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "task-start")
        .unwrap()["inputSchema"];
    for schema in [served, tool_input] {
        let guidance = &schema["properties"]["guidance"];
        assert_eq!(guidance["type"], "string", "{schema}");
        assert_eq!(guidance["maxLength"], 2000);
        let required = schema["required"].as_array();
        assert!(required.is_none_or(|names| !names.contains(&json!("guidance"))));
    }

    let created = create_unqueued(
        &s,
        json!({"project_id": project, "title": "Fix checkout", "status": "todo", "brief": READY,
            "objectives": command()}),
    )
    .await;
    let id = &created["id"];
    let before = show(&s, id).await;
    for (guidance, expected, reason) in [
        (
            json!(" \n"),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
        ),
        (
            json!("x".repeat(2001)),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
        ),
        (
            json!(7),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
        ),
        (
            json!("Try again."),
            StatusCode::CONFLICT,
            "tasks.guidance_unused",
        ),
    ] {
        let path = format!("{T}/{id}/start");
        let (status, body) =
            call(&s, Method::POST, &path, Some(json!({"guidance": guidance}))).await;
        assert_eq!((status, code(&body)), (expected, reason), "{body}");
        let (body, error) = tool(&s, "task-start", json!({"task": id, "guidance": guidance})).await;
        assert!(error, "{body}");
        assert_eq!(code(&body), reason, "{body}");
    }
    assert_eq!(show(&s, id).await, before);
}

/// A Backlog draft over HTTP and MCP: its provenance round-trips, an incomplete draft is saved in backlog, concurrent
/// and sequential retries of one `submission_id` answer one task, a changed request conflicts, and a foreign repository
/// or a caller without Hub access is refused with nothing recorded.
#[laravel::test(app = crate::app::testing_mcp)]
async fn a_backlog_draft_keeps_its_provenance_and_answers_its_retries_once(app: Application) {
    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    let (s, project) = ready(&app).await;
    let tasks = async || -> i64 {
        db::sql("SELECT COUNT(*) FROM tasks")
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap()
            .unwrap()
    };
    let draft = |submission: uuid::Uuid| {
        json!({
            "project_id": project, "title": "Save drafts","objectives":command(), "brief": "Draft.",
            "submission_id": submission, "repo": "acme/shop", "base_ref": "main", "base_commit": SHA,
            "excluded_changes": ["Leave the checkout pin alone."], "source_link": "conn:thread/0193f6d2",
        })
    };
    let submission = uuid::Uuid::new_v4();
    let ((first, created), (second, retried)) = tokio::join!(
        call(&s, Method::POST, T, Some(draft(submission))),
        call(&s, Method::POST, T, Some(draft(submission))),
    );
    assert_eq!(
        (first, second),
        (StatusCode::CREATED, StatusCode::CREATED),
        "{created} {retried}"
    );
    let id = created["data"]["id"].clone();
    assert_eq!(retried["data"]["id"], id);
    assert_eq!(tasks().await, 1);
    let task = show(&s, &id).await;
    assert_eq!(task["status"], "backlog");
    assert_eq!(task["todo_readiness"]["ready"], false);
    assert_eq!(task["hub"]["available_actions"], json!(["cancel"]));
    assert_eq!(
        task["provenance"],
        json!({"repo": "acme/shop", "base_ref": "main", "base_commit": SHA,
            "excluded_changes": ["Leave the checkout pin alone."], "source_link": "conn:thread/0193f6d2"})
    );
    // MCP takes the same arguments and the same submission.
    let (replayed, error) = tool(&s, "task-create", draft(submission)).await;
    assert!(!error, "{replayed}");
    assert_eq!(replayed["data"]["id"], id);

    let mut changed = draft(submission);
    changed["title"] = json!("Another draft");
    let (status, body) = call(&s, Method::POST, T, Some(changed)).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "tasks.submission_conflict")
    );
    let mut foreign = draft(uuid::Uuid::new_v4());
    foreign["repo"] = json!("acme/other");
    let (status, body) = call(&s, Method::POST, T, Some(foreign)).await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "tasks.repository_mismatch"
        )
    );
    db::insert_node("guest", "10.44.0.82", &[], chrono::Utc::now())
        .await
        .unwrap();
    db::access::set_address("guest", Some("10.44.0.82"))
        .await
        .unwrap();
    let response = s
        .app
        .request(Method::POST, T)
        .with_ip(std::net::Ipv4Addr::new(10, 44, 0, 82))
        .json(draft(uuid::Uuid::new_v4()))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(tasks().await, 1);
}

/// A submission is its node's, over HTTP and MCP: one from before the nodes had identities and a new one each answer
/// their task after a rename, and a node that takes the name later has neither.
#[laravel::test(app = crate::app::testing_mcp)]
async fn a_submission_follows_its_node_and_not_its_name(app: Application) {
    const LAPTOP: std::net::Ipv4Addr = std::net::Ipv4Addr::new(10, 44, 0, 61);
    const OTHER: std::net::Ipv4Addr = std::net::Ipv4Addr::new(10, 44, 0, 62);
    let (s, project) = ready(&app).await;
    let operator = async |ip: std::net::Ipv4Addr| {
        let now = chrono::Utc::now();
        db::access::insert_operator_node("laptop", &ip.to_string(), "macos", now)
            .await
            .unwrap();
        db::access::add_grant("laptop", crate::api::tests::SERVING_NODE, now)
            .await
            .unwrap();
    };
    let draft = |submission: uuid::Uuid, title: &str| {
        json!({"project_id": project, "title": title, "objectives": command(), "brief": "Draft.",
            "submission_id": submission})
    };
    let http = async |ip, body: Value| {
        let answer = s.app.request(Method::POST, T).with_ip(ip).json(body).await;
        (answer.status(), answer.json())
    };
    let mcp = async |ip, body: Value| {
        let answer = s
            .app
            .request(Method::POST, "/mcp")
            .with_ip(ip)
            .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "task-create", "arguments": body}}))
            .await;
        let result = answer.json()["result"].clone();
        let body: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        (result["isError"].as_bool().unwrap(), body)
    };
    let callers = async || -> Vec<String> {
        db::sql("SELECT DISTINCT caller FROM task_submissions ORDER BY caller")
            .unwrap()
            .select()
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get(0).unwrap())
            .collect()
    };
    operator(LAPTOP).await;
    let mut submissions = Vec::new();
    for migrated in [true, false] {
        let submission = uuid::Uuid::new_v4();
        let (status, body) = http(LAPTOP, draft(submission, "Draft")).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        submissions.push((submission, body["data"]["id"].clone()));
        if migrated {
            orbit_hub_core::testing::before_node_ids().await;
            assert_eq!(callers().await, ["laptop"]);
            crate::app::migrate().await.unwrap();
        }
    }
    let laptop = db::node_ids::require("laptop").await.unwrap().to_string();
    assert_eq!(callers().await, std::slice::from_ref(&laptop));

    db::sql("UPDATE nodes SET name = 'renamed' WHERE name = 'laptop'")
        .unwrap()
        .update()
        .await
        .unwrap();
    operator(OTHER).await;
    for (submission, id) in &submissions {
        let (status, body) = http(LAPTOP, draft(*submission, "Draft")).await;
        assert_eq!((status, &body["data"]["id"]), (StatusCode::CREATED, id));
        let (error, body) = mcp(LAPTOP, draft(*submission, "Draft")).await;
        assert_eq!((error, &body["data"]["id"]), (false, id), "{body}");
        let (status, body) = http(LAPTOP, draft(*submission, "Changed")).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "tasks.submission_conflict")
        );
        let (error, body) = mcp(LAPTOP, draft(*submission, "Changed")).await;
        assert_eq!((error, code(&body)), (true, "tasks.submission_conflict"));

        let (error, body) = mcp(OTHER, draft(*submission, "Changed")).await;
        assert!(!error, "{body}");
        let own = body["data"]["id"].clone();
        assert_ne!(own, *id);
        let (status, body) = http(OTHER, draft(*submission, "Changed")).await;
        assert_eq!((status, &body["data"]["id"]), (StatusCode::CREATED, &own));
    }
    assert_eq!(callers().await.len(), 2);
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
    // A list row is the read without its show-only `evidence`, `delivery_revisions` and `interventions`.
    let mut row = shown["data"].clone();
    row.as_object_mut().unwrap().remove("evidence");
    row.as_object_mut().unwrap().remove("delivery_revisions");
    row.as_object_mut().unwrap().remove("interventions");
    assert!(listed["data"].as_array().unwrap().contains(&row));
    assert_eq!(shown["data"]["hub"]["conn_server"], "unknown");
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
    db::instances::restrict_guest(instance.id, db::instances::RestrictedGuestOwner::Task)
        .await
        .unwrap();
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
        json!({"project_id": project, "title": "Tool", "brief": "b", "objectives":command()}),
    )
    .await;
    assert!(!error, "{created}");
    let id = created["data"]["id"].clone();
    let (shown, _) = tool(&s, "task-show", json!({"task": id})).await;
    assert_eq!(shown["data"], show(&s, &id).await);
    assert_eq!(shown["data"]["hub"]["available_actions"], json!(["cancel"]));
    let (listed, _) = tool(&s, "task-list", json!({"project_id": project})).await;
    let mut row = shown["data"].clone();
    assert!(row.as_object_mut().unwrap().remove("evidence").is_some());
    assert_eq!(
        row.as_object_mut().unwrap().remove("delivery_revisions"),
        Some(json!([]))
    );
    assert_eq!(
        row.as_object_mut().unwrap().remove("interventions"),
        Some(json!([]))
    );
    assert_eq!(listed["data"][0], row);
    assert_eq!(listed["meta"]["next_cursor"], Value::Null);
    let (filtered, error) = tool(&s, "task-list", json!({"needs_attention": true})).await;
    assert!(!error, "{filtered}");
    assert_eq!(filtered["data"], json!([]));
    let (updated, _) = tool(&s, "task-update", json!({"task": id, "title": "Renamed"})).await;
    assert_eq!(updated["data"]["title"], "Renamed");
    let (refused, error) = tool(&s, "task-destroy", json!({"task": id})).await;
    assert!(error);
    assert_eq!(refused["status"], 409);
    assert_eq!(refused["error"]["code"], "tasks.not_ready");
}

/// `task:archive` over HTTP and MCP answers the task as `task:show` does, with `archived_at`; it refuses a task that
/// has not ended, a subtask and a held task, repeats without change, and publishes exactly one `task.updated` after
/// the commit, naming the task only.
#[laravel::test(app = crate::app::testing_mcp)]
async fn task_archive_answers_like_task_show_over_http_and_mcp_and_publishes_once(
    app: Application,
) {
    let (s, project) = ready(&app).await;
    let created = history_fixture(&s, project).await;
    let id = created["data"]["id"].clone();
    let subtask = created["data"]["subtasks"][0]["id"].clone();
    assert_eq!(created["data"]["archived_at"], Value::Null);
    let archive = format!("{T}/{id}/archive");

    let (status, body) = call(&s, Method::POST, &archive, None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "tasks.not_archivable")
    );
    let (status, body) = call(&s, Method::POST, &format!("{T}/{subtask}/archive"), None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "tasks.subtask_lifecycle")
    );
    let (status, body) = call(&s, Method::POST, &format!("{T}/99999/archive"), None).await;
    assert_eq!((status, code(&body)), (StatusCode::NOT_FOUND, "not_found"));

    db::sql("UPDATE tasks SET status = 'cancelled' WHERE id = ?1")
        .unwrap()
        .bind(id.as_i64().unwrap())
        .statement()
        .await
        .unwrap();
    wake_updates(&app).await;
    // Another step holding the task refuses the archive and changes nothing.
    let host = app.resolve::<dyn orbit_extension::Host>().await;
    let held = host.try_lock("tasks", &id.to_string()).unwrap();
    let (status, body) = call(&s, Method::POST, &archive, None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "extension.busy")
    );
    drop(held);
    assert_eq!(show(&s, &id).await["archived_at"], Value::Null);
    assert!(wake_updates(&app).await.is_empty());
    let archived_annotation_tasks = db::sql("SELECT count(*) FROM archived_annotation_tasks")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap();
    assert_eq!(
        archived_annotation_tasks,
        Some(0),
        "a refused archive purges no annotation"
    );

    let (status, body) = call(&s, Method::POST, &archive, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["subtasks"][0]["deliverables"][0]["id"], "look");
    let archived_at = body["data"]["archived_at"].clone();
    assert!(archived_at.is_string(), "{body}");
    assert_eq!(body["data"], show(&s, &id).await);
    let updates = wake_updates(&app).await;
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert_eq!(updates[0]["type"], "task.updated");
    assert_eq!(updates[0]["id"], id);
    // The event names the task only: no conversation text.
    assert_eq!(updates[0]["data"], json!({"task_id": id}));
    // The Hub recorded the task and both subtasks as archived for its annotations, in the archive's transaction,
    // and drained the purge after the commit.
    let archived_ids = db::sql("SELECT task_id FROM archived_annotation_tasks ORDER BY task_id")
        .unwrap()
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get::<i64>(0).unwrap())
        .collect::<Vec<_>>();
    let mut expected = vec![id.as_i64().unwrap()];
    expected.extend(
        created["data"]["subtasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|subtask| subtask["id"].as_i64().unwrap()),
    );
    expected.sort_unstable();
    assert_eq!(archived_ids, expected);
    let queued = db::sql("SELECT count(*) FROM annotation_purge_files")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap();
    assert_eq!(queued, Some(0));

    let (repeated, error) = tool(&s, "task-archive", json!({"task": id})).await;
    assert!(!error, "{repeated}");
    assert_eq!(repeated, body);
    let (status, again) = call(&s, Method::POST, &archive, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again["data"]["archived_at"], archived_at);
    assert!(
        wake_updates(&app).await.is_empty(),
        "a repeat publishes nothing"
    );
}

/// `task:history` over HTTP and MCP answers the same page of an ended task's attempts with their stored exports and
/// availability, keeps a subtask to its own agents and never shows a sibling task's attempt, refuses a caller without
/// Hub access, starts no Operation, and answers `archived` with no content once the task is archived.
#[laravel::test(app = crate::app::testing_mcp)]
async fn task_show_evidence_of_an_ended_task_has_attempt_history_over_http_and_mcp(
    app: Application,
) {
    let (s, project) = ready(&app).await;
    let created = history_fixture(&s, project).await;
    let (_, sibling) = create(
        &s,
        json!({"project_id": project, "title": "Sibling", "brief":"b","objectives":command()}),
    )
    .await;
    let id = created["data"]["id"].as_i64().unwrap();
    let subtask = created["data"]["subtasks"][0]["id"].as_i64().unwrap();
    let sibling = sibling["data"]["id"].as_i64().unwrap();
    db::sql("UPDATE tasks SET status = 'cancelled' WHERE id IN (?1, ?2)")
        .unwrap()
        .bind(id)
        .bind(sibling)
        .statement()
        .await
        .unwrap();
    let agent = async |task: i64, scope: i64, kind: &str, role: &str| -> i64 {
        db::sql(
            "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, created_at)
             VALUES (?1, ?2, ?3, ?4, 'codex', 'test-model', 'high', 'done', '2026-01-01 00:00:00+00:00') RETURNING id",
        )
        .unwrap()
        .bind(task)
        .bind(scope)
        .bind(role)
        .bind(kind)
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
    };
    let conversation = async |agent: i64, thread: &str| -> i64 {
        db::sql(
            "INSERT INTO task_agent_conversations (agent_id, environment_id, conversation_id, provider, model)
             VALUES (?1, 'env-1', ?2, 'codex', 'test-model') RETURNING id",
        )
        .unwrap()
        .bind(agent)
        .bind(thread)
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
    };
    let implementer = agent(id, subtask, "per_subtask", "implementer").await;
    let reviewer = agent(id, id, "per_task_group", "reviewer").await;
    let other = agent(sibling, sibling, "per_task_group", "reviewer").await;
    let first = conversation(implementer, "impl-1").await;
    let second = conversation(implementer, "impl-2").await;
    let review = conversation(reviewer, "rev-1").await;
    let foreign = conversation(other, "sibling-1").await;
    for (attempt, status, reason) in [
        (first, "complete", None),
        (
            second,
            "incomplete",
            Some("conn.unavailable: Conn did not answer the task history request"),
        ),
        (foreign, "complete", None),
    ] {
        db::sql(
            "INSERT INTO task_conversation_exports
                (conversation_id, messages, tool_activity, exported_at, envelope_version, status, reason, omitted)
             VALUES (?1, '[{\"text\":\"hi\"}]', '[]', '2026-01-01 00:00:00+00:00', 1, ?2, ?3, ?4)",
        )
        .unwrap()
        .bind(attempt)
        .bind(status)
        .bind(reason)
        .bind(reason.map(|_| "{\"items\":1}"))
        .statement()
        .await
        .unwrap();
    }
    db::sql(
        "INSERT INTO task_conversation_child_exports
            (conversation_id, environment_id, child_thread_id, messages, tool_activity, exported_at)
         VALUES (?1, 'env-1', 'child-1', '[]', '[]', '2026-01-01 00:00:00+00:00')",
    )
    .unwrap()
    .bind(second)
    .statement()
    .await
    .unwrap();
    let operations = || async {
        db::sql("SELECT count(*) FROM operations")
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap()
            .unwrap()
    };
    let before = operations().await;

    let history = format!("{T}/{id}/history");
    let (status, body) = call(&s, Method::GET, &history, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let attempts = body["data"]["attempts"].as_array().unwrap();
    let ids: Vec<i64> = attempts.iter().map(|a| a["id"].as_i64().unwrap()).collect();
    assert_eq!(
        ids,
        [first, second, review],
        "the sibling's attempt stays out"
    );
    assert_eq!(attempts[0]["history"]["status"], "complete");
    assert_eq!(attempts[0]["history"]["messages"][0]["text"], "hi");
    assert_eq!(attempts[0]["subtask_id"], subtask);
    assert_eq!(attempts[1]["history"]["status"], "incomplete");
    assert_eq!(attempts[1]["history"]["omitted"], json!({"items": 1}));
    assert_eq!(attempts[1]["children"][0]["conn"]["thread_id"], "child-1");
    assert_eq!(attempts[2]["history"]["status"], "unavailable");
    assert_eq!(attempts[2]["subtask_id"], Value::Null);
    assert_eq!(body["meta"]["next_cursor"], Value::Null);
    let (mcp, error) = tool(&s, "task-history", json!({"task": id})).await;
    assert!(!error, "{mcp}");
    assert_eq!(mcp, body);

    let (status, page) = call(&s, Method::GET, &format!("{history}?limit=2"), None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["data"]["attempts"].as_array().unwrap().len(), 2);
    let cursor = page["meta"]["next_cursor"].as_str().unwrap().to_owned();
    let (rest, error) = tool(
        &s,
        "task-history",
        json!({"task": id, "limit": 2, "cursor": cursor}),
    )
    .await;
    assert!(!error, "{rest}");
    assert_eq!(rest["data"]["attempts"][0]["id"], review);

    let (status, own) = call(&s, Method::GET, &format!("{T}/{subtask}/history"), None).await;
    assert_eq!(status, StatusCode::OK, "{own}");
    assert_eq!(own["data"]["attempts"].as_array().unwrap().len(), 2);
    for (task, attempt) in [(id, foreign), (subtask, review), (sibling, first)] {
        let (status, refused) = call(
            &s,
            Method::GET,
            &format!("{T}/{task}/history?attempt={attempt}"),
            None,
        )
        .await;
        assert_eq!(
            (status, code(&refused)),
            (StatusCode::NOT_FOUND, "not_found")
        );
    }
    let (status, refused) = call(&s, Method::GET, &format!("{history}?limit=21"), None).await;
    assert_eq!(
        (status, code(&refused)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed")
    );

    db::insert_node("outsider", "10.44.0.82", &[], chrono::Utc::now())
        .await
        .unwrap();
    db::access::set_address("outsider", Some("10.44.0.82"))
        .await
        .unwrap();
    let response = s
        .app
        .request(Method::GET, history.clone())
        .with_ip(std::net::Ipv4Addr::new(10, 44, 0, 82))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(operations().await, before, "reads start no Operation");

    let (status, _) = call(&s, Method::POST, &format!("{T}/{id}/archive"), None).await;
    assert_eq!(status, StatusCode::OK);
    let (archived, error) = tool(&s, "task-history", json!({"task": id})).await;
    assert!(!error, "{archived}");
    assert!(archived["data"]["archived_at"].is_string(), "{archived}");
    for attempt in archived["data"]["attempts"].as_array().unwrap() {
        assert_eq!(attempt["history"]["status"], "archived");
        assert_eq!(attempt["history"]["messages"], Value::Null);
        assert_eq!(attempt["children"], json!([]));
    }
    let (_, untouched) = call(&s, Method::GET, &format!("{T}/{sibling}/history"), None).await;
    assert_eq!(
        untouched["data"]["attempts"][0]["history"]["status"],
        "complete"
    );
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

/// These relay fixtures have no repository. Verify that a failed export holds the
/// reviewer, then load the pending review as saved by the previous Hub. Its
/// in-flight relay, model replay and unpublished approval must still work.
async fn resume_legacy_review(app: &Application, instance: u64) {
    let instance = i64::try_from(instance).unwrap();
    let task = db::sql("SELECT task_id FROM task_instances WHERE instance_id = ?1")
        .unwrap()
        .bind(instance)
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap();
    if db::sql("SELECT merged_at IS NOT NULL FROM tasks WHERE id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<bool>()
        .await
        .unwrap()
        .unwrap()
    {
        return;
    }
    let state = app.resolve::<crate::AppState>().await;
    let mut releases = state
        .locks
        .releases(Some(std::time::Duration::from_secs(10)));
    while !db::sql(
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND attention_reason = 'publish_failed')",
    )
    .unwrap()
    .bind(task)
    .scalar::<bool>()
    .await
    .unwrap()
    .unwrap()
    {
        assert!(
            releases.next().await,
            "expected a failed export for task {task}"
        );
    }
    // The publication schedules its park before it lets go of the task, so the lock first, then the park.
    task_settled(app, task).await;
    settle_refused_park(app, instance).await;
    task_settled(app, task).await;
    let copy = db::instances::get(instance).await.unwrap().unwrap();
    assert_eq!(
        copy.power, "awake",
        "the fixture's node must refuse the sleep"
    );
    for sql in [
        "UPDATE task_workflows SET state = json_remove(state, '$.review.delivery')
         WHERE task_id = ?1 AND json_extract(state, '$.review.delivery') IS NOT NULL RETURNING task_id",
        "DELETE FROM task_retries WHERE task_id = ?1 AND kind = 'publish' RETURNING task_id",
        "UPDATE tasks SET attention_reason = NULL, attention_since = NULL, attention_message = NULL
         WHERE id = ?1 AND attention_reason = 'publish_failed' RETURNING id",
    ] {
        assert_eq!(db::sql(sql).unwrap().bind(task).scalar::<i64>().await.unwrap(), Some(task));
    }
    crate::extensions::reconcile_runtime("tasks").await;
}

/// The answer of a fixture's node that keeps a waiting task's Instance awake: [`resume_legacy_review`] sends the review
/// to it, and a parked one would hold the review back until a wake.
fn sleep_refused() -> orbit_proto::ActionError {
    orbit_proto::ActionError::coded(
        "instance.sleep_would_stop",
        "The fixture's memory does not fit in swap.",
    )
}

/// Waits for any background `park::schedule` attempt (and its refused `instance.sleep`
/// Operation, if started) to settle so subsequent pull-count assertions and synchronous steps
/// observe an awake, unlocked Instance.
async fn settle_refused_park(app: &Application, instance: i64) {
    crate::extensions::settle_background().await;
    if let Some(op) = db::latest_instance_operation(instance, crate::operations::power::SLEEP)
        .await
        .unwrap()
        && matches!(op.status, db::Status::Queued | db::Status::Running)
    {
        app.resolve::<dyn orbit_extension::Host>()
            .await
            .wait_operation(op.id, std::time::Duration::from_secs(10))
            .await
            .unwrap();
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
            "objectives":self::command(),
        })).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let task = &body["data"]["id"];
        // Entering todo starts the task: no task:start.
        let started = auto_start(app).await;
        assert_eq!(started.status, db::Status::Succeeded, "{started:?}");
        let instance = show(s, task).await["instance_id"].as_u64().unwrap();
        let turns = || {
            agent
                .runs()
                .into_iter()
                .filter(|r| r.kind == rpc::kind::TASK_TURN && r.params["instance_id"] == instance)
                .collect::<Vec<_>>()
        };
        let initial = turns().pop().unwrap();
        let prompt = initial.params["prompt"].as_str().unwrap();
        assert_eq!(prompt.matches("Project policy v1").count(), 1);
        assert_eq!(prompt.matches("Receipt handoff ID: ").count(), 1);
        assert!(prompt.contains("Write a delivery receipt"));
        assert!(!prompt.contains(command));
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
                "objective_evidence":[{"id":"tests","evidence":"Verified tests"}],"verification_summary": "The implementer reports success.",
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
                "objectives": [{"id":"tests", "command":"cargo test", "directory":"."}],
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
        if command == "composer check" {
            assert_eq!(turns().len(), 1);
            resume_legacy_review(app, instance).await;
            // A round skips a task that still has work in flight. The Hub's next one starts the turn.
            for _ in 0..100 {
                if turns().len() > 1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                crate::extensions::reconcile_runtime("tasks").await;
            }
        }
        let turns = turns();
        let shown = show(s, task).await;
        match command {
            "composer check" => {
                assert_eq!(shown["status"], "reviewing");
                assert_eq!(turns.len(), 2);
                assert_eq!(turns[1].params["target"]["type"], "review");
                let (_, agents) = call(s, Method::GET, &format!("{T}/{task}/agents"), None).await;
                assert!(agents["data"].as_array().unwrap().iter().any(|agent| {
                    agent["role"] == "reviewer"
                        && agent["conn"]["thread_id"] == format!("mcp:review:reviewer-{instance}")
                }));
                let prompt = turns[1].params["prompt"].as_str().unwrap();
                assert!(
                    prompt.contains(&format!("Independently review checked commit {CANDIDATE}"))
                );
                assert!(prompt.contains("Status: passed, exit code 0"));
                assert!(prompt.contains("Objective tests: passed"));
                assert!(prompt.contains("| verified tests"));
                assert!(prompt.contains("Write a review receipt"));
                assert_eq!(prompt.matches("Project policy v1").count(), 1);
                assert_eq!(prompt.matches("Receipt handoff ID: ").count(), 1);
                assert!(!prompt.contains(command));
            }
            "exit 7" => {
                assert_eq!(shown["status"], "running");
                assert_eq!(check.error_code.as_deref(), Some("tasks.check_failed"));
                assert_eq!(turns.len(), 2);
                assert_eq!(turns[1].params["target"]["thread_id"], delivery.thread_id);
                let prompt = turns[1].params["prompt"].as_str().unwrap();
                assert!(prompt.contains(&format!(
                    "The Project check on {CANDIDATE} exited with code 7"
                )));
                assert!(prompt.contains("Fix the failure and deliver a new commit"));
                assert!(prompt.contains("Write a delivery receipt"));
                assert_eq!(prompt.matches("Project policy v1").count(), 1);
                assert_eq!(prompt.matches("Receipt handoff ID: ").count(), 1);
                assert!(prompt.contains("| assertion failed"));
                assert!(
                    prompt.contains("[REDACTED]") && !prompt.contains("synthetic-private-value")
                );
                assert!(!prompt.contains(command));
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
        json!({"project_id": project, "title": "Plan", "brief":"Draft","objectives":command()}),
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
    let default = orbit_hub_test_support::instance_on("dev", slug, "laravel-app", "active").await;
    db::instances::set_seed(default, &format!("seed-{C1}"), C1, now)
        .await
        .unwrap();
    let project = db::instances::get(default)
        .await
        .unwrap()
        .unwrap()
        .project_id;
    on_autopilot(project).await;
    assert_eq!(project, ids + 1, "the resume test's own Project ID");
    (default, project)
}

/// A `todo` task whose start is not queued, as one that entered `todo` just before a Hub restart: `task:start`
/// starts it, and the Hub's start queues it. It is created in `backlog` and moved to `todo` without the automatic
/// start, so a test drives the start itself.
async fn todo_task(s: &TestState, project: i64) -> Value {
    let body = create_unqueued(
        s,
        json!({"project_id": project, "title": "Fix", "status": "todo", "brief": READY, "objectives":command()}),
    )
    .await;
    body["id"].clone()
}

/// A ready task in `backlog`: it never starts.
async fn backlog_task(s: &TestState, project: i64) -> Value {
    let (status, body) = create(
        s,
        json!({"project_id": project, "title": "Fix", "brief": READY, "objectives":command()}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["id"].clone()
}

/// `task:create` of a `todo` task, made in `backlog` and moved to `todo` in the database, so its start is not queued
/// (see [`todo_task`]). Answers the task.
async fn create_unqueued(s: &TestState, mut body: Value) -> Value {
    assert_eq!(body["status"], "todo", "{body}");
    body["status"] = json!("backlog");
    let (status, created) = create(s, body).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["data"]["id"].clone();
    move_to_todo_unqueued(s, &id).await;
    show(s, &id).await
}

/// Moves an unreviewed task to `todo` in the database, without queuing its start (see
/// [`todo_task`]).
async fn move_to_todo_unqueued(s: &TestState, id: &Value) {
    assert_eq!(show(s, id).await["todo_readiness"]["ready"], true);
    db::sql("UPDATE tasks SET status = 'todo', ready_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(id.as_i64().unwrap())
        .bind(chrono::Utc::now().format("%F %T%.f%:z").to_string())
        .statement()
        .await
        .unwrap();
}

/// Waits for the automatic start that a task's move into `todo` began, and any queue drain it woke, and answers its
/// `tasks.provision` Operation.
async fn auto_start(app: &Application) -> db::Operation {
    crate::extensions::settle_background().await;
    let started = last_provision().await;
    app.resolve::<dyn orbit_extension::Host>()
        .await
        .wait_operation(started.id, std::time::Duration::from_secs(10))
        .await
        .unwrap();
    crate::extensions::settle_background().await;
    db::get_operation(started.id).await.unwrap().unwrap()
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

async fn queued_name(id: &Value) -> String {
    assert_eq!(reserved(id).await, None);
    db::sql("SELECT name FROM task_start_queue WHERE task_id = ?1")
        .unwrap()
        .bind(id.as_i64().unwrap())
        .scalar::<String>()
        .await
        .unwrap()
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

/// A start refused because the default is refreshing waits without a lock, survives a restart, ignores backlog
/// and cancelled tasks, and resumes on the signal the deploy's end sends; a different failure then ends the request.
#[laravel::test(app = crate::app::testing)]
async fn a_start_waits_for_the_default_refresh_and_resumes_once(app: Application) {
    use orbit_extension::OperationStatus;

    let s = state(&app).await;
    let (default, project) = waiting_fixture(&s, "refresh", 1000).await;
    let deploy = running_deploy(default).await;
    let (waiting, untouched, cancelled) = (
        todo_task(&s, project).await,
        backlog_task(&s, project).await,
        todo_task(&s, project).await,
    );

    // The start waits: its Operation succeeds, names the wait, and leaves the task todo without a lock.
    let result = start_task(&app, &s, &waiting, None).await;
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

    // At Hub start the requested start tries once more; the deploy still runs, so it keeps waiting.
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
    assert_eq!(untouched["status"], "backlog");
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
    orbit_hub_test_support::github::store_app(orbit_hub_test_support::github::TEST_KEY).await;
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
    for (status, step, operation, reason) in [
        (
            "running",
            json!({"Checking": {"handoff": 1, "commit": commit, "operation": check.id}}),
            None,
            Some("check_failed"),
        ),
        // Every approval publishes, so a publication the restart cut off runs again instead of being flagged, and so
        // does one that never started. This fixture has no review receipt, so the replay stops before it publishes or
        // flags anything.
        (
            "waiting_for_review",
            json!({"Approved": commit}),
            Some(publish.id),
            None,
        ),
        (
            "waiting_for_review",
            json!({"Approved": commit}),
            None,
            None,
        ),
    ] {
        let (_, body) = create(
            &s,
            json!({
                "project_id": project, "title": "Restart fixture", "brief": "Check the task","objectives":command(),
            }),
        )
        .await;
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
                "step": step, "publish_operation": operation,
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

/// The agents of a task read the same over both transports.
#[laravel::test(app = crate::app::testing_mcp)]
async fn tasks_agent_list_agrees_over_http_and_mcp(app: Application) {
    let (state, project) = ready(&app).await;
    let (status, task) = create(
        &state,
        json!({
            "project_id": project, "title": "Fix checkout", "brief": "Draft the fix.","objectives":command()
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
    assert_eq!(duplicate["error"]["code"], "model_price.exists");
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

#[laravel::test(app = crate::app::testing_mcp)]
async fn tasks_model_price_source_url_is_trimmed_optional_and_checked(app: Application) {
    let (state, _) = ready(&app).await;
    let path = "/api/v1/model-prices";
    let price = |model: &str, source_url: Value| {
        json!({
            "model": model, "effective_from": "2026-01-01T00:00:00Z", "source_url": source_url,
            "input": 2, "cached_input": 0.5, "cache_creation": 4, "output": 8
        })
    };
    let longest = format!("https://example.test/{}", "a".repeat(2048 - 21));
    for (model, source_url, stored) in [
        (
            "linked",
            json!(" https://example.test/pricing "),
            json!("https://example.test/pricing"),
        ),
        ("longest", json!(longest), json!(longest)),
        ("blank", json!("  "), Value::Null),
        ("absent", Value::Null, Value::Null),
    ] {
        let body = price(model, source_url);
        let (status, created) = call(&state, Method::POST, path, Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{model}: {created}");
        assert_eq!(created["data"]["source_url"], stored, "{model}");
        let (_, listed) = call(&state, Method::GET, &format!("{path}?model={model}"), None).await;
        assert_eq!(listed["data"], json!([created["data"]]), "{model}");
    }
    for source_url in [
        json!("example.test/pricing"),
        json!("ftp://example.test/pricing"),
        json!("file:///etc/passwd"),
        json!(format!("{longest}a")),
        json!(7),
    ] {
        let body = price("refused", source_url.clone());
        let (status, body) = call(&state, Method::POST, path, Some(body)).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{source_url}: {body}"
        );
        assert_eq!(code(&body), "validation_failed", "{source_url}");
    }
    let (_, listed) = call(&state, Method::GET, &format!("{path}?model=refused"), None).await;
    assert_eq!(listed["data"], json!([]));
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
async fn live_nats_tasks_provision_and_teardown_use_the_seed_and_receipt_bootstrap() {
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
    let nats = live.hub.clone();
    static REFUSE_TURN: AtomicBool = AtomicBool::new(false);
    static PULLS: AtomicU64 = AtomicU64::new(0);
    // Whether Conn says the failed turn's work is settled, which decides the failure.
    static FAILED: AtomicBool = AtomicBool::new(false);
    let app = crate::app::testing_mcp_with(move |state| {
        state.nats = nats.clone();
        let agent = crate::bus::fake::Agent::new(|kind, params| {
            if kind == rpc::CancelOrder::KIND {
                CHECK_CANCELLED.notify_one();
                return Ok(json!(rpc::CancelOrderReply::Signaled));
            }
            if kind == rpc::TaskReviewReady::KIND {
                // The Agent advertises support for the node before it sees a task prompt.
                assert!(params.as_object().is_some_and(serde_json::Map::is_empty));
                return Ok(json!(true));
            }
            let id = params["instance_id"].as_i64().unwrap();
            Ok(match kind {
                rpc::kind::TASK_RECEIPT => crate::api::tests::receipt_answer(params),
                rpc::kind::TASK_TURN if REFUSE_TURN.swap(false, Ordering::SeqCst) => {
                    return Err(orbit_proto::ActionError::coded(
                        "conn.unavailable",
                        "No conversation.",
                    ));
                }
                rpc::kind::TASK_TURN => json!({
                    "thread_id": if params["target"]["type"]=="review" {
                        format!("mcp:review:reviewer-{id}")
                    } else {
                        format!("agent-{id}")
                    },
                    "run_id": params["request_id"],
                }),
                rpc::kind::TASK_METRICS => {
                    let thread = params["thread_id"].as_str().unwrap();
                    let sample = PULLS.fetch_add(1, Ordering::SeqCst) + 1;
                    let mut reply = json!({
                        "usage": {"Ok": usage_sample(thread, sample, None)},
                        "line_diff": {"Ok": {"threadId": thread, "turns": sample, "files": 1,
                            "additions": sample * 3, "deletions": 1}}
                    });
                    if FAILED.load(Ordering::SeqCst) {
                        reply["activity"] = json!({"status": "failed", "workSettled": true});
                    }
                    reply
                }
                action::INSTANCE_CREATE => json!({
                    "container": format!("instance-{id}"),
                    "address": "10.253.0.21",
                    "branch": params["branch"],
                    "commit": C1,
                    "conn": {"environment_id": format!("env-{id}")},
                    "started": [],
                    "phases": {},
                }),
                action::INSTANCE_CHECK => match params["command"].as_str() {
                    Some("exit 7") => {
                        check_answer(params, 7, "TOKEN=synthetic-private-value\nassertion failed")
                    }
                    Some("missing candidate") => {
                        return Err(orbit_proto::ActionError::coded(
                            "instance.check_candidate_unavailable",
                            "Commit is absent.",
                        ));
                    }
                    Some("sleep 600") => return Err(rpc::cancelled()),
                    _ => check_answer(params, 0, "ok"),
                },
                action::INSTANCE_TASK_EXPORT => {
                    return Err(orbit_proto::ActionError::coded(
                        "instance.export_failed",
                        "No repository.",
                    ));
                }
                action::INSTANCE_SLEEP_FROZEN => {
                    // This fixture tests synchronous recovery and exact `TASK_METRICS` pull counts
                    // across `turn_failed` / `missing_receipt` without parking; behave like a node
                    // whose agent refuses freeze-sleep so the Instance stays awake.
                    return Err(orbit_proto::ActionError::from(format!(
                        "unknown action kind: {kind}"
                    ))
                    .with_code("action.unknown"));
                }
                // `{}` is no `task.work` reply, so the fake answers Conn Server's clean read of the task checkout.
                action::INSTANCE_DESTROY
                | action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS
                | rpc::kind::TASK_WORK => json!({}),
                rpc::kind::TASK_HISTORY => crate::api::tests::history_answer(params),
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
        // The test's agent knows itself by its node's name, as one from before the identities does.
        db::node_wire::test_legacy(NODE, None).await;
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
        let snapshot = format!("seed-{C1}");
        db::instances::set_seed(seed.id, &snapshot, C1, now)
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
            let brief = json!({
                "project_id": project, "title": "Fix checkout", "status": "todo", "brief": READY,
                "objectives": command(),
            });
            let body = create_unqueued(&s, brief).await;
            let task = &body["id"];
            REFUSE_TURN.store(ending == "complete", Ordering::SeqCst);
            let (started, error) = tool(&s, "task-start", json!({"task": task})).await;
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
                let shown = show(&s, task).await;
                assert_eq!(shown["needs_attention"], false, "{shown}");
                assert!(shown["attention"].is_null(), "{shown}");
                let (agents, error) = tool(&s, "task-agent-list", json!({"task": task})).await;
                assert!(!error);
                assert!(agents["data"][0]["conn"]["thread_id"].is_null());
                start_task(&app, &s, task, None).await;
            }
            let record = show(&s, task).await;
            assert_eq!(record["status"], "running");
            assert!(record["started_at"].is_string());
            assert_eq!(record["subtasks"], json!([]));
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

            if ending == "cancel" {
                let path = format!("{T}/{task}/start");
                let (status, retry) = call(&s, Method::POST, &path, None).await;
                assert_eq!(status, StatusCode::ACCEPTED, "{retry}");
                let done = lifecycle_done(&app, &retry["data"], "tasks.provision").await;
                task_settled(&app, task).await;
                assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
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
            assert!(initial_prompt.contains("Objectives in position order:"));
            assert!(initial_prompt.contains(r#""id":"tests""#));
            assert!(initial_prompt.contains(r#""title":"Tests pass.""#));
            assert!(initial_prompt.contains("Do not run full test suites."));
            for absent in ["verify_command", r#""directory""#, "cargo test", "task_check", "check_results"] {
                assert!(!initial_prompt.contains(absent), "{absent}");
            }
            assert!(initial_prompt.contains("objective_evidence"));
            assert!(!initial_prompt.contains("Subtask:"));
            let run = initial.params["request_id"].as_str().unwrap().to_owned();

            let (status, http) = call(&s, Method::GET, &format!("{T}/{task}/agents"), None).await;
            assert_eq!(status, StatusCode::OK, "{http}");
            let record = &http["data"][0];
            assert_eq!(record["role"], "implementer");
            assert_eq!(record["state"], "working");
            assert_eq!(record["scope"], "per_task_group");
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
                "power": "awake", "setup": "ready", "conn_server": "usable", "instance_state": "awake", "instance_id": instance,
                "available_actions": ["start", "cancel"], "head_sha": null, "review_approval_id": null,
            }));
            if ending == "complete" {
                let now = chrono::Utc::now();
                db::instances::set_power(instance, "asleep", now).await.unwrap();
                let sleeping = show(&s, task).await;
                assert_eq!(sleeping["hub"], json!({
                    "power": "asleep", "setup": "ready", "conn_server": "unavailable", "instance_state": "asleep", "instance_id": instance,
                    "available_actions": ["start", "cancel", "wake"], "head_sha": null, "review_approval_id": null,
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
                assert_eq!(stale["hub"]["conn_server"], "unknown");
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
                    error_class: Some("provider_error".into()),
                    error_code: Some("overloaded".into()),
                    error_reason: None,
                });
                FAILED.store(true, Ordering::SeqCst);
                crate::conn_relay::observed(NODE, &failed).await.unwrap();
                FAILED.store(false, Ordering::SeqCst);
                let failed_task = show(&s, task).await;
                assert_eq!(failed_task["attention"]["reason"], "turn_failed");
                assert_eq!(
                    failed_task["attention"]["message"],
                    "The agent turn failed in Conn (provider_error: overloaded)."
                );
                settle_refused_park(&app, instance).await;
            }
            let valid = ReceiptFile::Present(
                json!({
                    "candidate_commit": C2,
                    "check_results": [{"command": "cargo test", "status": "passed"}],
                    "objective_evidence":[{"id":"tests","evidence":"Verified tests"}],"verification_summary": "Checkout passed.",
                })
                .to_string(),
            );
            // Read the handoff checkpoint before the check can start publication.
            agent.hold_kind(action::INSTANCE_CHECK);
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
            agent.wait_for_held_receipt().await;
            let assert_checkpoint = async |sample: u64| {
                let (status, listed) = call(&s, Method::GET, &format!("{T}/{task}/agents"), None).await;
                assert_eq!(status, StatusCode::OK, "{listed}");
                assert_eq!(listed["data"][0]["usage"]["totals"]["turns"], sample);
                assert_eq!(listed["data"][0]["line_diff"]["additions"], sample * 3);
                assert_eq!(PULLS.load(Ordering::SeqCst), sample);
            };
            assert_checkpoint(finished_at).await;

            // Failed export parks directly after dropping the task lock. It samples the
            // implementer once before asking the node to freeze, even when sleep fails.
            agent.hold_kind(action::INSTANCE_SLEEP_FROZEN);
            let check = agent.runs().into_iter()
                .rfind(|r| r.kind == action::INSTANCE_CHECK && r.params["instance_id"] == instance)
                .unwrap();
            assert_eq!(
                check.params["objectives"],
                json!([{"id":"tests", "command":"cargo test", "directory":"."}])
            );
            assert!(s.bus.release_order(&check.order));
            assert_eq!(settle_check(&app, last_check().await).await.status, db::Status::Succeeded);
            agent.wait_for_held_receipt().await;
            s.bus.release_held();
            resume_legacy_review(&app, u64::try_from(instance).unwrap()).await;
            assert_checkpoint(finished_at + 1).await;
            assert_eq!(show(&s, task).await["needs_attention"], false);

            let mut calls = agent.runs().into_iter().rev().filter(|r| {
                matches!(r.kind.as_str(), rpc::kind::TASK_REVIEW_READY | rpc::kind::TASK_TURN)
            });
            let review = calls.next().unwrap();
            assert_eq!(review.kind, rpc::kind::TASK_TURN);
            assert_eq!(review.params["instance_id"], instance);
            assert_eq!(review.params["target"]["type"], "review");
            assert_eq!(review.params["target"]["commit"], C2);
            assert!(review.params["prompt"].as_str().unwrap().contains(r#""verify_command":"cargo test""#));
            assert_eq!(calls.next().unwrap().kind, rpc::kind::TASK_REVIEW_READY);
            let review_run = review.params["request_id"].as_str().unwrap();
            let mut approval = observation("review", Event::TurnFinished { run_id: review_run.into() });
            approval.thread_id = format!("mcp:review:reviewer-{instance}");
            let before_review = PULLS.load(Ordering::SeqCst);
            if ending == "complete" {
                // Every approval publishes; this fixture records the approved commit's pull request first, so the
                // approval finds it published, starts no export and the fixture only needs Conn and the node.
                db::sql("INSERT INTO task_publications (task_id, pull_request) VALUES (?1, ?2)")
                    .unwrap()
                    .bind(task.as_i64().unwrap())
                    .bind(json!({"number": 1, "url": "https://github.com/acme/shop/pull/1", "commit": C2}).to_string())
                    .statement()
                    .await
                    .unwrap();
            }
            let verdict = if ending == "complete" {
                json!({
                    "commit": C2, "verdict": "approved", "blocking_findings": [],
                    "objective_evidence":[{"id":"tests","evidence":"Verified tests"}],
                    "title": "Fix checkout", "body": "The check passed."
                })
            } else {
                // Cancel during a repair in the original conversation.
                json!({
                    "commit": C2, "verdict":"changes_requested",
                    "blocking_findings":[{"category":"regression","description":"Fix the missing checkout case."}]
                })
            };
            crate::api::tests::finish_run(NODE, &approval, review_run, ReceiptFile::Present(verdict.to_string())).await;
            // The reviewer's run ended, then its handoff at work_settled: one pull each.
            assert_eq!(PULLS.load(Ordering::SeqCst), before_review + 2);
            if ending == "complete" {
                assert_eq!(show(&s, task).await["status"], "waiting_for_review");
            } else {
                let repairing = show(&s, task).await;
                assert_eq!(repairing["subtasks"], json!([]));
                assert_eq!(repairing["status"], "running");
                let repair = agent.runs().into_iter().rev()
                    .find(|r| r.kind == rpc::kind::TASK_TURN && r.params["instance_id"] == instance)
                    .unwrap();
                assert_eq!(repair.params["target"]["thread_id"], format!("agent-{instance}"));
                assert!(repair.params["prompt"].as_str().unwrap().contains("Fix the missing checkout case."));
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
                assert_eq!(shown["data"]["hub"]["conn_server"], "unavailable");
                // The sleeping task instance is eligible for an explicit wake, which the read only offers.
                assert_eq!(shown["data"]["hub"]["instance_state"], "asleep");
                assert_eq!(shown["data"]["hub"]["instance_id"], json!(instance));
                assert_eq!(shown["data"]["hub"]["available_actions"], json!(["complete", "cancel", "request_changes", "wake"]));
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
                assert_eq!(before["hub"]["available_actions"], json!(["complete", "cancel", "request_changes"]));
                assert_eq!(agents["data"].as_array().unwrap().len(), 2);
            }
            let before_end = PULLS.load(Ordering::SeqCst);
            if ending == "complete" {
                // Completion needs a confirmed merge: it is recorded, without the delivery's end starting yet.
                db::sql("UPDATE tasks SET merged_at = ?2 WHERE id = ?1")
                    .unwrap()
                    .bind(task.as_i64().unwrap())
                    .bind(db::ts(chrono::Utc::now()))
                    .statement()
                    .await
                    .unwrap();
            }
            let kind = if ending == "complete" { "tasks.complete" } else { "tasks.cancel" };
            let mut ended_at = Value::Null;
            for _ in 0..2 {
                let (status, body) =
                    call(&s, Method::POST, &format!("{T}/{task}/{ending}"), None).await;
                assert_eq!(status, StatusCode::ACCEPTED, "{body}");
                let done = lifecycle_done(&app, &body["data"], kind).await;
                assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
                assert!(db::instances::get(instance).await.unwrap().is_none());
                let record = show(&s, task).await;
                assert_eq!(record["status"], final_status);
                assert_eq!(record["hub"]["available_actions"], json!([]));
                assert_eq!(record["hub"]["conn_server"], "unknown");
                for key in ["id", "project", "title", "brief", "objectives", "deliverables", "started_at"] {
                    assert_eq!(record[key], before[key], "{key}");
                }
                // The link stays; a recorded merge says merged ahead of any observation.
                let mut pull = before["pull_request"].clone();
                if ending == "complete" {
                    pull["state"] = json!("merged");
                    pull["is_draft"] = json!(false);
                    pull["in_merge_queue"] = json!(false);
                }
                assert_eq!(record["pull_request"], pull);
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
                ("SELECT COUNT(*) FROM task_agents WHERE task_id = ?1", 2),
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

// ---- task:wake: distinct task instance states and one guarded explicit wake ----
//
// Every fixture is synthetic: a fake node agent answers each order and counts it, so a read that woke a task instance or
// opened a Conn session would show up as an order. The task instance's records are the Hub's own JSON and SQL.

const WAKE_NODE: &str = "wake-node";

/// The fake node: every order and call that reached it, by kind, whether each wake fails and whether each
/// `instance.create` fails.
#[derive(Default)]
struct WakeNode {
    /// A Mac agent from before `instance.wake_task`: it refuses the kind it does not know and touches nothing.
    outdated: std::sync::atomic::AtomicBool,
    limit: std::sync::atomic::AtomicBool,
    fails: std::sync::atomic::AtomicBool,
    create_fails: std::sync::atomic::AtomicBool,
    orders: std::sync::Mutex<Vec<String>>,
}

/// A Hub with MCP whose fake node agent answers every order and call, fails each `instance.wake` while
/// `node.fails` is set and each `instance.create` while `node.create_fails` is set.
fn wake_app(node: std::sync::Arc<WakeNode>) -> Application {
    crate::app::testing_mcp_with(move |state| {
        let node = std::sync::Arc::clone(&node);
        let agent = crate::bus::fake::Agent::new(move |kind, params| {
            node.orders.lock().unwrap().push(kind.to_owned());
            if kind == orbit_proto::action::INSTANCE_WAKE_TASK
                && node.outdated.load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(orbit_proto::ActionError::coded(
                    "node.unsupported_platform",
                    format!("action {kind} is not supported on macos"),
                ));
            }
            if matches!(
                kind,
                orbit_proto::action::INSTANCE_WAKE | orbit_proto::action::INSTANCE_WAKE_TASK
            ) && node.limit.load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(orbit_proto::ActionError::coded(
                    "instance.vm_limit_reached",
                    "full",
                ));
            }
            if matches!(
                kind,
                orbit_proto::action::INSTANCE_WAKE | orbit_proto::action::INSTANCE_WAKE_TASK
            ) && node.fails.load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(orbit_proto::ActionError::coded(
                    "instance.wake_failed",
                    "The container did not serve in time.",
                ));
            }
            if kind == orbit_proto::action::INSTANCE_CREATE
                && node.create_fails.load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(orbit_proto::ActionError::coded(
                    "instance.create_failed",
                    "The clone did not finish.",
                ));
            }
            if kind == orbit_proto::action::INSTANCE_REPLICA {
                let identity = json!({"container": "c".repeat(64), "inner": null});
                return match params["action"]["step"].as_str().unwrap_or_default() {
                    "probe" => Ok(json!("192.168.42.11")),
                    "inspect" => Ok(identity),
                    "offer" => Ok(json!({"sealed": "fixture", "operation": "fixture"})),
                    "verify" => Ok(
                        json!({"generation": params["plan"]["generation"], "identity": identity}),
                    ),
                    "cleanup" => Ok(json!({"generation": params["plan"]["generation"]})),
                    _ => Ok(json!({})),
                };
            }
            Ok(json!({}))
        });
        state.hooks.refresh_replicas = Some(crate::api::instances::replicas::refresh);
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// [`wake_hub`]'s Project on a Linux node that places task starts: it hosts the Project's default and allows task
/// Instances, so a real `task:start` clones a restricted copy there. Answers the Project and the node's name.
async fn wake_placing_hub(app: &Application) -> (TestState, i64, &'static str) {
    const PLACING: &str = "wake-beast";
    let (s, project) = ready(app).await;
    let now = chrono::Utc::now();
    db::insert_node(PLACING, "10.44.0.5", &["app-dev".into()], now)
        .await
        .unwrap();
    db::set_role(PLACING, "app-dev", "active", now)
        .await
        .unwrap();
    db::set_nats_key(PLACING, &format!("nats-{PLACING}"))
        .await
        .unwrap();
    db::record_seal_key(PLACING, &s.bus.agent().unwrap().seal_key(PLACING))
        .await
        .unwrap();
    db::node_settings::set_lan_ip(PLACING, Some("192.168.42.10".parse().unwrap()))
        .await
        .unwrap();
    crate::presence::test_seen(PLACING, "0.1.0", now)
        .await
        .unwrap();
    let (status, body) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/nodes/{PLACING}/settings"),
        Some(json!({"task_instances": true, "task_slots": 2})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let default = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: PLACING.into(),
            worker_node: None,
            name: db::instances::DEFAULT.into(),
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
    db::instances::set_seed(default.id, &format!("seed-{C1}"), C1, now)
        .await
        .unwrap();
    db::instances::set_status(default.id, db::instances::status::ACTIVE, now)
        .await
        .unwrap();
    (s, project, PLACING)
}

async fn wake_hub(app: &Application) -> (TestState, i64) {
    let (s, project) = ready(app).await;
    runner::node(&s, WAKE_NODE, "linux", true).await;
    (s, project)
}

/// A started top-level task in `status` whose binding names its own restricted copy on [`WAKE_NODE`] in
/// `instance_status` with `power`, as provisioning and parking leave them. Answers the task and the copy's ID.
async fn wake_fixture(
    s: &TestState,
    project: i64,
    status: &str,
    instance_status: &str,
    power: &str,
) -> (Value, i64) {
    let task = create_unqueued(
        s,
        json!({"project_id": project, "title": "Wake", "status": "todo", "brief": READY, "objectives":command()}),
    )
    .await["id"]
        .clone();
    let instance = wake_bind(project, &task, status, instance_status, power).await;
    (task, instance)
}

/// Binds existing todo task `task` to its own restricted copy on [`WAKE_NODE`] in `instance_status` with `power`, then
/// sets the task's `status`. Answers the copy's ID.
async fn wake_bind(
    project: i64,
    task: &Value,
    status: &str,
    instance_status: &str,
    power: &str,
) -> i64 {
    wake_bind_on(WAKE_NODE, project, task, status, instance_status, power).await
}

/// [`wake_bind`] with the copy on `node`.
async fn wake_bind_on(
    node: &str,
    project: i64,
    task: &Value,
    status: &str,
    instance_status: &str,
    power: &str,
) -> i64 {
    let id = task.as_i64().unwrap();
    let name = format!("task-{id}-wake");
    let now = chrono::Utc::now();
    let instance = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: node.into(),
            worker_node: None,
            name: name.clone(),
            branch: Some(name.clone()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::new(),
        },
        now,
    )
    .await
    .unwrap();
    db::instances::set_status(instance.id, instance_status, now)
        .await
        .unwrap();
    db::instances::restrict_guest(instance.id, db::instances::RestrictedGuestOwner::Task)
        .await
        .unwrap();
    wake_sql(
        "UPDATE instances SET power = ?2 WHERE id = ?1",
        instance.id,
        power,
    )
    .await;
    db::sql("INSERT INTO task_instances (task_id, name, instance_id) VALUES (?1, ?2, ?3)")
        .unwrap()
        .bind(id)
        .bind(&name)
        .bind(instance.id)
        .statement()
        .await
        .unwrap();
    wake_sql("UPDATE tasks SET status = ?2 WHERE id = ?1", id, status).await;
    instance.id
}

async fn wake_sql(sql: &'static str, id: i64, value: &str) {
    db::sql(sql)
        .unwrap()
        .bind(id)
        .bind(value)
        .statement()
        .await
        .unwrap();
}

/// A task with no task instance in `status`.
async fn unbound_task(s: &TestState, project: i64, status: &str) -> Value {
    let task = create_unqueued(
        s,
        json!({"project_id": project, "title": "Unbound", "status": "todo", "brief": READY, "objectives":command()}),
    )
    .await["id"]
        .clone();
    wake_sql(
        "UPDATE tasks SET status = ?2 WHERE id = ?1",
        task.as_i64().unwrap(),
        status,
    )
    .await;
    task
}

/// The task as HTTP `task:show` answers it, after checking that MCP `task-show` and both lists answer the same.
async fn wake_read(s: &TestState, task: &Value) -> Value {
    let shown = show(s, task).await;
    let (tool_shown, error) = tool(s, "task-show", json!({"task": task})).await;
    assert!(!error, "{tool_shown}");
    assert_eq!(tool_shown["data"], shown);
    let (status, listed) = call(s, Method::GET, &format!("{T}?limit=200"), None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let row = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == *task)
        .cloned()
        .unwrap();
    assert_eq!(
        row["hub"], shown["hub"],
        "list and detail agree for task {task}"
    );
    let (tool_listed, error) = tool(s, "task-list", json!({"limit": 200})).await;
    assert!(!error, "{tool_listed}");
    assert_eq!(tool_listed, listed);
    shown
}

/// `hub.instance_state` and whether `wake` is offered.
fn wake_offer(shown: &Value) -> (String, bool) {
    let actions = shown["hub"]["available_actions"].as_array().unwrap();
    (
        shown["hub"]["instance_state"]
            .as_str()
            .unwrap_or("<absent>")
            .to_owned(),
        actions.contains(&json!("wake")),
    )
}

/// The Instance ID a caller names in `task:wake`: the `hub.instance_id` a read of the task answers now or, when the read
/// names none (the task instance is not verified), the ID its binding records, or 1 for a task with no binding.
async fn wake_instance_of(s: &TestState, task: &Value) -> Value {
    let (status, body) = call(s, Method::GET, &format!("{T}/{task}"), None).await;
    if status == StatusCode::OK && body["data"]["hub"]["instance_id"].is_i64() {
        return body["data"]["hub"]["instance_id"].clone();
    }
    let bound = match task.as_i64() {
        Some(id) => {
            db::sql("SELECT coalesce(instance_id, 0) FROM task_instances WHERE task_id = ?1")
                .unwrap()
                .bind(id)
                .scalar::<i64>()
                .await
                .unwrap()
                .filter(|bound| *bound > 0)
        }
        None => None,
    };
    json!(bound.unwrap_or(1))
}

/// `task:wake` over HTTP naming `instance`.
async fn wake_http_as(
    s: &TestState,
    task: &Value,
    request: uuid::Uuid,
    instance: &Value,
) -> (StatusCode, Value) {
    call(
        s,
        Method::POST,
        &format!("{T}/{task}/wake"),
        Some(json!({"request_id": request, "instance_id": instance})),
    )
    .await
}

/// `task:wake` over MCP naming `instance`.
async fn wake_tool_as(
    s: &TestState,
    task: &Value,
    request: uuid::Uuid,
    instance: &Value,
) -> (Value, bool) {
    tool(
        s,
        "task-wake",
        json!({"task": task, "request_id": request, "instance_id": instance}),
    )
    .await
}

/// `task:wake` over HTTP naming the task instance a read of the task shows now.
async fn wake_http(s: &TestState, task: &Value, request: uuid::Uuid) -> (StatusCode, Value) {
    let instance = wake_instance_of(s, task).await;
    wake_http_as(s, task, request, &instance).await
}

/// `task:wake` over MCP naming the task instance a read of the task shows now.
async fn wake_tool(s: &TestState, task: &Value, request: uuid::Uuid) -> (Value, bool) {
    let instance = wake_instance_of(s, task).await;
    wake_tool_as(s, task, request, &instance).await
}

/// The orders and calls of `kind` that reached the node, or all of them.
fn agent_orders(node: &WakeNode, kind: Option<&str>) -> usize {
    node.orders
        .lock()
        .unwrap()
        .iter()
        .filter(|order| kind.is_none_or(|kind| *order == kind))
        .count()
}

async fn operations_of(kind: &str) -> i64 {
    db::sql("SELECT COUNT(*) FROM operations WHERE kind = ?1")
        .unwrap()
        .bind(kind)
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

/// What the Hub recorded for tasks and their task instances, to show that a read or a refusal changed nothing.
async fn task_records() -> String {
    let rows = db::sql(
        "SELECT t.id, t.status, coalesce(t.attention_reason, ''), t.updated_at, coalesce(b.instance_id, 0),
                coalesce(b.wake_requested_at, ''), coalesce(i.power, ''), coalesce(i.status, '')
         FROM tasks t LEFT JOIN task_instances b ON b.task_id = t.id LEFT JOIN instances i ON i.id = b.instance_id
         ORDER BY t.id",
    )
    .unwrap()
    .select()
    .await
    .unwrap();
    rows.iter()
        .map(|r| {
            format!(
                "{}:{}:{}:{}:{}:{}:{}:{}",
                r.try_get::<i64>(0).unwrap(),
                r.try_get::<String>(1).unwrap(),
                r.try_get::<String>(2).unwrap(),
                r.try_get::<String>(3).unwrap(),
                r.try_get::<i64>(4).unwrap(),
                r.try_get::<String>(5).unwrap(),
                r.try_get::<String>(6).unwrap(),
                r.try_get::<String>(7).unwrap(),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `task.updated` events committed since the last call, as clients receive them.
async fn wake_updates(app: &Application) -> Vec<Value> {
    task_events(app, ".events.task.updated").await
}

async fn task_events(app: &Application, suffix: &str) -> Vec<Value> {
    let state = app.resolve::<crate::AppState>().await;
    let events = std::sync::Mutex::new(Vec::new());
    crate::realtime::drain(&state, |subject, payload| {
        if subject.ends_with(suffix) {
            events
                .lock()
                .unwrap()
                .push(serde_json::from_slice::<Value>(&payload).unwrap());
        }
        async { true }
    })
    .await;
    events.into_inner().unwrap()
}

/// Ends a fixture Operation that held an Instance.
async fn release(mut held: db::Operation) {
    held.status = db::Status::Succeeded;
    held.finished_at = Some(chrono::Utc::now());
    db::finish_operation(&held).await.unwrap();
}

fn wake_result(op: &db::Operation) -> Value {
    op.result.clone().unwrap_or(Value::Null)
}

/// Reads tell creating, sleeping, waking, awake, failed, removing, missing, unknown, stale and never assigned task
/// instances apart, independent of status, power, setup and Conn Server; a busy Operation is never `waking`; `wake` is
/// offered only for a sleeping task instance nothing holds. However often HTTP, MCP and the list read them, nothing
/// reaches the node (no wake, no Conn session), no Operation starts, no record changes and no update is published.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_reads_tell_task_instance_states_apart_and_never_wake() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let backlog = {
            let (code, body) = create(
                &s,
                json!({"project_id": project, "title": "Draft", "brief":"Draft.","objectives":command()}),
            )
            .await;
            assert_eq!(code, StatusCode::CREATED, "{body}");
            body["data"]["id"].clone()
        };
        let todo = unbound_task(&s, project, "todo").await;
        let contradictory = unbound_task(&s, project, "running").await;
        let (creating, creating_instance) =
            wake_fixture(&s, project, "running", "creating", "awake").await;
        let (asleep, asleep_instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        let (waking, waking_instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        wake_sql(
            "UPDATE task_instances SET wake_requested_at = ?2 WHERE task_id = ?1",
            waking.as_i64().unwrap(),
            "2026-12-17T00:00:00Z",
        )
        .await;
        let (awake, awake_instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "awake").await;
        let (failed, failed_instance) =
            wake_fixture(&s, project, "running", "failed", "awake").await;
        let (removing, removing_instance) =
            wake_fixture(&s, project, "running", "destroying", "awake").await;
        let (missing, missing_instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        db::sql("UPDATE task_instances SET instance_id = 987654 WHERE instance_id = ?1")
            .unwrap()
            .bind(missing_instance)
            .statement()
            .await
            .unwrap();
        let (stale, _) = wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        wake_sql(
            "UPDATE task_instances SET name = ?2 WHERE task_id = ?1",
            stale.as_i64().unwrap(),
            "task-replaced",
        )
        .await;
        let (unverifiable, unverifiable_instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        wake_sql(
            "UPDATE instances SET power = ?2 WHERE id = ?1",
            unverifiable_instance,
            "frozen",
        )
        .await;
        let (ended, _) = wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        wake_sql(
            "UPDATE tasks SET status = ?2 WHERE id = ?1",
            ended.as_i64().unwrap(),
            "cancelled",
        )
        .await;
        let (held_asleep, held_asleep_instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        let (held_awake, held_awake_instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "awake").await;
        let held = [
            orbit_hub_core::operations::record(
                WAKE_NODE,
                "instance.deploy",
                json!({"instance_id": held_asleep_instance}),
            )
            .await
            .unwrap(),
            orbit_hub_core::operations::record(
                WAKE_NODE,
                "instance.sleep",
                json!({"instance_id": held_awake_instance}),
            )
            .await
            .unwrap(),
        ];
        let expected = [
            (&backlog, "unassigned", false),
            (&todo, "unassigned", false),
            (&contradictory, "unknown", false),
            (&creating, "creating", false),
            (&asleep, "asleep", true),
            (&waking, "waking", false),
            (&awake, "awake", false),
            (&failed, "failed", false),
            (&removing, "removing", false),
            (&missing, "missing", false),
            (&stale, "unknown", false),
            (&unverifiable, "unknown", false),
            (&ended, "unknown", false),
            (&held_asleep, "asleep", false),
            (&held_awake, "awake", false),
        ];
        wake_updates(&app).await;
        let records = task_records().await;
        let operations = db::sql("SELECT COUNT(*) FROM operations")
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap()
            .unwrap();
        for round in 0..3 {
            for (task, state, offered) in expected {
                let shown = wake_read(&s, task).await;
                assert_eq!(
                    wake_offer(&shown),
                    (state.to_owned(), offered),
                    "round {round}, task {task}: {}",
                    shown["hub"]
                );
            }
        }
        // Lifecycle, power, setup and Conn Server stay separate facts.
        let shown = show(&s, &asleep).await;
        assert_eq!(
            (
                &shown["status"],
                &shown["hub"]["power"],
                &shown["hub"]["setup"],
                &shown["hub"]["conn_server"]
            ),
            (
                &json!("waiting_for_review"),
                &json!("asleep"),
                &json!("ready"),
                &json!("unavailable")
            ),
        );
        let shown = show(&s, &held_awake).await;
        assert_eq!(
            (&shown["hub"]["power"], &shown["hub"]["setup"]),
            (&json!("awake"), &json!("ready"))
        );
        let shown = show(&s, &creating).await;
        assert_eq!(
            (&shown["hub"]["setup"], &shown["hub"]["conn_server"]),
            (&json!("not_ready"), &json!("unavailable"))
        );
        assert_eq!(
            show(&s, &asleep).await["instance_id"],
            json!(asleep_instance)
        );
        // `hub.instance_id` names the verified task instance that `instance_state` describes, and nothing else.
        for (task, state, instance) in [
            (&asleep, "asleep", Some(asleep_instance)),
            (&waking, "waking", Some(waking_instance)),
            (&awake, "awake", Some(awake_instance)),
            (&creating, "creating", Some(creating_instance)),
            (&failed, "failed", Some(failed_instance)),
            (&removing, "removing", Some(removing_instance)),
            (&backlog, "unassigned", None),
            (&todo, "unassigned", None),
            (&contradictory, "unknown", None),
            (&missing, "missing", None),
            (&stale, "unknown", None),
            (&unverifiable, "unknown", None),
            (&ended, "unknown", None),
        ] {
            let shown = wake_read(&s, task).await;
            assert_eq!(shown["hub"]["instance_state"], state, "task {task}");
            assert_eq!(
                shown["hub"]["instance_id"],
                json!(instance),
                "task {task}: {}",
                shown["hub"]
            );
        }

        // Repeated reads made zero wake and zero session calls: nothing reached the node at all.
        assert_eq!(
            agent_orders(&node, None),
            0,
            "{:?}",
            node.orders.lock().unwrap()
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            0
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::CONN_SESSION_ISSUE)),
            0
        );
        assert_eq!(operations_of("tasks.wake").await, 0);
        assert_eq!(operations_of("instance.wake").await, 0);
        assert_eq!(
            db::sql("SELECT COUNT(*) FROM operations")
                .unwrap()
                .scalar::<i64>()
                .await
                .unwrap()
                .unwrap(),
            operations
        );
        assert_eq!(
            task_records().await,
            records,
            "reads changed no task or task instance record"
        );
        assert_eq!(
            wake_updates(&app).await,
            Vec::<Value>::new(),
            "reads publish no update"
        );
        for held in held {
            release(held).await;
        }
        // Once nothing holds it, the sleeping task instance offers wake.
        assert_eq!(
            wake_offer(&wake_read(&s, &held_asleep).await),
            ("asleep".to_owned(), true)
        );
    })
    .await;
}

/// The explicit wake over HTTP and MCP: one `tasks.wake` Operation per wake with `task_id`, `instance_id` and `outcome`,
/// the same answer and code over both for every row, replay by request_id over either, an awake task instance answered
/// without a node order, a request_id that cannot name another task, validation and not-found. The task never moves on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_answers_alike_over_http_and_mcp_and_replays_by_request_id() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let (task, instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        let (other, other_instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        wake_updates(&app).await;
        assert_eq!(
            wake_read(&s, &task).await["hub"]["instance_id"],
            json!(instance),
            "a read names the instance a wake must name"
        );

        // Asleep: a new wake over HTTP.
        let r1 = uuid::Uuid::new_v4();
        let (status, body) = wake_http(&s, &task, r1).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert_eq!(
            op.status,
            orbit_extension::OperationStatus::Succeeded,
            "{op:?}"
        );
        let stored = db::get_operation(op.id).await.unwrap().unwrap();
        assert_eq!(
            wake_result(&stored),
            json!({"task_id": task, "instance_id": instance, "outcome": "woken"})
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            1
        );
        let shown = wake_read(&s, &task).await;
        assert_eq!(wake_offer(&shown), ("awake".to_owned(), false));
        assert_eq!(
            (&shown["status"], &shown["needs_attention"]),
            (&json!("waiting_for_review"), &json!(false))
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::rpc::kind::TASK_TURN)),
            0,
            "no turn was sent"
        );
        // Hub saw the request and the wake's end; events never carry Hub actions.
        let updates = wake_updates(&app).await;
        assert!(
            updates.iter().filter(|e| e["id"] == task).count() >= 2,
            "{updates:?}"
        );
        assert!(
            updates.iter().all(|e| e["data"].get("hub").is_none()),
            "{updates:?}"
        );

        // The same request_id over HTTP and MCP replays the Operation and wakes nothing again.
        let (status, again) = wake_http(&s, &task, r1).await;
        assert_eq!(
            (status, &again["data"]["id"]),
            (StatusCode::ACCEPTED, &json!(op.id)),
            "{again}"
        );
        let (replayed, error) = wake_tool(&s, &task, r1).await;
        assert!(!error, "{replayed}");
        assert_eq!(replayed["operation"]["id"], json!(op.id), "{replayed}");
        assert_eq!(replayed["operation"]["status"], again["data"]["status"]);

        // Awake: MCP answers an Operation that already succeeded, with no order to the node; HTTP replays it.
        let r2 = uuid::Uuid::new_v4();
        let (accepted, error) = wake_tool(&s, &task, r2).await;
        assert!(!error, "{accepted}");
        assert_eq!(accepted["operation"]["kind"], "tasks.wake");
        assert_eq!(accepted["operation"]["status"], "succeeded", "{accepted}");
        let awake = db::get_operation(
            accepted["operation"]["id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(wake_result(&awake)["outcome"], "already_awake");
        let (status, body) = wake_http(&s, &task, r2).await;
        assert_eq!(
            (status, &body["data"]["id"]),
            (StatusCode::ACCEPTED, &accepted["operation"]["id"])
        );
        let r3 = uuid::Uuid::new_v4();
        let (status, body) = wake_http(&s, &task, r3).await;
        assert_eq!(
            (status, &body["data"]["status"]),
            (StatusCode::ACCEPTED, &json!("succeeded")),
            "{body}"
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            1
        );

        // A request_id names one task: another task cannot replay or reuse it, over either transport.
        let records = task_records().await;
        let (status, body) = wake_http(&s, &other, r1).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "tasks.idempotency_conflict"),
            "{body}"
        );
        assert!(body.get("data").is_none());
        let (refused, error) = wake_tool(&s, &other, r1).await;
        assert!(error);
        assert_eq!(
            (&refused["status"], &refused["error"]["code"]),
            (&json!(409), &json!("tasks.idempotency_conflict"))
        );
        assert_eq!(
            wake_offer(&wake_read(&s, &other).await),
            ("asleep".to_owned(), true)
        );

        // Invalid bodies and unknown tasks: the same status and code over HTTP and MCP.
        for body in [
            json!({"instance_id": other_instance}),
            json!({"request_id": "nope", "instance_id": other_instance}),
            json!({"request_id": uuid::Uuid::nil(), "instance_id": other_instance}),
            json!({"request_id": r1, "instance_id": other_instance, "start": true}),
            json!({"request_id": uuid::Uuid::new_v4()}),
        ] {
            let (status, refused) = call(
                &s,
                Method::POST,
                &format!("{T}/{other}/wake"),
                Some(body.clone()),
            )
            .await;
            assert_eq!(
                (status, code(&refused)),
                (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"),
                "{body}"
            );
            let mut arguments = body.clone();
            arguments["task"] = other.clone();
            let (refused, error) = tool(&s, "task-wake", arguments).await;
            assert!(error, "{refused}");
            assert_eq!(refused["status"], 422, "{refused}");
        }
        let (status, refused) = wake_http(&s, &json!(999_999), uuid::Uuid::new_v4()).await;
        assert_eq!(
            (status, code(&refused)),
            (StatusCode::NOT_FOUND, "not_found")
        );
        let (refused, error) = wake_tool(&s, &json!(999_999), uuid::Uuid::new_v4()).await;
        assert!(error);
        assert_eq!(
            (&refused["status"], &refused["error"]["code"]),
            (&json!(404), &json!("not_found"))
        );
        assert_eq!(task_records().await, records, "refusals changed nothing");
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            1
        );
        assert_eq!(operations_of("instance.wake").await, 1);
    })
    .await;
}

/// One owner runs one task at a time: `task:wake` of its parked task is refused while another one is awake.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_refuses_a_second_task_of_a_busy_owner() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let (busy, busy_instance) = wake_fixture(&s, project, "running", "active", "awake").await;
        let (parked, _) = wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        for task in [&busy, &parked] {
            wake_sql(
                "UPDATE tasks SET owner_environment_id = 'env-a', owner_thread_id = ?2 WHERE id = ?1",
                task.as_i64().unwrap(),
                "thread-a",
            )
            .await;
        }
        let records = task_records().await;
        let request = uuid::Uuid::new_v4();
        let (status, body) = wake_http(&s, &parked, request).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "tasks.owner_busy"),
            "{body}"
        );
        let (refused, error) = wake_tool(&s, &parked, request).await;
        assert!(error);
        assert_eq!(
            (&refused["status"], &refused["error"]["code"]),
            (&json!(409), &json!("tasks.owner_busy"))
        );
        assert_eq!(task_records().await, records, "refusals changed nothing");
        assert_eq!(operations_of("instance.wake").await, 0);

        // The document names the wait and the refusal.
        let document: Value =
            serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
        let codes = &document["components"]["schemas"]["TaskStartWaiting"]["properties"]["code"];
        assert!(codes["enum"].as_array().unwrap().contains(&json!("tasks.owner_busy")));
        let wake = &document["paths"]["/api/v1/tasks/{task}/wake"]["post"]["responses"]["409"];
        assert!(wake["description"].as_str().unwrap().contains("`tasks.owner_busy`"));

        // The other task parked: the same request goes through.
        wake_sql(
            "UPDATE instances SET power = ?2 WHERE id = ?1",
            busy_instance,
            "asleep",
        )
        .await;
        let (status, body) = wake_http(&s, &parked, request).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    })
    .await;
}

/// Refusals over HTTP and MCP with the same status and code, recording nothing: a task instance that is unassigned,
/// being created, failed, being removed, missing, replaced (stale identity), unverifiable or belongs to an ended task is
/// `tasks.instance_unavailable`; one another Operation holds is `instance.lifecycle_busy`, never a wake; a subtask is
/// `tasks.subtask_lifecycle`; a caller without Hub access is `403`. Once the holder ends the same task wakes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_refuses_ineligible_task_instances_alike_and_records_nothing() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let mut unavailable = vec![unbound_task(&s, project, "todo").await];
        let (code_, body) = create(
            &s,
            json!({"project_id": project, "title": "Draft", "brief":"Draft.","objectives":command()}),
        )
        .await;
        assert_eq!(code_, StatusCode::CREATED, "{body}");
        unavailable.push(body["data"]["id"].clone());
        for (status, instance_status) in [
            ("running", "creating"),
            ("running", "failed"),
            ("running", "destroying"),
        ] {
            unavailable.push(
                wake_fixture(&s, project, status, instance_status, "awake")
                    .await
                    .0,
            );
        }
        let (missing, missing_instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        db::sql("UPDATE task_instances SET instance_id = 987654 WHERE instance_id = ?1")
            .unwrap()
            .bind(missing_instance)
            .statement()
            .await
            .unwrap();
        unavailable.push(missing);
        let (stale, _) = wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        wake_sql(
            "UPDATE task_instances SET name = ?2 WHERE task_id = ?1",
            stale.as_i64().unwrap(),
            "task-replaced",
        )
        .await;
        unavailable.push(stale);
        let (foreign, foreign_instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        db::sql("DELETE FROM instance_restricted_guests WHERE instance_id = ?1")
            .unwrap()
            .bind(foreign_instance)
            .statement()
            .await
            .unwrap();
        unavailable.push(foreign);
        let (ended, _) = wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        wake_sql(
            "UPDATE tasks SET status = ?2 WHERE id = ?1",
            ended.as_i64().unwrap(),
            "cancelled",
        )
        .await;
        unavailable.push(ended);
        let (held, held_instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        let holder = orbit_hub_core::operations::record(
            WAKE_NODE,
            "instance.deploy",
            json!({"instance_id": held_instance}),
        )
        .await
        .unwrap();
        let body = history_fixture(&s, project).await;
        let subtask = body["data"]["subtasks"][0]["id"].clone();

        let records = task_records().await;
        let operations = db::sql("SELECT COUNT(*) FROM operations")
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap()
            .unwrap();
        let mut rows: Vec<(&Value, StatusCode, &str)> = unavailable
            .iter()
            .map(|task| (task, StatusCode::CONFLICT, "tasks.instance_unavailable"))
            .collect();
        rows.push((&held, StatusCode::CONFLICT, "instance.lifecycle_busy"));
        rows.push((&subtask, StatusCode::CONFLICT, "tasks.subtask_lifecycle"));
        for (task, status, expected) in rows {
            let request = uuid::Uuid::new_v4();
            let (http_status, body) = wake_http(&s, task, request).await;
            assert_eq!(
                (http_status, code(&body)),
                (status, expected),
                "task {task}: {body}"
            );
            let (refused, error) = wake_tool(&s, task, request).await;
            assert!(error, "task {task}: {refused}");
            assert_eq!(
                (&refused["status"], &refused["error"]["code"]),
                (&json!(status.as_u16()), &json!(expected)),
                "task {task}"
            );
        }
        // An unknown peer and a node without Hub access cannot wake, and never see the action.
        db::insert_node("outsider", "10.44.0.82", &[], chrono::Utc::now())
            .await
            .unwrap();
        db::access::set_address("outsider", Some("10.44.0.82"))
            .await
            .unwrap();
        let response = s
            .app
            .request(Method::POST, format!("{T}/{held}/wake"))
            .with_ip(std::net::Ipv4Addr::new(10, 44, 0, 82))
            .json(json!({"request_id": uuid::Uuid::new_v4(), "instance_id": held_instance}))
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        assert_eq!(task_records().await, records, "no refusal changed a record");
        assert_eq!(
            db::sql("SELECT COUNT(*) FROM operations")
                .unwrap()
                .scalar::<i64>()
                .await
                .unwrap()
                .unwrap(),
            operations
        );
        assert_eq!(operations_of("tasks.wake").await, 0);
        assert_eq!(agent_orders(&node, None), 0);

        // The holder ends: the same task wakes with a fresh request.
        release(holder).await;
        let (status, body) = wake_http(&s, &held, uuid::Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert_eq!(op.status, orbit_extension::OperationStatus::Succeeded);
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            1
        );
    })
    .await;
}

/// Concurrent and repeated requests share one running `tasks.wake` Operation and reads show `waking` meanwhile; a failed
/// wake ends its Operation `failed` with the wake's error, flags nothing and replays as failed, also after a Hub
/// restart's recovery; a fresh request_id on the still eligible task wakes it with a new Operation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_shares_one_operation_and_retries_after_a_failed_wake() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let (task, _) = wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        let agent = s.bus.agent().unwrap();
        agent.hold_kind(orbit_proto::action::INSTANCE_WAKE);

        let (status, first) = wake_http(&s, &task, uuid::Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{first}");
        agent.wait_for_held_receipt().await;
        let running = first["data"]["id"].clone();
        let shown = wake_read(&s, &task).await;
        assert_eq!(
            wake_offer(&shown),
            ("waking".to_owned(), false),
            "{}",
            shown["hub"]
        );
        let (status, second) = wake_http(&s, &task, uuid::Uuid::new_v4()).await;
        assert_eq!(
            (status, &second["data"]["id"]),
            (StatusCode::ACCEPTED, &running),
            "{second}"
        );
        let (third, error) = wake_tool(&s, &task, uuid::Uuid::new_v4()).await;
        assert!(!error, "{third}");
        assert_eq!(third["operation"]["id"], running);
        assert_eq!(operations_of("tasks.wake").await, 1);
        assert_eq!(operations_of("instance.wake").await, 1);

        agent.hold(false);
        s.bus.release_held();
        let op = lifecycle_done(&app, &first["data"], "tasks.wake").await;
        assert_eq!(
            op.status,
            orbit_extension::OperationStatus::Succeeded,
            "{op:?}"
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            1
        );
        assert_eq!(
            wake_offer(&wake_read(&s, &task).await),
            ("awake".to_owned(), false)
        );

        // A wake that fails: the Operation fails with the wake's error and the task is not flagged.
        let (task, _) = wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        node.fails.store(true, std::sync::atomic::Ordering::SeqCst);
        let r1 = uuid::Uuid::new_v4();
        let (status, body) = wake_http(&s, &task, r1).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let failed = lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert_eq!(
            failed.status,
            orbit_extension::OperationStatus::Failed,
            "{failed:?}"
        );
        assert_eq!(
            failed.error_code.as_deref(),
            Some("instance.wake_failed"),
            "{failed:?}"
        );
        let shown = wake_read(&s, &task).await;
        assert_eq!(
            (&shown["status"], &shown["needs_attention"]),
            (&json!("waiting_for_review"), &json!(false))
        );
        assert_eq!(wake_offer(&shown), ("asleep".to_owned(), true));
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            2
        );

        // The failed Operation is kept: its request_id replays it, also after a restart's recovery, and wakes nothing.
        crate::extensions::reconcile_runtime("tasks").await;
        for _ in 0..2 {
            let (status, again) = wake_http(&s, &task, r1).await;
            assert_eq!(
                (status, &again["data"]["id"], &again["data"]["status"]),
                (StatusCode::ACCEPTED, &json!(failed.id), &json!("failed"))
            );
            let (replayed, error) = wake_tool(&s, &task, r1).await;
            assert!(!error, "{replayed}");
            assert_eq!(replayed["operation"]["id"], json!(failed.id));
        }
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            2
        );

        // A fresh request_id on the still eligible task wakes it with a new Operation.
        node.fails.store(false, std::sync::atomic::Ordering::SeqCst);
        let (status, body) = wake_http(&s, &task, uuid::Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let retried = lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert_ne!(retried.id, failed.id);
        assert_eq!(retried.status, orbit_extension::OperationStatus::Succeeded);
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            3
        );
        assert_eq!(
            wake_offer(&wake_read(&s, &task).await),
            ("awake".to_owned(), false)
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::rpc::kind::TASK_TURN)),
            0
        );
    })
    .await;
}

/// Runs `sql` with the one integer it binds.
async fn wake_exec(sql: &'static str, id: i64) {
    db::sql(sql).unwrap().bind(id).statement().await.unwrap();
}

/// A refusal of `task:wake` over HTTP and MCP with the same status and code, on one request_id.
async fn wake_refused(s: &TestState, task: &Value, status: StatusCode, expected: &str) {
    let instance = wake_instance_of(s, task).await;
    wake_refused_as(s, task, &instance, status, expected).await;
}

/// A refusal of `task:wake` naming `instance`, over HTTP and MCP with the same status and code, on one request_id.
async fn wake_refused_as(
    s: &TestState,
    task: &Value,
    instance: &Value,
    status: StatusCode,
    expected: &str,
) {
    let request = uuid::Uuid::new_v4();
    let (http, body) = wake_http_as(s, task, request, instance).await;
    assert_eq!(
        (http, code(&body)),
        (status, expected),
        "task {task}, instance {instance}: {body}"
    );
    assert!(body.get("data").is_none(), "task {task}: {body}");
    let (refused, error) = wake_tool_as(s, task, request, instance).await;
    assert!(error, "task {task}: {refused}");
    assert_eq!(
        (&refused["status"], &refused["error"]["code"]),
        (&json!(status.as_u16()), &json!(expected)),
        "task {task}: {refused}"
    );
}

/// One `task:wake` over HTTP or MCP: the status, and the Operation's ID when it was accepted or the error code if not.
async fn wake_via(s: &TestState, task: &Value, request: uuid::Uuid, mcp: bool) -> (u16, Value) {
    let instance = wake_instance_of(s, task).await;
    wake_via_as(s, task, request, &instance, mcp).await
}

/// [`wake_via`] naming `instance`.
async fn wake_via_as(
    s: &TestState,
    task: &Value,
    request: uuid::Uuid,
    instance: &Value,
    mcp: bool,
) -> (u16, Value) {
    if mcp {
        let (body, error) = wake_tool_as(s, task, request, instance).await;
        if error {
            (
                u16::try_from(body["status"].as_u64().unwrap()).unwrap(),
                body["error"]["code"].clone(),
            )
        } else {
            (
                StatusCode::ACCEPTED.as_u16(),
                body["operation"]["id"].clone(),
            )
        }
    } else {
        let (status, body) = wake_http_as(s, task, request, instance).await;
        if status == StatusCode::ACCEPTED {
            (status.as_u16(), body["data"]["id"].clone())
        } else {
            (status.as_u16(), json!(code(&body)))
        }
    }
}

/// What a task's workflow holds that a wake must never touch: status, flag, workflow state, agents and handoffs.
async fn workflow_records() -> String {
    let rows = db::sql(
        "SELECT t.id, t.status, coalesce(t.attention_reason, ''), coalesce(w.state, ''),
                (SELECT COUNT(*) FROM task_agents a WHERE a.task_id = t.id),
                (SELECT COUNT(*) FROM task_handoffs h WHERE h.task_id = t.id)
         FROM tasks t LEFT JOIN task_workflows w ON w.task_id = t.id ORDER BY t.id",
    )
    .unwrap()
    .select()
    .await
    .unwrap();
    rows.iter()
        .map(|r| {
            format!(
                "{}:{}:{}:{}:{}:{}",
                r.try_get::<i64>(0).unwrap(),
                r.try_get::<String>(1).unwrap(),
                r.try_get::<String>(2).unwrap(),
                r.try_get::<String>(3).unwrap(),
                r.try_get::<i64>(4).unwrap(),
                r.try_get::<i64>(5).unwrap(),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A task instance whose records contradict each other or the task's binding (another Project, a production Instance,
/// an unrestricted one, another node, a renamed one, a power nothing defines) or that a started task lacks is `unknown`:
/// reads offer nothing, and `task:wake` refuses it with the same status and code over HTTP and MCP, recording nothing and
/// sending nothing to the node. A control task beside them still wakes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_reads_contradictory_task_instance_facts_as_unknown_and_refuses_them() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let (status, body) = call(
            &s,
            Method::POST,
            "/api/v1/projects",
            Some(json!({
                "slug": "elsewhere",
                "type": "laravel-app",
                "repository_url": "https://github.com/acme/elsewhere.git",
                "root": "public",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let elsewhere = body["data"]["id"].as_i64().unwrap();
        let mut unknown = vec![
            unbound_task(&s, project, "running").await,
            unbound_task(&s, project, "waiting_for_review").await,
        ];
        let (other_project, instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        db::sql("UPDATE instances SET project_id = ?2 WHERE id = ?1")
            .unwrap()
            .bind(instance)
            .bind(elsewhere)
            .statement()
            .await
            .unwrap();
        unknown.push(other_project);
        let (production, instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        wake_exec(
            "UPDATE instances SET kind = 'production' WHERE id = ?1",
            instance,
        )
        .await;
        unknown.push(production);
        let (unrestricted, instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        wake_exec(
            "DELETE FROM instance_restricted_guests WHERE instance_id = ?1",
            instance,
        )
        .await;
        unknown.push(unrestricted);
        let (other_node, _) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        wake_sql(
            "UPDATE task_instances SET host = ?2 WHERE task_id = ?1",
            other_node.as_i64().unwrap(),
            "elsewhere",
        )
        .await;
        unknown.push(other_node);
        let (renamed, instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        wake_sql(
            "UPDATE instances SET name = ?2 WHERE id = ?1",
            instance,
            "task-replaced-by-newer",
        )
        .await;
        unknown.push(renamed);
        let (frozen, instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        wake_sql(
            "UPDATE instances SET power = ?2 WHERE id = ?1",
            instance,
            "frozen",
        )
        .await;
        unknown.push(frozen);
        let (control, _) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;

        let records = task_records().await;
        let operations = db::sql("SELECT COUNT(*) FROM operations")
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap()
            .unwrap();
        for task in &unknown {
            let shown = wake_read(&s, task).await;
            assert_eq!(
                wake_offer(&shown),
                ("unknown".to_owned(), false),
                "task {task}: {}",
                shown["hub"]
            );
            wake_refused(&s, task, StatusCode::CONFLICT, "tasks.instance_unavailable").await;
            // Reading it again after the refusal still says unknown: a refusal repairs and records nothing.
            assert_eq!(
                wake_offer(&wake_read(&s, task).await),
                ("unknown".to_owned(), false),
                "task {task}"
            );
        }
        assert_eq!(task_records().await, records, "no refusal changed a record");
        assert_eq!(
            db::sql("SELECT COUNT(*) FROM operations")
                .unwrap()
                .scalar::<i64>()
                .await
                .unwrap()
                .unwrap(),
            operations
        );
        assert_eq!(
            db::sql("SELECT COUNT(*) FROM task_wake_requests")
                .unwrap()
                .scalar::<i64>()
                .await
                .unwrap()
                .unwrap(),
            0
        );
        assert_eq!(agent_orders(&node, None), 0);

        // Only the control task, whose records agree, is offered the wake and gets it.
        assert_eq!(
            wake_offer(&wake_read(&s, &control).await),
            ("asleep".to_owned(), true)
        );
        let (status, body) = wake_http(&s, &control, uuid::Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert_eq!(
            op.status,
            orbit_extension::OperationStatus::Succeeded,
            "{op:?}"
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            1
        );
        assert_eq!(operations_of("tasks.wake").await, 1);
    })
    .await;
}

/// A real restricted VMPal binding. An awake VM holds one pooled slot.
async fn mac_binding(s: &TestState, project: i64, node: &str, power: &str) -> (Value, i64) {
    let task = runner::todo(s, project, json!({})).await["id"].clone();
    let instance = wake_bind_on(node, project, &task, "waiting_for_review", "active", power).await;
    db::instances::set_vm_template(instance, "base")
        .await
        .unwrap();
    db::sql("UPDATE task_instances SET host = (SELECT id FROM nodes WHERE name = ?2), slot_taken_at = ?3 WHERE task_id = ?1")
        .unwrap()
        .bind(task.as_i64().unwrap())
        .bind(node)
        .bind((power == "awake").then_some("2026-01-01T00:00:00Z"))
        .statement()
        .await
        .unwrap();
    (task, instance)
}

async fn mac_slot(task: &Value) -> bool {
    db::sql("SELECT slot_taken_at IS NOT NULL FROM task_instances WHERE task_id = ?1")
        .unwrap()
        .bind(task.as_i64().unwrap())
        .scalar::<bool>()
        .await
        .unwrap()
        .unwrap()
}

async fn settle_mac_sleep(s: &TestState, id: uuid::Uuid) {
    let done = settle_check(&s.app, id).await;
    assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
    // The sleep releases its locks before it enqueues the VM capacity signal.
    // Wait for that enqueue before checking whether all signals have settled.
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        s.operation_runs.wait_for_exit(id),
    )
    .await
    .unwrap_or_else(|_| panic!("sleep {id} did not finish its post-commit hooks"));
    admission_signals_settled(&s.app).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_parks_and_reclaims_the_original_mac_slot() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(node.clone());
    app.scope(async || {
        let (s, project) = ready(&app).await;
        runner::node(&s, WAKE_NODE, "macos", true).await;
        let (task, instance) = mac_binding(&s, project, WAKE_NODE, "awake").await;
        let host = app.resolve::<dyn orbit_extension::Host>().await;
        let sleep = host.instance_sleep_frozen(instance).await.unwrap().unwrap();
        settle_mac_sleep(&s, sleep.id).await;
        assert!(!mac_slot(&task).await);
        assert_eq!(
            wake_offer(&wake_read(&s, &task).await),
            ("asleep".into(), true)
        );

        let request = uuid::Uuid::new_v4();
        let (status, body) = wake_http(&s, &task, request).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert_eq!(
            op.status,
            orbit_extension::OperationStatus::Succeeded,
            "{op:?}"
        );
        assert!(mac_slot(&task).await);
        let (replayed, error) = wake_tool(&s, &task, request).await;
        assert!(!error, "{replayed}");
        assert_eq!(replayed["operation"]["id"], json!(op.id));
        let (_, fresh) = wake_http(&s, &task, uuid::Uuid::new_v4()).await;
        let fresh = lifecycle_done(&app, &fresh["data"], "tasks.wake").await;
        assert_eq!(
            wake_result(&db::get_operation(fresh.id).await.unwrap().unwrap())["outcome"],
            "already_awake"
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE_TASK)),
            1
        );

        wake_sql(
            "UPDATE task_instances SET host = ?2 WHERE task_id = ?1",
            task.as_i64().unwrap(),
            "elsewhere",
        )
        .await;
        assert_eq!(
            wake_offer(&wake_read(&s, &task).await),
            ("unknown".into(), false)
        );
        wake_refused(
            &s,
            &task,
            StatusCode::CONFLICT,
            "tasks.instance_unavailable",
        )
        .await;
    })
    .await;
}

#[tokio::test]
async fn restricted_mac_wakes_cannot_bypass_tasks_but_direct_destroy_needs_no_slot() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(node.clone());
    app.scope(async || {
        let (s, project) = ready(&app).await;
        runner::node(&s, WAKE_NODE, "macos", true).await;
        let (_, instance) = mac_binding(&s, project, WAKE_NODE, "asleep").await;
        let path = format!("/api/v1/instances/{instance}");
        db::steps::save_teardown_steps(
            project,
            &[db::steps::TeardownStep {
                name: "cleanup".into(),
                command: "true".into(),
                timeout_seconds: 10,
            }],
        )
        .await
        .unwrap();
        for (method, url, params) in [
            (Method::POST, format!("{path}/wake"), None),
            (Method::POST, format!("{path}/setup"), None),
            (
                Method::POST,
                format!("{path}/rename"),
                Some(json!({"branch":"fix"})),
            ),
            (
                Method::POST,
                format!("/api/v1/nodes/{WAKE_NODE}/actions"),
                Some(json!({"kind":"instance.wake","params":{"instance_id":instance}})),
            ),
            (Method::DELETE, path.clone(), None),
        ] {
            let (status, body) = call(&s, method, &url, params).await;
            assert_eq!(status, StatusCode::CONFLICT, "{url} {body}");
            assert_eq!(code(&body), "instance.lifecycle_conflict", "{url} {body}");
        }
        assert_eq!(operations_of("instance.wake").await, 0);
        db::steps::save_teardown_steps(project, &[]).await.unwrap();
        let (status, body) = call(&s, Method::DELETE, &path, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = lifecycle_done(&app, &body["data"], "instance.destroy").await;
        assert_eq!(
            op.status,
            orbit_extension::OperationStatus::Succeeded,
            "{op:?}"
        );
        assert!(db::instances::get(instance).await.unwrap().is_none());
        for kind in [
            orbit_proto::action::INSTANCE_WAKE,
            orbit_proto::action::INSTANCE_WAKE_TASK,
        ] {
            assert_eq!(agent_orders(&node, Some(kind)), 0, "{kind}");
        }
    })
    .await;
}

#[tokio::test]
async fn mac_wake_capacity_refusal_preserves_retries_and_accepted_limit_failure_is_replayed() {
    use std::sync::atomic::Ordering;
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(node.clone());
    app.scope(async || {
        let (s, project) = ready(&app).await;
        runner::node(&s, WAKE_NODE, "macos", true).await;
        let (task, instance) = mac_binding(&s, project, WAKE_NODE, "asleep").await;
        let (_, other) = mac_binding(&s, project, WAKE_NODE, "awake").await;
        let (status, body) = call(&s, Method::PATCH, &format!("/api/v1/nodes/{WAKE_NODE}/settings"),
            Some(json!({"max_concurrent_vms":1}))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        db::sql("INSERT INTO task_retries (task_id, kind, attempts, next_at) VALUES (?1, 'wake', 3, '2030-01-01T00:00:00Z')")
            .unwrap().bind(task.as_i64().unwrap()).statement().await.unwrap();
        let request = uuid::Uuid::new_v4();
        let (status, body) = wake_http(&s, &task, request).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(code(&body), "instance.task_capacity_reached");
        assert_eq!(runner::count("SELECT attempts FROM task_retries").await, 3);
        assert_eq!(runner::count("SELECT COUNT(*) FROM task_wake_requests").await, 0);
        assert_eq!(operations_of("tasks.wake").await, 0);
        assert_eq!(runner::count("SELECT COUNT(*) FROM task_instances WHERE wake_requested_at IS NOT NULL OR wake_operation_id IS NOT NULL").await, 0);

        let (_, body) = call(&s, Method::POST, &format!("/api/v1/instances/{other}/sleep"), None).await;
        lifecycle_done(&app, &body["data"], "instance.sleep").await;
        admission_signals_settled(&app).await;
        crate::extensions::settle_background().await;
        node.limit.store(true, Ordering::SeqCst);
        let (status, body) = wake_http(&s, &task, request).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert_eq!(op.error_code.as_deref(), Some("instance.vm_limit_reached"), "{op:?}");
        assert!(!mac_slot(&task).await);
        assert_eq!(runner::count("SELECT COUNT(*) FROM task_retries").await, 0);
        let (_, replay) = wake_http(&s, &task, request).await;
        assert_eq!(replay["data"]["id"], json!(op.id));
        assert_eq!(runner::count("SELECT COUNT(*) FROM task_instances WHERE wake_requested_at IS NOT NULL").await, 0);

        node.limit.store(false, Ordering::SeqCst);
        node.fails.store(true, Ordering::SeqCst);
        let (_, body) = wake_http(&s, &task, uuid::Uuid::new_v4()).await;
        let op = lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert_eq!(op.error_code.as_deref(), Some("instance.wake_failed"));
        assert_eq!(db::instances::get(instance).await.unwrap().unwrap().power, "asleep");
        assert!(mac_slot(&task).await);
        crate::extensions::reconcile_runtime("tasks").await;
        assert!(mac_slot(&task).await, "a failed wake may have started the VM");
        assert_eq!(agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE_TASK)), 2);
    }).await;
}

/// Two tasks parked on one Mac that then runs one VM at a time.
async fn parked_pair(app: &Application) -> (TestState, [(Value, i64); 2]) {
    let (s, project) = ready(app).await;
    runner::node(&s, WAKE_NODE, "macos", true).await;
    let host = app.resolve::<dyn orbit_extension::Host>().await;
    let mut parked = Vec::new();
    for _ in 0..2 {
        let (task, instance) = mac_binding(&s, project, WAKE_NODE, "awake").await;
        let sleep = host.instance_sleep_frozen(instance).await.unwrap().unwrap();
        settle_mac_sleep(&s, sleep.id).await;
        assert!(!mac_slot(&task).await);
        parked.push((task, instance));
    }
    let (status, body) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/nodes/{WAKE_NODE}/settings"),
        Some(json!({"max_concurrent_vms": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (s, parked.try_into().unwrap())
}

/// Waits for the capacity signals and the wakes they start.
async fn mac_queue_settled(app: &Application) {
    for _ in 0..2 {
        admission_signals_settled(app).await;
        crate::extensions::settle_background().await;
        if let Some(id) = db::sql(
            "SELECT id FROM operations WHERE kind = 'tasks.wake' ORDER BY rowid DESC LIMIT 1",
        )
        .unwrap()
        .scalar::<String>()
        .await
        .unwrap()
        {
            settle_check(app, id.parse().unwrap()).await;
        }
    }
}

/// Wakes `task` on request and answers the ended `tasks.wake`.
async fn wake_ended(app: &Application, s: &TestState, task: &Value) -> db::Operation {
    let (status, body) = wake_http(s, task, uuid::Uuid::new_v4()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = lifecycle_done(app, &body["data"], "tasks.wake").await.id;
    db::get_operation(id).await.unwrap().unwrap()
}

/// The Hub is upgraded before the Mac's agent. Waking A for inspection is refused before its VM starts, so A gives the
/// Mac's only slot back and B's waiting step gets its turn. B wakes once the agent is current; A is left alone.
#[tokio::test]
async fn a_wake_an_old_mac_agent_refuses_gives_its_slot_to_the_next_task() {
    use std::sync::atomic::Ordering;
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(node.clone());
    app.scope(async || {
        let (s, [(a, a_vm), (b, b_vm)]) = parked_pair(&app).await;
        let wakes = |instance: i64| {
            let runs = s.bus.agent().unwrap().runs();
            runs.iter()
                .filter(|run| {
                    run.kind == orbit_proto::action::INSTANCE_WAKE_TASK
                        && run.params["instance_id"] == instance
                })
                .count()
        };
        node.outdated.store(true, Ordering::SeqCst);
        wake_sql(
            "UPDATE task_instances SET wake_requested_at = ?2 WHERE task_id = ?1",
            b.as_i64().unwrap(),
            "2026-01-01T00:00:00Z",
        )
        .await;
        let refused = wake_ended(&app, &s, &a).await;
        assert_eq!(refused.error_code.as_deref(), Some("instance.wake_failed"));
        let error = refused.error.unwrap();
        assert!(
            error.contains("Update the node's orbit-agent Tool"),
            "{error}"
        );
        // The freed slot went to B at once. The same agent refused it too, so B keeps its step and its retry.
        mac_queue_settled(&app).await;
        assert_eq!((wakes(a_vm), wakes(b_vm)), (1, 1));
        assert!(!mac_slot(&a).await && !mac_slot(&b).await);
        assert_eq!(
            wake_offer(&wake_read(&s, &a).await),
            ("asleep".into(), true)
        );
        assert_eq!(show(&s, &a).await["attention"], Value::Null);
        assert_eq!(show(&s, &b).await["attention"]["reason"], "wake_failed");
        assert_eq!(
            db::sql("SELECT group_concat(task_id) FROM task_retries WHERE kind = 'wake'")
                .unwrap()
                .scalar::<String>()
                .await
                .unwrap(),
            Some(b.to_string())
        );

        node.outdated.store(false, Ordering::SeqCst);
        s.presence.forget(WAKE_NODE);
        assert!(
            crate::presence::test_come_online(&s, WAKE_NODE, chrono::Utc::now())
                .await
                .unwrap()
        );
        mac_queue_settled(&app).await;
        assert_eq!((wakes(a_vm), wakes(b_vm)), (1, 2));
        assert!(mac_slot(&b).await && !mac_slot(&a).await);
        assert_eq!(
            db::instances::get(b_vm).await.unwrap().unwrap().power,
            "awake"
        );
        assert_eq!(
            db::instances::get(a_vm).await.unwrap().unwrap().power,
            "asleep"
        );
        assert_eq!(show(&s, &b).await["attention"], Value::Null);
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_DESTROY)),
            0
        );
    })
    .await;
}

/// The refusal proves only that this wake started nothing. A slot held since a wake that may have started the VM stays
/// held, also across a Hub start; after a start Apple refused, the VM is known to be stopped and the slot goes back.
#[tokio::test]
async fn a_wake_an_old_mac_agent_refuses_keeps_an_uncertain_slot() {
    use std::sync::atomic::Ordering;
    for uncertain in [true, false] {
        let node = std::sync::Arc::new(WakeNode::default());
        let app = wake_app(node.clone());
        app.scope(async || {
            let (s, [(a, _), (b, _)]) = parked_pair(&app).await;
            let earlier = if uncertain { &node.fails } else { &node.limit };
            earlier.store(true, Ordering::SeqCst);
            wake_ended(&app, &s, &a).await;
            assert_eq!(mac_slot(&a).await, uncertain);
            earlier.store(false, Ordering::SeqCst);
            node.outdated.store(true, Ordering::SeqCst);
            for _ in 0..2 {
                let refused = wake_ended(&app, &s, &a).await;
                assert!(refused.error.unwrap().contains("orbit-agent Tool"));
                crate::extensions::reconcile_runtime("tasks").await;
                assert_eq!(mac_slot(&a).await, uncertain);
            }
            let (status, body) = wake_http(&s, &b, uuid::Uuid::new_v4()).await;
            let expected = if uncertain {
                StatusCode::CONFLICT
            } else {
                StatusCode::ACCEPTED
            };
            assert_eq!(status, expected, "{body}");
            mac_queue_settled(&app).await;
        })
        .await;
    }
}

/// Complete a second sleep while the task wake still owns the binding. Its
/// completion must keep the claim until the wake clears its marker.
#[tokio::test]
async fn mac_wake_rechecks_a_superseding_sleep_when_it_clears_its_claim() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(node);
    app.scope(async || {
        let (s, project) = ready(&app).await;
        runner::node(&s, WAKE_NODE, "macos", true).await;
        let (task, instance) = mac_binding(&s, project, WAKE_NODE, "asleep").await;
        let agent = s.bus.agent().unwrap();
        agent.hold_kind(orbit_proto::action::INSTANCE_WAKE_TASK);
        let (status, body) = wake_http(&s, &task, uuid::Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        agent.wait_for_held_receipt().await;
        let host = app.resolve::<dyn orbit_extension::Host>().await;
        let lock = host.try_lock("tasks", &task.to_string()).unwrap();
        let wake = db::latest_instance_operation(instance, "instance.wake")
            .await
            .unwrap()
            .unwrap();
        s.bus.release_held();
        assert_eq!(
            settle_check(&app, wake.id).await.status,
            db::Status::Succeeded
        );
        let sleep = host.instance_sleep_frozen(instance).await.unwrap().unwrap();
        settle_mac_sleep(&s, sleep.id).await;
        assert!(mac_slot(&task).await);
        drop(lock);
        lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert!(!mac_slot(&task).await);
    })
    .await;
}

#[tokio::test]
async fn mac_restart_releases_only_confirmed_parks_and_observes_a_resumed_sleep() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(node.clone());
    app.scope(async || {
        let (s, project) = ready(&app).await;
        runner::node(&s, WAKE_NODE, "macos", true).await;
        let (parked, instance) = mac_binding(&s, project, WAKE_NODE, "awake").await;
        let (unknown, other) = mac_binding(&s, project, WAKE_NODE, "awake").await;
        wake_sql("UPDATE instances SET power = ?2 WHERE id = ?1", other, "asleep").await;
        let sleep = crate::operations::record(WAKE_NODE, "instance.sleep", crate::operations::power::frozen_input(instance)).await.unwrap();
        crate::extensions::reconcile_runtime("tasks").await;
        assert!(mac_slot(&parked).await && mac_slot(&unknown).await);
        crate::operations::resume(&s).await.unwrap();
        settle_mac_sleep(&s, sleep.id).await;
        assert!(!mac_slot(&parked).await);
        assert!(mac_slot(&unknown).await);
        assert_eq!(agent_orders(&node, Some(orbit_proto::action::INSTANCE_SLEEP_FROZEN)), 1);

        // Simulate losing the post-commit signal. An in-flight claim owns the slot
        // before instance.wake is recorded, even though the last power order is a sleep.
        let id = parked.as_i64().unwrap();
        let mut claim = crate::operations::record(WAKE_NODE, "tasks.wake", json!({"task_id":id})).await.unwrap();
        wake_sql("UPDATE task_instances SET slot_taken_at = '2026-01-01T00:00:00Z', wake_operation_id = ?2 WHERE task_id = ?1", id, &claim.id.to_string()).await;
        crate::extensions::reconcile_runtime("tasks").await;
        assert!(mac_slot(&parked).await);
        claim.status = db::Status::Failed;
        claim.finished_at = Some(chrono::Utc::now());
        db::finish_operation(&claim).await.unwrap();
        crate::extensions::reconcile_runtime("tasks").await;
        assert!(!mac_slot(&parked).await);
        assert!(mac_slot(&unknown).await);
    }).await;
}

#[tokio::test]
async fn mac_automatic_wake_defers_on_apple_limit_until_capacity_changes() {
    use std::sync::atomic::Ordering;
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(node.clone());
    app.scope(async || {
        let (s, project) = ready(&app).await;
        runner::node(&s, WAKE_NODE, "macos", true).await;
        let (task, _) = mac_binding(&s, project, WAKE_NODE, "asleep").await;
        node.limit.store(true, Ordering::SeqCst);
        wake_sql("UPDATE task_instances SET wake_requested_at = ?2 WHERE task_id = ?1", task.as_i64().unwrap(), "2026-01-01T00:00:00Z").await;
        for attempt in 1..=2 {
            orbit_hub_core::extensions::vm_capacity_raised(WAKE_NODE).await.unwrap();
            admission_signals_settled(&app).await;
            crate::extensions::settle_background().await;
            let id = db::sql("SELECT id FROM operations WHERE kind = 'tasks.wake' ORDER BY rowid DESC LIMIT 1")
                .unwrap().scalar::<String>().await.unwrap().unwrap();
            let op = settle_check(&app, id.parse().unwrap()).await;
            crate::extensions::settle_background().await;
            assert_eq!(agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE_TASK)), attempt);
            assert_eq!(mac_slot(&task).await, attempt == 2);
            if attempt == 1 {
                assert_eq!(op.error_code.as_deref(), Some("instance.vm_limit_reached"));
                assert_eq!(runner::count("SELECT COUNT(*) FROM task_instances WHERE wake_requested_at IS NOT NULL AND wake_operation_id IS NULL").await, 1);
                assert_eq!(runner::count("SELECT COUNT(*) FROM task_retries").await, 0);
                assert_eq!(show(&s, &task).await["needs_attention"], false);
                node.limit.store(false, Ordering::SeqCst);
            }
        }
    }).await;
}

/// Requests that run at the same time, with the same request_id and with different ones, over HTTP and MCP, share one
/// running `tasks.wake` Operation and one node wake: each answer is that Operation or a refusal for the task lock held
/// meanwhile (`409`), and retrying every request afterwards answers the same Operation. Nothing is doubled once it ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_concurrent_requests_share_one_operation_and_one_node_wake() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let (task, _) = wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        let agent = s.bus.agent().unwrap();
        agent.hold_kind(orbit_proto::action::INSTANCE_WAKE);
        let (r1, r2, r3) = (
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
        );
        let attempts = [(r1, false), (r1, true), (r2, false), (r2, true), (r3, true)];

        let (a, b, c, d, e) = tokio::join!(
            wake_via(&s, &task, attempts[0].0, attempts[0].1),
            wake_via(&s, &task, attempts[1].0, attempts[1].1),
            wake_via(&s, &task, attempts[2].0, attempts[2].1),
            wake_via(&s, &task, attempts[3].0, attempts[3].1),
            wake_via(&s, &task, attempts[4].0, attempts[4].1),
        );
        let answers = [a, b, c, d, e];
        let running = answers
            .iter()
            .find(|(status, _)| *status == StatusCode::ACCEPTED.as_u16())
            .map(|(_, id)| id.clone())
            .expect("one concurrent request wakes the task");
        for (status, answer) in &answers {
            if *status == StatusCode::ACCEPTED.as_u16() {
                assert_eq!(
                    answer, &running,
                    "every accepted answer is the one Operation: {answers:?}"
                );
            } else {
                assert_eq!(
                    *status,
                    StatusCode::CONFLICT.as_u16(),
                    "a lost race is a conflict: {answers:?}"
                );
            }
        }
        agent.wait_for_held_receipt().await;
        assert_eq!(
            wake_offer(&wake_read(&s, &task).await),
            ("waking".to_owned(), false)
        );

        // Retrying each request meanwhile answers the running Operation, never another.
        for (request, mcp) in attempts {
            assert_eq!(
                wake_via(&s, &task, request, mcp).await,
                (StatusCode::ACCEPTED.as_u16(), running.clone())
            );
        }
        assert_eq!(operations_of("tasks.wake").await, 1);
        assert_eq!(operations_of("instance.wake").await, 1);

        agent.hold(false);
        s.bus.release_held();
        let op = lifecycle_done(
            &app,
            &json!({"kind": "tasks.wake", "id": running}),
            "tasks.wake",
        )
        .await;
        assert_eq!(
            op.status,
            orbit_extension::OperationStatus::Succeeded,
            "{op:?}"
        );
        for (request, mcp) in attempts {
            assert_eq!(
                wake_via(&s, &task, request, mcp).await,
                (StatusCode::ACCEPTED.as_u16(), running.clone())
            );
        }
        assert_eq!(
            operations_of("tasks.wake").await,
            1,
            "replays start nothing"
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            1
        );
        assert_eq!(
            wake_offer(&wake_read(&s, &task).await),
            ("awake".to_owned(), false)
        );
    })
    .await;
}

/// An offer the caller read is only a hint: `task:wake` reads every condition again under the task lock. After a read
/// offered `wake`, an Operation that took the task instance, a replaced identity, an ended task or a task instance being
/// removed is refused with the same status and code over HTTP and MCP and records nothing; one that woke meanwhile is
/// answered `already_awake` without a node wake. A busy Operation on an awake task instance is refused too, never woken.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_rereads_the_task_instance_after_a_stale_offer() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let mut holders = Vec::new();
        let mut refused = Vec::new();
        for change in ["held", "replaced", "ended", "removing"] {
            let (task, instance) =
                wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
            let shown = wake_read(&s, &task).await;
            assert_eq!(
                wake_offer(&shown),
                ("asleep".to_owned(), true),
                "{change}: {}",
                shown["hub"]
            );
            let (expected, state) = match change {
                "held" => {
                    holders.push(
                        orbit_hub_core::operations::record(
                            WAKE_NODE,
                            "instance.deploy",
                            json!({"instance_id": instance}),
                        )
                        .await
                        .unwrap(),
                    );
                    ("instance.lifecycle_busy", "asleep")
                }
                "replaced" => {
                    wake_sql(
                        "UPDATE task_instances SET name = ?2 WHERE task_id = ?1",
                        task.as_i64().unwrap(),
                        "task-replaced",
                    )
                    .await;
                    ("tasks.instance_unavailable", "unknown")
                }
                "ended" => {
                    wake_sql(
                        "UPDATE tasks SET status = ?2 WHERE id = ?1",
                        task.as_i64().unwrap(),
                        "cancelled",
                    )
                    .await;
                    ("tasks.instance_unavailable", "unknown")
                }
                _ => {
                    db::instances::set_status(instance, "destroying", chrono::Utc::now())
                        .await
                        .unwrap();
                    ("tasks.instance_unavailable", "removing")
                }
            };
            refused.push((task, expected, state, change));
        }
        // An awake task instance that another Operation holds is busy, not waking, and not woken.
        let (busy, busy_instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "awake").await;
        holders.push(
            orbit_hub_core::operations::record(
                WAKE_NODE,
                "instance.sleep",
                json!({"instance_id": busy_instance}),
            )
            .await
            .unwrap(),
        );
        refused.push((busy, "instance.lifecycle_busy", "awake", "busy"));

        let records = task_records().await;
        let operations = db::sql("SELECT COUNT(*) FROM operations")
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap()
            .unwrap();
        for (task, expected, state, change) in &refused {
            wake_refused(&s, task, StatusCode::CONFLICT, expected).await;
            let shown = wake_read(&s, task).await;
            assert_eq!(
                wake_offer(&shown),
                ((*state).to_owned(), false),
                "{change}: {}",
                shown["hub"]
            );
        }
        assert_eq!(task_records().await, records, "no refusal changed a record");
        assert_eq!(
            db::sql("SELECT COUNT(*) FROM operations")
                .unwrap()
                .scalar::<i64>()
                .await
                .unwrap()
                .unwrap(),
            operations
        );
        assert_eq!(operations_of("tasks.wake").await, 0);
        assert_eq!(agent_orders(&node, None), 0);

        // It woke meanwhile: the answer is a succeeded `already_awake` Operation and nothing goes to the node.
        let (woke, instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        assert_eq!(
            wake_offer(&wake_read(&s, &woke).await),
            ("asleep".to_owned(), true)
        );
        wake_sql(
            "UPDATE instances SET power = ?2 WHERE id = ?1",
            instance,
            "awake",
        )
        .await;
        let (status, body) = wake_http(&s, &woke, uuid::Uuid::new_v4()).await;
        assert_eq!(
            (status, &body["data"]["status"]),
            (StatusCode::ACCEPTED, &json!("succeeded")),
            "{body}"
        );
        let stored = db::get_operation(body["data"]["id"].as_str().unwrap().parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            wake_result(&stored),
            json!({"task_id": woke, "instance_id": instance, "outcome": "already_awake"})
        );
        assert_eq!(agent_orders(&node, None), 0);
        assert_eq!(operations_of("instance.wake").await, 0);
        assert_eq!(
            wake_offer(&wake_read(&s, &woke).await),
            ("awake".to_owned(), false)
        );
        for holder in holders {
            release(holder).await;
        }
    })
    .await;
}

/// Read access to a task instance's node never authorizes the write: a node that holds a grant to the task instance's
/// node, and a node with no grant, are refused `task:wake` (`403`) over HTTP and MCP, and a read never offers it `wake`.
/// Nothing is recorded or sent to the node; a caller with Hub access then wakes the same task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_read_access_to_the_task_instance_node_never_authorizes_the_write() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let (task, instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        let now = chrono::Utc::now();
        db::insert_node("reader", "10.44.0.83", &[], now).await.unwrap();
        db::access::set_address("reader", Some("10.44.0.83")).await.unwrap();
        db::access::add_grant("reader", WAKE_NODE, now).await.unwrap();
        db::insert_node("stranger", "10.44.0.84", &[], now).await.unwrap();
        db::access::set_address("stranger", Some("10.44.0.84")).await.unwrap();
        assert_eq!(wake_offer(&wake_read(&s, &task).await), ("asleep".to_owned(), true));
        let records = task_records().await;
        let operations = db::sql("SELECT COUNT(*) FROM operations").unwrap().scalar::<i64>().await.unwrap().unwrap();

        for ip in [std::net::Ipv4Addr::new(10, 44, 0, 83), std::net::Ipv4Addr::new(10, 44, 0, 84)] {
            let request = uuid::Uuid::new_v4();
            let response = s
                .app
                .request(Method::POST, format!("{T}/{task}/wake"))
                .with_ip(ip)
                .json(json!({"request_id": request, "instance_id": instance}))
                .await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{ip}");
            let response = s
                .app
                .request(Method::POST, "/mcp")
                .with_ip(ip)
                .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "task-wake", "arguments": {"task": task, "request_id": request, "instance_id": instance}}}))
                .await;
            let (status, text) = (response.status(), response.text());
            let refused: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(
                (status, &refused["error"]["code"]),
                (StatusCode::FORBIDDEN, &json!("node_access.required")),
                "{ip} over MCP: {text}"
            );
            assert!(!text.contains("tasks.wake"), "{ip} over MCP got an Operation: {text}");
            // Whatever a read answers it, `wake` is not among its actions.
            let response = s.app.request(Method::GET, format!("{T}/{task}")).with_ip(ip).await;
            if response.status() == StatusCode::OK {
                let shown: Value = serde_json::from_str(&response.text()).unwrap();
                let actions = shown["data"]["hub"]["available_actions"].as_array().cloned().unwrap_or_default();
                assert!(!actions.contains(&json!("wake")), "{ip}: {shown}");
            } else {
                assert_eq!(response.status(), StatusCode::FORBIDDEN, "{ip}");
            }
        }
        assert_eq!(task_records().await, records, "a refused caller changed nothing");
        assert_eq!(db::sql("SELECT COUNT(*) FROM operations").unwrap().scalar::<i64>().await.unwrap().unwrap(), operations);
        assert_eq!(db::sql("SELECT COUNT(*) FROM task_wake_requests").unwrap().scalar::<i64>().await.unwrap().unwrap(), 0);
        assert_eq!(agent_orders(&node, None), 0);

        let (status, body) = wake_http(&s, &task, uuid::Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert_eq!(op.status, orbit_extension::OperationStatus::Succeeded, "{op:?}");
        assert_eq!(agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)), 1);
    })
    .await;
}

/// A request_id that was answered keeps its answer whatever happened since, also after a Hub restart's recovery, and
/// over either transport (in any letter case): the task ended meanwhile, the task instance was replaced, and a fresh
/// request_id is refused. It cannot reach another task, change its payload or an unknown task; a conflict consumes
/// nothing, so that other task wakes with its own request_id. Nothing starts twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_replays_an_answered_request_id_after_changes_and_a_restart() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let (task, task_instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        let (other, other_instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        let r1 = uuid::Uuid::new_v4();
        let (status, body) = wake_http(&s, &task, r1).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert_eq!(
            op.status,
            orbit_extension::OperationStatus::Succeeded,
            "{op:?}"
        );
        let answer = (StatusCode::ACCEPTED.as_u16(), json!(op.id));

        // The task ends and its task instance is replaced: the answered request_id still answers, a fresh one is refused.
        wake_sql(
            "UPDATE tasks SET status = ?2 WHERE id = ?1",
            task.as_i64().unwrap(),
            "cancelled",
        )
        .await;
        wake_sql(
            "UPDATE task_instances SET name = ?2 WHERE task_id = ?1",
            task.as_i64().unwrap(),
            "task-replaced",
        )
        .await;
        assert_eq!(
            wake_offer(&wake_read(&s, &task).await),
            ("unknown".to_owned(), false)
        );
        wake_refused(
            &s,
            &task,
            StatusCode::CONFLICT,
            "tasks.instance_unavailable",
        )
        .await;
        let records = task_records().await;
        let operations = db::sql("SELECT COUNT(*) FROM operations")
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap()
            .unwrap();
        for restart in [false, true] {
            if restart {
                crate::extensions::reconcile_runtime("tasks").await;
            }
            for (request, mcp) in [(r1, false), (r1, true)] {
                assert_eq!(
                    wake_via(&s, &task, request, mcp).await,
                    answer,
                    "restart {restart}"
                );
            }
            // The same UUID in capitals is the same request_id.
            let (status, again) = call(
                &s,
                Method::POST,
                &format!("{T}/{task}/wake"),
                Some(json!({"request_id": r1.to_string().to_uppercase(), "instance_id": task_instance})),
            )
            .await;
            assert_eq!(
                (status, &again["data"]["id"]),
                (StatusCode::ACCEPTED, &answer.1),
                "restart {restart}: {again}"
            );
            // The request_id names this task only, over both transports.
            for mcp in [false, true] {
                let (status, refused) = wake_via(&s, &other, r1, mcp).await;
                assert_eq!(
                    (status, refused),
                    (
                        StatusCode::CONFLICT.as_u16(),
                        json!("tasks.idempotency_conflict")
                    ),
                    "restart {restart}"
                );
            }
            let (status, refused) = wake_http(&s, &json!(999_999), r1).await;
            assert_eq!(
                (status, code(&refused)),
                (StatusCode::NOT_FOUND, "not_found")
            );
            // A changed payload is a validation error, never the recorded answer.
            for body in [
                json!({"request_id": r1, "instance_id": task_instance, "start": true}),
                json!({"request_id": r1, "instance_id": task_instance, "task": other}),
                json!({"request_id": r1, "instance_id": other_instance, "task": other}),
            ] {
                let (status, refused) = call(
                    &s,
                    Method::POST,
                    &format!("{T}/{task}/wake"),
                    Some(body.clone()),
                )
                .await;
                assert_eq!(
                    (status, code(&refused)),
                    (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"),
                    "{body}"
                );
                assert!(refused.get("data").is_none(), "{refused}");
            }
        }
        assert_eq!(
            task_records().await,
            records,
            "replays and refusals changed nothing"
        );
        assert_eq!(
            db::sql("SELECT COUNT(*) FROM operations")
                .unwrap()
                .scalar::<i64>()
                .await
                .unwrap()
                .unwrap(),
            operations
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            1
        );

        // The conflict consumed nothing: the other task wakes with a request_id of its own, once.
        let r2 = uuid::Uuid::new_v4();
        let (status, body) = wake_http(&s, &other, r2).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let woken = lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert_ne!(woken.id, op.id);
        assert_eq!(woken.status, orbit_extension::OperationStatus::Succeeded);
        assert_eq!(wake_via(&s, &task, r1, false).await, answer);
        assert_eq!(
            wake_via(&s, &other, r2, true).await,
            (StatusCode::ACCEPTED.as_u16(), json!(woken.id))
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            2
        );
        assert_eq!(operations_of("tasks.wake").await, 2);
    })
    .await;
}

/// A step that waits for a wake (the task's wake request that an automatic park-and-wake step records) and an explicit
/// `task:wake` share one `tasks.wake` Operation and one node wake: the read says `waking` and offers nothing, an explicit
/// request starts or joins that one wake over HTTP and MCP, and the wake ends the request. A wake Operation that ended
/// or never existed never reads as `waking`; the task instance wakes with a new Operation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_explicit_and_automatic_requests_share_one_wake_operation() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let (task, _) = wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        wake_sql("UPDATE task_instances SET wake_requested_at = ?2 WHERE task_id = ?1", task.as_i64().unwrap(), "2026-12-17T00:00:00Z").await;
        let shown = wake_read(&s, &task).await;
        assert_eq!(wake_offer(&shown), ("waking".to_owned(), false), "{}", shown["hub"]);
        let agent = s.bus.agent().unwrap();
        agent.hold_kind(orbit_proto::action::INSTANCE_WAKE);

        let (status, first) = wake_http(&s, &task, uuid::Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{first}");
        agent.wait_for_held_receipt().await;
        let running = first["data"]["id"].clone();
        let (joined, error) = wake_tool(&s, &task, uuid::Uuid::new_v4()).await;
        assert!(!error, "{joined}");
        assert_eq!(joined["operation"]["id"], running);
        assert_eq!(operations_of("tasks.wake").await, 1);
        assert_eq!(operations_of("instance.wake").await, 1);
        assert_eq!(wake_offer(&wake_read(&s, &task).await), ("waking".to_owned(), false));

        agent.hold(false);
        s.bus.release_held();
        let op = lifecycle_done(&app, &first["data"], "tasks.wake").await;
        assert_eq!(op.status, orbit_extension::OperationStatus::Succeeded, "{op:?}");
        assert_eq!(wake_result(&db::get_operation(op.id).await.unwrap().unwrap())["outcome"], "woken");
        assert_eq!(operations_of("tasks.wake").await, 1);
        assert_eq!(agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)), 1);
        // The wake ended the request: the step no longer waits, so the read is not `waking`.
        assert_eq!(
            db::sql("SELECT COUNT(*) FROM task_instances WHERE task_id = ?1 AND wake_requested_at IS NOT NULL")
                .unwrap()
                .bind(task.as_i64().unwrap())
                .scalar::<i64>()
                .await
                .unwrap(),
            Some(0)
        );
        let shown = wake_read(&s, &task).await;
        assert!(!matches!(shown["hub"]["instance_state"].as_str(), Some("waking" | "unknown" | "unassigned")), "{}", shown["hub"]);
        assert_eq!(agent_orders(&node, Some(orbit_proto::rpc::kind::TASK_TURN)), 0);

        // A recorded wake Operation that ended, or that no record holds, is not a wake in progress.
        for recorded in [op.id.to_string(), uuid::Uuid::new_v4().to_string()] {
            let (idle, _) = wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
            wake_sql("UPDATE task_instances SET wake_operation_id = ?2 WHERE task_id = ?1", idle.as_i64().unwrap(), &recorded).await;
            let shown = wake_read(&s, &idle).await;
            assert_eq!(wake_offer(&shown), ("asleep".to_owned(), true), "{recorded}: {}", shown["hub"]);
            let (status, body) = wake_http(&s, &idle, uuid::Uuid::new_v4()).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let fresh = lifecycle_done(&app, &body["data"], "tasks.wake").await;
            assert_ne!(fresh.id, op.id);
            assert_eq!(fresh.status, orbit_extension::OperationStatus::Succeeded, "{fresh:?}");
        }
        assert_eq!(agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)), 3);
    })
    .await;
}

/// A wake never moves the task: its status, flag, workflow state, agents and handoffs stay as they were whether the wake
/// succeeded, failed or found the task instance awake, and no agent turn or Conn session is sent to the node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_changes_nothing_in_the_task_workflow_and_sends_no_turn() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let (waiting, _) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        let (running, _) = wake_fixture(&s, project, "running", "active", "asleep").await;
        let (failing, _) = wake_fixture(&s, project, "running", "active", "asleep").await;
        let (awake, _) = wake_fixture(&s, project, "waiting_for_review", "active", "awake").await;
        let before = workflow_records().await;
        let flags = |shown: &Value| {
            (
                shown["status"].clone(),
                shown["needs_attention"].clone(),
                shown["attention"].clone(),
            )
        };
        let tasks = [&waiting, &running, &failing, &awake];
        let mut shown = Vec::new();
        for task in tasks {
            shown.push(flags(&show(&s, task).await));
        }

        for task in [&waiting, &running, &awake] {
            let (status, body) = wake_http(&s, task, uuid::Uuid::new_v4()).await;
            assert_eq!(status, StatusCode::ACCEPTED, "task {task}: {body}");
            let op = lifecycle_done(&app, &body["data"], "tasks.wake").await;
            assert_eq!(
                op.status,
                orbit_extension::OperationStatus::Succeeded,
                "{op:?}"
            );
        }
        node.fails.store(true, std::sync::atomic::Ordering::SeqCst);
        let (status, body) = wake_http(&s, &failing, uuid::Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert_eq!(
            op.status,
            orbit_extension::OperationStatus::Failed,
            "{op:?}"
        );

        assert_eq!(
            workflow_records().await,
            before,
            "no wake moved a task or its workflow"
        );
        for (task, expected) in tasks.into_iter().zip(&shown) {
            assert_eq!(&flags(&show(&s, task).await), expected, "task {task}");
        }
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::rpc::kind::TASK_TURN)),
            0,
            "no turn was sent"
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::CONN_SESSION_ISSUE)),
            0,
            "no Conn session was opened"
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            3,
            "only the asleep task instances were woken"
        );
    })
    .await;
}

/// The number of rows `sql` counts.
async fn wake_count(sql: &'static str) -> i64 {
    db::sql(sql)
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

/// Replaces `task`'s task instance `old` by a new one that agrees with the binding in every fact: the same name, node and
/// Project, restricted, not production, active and asleep. The binding names the new ID. `old` stays, under another name.
/// Answers the new ID, which an AUTOINCREMENT key never gave before.
async fn wake_replace(project: i64, task: &Value, old: i64) -> i64 {
    let name = format!("task-{task}-wake");
    wake_sql(
        "UPDATE instances SET name = ?2 WHERE id = ?1",
        old,
        &format!("retired-{old}"),
    )
    .await;
    let now = chrono::Utc::now();
    let new = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: WAKE_NODE.into(),
            worker_node: None,
            name: name.clone(),
            branch: Some(name),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::new(),
        },
        now,
    )
    .await
    .unwrap();
    db::instances::set_status(new.id, "active", now)
        .await
        .unwrap();
    db::instances::restrict_guest(new.id, db::instances::RestrictedGuestOwner::Task)
        .await
        .unwrap();
    wake_sql(
        "UPDATE instances SET power = ?2 WHERE id = ?1",
        new.id,
        "asleep",
    )
    .await;
    db::sql("UPDATE task_instances SET instance_id = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(task.as_i64().unwrap())
        .bind(new.id)
        .statement()
        .await
        .unwrap();
    assert_ne!(new.id, old);
    new.id
}

/// `task`'s binding records no Instance ID, so a read shows `state` (an unbound copy found by name or none) with no
/// `instance_id`, power, setup and Conn Server `unknown` and no `wake`; `task:wake` naming `copy` or any other ID is refused
/// `tasks.instance_unavailable` over HTTP and MCP.
async fn wake_unbound_is_inert(s: &TestState, task: &Value, copy: i64, state: &str) {
    let shown = wake_read(s, task).await;
    assert_eq!(
        wake_offer(&shown),
        (state.to_owned(), false),
        "task {task}: {}",
        shown["hub"]
    );
    assert!(shown["instance_id"].is_null(), "task {task}: {shown}");
    assert!(
        shown["hub"]["instance_id"].is_null(),
        "task {task}: {}",
        shown["hub"]
    );
    for key in ["power", "setup", "conn_server"] {
        assert_eq!(
            shown["hub"][key], "unknown",
            "task {task}: {}",
            shown["hub"]
        );
    }
    for instance in [json!(copy), json!(1)] {
        wake_refused_as(
            s,
            task,
            &instance,
            StatusCode::CONFLICT,
            "tasks.instance_unavailable",
        )
        .await;
    }
}

/// The status of Operation `id` once it is neither queued nor running. Panics after `max_wait`.
async fn settled_within(id: uuid::Uuid, max_wait: std::time::Duration) -> db::Status {
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        let op = db::get_operation(id).await.unwrap().unwrap();
        if !matches!(op.status, db::Status::Queued | db::Status::Running) {
            return op.status;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Operation {id} ({}) did not settle within {max_wait:?}",
            op.kind
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// The 2026-12-19 deadlock: a fleet `node.converge` (`*`) holds every Linux node while a task's `tasks.wake` waits for
/// its `instance.wake`, queued behind the converge. The Tasks post-converge hook retries the deferred wakes, which admit
/// that task a second time. The hook detaches that retry, and the second admission never waits behind the running wake,
/// so the converge ends and releases its node locks at once; then the queued `instance.wake` runs and the one
/// `tasks.wake` succeeds, never doubled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fleet_node_converge_finishes_while_a_task_wake_waits_behind_it() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project, placing) = wake_placing_hub(&app).await;
        let task = todo_task(&s, project).await;
        wake_bind_on(
            placing,
            project,
            &task,
            "waiting_for_review",
            "active",
            "asleep",
        )
        .await;
        admission_signals_settled(&app).await;
        let agent = std::sync::Arc::clone(s.bus.agent().unwrap());

        // A fleet converge holds every node while its order runs.
        agent.hold_kind(orbit_proto::action::NODE_CONVERGE);
        let (status, converge) = call(
            &s,
            Method::POST,
            "/api/v1/nodes/converge",
            Some(json!({"nodes": [placing]})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{converge}");
        assert_eq!(converge["data"]["node"], "*", "{converge}");
        assert_eq!(converge["data"]["status"], "running", "{converge}");
        let converge: uuid::Uuid = converge["data"]["id"].as_str().unwrap().parse().unwrap();
        agent.wait_for_held_receipt().await;

        // The task's wake starts; its `instance.wake` queues behind the converge. A step waits for the wake, so the
        // converge's hook retries it as a deferred wake.
        let (status, woken) = wake_http(&s, &task, uuid::Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{woken}");
        wake_sql(
            "UPDATE task_instances SET wake_requested_at = ?2 WHERE task_id = ?1",
            task.as_i64().unwrap(),
            "2026-12-19T04:18:26Z",
        )
        .await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while db::sql(
            "SELECT COUNT(*) FROM operations WHERE kind = 'instance.wake' AND status = 'queued'",
        )
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
            != Some(1)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the instance.wake never queued behind the converge"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            0
        );

        // The converge ends promptly once its order returns, and frees the node for the queued wake.
        agent.hold(false);
        s.bus.release_held();
        assert_eq!(
            settled_within(converge, std::time::Duration::from_secs(10)).await,
            db::Status::Succeeded
        );
        let op = lifecycle_done(&app, &woken["data"], "tasks.wake").await;
        assert_eq!(
            op.status,
            orbit_extension::OperationStatus::Succeeded,
            "{op:?}"
        );
        // The Tasks hook's detached deferred-wake retry ended too, and found nothing left to wake.
        admission_signals_settled(&app).await;
        crate::extensions::settle_background().await;
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            1
        );
        assert_eq!(
            operations_of("tasks.wake").await,
            1,
            "the wake is not doubled"
        );
        assert_eq!(operations_of("instance.wake").await, 1);
    })
    .await;
}

/// A real `task:start` binds the Instance only after its clone succeeded, but the restricted copy exists under the
/// reserved name from the start. While the clone is held in `creating`, every read (HTTP, MCP, list) says `creating`
/// with no `instance_id`, `unknown` power, setup and Conn Server and no `wake`, and sends nothing to the node; `task:wake`
/// naming that copy or any other ID is refused 409 and records nothing. A sibling task never reaches the copy, with the
/// copy's ID either. Once the clone failed, the read says `failed` and still grants nothing, and so do `active` (not yet
/// bound) and `destroying` (`removing`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_never_reaches_a_task_instance_that_is_still_being_created() {
    let node = std::sync::Arc::new(WakeNode::default());
    node.create_fails
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project, _) = wake_placing_hub(&app).await;
        let task = todo_task(&s, project).await;
        let sibling = todo_task(&s, project).await;
        // A sibling with a name reserved and no copy: its own copy is not the one being created.
        let sibling_name = format!("task-{sibling}-sibling");
        wake_sql(
            "INSERT INTO task_instances (task_id, name) VALUES (?1, ?2)",
            sibling.as_i64().unwrap(),
            &sibling_name,
        )
        .await;
        let agent = std::sync::Arc::clone(s.bus.agent().unwrap());
        agent.hold_kind(orbit_proto::action::INSTANCE_CREATE);
        let (status, started) = call(&s, Method::POST, &format!("{T}/{task}/start"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        agent.wait_for_held_receipt().await;

        // The copy exists and is being created; the binding records no Instance.
        let name = reserved(&task).await.unwrap();
        let copy = db::instances::by_name(project, &name)
            .await
            .unwrap()
            .expect("the restricted copy exists under the reserved name");
        assert_eq!(copy.status, db::instances::status::CREATING);
        assert!(show(&s, &task).await["instance_id"].is_null());
        let sent = agent_orders(&node, None);
        let operations = wake_count("SELECT COUNT(*) FROM operations").await;

        for round in 0..3 {
            for (read, state) in [(&task, "creating"), (&sibling, "unassigned")] {
                let shown = wake_read(&s, read).await;
                assert_eq!(
                    wake_offer(&shown),
                    (state.to_owned(), false),
                    "round {round}, task {read}: {}",
                    shown["hub"]
                );
                assert!(
                    shown["hub"]["instance_id"].is_null(),
                    "round {round}, task {read}: {}",
                    shown["hub"]
                );
                for key in ["power", "setup", "conn_server"] {
                    assert_eq!(
                        shown["hub"][key], "unknown",
                        "round {round}, task {read}: {}",
                        shown["hub"]
                    );
                }
            }
        }
        // The start holds the task: a wake is refused whatever it names, over HTTP and MCP alike, and starts nothing.
        for instance in [json!(copy.id), json!(1)] {
            let request = uuid::Uuid::new_v4();
            let (status, body) = wake_http_as(&s, &task, request, &instance).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert!(
                matches!(code(&body), "extension.busy" | "tasks.instance_unavailable"),
                "{body}"
            );
            assert!(body.get("data").is_none(), "{body}");
            let (refused, error) = wake_tool_as(&s, &task, request, &instance).await;
            assert!(error, "{refused}");
            assert_eq!(
                (&refused["status"], &refused["error"]["code"]),
                (&json!(409), &json!(code(&body)))
            );
        }
        // A sibling that holds no lock is refused as unavailable, with the copy's ID too.
        wake_refused_as(
            &s,
            &sibling,
            &json!(copy.id),
            StatusCode::CONFLICT,
            "tasks.instance_unavailable",
        )
        .await;
        assert_eq!(
            agent_orders(&node, None),
            sent,
            "reads and refusals sent nothing to the node"
        );
        assert_eq!(
            wake_count("SELECT COUNT(*) FROM operations").await,
            operations
        );
        assert_eq!(operations_of("tasks.wake").await, 0);
        assert_eq!(operations_of("instance.wake").await, 0);
        assert_eq!(
            wake_count("SELECT COUNT(*) FROM task_wake_requests").await,
            0
        );

        // The clone fails: the copy is `failed`, the task is not bound, and nothing grants a wake.
        agent.hold(false);
        s.bus.release_held();
        let done = lifecycle_done(&app, &started["data"], "tasks.provision").await;
        assert_eq!(
            done.status,
            orbit_extension::OperationStatus::Failed,
            "{done:?}"
        );
        task_settled(&app, &task).await;
        let copy = db::instances::by_name(project, &name)
            .await
            .unwrap()
            .expect("a failed copy stays under the reserved name");
        assert_eq!(copy.status, db::instances::status::FAILED);
        assert!(show(&s, &task).await["instance_id"].is_null());
        wake_unbound_is_inert(&s, &task, copy.id, "failed").await;
        wake_unbound_is_inert(&s, &sibling, copy.id, "unassigned").await;

        let now = chrono::Utc::now();
        db::instances::set_status(copy.id, db::instances::status::ACTIVE, now)
            .await
            .unwrap();
        db::instances::set_power(copy.id, db::instances::power::ASLEEP, now)
            .await
            .unwrap();
        wake_unbound_is_inert(&s, &task, copy.id, "creating").await;
        db::instances::set_status(copy.id, db::instances::status::DESTROYING, now)
            .await
            .unwrap();
        wake_unbound_is_inert(&s, &task, copy.id, "removing").await;
        wake_unbound_is_inert(&s, &sibling, copy.id, "unassigned").await;

        assert_eq!(operations_of("tasks.wake").await, 0);
        assert_eq!(operations_of("instance.wake").await, 0);
        assert_eq!(
            wake_count("SELECT COUNT(*) FROM task_wake_requests").await,
            0
        );
        for kind in [
            orbit_proto::action::INSTANCE_WAKE,
            orbit_proto::action::CONN_SESSION_ISSUE,
        ] {
            assert_eq!(agent_orders(&node, Some(kind)), 0, "{kind}");
        }
    })
    .await;
}

/// A binding with no Instance ID and a copy already made under its name, as a start leaves them before it records the
/// Instance (or after a restart cut it off), reads `creating` (also `active`, not yet bound), `failed` or `removing`
/// by the copy's status, for a started task in any status that has not ended; a copy that does not match the binding
/// (not restricted, production, another node than the binding's host) or a task that ended is never a task instance.
/// None of them names an Instance or grants `wake`: `task:wake` is refused `tasks.instance_unavailable` with no start
/// holding the task, and nothing is recorded or sent to the node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_reads_an_unbound_copy_by_name_and_grants_nothing() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let mut expected = Vec::new();
        for (task_status, instance_status, power, state) in [
            ("todo", "creating", "awake", "creating"),
            ("todo", "active", "asleep", "creating"),
            ("todo", "active", "awake", "creating"),
            ("todo", "failed", "awake", "failed"),
            ("todo", "destroying", "awake", "removing"),
            ("running", "active", "asleep", "creating"),
            ("running", "failed", "awake", "failed"),
            ("cancelled", "creating", "awake", "unknown"),
        ] {
            let (task, copy) =
                wake_fixture(&s, project, task_status, instance_status, power).await;
            wake_exec(
                "UPDATE task_instances SET instance_id = NULL, start_requested_at = '2026-12-17T00:00:00Z' WHERE task_id = ?1",
                task.as_i64().unwrap(),
            )
            .await;
            expected.push((task, copy, state));
        }
        // A copy that is not the binding's: another kind, unrestricted, or on another node than the host.
        let (production, production_copy) =
            wake_fixture(&s, project, "todo", "active", "asleep").await;
        wake_exec(
            "UPDATE instances SET kind = 'production' WHERE id = ?1",
            production_copy,
        )
        .await;
        let (unrestricted, unrestricted_copy) =
            wake_fixture(&s, project, "todo", "active", "asleep").await;
        wake_exec(
            "DELETE FROM instance_restricted_guests WHERE instance_id = ?1",
            unrestricted_copy,
        )
        .await;
        let (elsewhere, elsewhere_copy) =
            wake_fixture(&s, project, "todo", "active", "asleep").await;
        wake_sql(
            "UPDATE task_instances SET host = ?2 WHERE task_id = ?1",
            elsewhere.as_i64().unwrap(),
            "elsewhere",
        )
        .await;
        for (task, copy) in [
            (&production, production_copy),
            (&unrestricted, unrestricted_copy),
            (&elsewhere, elsewhere_copy),
        ] {
            wake_exec(
                "UPDATE task_instances SET instance_id = NULL, start_requested_at = '2026-12-17T00:00:00Z' WHERE task_id = ?1",
                task.as_i64().unwrap(),
            )
            .await;
            let shown = wake_read(&s, task).await;
            let (state, offered) = wake_offer(&shown);
            assert!(
                matches!(state.as_str(), "unassigned" | "unknown") && !offered,
                "task {task}: {}",
                shown["hub"]
            );
            assert!(shown["hub"]["instance_id"].is_null(), "{}", shown["hub"]);
            for instance in [json!(copy), json!(1)] {
                wake_refused_as(
                    &s,
                    task,
                    &instance,
                    StatusCode::CONFLICT,
                    "tasks.instance_unavailable",
                )
                .await;
            }
        }

        let records = task_records().await;
        let operations = wake_count("SELECT COUNT(*) FROM operations").await;
        for (task, copy, state) in &expected {
            wake_unbound_is_inert(&s, task, *copy, state).await;
        }
        assert_eq!(task_records().await, records, "reads and refusals changed nothing");
        assert_eq!(
            wake_count("SELECT COUNT(*) FROM operations").await,
            operations
        );
        assert_eq!(wake_count("SELECT COUNT(*) FROM task_wake_requests").await, 0);
        assert_eq!(operations_of("tasks.wake").await, 0);
        assert_eq!(agent_orders(&node, None), 0);
    })
    .await;
}

/// A replacement that agrees with the binding in every fact (same name, node, Project, restricted, not production) but
/// has a new Instance ID is another task instance: a wake naming the old ID from a stale read is refused 409
/// `tasks.instance_unavailable` over HTTP and MCP, records nothing and sends no node wake; the read names the new ID
/// and a wake naming it succeeds, waking the new Instance only. A request_id is scoped to its task and Instance: the same
/// request_id replays its Operation for the same pair and is `tasks.idempotency_conflict` for another task or another
/// Instance, which consumes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_refuses_a_replaced_task_instance_and_scopes_replays_to_task_and_instance() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let (task, old) = wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        let (other, other_instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        let stale = wake_read(&s, &task).await;
        assert_eq!(wake_offer(&stale), ("asleep".to_owned(), true));
        assert_eq!(stale["hub"]["instance_id"], json!(old));

        let new = wake_replace(project, &task, old).await;
        let shown = wake_read(&s, &task).await;
        assert_eq!(
            wake_offer(&shown),
            ("asleep".to_owned(), true),
            "{}",
            shown["hub"]
        );
        assert_eq!(shown["hub"]["instance_id"], json!(new));
        assert_eq!(shown["instance_id"], json!(new));

        // The stale ID is refused, with nothing recorded or sent.
        let records = task_records().await;
        let operations = wake_count("SELECT COUNT(*) FROM operations").await;
        wake_refused_as(
            &s,
            &task,
            &json!(old),
            StatusCode::CONFLICT,
            "tasks.instance_unavailable",
        )
        .await;
        assert_eq!(task_records().await, records, "the refusal changed nothing");
        assert_eq!(
            wake_count("SELECT COUNT(*) FROM operations").await,
            operations
        );
        assert_eq!(
            wake_count("SELECT COUNT(*) FROM task_wake_requests").await,
            0
        );
        assert_eq!(agent_orders(&node, None), 0);

        // The ID the read names wakes the new Instance, and only it.
        let r1 = uuid::Uuid::new_v4();
        let (status, body) = wake_http_as(&s, &task, r1, &json!(new)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert_eq!(
            op.status,
            orbit_extension::OperationStatus::Succeeded,
            "{op:?}"
        );
        assert_eq!(
            wake_result(&db::get_operation(op.id).await.unwrap().unwrap()),
            json!({"task_id": task, "instance_id": new, "outcome": "woken"})
        );
        let woken: Vec<_> = s
            .bus
            .agent()
            .unwrap()
            .runs()
            .into_iter()
            .filter(|run| run.kind == orbit_proto::action::INSTANCE_WAKE)
            .collect();
        assert_eq!(woken.len(), 1);
        assert_eq!(woken[0].params["instance_id"], json!(new));

        // The same request_id replays for the same task and Instance, over either transport.
        for mcp in [false, true] {
            assert_eq!(
                wake_via_as(&s, &task, r1, &json!(new), mcp).await,
                (StatusCode::ACCEPTED.as_u16(), json!(op.id)),
                "mcp {mcp}"
            );
        }
        // Another Instance (the retired one, or one that never existed) or another task is a conflict that consumes nothing.
        for mcp in [false, true] {
            for (task, instance) in [
                (&task, json!(old)),
                (&task, json!(new + 1000)),
                (&other, json!(other_instance)),
            ] {
                assert_eq!(
                    wake_via_as(&s, task, r1, &instance, mcp).await,
                    (
                        StatusCode::CONFLICT.as_u16(),
                        json!("tasks.idempotency_conflict")
                    ),
                    "task {task}, instance {instance}, mcp {mcp}"
                );
            }
        }
        assert_eq!(operations_of("tasks.wake").await, 1);
        assert_eq!(operations_of("instance.wake").await, 1);
        assert_eq!(
            wake_count("SELECT COUNT(*) FROM task_wake_requests").await,
            1
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            1
        );
        // The conflicts consumed nothing: the other task wakes with a request_id of its own.
        let (status, body) = wake_http(&s, &other, uuid::Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let woken = lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert_eq!(woken.status, orbit_extension::OperationStatus::Succeeded);
        assert_eq!(operations_of("tasks.wake").await, 2);
    })
    .await;
}

/// `instance_id` is required and must be an integer of at least 1, over HTTP and MCP alike: a body without it, with null,
/// 0, a negative number, a string, a fraction or a boolean is refused 422 `validation_failed` and records nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_requires_a_positive_integer_instance_id() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let (task, instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        let records = task_records().await;
        let operations = wake_count("SELECT COUNT(*) FROM operations").await;
        for (label, value) in [
            ("missing", None),
            ("null", Some(Value::Null)),
            ("zero", Some(json!(0))),
            ("negative", Some(json!(-3))),
            ("string", Some(json!(instance.to_string()))),
            ("fraction", Some(json!(1.5))),
            ("boolean", Some(json!(true))),
        ] {
            let mut body = json!({"request_id": uuid::Uuid::new_v4()});
            if let Some(value) = value {
                body["instance_id"] = value;
            }
            let (status, refused) = call(
                &s,
                Method::POST,
                &format!("{T}/{task}/wake"),
                Some(body.clone()),
            )
            .await;
            assert_eq!(
                (status, code(&refused)),
                (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"),
                "{label}: {refused}"
            );
            assert!(refused.get("data").is_none(), "{label}: {refused}");
            let mut arguments = body;
            arguments["task"] = task.clone();
            let (refused, error) = tool(&s, "task-wake", arguments).await;
            assert!(error, "{label}: {refused}");
            assert_eq!(refused["status"], 422, "{label}: {refused}");
        }
        assert_eq!(task_records().await, records, "refusals changed nothing");
        assert_eq!(
            wake_count("SELECT COUNT(*) FROM operations").await,
            operations
        );
        assert_eq!(
            wake_count("SELECT COUNT(*) FROM task_wake_requests").await,
            0
        );
        assert_eq!(agent_orders(&node, None), 0);

        // An integer of at least 1 is accepted.
        let (status, body) = wake_http_as(&s, &task, uuid::Uuid::new_v4(), &json!(instance)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        lifecycle_done(&app, &body["data"], "tasks.wake").await;
    })
    .await;
}

/// One `task:wake` over HTTP with an `Idempotency-Key`: the status and the body.
async fn wake_keyed(
    s: &TestState,
    task: &Value,
    key: &str,
    request: uuid::Uuid,
    instance: i64,
) -> (StatusCode, Value) {
    let response = s
        .app
        .request(Method::POST, format!("{T}/{task}/wake"))
        .with_ip(crate::api::tests::SERVING_IP)
        .header("Idempotency-Key", key)
        .json(json!({"request_id": request, "instance_id": instance}))
        .await;
    let status = response.status();
    (status, serde_json::from_str(&response.text()).unwrap())
}

/// A request cut off where its wake is bound to it (the database refuses the request row, as a failed write does)
/// fails with `500 internal` and leaves nothing: the Operation, an HTTP request's `Idempotency-Key` receipt, the request
/// row and the task's running wake are written in one transaction that rolls back whole, and nothing reaches the node.
/// This holds for the wake of a sleeping task instance (dispatched) and for the answer that one is already awake
/// (settled), over HTTP with a real `Idempotency-Key` and over MCP. Once the fault is gone, the identical request (the
/// same key, request_id, task and instance) starts exactly one Operation with at most one node wake, and every repeat on
/// either transport replays it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_interrupted_at_the_admit_boundary_wakes_nothing_and_a_retry_starts_once() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        for (power, outcome, wakes) in [("asleep", "woken", 1), ("awake", "already_awake", 0)] {
            for mcp in [false, true] {
                let (task, instance) =
                    wake_fixture(&s, project, "waiting_for_review", "active", power).await;
                let request = uuid::Uuid::new_v4();
                let key = format!("wake-{request}");
                let wake_orders = agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE));
                let operations = operations_of("tasks.wake").await;
                let all_operations = wake_count("SELECT COUNT(*) FROM operations").await;
                let receipts = wake_count("SELECT COUNT(*) FROM operation_idempotency_keys").await;
                let requests = wake_count("SELECT COUNT(*) FROM task_wake_requests").await;
                db::sql("CREATE TRIGGER t202_fail BEFORE INSERT ON task_wake_requests BEGIN SELECT RAISE(ABORT, 'interrupted'); END")
                    .unwrap()
                    .statement()
                    .await
                    .unwrap();

                let send = async |mcp: bool| -> (u16, Value) {
                    if mcp {
                        wake_via_as(&s, &task, request, &json!(instance), true).await
                    } else {
                        let (status, body) = wake_keyed(&s, &task, &key, request, instance).await;
                        if status == StatusCode::ACCEPTED {
                            (status.as_u16(), body["data"]["id"].clone())
                        } else {
                            (status.as_u16(), json!(code(&body)))
                        }
                    }
                };
                assert_eq!(
                    send(mcp).await,
                    (StatusCode::INTERNAL_SERVER_ERROR.as_u16(), json!("internal")),
                    "{power} mcp {mcp}"
                );
                // Nothing of the request is left: no Operation, receipt, request row or running wake, nothing sent.
                assert_eq!(operations_of("tasks.wake").await, operations);
                assert_eq!(wake_count("SELECT COUNT(*) FROM operations").await, all_operations);
                assert_eq!(
                    wake_count("SELECT COUNT(*) FROM operation_idempotency_keys").await,
                    receipts,
                    "no Idempotency-Key receipt"
                );
                assert_eq!(wake_count("SELECT COUNT(*) FROM task_wake_requests").await, requests);
                assert_eq!(
                    db::sql(
                        "SELECT COUNT(*) FROM task_instances WHERE task_id = ?1 AND wake_operation_id IS NOT NULL"
                    )
                    .unwrap()
                    .bind(task.as_i64().unwrap())
                    .scalar::<i64>()
                    .await
                    .unwrap(),
                    Some(0),
                    "no running wake is mapped"
                );
                assert_eq!(
                    agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
                    wake_orders,
                    "nothing was sent to the node"
                );

                // The fault is gone: the identical request starts one Operation.
                db::sql("DROP TRIGGER t202_fail")
                    .unwrap()
                    .statement()
                    .await
                    .unwrap();
                let (status, id) = send(mcp).await;
                assert_eq!(status, StatusCode::ACCEPTED.as_u16(), "{id}");
                let op = lifecycle_done(&app, &json!({"kind": "tasks.wake", "id": id}), "tasks.wake").await;
                assert_eq!(op.status, orbit_extension::OperationStatus::Succeeded, "{op:?}");
                assert_eq!(
                    wake_result(&db::get_operation(op.id).await.unwrap().unwrap())["outcome"],
                    outcome
                );
                assert_eq!(operations_of("tasks.wake").await, operations + 1);
                assert_eq!(
                    agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
                    wake_orders + wakes
                );
                assert_eq!(wake_count("SELECT COUNT(*) FROM task_wake_requests").await, requests + 1);
                assert_eq!(
                    wake_count("SELECT COUNT(*) FROM operation_idempotency_keys").await,
                    receipts + i64::from(!mcp),
                    "the key's receipt names the one Operation"
                );
                // Every repeat replays it: the keyed HTTP request, MCP, and HTTP without a key.
                for _ in 0..2 {
                    for repeat in [false, true] {
                        assert_eq!(send(repeat).await, (StatusCode::ACCEPTED.as_u16(), id.clone()));
                    }
                    assert_eq!(
                        wake_via_as(&s, &task, request, &json!(instance), false).await,
                        (StatusCode::ACCEPTED.as_u16(), id.clone())
                    );
                }
                assert_eq!(operations_of("tasks.wake").await, operations + 1);
                assert_eq!(
                    agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
                    wake_orders + wakes,
                    "exactly one dispatch"
                );
            }
        }
    })
    .await;
}

/// A wake that was accepted and mapped, then cut off by a Hub restart while its node wake was still running, ends
/// `failed`: the same request_id replays that Operation (202, the same ID, `failed`) over HTTP and MCP, however often, and
/// sends no second node wake; a new request_id on the still sleeping task instance starts a fresh wake.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_replays_a_cut_off_wake_after_a_restart_and_a_new_request_starts_a_fresh_one() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let (task, instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        let agent = std::sync::Arc::clone(s.bus.agent().unwrap());
        agent.hold_kind(orbit_proto::action::INSTANCE_WAKE);
        let r1 = uuid::Uuid::new_v4();
        let (status, first) = wake_http(&s, &task, r1).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{first}");
        agent.wait_for_held_receipt().await;
        let running: uuid::Uuid = first["data"]["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(
            db::get_operation(running).await.unwrap().unwrap().status,
            db::Status::Running
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            1
        );

        // The Hub restarts while the node wake runs: the wake is cut off and ends failed.
        crate::operations::resume(&s).await.unwrap();
        crate::extensions::reconcile_runtime("tasks").await;
        assert_eq!(
            db::get_operation(running).await.unwrap().unwrap().status,
            db::Status::Failed
        );
        for _ in 0..2 {
            for mcp in [false, true] {
                assert_eq!(
                    wake_via_as(&s, &task, r1, &json!(instance), mcp).await,
                    (StatusCode::ACCEPTED.as_u16(), json!(running)),
                    "mcp {mcp}"
                );
            }
        }
        let (status, again) = wake_http_as(&s, &task, r1, &json!(instance)).await;
        assert_eq!(
            (status, &again["data"]["id"], &again["data"]["status"]),
            (StatusCode::ACCEPTED, &json!(running), &json!("failed")),
            "{again}"
        );
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            1,
            "a replay sends no second node wake"
        );
        assert_eq!(operations_of("tasks.wake").await, 1);
        assert_eq!(
            wake_offer(&wake_read(&s, &task).await),
            ("asleep".to_owned(), true),
            "a cut off wake is not waking"
        );

        // A new request_id starts a fresh wake, which the node serves now.
        agent.hold(false);
        let r2 = uuid::Uuid::new_v4();
        let (status, body) = wake_http_as(&s, &task, r2, &json!(instance)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_ne!(body["data"]["id"], json!(running));
        let fresh = lifecycle_done(&app, &body["data"], "tasks.wake").await;
        assert_eq!(
            fresh.status,
            orbit_extension::OperationStatus::Succeeded,
            "{fresh:?}"
        );
        assert_eq!(operations_of("tasks.wake").await, 2);
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            2
        );
        assert_eq!(
            wake_via_as(&s, &task, r1, &json!(instance), true).await,
            (StatusCode::ACCEPTED.as_u16(), json!(running)),
            "the first request_id still replays the failed wake"
        );
        assert_eq!(
            wake_offer(&wake_read(&s, &task).await),
            ("awake".to_owned(), false)
        );
    })
    .await;
}

/// A keyed `task:wake` whose database connection dropped before it, and whose answer never reached the caller, wakes the
/// node once: each repeat, on a new connection too, answers the one Operation and sends nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_does_not_repeat_effect() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let (task, instance) =
            wake_fixture(&s, project, "waiting_for_review", "active", "asleep").await;
        let request = uuid::Uuid::new_v4();
        let mut answered = Vec::new();
        for _ in 0..3 {
            laravel::db::default_connection().unwrap().disconnect();
            let (status, body) = wake_keyed(&s, &task, "lost-answer", request, instance).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let op = lifecycle_done(&app, &body["data"], "tasks.wake").await;
            assert_eq!(op.status, orbit_extension::OperationStatus::Succeeded);
            answered.push(op.id);
        }
        assert!(answered.iter().all(|id| *id == answered[0]), "{answered:?}");
        assert_eq!(operations_of("tasks.wake").await, 1);
        assert_eq!(operations_of("instance.wake").await, 1);
        for count in [
            "SELECT COUNT(*) FROM task_wake_requests",
            "SELECT COUNT(*) FROM operation_idempotency_keys",
        ] {
            assert_eq!(wake_count(count).await, 1, "{count}");
        }
        assert_eq!(
            agent_orders(&node, Some(orbit_proto::action::INSTANCE_WAKE)),
            1,
            "exactly one node wake"
        );
    })
    .await;
}

#[path = "tasks_conn_relay_tests.rs"]
mod conn_relay;

#[path = "tasks_publish_tests.rs"]
mod tasks_publish_tests;

#[path = "tasks_runner_tests.rs"]
mod runner;

#[path = "tasks_project_conversion_tests.rs"]
mod project_conversion;

#[path = "tasks_vm_queue_tests.rs"]
mod vm_queue;

#[path = "tasks_linux_placement_tests.rs"]
mod linux_placement;
#[path = "tasks_schedule_tests.rs"]
mod schedules;

#[path = "tasks_workflow_run_tests.rs"]
mod workflow_runs;

#[path = "tasks_page_tests.rs"]
mod page;

#[path = "tasks_pull_request_list_tests.rs"]
mod pull_request_list;

#[path = "tasks_interactive_tests.rs"]
mod interactive;

#[path = "tasks_step_tests.rs"]
mod step;

#[path = "tasks_owner_delivery_tests.rs"]
mod owner_delivery;

#[path = "tasks_request_changes_tests.rs"]
mod tasks_request_changes_tests;

#[path = "tasks_dependencies_tests.rs"]
mod dependencies;
#[path = "tasks_model_set_tests.rs"]
mod model_set;
#[path = "tasks_merged_tests.rs"]
mod tasks_merged_tests;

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
            provider_clis: None,
            apt_auto_upgrades_disabled: None,
            fleet_root_ca_sha256: None,
            reboot_required: false,
            kernel: None,
            time: None,
            dns: None,
            wireguard_peer: None,
            wireguard: None,
            broker: None,
            dns_resolution: None,
            instance_power: Default::default(),
            remote_control: None,
            vm_observations: Default::default(),
            devices: None,
            device_settings: None,
            remote_control_terminal: None,
            remote_control_terminal_digest: None,
            vm_templates: Vec::new(),
            database_sizes: None,
            running_vm_templates: Vec::new(),
            vm_template_clis: None,
            lan_addresses: Vec::new(),
            agent: None,
            boot_id: None,
            seq: 0,
            extra_capabilities: Vec::new(),
            apple_signing_team_id: None,
            apple_signing_targets: Vec::new(),
            app_install_targets: Vec::new(),
            ios_delivery_targets: Default::default(),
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
            development_mail: None,
            conn_server: None,
            conn_server_observation: None,
            bridge_address: None,
            apt_repositories: Default::default(),
            firewall: None,
            tool_updates: Default::default(),
            tool_updates_checked_at: None,
            packages: Default::default(),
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
/// without a second create order, a second clone call or `start_failed`.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_interrupted_start_replays_after_default_promotion() {
    use orbit_extension::{OperationStatus, RestrictedClone};
    use orbit_proto::{action, instance::AgentHomeFile, rpc};
    use std::sync::Arc;

    let live = crate::nats_auth::tests::Live::start(&[]).await;
    const NODE: &str = "tasks-promoted";
    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    let nats = live.hub.clone();
    let app = crate::app::testing_mcp_with(move |state| {
        state.nats = nats.clone();
        let agent = crate::bus::fake::Agent::new(|kind, params| {
            let id = params["instance_id"].as_i64().unwrap_or_default();
            Ok(match kind {
                rpc::kind::TASK_RECEIPT => crate::api::tests::receipt_answer(params),
                rpc::kind::TASK_REVIEW_READY => json!(true),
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
        // The test's agent knows itself by its node's name, as one from before the identities does.
        db::node_wire::test_legacy(NODE, None).await;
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
                elsewhere: None,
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
        let clones = || crate::extension_host::clone_calls::of(&name);
        assert_eq!(clones(), 1, "the cut-off start's own clone");

        let (status, body) = promote_instance(&s, staged).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        admission_signals_settled(&app).await;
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
        assert_eq!(
            clones(),
            1,
            "the resumed start found its active copy by name and asked core for no second clone"
        );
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
            "INSERT INTO tasks (id, project_id, number, title, brief, status, created_at, updated_at)
             VALUES (?1, ?1, 1, 'ids', '', 'backlog', ?2, ?2)",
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

/// Reads never pull agent metrics or open a Conn session. An awake running task and its running subtask have agents
/// with persisted Conn conversations on the task instance's live environment, and nothing was pulled before (a cold
/// start). Repeated detail, list and agent-list reads over HTTP and MCP, and the updates drained after them, send no
/// call or order to the node, no `task_metrics` and no Conn session, and answer the stored records unchanged. A workflow
/// checkpoint still pulls (see the live provisioning test).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_wake_reads_of_an_awake_task_with_conversations_never_pull_metrics_or_open_sessions() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let body = history_fixture(&s, project).await;
        let task = body["data"]["id"].clone();
        let subtask = body["data"]["subtasks"][0]["id"].clone();
        let instance = wake_bind(project, &task, "running", "active", "awake").await;
        let id = task.as_i64().unwrap();
        let now = chrono::Utc::now();
        db::conn::reserve(instance, WAKE_NODE, "127.0.0.1", (11000, 11001), now)
            .await
            .unwrap()
            .unwrap();
        db::conn::set_environment_id(instance, &format!("env-{instance}"), now)
            .await
            .unwrap();
        db::sql("UPDATE tasks SET status = 'running' WHERE id = ?1")
            .unwrap()
            .bind(subtask.as_i64().unwrap())
            .statement()
            .await
            .unwrap();
        for (scope, scope_kind, thread) in [
            (id, "per_task_group", "agent-group"),
            (subtask.as_i64().unwrap(), "per_subtask", "agent-sub"),
        ] {
            db::sql(
                "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state,
                    environment_id, conversation_id, created_at)
                 VALUES (?1, ?2, 'implementer', ?3, 'codex', 'gpt-6.2-sol', 'high', 'working', ?4, ?5,
                    '2026-01-01 00:00:00+00:00')",
            )
            .unwrap()
            .bind(id)
            .bind(scope)
            .bind(scope_kind)
            .bind(format!("env-{instance}"))
            .bind(thread)
            .statement()
            .await
            .unwrap();
        }
        wake_updates(&app).await;
        let records = task_records().await;
        let workflow = workflow_records().await;
        let (_, group_agents) = call(&s, Method::GET, &format!("{T}/{task}/agents"), None).await;
        let (_, sub_agents) = call(&s, Method::GET, &format!("{T}/{subtask}/agents"), None).await;
        assert_eq!(group_agents["data"].as_array().unwrap().len(), 2, "{group_agents}");
        // A subtask lists its own agent and the group's.
        assert_eq!(sub_agents["data"].as_array().unwrap().len(), 2, "{sub_agents}");
        assert_eq!(agent_orders(&node, None), 0, "{:?}", node.orders.lock().unwrap());

        for _ in 0..3 {
            for read in [&task, &subtask] {
                let shown = show(&s, read).await;
                let (tool_shown, error) = tool(&s, "task-show", json!({"task": read})).await;
                assert!(!error, "{tool_shown}");
                assert_eq!(tool_shown["data"], shown);
                let (status, agents) =
                    call(&s, Method::GET, &format!("{T}/{read}/agents"), None).await;
                assert_eq!(status, StatusCode::OK, "{agents}");
                let (tool_agents, error) = tool(&s, "task-agent-list", json!({"task": read})).await;
                assert!(!error, "{tool_agents}");
                assert_eq!(tool_agents, agents);
                let stored = if read == &task { &group_agents } else { &sub_agents };
                assert_eq!(&agents, stored, "a read answers the stored records");
            }
            assert_eq!(wake_read(&s, &task).await["hub"]["instance_state"], "awake");
            let (status, listed) = call(&s, Method::GET, &format!("{T}?limit=200"), None).await;
            assert_eq!(status, StatusCode::OK, "{listed}");
            let (_, error) = tool(&s, "task-list", json!({"limit": 200})).await;
            assert!(!error);
        }
        assert!(wake_updates(&app).await.is_empty(), "reads publish no update");

        assert_eq!(agent_orders(&node, None), 0, "{:?}", node.orders.lock().unwrap());
        assert_eq!(agent_orders(&node, Some(orbit_proto::rpc::kind::TASK_METRICS)), 0);
        assert_eq!(agent_orders(&node, Some(orbit_proto::action::CONN_SESSION_ISSUE)), 0);
        assert_eq!(operations_of("conn.session_hold").await, 0);
        assert_eq!(task_records().await, records);
        assert_eq!(workflow_records().await, workflow);
    })
    .await;
}

/// A completed task group whose instance is torn down answers its recorded evidence: the Hub's checks, the
/// delivery and review receipts (the implementer's reported checks apart from the Hub's), every finding, and each
/// agent's conversations with their usage summed once each. A subtask read keeps to the subtask's own records and its
/// own agents. Repeated reads over HTTP and MCP reach no node, pull no metrics, open no session and change nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_show_evidence_of_an_ended_task_is_read_from_its_records_only() {
    let node = std::sync::Arc::new(WakeNode::default());
    let app = wake_app(std::sync::Arc::clone(&node));
    app.scope(async || {
        let (s, project) = wake_hub(&app).await;
        let body = history_fixture(&s, project).await;
        let task = body["data"]["id"].clone();
        let subtask = body["data"]["subtasks"][0]["id"].clone();
        let (group, sub) = (task.as_i64().unwrap(), subtask.as_i64().unwrap());
        db::sql("UPDATE tasks SET status = 'completed' WHERE id = ?1 OR parent_id = ?1")
            .unwrap()
            .bind(group)
            .statement()
            .await
            .unwrap();
        let agent = async |scope: i64, kind: &str, role: &str, thread: &str| -> i64 {
            db::sql(
                "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state,
                    environment_id, conversation_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'codex', 'test-model', 'high', 'done', 'env-1', ?5,
                    '2026-01-01 00:00:00+00:00')
                 RETURNING id",
            )
            .unwrap()
            .bind(group)
            .bind(scope)
            .bind(role)
            .bind(kind)
            .bind(thread)
            .scalar::<i64>()
            .await
            .unwrap()
            .unwrap()
        };
        let implementer = agent(sub, "per_subtask", "implementer", "impl-2").await;
        let reviewer = agent(group, "per_task_group", "reviewer", "rev-1").await;
        for (agent, thread, usage) in [
            (implementer, "impl-1", Some(usage_sample("impl-1", 1, Some(1.0)))),
            (implementer, "impl-2", Some(usage_sample("impl-2", 2, Some(2.0)))),
            (reviewer, "rev-1", None),
        ] {
            db::sql(
                "INSERT INTO task_agent_conversations
                    (agent_id, environment_id, conversation_id, provider, model, effort, accepted_at, usage)
                 VALUES (?1, 'env-1', ?2, 'codex', 'test-model', 'high', '2026-01-01 00:00:00+00:00', ?3)",
            )
            .unwrap()
            .bind(agent)
            .bind(thread)
            .bind(usage.map(|usage| usage.to_string()))
            .statement()
            .await
            .unwrap();
        }
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let handoff = async |agent: i64, run: &str, kind: &str, receipt: Value| -> i64 {
            db::sql(
                "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '2026-01-01 00:00:00+00:00') RETURNING id",
            )
            .unwrap()
            .bind(group)
            .bind(sub)
            .bind(agent)
            .bind(run)
            .bind(kind)
            .bind(commit)
            .bind(receipt.to_string())
            .scalar::<i64>()
            .await
            .unwrap()
            .unwrap()
        };
        let delivery = handoff(implementer, "run-1", "delivery", json!({
            "candidate_commit": commit,
            "check_results": [{"command": "cargo test", "status": "passed"}],
            "objective_evidence":[{"id":"tests","evidence":"Verified tests"}],"verification_summary": "The targeted tests passed.",
        }))
        .await;
        let rejected = handoff(reviewer, "run-2", "review", json!({
            "verdict": "changes_requested", "commit": commit,
            "blocking_findings": [{"category": "regression", "description": "The total is wrong."}],
        }))
        .await;
        handoff(reviewer, "run-3", "review", json!({
            "objective_evidence":[{"id":"tests","evidence":"Verified tests"}],"verdict": "approved", "commit": commit, "blocking_findings": [],
            "title": "Fix checkout", "body": "Fixes the total.",
        }))
        .await;
        db::sql(
            "INSERT INTO task_checks (task_id, work_id, handoff_id, operation_id, kind, commit_sha, status, exit_code,
                safe_summary, created_at)
             VALUES (?1, ?2, ?3, NULL, 'verification', ?4, 'passed', 0, 'The candidate commit verified.',
                '2026-01-01 00:00:00+00:00')",
        )
        .unwrap()
        .bind(group)
        .bind(sub)
        .bind(delivery)
        .bind(commit)
        .statement()
        .await
        .unwrap();
        let records = task_records().await;
        let workflow = workflow_records().await;

        let shown = show(&s, &task).await;
        let evidence = &shown["evidence"];
        assert_eq!(
            evidence["checks"],
            json!([{
                "id": evidence["checks"][0]["id"], "subtask_id": sub, "handoff_id": delivery,
                "operation_id": null, "kind": "verification", "commit": commit, "status": "passed",
                "exit_code": 0, "summary": "The candidate commit verified.",
                "created_at": "2026-01-01 00:00:00+00:00", "failure": null, "report": null, "objective_results": [], "deliverables": [],
            }]),
            "{evidence}"
        );
        assert_eq!(
            evidence["deliveries"][0]["reported_checks"],
            json!([{"command": "cargo test", "status": "passed"}])
        );
        assert_eq!(evidence["deliveries"][0]["verification_summary"], "The targeted tests passed.");
        let verdicts: Vec<_> = evidence["reviews"].as_array().unwrap().iter().map(|r| r["verdict"].clone()).collect();
        assert_eq!(verdicts, [json!("changes_requested"), json!("approved")]);
        assert_eq!(
            evidence["findings"],
            json!([{
                "id": null, "resolution_condition": null, "repair_regression": null,
                "handoff_id": rejected, "subtask_id": sub, "commit": commit, "category": "regression",
                "description": "The total is wrong.", "created_at": "2026-01-01 00:00:00+00:00",
            }])
        );
        assert_eq!(evidence["conversations"].as_array().unwrap().len(), 3, "{evidence}");
        assert_eq!(evidence["usage"]["conversations"], 3);
        assert_eq!(evidence["usage"]["conversationsWithoutUsage"], 1);
        assert_eq!(evidence["usage"]["totals"]["inputTokens"], 3000);
        assert_eq!(evidence["usage"]["costUsd"], 3.0);
        assert_eq!(evidence["usage"]["costSource"], "provider_reported");

        // The subtask's own records, and only its own agent's conversations.
        let sub_shown = show(&s, &subtask).await;
        let sub_evidence = &sub_shown["evidence"];
        assert_eq!(sub_evidence["checks"], evidence["checks"]);
        assert_eq!(sub_evidence["findings"], evidence["findings"]);
        let threads: Vec<_> = sub_evidence["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["conn"]["thread_id"].clone())
            .collect();
        assert_eq!(threads, [json!("impl-1"), json!("impl-2")]);
        assert_eq!(sub_evidence["usage"]["totals"]["inputTokens"], 3000);
        let other = show(&s, &body["data"]["subtasks"][1]["id"]).await;
        assert_eq!(other["evidence"]["checks"], json!([]), "{other}");
        assert_eq!(other["evidence"]["usage"], Value::Null);

        let (_, agents) = call(&s, Method::GET, &format!("{T}/{task}/agents"), None).await;
        let listed = &agents["data"][0];
        assert_eq!(listed["conn"]["thread_id"], "impl-2", "current conn identity unchanged");
        assert_eq!(listed["conversations"].as_array().unwrap().len(), 2, "{listed}");
        assert_eq!(listed["usage_total"]["totals"]["inputTokens"], 3000);
        assert_eq!(agents["data"][1]["usage_total"], Value::Null);

        for _ in 0..3 {
            for read in [&task, &subtask] {
                let again = show(&s, read).await;
                let (tool_shown, error) = tool(&s, "task-show", json!({"task": read})).await;
                assert!(!error, "{tool_shown}");
                assert_eq!(tool_shown["data"], again);
                assert_eq!(&again, if read == &task { &shown } else { &sub_shown });
                let (tool_agents, error) = tool(&s, "task-agent-list", json!({"task": read})).await;
                assert!(!error, "{tool_agents}");
            }
        }
        assert!(wake_updates(&app).await.is_empty(), "reads publish no update");
        assert_eq!(agent_orders(&node, None), 0, "{:?}", node.orders.lock().unwrap());
        assert_eq!(operations_of("conn.session_hold").await, 0);
        assert_eq!(task_records().await, records);
        assert_eq!(workflow_records().await, workflow);
    })
    .await;
}

/// `task:annotator-batch:create` over HTTP, and never as an MCP tool: an external Annotator's batch creates the Project's
/// interactive annotator task in backlog with its start requested, replays its placement, and a late batch is held
/// without changing the brief; a missing Project, a thread on Entry 2 and an unreachable environment on Entry 1 are
/// refused with nothing recorded.
#[laravel::test(app = crate::app::testing_mcp)]
async fn tasks_annotator_batches_create_hold_and_replay_over_http_only(app: Application) {
    const B: &str = "/api/v1/tasks/annotator-batches";
    let (s, project) = ready(&app).await;
    let batch = |id: &str, text: &str| json!({"project_id": project, "batch_id": id, "entry": "annotator", "annotations": text, "brief":"Draft."});
    let tasks = async || -> i64 {
        db::sql("SELECT COUNT(*) FROM tasks")
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap()
            .unwrap()
    };

    let mut missing = batch("a", "Fix the footer.");
    missing["project_id"] = json!(999_999);
    let (status, body) = call(&s, Method::POST, B, Some(missing)).await;
    assert_eq!((status, code(&body)), (StatusCode::NOT_FOUND, "not_found"));
    let mut threaded = batch("a", "Fix the footer.");
    threaded["source_environment_id"] = json!("env-1");
    let (status, body) = call(&s, Method::POST, B, Some(threaded)).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed")
    );
    let entry_one = json!({"project_id": project, "batch_id": "t", "entry": "thread",
        "annotations": "Fix the footer.", "source_environment_id": "env-missing", "source_thread_id": "thread-7"});
    let (status, body) = call(&s, Method::POST, B, Some(entry_one)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(tasks().await, 0);

    let (status, created) = call(&s, Method::POST, B, Some(batch("a", "Fix the footer."))).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["data"]["task_id"].clone();
    assert_eq!(created["data"]["route"], "created");
    assert_eq!(created["data"]["status"], "backlog");
    let task = show(&s, &id).await;
    assert_eq!(task["mode"], "manual");
    assert!(task["start_requested_at"].is_string(), "{task}");
    assert_eq!(task["objectives"][0]["id"], "annotations-addressed");

    let (status, replayed) = call(&s, Method::POST, B, Some(batch("a", "Fix the footer."))).await;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    assert_eq!(
        (&replayed["data"]["task_id"], &replayed["data"]["replayed"]),
        (&id, &json!(true))
    );
    let (status, body) = call(&s, Method::POST, B, Some(batch("a", "Other text."))).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "tasks.idempotency_conflict")
    );
    let (status, late) = call(&s, Method::POST, B, Some(batch("b", "The logo overlaps."))).await;
    assert_eq!(status, StatusCode::OK, "{late}");
    assert_eq!(
        late["data"],
        json!({"task_id": id, "route": "held", "stage": "pending", "replayed": false, "carried": [],
            "held_batches": ["b"], "status": "backlog"})
    );
    assert_eq!(show(&s, &id).await["brief"], task["brief"]);
    assert_eq!(tasks().await, 1);

    // HTTP only: MCP has no tool for it.
    let res = s
        .app
        .request(Method::POST, "/mcp")
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))
        .await;
    let listed: Value = serde_json::from_str(&res.text()).unwrap();
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(names.contains(&"task-create"), "{names:?}");
    assert!(
        !names.iter().any(|name| name.contains("annotator")),
        "{names:?}"
    );
}

/// A batch's `title` names the task it creates; without one the first annotation line does.
#[laravel::test(app = crate::app::testing_mcp)]
async fn tasks_annotator_batch_title_names_the_created_task(app: Application) {
    const B: &str = "/api/v1/tasks/annotator-batches";
    let (s, project) = ready(&app).await;
    let batch = |project: i64, title: Value| {
        json!({"project_id": project, "batch_id": "a", "entry": "annotator",
            "annotations": "\nFix the footer.\nAnd the logo.", "title": title})
    };
    for title in [json!("  "), json!("x".repeat(161)), json!(7)] {
        let (status, body) = call(&s, Method::POST, B, Some(batch(project, title.clone()))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{title}: {body}");
        assert_eq!(code(&body), "validation_failed", "{title}");
        assert!(body.to_string().contains("title"), "{body}");
    }
    let count: Option<i64> = db::sql("SELECT COUNT(*) FROM tasks")
        .unwrap()
        .scalar()
        .await
        .unwrap();
    assert_eq!(count, Some(0));

    let (status, other) = call(
        &s,
        Method::POST,
        "/api/v1/projects",
        Some(json!({"slug": "untitled", "type": "generic"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{other}");
    let longest = "x".repeat(160);
    for (project, title, expected) in [
        (project, json!(longest), longest.as_str()),
        (
            other["data"]["id"].as_i64().unwrap(),
            Value::Null,
            "Annotations: Fix the footer.",
        ),
    ] {
        let (status, created) = call(&s, Method::POST, B, Some(batch(project, title))).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(
            show(&s, &created["data"]["task_id"]).await["title"],
            expected
        );
    }
}

/// `delivery_revisions` is on the top-level task read only, over HTTP and MCP: each published revision oldest first,
/// with an earlier one superseded, and a merged pull request that never implies a deployment. A subtask read and the
/// list rows omit it.
#[laravel::test(app = crate::app::testing_mcp)]
async fn tasks_show_delivery_revisions_on_a_top_level_read_only(app: Application) {
    let (s, project) = ready(&app).await;
    let (status, body) = create(
        &s,
        json!({"project_id": project, "title": "Group", "brief":"Draft.","objectives":command()}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["data"]["id"].clone();
    let sub = json!({"data":{"id":historical_child(&id,1).await}});
    let task = id.as_i64().unwrap();
    for (commit, at) in [
        ("A".repeat(40), "2026-12-20 10:00:00+00:00"),
        ("b".repeat(40), "2026-12-20 11:00:00+00:00"),
    ] {
        db::sql(
            "INSERT INTO task_published_revisions (task_id, commit_sha, pr_number, pr_url, published_at)
             VALUES (?1, ?2, 7, 'https://github.com/acme/shop/pull/7', ?3)",
        )
        .unwrap()
        .bind(task)
        .bind(commit)
        .bind(at)
        .statement()
        .await
        .unwrap();
    }

    // Only the current revision waits for its review and checks while its pull request is open.
    let shown = show(&s, &id).await;
    let waiting = json!({"state": "pending", "detail": null, "url": null, "at": null});
    let absent = json!({"state": "not_applicable", "detail": null, "url": null, "at": null});
    for stage in ["review", "checks"] {
        let stages = [0, 1].map(|n| &shown["delivery_revisions"][n]["stages"][stage]);
        assert_eq!(stages, [&absent, &waiting], "{stage}");
    }

    db::sql(
        "UPDATE tasks SET merged_at = '2026-12-20 12:00:00+00:00', merge_commit_sha = ?2 WHERE id = ?1",
    )
    .unwrap()
    .bind(task)
    .bind("c".repeat(40))
    .statement()
    .await
    .unwrap();

    let shown = show(&s, &id).await;
    let revisions = shown["delivery_revisions"].as_array().unwrap();
    assert_eq!(revisions.len(), 2, "{shown}");
    let state = |revision: &Value, stage: &str| revision["stages"][stage]["state"].clone();
    let (first, second) = (&revisions[0], &revisions[1]);
    assert_eq!(
        (&first["revision"], &first["commit"], &first["current"]),
        (&json!(1), &json!("a".repeat(40)), &json!(false))
    );
    assert_eq!(first["published_at"], "2026-12-20T10:00:00+00:00");
    for stage in ["pr", "queue", "merge"] {
        assert_eq!(state(first, stage), "superseded", "{stage}");
    }
    for stage in ["review", "checks", "preview", "deployment", "verification"] {
        assert_eq!(state(first, stage), "not_applicable", "{stage}");
    }
    assert_eq!(
        (&second["revision"], &second["current"]),
        (&json!(2), &json!(true))
    );
    assert_eq!(state(second, "merge"), "passed");
    assert_eq!(second["stages"]["merge"]["detail"], json!("c".repeat(40)));
    assert_eq!(state(second, "pr"), "passed");
    for stage in ["review", "checks", "preview"] {
        assert_eq!(state(second, stage), "not_applicable", "{stage}");
    }
    assert_eq!(state(second, "deployment"), "pending");
    assert_eq!(state(second, "verification"), "pending");

    let (tool_shown, error) = tool(&s, "task-show", json!({"task": id})).await;
    assert!(!error, "{tool_shown}");
    assert_eq!(tool_shown["data"], shown);
    let (status, listed) = call(&s, Method::GET, T, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    for row in listed["data"].as_array().unwrap() {
        assert!(row.get("delivery_revisions").is_none(), "{row}");
    }
    let subtask = show(&s, &sub["data"]["id"]).await;
    assert!(subtask.get("delivery_revisions").is_none(), "{subtask}");
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn queued_task_edit_http_mcp_keep_edges_and_remove_unreserved(app: Application) {
    let (s, project) = ready(&app).await;
    let (status, first) = call(
        &s,
        Method::POST,
        T,
        Some(json!({"project_id":project,"title":"First","brief":"Draft","objectives":command()})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let first = &first["data"]["id"];
    let (created, err) = tool(
        &s,
        "task-create",
        json!({
            "project_id": project, "title": "Wrok", "brief": READY,
            "blocked_by": [first], "objectives":command(), "repo": "acme/shop"
        }),
    )
    .await;
    assert!(!err, "{created}");
    let id = &created["data"]["id"];
    let path = format!("{T}/{id}");
    let (status, promoted) = call(
        &s,
        Method::PATCH,
        &path,
        Some(json!({"status":"todo","title":"Work"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{promoted}");
    assert_eq!(promoted["data"]["brief_review"]["state"], "pending");
    let (status, child) = call(
        &s,
        Method::POST,
        T,
        Some(json!({
            "project_id": project, "title": "Next", "brief": READY,
            "status": "todo", "blocked_by": [id], "objectives":command()
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{child}");
    let next = &child["data"]["id"];
    let before = show(&s, id).await;
    assert_eq!(before["start_waiting"]["blocker_ids"], json!([first]));
    assert!(before["start_requested_at"].is_string());
    assert_eq!(reserved(id).await, None);
    let (reviewed, err) = tool(
        &s,
        "task-brief-review",
        json!({"task":id,"version":2,"verdict":"approved","reviewer":"operator"}),
    )
    .await;
    assert!(!err, "{reviewed}");
    let (edited, err) = tool(&s, "task-update", json!({
        "task": id, "brief": format!("{READY}\n## Proof\n- Inspect results"), "objectives":review()
    })).await;
    assert!(!err, "{edited}");
    for key in [
        "id",
        "title",
        "blocked_by",
        "ready_at",
        "provenance",
        "start_requested_at",
        "start_waiting",
    ] {
        assert_eq!(edited["data"][key], before[key], "{key}");
    }
    assert_eq!(edited["data"]["brief_review"]["state"], "pending");
    let (stale, err) = tool(
        &s,
        "task-brief-review",
        json!({"task":id,"version":2,"verdict":"approved","reviewer":"operator"}),
    )
    .await;
    assert!(err, "{stale}");
    assert_eq!(code(&stale), "tasks.brief_review_stale");
    let saved = show(&s, id).await;
    for patch in [
        json!({"objectives":[]}),
        json!({"objectives":[{"id":"bad","position":1,"title":"Bad path","directory":"../outside","verify_command":"true"}]}),
        json!({"brief":format!("```md\n{READY}\n```")}),
        json!({"brief":format!("{READY}\n<Owner: decide>")}),
        json!({"deliverables":[{"type":"command","id":"bad","description":"Bad path","directory":"../outside","command":"true"}]}),
    ] {
        let mut patch = patch;
        patch["title"] = json!("Rejected");
        patch["blocked_by"] = json!([]);
        let (status, body) = call(&s, Method::PATCH, &path, Some(patch)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(show(&s, id).await, saved);
    }
    assert_eq!(show(&s, next).await["blocked_by"][0]["id"], *id);
    assert_eq!(
        task_events(&app, ".events.task.deleted").await,
        Vec::<Value>::new()
    );
    let (deleted, err) = tool(&s, "task-destroy", json!({"task":id})).await;
    assert!(!err, "{deleted}");
    assert_eq!(deleted["data"], edited["data"]);
    crate::extensions::settle_background().await;
    let deleted_events = task_events(&app, ".events.task.deleted").await;
    assert_eq!(deleted_events.len(), 1);
    assert_eq!(deleted_events[0]["id"], *id);
    assert_eq!(deleted_events[0]["data"], json!({"task_id": id}));
    assert_eq!(
        call(&s, Method::GET, &path, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(show(&s, next).await["attention"]["reason"], "blocker_ended");
    assert_eq!(provisions().await, 0);
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn queued_task_edit_direct_todo_requires_shape_and_evidence(app: Application) {
    let (s, project) = ready(&app).await;
    let (status, body) = call(
        &s,
        Method::POST,
        T,
        Some(json!({
                   "project_id": project, "title": "Incomplete", "brief": READY,
        "status":"todo","objectives":[{"id":"empty","title":"No check","position":1}]
               })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(code(&body), "validation_failed");
    let (body, err) = tool(
        &s,
        "task-create",
        json!({
                   "project_id": project, "title": "Single", "brief": READY, "status": "todo",
        "subtasks":[],"objectives":command()
               }),
    )
    .await;
    assert!(err, "{body}");
    assert_eq!(code(&body), "validation_failed");
    let (status, listed) = call(&s, Method::GET, T, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["data"], json!([]));
    assert_eq!(provisions().await, 0);
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn queued_task_edit_unreviewed_start_and_reserved_refusal(app: Application) {
    let (s, project) = ready(&app).await;
    let (status, created) = call(
        &s,
        Method::POST,
        T,
        Some(json!({"project_id":project,"title":"Routine","brief":READY,"objectives":command()})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = &created["data"]["id"];
    let (moved, err) = tool(&s, "task-update", json!({"task":id,"status":"todo"})).await;
    assert!(!err, "{moved}");
    assert_eq!(moved["data"]["brief_review"]["state"], "pending");
    assert_eq!(auto_start(&app).await.input["task_id"], *id);
    assert!(reserved(id).await.is_some());
    let saved = show(&s, id).await;
    assert!(saved["instance_id"].is_null());
    for (method, body) in [
        (Method::PATCH, Some(json!({"title":"Late"}))),
        (Method::DELETE, None),
    ] {
        let (status, body) = call(&s, method, &format!("{T}/{id}"), body).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "tasks.provisioning")
        );
    }
    for op in ["task-update", "task-destroy"] {
        let mut args = json!({"task":id});
        if op == "task-update" {
            args["brief"] = json!("Late");
        }
        let (body, err) = tool(&s, op, args).await;
        assert!(err);
        assert_eq!(code(&body), "tasks.provisioning");
    }
    assert_eq!(show(&s, id).await, saved);
    assert_eq!(provisions().await, 1);
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn task_objective_order_promotion_and_atomic_queued_edit(app: Application) {
    let (s, project) = ready(&app).await;
    let blocker = backlog_task(&s, project).await;
    let command = json!({"id":"tests","position":2,"title":"Queries pass","area":"Hub","verify_command":"cargo test","directory":"."});
    let note = json!({"id":"empty","position":1,"title":"Empty search","verify_note":"Inspect the empty state"});
    for objectives in [json!([command]), json!([note]), json!([command, note])] {
        let (status, created) = create(&s, json!({"project_id":project,"title":"Search","brief":READY,"blocked_by":[blocker],"objectives":objectives})).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let task = &created["data"];
        let id = &task["id"];
        assert_eq!(task["todo_readiness"]["ready"], true);
        assert!(task["deliverables"].is_null());
        assert_eq!(task["subtasks"], json!([]));
        let mut ordered = objectives.clone();
        let items = ordered.as_array_mut().unwrap();
        items.sort_by_key(|item| item["position"].as_u64());
        for item in items {
            item["checked"] = json!(false);
        }
        assert_eq!(task["objectives"], ordered);
        let (status, moved) = update(&s, id, json!({"status":"todo"})).await;
        assert_eq!(status, StatusCode::OK, "{moved}");
        let before = approve(&s, id).await;
        assert_eq!(before["objectives"], ordered);
        assert_eq!(before["start_waiting"]["blocker_ids"], json!([blocker]));
        let mut revised = objectives;
        revised[0]["verify_note"] = json!("Check pinned candidate");
        let (edited, err) = tool(&s, "task-update", json!({"task":id,"objectives":revised})).await;
        assert!(!err, "{edited}");
        let saved = show(&s, id).await;
        for key in [
            "id",
            "ready_at",
            "start_requested_at",
            "start_waiting",
            "blocked_by",
        ] {
            assert_eq!(saved[key], before[key], "{key}");
        }
        assert_eq!(saved["brief_review"]["version"], 2);
        assert_eq!(saved["brief_review"]["state"], "pending");
        assert_ne!(saved["objectives"], ordered);
        let (_, list) = call(&s, Method::GET, T, None).await;
        let row = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == *id)
            .unwrap();
        assert_eq!(row["objectives"], saved["objectives"]);
        let (status, invalid) = update(
            &s,
            id,
            json!({"title":"Other","brief":"Incomplete","blocked_by":[],"objectives":[note]}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{invalid}");
        assert_eq!(code(&invalid), "tasks.brief_invalid");
        assert_eq!(show(&s, id).await, saved);
        // Repeat the edit in the capacity queue with a real FIFO position.
        db::sql("UPDATE task_start_queue SET waiting_code='instance.task_capacity_reached', queued_at=start_requested_at WHERE task_id=?1")
            .unwrap().bind(id.as_i64().unwrap()).statement().await.unwrap();
        let queued = show(&s, id).await;
        assert!(queued["start_waiting"]["position"].is_number());
        let (status, changed) = update(&s, id, json!({"objectives":[note]})).await;
        assert_eq!(status, StatusCode::OK, "{changed}");
        assert_eq!(changed["data"]["start_waiting"], queued["start_waiting"]);
        db::sql(
            "INSERT INTO task_instances (task_id,name,waiting_code,waiting_since) VALUES (?1,?2,'tasks.blocked','2026-12-20 10:00:00.000+00:00')",
        )
        .unwrap()
        .bind(id.as_i64().unwrap())
        .bind(format!("reserved-{id}"))
        .statement()
        .await
        .unwrap();
        let (status, refused) = update(&s, id, json!({"blocked_by":[],"objectives":[note]})).await;
        assert_eq!(
            (status, code(&refused)),
            (StatusCode::CONFLICT, "tasks.provisioning")
        );
        assert_eq!(show(&s, id).await["blocked_by"], before["blocked_by"]);
    }
}

#[laravel::test(app = crate::app::testing)]
async fn task_objective_rejects_invalid_checklists(app: Application) {
    let (s, project) = ready(&app).await;
    let note = json!({"id":"api","position":1,"title":"API","verify_note":"Look"});
    let mut invalid = vec![
        json!([]),
        json!([["api", 1, "API", null, null, null, "Look", false]]),
        json!([note, note]),
        json!([{"id":"api","position":1,"title":"API"}]),
    ];
    for (field, value) in [
        ("id", json!("Bad ID")),
        ("position", json!(0)),
        ("title", json!(" ")),
        ("verify_command", json!(" ")),
        ("verify_note", json!(" ")),
        ("directory", json!(".")),
        ("checked", json!(true)),
        ("paths", json!(["test"])),
        ("fails_on_base", json!(true)),
        ("file", json!("x")),
    ] {
        let mut item = note.clone();
        item[field] = value;
        invalid.push(json!([item]));
    }
    for field in ["id", "position"] {
        let mut other = json!({"id":"other","position":2,"title":"Other","verify_command":"true"});
        other[field] = note[field].clone();
        invalid.push(json!([note, other]));
    }
    for dir in ["../other", "a/../b", "/tmp", "C:\\work", " "] {
        invalid.push(json!([{"id":"api","position":1,"title":"API","verify_command":"true","directory":dir}]));
    }
    for objectives in invalid {
        let (status, body) = create(
            &s,
            json!({"project_id":project,"title":"Draft","brief":READY,"objectives":objectives}),
        )
        .await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"),
            "{objectives}: {body}"
        );
    }
}

#[laravel::test(app = crate::app::testing)]
async fn task_objective_direct_todo_command_and_note_start(app: Application) {
    let (s, project) = ready(&app).await;
    for work in [
        json!({"objectives":[{"id":"contract","position":1,"title":"Contract","verify_note":"Compare responses"}]}),
        json!({"objectives":command()}),
    ] {
        let mut body =
            json!({"project_id":project,"title":"Compare","brief":READY,"status":"todo"});
        body.as_object_mut()
            .unwrap()
            .extend(work.as_object().unwrap().clone());
        let (status, created) = create(&s, body).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = &created["data"]["id"];
        assert_eq!(auto_start(&app).await.input["task_id"], *id);
        assert!(reserved(id).await.is_some());
    }
}

/// `task:recovery-bundle` over the real router: JSON names each kept bundle, any other request gets the exact bytes, and
/// neither answers for a caller, a task or bytes it should not.
#[laravel::test(app = crate::app::testing_mcp)]
async fn a_recovery_bundle_is_described_and_downloaded(app: Application) {
    use sha2::Digest as _;
    let (s, project) = ready(&app).await;
    let (status, created) = create(
        &s,
        json!({"project_id": project, "title": "Cancelled", "status": "backlog", "brief": READY, "objectives": command()}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let task = created["data"]["id"].as_i64().unwrap();
    let (old, new) = ("a".repeat(40), "b".repeat(40));
    for (head, bytes) in [(&old, &b"\x00older\xff"[..]), (&new, b"\x00newer\xff")] {
        db::sql(
            "INSERT INTO task_recovery_bundles
                 (task_id, repository, branch, head_commit, base_branch, base_commit, sha256, size_bytes, bundle, created_at)
             VALUES (?1, 'https://github.com/acme/shop.git', 'task-1', ?2, 'main', ?3, ?4, ?5, ?6, '2026-12-28T10:00:00Z')",
        )
        .unwrap()
        .bind(task)
        .bind(head.clone())
        .bind("c".repeat(40))
        .bind(format!("{:x}", sha2::Sha256::digest(bytes)))
        .bind(i64::try_from(bytes.len()).unwrap())
        .bind(bytes.to_vec())
        .statement()
        .await
        .unwrap();
    }
    let path = format!("{T}/{task}/recovery-bundle");
    let get = async |uri: &str, accept: Option<&str>| {
        let mut request = crate::api::tests::HubRequests::request(&s.app, Method::GET, uri);
        if let Some(accept) = accept {
            request = request.header("accept", accept);
        }
        request.await
    };

    // The bundle is source code: a peer the Hub does not know gets none of it.
    let stranger = MakesHttpRequests::request(&app, Method::GET, &path).await;
    assert_eq!(stranger.status(), StatusCode::FORBIDDEN);

    let described = get(&path, Some("application/json")).await;
    assert_eq!(described.status(), StatusCode::OK);
    let described: Value = serde_json::from_slice(described.bytes()).unwrap();
    let kept = described["data"].as_array().unwrap();
    assert_eq!(kept.len(), 2, "{described}");
    assert_eq!(kept[0]["head_commit"], new);
    assert_eq!(kept[0]["download"], format!("{path}?commit={new}"));
    assert!(
        kept[0]["restore"]
            .as_str()
            .unwrap()
            .contains("task-1:recovered/task-1"),
        "{described}"
    );
    let (mcp, error) = tool(&s, "task-recovery-bundle", json!({"task": task})).await;
    assert!(!error, "{mcp}");
    assert_eq!(mcp, described);

    let newest = get(&path, None).await;
    assert_eq!(newest.status(), StatusCode::OK);
    assert_eq!(newest.bytes().to_vec(), b"\x00newer\xff");
    assert_eq!(
        newest.headers()["content-disposition"],
        format!("attachment; filename=\"task-{task}.bundle\"")
    );
    let named = get(kept[1]["download"].as_str().unwrap(), None).await;
    assert_eq!(named.bytes().to_vec(), b"\x00older\xff");

    let unknown = get(&format!("{path}?commit={}", "d".repeat(40)), None).await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    for query in ["commit=HEAD", "commit=abc", "limit=1"] {
        let (status, body) = call(&s, Method::GET, &format!("{path}?{query}"), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}: {body}");
    }
    let (status, body) = call(&s, Method::GET, &format!("{T}/999/recovery-bundle"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Bytes that are no longer what Orbit verified are never handed out as the work.
    db::sql("UPDATE task_recovery_bundles SET bundle = x'00' WHERE head_commit = ?1")
        .unwrap()
        .bind(new)
        .statement()
        .await
        .unwrap();
    let (status, body) = call(&s, Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
}
