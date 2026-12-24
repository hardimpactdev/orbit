use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Router,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::get,
};
use chrono::{DateTime, TimeDelta};
use reqwest::Method;

use crate::{
    ApiError, Bucket, BudgetPolicy, CachePolicy, GitHubApi, Priority, RateLimitKind, RequestSpec,
};

struct ServerState {
    hits: AtomicUsize,
    remaining: Mutex<u32>,
    reset_ts: i64,
    etag: &'static str,
}

async fn start_fake_github(remaining: u32, reset_ts: i64) -> (String, Arc<ServerState>) {
    let state = Arc::new(ServerState {
        hits: AtomicUsize::new(0),
        remaining: Mutex::new(remaining),
        reset_ts,
        etag: "\"v1-abc\"",
    });
    let app = Router::new()
        .route("/repos/acme/orbit/pulls", get(handle_pulls))
        .route("/repos/acme/orbit/secondary", get(handle_secondary))
        .with_state(Arc::clone(&state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), state)
}

async fn handle_pulls(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    state.hits.fetch_add(1, Ordering::SeqCst);
    let mut out = HeaderMap::new();
    let rem = *state.remaining.lock().unwrap();
    out.insert("x-ratelimit-limit", HeaderValue::from_static("5000"));
    out.insert(
        "x-ratelimit-remaining",
        HeaderValue::from_str(&rem.to_string()).unwrap(),
    );
    out.insert(
        "x-ratelimit-reset",
        HeaderValue::from_str(&state.reset_ts.to_string()).unwrap(),
    );
    out.insert("x-ratelimit-resource", HeaderValue::from_static("core"));
    out.insert("etag", HeaderValue::from_static(state.etag));

    if headers.get("if-none-match").and_then(|v| v.to_str().ok()) == Some(state.etag) {
        return (StatusCode::NOT_MODIFIED, out, String::new());
    }
    (StatusCode::OK, out, r#"[{"number":42}]"#.to_owned())
}

async fn handle_secondary(State(state): State<Arc<ServerState>>) -> impl IntoResponse {
    state.hits.fetch_add(1, Ordering::SeqCst);
    let mut out = HeaderMap::new();
    out.insert("retry-after", HeaderValue::from_static("45"));
    (
        StatusCode::FORBIDDEN,
        out,
        r#"{"message":"secondary rate limit"}"#.to_owned(),
    )
}

#[tokio::test]
async fn priority_shedding_reserves_quota_for_critical_calls() {
    let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let reset_ts = (now + TimeDelta::minutes(30)).timestamp();
    let (base, server) = start_fake_github(500, reset_ts).await;

    let clock = Arc::new(Mutex::new(now));
    let clock_fn = {
        let clock = Arc::clone(&clock);
        Arc::new(move || *clock.lock().unwrap())
    };
    let api = GitHubApi::standalone()
        .with_clock(clock_fn)
        .with_policy(BudgetPolicy {
            background_floor: 1_000,
            interactive_floor: 250,
        });
    api.bind_token_installation("ghs_token_a", 164_772_419);

    // First call seeds the quota ledger (remaining = 500).
    let first = api
        .send(
            RequestSpec::path(
                "ext_tasks.pulls",
                Method::GET,
                &base,
                "/repos/acme/orbit/pulls",
            )
            .bearer_token("ghs_token_a")
            .priority(Priority::Critical),
        )
        .await
        .unwrap();
    assert!(first.successful());
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);

    // A different token bound to the SAME installation shares the exact same 500 remaining quota.
    api.bind_token_installation("ghs_token_b", 164_772_419);
    let bg = api
        .send(
            RequestSpec::path(
                "actions_observer",
                Method::GET,
                &base,
                "/repos/acme/orbit/pulls",
            )
            .bearer_token("ghs_token_b")
            .priority(Priority::Background),
        )
        .await;
    match bg {
        Err(ApiError::RateLimited(limit)) => {
            assert_eq!(limit.kind, RateLimitKind::Primary);
            assert!(limit.priority_shed, "expected priority shedding");
        }
        other => panic!("expected background shed, got {other:?}"),
    }
    // Wire was never touched for the shed background call.
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);

    // Interactive (>= 250) and Critical (> 0) are still admitted.
    let interactive = api
        .send(
            RequestSpec::path(
                "ci_inventory",
                Method::GET,
                &base,
                "/repos/acme/orbit/pulls",
            )
            .bearer_token("ghs_token_b")
            .priority(Priority::Interactive),
        )
        .await
        .unwrap();
    assert!(interactive.successful());
    assert_eq!(server.hits.load(Ordering::SeqCst), 2);

    // Once the reset window passes, Background is admitted again.
    *clock.lock().unwrap() = now + TimeDelta::minutes(31);
    let resumed = api
        .send(
            RequestSpec::path(
                "actions_observer",
                Method::GET,
                &base,
                "/repos/acme/orbit/pulls",
            )
            .bearer_token("ghs_token_b")
            .priority(Priority::Background),
        )
        .await
        .unwrap();
    assert!(resumed.successful());
    assert_eq!(server.hits.load(Ordering::SeqCst), 3);

    let snap = api.snapshot();
    assert_eq!(snap.quotas.len(), 1);
    assert_eq!(snap.quotas[0].scope, "installation:164772419");
    assert_eq!(snap.quotas[0].bucket, Bucket::Core);
    let obs = snap
        .callers
        .iter()
        .find(|c| c.caller == "actions_observer")
        .unwrap();
    assert_eq!(obs.shed, 1);
    assert_eq!(obs.sent, 1);
}

