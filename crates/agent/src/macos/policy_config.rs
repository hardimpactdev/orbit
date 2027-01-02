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

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

use orbit_proto::ios_delivery::{
    IOS_DELIVERY_BULK_INPUT_CAPABILITY, MACOS_IOS_DELIVERY_CAPABILITY,
    is_valid_device_alias as is_valid_ios_device_alias, is_valid_repository,
};
use orbit_proto::macos_app_install::{ApprovedMacApp, MacAppInstallScope};
use orbit_proto::macos_signing::{
    ApprovedBinary, ApprovedBundle, MACOS_APP_INSTALL_CAPABILITY,
    MACOS_APP_INSTALL_TEAM_ANCHOR_CAPABILITY, MACOS_APP_SIGN_CAPABILITY, is_valid_apple_team_id,
    is_valid_binary_filename, is_valid_bundle_identifier, is_valid_target_id,
};
use serde::Deserialize;
use uuid::Uuid;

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

/// Maximum provisioning profile size read into memory (1 MiB).
const MAX_PROVISION_PROFILE_BYTES: u64 = 1024 * 1024;

/// Hard-coded fail-closed forbidden entitlements that may NEVER be granted by any
/// `apple-signing.toml` policy (outer bundle or any helper).
pub(crate) const FORBIDDEN_ENTITLEMENTS: &[&str] = &[
    "com.apple.security.get-task-allow",
    "com.apple.security.cs.disable-library-validation",
    "com.apple.security.cs.disable-executable-page-protection",
    "com.apple.security.cs.allow-dyld-environment-variables",
    "com.apple.security.cs.allow-unsigned-executable-memory",
];

/// Typed entitlement value declared in local `apple-signing.toml` and synthesized strictly into
/// an XML plist on the signing host.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub(crate) enum EntitlementValue {
    Bool(bool),
    String(String),
    Array(Vec<String>),
}

/// Pinned local provisioning profile reference declared in `apple-signing.toml`.
///
/// The profile MUST live strictly under `<state_dir>/profiles/` and is installed strictly from
/// root-owned local disk into `bundle_rel_dest` — never trusted from an unsigned input archive.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProvisionProfilePolicy {
    pub(crate) path: String,
    pub(crate) uuid: String,
    #[serde(default = "default_provision_profile_dest")]
    pub(crate) bundle_rel_dest: String,
}

fn default_provision_profile_dest() -> String {
    "Contents/embedded.provisionprofile".to_owned()
}

/// One approved bundle identity (`.app` directory names, `CFBundleIdentifier`, main executable,
/// and optional display name) for a [`SigningBundlePolicy`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BundleIdentityPolicy {
    pub(crate) bundle_names: Vec<String>,
    pub(crate) bundle_id: String,
    pub(crate) executable: String,
    #[serde(default)]
    pub(crate) display_name: Option<String>,
}

impl BundleIdentityPolicy {
    /// Returns the primary `.app` directory name.
    #[must_use]
    pub(crate) fn primary_bundle_name(&self) -> &str {
        self.bundle_names.first().map_or("", String::as_str)
    }

    /// Returns `Contents/MacOS/<executable>`.
    #[must_use]
    pub(crate) fn main_executable_path(&self) -> String {
        format!("Contents/MacOS/{}", self.executable)
    }
}

/// Kind of nested helper declared in a [`SigningBundlePolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HelperKind {
    NestedApp,
    Appex,
    Macho,
    Dylib,
}

/// Strict LaunchAgent template validation rule (generalizing `RemoteControlLaunchAgent`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LaunchAgentTemplatePolicy {
    pub(crate) resource_rel_path: String,
    pub(crate) label: String,
    pub(crate) placeholder: String,
    #[serde(default)]
    pub(crate) suffix: String,
    #[serde(default)]
    pub(crate) trailing_args: Vec<String>,
}

/// One approved nested helper inside a [`SigningBundlePolicy`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SigningHelperPolicy {
    pub(crate) id: String,
    pub(crate) kind: HelperKind,
    #[serde(default)]
    pub(crate) bundle_path: Option<String>,
    pub(crate) executable_rel_path: String,
    #[serde(default)]
    pub(crate) containing_bundle_path: Option<String>,
    #[serde(default)]
    pub(crate) identifier: String,
    #[serde(default)]
    pub(crate) identifiers_by_bundle_id: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) entitlements: BTreeMap<String, EntitlementValue>,
    #[serde(default)]
    pub(crate) extension_point: Option<String>,
    #[serde(default)]
    pub(crate) provision_profile: Option<ProvisionProfilePolicy>,
    #[serde(default)]
    pub(crate) allow_relative_resource_symlinks: bool,
    #[serde(default)]
    pub(crate) launch_agent: Option<LaunchAgentTemplatePolicy>,
}

impl SigningHelperPolicy {
    /// Resolves the code-signing identifier for this helper under outer `bundle_id`.
    #[must_use]
    pub(crate) fn identifier_for(&self, bundle_id: &str) -> Option<&str> {
        if let Some(mapped) = self.identifiers_by_bundle_id.get(bundle_id) {
            return Some(mapped.as_str());
        }
        (!self.identifier.is_empty()).then_some(self.identifier.as_str())
    }

    /// Returns the bundle-relative path passed to `codesign` (the nested bundle directory for
    /// `NestedApp`/`Appex`, or the executable path for `Macho`/`Dylib`).
    #[must_use]
    pub(crate) fn sign_target_rel_path(&self) -> &str {
        self.bundle_path
            .as_deref()
            .unwrap_or(self.executable_rel_path.as_str())
    }
}

fn default_commit_plist_key() -> Option<String> {
    Some("OrbitSourceCommit".to_owned())
}

/// Policy-driven `.app` release signing target declared in `apple-signing.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SigningBundlePolicy {
    pub(crate) id: String,
    pub(crate) identities: Vec<BundleIdentityPolicy>,
    #[serde(default)]
    pub(crate) icon_name: Option<String>,
    #[serde(default = "default_commit_plist_key")]
    pub(crate) commit_plist_key: Option<String>,
    #[serde(default)]
    pub(crate) commit_plist_optional: bool,
    #[serde(default)]
    pub(crate) extra_allowed_plist_keys: Vec<String>,
    #[serde(default)]
    pub(crate) requires_cef_runtime: bool,
    #[serde(default)]
    pub(crate) notarize: bool,
    #[serde(default)]
    pub(crate) entitlements: BTreeMap<String, EntitlementValue>,
    #[serde(default)]
    pub(crate) provision_profile: Option<ProvisionProfilePolicy>,
    #[serde(default)]
    pub(crate) allowed_resource_bundles: Vec<String>,
    #[serde(default)]
    pub(crate) allowed_safari_js: Vec<String>,
    #[serde(default)]
    pub(crate) helpers: Vec<SigningHelperPolicy>,
    #[serde(default)]
    pub(crate) helper_layouts: Vec<Vec<String>>,
    #[serde(default)]
    pub(crate) identical_presign_pairs: Vec<[String; 2]>,
    #[serde(default)]
    pub(crate) launch_agents: Vec<LaunchAgentTemplatePolicy>,
}

impl SigningBundlePolicy {
    /// Looks up a declared helper by its `id`.
    #[must_use]
    pub(crate) fn helper(&self, id: &str) -> Option<&SigningHelperPolicy> {
        self.helpers.iter().find(|h| h.id == id)
    }

    /// Finds the identity matching `expected_bundle_id`.
    #[must_use]
    pub(crate) fn identity_for_bundle_id(&self, bundle_id: &str) -> Option<&BundleIdentityPolicy> {
        self.identities.iter().find(|id| id.bundle_id == bundle_id)
    }

    /// Matches an unordered set of requested helper IDs against `helper_layouts`, returning the
    /// exact ordered helper definitions in inside-out signing order.
    pub(crate) fn resolve_helper_layout(
        &self,
        requested_ids: &[&str],
    ) -> Result<Vec<&SigningHelperPolicy>, String> {
        let mut requested_set = BTreeSet::new();
        for &id in requested_ids {
            if self.helper(id).is_none() {
                return Err(format!(
                    "helper {id:?} is not permitted for signing bundle {:?}",
                    self.id
                ));
            }
            if !requested_set.insert(id) {
                return Err(format!(
                    "duplicate helper {id:?} for signing bundle {:?}",
                    self.id
                ));
            }
        }
        if self.helpers.is_empty() && self.helper_layouts.is_empty() {
            if requested_set.is_empty() {
                return Ok(Vec::new());
            }
            return Err(format!(
                "helpers are not permitted for signing bundle {:?}",
                self.id
            ));
        }
        let Some(layout) = self.helper_layouts.iter().find(|layout| {
            layout.len() == requested_set.len()
                && layout.iter().all(|id| requested_set.contains(id.as_str()))
        }) else {
            return Err(format!(
                "helpers do not match any approved helper layout for signing bundle {:?}",
                self.id
            ));
        };
        let mut resolved = Vec::with_capacity(layout.len());
        for id in layout {
            let helper = self
                .helper(id)
                .ok_or_else(|| format!("unknown helper {id:?} in layout"))?;
            resolved.push(helper);
        }
        Ok(resolved)
    }
}

/// Policy-driven standalone macOS arm64 binary target declared in `apple-signing.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SigningBinaryPolicy {
    pub(crate) id: String,
    pub(crate) binary_name: String,
    pub(crate) identifiers: Vec<String>,
}

/// Root-owned `apple-signing.toml` (`schema = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppleSigningPolicy {
    pub(crate) schema: u32,
    pub(crate) identity: AppleSigningIdentity,
    #[serde(default)]
    pub(crate) bundles: Vec<SigningBundlePolicy>,
    #[serde(default)]
    pub(crate) binaries: Vec<SigningBinaryPolicy>,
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
    fn validate(&self, state_dir: Option<&Path>) -> Result<(), String> {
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
        let mut seen_bundle_ids = BTreeSet::new();
        for bundle in &self.bundles {
            if !is_valid_target_id(&bundle.id) {
                return Err(format!(
                    "apple-signing.toml bundles[].id {:?} is not a valid target_id",
                    bundle.id
                ));
            }
            if !seen_bundle_ids.insert(bundle.id.as_str()) {
                return Err(format!(
                    "apple-signing.toml declares duplicate bundle id {:?}",
                    bundle.id
                ));
            }
            refuse_former_id(
                "apple-signing.toml bundles[]",
                &bundle.id,
                FORMER_BUNDLE_IDS,
            )?;
            validate_signing_bundle(bundle, &self.identity, state_dir)?;
        }
        let mut seen_binary_ids = BTreeSet::new();
        for binary in &self.binaries {
            if !is_valid_target_id(&binary.id) {
                return Err(format!(
                    "apple-signing.toml binaries[].id {:?} is not a valid target_id",
                    binary.id
                ));
            }
            if !seen_binary_ids.insert(binary.id.as_str()) {
                return Err(format!(
                    "apple-signing.toml declares duplicate binary id {:?}",
                    binary.id
                ));
            }
            refuse_former_id(
                "apple-signing.toml binaries[]",
                &binary.id,
                FORMER_BINARY_IDS,
            )?;
            if !is_valid_binary_filename(&binary.binary_name) {
                return Err(format!(
                    "apple-signing.toml binaries[{:?}].binary_name {:?} is invalid",
                    binary.id, binary.binary_name
                ));
            }
            if binary.identifiers.is_empty() {
                return Err(format!(
                    "apple-signing.toml binaries[{:?}].identifiers must be non-empty",
                    binary.id
                ));
            }
            for ident in &binary.identifiers {
                if !is_valid_bundle_identifier(ident) {
                    return Err(format!(
                        "apple-signing.toml binaries[{:?}].identifiers contains invalid identifier {ident:?}",
                        binary.id
                    ));
                }
            }
        }
        Ok(())
    }
    /// Returns the first configured notarization keychain profile, if any.
    #[must_use]
    pub(crate) fn primary_notary_profile(&self) -> Option<&str> {
        self.identity.notary_profiles.first().map(String::as_str)
    }

    /// Looks up a configured bundle signing policy by target ID.
    #[must_use]
    pub(crate) fn bundle(&self, id: &str) -> Option<&SigningBundlePolicy> {
        self.bundles.iter().find(|b| b.id == id)
    }

    /// Looks up a configured standalone binary signing policy by target ID.
    #[must_use]
    pub(crate) fn binary(&self, id: &str) -> Option<&SigningBinaryPolicy> {
        self.binaries.iter().find(|b| b.id == id)
    }
}

/// IDs that named a built-in target before, each with the one that does now. An entry under such an ID was written to
/// restrict that built-in and restricts nothing any more, so the file is refused until its operator renames it. Without
/// that, orders for the built-in would fall through to the built-in's own, wider policy.
type FormerIds = &'static [(&'static str, &'static str)];
const FORMER_APP_IDS: FormerIds = &[("commander", "conn"), ("station", "conn_server")];
const FORMER_BUNDLE_IDS: FormerIds = &[("conn_gpui", "conn"), ("station", "conn_server")];
const FORMER_BINARY_IDS: FormerIds = &[("darwin_technician", "darwin_agent")];

fn refuse_former_id(entry: &str, id: &str, former: FormerIds) -> Result<(), String> {
    match former.iter().find(|(name, _)| *name == id) {
        Some((_, present)) => Err(format!(
            "{entry}.id {id:?} no longer names a built-in target; rename the entry to {present:?}"
        )),
        None => Ok(()),
    }
}

/// Default `Info.plist` key pinning the source Git commit on iOS app bundles.
const DEFAULT_IOS_COMMIT_PLIST_KEY: &str = "OrbitAppCommit";

/// Safari Web Extension `NSExtensionPointIdentifier` (the sole extension point permitted to
/// declare `allowed_safari_js` entries).
pub(crate) const SAFARI_WEB_EXTENSION_POINT: &str = "com.apple.Safari.web-extension";

