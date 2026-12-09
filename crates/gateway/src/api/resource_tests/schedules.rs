use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, state};
use crate::db::{
    self,
    instances::status as instance_status,
    schedules::{self as sdb, status},
};
use orbit_gateway_test_support::{instance_on, settle};

const S: &str = "/api/v1/schedules";
const SECRET: &str = "s3cret-token";

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

async fn instance(slug: &str, status: &str) -> i64 {
    db::insert_node("dev", "h", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    instance_on("dev", slug, "laravel-app", status).await
}

fn body(instance: i64) -> Value {
    json!({"target_type": "instance", "target_id": instance, "name": "scheduler", "calendar": "minutely",
           "command": format!("php artisan schedule:run --token={SECRET}")})
}

async fn post(s: &TestState, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    call(s, Method::POST, uri, body).await
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn schedule_show_is_a_tool_with_a_safe_response(app: Application) {
    use crate::api::tests::GatewayRequests;
    let s = state(&app).await;
    let i = instance("shop", instance_status::ACTIVE).await;
    let (_, op) = post(&s, S, Some(body(i))).await;
    settle(&s, &op["data"]).await;
    let id = sdb::for_instance(i).await.unwrap()[0].id.clone();
    let response = app
        .post("/mcp")
        .json(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "schedule-show", "arguments": {"schedule": id}},
        }))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let reply: Value = serde_json::from_str(&response.text()).unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let payload: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["data"]["name"], "scheduler");
    assert!(payload["data"].get("command").is_none());
}

/// Schedule Operations belong to the Instance holding/busy sets (blocking deploy, rollback, and
/// auto-deploy), and Schedule admission waits for running Instance Operations just as Process
/// admission does.
#[laravel::test(app = short_hold)]
async fn schedule_and_instance_operations_block_and_wait_for_each_other(app: Application) {
    let s = state(&app).await;
    let i = instance("shop", instance_status::ACTIVE).await;

    // 1. A running schedule.* Operation is in holding_kinds and busy_kinds, blocking instance:deploy.
    let holding = crate::operations::instances::holding_kinds();
    let busy = crate::operations::instances::busy_kinds();
    for kind in [
        "schedule.create",
        "schedule.enable",
        "schedule.disable",
        "schedule.run",
        "schedule.destroy",
    ] {
        assert!(holding.contains(&kind), "{kind} missing from holding_kinds");
        assert!(busy.contains(&kind), "{kind} missing from busy_kinds");
    }

    let sched_op = crate::operations::record(
        "dev",
        "schedule.enable",
        json!({"schedule_id": uuid::Uuid::new_v4().to_string(), "instance_id": i}),
    )
    .await
    .unwrap();
    let t = std::time::Instant::now();
    let (status, res) = post(&s, &format!("/api/v1/instances/{i}/deploy"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "operation.target_busy");
    assert!(t.elapsed() >= std::time::Duration::from_millis(300));
    finish_op(&sched_op).await;

    // 2. While instance.deploy runs, schedule:create waits for it: refuses on timeout, admits when it ends in time.
    let deploy = crate::operations::record("dev", "instance.deploy", json!({"instance_id": i}))
        .await
        .unwrap();
    let t = std::time::Instant::now();
    let (status, res) = post(&s, S, Some(body(i))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "operation.target_busy");
    assert!(
        t.elapsed() >= std::time::Duration::from_millis(300),
        "schedule:create did not wait for instance.deploy"
    );

    laravel::task::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        finish_op(&deploy).await;
    });
    let (status, res) = post(&s, S, Some(body(i))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    settle(&s, &res["data"]).await;

    // 3. Same wait for enable/disable/run/destroy on an active Schedule.
    let id = sdb::by_name(i, "scheduler").await.unwrap().unwrap().id;
    sdb::set_state(&id, status::ACTIVE, None, Utc::now())
        .await
        .unwrap();
    let deploy = crate::operations::record("dev", "instance.deploy", json!({"instance_id": i}))
        .await
        .unwrap();
    let t = std::time::Instant::now();
    let (status, res) = post(&s, &format!("{S}/{id}/enable"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "operation.target_busy");
    assert!(
        t.elapsed() >= std::time::Duration::from_millis(300),
        "schedule:enable did not wait for instance.deploy"
    );
    laravel::task::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        finish_op(&deploy).await;
    });
    let (status, res) = post(&s, &format!("{S}/{id}/enable"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    settle(&s, &res["data"]).await;
}

fn short_hold() -> Application {
    crate::app::testing_with(|s| s.process_admission_wait = std::time::Duration::from_millis(300))
}

async fn finish_op(op: &db::Operation) {
    let mut done = op.clone();
    done.status = db::Status::Succeeded;
    done.finished_at = Some(Utc::now());
    db::finish_operation(&done).await.unwrap();
}
