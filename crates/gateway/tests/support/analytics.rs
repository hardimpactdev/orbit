use std::{net::Ipv4Addr, sync::Arc, time::Duration};

use axum::http::Method;
use chrono::Utc;
use laravel::{Application, crypt::Encrypted, http::client};
use orbit_extension::{Host, OperationStatus};
use orbit_proto::action;
use serde_json::{Value, json};

use crate::{
    api::tests::{GatewayRequests, assert_operations_hold_none_of, record_serving, state},
    bus::{Bus, fake::Agent},
    db,
};

const STACK: &str = "/api/v1/analytics";
const CREDENTIALS: &str = "/api/v1/analytics/credentials";
const UPDATE: &str = "/api/v1/analytics/update";
const NODE: &str = "services";
const API_KEY: &str = "plausible-fixture-api-key";
const NEW_DIGEST: &str = "sha256:23d0ed514a52a026855a20e5a48786ea827d2ca81429161ac29e1b5b203ef456";

fn testing() -> Application {
    crate::app::testing_mcp_with(|state| {
        let agent = Agent::new(|kind, _| match kind {
            action::PROCESS_CREATE | action::PROCESS_UPDATE => Ok(json!({"state": "running"})),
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

async fn wait_for(app: &Application, operation: &Value, kind: &str) {
    let host = app.resolve::<dyn Host>().await;
    let id = operation["id"]
        .as_str()
        .unwrap_or_else(|| panic!("expected an Operation for {kind}, got {operation}"))
        .parse()
        .unwrap();
    let finished = host
        .wait_operation(id, Duration::from_secs(5))
        .await
        .unwrap();
    let recorded = db::get_operation(id).await.unwrap().unwrap();
    assert_eq!(finished.kind, kind);
    assert_eq!(
        finished.status,
        OperationStatus::Succeeded,
        "{kind}: {:?} {:?}",
        recorded.error_code,
        recorded.error
    );
}

async fn seed_stack_node(app: &Application) {
    let now = Utc::now();
    db::insert_node(NODE, "10.1.2.3", &["app-prod".into()], now)
        .await
        .unwrap();
    db::set_role(NODE, "app-prod", "active", now).await.unwrap();
    let ip = Ipv4Addr::new(10, 44, 0, 9);
    db::access::set_address(NODE, Some(&ip.to_string()))
        .await
        .unwrap();
    let state = state(app).await;
    let seal_key = state.bus.agent().unwrap().seal_key(NODE);
    db::record_seal_key(NODE, &seal_key).await.unwrap();
    crate::presence::test_heartbeat(NODE, now).await.unwrap();
}

#[laravel::test(app = testing)]
async fn analytics_credentials_are_switch_gated_encrypted_and_redacted(app: Application) {
    record_serving().await;
    let configured = json!({"data": {"configured": true, "driver": "plausible_ce"}});
    let unconfigured = json!({"data": {"configured": false, "driver": "plausible_ce"}});
    for (method, path) in [
        (Method::GET, CREDENTIALS),
        (Method::PUT, CREDENTIALS),
        (Method::DELETE, CREDENTIALS),
        (Method::POST, STACK),
        (Method::DELETE, STACK),
        (Method::POST, UPDATE),
    ] {
        app.request(method, path)
            .await
            .assert_status(409)
            .assert_json_path("error.code", "extension.disabled");
    }
    let off = tool(&app, "analytics-credentials", json!({})).await;
    assert_eq!(off["error"]["code"], "extension.disabled");
    app.post("/api/v1/extensions/analytics/enable")
        .await
        .assert_ok();

    app.get(CREDENTIALS)
        .await
        .assert_exact_json(unconfigured.clone());
    app.request(Method::PUT, CREDENTIALS)
        .json(json!({"api_key": "short"}))
        .await
        .assert_status(422);
    app.request(Method::PUT, CREDENTIALS)
        .json(json!({"api_key": "original-fixture-api-key"}))
        .await
        .assert_exact_json(configured.clone());
    let set = tool(
        &app,
        "analytics-credentials-set",
        json!({"api_key": API_KEY}),
    )
    .await;
    assert_eq!(set, configured);

    let row = db::sql("SELECT api_key FROM analytics_credentials")
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap();
    assert!(!row.try_get::<String>(0).unwrap().contains(API_KEY));
    assert_eq!(
        row.try_get::<Encrypted<String>>(0).unwrap().into_inner(),
        API_KEY
    );

    app.get(CREDENTIALS)
        .await
        .assert_exact_json(configured.clone());
    assert_eq!(
        tool(&app, "analytics-credentials", json!({})).await,
        configured
    );

    let activity =
        db::sql("SELECT properties FROM activities WHERE command = 'analytics:credentials:set'")
            .unwrap()
            .select()
            .await
            .unwrap();
    assert_eq!(activity.len(), 4);
    for row in activity {
        let properties: String = row.try_get(0).unwrap();
        assert!(serde_json::from_str::<Value>(&properties).unwrap()["input"].is_null());
        assert!(!properties.contains(API_KEY));
        assert!(!properties.contains("original-fixture-api-key"));
    }
    assert_eq!(
        tool(&app, "analytics-credentials-unset", json!({})).await,
        unconfigured
    );
    app.request(Method::DELETE, CREDENTIALS)
        .await
        .assert_exact_json(unconfigured.clone());
    app.get(CREDENTIALS)
        .await
        .assert_exact_json(unconfigured.clone());
}

#[laravel::test(app = testing)]
async fn analytics_operations_publish_update_and_remove_the_docker_stack(app: Application) {
    record_serving().await;
    seed_stack_node(&app).await;
    app.post("/api/v1/extensions/analytics/enable")
        .await
        .assert_ok();
    app.request(Method::PUT, CREDENTIALS)
        .json(json!({"api_key": API_KEY}))
        .await
        .assert_ok();
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();

    let deploy = || {
        app.post(STACK)
            .header("Idempotency-Key", "analytics-deploy")
            .json(json!({"node": NODE}))
    };
    let started = deploy().await;
    started.assert_status(202);
    let operation = started.json()["data"].clone();
    wait_for(&app, &operation, "analytics.enable").await;
    assert_eq!(deploy().await.json()["data"]["id"], operation["id"]);

    let runs = agent.runs();
    assert_eq!(
        runs.iter().map(|run| run.kind.as_str()).collect::<Vec<_>>(),
        [
            action::PROCESS_CREATE,
            action::PROCESS_CREATE,
            action::PROCESS_CREATE,
            action::ROUTE_CADDY_CONVERGE
        ]
    );
    for (run, workload) in runs.iter().zip(["postgres", "clickhouse", "plausible"]) {
        assert_eq!(run.node, NODE);
        assert!(
            run.params["name"]
                .as_str()
                .unwrap()
                .starts_with(&format!("analytics-{workload}-"))
        );
        assert_eq!(run.params["runtime"], "docker");
        assert!(run.params["image"].as_str().unwrap().contains("@sha256:"));
        assert_eq!(
            run.params["mounts"][0]["source"],
            format!("orbit-analytics-{workload}")
        );
    }
    assert_eq!(runs[0].params["ports"][0]["host_ip"], "127.0.0.1");
    assert_eq!(runs[1].params["ports"][0]["host_ip"], "127.0.0.1");
    let app_params = &runs[2].params;
    let environment = &app_params["environment"];
    assert_eq!(app_params["startup"]["host_network"], true);
    assert_eq!(environment["BASE_URL"], "https://analytics.orbit");
    assert_eq!(environment["LISTEN_IP"], "127.0.0.1");
    assert!(
        app_params["startup"]["command"][2]
            .as_str()
            .unwrap()
            .contains("db migrate")
    );
    assert_eq!(runs[3].params["sites"][0]["domain"], "analytics.orbit");
    assert_eq!(
        runs[3].params["sites"][0]["upstream"],
        "http://127.0.0.1:18000"
    );

    let _registry = client::fake()
        .with(
            "https://ghcr.io/token*",
            client::response().json(json!({"token": "public-registry-pull-token"})),
        )
        .with(
            "https://ghcr.io/v2/plausible/community-edition/manifests/v3.2.2",
            client::response().header("Docker-Content-Digest", NEW_DIGEST),
        );
    let started = tool(&app, "analytics-update", json!({"version": "3.2.2"})).await;
    assert!(started.get("operation").is_some(), "{started}");
    wait_for(&app, &started["operation"], "analytics.update").await;
    let updated = &agent.runs()[4];
    assert_eq!(updated.kind, action::PROCESS_UPDATE);
    assert_eq!(updated.params["process_id"], app_params["process_id"]);
    assert_eq!(
        updated.params["image"],
        format!("ghcr.io/plausible/community-edition@{NEW_DIGEST}")
    );
    assert_eq!(updated.params["environment"], *environment);
    assert_eq!(updated.params["mounts"], app_params["mounts"]);
    app.post(UPDATE)
        .json(json!({"version": "3.2.1"}))
        .await
        .assert_status(422)
        .assert_json_path("error.code", "analytics.version_downgrade");

    let started = tool(&app, "analytics-disable", json!({})).await;
    wait_for(&app, &started["operation"], "analytics.disable").await;
    let removed = agent.runs();
    assert_eq!(removed[5].kind, action::ROUTE_CADDY_CONVERGE);
    assert_eq!(removed[5].params["sites"], json!([]));
    for (run, old) in removed[6..].iter().zip(runs[..3].iter().rev()) {
        assert_eq!(run.kind, action::PROCESS_DESTROY);
        assert_eq!(run.params["process_id"], old.params["process_id"]);
    }
    assert_eq!(removed.len(), 9);
    assert!(
        db::routes::by_domain("analytics.orbit")
            .await
            .unwrap()
            .is_none()
    );

    let redeploy = app.post(STACK).json(json!({"node": NODE})).await;
    redeploy.assert_status(202);
    wait_for(&app, &redeploy.json()["data"], "analytics.enable").await;
    let redeployed = agent.runs();
    assert_eq!(redeployed[11].params["image"], updated.params["image"]);
    assert_eq!(redeployed[11].params["mounts"], app_params["mounts"]);
    assert_eq!(redeployed[11].params["environment"], *environment);

    assert_operations_hold_none_of(&[
        API_KEY,
        environment["SECRET_KEY_BASE"].as_str().unwrap(),
        runs[0].params["environment"]["POSTGRES_PASSWORD"]
            .as_str()
            .unwrap(),
        runs[1].params["environment"]["CLICKHOUSE_PASSWORD"]
            .as_str()
            .unwrap(),
        "public-registry-pull-token",
    ])
    .await;
}
