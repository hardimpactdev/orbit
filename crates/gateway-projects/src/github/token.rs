//! Installation tokens for one repository and the permissions one use needs: `github:token`'s read token, the token a
//! node fetches a Project's source with, and the on-demand write token a dev Instance uses for Git and gh.
//!
//! Ported from the Rust Gateway's `github_app.rs` (`repository_token`, `read_token_permissions`), generalized from
//! read-only grants to the write grants a workspace needs.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use laravel::http::client;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::{sync::Mutex as AsyncMutex, time::Instant};

use super::{Credentials, GitHubError, Repository, ok_json, request, send};
use crate::db;

/// What a token may do on its repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Manage a private repository's self-hosted runner registrations.
    RunnerAdministration,
    /// Read repository contents.
    Contents,
    /// Read code and pull requests: a fetch, and Conn's list of branches and open pull requests.
    Read,
    /// Push branches and open pull requests: a dev Instance's workspace. Adds `workflows: write` where the
    /// installation grants it, so a push that touches `.github/workflows` is not refused (Orbit's task publish).
    Write,
}

/// A minted token. `Debug` leaves the token out.
#[derive(Clone, Serialize)]
pub struct Token {
    pub token: String,
    pub expires_at: DateTime<Utc>,
    /// `owner/name`.
    pub repository: String,
    /// The grants besides `metadata: read`.
    pub permissions: BTreeMap<String, String>,
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Token")
            .field("expires_at", &self.expires_at)
            .field("repository", &self.repository)
            .field("permissions", &self.permissions)
            .finish_non_exhaustive()
    }
}

/// Decision 10 caps reuse at 45 minutes from the mint.
pub(super) const CACHE_TTL: Duration = Duration::from_secs(45 * 60);
/// Leave time for a caller to use a token before GitHub stops accepting it.
const EXPIRY_MARGIN: TimeDelta = TimeDelta::minutes(5);

#[derive(PartialEq, Eq, Hash)]
struct CacheKey {
    api: String,
    app_id: i64,
    installation_id: i64,
    repository: String,
    permissions: BTreeMap<String, String>,
}

pub(super) struct CachedToken {
    token: Token,
    valid_until: Instant,
}

impl CachedToken {
    pub(super) fn new(token: Token) -> Result<Self, GitHubError> {
        let remaining = (token.expires_at - Utc::now() - EXPIRY_MARGIN)
            .to_std()
            .ok()
            .filter(|remaining| !remaining.is_zero())
            .ok_or(GitHubError::Unavailable)?;
        Ok(Self {
            token,
            valid_until: Instant::now() + CACHE_TTL.min(remaining),
        })
    }

    pub(super) fn usable(&self, now: Instant, utc: DateTime<Utc>) -> bool {
        now < self.valid_until && self.token.expires_at - utc > EXPIRY_MARGIN
    }

    pub(super) fn secret(&self) -> &str {
        &self.token.token
    }
}

type TokenSlot = Arc<AsyncMutex<Option<CachedToken>>>;

#[derive(Default)]
struct TokenCache {
    entries: Mutex<HashMap<CacheKey, TokenSlot>>,
}

static CACHE: LazyLock<TokenCache> = LazyLock::new(TokenCache::default);

/// The permissions to ask for: `access`'s, plus `workflows: write` for a write token when the installation grants it.
fn wanted(access: Access, installation: &Value) -> BTreeMap<String, String> {
    let level = match access {
        Access::RunnerAdministration => {
            return BTreeMap::from([("administration".into(), "write".into())]);
        }
        Access::Contents | Access::Read => "read",
        Access::Write => "write",
    };
    let resources: &[&str] = if access == Access::Contents {
        &["contents"]
    } else {
        &["contents", "pull_requests"]
    };
    let mut wanted: BTreeMap<String, String> = resources
        .iter()
        .copied()
        .map(|name| (name.to_owned(), level.to_owned()))
        .collect();
    if access == Access::Write && installation["permissions"]["workflows"] == "write" {
        wanted.insert("workflows".into(), "write".into());
    }
    wanted
}

/// The token of a mint answer, when it grants exactly the wanted permissions (and `metadata: read`) for at most an
/// hour from `now`.
pub(super) fn checked(
    reply: &Value,
    wanted: &BTreeMap<String, String>,
    now: DateTime<Utc>,
) -> Option<(String, DateTime<Utc>)> {
    let expires = DateTime::parse_from_rfc3339(reply["expires_at"].as_str()?)
        .ok()?
        .with_timezone(&Utc);
    let grants = reply["permissions"].as_object()?;
    let exact = wanted
        .iter()
        .all(|(name, level)| grants.get(name).and_then(Value::as_str) == Some(level))
        && grants.iter().all(|(name, level)| {
            wanted.contains_key(name) || (name == "metadata" && level == "read")
        });
    if !(1..=3600).contains(&(expires - now).num_seconds()) || !exact {
        return None;
    }
    let token = reply["token"].as_str().filter(|t| !t.is_empty())?;
    Some((token.to_owned(), expires))
}

