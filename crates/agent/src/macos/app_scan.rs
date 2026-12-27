//! Fast, bounded, read-only on-disk observation of Orbit-managed macOS `.app` bundles.
//!
//! Runs in-process during full `NodeState` builds (<5ms, zero subprocesses, zero `codesign`
//! invocations) so the Hub can detect on-disk deletion drift safely when this agent advertises
//! [`orbit_proto::MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY`].

use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

use orbit_proto::macos_app_install::{AppInstallTarget, ApprovedMacApp, MacAppInstallScope};
use serde::Deserialize;

use super::policy_config::{AppInstallPolicy, load_app_install};

/// Maximum `Contents/Info.plist` size read during on-disk observation (1 MiB).
const MAX_INFO_PLIST_BYTES: u64 = 1024 * 1024;

/// Maximum `<state_dir>/app-installs/<app>.json` receipt size read (64 KiB).
const MAX_RECEIPT_BYTES: u64 = 64 * 1024;

/// Maximum number of receipt files inspected under `<state_dir>/app-installs/`.
const MAX_RECEIPT_FILES: usize = 128;

/// Common Orbit `Info.plist` commit/version keys checked in priority order when no target-specific
/// `commit_plist_key` matches.
const FALLBACK_VERSION_KEYS: &[&str] = &[
    "OrbitSourceCommit",
    "OrbitCommit",
    "OrbitAppCommit",
    "ConnServerCommit",
    "CFBundleShortVersionString",
    "CFBundleVersion",
];

/// Minimal subset of `<state_dir>/app-installs/<app>.json` needed for on-disk presence checks.
#[derive(Debug, Deserialize)]
struct ScanReceipt {
    app: AppInstallTarget,
    #[serde(default)]
    source_commit: String,
    install_path: String,
}

/// Scans `/Applications` (and `/Users/<primary_user>/Applications` when known) for Orbit-managed
/// `.app` bundles declared by built-in targets, `app-install.toml`, or persisted receipts under
/// `<state_dir>/app-installs/`.
///
/// Returns `package_or_target_id -> observed_commit_or_version` for every bundle currently present
/// on disk with a readable regular `Contents/Info.plist`.
pub(crate) fn scan_installed_orbit_apps(
    state_dir: &Path,
    primary_user: Option<&str>,
) -> BTreeMap<String, String> {
    let policy = load_app_install(state_dir).ok().flatten();
    let user_apps = primary_user
        .filter(|u| !u.is_empty() && !u.contains('/') && *u != "." && *u != "..")
        .map(|u| PathBuf::from("/Users").join(u).join("Applications"));
    scan_installed_orbit_apps_in(
        state_dir,
        Path::new("/Applications"),
        user_apps.as_deref(),
        policy.as_ref(),
    )
}

/// Testable core of [`scan_installed_orbit_apps`] with injectable Applications roots and policy.
pub(crate) fn scan_installed_orbit_apps_in(
    state_dir: &Path,
    system_apps_dir: &Path,
    user_apps_dir: Option<&Path>,
    policy: Option<&AppInstallPolicy>,
) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();

    // 1. Persisted install receipts under `<state_dir>/app-installs/*.json` (covers built-ins,
    //    configured policy targets, and Team-ID trust-anchor apps in either Applications scope).
    scan_receipts(state_dir, system_apps_dir, user_apps_dir, &mut found);

    // 2. Policy-declared targets in `app-install.toml`.
    if let Some(policy) = policy {
        for app in &policy.apps {
            if found.contains_key(&app.id) {
                continue;
            }
            let mut roots: Vec<&Path> = Vec::new();
            if app
                .allowed_scopes
                .contains(&MacAppInstallScope::Applications)
            {
                roots.push(system_apps_dir);
            }
            if app
                .allowed_scopes
                .contains(&MacAppInstallScope::UserApplications)
                && let Some(user_dir) = user_apps_dir
            {
                roots.push(user_dir);
            }
            'target: for root in roots {
                for identity in &app.identities {
                    for app_name in &identity.app_names {
                        if !is_safe_app_basename(app_name) {
                            continue;
                        }
                        if let Some(version) = read_app_version(
                            &root.join(app_name),
                            app.commit_plist_key.as_deref(),
                            None,
                        ) {
                            found.insert(app.id.clone(), version);
                            break 'target;
                        }
                    }
                }
            }
        }
    }

    // 3. Built-in Orbit macOS apps in `/Applications`.
    for builtin in ApprovedMacApp::ALL {
        let slug = builtin.slug();
        if found.contains_key(slug) {
            continue;
        }
        let commit_key = Some(builtin.source_commit_plist_key());
        let mut names: Vec<&str> = builtin
            .bundle()
            .identities()
            .iter()
            .flat_map(|id| id.names().iter().copied())
            .collect();
        if *builtin == ApprovedMacApp::ConnServer {
            names.push("Agent Station.app");
            names.push("Station.app");
        }
        for app_name in names {
            let path = system_apps_dir.join(app_name);
            // It names the release it forwards to, but is no install of it.
            if super::app_forwarder::is_forwarder(&path) {
                continue;
            }
            if let Some(version) = read_app_version(&path, commit_key, None) {
                found.insert(slug.to_owned(), version);
                break;
            }
        }
    }

    found
}

