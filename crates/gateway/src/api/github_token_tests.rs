//! `github:token`, the source tokens of Instance actions and the refresher, against recorded GitHub answers.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use laravel::http::client;
use laravel::testing::MakesHttpRequests;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, state};
use crate::db::github as gdb;
use crate::github::{Access, source_token};

const TEST_KEY: &str = include_str!("../github/test_app_key.pem");

async fn store_app() {
    let identity = gdb::Identity {
        app_id: 77,
        slug: "orbit-acme".into(),
        name: "Orbit Acme".into(),
        owner: "acme".into(),
        owner_type: gdb::OwnerType::Organization,
        url: "https://github.com/apps/orbit-acme".into(),
    };
    assert!(
        gdb::insert_app(&identity, TEST_KEY, None, Utc::now())
            .await
            .unwrap()
    );
}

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

#[laravel::test(app = crate::app::testing)]
async fn github_token_mints_a_read_token_for_the_project_repository_only(app: Application) {
    let s = state(&app).await;
    project(&s, "shop", "https://github.com/acme/shop.git").await;
    let (status, body) = call(&s, Method::GET, "/api/v1/github/token?project=shop", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "github_token.unconfigured");

    store_app().await;
    let http = client::fake()
        .with(
            "api.github.com/repos/acme/shop/installation",
            json!({"id": 5, "permissions": {"contents": "write", "workflows": "write"}}),
        )
        .with(
            "api.github.com/app/installations/5/access_tokens",
            minted(json!({"contents": "read", "pull_requests": "read", "metadata": "read"})),
        )
        .prevent_stray_requests();
    let res = s
        .app
        .request(Method::GET, "/api/v1/github/token?project=shop")
        .token("t")
        .await;
    assert_eq!(res.status(), StatusCode::OK, "{}", res.text());
    assert_eq!(res.header("cache-control"), Some("no-store"));
    let body: Value = serde_json::from_str(&res.text()).unwrap();
    assert_eq!(body["data"]["token"], "ghs_minted");
    assert_eq!(body["data"]["repository"], "acme/shop");
    assert_eq!(
        body["data"]["permissions"],
        json!({"contents": "read", "pull_requests": "read"})
    );
    http.assert_sent(|r| {
        r.url().ends_with("/app/installations/5/access_tokens")
            && r.json::<Value>().unwrap()
                == json!({"repositories": ["shop"], "permissions": {"contents": "read", "pull_requests": "read"}})
            && r.header("authorization").is_some_and(|a| a.starts_with("Bearer ey"))
    });
}

#[laravel::test(app = crate::app::testing)]
async fn github_token_refuses_a_wider_grant_a_missing_install_and_a_non_github_project(
    app: Application,
) {
    let s = state(&app).await;
    project(&s, "shop", "https://github.com/acme/shop.git").await;
    project(&s, "lab", "https://gitlab.com/acme/lab.git").await;
    store_app().await;
    {
        let _http = client::fake()
            .with(
                "api.github.com/repos/acme/shop/installation",
                json!({"id": 5}),
            )
            .with(
                "api.github.com/app/installations/5/access_tokens",
                minted(json!({"contents": "write", "pull_requests": "read"})),
            );
        let (status, body) = call(&s, Method::GET, "/api/v1/github/token?project=shop", None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "github_token.unavailable");
        assert!(!body.to_string().contains("ghs_minted"));
    }
    let _http = client::fake().with(
        "api.github.com/repos/acme/shop/installation",
        client::response().status(404),
    );
    let (status, body) = call(&s, Method::GET, "/api/v1/github/token?project=shop", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "source.github_app_denied");
    let (status, body) = call(&s, Method::GET, "/api/v1/github/token?project=lab", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "github_token.repository_unavailable");
    let (status, _) = call(&s, Method::GET, "/api/v1/github/token?project=nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[test]
fn github_token_allows_twelve_calls_an_hour_per_project() {
    let start = std::time::Instant::now();
    for _ in 0..super::PER_HOUR {
        assert_eq!(super::rate_limited("limit-test", start), None);
    }
    let wait = super::rate_limited("limit-test", start).expect("the 13th call waits");
    assert!((3599..=3600).contains(&wait), "{wait}");
    // Another Project has its own hour; an hour later the first is free again.
    assert_eq!(super::rate_limited("limit-other", start), None);
    let later = start + std::time::Duration::from_secs(3601);
    assert_eq!(super::rate_limited("limit-test", later), None);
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
    store_app().await;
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
        err.starts_with(
            "source.github_app_denied: the GitHub App orbit-acme cannot read acme/shop"
        ),
        "{err}"
    );
    // GitHub failing fails the action, rather than a fetch that cannot read the repository.
    let err = source_token(api, &shop, Access::Write).await.unwrap_err();
    assert!(err.starts_with("github.unavailable"), "{err}");
    assert!(
        source_token(api, &lab, Access::Read)
            .await
            .unwrap()
            .is_none()
    );
}

/// An agent that takes every order.
fn with_agent() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({"installed": true})));
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

#[laravel::test(app = with_agent)]
async fn the_refresher_keeps_a_fresh_write_token_in_each_running_dev_instance(app: Application) {
    use crate::api::instances::tests::instance_on;
    use crate::github::token::{Held, refresh_once};
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    crate::db::insert_node("dev", "h", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    crate::db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    let mut held = Held::new();
    let now = Utc::now();
    let shop = instance_on("dev", "shop", "laravel-app", "active").await;
    // No App: nothing is minted or sent.
    assert_eq!(refresh_once(&s, &mut held, now).await, 0);

    store_app().await;
    let _http = client::fake()
        .with(
            "api.github.com/repos/a/shop/installation",
            json!({"id": 5, "permissions": {"contents": "write"}}),
        )
        .with(
            "api.github.com/repos/*/installation",
            client::response().status(404),
        )
        .with(
            "api.github.com/app/installations/5/access_tokens",
            minted(json!({"contents": "write", "pull_requests": "write", "metadata": "read"})),
        )
        .prevent_stray_requests();
    // An Instance of a repository the App is not installed on gets nothing; a creating one neither.
    instance_on("dev", "other", "laravel-app", "active").await;
    instance_on("dev", "new", "laravel-app", "creating").await;
    assert_eq!(refresh_once(&s, &mut held, now).await, 1);
    let runs = agent.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].kind, orbit_proto::action::INSTANCE_GITHUB_TOKEN);
    assert_eq!(
        runs[0].params,
        json!({"instance_id": shop, "github_token": "ghs_minted"})
    );
    // A token with most of its hour left stays; one with less than 25 minutes is replaced.
    let later = now + chrono::TimeDelta::minutes(20);
    assert_eq!(refresh_once(&s, &mut held, later).await, 0);
    let later = now + chrono::TimeDelta::minutes(40);
    assert_eq!(refresh_once(&s, &mut held, later).await, 1);
    assert_eq!(agent.runs().len(), 2);
}
