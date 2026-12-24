//! Machine recipe and targeted proof selection for changes to its pins.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

pub mod approved;
pub mod provider;

/// The machine recipe embedded in builds.
pub const SOURCE: &str = include_str!("../core.yaml");

/// The part of [`SOURCE`] that decides what a machine runs: `packages:` to the end of the file.
/// Its digest is the machine recipe's identity, so an approval never makes two builds differ.
///
/// # Panics
///
/// Panics if the embedded Core YAML has no `packages` section, which its tests rule out.
#[must_use]
pub fn machine_source() -> &'static str {
    machine_part(SOURCE).expect("the embedded Core YAML has packages")
}

fn machine_part(source: &str) -> Option<&str> {
    const PACKAGES: &str = "packages:\n";
    if source.starts_with(PACKAGES) {
        return Some(source);
    }
    let line = source.find(&format!("\n{PACKAGES}"))?;
    source.get(line + 1..)
}

/// A proof understood by the task instance runner, in execution order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Proof {
    /// Converge the isolated nodes.
    NodeConvergence,
    /// Check the converged nodes with Orbit doctor.
    Doctor,
    /// Verify ingress, TLS, and route publication.
    IngressTlsRouting,
    /// Verify app-dev and app-prod role installation.
    AppRoles,
    /// Run a PHP application on the pinned runtime.
    PhpRuntime,
    /// Materialize the pinned Vite+ package store.
    ViteStore,
    /// Deploy a JavaScript application.
    JsDeploy,
    /// Verify VPN peer convergence.
    VpnPeers,
    /// Verify execution through a node agent.
    AgentExecution,
    /// Verify the websocket role and runtime.
    Websocket,
}

/// A pinned download. A version bump must replace its URL and digest together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    /// Upstream artifact URL.
    pub url: String,
    /// Expected SHA-256 in hexadecimal.
    pub sha256: String,
}

/// One pinned minor of a versioned runtime (`php`, `bun`): its patch release and download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Minor {
    /// The patch release, such as `8.5.13`. Its `major.minor` is the key it is pinned under.
    pub version: String,
    /// Upstream artifact URL.
    pub url: String,
    /// Expected SHA-256 in hexadecimal.
    pub sha256: String,
}

/// A package or group with its machine pins and associated proofs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Package {
    /// Proofs shared by all pins in this group.
    pub proofs: Vec<Proof>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Version recorded for this package, if independently versioned.
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    /// Download pins keyed by their build-time identifiers.
    pub artifacts: BTreeMap<String, Artifact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Digest-pinned OCI reference, when this package is an image.
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// The minor a node installs when nothing selects another, for a package pinned per minor.
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    /// Pinned minors keyed by `major.minor`, for a runtime that nodes install side by side.
    pub minors: BTreeMap<String, Minor>,
}

/// The pinned minors of one versioned runtime and its default minor.
#[derive(Debug, Clone, Copy)]
pub struct Catalog<'a> {
    /// The minor installed when nothing selects another.
    pub default: &'a str,
    /// Every pinned minor, by `major.minor`.
    pub minors: &'a BTreeMap<String, Minor>,
}

impl<'a> Catalog<'a> {
    /// Whether `minor` is pinned.
    #[must_use]
    pub fn supports(&self, minor: &str) -> bool {
        self.minors.contains_key(minor)
    }

    /// The pinned minors, newest first.
    #[must_use]
    pub fn names(&self) -> Vec<&'a str> {
        let mut names: Vec<&'a str> = self.minors.keys().map(String::as_str).collect();
        let number = |minor: &str| {
            minor
                .split('.')
                .map(|part| part.parse::<u32>().unwrap_or(0))
                .collect::<Vec<_>>()
        };
        names.sort_by_key(|minor| std::cmp::Reverse(number(minor)));
        names
    }
}

/// Whether `minor` is `<major>.<minor>` in decimal digits.
#[must_use]
pub fn is_minor(minor: &str) -> bool {
    minor.split_once('.').is_some_and(|(major, minor)| {
        [major, minor].iter().all(|part| {
            !part.is_empty() && part.len() <= 4 && part.bytes().all(|b| b.is_ascii_digit())
        })
    })
}

/// The `major.minor` of a release version such as `8.5.13`.
#[must_use]
pub fn minor_of(version: &str) -> Option<&str> {
    let mut parts = version.splitn(3, '.');
    let major = parts.next()?;
    let minor = parts.next()?;
    let patch = parts.next()?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (digits(major) && digits(minor) && digits(patch))
        .then(|| &version[..major.len() + 1 + minor.len()])
}

static RECIPE: LazyLock<Recipe> =
    LazyLock::new(|| Recipe::parse(SOURCE).expect("the embedded Core YAML is valid"));

/// The embedded machine recipe.
///
/// # Panics
///
/// Panics if the embedded Core YAML is invalid, which its tests rule out.
#[must_use]
pub fn recipe() -> &'static Recipe {
    &RECIPE
}

