//! Project schedules that create a task on each run: from the request and the calendar through Tasks to the end of the
//! run.

use axum::http::{Method, StatusCode};
use chrono::{DateTime, TimeDelta, Utc};
use laravel::Application;
use orbit_hub_schedules::scheduler;
use serde_json::{Value, json};

use super::runner::{branch_from_main, node, set_project_runner};
use super::{READY, code, command, lifecycle_done, ready, show};
use crate::api::tests::{TestState, call};
use crate::db::{
    self,
    schedules::{self as sdb, ProjectSchedule, ProjectScheduleRun, RunTrigger},
};

const SCHEDULES: &str = "/api/v1/projects/shop/schedules";
const SECRET: &str = "ghp_0123456789abcdefghijklmnopqrstuvwxyz";

fn body(name: &str, change: Value) -> Value {
    let mut body = json!({
        "name": name,
        "target_kind": "task",
        "spec": {
            "calendar": "hourly",
            "title": "Refresh the catalog",
            "brief": READY,
            "objectives": command(),
            "excluded_changes": ["Leave the lockfile alone."],
        },
    });
    for (key, value) in change.as_object().unwrap() {
        if key == "spec" {
            for (key, value) in value.as_object().unwrap() {
                body["spec"][key] = value.clone();
            }
        } else {
            body[key] = value.clone();
        }
    }
    body
}

/// Creates the Project schedule `name` over HTTP.
async fn schedule(s: &TestState, project: i64, name: &str, change: Value) -> ProjectSchedule {
    let (status, reply) = call(s, Method::POST, SCHEDULES, Some(body(name, change))).await;
    assert_eq!(status, StatusCode::CREATED, "{reply}");
    sdb::get_project_schedule(project, name)
        .await
        .unwrap()
        .unwrap()
}

async fn run_now(s: &TestState, name: &str, key: &str) -> (StatusCode, Value) {
    let path = format!("{SCHEDULES}/{name}/run");
    let key = json!({"idempotency_key": key});
    call(s, Method::POST, &path, Some(key)).await
}

/// The one run that a request started, or recorded before.
async fn started(s: &TestState, name: &str, key: &str) -> Value {
    let (status, reply) = run_now(s, name, key).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["unavailable"], json!([]));
    let runs = reply["data"]["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "{reply}");
    runs[0].clone()
}

/// The history, newest first.
async fn runs(definition: &ProjectSchedule) -> Vec<ProjectScheduleRun> {
    sdb::list_project_schedule_runs(&definition.id, None, 50)
        .await
        .unwrap()
}

async fn stored(id: &str) -> ProjectScheduleRun {
    sdb::get_project_schedule_run(id).await.unwrap().unwrap()
}

async fn task_count() -> i64 {
    db::sql("SELECT count(*) FROM tasks")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap()
}

