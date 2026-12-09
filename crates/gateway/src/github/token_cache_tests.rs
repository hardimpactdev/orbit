use std::sync::atomic::{AtomicBool, Ordering};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    routing::{get, post},
};
use laravel::Application;

use super::*;
use crate::github::tests::TEST_KEY;

pub(crate) async fn store_app(key: &str) {
    store_app_with_secret(key, None).await;
}

pub(crate) async fn store_app_with_secret(key: &str, secret: Option<&str>) {
    let identity = db::github::Identity {
        app_id: 77,
        slug: "orbit-acme".into(),
        name: "Orbit Acme".into(),
        owner: "acme".into(),
        owner_type: db::github::OwnerType::Organization,
        url: "https://github.com/apps/orbit-acme".into(),
    };
    assert!(
        db::github::insert_app(&identity, key, secret, Utc::now())
            .await
            .unwrap()
    );
}

#[derive(Default)]
struct Requests {
    mints: Mutex<Vec<Value>>,
    workflows: AtomicBool,
    read_only: AtomicBool,
}

pub(crate) struct FakeGitHub {
    pub(crate) api: String,
    requests: Arc<Requests>,
}

impl FakeGitHub {
    pub(crate) fn start() -> Self {
        let requests = Arc::new(Requests::default());
        let routes = Router::new()
            .route(
                "/repos/{owner}/{name}/installation",
                get(installation_reply),
            )
            .route("/app/installations/5/access_tokens", post(mint_reply))
            .with_state(Arc::clone(&requests));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        Self { api, requests }
    }

    pub(crate) fn mints(&self) -> Vec<Value> {
        self.requests.mints.lock().unwrap().clone()
    }
}

fn app_auth(headers: &HeaderMap) -> Result<(), StatusCode> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .filter(|value| value.starts_with("Bearer ey"))
        .map(|_| ())
        .ok_or(StatusCode::UNAUTHORIZED)
}

