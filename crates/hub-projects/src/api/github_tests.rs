//! The GitHub App family against recorded GitHub answers (laravel-rust's HTTP fake): no request leaves the test.

use crate::api::tests::HubRequests;
use axum::http::{Method, StatusCode};
use chrono::{TimeDelta, Utc};
use hmac::{Hmac, Mac};
use laravel::Application;
use laravel::http::client::{self, Request};
use serde_json::{Value, json};
use sha2::Sha256;

use crate::api::tests::{TestState, call, state};
use crate::db::{self, github as gdb};
use crate::github::checks::{RequiredCheckState, required_check};
use crate::github::read_cache::Permission;
use crate::github::{GitHubError, Repository};

use orbit_hub_test_support::github::{TEST_KEY, store_app_with_secret};

pub(super) const WEBHOOK_SECRET: &str = "whsec-test-0123456789abcdef";

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// GitHub's answer to a manifest conversion.
fn conversion() -> Value {
    json!({
        "id": 77, "slug": "orbit-acme", "name": "Orbit Acme", "node_id": "x",
        "owner": {"login": "acme", "type": "Organization"},
        "html_url": "https://github.com/apps/orbit-acme",
        "client_id": "Iv1.x", "client_secret": "client-secret-not-kept",
        "webhook_secret": WEBHOOK_SECRET,
        "pem": TEST_KEY,
        "events": gdb::APP_EVENTS,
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

/// The App JWT a request carries verifies against the test key and names App 77.
fn signed_by_app(request: &Request) -> bool {
    let Some(jwt) = request
        .header("authorization")
        .and_then(|h| h.strip_prefix("Bearer "))
    else {
        return false;
    };
    crate::github::tests::verified_claims(jwt, TEST_KEY)["iss"] == "77"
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

fn state_of(url: &str) -> String {
    url.split_once("state=").unwrap().1.to_owned()
}

#[laravel::test(app = crate::app::testing)]
async fn install_registers_the_webhook_manifest_through_the_callback(app: Application) {
    let s = state(&app).await;
    let (status, body) = call(&s, Method::GET, "/api/v1/github/app", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "github.app_missing");

    let (status, body) = call(
        &s,
        Method::POST,
        "/api/v1/github/app/install",
        Some(
            json!({"name": "Orbit Acme", "owner": "acme", "hub_url": "https://gw.example/",
            "webhook_url": "https://hooks.example/api/v1/github/webhook"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["step"], "register");
    let url = body["data"]["url"].as_str().unwrap();
    assert!(url.starts_with("https://gw.example/api/v1/github/app/register?state="));
    let given = state_of(url);
    assert_eq!(given.len(), 64);
    // Only a hash of the state is stored.
    let stored = gdb::registration().await.unwrap().unwrap();
    assert_ne!(stored.state_hash, given);
    let (_, show) = call(&s, Method::GET, "/api/v1/github/app", None).await;
    assert_eq!(show["data"]["status"], "pending");

    // The browser opens the manifest page without a bearer token.
    let page = s
        .app
        .get(format!("/api/v1/github/app/register?state={given}"))
        .await;
    assert_eq!(page.status(), StatusCode::OK);
    assert_eq!(page.header("cache-control"), Some("no-store"));
    let html = page.text();
    assert!(html.contains(&format!(
        "action=\"https://github.com/organizations/acme/settings/apps/new?state={given}\""
    )));
    assert!(html.contains(
        "&quot;redirect_url&quot;:&quot;https://gw.example/api/v1/github/app/callback&quot;"
    ));
    let manifest: Value = serde_json::from_str(
        &html
            .split_once("name=\"manifest\" value=\"")
            .unwrap()
            .1
            .split_once('"')
            .unwrap()
            .0
            .replace("&quot;", "\""),
    )
    .unwrap();
    assert_eq!(
        manifest["callback_urls"],
        json!([
            "https://gw.example/api/v1/github/oauth/callback",
            "https://hub.orbit/api/v1/github/oauth/callback"
        ])
    );
    assert_eq!(
        manifest["hook_attributes"],
        json!({"url": "https://hooks.example/api/v1/github/webhook", "active": true})
    );
    assert_eq!(manifest["default_permissions"]["actions"], "write");
    assert_eq!(manifest["default_permissions"]["checks"], "read");
    assert_eq!(manifest["default_permissions"]["administration"], "write");
    assert_eq!(manifest["default_permissions"]["issues"], "read");
    assert_eq!(manifest["default_permissions"]["merge_queues"], "read");
    assert_eq!(manifest["default_events"], json!(gdb::APP_EVENTS));
    assert_eq!(gdb::APP_EVENTS.len(), 12);
    assert!(gdb::APP_EVENTS.contains(&"repository"));
    for event in super::merge_events::EVENTS.iter().chain(&["push"]) {
        assert!(
            gdb::APP_EVENTS.contains(event),
            "{event} is handled but not subscribed"
        );
    }
    let wrong = s.app.get("/api/v1/github/app/register?state=nope").await;
    assert_eq!(wrong.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // GitHub redirects back with a one-time code; the Hub exchanges it once.
    let http = client::fake()
        .with(
            "api.github.com/app-manifests/code-1/conversions",
            conversion(),
        )
        .with("api.github.com/app", app_answer())
        .prevent_stray_requests();
    let res = s
        .app
        .get(format!(
            "/api/v1/github/app/callback?state={given}&code=code-1"
        ))
        .await;
    assert_eq!(res.status(), StatusCode::OK, "{}", res.text());
    assert_eq!(res.header("cache-control"), Some("no-store"));
    let body: Value = serde_json::from_str(&res.text()).unwrap();
    holds_no_secret(&body);
    assert_eq!(body["data"]["status"], "registered");
    assert_eq!(body["data"]["app_id"], 77);
    assert_eq!(body["data"]["webhook_configured"], true);
    assert_eq!(body["data"]["webhook_events_ok"], true);
    assert_eq!(
        body["data"]["settings_url"],
        "https://github.com/organizations/acme/settings/apps/orbit-acme"
    );
    http.assert_sent_count(1);

    // The key and webhook secret are stored encrypted.
    let raw: String = db::sql("SELECT private_key || coalesce(webhook_secret, '') FROM github_app")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap();
    assert!(!raw.contains("PRIVATE KEY") && !raw.contains(WEBHOOK_SECRET));
    assert!(gdb::registration().await.unwrap().is_none());

    // A replayed redirect is refused without calling GitHub.
    let replay = s
        .app
        .get(format!(
            "/api/v1/github/app/callback?state={given}&code=code-1"
        ))
        .await;
    assert_eq!(replay.status(), StatusCode::UNPROCESSABLE_ENTITY);
    http.assert_sent_count(1);

    // With an App, install answers the App's install page.
    let (_, body) = call(&s, Method::POST, "/api/v1/github/app/install", None).await;
    assert_eq!(body["data"]["step"], "install");
    assert_eq!(
        body["data"]["url"],
        "https://github.com/apps/orbit-acme/installations/new"
    );
    assert_eq!(body["data"]["accounts_status"], "unknown");
    http.assert_sent_count(2);
}

#[laravel::test(app = crate::app::testing)]
async fn a_failed_exchange_or_an_expired_registration_stores_no_app(app: Application) {
    let s = state(&app).await;
    let (_, body) = call(
        &s,
        Method::POST,
        "/api/v1/github/app/install",
        Some(json!({"hub_url": "http://10.0.0.1:8080"})),
    )
    .await;
    let given = state_of(body["data"]["url"].as_str().unwrap());
    // Without a webhook URL the manifest asks for none, as Orbit's.
    let html = s
        .app
        .get(format!("/api/v1/github/app/register?state={given}"))
        .await
        .text();
    assert!(!html.contains("hook_attributes"));
    assert!(html.contains("action=\"https://github.com/settings/apps/new?state="));

    let _http = client::fake().with("api.github.com/app-manifests/*", 422);
    let res = s
        .app
        .get(format!("/api/v1/github/app/callback?state={given}&code=c"))
        .await;
    assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
    let body: Value = serde_json::from_str(&res.text()).unwrap();
    assert_eq!(body["error"]["code"], "github.registration_failed");
    assert!(gdb::app().await.unwrap().is_none());
    // The state was used up.
    assert!(gdb::registration().await.unwrap().is_none());

    // An expired registration is refused.
    gdb::begin_registration(&gdb::Registration {
        state_hash: super::state_hash("old-state"),
        name: "orbit".into(),
        owner: None,
        hub_url: "http://gw".into(),
        webhook_url: None,
        expires_at: Utc::now() - TimeDelta::seconds(1),
    })
    .await
    .unwrap();
    let res = s
        .app
        .get("/api/v1/github/app/callback?state=old-state&code=c")
        .await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let res = s
        .app
        .get("/api/v1/github/app/register?state=old-state")
        .await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[laravel::test(app = crate::app::testing)]
async fn install_checks_its_input(app: Application) {
    let s = state(&app).await;
    for body in [
        json!({"name": "-bad"}),
        json!({"name": "a".repeat(35)}),
        json!({"owner": "ac me"}),
        json!({"hub_url": "ftp://x"}),
        json!({"hub_url": "https://u:p@gw"}),
        json!({"webhook_url": "http://hooks.example"}),
        json!({"other": 1}),
    ] {
        let (status, _) = call(
            &s,
            Method::POST,
            "/api/v1/github/app/install",
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    assert!(gdb::registration().await.unwrap().is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn show_distinguishes_unobserved_empty_and_ready_webhook_events(app: Application) {
    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
    let (_, show) = call(&s, Method::GET, "/api/v1/github/app", None).await;
    let required = json!([
        "push",
        "check_suite",
        "check_run",
        "status",
        "release",
        "pull_request",
        "merge_group",
        "pull_request_review",
        "pull_request_review_comment",
        "pull_request_review_thread",
        "issue_comment",
        "repository"
    ]);
    assert!(show["data"]["events"].is_null());
    assert_eq!(show["data"]["missing_events"], required);
    assert_eq!(show["data"]["webhook_events_ok"], false);

    // The six events the App subscribed to before merge queue and feedback events joined the list.
    let deployments_only = json!([
        "push",
        "check_suite",
        "check_run",
        "status",
        "release",
        "pull_request"
    ]);
    let mut without_repository = required.clone();
    without_repository.as_array_mut().unwrap().pop();
    let without_pull_request = json!([
        "push",
        "check_suite",
        "check_run",
        "status",
        "release",
        "merge_group",
        "pull_request_review",
        "pull_request_review_comment",
        "pull_request_review_thread",
        "issue_comment",
        "repository"
    ]);
    for (events, missing, ready) in [
        (json!([]), required.clone(), false),
        (
            deployments_only,
            json!([
                "merge_group",
                "pull_request_review",
                "pull_request_review_comment",
                "pull_request_review_thread",
                "issue_comment",
                "repository"
            ]),
            false,
        ),
        (without_pull_request, json!(["pull_request"]), false),
        // An App from before `repository` joined the list.
        (without_repository, json!(["repository"]), false),
        (required, json!([]), true),
    ] {
        let mut answer = app_answer();
        answer["events"] = events.clone();
        let _http = client::fake()
            .with("api.github.com/app", answer)
            .with("api.github.com/app/installations?*", installations_page())
            .prevent_stray_requests();
        let (status, body) = call(&s, Method::POST, "/api/v1/github/app/sync", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, show) = call(&s, Method::GET, "/api/v1/github/app", None).await;
        assert_eq!(show["data"]["events"], events);
        assert_eq!(show["data"]["missing_events"], missing);
        assert_eq!(show["data"]["webhook_events_ok"], ready);
    }
}

#[laravel::test(app = crate::app::testing)]
async fn sync_stores_the_installations_and_keeps_the_last_list_when_github_fails(app: Application) {
    let s = state(&app).await;
    let (status, body) = call(&s, Method::POST, "/api/v1/github/app/sync", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "github.app_missing");

    store_app_with_secret(TEST_KEY, None).await;
    let http = client::fake()
        .with("api.github.com/app", app_answer())
        .with("api.github.com/app/installations?*", installations_page())
        .prevent_stray_requests();
    let (status, body) = call(&s, Method::POST, "/api/v1/github/app/sync", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    holds_no_secret(&body);
    assert_eq!(body["data"]["installations_status"], "current");
    assert_eq!(
        body["data"]["installations"],
        json!([
            {"id": 8, "account": "acme", "type": "organization", "repositories": "selected", "suspended": false},
            {"id": 9, "account": "nick", "type": "user", "repositories": "all", "suspended": true},
        ])
    );
    http.assert_sent(|r| signed_by_app(r) && r.url().contains("per_page=100"));
    drop(http);

    let _http = client::fake().with("api.github.com/*", 500);
    let (status, body) = call(&s, Method::POST, "/api/v1/github/app/sync", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "github.unavailable");
    let (_, show) = call(&s, Method::GET, "/api/v1/github/app", None).await;
    assert_eq!(show["data"]["installations"].as_array().unwrap().len(), 2);

    // An answer that holds another App's installation is not stored.
    let mut foreign = installations_page();
    foreign[1]["app_id"] = json!(1);
    let _http = client::fake()
        .with("api.github.com/app", app_answer())
        .with("api.github.com/app/installations?*", foreign)
        .prevent_stray_requests();
    let (status, _) = call(&s, Method::POST, "/api/v1/github/app/sync", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    // install now lists the accounts that had installed the App.
    let (_, body) = call(&s, Method::POST, "/api/v1/github/app/install", None).await;
    assert_eq!(body["data"]["accounts"], json!(["acme", "nick"]));
    assert_eq!(body["data"]["accounts_status"], "current");
}

#[laravel::test(app = crate::app::testing)]
async fn destroy_forgets_the_app_and_names_github_s_delete_page(app: Application) {
    let s = state(&app).await;
    let (status, _) = call(&s, Method::DELETE, "/api/v1/github/app", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
    let (status, body) = call(&s, Method::DELETE, "/api/v1/github/app", None).await;
    assert_eq!(status, StatusCode::OK);
    holds_no_secret(&body);
    assert_eq!(
        body["data"]["settings_url"],
        "https://github.com/organizations/acme/settings/apps/orbit-acme"
    );
    assert!(gdb::app().await.unwrap().is_none());
    let (status, _) = call(&s, Method::GET, "/api/v1/github/app", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[laravel::test(app = crate::app::testing)]
async fn destroy_with_no_app_answers_404_and_keeps_a_pending_registration(app: Application) {
    let s = state(&app).await;
    let (status, body) = call(
        &s,
        Method::POST,
        "/api/v1/github/app/install",
        Some(json!({"name": "Orbit Acme", "owner": "acme", "hub_url": "https://gw.example"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let given = state_of(body["data"]["url"].as_str().unwrap());

    let (status, body) = call(&s, Method::DELETE, "/api/v1/github/app", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "github.app_missing");

    // The pending registration stays intact so GitHub's callback redirect can still complete.
    assert!(gdb::registration().await.unwrap().is_some());
    let (status, show) = call(&s, Method::GET, "/api/v1/github/app", None).await;
    assert_eq!(status, StatusCode::OK, "{show}");
    assert_eq!(show["data"]["status"], "pending");

    let _http = client::fake()
        .with(
            "api.github.com/app-manifests/code-1/conversions",
            conversion(),
        )
        .prevent_stray_requests();
    let res = s
        .app
        .get(format!(
            "/api/v1/github/app/callback?state={given}&code=code-1"
        ))
        .await;
    assert_eq!(res.status(), StatusCode::OK, "{}", res.text());
    let body: Value = serde_json::from_str(&res.text()).unwrap();
    assert_eq!(body["data"]["status"], "registered");
    assert_eq!(body["data"]["app_id"], 77);
}

#[laravel::test(app = crate::app::testing)]
async fn adopt_keeps_an_existing_app_s_key_once_github_accepts_it(app: Application) {
    let s = state(&app).await;
    let body = json!({"app_id": 77, "private_key": TEST_KEY, "webhook_secret": WEBHOOK_SECRET});

    // GitHub refuses the key: nothing is stored.
    let http = client::fake().with("api.github.com/app", 401);
    let (status, res) = call(
        &s,
        Method::POST,
        "/api/v1/github/app/adopt",
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    holds_no_secret(&res);
    assert!(gdb::app().await.unwrap().is_none());
    drop(http);

    // GitHub names another App for the key: refused.
    let mut other = app_answer();
    other["id"] = json!(78);
    let http = client::fake().with("api.github.com/app", other);
    let (status, _) = call(
        &s,
        Method::POST,
        "/api/v1/github/app/adopt",
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    drop(http);

    for bad in [
        json!({"app_id": 0, "private_key": TEST_KEY}),
        json!({"app_id": 77, "private_key": "nope"}),
        json!({"app_id": 77, "private_key": TEST_KEY, "webhook_secret": "short"}),
        json!({"app_id": 77, "private_key": TEST_KEY, "extra": true}),
    ] {
        let (status, res) = call(&s, Method::POST, "/api/v1/github/app/adopt", Some(bad)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        holds_no_secret(&res);
    }

    let http = client::fake()
        .with("api.github.com/app", app_answer())
        .prevent_stray_requests();
    let (status, res) = call(
        &s,
        Method::POST,
        "/api/v1/github/app/adopt",
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    holds_no_secret(&res);
    assert_eq!(res["data"]["slug"], "orbit-acme");
    assert_eq!(res["data"]["webhook_configured"], true);
    http.assert_sent(signed_by_app);
    let stored = gdb::app().await.unwrap().unwrap();
    assert_eq!(stored.private_key.as_str(), TEST_KEY);

    let (status, res) = call(&s, Method::POST, "/api/v1/github/app/adopt", Some(body)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "github.app_exists");
}

pub(super) fn signature(body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(WEBHOOK_SECRET.as_bytes()).unwrap();
    mac.update(body);
    format!(
        "sha256={}",
        data_encoding::HEXLOWER.encode(&mac.finalize().into_bytes())
    )
}

async fn deliver(
    s: &TestState,
    event: &str,
    body: &str,
    signature: Option<String>,
) -> (StatusCode, Value) {
    deliver_with_guid(s, event, body, signature, None).await
}

pub(super) async fn deliver_with_guid(
    s: &TestState,
    event: &str,
    body: &str,
    signature: Option<String>,
    guid: Option<&str>,
) -> (StatusCode, Value) {
    let mut req = s
        .app
        .request(Method::POST, "/api/v1/github/webhook")
        .header("x-github-event", event)
        .header("content-type", "application/json")
        .body(body.to_owned());
    if let Some(sig) = signature {
        req = req.header("x-hub-signature-256", sig);
    }
    if let Some(guid) = guid {
        req = req.header("x-github-delivery", guid);
    }
    let res = req.await;
    (
        res.status(),
        serde_json::from_str(&res.text()).unwrap_or(Value::Null),
    )
}

#[laravel::test(app = crate::app::testing)]
async fn webhooks_are_signature_checked_and_installation_events_sync(app: Application) {
    let s = state(&app).await;
    let body = r#"{"action":"created","installation":{"id":8,"app_id":77}}"#;
    let (status, res) = deliver(&s, "installation", body, Some(signature(body.as_bytes()))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(res["error"]["code"], "github.webhook_unconfigured");

    store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
    let http = client::fake()
        .with("api.github.com/app/installations?*", installations_page())
        .prevent_stray_requests();
    for bad in [None, Some(signature(b"{}")), Some("sha256=00".into())] {
        let (status, res) = deliver(&s, "installation", body, bad).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(res["error"]["code"], "github.signature_invalid");
    }
    http.assert_nothing_sent();

    let (status, res) = deliver(&s, "ping", "{}", Some(signature(b"{}"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(res["data"]["handled"], "pong");

    let (status, res) = deliver(&s, "push", "{}", Some(signature(b"{}"))).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(res["data"]["handled"], "ignored");
    http.assert_nothing_sent();

    let installation_events = [
        "installation",
        "installation_repositories",
        "installation_target",
    ];
    for event in installation_events {
        let (status, res) = deliver(&s, event, body, Some(signature(body.as_bytes()))).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"]["handled"], "synced");
        assert_eq!(res["data"]["installations"], 2);
    }
    http.assert_sent_count(installation_events.len());
    let stored = gdb::app().await.unwrap().unwrap();
    assert_eq!(stored.installations.unwrap().len(), 2);
    drop(http);

    // GitHub cannot be read: the delivery fails, so GitHub shows it failed and it can be redelivered.
    let _http = client::fake().with("api.github.com/*", client::failed_connection());
    let (status, _) = deliver(&s, "installation", body, Some(signature(body.as_bytes()))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[laravel::test(app = crate::app::testing)]
async fn delivery_guid_deduplicates_successes_and_allows_retries(app: Application) {
    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
    let http = client::fake()
        .with(
            "api.github.com/app/installations?*",
            client::sequence().push(503).push(installations_page()),
        )
        .prevent_stray_requests();
    let guid = "630e8e7c-643b-403e-ad05-fc8de806ddad";
    let deliver = |event| deliver_with_guid(&s, event, "{}", Some(signature(b"{}")), Some(guid));

    for _ in 0..2 {
        let (status, body) = deliver("ping").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["handled"], "pong");
    }
    assert!(!gdb::has_delivery(guid).await.unwrap());

    let (status, _) = deliver("installation").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!gdb::has_delivery(guid).await.unwrap());

    let (a, b) = tokio::join!(deliver("installation"), deliver("installation"));
    assert_eq!((a.0, b.0), (StatusCode::OK, StatusCode::OK));
    let handles = [
        a.1["data"]["handled"].clone(),
        b.1["data"]["handled"].clone(),
    ];
    assert!(handles.contains(&json!("synced")));
    assert!(handles.contains(&json!("duplicate")));
    assert!(gdb::has_delivery(guid).await.unwrap());
    http.assert_sent_count(2);

    let (status, _) = deliver_with_guid(&s, "installation", "{}", None, Some(guid)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = deliver("ping").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["handled"], "pong");
}

fn check_runs(runs: Value) -> Value {
    json!({"total_count": runs.as_array().unwrap().len(), "check_runs": runs})
}

#[laravel::test(app = crate::app::testing)]
async fn repository_removal_webhook_invalidates_cached_access(app: Application) {
    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
    let repo = Repository::parse("acme/shop").unwrap();
    let reads = app.resolve::<crate::github::read_cache::ReadCache>().await;
    let token = || reads.token(&s.github_api, &repo, Permission::Checks);
    let http = client::fake()
        .with(
            "api.github.com/repos/acme/shop/installation",
            client::sequence().push(json!({"id": 8})).push(404),
        )
        .with(
            "api.github.com/app/installations/8/access_tokens",
            json!({
                "token": "ghs_checks",
                "expires_at": (Utc::now() + TimeDelta::minutes(59)).to_rfc3339(),
                "permissions": {"checks": "read"}
            }),
        )
        .with("api.github.com/app/installations?*", installations_page())
        .prevent_stray_requests();
    assert_eq!(token().await.unwrap(), "ghs_checks");
    let body = r#"{"action":"removed","installation":{"id":8},"repositories_removed":[{"full_name":"acme/shop"}]}"#;
    let (status, res) = deliver(
        &s,
        "installation_repositories",
        body,
        Some(signature(body.as_bytes())),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(token().await, Err(GitHubError::NotInstalled));
    http.assert_sent_count(4);
}

fn ci_run(app: &str, conclusion: &str) -> Value {
    json!({"name": "CI", "status": "completed", "conclusion": conclusion, "head_sha": SHA,
        "app": {"slug": app}, "html_url": "https://github.com/acme/shop/runs/1"})
}

#[laravel::test(app = crate::app::testing)]
async fn the_merge_check_reads_the_required_check_through_the_app(app: Application) {
    let s = state(&app).await;
    let repository = Repository::parse("github.com/acme/shop").unwrap();
    let read = || required_check(&s, &repository, SHA, "CI");
    assert_eq!(read().await, Err(GitHubError::Missing));
    store_app_with_secret(TEST_KEY, None).await;

    let token = |perms: Value| {
        json!({"token": "ghs_checks", "expires_at": (Utc::now() + TimeDelta::minutes(59)).to_rfc3339(),
            "permissions": perms})
    };
    let http = client::fake()
        .with(
            "api.github.com/repos/acme/shop/installation",
            json!({"id": 8}),
        )
        .with(
            "api.github.com/app/installations/8/access_tokens",
            token(json!({"checks": "read", "metadata": "read"})),
        )
        .with(
            "api.github.com/repos/acme/shop/commits/*/check-runs?*",
            check_runs(json!([ci_run("github-actions", "success")])),
        )
        .prevent_stray_requests();
    let check = read().await.unwrap();
    assert_eq!(check.state, RequiredCheckState::Passed);
    assert_eq!(check.runs.len(), 1);
    assert_eq!(read().await.unwrap().state, RequiredCheckState::Passed);
    http.assert_sent_count(4);
    // The token asks for checks: read on this one repository only, and the check runs are read with it.
    http.assert_sent(|r| {
        r.url().ends_with("/access_tokens")
            && signed_by_app(r)
            && r.json::<Value>().unwrap()
                == json!({"repositories": ["shop"], "permissions": {"checks": "read"}})
    });
    http.assert_sent(|r| {
        r.url()
            .contains("/commits/0123456789abcdef0123456789abcdef01234567/check-runs?")
            && r.url().contains("check_name=CI")
            && r.header("authorization") == Some("Bearer ghs_checks")
    });
    drop(http);

    // A run of the name from another App fails the check. The cached token is reused.
    let _http = client::fake()
        .with(
            "api.github.com/repos/acme/shop/commits/*/check-runs?*",
            check_runs(json!([
                ci_run("github-actions", "success"),
                ci_run("impostor", "success")
            ])),
        )
        .prevent_stray_requests();
    assert_eq!(read().await.unwrap().state, RequiredCheckState::Failed);
    drop(_http);

    // A rejected check read invalidates the credentials. A replacement with a wider grant is never used.
    let http = client::fake()
        .with("api.github.com/repos/acme/shop/commits/*/check-runs?*", 401)
        .prevent_stray_requests();
    assert_eq!(read().await, Err(GitHubError::Unavailable));
    drop(http);

    let http = client::fake()
        .with(
            "api.github.com/repos/acme/shop/installation",
            json!({"id": 8}),
        )
        .with(
            "api.github.com/app/installations/8/access_tokens",
            token(json!({"checks": "read", "contents": "write"})),
        )
        .with("*", 500);
    assert_eq!(read().await, Err(GitHubError::Unavailable));
    http.assert_not_sent(|r| r.url().contains("check-runs"));
    drop(http);

    let http = client::fake()
        .with(
            "api.github.com/repos/acme/shop/installation",
            client::sequence().push(404).push(json!({
                "id": 8, "suspended_at": "2026-01-01T00:00:00Z"
            })),
        )
        .prevent_stray_requests();
    assert_eq!(read().await, Err(GitHubError::NotInstalled));
    assert_eq!(read().await, Err(GitHubError::NotInstalled));
    assert_eq!(
        required_check(&s, &repository, "abc", "CI").await,
        Err(GitHubError::Invalid("commit"))
    );
    http.assert_sent_count(2);
}

#[laravel::test(app = crate::app::testing)]
async fn required_check_rejects_an_unreadable_run_on_a_later_page() {
    let api = crate::github::DEFAULT_API;
    let repository = Repository::parse("acme/shop").unwrap();
    let runs = vec![ci_run("github-actions", "success"); 100];
    let http = client::fake()
        .with(
            "api.github.com/repos/acme/shop/commits/*/check-runs?*",
            client::sequence()
                .push(json!({"total_count": 101, "check_runs": runs}))
                .push(json!({"total_count": 101, "check_runs": [null]})),
        )
        .prevent_stray_requests();
    assert_eq!(
        crate::github::checks::check_runs(api, "ghs_checks", &repository, SHA, "CI").await,
        Err(GitHubError::Unavailable)
    );
    http.assert_sent_count(2);
}
