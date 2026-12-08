//! `github:token` and source tokens against fake GitHub responses.

use std::time::{Duration, Instant};

use crate::api::tests::GatewayRequests;
use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use laravel::http::client;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, state};
use crate::github::{
    Access, source_token,
    tests::TEST_KEY,
    token::cache_tests::{FakeGitHub, store_app},
};

fn minted(permissions: Value) -> Value {
    let expires = Utc::now() + chrono::TimeDelta::minutes(59);
    json!({"token": "ghs_minted", "expires_at": expires.to_rfc3339(), "permissions": permissions})
}

async fn project(s: &TestState, slug: &str, url: &str) {
    let body = json!({"slug": slug, "type": "laravel-app", "repository_url": url, "root": "public",
        "default_branch": "main"});
    let (status, res) = call(s, Method::POST, "/api/v1/projects", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
}

fn with_github() -> Application {
    crate::app::testing_with(|state| state.github_api = FakeGitHub::start().api.into())
}

#[laravel::test(app = with_github)]
async fn github_token_returns_no_store_for_new_and_cached_read_tokens(app: Application) {
    let s = state(&app).await;
    project(&s, "read-token", "https://github.com/acme/shop.git").await;
    store_app(TEST_KEY).await;

    for _ in 0..2 {
        let res = s
            .app
            .request(Method::GET, "/api/v1/github/token?project=read-token")
            .await;
        assert_eq!(res.status(), StatusCode::OK, "{}", res.text());
        assert_eq!(res.header("cache-control"), Some("no-store"));
        let body: Value = serde_json::from_str(&res.text()).unwrap();
        assert_eq!(body["data"]["token"], "ghs_test_1");
        assert_eq!(body["data"]["repository"], "acme/shop");
        assert_eq!(
            body["data"]["permissions"],
            json!({"contents": "read", "pull_requests": "read"})
        );
    }
}

#[laravel::test(app = with_github)]
async fn github_token_refuses_denied_and_ineligible_repositories(app: Application) {
    let s = state(&app).await;
    store_app(TEST_KEY).await;
    for name in ["not-installed", "mint-denied", "suspended"] {
        project(&s, name, &format!("https://github.com/acme/{name}.git")).await;
        let uri = format!("/api/v1/github/token?project={name}");
        let (status, body) = call(&s, Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {body}");
        assert_eq!(body["error"]["code"], "source.github_app_denied");
    }
    project(&s, "lab", "https://gitlab.com/acme/lab.git").await;
    let (status, body) = call(&s, Method::GET, "/api/v1/github/token?project=lab", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "github_token.repository_unavailable");
    let (status, _) = call(&s, Method::GET, "/api/v1/github/token?project=nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[laravel::test(app = with_github)]
async fn github_token_refuses_unconfigured_and_unavailable_apps(app: Application) {
    let s = state(&app).await;
    project(&s, "config-test", "https://github.com/acme/shop.git").await;
    let uri = "/api/v1/github/token?project=config-test";
    let (status, body) = call(&s, Method::GET, uri, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "github_token.unconfigured");

    store_app(TEST_KEY).await;
    let (status, _) = call(&s, Method::GET, uri, None).await;
    assert_eq!(status, StatusCode::OK);
    crate::db::github::delete_app().await.unwrap();
    let (status, body) = call(&s, Method::GET, uri, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "github_token.unconfigured");

    store_app("invalid test key").await;
    let (status, body) = call(&s, Method::GET, uri, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "github_token.unavailable");
    assert!(!body.to_string().contains("invalid test key"));
}

#[laravel::test(app = with_github)]
async fn github_token_refuses_a_github_failure_and_a_wider_grant(app: Application) {
    let s = state(&app).await;
    store_app(TEST_KEY).await;
    for name in ["upstream-unavailable", "wider-grant"] {
        project(&s, name, &format!("https://github.com/acme/{name}.git")).await;
        let uri = format!("/api/v1/github/token?project={name}");
        let (status, body) = call(&s, Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{name}: {body}");
        assert_eq!(body["error"]["code"], "github_token.unavailable");
        assert!(!body.to_string().contains("ghs_test_"));
    }
}

#[laravel::test(app = with_github)]
async fn github_token_limits_each_project_to_twelve_calls_including_cache_hits(app: Application) {
    let s = state(&app).await;
    store_app(TEST_KEY).await;
    project(&s, "rate-test", "https://github.com/acme/shop.git").await;
    project(&s, "rate-other", "https://github.com/acme/other.git").await;
    let uri = "/api/v1/github/token?project=rate-test";
    for call_number in 1..=12 {
        let (status, body) = call(&s, Method::GET, uri, None).await;
        assert_eq!(status, StatusCode::OK, "call {call_number}: {body}");
        assert_eq!(body["data"]["token"], "ghs_test_1");
    }
    let res = s.app.request(Method::GET, uri).await;
    assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
    let wait = res.header("retry-after").unwrap().parse::<u64>().unwrap();
    assert!((1..=3600).contains(&wait));
    let body: Value = serde_json::from_str(&res.text()).unwrap();
    assert_eq!(body["error"]["code"], "github_token.rate_limited");

    let (status, _) = call(
        &s,
        Method::GET,
        "/api/v1/github/token?project=rate-other",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[test]
fn the_rate_limit_reopens_at_the_hour_boundary() {
    let limit = super::RateLimit::default();
    let start = Instant::now();
    for _ in 0..12 {
        assert_eq!(limit.wait("test", start), None);
    }
    let over_half_a_second = start + Duration::from_millis(3_599_499);
    assert_eq!(limit.wait("test", over_half_a_second), Some(1));
    assert_eq!(limit.wait("test", start + Duration::from_secs(3600)), None);
}

#[laravel::test(app = crate::app::testing)]
async fn a_source_token_is_minted_only_where_the_app_covers_the_repository(app: Application) {
    let s = state(&app).await;
    project(&s, "shop", "https://github.com/acme/shop.git").await;
    project(&s, "lab", "https://gitlab.com/acme/lab.git").await;
    let shop = crate::db::projects::get_project("shop")
        .await
        .unwrap()
        .unwrap();
    let lab = crate::db::projects::get_project("lab")
        .await
        .unwrap()
        .unwrap();
    let api = crate::github::DEFAULT_API;
    // No App: a public fetch, without a token.
    assert!(
        source_token(api, &shop, Access::Write)
            .await
            .unwrap()
            .is_none()
    );
    store_app(TEST_KEY).await;
    let _http = client::fake()
        .with(
            "api.github.com/repos/acme/shop/installation",
            client::sequence()
                .push(json!({"id": 5}))
                .push(client::response().status(404))
                .push(client::response().status(404))
                .push(client::response().status(500)),
        )
        // Asked without a token: first public, then private (GitHub answers 404).
        .with(
            "api.github.com/repos/acme/shop",
            client::sequence()
                .push(json!({"private": false}))
                .push(client::response().status(404)),
        )
        .with(
            "api.github.com/app/installations/5/access_tokens",
            minted(json!({"contents": "write", "pull_requests": "write", "metadata": "read"})),
        )
        .prevent_stray_requests();
    let token = source_token(api, &shop, Access::Write)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(token.token, "ghs_minted");
    // Not installed: the fetch goes without a token, as GitHub serves only a public repository then.
    assert!(
        source_token(api, &shop, Access::Write)
            .await
            .unwrap()
            .is_none()
    );
    // Not installed on a private repository: the action fails with what to fix.
    let err = source_token(api, &shop, Access::Write).await.unwrap_err();
    assert!(
        err.message().starts_with(
            "source.github_app_denied: the GitHub App orbit-acme cannot read acme/shop"
        ),
        "{err}"
    );
    // GitHub failing fails the action, rather than a fetch that cannot read the repository.
    let err = source_token(api, &shop, Access::Write).await.unwrap_err();
    assert!(err.message().starts_with("github.unavailable"), "{err}");
    assert!(
        source_token(api, &lab, Access::Read)
            .await
            .unwrap()
            .is_none()
    );
}
