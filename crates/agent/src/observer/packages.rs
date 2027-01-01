//! Installed packages per Tool Manager, read from each manager's own state files. Only apt's candidates come from a command,
//! the read-only `apt-cache policy`. `tool.scan` and `tool.manager_list` answer from it.
//!
//! Ported from `apps/agent/src/packages.rs` (hardimpactdev/orbit `main`).

pub(super) mod candidates;

use base64::Engine;
use candidates::Candidates;
use orbit_agent::package_evidence::{self, present, present_json, unreadable};
use orbit_proto::packages::{ANSWER_BYTES, Installed, Origin, Source, pack};
use orbit_proto::rpc::{ManagerScan, ScanState, ToolScanReply};
use orbit_proto::state::AptRepositoryState;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::Path;

/// A state or key file larger than this is left out.
const FILE_BYTES: u64 = 65_536;
const MAX_FILES: usize = 256;

/// Each installed package in dpkg's status database by name: its `install ok installed` and `hold ok installed` stanzas,
/// one for each architecture, in dpkg's order. dpkg names the source package only where it differs from the binary one.
/// False when that is not all of them: a stanza is cut off, or dpkg is in the middle of changing its package.
fn dpkg_packages(status: &str) -> (BTreeMap<String, Vec<Installed>>, bool) {
    let mut packages: BTreeMap<String, Vec<Installed>> = BTreeMap::new();
    let mut whole = true;
    for stanza in status.split("\n\n") {
        let field = |key: &str| {
            stanza.lines().find_map(|line| {
                line.strip_prefix(key)
                    .and_then(|rest| rest.strip_prefix(": "))
            })
        };
        let held = match field("Status") {
            Some("install ok installed") => false,
            Some("hold ok installed") => true,
            Some(other) => {
                whole &= other.ends_with(" config-files") || other.ends_with(" not-installed");
                continue;
            }
            None => {
                whole &= stanza.trim().is_empty();
                continue;
            }
        };
        let (Some(name), Some(version)) = (field("Package"), field("Version")) else {
            whole = false;
            continue;
        };
        // `Source: glibc` or `Source: glibc (2.43-2)`.
        let (source, source_version) = field("Source").map_or((name, version), |source| {
            source
                .split_once(" (")
                .map_or((source, version), |(name, rest)| {
                    (name, rest.trim_end_matches(')'))
                })
        });
        packages
            .entry(name.to_owned())
            .or_default()
            .push(Installed {
                version: version.to_owned(),
                architecture: field("Architecture").map(str::to_owned),
                held,
                source: Some(Source {
                    name: source.to_owned(),
                    version: Some(source_version.to_owned()),
                }),
                ..Installed::default()
            });
    }
    (packages, whole)
}

/// The rows of `packages`: each name once with its first version, `held` when any of its architectures is, and every
/// architecture apart in `installed` with what apt knows of it.
fn apt_rows(
    packages: BTreeMap<String, Vec<Installed>>,
    candidates: Option<&Candidates>,
) -> Vec<Value> {
    packages
        .into_iter()
        .map(|(name, mut installed)| {
            for one in &mut installed {
                if let (Some(candidates), Some(arch)) = (candidates, &one.architecture) {
                    one.provenance = candidates.provenance(&name, arch, &one.version);
                    one.candidate = candidates.candidate(&name, arch, &one.version);
                }
            }
            let mut row = json!({"name": name, "version": installed[0].version});
            if installed.iter().any(|one| one.held) {
                row["held"] = json!(true);
            }
            row["installed"] = json!(installed);
            row
        })
        .collect()
}

/// [`apt_rows`] of a status database alone.
#[cfg(test)]
pub fn apt_packages(status: &str) -> Vec<Value> {
    apt_rows(dpkg_packages(status).0, None)
}

/// The release of the distribution whose packages apt installs, such as `Ubuntu 26.04`.
fn distribution_release(os_release: &str) -> Option<String> {
    let field = |key: &str| {
        os_release
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            .map(|value| value.trim_matches('"'))
            .filter(|value| !value.is_empty())
    };
    Some(format!("{} {}", field("NAME")?, field("VERSION_ID")?))
}

/// dpkg's status database.
pub const DPKG_STATUS: &str = "/var/lib/dpkg/status";

/// Each installed or held package with its version, from one read of dpkg's status. A node
/// without dpkg has none.
pub fn installed() -> BTreeMap<String, String> {
    let status = std::fs::read_to_string(DPKG_STATUS).unwrap_or_default();
    dpkg_packages(&status)
        .0
        .into_iter()
        .filter_map(|(name, installed)| Some((name, installed.into_iter().next()?.version)))
        .collect()
}

