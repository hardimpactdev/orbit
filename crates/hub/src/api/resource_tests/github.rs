//! The GitHub App family against recorded GitHub answers (laravel-rust's HTTP fake): no request leaves the test.

use crate::api::tests::HubRequests;
use axum::http::{Method, StatusCode};
use laravel::Application;
use laravel::http::client;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, state};
use crate::db::{self, github as gdb};

use orbit_hub_test_support::github::{TEST_KEY, store_app_with_secret};

const WEBHOOK_SECRET: &str = "whsec-test-0123456789abcdef";

/// GitHub's answer to a manifest conversion.
fn conversion() -> Value {
    json!({
        "id": 77, "slug": "orbit-acme", "name": "Orbit Acme", "node_id": "x",
        "owner": {"login": "acme", "type": "Organization"},
        "html_url": "https://github.com/apps/orbit-acme",
        "client_id": "Iv1.x", "client_secret": "client-secret-not-kept",
        "webhook_secret": WEBHOOK_SECRET,
        "pem": TEST_KEY,
    })
}

/// GitHub's `GET /app` answer for App 77.
fn app_answer() -> Value {
    let mut a = conversion();
    for k in ["pem", "webhook_secret", "client_secret", "client_id"] {
        a.as_object_mut().unwrap().remove(k);
    }
    a
}

fn installations_page() -> Value {
    json!([
        {"id": 8, "app_id": 77, "account": {"login": "acme", "type": "Organization"},
         "repository_selection": "selected", "suspended_at": null},
        {"id": 9, "app_id": 77, "account": {"login": "nick", "type": "User"},
         "repository_selection": "all", "suspended_at": "2026-12-01T00:00:00Z"},
    ])
}