/// A token for `repository` with `access`: the App's installation on it, then a mint scoped to the repository.
pub async fn repository_token(
    api: &str,
    repository: &Repository,
    access: Access,
) -> Result<Token, GitHubError> {
    let credentials = Credentials::stored().await?;
    let jwt = credentials.jwt()?;
    let (id, installation) = installation(api, repository, &jwt).await?;
    mint(api, repository, &jwt, id, wanted(access, &installation)).await
}

/// Access for the internal merge driver. The installation identifies the App that mints the token.
pub async fn merge_queue_token(
    api: &str,
    repository: &Repository,
) -> Result<(Token, String), GitHubError> {
    let credentials = Credentials::stored().await?;
    let jwt = credentials.jwt()?;
    let (id, installation) = installation(api, repository, &jwt).await?;
    if installation["suspended_at"].is_string() {
        return Err(GitHubError::NotInstalled);
    }
    let app_slug = installation["app_slug"]
        .as_str()
        .filter(|slug| {
            !slug.is_empty() && installation["app_id"].as_i64() == Some(credentials.app_id)
        })
        .ok_or(GitHubError::Unavailable)?;
    let permissions = [
        ("checks", "read"),
        ("contents", "write"),
        ("pull_requests", "write"),
        ("statuses", "read"),
    ]
    .map(|(name, level)| (name.to_owned(), level.to_owned()))
    .into();
    let token = mint(api, repository, &jwt, id, permissions).await?;
    Ok((token, app_slug.to_owned()))
}

/// Reuse or mint a repository-scoped token for an on-demand Gateway caller.
///
/// GitHub must confirm the current installation before a cached token can be returned.
///
/// # Errors
///
/// Returns an error if the App, installation or mint cannot supply a usable grant.
pub async fn cached_repository_token(
    api: &str,
    repository: &Repository,
    access: Access,
) -> Result<Token, GitHubError> {
    CACHE.token(api, repository, access).await
}

impl TokenCache {
    async fn token(
        &self,
        api: &str,
        repository: &Repository,
        access: Access,
    ) -> Result<Token, GitHubError> {
        let credentials = Credentials::stored().await?;
        let jwt = credentials.jwt()?;
        let (installation_id, installation) = installation(api, repository, &jwt).await?;
        if installation["suspended_at"].is_string() {
            return Err(GitHubError::NotInstalled);
        }
        let permissions = wanted(access, &installation);
        let granted = installation["permissions"]
            .as_object()
            .ok_or(GitHubError::Unavailable)?;
        if permissions.iter().any(|(name, level)| {
            let actual = granted.get(name).and_then(Value::as_str);
            !matches!(
                (actual, level.as_str()),
                (Some("write"), "read" | "write") | (Some("read"), "read")
            )
        }) {
            return Err(GitHubError::NotInstalled);
        }
        let key = CacheKey {
            api: api.trim_end_matches('/').to_owned(),
            app_id: credentials.app_id,
            installation_id,
            repository: format!("{}/{}", repository.owner, repository.name),
            permissions: permissions.clone(),
        };
        let slot = self.slot(key);
        let mut entry = slot.lock().await;
        if let Some(cached) = entry
            .as_ref()
            .filter(|cached| cached.usable(Instant::now(), Utc::now()))
        {
            return Ok(cached.token.clone());
        }
        *entry = None;
        let token = mint(api, repository, &jwt, installation_id, permissions).await?;
        *entry = Some(CachedToken::new(token.clone())?);
        Ok(token)
    }

    fn slot(&self, key: CacheKey) -> TokenSlot {
        let mut entries = self
            .entries
            .lock()
            .expect("GitHub token cache lock poisoned");
        let (now, utc) = (Instant::now(), Utc::now());
        // Keep in-flight slots so concurrent requests for the same grant share a mint.
        entries.retain(|_, slot| {
            Arc::strong_count(slot) > 1
                || slot
                    .try_lock()
                    .is_ok_and(|entry| entry.as_ref().is_some_and(|entry| entry.usable(now, utc)))
        });
        Arc::clone(entries.entry(key).or_default())
    }
}