/// Bounded source and keyring evidence for the managed repositories.
pub fn apt_repositories(prefix: &str) -> BTreeMap<String, AptRepositoryState> {
    let source_dir = Path::new("/etc/apt/sources.list.d");
    let keyring_dir = Path::new("/etc/apt/keyrings");
    let tag = format!("{prefix}-");
    let Ok(entries) = std::fs::read_dir(source_dir) else {
        return BTreeMap::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let file = entry.file_name();
            let stem = file.to_str()?.strip_suffix(".sources")?;
            let name = stem.strip_prefix(&tag)?;
            let source = small_file_bytes(&entry.path())?;
            let keyring = small_file_bytes(&keyring_dir.join(format!("{stem}.gpg")))?;
            let fingerprints = orbit_proto::apt_repository::openpgp_primary_fingerprints(&keyring);
            let [primary_fingerprint]: [String; 1] = fingerprints.try_into().ok()?;
            Some((
                name.to_owned(),
                AptRepositoryState {
                    sources_sha256: format!("{:x}", Sha256::digest(source)),
                    primary_fingerprint,
                },
            ))
        })
        .take(MAX_FILES)
        .collect()
}

/// The apt fact of the dpkg folder `scope`: installed packages with their candidates, the source files and the public
/// signing keys, which the Hub compares with a Tool's repository.
fn apt(scope: &Path) -> io::Result<Value> {
    let status = present(&scope.join("status"))?.unwrap_or_default();
    let (packages, whole) = dpkg_packages(&String::from_utf8_lossy(&status));
    if !whole {
        return Err(unreadable("dpkg's status is not settled"));
    }
    let named: Vec<(String, String)> = packages
        .iter()
        .flat_map(|(name, installed)| {
            installed
                .iter()
                .filter_map(|one| Some((name.clone(), one.architecture.clone()?)))
        })
        .collect();
    // dpkg itself is always of the native architecture.
    let candidates = packages
        .get("dpkg")
        .and_then(|installed| installed.first()?.architecture.clone())
        .and_then(|native| candidates::read(&named, &native));
    let mut sources = small_files(Path::new("/etc/apt/sources.list.d"), &[".list", ".sources"]);
    if let Some(main) = small_file(Path::new("/etc/apt/sources.list")) {
        sources.insert(0, main);
    }
    let mut keys = small_files(Path::new("/etc/apt/keyrings"), &[".gpg", ".asc"]);
    keys.extend(small_files(
        Path::new("/usr/share/keyrings"),
        &[".gpg", ".asc"],
    ));
    keys.truncate(MAX_FILES);
    let release = present(Path::new("/etc/os-release"))?
        .and_then(|text| distribution_release(&String::from_utf8_lossy(&text)));
    Ok(json!({
        "release": release,
        "packages": apt_rows(packages, candidates.as_deref()),
        "sources": sources,
        "keys": keys,
    }))
}

/// Reads a small file if its directory entry is a regular file.
fn small_file_bytes(path: &Path) -> Option<Vec<u8>> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > FILE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= FILE_BYTES).then_some(bytes)
}

/// One regular file of at most 64 KiB: its path, sha256 and content as base64.
fn small_file(path: &Path) -> Option<Value> {
    let bytes = small_file_bytes(path)?;
    Some(json!({
        "path": path.to_string_lossy(),
        "sha256": format!("{:x}", Sha256::digest(&bytes)),
        "content": base64::engine::general_purpose::STANDARD.encode(&bytes),
    }))
}

/// The regular files directly in `dir` whose names end with one of `suffixes`, sorted.
fn small_files(dir: &Path, suffixes: &[&str]) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            suffixes.iter().any(|suffix| name.ends_with(suffix))
        })
        .collect();
    paths.sort();
    paths
        .iter()
        .filter_map(|path| small_file(path))
        .take(MAX_FILES)
        .collect()
}

/// Composer's global scope: the root packages it requires and every installed package with its version. A scope in which
/// nothing was ever installed has no `vendor/composer`.
fn composer(scope: &Path) -> io::Result<Value> {
    let manifest = present_json(&scope.join("composer.json"))?.unwrap_or_default();
    let roots: Vec<String> = manifest
        .get("require")
        .and_then(Value::as_object)
        .map(|require| require.keys().cloned().collect())
        .unwrap_or_default();
    let vendor = scope.join("vendor/composer");
    let rows = match present_json(&vendor.join("installed.json"))? {
        // Composer 1 wrote the list alone.
        Some(Value::Array(rows)) => rows,
        Some(Value::Object(mut installed)) => match installed.remove("packages") {
            Some(Value::Array(rows)) => rows,
            _ => return Err(unreadable("installed.json lists no packages")),
        },
        Some(_) => return Err(unreadable("installed.json lists no packages")),
        None if vendor.try_exists()? => return Err(unreadable("installed.json is missing")),
        None => Vec::new(),
    };
    let mut packages = named_versions(&rows, "name", "version")?;
    for package in &mut packages {
        let origin = rows
            .iter()
            .find(|row| row["name"] == package["name"])
            .and_then(|row| row.pointer("/source/url").or(row.pointer("/dist/url")))
            .and_then(Value::as_str)
            .and_then(package_evidence::public_origin);
        if let Some(origin) = origin {
            package["installed"] = json!([Installed {
                version: package["version"].as_str().unwrap_or_default().to_owned(),
                provenance: vec![Origin {
                    origin,
                    channel: None
                }],
                ..Installed::default()
            }]);
        }
    }
    Ok(json!({"roots": roots, "packages": packages}))
}

