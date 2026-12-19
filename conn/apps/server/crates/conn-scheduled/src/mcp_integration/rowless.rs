//! Scheduled tasks for a thread bound to its own folder under a project id this server has
//! no row for (7D-8c): `schedule_task` binds such a task to the caller's own verified
//! folder-bound thread, and runs reach it. Unknown projects, foreign threads, missing
//! folders and new-thread tasks with no row stay refused, and no project row is made.

use super::*;

/// The project id the rowless threads name. No engine here registers it.
const ROWLESS: &str = "project:rowless";

/// Launches `id` bound to `folder` under `project`, with its first turn left working.
async fn launch_bound(engine: &Arc<SqliteEngine>, id: &str, project: &str, folder: &str) {
    let input = json!({
        "commandId": format!("launch-{id}"), "threadId": id, "projectId": project,
        "title": id,
        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "workspaceStrategy": {"type": "existing_folder", "folderPath": folder},
        "initialMessage": {"messageId": format!("m-{id}"), "text": "hang", "attachments": []},
    });
    if let Err(error) = engine.launch_thread(input).await {
        panic!("the rowless launch of {id} was refused: {error:?}");
    }
    for _ in 0..300 {
        if engine
            .working_threads()
            .await
            .unwrap()
            .iter()
            .any(|t| t.id == id)
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("{id} never started working");
}

/// Stops `id`'s working turn and waits until it is idle.
async fn settle(engine: &Arc<SqliteEngine>, operator: &mut Client<'_>, id: &str) {
    let mut run = Value::Null;
    for _ in 0..300 {
        let projection = projection_of(engine, id).await;
        if let Some(active) = projection["runs"].as_array().and_then(|runs| {
            runs.iter().rev().find(|r| {
                ["preparing", "starting", "running", "waiting"]
                    .contains(&r["status"].as_str().unwrap_or_default())
            })
        }) {
            run = active["id"].clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(run.is_string(), "{id} has no active turn");
    dispatch(
        engine,
        json!({"type": "run.interrupt", "commandId": format!("stop-{id}"), "threadId": id,
               "runId": run}),
    )
    .await;
    operator
        .ok(
            "conn_thread_wait",
            json!({"threadId": id, "timeoutMs": 5000}),
        )
        .await;
}

fn folder(rig: &Rig, name: &str) -> String {
    let path = rig.dir.join(name);
    std::fs::create_dir_all(&path).unwrap();
    path.to_str().unwrap().to_owned()
}

async fn assert_no_project_made(rig: &Rig) {
    let projects = rig.engine.projects_snapshot().await.unwrap();
    assert_eq!(projects.len(), 1, "{projects:?}");
    assert!(projects.iter().all(|p| p["id"] != ROWLESS), "{projects:?}");
}

fn scheduled_messages(projection: &Value) -> Vec<Value> {
    projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["scheduledTaskId"].is_string())
        .cloned()
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn rowless_bound_folder_schedule_binds_to_the_callers_thread_and_runs_there() {
    let rig = boot_rig(
        "rowless-schedule",
        Arc::new(FakeProvider::new("claudeAgent")),
    )
    .await;
    let work = folder(&rig, "work");
    launch_bound(&rig.engine, "thread:bound", ROWLESS, &work).await;
    let mut agent = Client::open(&rig.service, agent_of(&rig.service, "thread:bound")).await;

    // No projectId: the caller's project and its own thread, with no project row.
    let task = agent
        .ok(
            "schedule_task",
            json!({"prompt": "nightly check", "schedule": {"type": "interval", "everyMs": 86_400_000}}),
        )
        .await;
    assert_eq!(task["projectId"], ROWLESS, "{task}");
    assert_eq!(task["boundThreadId"], "thread:bound", "{task}");
    let id = task["scheduledTaskId"].as_str().unwrap().to_owned();
    let stored = rig.tasks.find(&id).await.unwrap();
    assert_eq!(
        to_json(&stored.workspace_strategy),
        json!({"type": "root"}),
        "a bound task keeps the thread's own folder"
    );

    // Updating it while still bound works; unbinding it would need new threads, which a
    // project with no row cannot start.
    agent
        .ok(
            "schedule_task",
            json!({"scheduledTaskId": id, "title": "Nightly", "bindToCurrentThread": true}),
        )
        .await;
    let (code, message) = agent
        .failure(
            "schedule_task",
            json!({"scheduledTaskId": id, "bindToCurrentThread": false}),
        )
        .await;
    assert_eq!(
        (code.as_str(), message.as_str()),
        (
            "invalid_request",
            format!("Project {ROWLESS} was not found.").as_str()
        )
    );
    assert_eq!(
        rig.tasks.find(&id).await.unwrap().thread_id.as_deref(),
        Some("thread:bound"),
        "the refused update left the binding"
    );

    // A run reaches the bound thread.
    let mut operator = Client::open(&rig.service, client(true)).await;
    settle(&rig.engine, &mut operator, "thread:bound").await;
    let ran = rig.tasks.run_now(&id).await.unwrap();
    assert_eq!(
        ran.task.last_run_status,
        ScheduledTaskRunStatus::Succeeded,
        "{:?}",
        ran.task.last_run_error
    );
    assert_eq!(ran.thread_id.as_deref(), Some("thread:bound"));
    operator
        .ok(
            "conn_thread_wait",
            json!({"threadId": "thread:bound", "timeoutMs": 5000}),
        )
        .await;
    let projection = projection_of(&rig.engine, "thread:bound").await;
    assert!(
        projection["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["text"] == "echo: nightly check"),
        "{}",
        projection["messages"]
    );
    assert_no_project_made(&rig).await;
    rig.engine.shutdown().await;
    rig.app.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn rowless_bound_folder_schedule_refuses_unknown_foreign_and_unbound_destinations() {
    let rig = boot_rig(
        "rowless-refusals",
        Arc::new(FakeProvider::new("claudeAgent")),
    )
    .await;
    let work = folder(&rig, "work");
    let other = folder(&rig, "other");
    launch_bound(&rig.engine, "thread:bound", ROWLESS, &work).await;
    launch_bound(&rig.engine, "thread:foreign", "project:elsewhere", &other).await;
    let not_found = format!("Project {ROWLESS} was not found.");
    let schedule = json!({"type": "interval", "everyMs": 86_400_000});

    // A client outside any thread cannot name a project with no row.
    let mut operator = Client::open(&rig.service, client(true)).await;
    let (code, message) = operator
        .failure(
            "schedule_task",
            json!({"projectId": ROWLESS, "prompt": "p", "schedule": schedule}),
        )
        .await;
    assert_eq!(
        (code.as_str(), message.as_str()),
        ("invalid_request", not_found.as_str())
    );

    // The bound caller's own project, but a task that starts new threads: refused.
    let mut agent = Client::open(&rig.service, agent_of(&rig.service, "thread:bound")).await;
    let (code, message) = agent
        .failure(
            "schedule_task",
            json!({"prompt": "p", "schedule": schedule, "bindToCurrentThread": false}),
        )
        .await;
    assert_eq!(
        (code.as_str(), message.as_str()),
        ("invalid_request", not_found.as_str())
    );

    // A thread bound to another rowless project cannot bind a task to this one.
    let mut foreign = Client::open(&rig.service, agent_of(&rig.service, "thread:foreign")).await;
    let (code, message) = foreign
        .failure(
            "schedule_task",
            json!({"projectId": ROWLESS, "prompt": "p", "schedule": schedule,
                   "bindToCurrentThread": true}),
        )
        .await;
    assert_eq!(code, "invalid_request");
    assert!(
        message.contains("belongs to a different project"),
        "{message}"
    );

    // An unbound thread of the registered project cannot reach the rowless id either.
    let unbound = launch_thread(&mut operator, "Unbound", "hang", "full-access", "default").await;
    let mut unbound_agent = Client::open(&rig.service, agent_of(&rig.service, &unbound)).await;
    let (code, message) = unbound_agent
        .failure(
            "schedule_task",
            json!({"projectId": ROWLESS, "prompt": "p", "schedule": schedule,
                   "bindToCurrentThread": true}),
        )
        .await;
    assert_eq!(
        (code.as_str(), message.as_str()),
        ("invalid_request", not_found.as_str())
    );

    // The caller's folder is gone: the binding is refused with the folder's own error.
    std::fs::remove_dir_all(&work).unwrap();
    let (code, message) = agent
        .failure(
            "schedule_task",
            json!({"prompt": "p", "schedule": schedule}),
        )
        .await;
    assert_eq!(code, "invalid_request");
    assert!(message.contains("no longer exists"), "{message}");

    assert!(
        rig.tasks
            .list()
            .await
            .tasks
            .iter()
            .flatten()
            .next()
            .is_none(),
        "no task was saved"
    );
    assert_no_project_made(&rig).await;
    rig.engine.shutdown().await;
    rig.app.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn rowless_bound_folder_runs_fail_plainly_without_a_folder_or_a_project_row() {
    let rig = boot_rig("rowless-runs", Arc::new(FakeProvider::new("claudeAgent"))).await;
    let work = folder(&rig, "work");
    launch_bound(&rig.engine, "thread:bound", ROWLESS, &work).await;
    let mut operator = Client::open(&rig.service, client(true)).await;
    settle(&rig.engine, &mut operator, "thread:bound").await;
    let task = |id: &str, thread: Option<&str>, strategy: Value| {
        serde_json::from_value(json!({
            "id": id, "title": id, "prompt": id, "enabled": true,
            "schedule": {"type": "interval", "everyMs": 86_400_000}, "projectId": ROWLESS,
            "threadId": thread, "workspaceStrategy": strategy,
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
            "runtimeMode": "auto", "interactionMode": "default",
        }))
        .unwrap()
    };
    let worktree = json!({"type": "worktree", "baseRef": "main", "startFromOrigin": true});

    // A task that starts new threads keeps its saved strategy (no row says the folder is
    // plain or a Git checkout), and its run fails without a launch.
    let saved = rig
        .tasks
        .upsert(task("new-threads", None, worktree.clone()))
        .await
        .unwrap();
    assert_eq!(to_json(&saved.workspace_strategy), worktree);
    let ran = rig.tasks.run_now("new-threads").await.unwrap();
    assert_eq!(ran.thread_id, None);
    assert_eq!(ran.task.last_run_status, ScheduledTaskRunStatus::Failed);
    assert!(
        ran.task
            .last_run_error
            .as_deref()
            .is_some_and(|e| e.contains("cannot start a new thread")),
        "{:?}",
        ran.task.last_run_error
    );
    let shell = rig.engine.shell_snapshot().await.unwrap();
    assert_eq!(
        shell["threads"].as_array().unwrap().len(),
        1,
        "no thread was launched"
    );

    // A bound task: its saved strategy is kept too, and its run follows the folder.
    let saved = rig
        .tasks
        .upsert(task("bound", Some("thread:bound"), worktree.clone()))
        .await
        .unwrap();
    assert_eq!(to_json(&saved.workspace_strategy), worktree);
    std::fs::remove_dir_all(&work).unwrap();
    let ran = rig.tasks.run_now("bound").await.unwrap();
    assert_eq!(ran.task.last_run_status, ScheduledTaskRunStatus::Failed);
    assert!(
        ran.task
            .last_run_error
            .as_deref()
            .is_some_and(|e| e.contains("no longer exists")),
        "{:?}",
        ran.task.last_run_error
    );
    assert!(
        scheduled_messages(&projection_of(&rig.engine, "thread:bound").await).is_empty(),
        "nothing was queued"
    );

    // A new binding to a thread whose folder is gone is refused before it is saved.
    let refused = rig
        .tasks
        .upsert(task(
            "rebound",
            Some("thread:bound"),
            json!({"type": "root"}),
        ))
        .await;
    assert!(
        matches!(&refused, Err(crate::Failure::Task(e)) if e.message.contains("no longer exists")),
        "{refused:?}"
    );
    assert_no_project_made(&rig).await;
    rig.engine.shutdown().await;
    rig.app.shutdown().await;
}
