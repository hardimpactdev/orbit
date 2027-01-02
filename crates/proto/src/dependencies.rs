//! Package inventories shared by Project and Instance dependency scans.

mod installed;
mod javascript;

use std::fmt;

use serde::{Deserialize, Serialize};

pub use self::installed::{Installed, Manifest, Observed};

/// Maximum bytes read from any one lockfile.
pub const MAX_LOCKFILE_BYTES: usize = 8 * 1024 * 1024;
/// Leaves room for the reply envelope under the default NATS 1 MiB payload limit.
const MAX_INVENTORY_BYTES: usize = 900 * 1024;

/// A supported root lockfile, ordered by precedence within each package manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lockfile {
    Composer,
    NpmShrinkwrap,
    Npm,
    Pnpm,
    Bun,
    BunBinary,
    Cargo,
}

impl Lockfile {
    pub const ALL: [Self; 7] = [
        Self::Composer,
        Self::NpmShrinkwrap,
        Self::Npm,
        Self::Pnpm,
        Self::Bun,
        Self::BunBinary,
        Self::Cargo,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Composer => "composer.lock",
            Self::NpmShrinkwrap => "npm-shrinkwrap.json",
            Self::Npm => "package-lock.json",
            Self::Pnpm => "pnpm-lock.yaml",
            Self::Bun => "bun.lock",
            Self::BunBinary => "bun.lockb",
            Self::Cargo => "Cargo.lock",
        }
    }

    pub fn ecosystem(self) -> Ecosystem {
        match self {
            Self::Composer => Ecosystem::Composer,
            Self::NpmShrinkwrap | Self::Npm | Self::Pnpm | Self::Bun | Self::BunBinary => {
                Ecosystem::Npm
            }
            Self::Cargo => Ecosystem::Cargo,
        }
    }

    /// The authoritative file when both formats for the same manager exist.
    pub fn preferred(self) -> Option<Self> {
        match self {
            Self::Npm => Some(Self::NpmShrinkwrap),
            Self::BunBinary => Some(Self::Bun),
            _ => None,
        }
    }

    pub fn parse(self, bytes: &[u8]) -> Result<Vec<Package>, ScanError> {
        if bytes.len() > MAX_LOCKFILE_BYTES {
            return Err(ScanError::too_large(self));
        }
        let packages = match self {
            Self::Composer => composer(bytes),
            Self::NpmShrinkwrap | Self::Npm => javascript::npm(bytes),
            Self::Pnpm => javascript::pnpm(bytes),
            Self::Bun => javascript::bun(bytes),
            Self::BunBinary => javascript::bun_binary(bytes),
            Self::Cargo => cargo(bytes),
        }
        .ok_or(ScanError {
            file: self,
            reason: "is invalid or uses an unsupported format",
        })?;
        Ok(distinct(packages))
    }
}

/// `packages` in order, each once. One that only some of its sources verify is unverified.
fn distinct(mut packages: Vec<Package>) -> Vec<Package> {
    packages.sort_unstable();
    packages.dedup_by(|next, kept| {
        let same = (next.ecosystem, &next.name, &next.version)
            == (kept.ecosystem, &kept.name, &kept.version);
        kept.unverified |= same && next.unverified;
        same
    });
    packages
}

/// Registry ecosystems understood by the advisory provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Ecosystem {
    Composer,
    Npm,
    Cargo,
}

impl Ecosystem {
    pub const ALL: [Self; 3] = [Self::Composer, Self::Npm, Self::Cargo];
}

/// The locked identity of a registry package. Transitive and dev dependencies are included.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Package {
    pub ecosystem: Ecosystem,
    pub name: String,
    pub version: String,
    /// Whether its lockfile does not prove that it is of the public registry of its ecosystem. Another registry can have another
    /// package with the same name and version, so public knowledge says nothing about it ([`Inventory::is_public`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unverified: bool,
}

/// A scan of the supported lockfiles at one checkout root.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    pub lockfiles: Vec<String>,
    pub packages: Vec<Package>,
    /// Whether the scan marks the packages that it cannot verify. An older agent does not, so nothing of its scan is verified.
    #[serde(default)]
    pub registries: bool,
    /// The commit whose files were read. `None` for the files of a workspace, which can differ from any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<Head>,
    /// What the scan of a workspace saw of the Instance itself, which no lockfile proves. `None` for the files of a commit, and from
    /// an older agent, so then it is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<Observed>,
}