async fn installation_reply(
    State(requests): State<Arc<Requests>>,
    Path((_owner, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    app_auth(&headers)?;
    match name.as_str() {
        "not-installed" => return Err(StatusCode::NOT_FOUND),
        "upstream-unavailable" => return Err(StatusCode::SERVICE_UNAVAILABLE),
        "suspended" => {
            return Ok(Json(
                json!({"id": 5, "suspended_at": "2026-01-01T00:00:00Z"}),
            ));
        }
        _ => {}
    }
    let level = if requests.read_only.load(Ordering::Relaxed) {
        "read"
    } else {
        "write"
    };
    let mut permissions = json!({"contents": level, "pull_requests": level});
    if requests.workflows.load(Ordering::Relaxed) {
        permissions["workflows"] = json!("write");
    }
    Ok(Json(json!({"id": 5, "permissions": permissions})))
}

async fn mint_reply(
    State(requests): State<Arc<Requests>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    app_auth(&headers)?;
    let [repository] = body["repositories"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let mut permissions = body["permissions"].clone();
    permissions["metadata"] = json!("read");
    let minutes = match repository.as_str() {
        Some("mint-denied") => return Err(StatusCode::UNPROCESSABLE_ENTITY),
        Some("short-lived") => 6,
        Some("near-expiry") => 2,
        Some("wider-grant") => {
            permissions["contents"] = json!("write");
            59
        }
        _ => 59,
    };
    let mut mints = requests.mints.lock().unwrap();
    mints.push(body);
    let expires = Utc::now() + TimeDelta::minutes(minutes);
    Ok(Json(json!({
        "token": format!("ghs_test_{}", mints.len()),
        "expires_at": expires.to_rfc3339(),
        "permissions": permissions,
    })))
}

async fn advance(minutes: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(minutes * 60)).await;
    tokio::time::resume();
}

#[laravel::test(app = crate::app::testing)]
async fn a_cached_token_is_reused_within_45_minutes_and_reminted_at_expiry(_app: Application) {
    store_app(TEST_KEY).await;
    let github = FakeGitHub::start();
    let cache = TokenCache::default();
    let shop = Repository::parse("acme/shop").unwrap();
    let other = Repository::parse("acme/other").unwrap();

    let first = cache.token(&github.api, &shop, Access::Read).await.unwrap();
    cache
        .token(&github.api, &other, Access::Read)
        .await
        .unwrap();
    advance(44).await;
    let hit = cache.token(&github.api, &shop, Access::Read).await.unwrap();
    assert_eq!(hit.token, first.token);
    assert_eq!(hit.expires_at, first.expires_at);
    assert_eq!(github.mints().len(), 2);

    advance(1).await;
    let renewed = cache.token(&github.api, &shop, Access::Read).await.unwrap();
    assert_ne!(renewed.token, first.token);
    assert_eq!(github.mints().len(), 3);
    assert_eq!(cache.entries.lock().unwrap().len(), 1);
}

#[laravel::test(app = crate::app::testing)]
async fn the_cache_requires_five_minutes_of_github_lifetime(_app: Application) {
    store_app(TEST_KEY).await;
    let github = FakeGitHub::start();
    let cache = TokenCache::default();
    let short = Repository::parse("acme/short-lived").unwrap();
    let first = cache
        .token(&github.api, &short, Access::Read)
        .await
        .unwrap();
    advance(2).await;
    let renewed = cache
        .token(&github.api, &short, Access::Read)
        .await
        .unwrap();
    assert_ne!(renewed.token, first.token);

    let near = Repository::parse("acme/near-expiry").unwrap();
    assert_eq!(
        cache
            .token(&github.api, &near, Access::Read)
            .await
            .unwrap_err(),
        GitHubError::Unavailable
    );
}

#[laravel::test(app = crate::app::testing)]
async fn tokens_stay_with_their_repository_and_exact_permissions(_app: Application) {
    store_app(TEST_KEY).await;
    let github = FakeGitHub::start();
    let cache = TokenCache::default();
    let shop = Repository::parse("acme/shop").unwrap();
    let other = Repository::parse("acme/other").unwrap();
    let other_owner = Repository::parse("other/shop").unwrap();
    let read = cache.token(&github.api, &shop, Access::Read).await.unwrap();
    let write = cache
        .token(&github.api, &shop, Access::Write)
        .await
        .unwrap();
    let other_read = cache
        .token(&github.api, &other, Access::Read)
        .await
        .unwrap();
    let other_owner_read = cache
        .token(&github.api, &other_owner, Access::Read)
        .await
        .unwrap();
    github.requests.workflows.store(true, Ordering::Relaxed);
    let workflow_write = cache
        .token(&github.api, &shop, Access::Write)
        .await
        .unwrap();
    let still_read = cache.token(&github.api, &shop, Access::Read).await.unwrap();

    assert_eq!(read.token, "ghs_test_1");
    assert_eq!(write.token, "ghs_test_2");
    assert_eq!(other_read.token, "ghs_test_3");
    assert_eq!(other_owner_read.token, "ghs_test_4");
    assert_eq!(workflow_write.token, "ghs_test_5");
    assert_eq!(still_read.token, read.token);
    assert_eq!(
        github.mints(),
        vec![
            json!({"repositories": ["shop"], "permissions": {"contents": "read", "pull_requests": "read"}}),
            json!({"repositories": ["shop"], "permissions": {"contents": "write", "pull_requests": "write"}}),
            json!({"repositories": ["other"], "permissions": {"contents": "read", "pull_requests": "read"}}),
            json!({"repositories": ["shop"], "permissions": {"contents": "read", "pull_requests": "read"}}),
            json!({"repositories": ["shop"], "permissions": {"contents": "write", "pull_requests": "write", "workflows": "write"}}),
        ]
    );
}

#[laravel::test(app = crate::app::testing)]
async fn simultaneous_requests_for_the_same_grant_share_a_mint(_app: Application) {
    store_app(TEST_KEY).await;
    let github = FakeGitHub::start();
    let cache = TokenCache::default();
    let shop = Repository::parse("acme/shop").unwrap();
    let (a, b) = tokio::join!(
        cache.token(&github.api, &shop, Access::Read),
        cache.token(&github.api, &shop, Access::Read)
    );
    assert_eq!(a.unwrap().token, b.unwrap().token);
    assert_eq!(github.mints().len(), 1);
}

#[laravel::test(app = crate::app::testing)]
async fn a_cached_grant_is_refused_when_the_installation_loses_permissions(_app: Application) {
    store_app(TEST_KEY).await;
    let github = FakeGitHub::start();
    let cache = TokenCache::default();
    let shop = Repository::parse("acme/shop").unwrap();
    cache
        .token(&github.api, &shop, Access::Write)
        .await
        .unwrap();
    github.requests.read_only.store(true, Ordering::Relaxed);

    assert_eq!(
        cache
            .token(&github.api, &shop, Access::Write)
            .await
            .unwrap_err(),
        GitHubError::NotInstalled
    );
    assert_eq!(github.mints().len(), 1);
    assert_eq!(
        cache
            .token(&github.api, &shop, Access::Read)
            .await
            .unwrap()
            .permissions["contents"],
        "read"
    );
}
