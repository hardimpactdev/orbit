//! The versioned runtimes (PHP and Bun) a node installs side by side, and the minors an Instance selects.
//!
//! Core YAML pins each runtime per minor (`php.minors`, `bun.minors`). A Project names the PHP and Bun minors its
//! Instances use; an Instance may override either. The Gateway sums every Instance's selection on a node into the
//! node's [`NodeRuntimes`] and sends it with `role.add` and `node.converge`. The agent installs exactly those minors
//! under `/opt/<prefix>-runtime/{php,bun}/<patch>` with a `<minor>` link to each, and reports the
//! [`NodeRuntimes::digest`] it applied, so the Gateway sees drift when its set and the node's differ. The default PHP
//! minor is always part of a node's set: FrankenPHP serves every Instance, PHP or not, and the runtime folder's
//! compatibility links name it.

use std::collections::BTreeSet;

pub use orbit_core_yaml::{Catalog, is_minor, minor_of};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The pinned PHP minors and the default one.
#[must_use]
pub fn php() -> orbit_core_yaml::Catalog<'static> {
    orbit_core_yaml::php()
}

/// The pinned Bun minors and the default one.
#[must_use]
pub fn bun() -> orbit_core_yaml::Catalog<'static> {
    orbit_core_yaml::bun()
}

/// Checks `minor` against `catalog`, naming the pinned minors when it is not one of them.
///
/// # Errors
///
/// Returns the refusal message when `minor` is not pinned.
pub fn check(catalog: orbit_core_yaml::Catalog<'_>, minor: &str) -> Result<(), String> {
    if catalog.supports(minor) {
        return Ok(());
    }
    let pinned = catalog.names().join(", ");
    Err(format!("must be one of the pinned minors: {pinned}"))
}

/// Reads a request's `php_version` or `bun_version` member: `null` clears it, and a string must name a pinned minor.
///
/// # Errors
///
/// Returns the validation message for any other value.
pub fn field(
    catalog: orbit_core_yaml::Catalog<'_>,
    value: &serde_json::Value,
) -> Result<Option<String>, String> {
    match value {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(minor) => check(catalog, minor).map(|()| Some(minor.clone())),
        _ => Err("must be a string or null".to_owned()),
    }
}

/// The PHP and Bun minors one Instance runs with: its own override, else its Project's. `php: None` means the
/// Instance needs no PHP on its `PATH` (FrankenPHP still serves it from the default minor); `bun: None` means no Bun.
/// A wire type between the Gateway and agents: unknown fields are ignored, so either side can add one first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    #[serde(default)]
    pub php: Option<String>,
    #[serde(default)]
    pub bun: Option<String>,
}

impl Selection {
    /// The effective selection: each override when set, else the Project's minor.
    #[must_use]
    pub fn effective(
        instance_php: Option<String>,
        instance_bun: Option<String>,
        project_php: Option<String>,
        project_bun: Option<String>,
    ) -> Self {
        Self {
            php: instance_php.or(project_php),
            bun: instance_bun.or(project_bun),
        }
    }

    /// The PHP minor FrankenPHP runs from: the selected one, else the default.
    #[must_use]
    pub fn web_php(&self) -> &str {
        self.php.as_deref().unwrap_or(php().default)
    }

    /// Checks each selected minor against the pinned catalogs.
    ///
    /// # Errors
    ///
    /// Returns `(field, message)` for the first minor that is not pinned.
    pub fn validate(&self) -> Result<(), (&'static str, String)> {
        if let Some(minor) = &self.php {
            check(php(), minor).map_err(|e| ("php_version", e))?;
        }
        if let Some(minor) = &self.bun {
            check(bun(), minor).map_err(|e| ("bun_version", e))?;
        }
        Ok(())
    }
}

/// The PHP and Bun minors a node's app roles install. Always holds the default PHP minor. A wire type between the
/// Gateway and agents: unknown fields are ignored, so either side can add one first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRuntimes {
    pub php: BTreeSet<String>,
    #[serde(default)]
    pub bun: BTreeSet<String>,
}

impl Default for NodeRuntimes {
    /// A node without Instances: the default PHP minor alone.
    fn default() -> Self {
        Self {
            php: BTreeSet::from([php().default.to_owned()]),
            bun: BTreeSet::new(),
        }
    }
}

