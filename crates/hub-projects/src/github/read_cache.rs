//! Repository installations and scoped tokens used by the Hub's deployment source reads.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex},
};

use chrono::Utc;
use tokio::{sync::Mutex as AsyncMutex, time::Instant};

use super::{
    Credentials, GitHubError, Repository, Result, TokenError,
    actions::{Denial, ReadError},
    repository::installation_with_slug,
    token::{CACHE_TTL, CachedToken, Token, mint},
};

/// Each source read requests only the permission it uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Permission {
    Contents,
    Checks,
    /// Release selection reads both repository history and check runs.
    ReleaseRead,
    /// GitHub Actions runs and jobs, for the Hub's Actions observation.
    Actions,
    /// Runs one attributed failed job again. Only [`super::actions::failures::rerun`] asks for it.
    ActionsRerun,
    /// Pull request summaries with their checks and their place in the merge queue. The check rollup hangs under a commit,
    /// and in a private repository GitHub resolves a commit only with `contents: read`; `checks` and `statuses` then cover
    /// its entries.
    PullRequests,
    /// [`Self::PullRequests`] with `actions: read`, which the workflow name of each check run needs.
    PullRequestDetail,
    /// [`Self::PullRequests`] without the checks, where the installation does not grant them.
    PullRequestsQueued,
    /// [`Self::PullRequests`] without the merge queue, where the installation does not grant it.
    PullRequestsUnqueued,
    /// A pull request and its changed files. Also the summaries with neither checks nor merge queue.
    PullRequestsMinimal,
    /// A pull request with its commits or file contents: activity, one commit's diff and file expansion.
    PullRequestContents,
    /// Tasks merge driver: checks and statuses read, contents and pull requests write.
    MergeQueue,
}

impl Permission {
    /// Whether the token may read merge queues.
    pub(super) fn reads_merge_queue(self) -> bool {
        self.grant().contains_key("merge_queues")
    }

    pub(super) fn grant(self) -> BTreeMap<String, String> {
        match self {
            Self::Contents => BTreeMap::from([("contents".to_owned(), "read".to_owned())]),
            Self::Checks => BTreeMap::from([("checks".to_owned(), "read".to_owned())]),
            Self::ReleaseRead => ["contents", "checks"]
                .map(|name| (name.to_owned(), "read".to_owned()))
                .into(),
            Self::Actions => BTreeMap::from([("actions".to_owned(), "read".to_owned())]),
            Self::ActionsRerun => BTreeMap::from([("actions".to_owned(), "write".to_owned())]),
            Self::PullRequests => {
                let mut grant = Self::PullRequestsUnqueued.grant();
                grant.insert("merge_queues".to_owned(), "read".to_owned());
                grant
            }
            Self::PullRequestsQueued => ["pull_requests", "merge_queues"]
                .map(|name| (name.to_owned(), "read".to_owned()))
                .into(),
            Self::PullRequestsUnqueued => ["pull_requests", "contents", "checks", "statuses"]
                .map(|name| (name.to_owned(), "read".to_owned()))
                .into(),
            Self::PullRequestDetail => {
                let mut grant = Self::PullRequests.grant();
                grant.insert("actions".to_owned(), "read".to_owned());
                grant
            }
            Self::PullRequestsMinimal => {
                BTreeMap::from([("pull_requests".to_owned(), "read".to_owned())])
            }
            Self::PullRequestContents => BTreeMap::from([
                ("pull_requests".to_owned(), "read".to_owned()),
                ("contents".to_owned(), "read".to_owned()),
            ]),
            Self::MergeQueue => [
                ("checks", "read"),
                ("contents", "write"),
                ("pull_requests", "write"),
                ("statuses", "read"),
            ]
            .map(|(name, level)| (name.to_owned(), level.to_owned()))
            .into(),
        }
    }
}

/// Whether a token was minted for this request or reused from an earlier one, which GitHub may have revoked since.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenOrigin {
    Cached,
    Minted,
}

/// A scoped token with the installation it belongs to.
struct EntryToken {
    secret: String,
    origin: TokenOrigin,
    installation_id: i64,
    app_slug: Option<String>,
}

struct Installation {
    app_id: i64,
    id: i64,
    /// The App's slug, when GitHub named it with the installation; `source_token` entries have none.
    app_slug: Option<String>,
    valid_until: Instant,
    tokens: HashMap<Permission, CachedToken>,
    // A 422 rules out only this grant, and only until the next installation lookup.
    refused: HashSet<Permission>,
}