/// Vite+ global packages, one record per command in `bins/`, by package name.
fn vp(home: &Path) -> io::Result<Value> {
    let mut rows = Vec::new();
    for entry in entries(&home.join("bins"))? {
        if !entry.file_name().to_string_lossy().ends_with(".json") || !entry.file_type()?.is_file()
        {
            continue;
        }
        let row = present_json(&entry.path())?.ok_or(io::ErrorKind::NotFound)?;
        if row.get("source").and_then(Value::as_str) == Some("vp") {
            rows.push(row);
        }
    }
    Ok(json!({"packages": named_versions(&rows, "package", "version")?}))
}

/// Homebrew formulae from their install receipts, and casks from the Caskroom, each with its installed versions. A
/// formula also names the version its `opt` link points at, the one Homebrew uses, and then its receipt is that keg's.
fn brew(prefix: &Path) -> io::Result<Value> {
    let mut formulae = Vec::new();
    for (name, versions) in versions(&prefix.join("Cellar"))? {
        let linked = linked(prefix, &name, &versions);
        let used = used_first(&versions, linked.as_ref());
        let receipt = used
            .first()
            .map(|version| package_evidence::formula_receipt(prefix, &name, version))
            .transpose()?
            .unwrap_or_default();
        let dependencies: Vec<Value> = receipt
            .get("runtime_dependencies")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| row.get("full_name").cloned())
                    .collect()
            })
            .unwrap_or_default();
        let mut formula = json!({
            "name": name,
            "versions": versions,
            "tap": receipt.pointer("/source/tap"),
            "on_request": receipt.get("installed_on_request"),
            "dependencies": dependencies,
            "installed": package_evidence::formula(prefix, &name, &used)?,
        });
        if let Some(linked) = linked {
            formula["linked"] = json!(linked);
        }
        formulae.push(formula);
    }
    let casks = versions(&prefix.join("Caskroom"))?
        .into_iter()
        .map(|(name, versions)| {
            let used = used_first(&versions, None);
            let installed = package_evidence::cask(prefix, &name, &used)?;
            Ok(json!({"name": name, "versions": versions, "installed": installed}))
        })
        .collect::<io::Result<Vec<Value>>>()?;
    Ok(json!({"formulae": formulae, "casks": casks}))
}

/// `versions` with the one in use first: the linked one, or else the last.
fn used_first(versions: &[String], linked: Option<&String>) -> Vec<String> {
    let used = linked.or(versions.last());
    used.into_iter()
        .chain(versions.iter().filter(|version| Some(*version) != used))
        .cloned()
        .collect()
}

/// The `packages` fact of one manager from the first candidate path that exists, or None for an unknown manager or
/// when no candidate exists.
///
/// # Errors
/// The scope is there, and a file in it cannot be read or understood. What is installed is then unknown.
pub fn observe(manager: &str, candidates: &[String]) -> io::Result<Option<Value>> {
    // A Vite+ or Homebrew store counts only with its program, as the manager's own scan chooses it; a cache-only
    // `~/.vite-plus` is not a store.
    let program = match manager {
        "vp" => Some("bin/vp"),
        "brew" => Some("bin/brew"),
        _ => None,
    };
    let Some(scope) = candidates
        .iter()
        .map(Path::new)
        .find(|path| program.map_or(path.exists(), |program| path.join(program).is_file()))
    else {
        return Ok(None);
    };
    let mut data = match manager {
        "apt" => apt(scope)?,
        "composer" => composer(scope)?,
        "vp" => vp(scope)?,
        "brew" => brew(scope)?,
        _ => return Ok(None),
    };
    data["scope"] = json!(scope.to_string_lossy());
    Ok(Some(data))
}

/// The entries of a folder; none when there is no folder.
fn entries(dir: &Path) -> io::Result<Vec<std::fs::DirEntry>> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries.collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// The version `<prefix>/opt/<name>` links to as `../Cellar/<name>/<version>`, when it is one of the installed versions.
fn linked(prefix: &Path, name: &str, versions: &[String]) -> Option<String> {
    let target = std::fs::read_link(prefix.join("opt").join(name)).ok()?;
    let version = target.file_name()?.to_str()?;
    (target == Path::new("../Cellar").join(name).join(version)
        && versions.iter().any(|known| known == version))
    .then(|| version.to_owned())
}

/// `<root>/<name>/<version>` directories as name → sorted versions.
fn versions(root: &Path) -> io::Result<BTreeMap<String, Vec<String>>> {
    let mut found = BTreeMap::new();
    for entry in entries(root)? {
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let mut list = Vec::new();
        for version in entries(&entry.path())? {
            let name = version.file_name().to_string_lossy().into_owned();
            if version.file_type()?.is_dir() && !name.starts_with('.') {
                list.push(name);
            }
        }
        list.sort();
        if !list.is_empty() {
            found.insert(entry.file_name().to_string_lossy().into_owned(), list);
        }
    }
    Ok(found)
}

