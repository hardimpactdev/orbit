//! `task:step`, `task:park`, the `owner` of a task and the Project's `task_mode` over the Hub's HTTP API and MCP tools.

use super::{
    interactive::{COMMIT_1, queue_app, seed_mac_task_instance},
    runner::{MAC, node, runner, set_project_runner},
    *,
};

/// A manual task paused after its check, with the reviewer's turn held, on its own awake copy.
async fn paused(s: &TestState, project: i64) -> i64 {
    let task = create_unqueued(
        s,
        json!({
            "project_id": project, "title": "Fix", "status": "todo", "mode": "manual", "brief": READY,
            "objectives": command(), "owner": {"environment_id": "env-a", "thread_id": "thread-a"},
        }),
    )
    .await;
    assert_eq!(
        task["owner"],
        json!({"environment_id": "env-a", "thread_id": "thread-a"})
    );
    let id = task["id"].as_i64().unwrap();
    let instance = seed_mac_task_instance(project, id, &format!("task-{id}-gate")).await;
    db::sql("UPDATE tasks SET status = 'running', started_at = '2026-01-01 00:00:00+00:00' WHERE id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    let agent = db::sql(
        "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, environment_id, created_at)
         VALUES (?1, ?1, 'reviewer', 'per_task_group', 'codex', 'gpt-6.2-sol', 'high', 'working', ?2, '2026-01-01 00:00:00+00:00')
         RETURNING id",
    )
    .unwrap()
    .bind(id)
    .bind(format!("env-{instance}"))
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    let request = uuid::Uuid::now_v7();
    let now = chrono::Utc::now();
    db::sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)")
        .unwrap()
        .bind(id)
        .bind(
            json!({
                "keeps_history": true,
                "gate": {
                    "kind": "implement_finished", "since": now, "idle_since": now, "candidate": COMMIT_1,
                    "check": {"status": "passed", "exit_code": 0, "summary": "The check passed."},
                },
                "step": {"Agent": {
                    "id": agent, "candidate": COMMIT_1, "nudged": false, "review_dispatch": request,
                    "turn": {"Pending": {"request_id": request, "prompt": "Review it.", "event_id": null}},
                }},
            })
            .to_string(),
        )
        .statement()
        .await
        .unwrap();
    id
}

#[laravel::test(app = queue_app)]
async fn task_step_and_park_answer_alike_over_http_and_mcp(app: Application) {
    let (s, project) = ready(&app).await;
    node(&s, MAC, "macos", true).await;
    set_project_runner(&s, runner(MAC, "studio-vm")).await;
    let id = paused(&s, project).await;
    let (step, park) = (format!("{T}/{id}/step"), format!("{T}/{id}/park"));

    let shown = show(&s, &json!(id)).await;
    assert_eq!(shown["manual_gate"], "implement_finished");
    let context = &shown["manual_gate_context"];
    assert_eq!(context["actions"], json!(["implement", "review"]));
    assert_eq!(context["next_turn"]["prompt"], "Review it.");
    assert_eq!(shown["interventions"], json!([]));
    for list in [T.to_owned(), format!("{T}?view=summary")] {
        let (_, page) = call(&s, Method::GET, &list, None).await;
        let row = &page["data"][0];
        assert_eq!(row["manual_gate"], "implement_finished", "{list}");
        assert_eq!(row["owner"]["thread_id"], "thread-a");
        assert!(
            row["manual_gate_context"]["next_turn"]
                .get("prompt")
                .is_none()
        );
    }

    for (body, status, expected) in [
        (json!({"action": "publish"}), 409, "tasks.step_not_allowed"),
        (json!({"action": "ship"}), 422, "validation_failed"),
        (
            json!({"action": "review", "guidance": "Look at the cart."}),
            422,
            "validation_failed",
        ),
        (
            json!({"action": "implement", "guidance": " "}),
            422,
            "validation_failed",
        ),
    ] {
        let (answered, refused) = call(&s, Method::POST, &step, Some(body.clone())).await;
        assert_eq!(
            (answered.as_u16(), code(&refused)),
            (status, expected),
            "{body}"
        );
        let mut arguments = body;
        arguments["task"] = json!(id);
        let (refused, is_error) = tool(&s, "task-step", arguments).await;
        assert!(is_error, "{refused}");
        assert_eq!(code(&refused), expected);
    }

    let (status, body) = call(&s, Method::POST, &park, Some(json!({"until": "later"}))).await;
    assert_eq!((status.as_u16(), code(&body)), (422, "validation_failed"));
    let (status, body) = call(&s, Method::POST, &park, Some(json!({"reason": "Lunch."}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(&app, &body["data"], "tasks.park").await;
    assert_eq!(
        done.status,
        orbit_extension::OperationStatus::Succeeded,
        "{done:?}"
    );
    let shown = show(&s, &json!(id)).await;
    assert_eq!(shown["hub"]["instance_state"], "asleep");
    assert_eq!(shown["manual_gate"], "implement_finished");
    assert_eq!(shown["interventions"][0]["kind"], "manual_park");
    assert_eq!(shown["interventions"][0]["reason"], "Lunch.");
    let (refused, is_error) = tool(&s, "task-park", json!({"task": id})).await;
    assert!(is_error, "{refused}");
    assert_eq!(code(&refused), "tasks.instance_asleep");

    // The step is taken at once and its turn waits for the wake.
    let (status, body) = call(&s, Method::POST, &step, Some(json!({"action": "review"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(&app, &body["data"], "tasks.step").await;
    assert_eq!(
        done.status,
        orbit_extension::OperationStatus::Succeeded,
        "{done:?}"
    );
    assert_eq!(show(&s, &json!(id)).await["manual_gate"], Value::Null);
}

#[laravel::test(app = queue_app)]
async fn a_project_names_the_mode_of_its_new_tasks(app: Application) {
    let (s, project) = ready(&app).await;
    let path = "/api/v1/projects/shop";
    db::sql("DELETE FROM task_project_settings WHERE project_id = ?1")
        .unwrap()
        .bind(project)
        .statement()
        .await
        .unwrap();
    let new =
        || json!({"project_id": project, "title": "Fix", "brief": READY, "objectives": command()});
    let (_, shown) = call(&s, Method::GET, path, None).await;
    assert_eq!(shown["data"]["task_mode"], "manual");
    let (_, task) = create(&s, new()).await;
    assert_eq!(task["data"]["mode"], "manual");

    let (status, body) = call(
        &s,
        Method::PATCH,
        path,
        Some(json!({"task_mode": "autopilot"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["task_mode"], "autopilot");
    let (_, task) = create(&s, new()).await;
    assert_eq!(task["data"]["mode"], "autopilot");
    let id = task["data"]["id"].clone();
    let (status, body) = call(
        &s,
        Method::POST,
        &format!("{T}/{id}/step"),
        Some(json!({"action": "review"})),
    )
    .await;
    assert_eq!((status.as_u16(), code(&body)), (409, "tasks.not_manual"));
    let (status, body) = call(
        &s,
        Method::PATCH,
        path,
        Some(json!({"task_mode": "interactive"})),
    )
    .await;
    assert_eq!((status.as_u16(), code(&body)), (422, "validation.failed"));
}
