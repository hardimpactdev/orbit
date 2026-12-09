use std::collections::BTreeMap;

use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, SeqAccess, Visitor},
};

use super::{Ecosystem, Package};

mod bun_binary;

pub(super) use bun_binary::parse as bun_binary;

fn package(name: &str, version: &str) -> Option<Package> {
    let version = version.strip_prefix('v').unwrap_or(version);
    if name.len() > 256 || version.len() > 256 {
        return None;
    }
    let valid_part = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~')
            })
    };
    let valid_name = match name.strip_prefix('@') {
        Some(scoped) => scoped
            .split_once('/')
            .is_some_and(|(scope, name)| valid_part(scope) && valid_part(name)),
        None => valid_part(name),
    };
    if !valid_name || semver::Version::parse(version).is_err() {
        return None;
    }
    Some(Package {
        ecosystem: Ecosystem::Npm,
        name: name.to_owned(),
        version: version.to_owned(),
    })
}

fn package_id(id: &str) -> Option<(&str, &str)> {
    let (name, version) = id.rsplit_once('@')?;
    (!name.is_empty()).then_some((name, version))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Npm {
    lockfile_version: u32,
    packages: Option<BTreeMap<String, NpmPackage>>,
    dependencies: Option<BTreeMap<String, NpmLegacyPackage>>,
}

#[derive(Deserialize)]
struct NpmPackage {
    name: Option<String>,
    version: Option<String>,
    resolved: Option<String>,
    #[serde(default)]
    link: bool,
}

#[derive(Deserialize)]
struct NpmLegacyPackage {
    #[serde(flatten)]
    package: NpmPackage,
    #[serde(default)]
    dependencies: BTreeMap<String, NpmLegacyPackage>,
}

impl NpmPackage {
    fn identity(&self, name: &str) -> Option<Package> {
        let version = self.version.as_deref()?;
        if self.link
            || self.resolved.as_deref().is_some_and(|source| {
                source.starts_with("file:")
                    || source.starts_with("git+")
                    || source.starts_with("git:")
            })
        {
            return None;
        }
        if let Some(alias) = version.strip_prefix("npm:") {
            let (name, version) = package_id(alias)?;
            return package(name, version);
        }
        package(self.name.as_deref().unwrap_or(name), version)
    }
}

pub(super) fn npm(bytes: &[u8]) -> Option<Vec<Package>> {
    let lock: Npm = serde_json::from_slice(bytes).ok()?;
    match lock.lockfile_version {
        1 => {
            let mut queue: Vec<_> = lock.dependencies.unwrap_or_default().into_iter().collect();
            let mut packages = Vec::new();
            while let Some((name, entry)) = queue.pop() {
                packages.extend(entry.package.identity(&name));
                queue.extend(entry.dependencies);
            }
            Some(packages)
        }
        2 | 3 => Some(
            lock.packages?
                .into_iter()
                .filter_map(|(path, entry)| {
                    let name = path
                        .rsplit_once("/node_modules/")
                        .map(|(_, name)| name)
                        .or_else(|| path.strip_prefix("node_modules/"))?;
                    entry.identity(name)
                })
                .collect(),
        ),
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pnpm {
    lockfile_version: PnpmVersion,
    #[serde(default)]
    packages: BTreeMap<String, PnpmPackage>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PnpmVersion {
    Text(String),
    Number(f64),
}

#[derive(Deserialize)]
struct PnpmPackage {
    name: Option<String>,
    version: Option<String>,
    resolution: PnpmResolution,
}

#[derive(Deserialize)]
struct PnpmResolution {
    integrity: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    repo: Option<String>,
    directory: Option<String>,
}

pub(super) fn pnpm(bytes: &[u8]) -> Option<Vec<Package>> {
    let lock: Pnpm = serde_yaml_ng::from_slice(bytes).ok()?;
    let version = match lock.lockfile_version {
        PnpmVersion::Text(s) => s.parse::<f64>().ok()?,
        PnpmVersion::Number(version) => version,
    };
    if !(5.0..10.0).contains(&version) {
        return None;
    }
    Some(
        lock.packages
            .into_iter()
            .filter_map(|(key, entry)| {
                let resolution = entry.resolution;
                if resolution.repo.is_some()
                    || resolution.directory.is_some()
                    || matches!(resolution.kind.as_deref(), Some("directory" | "git"))
                {
                    return None;
                }
                let id = key.strip_prefix('/').unwrap_or(&key);
                let id = id.split('(').next()?;
                // pnpm 5 used slash-separated versions and underscore-separated peer suffixes.
                let identity = if version < 6.0 {
                    id.rsplit_once('/')
                        .map(|(name, version)| (name, version.split('_').next().unwrap_or(version)))
                } else {
                    package_id(id)
                };
                if let Some((name, version)) = identity
                    && let Some(package) = package(entry.name.as_deref().unwrap_or(name), version)
                {
                    return Some(package);
                }
                resolution.integrity?;
                package(entry.name.as_deref()?, entry.version.as_deref()?)
            })
            .collect(),
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bun {
    lockfile_version: u32,
    packages: BTreeMap<String, BunPackage>,
}

struct BunPackage(String);

impl<'de> Deserialize<'de> for BunPackage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entry;

        impl<'de> Visitor<'de> for Entry {
            type Value = BunPackage;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a Bun package entry beginning with its resolved ID")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<BunPackage, A::Error> {
                let id = values
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                while values.next_element::<IgnoredAny>()?.is_some() {}
                Ok(BunPackage(id))
            }
        }

        deserializer.deserialize_seq(Entry)
    }
}

pub(super) fn bun(bytes: &[u8]) -> Option<Vec<Package>> {
    let lock: Bun =
        jsonc_parser::parse_to_serde_value(std::str::from_utf8(bytes).ok()?, &Default::default())
            .ok()?;
    if lock.lockfile_version > 2 {
        return None;
    }
    Some(
        lock.packages
            .into_values()
            .filter_map(|entry| {
                let (name, version) = package_id(&entry.0)?;
                package(name, version)
            })
            .collect(),
    )
}
