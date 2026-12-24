//! Cache only public records. Node inventory, preferences and managed IDs are
//! applied anew on each request. Failed calls never expose URLs or response text.

use super::catalog::{Package, Registry, decode};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

const HOME_TTL: Duration = Duration::from_secs(6 * 3600);
const QUERY_TTL: Duration = Duration::from_secs(120);
const RETRY: Duration = Duration::from_secs(30);
const MAX_KEYS: usize = 128;

pub(super) trait Fetch: Send + Sync + 'static {
    fn fetch(
        &self,
        registry: Registry,
        query: &str,
    ) -> impl Future<Output = Result<Vec<u8>, ()>> + Send;
}

pub(super) struct Http(Option<reqwest::Client>);

impl Http {
    pub fn new() -> Self {
        Self(
            orbit_http::hardened_client(Duration::from_secs(3), Duration::from_secs(10))
                .user_agent("Orbit-Hub/1 (https://github.com/hardimpactdev/orbit)")
                .timeout(Duration::from_secs(20))
                .build()
                .ok(),
        )
    }
}

impl Fetch for Http {
    async fn fetch(&self, registry: Registry, query: &str) -> Result<Vec<u8>, ()> {
        let client = self.0.as_ref().ok_or(())?;
        let request = match registry {
            Registry::Formula => client.get("https://formulae.brew.sh/api/formula.json"),
            Registry::Cask => client.get("https://formulae.brew.sh/api/cask.json"),
            Registry::Npm => client
                .get("https://registry.npmjs.org/-/v1/search")
                .query(&[("text", query), ("size", "100")]),
            Registry::Mas => client.get("https://itunes.apple.com/search").query(&[
                ("term", query),
                ("entity", "macSoftware"),
                ("limit", "100"),
            ]),
            Registry::Cargo => client
                .get("https://crates.io/api/v1/crates")
                .query(&[("q", query), ("per_page", "100")]),
            Registry::Composer => client
                .get("https://packagist.org/search.json")
                .query(&[("q", query), ("per_page", "100")]),
        };
        let (seconds, max_bytes) = if registry.local() {
            (20, 96 << 20)
        } else {
            (5, 2 << 20)
        };
        let response = request
            .timeout(Duration::from_secs(seconds))
            .send()
            .await
            .map_err(|_| ())?;
        if !response.status().is_success() {
            return Err(());
        }
        orbit_http::read_bounded_bytes(response, max_bytes)
            .await
            .map_err(|_| ())
    }
}

#[derive(Clone, Default)]
pub(super) struct Lookup {
    pub packages: Arc<[Package]>,
    pub warning: Option<&'static str>,
}

#[derive(Default)]
struct Entry {
    previous: Lookup,
    expires: Option<Instant>,
    // Background refresh holds this lock while readers keep using the old snapshot.
    refresh: Arc<Mutex<()>>,
}

type Key = (Registry, String);

pub(super) struct Cache<F> {
    pub(super) fetch: Arc<F>,
    entries: Mutex<HashMap<Key, Arc<Mutex<Entry>>>>,
}

impl<F: Fetch> Cache<F> {
    pub fn new(fetch: F) -> Self {
        Self {
            fetch: Arc::new(fetch),
            entries: Mutex::default(),
        }
    }

    async fn entry(&self, registry: Registry, query: &str) -> Arc<Mutex<Entry>> {
        let key = (
            registry,
            if registry.local() {
                String::new()
            } else {
                query.to_owned()
            },
        );
        let mut entries = self.entries.lock().await;
        if entries.len() >= MAX_KEYS
            && !entries.contains_key(&key)
            && let Some(oldest) = entries
                .iter()
                .filter(|((source, _), _)| !source.local())
                .min_by_key(|(_, entry)| entry.try_lock().ok().and_then(|e| e.expires))
                .map(|(k, _)| k.clone())
        {
            entries.remove(&oldest);
        }
        entries.entry(key).or_default().clone()
    }

    pub async fn lookup(&self, registry: Registry, query: &str) -> Lookup {
        let slot = self.entry(registry, query).await;
        let mut entry = slot.lock().await;
        if entry.expires.is_some_and(|until| until > Instant::now()) {
            return entry.previous.clone();
        }
        if registry.local() && !entry.previous.packages.is_empty() {
            if let Ok(guard) = entry.refresh.clone().try_lock_owned() {
                let fetch = self.fetch.clone();
                let slot = slot.clone();
                tokio::spawn(async move {
                    let result = load(fetch.as_ref(), registry, "").await;
                    slot.lock().await.update(registry, result);
                    drop(guard);
                });
            }
            return Lookup {
                warning: Some("Using stale catalog while refreshing"),
                ..entry.previous.clone()
            };
        }
        // Holding this key alone coalesces cold misses, even across nodes.
        let result = load(
            self.fetch.as_ref(),
            registry,
            if registry.local() { "" } else { query },
        )
        .await;
        entry.update(registry, result);
        entry.previous.clone()
    }
}

async fn load(fetch: &impl Fetch, registry: Registry, query: &str) -> Result<Vec<Package>, ()> {
    let bytes = fetch.fetch(registry, query).await?;
    tokio::task::spawn_blocking(move || decode(registry, &bytes))
        .await
        .map_err(|_| ())?
}

impl Entry {
    fn update(&mut self, registry: Registry, result: Result<Vec<Package>, ()>) {
        let ttl = match result {
            Ok(packages) => {
                self.previous = Lookup {
                    packages: packages.into(),
                    warning: None,
                };
                if registry.local() {
                    HOME_TTL
                } else {
                    QUERY_TTL
                }
            }
            Err(()) => {
                self.previous = if registry.local() && !self.previous.packages.is_empty() {
                    Lookup {
                        warning: Some("Refresh failed, using stale catalog"),
                        ..self.previous.clone()
                    }
                } else {
                    Lookup {
                        warning: Some("Registry unavailable"),
                        ..Lookup::default()
                    }
                };
                RETRY
            }
        };
        self.expires = Some(Instant::now() + ttl);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Once(AtomicUsize);
    impl Fetch for Once {
        async fn fetch(&self, _: Registry, _: &str) -> Result<Vec<u8>, ()> {
            if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
                Ok(br#"[{"name":"ripgrep"}]"#.to_vec())
            } else {
                Err(())
            }
        }
    }

    #[tokio::test]
    async fn stale_reads_coalesce_refresh_and_keep_the_previous_index_on_failure() {
        let cache = Cache::new(Once(AtomicUsize::new(0)));
        let registry = Registry::Formula;
        cache.lookup(registry, "rg").await;
        let slot = cache.entry(registry, "").await;
        slot.lock().await.expires = Some(Instant::now());
        let stale = cache.lookup(registry, "other").await;
        assert_eq!(stale.packages[0].package, "ripgrep");
        assert!(stale.warning.unwrap().contains("stale"));
        let refresh = slot.lock().await.refresh.clone();
        let _done = refresh.lock().await;
        let retained = cache.lookup(registry, "rg").await;
        assert_eq!(retained.packages[0].package, "ripgrep");
        assert!(retained.warning.unwrap().contains("failed"));
        assert_eq!(cache.fetch.0.load(Ordering::Relaxed), 2);
    }
}
