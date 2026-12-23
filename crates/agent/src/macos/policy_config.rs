//! Root-owned local macOS node policy loader.
//!
//! Reads optional root-owned (`uid 0`, mode `0600`, `O_NOFOLLOW`, `nlink == 1`, non-group/world-writable
//! parent directories) TOML policy files from the agent's state directory (default
//! `/Library/Application Support/Orbit/agent/`):
//! - `apple-signing.toml` (`schema = 1`): enables `macos.app_sign` and pins Team ID, certificate
//!   class, and optional notarization keychain profiles.
//! - `ios-delivery.toml` (`schema = 1`): enables `macos.ios_delivery` and pins Team ID, certificate
//!   class, signing config directory, and paired device alias/name/UDID.
//! - `app-install.toml` (`schema = 1`): configures `macos.app_install` trusted Apple Team IDs.
//!
//! Missing policy files return `Ok(None)` (meaning that capability is simply not enabled on this
//! Mac). Present but malformed, symlinked, hardlinked, non-root-owned, or insecurely permissioned
//! files fail closed with an actionable error.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

use orbit_proto::macos_signing::{
    MACOS_APP_INSTALL_CAPABILITY, MACOS_APP_SIGN_CAPABILITY, is_valid_apple_team_id,
};
use orbit_proto::polar_release::MACOS_IOS_DELIVERY_CAPABILITY;
use serde::Deserialize;

/// Current policy file schema version.
pub(crate) const POLICY_SCHEMA_VERSION: u32 = 1;

/// Filename for macOS Developer ID signing node policy.
pub(crate) const APPLE_SIGNING_POLICY_FILE: &str = "apple-signing.toml";

/// Filename for macOS iOS delivery node policy.
pub(crate) const IOS_DELIVERY_POLICY_FILE: &str = "ios-delivery.toml";

/// Filename for macOS app install node policy.
pub(crate) const APP_INSTALL_POLICY_FILE: &str = "app-install.toml";

/// Maximum policy file size read into memory (256 KiB).
const MAX_POLICY_FILE_BYTES: u64 = 256 * 1024;

/// Default relative config directory under `~/.config/` for `ios-delivery.toml`.
const DEFAULT_IOS_CONFIG_DIR: &str = "ios-signing";

/// Default certificate class for `ios-delivery.toml`.
const DEFAULT_IOS_CERTIFICATE_CLASS: &str = "Apple Development";

/// Required certificate class for `apple-signing.toml`.
pub(crate) const DEVELOPER_ID_APPLICATION_CLASS: &str = "Developer ID Application";

/// Required certificate class for `ios-delivery.toml`.
pub(crate) const APPLE_DEVELOPMENT_CLASS: &str = "Apple Development";

/// Root-owned `apple-signing.toml` (`schema = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppleSigningPolicy {
    pub(crate) schema: u32,
    pub(crate) identity: AppleSigningIdentity,
}

/// `[identity]` section of `apple-signing.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppleSigningIdentity {
    pub(crate) team_id: String,
    pub(crate) certificate_class: String,
    #[serde(default)]
    pub(crate) notary_profiles: Vec<String>,
}

impl AppleSigningPolicy {
    fn validate(&self) -> Result<(), String> {
        if self.schema != POLICY_SCHEMA_VERSION {
            return Err(format!(
                "unsupported apple-signing.toml schema {} (expected {POLICY_SCHEMA_VERSION})",
                self.schema
            ));
        }
        if !is_valid_apple_team_id(&self.identity.team_id) {
            return Err(
                "apple-signing.toml identity.team_id must be 10 uppercase ASCII alphanumeric characters ([A-Z0-9]{10})"
                    .into(),
            );
        }
        if self.identity.certificate_class != DEVELOPER_ID_APPLICATION_CLASS {
            return Err(format!(
                "apple-signing.toml identity.certificate_class must be {DEVELOPER_ID_APPLICATION_CLASS:?}"
            ));
        }
        for profile in &self.identity.notary_profiles {
            if !is_valid_notary_profile(profile) {
                return Err(format!(
                    "apple-signing.toml identity.notary_profiles contains invalid profile name {profile:?}"
                ));
            }
        }
        Ok(())
    }

    /// Returns the first configured notarization keychain profile, if any.
    #[must_use]
    pub(crate) fn primary_notary_profile(&self) -> Option<&str> {
        self.identity.notary_profiles.first().map(String::as_str)
    }
}

