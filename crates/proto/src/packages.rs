//! What a Tool Manager itself says of an installed package, as `tool.scan` reports it and the Hub keeps it.
//!
//! Everything a manager did not supply is left out: an absent field means unknown, never a guess. Seeing a package says
//! nothing about who manages it.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// One installed version of a package. A package with several architectures or versions has one entry for each.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
    pub version: String,
    /// In the manager's own words, such as `amd64` or `arm64`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub architecture: Option<String>,
    /// The manager keeps this version on purpose (`apt-mark hold`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// The platform release the package is for, such as `Ubuntu 26.04` or `macOS 27.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    /// Where the manager found exactly this version.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provenance: Vec<Origin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<Candidate>,
}

/// The source package a binary package was built from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// An archive, tap or repository, without any login.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub origin: String,
    /// The part of it, such as `resolute-security/main` or `bottle`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
}

/// The version the manager would install now under its own pins. It equals the installed version when nothing is newer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub version: String,
    /// When the manager last had fresh data for it. A failed refresh leaves it as it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<DateTime<Utc>>,
    /// Left out when it is the installed version, whose own provenance says it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provenance: Vec<Origin>,
}

/// The evidence the Hub keeps for one package on one node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    /// When the node was asked. The evidence keeps this time until a later read replaces it.
    pub observed_at: DateTime<Utc>,
    /// Empty once a complete scan no longer found the package.
    pub installed: Vec<Installed>,
}

/// The facts of a manager that list packages.
pub const LISTS: [&str; 3] = ["packages", "formulae", "casks"];
const ORIGINS: &str = "origins";

fn each_provenance(facts: &mut Map<String, Value>, mut change: impl FnMut(&mut Value)) {
    for list in LISTS {
        for row in facts
            .get_mut(list)
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            for installed in row
                .get_mut("installed")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                for path in ["/provenance", "/candidate/provenance"] {
                    for origin in installed
                        .pointer_mut(path)
                        .and_then(Value::as_array_mut)
                        .into_iter()
                        .flatten()
                    {
                        change(origin);
                    }
                }
            }
        }
    }
}

/// Names each origin once, in `origins`, and has the packages refer to it by index. A call's answer over Core NATS holds
/// at most 1 MiB, and a host has thousands of packages from a handful of archives.
pub fn intern_origins(facts: &mut Map<String, Value>) {
    let mut origins: Vec<Value> = Vec::new();
    each_provenance(facts, |origin| {
        let index = origins
            .iter()
            .position(|known| known == origin)
            .unwrap_or_else(|| {
                origins.push(origin.clone());
                origins.len() - 1
            });
        *origin = index.into();
    });
    if !origins.is_empty() {
        facts.insert(ORIGINS.into(), origins.into());
    }
}

/// Undoes [`intern_origins`]. An index without an origin stays, so the package does not read as verified.
pub fn expand_origins(facts: &mut Map<String, Value>) {
    let Some(Value::Array(origins)) = facts.remove(ORIGINS) else {
        return;
    };
    each_provenance(facts, |origin| {
        let known = origin
            .as_u64()
            .and_then(|index| origins.get(usize::try_from(index).ok()?));
        if let Some(known) = known {
            *origin = known.clone();
        }
    });
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn origins_are_named_once_and_come_back_whole() {
        let origin = |channel: &str| Origin {
            origin: "http://archive.ubuntu.com/ubuntu".into(),
            channel: Some(channel.into()),
        };
        let installed = |channel: &str| Installed {
            version: "1".into(),
            provenance: vec![origin(channel)],
            candidate: Some(Candidate {
                version: "2".into(),
                checked_at: None,
                provenance: vec![origin("resolute-updates/main")],
            }),
            ..Installed::default()
        };
        let whole = json!({"packages": [
            {"name": "a", "installed": [installed("resolute/main"), installed("resolute-updates/main")]},
            {"name": "b", "installed": [installed("resolute/main")]},
        ]});
        let mut facts = whole.as_object().unwrap().clone();

        intern_origins(&mut facts);
        assert_eq!(facts["origins"].as_array().unwrap().len(), 2);
        assert_eq!(
            facts["packages"][1]["installed"][0]["provenance"],
            json!([0])
        );
        expand_origins(&mut facts);
        assert_eq!(Value::Object(facts), whole);
    }
}
