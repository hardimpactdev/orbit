//! What a workspace tells of the Instance that runs from it, apart from its lockfiles.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::{ComposerPackage, Ecosystem, Inventory, Package, distinct, javascript};

/// The release that a scan read, and what the package managers recorded as installed in it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observed {
    /// The commit that the workspace is at. `None` when it does not tell.
    #[serde(default)]
    pub commit: Option<String>,
    /// The container of the live release. `None` for a development Instance, which has no releases.
    #[serde(default)]
    pub release: Option<String>,
    /// One for each package manager that left a record, also when its lockfile is gone. Of any other nothing is known: a lockfile
    /// does not prove that a package is installed.
    #[serde(default)]
    pub installed: Vec<Installed>,
    /// The paths of the records that are proven not to be there ([`Manifest::path`]). One that is in neither list could not be read or
    /// is not told, also by an older agent, so what was installed by it can still be there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub absent: Vec<String>,
}

/// What a package manager recorded as installed, as it differs from the lockfiles of its ecosystem. Without one that is everything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
    /// The path of the record ([`Manifest::path`]).
    pub manifest: String,
    pub ecosystem: Ecosystem,
    /// Locked and not installed, such as the development packages of a production release.
    pub missing: Vec<Package>,
    /// Installed and not locked.
    pub extra: Vec<Package>,
}

impl Installed {
    /// Compares what `manifest` has as `installed` with the packages that `inventory` has of that ecosystem.
    pub fn of(manifest: Manifest, inventory: &Inventory, installed: Vec<Package>) -> Self {
        let ecosystem = manifest.ecosystem();
        fn identity(package: &Package) -> (&str, &str) {
            (&package.name, &package.version)
        }
        let locked = || {
            let packages = inventory.packages.iter();
            packages.filter(move |package| package.ecosystem == ecosystem)
        };
        let has: BTreeSet<_> = installed.iter().map(identity).collect();
        let missing = locked().filter(|package| !has.contains(&identity(package)));
        let missing = missing.cloned().collect();
        let wants: BTreeSet<_> = locked().map(identity).collect();
        let extra = installed
            .iter()
            .filter(|package| !wants.contains(&identity(package)))
            .cloned()
            .collect();
        Self {
            manifest: manifest.path().to_owned(),
            ecosystem,
            missing,
            extra,
        }
    }
}

/// The record that a package manager keeps of what it installed. Bun and Cargo keep none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manifest {
    Composer,
    Npm,
    Pnpm,
}

impl Manifest {
    pub const ALL: [Self; 3] = [Self::Composer, Self::Npm, Self::Pnpm];

    pub fn path(self) -> &'static str {
        match self {
            Self::Composer => "vendor/composer/installed.json",
            Self::Npm => "node_modules/.package-lock.json",
            Self::Pnpm => "node_modules/.pnpm/lock.yaml",
        }
    }

    pub fn ecosystem(self) -> Ecosystem {
        match self {
            Self::Composer => Ecosystem::Composer,
            Self::Npm | Self::Pnpm => Ecosystem::Npm,
        }
    }

    /// The packages that the record has. `None` when it cannot be read.
    pub fn parse(self, bytes: &[u8]) -> Option<Vec<Package>> {
        let packages = match self {
            Self::Composer => {
                let record: ComposerRecord = serde_json::from_slice(bytes).ok()?;
                let packages = record.packages.into_iter();
                packages.map(ComposerPackage::identity).collect()
            }
            Self::Npm => javascript::npm(bytes)?,
            Self::Pnpm => javascript::pnpm(bytes)?,
        };
        Some(distinct(packages))
    }
}

#[derive(Deserialize)]
struct ComposerRecord {
    packages: Vec<ComposerPackage>,
}
