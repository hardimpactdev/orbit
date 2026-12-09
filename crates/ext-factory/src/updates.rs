//! Read stable releases from the public package registries without forwarding GitHub credentials.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use futures::{StreamExt, TryStreamExt, stream};
use orbit_extension::{HostResult, Refusal};
use orbit_proto::{
    dependencies::{Ecosystem, Package},
    version::{Version, normalize_semver},
};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};

const CONCURRENCY: usize = 8;
const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(super) struct Registries {
    npm: String,
    composer: String,
    cargo: String,
}

impl Registries {
    pub(super) fn from_env(env: &laravel::config::Env) -> Self {
        Self {
            npm: env
                .get("ORBIT_FACTORY_NPM_REGISTRY")
                .unwrap_or_else(|| "https://registry.npmjs.org".to_owned()),
            composer: env
                .get("ORBIT_FACTORY_COMPOSER_REGISTRY")
                .unwrap_or_else(|| "https://repo.packagist.org".to_owned()),
            cargo: env
                .get("ORBIT_FACTORY_CARGO_INDEX")
                .unwrap_or_else(|| "https://index.crates.io".to_owned()),
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Update {
    #[serde(flatten)]
    pub(super) package: Package,
    pub(super) latest: String,
}

#[derive(Deserialize)]
struct Release {
    version: String,
}

#[derive(Deserialize)]
struct ComposerReleases {
    packages: BTreeMap<String, Vec<Release>>,
}

#[derive(Deserialize)]
struct CargoRelease {
    vers: String,
    yanked: bool,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Identity(Ecosystem, String);

pub(super) struct Catalog {
    registries: Registries,
    client: Client,
    // Share a registry response across the Projects in one tick. The next tick checks again.
    latest: BTreeMap<Identity, Option<Version>>,
}

impl Catalog {
    pub(super) fn new() -> HostResult<Self> {
        let config = laravel::config();
        let registries = config.get::<Registries>().ok_or_else(unavailable)?.clone();
        laravel_core::tls::install_crypto_provider();
        let client = Client::builder()
            .user_agent("orbit-gateway")
            .timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| unavailable())?;
        Ok(Self {
            registries,
            client,
            latest: BTreeMap::new(),
        })
    }

    pub(super) async fn updates(&mut self, packages: &[Package]) -> HostResult<BTreeSet<Update>> {
        let locked: Vec<_> = packages
            .iter()
            .filter_map(|package| {
                let version = normalize_semver(&package.version)?;
                let identity = Identity(package.ecosystem, package.name.clone());
                Some((package, identity, version))
            })
            .collect();
        let missing: BTreeSet<_> = locked
            .iter()
            .map(|(_, identity, _)| identity)
            .filter(|identity| !self.latest.contains_key(identity))
            .cloned()
            .collect();
        let catalog = &*self;
        let latest: Vec<_> = stream::iter(missing.into_iter().map(|identity| async move {
            let version = catalog.release(&identity).await?;
            Ok::<_, Refusal>((identity, version))
        }))
        .buffer_unordered(CONCURRENCY)
        .try_collect()
        .await?;
        self.latest.extend(latest);
        Ok(locked
            .into_iter()
            .filter_map(|(package, identity, version)| {
                let latest = self.latest.get(&identity)?.as_ref()?;
                (latest > &version).then(|| Update {
                    package: package.clone(),
                    latest: latest.to_string(),
                })
            })
            .collect())
    }

    async fn release(&self, identity: &Identity) -> HostResult<Option<Version>> {
        let Identity(ecosystem, name) = identity;
        let (base, segments) = match ecosystem {
            Ecosystem::Composer => {
                let Some((vendor, package)) =
                    name.split_once('/').filter(|(a, b)| valid(a) && valid(b))
                else {
                    return Ok(None);
                };
                (
                    &self.registries.composer,
                    vec![
                        "p2".to_owned(),
                        vendor.to_owned(),
                        format!("{package}.json"),
                    ],
                )
            }
            Ecosystem::Npm => {
                if !valid(name)
                    && !name
                        .strip_prefix('@')
                        .and_then(|name| name.split_once('/'))
                        .is_some_and(|(scope, package)| valid(scope) && valid(package))
                {
                    return Ok(None);
                }
                (
                    &self.registries.npm,
                    vec![name.clone(), "latest".to_owned()],
                )
            }
            Ecosystem::Cargo => {
                let Some(segments) = cargo_path(name) else {
                    return Ok(None);
                };
                (&self.registries.cargo, segments)
            }
        };
        let mut url = Url::parse(base).map_err(|_| unavailable())?;
        url.path_segments_mut()
            .map_err(|()| unavailable())?
            .pop_if_empty()
            .extend(&segments);
        let Some(bytes) = self.read(url).await? else {
            return Ok(None);
        };
        match ecosystem {
            Ecosystem::Composer => {
                let reply: ComposerReleases = decode(&bytes)?;
                let versions = reply.packages.get(name).ok_or_else(unavailable)?;
                Ok(versions
                    .iter()
                    .filter_map(|release| stable(&release.version))
                    .max())
            }
            Ecosystem::Npm => {
                let reply: Release = decode(&bytes)?;
                Ok(stable(&reply.version))
            }
            Ecosystem::Cargo => {
                let index = std::str::from_utf8(&bytes).map_err(|_| unavailable())?;
                let mut latest = None;
                for line in index.lines() {
                    let release: CargoRelease = decode(line.as_bytes())?;
                    if !release.yanked {
                        latest = latest.max(stable(&release.vers));
                    }
                }
                Ok(latest)
            }
        }
    }

    async fn read(&self, url: Url) -> HostResult<Option<Vec<u8>>> {
        let mut reply = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|_| unavailable())?;
        match reply.status() {
            StatusCode::NOT_FOUND => return Ok(None),
            StatusCode::OK => {}
            _ => return Err(unavailable()),
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = reply.chunk().await.map_err(|_| unavailable())? {
            if chunk.len() > MAX_REPLY_BYTES - bytes.len() {
                return Err(unavailable());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Some(bytes))
    }
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> HostResult<T> {
    serde_json::from_slice(bytes).map_err(|_| unavailable())
}

fn unavailable() -> Refusal {
    Refusal::new(
        502,
        "dependencies.registry_unavailable",
        "Could not read package registry releases.",
    )
}

fn stable(raw: &str) -> Option<Version> {
    let core = raw.split('+').next()?;
    (!core.contains('-'))
        .then(|| normalize_semver(raw))
        .flatten()
}

fn valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 214
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn cargo_path(name: &str) -> Option<Vec<String>> {
    if !valid(name) {
        return None;
    }
    let name = name.to_ascii_lowercase();
    let mut segments = match name.len() {
        1 | 2 => vec![name.len().to_string()],
        3 => vec!["3".to_owned(), name[..1].to_owned()],
        _ => vec![name[..2].to_owned(), name[2..4].to_owned()],
    };
    segments.push(name);
    Some(segments)
}
