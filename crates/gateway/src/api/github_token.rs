//! `github:token`: a one-hour GitHub App token for one Project's github.com repository, with `contents: read` and
//! `pull_requests: read`. Conn lists the Project's branches and open pull requests with it.
//!
//! Ported from Orbit's `InstanceGitHubTokenController` (its 12-an-hour limit and `Cache-Control: no-store`); the token
//! covers the Project's own repository, where Orbit's covered one public repository for Composer.

use axum::{
    extract::{Query, rejection::QueryRejection},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use laravel::{container::Inject, routing::Router};
use serde::Deserialize;
use serde_json::json;

use super::{ApiError, data, projects::find_project};
use crate::AppState;
use crate::github::{self, Access, GitHubError};

pub fn routes(route: &mut Router) {
    route.get("/github/token", token);
}

/// Orbit's limit: 12 tokens an hour, here per Project (one bearer token is one caller).
pub(crate) const PER_HOUR: usize = 12;

type Calls = std::collections::HashMap<String, Vec<std::time::Instant>>;

static MINTED: std::sync::LazyLock<std::sync::Mutex<Calls>> =
    std::sync::LazyLock::new(Default::default);

/// Counts one call for `key`; answers the seconds until the next call is allowed when the hour is full.
fn rate_limited(key: &str, now: std::time::Instant) -> Option<u64> {
    let hour = std::time::Duration::from_secs(3600);
    let mut minted = MINTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let calls = minted.entry(key.to_owned()).or_default();
    calls.retain(|t| now.duration_since(*t) < hour);
    if calls.len() >= PER_HOUR {
        let oldest = calls.iter().min().copied().unwrap_or(now);
        return Some(
            hour.saturating_sub(now.duration_since(oldest))
                .as_secs()
                .max(1),
        );
    }
    calls.push(now);
    None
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
    if let Some(wait) = rate_limited(&p.slug, std::time::Instant::now()) {
        let mut res = ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "github_token.rate_limited",
            format!(
                "more than {PER_HOUR} GitHub tokens in an hour for project {}",
                p.slug
            ),
        )
        .into_response();
        if let Ok(v) = HeaderValue::from_str(&wait.to_string()) {
            res.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return Ok(res);
    }
    let t = github::token::repository_token(&state.github_api, &repository, Access::Read)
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
