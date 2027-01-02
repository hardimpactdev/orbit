//! What macOS Tool Managers say of installed packages: Homebrew's whole inventory and its install receipts, and which
//! packages an update check really covered. It works on captured output and files only, so Linux builds and tests it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use orbit_proto::conn_server::redact_url;
use orbit_proto::packages::{Installed, Origin, Source};
use orbit_proto::rpc::{ManagerScan, ScanState};
use orbit_proto::state::ToolUpdateState;
use serde::Deserialize;
use serde_json::{Value, json};

const RECEIPT: &str = "INSTALL_RECEIPT.json";
const FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Homebrew's prefix on Apple silicon and on Intel.
pub const MAC_BREW_PREFIXES: [&str; 2] = ["/opt/homebrew", "/usr/local"];

/// The installed versions of each package, the one in use first.
pub type Versions = BTreeMap<String, Vec<String>>;
/// What a manager's check said of each package it covered.
pub type Updates = BTreeMap<String, ToolUpdateState>;

/// An error about a file that is there but does not say what it should. It never quotes the file.
pub fn unreadable(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// A file's bytes, or none when there is no file. A file that is there and cannot be read whole is an error: what it holds
/// is unknown, not empty.
///
/// # Errors
/// The file is there and cannot be read.
pub fn present(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > FILE_BYTES {
        return Err(unreadable("the file is too large"));
    }
    Ok(Some(bytes))
}

/// [`present`] for a JSON file.
///
/// # Errors
/// The file is there and cannot be read or parsed.
pub fn present_json(path: &Path) -> io::Result<Option<Value>> {
    present(path)?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|_| unreadable("the file is not JSON")))
        .transpose()
}

/// The receipt of one installed version (keg) of a formula, or null when Homebrew wrote none.
///
/// # Errors
/// The receipt is there and cannot be read.
pub fn formula_receipt(prefix: &Path, name: &str, version: &str) -> io::Result<Value> {
    let path = prefix.join("Cellar").join(name).join(version).join(RECEIPT);
    Ok(present_json(&path)?.unwrap_or_default())
}

/// A URL a package's own files name, without a login, query or fragment.
pub fn public_origin(url: &str) -> Option<String> {
    let url = url.split(['?', '#']).next()?;
    url.contains("://")
        .then(|| orbit_redact::redact_credentials(&redact_url(url)))
}

/// The kegs of a formula, the one in use first, each as its receipt describes it. What a receipt leaves out stays unknown.
///
/// # Errors
/// A receipt is there and cannot be read.
pub fn formula(prefix: &Path, name: &str, versions: &[String]) -> io::Result<Vec<Installed>> {
    let keg = |(index, version): (usize, &String)| {
        let receipt = formula_receipt(prefix, name, version)?;
        let built = match receipt["poured_from_bottle"].as_bool() {
            Some(true) => Some("bottle"),
            Some(false) => Some("source"),
            None => None,
        };
        Ok(Installed {
            inactive: index > 0,
            source: receipt
                .pointer("/source/versions/stable")
                .and_then(Value::as_str)
                .map(|stable| Source {
                    name: name.to_owned(),
                    version: Some(stable.to_owned()),
                }),
            ..receipted(version, &receipt, built)
        })
    };
    versions.iter().enumerate().map(keg).collect()
}

/// The versions of a cask. Its one receipt is about one of them; an older Homebrew wrote none.
///
/// # Errors
/// The receipt is there and cannot be read.
pub fn cask(prefix: &Path, name: &str, versions: &[String]) -> io::Result<Vec<Installed>> {
    let path = prefix
        .join("Caskroom")
        .join(name)
        .join(".metadata")
        .join(RECEIPT);
    let receipt = present_json(&path)?.unwrap_or_default();
    let described = receipt.pointer("/source/version").and_then(Value::as_str);
    Ok(versions
        .iter()
        .enumerate()
        .map(|(index, version)| {
            let about = described == Some(version);
            Installed {
                inactive: index > 0,
                ..receipted(version, if about { &receipt } else { &Value::Null }, None)
            }
        })
        .collect())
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

/// Everything Homebrew has installed, not only what a user asked for, by manager (`brew`, `brew-cask`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Brew {
    pub packages: BTreeMap<String, Versions>,
    /// What `brew outdated` said of each of them, when it ran.
    pub updates: BTreeMap<String, Updates>,
}