impl NodeRuntimes {
    /// The set that serves `selections`: the default PHP minor and every selected minor Core YAML pins ([`Self::add`]).
    pub fn serving<'a>(selections: impl IntoIterator<Item = &'a Selection>) -> Self {
        let mut out = Self::default();
        for selection in selections {
            out.add(selection);
        }
        out
    }

    /// Adds the minors `selection` runs that Core YAML pins. A minor stored before its pin was retired is left out, so
    /// it never refuses a node's converge; the Instance that names it fails on its own create or deploy instead.
    pub fn add(&mut self, selection: &Selection) {
        self.php
            .extend(selection.php.iter().filter(|m| php().supports(m)).cloned());
        self.bun
            .extend(selection.bun.iter().filter(|m| bun().supports(m)).cloned());
    }

    /// Drops every minor Core YAML does not pin and adds the default PHP minor. Answers the minors it dropped, as
    /// `php <minor>` or `bun <minor>`: a newer Gateway may send a minor this build does not pin yet.
    pub fn retain_pinned(&mut self) -> Vec<String> {
        let mut dropped = Vec::new();
        self.php.retain(|m| {
            let keep = php().supports(m);
            if !keep {
                dropped.push(format!("php {m}"));
            }
            keep
        });
        self.bun.retain(|m| {
            let keep = bun().supports(m);
            if !keep {
                dropped.push(format!("bun {m}"));
            }
            keep
        });
        self.php.insert(php().default.to_owned());
        dropped
    }

    /// Checks every minor against the pinned catalogs and that the default PHP minor is present.
    ///
    /// # Errors
    ///
    /// Returns a message naming the first minor that is not pinned.
    pub fn validate(&self) -> Result<(), String> {
        for minor in &self.php {
            check(php(), minor).map_err(|e| format!("runtimes.php {minor}: {e}"))?;
        }
        for minor in &self.bun {
            check(bun(), minor).map_err(|e| format!("runtimes.bun {minor}: {e}"))?;
        }
        if !self.php.contains(php().default) {
            return Err(format!(
                "runtimes.php must hold the default PHP minor {}",
                php().default
            ));
        }
        Ok(())
    }

    /// Canonical SHA-256 hex digest, for converge drift comparison.
    #[must_use]
    pub fn digest(&self) -> String {
        let bytes = serde_json::to_vec(self).unwrap_or_default();
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_instance_override_wins_over_its_project() {
        let s = Selection::effective(None, Some("1.4".into()), Some("8.5".into()), None);
        assert_eq!(
            s,
            Selection {
                php: Some("8.5".into()),
                bun: Some("1.4".into())
            }
        );
        let off = Selection::effective(None, None, None, None);
        assert_eq!(off.web_php(), php().default);
    }

    #[test]
    fn a_node_serves_the_default_php_and_every_selected_minor() {
        let bun_default = bun().default.to_owned();
        let selections = [
            Selection {
                php: Some("8.5".into()),
                bun: Some(bun_default.clone()),
            },
            Selection::default(),
        ];
        let node = NodeRuntimes::serving(&selections);
        assert_eq!(node.php, BTreeSet::from([php().default.to_owned()]));
        assert_eq!(node.bun, BTreeSet::from([bun_default]));
        assert_eq!(node.validate(), Ok(()));
        assert_eq!(NodeRuntimes::serving([]), NodeRuntimes::default());
        assert_ne!(node.digest(), NodeRuntimes::default().digest());
        // Order and duplicates do not change the digest.
        let again = NodeRuntimes::serving(selections.iter().rev());
        assert_eq!(again.digest(), node.digest());
    }

    #[test]
    fn a_request_member_is_a_pinned_minor_or_null() {
        assert_eq!(field(php(), &serde_json::json!(null)), Ok(None));
        assert_eq!(
            field(php(), &serde_json::json!("8.5")),
            Ok(Some("8.5".into()))
        );
        assert!(field(php(), &serde_json::json!("8.4")).is_err());
        assert!(field(bun(), &serde_json::json!(1.4)).is_err());
        assert_eq!(
            field(bun(), &serde_json::json!(bun().default)),
            Ok(Some(bun().default.into()))
        );
    }

    #[test]
    fn unpinned_minors_are_refused() {
        let bad = Selection {
            php: Some("7.4".into()),
            bun: None,
        };
        let (field, message) = bad.validate().unwrap_err();
        assert_eq!(field, "php_version");
        assert!(message.contains("8.5"), "{message}");
        assert_eq!(
            Selection {
                php: None,
                bun: Some("0.1".into())
            }
            .validate()
            .unwrap_err()
            .0,
            "bun_version"
        );
        let mut node = NodeRuntimes::default();
        node.php.clear();
        assert!(node.validate().is_err());
    }

    #[test]
    fn wire_types_ignore_unknown_fields_and_sets_hold_only_pinned_minors() {
        let node: NodeRuntimes =
            serde_json::from_value(serde_json::json!({"php": ["8.5"], "later": 1})).unwrap();
        assert_eq!(node, NodeRuntimes::default());
        let selection: Selection =
            serde_json::from_value(serde_json::json!({"php": "8.5", "later": true})).unwrap();
        assert_eq!(selection.php.as_deref(), Some("8.5"));

        // A retired minor stored on an Instance never enters a node's set.
        let retired = Selection {
            php: Some("7.4".into()),
            bun: Some("0.1".into()),
        };
        assert_eq!(NodeRuntimes::serving([&retired]), NodeRuntimes::default());
        // A set from a newer Gateway keeps what this build pins and always the default PHP minor.
        let mut sent = NodeRuntimes {
            php: BTreeSet::from(["9.9".to_owned()]),
            bun: BTreeSet::from([bun().default.to_owned(), "9.9".to_owned()]),
        };
        assert_eq!(sent.retain_pinned(), ["php 9.9", "bun 9.9"]);
        assert_eq!(sent.php, BTreeSet::from([php().default.to_owned()]));
        assert_eq!(sent.bun, BTreeSet::from([bun().default.to_owned()]));
        assert_eq!(sent.validate(), Ok(()));
    }
}
