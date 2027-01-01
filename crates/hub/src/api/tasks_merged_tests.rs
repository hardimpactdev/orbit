//! A merged pull request ends its task (`task/publish-and-merge`), over the signed GitHub webhook with a fake node:
//! - whoever merged it, at a head other than the recorded publication, and only once when GitHub
//!   delivers the event twice; nothing is published, and a `publish_failed` flag is cleared by the end;
//! - a task checkout at the recorded publication ends cleanly, although Conn Server counts the commits Orbit pushed from
//!   Hub as unpushed;
//! - a parked task instance is destroyed without waking or reading work. On an awake task, unsaved work keeps the
//!   Instance and flags `unsaved_work` until `task:complete` with `force: true`; a park or a wake in flight holds the end
//!   off, and the end runs once the hold is over;
//! - a teardown that fails flags `cleanup_failed`, `task:cancel` is refused, and `task:complete` retries only the
//!   cleanup, keeping `merged_at`;
//! - Hub start ends a task whose merge was recorded and whose end never ran;
//! - a pull request merged into another branch than the default records nothing, also across a Hub start;
//! - a task still at work when its pull request merges is not stopped: the merge is held, flagged, and ends with
//!   `task:complete`; merged into the default branch at its recorded publication, it ends at once;
//! - a macOS task frees its VM slot, and the host's oldest queued start asks for its copy.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use hmac::{Hmac, Mac};
use laravel::Application;
use laravel::testing::MakesHttpRequests as _;
use orbit_hub_test_support::github::{TEST_KEY, store_app_with_secret};
use orbit_proto::{ActionError, action, rpc};
use serde_json::{Value, json};
use sha2::Sha256;

use super::runner::{
    MAC, branch_from_main, creates, node, runner, set_project_runner, start, todo, vm_made,
};
use super::{T, lifecycle_done, ready, show};
use crate::api::tests::{TestState, call};
use crate::bus::{Bus, fake::Agent};
use crate::db::{self, instances};

const NODE: &str = "merge-node";
const SECRET: &str = "whsec-tasks-merged-0123456789abcdef";
/// The task's recorded publication.
const RECORDED: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
/// The head the pull request merged at: a branch repaired by hand.
const MERGED: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
/// A later approval whose publication never got recorded (live task #114).
const APPROVED: &str = "cccccccccccccccccccccccccccccccccccccccc";
const PR: u64 = 304;

/// Conn Server's unsaved-work answer for a task checkout with an untracked file and an unpushed commit.
fn dirty_work() -> Value {
    json!({
        "readAt": "2026-12-18T10:00:00.000Z", "state": "dirty", "truncated": false,
        "checkouts": [{
            "path": orbit_proto::INSTANCE_WORKSPACE, "projectId": "p1", "threadIds": [], "reason": null,
            "work": {
                "state": "dirty", "branch": "task", "headCommit": MERGED, "hasRemote": true,
                "hasUpstream": true, "aheadOfUpstream": 1, "behindUpstream": 0, "stashes": 0,
                "unpushed": {"count": 1, "head": 1, "branches": [{"name": "task", "count": 1}],
                             "commits": [{"sha": MERGED, "subject": "wip"}], "truncated": false},
                "uncommitted": {"files": 1, "insertions": 0, "deletions": 0,
                                "paths": ["notes.txt"], "truncated": false}
            }
        }]
    })
}

/// Conn Server's unsaved-work answer for a clean task checkout at [`RECORDED`] on its task branch: Orbit pushed the branch
/// from Hub, so the guest has no remote-tracking ref for it and Conn Server counts its four commits as unpushed.
fn published_work() -> Value {
    json!({
        "readAt": "2026-12-18T10:00:00.000Z", "state": "dirty", "truncated": false,
        "checkouts": [{
            "path": orbit_proto::INSTANCE_WORKSPACE, "projectId": "p1", "threadIds": [], "reason": null,
            "work": {
                "state": "dirty", "branch": "task", "headCommit": RECORDED, "hasRemote": true,
                "hasUpstream": false, "aheadOfUpstream": 0, "behindUpstream": 0, "stashes": 0,
                "unpushed": {"count": 4, "head": 4, "branches": [{"name": "task", "count": 4}],
                             "commits": [{"sha": RECORDED, "subject": "Fix checkout"}], "truncated": false},
                "uncommitted": {"files": 0, "insertions": 0, "deletions": 0, "paths": [], "truncated": false}
            }
        }]
    })
}

fn order(destroy_fails: &AtomicBool, kind: &str) -> Result<Value, ActionError> {
    order_with(destroy_fails, &AtomicBool::new(false), kind)
}

/// [`order`], with Conn Server reporting unsaved work in the task checkout while `dirty` is set.
fn order_with(
    destroy_fails: &AtomicBool,
    dirty: &AtomicBool,
    kind: &str,
) -> Result<Value, ActionError> {
    match kind {
        rpc::kind::TASK_WORK if dirty.load(Ordering::SeqCst) => Ok(dirty_work()),
        action::INSTANCE_DESTROY if destroy_fails.load(Ordering::SeqCst) => Err(
            ActionError::from_parts("the container is still there".into(), None, None),
        ),
        action::INSTANCE_DESTROY => Ok(json!({"removed": true})),
        action::INSTANCE_SLEEP_FROZEN => Ok(json!({"sleep": "frozen", "plan": "ready"})),
        action::INSTANCE_WAKE => {
            Ok(json!({"wake": "resumed", "restore": "complete", "automatic_sleep": true}))
        }
        rpc::kind::TASK_METRICS => Ok(json!({"usage": {"Err": ""}, "line_diff": {"Err": ""}})),
        rpc::kind::TASK_TURN => panic!("a merged task sent an agent turn"),
        _ => Ok(json!({})),
    }
}