/// Root-owned `ios-delivery.toml` (`schema = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IosDeliveryPolicy {
    pub(crate) schema: u32,
    pub(crate) identity: IosDeliveryIdentity,
    #[serde(default)]
    pub(crate) devices: BTreeMap<String, IosDeliveryDevice>,
}

/// `[identity]` section of `ios-delivery.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IosDeliveryIdentity {
    pub(crate) team_id: String,
    #[serde(default = "default_ios_certificate_class")]
    pub(crate) certificate_class: String,
    #[serde(default = "default_ios_config_dir")]
    pub(crate) config_dir: String,
}

/// `[devices.<alias>]` section of `ios-delivery.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IosDeliveryDevice {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) udid: Option<String>,
}

fn default_ios_certificate_class() -> String {
    DEFAULT_IOS_CERTIFICATE_CLASS.to_owned()
}

fn default_ios_config_dir() -> String {
    DEFAULT_IOS_CONFIG_DIR.to_owned()
}

impl IosDeliveryPolicy {
    fn validate(&self) -> Result<(), String> {
        if self.schema != POLICY_SCHEMA_VERSION {
            return Err(format!(
                "unsupported ios-delivery.toml schema {} (expected {POLICY_SCHEMA_VERSION})",
                self.schema
            ));
        }
        if !is_valid_apple_team_id(&self.identity.team_id) {
            return Err(
                "ios-delivery.toml identity.team_id must be 10 uppercase ASCII alphanumeric characters ([A-Z0-9]{10})"
                    .into(),
            );
        }
        if self.identity.certificate_class != APPLE_DEVELOPMENT_CLASS {
            return Err(format!(
                "ios-delivery.toml identity.certificate_class must be {APPLE_DEVELOPMENT_CLASS:?}"
            ));
        }
        if !is_valid_relative_config_dir(&self.identity.config_dir) {
            return Err(
                "ios-delivery.toml identity.config_dir must be a safe relative directory name under ~/.config"
                    .into(),
            );
        }
        if self.devices.is_empty() {
            return Err(
                "ios-delivery.toml must declare at least one device under [devices.<alias>]".into(),
            );
        }
        for (alias, device) in &self.devices {
            if !is_valid_device_alias(alias) {
                return Err(format!(
                    "ios-delivery.toml device alias {alias:?} is invalid"
                ));
            }
            if !is_valid_device_name(&device.name) {
                return Err(format!(
                    "ios-delivery.toml devices.{alias}.name must be a 1..=64 char printable trimmed name not starting with '-'"
                ));
            }
            if let Some(udid) = &device.udid
                && !is_valid_ios_udid(udid)
            {
                return Err(format!(
                    "ios-delivery.toml devices.{alias}.udid has invalid format"
                ));
            }
        }
        if self.primary_device().is_none() {
            return Err(
                "ios-delivery.toml with multiple devices must declare [devices.primary]".into(),
            );
        }
        Ok(())
    }

    /// Returns the primary configured iOS delivery device (`[devices.primary]`, or the sole
    /// configured device when exactly one device exists).
    #[must_use]
    pub(crate) fn primary_device(&self) -> Option<(&str, &IosDeliveryDevice)> {
        if let Some(dev) = self.devices.get("primary") {
            return Some(("primary", dev));
        }
        if self.devices.len() == 1 {
            return self.devices.iter().next().map(|(k, v)| (k.as_str(), v));
        }
        None
    }
}

/// Root-owned `app-install.toml` (`schema = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppInstallPolicy {
    pub(crate) schema: u32,
    pub(crate) trusted_team_ids: Vec<String>,
}

impl AppInstallPolicy {
    fn validate(&self) -> Result<(), String> {
        if self.schema != POLICY_SCHEMA_VERSION {
            return Err(format!(
                "unsupported app-install.toml schema {} (expected {POLICY_SCHEMA_VERSION})",
                self.schema
            ));
        }
        if self.trusted_team_ids.is_empty() {
            return Err("app-install.toml trusted_team_ids must be non-empty".into());
        }
        for team_id in &self.trusted_team_ids {
            if !is_valid_apple_team_id(team_id) {
                return Err(format!(
                    "app-install.toml trusted_team_ids entry {team_id:?} must be 10 uppercase ASCII alphanumeric characters ([A-Z0-9]{{10}})"
                ));
            }
        }
        Ok(())
    }