#[derive(Deserialize)]
struct Info {
    #[serde(default)]
    formulae: Vec<Formula>,
    #[serde(default)]
    casks: Vec<Cask>,
}

#[derive(Deserialize)]
struct Formula {
    name: String,
    #[serde(default)]
    full_name: Option<String>,
    #[serde(default)]
    linked_keg: Option<String>,
    #[serde(default)]
    installed: Vec<Keg>,
}

#[derive(Deserialize)]
struct Keg {
    version: String,
}

#[derive(Deserialize)]
struct Cask {
    token: String,
    #[serde(default)]
    full_token: Option<String>,
    #[serde(default)]
    installed: Option<String>,
}

#[derive(Deserialize)]
struct Outdated {
    formulae: Vec<Offer>,
    casks: Vec<Offer>,
}

#[derive(Deserialize)]
struct Offer {
    name: String,
    current_version: String,
}

/// Reads `brew info --installed --json=v2` and, when the check ran, `brew outdated --greedy --json=v2`.
///
/// # Errors
/// The output is not what Homebrew prints.
pub fn brew(installed: &str, outdated: Option<&str>) -> Result<Brew, String> {
    let info: Info =
        serde_json::from_str(installed).map_err(|err| format!("parse brew info: {err}"))?;
    let outdated: Option<Outdated> = outdated
        .map(serde_json::from_str)
        .transpose()
        .map_err(|err| format!("parse brew outdated: {err}"))?;
    let mut brew = Brew::default();
    let (mut formulae, mut casks) = (Vec::new(), Vec::new());
    for formula in info.formulae {
        let mut versions: Vec<String> = formula.installed.into_iter().map(|k| k.version).collect();
        let used = formula
            .linked_keg
            .and_then(|linked| versions.iter().position(|version| *version == linked))
            .or(versions.len().checked_sub(1));
        if let Some(used) = used {
            versions[..=used].rotate_right(1);
            formulae.push((formula.name, formula.full_name, versions));
        }
    }
    for cask in info.casks {
        if let Some(version) = cask.installed {
            casks.push((cask.token, cask.full_token, vec![version]));
        }
    }
    for (manager, rows, offers) in [
        ("brew", formulae, outdated.as_ref().map(|o| &o.formulae)),
        ("brew-cask", casks, outdated.as_ref().map(|o| &o.casks)),
    ] {
        if let Some(offers) = offers {
            let updates = rows.iter().filter_map(|(name, full, versions)| {
                // `brew outdated` gives a package from another tap its full name.
                let offer = offers
                    .iter()
                    .find(|offer| offer.name == *name || Some(&offer.name) == full.as_ref());
                // It does not look for newer commits of a `HEAD` install.
                (offer.is_some() || !versions[0].starts_with("HEAD")).then(|| {
                    (
                        name.clone(),
                        ToolUpdateState {
                            available_version: offer.map(|offer| offer.current_version.clone()),
                            needs_quit: manager == "brew-cask" && offer.is_some(),
                            checked_version: Some(versions[0].clone()),
                        },
                    )
                })
            });
            brew.updates.insert(manager.into(), updates.collect());
        }
        let packages = rows.into_iter().map(|(name, _, versions)| (name, versions));
        brew.packages.insert(manager.into(), packages.collect());
    }
    Ok(brew)
}

/// Whether an update check answered. `composer`, `npm` and `pnpm` end with an error code both when something is outdated
/// and when they fail, and name a failure in the JSON itself.
pub fn json_check_answered(success: bool, stdout: &str) -> bool {
    match serde_json::from_str::<Value>(stdout) {
        Ok(Value::Object(answer)) => !answer.contains_key("error"),
        Ok(Value::Array(none)) => success && none.is_empty(),
        Ok(_) => false,
        Err(_) => success && stdout.trim().is_empty(),
    }
}

