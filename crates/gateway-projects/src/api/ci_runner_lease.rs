//! OIDC-authenticated atomic CI runner lease endpoint (`POST /api/v1/ci/runner-lease`).
//!
//! Called from `hardimpactdev/orbit`'s `plan` job to dynamically combine warm self-hosted
//! `orbit-linux` slots (up to configured capacity, default 3) with GitHub-hosted `ubuntu-24.04`
//! overflow (up to 60 free concurrent slots on GitHub Team).
//!
//! Security boundary:
//! - Caller authenticates via a GitHub Actions RS256 OIDC JWT (`Authorization: Bearer <jwt>`),
//!   verified against GitHub's JWKS for immutable repository ID `1486801149` and `ci.yml`.
//! - Run identity (`run_id`, `run_attempt`, `event_name`, `ref`) comes exclusively from signed
//!   JWT claims, never from the JSON request body.
//! - Each workflow job's `runs-on` expression still enforces `SELF_HOSTED_TRUST_CONDITION` +
//!   `vars.ORBIT_LINUX_CI_ENABLED == 'true'`; this endpoint can only downgrade overflow jobs to
//!   hosted `ubuntu-24.04` and can never elevate untrusted/fork runs onto self-hosted runners.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use axum::{
    Json,
    http::{HeaderMap, StatusCode, header},
};
use chrono::{TimeDelta, Utc};
use serde::Deserialize;
use serde_json::Value;

use super::{ApiError, ApiResult, data};
use crate::db::runner_leases::{self, LeaseAllocation, LeaseRequestJob};
use crate::github::actions::observe::ORBIT;
use crate::github::oidc::{self, JwksCache, OidcClaims, OidcError};

/// Default warm `orbit-linux` pool capacity (`orbit-linux-beast-1`, `orbit-linux-beast-2`, `sabre`).
const DEFAULT_LINUX_CAPACITY: usize = 3;

/// Default lease TTL in seconds (auto-heals even if a run is cancelled before observation).
const DEFAULT_LEASE_TTL_SECS: i64 = 900;

/// Maximum jobs accepted in a single lease request.
const MAX_JOBS_PER_REQUEST: usize = 32;

/// Expected workflow prefix for OIDC callers.
const DEFAULT_WORKFLOW_PREFIX: &str = "hardimpactdev/orbit/.github/workflows/ci.yml@";

fn jwks_cache() -> &'static JwksCache {
    static CACHE: OnceLock<JwksCache> = OnceLock::new();
    CACHE.get_or_init(JwksCache::new)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LeaseRequestBody {
    pool: String,
    jobs: Vec<LeaseRequestJobBody>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LeaseRequestJobBody {
    id: String,
    #[serde(default)]
    priority: u16,
}

fn valid_job_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let token = raw.strip_prefix("Bearer ")?.trim();
    (!token.is_empty()).then_some(token)
}

fn configured_repo_id() -> i64 {
    std::env::var("ORBIT_CI_LEASE_REPO_ID")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|id| *id > 0)
        .unwrap_or(ORBIT.repository_id)
}

fn configured_linux_capacity() -> usize {
    std::env::var("ORBIT_CI_LINUX_LEASE_CAPACITY")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(DEFAULT_LINUX_CAPACITY)
}

fn configured_lease_ttl() -> TimeDelta {
    let secs = std::env::var("ORBIT_CI_LINUX_LEASE_TTL_SECS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|s| (60..=3600).contains(s))
        .unwrap_or(DEFAULT_LEASE_TTL_SECS);
    TimeDelta::seconds(secs)
}

fn configured_jwks_url() -> String {
    std::env::var("ORBIT_GITHUB_OIDC_JWKS_URL")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| oidc::DEFAULT_JWKS_URL.to_owned())
}

fn configured_audience() -> String {
    std::env::var("ORBIT_CI_LEASE_AUDIENCE")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| oidc::DEFAULT_AUDIENCE.to_owned())
}

fn configured_workflow_prefix() -> String {
    std::env::var("ORBIT_CI_LEASE_WORKFLOW_PREFIX")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_WORKFLOW_PREFIX.to_owned())
}

#[derive(Clone)]
struct LeaseConfig {
    expected_repo_id: i64,
    linux_capacity: usize,
    lease_ttl: TimeDelta,
    jwks_url: String,
    audience: String,
    workflow_prefix: String,
}

