//! What Homebrew's own install receipts say of a package, and the evidence of a macOS Tool scan. It reads files only, so
//! Linux builds and tests it with captured receipts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use orbit_proto::conn_server::redact_url;
use orbit_proto::packages::{Candidate, Installed, Origin, Source};
use orbit_proto::rpc::{ManagerScan, ScanState};
use orbit_proto::state::ToolUpdateState;
use serde_json::{Value, json};

const RECEIPT: &str = "INSTALL_RECEIPT.json";
const RECEIPT_BYTES: u64 = 1_048_576;
/// Homebrew's prefix on Apple silicon and on Intel.
pub const MAC_BREW_PREFIXES: [&str; 2] = ["/opt/homebrew", "/usr/local"];

/// A regular file of at most 1 MiB.
pub fn small_text(path: &Path) -> Option<String> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    (metadata.is_file() && metadata.len() <= RECEIPT_BYTES)
        .then(|| std::fs::read_to_string(path).ok())?
}

fn json_file(path: &Path) -> Value {
    small_text(path)
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// The receipt of one installed version (keg) of a formula, or null.
pub fn formula_receipt(prefix: &Path, name: &str, version: &str) -> Value {
    json_file(&prefix.join("Cellar").join(name).join(version).join(RECEIPT))
}

/// A URL a package's own files name, without a login, query or fragment.
pub fn public_origin(url: &str) -> Option<String> {
    let url = url.split(['?', '#']).next()?;
    url.contains("://")
        .then(|| orbit_redact::redact_credentials(&redact_url(url)))
}

/// One keg as its receipt describes it. What the receipt leaves out stays unknown.
pub fn formula(name: &str, version: &str, receipt: &Value) -> Installed {
    let built = match receipt["poured_from_bottle"].as_bool() {
        Some(true) => Some("bottle"),
        Some(false) => Some("source"),
        None => None,
    };
    Installed {
        source: receipt
            .pointer("/source/versions/stable")
            .and_then(Value::as_str)
            .map(|stable| Source {
                name: name.to_owned(),
                version: Some(stable.to_owned()),
            }),
        ..receipted(version, receipt, built)
    }
}

/// The version of a cask that its receipt is about; an older Homebrew wrote none.
pub fn cask(prefix: &Path, name: &str, version: &str) -> Installed {
    let receipt = json_file(
        &prefix
            .join("Caskroom")
            .join(name)
            .join(".metadata")
            .join(RECEIPT),
    );
    if receipt.pointer("/source/version").and_then(Value::as_str) == Some(version) {
        receipted(version, &receipt, None)
    } else {
        Installed {
            version: version.to_owned(),
            ..Installed::default()
        }
    }
}

fn receipted(version: &str, receipt: &Value, channel: Option<&str>) -> Installed {
    let text = |path: &str| {
        receipt
            .pointer(path)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    Installed {
        version: version.to_owned(),
        architecture: text("/arch"),
        release: text("/built_on/os_version"),
        provenance: text("/source/tap")
            .map(|origin| Origin {
                origin,
                channel: channel.map(str::to_owned),
            })
            .into_iter()
            .collect(),
        ..Installed::default()
    }
}

/// The last successful update check of each macOS manager.
#[derive(Debug, Clone, Copy)]
pub struct Checks<'a> {
    pub updates: &'a BTreeMap<String, BTreeMap<String, ToolUpdateState>>,
    /// When each manager's check last succeeded. One that failed since keeps its time.
    pub checked_at: &'a BTreeMap<String, DateTime<Utc>>,
}

/// Adds what the Mac knows of each package to `managers`. `prefixes` are where Homebrew can be.
pub fn annotate(managers: &mut [ManagerScan], prefixes: &[&Path], checks: Checks<'_>) {
    let prefix: Option<PathBuf> = prefixes
        .iter()
        .find(|prefix| prefix.join("bin/brew").exists())
        .map(|prefix| prefix.to_path_buf());
    for scan in managers
        .iter_mut()
        .filter(|scan| scan.scan_state == ScanState::Complete)
    {
        let manager = scan.manager.clone();
        let updates = checks.updates.get(&manager);
        let checked_at = checks.checked_at.get(&manager);
        for row in scan
            .facts
            .get_mut("packages")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let (Some(name), Some(version)) = (row["name"].as_str(), row["version"].as_str())
            else {
                continue;
            };
            let mut installed = match (manager.as_str(), &prefix) {
                ("brew", Some(prefix)) => {
                    formula(name, version, &formula_receipt(prefix, name, version))
                }
                ("brew-cask", Some(prefix)) => cask(prefix, name, version),
                _ => Installed {
                    version: version.to_owned(),
                    ..Installed::default()
                },
            };
            installed.candidate = checked_at.map(|at| Candidate {
                version: updates
                    .and_then(|updates| updates.get(name)?.available_version.clone())
                    .unwrap_or_else(|| version.to_owned()),
                checked_at: Some(*at),
                provenance: Vec::new(),
            });
            row["installed"] = json!([installed]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As Homebrew 5 writes it on macOS 27, cut to the keys read here and a few around them.
    const JQ: &str = r#"{"homebrew_version":"5.0.9","poured_from_bottle":true,"installed_on_request":true,
        "arch":"arm64","built_on":{"os":"Macintosh","os_version":"macOS 27.0","cpu_family":"dunno"},
        "source":{"spec":"stable","tap":"homebrew/core","versions":{"stable":"1.8.2","head":null}}}"#;
    const FIREFOX: &str = r#"{"homebrew_version":"5.0.9","arch":"arm64","built_on":{"os":"Macintosh","os_version":"macOS 27.0"},
        "source":{"tap":"homebrew/cask","version":"146.0"}}"#;

    #[test]
    fn a_mac_scan_carries_receipts_and_each_managers_own_check_time() {
        let prefix = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = prefix.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("bin/brew", "");
        write("Cellar/jq/1.8.2_1/INSTALL_RECEIPT.json", JQ);
        write("Caskroom/firefox/.metadata/INSTALL_RECEIPT.json", FIREFOX);
        let scan = |manager: &str, packages: Value| ManagerScan {
            manager: manager.into(),
            scan_state: ScanState::Complete,
            facts: json!({"packages": packages}).as_object().unwrap().clone(),
        };
        let mut managers = [
            scan(
                "brew",
                json!([{"name": "jq", "version": "1.8.2_1"}, {"name": "yq", "version": "4"}]),
            ),
            // The receipt is about 146.0 and says nothing of another version.
            scan(
                "brew-cask",
                json!([{"name": "firefox", "version": "146.0"}, {"name": "ghostty", "version": "1.3"}]),
            ),
            scan("npm", json!([{"name": "typescript", "version": "5.7.0"}])),
        ];
        let at = |text: &str| text.parse::<DateTime<Utc>>().unwrap();
        let updates = BTreeMap::from([(
            "brew".to_owned(),
            BTreeMap::from([(
                "jq".to_owned(),
                ToolUpdateState {
                    available_version: Some("1.9.0".into()),
                    needs_quit: false,
                },
            )]),
        )]);
        let checked_at = BTreeMap::from([
            ("brew".to_owned(), at("2027-01-01T08:00:00Z")),
            ("brew-cask".to_owned(), at("2027-01-01T09:00:00Z")),
        ]);
        let missing = Path::new("/nonexistent");

        annotate(
            &mut managers,
            &[missing, prefix.path()],
            Checks {
                updates: &updates,
                checked_at: &checked_at,
            },
        );

        let seen = |manager: usize, row: usize| {
            managers[manager].facts["packages"][row]["installed"].clone()
        };
        assert_eq!(
            seen(0, 0),
            json!([{"version": "1.8.2_1", "architecture": "arm64", "release": "macOS 27.0",
                "source": {"name": "jq", "version": "1.8.2"},
                "provenance": [{"origin": "homebrew/core", "channel": "bottle"}],
                "candidate": {"version": "1.9.0", "checked_at": "2027-01-01T08:00:00Z"}}])
        );
        assert_eq!(
            seen(0, 1),
            json!([{"version": "4", "candidate": {"version": "4", "checked_at": "2027-01-01T08:00:00Z"}}])
        );
        assert_eq!(
            seen(1, 0),
            json!([{"version": "146.0", "architecture": "arm64", "release": "macOS 27.0",
                "provenance": [{"origin": "homebrew/cask"}],
                "candidate": {"version": "146.0", "checked_at": "2027-01-01T09:00:00Z"}}])
        );
        assert!(seen(1, 1)[0].get("architecture").is_none());
        // No check of npm ever succeeded, so nothing is said of a newer version.
        assert_eq!(seen(2, 0), json!([{"version": "5.7.0"}]));
    }

    #[test]
    fn an_origin_keeps_no_login_or_query() {
        assert_eq!(
            public_origin(
                "https://robot:synthetic-secret@packages.example/ubuntu?token=synthetic-secret#x"
            )
            .as_deref(),
            Some("https://packages.example/ubuntu")
        );
        assert_eq!(public_origin("/var/lib/dpkg/status"), None);
    }
}
