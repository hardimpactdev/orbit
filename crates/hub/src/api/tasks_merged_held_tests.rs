//! A pull request that merges while its task is still at work (`task/publish-and-merge`), driven end to end with the
//! fake Conn of the `task:request-changes` tests: the merge is held and flagged `pull_request_merged`, the flag stays
//! shown while the agents finish their round, and the reviewer's approval ends the task as `completed`.

use hmac::{Hmac, Mac};
use orbit_hub_test_support::github::{TEST_KEY, store_app_with_secret};
use sha2::Sha256;

use super::*;

const SECRET: &str = "whsec-tasks-merged-held-0123456789";
const PR: u64 = 305;

/// Records the task's publication as [`PR`], as an earlier round left it.
async fn publication(task: &Value) {
    db::sql("INSERT INTO task_publications (task_id, pull_request, published_at) VALUES (?1, ?2, ?3)")
        .unwrap()
        .bind(task.as_i64().unwrap())
        .bind(json!({"number": PR, "url": format!("https://github.com/acme/shop/pull/{PR}"), "commit": C1}).to_string())
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
}

/// Delivers a signed `pull_request` `closed` event for [`PR`], merged by a person.
async fn merged(s: &TestState) {
    let body = json!({
        "action": "closed",
        "repository": {"full_name": "acme/shop"},
        "pull_request": {"number": PR, "head": {"sha": C2}, "merged": true, "merged_at": Utc::now()},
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

async fn shown_until(s: &TestState, task: &Value, check: impl Fn(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let shown = show(s, task).await;
        if check(&shown) {
            return shown;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the task never reached the expected state: {shown}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

fn held(shown: &Value) -> bool {
    shown["attention"]["reason"] == "pull_request_merged"
}

/// A started task with its publication recorded, and the signed webhook ready.
async fn running(app: &Application) -> (TestState, Value, u64) {
    let (s, project) = hub(app).await;
    store_app_with_secret(TEST_KEY, Some(SECRET)).await;
    let task = create_unqueued(&s, json!({
        "project_id": project, "title": "Fix", "status": "todo", "brief": READY, "objectives":command(),
    }))
    .await["id"]
        .clone();
    let instance = started(app, &s, project, &task).await;
    publication(&task).await;
    (s, task, instance)
}

/// The reviewer approves; the held merge ends the task, its copy and its reservation go.
async fn approved_and_ended(
    s: &TestState,
    conn: &FakeConn,
    instance: u64,
    task: &Value,
    commit: &str,
    prior_exports: i64,
) {
    let review = conn.last();
    assert!(
        conn.thread(&review).starts_with("mcp:review:reviewer"),
        "{review}"
    );
    conn.finish(instance, &review, approval(commit)).await;
    let shown = shown_until(s, task, |shown| {
        shown["status"] == "completed" && shown["instance_id"].is_null()
    })
    .await;
    assert_eq!(shown["attention"], Value::Null, "{shown}");
    assert_eq!(shown["instance_id"], Value::Null, "{shown}");
    assert!(
        db::instances::get(i64::try_from(instance).unwrap())
            .await
            .unwrap()
            .is_none()
    );
    let reserved: i64 = db::sql("SELECT COUNT(*) FROM task_instances WHERE task_id = ?1")
        .unwrap()
        .bind(task.as_i64().unwrap())
        .scalar()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reserved, 0, "the task's reservation and slot are released");
    for step in ["tasks.sync", "tasks.publish", "tasks.pr_ready"] {
        let ran: i64 = db::sql("SELECT COUNT(*) FROM operations WHERE kind = ?1")
            .unwrap()
            .bind(step)
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ran,
            if step == "tasks.sync" {
                prior_exports
            } else {
                0
            },
            "no new {step} after merge"
        );
    }
}

/// The reviewer's sequence: merged while the implementer works, the flag survives the delivery and the check, and the
/// approval ends the task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merge_held_while_running_stays_flagged_and_ends_at_the_approval() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, task, instance) = running(&app).await;
        assert_eq!(show(&s, &task).await["status"], "running");

        merged(&s).await;
        let shown = shown_until(&s, &task, held).await;
        assert_eq!(shown["status"], "running", "{shown}");

        // The implementer's turn ends with a delivery and its check passes: the hold stays shown.
        let check = deliver(&app, &conn, instance, C2).await;
        assert_eq!(check.status, db::Status::Succeeded, "{check:?}");
        let shown = show(&s, &task).await;
        assert_eq!(shown["status"], "reviewing", "{shown}");
        assert!(held(&shown), "the finished turn kept the hold: {shown}");

        approved_and_ended(&s, &conn, instance, &task, C2, 0).await;
    })
    .await;
}

/// Merged while the reviewer reviews: the approval ends the task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merge_held_while_reviewing_ends_at_the_approval() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, task, instance) = running(&app).await;
        let check = deliver(&app, &conn, instance, C2).await;
        assert_eq!(check.status, db::Status::Succeeded, "{check:?}");
        assert_eq!(show(&s, &task).await["status"], "reviewing");

        merged(&s).await;
        let shown = shown_until(&s, &task, held).await;
        assert_eq!(shown["status"], "reviewing", "{shown}");

        approved_and_ended(&s, &conn, instance, &task, C2, 1).await;
    })
    .await;
}
