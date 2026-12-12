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

#[path = "analytics_stats.rs"]
mod stats;

const STACK: &str = "/api/v1/analytics";
const CREDENTIALS: &str = "/api/v1/analytics/credentials";
const UPDATE: &str = "/api/v1/analytics/update";
const NODE: &str = "services";
const INGRESS: &str = "edge";
const API_KEY: &str = "plausible-fixture-api-key";
const NEW_DIGEST: &str = "sha256:23d0ed514a52a026855a20e5a48786ea827d2ca81429161ac29e1b5b203ef456";

fn testing() -> Application {
    crate::app::testing_mcp_with(|state| {
        state.node_http_address = Some((crate::api::tests::SERVING_IP, 8080).into());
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
    seed_node(app, NODE, "app-prod", Ipv4Addr::new(10, 44, 0, 9)).await;
}

async fn seed_node(app: &Application, name: &str, role: &str, ip: Ipv4Addr) {
    let now = Utc::now();
    db::insert_node(name, &ip.to_string(), &[role.into()], now)
        .await
        .unwrap();
    db::set_role(name, role, "active", now).await.unwrap();
    db::access::set_address(name, Some(&ip.to_string()))
        .await
        .unwrap();
    let state = state(app).await;
    let seal_key = state.bus.agent().unwrap().seal_key(name);
    db::record_seal_key(name, &seal_key).await.unwrap();
    crate::presence::test_heartbeat(name, now).await.unwrap();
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
    assert_eq!(
        app_params["image"],
        "ghcr.io/plausible/community-edition@sha256:f92a0d7f608187ae6163fb9a033281d0a0c1d4fcb895205676432eff82c9aec4"
    );
    let environment = &app_params["environment"];
    assert_eq!(app_params["startup"]["host_network"], true);
    assert_eq!(environment["BASE_URL"], "https://analytics.orbit");
    assert_eq!(environment["LISTEN_IP"], "127.0.0.1");
    assert_eq!(environment["DISABLE_REGISTRATION"], "invite_only");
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
            "https://ghcr.io/v2/plausible/community-edition/manifests/v3.2.3",
            client::response().header("Docker-Content-Digest", NEW_DIGEST),
        );
    let started = tool(&app, "analytics-update", json!({"version": "3.2.3"})).await;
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

fn authorized(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        == Some(API_KEY)
}

async fn seed_plausible_tls() -> rcgen::CertifiedKey<rcgen::KeyPair> {
    let certificate = rcgen::generate_simple_self_signed(vec!["analytics.orbit".into()]).unwrap();
    db::pki::put_root(
        &certificate.cert.pem(),
        db::encrypt(certificate.signing_key.serialize_pem())
            .await
            .unwrap(),
        "generated",
        false,
    )
    .await
    .unwrap();
    certificate
}

async fn mock_plausible(app: &Application, router: axum::Router) -> tokio::task::JoinHandle<()> {
    use tokio_rustls::rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer};

    let certificate = seed_plausible_tls().await;
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.cert.der().clone()],
            PrivatePkcs8KeyDer::from(certificate.signing_key.serialize_der()).into(),
        )
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    state(app)
        .await
        .test_private_route_destination
        .set(listener.local_addr().unwrap())
        .unwrap();
    crate::private_https::serve_https(
        listener,
        tokio_rustls::TlsAcceptor::from(Arc::new(config)),
        router,
    )
}

