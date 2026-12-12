use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::State,
    http::HeaderMap,
    routing::{get, post},
};
use hmac::{Hmac, Mac};
use reqwest::Method;
use serde_json::{Value, json};
use sha2::Sha256;

use crate::{API, Fleet, guest, pass};

const FIXTURE: &str = "10.232.2.1:18081";
const APP: &str = "github/app";
const KEY: &str = include_str!("../../../../crates/gateway-test-support/fixtures/test_app_key.pem");
const WEBHOOK_SECRET: &str = "slice6-synthetic-webhook-secret";

fn identity() -> Value {
    json!({
        "id": 91, "slug": "slice6-fixture", "name": "Slice 6 fixture",
        "owner": {"login": "fixture-org", "type": "Organization"},
        "html_url": "https://github.com/apps/slice6-fixture",
    })
}

async fn convert(State(calls): State<Arc<AtomicUsize>>) -> Json<Value> {
    calls.fetch_add(1, Ordering::Relaxed);
    let mut app = identity();
    app["pem"] = json!(KEY);
    app["webhook_secret"] = json!(WEBHOOK_SECRET);
    Json(app)
}

fn jwt(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|token| token.split('.').count() == 3)
}

async fn installations(
    State(calls): State<Arc<AtomicUsize>>,
    headers: HeaderMap,
) -> (axum::http::StatusCode, Json<Value>) {
    if !jwt(&headers) {
        return (axum::http::StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    calls.fetch_add(1, Ordering::Relaxed);
    (
        axum::http::StatusCode::OK,
        Json(json!([{
            "id": 31, "app_id": 91, "account": {"login": "fixture-org", "type": "Organization"},
            "repository_selection": "selected", "suspended_at": null,
        }])),
    )
}

pub(crate) async fn run(fleet: &Fleet) -> Result<()> {
    let calls = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route("/app-manifests/proof-code/conversions", post(convert))
        .route("/app/installations", get(installations))
        .route(
            "/app",
            get(|headers: HeaderMap| async move {
                if jwt(&headers) {
                    (axum::http::StatusCode::OK, Json(identity()))
                } else {
                    (axum::http::StatusCode::UNAUTHORIZED, Json(json!({})))
                }
            }),
        )
        .with_state(Arc::clone(&calls));
    let listener = tokio::net::TcpListener::bind(FIXTURE).await?;
    let fixture = tokio::spawn(async move { axum::serve(listener, router).await });
    guest(
        "gateway",
        &[
            "systemctl",
            "set-environment",
            &format!("ORBIT_GITHUB_API_URL=http://{FIXTURE}"),
        ],
    )
    .await?;
    let result = async {
        guest("gateway", &["systemctl", "restart", "orbit-gateway"]).await?;
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                interval.tick().await;
                if fleet.get("gateway/status").await.is_ok() {
                    break;
                }
            }
        })
        .await
        .context("Gateway did not return after installing the GitHub fixture")?;
        check(fleet, &calls).await
    }
    .await;
    let cleanup = guest(
        "gateway",
        &["systemctl", "unset-environment", "ORBIT_GITHUB_API_URL"],
    )
    .await;
    let restart = guest("gateway", &["systemctl", "restart", "orbit-gateway"]).await;
    fixture.abort();
    cleanup?;
    restart?;
    result
}