/// The pinned PHP minors of the embedded recipe.
///
/// # Panics
///
/// Panics if the embedded Core YAML pins no PHP minors, which its tests rule out.
#[must_use]
pub fn php() -> Catalog<'static> {
    recipe()
        .catalog("php")
        .expect("Core YAML pins PHP per minor")
}

/// The pinned Bun minors of the embedded recipe.
///
/// # Panics
///
/// Panics if the embedded Core YAML pins no Bun minors, which its tests rule out.
#[must_use]
pub fn bun() -> Catalog<'static> {
    recipe()
        .catalog("bun")
        .expect("Core YAML pins Bun per minor")
}

/// The Core YAML machine recipe.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    /// What a merged provider audit approved beyond the machine pins. No machine installs it.
    pub approved: approved::Approved,
    /// Recipe groups keyed by stable package name.
    pub packages: BTreeMap<String, Package>,
}

impl Recipe {
    /// Read and validate a Core YAML document.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid schema, unknown proof, or malformed digest.
    pub fn parse(source: &str) -> Result<Self> {
        let recipe: Self = serde_yaml_ng::from_str(source).context("invalid Core YAML")?;
        ensure!(!recipe.packages.is_empty(), "Core YAML has no packages");
        recipe.approved.validate()?;
        for (name, package) in &recipe.packages {
            ensure!(!package.proofs.is_empty(), "{name} has no targeted proofs");
            if let Some(key) = provider::linux_key(name) {
                provider::validate(name, key, package)
                    .with_context(|| format!("invalid {name} platform pair"))?;
            }
            for (artifact, pin) in &package.artifacts {
                ensure!(
                    pinned(&pin.url, &pin.sha256),
                    "{name}.{artifact} requires an HTTPS URL and SHA-256 digest"
                );
            }
            ensure!(
                package.minors.is_empty() == package.default.is_none(),
                "{name} pins minors only together with a default minor"
            );
            ensure!(
                package.minors.is_empty()
                    || (package.version.is_none() && package.artifacts.is_empty()),
                "{name} pins either one version or per-minor releases"
            );
            for (minor, pin) in &package.minors {
                ensure!(
                    is_minor(minor) && minor_of(&pin.version) == Some(minor.as_str()),
                    "{name}.minors.{minor} must pin a {minor}.<patch> release"
                );
                ensure!(
                    pinned(&pin.url, &pin.sha256),
                    "{name}.minors.{minor} requires an HTTPS URL and SHA-256 digest"
                );
            }
            if let Some(default) = &package.default {
                ensure!(
                    package.minors.contains_key(default),
                    "{name}.default {default} is not a pinned minor"
                );
            }
        }
        Ok(recipe)
    }

    /// The pinned minors of `name`, when it is pinned per minor.
    #[must_use]
    pub fn catalog(&self, name: &str) -> Option<Catalog<'_>> {
        let package = self.packages.get(name)?;
        Some(Catalog {
            default: package.default.as_deref()?,
            minors: &package.minors,
        })
    }

    /// Resolve changed package names to a deduplicated proof plan.
    ///
    /// # Errors
    ///
    /// Returns an error if a changed package has no machine recipe entry.
    pub fn proofs_for<'a>(
        &self,
        changed: impl IntoIterator<Item = &'a str>,
    ) -> Result<BTreeSet<Proof>> {
        let mut proofs = BTreeSet::from([Proof::NodeConvergence, Proof::Doctor]);
        for name in changed {
            let package = self
                .packages
                .get(name)
                .with_context(|| format!("unknown Core YAML package {name:?}"))?;
            proofs.extend(&package.proofs);
        }
        Ok(proofs)
    }
}

