//! `github:token`: a short-lived GitHub App token for one Project's github.com repository, with `contents: read` and
//! `pull_requests: read`. Conn lists the Project's branches and open pull requests with it.
//!
//! Ported from Orbit's `InstanceGitHubTokenController` (its 12-an-hour limit and `Cache-Control: no-store`); the token
//! covers the Project's own repository, where Orbit's covered one public repository for Composer.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::{Query, rejection::QueryRejection},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use laravel::container::Inject;
use serde::Deserialize;
use serde_json::json;

use super::{ApiError, data, projects::find_project};
use crate::AppState;
use crate::github::{self, Access, GitHubError};

pub fn routes(route: &mut super::Api<'_>) {
    route.get("github:token", "/github/token", token);
    route.http_only("github:token");
}

/// Cached grants count toward the same hourly limit as new grants.
const PER_HOUR: usize = 12;
const HOUR: Duration = Duration::from_secs(3600);

#[derive(Default)]
struct RateLimit(Mutex<HashMap<String, Vec<Instant>>>);

static LIMIT: LazyLock<RateLimit> = LazyLock::new(RateLimit::default);

impl RateLimit {
    /// Counts a permitted call or returns the remaining wait in whole seconds.
    fn wait(&self, slug: &str, now: Instant) -> Option<u64> {
        let mut projects = self
            .0
            .lock()
            .expect("GitHub token rate limit lock poisoned");
        projects.retain(|_, calls| {
            calls.retain(|t| now.saturating_duration_since(*t) < HOUR);
            !calls.is_empty()
        });
        let calls = projects.entry(slug.to_owned()).or_default();
        if calls.len() >= PER_HOUR {
            let oldest = calls.iter().min().copied().unwrap_or(now);
            let wait = HOUR - now.saturating_duration_since(oldest);
            return Some(wait.as_secs() + u64::from(wait.subsec_nanos() > 0));
        }
        calls.push(now);
        None
    }
}

fn refused(e: GitHubError) -> ApiError {
    match e {
        GitHubError::Missing => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "github_token.unconfigured",
            "no GitHub App is recorded on the Gateway",
        ),
        GitHubError::NotInstalled => ApiError::new(
            StatusCode::FORBIDDEN,
            "source.github_app_denied",
            "the GitHub App is not installed on the repository or lacks access to it",
        ),
        other => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "github_token.unavailable",
            other.to_string(),
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenQuery {
    /// The Project's slug: the token covers its repository only.
    project: String,
}

async fn token(
    state: Inject<AppState>,
    query: Result<Query<TokenQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(q) = query?;
    let p = find_project(&q.project).await?;
    let repository = github::token::project_repository(&p).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "github_token.repository_unavailable",
            format!(
                "project {} has no github.com repository read through the GitHub App",
                p.slug
            ),
        )
    })?;
    if let Some(wait) = LIMIT.wait(&p.slug, Instant::now()) {
        let mut res = ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "github_token.rate_limited",
            format!(
                "more than {PER_HOUR} GitHub token requests in an hour for project {}",
                p.slug
            ),
        )
        .into_response();
        if let Ok(v) = HeaderValue::from_str(&wait.to_string()) {
            res.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return Ok(res);
    }
    let t = github::token::cached_repository_token(&state.github_api, &repository, Access::Read)
        .await
        .map_err(refused)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        data(json!({
            "token": t.token,
            "expires_at": t.expires_at,
            "repository": t.repository,
            "permissions": t.permissions,
        })),
    )
        .into_response())
}

#[cfg(test)]
#[path = "github_token_tests.rs"]
mod tests;