async fn check(fleet: &Fleet, calls: &AtomicUsize) -> Result<()> {
    let missing = fleet.expect(Method::GET, APP, None, 404).await?;
    ensure!(
        missing["error"]["code"] == "github.app_missing",
        "expected a clean clone without a GitHub App"
    );
    let installed = fleet
        .write(
            Method::POST,
            "github/app/install",
            json!({
                "name": "Slice 6 fixture", "owner": "fixture-org",
                "gateway_url": "http://10.232.2.11:8080", "webhook_url": "https://fixture.invalid",
            }),
            200,
        )
        .await?;
    ensure!(
        installed["step"] == "register",
        "install did not start registration"
    );
    let state = installed["url"]
        .as_str()
        .and_then(|url| url.split_once("?state="))
        .map(|(_, state)| state)
        .context("missing manifest state")?;
    let register = fleet
        .response(
            Method::GET,
            &format!("github/app/register?state={state}"),
            None,
        )
        .await?;
    ensure!(
        register.status() == 200
            && register
                .text()
                .await?
                .contains("fixture-org/settings/apps/new"),
        "manifest form missing"
    );
    let callback = format!("github/app/callback?state={state}&code=proof-code");
    let response = fleet.response(Method::GET, &callback, None).await?;
    ensure!(
        response.status() == 200 && response.headers()["cache-control"] == "no-store",
        "manifest callback failed"
    );
    let shown = fleet.get(APP).await?;
    ensure!(
        shown["slug"] == "slice6-fixture"
            && shown.get("private_key").is_none()
            && shown.get("webhook_secret").is_none(),
        "GitHub App identity or secret redaction is wrong"
    );
    ensure!(
        fleet.response(Method::GET, &callback, None).await?.status() == 422,
        "callback state could be replayed"
    );
    ensure!(
        calls.load(Ordering::Relaxed) == 1,
        "wrong number of manifest conversions"
    );
    let install = fleet
        .write(Method::POST, "github/app/install", json!({}), 200)
        .await?;
    ensure!(
        install["step"] == "install",
        "stored App did not return installation link"
    );
    pass(
        "github:app:install-register-callback-show",
        "HTTP 200, no-store, replay HTTP 422, one fixture conversion",
    );

    let sync = fleet
        .write(Method::POST, "github/app/sync", json!({}), 200)
        .await?;
    ensure!(
        sync["installations_status"] == "current" && sync["installations"][0]["id"] == 31,
        "fixture installation was not stored"
    );
    let mut mac = Hmac::<Sha256>::new_from_slice(WEBHOOK_SECRET.as_bytes())?;
    mac.update(b"{}");
    let signature = format!("sha256={:x}", mac.finalize().into_bytes());
    for (signature, status) in [("sha256=invalid", 401), (&signature, 200)] {
        let reply = fleet
            .client
            .post(format!("{API}/github/webhook"))
            .header("x-github-event", "installation")
            .header("x-hub-signature-256", signature)
            .body("{}")
            .send()
            .await?;
        ensure!(
            reply.status() == status,
            "synthetic webhook expected HTTP {status}, got {}",
            reply.status()
        );
    }
    ensure!(
        calls.load(Ordering::Relaxed) == 3,
        "signed synthetic delivery did not refresh installations once"
    );
    pass(
        "github:app:sync-and-synthetic-webhook",
        "sync HTTP 200, invalid signature HTTP 401, valid signature HTTP 200",
    );

    fleet.expect(Method::DELETE, APP, None, 200).await?;
    fleet.expect(Method::GET, APP, None, 404).await?;
    let adopted = fleet
        .write(
            Method::POST,
            "github/app/adopt",
            json!({
                "app_id": 91, "private_key": KEY, "webhook_secret": WEBHOOK_SECRET,
            }),
            200,
        )
        .await?;
    ensure!(
        adopted["slug"] == "slice6-fixture",
        "fixture App was not adopted"
    );
    fleet.expect(Method::DELETE, APP, None, 200).await?;
    fleet.expect(Method::GET, APP, None, 404).await?;
    pass(
        "github:app:adopt-destroy",
        "adopt HTTP 200, destroy HTTP 200, show HTTP 404",
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(authorization: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            authorization.parse().expect("valid header value"),
        );
        headers
    }

    #[test]
    fn jwt_needs_a_three_part_bearer_token() {
        assert!(jwt(&headers("Bearer a.b.c")), "three-part token passes");
        assert!(!jwt(&headers("Bearer a.b")), "two-part token is refused");
        assert!(
            !jwt(&headers("Basic a.b.c")),
            "non-bearer scheme is refused"
        );
        assert!(!jwt(&HeaderMap::new()), "missing header is refused");
    }
}