fn pinned(url: &str, sha256: &str) -> bool {
    url.starts_with("https://")
        && sha256.len() == 64
        && sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::{Proof, Recipe, SOURCE, is_minor, machine_part, machine_source, minor_of};

    /// A Hub and a Mac compare this part, so an approval-only change must leave it alone.
    #[test]
    fn the_machine_part_holds_every_package_and_no_approval() {
        let keys: std::collections::BTreeMap<String, serde_yaml_ng::Value> =
            serde_yaml_ng::from_str(machine_source()).unwrap();
        assert_eq!(keys.keys().collect::<Vec<_>>(), ["packages"]);

        let recipe = |model: &str, version: &str| {
            format!(
                "# Approvals.\napproved:\n  models: {{claude: {{opus: {model}}}}}\npackages:\n  caddy: {{version: {version}}}\n"
            )
        };
        let before = recipe("claude-opus-1", "1.0.0");
        assert_eq!(
            machine_part(&before),
            machine_part(&recipe("claude-opus-2", "1.0.0"))
        );
        assert_ne!(
            machine_part(&before),
            machine_part(&recipe("claude-opus-1", "1.0.1"))
        );
        let (approved, packages) = SOURCE.split_once("\npackages:\n").unwrap();
        assert!(approved.contains("\n  model-prices:\n"));
        assert_eq!(machine_source(), format!("packages:\n{packages}"));
        assert_eq!(machine_part("approved: {}\n"), None);
    }

    #[test]
    fn only_a_provider_cli_bump_changes_the_cli_versions() {
        let mut recipe = Recipe::parse(SOURCE).unwrap();
        let before = super::provider::versions(&recipe);
        assert_eq!(
            before.keys().collect::<Vec<_>>(),
            ["agy", "claude-code", "codex", "grok"]
        );
        recipe.packages.get_mut("caddy").unwrap().version = Some("99.0.0".into());
        assert_eq!(super::provider::versions(&recipe), before);
        recipe.packages.get_mut("codex").unwrap().version = Some("99.0.0".into());
        assert_ne!(super::provider::versions(&recipe), before);
    }

    #[test]
    fn resolves_single_package_with_baseline() {
        let recipe = Recipe::parse(SOURCE).unwrap();
        assert_eq!(
            recipe
                .proofs_for(["caddy"])
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            [
                Proof::NodeConvergence,
                Proof::Doctor,
                Proof::IngressTlsRouting
            ]
        );
        for cli in ["claude-code", "codex", "agy", "grok"] {
            let pkg = recipe
                .packages
                .get(cli)
                .unwrap_or_else(|| panic!("Core YAML must pin {cli}"));
            assert!(pkg.version.is_some(), "{cli} needs a pinned version");
            assert!(!pkg.artifacts.is_empty(), "{cli} needs a pinned artifact");
            assert_eq!(
                recipe
                    .proofs_for([cli])
                    .unwrap()
                    .into_iter()
                    .collect::<Vec<_>>(),
                [Proof::NodeConvergence, Proof::Doctor, Proof::AgentExecution,],
                "{cli} proofs"
            );
        }
        assert_eq!(recipe.proofs_for([]).unwrap().len(), 2);
    }

    #[test]
    fn resolves_group_union_independent_of_order_and_duplicates() {
        let recipe = Recipe::parse(SOURCE).unwrap();
        let proofs = recipe
            .proofs_for(["node", "php", "pnpm", "composer", "node"])
            .unwrap();
        assert_eq!(proofs, recipe.proofs_for(["composer", "vp"]).unwrap());
        assert_eq!(
            proofs.into_iter().collect::<Vec<_>>(),
            [
                Proof::NodeConvergence,
                Proof::Doctor,
                Proof::AppRoles,
                Proof::PhpRuntime,
                Proof::ViteStore,
                Proof::JsDeploy
            ]
        );
        assert!(recipe.proofs_for(["missing"]).is_err());
    }

    #[test]
    fn rejects_unknown_proofs_in_any_package() {
        let invalid = SOURCE.replace("ingress-tls-routing", "ingres-tls-routing");
        let error = Recipe::parse(&invalid).unwrap_err();
        assert!(format!("{error:#}").contains("unknown variant `ingres-tls-routing`"));
    }

    #[test]
    fn refuses_missing_or_empty_proof_sets() {
        let approved = SOURCE
            .split_once("\npackages:\n")
            .map(|(approved, _)| approved)
            .unwrap();
        for packages in ["packages: {caddy: {}}", "packages: {caddy: {proofs: []}}"] {
            let source = format!("{approved}\n{packages}\n");
            assert!(Recipe::parse(&source).is_err(), "{packages}");
        }
    }

    #[test]
    fn php_and_bun_pin_a_default_minor_and_patch_releases() {
        let php = super::php();
        assert_eq!(php.default, "8.5");
        assert_eq!(php.minors["8.5"].version, "8.5.13");
        assert!(php.supports("8.5") && !php.supports("8.4"));
        let bun = super::bun();
        assert!(bun.supports(bun.default));
        assert!(
            bun.minors[bun.default]
                .url
                .ends_with("/bun-linux-x64-baseline.zip")
        );
        assert!(
            bun.minors
                .iter()
                .all(|(minor, pin)| minor_of(&pin.version) == Some(minor.as_str()))
        );
    }

    #[test]
    fn minor_names_and_pins_are_validated() {
        assert!(is_minor("8.5") && is_minor("24.24"));
        for bad in ["8", "8.5.1", "8.x", ".5", "8.", "../8.5"] {
            assert!(!is_minor(bad), "{bad}");
        }
        assert_eq!(minor_of("8.5.13"), Some("8.5"));
        assert_eq!(minor_of("8.5"), None);
        for (from, to) in [
            // A minor key that does not match its release.
            (
                "\"8.5\":\n        version: \"8.5.13\"",
                "\"8.4\":\n        version: \"8.5.13\"",
            ),
            // A default that is not pinned.
            ("default: \"8.5\"", "default: \"8.4\""),
            // A malformed digest.
            (
                "sha256: 2fce2fdae7021d3a441b544e9c9bfec33183ab3db023b2564e4d7d34006faa57",
                "sha256: 2fce",
            ),
        ] {
            assert!(SOURCE.contains(from), "{from}");
            assert!(Recipe::parse(&SOURCE.replace(from, to)).is_err(), "{to}");
        }
        let mut recipe = Recipe::parse(SOURCE).unwrap();
        let php = recipe.packages.get_mut("php").unwrap();
        php.minors.clear();
        assert!(Recipe::parse(&serde_yaml_ng::to_string(&recipe).unwrap()).is_err());
    }
}