impl Installation {
    fn new(app_id: i64, id: i64, app_slug: Option<String>) -> Self {
        Self {
            app_id,
            id,
            app_slug,
            valid_until: Instant::now() + CACHE_TTL,
            tokens: HashMap::new(),
            refused: HashSet::new(),
        }
    }

    fn valid(&self, app_id: i64) -> bool {
        self.app_id == app_id && Instant::now() < self.valid_until
    }

    async fn token<E: From<GitHubError>, F: Future<Output = std::result::Result<Token, E>>>(
        &mut self,
        permission: Permission,
        mint: impl FnOnce(BTreeMap<String, String>) -> F,
    ) -> std::result::Result<(String, TokenOrigin), E> {
        if self.refused.contains(&permission) {
            return Err(GitHubError::NotInstalled.into());
        }
        let (token, origin) = match self.tokens.get(&permission) {
            Some(token) if token.usable(Instant::now(), Utc::now()) => (token, TokenOrigin::Cached),
            _ => {
                let token = CachedToken::new(mint(permission.grant()).await?)?;
                let token = self.tokens.entry(permission).insert_entry(token).into_mut();
                (&*token, TokenOrigin::Minted)
            }
        };
        orbit_github_api::GitHubApi::resolve_current()
            .await
            .bind_token_installation(token.secret(), self.id);
        Ok((token.secret().to_owned(), origin))
    }
}

type Slot = Arc<AsyncMutex<Option<Installation>>>;

/// Clones of the Hub state share one cache. The slot serializes upstream requests for a repository.
#[derive(Clone, Default)]
pub struct ReadCache(Arc<Mutex<HashMap<String, Slot>>>);

impl ReadCache {
    /// Gets a scoped token and resolves the installation only when its cached entry has expired.
    pub async fn token(
        &self,
        api: &str,
        repository: &Repository,
        permission: Permission,
    ) -> Result<String> {
        Ok(self
            .token_with_installation(api, repository, permission)
            .await?
            .0)
    }

    /// Gets a scoped token together with its resolved GitHub installation ID. A rate limit keeps its retry time.
    pub async fn token_with_installation(
        &self,
        api: &str,
        repository: &Repository,
        permission: Permission,
    ) -> std::result::Result<(String, i64), TokenError> {
        self.entry_token(api, repository, permission)
            .await
            .map(|token| (token.secret, token.installation_id))
    }

    /// Gets a scoped token and whether it was minted just now, for a caller that replaces a cached token GitHub rejects.
    pub async fn token_with_origin(
        &self,
        api: &str,
        repository: &Repository,
        permission: Permission,
    ) -> std::result::Result<(String, TokenOrigin), TokenError> {
        self.entry_token(api, repository, permission)
            .await
            .map(|token| (token.secret, token.origin))
    }

    /// Tasks merge driver's token with the App's slug. Both are reused while the installation's entry lasts, so
    /// a reconciliation pass mints at most once per repository instead of once per pull request.
    pub async fn merge_queue_token(
        &self,
        api: &str,
        repository: &Repository,
    ) -> Result<(String, String)> {
        let token = self
            .entry_token(api, repository, Permission::MergeQueue)
            .await?;
        Ok((
            token.secret,
            token.app_slug.ok_or(GitHubError::Unavailable)?,
        ))
    }

    /// Resolves the repository for Actions reads that mint by repository ID.
    pub(super) async fn installation_id(&self, api: &str, repository: &Repository) -> Result<i64> {
        let slot = self.slot(key(repository));
        let mut entry = slot.lock().await;
        let (installation, _) = Self::installation(&mut entry, api, repository).await?;
        Ok(installation.id)
    }

