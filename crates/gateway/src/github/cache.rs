//! In-memory cache for GitHub App repository installations and scoped read tokens.
//!
//! Ported from Orbit's `GitHubTokenCache` and `CachedGitHubApi`: remembers a repository's installation ID for an hour
//! ([`INSTALLATION_TTL`]) and its scoped read tokens (`contents`, `checks`) for fifty minutes ([`TOKEN_TTL`]), so
//! minute-by-minute checks and multi-candidate walks do not ask GitHub for them each time. An entry of another App is
//! a miss. Any failed mint or failed read with a cached token drops the repository's entries via [`TokenCache::forget`]
//! so the next read asks GitHub again. Tokens live only in process memory and never appear in logs, errors, or `Debug`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::repository::{Repository, repository_installation, repository_read_token};
use super::{Credentials, Result};

/// How long a repository's GitHub App installation ID stays cached (Orbit's `GitHubTokenCache::InstallationSeconds`).
pub const INSTALLATION_TTL: Duration = Duration::from_secs(3600);

/// How long a repository read token stays cached (Orbit's `GitHubTokenCache::TokenSeconds`; GitHub tokens live 3600 s).
pub const TOKEN_TTL: Duration = Duration::from_secs(3000);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RepoKey {
    api: String,
    owner: String,
    name: String,
}

impl RepoKey {
    fn new(api: &str, repository: &Repository) -> Self {
        Self {
            api: api.trim_end_matches('/').to_owned(),
            owner: repository.owner.to_ascii_lowercase(),
            name: repository.name.to_ascii_lowercase(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct InstallationEntry {
    app_id: i64,
    installation_id: i64,
    expires_at: Instant,
}

struct TokenEntry {
    app_id: i64,
    installation_id: i64,
    token: String,
    expires_at: Instant,
}

impl std::fmt::Debug for TokenEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenEntry")
            .field("app_id", &self.app_id)
            .field("installation_id", &self.installation_id)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct State {
    installations: HashMap<RepoKey, InstallationEntry>,
    tokens: HashMap<(RepoKey, String), TokenEntry>,
}

/// Identifies one repository read-token slot in [`TokenCache`].
#[derive(Debug, Clone, Copy)]
pub struct TokenScope<'a> {
    pub api: &'a str,
    pub app_id: i64,
    pub installation_id: i64,
    pub repository: &'a Repository,
    pub permission: &'a str,
}

/// Shared, thread-safe cache of repository installation IDs and scoped read tokens.
#[derive(Clone, Default)]
pub struct TokenCache {
    inner: Arc<Mutex<State>>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<TokenCache>();
};

impl std::fmt::Debug for TokenCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.inner.lock().expect("token cache lock poisoned");
        f.debug_struct("TokenCache")
            .field("installations", &state.installations.len())
            .field("tokens", &state.tokens.len())
            .finish()
    }
}

impl TokenCache {
    /// Creates an empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the cached installation ID for `repository` under `app_id` if still valid at `now`.
    #[must_use]
    pub fn get_installation_at(
        &self,
        api: &str,
        app_id: i64,
        repository: &Repository,
        now: Instant,
    ) -> Option<i64> {
        let key = RepoKey::new(api, repository);
        let state = self.inner.lock().expect("token cache lock poisoned");
        state
            .installations
            .get(&key)
            .filter(|entry| entry.app_id == app_id && now < entry.expires_at)
            .map(|entry| entry.installation_id)
    }

    /// Stores `installation_id` for `repository` under `app_id` for [`INSTALLATION_TTL`] from `now`.
    pub fn put_installation_at(
        &self,
        api: &str,
        app_id: i64,
        repository: &Repository,
        installation_id: i64,
        now: Instant,
    ) {
        let key = RepoKey::new(api, repository);
        let mut state = self.inner.lock().expect("token cache lock poisoned");
        state.installations.insert(
            key,
            InstallationEntry {
                app_id,
                installation_id,
                expires_at: now + INSTALLATION_TTL,
            },
        );
    }