/// Nested `.appex` extension policy declared under `[[apps.extensions]]` in `ios-delivery.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IosExtensionPolicy {
    pub(crate) bundle_name: String,
    pub(crate) bundle_id: String,
    pub(crate) executable_name: String,
    pub(crate) extension_point: String,
    pub(crate) profile_path: String,
    pub(crate) xcent_path: String,
    #[serde(default)]
    pub(crate) required_app_groups: Vec<String>,
    #[serde(default)]
    pub(crate) required_keychain_access_groups: Vec<String>,
    #[serde(default)]
    pub(crate) requires_autofill_credential_provider: bool,
    #[serde(default)]
    pub(crate) allowed_resource_bundles: Vec<String>,
    #[serde(default)]
    pub(crate) allowed_safari_js: Vec<String>,
}

fn default_ios_commit_plist_key() -> String {
    DEFAULT_IOS_COMMIT_PLIST_KEY.to_owned()
}

/// Maximum number of embedded frameworks allowed per iOS app policy.
const MAX_ALLOWED_EMBEDDED_FRAMEWORKS: usize = 32;

/// Maximum number of required associated domains allowed per iOS app policy.
const MAX_REQUIRED_ASSOCIATED_DOMAINS: usize = 32;

/// Permitted Apple Associated Domains service prefixes.
const ALLOWED_ASSOCIATED_DOMAIN_SERVICES: &[&str] = &[
    "applinks",
    "webcredentials",
    "activitycontinuation",
    "appclips",
];

/// Generic iOS app delivery policy declared under `[[apps]]` in `ios-delivery.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IosAppPolicy {
    pub(crate) id: String,
    pub(crate) allowed_devices: Vec<String>,
    pub(crate) allowed_repositories: Vec<String>,
    pub(crate) bundle_name: String,
    pub(crate) bundle_id: String,
    pub(crate) executable_name: String,
    #[serde(default = "default_ios_commit_plist_key")]
    pub(crate) commit_plist_key: String,
    pub(crate) baseline_build_number: u64,
    pub(crate) profile_path: String,
    pub(crate) xcent_path: String,
    #[serde(default)]
    pub(crate) required_app_groups: Vec<String>,
    #[serde(default)]
    pub(crate) required_keychain_access_groups: Vec<String>,
    #[serde(default)]
    pub(crate) requires_autofill_credential_provider: bool,
    #[serde(default)]
    pub(crate) required_associated_domains: Vec<String>,
    #[serde(default)]
    pub(crate) allowed_embedded_frameworks: Vec<String>,
    #[serde(default)]
    pub(crate) extra_required_plist_values: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) extensions: Vec<IosExtensionPolicy>,
}

/// Root-owned `ios-delivery.toml` (`schema = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IosDeliveryPolicy {
    pub(crate) schema: u32,
    pub(crate) identity: IosDeliveryIdentity,
    #[serde(default)]
    pub(crate) devices: BTreeMap<String, IosDeliveryDevice>,
    #[serde(default)]
    pub(crate) apps: Vec<IosAppPolicy>,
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
    #[serde(default)]
    pub(crate) coredevice_id: Option<String>,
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
            if !is_valid_ios_device_alias(alias) {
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
            if let Some(core_id) = &device.coredevice_id
                && Uuid::parse_str(core_id).is_err()
            {
                return Err(format!(
                    "ios-delivery.toml devices.{alias}.coredevice_id must be a valid UUID"
                ));
            }
        }
        if self.apps.is_empty() && self.primary_device().is_none() {
            return Err(
                "ios-delivery.toml with multiple devices must declare [devices.primary]".into(),
            );
        }

        let mut seen_app_ids = BTreeSet::new();
        for app in &self.apps {
            if !is_valid_target_id(&app.id) {
                return Err(format!(
                    "ios-delivery.toml apps[].id {:?} is not a valid target_id",
                    app.id
                ));
            }
            if !seen_app_ids.insert(app.id.as_str()) {
                return Err(format!(
                    "ios-delivery.toml declares duplicate app id {:?}",
                    app.id
                ));
            }
            validate_ios_app_policy(app, &self.identity.team_id, &self.devices)?;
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

    /// Looks up a configured iOS app target by its opaque `id`.
    #[must_use]
    pub(crate) fn app(&self, id: &str) -> Option<&IosAppPolicy> {
        self.apps.iter().find(|a| a.id == id)
    }

    /// Looks up a configured iOS device by its opaque alias.
    #[must_use]
    pub(crate) fn device(&self, alias: &str) -> Option<&IosDeliveryDevice> {
        self.devices.get(alias)
    }

    /// Returns the advertised opaque target map (`app.id` -> sorted opaque `device_alias`es).
    ///
    /// Never exposes UDIDs, CoreDevice IDs, device names, Team IDs, or profile paths.
    #[must_use]
    pub(crate) fn advertised_targets(&self) -> BTreeMap<String, Vec<String>> {
        let mut out = BTreeMap::new();
        for app in &self.apps {
            let devices: Vec<String> = app
                .allowed_devices
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            out.insert(app.id.clone(), devices);
        }
        out
    }
}

fn default_true() -> bool {
    true
}

/// Approved identity for one opted-in app in `app-install.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InstallIdentityPolicy {
    pub(crate) app_names: Vec<String>,
    pub(crate) bundle_id: String,
    pub(crate) executable: String,
}

impl InstallIdentityPolicy {
    /// Returns the primary `.app` directory name.
    #[must_use]
    pub(crate) fn primary_app_name(&self) -> &str {
        self.app_names.first().map_or("", String::as_str)
    }

    /// Returns transition legacy `.app` directory names (everything after index 0).
    #[must_use]
    pub(crate) fn legacy_app_names(&self) -> &[String] {
        self.app_names.get(1..).unwrap_or(&[])
    }
}

/// LaunchAgent reload rule declared in `app-install.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LaunchAgentReloadPolicy {
    pub(crate) label: String,
    #[serde(default)]
    pub(crate) required: bool,
}

/// Signed helper verification entry declared inside `app-install.toml` `[[apps]]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InstallHelperPolicy {
    pub(crate) relative_path: String,
    pub(crate) identifier: String,
    #[serde(default)]
    pub(crate) nested_bundle_path: Option<String>,
    #[serde(default)]
    pub(crate) containing_bundle_path: Option<String>,
    #[serde(default)]
    pub(crate) allow_relative_resource_symlinks: bool,
}

/// Opted-in installable macOS app target declared in `app-install.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppInstallTargetPolicy {
    pub(crate) id: String,
    pub(crate) identities: Vec<InstallIdentityPolicy>,
    #[serde(default)]
    pub(crate) icon_name: Option<String>,
    #[serde(default)]
    pub(crate) commit_plist_key: Option<String>,
    #[serde(default)]
    pub(crate) team_id: Option<String>,
    pub(crate) allowed_scopes: Vec<MacAppInstallScope>,
    #[serde(default)]
    pub(crate) allow_restart_if_running: bool,
    #[serde(default = "default_true")]
    pub(crate) guard_unrelated_destination: bool,
    #[serde(default)]
    pub(crate) requires_cef_runtime: bool,
    #[serde(default)]
    pub(crate) reload_launch_agents: Vec<LaunchAgentReloadPolicy>,
    #[serde(default)]
    pub(crate) helper_layouts: Vec<Vec<InstallHelperPolicy>>,
}

impl AppInstallTargetPolicy {
    /// Finds the identity matching `expected_bundle_id`.
    #[must_use]
    pub(crate) fn identity_for_bundle_id(&self, bundle_id: &str) -> Option<&InstallIdentityPolicy> {
        self.identities.iter().find(|id| id.bundle_id == bundle_id)
    }
}

/// Root-owned `app-install.toml` (`schema = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppInstallPolicy {
    pub(crate) schema: u32,
    pub(crate) trusted_team_ids: Vec<String>,
    #[serde(default)]
    pub(crate) allow_team_signed_apps: bool,
    #[serde(default)]
    pub(crate) default_allowed_scopes: Vec<MacAppInstallScope>,
    #[serde(default)]
    pub(crate) allowed_bundle_id_prefixes: Vec<String>,
    #[serde(default)]
    pub(crate) apps: Vec<AppInstallTargetPolicy>,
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
        let mut seen_default_scopes = BTreeSet::new();
        for scope in &self.default_allowed_scopes {
            if !seen_default_scopes.insert(scope.as_str()) {
                return Err(format!(
                    "app-install.toml default_allowed_scopes lists duplicate scope {:?}",
                    scope.as_str()
                ));
            }
        }
        if self.allow_team_signed_apps && self.default_allowed_scopes.is_empty() {
            return Err(
                "app-install.toml allow_team_signed_apps = true requires non-empty default_allowed_scopes"
                    .into(),
            );
        }
        let mut seen_prefixes = BTreeSet::new();
        for prefix in &self.allowed_bundle_id_prefixes {
            if !is_valid_bundle_id_prefix(prefix) {
                return Err(format!(
                    "app-install.toml allowed_bundle_id_prefixes entry {prefix:?} must be a valid reverse-DNS prefix ending with '.'"
                ));
            }
            if !seen_prefixes.insert(prefix.as_str()) {
                return Err(format!(
                    "app-install.toml allowed_bundle_id_prefixes lists duplicate prefix {prefix:?}"
                ));
            }
        }
        let mut seen_app_ids = BTreeSet::new();
        for app in &self.apps {
            if !is_valid_target_id(&app.id) {
                return Err(format!(
                    "app-install.toml apps[].id {:?} is not a valid target_id",
                    app.id
                ));
            }
            if !seen_app_ids.insert(app.id.as_str()) {
                return Err(format!(
                    "app-install.toml declares duplicate app id {:?}",
                    app.id
                ));
            }
            refuse_former_id("app-install.toml apps[]", &app.id, FORMER_APP_IDS)?;
            validate_app_install_target(app)?;
        }
        Ok(())
    }

    /// Looks up a configured installable app target by ID.
    #[must_use]
    pub(crate) fn app(&self, id: &str) -> Option<&AppInstallTargetPolicy> {
        self.apps.iter().find(|a| a.id == id)
    }

    /// Returns whether `bundle_id` satisfies `allowed_bundle_id_prefixes` (all valid bundle IDs
    /// are permitted when the prefix list is empty).
    #[must_use]
    pub(crate) fn allows_team_anchor_bundle_id(&self, bundle_id: &str) -> bool {
        self.allowed_bundle_id_prefixes.is_empty()
            || self
                .allowed_bundle_id_prefixes
                .iter()
                .any(|prefix| bundle_id.starts_with(prefix))
    }

    /// Returns whether `team_id` is explicitly trusted by this local install policy.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn trusts_team_id(&self, team_id: &str) -> bool {
        self.trusted_team_ids.iter().any(|id| id == team_id)
    }
}

/// Local capabilities, signing identity, and opaque target IDs advertised by this macOS node
/// based on verified local root-owned policy files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LocalNodeCapabilities {
    pub(crate) capabilities: Vec<String>,
    pub(crate) apple_signing_team_id: Option<String>,
    pub(crate) apple_signing_targets: Vec<String>,
    pub(crate) app_install_targets: Vec<String>,
    pub(crate) ios_delivery_targets: BTreeMap<String, Vec<String>>,
}

/// Returns the deduplicated sorted list of opaque signing target IDs advertised by a node with
/// `apple-signing.toml` (union of configured bundle/binary IDs and built-in targets).
#[must_use]
pub(crate) fn advertised_signing_targets(policy: &AppleSigningPolicy) -> Vec<String> {
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for b in ApprovedBundle::ALL {
        ids.insert(b.wire_name().to_owned());
    }
    for b in ApprovedBinary::ALL {
        ids.insert(b.wire_name().to_owned());
    }
    for b in &policy.bundles {
        ids.insert(b.id.clone());
    }
    for b in &policy.binaries {
        ids.insert(b.id.clone());
    }
    ids.into_iter().collect()
}

/// Returns the deduplicated sorted list of opaque install target IDs advertised by a node with
/// `macos.app_install` enabled (union of configured `app-install.toml` app IDs and built-in
/// targets).
#[must_use]
pub(crate) fn advertised_install_targets(policy: Option<&AppInstallPolicy>) -> Vec<String> {
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for a in ApprovedMacApp::ALL {
        ids.insert(a.wire_name().to_owned());
    }
    if let Some(policy) = policy {
        for a in &policy.apps {
            ids.insert(a.id.clone());
        }
    }
    ids.into_iter().collect()
}

/// Inspects the agent state directory for valid root-owned local policy files and returns the
/// capabilities (and optional signing Team ID + opaque target IDs) this macOS node should
/// advertise in `NodeState`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn discover_local_capabilities(state_dir: &Path) -> LocalNodeCapabilities {
    discover_local_capabilities_with_security(state_dir, enforce_root_in_production())
}

