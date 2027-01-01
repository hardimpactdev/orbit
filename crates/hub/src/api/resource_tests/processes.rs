//! Process handler tests against an in-memory database. NATS is not running, so agent contact
//! is tested through the offline paths; the local run covers the agent paths.

use laravel::{Application, testing::MakesHttpRequests as _};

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

#[laravel::test(app = crate::app::testing)]
async fn a_limited_reader_lists_only_the_processes_it_may_read(app: Application) {
    let s = state(&app).await;
    let addresses = [
        ("n1", "10.44.0.21"),
        ("n2", "10.44.0.22"),
        ("reader", "10.44.0.23"),
    ];
    for (node, address) in addresses {
        db::access::insert_operator_node(node, address, "linux", Utc::now())
            .await
            .unwrap();
    }
    with_instance().await;
    for (node, instance_id, name) in [
        ("n1", None, "granted"),
        ("n1", Some(5), "instance"),
        ("n2", None, "foreign"),
        ("reader", None, "own"),
    ] {
        let new = db::processes::NewProcess {
            node: node.into(),
            instance_id,
            project_process_id: None,
            name: name.into(),
            runtime: "systemd".into(),
            spec: serde_json::Map::new(),
            desired_state: "running".into(),
        };
        db::processes::insert_process(&new, Utc::now())
            .await
            .unwrap();
    }
    for (consumer, serving) in [("reader", "n1"), ("n1", "n2")] {
        db::access::add_grant(consumer, serving, Utc::now())
            .await
            .unwrap();
    }
    let names = async |address: std::net::Ipv4Addr, query: &str| {
        let request = s.app.request(Method::GET, format!("{P}{query}"));
        let answer = request.with_ip(address).await;
        assert_eq!(answer.status(), StatusCode::OK, "{}", answer.text());
        let body: Value = serde_json::from_str(&answer.text()).unwrap();
        let rows = body["data"].as_array().unwrap().iter();
        let names = rows.map(|row| row["name"].as_str().unwrap().to_owned());
        names.collect::<Vec<_>>().join(" ")
    };
    let [n1, _, reader] = addresses.map(|(_, address)| address.parse().unwrap());
    let host = crate::api::tests::SERVING_IP;
    assert_eq!(names(host, "").await, "granted instance foreign own");
    assert_eq!(names(reader, "").await, "granted instance own");
    assert_eq!(names(reader, "?node=n2").await, "");
    let of = |kind: &str, id: &str| format!("?target_type={kind}&target_id={id}");
    assert_eq!(names(reader, &of("node", "n2")).await, "");
    assert_eq!(names(reader, &of("instance", "5")).await, "instance");
    // A node reads its own Processes, and those of an Instance on it only with a grant.
    assert_eq!(names(n1, "").await, "granted foreign");
}