fn scan_receipts(
    state_dir: &Path,
    system_apps_dir: &Path,
    user_apps_dir: Option<&Path>,
    found: &mut BTreeMap<String, String>,
) {
    let receipts_dir = state_dir.join("app-installs");
    let Ok(entries) = fs::read_dir(&receipts_dir) else {
        return;
    };
    for entry in entries.flatten().take(MAX_RECEIPT_FILES) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = read_bounded_regular_file(&path, MAX_RECEIPT_BYTES) else {
            continue;
        };
        let Ok(receipt) = serde_json::from_slice::<ScanReceipt>(&raw) else {
            continue;
        };
        let install_path = Path::new(&receipt.install_path);
        let Some(allowed_path) =
            resolve_allowed_install_path(install_path, system_apps_dir, user_apps_dir)
        else {
            continue;
        };
        let commit_key = receipt
            .app
            .as_builtin()
            .map(ApprovedMacApp::source_commit_plist_key);
        let fallback_commit =
            (!receipt.source_commit.trim().is_empty()).then_some(receipt.source_commit.as_str());
        if let Some(version) = read_app_version(&allowed_path, commit_key, fallback_commit) {
            found.insert(receipt.app.slug().to_owned(), version);
        }
    }
}

/// Ensures `install_path` names a single direct `.app` child inside `system_apps_dir` or
/// `user_apps_dir` so receipts can never redirect scanning outside Applications directories.
fn resolve_allowed_install_path(
    install_path: &Path,
    system_apps_dir: &Path,
    user_apps_dir: Option<&Path>,
) -> Option<PathBuf> {
    let parent = install_path.parent()?;
    let file_name = install_path.file_name()?.to_str()?;
    if !is_safe_app_basename(file_name) {
        return None;
    }
    if parent == system_apps_dir {
        return Some(system_apps_dir.join(file_name));
    }
    if let Some(user_dir) = user_apps_dir
        && parent == user_dir
    {
        return Some(user_dir.join(file_name));
    }
    None
}

fn is_safe_app_basename(name: &str) -> bool {
    if !name.ends_with(".app") || name.len() <= 4 || name.len() > 255 {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    )
}