    /// Returns whether `team_id` is explicitly trusted by this local install policy.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn trusts_team_id(&self, team_id: &str) -> bool {
        self.trusted_team_ids.iter().any(|id| id == team_id)
    }
}

/// Local capabilities and signing identity advertised by this macOS node based on verified local
/// root-owned policy files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LocalNodeCapabilities {
    pub(crate) capabilities: Vec<String>,
    pub(crate) apple_signing_team_id: Option<String>,
}

/// Inspects the agent state directory for valid root-owned local policy files and returns the
/// capabilities (and optional signing Team ID) this macOS node should advertise in `NodeState`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn discover_local_capabilities(state_dir: &Path) -> LocalNodeCapabilities {
    let mut caps = LocalNodeCapabilities::default();

    match load_apple_signing(state_dir) {
        Ok(Some(policy)) => {
            caps.capabilities.push(MACOS_APP_SIGN_CAPABILITY.to_owned());
            caps.apple_signing_team_id = Some(policy.identity.team_id);
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(%err, "ignoring invalid apple-signing.toml; not advertising macos.app_sign");
        }
    }

    match load_ios_delivery(state_dir) {
        Ok(Some(_)) => {
            caps.capabilities
                .push(MACOS_IOS_DELIVERY_CAPABILITY.to_owned());
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(%err, "ignoring invalid ios-delivery.toml; not advertising macos.ios_delivery");
        }
    }

    let app_install_enabled = match load_app_install(state_dir) {
        Ok(Some(_)) => true,
        Ok(None) => {
            // Rolling-upgrade fallback: advertise macos.app_install when the running agent binary
            // carries a valid Developer ID TeamIdentifier (or ORBIT_APPLE_TEAM_ID is configured).
            #[cfg(target_os = "macos")]
            {
                orbit_agent_tools::agent_install::macos_signature::resolve_trusted_team_id().is_ok()
            }
            #[cfg(not(target_os = "macos"))]
            {
                false
            }
        }
        Err(err) => {
            tracing::warn!(%err, "ignoring invalid app-install.toml; not advertising macos.app_install");
            false
        }
    };
    if app_install_enabled {
        caps.capabilities
            .push(MACOS_APP_INSTALL_CAPABILITY.to_owned());
    }

    caps
}

/// Loads and strictly verifies `<state_dir>/apple-signing.toml`.
///
/// Returns `Ok(None)` if the file does not exist. Fails closed if present with invalid ownership,
/// permissions, symlink/hardlink, or malformed contents.
pub(crate) fn load_apple_signing(state_dir: &Path) -> Result<Option<AppleSigningPolicy>, String> {
    load_apple_signing_with_security(state_dir, enforce_root_in_production())
}

/// Loads and strictly verifies `<state_dir>/ios-delivery.toml`.
pub(crate) fn load_ios_delivery(state_dir: &Path) -> Result<Option<IosDeliveryPolicy>, String> {
    load_ios_delivery_with_security(state_dir, enforce_root_in_production())
}

/// Loads and strictly verifies `<state_dir>/app-install.toml`.
pub(crate) fn load_app_install(state_dir: &Path) -> Result<Option<AppInstallPolicy>, String> {
    load_app_install_with_security(state_dir, enforce_root_in_production())
}

const fn enforce_root_in_production() -> bool {
    cfg!(all(target_os = "macos", not(test)))
}

pub(crate) fn load_apple_signing_with_security(
    state_dir: &Path,
    enforce_root_ownership: bool,
) -> Result<Option<AppleSigningPolicy>, String> {
    let Some(raw) = read_policy_file(state_dir, APPLE_SIGNING_POLICY_FILE, enforce_root_ownership)?
    else {
        return Ok(None);
    };
    let parsed: AppleSigningPolicy = toml::from_str(&raw)
        .map_err(|err| format!("failed to parse {APPLE_SIGNING_POLICY_FILE}: {err}"))?;
    parsed.validate()?;
    Ok(Some(parsed))
}

pub(crate) fn load_ios_delivery_with_security(
    state_dir: &Path,
    enforce_root_ownership: bool,
) -> Result<Option<IosDeliveryPolicy>, String> {
    let Some(raw) = read_policy_file(state_dir, IOS_DELIVERY_POLICY_FILE, enforce_root_ownership)?
    else {
        return Ok(None);
    };
    let parsed: IosDeliveryPolicy = toml::from_str(&raw)
        .map_err(|err| format!("failed to parse {IOS_DELIVERY_POLICY_FILE}: {err}"))?;
    parsed.validate()?;
    Ok(Some(parsed))
}