/// The commit that a checkout is at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Head {
    pub commit: String,
    /// `None` when it is on no branch.
    pub branch: Option<String>,
}

impl Inventory {
    /// Combines independent reads, with identical packages reported once in stable order.
    pub fn from_lockfiles(files: impl IntoIterator<Item = (Lockfile, Vec<Package>)>) -> Self {
        let mut lockfiles = Vec::new();
        let mut packages = Vec::new();
        for (file, parsed) in files {
            lockfiles.push(file.name().to_owned());
            packages.extend(parsed);
        }
        lockfiles.sort_unstable();
        Self {
            lockfiles,
            packages: distinct(packages),
            registries: true,
            head: None,
            observed: None,
        }
    }

    /// Leaves out what is installed when that does not fit in a reply anymore. It is unknown then, and the lockfiles are not.
    pub fn bounded(mut self) -> Self {
        if !self.fits_reply()
            && let Some(observed) = &mut self.observed
        {
            observed.installed.clear();
        }
        self
    }

    /// Whether `package`, one of [`Self::packages`], is proven to be of the public registry of its ecosystem.
    pub fn is_public(&self, package: &Package) -> bool {
        self.registries && !package.unverified
    }

    pub fn fits_reply(&self) -> bool {
        serde_json::to_vec(self).is_ok_and(|bytes| bytes.len() <= MAX_INVENTORY_BYTES)
    }
}

/// An error safe to return to a caller. It contains neither lockfile bytes nor dependency URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanError {
    file: Lockfile,
    reason: &'static str,
}

impl ScanError {
    pub fn too_large(file: Lockfile) -> Self {
        Self {
            file,
            reason: "exceeds the lockfile size limit",
        }
    }
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.file.name(), self.reason)
    }
}

impl std::error::Error for ScanError {}

#[derive(Deserialize)]
struct Identity {
    name: String,
    version: String,
}

#[derive(Deserialize)]
struct Composer {
    packages: Vec<ComposerPackage>,
    #[serde(default, rename = "packages-dev")]
    dev: Vec<ComposerPackage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct ComposerPackage {
    #[serde(flatten)]
    identity: Identity,
    // Composer writes the address of the repository that the package came from. The source and the dist are on other hosts.
    notification_url: Option<String>,
}

impl ComposerPackage {
    fn identity(self) -> Package {
        Package {
            ecosystem: Ecosystem::Composer,
            name: self.identity.name,
            version: self.identity.version,
            unverified: self
                .notification_url
                .is_none_or(|url| !COMPOSER_PUBLIC.contains(&url.as_str())),
        }
    }
}

/// The repositories that the public Packagist feed has advisories for.
const COMPOSER_PUBLIC: [&str; 2] = [
    "https://packagist.org/downloads/",
    "https://packages.drupal.org/8/downloads",
];
/// Cargo writes the registry itself, or the sparse protocol of the same one.
const CARGO_PUBLIC: [&str; 2] = [
    "registry+https://github.com/rust-lang/crates.io-index",
    "sparse+https://index.crates.io/",
];

fn composer(bytes: &[u8]) -> Option<Vec<Package>> {
    let lock: Composer = serde_json::from_slice(bytes).ok()?;
    Some(
        lock.packages
            .into_iter()
            .chain(lock.dev)
            .map(ComposerPackage::identity)
            .collect(),
    )
}

#[derive(Deserialize)]
struct Cargo {
    version: Option<u32>,
    // Cargo v1 recorded the root package separately and omitted the format version.
    root: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    package: Vec<CargoPackage>,
}

#[derive(Deserialize)]
struct CargoPackage {
    #[serde(flatten)]
    identity: Identity,
    source: Option<String>,
}

fn cargo(bytes: &[u8]) -> Option<Vec<Package>> {
    let lock: Cargo = toml::from_str(std::str::from_utf8(bytes).ok()?).ok()?;
    if !(1..=4).contains(&lock.version.unwrap_or(1))
        || (lock.version.is_none() && lock.root.is_none() && lock.package.is_empty())
    {
        return None;
    }
    Some(
        lock.package
            .into_iter()
            .filter(|p| {
                p.source.as_deref().is_some_and(|source| {
                    source.starts_with("registry+") || source.starts_with("sparse+")
                })
            })
            .map(|p| Package {
                ecosystem: Ecosystem::Cargo,
                name: p.identity.name,
                version: p.identity.version,
                unverified: p
                    .source
                    .is_none_or(|source| !CARGO_PUBLIC.contains(&source.as_str())),
            })
            .collect(),
    )
}