    async fn installation<'a>(
        entry: &'a mut Option<Installation>,
        api: &str,
        repository: &Repository,
    ) -> std::result::Result<(&'a mut Installation, Credentials), TokenError> {
        let credentials = Credentials::stored().await.inspect_err(|error| {
            if matches!(error, GitHubError::Missing | GitHubError::Key) {
                *entry = None;
            }
        })?;
        entry.take_if(|installation| !installation.valid(credentials.app_id));
        let installation = match entry {
            Some(installation) => installation,
            None => {
                let (id, slug) = installation_with_slug(api, &credentials, repository).await?;
                entry.insert(Installation::new(credentials.app_id, id, slug))
            }
        };
        Ok((installation, credentials))
    }

    async fn entry_token(
        &self,
        api: &str,
        repository: &Repository,
        permission: Permission,
    ) -> std::result::Result<EntryToken, TokenError> {
        let slot = self.slot(key(repository));
        let mut entry = slot.lock().await;
        let (installation, credentials) = Self::installation(&mut entry, api, repository).await?;
        let id = installation.id;
        let result = installation
            .token(permission, |grant| async move {
                let jwt = credentials.jwt().await?;
                mint(api, repository, &jwt, id, grant).await
            })
            .await;
        match result {
            Ok((secret, origin)) => Ok(EntryToken {
                secret,
                origin,
                installation_id: id,
                app_slug: installation.app_slug.clone(),
            }),
            Err(error) => {
                match error {
                    TokenError::Failed(GitHubError::NotInstalled) => {
                        if installation.refused.insert(permission) {
                            tracing::warn!(
                                owner = %repository.owner,
                                repo = %repository.name,
                                refused = ?permission,
                                "GitHub refused a grant; the App's installation may lack a permission"
                            );
                        }
                    }
                    TokenError::Refused
                    | TokenError::Failed(GitHubError::Missing | GitHubError::Key) => *entry = None,
                    _ => {}
                }
                Err(error)
            }
        }
    }

    /// Gets a token for one repository of a known installation, both by ID, so a rename changes nothing. `mint` asks
    /// GitHub for a token with the grant it is handed; the cache only reuses what it minted, per App, installation,
    /// repository ID and permission, and serializes mints for the same repository.
    pub(super) async fn source_token<F>(
        &self,
        app_id: i64,
        installation_id: i64,
        repository_id: i64,
        permission: Permission,
        mint: impl FnOnce(BTreeMap<String, String>) -> F,
    ) -> std::result::Result<String, ReadError>
    where
        F: Future<Output = std::result::Result<Token, ReadError>>,
    {
        let slot = self.slot(source_key(installation_id, repository_id));
        let mut entry = slot.lock().await;
        let installation = match entry.as_mut() {
            Some(installation) if installation.valid(app_id) => installation,
            _ => entry.insert(Installation::new(app_id, installation_id, None)),
        };
        let result = installation.token(permission, mint).await;
        match result {
            Err(ReadError::NotAuthorized(Denial::NotGranted)) => {
                installation.refused.insert(permission);
            }
            Err(ReadError::NotAuthorized(_)) => *entry = None,
            _ => {}
        }
        result.map(|(token, _)| token)
    }

    /// Drops the tokens of one repository of an installation, by ID, after GitHub refused one.
    pub(super) fn forget_source(&self, installation_id: i64, repository_id: i64) {
        self.0
            .lock()
            .expect("GitHub read cache lock poisoned")
            .remove(&source_key(installation_id, repository_id));
    }

    /// A rejected credential should force the next read to resolve the current installation.
    pub fn forget(&self, repository: &Repository) {
        self.0
            .lock()
            .expect("GitHub read cache lock poisoned")
            .remove(&key(repository));
    }

    /// Drops cached access after a registration or installation change.
    pub fn clear(&self) {
        self.0
            .lock()
            .expect("GitHub read cache lock poisoned")
            .clear();
    }

    fn slot(&self, key: String) -> Slot {
        let mut entries = self.0.lock().expect("GitHub read cache lock poisoned");
        let now = Instant::now();
        entries.retain(|_, slot| {
            Arc::strong_count(slot) > 1
                || slot
                    .try_lock()
                    .is_ok_and(|entry| entry.as_ref().is_some_and(|entry| now < entry.valid_until))
        });
        Arc::clone(entries.entry(key).or_default())
    }
}

fn key(repository: &Repository) -> String {
    format!(
        "{}/{}",
        repository.owner.to_ascii_lowercase(),
        repository.name.to_ascii_lowercase()
    )
}

/// A repository name never holds `#`, so a source's key never meets a name's.
fn source_key(installation_id: i64, repository_id: i64) -> String {
    format!("#{installation_id}/{repository_id}")
}

pub async fn resolve() -> Result<laravel::container::Inject<ReadCache>> {
    laravel::container::resolve::<ReadCache>()
        .await
        .map_err(|error| {
            tracing::error!(%error, "resolve GitHub read cache");
            super::GitHubError::Unavailable
        })
}