/// `{name, version}` rows from JSON rows, by name, the first one of a name kept.
fn named_versions(rows: &[Value], name: &str, version: &str) -> io::Result<Vec<Value>> {
    let mut packages = BTreeMap::new();
    for row in rows {
        let (Some(name), Some(version)) = (
            row.get(name).and_then(Value::as_str),
            row.get(version).and_then(Value::as_str),
        ) else {
            return Err(unreadable("a package has no name or version"));
        };
        packages
            .entry(name.to_owned())
            .or_insert_with(|| version.to_owned());
    }
    Ok(packages
        .into_iter()
        .map(|(name, version)| json!({"name": name, "version": version}))
        .collect())
}

/// The release Tools in place under `tools` (`/opt/<prefix>/tools`): each link in `bin/` that points
/// into `<package>/<version folder>` names the package, and that folder's `.orbit-version` its
/// version. A link Orbit did not make is left out.
pub fn release_versions(tools: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(links) = std::fs::read_dir(tools.join("bin")) else {
        return out;
    };
    for link in links.flatten() {
        let Ok(target) = std::fs::read_link(link.path()) else {
            continue;
        };
        let Ok(rest) = target.strip_prefix(tools) else {
            continue;
        };
        let mut parts = rest.components();
        let (Some(package), Some(folder)) = (parts.next(), parts.next()) else {
            continue;
        };
        let folder = tools.join(package).join(folder);
        if let Ok(version) = std::fs::read_to_string(folder.join(".orbit-version")) {
            let package = package.as_os_str().to_string_lossy().into_owned();
            out.insert(package, version.trim().to_owned());
        }
    }
    out
}

/// The Tool Managers in scan order.
pub const MANAGERS: &[&str] = &["apt", "composer", "vp", "brew"];

/// The managers whose packages `tool.install`, `tool.update`, `tool.remove` and `tool.converge` write.
pub const WRITABLE: &[&str] = &["apt", "release"];

/// Where each manager keeps its packages, first match wins. `opt` is the agent's `/opt/<prefix>`, so each prefix reads its own
/// Composer and Vite+ scopes, never the running Orbit's.
pub fn candidates(manager: &str, opt: &str) -> Vec<String> {
    match manager {
        "apt" => vec!["/var/lib/dpkg".into()],
        "composer" => vec![format!("{opt}/composer")],
        "vp" => vec![format!("{opt}/vite-plus")],
        "brew" => vec!["/home/linuxbrew/.linuxbrew".into()],
        _ => Vec::new(),
    }
}

/// `tool.scan`: each manager's installed packages, `scan_state` `complete`, `not_observed` when its scope is absent, or
/// `incomplete` when it is there and cannot be read whole. Reports packages; it registers nothing.
pub fn scan(opt: &str) -> ToolScanReply {
    scan_in(|manager| candidates(manager, opt))
}

fn scan_in(scopes: impl Fn(&str) -> Vec<String>) -> ToolScanReply {
    let mut managers: Vec<ManagerScan> = MANAGERS
        .iter()
        .map(|manager| {
            let scopes = scopes(manager);
            let (scan_state, facts) = match observe(manager, &scopes) {
                Ok(Some(Value::Object(facts))) => (ScanState::Complete, facts),
                Ok(_) => (ScanState::NotObserved, serde_json::Map::new()),
                Err(error) => {
                    tracing::warn!(%error, manager, "the installed packages cannot be read");
                    (ScanState::Incomplete, serde_json::Map::new())
                }
            };
            ManagerScan {
                manager: (*manager).to_owned(),
                scan_state,
                facts,
            }
        })
        .collect();
    pack(&mut managers, ANSWER_BYTES);
    ToolScanReply { managers }
}