    /// Returns the cached read token for `scope` if it matches `app_id` and `installation_id` and is still valid at
    /// `now`.
    #[must_use]
    pub fn get_token_at(&self, scope: TokenScope<'_>, now: Instant) -> Option<String> {
        let key = (
            RepoKey::new(scope.api, scope.repository),
            scope.permission.to_owned(),
        );
        let state = self.inner.lock().expect("token cache lock poisoned");
        state
            .tokens
            .get(&key)
            .filter(|entry| {
                entry.app_id == scope.app_id
                    && entry.installation_id == scope.installation_id
                    && now < entry.expires_at
            })
            .map(|entry| entry.token.clone())
    }

    /// Stores `token` for `scope` for [`TOKEN_TTL`] from `now`.
    pub fn put_token_at(&self, scope: TokenScope<'_>, token: String, now: Instant) {
        let key = (
            RepoKey::new(scope.api, scope.repository),
            scope.permission.to_owned(),
        );
        let mut state = self.inner.lock().expect("token cache lock poisoned");
        state.tokens.insert(
            key,
            TokenEntry {
                app_id: scope.app_id,
                installation_id: scope.installation_id,
                token,
                expires_at: now + TOKEN_TTL,
            },
        );
    }

    /// Drops the cached installation ID and every cached read token for `repository` on `api`.
    pub fn forget(&self, api: &str, repository: &Repository) {
        let key = RepoKey::new(api, repository);
        let mut state = self.inner.lock().expect("token cache lock poisoned");
        state.installations.remove(&key);
        state.tokens.retain(|(repo, _), _| repo != &key);
    }

    /// Drops every cached installation ID and token across all repositories.
    pub fn clear(&self) {
        let mut state = self.inner.lock().expect("token cache lock poisoned");
        state.installations.clear();
        state.tokens.clear();
    }

    /// Resolves `repository`'s installation ID, reusing a cached entry for [`INSTALLATION_TTL`].
    ///
    /// # Errors
    ///
    /// Returns any error from [`repository_installation`] and drops stale entries for `repository` on failure.
    pub async fn installation(
        &self,
        api: &str,
        credentials: &Credentials,
        repository: &Repository,
    ) -> Result<i64> {
        if let Some(id) =
            self.get_installation_at(api, credentials.app_id, repository, Instant::now())
        {
            return Ok(id);
        }
        match repository_installation(api, credentials, repository).await {
            Ok(id) => {
                self.put_installation_at(api, credentials.app_id, repository, id, Instant::now());
                Ok(id)
            }
            Err(err) => {
                self.forget(api, repository);
                Err(err)
            }
        }
    }