/// No answer of the family holds the key, the webhook secret or a token.
fn holds_no_secret(body: &Value) {
    let text = body.to_string();
    for secret in [
        "PRIVATE KEY",
        WEBHOOK_SECRET,
        "client-secret-not-kept",
        "ghs_",
    ] {
        assert!(!text.contains(secret), "an answer holds a secret: {text}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn the_family_requires_peer_identity_except_browser_and_webhook_routes(app: Application) {
    let s = state(&app).await;
    for (method, uri) in [
        (Method::GET, "/api/v1/github/app"),
        (Method::POST, "/api/v1/github/app/install"),
        (Method::POST, "/api/v1/github/app/sync"),
        (Method::POST, "/api/v1/github/app/adopt"),
        (Method::DELETE, "/api/v1/github/app"),
        (Method::PUT, WEBHOOK_CONFIG),
        (Method::DELETE, WEBHOOK_CONFIG),
        (Method::POST, "/api/v1/github/app/webhook/catchup"),
    ] {
        let res = s.app.request(method, uri).with_ip([10, 44, 0, 99]).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{uri}");
    }
    let res = s.app.get("/api/v1/github/app/register?state=x").await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

async fn mcp(s: &TestState, method: &str, params: Value) -> Value {
    let res = s
        .app
        .request(Method::POST, "/mcp")
        .header("host", "hub.orbit:8443")
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .await;
    serde_json::from_str(&res.text()).unwrap()
}

async fn tool(s: &TestState, name: &str, arguments: Value) -> (Value, bool) {
    let res = mcp(
        s,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
    .await;
    let result = &res["result"];
    (
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap(),
        result["isError"].as_bool().unwrap(),
    )
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn mcp_serves_the_family_but_never_takes_a_key(app: Application) {
    let s = state(&app).await;
    let names: Vec<String> = mcp(&s, "tools/list", json!({})).await["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    for name in [
        "github-app-show",
        "github-app-install",
        "github-app-sync",
        "github-app-destroy",
        "github-app-webhook-delete",
        "github-app-webhook-catchup",
    ] {
        assert!(names.iter().any(|n| n == name), "{name}");
    }
    assert!(!names.iter().any(|n| n == "github-app-adopt"));
    assert!(!names.iter().any(|n| n == "github-app-webhook-set"));

    let (body, error) = tool(&s, "github-app-show", json!({})).await;
    assert!(error);
    assert_eq!(body["error"]["code"], "github.app_missing");
    // The first registration uses the request's host like the HTTP route.
    let (body, error) = tool(&s, "github-app-install", json!({})).await;
    assert!(!error, "{body}");
    assert!(
        body["data"]["url"]
            .as_str()
            .unwrap()
            .starts_with("http://hub.orbit:8443/api/v1/github/app/register?state=")
    );
    let (body, error) = tool(
        &s,
        "github-app-install",
        json!({"hub_url": "https://other.example"}),
    )
    .await;
    assert!(!error, "{body}");
    assert_eq!(body["data"]["step"], "register");
    assert!(
        body["data"]["url"]
            .as_str()
            .unwrap()
            .starts_with("https://other.example/api/v1/github/app/register?state=")
    );

    store_app_with_secret(TEST_KEY, None).await;
    let _http = client::fake()
        .with("api.github.com/app", app_answer())
        .with("api.github.com/app/installations?*", installations_page())
        .prevent_stray_requests();
    let (body, error) = tool(&s, "github-app-sync", json!({})).await;
    assert!(!error, "{body}");
    assert_eq!(body["data"]["installations"].as_array().unwrap().len(), 2);
    let (body, error) = tool(&s, "github-app-destroy", json!({})).await;
    assert!(!error);
    holds_no_secret(&body);
    assert!(gdb::app().await.unwrap().is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn activity_records_the_family_without_the_key(app: Application) {
    let s = state(&app).await;
    let _http = client::fake().with("api.github.com/app", app_answer());
    let (status, _) = call(
        &s,
        Method::POST,
        "/api/v1/github/app/adopt",
        Some(json!({"app_id": 77, "private_key": TEST_KEY, "webhook_secret": WEBHOOK_SECRET})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _http = client::fake()
        .with("api.github.com/app", app_answer())
        .with("api.github.com/app/installations?*", installations_page())
        .prevent_stray_requests();
    call(&s, Method::POST, "/api/v1/github/app/sync", None).await;
    let rows = db::sql("SELECT command, properties FROM activities ORDER BY id")
        .unwrap()
        .select()
        .await
        .unwrap();
    let commands: Vec<String> = rows.iter().map(|r| r.try_get(0).unwrap()).collect();
    assert!(
        commands.contains(&"github:app:adopt".to_owned()),
        "{commands:?}"
    );
    assert!(
        commands.contains(&"github:app:sync".to_owned()),
        "{commands:?}"
    );
    for row in rows {
        let properties: String = row.try_get(1).unwrap();
        holds_no_secret(&json!(properties));
        assert!(!properties.contains("MII"), "{properties}");
    }
}

const WEBHOOK_CONFIG: &str = "/api/v1/github/app/webhook";

async fn webhook_ingress() {
    let now = chrono::Utc::now();
    db::insert_node("edge", "192.0.2.1", &[], now)
        .await
        .unwrap();
    db::set_role("edge", "ingress", "active", now)
        .await
        .unwrap();
    crate::presence::test_seen("edge", "0.1.0", now)
        .await
        .unwrap();
}

#[test]
fn managed_webhook_targets_the_agentless_hub_serving_node() {
    use crate::api::tests::{SERVING_IP, SERVING_NODE};
    use crate::bus::fake::Agent;
    use laravel::crypt::{Cipher, Encrypter};
    use orbit_proto::action;

    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|_, _| Ok(json!({})));
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, agent.clone());
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        store_app_with_secret(TEST_KEY, None).await;
        webhook_ingress().await;
        db::record_seal_key("edge", &agent.seal_key("edge"))
            .await
            .unwrap();
        let hub = db::get_node(SERVING_NODE).await.unwrap().unwrap();
        assert!(!hub.agent && hub.roles.is_empty());

        let (status, body) = call(
            &s,
            Method::PUT,
            WEBHOOK_CONFIG,
            Some(json!({
                "domain": "hooks.example.com", "sync_github": false, "webhook_secret": WEBHOOK_SECRET
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["webhook_configured"], true);

        let runs = agent.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].node, "edge");
        assert_eq!(runs[0].kind, action::ROUTE_CADDY_CONVERGE);
        let site = &runs[0].params["sites"][0];
        assert_eq!(site["domain"], "hooks.example.com");
        assert_eq!(site["upstream"], format!("https://{SERVING_IP}:443"));
        assert_eq!(
            site["restricted_proxy"],
            json!({"paths": ["/api/v1/github/webhook", "/api/v1/ci/runner-lease"], "tls_server_name": "hub.orbit"})
        );
    }));
}

/// The webhook Route moves to a strict ingress node only once everyone gets in there. Refused, it stays where it was.
#[test]
fn a_moving_webhook_route_waits_for_the_firewall_of_its_new_node() {
    use crate::bus::fake::Agent;
    use laravel::crypt::{Cipher, Encrypter};
    use orbit_hub_core::firewall::fake;

    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|_, _| Ok(json!({})));
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, agent.clone());
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        store_app_with_secret(TEST_KEY, None).await;
        webhook_ingress().await;
        let now = chrono::Utc::now();
        db::insert_node("next", "192.0.2.3", &[], now)
            .await
            .unwrap();
        db::set_role("next", "ingress", "active", now)
            .await
            .unwrap();
        crate::presence::test_seen("next", "0.1.0", now)
            .await
            .unwrap();
        db::set_nats_key("next", "synthetic-next").await.unwrap();
        for node in ["edge", "next"] {
            db::record_seal_key(node, &agent.seal_key(node))
                .await
                .unwrap();
        }
        agent.keep_firewall("next", fake::Node::default());
        fake::announce_strict(&s, "next").await;
        let publish = async |node: &str| {
            let body = json!({"domain": "hooks.example.com", "node": node, "sync_github": false,
                "webhook_secret": WEBHOOK_SECRET});
            call(&s, Method::PUT, WEBHOOK_CONFIG, Some(body)).await
        };
        let caddy = |node: &str| {
            let runs = agent.runs().into_iter();
            runs.filter(|r| r.node == node && r.kind.starts_with("route."))
                .count()
        };
        let owner = async || {
            let route = db::routes::by_domain("hooks.example.com").await.unwrap();
            route.unwrap().node
        };
        let (status, body) = publish("edge").await;
        assert_eq!(status, StatusCode::OK, "{body}");

        agent.firewall("next", |f| f.fails = Some("firewall.apply_failed"));
        let (status, body) = publish("next").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let last = db::list_operations(&db::OperationFilter::default(), 1).await;
        let (_, last) = last.unwrap().remove(0);
        assert_eq!(last.error_code.as_deref(), Some("firewall.path_not_open"));
        let error = last.error.unwrap();
        assert!(error.contains("firewall.apply_failed"), "{error}");
        assert_eq!((caddy("edge"), caddy("next")), (1, 0));
        assert_eq!(owner().await, "edge");

        agent.firewall("next", |f| f.fails = None);
        let (status, body) = publish("next").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(caddy("next"), 1);
        assert_eq!(owner().await, "next");
    }));
}