/// `tool.manager_list`: each manager, `active` when its scope is on the node and `uninstalled` otherwise, and whether
/// the agent writes its packages.
pub fn managers(opt: &str) -> Value {
    let rows: Vec<Value> = MANAGERS
        .iter()
        .map(|manager| {
            let program = match *manager {
                "vp" => Some("bin/vp"),
                "brew" => Some("bin/brew"),
                _ => None,
            };
            let scope = candidates(manager, opt).into_iter().find(|path| {
                let path = Path::new(path);
                program.map_or(path.exists(), |program| path.join(program).is_file())
            });
            json!({
                "manager": manager,
                "state": if scope.is_some() { "active" } else { "uninstalled" },
                "scope": scope,
                "writes": WRITABLE.contains(manager),
            })
        })
        .chain(std::iter::once(json!({
            // A release Tool needs no manager setup: its tarball holds the binary.
            "manager": "release",
            "state": "active",
            "scope": format!("{opt}/tools"),
            "writes": true,
        })))
        .collect();
    json!({ "managers": rows })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apt_keeps_installed_packages_once_by_name() {
        let status = "Package: jq\nStatus: install ok installed\nVersion: 1.7\n\nPackage: gone\nStatus: deinstall ok config-files\nVersion: 1\n\nPackage: libc6\nStatus: install ok installed\nArchitecture: amd64\nVersion: 2.39\n\nPackage: libc6\nStatus: install ok installed\nArchitecture: i386\nVersion: 2.39\n";

        assert_eq!(
            apt_packages(status),
            vec![
                json!({"name": "jq", "version": "1.7", "installed": [
                    {"version": "1.7", "source": {"name": "jq", "version": "1.7"}}]}),
                json!({"name": "libc6", "version": "2.39", "installed": [
                    {"version": "2.39", "architecture": "amd64", "source": {"name": "libc6", "version": "2.39"}},
                    {"version": "2.39", "architecture": "i386", "source": {"name": "libc6", "version": "2.39"}}]})
            ]
        );
    }

    #[test]
    fn apt_keeps_held_packages_marked_held() {
        let status = "Package: php8.5-xml\nStatus: hold ok installed\nVersion: 8.5.0-1\n\nPackage: jq\nStatus: install ok installed\nVersion: 1.7\n\nPackage: held-gone\nStatus: hold ok config-files\nVersion: 1\n";

        assert_eq!(
            apt_packages(status),
            vec![
                json!({"name": "jq", "version": "1.7", "installed": [
                    {"version": "1.7", "source": {"name": "jq", "version": "1.7"}}]}),
                json!({"name": "php8.5-xml", "version": "8.5.0-1", "held": true, "installed": [
                    {"version": "8.5.0-1", "held": true, "source": {"name": "php8.5-xml", "version": "8.5.0-1"}}]})
            ]
        );
    }

    #[test]
    fn apt_marks_a_package_held_when_any_architecture_is_held() {
        let amd64 = "Package: libfoo\nStatus: STATUS ok installed\nArchitecture: amd64\nSource: foo (1.0-0)\nVersion: 1.0-1\n";
        let i386 =
            "Package: libfoo\nStatus: STATUS ok installed\nArchitecture: i386\nVersion: 1.0-1\n";
        let checked = chrono::DateTime::UNIX_EPOCH;
        let candidates = candidates::tests::captured(checked);
        for (held_arch, other) in [("i386", "amd64"), ("amd64", "i386")] {
            let status = |arch| if arch == held_arch { "hold" } else { "install" };
            let status = format!(
                "{}\n{}",
                amd64.replace("STATUS", status("amd64")),
                i386.replace("STATUS", status("i386"))
            );
            let (packages, whole) = dpkg_packages(&status);
            assert!(whole);
            let rows = apt_rows(packages, Some(&candidates));
            assert_eq!(rows.len(), 1);
            let row = &rows[0];
            assert_eq!(
                (&row["name"], &row["version"], &row["held"]),
                (&json!("libfoo"), &json!("1.0-1"), &json!(true))
            );
            // Each architecture keeps its own hold, source and candidate. The candidate is as old as apt's index.
            let one = |arch: &str| {
                let installed = row["installed"].as_array().unwrap();
                assert_eq!(installed.len(), 2);
                installed
                    .iter()
                    .find(|one| one["architecture"] == arch)
                    .unwrap()
                    .clone()
            };
            assert_eq!(one(held_arch)["held"], true);
            assert!(one(other).get("held").is_none());
            assert_eq!(
                one("amd64")["source"],
                json!({"name": "foo", "version": "1.0-0"})
            );
            assert_eq!(
                one("i386")["source"],
                json!({"name": "libfoo", "version": "1.0-1"})
            );
            assert_eq!(one("amd64")["candidate"]["version"], "1.0-2");
            assert_eq!(one("i386")["candidate"]["version"], "1.0-1");
            assert_eq!(one("amd64")["candidate"]["checked_at"], json!(checked));
            assert_eq!(
                one("amd64")["provenance"],
                json!([{"origin": "http://archive.ubuntu.com/ubuntu", "channel": "resolute/main"}])
            );
        }
    }

    #[test]
    fn a_release_needs_both_names() {
        let ubuntu = "PRETTY_NAME=\"Ubuntu 26.04.1 LTS\"\nNAME=\"Ubuntu\"\nVERSION_ID=\"26.04\"\n";
        assert_eq!(
            distribution_release(ubuntu).as_deref(),
            Some("Ubuntu 26.04")
        );
        assert_eq!(distribution_release("NAME=\"Debian GNU/Linux\"\n"), None);
    }

    fn dir(name: &str) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("orbit-packages-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn composer_reports_roots_and_installed_versions() {
        let scope = dir("composer");
        std::fs::create_dir_all(scope.join("vendor/composer")).unwrap();
        std::fs::write(
            scope.join("composer.json"),
            r#"{"require":{"laravel/installer":"^5"}}"#,
        )
        .unwrap();
        std::fs::write(scope.join("vendor/composer/installed.json"),
            r#"{"packages":[{"name":"laravel/installer","version":"v5.32.0"},{"name":"symfony/console","version":"v7.3.0","source":{"type":"git","url":"https://token:synthetic-secret@github.com/symfony/console.git"}}]}"#).unwrap();

        assert_eq!(
            composer(&scope).unwrap(),
            json!({"roots": ["laravel/installer"], "packages": [
            {"name": "laravel/installer", "version": "v5.32.0"}, {"name": "symfony/console", "version": "v7.3.0", "installed": [
                {"version": "v7.3.0", "provenance": [{"origin": "https://github.com/symfony/console.git"}]}]}]})
        );
        std::fs::remove_dir_all(&scope).unwrap();
    }

    #[test]
    fn vp_reports_each_global_package_once() {
        let home = dir("vp");
        std::fs::create_dir_all(home.join("bins")).unwrap();
        std::fs::write(home.join("bins/claude.json"), r#"{"name":"claude","package":"@anthropic-ai/claude-code","version":"2.1.286","source":"vp"}"#).unwrap();
        std::fs::write(
            home.join("bins/node.json"),
            r#"{"name":"node","package":"node","version":"24","source":"runtime"}"#,
        )
        .unwrap();

        assert_eq!(
            vp(&home).unwrap(),
            json!({"packages": [{"name": "@anthropic-ai/claude-code", "version": "2.1.286"}]})
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_vp_store_counts_only_with_its_program() {
        let cache = dir("vp-cache");
        let store = dir("vp-store");
        std::fs::create_dir_all(store.join("bin")).unwrap();
        std::fs::write(store.join("bin/vp"), "").unwrap();
        let candidates = [
            cache.to_string_lossy().into_owned(),
            store.to_string_lossy().into_owned(),
        ];

        assert_eq!(
            observe("vp", &candidates).unwrap().unwrap()["scope"],
            json!(store.to_string_lossy())
        );
        assert!(observe("unknown", &candidates).unwrap().is_none());
        std::fs::remove_dir_all(&cache).unwrap();
        std::fs::remove_dir_all(&store).unwrap();
    }

    #[test]
    fn brew_reads_formula_receipts_and_casks() {
        let prefix = dir("brew");
        std::fs::create_dir_all(prefix.join("Cellar/jq/1.8.2")).unwrap();
        std::fs::write(prefix.join("Cellar/jq/1.8.2/INSTALL_RECEIPT.json"),
            r#"{"installed_on_request":true,"poured_from_bottle":true,"arch":"x86_64","built_on":{"os":"Linux","os_version":"Ubuntu 22.04.5 LTS"},"source":{"tap":"homebrew/core","versions":{"stable":"1.8.2"}},"runtime_dependencies":[{"full_name":"oniguruma"}]}"#).unwrap();
        // A second version that Homebrew keeps, without a receipt: nothing but its version is known.
        std::fs::create_dir_all(prefix.join("Cellar/jq/1.7.1")).unwrap();
        std::fs::create_dir_all(prefix.join("Caskroom/firefox/140.0")).unwrap();

        assert_eq!(
            brew(&prefix).unwrap(),
            json!({
                "formulae": [{"name": "jq", "versions": ["1.7.1", "1.8.2"], "tap": "homebrew/core", "on_request": true, "dependencies": ["oniguruma"],
                    "installed": [
                        {"version": "1.8.2", "architecture": "x86_64", "release": "Ubuntu 22.04.5 LTS",
                         "source": {"name": "jq", "version": "1.8.2"},
                         "provenance": [{"origin": "homebrew/core", "channel": "bottle"}]},
                        {"version": "1.7.1", "inactive": true},
                    ]}],
                "casks": [{"name": "firefox", "versions": ["140.0"], "installed": [{"version": "140.0"}]}],
            })
        );
        std::fs::remove_dir_all(&prefix).unwrap();
    }

    #[test]
    fn brew_reads_the_receipt_of_the_linked_keg() {
        let prefix = dir("brew-receipt");
        let core = r#"{"installed_on_request":true,"source":{"tap":"homebrew/core"},"runtime_dependencies":[]}"#;
        let other = r#"{"installed_on_request":false,"source":{"tap":"someone/tap"},"runtime_dependencies":[{"full_name":"oniguruma"}]}"#;
        std::fs::create_dir_all(prefix.join("opt")).unwrap();
        // `1.9` sorts after `1.10`, so the last folder and the linked one differ in both directions.
        for (name, linked, linked_receipt, stale_receipt) in
            [("jq", "1.10", core, other), ("yq", "1.9", other, core)]
        {
            let stale = if linked == "1.10" { "1.9" } else { "1.10" };
            for (version, receipt) in [(linked, linked_receipt), (stale, stale_receipt)] {
                let keg = prefix.join("Cellar").join(name).join(version);
                std::fs::create_dir_all(&keg).unwrap();
                std::fs::write(keg.join("INSTALL_RECEIPT.json"), receipt).unwrap();
            }
            std::os::unix::fs::symlink(
                format!("../Cellar/{name}/{linked}"),
                prefix.join("opt").join(name),
            )
            .unwrap();
        }

        assert_eq!(
            brew(&prefix).unwrap()["formulae"],
            json!([
                {"name": "jq", "versions": ["1.10", "1.9"], "linked": "1.10", "tap": "homebrew/core", "on_request": true, "dependencies": [],
                 "installed": [{"version": "1.10", "provenance": [{"origin": "homebrew/core"}]}, {"version": "1.9", "inactive": true, "provenance": [{"origin": "someone/tap"}]}]},
                {"name": "yq", "versions": ["1.10", "1.9"], "linked": "1.9", "tap": "someone/tap", "on_request": false, "dependencies": ["oniguruma"],
                 "installed": [{"version": "1.9", "provenance": [{"origin": "someone/tap"}]}, {"version": "1.10", "inactive": true, "provenance": [{"origin": "homebrew/core"}]}]},
            ])
        );
        std::fs::remove_dir_all(&prefix).unwrap();
    }

    #[test]
    fn brew_names_the_linked_version_of_several() {
        let prefix = dir("brew-linked");
        std::fs::create_dir_all(prefix.join("Cellar/fzf/0.74.3")).unwrap();
        std::fs::create_dir_all(prefix.join("Cellar/fzf/0.75.0")).unwrap();
        std::fs::create_dir_all(prefix.join("Cellar/rg/15.2.0")).unwrap();
        std::fs::create_dir_all(prefix.join("Cellar/rg/16.0.0")).unwrap();
        std::fs::create_dir_all(prefix.join("opt")).unwrap();
        std::os::unix::fs::symlink("../Cellar/fzf/0.74.3", prefix.join("opt/fzf")).unwrap();
        std::os::unix::fs::symlink("../Cellar/rg/17.0.0", prefix.join("opt/rg")).unwrap();

        let formulae = &brew(&prefix).unwrap()["formulae"];
        assert_eq!(formulae[0]["versions"], json!(["0.74.3", "0.75.0"]));
        assert_eq!(formulae[0]["linked"], json!("0.74.3"));
        assert_eq!(formulae[1]["versions"], json!(["15.2.0", "16.0.0"]));
        assert!(formulae[1].get("linked").is_none());
        std::fs::remove_dir_all(&prefix).unwrap();
    }

    #[test]
    fn scan_names_every_manager_and_reads_only_alt_scopes() {
        let opt = dir("scan-opt");
        std::fs::create_dir_all(opt.join("composer/vendor/composer")).unwrap();
        std::fs::write(
            opt.join("composer/vendor/composer/installed.json"),
            r#"{"packages":[{"name":"laravel/installer","version":"v5.32.0"}]}"#,
        )
        .unwrap();
        let opt_text = opt.to_string_lossy().into_owned();
        let scan = serde_json::to_value(scan(&opt_text)).unwrap();
        let managers = scan["managers"].as_array().unwrap();
        let names: Vec<_> = managers.iter().map(|m| m["manager"].clone()).collect();
        assert_eq!(
            names,
            vec![json!("apt"), json!("composer"), json!("vp"), json!("brew")]
        );
        assert_eq!(managers[1]["scan_state"], "complete");
        assert_eq!(managers[1]["scope"], json!(format!("{opt_text}/composer")));
        assert_eq!(
            managers[1]["packages"],
            json!([{"name": "laravel/installer", "version": "v5.32.0"}])
        );
        assert_eq!(
            managers[2],
            json!({"manager": "vp", "scan_state": "not_observed"})
        );
        std::fs::remove_dir_all(&opt).unwrap();
    }

    #[test]
    #[ignore = "reads the host's own dpkg and apt"]
    fn this_hosts_apt_answers_with_evidence_that_fits() {
        let mut scan = scan("/nonexistent");
        let bytes = serde_json::to_vec(&scan).unwrap().len();
        orbit_proto::packages::unpack(&mut scan.managers[0].facts).unwrap();
        let rows = scan.managers[0].facts["packages"].as_array().unwrap();
        println!("{} packages in {bytes} bytes", rows.len());
        assert!(bytes < ANSWER_BYTES);
        let dpkg = rows.iter().find(|row| row["name"] == "dpkg").unwrap();
        println!("{dpkg}");
        assert_eq!(dpkg["version"], dpkg["installed"][0]["version"]);
        assert!(dpkg["installed"][0]["candidate"]["checked_at"].is_string());
        assert!(rows.iter().all(|row| row["installed"].is_array()));
    }

    #[test]
    fn manager_list_reports_state_and_which_managers_write() {
        let opt = dir("managers-opt");
        let rows = managers(&opt.to_string_lossy());
        let rows = rows["managers"].as_array().unwrap();
        assert_eq!(rows[0]["writes"], true);
        assert_eq!(rows[4]["manager"], "release");
        assert_eq!(rows[4]["writes"], true);
        assert_eq!(
            rows[0]["state"],
            if Path::new("/var/lib/dpkg").exists() {
                "active"
            } else {
                "uninstalled"
            }
        );
        assert_eq!(
            rows[1],
            json!({"manager": "composer", "state": "uninstalled", "scope": null, "writes": false})
        );
        std::fs::create_dir_all(opt.join("vite-plus")).unwrap();
        let rows = managers(&opt.to_string_lossy());
        assert_eq!(
            rows["managers"][2]["state"], "uninstalled",
            "a Vite+ store counts only with its program"
        );
        std::fs::remove_dir_all(&opt).unwrap();
    }

    #[test]
    fn release_tools_are_read_from_orbits_links() {
        let tools = std::env::temp_dir().join(format!("orbit-release-{}", uuid::Uuid::new_v4()));
        let folder = tools.join("conn-server/1.2.0-ab12");
        std::fs::create_dir_all(folder.join("bin")).unwrap();
        std::fs::create_dir_all(tools.join("bin")).unwrap();
        std::fs::write(folder.join(".orbit-version"), "1.2.0\n").unwrap();
        std::os::unix::fs::symlink(
            folder.join("bin/conn-server"),
            tools.join("bin/conn-server"),
        )
        .unwrap();
        // A link Orbit did not make, into another folder, is left out.
        std::os::unix::fs::symlink("/usr/bin/true", tools.join("bin/other")).unwrap();
        assert_eq!(
            release_versions(&tools),
            BTreeMap::from([("conn-server".to_owned(), "1.2.0".to_owned())])
        );
        assert!(release_versions(&tools.join("missing")).is_empty());
        std::fs::remove_dir_all(&tools).unwrap();
    }

    /// A read, a failed read and a complete empty one, each through the scan. What the Hub does with them is proven in
    /// `db::tools::observed`.
    #[test]
    fn an_unreadable_inventory_is_not_an_empty_one() {
        let root = dir("unreadable");
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let scanned = |manager: &str| {
            let reply = scan_in(|name| vec![root.join(name).to_string_lossy().into_owned()]);
            let scan = reply
                .managers
                .into_iter()
                .find(|scan| scan.manager == manager)
                .unwrap();
            (
                scan.scan_state,
                scan.facts
                    .get("packages")
                    .and_then(Value::as_array)
                    .map(Vec::len),
            )
        };
        write("vp/bin/vp", "");
        write("brew/bin/brew", "");
        let jq = "Package: jq\nStatus: install ok installed\nArchitecture: amd64\nVersion: 1.7\n\n";
        let unpacked = jq.replace("ok installed", "ok half-configured");
        let gone = jq.replace("install ok installed", "deinstall ok config-files");
        let installed = "composer/vendor/composer/installed.json";
        let vp = r#"{"package":"a","version":"1","source":"vp"}"#;
        for (manager, file, good, bad, empty) in [
            (
                "apt",
                "apt/status",
                jq,
                vec![
                    "Package: jq\nStatus: install ok installed\nVer",
                    "Package: j",
                    &unpacked,
                ],
                gone.as_str(),
            ),
            (
                "composer",
                installed,
                r#"{"packages":[{"name":"a/b","version":"1"}]}"#,
                vec![
                    r#"{"packages":[{"name":"a/b","ver"#,
                    "",
                    "{}",
                    r#"{"packages":[{"name":"a/b"}]}"#,
                ],
                r#"{"packages":[]}"#,
            ),
            (
                "vp",
                "vp/bins/a.json",
                vp,
                vec![&vp[..20], "", r#"{"source":"vp"}"#],
                r#"{"source":"runtime"}"#,
            ),
        ] {
            write(file, good);
            assert_eq!(
                scanned(manager),
                (ScanState::Complete, Some(1)),
                "{manager}"
            );
            for bad in bad {
                write(file, bad);
                assert_eq!(
                    scanned(manager),
                    (ScanState::Incomplete, None),
                    "{manager}: {bad}"
                );
            }
            write(file, empty);
            assert_eq!(
                scanned(manager),
                (ScanState::Complete, Some(0)),
                "{manager}"
            );
        }
        // An I/O error, as a folder in the file's place gives, and a file that went missing.
        std::fs::remove_file(root.join("apt/status")).unwrap();
        std::fs::create_dir(root.join("apt/status")).unwrap();
        assert_eq!(scanned("apt").0, ScanState::Incomplete);
        std::fs::remove_file(root.join(installed)).unwrap();
        assert_eq!(scanned("composer").0, ScanState::Incomplete);
        std::fs::remove_dir_all(root.join("composer/vendor")).unwrap();
        assert_eq!(scanned("composer"), (ScanState::Complete, Some(0)));

        write("brew/Cellar/jq/1/INSTALL_RECEIPT.json", "{}");
        assert_eq!(scanned("brew").0, ScanState::Complete);
        write("brew/Cellar/jq/1/INSTALL_RECEIPT.json", "{");
        assert_eq!(scanned("brew").0, ScanState::Incomplete);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
