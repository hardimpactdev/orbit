//! Repository access through the App: a repository's installation and an installation token that holds only the read
//! permissions asked for, on that one repository.
//!
//! Ported from the Rust Hub's `github_app.rs` (`repository_token`, `read_token_permissions`) and Orbit's
//! `HttpGitHubApi::repositoryInstallation` and `repositoryToken`.

use chrono::{DateTime, Utc};
use laravel::http::client;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Credentials, GitHubError, Result, TokenError, request, send_for_token, token_json};

/// A repository on github.com: owner and name, each GitHub's own characters only, so they go into a path as they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    pub owner: String,
    pub name: String,
}

impl Repository {
    /// As a Project has it (`repository_identity`).
    pub fn identity(&self) -> String {
        format!("github.com/{}/{}", self.owner, self.name)
    }

    /// From a Project's repository identity (`github.com/owner/name`) or `owner/name`.
    pub fn parse(identity: &str) -> Result<Self> {
        let path = identity.strip_prefix("github.com/").unwrap_or(identity);
        let (owner, name) = path
            .split_once('/')
            .ok_or(GitHubError::Invalid("repository"))?;
        let part = |s: &str| {
            (1..=100).contains(&s.len())
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        };
        if !part(owner) || !part(name) {
            return Err(GitHubError::Invalid("repository"));
        }
        Ok(Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }

    /// The plain HTTPS clone URL a node fetches with a separate token: `https://github.com/{owner}/{name}.git`.
    pub fn https_url(&self) -> String {
        format!("https://github.com/{}/{}.git", self.owner, self.name)
    }

    pub(super) fn path(&self) -> String {
        format!("/repos/{}/{}", self.owner, self.name)
    }
}

pub const CANDIDATES: usize = 20;

#[derive(Deserialize)]
pub struct Commit {
    pub sha: String,
    pub parents: Vec<Parent>,
}

#[derive(Deserialize)]
pub struct Parent {
    pub sha: String,
}

pub struct FirstParents<'a> {
    pub head: &'a str,
    pub candidates: Vec<&'a Commit>,
    pub reached_base: bool,
    pub truncated: bool,
}

/// Walk the first-parent links in one GitHub commits page, stopping before the base.
pub fn first_parents<'a>(rows: &'a [Commit], base: &str) -> Option<FirstParents<'a>> {
    let head = rows.first()?;
    let mut walk = FirstParents {
        head: &head.sha,
        candidates: Vec::new(),
        reached_base: false,
        truncated: false,
    };
    let mut at = head;
    loop {
        if at.sha == base {
            walk.reached_base = true;
            break;
        }
        if walk.candidates.len() == CANDIDATES {
            walk.truncated = true;
            break;
        }
        walk.candidates.push(at);
        let Some(parent) = at.parents.first() else {
            break;
        };
        if parent.sha == base {
            walk.reached_base = true;
            break;
        }
        let Some(next) = rows.iter().find(|row| row.sha == parent.sha) else {
            walk.truncated = true;
            break;
        };
        at = next;
    }
    Some(walk)
}

/// The App's installation on `repository` (`GET /repos/{owner}/{name}/installation`).
pub async fn repository_installation(
    api: &str,
    credentials: &Credentials,
    repository: &Repository,
) -> Result<i64> {
    Ok(installation_with_slug(api, credentials, repository)
        .await?
        .0)
}

/// [`repository_installation`], with the App's slug when GitHub names it for this App.
pub(super) async fn installation_with_slug(
    api: &str,
    credentials: &Credentials,
    repository: &Repository,
) -> std::result::Result<(i64, Option<String>), TokenError> {
    let jwt = credentials.jwt().await?;
    let response = send_for_token(
        request(
            client::reqwest::Method::GET,
            api,
            &format!("{}/installation", repository.path()),
        )
        .token(&jwt),
    )
    .await?;
    if response.status() == 404 {
        return Err(GitHubError::NotInstalled.into());
    }
    let installation = token_json(&response)?;
    if installation["suspended_at"].is_string() {
        return Err(GitHubError::NotInstalled.into());
    }
    let id = installation["id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or(TokenError::Refused)?;
    let slug = installation["app_slug"]
        .as_str()
        .filter(|slug| {
            !slug.is_empty() && installation["app_id"].as_i64() == Some(credentials.app_id)
        })
        .map(str::to_owned);
    Ok((id, slug))
}

/// An installation token for one repository with exactly the read `permissions` asked for (and metadata), for at
/// most an hour. A token that grants more, or a write, is refused and never used.
pub async fn repository_read_token(
    api: &str,
    credentials: &Credentials,
    installation: i64,
    repository: &Repository,
    permissions: &[&str],
) -> Result<String> {
    Ok(mint_read_token(api, credentials, installation, repository, permissions).await?)
}

/// [`repository_read_token`], saying whether another try can help.
pub(super) async fn mint_read_token(
    api: &str,
    credentials: &Credentials,
    installation: i64,
    repository: &Repository,
    permissions: &[&str],
) -> std::result::Result<String, TokenError> {
    let jwt = credentials.jwt().await?;
    let grants: serde_json::Map<String, Value> = permissions
        .iter()
        .map(|name| ((*name).to_owned(), json!("read")))
        .collect();
    let response = send_for_token(
        request(
            client::reqwest::Method::POST,
            api,
            &format!("/app/installations/{installation}/access_tokens"),
        )
        .token(&jwt)
        .json(json!({"repositories": [repository.name], "permissions": grants})),
    )
    .await?;
    let token = read_token(&token_json(&response)?, permissions, Utc::now())
        .map_err(|_| TokenError::Refused)?;
    orbit_github_api::GitHubApi::resolve_current()
        .await
        .bind_token_installation(&token, installation);
    Ok(token)
}

/// The token of a mint answer, when it grants exactly the requested read permissions (and metadata) for at most an
/// hour from `now`.
pub(super) fn read_token(
    reply: &Value,
    permissions: &[&str],
    now: DateTime<Utc>,
) -> Result<String> {
    let expires = reply["expires_at"]
        .as_str()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .ok_or(GitHubError::Unavailable)?;
    let lifetime = (expires.with_timezone(&Utc) - now).num_seconds();
    let grants = reply["permissions"]
        .as_object()
        .ok_or(GitHubError::Unavailable)?;
    if !(1..=3600).contains(&lifetime)
        || permissions
            .iter()
            .any(|name| reply["permissions"][name] != "read")
        || grants.iter().any(|(name, level)| {
            (!permissions.contains(&name.as_str()) && name != "metadata") || level != "read"
        })
    {
        return Err(GitHubError::Unavailable);
    }
    reply["token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .ok_or(GitHubError::Unavailable)
}
