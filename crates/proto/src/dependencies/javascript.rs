use std::collections::BTreeMap;

use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, SeqAccess, Visitor},
};

use super::{Ecosystem, Entry, Package};

mod bun_binary;

pub(super) use bun_binary::parse as bun_binary;

/// The public registry, also by the name that Yarn gave it.
const PUBLIC: [&str; 2] = [
    "https://registry.npmjs.org/",
    "https://registry.yarnpkg.com/",
];

/// Whether a package with the archive at `url` comes from the public registry. Without an address nobody knows.
fn public(url: Option<&str>) -> bool {
    url.is_some_and(|url| PUBLIC.iter().any(|registry| url.starts_with(registry)))
}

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

    fn entry(&self, name: &str) -> Option<Entry> {
        Some(Entry {
            package: self.identity(name)?,
            public: public(self.resolved.as_deref()),
        })
    }
}

pub(super) fn npm(bytes: &[u8]) -> Option<Vec<Entry>> {
    let lock: Npm = serde_json::from_slice(bytes).ok()?;
    match lock.lockfile_version {
        1 => {
            let mut queue: Vec<_> = lock.dependencies.unwrap_or_default().into_iter().collect();
            let mut packages = Vec::new();
            while let Some((name, entry)) = queue.pop() {
                packages.extend(entry.package.entry(&name));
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
                    entry.entry(name)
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
    // pnpm leaves it out for every registry with the usual addresses, and names the registry nowhere else.
    tarball: Option<String>,
    directory: Option<String>,
}

pub(super) fn pnpm(bytes: &[u8]) -> Option<Vec<Entry>> {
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
                let public = public(resolution.tarball.as_deref());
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
                    return Some(Entry { package, public });
                }
                resolution.integrity?;
                let package = package(entry.name.as_deref()?, entry.version.as_deref()?)?;
                Some(Entry { package, public })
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

/// The resolved ID, and the registry if it is another one than the default.
struct BunPackage(String, Option<String>);

impl<'de> Deserialize<'de> for BunPackage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields;

        impl<'de> Visitor<'de> for Fields {
            type Value = BunPackage;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a Bun package entry beginning with its resolved ID")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<BunPackage, A::Error> {
                let id = values
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                // Only a package of a registry has a text here. Others have an object or nothing.
                let registry = values.next_element::<serde_json::Value>()?;
                // The end may be read only once.
                while registry.is_some() && values.next_element::<IgnoredAny>()?.is_some() {}
                let registry = registry.as_ref().and_then(|registry| registry.as_str());
                Ok(BunPackage(id, registry.map(str::to_owned)))
            }
        }

        deserializer.deserialize_seq(Fields)
    }
}

pub(super) fn bun(bytes: &[u8]) -> Option<Vec<Entry>> {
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
                // Bun leaves the text empty for the public registry, and only for that.
                let registry = entry.1.as_deref();
                Some(Entry {
                    package: package(name, version)?,
                    public: registry == Some("") || public(registry),
                })
            })
            .collect(),
    )
}
