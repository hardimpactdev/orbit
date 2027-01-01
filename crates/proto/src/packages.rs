//! What a Tool Manager itself says of an installed package, as `tool.scan` reports it and the Hub keeps it.
//!
//! Everything a manager did not supply is left out: an absent field means unknown, never a guess. Seeing a package says
//! nothing about who manages it.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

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
    /// The manager keeps this version beside the one it uses, as Homebrew keeps older kegs. No candidate is for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inactive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// The platform release the package is for, such as `Ubuntu 26.04` or `macOS 27.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    /// Where the manager found exactly this version.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provenance: Vec<Origin>,
    /// What the manager's last successful check said of this package. Absent when no check answered for it, and `null`
    /// when one did and the manager offers no version at all.
    #[serde(
        default,
        deserialize_with = "answered",
        skip_serializing_if = "Option::is_none"
    )]
    pub candidate: Option<Option<Candidate>>,
}

/// Keeps an explicit `null` apart from an absent field.
fn answered<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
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

#[cfg(feature = "egress")]
pub use wire::{ANSWER_BYTES, pack, unpack};

/// How the evidence travels: an answer over Core NATS holds at most 1 MiB, and a host has thousands of packages that say
/// nearly the same. Each manager's `installed` entries go as one compressed `evidence`, in the order of its rows.
#[cfg(feature = "egress")]
mod wire {
    use std::io::{Read as _, Write as _};

    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde_json::{Map, Value};

    use super::LISTS;
    use crate::rpc::{ManagerScan, ScanState};

    /// The most a whole scan takes, which leaves room for the envelope.
    pub const ANSWER_BYTES: usize = 960 * 1024;
    const EVIDENCE: &str = "evidence";
    /// The most one manager's evidence unpacks to.
    const UNPACKED_BYTES: u64 = 64 * 1024 * 1024;

    fn size(value: &impl serde::Serialize) -> usize {
        serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
    }

    /// Packs the evidence of `managers` for an answer of at most `limit` bytes. A manager that does not fit whole is
    /// [`ScanState::Incomplete`], the largest first: part of a list never passes for the list.
    pub fn pack(managers: &mut [ManagerScan], limit: usize) {
        for scan in managers.iter_mut() {
            if pack_one(&mut scan.facts).is_err() {
                scan.fail();
            }
        }
        while size(&managers) > limit {
            let largest = managers
                .iter_mut()
                .filter(|scan| scan.scan_state == ScanState::Complete)
                .max_by_key(size);
            let Some(largest) = largest else {
                return;
            };
            tracing::warn!(manager = %largest.manager, "the packages do not fit in one answer");
            largest.fail();
        }
    }

