//! Repository runner administration through the Gateway's GitHub App.

use chrono::{DateTime, Utc};
use laravel::http::client::reqwest::Method;
use orbit_extension::{GitHubRunner, Secret};
use serde::Deserialize;

use super::{Access, GitHubError, Repository, Result, request, send, token};

#[derive(Deserialize)]
struct Registration {
    token: String,
    expires_at: DateTime<Utc>,
}

pub async fn registration(api: &str, repository: &Repository) -> Result<Secret> {
    let access =
        token::cached_repository_token(api, repository, Access::RunnerAdministration).await?;
    let repo = send(request(Method::GET, api, &repository.path()).token(&access.token)).await?;
    if super::ok_json(&repo)?["private"] != true {
        return Err(GitHubError::Invalid("runner repository visibility"));
    }
    let path = format!("{}/actions/runners/registration-token", repository.path());
    let response = send(request(Method::POST, api, &path).token(&access.token)).await?;
    if !response.successful() {
        return Err(GitHubError::Unavailable);
    }
    let registration: Registration = response.json().map_err(|_| GitHubError::Unavailable)?;
    if !(1..=3600).contains(&(registration.expires_at - Utc::now()).num_seconds())
        || !(1..=4096).contains(&registration.token.len())
        || !registration
            .token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(GitHubError::Unavailable);
    }
    Ok(Secret::new(registration.token))
}

#[derive(Deserialize)]
struct Runners {
    runners: Vec<Runner>,
}

#[derive(Deserialize)]
struct Runner {
    id: i64,
    name: String,
    busy: bool,
}

pub async fn find(api: &str, repository: &Repository, name: &str) -> Result<Option<GitHubRunner>> {
    let access =
        token::cached_repository_token(api, repository, Access::RunnerAdministration).await?;
    // The name comes from Factory's generated Process identity.
    if !orbit_proto::docker::name_ok(name) {
        return Err(GitHubError::Invalid("runner name"));
    }
    let path = format!(
        "{}/actions/runners?name={name}&per_page=100",
        repository.path()
    );
    let response = send(request(Method::GET, api, &path).token(&access.token)).await?;
    // A deleted repository, or one the App lost access to, answers 404 even with a cached token.
    if response.status().as_u16() == 404 {
        return Err(GitHubError::NotInstalled);
    }
    if !response.successful() {
        return Err(GitHubError::Unavailable);
    }
    let response: Runners = response.json().map_err(|_| GitHubError::Unavailable)?;
    let mut matching = response
        .runners
        .into_iter()
        .filter(|runner| runner.name == name);
    match (matching.next(), matching.next()) {
        (None, _) => Ok(None),
        (Some(runner), None) if runner.id > 0 => Ok(Some(GitHubRunner {
            id: runner.id,
            busy: runner.busy,
        })),
        _ => Err(GitHubError::Unavailable),
    }
}

pub async fn remove(api: &str, repository: &Repository, id: i64) -> Result<()> {
    let access =
        token::cached_repository_token(api, repository, Access::RunnerAdministration).await?;
    let path = format!("{}/actions/runners/{id}", repository.path());
    let response = send(request(Method::DELETE, api, &path).token(&access.token)).await?;
    if matches!(response.status().as_u16(), 204 | 404) {
        Ok(())
    } else {
        Err(GitHubError::Unavailable)
    }
}