async fn end(app: &Application, s: &TestState, task: i64, how: &str) {
    crate::extensions::settle_background().await;
    let path = format!("/api/v1/tasks/{task}/{how}");
    let (status, reply) = call(s, Method::POST, &path, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = lifecycle_done(app, &reply["data"], &format!("tasks.{how}")).await;
    assert_eq!(done.error, None);
}

async fn source(access: &'static str) {
    db::sql("UPDATE projects SET source_access = ?1")
        .unwrap()
        .bind(access)
        .update()
        .await
        .unwrap();
}

#[laravel::test(app = crate::app::testing)]
async fn a_scheduled_task_is_created_once_and_its_end_ends_only_its_own_run(app: Application) {
    let (s, project) = ready(&app).await;
    let definition = schedule(&s, project, "refresh", json!({})).await;
    let slot = definition.runs.next_run_at.unwrap();
    let spec = json!(definition.spec);
    assert_eq!(spec["mode"], "automated");
    assert_eq!(spec["objectives"][0]["id"], "tests");
    let (_, shown) = call(&s, Method::GET, &format!("{SCHEDULES}/refresh"), None).await;
    assert_eq!(shown["data"]["spec"], spec);
    let (_, listed) = call(&s, Method::GET, SCHEDULES, None).await;
    assert_eq!(
        listed["data"][0]["spec"],
        json!({"calendar": "hourly", "title": "Refresh the catalog", "mode": "automated"})
    );

    // A calendar time creates one task, however many looks see it.
    tokio::join!(
        scheduler::tick(&s, slot),
        scheduler::tick(&s, slot),
        scheduler::tick(&s, slot)
    );
    let first = runs(&definition).await;
    assert_eq!(first.len(), 1, "{first:?}");
    let first = first[0].clone();
    let task = first.task_id.unwrap();
    assert_eq!(first.status, "running");
    assert_eq!(first.trigger, RunTrigger::Scheduled);
    assert_eq!(first.scheduled_for, Some(slot));
    assert_eq!(first.operation_id, None);
    let shown = show(&s, &json!(task)).await;
    assert_eq!(shown["status"], "todo");
    assert_eq!(shown["mode"], "automated");
    assert_eq!(shown["title"], "Refresh the catalog");
    assert_eq!(
        shown["provenance"]["source_link"],
        format!("orbit:schedule-run:{}", first.id)
    );
    assert_eq!(
        shown["provenance"]["excluded_changes"],
        json!(["Leave the lockfile alone."])
    );

    // While the task is open, a later time and a request are skipped and name it.
    scheduler::tick(&s, slot + TimeDelta::hours(1)).await;
    let by_hand = started(&s, "refresh", "k1").await;
    let skipped = runs(&definition).await;
    assert_eq!(skipped.len(), 3);
    for run in skipped.iter().filter(|run| run.id != first.id) {
        assert_eq!(run.status, "skipped", "{run:?}");
        assert_eq!(run.task_id, Some(task));
        assert_eq!(run.error_code.as_deref(), Some("schedule.run_active"));
    }
    assert_eq!(started(&s, "refresh", "k1").await, by_hand);
    assert_eq!(task_count().await, 1);

    end(&app, &s, task, "cancel").await;
    let after = runs(&definition).await;
    for (before, after) in skipped.iter().zip(&after) {
        if before.id != first.id {
            assert_eq!(before, after, "a skipped run stays as it was");
            continue;
        }
        assert_eq!(after.status, "failed");
        assert_eq!(after.error_code.as_deref(), Some("tasks.cancelled"));
        assert_eq!(after.task_id, Some(task));
        assert!(after.finished_at.is_some());
    }
    let last = sdb::project_schedule_by_id(&definition.id).await.unwrap();
    assert_eq!(
        last.unwrap().runs.last_run_status.as_deref(),
        Some("failed")
    );

    // Nothing is in the way of the next one. Its key answers the same run, also once the task ended.
    let next = started(&s, "refresh", "k2").await;
    let second = next["task_id"].as_i64().unwrap();
    assert_ne!(second, task);
    assert_eq!(next["status"], "running");
    assert_eq!(started(&s, "refresh", "k2").await["id"], next["id"]);
    db::sql("UPDATE tasks SET status = 'waiting_for_review', merged_at = created_at WHERE id = ?1")
        .unwrap()
        .bind(second)
        .update()
        .await
        .unwrap();
    end(&app, &s, second, "complete").await;
    let again = started(&s, "refresh", "k2").await;
    assert_eq!(again["id"], next["id"]);
    assert_eq!(again["status"], "succeeded");
    assert_eq!(again["error"], Value::Null);
    assert_eq!(task_count().await, 2);
}

#[laravel::test(app = crate::app::testing)]
async fn allowed_runs_have_a_task_each(app: Application) {
    let (s, project) = ready(&app).await;
    let definition = schedule(&s, project, "allow", json!({"concurrency": "allow"})).await;
    let (one, two) = tokio::join!(started(&s, "allow", "1"), started(&s, "allow", "2"));
    let mut links = Vec::new();
    for run in [&one, &two] {
        assert_eq!(run["status"], "running", "{run}");
        let link = show(&s, &run["task_id"]).await["provenance"]["source_link"].clone();
        assert_eq!(
            link,
            format!("orbit:schedule-run:{}", run["id"].as_str().unwrap())
        );
        links.push(link);
    }
    assert_ne!(links[0], links[1]);
    assert_ne!(one["task_id"], two["task_id"]);

    end(&app, &s, one["task_id"].as_i64().unwrap(), "cancel").await;
    assert_eq!(stored(one["id"].as_str().unwrap()).await.status, "failed");
    assert_eq!(stored(two["id"].as_str().unwrap()).await.status, "running");
    assert_eq!(runs(&definition).await.len(), 2);
}

/// A run the scheduler claimed and did not dispatch.
async fn queued(definition: &ProjectSchedule, now: DateTime<Utc>) -> ProjectScheduleRun {
    let run = ProjectScheduleRun {
        id: uuid::Uuid::new_v4().to_string(),
        project_schedule_id: definition.id.clone(),
        trigger: RunTrigger::Scheduled,
        scheduled_for: Some(now),
        idempotency_key: None,
        status: "queued".into(),
        summary: None,
        error: None,
        error_code: None,
        schedule_id: None,
        operation_id: None,
        task_id: None,
        workflow_run_id: None,
        created_at: now,
        started_at: None,
        finished_at: None,
        workflow: None,
    };
    assert!(sdb::insert_project_schedule_run(&run).await.unwrap());
    run
}

/// Every state a Hub can stop in between the claim of a run and the end of its task.
#[laravel::test(app = crate::app::testing)]
async fn a_restart_finds_the_task_of_each_run_and_creates_none_twice(app: Application) {
    let (s, project) = ready(&app).await;
    let now = Utc::now();
    let mut claimed = std::collections::BTreeMap::new();
    for name in [
        "claimed", "disabled", "created", "off", "ended", "linked", "open", "gone",
    ] {
        let definition = schedule(&s, project, name, json!({})).await;
        let run = queued(&definition, now).await;
        claimed.insert(name, (definition, run, None));
    }
    let task_of = |task: &Value| task["data"]["id"].as_i64().unwrap();
    for (name, link, status) in [
        // The task is there, and the run does not name it.
        ("created", false, "todo"),
        ("off", false, "todo"),
        ("ended", false, "completed"),
        // The run names the task, and missed its end.
        ("linked", true, "failed"),
        ("open", true, "waiting_for_review"),
        ("gone", true, ""),
    ] {
        let (_, run, task) = claimed.get_mut(name).unwrap();
        let (code, reply) = call(
            &s,
            Method::POST,
            "/api/v1/tasks",
            Some(json!({
                "project_id": project, "title": name, "brief": READY, "objectives": command(),
                "source_link": format!("orbit:schedule-run:{}", run.id),
            })),
        )
        .await;
        assert_eq!(code, StatusCode::CREATED, "{reply}");
        let id = task_of(&reply);
        *task = Some(id);
        if link {
            assert!(sdb::link_task_run(&run.id, id, now).await.unwrap());
        }
        let sql = if status.is_empty() {
            "DELETE FROM tasks WHERE id = ?1 AND ?2 = ''"
        } else {
            "UPDATE tasks SET status = ?2 WHERE id = ?1"
        };
        db::sql(sql)
            .unwrap()
            .bind(id)
            .bind(status)
            .statement()
            .await
            .unwrap();
    }
    for name in ["disabled", "off"] {
        sdb::set_project_schedule_enabled(&claimed[name].0.id, false, None, now)
            .await
            .unwrap();
    }
    // The run claimed last is recovered first, so its new task gets the ID of the deleted one.
    db::sql("UPDATE project_schedule_runs SET created_at = '2026-01-01T00:00:00Z' WHERE id = ?1")
        .unwrap()
        .bind(&claimed["claimed"].1.id)
        .update()
        .await
        .unwrap();
    let before = task_count().await;

    // A second restart changes nothing.
    scheduler::recover(&s).await.unwrap();
    scheduler::recover(&s).await.unwrap();

    for (name, status, code) in [
        ("claimed", "running", None),
        ("disabled", "failed", Some("schedule.interrupted")),
        ("created", "running", None),
        ("off", "running", None),
        ("ended", "succeeded", None),
        ("linked", "failed", Some("tasks.failed")),
        ("open", "running", None),
        ("gone", "failed", Some("tasks.deleted")),
    ] {
        let (definition, run, task) = &claimed[name];
        let found = runs(definition).await;
        assert_eq!(found.len(), 1, "{name}");
        assert_eq!(found[0].id, run.id);
        assert_eq!(found[0].status, status, "{name}: {found:?}");
        assert_eq!(found[0].error_code.as_deref(), code, "{name}");
        match name {
            "claimed" => assert_eq!(found[0].task_id, claimed["gone"].2, "a reused ID"),
            _ => assert_eq!(found[0].task_id, *task, "{name}"),
        }
    }
    assert_eq!(task_count().await, before + 1, "only the claimed run's");

    // `forbid` waits for no run that ended.
    for name in ["linked", "gone", "ended"] {
        assert_eq!(started(&s, name, "k").await["status"], "running", "{name}");
    }
    assert_eq!(started(&s, "open", "k").await["status"], "skipped");
}

#[laravel::test(app = crate::app::testing)]
async fn a_task_that_cannot_be_created_is_refused_when_saved_and_when_run(app: Application) {
    let (s, project) = ready(&app).await;
    let definition = schedule(&s, project, "valid", json!({})).await;
    let slot = definition.runs.next_run_at.unwrap();
    let valid = format!("{SCHEDULES}/valid");
    for (change, expected) in [
        (json!({"spec": {"calendar": "*:0/15"}}), "validation.failed"),
        (json!({"spec": {"command": SECRET}}), "validation.failed"),
        (json!({"environments": ["production"]}), "validation.failed"),
        (json!({"target_kind": "workflow"}), "validation.failed"),
        (json!({"spec": {"title": ""}}), "validation_failed"),
        (json!({"spec": {"objectives": []}}), "validation_failed"),
        (
            json!({"spec": {"brief": format!("token={SECRET}")}}),
            "tasks.brief_invalid",
        ),
        (
            json!({"spec": {"runner": {"node": SECRET, "vm_template": "base"}}}),
            "validation.failed",
        ),
    ] {
        for (method, path, name) in [
            (Method::POST, SCHEDULES, "other"),
            (Method::PUT, valid.as_str(), "valid"),
        ] {
            let sent = Some(body(name, change.clone()));
            let (status, reply) = call(&s, method, path, sent).await;
            assert_eq!(
                (status, code(&reply)),
                (StatusCode::UNPROCESSABLE_ENTITY, expected),
                "{change}: {reply}"
            );
            assert!(!reply.to_string().contains(SECRET), "{reply}");
        }
    }
    let kept = sdb::project_schedule_by_id(&definition.id).await.unwrap();
    assert_eq!(kept.unwrap(), definition);

    // The Project stopped using the GitHub App after the Project schedule was saved.
    source("gh_cli").await;
    let (status, reply) = call(&s, Method::POST, SCHEDULES, Some(body("other", json!({})))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    assert_eq!(code(&reply), "tasks.github_app_required");
    let (status, reply) = run_now(&s, "valid", "k").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    assert_eq!(code(&reply), "tasks.github_app_required");
    assert_eq!(
        runs(&definition).await,
        [],
        "a refused request records none"
    );
    scheduler::tick(&s, slot).await;

    source("github_app").await;
    let path = "/api/v1/extensions/tasks/disable";
    let (status, reply) = call(&s, Method::POST, path, None).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (status, reply) = run_now(&s, "valid", "k").await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(code(&reply), "extension.disabled");

    let failed = runs(&definition).await;
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].status, "failed");
    assert_eq!(failed[0].task_id, None);
    let refused = failed[0].error_code.as_deref();
    assert_eq!(refused, Some("tasks.github_app_required"));
    assert_eq!(task_count().await, 0);
}

