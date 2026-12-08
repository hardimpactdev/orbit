//! Installation tokens for one repository and the permissions one use needs: `github:token`'s read token, the token a
//! node fetches a Project's source with, and the write token a dev Instance pushes and opens pull requests with. The
//! refresher keeps a fresh write token in every running dev Instance, as Orbit's `orbit-github-token` timer does.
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
const CACHE_TTL: Duration = Duration::from_secs(45 * 60);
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

struct CachedToken {
    token: Token,
    valid_until: Instant,
}

impl CachedToken {
    fn usable(&self, now: Instant, utc: DateTime<Utc>) -> bool {
        now < self.valid_until && self.token.expires_at - utc > EXPIRY_MARGIN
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
        Access::Read => "read",
        Access::Write => "write",
    };
    let mut wanted: BTreeMap<String, String> = ["contents", "pull_requests"]
        .into_iter()
        .map(|name| (name.to_owned(), level.to_owned()))
        .collect();
    if access == Access::Write && installation["permissions"]["workflows"] == "write" {
        wanted.insert("workflows".into(), "write".into());
    }
    wanted
}

/// The token of a mint answer, when it grants exactly the wanted permissions (and `metadata: read`) for at most an
/// hour from `now`.
fn checked(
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

/// Reuse or mint a repository-scoped token for an on-demand Gateway caller.
///
/// GitHub must confirm the current installation before a cached token can be returned.
///
/// # Errors
///
/// Returns an error if the App, installation or mint cannot supply a usable grant.
pub(crate) async fn cached_repository_token(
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
        let remaining = (token.expires_at - Utc::now() - EXPIRY_MARGIN)
            .to_std()
            .ok()
            .filter(|remaining| !remaining.is_zero())
            .ok_or(GitHubError::Unavailable)?;
        *entry = Some(CachedToken {
            valid_until: Instant::now() + CACHE_TTL.min(remaining),
            token: token.clone(),
        });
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

async fn installation(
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

async fn mint(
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
) -> Result<Option<Token>, String> {
    let Some(repository) = project_repository(p) else {
        return Ok(None);
    };
    let unavailable = |e: GitHubError| format!("github.unavailable: {e}");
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
            Err(format!(
                "source.github_app_denied: the GitHub App {slug} cannot read {}/{}: install it for that account or add the repository to its installation",
                repository.owner, repository.name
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

/// How often the refresher looks, and how much life a token in an Instance must still have to stay.
const REFRESH_EVERY: std::time::Duration = std::time::Duration::from_secs(300);
const KEEP_ABOVE_MINUTES: i64 = 25;

/// The expiry of the token each Instance holds, as far as this Gateway sent it.
pub type Held = std::collections::HashMap<i64, DateTime<Utc>>;

/// Keeps a fresh write token in every running dev Instance of a Project the App covers, as Orbit's refresher timer
/// does in its containers: a token lives an hour and is replaced once it has less than 25 minutes left, so about every
/// 40 minutes. An Instance that is asleep or on an offline node gets its token at a later look.
pub async fn refresh(state: crate::AppState) {
    let mut held = Held::new();
    loop {
        refresh_once(&state, &mut held, Utc::now()).await;
        tokio::time::sleep(REFRESH_EVERY).await;
    }
}

/// One look: answers how many Instances got a new token.
pub async fn refresh_once(state: &crate::AppState, held: &mut Held, now: DateTime<Utc>) -> usize {
    match db::github::app().await {
        Ok(Some(_)) => {}
        Ok(None) => return 0,
        Err(err) => {
            tracing::warn!(%err, "github token refresh: read the App");
            return 0;
        }
    }
    let holders = match db::github::token_holders().await {
        Ok(h) => h,
        Err(err) => {
            tracing::warn!(%err, "github token refresh: list the Instances");
            return 0;
        }
    };
    held.retain(|id, _| holders.iter().any(|h| h.instance_id == *id));
    let mut sent = 0;
    for h in holders {
        if held
            .get(&h.instance_id)
            .is_some_and(|e| (*e - now).num_minutes() > KEEP_ABOVE_MINUTES)
        {
            continue;
        }
        let Ok(repository) = Repository::parse(&h.repository) else {
            continue;
        };
        let token = match repository_token(&state.github_api, &repository, Access::Write).await {
            Ok(t) => t,
            Err(GitHubError::NotInstalled | GitHubError::Missing) => continue,
            Err(err) => {
                tracing::warn!(instance = h.instance_id, %err, "github token refresh");
                continue;
            }
        };
        let params = json!({"instance_id": h.instance_id, "github_token": token.token});
        match crate::operations::send_action(
            state,
            &h.node,
            orbit_proto::action::INSTANCE_GITHUB_TOKEN,
            params,
        )
        .await
        {
            Ok(_) => {
                held.insert(h.instance_id, token.expires_at);
                sent += 1;
            }
            Err(err) => {
                tracing::debug!(instance = h.instance_id, %err, "github token refresh: not delivered");
            }
        }
    }
    sent
}

#[cfg(test)]
#[path = "token_cache_tests.rs"]
pub(crate) mod cache_tests;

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