pub(crate) fn load_app_install_with_security(
    state_dir: &Path,
    enforce_root_ownership: bool,
) -> Result<Option<AppInstallPolicy>, String> {
    let Some(raw) = read_policy_file(state_dir, APP_INSTALL_POLICY_FILE, enforce_root_ownership)?
    else {
        return Ok(None);
    };
    let parsed: AppInstallPolicy = toml::from_str(&raw)
        .map_err(|err| format!("failed to parse {APP_INSTALL_POLICY_FILE}: {err}"))?;
    parsed.validate()?;
    Ok(Some(parsed))
}

/// Reads a local policy file with strict filesystem security verification:
/// - Parent directories are checked for symlink traversal and group/world write bits (plus root
///   ownership when `enforce_root_ownership` is true).
/// - Opened with `O_NOFOLLOW | O_CLOEXEC`.
/// - Verified via `fstat` to be a regular file (`nlink == 1`), exact mode `0600`, bounded size,
///   and `uid == 0` when `enforce_root_ownership` is true.
fn read_policy_file(
    state_dir: &Path,
    filename: &str,
    enforce_root_ownership: bool,
) -> Result<Option<String>, String> {
    let path = state_dir.join(filename);
    // Check existence first without following symlinks so missing files return Ok(None) even on
    // fresh hosts whose state_dir has not yet been tightened.
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing symlink policy file {} (must be a root-owned 0600 regular file)",
                    path.display()
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(format!(
                "failed to stat policy file {}: {err}",
                path.display()
            ));
        }
    }

    verify_parent_dirs(state_dir, enforce_root_ownership)?;

    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(format!(
                "refusing symlink policy file {} (O_NOFOLLOW)",
                path.display()
            ));
        }
        Err(err) => {
            return Err(format!(
                "failed to open policy file {}: {err}",
                path.display()
            ));
        }
    };

    let meta = file
        .metadata()
        .map_err(|err| format!("failed to fstat policy file {}: {err}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "refusing non-regular policy file {}",
            path.display()
        ));
    }
    if meta.nlink() != 1 {
        return Err(format!(
            "refusing hardlinked policy file {} (nlink={}, expected 1)",
            path.display(),
            meta.nlink()
        ));
    }
    if enforce_root_ownership && meta.uid() != 0 {
        return Err(format!(
            "refusing policy file {} owned by uid {} (must be owned by root uid 0)",
            path.display(),
            meta.uid()
        ));
    }
    let perm_mode = meta.permissions().mode() & 0o7777;
    if perm_mode != 0o600 {
        return Err(format!(
            "refusing policy file {} with mode {:04o} (must be 0600)",
            path.display(),
            perm_mode
        ));
    }
    if meta.len() > MAX_POLICY_FILE_BYTES {
        return Err(format!(
            "refusing policy file {} exceeding {MAX_POLICY_FILE_BYTES} bytes",
            path.display()
        ));
    }

    let mut raw = Vec::new();
    file.take(MAX_POLICY_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|err| format!("failed to read policy file {}: {err}", path.display()))?;
    if raw.len() as u64 > MAX_POLICY_FILE_BYTES {
        return Err(format!(
            "refusing policy file {} exceeding {MAX_POLICY_FILE_BYTES} bytes",
            path.display()
        ));
    }
    String::from_utf8(raw)
        .map(Some)
        .map_err(|_| format!("policy file {} must be valid UTF-8", path.display()))
}

