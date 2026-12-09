//! The GitHub App family against recorded GitHub answers (laravel-rust's HTTP fake): no request leaves the test.

use crate::api::tests::GatewayRequests;
use axum::http::{Method, StatusCode};
use laravel::Application;
use laravel::http::client;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, state};
use crate::db::{self, github as gdb};

use orbit_gateway_test_support::github::{TEST_KEY, store_app_with_secret};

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
        .header("host", "gw.example:8443")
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
    ] {
        assert!(names.iter().any(|n| n == name), "{name}");
    }
    assert!(!names.iter().any(|n| n == "github-app-adopt"));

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
            .starts_with("http://gw.example:8443/api/v1/github/app/register?state=")
    );
    let (body, error) = tool(
        &s,
        "github-app-install",
        json!({"gateway_url": "https://other.example"}),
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
    let _http = client::fake().with("api.github.com/app/installations?*", installations_page());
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
    let _http = client::fake().with("api.github.com/app/installations?*", installations_page());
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
