//! Process handler tests against an in-memory database. NATS is not running, so agent contact
//! is tested through the offline paths; the local run covers the agent paths.

use laravel::Application;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, state};
use crate::db;

const P: &str = "/api/v1/processes";

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

async fn with_node(app: &Application) -> TestState {
    let s = state(app).await;
    db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
    s
}

async fn wait(s: &TestState, id: &str) -> Value {
    for _ in 0..100 {
        let (_, b) = call(s, Method::GET, &format!("/api/v1/operations/{id}"), None).await;
        if b["data"]["status"] != "running" {
            return b["data"].clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("operation {id} did not finish");
}

/// Instance 5 on node n1, of a Laravel Project whose web root is `public`.
async fn with_instance() {
    crate::db::sql(
        "INSERT INTO projects (id, name, slug, code, type, source_access, root, created_at, updated_at)
         VALUES (1, 'A', 'a', 'AAA', 'laravel-app', 'none', 'public',
                 '2026-12-07T00:00:00Z', '2026-12-07T00:00:00Z');
         INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
         VALUES (5, 1, (SELECT id FROM nodes WHERE name = 'n1'), 'default', 'active', '2026-12-07T00:00:00Z', '2026-12-07T00:00:00Z');",
    )
    .unwrap()
    .unprepared()
    .await
    .unwrap();
}

/// A Hub whose Process admission waits 300 ms instead of Orbit's 30 s.
fn short_hold() -> Application {
    crate::app::testing_with(|s| s.process_admission_wait = std::time::Duration::from_millis(300))
}

async fn finish(op: &db::Operation) {
    let mut done = op.clone();
    done.status = db::Status::Failed;
    done.finished_at = Some(Utc::now());
    db::finish_operation(&done).await.unwrap();
}

/// The other direction, and the Process itself: an Instance's deploy and destroy wait for a change of one of its
/// Processes and then answer the shared busy code, a change of another of its Processes waits too, and a second change
/// of the same Process refuses at once.
#[laravel::test(app = short_hold)]
async fn instance_changes_wait_for_a_change_of_its_processes(app: Application) {
    let s = with_node(&app).await;
    with_instance().await;
    let new = |name: &str| db::processes::NewProcess {
        node: "n1".into(),
        instance_id: Some(5),
        project_process_id: None,
        name: name.into(),
        runtime: "systemd".into(),
        spec: serde_json::Map::new(),
        desired_state: "running".into(),
    };
    let web = db::processes::insert_process(&new("web"), Utc::now())
        .await
        .unwrap();
    let queue = db::processes::insert_process(&new("queue"), Utc::now())
        .await
        .unwrap();
    let running = crate::operations::record(
        "n1",
        "process.start",
        json!({"process": web.id, "name": "web", "instance_id": 5}),
    )
    .await
    .unwrap();
    for (method, uri, busy) in [
        (
            Method::POST,
            "/api/v1/instances/5/deploy".to_owned(),
            "operation.target_busy",
        ),
        (
            Method::DELETE,
            "/api/v1/instances/5".to_owned(),
            "operation.target_busy",
        ),
        (
            Method::POST,
            format!("{P}/{}/stop", queue.id),
            "process.operation_busy",
        ),
    ] {
        let t = std::time::Instant::now();
        let (status, res) = call(&s, method, &uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{uri}: {res}");
        assert_eq!(code(&res), busy, "{uri}");
        assert!(
            t.elapsed() >= std::time::Duration::from_millis(300),
            "{uri} did not wait"
        );
    }
    let t = std::time::Instant::now();
    let (status, res) = call(&s, Method::POST, &format!("{P}/{}/stop", web.id), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "operation.target_busy");
    assert!(t.elapsed() < std::time::Duration::from_millis(300));
    finish(&running).await;
    let (status, res) = call(&s, Method::POST, &format!("{P}/{}/stop", queue.id), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    wait(&s, res["data"]["id"].as_str().unwrap()).await;
}