fn verify_parent_dirs(state_dir: &Path, enforce_root_ownership: bool) -> Result<(), String> {
    if !state_dir.is_absolute() {
        return Err(format!(
            "policy state directory {} must be an absolute path",
            state_dir.display()
        ));
    }
    if !enforce_root_ownership {
        // In non-root test mode, still reject group/world-writable or symlinked state_dir itself.
        let meta = fs::symlink_metadata(state_dir).map_err(|err| {
            format!(
                "failed to stat policy state directory {}: {err}",
                state_dir.display()
            )
        })?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "policy state directory {} must be a real directory",
                state_dir.display()
            ));
        }
        let mode = meta.permissions().mode() & 0o7777;
        if mode & 0o022 != 0 {
            return Err(format!(
                "refusing group/world-writable policy state directory {} (mode {:04o})",
                state_dir.display(),
                mode
            ));
        }
        return Ok(());
    }

    let mut current = PathBuf::new();
    for component in state_dir.components() {
        match component {
            Component::RootDir => current.push("/"),
            Component::Normal(part) => current.push(part),
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                return Err(format!(
                    "policy state directory {} must be a clean canonical path",
                    state_dir.display()
                ));
            }
        }
        let meta = fs::symlink_metadata(&current).map_err(|err| {
            format!(
                "failed to stat policy ancestor directory {}: {err}",
                current.display()
            )
        })?;
        if meta.file_type().is_symlink() {
            let allowed_macos_root_symlink = cfg!(target_os = "macos")
                && meta.uid() == 0
                && fs::read_link(&current).ok().is_some_and(|target| {
                    matches!(
                        (current.to_str(), target.to_str()),
                        (Some("/var"), Some("private/var"))
                            | (Some("/tmp"), Some("private/tmp"))
                            | (Some("/etc"), Some("private/etc"))
                    )
                });
            if allowed_macos_root_symlink {
                continue;
            }
            return Err(format!(
                "refusing symlink ancestor {} for policy file",
                current.display()
            ));
        }
        if !meta.is_dir() {
            return Err(format!(
                "refusing non-directory ancestor {} for policy file",
                current.display()
            ));
        }
        if meta.uid() != 0 {
            return Err(format!(
                "refusing policy ancestor directory {} owned by uid {} (must be owned by root uid 0)",
                current.display(),
                meta.uid()
            ));
        }
        let mode = meta.permissions().mode() & 0o7777;
        if mode & 0o022 != 0 {
            return Err(format!(
                "refusing group/world-writable policy ancestor directory {} (mode {:04o})",
                current.display(),
                mode
            ));
        }
    }
    Ok(())
}