/// The Hub restarts after the new node took the webhook site and before the move is on record. Both nodes go back to that: the
/// previous one serves the webhook, and the new one drops it.
#[test]
fn a_restart_during_a_webhook_move_restores_the_previous_node() {
    use crate::bus::fake::Agent;
    use laravel::crypt::{Cipher, Encrypter};
    use orbit_proto::action;
    use std::collections::BTreeSet;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|_, _| Ok(json!({})));
    let first = crate::app::testing_on(&path, &key, agent.clone());
    laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&first).await;
        store_app_with_secret(TEST_KEY, None).await;
        webhook_ingress().await;
        let now = chrono::Utc::now();
        db::insert_node("next", "192.0.2.3", &[], now)
            .await
            .unwrap();
        db::set_role("next", "ingress", "active", now)
            .await
            .unwrap();
        crate::presence::test_seen("next", "0.1.0", now)
            .await
            .unwrap();
        for node in ["edge", "next"] {
            db::record_seal_key(node, &agent.seal_key(node))
                .await
                .unwrap();
        }
        let publish = async |node: &str| {
            let body = json!({"domain": "hooks.example.com", "node": node, "sync_github": false,
                "webhook_secret": WEBHOOK_SECRET});
            call(&s, Method::PUT, WEBHOOK_CONFIG, Some(body)).await
        };
        let (status, body) = publish("edge").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        agent.hold_kind(action::ROUTE_CADDY_CHANGE);
        tokio::select! {
            answer = publish("next") => panic!("the move ended: {answer:?}"),
            () = agent.wait_for_held_receipt() => {}
        }
    }));
    drop(first);
    agent.hold(false);
    let before = agent.runs().len();

    let second = crate::app::testing_on(&path, &key, agent.clone());
    laravel::testing::__run(second.scope(async || {
        let s = state(&second).await;
        for node in ["edge", "next"] {
            crate::presence::test_seen(node, "0.1.0", chrono::Utc::now())
                .await
                .unwrap();
        }
        let unsettled = crate::api::routes::unsettled_nodes().await.unwrap();
        let both = ["edge", "next"].map(str::to_owned);
        assert_eq!(unsettled, BTreeSet::from(both));
        crate::operations::resume(&s).await.unwrap();
        crate::api::routes::restore_recorded(&s, unsettled).await;
        let recent = db::list_operations(&db::OperationFilter::default(), 2).await;
        for (_, op) in recent.unwrap() {
            assert_eq!(op.kind, "route.caddy_converge");
            let done = crate::api::tests::finished(&s, &op.id.to_string()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
        }
        let route = db::routes::by_domain("hooks.example.com").await.unwrap();
        assert_eq!(route.unwrap().node, "edge");
        let runs = agent.runs().split_off(before);
        let sites = |node: &str| {
            let last = runs
                .iter()
                .rfind(|r| r.node == node && r.kind == action::ROUTE_CADDY_CONVERGE);
            last.unwrap().params["sites"].as_array().unwrap().clone()
        };
        assert_eq!(sites("edge")[0]["domain"], "hooks.example.com");
        assert!(sites("next").is_empty());
    }));
}

const HUB_WITHOUT_ADDRESS: &str = "hub";

fn hub_without_address() -> Application {
    crate::app::testing_with(|state| state.serving_node = Some(HUB_WITHOUT_ADDRESS.into()))
}