async fn seed_production_instance(domain: &str) -> (i64, i64) {
    use orbit_gateway_test_support::instance_on;

    let dev = instance_on(NODE, "development", "laravel-app", "active").await;
    let production = instance_on(NODE, "shop", "laravel-app", "active").await;
    let now = Utc::now();
    db::instances::set_production(production, dev, "main", "abc1234", now)
        .await
        .unwrap();
    db::instances::set_domain(production, Some(domain), now)
        .await
        .unwrap();
    let route = db::routes::insert(
        &db::routes::NewRoute {
            domain: domain.into(),
            publication: "private".into(),
            node: NODE.into(),
            instance_id: Some(production),
            web_root: None,
            upstream: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    db::routes::set_status(route, "active", now).await.unwrap();
    (dev, production)
}

async fn seed_public_proxy(domain: &str, upstream: &str) -> i64 {
    let now = Utc::now();
    let route = db::routes::insert(
        &db::routes::NewRoute {
            domain: domain.into(),
            publication: "public".into(),
            node: INGRESS.into(),
            instance_id: None,
            web_root: None,
            upstream: Some(upstream.into()),
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    db::routes::set_status(route, "active", now).await.unwrap();
    route
}

#[laravel::test(app = testing)]
async fn instance_analytics_publish_tracking_without_a_plausible_api(app: Application) {
    const DOMAIN: &str = "shop.orbit";
    const TRACKER: &str = "analytics.shop.orbit";
    record_serving().await;
    seed_stack_node(&app).await;
    let (dev, production) = seed_production_instance(DOMAIN).await;
    let url = format!("/api/v1/instances/{production}/analytics");
    for method in [Method::GET, Method::POST, Method::DELETE] {
        app.request(method, &url)
            .await
            .assert_status(409)
            .assert_json_path("error.code", "extension.disabled");
    }
    assert_eq!(
        tool(
            &app,
            "instance-analytics-enable",
            json!({"instance": production})
        )
        .await["error"]["code"],
        "extension.disabled"
    );
    app.post("/api/v1/extensions/analytics/enable")
        .await
        .assert_ok();
    app.post(format!("/api/v1/instances/{dev}/analytics"))
        .await
        .assert_status(409)
        .assert_json_path("error.code", "analytics.production_required");
    let started = app.post(STACK).json(json!({"node": NODE})).await;
    started.assert_status(202);
    wait_for(&app, &started.json()["data"], "analytics.enable").await;
    seed_plausible_tls().await;

    let instance_args = json!({"instance": production});
    let enable = || app.post(&url).header("Idempotency-Key", "track-shop");
    let started = enable().await;
    started.assert_status(202);
    let op = started.json()["data"].clone();
    wait_for(&app, &op, "instance_analytics.enable").await;
    assert_eq!(enable().await.json()["data"]["id"], op["id"]);
    let dns = json!({"type": "CNAME", "name": TRACKER, "value": DOMAIN});
    let snippet = "<script defer data-domain=\"shop.orbit\" data-api=\"https://analytics.shop.orbit/api/event\" src=\"https://analytics.shop.orbit/js/script.js\"></script>";
    app.get(format!("/api/v1/operations/{}", op["id"].as_str().unwrap()))
        .await
        .assert_ok()
        .assert_json_path("data.result", json!({"dns": dns, "snippet": snippet}));

    let tracker = db::routes::by_domain(TRACKER).await.unwrap().unwrap();
    let agent = state(&app).await.bus.agent().unwrap().clone();
    let recent_sites = || {
        agent
            .runs()
            .into_iter()
            .rev()
            .find(|run| run.kind == action::ROUTE_CADDY_CONVERGE)
            .unwrap()
            .params["sites"]
            .clone()
    };
    let projected = recent_sites();
    let projected = projected
        .as_array()
        .unwrap()
        .iter()
        .find(|site| site["id"] == tracker.id)
        .unwrap();
    assert_eq!(projected["publication"], "private");
    assert_eq!(
        projected["restricted_proxy"],
        json!({"paths": ["/js/*", "/api/event"], "tls_server_name": "analytics.orbit"})
    );
    app.request(Method::DELETE, format!("/api/v1/routes/{}", tracker.id))
        .await
        .assert_status(409)
        .assert_json_path("error.code", "route.extension_managed");

    let shown = tool(&app, "instance-analytics-show", instance_args.clone()).await;
    app.get(&url).await.assert_exact_json(shown.clone());
    assert_eq!(shown["data"]["enabled"], true);
    assert_eq!(shown["data"]["domain"], DOMAIN);
    assert_eq!(
        shown["data"]["dashboard_url"],
        "https://analytics.orbit/shop.orbit"
    );
    let host = &shown["data"]["hosts"][0];
    assert_eq!(host["route_id"], tracker.id);
    assert_eq!(
        host["script_url"],
        "https://analytics.shop.orbit/js/script.js"
    );
    assert_eq!(host["event_url"], "https://analytics.shop.orbit/api/event");
    assert_eq!(host["dns"], dns);
    assert_eq!(shown["data"]["snippet"], snippet);

    for _ in 0..2 {
        let disabled = tool(&app, "instance-analytics-disable", instance_args.clone()).await;
        wait_for(&app, &disabled["operation"], "instance_analytics.disable").await;
    }
    assert!(db::routes::by_domain(TRACKER).await.unwrap().is_none());
    assert!(
        recent_sites()
            .as_array()
            .unwrap()
            .iter()
            .all(|site| site["domain"] != TRACKER)
    );
    app.get(&url)
        .await
        .assert_ok()
        .assert_json_path("data.enabled", false)
        .assert_json_path("data.dashboard_url", Value::Null)
        .assert_json_path("data.hosts", json!([]));

    let started = app.post(&url).await;
    started.assert_status(202);
    wait_for(&app, &started.json()["data"], "instance_analytics.enable").await;
    app.get(&url)
        .await
        .assert_ok()
        .assert_json_path("data.enabled", true);
    app.post("/api/v1/extensions/analytics/disable")
        .await
        .assert_ok();
    let destroyed = app
        .request(Method::DELETE, format!("/api/v1/instances/{production}"))
        .await;
    destroyed.assert_status(202);
    wait_for(&app, &destroyed.json()["data"], "instance.destroy").await;
    assert!(db::instances::get(production).await.unwrap().is_none());
    assert!(db::routes::by_domain(TRACKER).await.unwrap().is_none());
    assert!(
        db::sql("SELECT 1 FROM analytics_tracking WHERE instance_id = ?1")
            .unwrap()
            .bind(production)
            .select_one()
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = testing)]
async fn instance_analytics_track_the_public_ingress_route_in_front_of_a_private_instance(
    app: Application,
) {
    const PRIVATE: &str = "site.orbit";
    const PUBLIC: &str = "site.example.com";
    const TRACKER: &str = "analytics.site.example.com";
    record_serving().await;
    seed_stack_node(&app).await;
    seed_node(&app, INGRESS, "ingress", Ipv4Addr::new(10, 44, 0, 3)).await;
    let (_, production) = seed_production_instance(PRIVATE).await;
    let front = seed_public_proxy(PUBLIC, "https://site.orbit").await;
    // A private proxy and a managed restricted proxy to the same upstream are not fronts.
    let private_proxy = db::routes::insert(
        &db::routes::NewRoute {
            domain: "site.example.com.orbit".into(),
            publication: "private".into(),
            node: INGRESS.into(),
            instance_id: None,
            web_root: None,
            upstream: Some("https://site.orbit:443".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    db::routes::set_status(private_proxy, "active", Utc::now())
        .await
        .unwrap();
    app.post("/api/v1/extensions/analytics/enable")
        .await
        .assert_ok();
    let started = app.post(STACK).json(json!({"node": NODE})).await;
    wait_for(&app, &started.json()["data"], "analytics.enable").await;
    seed_plausible_tls().await;
    let url = format!("/api/v1/instances/{production}/analytics");

    app.post(&url)
        .json(json!({"domain": "other.example.com"}))
        .await
        .assert_status(409)
        .assert_json_path("error.code", "analytics.source_unavailable");
    app.post(&url)
        .json(json!({"domain": PUBLIC, "extra": true}))
        .await
        .assert_status(422)
        .assert_json_path("error.code", "validation.failed");

    let started = tool(
        &app,
        "instance-analytics-enable",
        json!({"instance": production}),
    )
    .await;
    wait_for(&app, &started["operation"], "instance_analytics.enable").await;
    let tracker = db::routes::by_domain(TRACKER).await.unwrap().unwrap();
    assert_eq!(tracker.node, INGRESS);
    assert_eq!(tracker.publication, "public");
    assert!(
        tracker
            .upstream
            .as_deref()
            .is_some_and(|upstream| upstream.starts_with("https://10.44.0.9:")),
        "{tracker:?}"
    );
    assert_eq!(
        tracker.restricted_proxy,
        Some(orbit_proto::ingress::RestrictedProxy::new(
            vec!["/js/*".into(), "/api/event".into()],
            "analytics.orbit".into()
        ))
    );
    assert!(
        db::routes::by_domain("analytics.site.orbit")
            .await
            .unwrap()
            .is_none()
    );
    let shown = app.get(&url).await.json()["data"].clone();
    assert_eq!(shown["enabled"], true);
    assert_eq!(shown["domain"], PUBLIC);
    assert_eq!(
        shown["dashboard_url"],
        "https://analytics.orbit/site.example.com"
    );
    assert_eq!(shown["hosts"][0]["node"], INGRESS);
    assert_eq!(shown["hosts"][0]["publication"], "public");
    assert_eq!(
        shown["hosts"][0]["dns"],
        json!({"type": "CNAME", "name": TRACKER, "value": PUBLIC})
    );
    assert_eq!(
        shown["snippet"],
        "<script defer data-domain=\"site.example.com\" data-api=\"https://analytics.site.example.com/api/event\" src=\"https://analytics.site.example.com/js/script.js\"></script>"
    );

    // The binding keeps its domain, even once a second public Route makes the default ambiguous.
    seed_public_proxy("www.site.example.com", "https://site.orbit:443").await;
    let again = app.post(&url).await;
    again.assert_status(202);
    wait_for(&app, &again.json()["data"], "instance_analytics.enable").await;
    app.post(&url)
        .json(json!({"domain": PRIVATE}))
        .await
        .assert_status(409)
        .assert_json_path("error.code", "analytics.domain_changed");
    assert_eq!(
        db::sql("SELECT domain, host FROM analytics_tracking WHERE instance_id = ?1")
            .unwrap()
            .bind(production)
            .select_one()
            .await
            .unwrap()
            .map(|row| (
                row.try_get::<String>(0).unwrap(),
                row.try_get::<String>(1).unwrap()
            )),
        Some((PUBLIC.to_owned(), TRACKER.to_owned()))
    );

    let disabled = app.request(Method::DELETE, &url).await;
    wait_for(&app, &disabled.json()["data"], "instance_analytics.disable").await;
    assert!(db::routes::by_domain(TRACKER).await.unwrap().is_none());
    assert!(db::routes::get(front).await.unwrap().is_some());
    app.post(&url)
        .await
        .assert_status(409)
        .assert_json_path("error.code", "analytics.source_ambiguous");

    // Naming the Instance's own Route keeps the direct private tracking host.
    let direct = app.post(&url).json(json!({"domain": PRIVATE})).await;
    direct.assert_status(202);
    wait_for(&app, &direct.json()["data"], "instance_analytics.enable").await;
    let tracker = db::routes::by_domain("analytics.site.orbit")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tracker.node, NODE);
    assert_eq!(tracker.publication, "private");
    app.get(&url)
        .await
        .assert_json_path("data.domain", PRIVATE)
        .assert_json_path("data.enabled", true);
}
