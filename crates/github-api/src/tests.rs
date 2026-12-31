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
fn etag_cache_is_bounded_by_entries_and_total_bytes_with_lru_eviction() {
    let mut cache = crate::etag::EtagCache::default();
    let key = |i: usize| crate::etag::CacheKey {
        auth_key: "tok:1".into(),
        url: format!("https://api.github.com/items/{i}"),
        accept: crate::DEFAULT_ACCEPT.into(),
    };
    for i in 0..crate::etag::MAX_ENTRIES {
        cache.insert(
            key(i),
            crate::etag::CachedEntry {
                etag: format!("\"{i}\""),
                body: Arc::<[u8]>::from(&[1, 2, 3][..]),
                headers: HeaderMap::new(),
            },
        );
    }
    // Touch entry 0 so it becomes most-recently-used; entry 1 should be evicted next.
    assert!(cache.get(&key(0)).is_some());
    cache.insert(
        key(crate::etag::MAX_ENTRIES),
        crate::etag::CachedEntry {
            etag: "\"new\"".into(),
            body: Arc::<[u8]>::from(&[1, 2, 3][..]),
            headers: HeaderMap::new(),
        },
    );
    assert_eq!(cache.len(), crate::etag::MAX_ENTRIES);
    assert!(cache.get(&key(0)).is_some(), "LRU hit must not be evicted");
    assert!(
        cache.get(&key(1)).is_none(),
        "oldest untouched entry must be evicted"
    );

    // Total byte cap prevents unbounded memory growth.
    cache.clear();
    let big = vec![b'x'; 256 * 1024];
    for i in 0..200 {
        cache.insert(
            key(i),
            crate::etag::CachedEntry {
                etag: format!("\"big-{i}\""),
                body: Arc::<[u8]>::from(big.as_slice()),
                headers: HeaderMap::new(),
            },
        );
    }
    assert!(cache.total_bytes() <= crate::etag::MAX_TOTAL_BYTES);
}