#[laravel::test(app = hub_without_address)]
async fn managed_webhook_requires_a_hub_wireguard_address(app: Application) {
    use crate::api::tests::SERVING_NODE;

    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, None).await;
    webhook_ingress().await;
    let now = chrono::Utc::now();
    db::insert_node(HUB_WITHOUT_ADDRESS, "192.0.2.2", &[], now)
        .await
        .unwrap();
    db::access::add_grant(SERVING_NODE, HUB_WITHOUT_ADDRESS, now)
        .await
        .unwrap();

    let (status, body) = call(
        &s,
        Method::PUT,
        WEBHOOK_CONFIG,
        Some(json!({
            "domain": "hooks.example.com", "sync_github": false, "webhook_secret": WEBHOOK_SECRET
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "github.hub_unavailable");
    assert!(
        db::routes::by_domain("hooks.example.com")
            .await
            .unwrap()
            .is_none()
    );
}

#[test]
fn managed_webhook_publishes_reuses_replaces_and_withdraws_its_route() {
    use crate::api::tests::{SERVING_IP, SERVING_NODE, assert_operations_hold_none_of};
    use crate::bus::fake::Agent;
    use crate::db::{activities, routes};
    use chrono::Utc;
    use laravel::crypt::{Cipher, Encrypter};
    use orbit_proto::action;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let fail_withdrawal = Arc::new(AtomicBool::new(false));
    let fail = fail_withdrawal.clone();
    let agent = Agent::new(move |kind, params| {
        if kind == action::ROUTE_CADDY_CONVERGE
            && params["sites"].as_array().is_some_and(|sites| {
                sites.len() == 1 && sites[0]["domain"] == "new-hooks.example.com"
            })
            && fail.swap(false, Ordering::Relaxed)
        {
            return Err(orbit_proto::ActionError::from(
                "Caddy refused to withdraw the old site",
            ));
        }
        Ok(json!({}))
    });
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, agent.clone());
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (status, body) = call(
            &s,
            Method::PUT,
            WEBHOOK_CONFIG,
            Some(json!({"domain": "hooks.example.com"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "github.app_missing");

        store_app_with_secret(TEST_KEY, None).await;
        let (status, body) = call(
            &s,
            Method::PUT,
            WEBHOOK_CONFIG,
            Some(json!({"domain": "hooks.example.com", "sync_github": false})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "validation_failed");
        assert_eq!(
            body["error"]["details"]["webhook_secret"],
            json!(["Provide webhook_secret when sync_github is false."])
        );
        assert!(gdb::app().await.unwrap().unwrap().webhook_secret.is_none());

        let now = Utc::now();
        db::set_role(SERVING_NODE, "hub", "active", now)
            .await
            .unwrap();
        webhook_ingress().await;
        db::record_seal_key("edge", &agent.seal_key("edge"))
            .await
            .unwrap();

        for domain in [
            "Hooks.example.com",
            "127.0.0.1",
            "hooks.orbit",
            "hooks.test",
        ] {
            let (status, _) = call(
                &s,
                Method::PUT,
                WEBHOOK_CONFIG,
                Some(json!({"domain": domain})),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{domain}");
        }
        let (status, _) = call(
            &s,
            Method::PUT,
            WEBHOOK_CONFIG,
            Some(json!({
                "domain": "hooks.example.com", "node": SERVING_NODE
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(agent.runs().is_empty());

        let mut metadata = app_answer();
        metadata["events"] = json!(["push"]);
        let http = client::fake()
            .with("api.github.com/app", metadata)
            .with(
                "api.github.com/app/hook/config",
                client::sequence()
                    .push(200)
                    .push(200)
                    .push(500)
                    .push(
                        client::response()
                            .status(500)
                            .json(json!({"secret": WEBHOOK_SECRET})),
                    )
                    .push(200),
            )
            .prevent_stray_requests();

        let response = s
            .app
            .request(Method::PUT, WEBHOOK_CONFIG)
            .json(json!({"domain": "hooks.example.com"}))
            .await;
        assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
        assert_eq!(response.header("cache-control"), Some("no-store"));
        let answer: Value = serde_json::from_str(&response.text()).unwrap();
        let id = answer["data"]["webhook_route_id"].as_i64().unwrap();
        assert_eq!(answer["data"]["webhook_domain"], "hooks.example.com");
        assert_eq!(answer["data"]["webhook_configured"], true);
        assert_eq!(answer["data"]["events"], json!(["push"]));
        assert_eq!(answer["data"]["webhook_events_ok"], false);
        let url = "https://hooks.example.com/api/v1/github/webhook";
        assert_eq!(answer["data"]["webhook_url"], url);

        let stored = gdb::app().await.unwrap().unwrap();
        let configured_at = stored
            .webhook_configured_at
            .expect("initial configuration time");
        let generated = stored.webhook_secret.unwrap().into_inner();
        assert_eq!(generated.len(), 48);
        assert!(!response.text().contains(&generated));
        assert!(answer["data"].get("webhook_secret").is_none());
        let ciphertext = db::sql("SELECT webhook_secret FROM github_app")
            .unwrap()
            .scalar::<String>()
            .await
            .unwrap()
            .unwrap();
        assert!(!ciphertext.contains(&generated));

        let runs = agent.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].node, "edge");
        assert_eq!(runs[0].kind, action::ROUTE_CADDY_CONVERGE);
        let site = &runs[0].params["sites"][0];
        assert_eq!(site["domain"], "hooks.example.com");
        assert_eq!(site["upstream"], format!("https://{SERVING_IP}:443"));
        assert_eq!(site["publication"], "public");
        assert_eq!(
            site["restricted_proxy"],
            json!({
                "paths": ["/api/v1/github/webhook", "/api/v1/ci/runner-lease"],
                "tls_server_name": "hub.orbit"
            })
        );

        let (status, answer) = call(
            &s,
            Method::PUT,
            WEBHOOK_CONFIG,
            Some(json!({
                "domain": "hooks.example.com", "node": "edge", "webhook_secret": WEBHOOK_SECRET
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["data"]["webhook_route_id"], id);
        assert_eq!(agent.runs().len(), 1);
        holds_no_secret(&answer);
        let previous = gdb::app().await.unwrap().unwrap();
        assert_eq!(previous.webhook_configured_at, Some(configured_at));
        assert_eq!(
            previous.webhook_secret.as_ref().unwrap().as_str(),
            WEBHOOK_SECRET
        );

        let sent = http.sent();
        assert_eq!(
            sent.iter()
                .map(|request| request.method().clone())
                .collect::<Vec<_>>(),
            [Method::PATCH, Method::GET, Method::PATCH, Method::GET]
        );
        for (request, secret) in sent
            .iter()
            .filter(|request| request.method() == Method::PATCH)
            .zip([generated.as_str(), WEBHOOK_SECRET])
        {
            assert!(
                request
                    .header("authorization")
                    .unwrap()
                    .starts_with("Bearer ")
            );
            let patch: Value = request.json().unwrap();
            assert_eq!(patch["url"], url);
            assert_eq!(patch["content_type"], "json");
            assert_eq!(patch["insecure_ssl"], "0");
            assert!(patch["secret"] == secret);
        }

        let route = format!("/api/v1/routes/{id}");
        for (method, body) in [
            (Method::DELETE, None),
            (
                Method::PATCH,
                Some(json!({"domain": "changed.example.com"})),
            ),
        ] {
            let (status, answer) = call(&s, method, &route, body).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(answer["error"]["code"], "route.extension_managed");
        }

        db::insert_node("edge-next", "192.0.2.2", &[], now)
            .await
            .unwrap();
        db::set_role("edge-next", "ingress", "active", now)
            .await
            .unwrap();
        db::record_seal_key("edge-next", &agent.seal_key("edge-next"))
            .await
            .unwrap();
        crate::presence::test_seen("edge-next", "0.1.0", now)
            .await
            .unwrap();

        let (status, answer) = call(
            &s,
            Method::PUT,
            WEBHOOK_CONFIG,
            Some(json!({
                "domain": "hooks.example.com", "node": "edge-next", "webhook_secret": WEBHOOK_SECRET
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{answer}");
        assert_eq!(routes::get(id).await.unwrap().unwrap().node, "edge");
        let delta: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|run| run.kind == action::ROUTE_CADDY_CHANGE)
            .collect();
        assert_eq!(delta.len(), 4);
        for (index, node) in ["edge-next", "edge", "edge", "edge-next"]
            .into_iter()
            .enumerate()
        {
            assert_eq!(delta[index].node, node);
        }
        assert_eq!(delta[0].params["sites"][0]["id"], id);
        assert_eq!(delta[1].params["remove"], json!([id]));
        assert_eq!(delta[2].params["sites"][0]["id"], id);
        assert_eq!(delta[3].params["remove"], json!([id]));

        let (status, answer) = call(
            &s,
            Method::PUT,
            WEBHOOK_CONFIG,
            Some(json!({
                "domain": "hooks.example.com", "node": "edge-next",
                "webhook_secret": WEBHOOK_SECRET, "sync_github": false
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["data"]["webhook_route_id"], id);
        assert_eq!(routes::get(id).await.unwrap().unwrap().node, "edge-next");
        db::set_role("edge", "ingress", "failed", now)
            .await
            .unwrap();
        let previous = gdb::app().await.unwrap().unwrap();
        assert_eq!(previous.webhook_configured_at, Some(configured_at));

        let failed_secret = "a-synthetic-failed-signing-secret";
        let (status, answer) = call(
            &s,
            Method::PUT,
            WEBHOOK_CONFIG,
            Some(json!({
                "domain": "new-hooks.example.com", "webhook_secret": failed_secret
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{answer}");
        assert_eq!(answer["error"]["code"], "github.unavailable");
        assert!(!answer.to_string().contains(failed_secret));
        holds_no_secret(&answer);
        let restored = gdb::app().await.unwrap().unwrap();
        assert_eq!(
            restored.webhook_configured_at,
            previous.webhook_configured_at
        );
        assert_eq!(restored.webhook_domain, previous.webhook_domain);
        assert_eq!(restored.webhook_route_id, Some(id));
        assert_eq!(restored.webhook_secret.unwrap().as_str(), WEBHOOK_SECRET);
        assert!(routes::get(id).await.unwrap().is_some());
        assert!(
            routes::by_domain("new-hooks.example.com")
                .await
                .unwrap()
                .is_none()
        );

        fail_withdrawal.store(true, Ordering::Relaxed);
        let (status, answer) = call(
            &s,
            Method::PUT,
            WEBHOOK_CONFIG,
            Some(json!({
                "domain": "new-hooks.example.com", "webhook_secret": WEBHOOK_SECRET
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        let new_id = gdb::app().await.unwrap().unwrap().webhook_route_id.unwrap();
        assert_ne!(id, new_id);
        assert!(routes::get(id).await.unwrap().is_some());

        let (status, answer) = call(
            &s,
            Method::PUT,
            WEBHOOK_CONFIG,
            Some(json!({
                "domain": "new-hooks.example.com", "webhook_secret": WEBHOOK_SECRET,
                "sync_github": false
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["data"]["webhook_route_id"], new_id);
        assert!(routes::get(id).await.unwrap().is_none());

        let (status, answer) = call(&s, Method::DELETE, WEBHOOK_CONFIG, None).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["data"]["webhook_configured"], false);
        assert!(routes::get(new_id).await.unwrap().is_none());
        let cleared = gdb::app().await.unwrap().unwrap();
        assert!(cleared.webhook_secret.is_none() && cleared.webhook_domain.is_none());
        assert!(cleared.webhook_route_id.is_none() && cleared.webhook_configured_at.is_none());

        let (status, answer) = call(&s, Method::PUT, WEBHOOK_CONFIG, Some(json!({
            "domain": "hooks.example.com", "sync_github": false, "webhook_secret": WEBHOOK_SECRET
        }))).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let id = answer["data"]["webhook_route_id"].as_i64().unwrap();
        gdb::record_delivery("old", None, "push", Utc::now())
            .await
            .unwrap();
        let (status, answer) = call(&s, Method::DELETE, "/api/v1/github/app", None).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert!(routes::get(id).await.unwrap().is_none());
        assert!(!gdb::has_delivery("old").await.unwrap());
        assert!(gdb::app().await.unwrap().is_none());
        http.assert_sent_count(8);

        let rows = activities::list(
            &activities::Filter {
                command: Some("github:app:webhook:set"),
                ..Default::default()
            },
            30,
        )
        .await
        .unwrap();
        assert!(
            rows.iter()
                .any(|row| row.error_code.as_deref() == Some("github.unavailable"))
        );
        for row in rows {
            let activity = serde_json::to_string(&row).unwrap();
            for secret in [
                WEBHOOK_SECRET,
                generated.as_str(),
                failed_secret,
                "webhook_secret",
            ] {
                assert!(
                    !activity.contains(secret),
                    "webhook activity exposed secret input"
                );
            }
        }
        assert_operations_hold_none_of(&[WEBHOOK_SECRET, &generated, failed_secret]).await;
    }));
}

#[laravel::test(app = crate::app::testing)]
async fn webhook_catchup_uses_github_attempts_and_does_not_queue_the_same_retry_twice(
    app: Application,
) {
    use chrono::{TimeDelta, Utc};

    let s = state(&app).await;
    let path = "/api/v1/github/app/webhook/catchup";
    let (status, answer) = call(&s, Method::POST, path, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        answer["data"],
        json!({"checked": 0, "redelivered": 0, "skipped": 0})
    );

    store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
    let now = Utc::now();
    gdb::set_webhook(
        77,
        WEBHOOK_SECRET,
        "hooks.example.com",
        1,
        now - TimeDelta::hours(1),
    )
    .await
    .unwrap();
    gdb::record_delivery("local", None, "push", now)
        .await
        .unwrap();
    let attempt = |id, guid, minutes, status_code| {
        json!({
            "id": id, "guid": guid, "delivered_at": now - TimeDelta::minutes(minutes),
            "redelivery": false, "status_code": status_code, "event": "push"
        })
    };
    let first = json!([
        attempt(12, "ok", 1, 202),
        attempt(11, "permanent", 2, 400),
        attempt(10, "local", 3, 500),
        attempt(9, "later", 4, 500),
        attempt(8, "permanent", 5, 400),
    ]);
    let second = json!([
        attempt(7, "ok", 6, 500),
        attempt(6, "permanent", 7, 400),
        attempt(5, "earlier", 8, 503),
        attempt(4, "later", 9, 500),
        attempt(3, "too-old", 61, 500),
    ]);
    let http = client::fake()
        .with(
            "api.github.com/app/hook/deliveries?per_page=100",
            client::response().json(first).header(
                "link",
                "<https://api.github.com/app/hook/deliveries?cursor=next%2Fpage>; rel=\"next\"",
            ),
        )
        .with(
            "api.github.com/app/hook/deliveries?per_page=100&cursor=next%2Fpage",
            client::response().json(second).header(
                "link",
                "<https://api.github.com/app/hook/deliveries?cursor=unused>; rel=\"next\"",
            ),
        )
        .with("api.github.com/app/hook/deliveries/5/attempts", 202)
        .with("api.github.com/app/hook/deliveries/9/attempts", 202)
        .prevent_stray_requests();

    let pass = || call(&s, Method::POST, path, None);
    let (a, b) = tokio::join!(pass(), pass());
    assert_eq!((a.0, b.0), (StatusCode::OK, StatusCode::OK), "{a:?} {b:?}");
    let answers = [a.1["data"].clone(), b.1["data"].clone()];
    assert!(answers.contains(&json!({"checked": 5, "redelivered": 2, "skipped": 3})));
    assert!(answers.contains(&json!({"checked": 5, "redelivered": 0, "skipped": 5})));
    let posts: Vec<_> = http
        .sent()
        .into_iter()
        .filter(|request| request.method() == Method::POST)
        .map(|request| request.url().to_owned())
        .collect();
    assert_eq!(
        posts,
        [
            "https://api.github.com/app/hook/deliveries/5/attempts",
            "https://api.github.com/app/hook/deliveries/9/attempts",
        ]
    );
    assert!(
        !gdb::has_delivery("earlier").await.unwrap(),
        "202 only queues a replay"
    );
    http.assert_sent_count(6);
}

#[laravel::test(app = crate::app::testing)]
async fn webhook_catchup_caps_pages_and_redelivery_requests(app: Application) {
    use chrono::{TimeDelta, Utc};

    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
    let now = Utc::now();
    let http = client::fake()
        .with(
            "api.github.com/app/hook/deliveries?*",
            move |request: &client::Request| {
                let url = reqwest::Url::parse(request.url()).unwrap();
                let page: u64 = url
                    .query_pairs()
                    .find(|(key, _)| key == "cursor")
                    .map_or(0, |(_, cursor)| cursor.parse().unwrap());
                assert!(page < 5);
                let first = 60 - page * 12;
                let deliveries: Vec<_> = (first - 11..=first).rev().map(|id| json!({
                "id": id, "guid": format!("delivery-{id}"),
                "delivered_at": now - TimeDelta::seconds(60 - i64::try_from(id).unwrap()),
                "redelivery": false, "status_code": 500, "event": "push"
            })).collect();
                client::response().json(json!(deliveries)).header(
                    "link",
                    &format!(
                        "<https://api.github.com/app/hook/deliveries?cursor={}>; rel=\"next\"",
                        page + 1
                    ),
                )
            },
        )
        .with("api.github.com/app/hook/deliveries/*/attempts", 202)
        .prevent_stray_requests();
    let (status, answer) = call(&s, Method::POST, "/api/v1/github/app/webhook/catchup", None).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        answer["data"],
        json!({"checked": 60, "redelivered": 50, "skipped": 10})
    );
    let requests = http.sent();
    assert_eq!(requests.len(), 55);
    for (index, request) in (1..=50).zip(&requests[5..]) {
        assert_eq!(request.method(), Method::POST);
        assert!(request.url().ends_with(&format!("/{index}/attempts")));
    }
}

/// GitHub exchanges a code only with the `redirect_uri` its flow started with: a flow finishes with the callback stored
/// with it, and one without a stored callback is refused before GitHub is asked.
#[laravel::test(app = crate::app::testing)]
async fn an_oauth_flow_finishes_with_the_callback_it_started_with(app: Application) {
    use crate::api::tests::SERVING_NODE;
    use crate::db::github_auth;
    use crate::github::user_auth::{OAUTH_CALLBACK_URL, hash_state};
    use chrono::{TimeDelta, Utc};

    let s = state(&app).await;
    let now = Utc::now();
    github_auth::set_app_oauth("Iv1.testclient", "secret-value-12345", now)
        .await
        .unwrap();
    let serving = crate::db::node_ids::require(SERVING_NODE).await.unwrap();
    const STORED: &str = "https://hub.mesh/api/v1/github/oauth/callback";
    for flow in ["stored-flow", "flow-without-callback"] {
        github_auth::insert_oauth_state(
            &hash_state(flow),
            0,
            serving,
            "stored-verifier",
            STORED,
            now + TimeDelta::minutes(10),
            now,
        )
        .await
        .unwrap();
    }
    crate::db::sql("UPDATE github_oauth_states SET redirect_uri = NULL WHERE state_hash = ?1")
        .unwrap()
        .bind(hash_state("flow-without-callback"))
        .statement()
        .await
        .unwrap();
    let (status, started) = call(&s, Method::POST, "/api/v1/github/oauth/start", None).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let authorize = started["data"]["authorize_url"].as_str().unwrap();
    assert!(
        authorize.contains(
            "redirect_uri=https%3A%2F%2Fhub.orbit%2Fapi%2Fv1%2Fgithub%2Foauth%2Fcallback"
        ),
        "{authorize}"
    );
    let newer = authorize
        .split_once("&state=")
        .and_then(|(_, rest)| rest.split_once('&'))
        .unwrap()
        .0;

    let refused = s
        .app
        .get("/api/v1/github/oauth/callback?code=synthetic&state=flow-without-callback")
        .await;
    assert_ne!(refused.status(), StatusCode::OK, "{}", refused.text());

    for (given, callback) in [("stored-flow", STORED), (newer, OAUTH_CALLBACK_URL)] {
        let http = client::fake()
            .with(
                "github.com/login/oauth/access_token",
                json!({"access_token": "synthetic-user-token"}),
            )
            .with("api.github.com/user", json!({"login": "nick", "id": 7}))
            .prevent_stray_requests();
        let answer = s
            .app
            .get(format!(
                "/api/v1/github/oauth/callback?code=synthetic&state={given}"
            ))
            .await;
        assert_eq!(answer.status(), StatusCode::OK, "{}", answer.text());
        http.assert_sent(|request| {
            request.url().ends_with("/login/oauth/access_token")
                && String::from_utf8_lossy(request.body()).contains(callback)
        });
    }
}

/// A pending flow is the node's that started it: it finishes after a rename, and not from a node that has the name and
/// the profile now.
#[laravel::test(app = crate::app::testing)]
async fn an_oauth_flow_follows_its_node_and_not_its_name(app: Application) {
    use crate::api::tests::SERVING_NODE;
    use crate::db::github_auth;
    use crate::github::user_auth::{OAUTH_CALLBACK_URL, hash_state};
    use chrono::{TimeDelta, Utc};

    let s = state(&app).await;
    let now = Utc::now();
    github_auth::set_app_oauth("Iv1.testclient", "secret-value-12345", now)
        .await
        .unwrap();
    let ip = std::net::Ipv4Addr::new(10, 44, 0, 61);
    let operator = async |ip: std::net::Ipv4Addr| {
        crate::db::access::insert_operator_node("laptop", &ip.to_string(), "macos", now)
            .await
            .unwrap();
        crate::db::access::add_grant("laptop", SERVING_NODE, now)
            .await
            .unwrap();
        crate::db::node_ids::require("laptop").await.unwrap()
    };
    let laptop = operator(ip).await;
    for (flow, profile) in [("renamed", 0), ("replaced", 0), ("other-profile", 7)] {
        github_auth::insert_oauth_state(
            &hash_state(flow),
            profile,
            laptop,
            "stored-verifier",
            OAUTH_CALLBACK_URL,
            now + TimeDelta::minutes(10),
            now,
        )
        .await
        .unwrap();
    }
    let finish = async |ip: std::net::Ipv4Addr, flow: &str| {
        let _http = client::fake()
            .with(
                "github.com/login/oauth/access_token",
                json!({"access_token": "synthetic-user-token"}),
            )
            .with("api.github.com/user", json!({"login": "nick", "id": 7}))
            .prevent_stray_requests();
        s.app
            .get(format!(
                "/api/v1/github/oauth/callback?code=synthetic&state={flow}"
            ))
            .with_ip(ip)
            .await
    };
    crate::db::sql("UPDATE nodes SET name = 'renamed' WHERE name = 'laptop'")
        .unwrap()
        .update()
        .await
        .unwrap();
    let answer = finish(ip, "renamed").await;
    assert_eq!(answer.status(), StatusCode::OK, "{}", answer.text());
    let other = std::net::Ipv4Addr::new(10, 44, 0, 62);
    assert_ne!(operator(other).await, laptop);
    for (ip, flow) in [(other, "replaced"), (ip, "other-profile")] {
        let answer = finish(ip, flow).await;
        assert_eq!(answer.status(), StatusCode::FORBIDDEN, "{flow}");
        assert_eq!(
            answer.json()["error"]["code"],
            "github.oauth_caller_mismatch"
        );
    }
}