impl LeaseConfig {
    fn from_env() -> Self {
        Self {
            expected_repo_id: configured_repo_id(),
            linux_capacity: configured_linux_capacity(),
            lease_ttl: configured_lease_ttl(),
            jwks_url: configured_jwks_url(),
            audience: configured_audience(),
            workflow_prefix: configured_workflow_prefix(),
        }
    }
}

/// Only `pull_request` and canonical `main` `merge_group` runs lease warm `orbit-linux` slots.
///
/// `push` to `main` intentionally stays on GitHub-hosted `ubuntu-24.04` so hosted Rust caches
/// (which overflow jobs and forks depend on) keep refreshing on every landing, and
/// `workflow_dispatch` / non-main refs stay hosted by policy.
fn eligible_for_self_hosted(claims: &OidcClaims) -> bool {
    match claims.event_name.as_str() {
        "pull_request" => true,
        "merge_group" => claims
            .git_ref
            .starts_with("refs/heads/gh-readonly-queue/main/pr-"),
        _ => false,
    }
}

fn oidc_api_error(err: OidcError) -> ApiError {
    match err {
        OidcError::JwksUnavailable => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci.oidc_unavailable",
            err.to_string(),
        ),
        _ => ApiError::new(StatusCode::UNAUTHORIZED, "ci.oidc_invalid", err.to_string()),
    }
}

pub(super) async fn lease(
    headers: HeaderMap,
    body: Result<Json<LeaseRequestBody>, axum::extract::rejection::JsonRejection>,
) -> ApiResult<Json<Value>> {
    lease_with_config(headers, body, &LeaseConfig::from_env(), jwks_cache()).await
}

async fn lease_with_config(
    headers: HeaderMap,
    body: Result<Json<LeaseRequestBody>, axum::extract::rejection::JsonRejection>,
    config: &LeaseConfig,
    cache: &JwksCache,
) -> ApiResult<Json<Value>> {
    let token = bearer_token(&headers).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "ci.oidc_missing",
            "missing Bearer OIDC token",
        )
    })?;

    let now = Utc::now();

    let claims = oidc::verify_github_oidc_token(
        token,
        oidc::DEFAULT_ISSUER,
        &config.audience,
        config.expected_repo_id,
        &config.workflow_prefix,
        &config.jwks_url,
        cache,
        now,
    )
    .await
    .map_err(oidc_api_error)?;

    let Json(body) =
        body.map_err(|_| ApiError::validation("body", "invalid JSON lease request"))?;

    let fallback = match body.pool.as_str() {
        "orbit-linux" => "ubuntu-24.04",
        _ => {
            return Err(ApiError::validation("pool", "pool must be 'orbit-linux'"));
        }
    };

    if body.jobs.is_empty() || body.jobs.len() > MAX_JOBS_PER_REQUEST {
        return Err(ApiError::validation(
            "jobs",
            "jobs must contain between 1 and 32 entries",
        ));
    }

    let mut seen = BTreeSet::new();
    let mut requested = Vec::with_capacity(body.jobs.len());
    for entry in body.jobs {
        if !valid_job_key(&entry.id) {
            return Err(ApiError::validation(
                "jobs",
                "each job id must match [a-z0-9_-]{1,64}",
            ));
        }
        if !seen.insert(entry.id.clone()) {
            return Err(ApiError::validation("jobs", "duplicate job id in request"));
        }
        requested.push(LeaseRequestJob {
            key: entry.id,
            priority: entry.priority,
        });
    }

    let capacity = config.linux_capacity;
    let ttl = config.lease_ttl;

    // Events ineligible for self-hosted (push, non-main merge_group, workflow_dispatch) or
    // capacity=0 immediately receive all hosted assignments without touching the lease table.
    if capacity == 0 || !eligible_for_self_hosted(&claims) {
        let assignments: BTreeMap<String, String> = requested
            .into_iter()
            .map(|j| (j.key, fallback.to_owned()))
            .collect();
        return Ok(data(LeaseAllocation {
            pool: body.pool,
            capacity,
            leased: 0,
            active_after: 0,
            ttl_seconds: ttl.num_seconds(),
            replayed: false,
            assignments,
        }));
    }

    let allocation = runner_leases::allocate_leases(
        claims.repository_id,
        &body.pool,
        fallback,
        claims.run_id,
        claims.run_attempt,
        &requested,
        capacity,
        ttl,
        now,
    )
    .await
    .map_err(|err| {
        tracing::error!(%err, "failed to allocate CI runner leases");
        ApiError::from_status(StatusCode::INTERNAL_SERVER_ERROR)
    })?;

    Ok(data(allocation))
}