/// Reads an installed `.app` bundle's commit/version from its `Contents/Info.plist` without
/// following symlinks or spawning any subprocesses.
///
/// Returns `None` if the bundle directory or `Contents/Info.plist` does not exist, is a symlink,
/// exceeds [`MAX_INFO_PLIST_BYTES`], or fails to parse as a plist dictionary.
fn read_app_version(
    app_path: &Path,
    commit_plist_key: Option<&str>,
    fallback_commit: Option<&str>,
) -> Option<String> {
    let app_meta = fs::symlink_metadata(app_path).ok()?;
    if app_meta.file_type().is_symlink() || !app_meta.is_dir() {
        return None;
    }
    let contents_dir = app_path.join("Contents");
    let contents_meta = fs::symlink_metadata(&contents_dir).ok()?;
    if contents_meta.file_type().is_symlink() || !contents_meta.is_dir() {
        return None;
    }
    let plist_path = contents_dir.join("Info.plist");
    let raw = read_bounded_regular_file(&plist_path, MAX_INFO_PLIST_BYTES).ok()?;
    let value = plist::Value::from_reader(Cursor::new(&raw)).ok()?;
    let dict = value.as_dictionary()?;

    if let Some(key) = commit_plist_key
        && let Some(val) = non_empty_plist_string(dict, key)
    {
        return Some(val);
    }
    for key in FALLBACK_VERSION_KEYS {
        if let Some(val) = non_empty_plist_string(dict, key) {
            return Some(val);
        }
    }
    if non_empty_plist_string(dict, "CFBundleIdentifier").is_some()
        && let Some(commit) = fallback_commit
    {
        return Some(commit.to_owned());
    }
    None
}