    fn pack_one(facts: &mut Map<String, Value>) -> std::io::Result<()> {
        let mut evidence = Map::new();
        for list in LISTS {
            let Some(rows) = facts.get_mut(list).and_then(Value::as_array_mut) else {
                continue;
            };
            let taken: Vec<Value> = rows
                .iter_mut()
                .map(|row| {
                    row.as_object_mut()
                        .and_then(|row| row.remove("installed"))
                        .unwrap_or_default()
                })
                .collect();
            if taken.iter().any(|installed| !installed.is_null()) {
                evidence.insert(list.to_owned(), taken.into());
            }
        }
        if evidence.is_empty() {
            return Ok(());
        }
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&serde_json::to_vec(&evidence)?)?;
        facts.insert(EVIDENCE.into(), STANDARD.encode(gzip.finish()?).into());
        Ok(())
    }

    /// Undoes [`pack`] for one manager. Evidence that is cut off or is not about exactly these rows is an error.
    ///
    /// # Errors
    /// What is wrong with it, without its content.
    pub fn unpack(facts: &mut Map<String, Value>) -> Result<(), &'static str> {
        let Some(packed) = facts.remove(EVIDENCE) else {
            return Ok(());
        };
        let packed = packed
            .as_str()
            .and_then(|text| STANDARD.decode(text).ok())
            .ok_or("the evidence is not base64")?;
        let mut json = Vec::new();
        flate2::read::GzDecoder::new(packed.as_slice())
            .take(UNPACKED_BYTES)
            .read_to_end(&mut json)
            .map_err(|_| "the evidence is cut off")?;
        let evidence: Map<String, Value> =
            serde_json::from_slice(&json).map_err(|_| "the evidence is unreadable")?;
        for (list, installed) in evidence {
            let (Some(rows), Value::Array(installed)) = (
                facts.get_mut(&list).and_then(Value::as_array_mut),
                installed,
            ) else {
                return Err("the evidence names another list");
            };
            if rows.len() != installed.len() {
                return Err("the evidence is about other packages");
            }
            for (row, installed) in rows.iter_mut().zip(installed) {
                match row.as_object_mut() {
                    Some(row) if !installed.is_null() => {
                        row.insert("installed".into(), installed);
                    }
                    Some(_) => {}
                    None => return Err("a package is not an object"),
                }
            }
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "egress"))]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::rpc::{ManagerScan, ScanState};

    fn scan(manager: &str, rows: usize) -> ManagerScan {
        let rows: Vec<Value> = (0..rows)
            .map(|i| {
                let version = format!("1.{i}.0-1ubuntu{}", i % 9);
                let installed = |architecture: &str, held: bool| Installed {
                    version: version.clone(),
                    architecture: Some(architecture.into()),
                    held,
                    source: Some(Source {
                        name: format!("synthetic-source-{}", i / 3),
                        version: Some(version.clone()),
                    }),
                    provenance: vec![Origin {
                        origin: "http://archive.ubuntu.com/ubuntu".into(),
                        channel: Some("resolute-updates/main".into()),
                    }],
                    candidate: Some((i % 7 > 0).then(|| Candidate {
                        version: format!("2.{i}"),
                        checked_at: DateTime::from_timestamp(1_800_000_000, 0),
                        provenance: Vec::new(),
                    })),
                    ..Installed::default()
                };
                json!({"name": format!("synthetic-library-package-{i}"), "version": version,
                    "installed": [installed("amd64", false), installed("i386", i % 5 == 0)]})
            })
            .collect();
        ManagerScan {
            manager: manager.into(),
            scan_state: ScanState::Complete,
            facts: json!({"scope": "/synthetic", "packages": rows})
                .as_object()
                .unwrap()
                .clone(),
        }
    }

    #[test]
    fn a_large_host_arrives_whole_and_what_cannot_is_incomplete() {
        let whole = [scan("apt", 6000), scan("vp", 2)];
        assert!(serde_json::to_vec(&whole).unwrap().len() > 2 * ANSWER_BYTES);
        let mut sent = whole.clone();
        pack(&mut sent, ANSWER_BYTES);
        let bytes = serde_json::to_vec(&sent).unwrap();
        assert!(bytes.len() <= ANSWER_BYTES, "{}", bytes.len());
        let mut arrived: Vec<ManagerScan> = serde_json::from_slice(&bytes).unwrap();
        for scan in &mut arrived {
            unpack(&mut scan.facts).unwrap();
        }
        assert_eq!(arrived, whole);

        // Past the limit even so: the large list is not sent in part, and the small one is not touched.
        let mut sent = whole.clone();
        pack(&mut sent, 4096);
        assert_eq!(sent[0].scan_state, ScanState::Incomplete);
        assert_eq!(
            Value::Object(sent[0].facts.clone()),
            json!({"scope": "/synthetic"})
        );
        unpack(&mut sent[1].facts).unwrap();
        assert_eq!(sent[1], whole[1]);
    }

    #[test]
    fn evidence_that_is_cut_off_or_about_other_packages_is_refused() {
        let mut sent = [scan("apt", 50)];
        pack(&mut sent, ANSWER_BYTES);
        let [sent] = sent;
        let mut cut = sent.clone();
        let text = cut.facts["evidence"].as_str().unwrap().to_owned();
        cut.facts["evidence"] = text[..text.len() / 2 / 4 * 4].into();
        assert!(unpack(&mut cut.facts).is_err());
        let mut other = sent;
        other.facts["packages"].as_array_mut().unwrap().pop();
        assert!(unpack(&mut other.facts).is_err());
    }
}