#[cfg(test)]
mod tests {
    use axum::{Router, http::Method, routing::get};
    use laravel::Application;
    use orbit_gateway_test_support::GatewayRequests;
    use serde_json::{Value, json};

    use crate::github::oidc::test_helpers::{jwks_json_for_key, sign_oidc_jwt, test_rsa_key};

    async fn spawn_jwks(body: String) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = Router::new().route("/jwks", get(move || async move { body.clone() }));
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        format!("http://{addr}/jwks")
    }

    fn make_claims(run_id: i64, run_attempt: i64, event_name: &str, git_ref: &str) -> Value {
        let now = chrono::Utc::now().timestamp();
        json!({
            "iss": crate::github::oidc::DEFAULT_ISSUER,
            "aud": crate::github::oidc::DEFAULT_AUDIENCE,
            "sub": format!("repo:hardimpactdev/orbit:{event_name}"),
            "iat": now - 5,
            "nbf": now - 5,
            "exp": now + 300,
            "repository": "hardimpactdev/orbit",
            "repository_id": "1486801149",
            "run_id": run_id.to_string(),
            "run_attempt": run_attempt.to_string(),
            "event_name": event_name,
            "ref": git_ref,
            "sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "actor": "nckrtl",
            "actor_id": "18613261",
            "workflow_ref": format!("hardimpactdev/orbit/.github/workflows/ci.yml@{git_ref}"),
            "job_workflow_ref": format!("hardimpactdev/orbit/.github/workflows/ci.yml@{git_ref}")
        })
    }

    fn auth_headers(jwt: &str) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {jwt}").parse().expect("header"),
        );
        headers
    }

    #[laravel::test(app = crate::app::testing)]
    async fn endpoint_requires_oidc_and_overflows_cleanly(app: Application) {
        // Unauthenticated HTTP request is rejected with 401 (never 403 peer check).
        let unauth = app
            .request(Method::POST, "/api/v1/ci/runner-lease")
            .json(json!({"pool": "orbit-linux", "jobs": [{"id": "rust", "priority": 90}]}))
            .await;
        assert_eq!(unauth.status(), axum::http::StatusCode::UNAUTHORIZED);

        let key = test_rsa_key();
        let jwks_url = spawn_jwks(jwks_json_for_key("lease-test-key", &key)).await;
        let cache = super::JwksCache::new();
        let config = super::LeaseConfig {
            expected_repo_id: super::ORBIT.repository_id,
            linux_capacity: 2,
            lease_ttl: chrono::TimeDelta::seconds(900),
            jwks_url,
            audience: super::oidc::DEFAULT_AUDIENCE.to_owned(),
            workflow_prefix: super::DEFAULT_WORKFLOW_PREFIX.to_owned(),
        };

        // Authenticated PR run leases up to capacity (2) and overflows job #3 to ubuntu-24.04.
        let jwt1 = sign_oidc_jwt(
            "lease-test-key",
            &key,
            &make_claims(9001, 1, "pull_request", "refs/pull/1/merge"),
        );
        let body1 = super::lease_with_config(
            auth_headers(&jwt1),
            Ok(axum::Json(
                serde_json::from_value(json!({
                    "pool": "orbit-linux",
                    "jobs": [
                        {"id": "rust-clippy", "priority": 20},
                        {"id": "conn-server-musl", "priority": 100},
                        {"id": "rust", "priority": 90}
                    ]
                }))
                .expect("req"),
            )),
            &config,
            &cache,
        )
        .await
        .expect("res1")
        .0;
        assert_eq!(body1["data"]["leased"], 2);
        assert_eq!(
            body1["data"]["assignments"]["conn-server-musl"],
            "orbit-linux"
        );
        assert_eq!(body1["data"]["assignments"]["rust"], "orbit-linux");
        assert_eq!(body1["data"]["assignments"]["rust-clippy"], "ubuntu-24.04");

        // Replay with a different job list fails closed to hosted fallback.
        let mismatch = super::lease_with_config(
            auth_headers(&jwt1),
            Ok(axum::Json(
                serde_json::from_value(json!({
                    "pool": "orbit-linux",
                    "jobs": [{"id": "rust", "priority": 90}]
                }))
                .expect("req"),
            )),
            &config,
            &cache,
        )
        .await
        .expect("mismatch")
        .0;
        assert_eq!(mismatch["data"]["replayed"], true);
        assert_eq!(mismatch["data"]["leased"], 0);
        assert_eq!(mismatch["data"]["assignments"]["rust"], "ubuntu-24.04");

        // Second attempt of the same run is allocated independently (overflows while attempt 1 holds 2/2).
        let jwt1_att2 = sign_oidc_jwt(
            "lease-test-key",
            &key,
            &make_claims(9001, 2, "pull_request", "refs/pull/1/merge"),
        );
        let att2 = super::lease_with_config(
            auth_headers(&jwt1_att2),
            Ok(axum::Json(
                serde_json::from_value(json!({
                    "pool": "orbit-linux",
                    "jobs": [{"id": "rust", "priority": 90}]
                }))
                .expect("req"),
            )),
            &config,
            &cache,
        )
        .await
        .expect("att2")
        .0;
        assert_eq!(att2["data"]["replayed"], false);
        assert_eq!(att2["data"]["leased"], 0);
        assert_eq!(att2["data"]["assignments"]["rust"], "ubuntu-24.04");

        // Canonical main merge_group is eligible for self-hosted leasing: overflows when pool is
        // full, and leases warm slots when capacity is available.
        let mg_jwt = sign_oidc_jwt(
            "lease-test-key",
            &key,
            &make_claims(
                9003,
                1,
                "merge_group",
                "refs/heads/gh-readonly-queue/main/pr-1",
            ),
        );
        let mg_res = super::lease_with_config(
            auth_headers(&mg_jwt),
            Ok(axum::Json(
                serde_json::from_value(json!({
                    "pool": "orbit-linux",
                    "jobs": [{"id": "rust", "priority": 90}]
                }))
                .expect("req"),
            )),
            &config,
            &cache,
        )
        .await
        .expect("merge_group")
        .0;
        assert_eq!(mg_res["data"]["leased"], 0);
        assert_eq!(mg_res["data"]["active_after"], 2);
        assert_eq!(mg_res["data"]["assignments"]["rust"], "ubuntu-24.04");

        let mut roomy_config = config.clone();
        roomy_config.linux_capacity = 3;
        let mg_free_jwt = sign_oidc_jwt(
            "lease-test-key",
            &key,
            &make_claims(
                9008,
                1,
                "merge_group",
                "refs/heads/gh-readonly-queue/main/pr-2-deadbeef",
            ),
        );
        let mg_free_res = super::lease_with_config(
            auth_headers(&mg_free_jwt),
            Ok(axum::Json(
                serde_json::from_value(json!({
                    "pool": "orbit-linux",
                    "jobs": [
                        {"id": "rust", "priority": 90},
                        {"id": "conn_server_test", "priority": 80}
                    ]
                }))
                .expect("req"),
            )),
            &roomy_config,
            &cache,
        )
        .await
        .expect("merge_group free slot")
        .0;
        assert_eq!(mg_free_res["data"]["leased"], 1);
        assert_eq!(mg_free_res["data"]["active_after"], 3);
        assert_eq!(mg_free_res["data"]["assignments"]["rust"], "orbit-linux");
        assert_eq!(
            mg_free_res["data"]["assignments"]["conn_server_test"],
            "ubuntu-24.04"
        );

        // Ineligible events (push to main, feature push, non-main merge_group, workflow_dispatch)
        // get all hosted assignments without touching capacity.
        for (run_id, ev, git_ref) in [
            (9004, "push", "refs/heads/main"),
            (9005, "push", "refs/heads/feature"),
            (9006, "workflow_dispatch", "refs/heads/main"),
            (
                9007,
                "merge_group",
                "refs/heads/gh-readonly-queue/other/pr-1",
            ),
            (
                9009,
                "merge_group",
                "refs/heads/gh-readonly-queue/main/branch/pr-1",
            ),
        ] {
            let jwt = sign_oidc_jwt("lease-test-key", &key, &make_claims(run_id, 1, ev, git_ref));
            let res = super::lease_with_config(
                auth_headers(&jwt),
                Ok(axum::Json(
                    serde_json::from_value(json!({
                        "pool": "orbit-linux",
                        "jobs": [{"id": "rust", "priority": 90}]
                    }))
                    .expect("req"),
                )),
                &config,
                &cache,
            )
            .await
            .expect(ev)
            .0;
            assert_eq!(res["data"]["leased"], 0, "event {ev}");
            assert_eq!(
                res["data"]["assignments"]["rust"], "ubuntu-24.04",
                "event {ev}"
            );
        }
    }
}
