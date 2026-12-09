//! Machine recipe and targeted proof selection for changes to its pins.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

/// The machine recipe embedded in builds.
pub const SOURCE: &str = include_str!("../core.yaml");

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
}

/// The Core YAML machine recipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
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
        for (name, package) in &recipe.packages {
            ensure!(!package.proofs.is_empty(), "{name} has no targeted proofs");
            for (artifact, pin) in &package.artifacts {
                ensure!(
                    pin.url.starts_with("https://")
                        && pin.sha256.len() == 64
                        && pin.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()),
                    "{name}.{artifact} requires an HTTPS URL and SHA-256 digest"
                );
            }
        }
        Ok(recipe)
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

#[cfg(test)]
mod tests {
    use super::{Proof, Recipe, SOURCE};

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
        for source in ["packages: {caddy: {}}", "packages: {caddy: {proofs: []}}"] {
            assert!(Recipe::parse(source).is_err(), "{source}");
        }
    }
}
