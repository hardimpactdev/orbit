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

fn body() -> Value {
    json!({
        "target_type": "node", "target_id": "n1", "name": "web", "runtime": "systemd",
        "command": ["/usr/bin/sleep", "infinity"], "environment": {"API_KEY": "hunter2hunter2"},
        "start": true
    })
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

#[laravel::test(app = crate::app::testing)]
async fn create_records_the_process_without_secrets_in_the_operation(app: Application) {
    let s = with_node(&app).await;
    let (status, b) = call(&s, Method::POST, P, Some(body())).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{b}");
    let op = &b["data"];
    assert_eq!(op["kind"], "process.create");
    assert_eq!(op["node"], "n1");
    assert!(!op.to_string().contains("hunter2"));
    crate::api::tests::assert_operations_hold_none_of(&["hunter2"]).await;
    let id = op["input"]["process"].as_i64().unwrap();

    // The node never sent a heartbeat, so the create fails and the Process is failed.
    let done = wait(&s, op["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");
    assert!(done["error"].as_str().unwrap().contains("offline"));

    let (status, list) = call(
        &s,
        Method::GET,
        &format!("{P}?target_type=node&target_id=n1"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let p = &list["data"][0];
    assert_eq!(p["id"], id);
    assert_eq!(p["status"], "failed");
    assert_eq!(p["desired_state"], "running");
    assert_eq!(p["runtime_config"]["environment"]["API_KEY"], "[REDACTED]");
    assert_eq!(
        p["runtime_config"]["command"],
        json!(["/usr/bin/sleep", "infinity"])
    );
    assert!(!list.to_string().contains("hunter2"));

    let (status, b) = call(&s, Method::POST, P, Some(body())).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&b), "process.name_taken");
}

#[laravel::test(app = crate::app::testing)]
async fn create_validates_the_body_and_target(app: Application) {
    let s = with_node(&app).await;
    let mut unstarted = body();
    unstarted.as_object_mut().unwrap().remove("start");
    unstarted["name"] = json!("default-start");
    let (_, res) = call(&s, Method::POST, P, Some(unstarted)).await;
    assert_eq!(res["data"]["input"]["start"], true, "{res}");
    let cases = [
        (json!({"target_type": "vm"}), "target_type"),
        (json!({"name": "Bad"}), "name"),
        (json!({"command": ["sleep"]}), "command.0"),
        (json!({"command": []}), "command"),
        (json!({"image": "redis"}), "image"),
        (json!({"user": "root"}), "user"),
        (json!({"restart_policy": "sometimes"}), "restart_policy"),
        (json!({"environment": {"1A": "x"}}), "environment"),
        (json!({"working_directory": "rel"}), "working_directory"),
        (
            json!({"required_mount_paths": ["/a/"]}),
            "required_mount_paths",
        ),
        (json!({"start": "yes"}), "start"),
        (json!({"keep_alive": true}), "keep_alive"),
    ];
    for (change, field) in cases {
        let mut b = body();
        for (k, v) in change.as_object().unwrap() {
            b[k] = v.clone();
        }
        let (status, res) = call(&s, Method::POST, P, Some(b)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}: {res}");
        assert!(
            res["error"]["message"].as_str().unwrap().contains(field),
            "{field}: {res}"
        );
    }
    let mut docker = body();
    docker["runtime"] = json!("docker");
    let (status, res) = call(&s, Method::POST, P, Some(docker)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&res), "process.target_unsupported");

    let mut other = body();
    other["target_id"] = json!("ghost");
    assert_eq!(
        call(&s, Method::POST, P, Some(other)).await.0,
        StatusCode::NOT_FOUND
    );
    // An unknown Instance is 404.
    let mut instance = body();
    instance["target_type"] = json!("instance");
    instance["target_id"] = json!(4);
    let (status, res) = call(&s, Method::POST, P, Some(instance)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    let (status, _) = call(
        &s,
        Method::GET,
        &format!("{P}?target_type=instance&target_id=4"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A target takes both parts, and `node` only filters the fleet list.
    let (status, _) = call(&s, Method::GET, &format!("{P}?target_type=node"), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = call(
        &s,
        Method::GET,
        &format!("{P}?target_type=node&target_id=n1&node=n1"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[laravel::test(app = crate::app::testing)]
async fn the_fleet_list_filters_by_node_and_show_returns_one(app: Application) {
    let s = with_node(&app).await;
    db::insert_node("n2", "h", &[], Utc::now()).await.unwrap();
    for node in ["n1", "n2"] {
        let mut b = body();
        b["target_id"] = json!(node);
        let (status, res) = call(&s, Method::POST, P, Some(b)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        wait(&s, res["data"]["id"].as_str().unwrap()).await;
    }
    let (status, all) = call(&s, Method::GET, P, None).await;
    assert_eq!(status, StatusCode::OK, "{all}");
    assert_eq!(all["data"].as_array().unwrap().len(), 2);
    let (_, page) = call(&s, Method::GET, &format!("{P}?limit=1"), None).await;
    let cursor = page["meta"]["next_cursor"].as_str().unwrap();
    let (_, rest) = call(
        &s,
        Method::GET,
        &format!("{P}?limit=1&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(rest["data"][0]["node"], "n2");
    let (_, n2) = call(&s, Method::GET, &format!("{P}?node=n2"), None).await;
    let rows = n2["data"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["node"], "n2");

    let id = rows[0]["id"].as_i64().unwrap();
    let (status, one) = call(&s, Method::GET, &format!("{P}/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{one}");
    assert_eq!(one["data"]["id"], id);
    assert_eq!(
        one["data"]["runtime_config"]["environment"]["API_KEY"],
        "[REDACTED]"
    );
    assert!(!one.to_string().contains("hunter2"));
    for missing in ["999", "x"] {
        let (status, _) = call(&s, Method::GET, &format!("{P}/{missing}"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

#[laravel::test(app = crate::app::testing)]
async fn controls_refuse_a_busy_process_and_follow_the_outcome(app: Application) {
    let s = with_node(&app).await;
    let (_, b) = call(&s, Method::POST, P, Some(body())).await;
    let id = b["data"]["input"]["process"].as_i64().unwrap();
    // While process.create runs, the Process is busy.
    let (status, res) = call(&s, Method::POST, &format!("{P}/{id}/stop"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "operation.target_busy");
    wait(&s, b["data"]["id"].as_str().unwrap()).await;

    for verb in ["start", "stop", "restart"] {
        let (status, res) = call(&s, Method::POST, &format!("{P}/{id}/{verb}"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{verb}: {res}");
        assert_eq!(res["data"]["kind"], format!("process.{verb}"));
        let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{verb}");
    }
    // A failed stop leaves the desired state as it was.
    let p = db::processes::get_process(id).await.unwrap().unwrap();
    assert_eq!(p.desired_state, "running");

    assert_eq!(
        call(&s, Method::POST, &format!("{P}/999/start"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&s, Method::POST, &format!("{P}/x/start"), None)
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[laravel::test(app = crate::app::testing)]
async fn destroy_checks_the_owner_and_keeps_the_record_when_the_agent_fails(app: Application) {
    let s = with_node(&app).await;
    let (_, b) = call(&s, Method::POST, P, Some(body())).await;
    let id = b["data"]["input"]["process"].as_i64().unwrap();
    wait(&s, b["data"]["id"].as_str().unwrap()).await;
    let (status, res) = call(
        &s,
        Method::DELETE,
        &format!("{P}/{id}"),
        Some(json!({"instance_id": 3})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "process.instance_mismatch");

    let (status, res) = call(&s, Method::DELETE, &format!("{P}/{id}"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = wait(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed");
    assert!(db::processes::get_process(id).await.unwrap().is_some());

    // An Instance's Process needs its instance_id.
    crate::db::sql(
        "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
             VALUES (1, 'A', 'a', 'AAA', 'generic', 'none', 't', 't');
             INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
             VALUES (5, 1, 'n1', 'default', 'active', 't', 't');",
    )
    .unwrap()
    .unprepared()
    .await
    .unwrap();
    let p = db::processes::insert_process(
        &db::processes::NewProcess {
            node: "n1".into(),
            instance_id: Some(5),
            project_process_id: None,
            name: "web".into(),
            runtime: "systemd".into(),
            spec: Default::default(),
            desired_state: "running".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (status, _) = call(&s, Method::DELETE, &format!("{P}/{}", p.id), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = call(
        &s,
        Method::DELETE,
        &format!("{P}/{}", p.id),
        Some(json!({"instance_id": 6})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = call(
        &s,
        Method::DELETE,
        &format!("{P}/{}", p.id),
        Some(json!({"instance_id": 5})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

#[laravel::test(app = crate::app::testing)]
async fn logs_check_lines_and_need_an_online_node(app: Application) {
    let s = with_node(&app).await;
    let (_, b) = call(&s, Method::POST, P, Some(body())).await;
    let id = b["data"]["input"]["process"].as_i64().unwrap();
    for lines in [0, 1001] {
        let (status, _) = call(
            &s,
            Method::GET,
            &format!("{P}/{id}/logs?lines={lines}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let (status, res) = call(&s, Method::GET, &format!("{P}/{id}/logs"), None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{res}");
    assert_eq!(code(&res), "node.unavailable");
    assert_eq!(
        call(&s, Method::GET, &format!("{P}/999/logs"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

/// Instance 5 on node n1, of a Laravel Project whose web root is `public`.
async fn with_instance() {
    crate::db::sql(
        "INSERT INTO projects (id, name, slug, code, type, source_access, root, created_at, updated_at)
         VALUES (1, 'A', 'a', 'AAA', 'laravel-app', 'none', 'public',
                 '2026-12-07T00:00:00Z', '2026-12-07T00:00:00Z');
         INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
         VALUES (5, 1, 'n1', 'default', 'active', '2026-12-07T00:00:00Z', '2026-12-07T00:00:00Z');",
    )
    .unwrap()
    .unprepared()
    .await
    .unwrap();
}

#[laravel::test(app = crate::app::testing)]
async fn an_instance_process_is_recorded_for_its_container(app: Application) {
    let s = with_node(&app).await;
    with_instance().await;
    let mut b = body();
    b["target_type"] = json!("instance");
    b["target_id"] = json!(5);
    b["name"] = json!("queue");
    b["command"] = json!(["php", "artisan", "queue:work"]);
    let (status, res) = call(&s, Method::POST, P, Some(b.clone())).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["input"]["target_type"], "instance");
    wait(&s, res["data"]["id"].as_str().unwrap()).await;
    let (_, list) = call(
        &s,
        Method::GET,
        &format!("{P}?target_type=instance&target_id=5"),
        None,
    )
    .await;
    let p = &list["data"][0];
    assert_eq!(p["instance_id"], 5);
    assert_eq!(p["node"], "n1");
    // Without a working directory it runs in the application folder.
    assert_eq!(p["runtime_config"]["working_directory"], "/srv/workspace");

    // It runs as the app account and names none.
    b["name"] = json!("other");
    b["user"] = json!("deploy");
    let (status, res) = call(&s, Method::POST, P, Some(b)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert!(res["error"]["message"].as_str().unwrap().contains("user"));
}