/// The packages of `npm ls --json` or `pnpm ls --json` that no registry serves: a check of the registry says nothing of
/// a linked folder, a file or a Git commit.
pub fn npm_unchecked(list: &str) -> BTreeSet<String> {
    let list: Value = serde_json::from_str(list).unwrap_or_default();
    let roots = match &list {
        Value::Array(roots) => roots.as_slice(),
        root => std::slice::from_ref(root),
    };
    roots
        .iter()
        .filter_map(|root| root.get("dependencies")?.as_object())
        .flatten()
        .filter(|(_, package)| {
            package["link"] == true
                || package["resolved"].as_str().is_some_and(|from| {
                    !from.starts_with("https://") && !from.starts_with("http://")
                })
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// Whether a registry can have published `version`: not a path, a branch or a commit.
pub fn registry_version(version: &str) -> bool {
    version
        .strip_prefix('v')
        .unwrap_or(version)
        .starts_with(|c: char| c.is_ascii_digit())
}

/// The last successful update check of each macOS manager.
#[derive(Debug, Clone, Copy)]
pub struct Checks<'a> {
    pub updates: &'a BTreeMap<String, Updates>,
    /// When each manager's check last succeeded. One that failed since keeps its time.
    pub checked_at: &'a BTreeMap<String, DateTime<Utc>>,
}

/// Has each complete manager in `managers` list all of `packages` with what the Mac knows of each. `prefixes` are where
/// Homebrew can be. A manager with a receipt that cannot be read is incomplete.
pub fn describe(
    managers: &mut [ManagerScan],
    packages: &BTreeMap<String, Versions>,
    prefixes: &[&Path],
    checks: Checks<'_>,
) {
    let prefix: Option<PathBuf> = prefixes
        .iter()
        .find(|prefix| prefix.join("bin/brew").exists())
        .map(|prefix| prefix.to_path_buf());
    for scan in managers
        .iter_mut()
        .filter(|scan| scan.scan_state == ScanState::Complete)
    {
        let Some(packages) = packages.get(&scan.manager) else {
            continue;
        };
        if let Err(error) = describe_one(scan, packages, prefix.as_deref(), checks) {
            tracing::warn!(%error, manager = %scan.manager, "a package receipt cannot be read");
            scan.fail();
        }
    }
}

fn describe_one(
    scan: &mut ManagerScan,
    packages: &Versions,
    prefix: Option<&Path>,
    checks: Checks<'_>,
) -> io::Result<()> {
    let updates = checks.updates.get(&scan.manager);
    let checked_at = checks.checked_at.get(&scan.manager);
    let mut rows: Vec<Value> = match scan.facts.remove("packages") {
        Some(Value::Array(rows)) => rows,
        _ => Vec::new(),
    };
    for (name, versions) in packages {
        let mut installed = match (scan.manager.as_str(), prefix) {
            ("brew", Some(prefix)) => formula(prefix, name, versions)?,
            ("brew-cask", Some(prefix)) => cask(prefix, name, versions)?,
            _ => versions
                .iter()
                .enumerate()
                .map(|(index, version)| Installed {
                    version: version.clone(),
                    inactive: index > 0,
                    ..Installed::default()
                })
                .collect(),
        };
        let Some(used) = installed.first_mut() else {
            continue;
        };
        used.candidate = updates
            .and_then(|updates| updates.get(name))
            .zip(checked_at)
            .and_then(|(update, at)| update.candidate(&used.version, *at))
            .map(Some);
        let version = used.version.clone();
        let installed = json!(installed);
        match rows.iter_mut().find(|row| row["name"] == name.as_str()) {
            Some(row) => row["installed"] = installed,
            None => rows.push(json!({"name": name, "version": version, "installed": installed})),
        }
    }
    scan.facts.insert("packages".into(), rows.into());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As Homebrew 5 writes them on macOS 27, cut to the keys read here and a few around them.
    const RECEIPT_JQ: &str = r#"{"homebrew_version":"5.0.9","poured_from_bottle":true,"installed_on_request":true,
        "arch":"arm64","built_on":{"os":"Macintosh","os_version":"macOS 27.0","cpu_family":"dunno"},
        "source":{"spec":"stable","tap":"homebrew/core","versions":{"stable":"1.8.2","head":null}}}"#;
    const RECEIPT_FIREFOX: &str = r#"{"homebrew_version":"5.0.9","arch":"arm64","built_on":{"os":"Macintosh","os_version":"macOS 27.0"},
        "source":{"tap":"homebrew/cask","version":"146.0"}}"#;
    /// `jq` keeps an older keg, `oniguruma` came as its dependency, `tool` is from another tap and `edge` follows a branch.
    const INFO: &str = r#"{"formulae":[
        {"name":"jq","full_name":"jq","tap":"homebrew/core","versions":{"stable":"1.9.0"},"linked_keg":"1.8.2_1",
         "installed":[{"version":"1.7.1","installed_on_request":true},{"version":"1.8.2_1","installed_on_request":true}]},
        {"name":"oniguruma","full_name":"oniguruma","tap":"homebrew/core","versions":{"stable":"6.9.10"},"linked_keg":"6.9.10",
         "installed":[{"version":"6.9.10","installed_as_dependency":true,"installed_on_request":false}]},
        {"name":"tool","full_name":"someone/tap/tool","tap":"someone/tap","versions":{"stable":"2"},"linked_keg":null,
         "installed":[{"version":"1","installed_on_request":true}]},
        {"name":"edge","full_name":"edge","versions":{"stable":"1"},"linked_keg":"HEAD-abc1234",
         "installed":[{"version":"HEAD-abc1234","installed_on_request":true}]}],
      "casks":[{"token":"firefox","full_token":"firefox","version":"146.0","installed":"146.0"}]}"#;
    const OUTDATED: &str = r#"{"formulae":[
        {"name":"jq","installed_versions":["1.7.1","1.8.2_1"],"current_version":"1.9.0","pinned":false,"pinned_version":null},
        {"name":"someone/tap/tool","installed_versions":["1"],"current_version":"2","pinned":false,"pinned_version":null}],
      "casks":[]}"#;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn scan(manager: &str, packages: Value) -> ManagerScan {
        ManagerScan {
            manager: manager.into(),
            scan_state: ScanState::Complete,
            facts: json!({"packages": packages}).as_object().unwrap().clone(),
        }
    }

    fn update(available: Option<&str>, checked: &str) -> ToolUpdateState {
        ToolUpdateState {
            available_version: available.map(str::to_owned),
            needs_quit: false,
            checked_version: Some(checked.into()),
        }
    }

    #[test]
    fn homebrews_inventory_has_dependencies_and_every_keg() {
        let found = brew(INFO, Some(OUTDATED)).unwrap();
        let versions = |name: &str| found.packages["brew"][name].clone();
        assert_eq!(versions("jq"), ["1.8.2_1", "1.7.1"]);
        assert_eq!(versions("oniguruma"), ["6.9.10"]);
        assert_eq!(found.packages["brew-cask"]["firefox"], ["146.0"]);

        let updates = &found.updates["brew"];
        assert_eq!(updates["jq"], update(Some("1.9.0"), "1.8.2_1"));
        assert_eq!(updates["oniguruma"], update(None, "6.9.10"));
        assert_eq!(updates["tool"], update(Some("2"), "1"));
        assert!(
            !updates.contains_key("edge"),
            "no check looks at its branch"
        );

        // Without a check nothing is said of updates, and output of another shape is an error.
        assert!(brew(INFO, None).unwrap().updates.is_empty());
        assert!(brew(INFO, Some("{}")).is_err());
        assert!(brew("Warning: synthetic", None).is_err());
    }

    #[test]
    fn a_mac_scan_carries_receipts_and_only_what_each_check_covered() {
        let prefix = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = prefix.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("bin/brew", "");
        write("Cellar/jq/1.8.2_1/INSTALL_RECEIPT.json", RECEIPT_JQ);
        write(
            "Caskroom/firefox/.metadata/INSTALL_RECEIPT.json",
            RECEIPT_FIREFOX,
        );
        let found = brew(INFO, Some(OUTDATED)).unwrap();
        let mut packages = found.packages.clone();
        let crates = [
            ("ripgrep", "15.0.0"),
            ("local", "0.1.0"),
            ("since", "1"),
            ("moved", "3"),
        ];
        packages.insert(
            "cargo".into(),
            crates
                .map(|(name, version)| (name.to_owned(), vec![version.to_owned()]))
                .into(),
        );
        let mut updates = found.updates;
        // `local` is not from a registry, `since` was installed after the check, and `moved` was updated past it.
        updates.insert(
            "cargo".into(),
            [
                ("ripgrep", update(None, "15.0.0")),
                ("moved", update(None, "2")),
            ]
            .map(|(name, update)| (name.to_owned(), update))
            .into(),
        );
        let checked_at = ["brew", "brew-cask", "cargo"]
            .map(|manager| (manager.to_owned(), at("2027-01-01T08:00:00Z")))
            .into();
        let checks = Checks {
            updates: &updates,
            checked_at: &checked_at,
        };
        let asked_for = || {
            [
                scan("brew", json!([{"name": "jq", "version": "1.8.2_1"}])),
                scan(
                    "brew-cask",
                    json!([{"name": "firefox", "version": "146.0"}]),
                ),
                scan("cargo", json!([])),
            ]
        };
        let prefixes = [Path::new("/nonexistent"), prefix.path()];
        let mut managers = asked_for();
        describe(&mut managers, &packages, &prefixes, checks);

        let seen = |manager: usize, name: &str| {
            let rows = managers[manager].facts["packages"].as_array().unwrap();
            rows.iter().find(|row| row["name"] == name).unwrap()["installed"].clone()
        };
        assert_eq!(
            seen(0, "jq"),
            json!([{"version": "1.8.2_1", "architecture": "arm64", "release": "macOS 27.0",
                "source": {"name": "jq", "version": "1.8.2"},
                "provenance": [{"origin": "homebrew/core", "channel": "bottle"}],
                "candidate": {"version": "1.9.0", "checked_at": "2027-01-01T08:00:00Z"}},
               {"version": "1.7.1", "inactive": true}])
        );
        assert_eq!(
            seen(0, "oniguruma"),
            json!([{"version": "6.9.10", "candidate": {"version": "6.9.10", "checked_at": "2027-01-01T08:00:00Z"}}])
        );
        assert_eq!(
            seen(1, "firefox"),
            json!([{"version": "146.0", "architecture": "arm64", "release": "macOS 27.0",
                "provenance": [{"origin": "homebrew/cask"}],
                "candidate": {"version": "146.0", "checked_at": "2027-01-01T08:00:00Z"}}])
        );
        assert_eq!(seen(2, "ripgrep")[0]["candidate"]["version"], "15.0.0");
        for name in ["local", "since", "moved"] {
            assert!(seen(2, name)[0].get("candidate").is_none(), "{name}");
        }
        assert!(seen(0, "edge")[0].get("candidate").is_none());

        // A receipt that is cut off: Homebrew's list is incomplete, and the others are not touched.
        write("Cellar/jq/1.8.2_1/INSTALL_RECEIPT.json", &RECEIPT_JQ[..40]);
        let mut managers = asked_for();
        describe(&mut managers, &packages, &prefixes, checks);
        let states = managers.map(|scan| scan.scan_state);
        assert_eq!(
            states,
            [
                ScanState::Incomplete,
                ScanState::Complete,
                ScanState::Complete
            ]
        );
    }

    #[test]
    fn a_failed_check_is_told_from_one_that_found_updates() {
        // npm ends with 1 in both cases.
        assert!(json_check_answered(
            false,
            r#"{"typescript":{"current":"5.7.0","latest":"5.8.0"}}"#
        ));
        assert!(!json_check_answered(
            false,
            r#"{"error":{"code":"ENOTFOUND","summary":"synthetic"}}"#
        ));
        assert!(!json_check_answered(false, ""));
        assert!(!json_check_answered(false, "synthetic failure"));
        assert!(json_check_answered(true, ""));
        assert!(json_check_answered(true, r#"{"installed":[]}"#));

        let npm = r#"{"dependencies":{"a":{"version":"1.0.0","resolved":"https://registry.npmjs.org/a/-/a-1.0.0.tgz"},
            "b":{"version":"1.0.0","resolved":"file:../../src/b","link":true},
            "c":{"version":"1.0.0","resolved":"git+ssh://git@github.com/synthetic/c.git#abc"}}}"#;
        assert_eq!(
            npm_unchecked(npm).into_iter().collect::<Vec<_>>(),
            ["b", "c"]
        );
        assert!(registry_version("v1.2") && registry_version("1.2"));
        assert!(!registry_version("dev-main") && !registry_version("link:../x"));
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