#[tokio::test]
async fn conditional_etag_cache_serves_304_as_200_and_counts_zero_quota_hits() {
    let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let reset_ts = (now + TimeDelta::minutes(30)).timestamp();
    let (base, server) = start_fake_github(4900, reset_ts).await;
    let api = GitHubApi::standalone();

    let first = api
        .send(
            RequestSpec::path(
                "ext_tasks.pulls",
                Method::GET,
                &base,
                "/repos/acme/orbit/pulls",
            )
            .installation_id(99)
            .cache(CachePolicy::Conditional),
        )
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert!(!first.from_cache());
    assert_eq!(first.body(), br#"[{"number":42}]"#);

    let second = api
        .send(
            RequestSpec::path(
                "ext_tasks.pulls",
                Method::GET,
                &base,
                "/repos/acme/orbit/pulls",
            )
            .installation_id(99)
            .cache(CachePolicy::Conditional),
        )
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    assert!(second.from_cache());
    assert_eq!(second.body(), br#"[{"number":42}]"#);
    assert_eq!(server.hits.load(Ordering::SeqCst), 2);

    let snap = api.snapshot();
    let stats = snap
        .callers
        .iter()
        .find(|c| c.caller == "ext_tasks.pulls")
        .unwrap();
    assert_eq!(stats.sent, 1);
    assert_eq!(stats.cached_304, 1);
}

#[tokio::test]
async fn secondary_retry_after_blocks_all_priorities_until_deadline() {
    let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let reset_ts = (now + TimeDelta::minutes(30)).timestamp();
    let (base, server) = start_fake_github(4900, reset_ts).await;

    let clock = Arc::new(Mutex::new(now));
    let clock_fn = {
        let clock = Arc::clone(&clock);
        Arc::new(move || *clock.lock().unwrap())
    };
    let api = GitHubApi::standalone().with_clock(clock_fn);

    let resp = api
        .send(
            RequestSpec::path(
                "actions_observer",
                Method::GET,
                &base,
                "/repos/acme/orbit/secondary",
            )
            .installation_id(77)
            .priority(Priority::Background),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(resp.rate_limit().unwrap().kind, RateLimitKind::Secondary);

    // Even Critical calls pause until Retry-After expires so we don't compound abuse bans.
    let blocked = api
        .send(
            RequestSpec::path(
                "tasks.publish",
                Method::GET,
                &base,
                "/repos/acme/orbit/pulls",
            )
            .installation_id(77)
            .priority(Priority::Critical),
        )
        .await;
    assert!(matches!(
        blocked,
        Err(ApiError::RateLimited(rl)) if rl.kind == RateLimitKind::Secondary && !rl.priority_shed
    ));
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);

    *clock.lock().unwrap() = now + TimeDelta::seconds(46);
    let after = api
        .send(
            RequestSpec::path(
                "tasks.publish",
                Method::GET,
                &base,
                "/repos/acme/orbit/pulls",
            )
            .installation_id(77)
            .priority(Priority::Critical),
        )
        .await
        .unwrap();
    assert!(after.successful());
    assert_eq!(server.hits.load(Ordering::SeqCst), 2);
}

#[test]
fn etag_cache_is_bounded() {
    let mut cache = crate::etag::EtagCache::default();
    for i in 0..(crate::etag::MAX_ENTRIES + 50) {
        cache.insert(
            crate::etag::CacheKey {
                scope: "installation:1".into(),
                url: format!("https://api.github.com/items/{i}"),
                accept: crate::DEFAULT_ACCEPT.into(),
            },
            crate::etag::CachedEntry {
                etag: format!("\"{i}\""),
                body: vec![1, 2, 3],
                headers: HeaderMap::new(),
            },
        );
    }
    assert_eq!(cache.len(), crate::etag::MAX_ENTRIES);
}