#[tokio::test]
async fn small_unauthenticated_pool_scales_priority_floors_proportionally() {
    let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let reset_ts = (now + TimeDelta::minutes(30)).timestamp();
    let remaining = Arc::new(Mutex::new(59u32));
    let rem_clone = Arc::clone(&remaining);
    let app = Router::new().route(
        "/repos/acme/public",
        get(move || {
            let rem = *rem_clone.lock().unwrap();
            let mut out = HeaderMap::new();
            out.insert("x-ratelimit-limit", HeaderValue::from_static("60"));
            out.insert(
                "x-ratelimit-remaining",
                HeaderValue::from_str(&rem.to_string()).unwrap(),
            );
            out.insert(
                "x-ratelimit-reset",
                HeaderValue::from_str(&reset_ts.to_string()).unwrap(),
            );
            std::future::ready((StatusCode::OK, out, r#"{"ok":true}"#.to_owned()))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let api = GitHubApi::standalone().with_clock(Arc::new(move || now));

    // Seed unauthenticated 60/hr pool at 59 remaining.
    let first = api
        .send(
            RequestSpec::path("source.public", Method::GET, &base, "/repos/acme/public")
                .priority(Priority::Background),
        )
        .await
        .unwrap();
    assert!(first.successful());

    // 59 remaining is well above 20% of 60 (12), so Background must still be admitted!
    let second = api
        .send(
            RequestSpec::path("source.public", Method::GET, &base, "/repos/acme/public")
                .priority(Priority::Background),
        )
        .await
        .unwrap();
    assert!(second.successful());

    // Drop remaining to 11 (< 12): Background is shed, while Interactive (>= 3) is still admitted.
    *remaining.lock().unwrap() = 11;
    let _ = api
        .send(
            RequestSpec::path("source.public", Method::GET, &base, "/repos/acme/public")
                .priority(Priority::Interactive),
        )
        .await
        .unwrap();
    let bg_shed = api
        .send(
            RequestSpec::path("source.public", Method::GET, &base, "/repos/acme/public")
                .priority(Priority::Background),
        )
        .await;
    assert!(matches!(bg_shed, Err(ApiError::RateLimited(rl)) if rl.priority_shed));
    let interactive_ok = api
        .send(
            RequestSpec::path("source.public", Method::GET, &base, "/repos/acme/public")
                .priority(Priority::Interactive),
        )
        .await
        .unwrap();
    assert!(interactive_ok.successful());
}

#[tokio::test]
async fn secondary_limit_in_403_json_body_without_retry_after_blocks_all_buckets() {
    let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let app = Router::new()
        .route(
            "/repos/acme/orbit/pulls",
            get(|| async {
                let mut out = HeaderMap::new();
                out.insert("x-ratelimit-limit", HeaderValue::from_static("5000"));
                out.insert("x-ratelimit-remaining", HeaderValue::from_static("4990"));
                (
                    StatusCode::FORBIDDEN,
                    out,
                    r#"{"message":"You have exceeded a secondary rate limit. Please wait a few minutes."}"#,
                )
            }),
        )
        .route("/graphql", axum::routing::post(|| async { (StatusCode::OK, "{}") }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let clock = Arc::new(Mutex::new(now));
    let clock_fn = {
        let clock = Arc::clone(&clock);
        Arc::new(move || *clock.lock().unwrap())
    };
    let api = GitHubApi::standalone().with_clock(clock_fn);

    let resp = api
        .send(
            RequestSpec::path(
                "ext_tasks.pulls",
                Method::GET,
                &base,
                "/repos/acme/orbit/pulls",
            )
            .installation_id(88)
            .priority(Priority::Critical),
        )
        .await
        .unwrap();
    assert_eq!(resp.rate_limit().unwrap().kind, RateLimitKind::Secondary);

    // Scope-wide secondary backoff must block GraphQL too until the 60s backoff expires.
    let gql_blocked = api
        .send(
            RequestSpec::path("pull_requests.graphql", Method::POST, &base, "/graphql")
                .installation_id(88)
                .priority(Priority::Critical),
        )
        .await;
    assert!(matches!(
        gql_blocked,
        Err(ApiError::RateLimited(rl)) if rl.kind == RateLimitKind::Secondary
    ));

    *clock.lock().unwrap() = now + TimeDelta::seconds(61);
    let gql_ok = api
        .send(
            RequestSpec::path("pull_requests.graphql", Method::POST, &base, "/graphql")
                .installation_id(88)
                .priority(Priority::Critical),
        )
        .await
        .unwrap();
    assert!(gql_ok.successful());
}

#[tokio::test]
async fn conditional_cache_enforces_body_limits_never_caches_truncation_and_isolates_tokens() {
    let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let app = Router::new().route(
        "/repos/acme/orbit/data",
        get(move |headers: HeaderMap| {
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let mut out = HeaderMap::new();
            out.insert("etag", HeaderValue::from_static("\"etag-1\""));
            let body = "0123456789abcdef";
            if headers.get("if-none-match").and_then(|v| v.to_str().ok()) == Some("\"etag-1\"") {
                return std::future::ready((StatusCode::NOT_MODIFIED, out, String::new()));
            }
            std::future::ready((StatusCode::OK, out, body.to_owned()))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let api = GitHubApi::standalone().with_clock(Arc::new(move || now));
    api.bind_token_installation("ghs_token_1", 500);
    api.bind_token_installation("ghs_token_2", 500);

    // 1. Truncated response must NEVER be cached as complete.
    let truncated = api
        .send(
            RequestSpec::path("log_tail", Method::GET, &base, "/repos/acme/orbit/data")
                .bearer_token("ghs_token_1")
                .cache(CachePolicy::Conditional)
                .body_limit(4)
                .truncate_at_limit(),
        )
        .await
        .unwrap();
    assert_eq!(truncated.body(), b"0123");
    let full = api
        .send(
            RequestSpec::path("reader", Method::GET, &base, "/repos/acme/orbit/data")
                .bearer_token("ghs_token_1")
                .cache(CachePolicy::Conditional)
                .body_limit(64),
        )
        .await
        .unwrap();
    assert!(
        !full.from_cache(),
        "truncated response must not be served from cache"
    );
    assert_eq!(full.body(), b"0123456789abcdef");

    // 2. A later caller with a smaller reject limit must get BodyTooLarge on 304.
    let too_small = api
        .send(
            RequestSpec::path("reader", Method::GET, &base, "/repos/acme/orbit/data")
                .bearer_token("ghs_token_1")
                .cache(CachePolicy::Conditional)
                .body_limit(8),
        )
        .await;
    assert!(matches!(
        too_small,
        Err(ApiError::BodyTooLarge { limit: 8 })
    ));

    // 3. A different token on the same installation must NOT reuse token_1's cached ETag entry.
    let other_token = api
        .send(
            RequestSpec::path("reader", Method::GET, &base, "/repos/acme/orbit/data")
                .bearer_token("ghs_token_2")
                .cache(CachePolicy::Conditional)
                .body_limit(64),
        )
        .await
        .unwrap();
    assert!(
        !other_token.from_cache(),
        "different tokens must not share ETag cache keys"
    );
}

#[test]
fn ledger_reconciles_monotonically_reserves_in_flight_and_pins_missing_reset() {
    let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let reset = now + TimeDelta::minutes(30);
    let scope = crate::Scope::Installation(42);
    let mut ledger = crate::ledger::Ledger::default();
    let policy = BudgetPolicy {
        background_floor: 1_000,
        interactive_floor: 250,
    };

    // Initial observation: 1001 remaining.
    let mut h1 = HeaderMap::new();
    h1.insert("x-ratelimit-limit", HeaderValue::from_static("5000"));
    h1.insert("x-ratelimit-remaining", HeaderValue::from_static("1001"));
    h1.insert(
        "x-ratelimit-reset",
        HeaderValue::from_str(&reset.timestamp().to_string()).unwrap(),
    );
    ledger.record_response(&crate::ledger::ResponseObservation {
        scope: &scope,
        inferred_bucket: Bucket::Core,
        caller: "test",
        status: StatusCode::OK,
        headers: &h1,
        body: &[],
        origin: crate::ledger::ResponseOrigin::Wire,
        from_github_host: true,
        now,
    });

    // Stale out-of-order response with higher remaining (1005) in same window must NOT raise remaining.
    let mut h_stale = h1.clone();
    h_stale.insert("x-ratelimit-remaining", HeaderValue::from_static("1005"));
    ledger.record_response(&crate::ledger::ResponseObservation {
        scope: &scope,
        inferred_bucket: Bucket::Core,
        caller: "test",
        status: StatusCode::OK,
        headers: &h_stale,
        body: &[],
        origin: crate::ledger::ResponseOrigin::Wire,
        from_github_host: true,
        now,
    });

    // Two concurrent background admissions: first reserves 1 (1001 -> effective 1000), second sees
    // effective 1000 (>= 1000), third sees effective 999 (< 1000) and MUST be shed!
    assert!(
        ledger
            .check_and_reserve(&scope, Bucket::Core, Priority::Background, policy, "a", now)
            .is_ok()
    );
    assert!(
        ledger
            .check_and_reserve(&scope, Bucket::Core, Priority::Background, policy, "b", now)
            .is_ok()
    );
    assert!(
        ledger
            .check_and_reserve(&scope, Bucket::Core, Priority::Background, policy, "c", now)
            .is_err()
    );
    ledger.release_in_flight(&scope, Bucket::Core);
    ledger.release_in_flight(&scope, Bucket::Core);

    // Zero remaining WITHOUT x-ratelimit-reset pins a 60s window that unblocks after 61s (does not slide).
    let scope2 = crate::Scope::Installation(99);
    let mut h_zero = HeaderMap::new();
    h_zero.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
    ledger.record_response(&crate::ledger::ResponseObservation {
        scope: &scope2,
        inferred_bucket: Bucket::Core,
        caller: "test",
        status: StatusCode::OK,
        headers: &h_zero,
        body: &[],
        origin: crate::ledger::ResponseOrigin::Wire,
        from_github_host: true,
        now,
    });
    assert!(
        ledger
            .check_and_reserve(
                &scope2,
                Bucket::Core,
                Priority::Critical,
                policy,
                "a",
                now + TimeDelta::seconds(30)
            )
            .is_err()
    );
    assert!(
        ledger
            .check_and_reserve(
                &scope2,
                Bucket::Core,
                Priority::Critical,
                policy,
                "a",
                now + TimeDelta::seconds(61)
            )
            .is_ok()
    );
}

/// A server that takes the connection and never answers is given up after the idle limit, long before the limit of the
/// whole request. The Hub's own transport is tested where it downloads (`orbit-hub-projects`, `release/assets.rs`).
#[tokio::test]
async fn a_silent_server_ends_at_the_idle_limit_not_at_the_request_timeout() {
    use std::time::{Duration, Instant};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/asset", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            open.push(stream);
        }
    });
    let started = Instant::now();
    let error = GitHubApi::standalone()
        .send(
            RequestSpec::new("test", Method::GET, url.as_str())
                .timeout(Duration::from_secs(600))
                .idle_timeout(Duration::from_millis(200)),
        )
        .await
        .unwrap_err();
    assert_eq!(error, ApiError::Transport { timeout: true });
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// A proxy's error page is larger than the answer the caller allows for. It stays an answer with its status, cut
/// short, while an oversized success is still refused.
#[tokio::test]
async fn an_error_page_over_the_body_limit_keeps_its_status() {
    let app = Router::new().route(
        "/{status}",
        get(
            async |axum::extract::Path(status): axum::extract::Path<u16>| {
                (StatusCode::from_u16(status).unwrap(), "x".repeat(100_000))
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let send = async |status: u16| {
        GitHubApi::standalone()
            .send(RequestSpec::new("test", Method::GET, format!("{api}/{status}")).body_limit(512))
            .await
    };
    for status in [302, 404, 502, 503] {
        let answer = send(status).await.unwrap();
        assert_eq!(answer.status().as_u16(), status);
        assert_eq!(
            answer.into_body().len(),
            crate::ledger::SECONDARY_LIMIT_BODY
        );
    }
    assert_eq!(
        send(200).await.unwrap_err(),
        ApiError::BodyTooLarge { limit: 512 }
    );
}

// Realistic RS256 JWT strings with `{"iss":"42",...}` / `{"iss":42,...}` claims.
// Header: `{"alg":"RS256","typ":"JWT"}` -> `eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9`
const JWT_APP_42_FIRST: &str =
    "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiI0MiIsImlhdCI6MX0.c2lnMQ";
const JWT_APP_42_NEXT: &str =
    "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOjQyLCJpYXQiOjJ9.c2lnMg";
const JWT_APP_42_UNVERIFIED: &str =
    "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiI0MiIsImlhdCI6M30.c3Bvb2Y";
const JWT_APP_43: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOjQzLCJpYXQiOjF9.c2lnMw";

#[tokio::test]
async fn bound_rotated_app_jwts_share_primary_quota_and_cross_bucket_secondary_backoff() {
    let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    for (route, kind) in [
        ("pulls", RateLimitKind::Primary),
        ("secondary", RateLimitKind::Secondary),
    ] {
        let (base, server) = start_fake_github(0, now.timestamp() + 300).await;
        let api = GitHubApi::standalone().with_clock(Arc::new(move || now));
        api.bind_token_app(JWT_APP_42_FIRST, 42);
        api.bind_token_app(JWT_APP_42_NEXT, 42);
        api.bind_token_app(JWT_APP_43, 43);
        let request = |path: &str| {
            RequestSpec::path("github.token_mint", Method::GET, &base, path)
                .priority(Priority::Critical)
        };
        api.send(request(&format!("/repos/acme/orbit/{route}")).bearer_token(JWT_APP_42_FIRST))
            .await
            .unwrap();
        let path = if kind == RateLimitKind::Secondary {
            "/graphql"
        } else {
            "/repos/acme/orbit/pulls"
        };
        let blocked = api.send(request(path).bearer_token(JWT_APP_42_NEXT)).await;
        assert!(matches!(blocked, Err(ApiError::RateLimited(limit)) if limit.kind == kind));
        let snapshot = api.snapshot();
        assert_eq!(snapshot.quotas.len(), 1);
        assert_eq!(snapshot.quotas[0].scope, "app:42");
        assert_eq!(snapshot.callers[0].shed, 1);
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);
        assert!(
            api.send(request("/repos/acme/orbit/pulls").bearer_token(JWT_APP_43))
                .await
                .unwrap()
                .successful()
        );
    }
}

#[tokio::test]
async fn unverified_jwts_cannot_share_or_poison_app_quota() {
    let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let (base, server) = start_fake_github(500, now.timestamp() + 300).await;
    let api = GitHubApi::standalone().with_clock(Arc::new(move || now));
    api.bind_token_app(JWT_APP_42_FIRST, 42);

    // An unbound RS256 bearer claiming `iss: "42"` hits a secondary rate limit.
    let spoofed = api
        .send(
            RequestSpec::path(
                "external",
                Method::GET,
                &base,
                "/repos/acme/orbit/secondary",
            )
            .bearer_token(JWT_APP_42_UNVERIFIED)
            .priority(Priority::Critical),
        )
        .await
        .unwrap();
    assert_eq!(spoofed.rate_limit().unwrap().kind, RateLimitKind::Secondary);
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);

    // The legitimate bound App 42 JWT is completely unaffected by the unbound bearer.
    let legit = api
        .send(
            RequestSpec::path(
                "github.token_mint",
                Method::GET,
                &base,
                "/repos/acme/orbit/pulls",
            )
            .bearer_token(JWT_APP_42_FIRST)
            .priority(Priority::Critical),
        )
        .await
        .unwrap();
    assert!(legit.successful());
    assert_eq!(server.hits.load(Ordering::SeqCst), 2);

    let snapshot = api.snapshot();
    assert_eq!(snapshot.quotas.len(), 2);
    assert!(snapshot.quotas.iter().any(|q| q.scope == "app:42"));
    assert!(
        snapshot
            .quotas
            .iter()
            .any(|q| q.scope.starts_with("token:"))
    );
}

#[test]
fn unbound_jwts_and_invalid_app_ids_stay_token_scoped() {
    let mut ledger = crate::ledger::Ledger::default();
    assert!(matches!(
        ledger.resolve_scope(None, None, Some(JWT_APP_42_UNVERIFIED), "api.github.com"),
        crate::Scope::Token(_)
    ));
    for invalid in [0, -1, i64::MIN] {
        ledger.bind_token_app(JWT_APP_42_UNVERIFIED, invalid);
        assert!(matches!(
            ledger.resolve_scope(
                None,
                Some(invalid),
                Some(JWT_APP_42_UNVERIFIED),
                "api.github.com"
            ),
            crate::Scope::Token(_)
        ));
    }
    assert_eq!(
        ledger.resolve_scope(
            None,
            Some(42),
            Some(JWT_APP_42_UNVERIFIED),
            "api.github.com"
        ),
        crate::Scope::App(42)
    );
}