/// A run would be refused each time, so the Project schedule is refused when it is saved.
#[laravel::test(app = super::linux_placement::linux_app)]
async fn a_macos_runner_without_a_default_branch_is_refused_when_saved(app: Application) {
    let (s, project) = ready(&app).await;
    let kept = schedule(&s, project, "kept", json!({})).await;
    let kept_path = format!("{SCHEDULES}/kept");
    let own = json!({"spec": {"runner": {"vm_template": "base"}, "title": "Changed"}});
    let inherited = json!({"spec": {"title": "Changed"}});
    let save = async |method: Method, path: &str, name: &str, change: &Value| {
        call(&s, method, path, Some(body(name, change.clone()))).await
    };
    for change in [&own, &inherited] {
        if change == &inherited {
            let (status, reply) = set_project_runner(&s, json!({"vm_template": "base"})).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
        }
        for (method, path, name) in [
            (Method::POST, SCHEDULES, "new"),
            (Method::PUT, kept_path.as_str(), "kept"),
        ] {
            let (status, reply) = save(method, path, name, change).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
            assert_eq!(code(&reply), "validation.failed");
            assert!(reply.to_string().contains("default_branch"), "{reply}");
        }
        let stored = sdb::list_project_schedules(project, None, 10)
            .await
            .unwrap();
        assert_eq!(stored, std::slice::from_ref(&kept), "{change}");
    }

    branch_from_main().await;
    for (name, change) in [("own", &own), ("inherited", &inherited)] {
        let (status, reply) = save(Method::POST, SCHEDULES, name, change).await;
        assert_eq!(status, StatusCode::CREATED, "{reply}");
        let (status, reply) = save(Method::PUT, &kept_path, "kept", change).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        // What is saved can run.
        assert_eq!(started(&s, name, "k").await["status"], "running");
    }

    // A node that is only offline can be back at the next run, also for a Project that declares its Macs.
    node(&s, "nick", "macos", false).await;
    let (status, reply) = call(
        &s,
        Method::PATCH,
        "/api/v1/projects/shop",
        Some(json!({"task_execution": "mac_runner"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let offline = json!({"spec": {"runner": {"node": "nick", "vm_template": "base"}}});
    let (status, reply) = save(Method::POST, SCHEDULES, "offline", &offline).await;
    assert_eq!(status, StatusCode::CREATED, "{reply}");
}

/// The Mac a schedule asks for is the one it was set to: it follows a rename, and one that takes the name gets no task
/// until the schedule is set again.
#[laravel::test(app = super::linux_placement::linux_app)]
async fn a_scheduled_runner_follows_its_mac_and_not_its_name(app: Application) {
    const MAC: &str = "studio";
    let (s, project) = ready(&app).await;
    branch_from_main().await;
    // Offline, so that no task gets a VM: this is about the Mac each one asks for.
    node(&s, MAC, "macos", false).await;
    let spec =
        json!({"concurrency": "allow", "spec": {"runner": {"node": MAC, "vm_template": "base"}}});
    schedule(&s, project, "refresh", spec.clone()).await;
    let mac = db::node_ids::require(MAC).await.unwrap().to_string();
    let recorded = async || {
        let row = db::sql("SELECT spec FROM project_schedules")
            .unwrap()
            .select_one()
            .await
            .unwrap()
            .unwrap();
        db::secret_map(&row, 0).unwrap()["runner"]["node"].clone()
    };
    let shown = async || {
        let (_, shown) = call(&s, Method::GET, &format!("{SCHEDULES}/refresh"), None).await;
        shown["data"]["spec"]["runner"]["node"].clone()
    };
    assert_eq!((recorded().await, shown().await), (json!(mac), json!(MAC)));
    db::sql("UPDATE nodes SET name = 'renamed' WHERE name = ?1")
        .unwrap()
        .bind(MAC)
        .update()
        .await
        .unwrap();
    assert_eq!(
        (recorded().await, shown().await),
        (json!(mac), json!("renamed"))
    );
    let run = started(&s, "refresh", "renamed").await;
    assert_eq!(run["status"], "running", "{run}");
    let hint = async || {
        db::sql("SELECT runner_node FROM tasks ORDER BY id DESC LIMIT 1")
            .unwrap()
            .scalar::<String>()
            .await
            .unwrap()
            .unwrap()
    };
    assert_eq!((task_count().await, hint().await), (1, mac.clone()));
    crate::extensions::settle_background().await;

    db::sql("DELETE FROM nodes WHERE id = ?1")
        .unwrap()
        .bind(&mac)
        .delete()
        .await
        .unwrap();
    node(&s, MAC, "macos", false).await;
    let other = db::node_ids::require(MAC).await.unwrap().to_string();
    let (status, reply) = run_now(&s, "refresh", "replaced").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    assert_eq!(reply["error"]["details"]["node"], json!(mac));
    assert_eq!(task_count().await, 1);
    assert_eq!(recorded().await, json!(mac));

    let path = format!("{SCHEDULES}/refresh");
    let (status, reply) = call(&s, Method::PUT, &path, Some(body("refresh", spec))).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(recorded().await, json!(other));
    let run = started(&s, "refresh", "chosen").await;
    assert_eq!(run["status"], "running", "{run}");
    assert_eq!((task_count().await, hint().await), (2, other));
}
