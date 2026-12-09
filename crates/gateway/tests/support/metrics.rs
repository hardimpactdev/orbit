use std::{net::Ipv4Addr, sync::Arc, time::Duration};

use axum::http::Method;
use chrono::Utc;
use laravel::{Application, crypt::Encrypted};
use orbit_extension::{Host, OperationStatus};
use orbit_proto::action;
use serde_json::{Value, json};

use crate::{
    api::tests::{GatewayRequests, SERVING_IP, assert_operations_hold_none_of, state},
    bus::{Bus, fake::Agent},
    db,
};

const NODE: &str = "services";
const NODE_IP: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 9);
const METRICS: &str = "/api/v1/metrics";
const DISCOVERY: &str = "/api/v1/metrics/discovery";

fn testing() -> Application {
    crate::app::testing_mcp_with(|state| {
        state.node_http_address = Some((SERVING_IP, 8080).into());
        let agent = Agent::new(|kind, _| match kind {
            action::PROCESS_CREATE => Ok(json!({"state": "running"})),
            action::PROCESS_STOP => Ok(json!({"state": "exited"})),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

async fn tool(app: &Application, name: &str, arguments: Value) -> Value {
    let response = app
        .post("/mcp")
        .json(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        }))
        .await;
    response.assert_ok();
    let result = response.json();
    serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

async fn settled(app: &Application, body: &Value, kind: &str) {
    let host = app.resolve::<dyn Host>().await;
    let id = body["id"]
        .as_str()
        .unwrap_or_else(|| panic!("expected an Operation, got {body}"))
        .parse()
        .unwrap();
    let operation = host
        .wait_operation(id, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(operation.kind, kind);
    assert_eq!(
        operation.status,
        OperationStatus::Succeeded,
        "{operation:?}"
    );
}

#[laravel::test(app = testing)]
async fn metrics_deploys_discovers_and_tears_down_through_core_operations(app: Application) {
    let state = state(&app).await;
    for (method, path) in [
        (Method::POST, METRICS),
        (Method::DELETE, METRICS),
        (Method::GET, DISCOVERY),
    ] {
        app.request(method, path)
            .await
            .assert_status(409)
            .assert_json_path("error.code", "extension.disabled");
    }
    let input = json!({"node": NODE});
    let disabled = tool(&app, "metrics-enable", input.clone()).await;
    assert_eq!(disabled["error"]["code"], "extension.disabled");

    let now = Utc::now();
    db::insert_node(NODE, "10.1.2.3", &["app-prod".into()], now)
        .await
        .unwrap();
    db::set_role(NODE, "app-prod", "active", now).await.unwrap();
    db::access::set_address(NODE, Some(&NODE_IP.to_string()))
        .await
        .unwrap();
    let agent = state.bus.agent().unwrap();
    let seal_key = agent.seal_key(NODE);
    db::record_seal_key(NODE, &seal_key).await.unwrap();
    crate::presence::test_heartbeat(NODE, now).await.unwrap();

    app.post("/api/v1/extensions/metrics/enable")
        .await
        .assert_ok();
    app.post("/api/v1/routes")
        .json(
            json!({"domain": "metrics.orbit", "node": NODE, "upstream": "http://127.0.0.1:13000"}),
        )
        .await
        .assert_status(409)
        .assert_json_path("error.code", "route.domain_conflict");
    app.get(DISCOVERY)
        .with_ip(NODE_IP)
        .await
        .assert_exact_json(json!([]));

    let enable = |body: Value| {
        app.post(METRICS)
            .header("Idempotency-Key", "deploy")
            .json(body)
    };
    let first = enable(input.clone()).await;
    first.assert_status(202);
    let started = first.json();
    settled(&app, &started["data"], "metrics.enable").await;
    let replay = enable(input.clone()).await;
    replay.assert_status(202);
    assert_eq!(replay.json()["data"]["id"], started["data"]["id"]);
    enable(json!({"node": "another"}))
        .await
        .assert_status(409)
        .assert_json_path("error.code", "operation.idempotency_conflict");

    let runs = agent.runs();
    let kinds: Vec<_> = runs.iter().map(|run| run.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            action::PROCESS_CREATE,
            action::PROCESS_CREATE,
            action::ROUTE_CADDY_CONVERGE
        ]
    );
    assert!(runs.iter().all(|run| run.node == NODE));
    assert_eq!(runs[0].params["runtime"], "docker");
    assert_eq!(runs[0].params["startup"]["host_network"], true);
    assert_eq!(
        runs[0].params["startup"]["command"][2],
        "--storage.tsdb.retention.time=7d"
    );
    assert_eq!(
        runs[1].params["startup"]["files"]
            .as_object()
            .unwrap()
            .len(),
        4
    );
    assert_eq!(runs[2].params["sites"][0]["domain"], "metrics.orbit");
    assert_eq!(
        runs[2].params["sites"][0]["upstream"],
        "http://127.0.0.1:13000"
    );
    let row = db::sql("SELECT password FROM metrics_credentials")
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap();
    let password = row.try_get::<Encrypted<String>>(0).unwrap().into_inner();
    assert_eq!(
        runs[1].params["environment"]["GF_SECURITY_ADMIN_PASSWORD"],
        password
    );
    assert_operations_hold_none_of(&[&password]).await;

    app.get(DISCOVERY).await.assert_forbidden();
    app.get(DISCOVERY)
        .with_ip(NODE_IP)
        .await
        .assert_ok()
        .assert_header("cache-control", "no-store")
        .assert_exact_json(json!([
            {"targets": ["127.0.0.1:19090"], "labels": {"job": "prometheus", "node": NODE}},
            {"targets": ["127.0.0.1:13000"], "labels": {"job": "grafana", "node": NODE}}
        ]));

    let id = runs[1].params["process_id"].as_i64().unwrap();
    db::processes::set_state(id, "active", Some("stopped"), Some("exited"), Utc::now())
        .await
        .unwrap();
    app.get(DISCOVERY)
        .with_ip(NODE_IP)
        .await
        .assert_exact_json(json!([
            {"targets": ["127.0.0.1:19090"], "labels": {"job": "prometheus", "node": NODE}}
        ]));

    let started = tool(&app, "metrics-disable", json!({})).await;
    settled(&app, &started["operation"], "metrics.disable").await;
    let runs = agent.runs();
    let kinds: Vec<_> = runs[3..].iter().map(|run| run.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            action::ROUTE_CADDY_CONVERGE,
            action::PROCESS_DESTROY,
            action::PROCESS_DESTROY
        ]
    );
    assert_eq!(runs[3].params["sites"], json!([]));
    app.get(DISCOVERY)
        .with_ip(NODE_IP)
        .await
        .assert_exact_json(json!([]));
    assert!(
        db::routes::by_domain("metrics.orbit")
            .await
            .unwrap()
            .is_none()
    );
    assert!(db::processes::get_process(id).await.unwrap().is_none());

    let redeploy = tool(&app, "metrics-enable", input).await;
    settled(&app, &redeploy["operation"], "metrics.enable").await;
    assert_eq!(
        agent.runs()[7].params["environment"]["GF_SECURITY_ADMIN_PASSWORD"],
        password
    );
    let response = app
        .request(Method::DELETE, METRICS)
        .header("Idempotency-Key", "teardown")
        .await;
    response.assert_status(202);
    settled(&app, &response.json()["data"], "metrics.disable").await;
    let replay = app
        .request(Method::DELETE, METRICS)
        .header("Idempotency-Key", "teardown")
        .await;
    assert_eq!(replay.json()["data"]["id"], response.json()["data"]["id"]);
}