fn non_empty_plist_string(dict: &plist::Dictionary, key: &str) -> Option<String> {
    dict.get(key)
        .and_then(plist::Value::as_string)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>, ()> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| ())?;
    let meta = file.metadata().map_err(|_| ())?;
    if !meta.is_file() || meta.len() > max_bytes {
        return Err(());
    }
    let mut raw = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|_| ())?;
    if u64::try_from(raw.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(());
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::macos::policy_config::{AppInstallTargetPolicy, InstallIdentityPolicy};

    fn write_app_plist_xml(apps_dir: &Path, app_name: &str, entries: &[(&str, &str)]) -> PathBuf {
        let app_path = apps_dir.join(app_name);
        let contents = app_path.join("Contents");
        fs::create_dir_all(&contents).unwrap();
        let mut dict = plist::Dictionary::new();
        for (k, v) in entries {
            dict.insert((*k).to_owned(), plist::Value::String((*v).to_owned()));
        }
        let mut buf = Vec::new();
        plist::Value::Dictionary(dict)
            .to_writer_xml(&mut buf)
            .unwrap();
        fs::write(contents.join("Info.plist"), buf).unwrap();
        app_path
    }

    fn write_app_plist_binary(
        apps_dir: &Path,
        app_name: &str,
        entries: &[(&str, &str)],
    ) -> PathBuf {
        let app_path = apps_dir.join(app_name);
        let contents = app_path.join("Contents");
        fs::create_dir_all(&contents).unwrap();
        let mut dict = plist::Dictionary::new();
        for (k, v) in entries {
            dict.insert((*k).to_owned(), plist::Value::String((*v).to_owned()));
        }
        let mut buf = Vec::new();
        plist::Value::Dictionary(dict)
            .to_writer_binary(&mut buf)
            .unwrap();
        fs::write(contents.join("Info.plist"), buf).unwrap();
        app_path
    }

    #[test]
    fn scans_builtin_policy_and_receipt_apps_and_detects_deletion() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let sys_apps = tmp.path().join("Applications");
        let user_apps = tmp.path().join("UserApplications");
        fs::create_dir_all(state_dir.join("app-installs")).unwrap();
        fs::create_dir_all(&sys_apps).unwrap();
        fs::create_dir_all(&user_apps).unwrap();

        let commit_cmd = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let commit_custom = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let commit_receipt = "cccccccccccccccccccccccccccccccccccccccc";

        // Built-in XML plist app in /Applications.
        write_app_plist_xml(
            &sys_apps,
            "Conn.app",
            &[
                ("CFBundleIdentifier", "com.example.commander"),
                ("OrbitSourceCommit", commit_cmd),
            ],
        );

        // Built-in binary plist app in /Applications.
        write_app_plist_binary(
            &sys_apps,
            "Orbit.app",
            &[
                ("CFBundleIdentifier", "dev.hardimpact.orbit"),
                ("CFBundleShortVersionString", "1.4.2"),
            ],
        );

        // Policy-declared custom app in ~/Applications.
        write_app_plist_xml(
            &user_apps,
            "Acme Tool.app",
            &[
                ("CFBundleIdentifier", "com.example.acme"),
                ("AcmeCommit", commit_custom),
            ],
        );

        // Receipt-tracked Team-ID app with Info.plist lacking a custom commit key (falls back to receipt commit).
        let receipt_app_path = write_app_plist_xml(
            &sys_apps,
            "Sample Studio.app",
            &[("CFBundleIdentifier", "com.example.studio")],
        );
        fs::write(
            state_dir.join("app-installs").join("sample-studio.json"),
            serde_json::json!({
                "app": "sample-studio",
                "source_commit": commit_receipt,
                "release_version": "0.1.0",
                "archive_sha256": "0".repeat(64),
                "install_path": receipt_app_path.to_string_lossy(),
                "install_scope": "applications",
                "installed_at": "2026-12-23T00:00:00Z"
            })
            .to_string(),
        )
        .unwrap();

        let policy = AppInstallPolicy {
            schema: 1,
            trusted_team_ids: vec!["TEAMID1234".into()],
            allow_team_signed_apps: true,
            default_allowed_scopes: vec![MacAppInstallScope::Applications],
            allowed_bundle_id_prefixes: vec![],
            apps: vec![AppInstallTargetPolicy {
                id: "acme-tool".into(),
                identities: vec![InstallIdentityPolicy {
                    app_names: vec!["Acme Tool.app".into()],
                    bundle_id: "com.example.acme".into(),
                    executable: "acme".into(),
                }],
                icon_name: None,
                commit_plist_key: Some("AcmeCommit".into()),
                team_id: None,
                allowed_scopes: vec![MacAppInstallScope::UserApplications],
                allow_restart_if_running: false,
                guard_unrelated_destination: true,
                requires_cef_runtime: false,
                reload_launch_agents: vec![],
                helper_layouts: vec![],
            }],
        };

        let found =
            scan_installed_orbit_apps_in(&state_dir, &sys_apps, Some(&user_apps), Some(&policy));
        assert_eq!(
            found,
            BTreeMap::from([
                ("acme-tool".to_owned(), commit_custom.to_owned()),
                ("commander".to_owned(), commit_cmd.to_owned()),
                ("orbit".to_owned(), "1.4.2".to_owned()),
                ("sample-studio".to_owned(), commit_receipt.to_owned()),
            ])
        );

        // Deleting the `.app` from disk immediately drops it from the scan even though the receipt remains.
        fs::remove_dir_all(&receipt_app_path).unwrap();
        fs::remove_dir_all(sys_apps.join("Conn.app")).unwrap();
        let after_delete =
            scan_installed_orbit_apps_in(&state_dir, &sys_apps, Some(&user_apps), Some(&policy));
        assert!(!after_delete.contains_key("sample-studio"));
        assert!(!after_delete.contains_key("commander"));
        assert_eq!(
            after_delete.get("acme-tool").map(String::as_str),
            Some(commit_custom)
        );
        assert_eq!(after_delete.get("orbit").map(String::as_str), Some("1.4.2"));
    }

    #[test]
    fn rejects_symlinked_bundles_and_plists() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let sys_apps = tmp.path().join("Applications");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&sys_apps).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let real_app = write_app_plist_xml(
            &outside,
            "Conn.app",
            &[
                ("CFBundleIdentifier", "com.example.commander"),
                (
                    "OrbitSourceCommit",
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                ),
            ],
        );
        symlink(&real_app, sys_apps.join("Conn.app")).unwrap();

        // Real bundle dir with symlinked Info.plist.
        let orbit_contents = sys_apps.join("Orbit.app").join("Contents");
        fs::create_dir_all(&orbit_contents).unwrap();
        symlink(
            real_app.join("Contents").join("Info.plist"),
            orbit_contents.join("Info.plist"),
        )
        .unwrap();

        let found = scan_installed_orbit_apps_in(&state_dir, &sys_apps, None, None);
        assert!(
            found.is_empty(),
            "symlinks must never be followed: {found:?}"
        );
    }
}