fn is_valid_notary_profile(profile: &str) -> bool {
    !profile.is_empty()
        && profile.len() <= 128
        && !profile.starts_with('-')
        && profile
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_valid_relative_config_dir(dir: &str) -> bool {
    let bytes = dir.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_valid_device_name(name: &str) -> bool {
    let char_len = name.chars().count();
    (1..=64).contains(&char_len)
        && name.trim() == name
        && !name.starts_with('-')
        && !name.chars().any(|ch| (ch as u32) < 0x20 || ch == '\x7f')
}

fn is_valid_device_alias(alias: &str) -> bool {
    (1..=64).contains(&alias.len())
        && alias
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && alias
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn is_valid_ios_udid(udid: &str) -> bool {
    let bytes = udid.as_bytes();
    match bytes.len() {
        25 => {
            bytes[8] == b'-'
                && bytes[..8].iter().all(u8::is_ascii_hexdigit)
                && bytes[9..].iter().all(u8::is_ascii_hexdigit)
        }
        40 => bytes.iter().all(u8::is_ascii_hexdigit),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use tempfile::TempDir;

    use super::*;

    fn private_dir() -> TempDir {
        let dir = TempDir::new().expect("tempdir");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod dir");
        dir
    }

    fn write_policy(dir: &Path, name: &str, contents: &str, mode: u32) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, contents).expect("write policy");
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("chmod policy");
        path
    }

    #[test]
    fn missing_policy_files_return_ok_none() {
        let dir = private_dir();
        assert_eq!(
            load_apple_signing_with_security(dir.path(), false).expect("missing apple-signing"),
            None
        );
        assert_eq!(
            load_ios_delivery_with_security(dir.path(), false).expect("missing ios-delivery"),
            None
        );
        assert_eq!(
            load_app_install_with_security(dir.path(), false).expect("missing app-install"),
            None
        );
    }

    #[test]
    fn loads_valid_apple_signing_ios_delivery_and_app_install_policies() {
        let dir = private_dir();
        write_policy(
            dir.path(),
            APPLE_SIGNING_POLICY_FILE,
            r#"
schema = 1
[identity]
team_id = "TEAMID1234"
certificate_class = "Developer ID Application"
notary_profiles = ["release-notary"]
"#,
            0o600,
        );
        let signing = load_apple_signing_with_security(dir.path(), false)
            .expect("load apple-signing")
            .expect("present");
        assert_eq!(signing.identity.team_id, "TEAMID1234");
        assert_eq!(signing.primary_notary_profile(), Some("release-notary"));

        write_policy(
            dir.path(),
            IOS_DELIVERY_POLICY_FILE,
            r#"
schema = 1
[identity]
team_id = "TEAMID1234"
certificate_class = "Apple Development"
config_dir = "ios-signing"
[devices.primary]
name = "Dev iPhone"
udid = "00008110-001234567890001E"
"#,
            0o600,
        );
        let ios = load_ios_delivery_with_security(dir.path(), false)
            .expect("load ios-delivery")
            .expect("present");
        assert_eq!(ios.identity.team_id, "TEAMID1234");
        assert_eq!(ios.identity.config_dir, "ios-signing");
        let (alias, dev) = ios.primary_device().expect("primary device");
        assert_eq!(alias, "primary");
        assert_eq!(dev.name, "Dev iPhone");
        assert_eq!(dev.udid.as_deref(), Some("00008110-001234567890001E"));

        write_policy(
            dir.path(),
            APP_INSTALL_POLICY_FILE,
            r#"
schema = 1
trusted_team_ids = ["TEAMID1234", "ALTTEAM999"]
"#,
            0o600,
        );
        let install = load_app_install_with_security(dir.path(), false)
            .expect("load app-install")
            .expect("present");
        assert!(install.trusts_team_id("TEAMID1234"));
        assert!(install.trusts_team_id("ALTTEAM999"));
        assert!(!install.trusts_team_id("OTHER00000"));
    }

    #[test]
    fn rejects_insecure_permissions_symlinks_hardlinks_and_group_writable_dir() {
        let dir = private_dir();
        let valid = r#"
schema = 1
trusted_team_ids = ["TEAMID1234"]
"#;

        // World/group-readable mode 0644 refused.
        write_policy(dir.path(), APP_INSTALL_POLICY_FILE, valid, 0o644);
        let err = load_app_install_with_security(dir.path(), false).unwrap_err();
        assert!(err.contains("0600"), "{err}");

        // Symlink refused.
        let target = write_policy(dir.path(), "real.toml", valid, 0o600);
        fs::remove_file(dir.path().join(APP_INSTALL_POLICY_FILE)).expect("rm");
        symlink(&target, dir.path().join(APP_INSTALL_POLICY_FILE)).expect("symlink");
        let err = load_app_install_with_security(dir.path(), false).unwrap_err();
        assert!(err.contains("symlink"), "{err}");

        // Hardlink refused (nlink == 2).
        fs::remove_file(dir.path().join(APP_INSTALL_POLICY_FILE)).expect("rm");
        fs::hard_link(&target, dir.path().join(APP_INSTALL_POLICY_FILE)).expect("hardlink");
        let err = load_app_install_with_security(dir.path(), false).unwrap_err();
        assert!(err.contains("hardlinked"), "{err}");

        // Group-writable state_dir refused.
        fs::remove_file(dir.path().join(APP_INSTALL_POLICY_FILE)).expect("rm");
        write_policy(dir.path(), APP_INSTALL_POLICY_FILE, valid, 0o600);
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o770)).expect("chmod 0770");
        let err = load_app_install_with_security(dir.path(), false).unwrap_err();
        assert!(err.contains("group/world-writable"), "{err}");
    }

    #[test]
    fn rejects_invalid_team_id_schema_and_unknown_fields() {
        let dir = private_dir();

        // Bad Team ID (lowercase / wrong length).
        for bad_team in ["teamid1234", "SHORT", "TOOLONGTEAM1", "BAD_TEAM12"] {
            write_policy(
                dir.path(),
                APPLE_SIGNING_POLICY_FILE,
                &format!(
                    "schema = 1\n[identity]\nteam_id = {bad_team:?}\ncertificate_class = \"Developer ID Application\"\n"
                ),
                0o600,
            );
            assert!(
                load_apple_signing_with_security(dir.path(), false).is_err(),
                "expected bad team_id {bad_team:?} to fail"
            );
        }

        // Wrong schema version.
        write_policy(
            dir.path(),
            APP_INSTALL_POLICY_FILE,
            "schema = 2\ntrusted_team_ids = [\"TEAMID1234\"]\n",
            0o600,
        );
        assert!(load_app_install_with_security(dir.path(), false).is_err());

        // Unknown field rejected.
        write_policy(
            dir.path(),
            APP_INSTALL_POLICY_FILE,
            "schema = 1\ntrusted_team_ids = [\"TEAMID1234\"]\nextra = true\n",
            0o600,
        );
        assert!(load_app_install_with_security(dir.path(), false).is_err());

        // Empty trusted_team_ids rejected.
        write_policy(
            dir.path(),
            APP_INSTALL_POLICY_FILE,
            "schema = 1\ntrusted_team_ids = []\n",
            0o600,
        );
        assert!(load_app_install_with_security(dir.path(), false).is_err());
    }

    #[test]
    fn enforce_root_ownership_rejects_non_root_owner() {
        // Skip only if test process itself runs as root.
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = private_dir();
        write_policy(
            dir.path(),
            APP_INSTALL_POLICY_FILE,
            "schema = 1\ntrusted_team_ids = [\"TEAMID1234\"]\n",
            0o600,
        );
        let err = load_app_install_with_security(dir.path(), true).unwrap_err();
        assert!(
            err.contains("root") || err.contains("group/world-writable"),
            "{err}"
        );
    }

    #[test]
    fn rejects_invalid_ios_delivery_config_dir_device_name_and_udid() {
        let dir = private_dir();
        let make_ios_toml = |config_dir: &str, name: &str, udid: Option<&str>| {
            let udid_line = udid.map_or_else(String::new, |u| format!("udid = {u:?}\n"));
            format!(
                "schema = 1\n[identity]\nteam_id = \"TEAMID1234\"\ncertificate_class = \"Apple Development\"\nconfig_dir = {config_dir:?}\n[devices.primary]\nname = {name:?}\n{udid_line}"
            )
        };

        // Valid boundaries: 64-char config_dir, 64-char device.name, and 40-hex legacy UDID.
        let max_dir = "a".repeat(64);
        let max_name = "D".repeat(64);
        let legacy_udid = "0123456789abcdef0123456789abcdef01234567";
        write_policy(
            dir.path(),
            IOS_DELIVERY_POLICY_FILE,
            &make_ios_toml(&max_dir, &max_name, Some(legacy_udid)),
            0o600,
        );
        load_ios_delivery_with_security(dir.path(), false)
            .expect("valid boundary ios-delivery.toml")
            .expect("present");

        // Multi-segment, leading '-', leading '.', empty, and >64-char config_dir rejected.
        let over_dir = "a".repeat(65);
        for bad_dir in [
            "",
            "foo/bar",
            "a/b/c",
            "-flag",
            "--config",
            ".hidden",
            "..",
            ".",
            "/abs",
            over_dir.as_str(),
        ] {
            write_policy(
                dir.path(),
                IOS_DELIVERY_POLICY_FILE,
                &make_ios_toml(bad_dir, "Dev iPhone", None),
                0o600,
            );
            assert!(
                load_ios_delivery_with_security(dir.path(), false).is_err(),
                "expected bad config_dir {bad_dir:?} to fail"
            );
        }

        // Leading '-', >64-char, empty, untrimmed, and control-char device.name rejected.
        let over_name = "D".repeat(65);
        for bad_name in [
            "",
            "-bad-device",
            "--help",
            " Dev iPhone",
            "Dev iPhone ",
            "Dev\nPhone",
            over_name.as_str(),
        ] {
            write_policy(
                dir.path(),
                IOS_DELIVERY_POLICY_FILE,
                &make_ios_toml("ios-signing", bad_name, None),
                0o600,
            );
            assert!(
                load_ios_delivery_with_security(dir.path(), false).is_err(),
                "expected bad device.name {bad_name:?} to fail"
            );
        }

        // Leading '-', arbitrary dashes, wrong lengths, and non-hex UDIDs rejected.
        let short_40 = "a".repeat(39);
        let long_40 = "a".repeat(41);
        for bad_udid in [
            "",
            "-0008110-001234567890001E",
            "--------",
            "-------------------------",
            "00008110-001234567890001",
            "000081100-01234567890001E",
            "00008110-001234567890001EE",
            "ZZZZZZZZ-001234567890001E",
            short_40.as_str(),
            long_40.as_str(),
        ] {
            write_policy(
                dir.path(),
                IOS_DELIVERY_POLICY_FILE,
                &make_ios_toml("ios-signing", "Dev iPhone", Some(bad_udid)),
                0o600,
            );
            assert!(
                load_ios_delivery_with_security(dir.path(), false).is_err(),
                "expected bad udid {bad_udid:?} to fail"
            );
        }
    }
}