pub(crate) fn discover_local_capabilities_with_security(
    state_dir: &Path,
    enforce_root_ownership: bool,
) -> LocalNodeCapabilities {
    let mut caps = LocalNodeCapabilities::default();

    match load_apple_signing_with_security(state_dir, enforce_root_ownership) {
        Ok(Some(policy)) => {
            caps.capabilities.push(MACOS_APP_SIGN_CAPABILITY.to_owned());
            caps.apple_signing_targets = advertised_signing_targets(&policy);
            caps.apple_signing_team_id = Some(policy.identity.team_id);
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(%err, "ignoring invalid apple-signing.toml; not advertising macos.app_sign");
        }
    }

    match load_ios_delivery_with_security(state_dir, enforce_root_ownership) {
        Ok(Some(policy)) => {
            caps.capabilities.extend(
                [
                    MACOS_IOS_DELIVERY_CAPABILITY,
                    IOS_DELIVERY_BULK_INPUT_CAPABILITY,
                ]
                .map(str::to_owned),
            );
            caps.ios_delivery_targets = policy.advertised_targets();
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(%err, "ignoring invalid ios-delivery.toml; not advertising macos.ios_delivery");
        }
    }

    let app_install_policy = match load_app_install_with_security(state_dir, enforce_root_ownership)
    {
        Ok(Some(policy)) => Some(Some(policy)),
        Ok(None) => {
            // Rolling-upgrade fallback: advertise macos.app_install when the running agent binary
            // carries a valid Developer ID TeamIdentifier (or ORBIT_APPLE_TEAM_ID is configured).
            #[cfg(target_os = "macos")]
            {
                orbit_agent_tools::agent_install::macos_signature::resolve_trusted_team_id()
                    .is_ok()
                    .then_some(None)
            }
            #[cfg(not(target_os = "macos"))]
            {
                None
            }
        }
        Err(err) => {
            tracing::warn!(%err, "ignoring invalid app-install.toml; not advertising macos.app_install");
            None
        }
    };
    if let Some(maybe_policy) = app_install_policy {
        caps.capabilities
            .push(MACOS_APP_INSTALL_CAPABILITY.to_owned());
        if maybe_policy
            .as_ref()
            .is_some_and(|policy| policy.allow_team_signed_apps)
        {
            caps.capabilities
                .push(MACOS_APP_INSTALL_TEAM_ANCHOR_CAPABILITY.to_owned());
        }
        caps.app_install_targets = advertised_install_targets(maybe_policy.as_ref());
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
    parsed.validate(Some(state_dir))?;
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

/// Validates a clean relative POSIX path inside a bundle or policy directory:
/// no leading `/`, no trailing `/`, no `..` or `.` segments, no `\`, no NUL or control chars.
#[must_use]
pub(crate) fn is_valid_relative_path(path: &str) -> bool {
    if path.is_empty()
        || path.len() > 512
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\\')
        || path.bytes().any(|b| b <= 0x1f || b == 0x7f)
    {
        return false;
    }
    path.split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Validates a single flat helper filename directly under `Contents/Helpers/`.
///
/// Rejects empty strings, nested subpaths, dotfiles, surrounding whitespace, control characters,
/// backslashes, and bundle suffixes (`.app` / `.appex`, case-insensitively).
#[must_use]
pub(crate) fn is_valid_flat_helpers_leaf(leaf: &str) -> bool {
    let lower = leaf.to_ascii_lowercase();
    !leaf.is_empty()
        && leaf.len() <= 128
        && !leaf.contains('/')
        && !leaf.contains('\\')
        && !leaf.starts_with('.')
        && leaf.trim() == leaf
        && !leaf.bytes().any(|b| b <= 0x1f || b == 0x7f)
        && !lower.ends_with(".app")
        && !lower.ends_with(".appex")
}

/// Validates a reverse-DNS bundle identifier prefix for `app-install.toml`
/// (`allowed_bundle_id_prefixes`), requiring a trailing `.` so `"com.example."` matches
/// `"com.example.app"` without matching `"com.exampleevil.app"`.
fn is_valid_bundle_id_prefix(prefix: &str) -> bool {
    let Some(stem) = prefix.strip_suffix('.') else {
        return false;
    };
    (2..=255).contains(&prefix.len())
        && !prefix.starts_with('.')
        && !prefix.contains("..")
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        && stem.split('.').all(|seg| {
            !seg.is_empty()
                && seg.as_bytes()[0].is_ascii_alphanumeric()
                && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

pub(crate) fn is_valid_app_dir_name(name: &str) -> bool {
    name.len() > 4
        && name.len() <= 128
        && name.ends_with(".app")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.starts_with('.')
        && name.trim() == name
        && !name.bytes().any(|b| b <= 0x1f || b == 0x7f)
}

fn is_valid_plist_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'))
}

fn is_valid_icon_stem(stem: &str) -> bool {
    (1..=128).contains(&stem.len())
        && !stem.contains('/')
        && !stem.contains('\\')
        && !stem.contains("..")
        && !stem.starts_with('.')
        && stem.trim() == stem
        && !stem.bytes().any(|b| b <= 0x1f || b == 0x7f)
}

fn is_valid_safari_js_filename(name: &str) -> bool {
    name.len() > 3
        && name.len() <= 128
        && name.ends_with(".js")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.starts_with('.')
        && !name.bytes().any(|b| b <= 0x1f || b == 0x7f)
}

fn is_valid_appex_dir_name(name: &str) -> bool {
    name.len() > 6
        && name.len() <= 128
        && name.ends_with(".appex")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.starts_with('.')
        && name.trim() == name
        && !name.bytes().any(|b| b <= 0x1f || b == 0x7f)
}

fn is_valid_resource_bundle_name(name: &str) -> bool {
    name.len() > 7
        && name.len() <= 128
        && name.ends_with(".bundle")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.starts_with('.')
        && name.trim() == name
        && !name.bytes().any(|b| b <= 0x1f || b == 0x7f)
}

fn is_valid_embedded_framework_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".framework") else {
        return false;
    };
    !stem.is_empty()
        && name.len() <= 128
        && !stem.starts_with('.')
        && !stem.ends_with('.')
        && !stem.contains("..")
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn is_valid_ios_associated_domain(entry: &str) -> bool {
    let Some((service, domain)) = entry.split_once(':') else {
        return false;
    };
    if !ALLOWED_ASSOCIATED_DOMAIN_SERVICES.contains(&service) {
        return false;
    }
    if domain.is_empty() || domain.len() > 253 {
        return false;
    }
    let host = domain.strip_prefix("*.").unwrap_or(domain);
    if host.is_empty() || !host.contains('.') {
        return false;
    }
    host.split('.').all(|label| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    })
}

fn is_valid_ios_profile_rel_path(path: &str) -> bool {
    is_valid_relative_path(path) && path.ends_with(".mobileprovision")
}

fn is_valid_ios_xcent_rel_path(path: &str) -> bool {
    is_valid_relative_path(path) && (path.ends_with(".xcent") || path.ends_with(".entitlements"))
}

fn is_valid_ios_app_group(group: &str) -> bool {
    let Some(rest) = group.strip_prefix("group.") else {
        return false;
    };
    !rest.is_empty()
        && group.len() <= 255
        && !group.contains('*')
        && !group.contains("..")
        && !rest.starts_with('.')
        && !rest.ends_with('.')
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn is_valid_ios_keychain_access_group(group: &str, team_id: &str) -> bool {
    if group.len() > 255 || group.contains('*') {
        return false;
    }
    let team_prefix = format!("{team_id}.");
    let rest = if let Some(r) = group.strip_prefix(&team_prefix) {
        r
    } else if let Some(r) = group.strip_prefix("$(AppIdentifierPrefix)") {
        r
    } else {
        return false;
    };
    !rest.is_empty()
        && !rest.starts_with('.')
        && !rest.ends_with('.')
        && !rest.contains("..")
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn validate_ios_app_policy(
    app: &IosAppPolicy,
    team_id: &str,
    devices: &BTreeMap<String, IosDeliveryDevice>,
) -> Result<(), String> {
    let ctx = format!("ios-delivery.toml apps[{:?}]", app.id);
    if app.allowed_devices.is_empty() {
        return Err(format!("{ctx}: allowed_devices must be non-empty"));
    }
    let mut seen_devices = BTreeSet::new();
    for alias in &app.allowed_devices {
        if !devices.contains_key(alias) {
            return Err(format!(
                "{ctx}: allowed_devices references unknown device alias {alias:?}"
            ));
        }
        if !seen_devices.insert(alias.as_str()) {
            return Err(format!(
                "{ctx}: allowed_devices lists duplicate device alias {alias:?}"
            ));
        }
    }
    if app.allowed_repositories.is_empty() {
        return Err(format!("{ctx}: allowed_repositories must be non-empty"));
    }
    let mut seen_repos = BTreeSet::new();
    for repo in &app.allowed_repositories {
        if !is_valid_repository(repo) {
            return Err(format!(
                "{ctx}: allowed_repositories entry {repo:?} must match owner/repo"
            ));
        }
        if !seen_repos.insert(repo.as_str()) {
            return Err(format!(
                "{ctx}: allowed_repositories lists duplicate repository {repo:?}"
            ));
        }
    }
    if !is_valid_app_dir_name(&app.bundle_name) {
        return Err(format!(
            "{ctx}: invalid bundle_name {:?} (must be a safe *.app filename)",
            app.bundle_name
        ));
    }
    if !is_valid_bundle_identifier(&app.bundle_id) {
        return Err(format!("{ctx}: invalid bundle_id {:?}", app.bundle_id));
    }
    if !is_valid_binary_filename(&app.executable_name) {
        return Err(format!(
            "{ctx}: invalid executable_name {:?}",
            app.executable_name
        ));
    }
    if !is_valid_plist_key(&app.commit_plist_key) {
        return Err(format!(
            "{ctx}: invalid commit_plist_key {:?}",
            app.commit_plist_key
        ));
    }
    if app.baseline_build_number == 0 {
        return Err(format!("{ctx}: baseline_build_number must be >= 1"));
    }
    if !is_valid_ios_profile_rel_path(&app.profile_path) {
        return Err(format!(
            "{ctx}: profile_path {:?} must be a safe relative *.mobileprovision path",
            app.profile_path
        ));
    }
    if !is_valid_ios_xcent_rel_path(&app.xcent_path) {
        return Err(format!(
            "{ctx}: xcent_path {:?} must be a safe relative *.xcent or *.entitlements path",
            app.xcent_path
        ));
    }
    for group in &app.required_app_groups {
        if !is_valid_ios_app_group(group) {
            return Err(format!(
                "{ctx}: required_app_groups entry {group:?} must start with 'group.' and contain no wildcards"
            ));
        }
    }
    for kag in &app.required_keychain_access_groups {
        if !is_valid_ios_keychain_access_group(kag, team_id) {
            return Err(format!(
                "{ctx}: required_keychain_access_groups entry {kag:?} must start with '{team_id}.' or '$(AppIdentifierPrefix)' without wildcards"
            ));
        }
    }
    if app.required_associated_domains.len() > MAX_REQUIRED_ASSOCIATED_DOMAINS {
        return Err(format!(
            "{ctx}: required_associated_domains exceeds maximum of {MAX_REQUIRED_ASSOCIATED_DOMAINS} entries"
        ));
    }
    let mut seen_domains = BTreeSet::new();
    for domain in &app.required_associated_domains {
        if !is_valid_ios_associated_domain(domain) {
            return Err(format!(
                "{ctx}: required_associated_domains entry {domain:?} must be a valid <service>:<domain> entry"
            ));
        }
        if !seen_domains.insert(domain.as_str()) {
            return Err(format!(
                "{ctx}: duplicate required_associated_domains entry {domain:?}"
            ));
        }
    }
    if app.allowed_embedded_frameworks.len() > MAX_ALLOWED_EMBEDDED_FRAMEWORKS {
        return Err(format!(
            "{ctx}: allowed_embedded_frameworks exceeds maximum of {MAX_ALLOWED_EMBEDDED_FRAMEWORKS} entries"
        ));
    }
    let mut seen_frameworks_lower = BTreeSet::new();
    for fw in &app.allowed_embedded_frameworks {
        if !is_valid_embedded_framework_name(fw) {
            return Err(format!(
                "{ctx}: allowed_embedded_frameworks entry {fw:?} must be a safe flat *.framework directory name"
            ));
        }
        if !seen_frameworks_lower.insert(fw.to_ascii_lowercase()) {
            return Err(format!(
                "{ctx}: duplicate or case-colliding allowed_embedded_frameworks entry {fw:?}"
            ));
        }
    }
    for (k, v) in &app.extra_required_plist_values {
        if !is_valid_plist_key(k) {
            return Err(format!(
                "{ctx}: extra_required_plist_values has invalid key {k:?}"
            ));
        }
        if v.is_empty() || v.len() > 512 || v.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(format!(
                "{ctx}: extra_required_plist_values[{k:?}] has invalid string value"
            ));
        }
    }

    let expected_ext_prefix = format!("{}.", app.bundle_id);
    let mut seen_ext_names_lower = BTreeSet::new();
    let mut seen_ext_bundle_ids = BTreeSet::new();
    for ext in &app.extensions {
        let ectx = format!("{ctx}.extensions[{:?}]", ext.bundle_name);
        if !is_valid_appex_dir_name(&ext.bundle_name) {
            return Err(format!(
                "{ectx}: bundle_name must be a safe *.appex filename"
            ));
        }
        if !seen_ext_names_lower.insert(ext.bundle_name.to_ascii_lowercase()) {
            return Err(format!(
                "{ctx}: duplicate or case-colliding extension bundle_name {:?}",
                ext.bundle_name
            ));
        }
        if !is_valid_bundle_identifier(&ext.bundle_id)
            || !ext.bundle_id.starts_with(&expected_ext_prefix)
        {
            return Err(format!(
                "{ectx}: bundle_id {:?} must be a valid bundle identifier prefixed by {expected_ext_prefix:?}",
                ext.bundle_id
            ));
        }
        if !seen_ext_bundle_ids.insert(ext.bundle_id.as_str()) {
            return Err(format!(
                "{ctx}: duplicate extension bundle_id {:?}",
                ext.bundle_id
            ));
        }
        if !is_valid_binary_filename(&ext.executable_name) {
            return Err(format!(
                "{ectx}: invalid executable_name {:?}",
                ext.executable_name
            ));
        }
        if !is_valid_bundle_identifier(&ext.extension_point) {
            return Err(format!(
                "{ectx}: invalid extension_point {:?}",
                ext.extension_point
            ));
        }
        if !is_valid_ios_profile_rel_path(&ext.profile_path) {
            return Err(format!(
                "{ectx}: profile_path {:?} must be a safe relative *.mobileprovision path",
                ext.profile_path
            ));
        }
        if !is_valid_ios_xcent_rel_path(&ext.xcent_path) {
            return Err(format!(
                "{ectx}: xcent_path {:?} must be a safe relative *.xcent or *.entitlements path",
                ext.xcent_path
            ));
        }
        for group in &ext.required_app_groups {
            if !is_valid_ios_app_group(group) {
                return Err(format!(
                    "{ectx}: required_app_groups entry {group:?} must start with 'group.' and contain no wildcards"
                ));
            }
        }
        for kag in &ext.required_keychain_access_groups {
            if !is_valid_ios_keychain_access_group(kag, team_id) {
                return Err(format!(
                    "{ectx}: required_keychain_access_groups entry {kag:?} must start with '{team_id}.' or '$(AppIdentifierPrefix)' without wildcards"
                ));
            }
        }
        let mut seen_bundles_lower = BTreeSet::new();
        for rb in &ext.allowed_resource_bundles {
            if !is_valid_resource_bundle_name(rb) {
                return Err(format!(
                    "{ectx}: allowed_resource_bundles entry {rb:?} must be a safe *.bundle filename"
                ));
            }
            if !seen_bundles_lower.insert(rb.to_ascii_lowercase()) {
                return Err(format!(
                    "{ectx}: duplicate allowed_resource_bundles entry {rb:?}"
                ));
            }
        }
        if !ext.allowed_safari_js.is_empty() && ext.extension_point != SAFARI_WEB_EXTENSION_POINT {
            return Err(format!(
                "{ectx}: allowed_safari_js is only permitted when extension_point == {SAFARI_WEB_EXTENSION_POINT:?}"
            ));
        }
        for js in &ext.allowed_safari_js {
            if !is_valid_safari_js_filename(js) {
                return Err(format!(
                    "{ectx}: allowed_safari_js entry {js:?} must be a safe top-level *.js filename"
                ));
            }
        }
    }
    Ok(())
}

/// Validates a policy entitlement map, unconditionally rejecting all hard-coded forbidden
/// entitlements and malformed keys/values.
pub(crate) fn validate_entitlements(
    entitlements: &BTreeMap<String, EntitlementValue>,
    context: &str,
) -> Result<(), String> {
    for (key, value) in entitlements {
        if !is_valid_plist_key(key) {
            return Err(format!("{context}: invalid entitlement key {key:?}"));
        }
        if FORBIDDEN_ENTITLEMENTS.contains(&key.as_str()) {
            return Err(format!(
                "{context}: entitlement {key:?} is unconditionally forbidden by hard-coded security policy"
            ));
        }
        match value {
            EntitlementValue::Bool(_) => {}
            EntitlementValue::String(s) => {
                if s.len() > 512 || s.bytes().any(|b| b < 0x20 || b == 0x7f) {
                    return Err(format!(
                        "{context}: entitlement {key:?} has invalid string value"
                    ));
                }
            }
            EntitlementValue::Array(items) => {
                if items.len() > 64 {
                    return Err(format!(
                        "{context}: entitlement {key:?} array exceeds 64 entries"
                    ));
                }
                for item in items {
                    if item.len() > 512 || item.bytes().any(|b| b < 0x20 || b == 0x7f) {
                        return Err(format!(
                            "{context}: entitlement {key:?} contains invalid array item"
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Resolves and validates that `raw_path` sits strictly inside `<state_dir>/profiles/` with no
/// traversal (`..`/`.`) or path escape.
pub(crate) fn resolve_provision_profile_path(
    state_dir: &Path,
    raw_path: &str,
) -> Result<PathBuf, String> {
    if raw_path.is_empty()
        || raw_path.len() > 512
        || raw_path.contains('\\')
        || raw_path.bytes().any(|b| b <= 0x1f || b == 0x7f)
    {
        return Err(format!("invalid provision_profile.path {raw_path:?}"));
    }
    let profiles_root = state_dir.join("profiles");
    let rel_under_profiles = if raw_path.starts_with('/') {
        let profiles_prefix = format!("{}/", profiles_root.to_string_lossy());
        let Some(rest) = raw_path.strip_prefix(&profiles_prefix) else {
            return Err(format!(
                "provision_profile.path {raw_path:?} must live strictly under {}",
                profiles_root.display()
            ));
        };
        rest
    } else if let Some(rest) = raw_path.strip_prefix("profiles/") {
        rest
    } else {
        return Err(format!(
            "provision_profile.path {raw_path:?} must live strictly under profiles/"
        ));
    };

    if !is_valid_relative_path(rel_under_profiles) {
        return Err(format!(
            "provision_profile.path {raw_path:?} contains invalid or traversing path segments"
        ));
    }
    Ok(profiles_root.join(rel_under_profiles))
}

fn validate_provision_profile_policy(
    profile: &ProvisionProfilePolicy,
    state_dir: Option<&Path>,
    required_dest_prefix: Option<&str>,
    context: &str,
) -> Result<(), String> {
    if let Some(dir) = state_dir {
        resolve_provision_profile_path(dir, &profile.path)
            .map_err(|err| format!("{context}: {err}"))?;
    } else if let Some(rest) = profile.path.strip_prefix("profiles/") {
        if !is_valid_relative_path(rest) {
            return Err(format!("{context}: invalid provision_profile.path"));
        }
    } else {
        return Err(format!(
            "{context}: provision_profile.path must live strictly under profiles/"
        ));
    }
    if Uuid::parse_str(&profile.uuid).is_err() {
        return Err(format!(
            "{context}: provision_profile.uuid {:?} must be a valid UUID",
            profile.uuid
        ));
    }
    if !is_valid_relative_path(&profile.bundle_rel_dest) {
        return Err(format!(
            "{context}: invalid provision_profile.bundle_rel_dest {:?}",
            profile.bundle_rel_dest
        ));
    }
    if !profile
        .bundle_rel_dest
        .to_ascii_lowercase()
        .ends_with(".provisionprofile")
    {
        return Err(format!(
            "{context}: provision_profile.bundle_rel_dest {:?} must end with .provisionprofile",
            profile.bundle_rel_dest
        ));
    }
    if let Some(prefix) = required_dest_prefix
        && !profile.bundle_rel_dest.starts_with(prefix)
    {
        return Err(format!(
            "{context}: provision_profile.bundle_rel_dest {:?} must sit under {prefix:?}",
            profile.bundle_rel_dest
        ));
    }
    Ok(())
}

/// Opens and strictly verifies a pinned local provisioning profile file under
/// `<state_dir>/profiles/`:
/// - Path resolved strictly under `<state_dir>/profiles/` (rejecting `..` or outside paths).
/// - Parent directories verified against symlinks and group/world write bits (plus root ownership
///   when `enforce_root_ownership` is true).
/// - Opened with `O_NOFOLLOW | O_CLOEXEC`.
/// - Verified via `fstat` to be a regular single-link file (`nlink == 1`), `uid == 0` when
///   `enforce_root_ownership` is true, and `(mode & 0o077) == 0` with no special mode bits.
pub(crate) fn read_verified_provision_profile(
    state_dir: &Path,
    profile: &ProvisionProfilePolicy,
    enforce_root_ownership: bool,
) -> Result<Vec<u8>, String> {
    let path = resolve_provision_profile_path(state_dir, &profile.path)?;
    let Some(parent) = path.parent() else {
        return Err("provision profile has no parent directory".into());
    };
    verify_parent_dirs(parent, enforce_root_ownership)?;

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                format!(
                    "refusing symlink provision profile {} (O_NOFOLLOW)",
                    path.display()
                )
            } else {
                format!("failed to open provision profile {}: {err}", path.display())
            }
        })?;

    let meta = file.metadata().map_err(|err| {
        format!(
            "failed to fstat provision profile {}: {err}",
            path.display()
        )
    })?;
    if !meta.is_file() {
        return Err(format!(
            "refusing non-regular provision profile {}",
            path.display()
        ));
    }
    if meta.nlink() != 1 {
        return Err(format!(
            "refusing hardlinked provision profile {} (nlink={}, expected 1)",
            path.display(),
            meta.nlink()
        ));
    }
    if enforce_root_ownership && meta.uid() != 0 {
        return Err(format!(
            "refusing provision profile {} owned by uid {} (must be root uid 0)",
            path.display(),
            meta.uid()
        ));
    }
    let perm_mode = meta.permissions().mode() & 0o7777;
    if !matches!(perm_mode, 0o400 | 0o600) {
        return Err(format!(
            "refusing provision profile {} with mode {:04o} (must be exact 0600 or 0400)",
            path.display(),
            perm_mode
        ));
    }
    if meta.len() == 0 || meta.len() > MAX_PROVISION_PROFILE_BYTES {
        return Err(format!(
            "refusing provision profile {} with size {} outside 1..={MAX_PROVISION_PROFILE_BYTES}",
            path.display(),
            meta.len()
        ));
    }

    let mut raw = Vec::new();
    file.take(MAX_PROVISION_PROFILE_BYTES.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|err| format!("failed to read provision profile {}: {err}", path.display()))?;
    if raw.is_empty() || raw.len() as u64 > MAX_PROVISION_PROFILE_BYTES {
        return Err(format!(
            "refusing provision profile {} exceeding {MAX_PROVISION_PROFILE_BYTES} bytes",
            path.display()
        ));
    }
    Ok(raw)
}

fn validate_launch_agent_template(
    template: &LaunchAgentTemplatePolicy,
    context: &str,
) -> Result<(), String> {
    if !is_valid_relative_path(&template.resource_rel_path)
        || !template.resource_rel_path.ends_with(".plist")
    {
        return Err(format!(
            "{context}: launch_agent.resource_rel_path {:?} must be a clean relative .plist path",
            template.resource_rel_path
        ));
    }
    if !is_valid_bundle_identifier(&template.label) {
        return Err(format!(
            "{context}: launch_agent.label {:?} is invalid",
            template.label
        ));
    }
    if template.placeholder.is_empty()
        || template.placeholder.len() > 64
        || template
            .placeholder
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'<' | b'>' | b'&' | b'"' | b'\''))
    {
        return Err(format!(
            "{context}: launch_agent.placeholder {:?} is invalid",
            template.placeholder
        ));
    }
    if template.suffix.contains("..")
        || template.suffix.contains('\\')
        || template.suffix.bytes().any(|b| b <= 0x1f || b == 0x7f)
    {
        return Err(format!(
            "{context}: launch_agent.suffix {:?} is invalid",
            template.suffix
        ));
    }
    for arg in &template.trailing_args {
        if arg.len() > 128 || arg.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(format!(
                "{context}: launch_agent.trailing_args contains invalid arg"
            ));
        }
    }
    Ok(())
}

fn validate_signing_bundle(
    bundle: &SigningBundlePolicy,
    identity: &AppleSigningIdentity,
    state_dir: Option<&Path>,
) -> Result<(), String> {
    let ctx = format!("apple-signing.toml bundles[{:?}]", bundle.id);
    if bundle.identities.is_empty() {
        return Err(format!("{ctx}: identities must be non-empty"));
    }
    for ident in &bundle.identities {
        if ident.bundle_names.is_empty() {
            return Err(format!("{ctx}: identity.bundle_names must be non-empty"));
        }
        for name in &ident.bundle_names {
            if !is_valid_app_dir_name(name) {
                return Err(format!("{ctx}: invalid bundle_name {name:?}"));
            }
        }
        if !is_valid_bundle_identifier(&ident.bundle_id) {
            return Err(format!("{ctx}: invalid bundle_id {:?}", ident.bundle_id));
        }
        if !is_valid_binary_filename(&ident.executable) {
            return Err(format!("{ctx}: invalid executable {:?}", ident.executable));
        }
        if let Some(display) = &ident.display_name
            && (display.is_empty()
                || display.len() > 128
                || display.trim() != display
                || display.bytes().any(|b| b < 0x20 || b == 0x7f))
        {
            return Err(format!("{ctx}: invalid display_name {display:?}"));
        }
    }
    if let Some(icon) = &bundle.icon_name
        && !is_valid_icon_stem(icon)
    {
        return Err(format!("{ctx}: invalid icon_name {icon:?}"));
    }
    if let Some(commit_key) = &bundle.commit_plist_key
        && !is_valid_plist_key(commit_key)
    {
        return Err(format!("{ctx}: invalid commit_plist_key {commit_key:?}"));
    }
    for extra in &bundle.extra_allowed_plist_keys {
        if !is_valid_plist_key(extra) {
            return Err(format!(
                "{ctx}: invalid extra_allowed_plist_keys entry {extra:?}"
            ));
        }
    }
    if bundle.notarize && identity.notary_profiles.is_empty() {
        return Err(format!(
            "{ctx}: notarize = true requires non-empty identity.notary_profiles"
        ));
    }
    validate_entitlements(&bundle.entitlements, &ctx)?;
    if let Some(prof) = &bundle.provision_profile {
        validate_provision_profile_policy(prof, state_dir, Some("Contents/"), &ctx)?;
    }
    for js in &bundle.allowed_safari_js {
        if !is_valid_safari_js_filename(js) {
            return Err(format!(
                "{ctx}: allowed_safari_js entry {js:?} must be a single *.js filename"
            ));
        }
    }
    for la in &bundle.launch_agents {
        validate_launch_agent_template(la, &ctx)?;
    }

    let mut helper_ids = BTreeSet::new();
    let mut nested_bundle_paths = BTreeSet::new();
    for helper in &bundle.helpers {
        let hctx = format!("{ctx}.helpers[{:?}]", helper.id);
        if !is_valid_target_id(&helper.id) {
            return Err(format!("{hctx}: invalid helper id"));
        }
        if !helper_ids.insert(helper.id.as_str()) {
            return Err(format!("{ctx}: duplicate helper id {:?}", helper.id));
        }
        if !is_valid_relative_path(&helper.executable_rel_path) {
            return Err(format!(
                "{hctx}: invalid executable_rel_path {:?}",
                helper.executable_rel_path
            ));
        }
        match helper.kind {
            HelperKind::NestedApp => {
                let Some(bp) = &helper.bundle_path else {
                    return Err(format!("{hctx}: nested_app requires bundle_path"));
                };
                if !is_valid_relative_path(bp) || !bp.ends_with(".app") {
                    return Err(format!(
                        "{hctx}: nested_app bundle_path {bp:?} must be a clean relative .app path"
                    ));
                }
                if helper.extension_point.is_some() {
                    return Err(format!("{hctx}: nested_app must not set extension_point"));
                }
                let expected_prefix = format!("{bp}/Contents/MacOS/");
                if !helper.executable_rel_path.starts_with(&expected_prefix) {
                    return Err(format!(
                        "{hctx}: executable_rel_path must start with {expected_prefix:?}"
                    ));
                }
                nested_bundle_paths.insert(bp.as_str());
            }
            HelperKind::Appex => {
                let Some(bp) = &helper.bundle_path else {
                    return Err(format!("{hctx}: appex requires bundle_path"));
                };
                if !is_valid_relative_path(bp) || !bp.ends_with(".appex") {
                    return Err(format!(
                        "{hctx}: appex bundle_path {bp:?} must be a clean relative .appex path"
                    ));
                }
                let Some(ep) = &helper.extension_point else {
                    return Err(format!("{hctx}: appex requires extension_point"));
                };
                if !is_valid_bundle_identifier(ep) {
                    return Err(format!("{hctx}: invalid extension_point {ep:?}"));
                }
                let expected_prefix = format!("{bp}/Contents/MacOS/");
                if !helper.executable_rel_path.starts_with(&expected_prefix) {
                    return Err(format!(
                        "{hctx}: executable_rel_path must start with {expected_prefix:?}"
                    ));
                }
                nested_bundle_paths.insert(bp.as_str());
            }
            HelperKind::Macho | HelperKind::Dylib => {
                if helper.bundle_path.is_some() {
                    return Err(format!(
                        "{hctx}: {:?} helper must not set bundle_path",
                        helper.kind
                    ));
                }
                if helper.extension_point.is_some() {
                    return Err(format!(
                        "{hctx}: {:?} helper must not set extension_point",
                        helper.kind
                    ));
                }
                if helper.allow_relative_resource_symlinks {
                    return Err(format!(
                        "{hctx}: allow_relative_resource_symlinks is only valid on nested_app/appex"
                    ));
                }
                if helper.provision_profile.is_some() {
                    return Err(format!(
                        "{hctx}: provision_profile is only valid on nested_app/appex"
                    ));
                }
                if helper.launch_agent.is_some() {
                    return Err(format!(
                        "{hctx}: launch_agent is only valid on nested_app/appex"
                    ));
                }
                if helper.kind == HelperKind::Dylib
                    && !helper
                        .executable_rel_path
                        .to_ascii_lowercase()
                        .ends_with(".dylib")
                {
                    return Err(format!(
                        "{hctx}: dylib executable_rel_path must end with .dylib"
                    ));
                }
            }
        }
        if let Some(containing) = &helper.containing_bundle_path {
            if !is_valid_relative_path(containing) {
                return Err(format!(
                    "{hctx}: invalid containing_bundle_path {containing:?}"
                ));
            }
            let prefix = format!("{containing}/");
            if !helper.executable_rel_path.starts_with(&prefix) {
                return Err(format!(
                    "{hctx}: executable_rel_path must sit inside containing_bundle_path {containing:?}"
                ));
            }
        }
        if !helper.identifier.is_empty() && !is_valid_bundle_identifier(&helper.identifier) {
            return Err(format!(
                "{hctx}: invalid identifier {:?}",
                helper.identifier
            ));
        }
        for (bid, hid) in &helper.identifiers_by_bundle_id {
            if !is_valid_bundle_identifier(bid) || !is_valid_bundle_identifier(hid) {
                return Err(format!(
                    "{hctx}: invalid identifiers_by_bundle_id entry ({bid:?} => {hid:?})"
                ));
            }
        }
        for ident in &bundle.identities {
            if helper.identifier_for(&ident.bundle_id).is_none() {
                return Err(format!(
                    "{hctx}: missing signing identifier for bundle_id {:?}",
                    ident.bundle_id
                ));
            }
        }
        validate_entitlements(&helper.entitlements, &hctx)?;
        if let Some(prof) = &helper.provision_profile {
            let bp = helper.bundle_path.as_deref().unwrap_or("");
            let prefix = format!("{bp}/Contents/");
            validate_provision_profile_policy(prof, state_dir, Some(&prefix), &hctx)?;
        }
        if let Some(la) = &helper.launch_agent {
            validate_launch_agent_template(la, &hctx)?;
        }
    }

    for rb in &bundle.allowed_resource_bundles {
        if !is_valid_relative_path(rb) {
            return Err(format!(
                "{ctx}: allowed_resource_bundles entry {rb:?} is not a valid relative path"
            ));
        }
        let under_outer_resources = rb.starts_with("Contents/Resources/");
        let under_nested_resources = nested_bundle_paths
            .iter()
            .any(|bp| rb.starts_with(&format!("{bp}/Contents/Resources/")));
        if !under_outer_resources && !under_nested_resources {
            return Err(format!(
                "{ctx}: allowed_resource_bundles entry {rb:?} must sit under Contents/Resources/"
            ));
        }
    }

    if bundle.helpers.is_empty() {
        for layout in &bundle.helper_layouts {
            if !layout.is_empty() {
                return Err(format!(
                    "{ctx}: helper_layouts references helpers when helpers list is empty"
                ));
            }
        }
    } else {
        if bundle.helper_layouts.is_empty() {
            return Err(format!(
                "{ctx}: non-empty helpers requires at least one entry in helper_layouts"
            ));
        }
        for layout in &bundle.helper_layouts {
            let mut seen = BTreeSet::new();
            for id in layout {
                if !helper_ids.contains(id.as_str()) {
                    return Err(format!(
                        "{ctx}: helper_layouts references unknown helper id {id:?}"
                    ));
                }
                if !seen.insert(id.as_str()) {
                    return Err(format!(
                        "{ctx}: helper_layouts contains duplicate helper id {id:?}"
                    ));
                }
            }
        }
    }

    for [first, second] in &bundle.identical_presign_pairs {
        if first == second
            || !helper_ids.contains(first.as_str())
            || !helper_ids.contains(second.as_str())
        {
            return Err(format!(
                "{ctx}: identical_presign_pairs entry [{first:?}, {second:?}] must name two distinct declared helpers"
            ));
        }
    }

    Ok(())
}

fn validate_app_install_target(app: &AppInstallTargetPolicy) -> Result<(), String> {
    let ctx = format!("app-install.toml apps[{:?}]", app.id);
    if app.identities.is_empty() {
        return Err(format!("{ctx}: identities must be non-empty"));
    }
    for ident in &app.identities {
        if ident.app_names.is_empty() {
            return Err(format!("{ctx}: identity.app_names must be non-empty"));
        }
        for name in &ident.app_names {
            if !is_valid_app_dir_name(name) {
                return Err(format!("{ctx}: invalid app_name {name:?}"));
            }
        }
        if !is_valid_bundle_identifier(&ident.bundle_id) {
            return Err(format!("{ctx}: invalid bundle_id {:?}", ident.bundle_id));
        }
        if !is_valid_binary_filename(&ident.executable) {
            return Err(format!("{ctx}: invalid executable {:?}", ident.executable));
        }
    }
    if let Some(icon) = &app.icon_name
        && !is_valid_icon_stem(icon)
    {
        return Err(format!("{ctx}: invalid icon_name {icon:?}"));
    }
    if let Some(commit_key) = &app.commit_plist_key
        && !is_valid_plist_key(commit_key)
    {
        return Err(format!("{ctx}: invalid commit_plist_key {commit_key:?}"));
    }
    if let Some(team_id) = &app.team_id
        && !is_valid_apple_team_id(team_id)
    {
        return Err(format!(
            "{ctx}: team_id {team_id:?} must be 10 uppercase ASCII alphanumeric characters"
        ));
    }
    if app.allowed_scopes.is_empty() {
        return Err(format!("{ctx}: allowed_scopes must be non-empty"));
    }
    for la in &app.reload_launch_agents {
        if !is_valid_bundle_identifier(&la.label) {
            return Err(format!(
                "{ctx}: reload_launch_agents label {:?} is invalid",
                la.label
            ));
        }
    }
    for layout in &app.helper_layouts {
        for helper in layout {
            if !is_valid_relative_path(&helper.relative_path) {
                return Err(format!(
                    "{ctx}: helper relative_path {:?} is invalid",
                    helper.relative_path
                ));
            }
            if !is_valid_bundle_identifier(&helper.identifier) {
                return Err(format!(
                    "{ctx}: helper identifier {:?} is invalid",
                    helper.identifier
                ));
            }
            if helper.nested_bundle_path.is_some() && helper.containing_bundle_path.is_some() {
                return Err(format!(
                    "{ctx}: helper {:?} cannot set both nested_bundle_path and containing_bundle_path",
                    helper.relative_path
                ));
            }
            if let Some(nested) = &helper.nested_bundle_path {
                if !is_valid_relative_path(nested) {
                    return Err(format!(
                        "{ctx}: helper nested_bundle_path {nested:?} is invalid"
                    ));
                }
                let expected_prefix = format!("{nested}/Contents/MacOS/");
                if !helper.relative_path.starts_with(&expected_prefix)
                    || helper.relative_path[expected_prefix.len()..].contains('/')
                {
                    return Err(format!(
                        "{ctx}: nested helper relative_path {:?} must sit directly inside {expected_prefix:?}",
                        helper.relative_path
                    ));
                }
            } else if helper.allow_relative_resource_symlinks {
                return Err(format!(
                    "{ctx}: helper allow_relative_resource_symlinks is only valid when nested_bundle_path is set"
                ));
            }
            if let Some(containing) = &helper.containing_bundle_path {
                if !is_valid_relative_path(containing) {
                    return Err(format!(
                        "{ctx}: helper containing_bundle_path {containing:?} is invalid"
                    ));
                }
                let macos_prefix = format!("{containing}/Contents/MacOS/");
                let resources_prefix = format!("{containing}/Contents/Resources/");
                let frameworks_prefix = format!("{containing}/Contents/Frameworks/");
                let valid_contained = helper
                    .relative_path
                    .strip_prefix(&macos_prefix)
                    .is_some_and(|name| !name.is_empty() && !name.contains('/'))
                    || helper
                        .relative_path
                        .strip_prefix(&resources_prefix)
                        .is_some_and(|rest| !rest.is_empty())
                    || helper
                        .relative_path
                        .strip_prefix(&frameworks_prefix)
                        .is_some_and(|rest| !rest.is_empty());
                if !valid_contained {
                    return Err(format!(
                        "{ctx}: contained helper relative_path {:?} must sit under {containing}/Contents/{{MacOS,Resources,Frameworks}}/",
                        helper.relative_path
                    ));
                }
            }
            if helper.nested_bundle_path.is_none() && helper.containing_bundle_path.is_none() {
                let valid_flat = helper
                    .relative_path
                    .strip_prefix("Contents/MacOS/")
                    .is_some_and(|name| !name.is_empty() && !name.contains('/'))
                    || helper
                        .relative_path
                        .strip_prefix("Contents/Helpers/")
                        .is_some_and(is_valid_flat_helpers_leaf)
                    || helper
                        .relative_path
                        .strip_prefix("Contents/Resources/")
                        .is_some_and(|rest| !rest.is_empty())
                    || helper
                        .relative_path
                        .strip_prefix("Contents/Frameworks/")
                        .is_some_and(|rest| !rest.is_empty());
                if !valid_flat {
                    return Err(format!(
                        "{ctx}: flat helper relative_path {:?} must sit under Contents/MacOS/, Contents/Helpers/<leaf>, Contents/Resources/, or Contents/Frameworks/",
                        helper.relative_path
                    ));
                }
            }
        }
    }
    Ok(())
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
        assert_eq!(signing.identity.notary_profiles, ["release-notary"]);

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

    #[test]
    fn apple_signing_parses_full_generic_bundles_and_binaries_and_enforces_invariants() {
        let dir = private_dir();
        let full_toml = r#"
schema = 1

[identity]
team_id = "TEAM123456"
certificate_class = "Developer ID Application"
notary_profiles = ["acme-notary"]

[[bundles]]
id = "acme-app"
icon_name = "AcmeIcon"
commit_plist_key = "AcmeSourceCommit"
extra_allowed_plist_keys = ["AcmeChannel"]
notarize = true
allowed_resource_bundles = ["Contents/Resources/AcmeResources.bundle"]
allowed_safari_js = ["content.js", "background.js"]
helper_layouts = [
  ["acme-dylib", "acme-tool", "acme-ext", "acme-helper-app"],
]
identical_presign_pairs = []

[[bundles.identities]]
bundle_names = ["Acme.app", "Acme Legacy.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
display_name = "Acme"

[bundles.entitlements]
"com.apple.security.app-sandbox" = true
"com.apple.application-identifier" = "TEAM123456.com.example.acme"
"com.apple.security.application-groups" = ["TEAM123456.com.example.acme.shared"]

[bundles.provision_profile]
path = "profiles/acme-app.provisionprofile"
uuid = "11111111-2222-3333-4444-555555555555"

[[bundles.helpers]]
id = "acme-dylib"
kind = "dylib"
executable_rel_path = "Contents/Frameworks/libacme.dylib"
identifier = "com.example.acme.libacme"

[[bundles.helpers]]
id = "acme-tool"
kind = "macho"
executable_rel_path = "Contents/MacOS/acme-tool"
identifier = "com.example.acme.tool"

[[bundles.helpers]]
id = "acme-ext"
kind = "appex"
bundle_path = "Contents/PlugIns/AcmeExtension.appex"
executable_rel_path = "Contents/PlugIns/AcmeExtension.appex/Contents/MacOS/AcmeExtension"
identifier = "com.example.acme.extension"
extension_point = "com.apple.Safari.web-extension"
allow_relative_resource_symlinks = true

[bundles.helpers.entitlements]
"com.apple.security.app-sandbox" = true

[[bundles.helpers]]
id = "acme-helper-app"
kind = "nested_app"
bundle_path = "Contents/Helpers/Acme Helper.app"
executable_rel_path = "Contents/Helpers/Acme Helper.app/Contents/MacOS/acme-helper"
identifier = "com.example.acme.helper"

[bundles.helpers.launch_agent]
resource_rel_path = "Contents/Resources/com.example.acme.helper.plist"
label = "com.example.acme.helper"
placeholder = "__APP_PATH__"
suffix = "/Contents/MacOS/acme-helper"
trailing_args = ["--daemon"]

[[binaries]]
id = "acme-cli"
binary_name = "acme-cli"
identifiers = ["com.example.acme.cli"]
"#;
        write_policy(dir.path(), APPLE_SIGNING_POLICY_FILE, full_toml, 0o600);
        let parsed = load_apple_signing_with_security(dir.path(), false)
            .expect("full apple-signing.toml parses")
            .expect("present");
        assert_eq!(parsed.bundles.len(), 1);
        assert_eq!(parsed.binaries.len(), 1);
        let bundle = parsed.bundle("acme-app").expect("acme-app bundle");
        assert_eq!(bundle.helpers.len(), 4);
        assert_eq!(
            bundle.entitlements.get("com.apple.security.app-sandbox"),
            Some(&EntitlementValue::Bool(true))
        );
        assert_eq!(
            bundle.entitlements.get("com.apple.application-identifier"),
            Some(&EntitlementValue::String(
                "TEAM123456.com.example.acme".into()
            ))
        );
        assert_eq!(
            bundle
                .entitlements
                .get("com.apple.security.application-groups"),
            Some(&EntitlementValue::Array(vec![
                "TEAM123456.com.example.acme.shared".into()
            ]))
        );
        assert_eq!(
            bundle
                .provision_profile
                .as_ref()
                .expect("profile")
                .bundle_rel_dest,
            "Contents/embedded.provisionprofile"
        );
        assert_eq!(
            parsed.binary("acme-cli").expect("binary").binary_name,
            "acme-cli"
        );

        // Reject unknown fields via #[serde(deny_unknown_fields)].
        let with_unknown = format!("{full_toml}\nextra_top_level = true\n");
        write_policy(dir.path(), APPLE_SIGNING_POLICY_FILE, &with_unknown, 0o600);
        assert!(load_apple_signing_with_security(dir.path(), false).is_err());

        // Reject ALL 5 hard-coded forbidden entitlements on both bundle and helper.
        for forbidden in FORBIDDEN_ENTITLEMENTS {
            let bad_bundle = format!(
                r#"
schema = 1
[identity]
team_id = "TEAM123456"
certificate_class = "Developer ID Application"

[[bundles]]
id = "acme-app"
[[bundles.identities]]
bundle_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
[bundles.entitlements]
"{forbidden}" = true
"#
            );
            write_policy(dir.path(), APPLE_SIGNING_POLICY_FILE, &bad_bundle, 0o600);
            assert!(
                load_apple_signing_with_security(dir.path(), false).is_err(),
                "forbidden bundle entitlement {forbidden} must be rejected"
            );

            let bad_helper = format!(
                r#"
schema = 1
[identity]
team_id = "TEAM123456"
certificate_class = "Developer ID Application"

[[bundles]]
id = "acme-app"
helper_layouts = [["acme-tool"]]
[[bundles.identities]]
bundle_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
[[bundles.helpers]]
id = "acme-tool"
kind = "macho"
executable_rel_path = "Contents/MacOS/acme-tool"
identifier = "com.example.acme.tool"
[bundles.helpers.entitlements]
"{forbidden}" = true
"#
            );
            write_policy(dir.path(), APPLE_SIGNING_POLICY_FILE, &bad_helper, 0o600);
            assert!(
                load_apple_signing_with_security(dir.path(), false).is_err(),
                "forbidden helper entitlement {forbidden} must be rejected"
            );
        }

        // Reject provision profile paths outside `profiles/` or using traversal.
        for bad_profile_path in [
            "../etc/passwd",
            "/tmp/evil.provisionprofile",
            "profiles/../../escape.provisionprofile",
            "profiles/sub/../escape.provisionprofile",
            "profiles/./dot.provisionprofile",
            "other/acme.provisionprofile",
            "profiles/",
        ] {
            let bad_prof = format!(
                r#"
schema = 1
[identity]
team_id = "TEAM123456"
certificate_class = "Developer ID Application"

[[bundles]]
id = "acme-app"
[[bundles.identities]]
bundle_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
[bundles.provision_profile]
path = "{bad_profile_path}"
uuid = "11111111-2222-3333-4444-555555555555"
"#
            );
            write_policy(dir.path(), APPLE_SIGNING_POLICY_FILE, &bad_prof, 0o600);
            assert!(
                load_apple_signing_with_security(dir.path(), false).is_err(),
                "bad profile path {bad_profile_path:?} must be rejected"
            );
        }

        // Reject invalid TargetIds.
        for bad_id in ["", "UPPER", "../escape", "a..b", "-bad", "has/slash"] {
            let bad_target = format!(
                r#"
schema = 1
[identity]
team_id = "TEAM123456"
certificate_class = "Developer ID Application"

[[bundles]]
id = "{bad_id}"
[[bundles.identities]]
bundle_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
"#
            );
            write_policy(dir.path(), APPLE_SIGNING_POLICY_FILE, &bad_target, 0o600);
            assert!(
                load_apple_signing_with_security(dir.path(), false).is_err(),
                "invalid TargetId {bad_id:?} must be rejected"
            );
        }

        // Reject Appex without extension_point or without bundle_path.
        let appex_no_ext_point = r#"
schema = 1
[identity]
team_id = "TEAM123456"
certificate_class = "Developer ID Application"

[[bundles]]
id = "acme-app"
helper_layouts = [["ext"]]
[[bundles.identities]]
bundle_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
[[bundles.helpers]]
id = "ext"
kind = "appex"
bundle_path = "Contents/PlugIns/Acme.appex"
executable_rel_path = "Contents/PlugIns/Acme.appex/Contents/MacOS/Acme"
identifier = "com.example.acme.ext"
"#;
        write_policy(
            dir.path(),
            APPLE_SIGNING_POLICY_FILE,
            appex_no_ext_point,
            0o600,
        );
        assert!(load_apple_signing_with_security(dir.path(), false).is_err());

        let appex_no_bundle_path = r#"
schema = 1
[identity]
team_id = "TEAM123456"
certificate_class = "Developer ID Application"

[[bundles]]
id = "acme-app"
helper_layouts = [["ext"]]
[[bundles.identities]]
bundle_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
[[bundles.helpers]]
id = "ext"
kind = "appex"
executable_rel_path = "Contents/PlugIns/Acme.appex/Contents/MacOS/Acme"
identifier = "com.example.acme.ext"
extension_point = "com.apple.Safari.web-extension"
"#;
        write_policy(
            dir.path(),
            APPLE_SIGNING_POLICY_FILE,
            appex_no_bundle_path,
            0o600,
        );
        assert!(load_apple_signing_with_security(dir.path(), false).is_err());

        // Reject notarize = true with empty notary_profiles.
        let notarize_without_profile = r#"
schema = 1
[identity]
team_id = "TEAM123456"
certificate_class = "Developer ID Application"

[[bundles]]
id = "acme-app"
notarize = true
[[bundles.identities]]
bundle_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
"#;
        write_policy(
            dir.path(),
            APPLE_SIGNING_POLICY_FILE,
            notarize_without_profile,
            0o600,
        );
        assert!(load_apple_signing_with_security(dir.path(), false).is_err());

        // Reject provision_profile.bundle_rel_dest not ending in .provisionprofile.
        let bad_prof_dest = r#"
schema = 1
[identity]
team_id = "TEAM123456"
certificate_class = "Developer ID Application"

[[bundles]]
id = "acme-app"
[[bundles.identities]]
bundle_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
[bundles.provision_profile]
path = "profiles/acme.provisionprofile"
uuid = "11111111-2222-3333-4444-555555555555"
bundle_rel_dest = "Contents/Info.plist"
"#;
        write_policy(dir.path(), APPLE_SIGNING_POLICY_FILE, bad_prof_dest, 0o600);
        assert!(load_apple_signing_with_security(dir.path(), false).is_err());
    }

    #[test]
    fn app_install_parses_generic_apps_rejects_invalid_and_populates_capabilities() {
        let dir = private_dir();
        let signing_toml = r#"
schema = 1
[identity]
team_id = "TEAM123456"
certificate_class = "Developer ID Application"

[[bundles]]
id = "acme-app"
[[bundles.identities]]
bundle_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"

[[binaries]]
id = "acme-cli"
binary_name = "acme-cli"
identifiers = ["com.example.acme.cli"]
"#;
        let install_toml = r#"
schema = 1
trusted_team_ids = ["TEAM123456"]

[[apps]]
id = "acme-app"
icon_name = "AcmeIcon"
commit_plist_key = "AcmeSourceCommit"
allowed_scopes = ["applications", "user_applications"]
allow_restart_if_running = true
guard_unrelated_destination = true
requires_cef_runtime = false
helper_layouts = [[
  { relative_path = "Contents/Helpers/Acme Helper.app/Contents/MacOS/acme-helper", identifier = "com.example.acme.helper", nested_bundle_path = "Contents/Helpers/Acme Helper.app" },
]]

[[apps.identities]]
app_names = ["Acme.app", "Acme Old.app"]
bundle_id = "com.example.acme"
executable = "acme-app"

[[apps.reload_launch_agents]]
label = "com.example.acme.agent"
required = true
"#;
        write_policy(dir.path(), APPLE_SIGNING_POLICY_FILE, signing_toml, 0o600);
        write_policy(dir.path(), APP_INSTALL_POLICY_FILE, install_toml, 0o600);

        let parsed = load_app_install_with_security(dir.path(), false)
            .expect("valid app-install.toml")
            .expect("present");
        let app = parsed.app("acme-app").expect("acme-app");
        assert_eq!(app.reload_launch_agents.len(), 1);
        assert_eq!(app.helper_layouts.len(), 1);
        assert_eq!(app.helper_layouts[0].len(), 1);

        // Capability discovery advertises deduplicated sorted union of local TOML + legacy targets.
        let caps = discover_local_capabilities_with_security(dir.path(), false);
        assert_eq!(caps.apple_signing_team_id.as_deref(), Some("TEAM123456"));
        assert!(caps.apple_signing_targets.contains(&"acme-app".to_owned()));
        assert!(caps.apple_signing_targets.contains(&"acme-cli".to_owned()));
        assert_eq!(
            caps.apple_signing_targets,
            [
                "acme-app",
                "acme-cli",
                "conn",
                "conn_server",
                "darwin_agent",
                "orbit",
                "orbit_agent",
                "remote_control"
            ]
        );
        assert_eq!(
            caps.app_install_targets,
            ["acme-app", "conn", "conn_server", "orbit", "remote-control"]
        );
        assert!(
            caps.app_install_targets
                .contains(&"remote-control".to_owned())
        );
        assert!(advertised_install_targets(None).contains(&"remote-control".to_owned()));

        // Reject unknown field in app-install.toml.
        let bad_unknown = format!("{install_toml}\nunknown_key = 1\n");
        write_policy(dir.path(), APP_INSTALL_POLICY_FILE, &bad_unknown, 0o600);
        assert!(load_app_install_with_security(dir.path(), false).is_err());

        // Reject invalid TargetId in app-install.toml.
        let bad_id = r#"
schema = 1
trusted_team_ids = ["TEAM123456"]

[[apps]]
id = "../escape"
allowed_scopes = ["applications"]
[[apps.identities]]
app_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
"#;
        write_policy(dir.path(), APP_INSTALL_POLICY_FILE, bad_id, 0o600);
        assert!(load_app_install_with_security(dir.path(), false).is_err());

        // Accept flat Mach-O helpers under Contents/Helpers/<leaf>, Contents/Resources/, and
        // Contents/Frameworks/, and nested helpers with allow_relative_resource_symlinks = true.
        let flat_and_symlink_toml = r#"
schema = 1
trusted_team_ids = ["TEAM123456"]

[[apps]]
id = "acme-app"
allowed_scopes = ["applications"]
helper_layouts = [[
  { relative_path = "Contents/Helpers/acme-bridge", identifier = "com.example.acme.bridge" },
  { relative_path = "Contents/Resources/acme-core", identifier = "com.example.acme.core" },
  { relative_path = "Contents/Frameworks/acme-tool", identifier = "com.example.acme.tool" },
  { relative_path = "Contents/Helpers/Acme Helper.app/Contents/MacOS/acme-helper", identifier = "com.example.acme.helper", nested_bundle_path = "Contents/Helpers/Acme Helper.app", allow_relative_resource_symlinks = true },
]]
[[apps.identities]]
app_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
"#;
        write_policy(
            dir.path(),
            APP_INSTALL_POLICY_FILE,
            flat_and_symlink_toml,
            0o600,
        );
        let loaded = load_app_install_with_security(dir.path(), false)
            .expect("flat Helpers/Resources/Frameworks helpers and nested resource symlink flag must pass")
            .expect("present");
        let app = loaded.app("acme-app").expect("acme-app");
        assert_eq!(
            app.helper_layouts[0][0].relative_path,
            "Contents/Helpers/acme-bridge"
        );
        assert!(app.helper_layouts[0][3].allow_relative_resource_symlinks);

        // Reject invalid flat helpers under Contents/Helpers/ (nested subpath, .app, .appex, dotfile).
        for bad_helpers_path in [
            "Contents/Helpers/sub/acme-bridge",
            "Contents/Helpers/Acme.app",
            "Contents/Helpers/Acme.appex",
            "Contents/Helpers/.hidden",
        ] {
            let bad_toml = format!(
                r#"
schema = 1
trusted_team_ids = ["TEAM123456"]

[[apps]]
id = "acme-app"
allowed_scopes = ["applications"]
helper_layouts = [[
  {{ relative_path = {bad_helpers_path:?}, identifier = "com.example.acme.bridge" }},
]]
[[apps.identities]]
app_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
"#
            );
            write_policy(dir.path(), APP_INSTALL_POLICY_FILE, &bad_toml, 0o600);
            assert!(
                load_app_install_with_security(dir.path(), false).is_err(),
                "invalid flat Contents/Helpers path {bad_helpers_path:?} must fail validation"
            );
        }

        // Reject helper specifying both nested_bundle_path and containing_bundle_path.
        let bad_both_bundle_paths = r#"
schema = 1
trusted_team_ids = ["TEAM123456"]

[[apps]]
id = "acme-app"
allowed_scopes = ["applications"]
helper_layouts = [[
  { relative_path = "Contents/Helpers/Acme Helper.app/Contents/MacOS/acme-helper", identifier = "com.example.acme.helper", nested_bundle_path = "Contents/Helpers/Acme Helper.app", containing_bundle_path = "Contents/Helpers/Acme Helper.app" },
]]
[[apps.identities]]
app_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
"#;
        write_policy(
            dir.path(),
            APP_INSTALL_POLICY_FILE,
            bad_both_bundle_paths,
            0o600,
        );
        let err = load_app_install_with_security(dir.path(), false)
            .expect_err("setting both nested_bundle_path and containing_bundle_path must fail");
        assert!(
            err.contains("cannot set both nested_bundle_path and containing_bundle_path"),
            "unexpected error: {err}"
        );

        // Reject allow_relative_resource_symlinks = true on a flat helper (no nested_bundle_path).
        let bad_flat_symlink = r#"
schema = 1
trusted_team_ids = ["TEAM123456"]

[[apps]]
id = "acme-app"
allowed_scopes = ["applications"]
helper_layouts = [[
  { relative_path = "Contents/Resources/acme-core", identifier = "com.example.acme.core", allow_relative_resource_symlinks = true },
]]
[[apps.identities]]
app_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
"#;
        write_policy(dir.path(), APP_INSTALL_POLICY_FILE, bad_flat_symlink, 0o600);
        let err = load_app_install_with_security(dir.path(), false)
            .expect_err("allow_relative_resource_symlinks on flat helper must fail validation");
        assert!(
            err.contains("allow_relative_resource_symlinks"),
            "unexpected error: {err}"
        );

        // Reject flat helper outside Contents/MacOS/, Contents/Helpers/<leaf>, Contents/Resources/, or Contents/Frameworks/.
        let bad_flat_dir = r#"
schema = 1
trusted_team_ids = ["TEAM123456"]

[[apps]]
id = "acme-app"
allowed_scopes = ["applications"]
helper_layouts = [[
  { relative_path = "Contents/Library/acme-core", identifier = "com.example.acme.core" },
]]
[[apps.identities]]
app_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
"#;
        write_policy(dir.path(), APP_INSTALL_POLICY_FILE, bad_flat_dir, 0o600);
        assert!(
            load_app_install_with_security(dir.path(), false).is_err(),
            "flat helper outside MacOS/Helpers/Resources/Frameworks must fail validation"
        );
    }

    #[test]
    fn ios_delivery_parses_generic_apps_and_extensions_and_advertises_opaque_aliases_only() {
        let dir = private_dir();
        let valid_toml = r#"
schema = 1

[identity]
team_id = "TEAM123456"
certificate_class = "Apple Development"
config_dir = "acme-ios-signing"

[devices.primary-phone]
name = "Acme Test Phone"
udid = "00008110-001234567890001E"
coredevice_id = "11111111-2222-3333-4444-555555555555"

[devices.qa-phone]
name = "Acme QA Phone"

[[apps]]
id = "acme-simple"
allowed_devices = ["qa-phone", "primary-phone"]
allowed_repositories = ["acme/simple-ios"]
bundle_name = "Simple.app"
bundle_id = "com.example.simple.ios"
executable_name = "Simple"
baseline_build_number = 10
profile_path = "simple.mobileprovision"
xcent_path = "simple-release.xcent"

[[apps]]
id = "acme-ios"
allowed_devices = ["primary-phone"]
allowed_repositories = ["acme/mobile-app"]
bundle_name = "Acme.app"
bundle_id = "com.example.acme.ios"
executable_name = "Acme"
commit_plist_key = "AcmeAppCommit"
baseline_build_number = 100
profile_path = "profiles/acme.mobileprovision"
xcent_path = "xcent/acme.entitlements"
required_app_groups = ["group.com.example.acme.shared"]
required_keychain_access_groups = ["TEAM123456.com.example.acme.shared", "$(AppIdentifierPrefix)com.example.acme.store"]
requires_autofill_credential_provider = false

[apps.extra_required_plist_values]
CFBundleDisplayName = "Acme"

[[apps.extensions]]
bundle_name = "AcmeAutoFill.appex"
bundle_id = "com.example.acme.ios.autofill"
executable_name = "AcmeAutoFill"
extension_point = "com.apple.authentication-services-credential-provider-ui"
profile_path = "profiles/acme-autofill.mobileprovision"
xcent_path = "xcent/acme-autofill.xcent"
required_app_groups = ["group.com.example.acme.shared"]
required_keychain_access_groups = ["TEAM123456.com.example.acme.shared"]
requires_autofill_credential_provider = true

[[apps.extensions]]
bundle_name = "AcmeSafari.appex"
bundle_id = "com.example.acme.ios.safari"
executable_name = "AcmeSafari"
extension_point = "com.apple.Safari.web-extension"
profile_path = "profiles/acme-safari.mobileprovision"
xcent_path = "xcent/acme-safari.xcent"
required_app_groups = ["group.com.example.acme.shared"]
allowed_resource_bundles = ["WebAssets.bundle"]
allowed_safari_js = ["background.js", "content.js"]
"#;
        write_policy(dir.path(), IOS_DELIVERY_POLICY_FILE, valid_toml, 0o600);
        let parsed = load_ios_delivery_with_security(dir.path(), false)
            .expect("valid generic ios-delivery.toml")
            .expect("present");
        assert_eq!(parsed.apps.len(), 2);
        let simple = parsed.app("acme-simple").expect("acme-simple");
        assert_eq!(simple.commit_plist_key, "OrbitAppCommit");
        assert!(simple.extensions.is_empty());

        let acme = parsed.app("acme-ios").expect("acme-ios");
        assert_eq!(acme.commit_plist_key, "AcmeAppCommit");
        assert_eq!(acme.extensions.len(), 2);
        assert_eq!(
            acme.extensions[1].allowed_safari_js,
            ["background.js", "content.js"]
        );

        // Capability discovery exposes ONLY opaque app.id -> sorted device_aliases.
        let caps = discover_local_capabilities_with_security(dir.path(), false);
        for capability in [
            MACOS_IOS_DELIVERY_CAPABILITY,
            IOS_DELIVERY_BULK_INPUT_CAPABILITY,
        ] {
            assert!(caps.capabilities.iter().any(|c| c == capability));
        }
        assert_eq!(
            caps.ios_delivery_targets,
            BTreeMap::from([
                ("acme-ios".to_owned(), vec!["primary-phone".to_owned()]),
                (
                    "acme-simple".to_owned(),
                    vec!["primary-phone".to_owned(), "qa-phone".to_owned()]
                ),
            ])
        );
        let serialized = serde_json::to_string(&caps.ios_delivery_targets).expect("json");
        assert!(!serialized.contains("00008110"));
        assert!(!serialized.contains("11111111"));
        assert!(!serialized.contains("Acme Test Phone"));
        assert!(!serialized.contains("TEAM123456"));
    }

    #[test]
    fn ios_delivery_rejects_invalid_apps_extensions_paths_and_entitlement_groups() {
        let dir = private_dir();
        let assert_rejected = |label: &str, toml: &str| {
            write_policy(dir.path(), IOS_DELIVERY_POLICY_FILE, toml, 0o600);
            assert!(
                load_ios_delivery_with_security(dir.path(), false).is_err(),
                "expected invalid ios-delivery.toml ({label}) to be rejected"
            );
        };

        let header = r#"
schema = 1
[identity]
team_id = "TEAM123456"
certificate_class = "Apple Development"
config_dir = "acme-ios-signing"
[devices.primary-phone]
name = "Acme Test Phone"
"#;

        // 1. Unknown device alias in allowed_devices.
        assert_rejected(
            "unknown device alias",
            &format!(
                r#"{header}
[[apps]]
id = "acme-ios"
allowed_devices = ["ghost-phone"]
allowed_repositories = ["acme/mobile-app"]
bundle_name = "Acme.app"
bundle_id = "com.example.acme.ios"
executable_name = "Acme"
baseline_build_number = 1
profile_path = "acme.mobileprovision"
xcent_path = "acme.xcent"
"#
            ),
        );

        // 2. Duplicate app IDs.
        assert_rejected(
            "duplicate app id",
            &format!(
                r#"{header}
[[apps]]
id = "acme-ios"
allowed_devices = ["primary-phone"]
allowed_repositories = ["acme/mobile-app"]
bundle_name = "Acme.app"
bundle_id = "com.example.acme.ios"
executable_name = "Acme"
baseline_build_number = 1
profile_path = "acme.mobileprovision"
xcent_path = "acme.xcent"
[[apps]]
id = "acme-ios"
allowed_devices = ["primary-phone"]
allowed_repositories = ["acme/mobile-app"]
bundle_name = "Acme2.app"
bundle_id = "com.example.acme2.ios"
executable_name = "Acme2"
baseline_build_number = 1
profile_path = "acme2.mobileprovision"
xcent_path = "acme2.xcent"
"#
            ),
        );

        // 3. Extension bundle_id not prefixed by app.bundle_id.
        assert_rejected(
            "unprefixed extension bundle_id",
            &format!(
                r#"{header}
[[apps]]
id = "acme-ios"
allowed_devices = ["primary-phone"]
allowed_repositories = ["acme/mobile-app"]
bundle_name = "Acme.app"
bundle_id = "com.example.acme.ios"
executable_name = "Acme"
baseline_build_number = 1
profile_path = "acme.mobileprovision"
xcent_path = "acme.xcent"
[[apps.extensions]]
bundle_name = "Bad.appex"
bundle_id = "com.other.evil.ext"
executable_name = "Bad"
extension_point = "com.apple.authentication-services-credential-provider-ui"
profile_path = "bad.mobileprovision"
xcent_path = "bad.xcent"
"#
            ),
        );

        // 4. allowed_safari_js on non-Safari extension point.
        assert_rejected(
            "safari js on non-safari extension",
            &format!(
                r#"{header}
[[apps]]
id = "acme-ios"
allowed_devices = ["primary-phone"]
allowed_repositories = ["acme/mobile-app"]
bundle_name = "Acme.app"
bundle_id = "com.example.acme.ios"
executable_name = "Acme"
baseline_build_number = 1
profile_path = "acme.mobileprovision"
xcent_path = "acme.xcent"
[[apps.extensions]]
bundle_name = "AcmeAutoFill.appex"
bundle_id = "com.example.acme.ios.autofill"
executable_name = "AcmeAutoFill"
extension_point = "com.apple.authentication-services-credential-provider-ui"
profile_path = "af.mobileprovision"
xcent_path = "af.xcent"
allowed_safari_js = ["content.js"]
"#
            ),
        );

        // 5. Path traversal / absolute path in profile_path and xcent_path.
        for (prof, xcent) in [
            ("../escape.mobileprovision", "acme.xcent"),
            ("/etc/acme.mobileprovision", "acme.xcent"),
            ("acme.mobileprovision", "../escape.xcent"),
            ("acme.mobileprovision", "acme.plist"),
        ] {
            assert_rejected(
                "bad profile/xcent path",
                &format!(
                    r#"{header}
[[apps]]
id = "acme-ios"
allowed_devices = ["primary-phone"]
allowed_repositories = ["acme/mobile-app"]
bundle_name = "Acme.app"
bundle_id = "com.example.acme.ios"
executable_name = "Acme"
baseline_build_number = 1
profile_path = {prof:?}
xcent_path = {xcent:?}
"#
                ),
            );
        }

        // 6. Invalid required_app_groups and required_keychain_access_groups (including wildcards).
        for bad_group in ["com.example.no.group.prefix", "group.*", "group."] {
            assert_rejected(
                "bad app group",
                &format!(
                    r#"{header}
[[apps]]
id = "acme-ios"
allowed_devices = ["primary-phone"]
allowed_repositories = ["acme/mobile-app"]
bundle_name = "Acme.app"
bundle_id = "com.example.acme.ios"
executable_name = "Acme"
baseline_build_number = 1
profile_path = "acme.mobileprovision"
xcent_path = "acme.xcent"
required_app_groups = [{bad_group:?}]
"#
                ),
            );
        }
        for bad_kag in [
            "*",
            "TEAM123456.*",
            "OTHER99999.com.example.acme",
            "$(AppIdentifierPrefix)*",
        ] {
            assert_rejected(
                "bad keychain group",
                &format!(
                    r#"{header}
[[apps]]
id = "acme-ios"
allowed_devices = ["primary-phone"]
allowed_repositories = ["acme/mobile-app"]
bundle_name = "Acme.app"
bundle_id = "com.example.acme.ios"
executable_name = "Acme"
baseline_build_number = 1
profile_path = "acme.mobileprovision"
xcent_path = "acme.xcent"
required_keychain_access_groups = [{bad_kag:?}]
"#
                ),
            );
        }

        // 7. baseline_build_number = 0 rejected.
        assert_rejected(
            "zero baseline",
            &format!(
                r#"{header}
[[apps]]
id = "acme-ios"
allowed_devices = ["primary-phone"]
allowed_repositories = ["acme/mobile-app"]
bundle_name = "Acme.app"
bundle_id = "com.example.acme.ios"
executable_name = "Acme"
baseline_build_number = 0
profile_path = "acme.mobileprovision"
xcent_path = "acme.xcent"
"#
            ),
        );
    }

    #[test]
    fn ios_delivery_validates_opt_in_embedded_frameworks_and_associated_domains() {
        let dir = private_dir();
        let header = r#"
schema = 1
[identity]
team_id = "TEAM123456"
certificate_class = "Apple Development"
config_dir = "acme-ios-signing"
[devices.primary-phone]
name = "Acme Test Phone"
"#;

        // 1. Valid opt-in allowed_embedded_frameworks and required_associated_domains.
        let valid_toml = format!(
            r#"{header}
[[apps]]
id = "acme-ios"
allowed_devices = ["primary-phone"]
allowed_repositories = ["acme/mobile-app"]
bundle_name = "Acme.app"
bundle_id = "com.example.acme.ios"
executable_name = "Acme"
baseline_build_number = 10
profile_path = "acme.mobileprovision"
xcent_path = "acme.xcent"
allowed_embedded_frameworks = ["RuntimeEngine.framework", "Core_Kit-2.0.framework"]
required_associated_domains = [
    "applinks:app.example.com",
    "webcredentials:app.example.com",
    "applinks:*.example.com",
    "activitycontinuation:app.example.com",
    "appclips:clip.example.com",
]
"#
        );
        write_policy(dir.path(), IOS_DELIVERY_POLICY_FILE, &valid_toml, 0o600);
        let parsed = load_ios_delivery_with_security(dir.path(), false)
            .expect("valid frameworks + associated domains policy")
            .expect("present");
        let app = parsed.app("acme-ios").expect("acme-ios");
        assert_eq!(
            app.allowed_embedded_frameworks,
            ["RuntimeEngine.framework", "Core_Kit-2.0.framework"]
        );
        assert_eq!(
            app.required_associated_domains,
            [
                "applinks:app.example.com",
                "webcredentials:app.example.com",
                "applinks:*.example.com",
                "activitycontinuation:app.example.com",
                "appclips:clip.example.com",
            ]
        );

        let assert_rejected = |label: &str, extra_lines: &str| {
            let body = format!(
                r#"{header}
[[apps]]
id = "acme-ios"
allowed_devices = ["primary-phone"]
allowed_repositories = ["acme/mobile-app"]
bundle_name = "Acme.app"
bundle_id = "com.example.acme.ios"
executable_name = "Acme"
baseline_build_number = 10
profile_path = "acme.mobileprovision"
xcent_path = "acme.xcent"
{extra_lines}
"#
            );
            write_policy(dir.path(), IOS_DELIVERY_POLICY_FILE, &body, 0o600);
            assert!(
                load_ios_delivery_with_security(dir.path(), false).is_err(),
                "expected ios-delivery.toml ({label}) to be rejected"
            );
        };

        // 2. Invalid framework names.
        let overlong_fw = format!("{}.framework", "a".repeat(120));
        for bad_fw in [
            "",
            ".framework",
            "RuntimeEngine",
            "../RuntimeEngine.framework",
            "sub/RuntimeEngine.framework",
            "Runtime..Engine.framework",
            ".Hidden.framework",
            "Trailing..framework",
            "Bad Name.framework",
            "Bad$Name.framework",
            overlong_fw.as_str(),
        ] {
            assert_rejected(
                &format!("bad framework {bad_fw:?}"),
                &format!("allowed_embedded_frameworks = [{bad_fw:?}]"),
            );
        }

        // 3. Duplicate & case-colliding framework names.
        assert_rejected(
            "duplicate framework",
            r#"allowed_embedded_frameworks = ["RuntimeEngine.framework", "RuntimeEngine.framework"]"#,
        );
        assert_rejected(
            "case-colliding framework",
            r#"allowed_embedded_frameworks = ["RuntimeEngine.framework", "runtimeengine.framework"]"#,
        );

        // 4. Exceeding max embedded frameworks (33 > 32).
        let too_many_fws: Vec<String> = (0..33).map(|i| format!("\"Fw{i}.framework\"")).collect();
        assert_rejected(
            "too many frameworks",
            &format!(
                "allowed_embedded_frameworks = [{}]",
                too_many_fws.join(", ")
            ),
        );

        // 5. Invalid associated domain services and hosts.
        let overlong_domain = format!("applinks:{}.example.com", "a".repeat(250));
        for bad_dom in [
            "",
            "app.example.com",
            "https:app.example.com",
            "unknown:app.example.com",
            "applinks:",
            "applinks:*",
            "applinks:*.",
            "applinks:*.com",
            "applinks:localhost",
            "applinks:foo.*.example.com",
            "applinks:APP.example.com",
            "applinks:app.example.com/path",
            "applinks:user@app.example.com",
            "applinks:app.example.com:8443",
            "applinks:app.example.com?mode=developer",
            "applinks:-bad.example.com",
            "applinks:bad-.example.com",
            "applinks:app..example.com",
            "applinks:.example.com",
            "applinks:example.com.",
            "applinks:app.example.com ",
            overlong_domain.as_str(),
        ] {
            assert_rejected(
                &format!("bad associated domain {bad_dom:?}"),
                &format!("required_associated_domains = [{bad_dom:?}]"),
            );
        }

        // 6. Duplicate associated domains and exceeding max count (33 > 32).
        assert_rejected(
            "duplicate associated domain",
            r#"required_associated_domains = ["applinks:app.example.com", "applinks:app.example.com"]"#,
        );
        let too_many_doms: Vec<String> = (0..33)
            .map(|i| format!("\"applinks:app{i}.example.com\""))
            .collect();
        assert_rejected(
            "too many associated domains",
            &format!(
                "required_associated_domains = [{}]",
                too_many_doms.join(", ")
            ),
        );

        // 7. Unknown field names still rejected by deny_unknown_fields.
        assert_rejected(
            "unknown frameworks field",
            r#"allowed_frameworks = ["RuntimeEngine.framework"]"#,
        );
        assert_rejected(
            "unknown domains field",
            r#"associated_domains = ["applinks:app.example.com"]"#,
        );
    }

    #[test]
    fn app_install_team_anchor_policy_validates_and_advertises_capability() {
        let dir = private_dir();

        // 1. Legacy app-install.toml without team-anchor fields remains valid and does NOT
        //    advertise `macos.app_install.team_anchor`.
        write_policy(
            dir.path(),
            APP_INSTALL_POLICY_FILE,
            r#"
schema = 1
trusted_team_ids = ["TEAMID1234"]
"#,
            0o600,
        );
        let legacy = load_app_install_with_security(dir.path(), false)
            .expect("legacy policy")
            .expect("present");
        assert!(!legacy.allow_team_signed_apps);
        assert!(legacy.default_allowed_scopes.is_empty());
        assert!(legacy.allowed_bundle_id_prefixes.is_empty());
        let caps = discover_local_capabilities_with_security(dir.path(), false);
        assert!(
            caps.capabilities
                .contains(&MACOS_APP_INSTALL_CAPABILITY.to_owned())
        );
        assert!(
            !caps
                .capabilities
                .contains(&MACOS_APP_INSTALL_TEAM_ANCHOR_CAPABILITY.to_owned())
        );

        // 2. Valid opt-in Team-ID trust-anchor policy advertises both capabilities and enforces
        //    prefix boundaries (`"com.example."` does NOT match `"com.exampleevil.app"`).
        write_policy(
            dir.path(),
            APP_INSTALL_POLICY_FILE,
            r#"
schema = 1
trusted_team_ids = ["TEAMID1234"]
allow_team_signed_apps = true
default_allowed_scopes = ["applications", "user_applications"]
allowed_bundle_id_prefixes = ["com.example.", "dev.acme-corp."]
"#,
            0o600,
        );
        let enabled = load_app_install_with_security(dir.path(), false)
            .expect("team anchor policy")
            .expect("present");
        assert!(enabled.allow_team_signed_apps);
        assert_eq!(
            enabled.default_allowed_scopes,
            vec![
                MacAppInstallScope::Applications,
                MacAppInstallScope::UserApplications
            ]
        );
        assert!(enabled.allows_team_anchor_bundle_id("com.example.acme"));
        assert!(enabled.allows_team_anchor_bundle_id("dev.acme-corp.tool"));
        assert!(!enabled.allows_team_anchor_bundle_id("com.exampleevil.acme"));
        assert!(!enabled.allows_team_anchor_bundle_id("org.other.acme"));

        let caps = discover_local_capabilities_with_security(dir.path(), false);
        assert!(
            caps.capabilities
                .contains(&MACOS_APP_INSTALL_CAPABILITY.to_owned())
        );
        assert!(
            caps.capabilities
                .contains(&MACOS_APP_INSTALL_TEAM_ANCHOR_CAPABILITY.to_owned())
        );
    }

    #[test]
    fn app_install_team_anchor_policy_rejects_missing_scopes_and_malformed_prefixes_even_when_disabled()
     {
        let dir = private_dir();
        let assert_rejected = |label: &str, body: &str| {
            write_policy(dir.path(), APP_INSTALL_POLICY_FILE, body, 0o600);
            assert!(
                load_app_install_with_security(dir.path(), false).is_err(),
                "expected app-install.toml to fail for {label}"
            );
        };

        // allow_team_signed_apps = true requires non-empty default_allowed_scopes and trusted_team_ids.
        assert_rejected(
            "enabled without default_allowed_scopes",
            r#"
schema = 1
trusted_team_ids = ["TEAMID1234"]
allow_team_signed_apps = true
"#,
        );
        assert_rejected(
            "enabled without trusted_team_ids",
            r#"
schema = 1
trusted_team_ids = []
allow_team_signed_apps = true
default_allowed_scopes = ["applications"]
"#,
        );

        // Duplicate scopes rejected even when allow_team_signed_apps = false.
        assert_rejected(
            "duplicate default_allowed_scopes when disabled",
            r#"
schema = 1
trusted_team_ids = ["TEAMID1234"]
allow_team_signed_apps = false
default_allowed_scopes = ["applications", "applications"]
"#,
        );

        // Malformed allowed_bundle_id_prefixes rejected EVEN when allow_team_signed_apps = false.
        let overlong = format!("{}.", "a".repeat(255));
        for bad_prefix in [
            "",
            ".",
            "com.example",
            ".com.example.",
            "com..example.",
            "com.example_app.",
            "com.example*.",
            "-bad.example.",
            "com.-bad.",
            overlong.as_str(),
        ] {
            assert_rejected(
                &format!("bad prefix {bad_prefix:?} when disabled"),
                &format!(
                    r#"
schema = 1
trusted_team_ids = ["TEAMID1234"]
allow_team_signed_apps = false
allowed_bundle_id_prefixes = [{bad_prefix:?}]
"#
                ),
            );
        }

        // Duplicate prefixes rejected even when disabled.
        assert_rejected(
            "duplicate allowed_bundle_id_prefixes when disabled",
            r#"
schema = 1
trusted_team_ids = ["TEAMID1234"]
allow_team_signed_apps = false
allowed_bundle_id_prefixes = ["com.example.", "com.example."]
"#,
        );
    }

    /// An entry under an ID a built-in target had before restricted that target. It is refused, not ignored, and the node
    /// advertises nothing from its file; renamed, the same entry applies.
    #[test]
    fn an_entry_under_a_former_built_in_id_refuses_the_whole_file() {
        let app = |id: &str| {
            format!(
                r#"
schema = 1
trusted_team_ids = ["TEAM123456"]
[[apps]]
id = "{id}"
allowed_scopes = ["applications"]
[[apps.identities]]
app_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
"#
            )
        };
        let signing = |table: &str| {
            format!(
                r#"
schema = 1
[identity]
team_id = "TEAM123456"
certificate_class = "Developer ID Application"
{table}
"#
            )
        };
        let bundle = |id: &str| {
            signing(&format!(
                r#"
[[bundles]]
id = "{id}"
[[bundles.identities]]
bundle_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"
"#
            ))
        };
        let binary = |id: &str| {
            signing(&format!(
                r#"
[[binaries]]
id = "{id}"
binary_name = "acme-cli"
identifiers = ["com.example.acme.cli"]
"#
            ))
        };
        let load = |file: &str, content: &str| {
            let dir = tempfile::tempdir().unwrap();
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
            write_policy(dir.path(), file, content, 0o600);
            let caps = discover_local_capabilities_with_security(dir.path(), false);
            let error = if file == APP_INSTALL_POLICY_FILE {
                load_app_install_with_security(dir.path(), false).err()
            } else {
                load_apple_signing_with_security(dir.path(), false).err()
            };
            (error, caps.capabilities)
        };
        for (file, content, former) in [
            (
                APP_INSTALL_POLICY_FILE,
                &app as &dyn Fn(&str) -> String,
                FORMER_APP_IDS,
            ),
            (APPLE_SIGNING_POLICY_FILE, &bundle, FORMER_BUNDLE_IDS),
            (APPLE_SIGNING_POLICY_FILE, &binary, FORMER_BINARY_IDS),
        ] {
            for (id, present) in former {
                let (error, capabilities) = load(file, &content(id));
                let error = error.expect(id);
                assert!(
                    error.contains(&format!("rename the entry to {present:?}")),
                    "{error}"
                );
                assert!(capabilities.is_empty(), "{id}: {capabilities:?}");
                let (error, capabilities) = load(file, &content(present));
                assert_eq!(error, None, "{present}");
                assert!(!capabilities.is_empty(), "{present}");
            }
        }
    }
}