/// A test Hub whose node removes containers unless `destroy_fails` is set.
fn app_with(destroy_fails: Arc<AtomicBool>) -> Application {
    crate::app::testing_builder(move |state| {
        let fails = Arc::clone(&destroy_fails);
        let agent = Agent::new(move |kind, _| order(&fails, kind));
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
    .create()
}

fn app() -> Application {
    app_with(Arc::default())
}

/// A test Hub whose Conn Server reports unsaved work in the task checkout while `dirty` is set.
fn app_dirty(dirty: Arc<AtomicBool>) -> Application {
    crate::app::testing_builder(move |state| {
        let dirty = Arc::clone(&dirty);
        let agent = Agent::new(move |kind, _| order_with(&AtomicBool::new(false), &dirty, kind));
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
    .create()
}

/// A test Hub whose Conn Server reports [`published_work`].
fn app_published() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new(|kind, _| match kind {
            rpc::kind::TASK_WORK => Ok(published_work()),
            _ => order(&AtomicBool::new(false), kind),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// Delivers a signed `pull_request` `closed` event for [`PR`], merged at `head`.
async fn merged(s: &TestState, head: &str) -> Value {
    merged_into(s, head, None).await
}

/// [`merged`] into the base branch `base`, when the delivery names one.
async fn merged_into(s: &TestState, head: &str, base: Option<&str>) -> Value {
    let mut pull =
        json!({"number": PR, "head": {"sha": head}, "merged": true, "merged_at": Utc::now()});
    if let Some(base) = base {
        pull["base"] = json!({"ref": base, "sha": RECORDED});
    }
    let body = json!({
        "action": "closed",
        "repository": {"full_name": "acme/shop"},
        "pull_request": pull,
    })
    .to_string();
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    let signature = format!(
        "sha256={}",
        data_encoding::HEXLOWER.encode(&mac.finalize().into_bytes())
    );
    let response = tokio::time::timeout(
        Duration::from_secs(3),
        s.app
            .request(Method::POST, "/api/v1/github/webhook")
            .header("x-github-event", "pull_request")
            .header("x-hub-signature-256", signature)
            .header("content-type", "application/json")
            .body(body),
    )
    .await
    .expect("the webhook was answered at once");
    assert_eq!(
        response.status(),
        StatusCode::ACCEPTED,
        "{}",
        response.text()
    );
    serde_json::from_str(&response.text()).unwrap()
}

/// A Hub with Tasks, the Project `shop` on GitHub through the App with `auto_merge` enabled, and an online node.
async fn hub(app: &Application) -> (TestState, i64) {
    let (s, project) = ready(app).await;
    db::sql(
        "INSERT INTO task_project_settings (project_id, auto_merge, maintenance, updated_at)
         VALUES (?1, 'on', 'off', ?2)
         ON CONFLICT (project_id) DO UPDATE SET auto_merge = 'on', updated_at = excluded.updated_at",
    )
    .unwrap()
    .bind(project)
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    store_app_with_secret(TEST_KEY, Some(SECRET)).await;
    node(&s, NODE, "linux", true).await;
    (s, project)
}

/// A top-level task in `status` with its awake task instance on [`NODE`], published as [`PR`] at [`RECORDED`], whose
/// workflow holds the approval of `approved`.
async fn published(project: i64, status: &str, approved: &str) -> (i64, i64) {
    let now = Utc::now();
    let task: i64 = db::sql(
        "INSERT INTO tasks (project_id, number, title, brief, status, started_at, created_at, updated_at, objectives)
         VALUES (?1, ?5, 'Fix checkout', 'Fix it.', ?2, ?3, ?3, ?3, ?4) RETURNING id",
    )
    .unwrap()
    .bind(project)
    .bind(status)
    .bind(db::ts(now))
    .bind(super::review().to_string())
    .bind(crate::api::tests::next_task_number(project).await)
    .scalar()
    .await
    .unwrap()
    .unwrap();
    let name = format!("task-{task}-merged");
    let instance = instances::insert(
        &instances::NewInstance {
            project_id: project,
            node: NODE.into(),
            worker_node: None,
            name: name.clone(),
            branch: Some(name.clone()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    instances::restrict_guest(instance.id, instances::RestrictedGuestOwner::Task)
        .await
        .unwrap();
    instances::set_status(instance.id, "active", now)
        .await
        .unwrap();
    instances::set_container(
        instance.id,
        "instance-fixture",
        "10.44.0.30",
        &name,
        RECORDED,
        now,
    )
    .await
    .unwrap();
    db::sql("INSERT INTO task_instances (task_id, name, instance_id) VALUES (?1, ?2, ?3)")
        .unwrap()
        .bind(task)
        .bind(&name)
        .bind(instance.id)
        .statement()
        .await
        .unwrap();
    db::sql("INSERT INTO task_publications (task_id, pull_request, published_at) VALUES (?1, ?2, ?3)")
        .unwrap()
        .bind(task)
        .bind(json!({"number": PR, "url": format!("https://github.com/acme/shop/pull/{PR}"), "commit": RECORDED}).to_string())
        .bind(db::ts(now))
        .statement()
        .await
        .unwrap();
    db::sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)")
        .unwrap()
        .bind(task)
        .bind(
            json!({
                "work": task,
                "orchestration": {"implementer_agent": "per_subtask", "reviewer_agent": "per_task_group"},
                // Its handoff found nothing beside the approved commit.
                "only_work": approved,
                "step": {"Approved": approved}
            })
            .to_string(),
        )
        .statement()
        .await
        .unwrap();
    (task, instance.id)
}

async fn flag(task: i64, reason: &str, message: &str) {
    db::sql(
        "UPDATE tasks SET attention_reason = ?2, attention_message = ?3, attention_since = ?4 WHERE id = ?1",
    )
    .unwrap()
    .bind(task)
    .bind(reason)
    .bind(message)
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
}

/// Waits until `check` holds for the task as `task:show` shows it, and answers it.
async fn shown_until(s: &TestState, task: i64, check: impl Fn(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let shown = show(s, &json!(task)).await;
        if check(&shown) {
            return shown;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the task never reached the expected state: {shown}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn completed(s: &TestState, task: i64) -> Value {
    let shown = shown_until(s, task, |shown| {
        shown["status"] == "completed" && shown["instance_id"].is_null()
    })
    .await;
    assert_eq!(shown["attention"], Value::Null, "{shown}");
    assert_eq!(shown["needs_attention"], false, "{shown}");
    assert_eq!(shown["instance_id"], Value::Null, "{shown}");
    shown
}

async fn attention(s: &TestState, task: i64, reason: &str) -> Value {
    shown_until(s, task, |shown| shown["attention"]["reason"] == reason).await
}

async fn operations(kind: &str) -> Vec<db::Status> {
    let mut statuses = Vec::new();
    for id in db::sql("SELECT id FROM operations WHERE kind = ?1 ORDER BY rowid")
        .unwrap()
        .bind(kind)
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get::<String>(0).unwrap())
    {
        statuses.push(
            db::get_operation(id.parse().unwrap())
                .await
                .unwrap()
                .unwrap()
                .status,
        );
    }
    statuses
}

async fn merged_at(task: i64) -> Option<String> {
    db::sql("SELECT merged_at FROM tasks WHERE id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<Option<String>>()
        .await
        .unwrap()
        .flatten()
}

fn node_runs(s: &TestState, kind: &str) -> usize {
    s.bus
        .agent()
        .unwrap()
        .runs()
        .iter()
        .filter(|run| run.kind == kind)
        .count()
}

/// Parks the waiting task through Hub start, letting the node finish the sleep at once.
async fn parked(s: &TestState, instance: i64) {
    crate::extensions::reconcile_runtime("tasks").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while instances::get(instance).await.unwrap().unwrap().power != instances::power::ASLEEP {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the task never parked"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(node_runs(s, action::INSTANCE_SLEEP_FROZEN), 1);
}

/// Live task #114: a merge round's approval never became the recorded publication, so the task is flagged
/// `publish_failed`, and a person merged the pull request at a newer head. The signed webhook ends the
/// task without publishing anything, and GitHub's second delivery of the event changes nothing.
#[laravel::test(app = app)]
async fn a_merged_pull_request_ends_its_task_whoever_merged_it_and_at_any_head(app: Application) {
    let (s, project) = hub(&app).await;
    let (task, instance) = published(project, "waiting_for_review", APPROVED).await;
    flag(
        task,
        "publish_failed",
        "The pull request does not point to the reviewed commit.",
    )
    .await;

    let answer = merged(&s, MERGED).await;
    assert_eq!(answer["data"]["event"], "pull_request", "{answer}");
    let shown = completed(&s, task).await;
    assert!(merged_at(task).await.is_some());
    assert!(shown["ended_at"].is_string(), "{shown}");
    assert!(instances::get(instance).await.unwrap().is_none());
    assert_eq!(operations("tasks.complete").await, [db::Status::Succeeded]);
    for step in ["tasks.sync", "tasks.publish", "tasks.pr_ready"] {
        assert!(operations(step).await.is_empty(), "{step}");
    }

    merged(&s, MERGED).await;
    crate::extensions::settle_background().await;
    assert_eq!(operations("tasks.complete").await, [db::Status::Succeeded]);
    assert_eq!(show(&s, &json!(task)).await["status"], "completed");
}

/// A merged, parked task needs no task wake or guest read, even across a Hub restart.
#[laravel::test(app = app)]
async fn a_merge_removes_a_parked_task_without_waking_or_reading_work(app: Application) {
    let (s, project) = hub(&app).await;
    let (task, instance) = published(project, "waiting_for_review", RECORDED).await;
    parked(&s, instance).await;
    for _ in 0..3 {
        show(&s, &json!(task)).await;
    }
    assert_eq!(node_runs(&s, action::INSTANCE_WAKE), 0);

    merged(&s, MERGED).await;
    completed(&s, task).await;
    assert!(instances::get(instance).await.unwrap().is_none());
    assert_eq!(node_runs(&s, action::INSTANCE_WAKE), 0);
    assert_eq!(node_runs(&s, rpc::kind::TASK_WORK), 0);
    assert!(operations("tasks.wake").await.is_empty());
    assert_eq!(operations("tasks.complete").await, [db::Status::Succeeded]);
    // Hub start finds the task ended: no second wake.
    crate::extensions::reconcile_runtime("tasks").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(node_runs(&s, action::INSTANCE_WAKE), 0);
}

/// Live tasks #587 and #594: the task checkout is clean at the recorded publication, but Conn Server reads the commits
/// Orbit pushed from Hub as unpushed and the checkout as dirty. The merge ends the task and removes the Instance.
#[laravel::test(app = app_published)]
async fn a_merge_removes_a_task_instance_at_its_published_commit(app: Application) {
    let (s, project) = hub(&app).await;
    let (task, instance) = published(project, "waiting_for_review", RECORDED).await;
    merged(&s, RECORDED).await;
    completed(&s, task).await;
    assert!(instances::get(instance).await.unwrap().is_none());
    assert_eq!(node_runs(&s, rpc::kind::TASK_WORK), 1);
    assert_eq!(node_runs(&s, action::INSTANCE_DESTROY), 1);
    assert_eq!(operations("tasks.complete").await, [db::Status::Succeeded]);
}

/// Unsaved work in the task checkout keeps the Instance and flags `unsaved_work`; `task:complete` with `force: true`
/// removes it, records `force` in its Operation's input and warns in its result. An empty body stays valid.
#[tokio::test]
async fn a_merge_keeps_a_task_instance_with_unsaved_work() {
    let dirty = Arc::new(AtomicBool::new(true));
    let app = app_dirty(Arc::clone(&dirty));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let (task, instance) = published(project, "waiting_for_review", RECORDED).await;
        merged(&s, MERGED).await;
        let shown = attention(&s, task, "unsaved_work").await;
        assert_eq!(shown["status"], "waiting_for_review", "{shown}");
        assert_eq!(shown["needs_attention"], true, "{shown}");
        let message = shown["attention"]["message"].as_str().unwrap();
        for needle in ["notes.txt", "1 unpushed commit(s)", "force: true"] {
            assert!(message.contains(needle), "{needle:?} in {message}");
        }
        assert!(instances::get(instance).await.unwrap().is_some());
        assert_eq!(node_runs(&s, action::INSTANCE_DESTROY), 0);
        assert_eq!(node_runs(&s, action::INSTANCE_WAKE), 0);
        assert_eq!(operations("tasks.complete").await, [db::Status::Failed]);

        // An empty body runs the same check: still held.
        let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/complete"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = lifecycle_done(&app, &body["data"], "tasks.complete").await;
        assert_eq!(
            done.status,
            orbit_extension::OperationStatus::Failed,
            "{done:?}"
        );
        assert_eq!(
            done.error_code.as_deref(),
            Some("tasks.unsaved_work"),
            "{done:?}"
        );
        assert!(instances::get(instance).await.unwrap().is_some());

        // A body other than an optional boolean force is refused before anything starts.
        let (status, body) = call(
            &s,
            Method::POST,
            &format!("{T}/{task}/complete"),
            Some(json!({"force": "yes"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        let (status, body) = call(
            &s,
            Method::POST,
            &format!("{T}/{task}/complete"),
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["data"]["id"].as_str().unwrap().to_owned();
        let done = lifecycle_done(&app, &body["data"], "tasks.complete").await;
        assert_eq!(
            done.status,
            orbit_extension::OperationStatus::Succeeded,
            "{done:?}"
        );
        completed(&s, task).await;
        assert!(instances::get(instance).await.unwrap().is_none());
        let (params, result): (String, Option<String>) = {
            let row = db::sql("SELECT params, result FROM operations WHERE id = ?1")
                .unwrap()
                .bind(&id)
                .select_one()
                .await
                .unwrap()
                .unwrap();
            (row.try_get(0).unwrap(), row.try_get(1).unwrap())
        };
        let params: Value = serde_json::from_str(&params).unwrap();
        assert_eq!(params["force"], true, "{params}");
        let result: Value = serde_json::from_str(&result.unwrap()).unwrap();
        assert_eq!(result["force"], true, "{result}");
        assert!(
            result["warning"]
                .as_str()
                .unwrap()
                .contains("unsaved-work check"),
            "{result}"
        );
    })
    .await;
}

/// A merge that comes while the node freezes the task instance is answered at once. The sleep holds the Instance, so
/// its work cannot be read: the end asks for its one safety wake, which waits for the sleep, wakes the task instance,
/// reads its work and ends the task. The end of the park waits for that wake and wakes nothing more.
#[laravel::test(app = app)]
async fn a_merge_during_a_park_ends_the_task_once_the_sleep_ends(app: Application) {
    let (s, project) = hub(&app).await;
    let (task, instance) = published(project, "waiting_for_review", RECORDED).await;
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::INSTANCE_SLEEP_FROZEN);
    crate::extensions::reconcile_runtime("tasks").await;
    agent.wait_for_held_receipt().await;

    merged(&s, MERGED).await;
    let shown = shown_until(&s, task, |shown| shown["hub"]["instance_state"] == "waking").await;
    assert_eq!(shown["status"], "waiting_for_review", "{shown}");
    assert_eq!(shown["attention"], Value::Null, "{shown}");

    s.bus.release_held();
    completed(&s, task).await;
    assert!(instances::get(instance).await.unwrap().is_none());
    assert_eq!(operations("tasks.wake").await, [db::Status::Succeeded]);
    assert_eq!(node_runs(&s, action::INSTANCE_WAKE), 1);
    assert_eq!(node_runs(&s, rpc::kind::TASK_WORK), 1);
}

/// A merge that comes while a wake holds the task instance: the end waits for that wake instead of starting its own,
/// and the wake's end runs it, reading the awake task instance's work. One wake runs in all.
#[laravel::test(app = app)]
async fn a_merge_during_a_wake_ends_the_task_once_the_wake_ends(app: Application) {
    let (s, project) = hub(&app).await;
    let (task, instance) = published(project, "waiting_for_review", RECORDED).await;
    parked(&s, instance).await;
    // A step asked for the wake before a restart; Hub start runs it again.
    db::sql("UPDATE task_instances SET wake_requested_at = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::INSTANCE_WAKE);
    crate::extensions::reconcile_runtime("tasks").await;
    agent.wait_for_held_receipt().await;

    merged(&s, MERGED).await;
    let shown = shown_until(&s, task, |shown| shown["hub"]["instance_state"] == "waking").await;
    assert_eq!(shown["attention"], Value::Null, "{shown}");
    assert!(merged_at(task).await.is_some());

    s.bus.release_held();
    completed(&s, task).await;
    assert!(instances::get(instance).await.unwrap().is_none());
    assert_eq!(node_runs(&s, action::INSTANCE_WAKE), 1);
    assert_eq!(node_runs(&s, rpc::kind::TASK_WORK), 1);
}

/// A teardown that fails still commits `completed` immediately once the merge is confirmed, retains the Instance, and
/// flags `cleanup_failed`; `task:complete` retries only the cleanup.
#[tokio::test]
async fn a_teardown_that_fails_flags_cleanup_failed_and_task_complete_retries_it() {
    let destroy_fails = Arc::new(AtomicBool::new(true));
    let app = app_with(Arc::clone(&destroy_fails));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let (task, instance) = published(project, "waiting_for_review", APPROVED).await;
        merged(&s, MERGED).await;
        let shown = attention(&s, task, "cleanup_failed").await;
        assert_eq!(shown["status"], "completed", "{shown}");
        assert!(shown["ended_at"].is_string(), "{shown}");
        assert_eq!(shown["instance_id"], json!(instance), "{shown}");
        // The merge is the task's result: only `task:complete` retries its cleanup now.
        assert_eq!(
            shown["hub"]["available_actions"],
            json!(["complete"]),
            "{shown}"
        );
        let recorded = merged_at(task).await;
        assert!(recorded.is_some());
        assert_eq!(operations("tasks.complete").await, [db::Status::Failed]);
        for body in [None, Some(json!({"force": true}))] {
            let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/cancel"), body).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["error"]["code"], "tasks.not_cancellable", "{body}");
        }
        assert!(operations("tasks.cancel").await.is_empty());

        destroy_fails.store(false, Ordering::SeqCst);
        let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/complete"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = lifecycle_done(&app, &body["data"], "tasks.complete").await;
        assert_eq!(
            done.status,
            orbit_extension::OperationStatus::Succeeded,
            "{done:?}"
        );
        completed(&s, task).await;
        assert!(instances::get(instance).await.unwrap().is_none());
        assert_eq!(
            merged_at(task).await,
            recorded,
            "the retry keeps the recorded merge"
        );
        assert!(operations("tasks.sync").await.is_empty());
    })
    .await;
}

/// `task:complete` on a task whose pull request merged only cleans up: the #114 sequence of a stale record, a merged
/// pull request and a newer approval succeeds without a publication.
#[laravel::test(app = app)]
async fn task_complete_on_a_merged_task_never_publishes(app: Application) {
    let (s, project) = hub(&app).await;
    let (task, instance) = published(project, "waiting_for_review", APPROVED).await;
    flag(task, "publish_failed", "tasks.pr_ready failed.").await;
    db::sql("UPDATE tasks SET merged_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(task)
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .unwrap();

    let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/complete"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(&app, &body["data"], "tasks.complete").await;
    assert_eq!(
        done.status,
        orbit_extension::OperationStatus::Succeeded,
        "{done:?}"
    );
    completed(&s, task).await;
    assert!(instances::get(instance).await.unwrap().is_none());
    for step in ["tasks.sync", "tasks.publish", "tasks.pr_ready"] {
        assert!(operations(step).await.is_empty(), "{step}");
    }
}

/// `task:show` offers `start` on an approval flagged `publish_failed`, which `task:start` retries; a conflict round's
/// `publish_failed`, which only `task:resolve-conflicts` retries, offers no `start` and `task:start` refuses it.
#[laravel::test(app = app)]
async fn publish_failed_offers_start_outside_a_conflict_round(app: Application) {
    let (s, project) = hub(&app).await;
    let (task, _) = published(project, "waiting_for_review", APPROVED).await;
    flag(task, "publish_failed", "tasks.pr_ready failed.").await;
    let actions = |shown: &Value| shown["hub"]["available_actions"].clone();
    let shown = show(&s, &json!(task)).await;
    assert_eq!(
        actions(&shown),
        json!(["start", "complete", "cancel"]),
        "{shown}"
    );

    db::sql("UPDATE task_workflows SET state = json_set(state, '$.merge_round', json(?2)) WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .bind(json!({"head": RECORDED, "base": MERGED, "base_branch": "main"}).to_string())
        .statement()
        .await
        .unwrap();
    let shown = show(&s, &json!(task)).await;
    assert_eq!(actions(&shown), json!(["complete", "cancel"]), "{shown}");
    let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/start"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "tasks.not_ready", "{body}");
}

/// Hub start ends a task whose merge was recorded but whose end never ran (the Hub stopped in between).
#[laravel::test(app = app)]
async fn hub_start_ends_a_task_whose_merge_was_recorded(app: Application) {
    let (s, project) = hub(&app).await;
    let (task, instance) = published(project, "waiting_for_review", RECORDED).await;
    db::sql("UPDATE tasks SET merged_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(task)
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .unwrap();

    crate::extensions::reconcile_runtime("tasks").await;
    completed(&s, task).await;
    assert!(instances::get(instance).await.unwrap().is_none());
    assert_eq!(operations("tasks.complete").await, [db::Status::Succeeded]);
    assert_eq!(node_runs(&s, action::INSTANCE_SLEEP_FROZEN), 0);
}

/// Wake recovery runs before merge reconciliation. A completion queued across a restart
/// still finishes parked and serves its park snapshot through the Hub.
#[tokio::test]
async fn hub_start_finishes_a_queued_parked_merge_without_admitting_the_wake() {
    let app = app_capture(false);
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let (task, instance) = published(project, "waiting_for_review", RECORDED).await;
        capture_fixture(task, instance).await;
        parked(&s, instance).await;
        crate::extensions::settle_background().await;
        assert_eq!(node_runs(&s, rpc::kind::TASK_HISTORY), 1);

        for statement in [
            "UPDATE tasks SET merged_at = ?2 WHERE id = ?1",
            "UPDATE task_instances SET teardown_end = 'complete', safety_wake_complete_at = ?2,
             wake_requested_at = ?2 WHERE task_id = ?1",
        ] {
            db::sql(statement)
                .unwrap()
                .bind(task)
                .bind(db::ts(Utc::now()))
                .statement()
                .await
                .unwrap();
        }
        crate::extensions::reconcile_runtime("tasks").await;
        completed(&s, task).await;
        crate::extensions::settle_background().await;
        assert_eq!(operations("tasks.complete").await, [db::Status::Succeeded]);
        assert!(operations("tasks.wake").await.is_empty());
        assert_eq!(node_runs(&s, action::INSTANCE_WAKE), 0);
        assert_eq!(node_runs(&s, rpc::kind::TASK_WORK), 0);
        assert_eq!(node_runs(&s, rpc::kind::TASK_HISTORY), 1);
        let (status, body) = call(&s, Method::GET, &format!("{T}/{task}/history"), None).await;
        assert_eq!(status, StatusCode::OK);
        let history = &body["data"]["attempts"][0]["history"];
        assert_eq!(history["messages"][0]["itemId"], "m1");
    })
    .await;
}

/// A pull request merged while its task is still at work: the agents are not stopped, the merge is held and flagged,
/// Hub start leaves it held, and `task:complete` ends it.
#[laravel::test(app = app)]
async fn a_merge_while_the_task_runs_is_held_for_the_operator(app: Application) {
    let (s, project) = hub(&app).await;
    let (task, instance) = published(project, "running", RECORDED).await;

    merged(&s, MERGED).await;
    let shown = attention(&s, task, "pull_request_merged").await;
    assert_eq!(shown["status"], "running", "{shown}");
    assert!(
        shown["hub"]["available_actions"]
            .as_array()
            .unwrap()
            .contains(&json!("complete")),
        "{shown}"
    );
    crate::extensions::reconcile_runtime("tasks").await;
    crate::extensions::settle_background().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(show(&s, &json!(task)).await["status"], "running");
    assert!(instances::get(instance).await.unwrap().is_some());
    assert!(operations("tasks.complete").await.is_empty());
    assert_eq!(node_runs(&s, action::INSTANCE_DESTROY), 0);

    let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/complete"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(&app, &body["data"], "tasks.complete").await;
    assert_eq!(
        done.status,
        orbit_extension::OperationStatus::Succeeded,
        "{done:?}"
    );
    completed(&s, task).await;
}

/// A pull request merged into the default branch at the task's recorded publication while the task is still at work
/// ends it at once: the reviewed commit is what landed, so nothing is left for its round to publish.
#[laravel::test(app = app)]
async fn a_merge_of_the_published_head_ends_a_task_still_at_work(app: Application) {
    let (s, project) = hub(&app).await;
    branch_from_main().await;
    let (task, instance) = published(project, "running", RECORDED).await;

    merged_into(&s, RECORDED, Some("main")).await;
    completed(&s, task).await;
    assert!(merged_at(task).await.is_some());
    assert!(instances::get(instance).await.unwrap().is_none());
    assert_eq!(operations("tasks.complete").await, [db::Status::Succeeded]);
}

/// Merged into the default branch at a head other than the recorded publication, a task still at work keeps the hold.
#[laravel::test(app = app)]
async fn a_merge_of_another_head_into_the_default_branch_holds_a_task_still_at_work(
    app: Application,
) {
    let (s, project) = hub(&app).await;
    branch_from_main().await;
    let (task, instance) = published(project, "reviewing", RECORDED).await;

    merged_into(&s, MERGED, Some("main")).await;
    let shown = attention(&s, task, "pull_request_merged").await;
    assert_eq!(shown["status"], "reviewing", "{shown}");
    assert!(merged_at(task).await.is_some());
    crate::extensions::settle_background().await;
    assert!(instances::get(instance).await.unwrap().is_some());
    assert!(operations("tasks.complete").await.is_empty());
}

/// A Hub restart after a held task's agents finished (its approval recorded, the end not run yet) ends it at start,
/// whether or not the hold's flag is still shown.
#[laravel::test(app = app)]
async fn hub_start_ends_a_held_task_whose_agents_finished(app: Application) {
    let (s, project) = hub(&app).await;
    let mut tasks = Vec::new();
    for flagged in [false, true] {
        let (task, instance) = published(project, "waiting_for_review", RECORDED).await;
        db::sql("UPDATE tasks SET merged_at = ?2, merge_held_at = ?2 WHERE id = ?1")
            .unwrap()
            .bind(task)
            .bind(db::ts(Utc::now()))
            .statement()
            .await
            .unwrap();
        if flagged {
            flag(
                task,
                "pull_request_merged",
                "The pull request merged while the task was still at work.",
            )
            .await;
        }
        tasks.push((task, instance));
    }

    crate::extensions::reconcile_runtime("tasks").await;
    for (task, instance) in tasks {
        completed(&s, task).await;
        assert!(instances::get(instance).await.unwrap().is_none());
    }
    assert_eq!(
        operations("tasks.complete").await,
        [db::Status::Succeeded, db::Status::Succeeded]
    );
}

/// A pull request merged into another branch than the Project's default (its base was retargeted) leaves the task as it
/// is, also across a Hub start; the same pull request merged into the default branch ends
/// it once.
#[laravel::test(app = app)]
async fn a_pull_request_merged_into_another_branch_leaves_the_task_open(app: Application) {
    let (s, project) = hub(&app).await;
    branch_from_main().await;
    let (task, instance) = published(project, "waiting_for_review", RECORDED).await;

    merged_into(&s, MERGED, Some("release")).await;
    crate::extensions::settle_background().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(merged_at(task).await.is_none());
    // Hub start ends every open task with a recorded merge: this one has none, so it only parks.
    parked(&s, instance).await;
    crate::extensions::settle_background().await;
    let shown = show(&s, &json!(task)).await;
    assert_eq!(shown["status"], "waiting_for_review", "{shown}");
    assert_eq!(shown["attention"], Value::Null, "{shown}");
    assert_eq!(shown["pull_request"]["number"], PR, "{shown}");
    assert!(merged_at(task).await.is_none());
    assert!(instances::get(instance).await.unwrap().is_some());
    assert!(operations("tasks.complete").await.is_empty());

    merged_into(&s, MERGED, Some("main")).await;
    completed(&s, task).await;
    assert!(merged_at(task).await.is_some());
    assert_eq!(operations("tasks.complete").await, [db::Status::Succeeded]);
    assert!(operations("tasks.wake").await.is_empty());
    assert_eq!(node_runs(&s, action::INSTANCE_WAKE), 0);
    assert_eq!(node_runs(&s, rpc::kind::TASK_WORK), 0);
}

/// The macOS node answers every clone; a merged task's end frees its VM slot.
fn mac_app() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new(|kind, params| match kind {
            action::INSTANCE_CREATE => Ok(vm_made(params)),
            rpc::kind::TASK_WORK => Ok(published_work()),
            _ => order(&AtomicBool::new(false), kind),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// A macOS task's merge frees its host's only VM slot, and the oldest queued start is admitted.
#[laravel::test(app = mac_app)]
async fn a_merged_macos_task_frees_its_vm_slot_for_the_queued_start(app: Application) {
    let (s, project) = ready(&app).await;
    store_app_with_secret(TEST_KEY, Some(SECRET)).await;
    branch_from_main().await;
    node(&s, MAC, "macos", true).await;
    let (status, body) = set_project_runner(&s, runner(MAC, "mac-base")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/nodes/{MAC}/settings"),
        Some(json!({"max_concurrent_vms": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (first, instance) = super::mac_binding(&s, project, MAC, "awake").await;
    let id = first.as_i64().unwrap();
    assert!(super::mac_slot(&first).await);
    db::sql("INSERT INTO task_publications (task_id, pull_request) VALUES (?1, ?2)")
        .unwrap()
        .bind(id)
        .bind(json!({"number": PR, "url": "https://github.com/acme/shop/pull/304", "commit": RECORDED}).to_string())
        .statement()
        .await
        .unwrap();

    let second = todo(&s, project, json!({})).await;
    let (status, body) = start(&s, &second).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    lifecycle_done(&app, &body["data"], "tasks.provision").await;
    assert_eq!(
        show(&s, &second["id"]).await["start_waiting"]["position"],
        1
    );
    assert!(creates(&s).is_empty());

    // Keep the queued clone's rollback destroy out of the merged task's teardown count.
    let host = app.resolve::<dyn orbit_extension::Host>().await;
    let queued = host.lock("tasks", &second["id"].to_string()).await.unwrap();
    merged(&s, MERGED).await;
    completed(&s, id).await;
    assert!(instances::get(instance).await.unwrap().is_none());
    assert_eq!(node_runs(&s, action::INSTANCE_DESTROY), 1);
    assert!(operations("instance.create").await.is_empty());
    drop(queued);
    // The end released the slot and woke the host's queue: the queued start was admitted and asked for its VM. The
    // fixture's GitHub App has no token endpoint, so that clone itself fails.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while operations("instance.create").await.is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the queued start was never admitted"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(operations("tasks.provision").await.len(), 2);
}

/// Delivers GitHub's signed webhook of `pull`, a pull request that closed.
async fn deliver_merge(s: &TestState, pull: Value) {
    let body = json!({
        "action": "closed",
        "repository": {"full_name": "acme/shop"},
        "pull_request": pull,
    })
    .to_string();
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    let signature = format!(
        "sha256={}",
        data_encoding::HEXLOWER.encode(&mac.finalize().into_bytes())
    );
    let response = s
        .app
        .request(Method::POST, "/api/v1/github/webhook")
        .header("x-github-event", "pull_request")
        .header("x-hub-signature-256", signature)
        .header("content-type", "application/json")
        .body(body)
        .await;
    assert_eq!(
        response.status(),
        StatusCode::ACCEPTED,
        "{}",
        response.text()
    );
}

/// A new development Instance of `project`.
async fn instance(project: i64, name: &str) -> i64 {
    instances::insert(
        &instances::NewInstance {
            project_id: project,
            node: NODE.into(),
            worker_node: None,
            name: name.into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: Default::default(),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .id
}

/// A new production Instance of `project`.
async fn production(project: i64) -> i64 {
    let instance = instance(project, "production").await;
    db::sql("UPDATE instances SET kind = 'production' WHERE id = ?1")
        .unwrap()
        .bind(instance)
        .statement()
        .await
        .unwrap();
    instance
}

/// A deploy of `instance` to `commit` that succeeds now, and its deployment.
async fn deploy(instance: i64, commit: &str) -> i64 {
    let now = Utc::now();
    let mut op = orbit_hub_core::operations::record(
        NODE,
        orbit_hub_core::operations::kinds::instances::DEPLOY,
        json!({"instance_id": instance}),
    )
    .await
    .unwrap();
    let operation = op.id.to_string();
    db::deployments::open(
        &db::deployments::Start {
            instance_id: instance,
            operation: &operation,
            kind: db::deployments::kind::DEPLOY,
            origin: db::deployments::origin::MANUAL,
            branch: Some("main"),
            commit: Some(commit),
            from_commit: None,
        },
        now,
    )
    .await
    .unwrap();
    db::deployments::finish(
        &operation,
        &db::deployments::Finish {
            succeeded: true,
            ..Default::default()
        },
        now,
    )
    .await
    .unwrap();
    op.status = db::Status::Succeeded;
    op.finished_at = Some(now);
    db::finish_operation(&op).await.unwrap();
    db::deployments::last_id(instance).await.unwrap()
}

/// The merge records GitHub's merge commit and still ends the task and removes its task Instance. Once the Project's
/// live Instance (its default, as it has no production Instance) verifies a release of that commit, `task:show` shows
/// the ended task deployed; a feature Instance deploying it changes nothing.
#[laravel::test(app = app)]
async fn a_live_release_of_the_merge_commit_shows_the_ended_task_deployed(app: Application) {
    const MERGE_COMMIT: &str = "dddddddddddddddddddddddddddddddddddddddd";
    let (s, project) = hub(&app).await;
    db::sql("UPDATE projects SET default_branch = 'main' WHERE id = ?1")
        .unwrap()
        .bind(project)
        .statement()
        .await
        .unwrap();
    let (task, _) = published(project, "waiting_for_review", RECORDED).await;
    let pull = json!({
        "number": PR, "head": {"sha": MERGED}, "base": {"ref": "main", "sha": RECORDED},
        "merged": true, "merged_at": Utc::now(), "merge_commit_sha": MERGE_COMMIT,
    });
    deliver_merge(&s, pull).await;
    let shown = completed(&s, task).await;
    assert_eq!(shown["merge_commit_sha"], MERGE_COMMIT, "{shown}");
    assert_eq!(shown["deployed_at"], Value::Null, "{shown}");
    assert_eq!(shown["deploy_outcome"], Value::Null, "{shown}");

    let deploy = async |name: &str| {
        let instance = instance(project, name).await;
        self::deploy(instance, MERGE_COMMIT).await
    };

    deploy("feature-x").await;
    crate::api::tests::admission_signals_settled(&app).await;
    assert_eq!(show(&s, &json!(task)).await["deploy_outcome"], Value::Null);

    let release = deploy("default").await;
    let shown = shown_until(&s, task, |shown| shown["deploy_outcome"] == "verified").await;
    assert_eq!(shown["deploy_commit"], MERGE_COMMIT, "{shown}");
    assert_eq!(
        shown["deploy_release_id"],
        format!("deployment:{release}"),
        "{shown}"
    );
    assert!(shown["deployed_at"].is_string(), "{shown}");
    assert_eq!(shown["instance_id"], Value::Null, "{shown}");
}

/// The Conn environment of the teardown capture tests' task instance, and their agent's thread.
const CAPTURE_ENV: &str = "env-capture";
const CAPTURE_THREAD: &str = "thread-capture";

/// A test Hub whose node answers `task.history` with one complete page of the agent's thread, or refuses it when
/// `history_fails`.
fn app_capture(history_fails: bool) -> Application {
    crate::app::testing_builder(move |state| {
        let agent = Agent::new(move |kind, params| match kind {
            rpc::kind::TASK_HISTORY if history_fails => Err(ActionError::from_parts(
                "conn.unavailable: Conn did not answer the task history request".into(),
                None,
                None,
            )),
            rpc::kind::TASK_HISTORY => {
                assert_eq!(params["thread_id"], CAPTURE_THREAD, "{params}");
                let item: orbit_proto::conn::HistoryItem = serde_json::from_value(json!({
                    "itemId": "m1", "runId": null, "type": "user_message", "role": "user",
                    "text": "Fix checkout", "attachmentCount": 0,
                }))
                .unwrap();
                Ok(serde_json::to_value(rpc::TaskHistoryReply {
                    version: orbit_proto::conn::TASK_HISTORY_VERSION,
                    thread_id: CAPTURE_THREAD.into(),
                    delegated_from: None,
                    status: rpc::TaskHistoryStatus::Complete,
                    reason: None,
                    items: vec![item],
                    omitted_items: 2,
                    oversized_items: Vec::new(),
                    export_next_cursor: None,
                    export_has_more: false,
                    children: Vec::new(),
                    children_next_cursor: None,
                    children_has_more: false,
                })
                .unwrap())
            }
            _ => order(&AtomicBool::new(false), kind),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
    .create()
}

/// Gives the task instance its Conn environment and the task an implementer with one recorded conversation; answers
/// the conversation's ID.
async fn capture_fixture(task: i64, instance: i64) -> i64 {
    let now = Utc::now();
    db::conn::reserve(instance, NODE, "127.0.0.1", (11100, 11101), now)
        .await
        .unwrap()
        .unwrap();
    db::conn::set_environment_id(instance, CAPTURE_ENV, now)
        .await
        .unwrap();
    let agent: i64 = db::sql(
        "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state,
                                  environment_id, conversation_id, created_at)
         VALUES (?1, ?1, 'implementer', 'per_task_group', 'codex', 'm', 'high', 'done', ?2, ?3, 't0') RETURNING id",
    )
    .unwrap()
    .bind(task)
    .bind(CAPTURE_ENV)
    .bind(CAPTURE_THREAD)
    .scalar()
    .await
    .unwrap()
    .unwrap();
    db::sql(
        "INSERT INTO task_agent_conversations (agent_id, environment_id, conversation_id, provider, model)
         VALUES (?1, ?2, ?3, 'codex', 'm') RETURNING id",
    )
    .unwrap()
    .bind(agent)
    .bind(CAPTURE_ENV)
    .bind(CAPTURE_THREAD)
    .scalar()
    .await
    .unwrap()
    .unwrap()
}

/// The stored capture of a conversation: status, reason and messages.
async fn captured(conversation: i64) -> (String, Option<String>, Value) {
    let rows = db::sql(
        "SELECT status, reason, messages FROM task_conversation_exports WHERE conversation_id = ?1",
    )
    .unwrap()
    .bind(conversation)
    .select()
    .await
    .unwrap();
    let row = rows.first().expect("the capture was stored");
    (
        row.try_get(0).unwrap(),
        row.try_get(1).unwrap(),
        serde_json::from_str(&row.try_get::<String>(2).unwrap()).unwrap(),
    )
}

/// The end of a merged task captures its agent's history over the node's sealed `task.history` call before the
/// destroy, and `task:history` shows it once the task instance is gone.
#[tokio::test]
async fn task_history_capture_of_a_merged_task_is_stored_before_the_destroy() {
    let app = app_capture(false);
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let (task, instance) = published(project, "waiting_for_review", RECORDED).await;
        let conversation = capture_fixture(task, instance).await;
        merged(&s, MERGED).await;
        completed(&s, task).await;
        assert!(instances::get(instance).await.unwrap().is_none());

        let runs = s.bus.agent().unwrap().runs();
        let read = runs
            .iter()
            .position(|run| run.kind == rpc::kind::TASK_HISTORY)
            .expect("the history was read");
        let destroyed = runs
            .iter()
            .position(|run| run.kind == action::INSTANCE_DESTROY)
            .unwrap();
        assert!(read < destroyed);
        assert_eq!(node_runs(&s, action::INSTANCE_WAKE), 0);
        let (status, reason, messages) = captured(conversation).await;
        assert_eq!((status.as_str(), reason), ("complete", None));
        assert_eq!(messages[0]["itemId"], "m1");
        assert_eq!(messages[0]["text"], "Fix checkout");

        let (status, body) = call(&s, Method::GET, &format!("{T}/{task}/history"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let history = &body["data"]["attempts"][0]["history"];
        assert_eq!(history["status"], "complete", "{body}");
        assert_eq!(history["messages"][0]["itemId"], "m1", "{body}");
        assert_eq!(history["tool_activity"]["omitted_items"], 2, "{body}");
    })
    .await;
}

/// `task:cancel` takes the last usage reading too, and a capture that fails is stored as unavailable without holding
/// the end.
#[tokio::test]
async fn task_history_capture_that_fails_never_holds_task_cancel() {
    let app = app_capture(true);
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let (task, instance) = published(project, "waiting_for_review", RECORDED).await;
        let conversation = capture_fixture(task, instance).await;
        // This fixture has no GitHub: a published pull request would hold the cancel (`tasks_merge::cancel` covers it).
        db::sql("DELETE FROM task_publications WHERE task_id = ?1")
            .unwrap()
            .bind(task)
            .statement()
            .await
            .unwrap();
        let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/cancel"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = lifecycle_done(&app, &body["data"], "tasks.cancel").await;
        assert_eq!(
            done.status,
            orbit_extension::OperationStatus::Succeeded,
            "{done:?}"
        );
        assert!(instances::get(instance).await.unwrap().is_none());
        assert!(
            node_runs(&s, rpc::kind::TASK_METRICS) >= 1,
            "Cancel reads the usage"
        );
        assert!(node_runs(&s, rpc::kind::TASK_HISTORY) >= 1);
        let (status, reason, messages) = captured(conversation).await;
        assert_eq!(status, "incomplete");
        assert!(reason.unwrap().starts_with("capture_unavailable"));
        assert_eq!(messages, json!([]));
    })
    .await;
}

// ---- dependants: released only once the blocker's end commits ----

/// A todo task of another Project that waits for `blocker`: only the blocker's completion counts across Projects.
async fn dependant(s: &TestState, blocker: i64) -> Value {
    let other = db::sql(
        "INSERT INTO projects (name, slug, code, type, source_access, created_at, updated_at)
         VALUES ('other', 'other', 'OTH', 'generic', 'github_app', ?1, ?1) RETURNING id",
    )
    .unwrap()
    .bind(db::ts(Utc::now()))
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    let (status, body) = super::create(
        s,
        json!({"project_id": other, "title": "Builds on it", "brief": super::READY,
            "objectives":super::command(), "blocked_by": [blocker]}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["data"]["id"].clone();
    let (status, body) = super::update(s, &id, json!({"status": "todo"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    id
}

/// Asserts `id` still waits for `blocker` and no start of it ran.
async fn still_blocked(s: &TestState, id: &Value, blocker: i64) {
    let shown = show(s, id).await;
    assert_eq!(shown["status"], "todo", "{shown}");
    assert_eq!(shown["start_waiting"]["code"], "tasks.blocked", "{shown}");
    assert_eq!(
        shown["start_waiting"]["blocker_ids"],
        json!([blocker]),
        "{shown}"
    );
    assert_eq!(super::provisions().await, 0);
}

/// A confirmed merge commits the blocker's `completed` status immediately and releases its dependant once, even when
/// asynchronous Instance cleanup fails; duplicate merges, the cleanup retry, and Hub restarts start nothing more.
#[tokio::test]
async fn a_merge_releases_its_dependants_only_once_the_blocker_completes() {
    let destroy_fails = Arc::new(AtomicBool::new(true));
    let app = app_with(Arc::clone(&destroy_fails));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let (task, instance) = published(project, "waiting_for_review", APPROVED).await;
        let id = dependant(&s, task).await;
        crate::extensions::settle_background().await;
        still_blocked(&s, &id, task).await;

        merged(&s, MERGED).await;
        let shown = attention(&s, task, "cleanup_failed").await;
        assert_eq!(shown["status"], "completed", "{shown}");
        assert_eq!(shown["instance_id"], json!(instance), "{shown}");
        crate::extensions::settle_background().await;
        crate::api::tests::task_settled(&app, &id).await;
        assert_eq!(super::provisions().await, 1, "the dependant started once");
        assert_ne!(
            show(&s, &id).await["start_waiting"]["code"],
            "tasks.blocked"
        );

        // GitHub delivers the merge again: nothing changes.
        merged(&s, MERGED).await;
        crate::extensions::settle_background().await;
        crate::api::tests::task_settled(&app, &id).await;
        assert_eq!(super::provisions().await, 1);

        // Retrying cleanup removes the Instance and starts nothing more.
        destroy_fails.store(false, Ordering::SeqCst);
        let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/complete"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        lifecycle_done(&app, &body["data"], "tasks.complete").await;
        completed(&s, task).await;
        assert!(instances::get(instance).await.unwrap().is_none());
        crate::extensions::settle_background().await;
        crate::api::tests::task_settled(&app, &id).await;
        assert_eq!(super::provisions().await, 1);

        // A late duplicate of the merge, and a Hub start, start nothing more.
        merged(&s, MERGED).await;
        crate::extensions::reconcile_runtime("tasks").await;
        crate::extensions::settle_background().await;
        crate::api::tests::task_settled(&app, &id).await;
        assert_eq!(super::provisions().await, 1);
    })
    .await;
}

/// A merge held while the blocker is still at work releases nothing; `task:complete` ends the blocker and starts the
/// dependant once.
#[laravel::test(app = app)]
async fn a_held_merge_keeps_dependants_waiting_until_the_blocker_completes(app: Application) {
    let (s, project) = hub(&app).await;
    let (task, _) = published(project, "running", APPROVED).await;
    let id = dependant(&s, task).await;
    merged(&s, MERGED).await;
    attention(&s, task, "pull_request_merged").await;
    crate::extensions::settle_background().await;
    still_blocked(&s, &id, task).await;

    let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/complete"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    lifecycle_done(&app, &body["data"], "tasks.complete").await;
    completed(&s, task).await;
    crate::extensions::settle_background().await;
    crate::api::tests::task_settled(&app, &id).await;
    assert_eq!(super::provisions().await, 1);
}

/// How many merges of `project` were counted on their way to production, and its succeeded and failed production deploys.
async fn counted(project: i64) -> (u64, [u64; 2]) {
    let all = db::counters::read().await.unwrap();
    let project = project.to_string();
    let merges = all.deliveries.iter().find(|one| one.labels[0] == project);
    let merges = merges.map_or(0, |one| one.cumulative[one.cumulative.len() - 1]);
    let deploys = ["succeeded", "failed"].map(|result| {
        let mut deploys = all.deploys.iter();
        let own = deploys.find(|one| one.labels == [project.as_str(), result]);
        own.map_or(0, |one| one.value)
    });
    (merges, deploys)
}

/// GitHub's delivery can leave out when the pull request merged. The task ends and is verified as ever, and the time of the
/// delivery is not taken for that of the merge: only the deploy counts.
#[laravel::test(app = app)]
async fn a_merge_without_its_time_is_deployed_and_measures_nothing(app: Application) {
    let (s, project) = hub(&app).await;
    db::sql("UPDATE projects SET default_branch = 'main' WHERE id = ?1")
        .unwrap()
        .bind(project)
        .statement()
        .await
        .unwrap();
    let instance = production(project).await;
    // With its time, after the deploys before it, a merge counts.
    for (digit, given, deploys, merges) in [
        ("1", "null", 1, 0),
        ("2", "missing", 2, 0),
        ("3", "time", 3, 1),
    ] {
        let commit = digit.repeat(40);
        let (task, _) = published(project, "waiting_for_review", RECORDED).await;
        let mut pull = json!({
            "number": PR, "head": {"sha": MERGED}, "base": {"ref": "main", "sha": RECORDED},
            "merged": true, "merge_commit_sha": commit,
        });
        match given {
            "null" => pull["merged_at"] = Value::Null,
            "time" => pull["merged_at"] = json!(Utc::now()),
            _ => assert!(pull.get("merged_at").is_none()),
        }
        deliver_merge(&s, pull).await;
        let shown = completed(&s, task).await;
        assert_eq!(shown["merge_commit_sha"], commit, "{shown}");
        assert!(shown["merged_at"].is_string(), "{shown}");
        let release = deploy(instance, &commit).await;
        crate::api::tests::admission_signals_settled(&app).await;
        let shown = show(&s, &json!(task)).await;
        assert_eq!(shown["deploy_outcome"], "verified", "{shown}");
        assert_eq!(shown["deploy_release_id"], format!("deployment:{release}"));
        assert_eq!(counted(project).await, (merges, [deploys, 0]), "{given}");
    }
}

/// GitHub gives the time of a merge only after its task completed and went live. The same merge then counts once, up to the
/// finish of that deploy, and neither the task nor GitHub hears of it.
#[laravel::test(app = app)]
async fn a_merge_time_after_the_task_completed_measures_it_once(app: Application) {
    let (s, project) = hub(&app).await;
    db::sql("UPDATE projects SET default_branch = 'main' WHERE id = ?1")
        .unwrap()
        .bind(project)
        .statement()
        .await
        .unwrap();
    let instance = production(project).await;
    let commit = "4".repeat(40);
    let merged_at = Utc::now();
    let pull = json!({
        "number": PR, "head": {"sha": MERGED}, "base": {"ref": "main", "sha": RECORDED},
        "merged": true, "merged_at": null, "merge_commit_sha": commit,
    });
    let (task, _) = published(project, "waiting_for_review", RECORDED).await;
    deliver_merge(&s, pull.clone()).await;
    completed(&s, task).await;
    let release = deploy(instance, &commit).await;
    crate::api::tests::admission_signals_settled(&app).await;
    let before = show(&s, &json!(task)).await;
    assert_eq!(before["deploy_outcome"], "verified", "{before}");
    assert_eq!(counted(project).await, (0, [1, 0]));

    let http = laravel::http::client::fake();
    let mut timed = pull;
    timed["merged_at"] = json!(merged_at);
    deliver_merge(&s, timed.clone()).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while counted(project).await.0 == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(counted(project).await, (1, [1, 0]));
    // The delivery and the release once more.
    deliver_merge(&s, timed).await;
    let operation: String = db::sql("SELECT operation FROM deployments WHERE id = ?1")
        .unwrap()
        .bind(release)
        .scalar()
        .await
        .unwrap()
        .unwrap();
    let kind = orbit_hub_core::operations::kinds::instances::DEPLOY;
    let event = db::deployments::settled(kind, &operation).await.unwrap();
    orbit_hub_core::extensions::spawn_deployment_settled(event.unwrap()).await;
    crate::api::tests::admission_signals_settled(&app).await;
    assert_eq!(counted(project).await, (1, [1, 0]));
    assert_eq!(http.sent().len(), 0);
    assert_eq!(show(&s, &json!(task)).await, before);

    let recorded: i64 = db::sql(
        "SELECT count(*) FROM task_first_releases f JOIN deployments d ON f.release_id = 'deployment:' || d.id
         WHERE d.id = ?1 AND f.merge_commit_sha = ?2 AND f.merged_at = ?3 AND f.released_at = d.finished_at",
    )
    .unwrap()
    .bind(release)
    .bind(&commit)
    .bind(db::ts(merged_at))
    .scalar()
    .await
    .unwrap()
    .unwrap();
    assert_eq!(recorded, 1);
}