/// The App's installation on `repository`: its ID and GitHub's answer.
pub(super) async fn installation(
    api: &str,
    repository: &Repository,
    jwt: &str,
) -> Result<(i64, Value), GitHubError> {
    let response = send(
        request(
            client::reqwest::Method::GET,
            api,
            &format!("{}/installation", repository.path()),
        )
        .token(jwt),
    )
    .await?;
    if response.status() == 404 {
        return Err(GitHubError::NotInstalled);
    }
    let installation = ok_json(&response)?;
    let id = installation["id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or(GitHubError::Unavailable)?;
    Ok((id, installation))
}

pub(super) async fn mint(
    api: &str,
    repository: &Repository,
    jwt: &str,
    id: i64,
    wanted: BTreeMap<String, String>,
) -> Result<Token, GitHubError> {
    let response = send(
        request(
            client::reqwest::Method::POST,
            api,
            &format!("/app/installations/{id}/access_tokens"),
        )
        .token(jwt)
        .json(json!({"repositories": [repository.name], "permissions": wanted})),
    )
    .await?;
    // The installation covers only some repositories, and not this one.
    if response.status() == 422 {
        return Err(GitHubError::NotInstalled);
    }
    let (token, expires_at) =
        checked(&ok_json(&response)?, &wanted, Utc::now()).ok_or(GitHubError::Unavailable)?;
    Ok(Token {
        token,
        expires_at,
        repository: format!("{}/{}", repository.owner, repository.name),
        permissions: wanted,
    })
}

/// The github.com repository of a Project that reads its source through the App.
pub fn project_repository(p: &db::projects::Project) -> Option<Repository> {
    (p.source_access == "github_app")
        .then_some(p.repository_identity.as_deref())
        .flatten()
        .filter(|i| i.starts_with("github.com/"))
        .and_then(|i| Repository::parse(i).ok())
}

/// The token a node needs for a Project's source: none for a Project the App does not cover (no github.com
/// repository, or no App), and none for a repository the App is not installed on that GitHub confirms is public
/// (Orbit's `InstanceGitHubReadTokens::mint`). A private repository the App does not cover is
/// `source.github_app_denied`, so the action fails with what to fix instead of a fetch that cannot authenticate.
pub async fn source_token(
    api: &str,
    p: &db::projects::Project,
    access: Access,
) -> Result<Option<Token>, crate::operations::JobError> {
    let Some(repository) = project_repository(p) else {
        return Ok(None);
    };
    let unavailable = |e: GitHubError| crate::operations::JobError::coded("github.unavailable", e);
    match repository_token(api, &repository, access).await {
        Ok(token) => Ok(Some(token)),
        Err(GitHubError::Missing) => Ok(None),
        Err(GitHubError::NotInstalled) => {
            if public(api, &repository).await.map_err(unavailable)? {
                return Ok(None);
            }
            let slug = db::github::app()
                .await
                .ok()
                .flatten()
                .map_or_else(String::new, |a| a.identity.slug);
            Err(crate::operations::JobError::coded(
                "source.github_app_denied",
                format_args!(
                    "the GitHub App {slug} cannot read {}/{}: install it for that account or add the repository to its installation",
                    repository.owner, repository.name
                ),
            ))
        }
        Err(e) => Err(unavailable(e)),
    }
}

/// Whether GitHub, asked without a token, says the repository is public. A private or missing one answers 404.
async fn public(api: &str, repository: &Repository) -> Result<bool, GitHubError> {
    let response = send(request(
        client::reqwest::Method::GET,
        api,
        &repository.path(),
    ))
    .await?;
    if response.status() == 404 {
        return Ok(false);
    }
    Ok(ok_json(&response)?["private"] == false)
}

#[cfg(test)]
#[path = "token_cache_tests.rs"]
pub mod cache_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(permissions: Value, expires: DateTime<Utc>) -> Value {
        json!({"token": "ghs_x", "expires_at": expires.to_rfc3339(), "permissions": permissions})
    }

    #[test]
    fn a_mint_answer_counts_only_with_exactly_the_wanted_grants_for_at_most_an_hour() {
        let now = Utc::now();
        let hour = now + chrono::TimeDelta::minutes(59);
        let read = wanted(Access::Read, &Value::Null);
        let ok = reply(
            json!({"contents": "read", "pull_requests": "read", "metadata": "read"}),
            hour,
        );
        assert_eq!(
            checked(&ok, &read, now).map(|t| t.0).as_deref(),
            Some("ghs_x")
        );
        // A wider grant, a missing grant, another grant, a write metadata grant, a long or past expiry: refused.
        for bad in [
            reply(json!({"contents": "write", "pull_requests": "read"}), hour),
            reply(json!({"contents": "read"}), hour),
            reply(
                json!({"contents": "read", "pull_requests": "read", "issues": "read"}),
                hour,
            ),
            reply(
                json!({"contents": "read", "pull_requests": "read", "metadata": "write"}),
                hour,
            ),
            reply(
                json!({"contents": "read", "pull_requests": "read"}),
                now + chrono::TimeDelta::hours(2),
            ),
            reply(
                json!({"contents": "read", "pull_requests": "read"}),
                now - chrono::TimeDelta::minutes(1),
            ),
        ] {
            assert!(checked(&bad, &read, now).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_write_token_adds_workflows_only_where_the_installation_grants_it() {
        let plain = wanted(
            Access::Write,
            &json!({"permissions": {"contents": "write"}}),
        );
        assert_eq!(
            plain,
            BTreeMap::from([
                ("contents".into(), "write".into()),
                ("pull_requests".into(), "write".into())
            ])
        );
        let with = wanted(
            Access::Write,
            &json!({"permissions": {"workflows": "write"}}),
        );
        assert_eq!(with["workflows"], "write");
        // A read token never asks for workflows.
        let read = wanted(
            Access::Read,
            &json!({"permissions": {"workflows": "write"}}),
        );
        assert!(!read.contains_key("workflows"));
    }

    #[test]
    fn a_token_never_shows_in_debug() {
        let t = Token {
            token: "ghs_secret".into(),
            expires_at: Utc::now(),
            repository: "a/b".into(),
            permissions: BTreeMap::new(),
        };
        assert!(!format!("{t:?}").contains("ghs_secret"));
    }
}
