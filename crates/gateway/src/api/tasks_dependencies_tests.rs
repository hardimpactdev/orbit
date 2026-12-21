//! `blocked_by` over the API on the Gateway's own schema: a task that waits for other tasks never starts while a
//! blocker has not completed, on any start path (manual `task:start`, copy-admission and capacity wakes, the macOS and
//! Linux start queues, the Gateway's start), starts exactly once after its blockers complete, is flagged when a blocker
//! is cancelled, and starts from a commit that holds every same-Project blocker's merge.
//!
//! No node answers the copies here, so a start that goes through clones the reserved name and the copy fails: a start
//! is one copy under the task's reserved name.

use axum::http::{Method, StatusCode};
use laravel::Application;
use serde_json::{Value, json};

use super::{
    C2, C3, T, backlog_task, code, create, deploy_ends, last_provision, lifecycle_done, provisions,
    reserved, running_deploy, show, start_task, todo_task, update, waiting_fixture,
};
use crate::api::tests::{TestState, call, state, task_settled};
use crate::db;

const BLOCKED: &str = "tasks.blocked";

/// A ready task of `project` that waits for `blockers`, moved to `todo` with `task:update`.
async fn blocked(s: &TestState, project: i64, blockers: &[&Value]) -> Value {
    let (status, body) = create(
        s,
        json!({"project_id": project, "title": "Builds on it", "brief": super::READY,
            "deliverables": super::command(), "blocked_by": blockers}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["data"]["id"].clone();
    let (status, body) = update(s, &id, json!({"status": "todo"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    id
}

/// The copies made under task `id`'s reserved name so far: one per start that went through.
async fn copies(project: i64, id: &Value) -> usize {
    let Some(name) = reserved(id).await else {
        return 0;
    };
    usize::from(
        db::instances::by_name(project, &name)
            .await
            .unwrap()
            .is_some(),
    )
}

/// Asserts that task `id` waits for `blockers`, with no Instance and no queue place, and is not flagged.
async fn waits_for(s: &TestState, project: i64, id: &Value, blockers: &[&Value]) {
    let shown = show(s, id).await;
    assert_eq!(shown["status"], "todo", "{shown}");
    assert_eq!(shown["start_waiting"]["code"], BLOCKED, "{shown}");
    assert_eq!(
        shown["start_waiting"]["blocker_ids"],
        json!(blockers),
        "{shown}"
    );
    assert_eq!(shown["start_waiting"]["position"], Value::Null, "{shown}");
    assert_eq!(shown["instance_id"], Value::Null, "{shown}");
    assert_eq!(shown["needs_attention"], false, "{shown}");
    assert_eq!(copies(project, id).await, 0, "no copy while blocked");
    let (host, slot, queued): (Option<String>, Option<String>, Option<String>) = {
        let row =
            db::sql("SELECT host, slot_taken_at, queued_at FROM task_instances WHERE task_id = ?1")
                .unwrap()
                .bind(id.as_i64().unwrap())
                .select_one()
                .await
                .unwrap()
                .unwrap();
        (
            row.try_get(0).unwrap(),
            row.try_get(1).unwrap(),
            row.try_get(2).unwrap(),
        )
    };
    assert_eq!((host, slot, queued), (None, None, None));
}

/// Completes `blocker` the way `task:complete` does after its merge at `merge`.
async fn complete(app: &Application, s: &TestState, blocker: &Value, merge: &str) {
    db::sql(
        "UPDATE tasks SET status = 'waiting_for_review', merged_at = ?2, merge_commit_sha = ?3 WHERE id = ?1",
    )
    .unwrap()
    .bind(blocker.as_i64().unwrap())
    .bind(db::ts(chrono::Utc::now()))
    .bind(merge)
    .statement()
    .await
    .unwrap();
    let (status, body) = call(s, Method::POST, &format!("{T}/{blocker}/complete"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(app, &body["data"], "tasks.complete").await;
    assert_eq!(
        done.status,
        orbit_extension::OperationStatus::Succeeded,
        "{done:?}"
    );
    crate::extensions::settle_background().await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_manual_start_of_a_blocked_task_waits_and_a_cancel_ends_it(app: Application) {
    let s = state(&app).await;
    let (_, project) = waiting_fixture(&s, "manual", 7000).await;
    let blocker = backlog_task(&s, project).await;
    let id = blocked(&s, project, &[&blocker]).await;
    crate::extensions::settle_background().await;
    // Entering `todo` held the start without an Operation.
    assert_eq!(provisions().await, 0);
    waits_for(&s, project, &id, &[&blocker]).await;

    // `task:start` waits too: its Operation succeeds with the wait and records no failure.
    let result = start_task(&app, &s, &id, None).await;
    assert_eq!(result["waiting"]["code"], BLOCKED, "{result}");
    waits_for(&s, project, &id, &[&blocker]).await;
    let shown = show(&s, &id).await;
    assert_eq!(
        shown["blocked_by"],
        json!([{"id": blocker, "project_id": project, "status": "backlog"}])
    );
    // A change other than `blocked_by` is refused while the start waits.
    let (status, body) = update(&s, &id, json!({"title": "New"})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "tasks.provisioning")
    );

    // `task:cancel` ends the waiting start as any waiting start.
    let (status, body) = call(&s, Method::POST, &format!("{T}/{id}/cancel"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    lifecycle_done(&app, &body["data"], "tasks.cancel").await;
    assert_eq!(show(&s, &id).await["status"], "cancelled");
    assert_eq!(reserved(&id).await, None);
    assert_eq!(copies(project, &id).await, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn wakes_and_both_start_queues_never_start_a_blocked_task_and_its_blocker_starts_it_once(
    app: Application,
) {
    let s = state(&app).await;
    let (default, project) = waiting_fixture(&s, "wakes", 7100).await;
    db::insert_node("nick", "10.44.0.20", &[], chrono::Utc::now())
        .await
        .unwrap();
    db::node_settings::set_platform("nick", "macos")
        .await
        .unwrap();
    let deploy = running_deploy(default).await;
    let blocker = backlog_task(&s, project).await;
    let id = blocked(&s, project, &[&blocker]).await;
    // An unblocked start waits for the same default.
    let free = todo_task(&s, project).await;
    start_task(&app, &s, &free, None).await;
    let before = provisions().await;

    // The default's refresh ends: only the unblocked start resumes.
    deploy_ends(default, &deploy, C2, true).await;
    task_settled(&app, &free).await;
    task_settled(&app, &id).await;
    assert_eq!(provisions().await, before + 1);
    assert_eq!(copies(project, &free).await, 1);
    waits_for(&s, project, &id, &[&blocker]).await;

    // Placed in the Linux capacity queue and then in a macOS host's queue, the blocked start is drained by neither.
    let task = id.as_i64().unwrap();
    let now = db::ts(chrono::Utc::now());
    for (host, code) in [
        (None, "instance.task_capacity_reached"),
        (Some("nick"), "instance.vm_limit_reached"),
    ] {
        db::sql(
            "UPDATE task_instances SET host = ?2, waiting_code = ?3, queued_at = ?4 WHERE task_id = ?1",
        )
        .unwrap()
        .bind(task)
        .bind(host)
        .bind(code)
        .bind(&now)
        .statement()
        .await
        .unwrap();
        orbit_gateway_core::extensions::linux_task_capacity_changed()
            .await
            .unwrap();
        orbit_gateway_core::extensions::vm_capacity_raised("nick")
            .await
            .unwrap();
        orbit_gateway_core::extensions::copy_admission_may_reopen(default)
            .await
            .unwrap();
        task_settled(&app, &id).await;
        crate::extensions::settle_background().await;
        assert_eq!(provisions().await, before + 1, "{code}");
        assert_eq!(copies(project, &id).await, 0, "{code}");
    }
    // The Gateway's start puts it back on its blockers.
    crate::extensions::reconcile_runtime("tasks").await;
    task_settled(&app, &id).await;
    waits_for(&s, project, &id, &[&blocker]).await;
    assert_eq!(provisions().await, before + 1);

    // Its blocker completes: the task starts once, from the default's seed that holds the merge.
    complete(&app, &s, &blocker, C2).await;
    task_settled(&app, &id).await;
    assert_eq!(provisions().await, before + 2);
    assert_eq!(copies(project, &id).await, 1);
    let started = last_provision().await;
    assert_eq!(started.input["task_id"], id, "{started:?}");
    // Nothing starts it again.
    complete(&app, &s, &blocker, C2).await;
    crate::extensions::reconcile_runtime("tasks").await;
    task_settled(&app, &id).await;
    assert_eq!(provisions().await, before + 2);
}

#[laravel::test(app = crate::app::testing)]
async fn a_gateway_restart_before_and_after_the_blocker_completes(app: Application) {
    let s = state(&app).await;
    let (_, project) = waiting_fixture(&s, "restart", 7200).await;
    // Another Project's blocker: only its completion counts.
    let other = db::sql(
        "INSERT INTO projects (name, slug, code, type, source_access, created_at, updated_at)
         VALUES ('other', 'other', 'OTH', 'generic', 'github_app', ?1, ?1) RETURNING id",
    )
    .unwrap()
    .bind(db::ts(chrono::Utc::now()))
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    let blocker = backlog_task(&s, other).await;
    let id = blocked(&s, project, &[&blocker]).await;

    // A restart before the blocker completes changes nothing.
    crate::extensions::reconcile_runtime("tasks").await;
    task_settled(&app, &id).await;
    assert_eq!(provisions().await, 0);
    waits_for(&s, project, &id, &[&blocker]).await;

    // The blocker completed while no Gateway listened: the next start releases the task once.
    db::sql("UPDATE tasks SET status = 'completed', ended_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(blocker.as_i64().unwrap())
        .bind(db::ts(chrono::Utc::now()))
        .statement()
        .await
        .unwrap();
    crate::extensions::reconcile_runtime("tasks").await;
    task_settled(&app, &id).await;
    assert_eq!(provisions().await, 1);
    assert_eq!(copies(project, &id).await, 1);
    crate::extensions::reconcile_runtime("tasks").await;
    task_settled(&app, &id).await;
    assert_eq!(provisions().await, 1);
}

#[laravel::test(app = crate::app::testing)]
async fn a_cancelled_blocker_flags_the_task_until_it_is_removed(app: Application) {
    let s = state(&app).await;
    let (_, project) = waiting_fixture(&s, "removed", 7300).await;
    let cancelled = backlog_task(&s, project).await;
    let pending = backlog_task(&s, project).await;
    let id = blocked(&s, project, &[&cancelled, &pending]).await;

    let (status, body) = call(&s, Method::POST, &format!("{T}/{cancelled}/cancel"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    lifecycle_done(&app, &body["data"], "tasks.cancel").await;
    crate::extensions::settle_background().await;
    let shown = show(&s, &id).await;
    assert_eq!(shown["attention"]["reason"], "blocker_ended", "{shown}");
    assert_eq!(shown["start_waiting"]["code"], BLOCKED);
    assert_eq!(copies(project, &id).await, 0);

    // Removing the cancelled blocker keeps the task waiting for the other one, unflagged.
    let (status, body) = update(&s, &id, json!({"blocked_by": [pending]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    crate::extensions::settle_background().await;
    waits_for(&s, project, &id, &[&pending]).await;
    // A refused list changes nothing.
    let (status, body) = update(&s, &id, json!({"blocked_by": [id]})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed")
    );

    // Clearing the list starts the task at once, once.
    let (status, body) = update(&s, &id, json!({"blocked_by": []})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    crate::extensions::settle_background().await;
    task_settled(&app, &id).await;
    assert_eq!(provisions().await, 1);
    assert_eq!(copies(project, &id).await, 1);
    assert_ne!(show(&s, &id).await["attention"]["reason"], "blocker_ended");
}

// ---- the starting commit, with a node that makes the copies ----

/// A Gateway whose node makes each copy from the commit in `commit` and removes copies, on GitHub through the App.
fn seed_app(commit: std::sync::Arc<std::sync::Mutex<&'static str>>) -> Application {
    crate::app::testing_mcp_with(move |state| {
        state.github_api = "https://api.github.test".into();
        let commit = std::sync::Arc::clone(&commit);
        let agent = crate::bus::fake::Agent::new(move |kind, _| {
            if kind == orbit_proto::action::INSTANCE_CREATE {
                let made = *commit.lock().unwrap();
                return Ok(json!({
                    "container": "c", "address": "10.44.0.31", "branch": "task", "commit": made,
                    "conn": {"environment_id": "env-task"},
                }));
            }
            Ok(json!({}))
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// A copy made from the default's previous seed lacks a same-Project blocker's merge: it is removed and the start waits
/// for a newer seed; the next copy, from a seed that holds the merge, passes the check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_seed_waits_for_a_newer_one_that_holds_every_merge() {
    use laravel::http::client;

    let token = |permissions: Value| {
        json!({
            "token": "ghs_read",
            "expires_at": (chrono::Utc::now() + chrono::Duration::minutes(59)).to_rfc3339(),
            "permissions": permissions,
        })
    };
    let commit = std::sync::Arc::new(std::sync::Mutex::new(C2));
    let app = seed_app(std::sync::Arc::clone(&commit));
    app.scope(async || {
        let (s, project, _) = super::wake_placing_gateway(&app).await;
        orbit_gateway_test_support::github::store_app(orbit_gateway_test_support::github::TEST_KEY)
            .await;
        let _http = client::fake()
            .with(
                "api.github.test/repos/acme/shop/installation",
                json!({"id": 8}),
            )
            .with(
                "api.github.test/app/installations/8/access_tokens",
                // The copy's source token, the compare's contents token, then the next copies' source tokens.
                client::sequence()
                    .push(token(
                        json!({"contents": "read", "pull_requests": "read", "metadata": "read"}),
                    ))
                    .push(token(json!({"contents": "read", "metadata": "read"})))
                    .push(token(
                        json!({"contents": "read", "pull_requests": "read", "metadata": "read"}),
                    ))
                    .push(token(
                        json!({"contents": "read", "pull_requests": "read", "metadata": "read"}),
                    )),
            )
            .with(
                "api.github.test/repos/acme/shop/compare/*",
                json!({"status": "behind", "base_commit": {"sha": C3}}),
            );
        let blocker = backlog_task(&s, project).await;
        let id = blocked(&s, project, &[&blocker]).await;
        // The blocker merged at C3; the default still hands out its seed from before the merge.
        complete(&app, &s, &blocker, C3).await;
        task_settled(&app, &id).await;
        let shown = show(&s, &id).await;
        assert_eq!(
            shown["start_waiting"]["code"], "tasks.base_behind_blockers",
            "{shown}"
        );
        assert_eq!(shown["instance_id"], Value::Null);
        assert_eq!(shown["needs_attention"], false, "{shown}");
        assert_eq!(copies(project, &id).await, 0, "the old copy was removed");
        assert_eq!(provisions().await, 1);

        // A newer seed that holds the merge: the next copy starts from it and passes the check.
        *commit.lock().unwrap() = C3;
        let default = db::instances::by_name(project, db::instances::DEFAULT)
            .await
            .unwrap()
            .unwrap();
        db::instances::set_seed(default.id, &format!("seed-{C3}"), C3, chrono::Utc::now())
            .await
            .unwrap();
        orbit_gateway_core::extensions::copy_admission_may_reopen(default.id)
            .await
            .unwrap();
        task_settled(&app, &id).await;
        assert_eq!(provisions().await, 2);
        let name = reserved(&id).await.unwrap();
        let copy = db::instances::by_name(project, &name).await.unwrap();
        let shown = show(&s, &id).await;
        // The copy passed the blocker check: what stopped it next is the model guard, which this Gateway's offline NATS
        // cannot write, never its blockers or its base.
        assert_eq!(shown["start_waiting"], Value::Null, "{shown}");
        assert_eq!(
            shown["attention"]["message"], "The task model guard could not be verified or changed.",
            "{shown}"
        );
        let copy = copy.expect("the second copy stays the task's");
        assert_eq!(copy.starting_commit.as_deref(), Some(C3));
    })
    .await;
}

/// `project:destroy` of the blocker's Project leaves the dependency unresolved for good: a new task that SQLite gives
/// the deleted blocker's ID, and its completion, never release the task that waits.
#[laravel::test(app = crate::app::testing)]
async fn a_blocker_deleted_with_its_project_never_releases_through_a_reused_id(app: Application) {
    let s = state(&app).await;
    let (_, project) = waiting_fixture(&s, "deleted", 7400).await;
    let other = db::sql(
        "INSERT INTO projects (name, slug, code, type, source_access, created_at, updated_at)
         VALUES ('doomed', 'doomed', 'DOO', 'generic', 'github_app', ?1, ?1) RETURNING id",
    )
    .unwrap()
    .bind(db::ts(chrono::Utc::now()))
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    // The waiting task first, so the blocker holds the highest task ID.
    let id = backlog_task(&s, project).await;
    let blocker = backlog_task(&s, other).await;
    let (status, body) = update(&s, &id, json!({"blocked_by": [blocker]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = update(&s, &id, json!({"status": "todo"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(&s, Method::POST, &format!("{T}/{blocker}/cancel"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    lifecycle_done(&app, &body["data"], "tasks.cancel").await;
    let (status, body) = call(&s, Method::DELETE, "/api/v1/projects/doomed", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    crate::extensions::settle_background().await;

    // An unrelated task takes the deleted blocker's ID and completes.
    let reused = backlog_task(&s, project).await;
    assert_eq!(
        reused, blocker,
        "the new task reuses the deleted blocker's ID"
    );
    complete(&app, &s, &reused, C2).await;
    crate::extensions::reconcile_runtime("tasks").await;
    task_settled(&app, &id).await;

    assert_eq!(provisions().await, 0, "the waiting task never starts");
    assert_eq!(copies(project, &id).await, 0);
    let shown = show(&s, &id).await;
    assert_eq!(shown["start_waiting"]["code"], BLOCKED, "{shown}");
    assert_eq!(shown["attention"]["reason"], "blocker_ended", "{shown}");
    assert_eq!(
        shown["blocked_by"],
        json!([{"id": blocker, "project_id": null, "status": null}])
    );
}
