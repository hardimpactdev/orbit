//! Repository installations and scoped tokens used by the Gateway's deployment source reads.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

use chrono::Utc;
use tokio::{sync::Mutex as AsyncMutex, time::Instant};

use super::{
    Credentials, Repository, Result,
    repository::repository_installation,
    token::{CACHE_TTL, CachedToken, mint},
};

/// Each source read requests only the permission it uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Permission {
    Contents,
    Checks,
}

impl Permission {
    fn grant(self) -> BTreeMap<String, String> {
        let name = match self {
            Self::Contents => "contents",
            Self::Checks => "checks",
        };
        BTreeMap::from([(name.to_owned(), "read".to_owned())])
    }
}

struct Installation {
    app_id: i64,
    id: i64,
    valid_until: Instant,
    tokens: HashMap<Permission, CachedToken>,
}

type Slot = Arc<AsyncMutex<Option<Installation>>>;

/// Clones of the Gateway state share one cache. The slot serializes upstream requests for a repository.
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
        let slot = self.slot(repository);
        let mut entry = slot.lock().await;
        let credentials = Credentials::stored().await?;
        let installation = match entry.as_mut() {
            Some(installation)
                if installation.app_id == credentials.app_id
                    && Instant::now() < installation.valid_until =>
            {
                installation
            }
            _ => {
                *entry = None;
                let id = repository_installation(api, &credentials, repository).await?;
                entry.insert(Installation {
                    app_id: credentials.app_id,
                    id,
                    valid_until: Instant::now() + CACHE_TTL,
                    tokens: HashMap::new(),
                })
            }
        };
        if let Some(token) = installation
            .tokens
            .get(&permission)
            .filter(|token| token.usable(Instant::now(), Utc::now()))
        {
            return Ok(token.secret().to_owned());
        }
        let jwt = credentials.jwt()?;
        let token = mint(api, repository, &jwt, installation.id, permission.grant())
            .await
            .and_then(CachedToken::new);
        match token {
            Ok(token) => {
                let secret = token.secret().to_owned();
                installation.tokens.insert(permission, token);
                Ok(secret)
            }
            Err(error) => {
                *entry = None;
                Err(error)
            }
        }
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

    fn slot(&self, repository: &Repository) -> Slot {
        let mut entries = self.0.lock().expect("GitHub read cache lock poisoned");
        let now = Instant::now();
        entries.retain(|_, slot| {
            Arc::strong_count(slot) > 1
                || slot
                    .try_lock()
                    .is_ok_and(|entry| entry.as_ref().is_some_and(|entry| now < entry.valid_until))
        });
        Arc::clone(entries.entry(key(repository)).or_default())
    }
}

fn key(repository: &Repository) -> String {
    format!(
        "{}/{}",
        repository.owner.to_ascii_lowercase(),
        repository.name.to_ascii_lowercase()
    )
}

pub async fn resolve() -> Result<laravel::container::Inject<ReadCache>> {
    laravel::container::resolve::<ReadCache>()
        .await
        .map_err(|error| {
            tracing::error!(%error, "resolve GitHub read cache");
            super::GitHubError::Unavailable
        })
}