    /// Resolves a read token with `permission` on `repository`, reusing cached installation IDs ([`INSTALLATION_TTL`])
    /// and tokens ([`TOKEN_TTL`]). Drops the repository's cached entries if minting fails.
    ///
    /// # Errors
    ///
    /// Returns any error from [`Self::installation`] or [`repository_read_token`].
    pub async fn read_token(
        &self,
        api: &str,
        credentials: &Credentials,
        repository: &Repository,
        permission: &str,
    ) -> Result<String> {
        let installation_id = self.installation(api, credentials, repository).await?;
        let scope = TokenScope {
            api,
            app_id: credentials.app_id,
            installation_id,
            repository,
            permission,
        };
        if let Some(token) = self.get_token_at(scope, Instant::now()) {
            return Ok(token);
        }
        match repository_read_token(api, credentials, installation_id, repository, &[permission])
            .await
        {
            Ok(token) => {
                self.put_token_at(scope, token.clone(), Instant::now());
                Ok(token)
            }
            Err(err) => {
                self.forget(api, repository);
                Err(err)
            }
        }
    }
}

/// The current Gateway application's token cache, when running inside an `Application` with `AppState`.
pub async fn current() -> Option<TokenCache> {
    laravel::container::resolve::<crate::AppState>()
        .await
        .ok()
        .map(|state| state.github_tokens.clone())
}

/// Resolves a read token for `permission` on `repository` through the current application's [`TokenCache`].
///
/// # Errors
///
/// Returns any error from installation lookup or token minting.
pub async fn cached_read_token(
    api: &str,
    credentials: &Credentials,
    repository: &Repository,
    permission: &str,
) -> Result<String> {
    if let Some(cache) = current().await {
        return cache
            .read_token(api, credentials, repository, permission)
            .await;
    }
    let installation = repository_installation(api, credentials, repository).await?;
    repository_read_token(api, credentials, installation, repository, &[permission]).await
}

/// Drops cached installation and token entries for `repository` in the current application's cache.
pub async fn forget_current(api: &str, repository: &Repository) {
    if let Some(cache) = current().await {
        cache.forget(api, repository);
    }
}

/// Drops all cached installation and token entries in the current application's cache.
pub async fn clear_current() {
    if let Some(cache) = current().await {
        cache.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const API: &str = "https://api.github.test";

    fn repo(path: &str) -> Repository {
        Repository::parse(path).expect("valid test repository")
    }

    #[test]
    fn installation_and_token_entries_expire_and_miss_for_another_app() {
        let cache = TokenCache::new();
        let shop = repo("Acme/Shop");
        let lower = repo("acme/shop");
        let other = repo("acme/other");
        let start = Instant::now();

        cache.put_installation_at(API, 77, &shop, 8, start);
        // Case-insensitive lookup and trailing-slash normalization hit within INSTALLATION_TTL.
        assert_eq!(
            cache.get_installation_at(
                "https://api.github.test/",
                77,
                &lower,
                start + Duration::from_secs(3599)
            ),
            Some(8)
        );
        // Another App is a miss.
        assert_eq!(cache.get_installation_at(API, 78, &lower, start), None);
        // Expired at 3600 s.
        assert_eq!(
            cache.get_installation_at(API, 77, &lower, start + INSTALLATION_TTL),
            None
        );

        let shop_contents = TokenScope {
            api: API,
            app_id: 77,
            installation_id: 8,
            repository: &shop,
            permission: "contents",
        };
        let shop_checks = TokenScope {
            permission: "checks",
            ..shop_contents
        };
        let lower_contents = TokenScope {
            repository: &lower,
            ..shop_contents
        };
        let other_contents = TokenScope {
            installation_id: 9,
            repository: &other,
            ..shop_contents
        };

        cache.put_token_at(shop_contents, "ghs_contents".into(), start);
        cache.put_token_at(shop_checks, "ghs_checks".into(), start);
        cache.put_token_at(other_contents, "ghs_other".into(), start);

        assert_eq!(
            cache.get_token_at(lower_contents, start + Duration::from_secs(2999)),
            Some("ghs_contents".into())
        );
        // Expired at 3000 s.
        assert_eq!(cache.get_token_at(lower_contents, start + TOKEN_TTL), None);
        // Mismatched App or installation is a miss.
        assert_eq!(
            cache.get_token_at(
                TokenScope {
                    app_id: 78,
                    ..lower_contents
                },
                start
            ),
            None
        );
        assert_eq!(
            cache.get_token_at(
                TokenScope {
                    installation_id: 9,
                    ..lower_contents
                },
                start
            ),
            None
        );

        // forget drops the installation and every permission token for that repository only.
        cache.forget(API, &lower);
        assert_eq!(cache.get_installation_at(API, 77, &shop, start), None);
        assert_eq!(cache.get_token_at(shop_contents, start), None);
        assert_eq!(cache.get_token_at(shop_checks, start), None);
        assert_eq!(
            cache.get_token_at(other_contents, start),
            Some("ghs_other".into())
        );

        cache.clear();
        assert_eq!(cache.get_token_at(other_contents, start), None);
    }

    #[test]
    fn token_cache_never_shows_tokens_in_debug() {
        let cache = TokenCache::new();
        let shop = repo("acme/shop");
        cache.put_token_at(
            TokenScope {
                api: API,
                app_id: 77,
                installation_id: 8,
                repository: &shop,
                permission: "contents",
            },
            "ghs_super_secret".into(),
            Instant::now(),
        );
        let shown = format!("{cache:?}");
        assert!(!shown.contains("ghs_super_secret"), "{shown}");
    }
}
