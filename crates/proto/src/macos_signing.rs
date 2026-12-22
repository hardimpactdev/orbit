//! Shared protocol types, constants, and policy for the `macos.app_sign` action.
//!
//! Supports three closed release signing target families on `mini` over the shared JetStream
//! object channels:
//!
//! 1. **macOS `.app` bundles** ([`AppSignOrder`] -> [`AppSignReceipt`]): an unsigned `.app` ZIP
//!    naming a closed [`ApprovedBundle`], its exact [`ApprovedHelper`] set, input digest/size,
//!    release metadata, and out-bucket key.
//! 2. **Standalone arm64 executables** ([`BinarySignOrder`] -> [`BinarySignReceipt`]): a bounded
//!    single-file `tar.gz` naming a closed [`ApprovedBinary`] (Darwin Technician `orbit-agent`),
//!    its expected signing identifier, immutable source commit SHA, input digest/size, and
//!    out-bucket key (no invented `Info.plist`).
//! 3. **Standalone Chromium (CEF) runtime frameworks** ([`ChromiumSignOrder`] ->
//!    [`ChromiumSignReceipt`]): the pinned upstream CEF `macosarm64_minimal.tar.bz2` staged by
//!    the Hub, signed via the embedded trusted `conn/apps/gpui/scripts/mini_sign_chromium_runtime.py`
//!    (`python3 -I` via root-owned `/Library/Developer/CommandLineTools/usr/bin/python3` 3.9.6
//!    with `--cef-archive`, `--output-zip`, and optional `--receipt-json`), and returned as a
//!    single verified signed ZIP rooted at
//!    `conn-cef-156.0.26+g8ea0c73+chromium-156.0.8078.88-macosarm64/` containing only
//!    `Chromium Embedded Framework.framework/` and `notices/{LICENSE.txt,CREDITS.html,README.txt}`,
//!    independent of Conn/Orbit changes.
//!
//! All targets enforce team `9SVJ4SYB9B` Developer ID Application signing (hardened runtime +
//! secure timestamp, macOS Library Validation kept enabled everywhere), strict designated
//! requirements, fresh re-extraction, and original-vs-stripped thin arm64 Mach-O verification.

use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::object;

/// The sole Orbit node permitted to execute `macos.app_sign`.
pub const SIGNING_HOST: &str = "mini";

/// The sole Apple Developer TeamIdentifier permitted for signing and verification.
pub const TRUSTED_TEAM_ID: &str = "9SVJ4SYB9B";

/// Apple Developer ID Certification Authority intermediate OID.
pub const DEVELOPER_ID_CA_OID: &str = "1.2.840.113635.100.6.2.6";

/// Apple Developer ID Application leaf certificate OID.
pub const DEVELOPER_ID_APPLICATION_OID: &str = "1.2.840.113635.100.6.1.13";

/// The sole approved source repository for Orbit's own signed release artifacts and official CEF
/// distribution.
pub const APPROVED_SIGNING_REPOSITORY: &str = "hardimpactdev/orbit";

/// Approved external source repository for Annotator (`Annotator.app`) signed release artifacts.
pub const ANNOTATOR_SIGNING_REPOSITORY: &str = "hardimpactdev/annotator";

/// Approved external source repository for Operator (`Operator.app`) signed release artifacts.
pub const OPERATOR_SIGNING_REPOSITORY: &str = "hardimpactdev/operator";

/// Approved external source repository for Vault (`Vault.app`) signed release artifacts.
pub const VAULT_SIGNING_REPOSITORY: &str = "hardimpactdev/vault";

/// Hardened-runtime JIT entitlement permitted in the closed signing policy — restricted
/// exclusively to [`ApprovedHelper::ConnCefRenderer`] and [`ApprovedHelper::ConnCefHostRenderer`]
/// for arm64 V8 `MAP_JIT`. macOS Library Validation is never disabled.
pub const ALLOW_JIT_ENTITLEMENT: &str = "com.apple.security.cs.allow-jit";

/// Hardened-runtime microphone entitlement permitted in the closed signing policy — restricted
/// exclusively to [`ApprovedBundle::Operator`] and [`ApprovedHelper::OperatorNative`] for local
/// voice recording/dictation. macOS Library Validation is never disabled.
pub const AUDIO_INPUT_ENTITLEMENT: &str = "com.apple.security.device.audio-input";

/// Static closed-policy entitlement value kinds permitted for Apple Developer ID signing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntitlementValue {
    /// Boolean `<true/>` or `<false/>` entitlement value.
    Bool(bool),
    /// String `<string>...</string>` entitlement value.
    String(&'static str),
    /// String array `<array><string>...</string></array>` entitlement value.
    StringArray(&'static [&'static str]),
}

/// One static closed-policy entitlement `(key, value)` entry for a signing target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntitlementEntry {
    /// Exact Apple entitlement key.
    pub key: &'static str,
    /// Exact static entitlement value.
    pub value: EntitlementValue,
}

/// Relative directory under `primary_user`'s home on `mini` holding pre-staged `Mac Team Direct`
/// `.provisionprofile` files for [`ApprovedBundle::Vault`].
pub const VAULT_PROVISIONING_PROFILE_DIR_REL: &str = ".config/vault-macos-signing";

/// Bundle-relative path of Vault's embedded native SSH bridge dynamic library.
pub const VAULT_SSH_BRIDGE_DYLIB_PATH: &str = "Contents/Frameworks/libvault_ssh_bridge.dylib";

/// Bundle-relative path of Vault's standalone Chrome Native Messaging helper executable.
pub const VAULT_CHROME_BRIDGE_PATH: &str = "Contents/Helpers/VaultChromeBridge";

/// Bundle-relative path of Vault's macOS AutoFill credential provider `.appex` bundle.
pub const VAULT_MAC_AUTOFILL_BUNDLE_PATH: &str = "Contents/PlugIns/VaultMacAutoFill.appex";

/// Bundle-relative path of Vault's macOS Safari web extension `.appex` bundle.
pub const VAULT_SAFARI_MAC_BUNDLE_PATH: &str = "Contents/PlugIns/VaultSafariMac.appex";

/// Bundle-relative path of Vault's SMAppService connected-apps LaunchAgent plist.
pub const VAULT_CONNECTED_APPS_LAUNCH_AGENT_PATH: &str =
    "Contents/Library/LaunchAgents/group.com.nckrtl.vault.connected-apps.plist";

/// Exact `Label` and `MachServices` key enforced on [`VAULT_CONNECTED_APPS_LAUNCH_AGENT_PATH`].
pub const VAULT_CONNECTED_APPS_LABEL: &str = "group.com.nckrtl.vault.connected-apps";

/// Exact `VaultAppGroup` and `com.apple.security.application-groups` value for Vault.
pub const VAULT_APP_GROUP: &str = "group.com.nckrtl.vault";

/// Exact shared keychain access group for Vault macOS app and AutoFill extension.
pub const VAULT_SHARED_KEYCHAIN_GROUP: &str = "9SVJ4SYB9B.com.nckrtl.vault.shared";

/// Exact legacy macOS keychain access group for Vault outer app.
pub const VAULT_LEGACY_KEYCHAIN_GROUP: &str = "9SVJ4SYB9B.com.nckrtl.vault.mac";

/// Exact `NSExtension.NSExtensionPointIdentifier` required on [`ApprovedHelper::VaultMacAutoFill`].
pub const VAULT_AUTOFILL_EXTENSION_POINT: &str =
    "com.apple.authentication-services-credential-provider-ui";

/// Exact `NSExtension.NSExtensionPointIdentifier` required on [`ApprovedHelper::VaultSafariMac`].
pub const VAULT_SAFARI_EXTENSION_POINT: &str = "com.apple.Safari.web-extension";

/// Exact JavaScript filenames permitted exclusively under
/// `Contents/PlugIns/VaultSafariMac.appex/Contents/Resources/` for [`ApprovedBundle::Vault`].
pub const VAULT_SAFARI_ALLOWED_JS_FILES: &[&str] = &[
    "background.js",
    "content.js",
    "inline.js",
    "picker.js",
    "setup.js",
];

/// Exact `Info.plist` `Vault*` keys allowlisted on outer `Vault.app/Contents/Info.plist`.
pub const VAULT_ALLOWED_INFO_PLIST_KEYS: &[&str] = &[
    "VaultCommit",
    "VaultAppGroup",
    "VaultKeychainGroup",
    "VaultLegacyKeychainGroup",
    "VaultSharedStorage",
    "VaultLegacyCacheMigration",
];

/// Closed static specification for one pre-staged macOS provisioning profile embedded on `mini`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProvisioningProfileSpec {
    /// Filename under `<primary_user.home>/.config/vault-macos-signing/`.
    pub staged_filename: &'static str,
    /// Bundle-relative path where the verified profile is embedded before signing.
    pub bundle_rel_path: &'static str,
    /// Exact pinned `UUID` inside the decoded CMS profile plist.
    pub expected_uuid: &'static str,
    /// Exact `Entitlements["com.apple.application-identifier"]` value inside the profile plist.
    pub expected_app_id: &'static str,
    /// Exact closed entitlements of the target covered by this profile.
    pub required_entitlements: &'static [EntitlementEntry],
}

/// Exact static entitlements for [`ApprovedHelper::VaultChromeBridge`].
pub const VAULT_CHROME_BRIDGE_ENTITLEMENTS: &[EntitlementEntry] = &[EntitlementEntry {
    key: "com.apple.application-identifier",
    value: EntitlementValue::String("9SVJ4SYB9B.com.nckrtl.vault.chrome-bridge"),
}];

/// Exact static entitlements for [`ApprovedHelper::VaultMacAutoFill`].
pub const VAULT_AUTOFILL_ENTITLEMENTS: &[EntitlementEntry] = &[
    EntitlementEntry {
        key: "com.apple.application-identifier",
        value: EntitlementValue::String("9SVJ4SYB9B.com.nckrtl.vault.mac.autofill"),
    },
    EntitlementEntry {
        key: "com.apple.developer.authentication-services.autofill-credential-provider",
        value: EntitlementValue::Bool(true),
    },
    EntitlementEntry {
        key: "com.apple.developer.team-identifier",
        value: EntitlementValue::String(TRUSTED_TEAM_ID),
    },
    EntitlementEntry {
        key: "com.apple.security.app-sandbox",
        value: EntitlementValue::Bool(true),
    },
    EntitlementEntry {
        key: "com.apple.security.application-groups",
        value: EntitlementValue::StringArray(&[VAULT_APP_GROUP]),
    },
    EntitlementEntry {
        key: "com.apple.security.network.client",
        value: EntitlementValue::Bool(true),
    },
    EntitlementEntry {
        key: "keychain-access-groups",
        value: EntitlementValue::StringArray(&[VAULT_SHARED_KEYCHAIN_GROUP]),
    },
];

/// Exact static entitlements for [`ApprovedHelper::VaultSafariMac`].
pub const VAULT_SAFARI_ENTITLEMENTS: &[EntitlementEntry] = &[
    EntitlementEntry {
        key: "com.apple.application-identifier",
        value: EntitlementValue::String("9SVJ4SYB9B.com.nckrtl.vault.mac.safari"),
    },
    EntitlementEntry {
        key: "com.apple.developer.team-identifier",
        value: EntitlementValue::String(TRUSTED_TEAM_ID),
    },
    EntitlementEntry {
        key: "com.apple.security.app-sandbox",
        value: EntitlementValue::Bool(true),
    },
    EntitlementEntry {
        key: "com.apple.security.application-groups",
        value: EntitlementValue::StringArray(&[VAULT_APP_GROUP]),
    },
    EntitlementEntry {
        key: "com.apple.security.network.client",
        value: EntitlementValue::Bool(true),
    },
];

/// Exact static entitlements for outer [`ApprovedBundle::Vault`] (`Vault.app`).
pub const VAULT_BUNDLE_ENTITLEMENTS: &[EntitlementEntry] = &[
    EntitlementEntry {
        key: "com.apple.application-identifier",
        value: EntitlementValue::String("9SVJ4SYB9B.com.nckrtl.vault.mac"),
    },
    EntitlementEntry {
        key: "com.apple.developer.authentication-services.autofill-credential-provider",
        value: EntitlementValue::Bool(true),
    },
    EntitlementEntry {
        key: "com.apple.developer.team-identifier",
        value: EntitlementValue::String(TRUSTED_TEAM_ID),
    },
    EntitlementEntry {
        key: "com.apple.security.app-sandbox",
        value: EntitlementValue::Bool(true),
    },
    EntitlementEntry {
        key: "com.apple.security.application-groups",
        value: EntitlementValue::StringArray(&[VAULT_APP_GROUP]),
    },
    EntitlementEntry {
        key: "com.apple.security.files.user-selected.read-only",
        value: EntitlementValue::Bool(true),
    },
    EntitlementEntry {
        key: "com.apple.security.network.client",
        value: EntitlementValue::Bool(true),
    },
    EntitlementEntry {
        key: "keychain-access-groups",
        value: EntitlementValue::StringArray(&[
            VAULT_LEGACY_KEYCHAIN_GROUP,
            VAULT_SHARED_KEYCHAIN_GROUP,
        ]),
    },
];

/// Exact 3 pre-staged `Mac Team Direct` provisioning profiles embedded into `Vault.app` on `mini`.
pub const VAULT_PROVISIONING_PROFILES: &[ProvisioningProfileSpec] = &[
    ProvisioningProfileSpec {
        staged_filename: "vault-mac.provisionprofile",
        bundle_rel_path: "Contents/embedded.provisionprofile",
        expected_uuid: "016f37d9-ff26-4f2c-9df0-69b1a68e6e8f",
        expected_app_id: "9SVJ4SYB9B.com.nckrtl.vault.mac",
        required_entitlements: VAULT_BUNDLE_ENTITLEMENTS,
    },
    ProvisioningProfileSpec {
        staged_filename: "vault-mac-autofill.provisionprofile",
        bundle_rel_path: "Contents/PlugIns/VaultMacAutoFill.appex/Contents/embedded.provisionprofile",
        expected_uuid: "dae361a6-8411-405e-8350-63d044fe17b3",
        expected_app_id: "9SVJ4SYB9B.com.nckrtl.vault.mac.autofill",
        required_entitlements: VAULT_AUTOFILL_ENTITLEMENTS,
    },
    ProvisioningProfileSpec {
        staged_filename: "vault-mac-safari.provisionprofile",
        bundle_rel_path: "Contents/PlugIns/VaultSafariMac.appex/Contents/embedded.provisionprofile",
        expected_uuid: "0df9d170-e2e4-44d2-9a67-7b40fc88b2c8",
        expected_app_id: "9SVJ4SYB9B.com.nckrtl.vault.mac.safari",
        required_entitlements: VAULT_SAFARI_ENTITLEMENTS,
    },
];

const ALLOW_JIT_ENTITLEMENT_ENTRIES: &[EntitlementEntry] = &[EntitlementEntry {
    key: ALLOW_JIT_ENTITLEMENT,
    value: EntitlementValue::Bool(true),
}];

const AUDIO_INPUT_ENTITLEMENT_ENTRIES: &[EntitlementEntry] = &[EntitlementEntry {
    key: AUDIO_INPUT_ENTITLEMENT,
    value: EntitlementValue::Bool(true),
}];

const VAULT_CHROME_BRIDGE_ENTITLEMENT_KEYS: &[&str] = &["com.apple.application-identifier"];

const VAULT_AUTOFILL_ENTITLEMENT_KEYS: &[&str] = &[
    "com.apple.application-identifier",
    "com.apple.developer.authentication-services.autofill-credential-provider",
    "com.apple.developer.team-identifier",
    "com.apple.security.app-sandbox",
    "com.apple.security.application-groups",
    "com.apple.security.network.client",
    "keychain-access-groups",
];

const VAULT_SAFARI_ENTITLEMENT_KEYS: &[&str] = &[
    "com.apple.application-identifier",
    "com.apple.developer.team-identifier",
    "com.apple.security.app-sandbox",
    "com.apple.security.application-groups",
    "com.apple.security.network.client",
];

const VAULT_BUNDLE_ENTITLEMENT_KEYS: &[&str] = &[
    "com.apple.application-identifier",
    "com.apple.developer.authentication-services.autofill-credential-provider",
    "com.apple.developer.team-identifier",
    "com.apple.security.app-sandbox",
    "com.apple.security.application-groups",
    "com.apple.security.files.user-selected.read-only",
    "com.apple.security.network.client",
    "keychain-access-groups",
];

/// Maximum compressed ZIP size accepted for input or produced for output (512 MiB).
pub const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum total uncompressed size allowed across all members of an input or output ZIP (1 GiB).
pub const MAX_EXTRACTED_BYTES: u64 = 1024 * 1024 * 1024;

/// Maximum number of entries allowed in an input or output ZIP.
pub const MAX_ARCHIVE_ENTRIES: usize = 32_768;

/// Exact filename of the standalone Darwin Technician binary inside its `tar.gz` archive.
pub const ORBIT_AGENT_BINARY_NAME: &str = "orbit-agent";

/// Primary launchd and code-signing identifier for the Darwin Technician.
pub const ORBIT_AGENT_IDENTIFIER: &str = "dev.hardimpact.orbit-agent";

/// Also accepted for both the standalone Technician and the Orbit Agent bundle.
const HARMONIZED_AGENT_IDENTIFIER: &str = "dev.hardimpact.orbit.agent";

/// Maximum compressed `tar.gz` size accepted for input or produced for output (256 MiB).
pub const MAX_BINARY_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum uncompressed standalone executable size allowed inside a `tar.gz` archive (256 MiB).
pub const MAX_BINARY_EXTRACTED_BYTES: u64 = 256 * 1024 * 1024;

/// Exact JSON field names permitted on [`BinarySignReceipt`].
pub const BINARY_RECEIPT_FIELDS: &[&str] = &[
    "binary",
    "binary_name",
    "identifier",
    "team_id",
    "source_commit",
    "binary_sha256",
    "binary_bytes",
    "sha256",
    "bytes",
    "output",
];

/// Pinned upstream CEF build version matching `conn-web::CEF_VERSION` and `cef = "=156.4.0"`.
pub const CEF_VERSION: &str = "156.0.26+g8ea0c73+chromium-156.0.8078.88";

/// Pinned upstream CEF platform identifier for Apple Silicon macOS.
pub const CEF_PLATFORM: &str = "macosarm64";

/// Exact pinned upstream minimal CEF tarball filename.
pub const CEF_UPSTREAM_ARCHIVE_FILE: &str =
    "cef_binary_156.0.26+g8ea0c73+chromium-156.0.8078.88_macosarm64_minimal.tar.bz2";

/// Official Spotify CEF CDN URL for [`CEF_UPSTREAM_ARCHIVE_FILE`] (`+` percent-encoded as `%2B`).
pub const CEF_UPSTREAM_URL: &str = "https://cef-builds.spotifycdn.com/cef_binary_156.0.26%2Bg8ea0c73%2Bchromium-156.0.8078.88_macosarm64_minimal.tar.bz2";

/// Exact pinned SHA-1 digest of [`CEF_UPSTREAM_ARCHIVE_FILE`] (lowercase hex).
pub const CEF_UPSTREAM_SHA1: &str = "ca4fafe7a9c52d9f28200bb8713971a9662b891c";

/// Exact pinned SHA-256 digest of [`CEF_UPSTREAM_ARCHIVE_FILE`] (lowercase hex).
pub const CEF_UPSTREAM_SHA256: &str =
    "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6";

/// Exact pinned byte size of [`CEF_UPSTREAM_ARCHIVE_FILE`].
pub const CEF_UPSTREAM_BYTES: u64 = 134_979_837;

/// Official GitHub Release tag under `hardimpactdev/orbit` publishing the signed CEF runtime ZIP
/// for [`CEF_VERSION`] (independent of Conn/Orbit commits).
pub const CEF_RELEASE_TAG: &str = "cef-156.0.26-g8ea0c73";

/// Official GitHub Release asset filename for the signed CEF runtime ZIP for [`CEF_VERSION`] and
/// [`CEF_PLATFORM`].
pub const CEF_ASSET_NAME: &str = "conn-cef-macos-arm64.zip";

/// Static official GitHub Release download URL derived from [`APPROVED_SIGNING_REPOSITORY`],
/// [`CEF_RELEASE_TAG`], and [`CEF_ASSET_NAME`].
pub const CEF_SIGNED_RELEASE_URL: &str = "https://github.com/hardimpactdev/orbit/releases/download/cef-156.0.26-g8ea0c73/conn-cef-macos-arm64.zip";

/// Exact top-level directory root inside the signed CEF runtime ZIP.
///
/// Contains strictly `Chromium Embedded Framework.framework/` and
/// `notices/{LICENSE.txt,CREDITS.html,README.txt}` — no `Conn Web.bundle`, no helper executables,
/// and no product release metadata.
pub const CEF_PACKAGE_ROOT_NAME: &str =
    "conn-cef-156.0.26+g8ea0c73+chromium-156.0.8078.88-macosarm64";

/// Exact framework directory name inside [`CEF_PACKAGE_ROOT_NAME`].
pub const CEF_FRAMEWORK_NAME: &str = "Chromium Embedded Framework.framework";

/// Exact upstream redistribution notice files packaged alongside [`CEF_FRAMEWORK_NAME`] inside
/// [`CEF_PACKAGE_ROOT_NAME`].
pub const CEF_REDISTRIBUTION_NOTICES: &[&str] = &[
    "notices/LICENSE.txt",
    "notices/CREDITS.html",
    "notices/README.txt",
];

/// Exact `CFBundleIdentifier` and outer CodeDirectory identifier for [`CEF_FRAMEWORK_NAME`].
pub const CEF_FRAMEWORK_IDENTIFIER: &str = "org.cef.framework";

/// Exact signed native Mach-O CodeDirectory identifiers inside [`CEF_FRAMEWORK_NAME`] in
/// deterministic inside-out signing order (all signed with zero entitlements and library
/// validation enabled).
pub const CEF_FRAMEWORK_NATIVE_IDENTIFIERS: &[&str] = &[
    "org.cef.framework.libcef_sandbox",
    "org.cef.framework.libvk_swiftshader",
    "org.cef.framework.libvulkan",
    "org.cef.framework",
];

/// Maximum compressed `.tar.bz2` size accepted for pinned CEF upstream input (256 MiB).
pub const MAX_CEF_UPSTREAM_BYTES: u64 = 256 * 1024 * 1024;

/// Minimum compressed signed CEF runtime ZIP size enforced by the Mini signing script (140 MB).
pub const MIN_CEF_SIGNED_ZIP_BYTES: u64 = 140_000_000;

/// Maximum compressed signed CEF runtime ZIP size accepted for output (256 MiB).
pub const MAX_CEF_SIGNED_ZIP_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum total uncompressed size allowed for the extracted CEF runtime tree (512 MiB).
pub const MAX_CEF_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum number of archive entries allowed in the signed CEF runtime ZIP.
pub const MAX_CEF_ARCHIVE_ENTRIES: usize = 2_048;

/// Repository path of the trusted embedded Mini signing script executed under `python3 -I`.
pub const CEF_SIGN_SCRIPT_REL_PATH: &str = "conn/apps/gpui/scripts/mini_sign_chromium_runtime.py";

/// Root-owned Apple Command Line Tools Python 3 interpreter required on `mini` (`python3 -I`).
pub const CEF_PYTHON_EXECUTABLE: &str = "/Library/Developer/CommandLineTools/usr/bin/python3";

/// Exact expected version string of [`CEF_PYTHON_EXECUTABLE`] on `mini`.
pub const CEF_PYTHON_EXPECTED_VERSION: &str = "3.9.6";

/// Exact JSON field names permitted on [`ChromiumSignReceipt`].
pub const CHROMIUM_RECEIPT_FIELDS: &[&str] = &[
    "chromium",
    "cef_version",
    "platform",
    "package_root_name",
    "framework_name",
    "identifier",
    "team_id",
    "signed_identifiers",
    "upstream_sha256",
    "sha256",
    "bytes",
    "output",
];

/// `Contents/Info.plist` string key on signed Commander release builds pinning [`CEF_VERSION`].
pub const ORBIT_CEF_VERSION_PLIST_KEY: &str = "OrbitCefVersion";

/// `Contents/Info.plist` string key on signed Commander release builds pinning the SHA-256 hex
/// digest of the official signed CEF runtime ZIP.
pub const ORBIT_CEF_ARCHIVE_SHA256_PLIST_KEY: &str = "OrbitCefArchiveSha256";

/// `Contents/Info.plist` integer key on signed Commander release builds pinning the exact byte
/// count of the official signed CEF runtime ZIP.
pub const ORBIT_CEF_ARCHIVE_BYTES_PLIST_KEY: &str = "OrbitCefArchiveBytes";

/// Maximum time allowed to download the input archive or upload the signed archive via NATS
/// object channels.
pub const TRANSFER_TIMEOUT: Duration = Duration::from_secs(180);

/// Maximum end-to-end budget for one `macos.app_sign` order.
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(600);

/// Stable machine-readable error codes returned by `macos.app_sign`.
pub mod error_code {
    /// Order JSON or static policy validation failed before touching host tools or object storage.
    pub const VALIDATION_FAILED: &str = "validation.failed";
    /// Action arrived on a node other than [`super::SIGNING_HOST`] or non-macOS host.
    pub const HOST_REFUSED: &str = "macos_signing.host_refused";
    /// Configured `primary_user` is missing, root, or not the active logged-in GUI console user.
    pub const SESSION_UNAVAILABLE: &str = "macos_signing.session_unavailable";
    /// No unambiguous valid Developer ID Application identity for team `9SVJ4SYB9B` is available.
    pub const IDENTITY_UNAVAILABLE: &str = "macos_signing.identity_unavailable";
    /// Input archive could not be read from the node's in-bucket.
    pub const INPUT_UNAVAILABLE: &str = "macos_signing.input_unavailable";
    /// Downloaded input archive size or SHA-256 did not match the Hub-approved order.
    pub const INPUT_MISMATCH: &str = "macos_signing.input_mismatch";
    /// Archive structure, entry paths, entry types, modes, or bounds violated containment rules.
    pub const ARCHIVE_INVALID: &str = "macos_signing.archive_invalid";
    /// Bundle metadata, executables, helpers, or entitlements violated approved app policy.
    pub const POLICY_VIOLATION: &str = "macos_signing.policy_violation";
    /// `codesign` or packaging via `ditto` failed.
    pub const SIGN_FAILED: &str = "macos_signing.sign_failed";
    /// Re-extraction or strict signature/requirement/entitlement/diff verification failed.
    pub const VERIFY_FAILED: &str = "macos_signing.verify_failed";
    /// Uploading the verified signed archive to the node's out-bucket failed.
    pub const OUTPUT_FAILED: &str = "macos_signing.output_failed";
}

/// A validated lowercase 64-character hexadecimal SHA-256 digest.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct Sha256Hex(String);

impl Sha256Hex {
    /// Parses a 64-character ASCII hex SHA-256 digest and normalizes it to lowercase.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        (text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| Self(text.to_ascii_lowercase()))
    }

    /// Returns the normalized lowercase hex digest string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Sha256Hex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Sha256Hex {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text)
            .ok_or_else(|| de::Error::custom("expected a 64-character hex SHA-256 digest"))
    }
}

/// A validated JetStream object key (`8..=64` ASCII `[A-Za-z0-9_-]` characters, one subject token).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct ObjectKey(String);

impl ObjectKey {
    /// Parses a valid JetStream object key per [`object::is_out_name`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        object::is_out_name(text).then(|| Self(text.to_owned()))
    }

    /// Returns the validated object key string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ObjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ObjectKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text)
            .ok_or_else(|| de::Error::custom("expected an 8..=64 char [A-Za-z0-9_-] object key"))
    }
}

/// Exact JSON field names permitted on [`SignedCefRuntimeBinding`].
pub const SIGNED_CEF_RUNTIME_BINDING_FIELDS: &[&str] =
    &["cef_version", "platform", "archive_sha256", "archive_bytes"];

/// Exact JSON field names permitted on a Station [`AppSignReceipt`] (`signed_cef_runtime` omitted).
pub const APP_RECEIPT_FIELDS: &[&str] = &[
    "bundle",
    "bundle_id",
    "team_id",
    "signed_helpers",
    "sha256",
    "bytes",
    "output",
];

/// Exact JSON field names permitted on a Commander [`AppSignReceipt`] (`signed_cef_runtime` required).
pub const COMMANDER_APP_RECEIPT_FIELDS: &[&str] = &[
    "bundle",
    "bundle_id",
    "team_id",
    "signed_helpers",
    "signed_cef_runtime",
    "sha256",
    "bytes",
    "output",
];

/// `Contents/Info.plist` keys pinning official signed Chromium (CEF) runtime distribution on
/// signed Commander release builds (never used for dev builds).
///
/// The GitHub Release download URL is derived statically from compile-time [`CEF_VERSION`] and
/// architecture ([`CEF_PLATFORM`]) via [`cef_signed_release_url`], never from an untrusted plist
/// URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CefDistributionPlistKeys {
    /// String key naming the exact pinned CEF version (`OrbitCefVersion`).
    pub version: &'static str,
    /// String key naming the exact signed CEF runtime ZIP SHA-256 (`OrbitCefArchiveSha256`).
    pub archive_sha256: &'static str,
    /// Integer key naming the exact signed CEF runtime ZIP byte length (`OrbitCefArchiveBytes`).
    pub archive_bytes: &'static str,
}

/// Exact `Contents/Info.plist` CEF runtime pin keys required for official signed Commander builds.
pub const COMMANDER_CEF_PLIST_KEYS: CefDistributionPlistKeys = CefDistributionPlistKeys {
    version: ORBIT_CEF_VERSION_PLIST_KEY,
    archive_sha256: ORBIT_CEF_ARCHIVE_SHA256_PLIST_KEY,
    archive_bytes: ORBIT_CEF_ARCHIVE_BYTES_PLIST_KEY,
};

/// Hub-verified binding to the official signed standalone Chromium (CEF) runtime ZIP.
///
/// Carried exclusively on Commander ([`ApprovedBundle::ConnGpui`]) signing orders, receipts,
/// fingerprints, SQLite Operation records, and private retention bindings. Must be omitted on
/// every other target.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedCefRuntimeBinding {
    /// Exact pinned upstream CEF version (must match [`CEF_VERSION`]).
    pub cef_version: String,
    /// Exact pinned CEF platform (must match [`CEF_PLATFORM`]).
    pub platform: String,
    /// Exact lowercase 64-hex SHA-256 of the verified signed CEF runtime ZIP.
    pub archive_sha256: Sha256Hex,
    /// Exact byte size of the verified signed CEF runtime ZIP
    /// ([`MIN_CEF_SIGNED_ZIP_BYTES`]..=[`MAX_CEF_SIGNED_ZIP_BYTES`]).
    pub archive_bytes: u64,
}

impl SignedCefRuntimeBinding {
    /// Constructs and validates a signed CEF runtime binding against the compiled-in CEF pin and
    /// signed ZIP size bounds.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic if the version, platform, digest, or byte length
    /// violates static signed CEF runtime policy.
    pub fn new(
        cef_version: impl Into<String>,
        platform: impl Into<String>,
        archive_sha256: Sha256Hex,
        archive_bytes: u64,
    ) -> Result<Self, String> {
        let binding = Self {
            cef_version: cef_version.into(),
            platform: platform.into(),
            archive_sha256,
            archive_bytes,
        };
        binding.validate()?;
        Ok(binding)
    }

    /// Constructs and validates a signed CEF runtime binding for the compiled-in [`CEF_VERSION`]
    /// and [`CEF_PLATFORM`].
    ///
    /// # Errors
    /// Returns a human-readable diagnostic if the digest or byte length violates static signed
    /// CEF runtime policy.
    pub fn for_pinned(archive_sha256: Sha256Hex, archive_bytes: u64) -> Result<Self, String> {
        Self::new(CEF_VERSION, CEF_PLATFORM, archive_sha256, archive_bytes)
    }

    /// Validates all static fail-closed invariants on this signed CEF runtime binding.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic if the version or platform disagrees with compiled-in
    /// constants, the static release URL is unavailable, the digest equals [`CEF_UPSTREAM_SHA256`]
    /// or a uniform placeholder, or `archive_bytes` falls outside
    /// [`MIN_CEF_SIGNED_ZIP_BYTES`]..=[`MAX_CEF_SIGNED_ZIP_BYTES`].
    pub fn validate(&self) -> Result<(), String> {
        if self.cef_version != CEF_VERSION {
            return Err(format!(
                "signed_cef_runtime.cef_version {:?} does not match pinned {CEF_VERSION:?}",
                self.cef_version
            ));
        }
        if self.platform != CEF_PLATFORM {
            return Err(format!(
                "signed_cef_runtime.platform {:?} does not match pinned {CEF_PLATFORM:?}",
                self.platform
            ));
        }
        if self.signed_release_url().is_none() {
            return Err(
                "signed_cef_runtime version/platform has no static official GitHub release URL"
                    .into(),
            );
        }
        let digest = self.archive_sha256.as_str();
        if digest == CEF_UPSTREAM_SHA256 {
            return Err(
                "signed_cef_runtime.archive_sha256 must be the signed ZIP digest, not the unsigned upstream CEF tarball digest"
                    .into(),
            );
        }
        if digest
            .as_bytes()
            .first()
            .is_some_and(|first| digest.as_bytes().iter().all(|b| b == first))
        {
            return Err(
                "signed_cef_runtime.archive_sha256 must not be a uniform placeholder digest".into(),
            );
        }
        if !(MIN_CEF_SIGNED_ZIP_BYTES..=MAX_CEF_SIGNED_ZIP_BYTES).contains(&self.archive_bytes) {
            return Err(format!(
                "signed_cef_runtime.archive_bytes {} must be within {MIN_CEF_SIGNED_ZIP_BYTES}..={MAX_CEF_SIGNED_ZIP_BYTES}",
                self.archive_bytes
            ));
        }
        Ok(())
    }

    /// Returns the static official GitHub Release download URL for this binding's version and
    /// platform, if approved.
    #[must_use]
    pub fn signed_release_url(&self) -> Option<String> {
        cef_signed_release_url(
            APPROVED_SIGNING_REPOSITORY,
            &self.cef_version,
            &self.platform,
        )
    }
}

/// Legacy Commander `.app` directory name accepted only during the rename transition release.
///
/// See [`ApprovedBundle::transition_legacy_bundle_names`].
pub const LEGACY_CONN_GPUI_BUNDLE_NAME: &str = "Conn GPUI.app";

/// Bundle-relative path of Commander's sealed nested CEF host bundle.
pub const COMMANDER_CEF_HOST_BUNDLE_PATH: &str = "Contents/Helpers/Commander CEF Host.app";

/// Bundle-relative path of Annotator's sealed nested native helper app bundle.
pub const ANNOTATOR_NATIVE_BUNDLE_PATH: &str = "Contents/Helpers/AnnotatorNative.app";

/// Exact approved helper layout for Annotator (`Annotator.app`), listed in inside-out signing
/// order: flat Mach-O core helper under `Contents/Resources/annotator-core` and nested
/// `Contents/Helpers/AnnotatorNative.app` bundle (zero entitlements on both).
pub const ANNOTATOR_HELPERS: &[ApprovedHelper] = &[
    ApprovedHelper::AnnotatorCore,
    ApprovedHelper::AnnotatorNative,
];

/// Bundle-relative path of Operator's sealed nested native helper app bundle.
pub const OPERATOR_NATIVE_BUNDLE_PATH: &str = "Contents/Helpers/OperatorNative.app";

/// Bundle-relative path of Operator's sealed nested speech-to-text helper app bundle.
pub const OPERATOR_STT_BUNDLE_PATH: &str = "Contents/Helpers/OperatorSTT.app";

/// Exact approved helper layout for Operator (`Operator.app`), listed in inside-out signing
/// order: nested `Contents/Helpers/OperatorNative.app` (microphone entitlement) and nested
/// `Contents/Helpers/OperatorSTT.app` (zero entitlements).
pub const OPERATOR_HELPERS: &[ApprovedHelper] =
    &[ApprovedHelper::OperatorNative, ApprovedHelper::OperatorStt];

/// Exact approved helper/component layout for Vault (`Vault.app`), listed in strict inside-out
/// signing order before outer `Vault.app`:
/// 1. `Contents/Frameworks/libvault_ssh_bridge.dylib` (zero entitlements)
/// 2. `Contents/Helpers/VaultChromeBridge` (`com.apple.application-identifier`)
/// 3. `Contents/PlugIns/VaultMacAutoFill.appex` (sandbox + autofill + app group + shared keychain)
/// 4. `Contents/PlugIns/VaultSafariMac.appex` (sandbox + app group + network client)
pub const VAULT_HELPERS: &[ApprovedHelper] = &[
    ApprovedHelper::VaultSshBridge,
    ApprovedHelper::VaultChromeBridge,
    ApprovedHelper::VaultMacAutoFill,
    ApprovedHelper::VaultSafariMac,
];

/// Legacy (rollback-compatible) Commander helper layout: four flat helpers under
/// `Contents/MacOS/`, no nested CEF host bundle.
pub const COMMANDER_FLAT_CEF_HELPERS: &[ApprovedHelper] = &[
    ApprovedHelper::ConnBrowserPanel,
    ApprovedHelper::ConnDatabaseHelper,
    ApprovedHelper::ConnCefHelper,
    ApprovedHelper::ConnCefRenderer,
];

/// Legacy flat Commander helper layout plus the optional outer `Contents/MacOS/conn-panel-service`
/// daemon. Listed in inside-out signing order.
pub const COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS: &[ApprovedHelper] = &[
    ApprovedHelper::ConnBrowserPanel,
    ApprovedHelper::ConnDatabaseHelper,
    ApprovedHelper::ConnCefHelper,
    ApprovedHelper::ConnCefRenderer,
    ApprovedHelper::ConnPanelService,
];

/// Nested CEF host Commander helper layout: `conn-browser-panel` and `conn-database-helper` under
/// `Contents/MacOS/`, and the sealed [`COMMANDER_CEF_HOST_BUNDLE_PATH`] holding `conn-cef-host`,
/// `conn-cef-helper`, and `conn-cef-renderer`. Listed in inside-out signing order.
pub const COMMANDER_NESTED_CEF_HOST_HELPERS: &[ApprovedHelper] = &[
    ApprovedHelper::ConnBrowserPanel,
    ApprovedHelper::ConnDatabaseHelper,
    ApprovedHelper::ConnCefHostHelper,
    ApprovedHelper::ConnCefHostRenderer,
    ApprovedHelper::ConnCefHost,
];

/// Nested CEF host Commander helper layout plus the optional outer
/// `Contents/MacOS/conn-panel-service` daemon. Listed in inside-out signing order: the outer flat
/// helpers (including `conn-panel-service`) before the nested host's helpers and sealed bundle.
pub const COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS: &[ApprovedHelper] = &[
    ApprovedHelper::ConnBrowserPanel,
    ApprovedHelper::ConnDatabaseHelper,
    ApprovedHelper::ConnPanelService,
    ApprovedHelper::ConnCefHostHelper,
    ApprovedHelper::ConnCefHostRenderer,
    ApprovedHelper::ConnCefHost,
];

/// Closed set of approved macOS `.app` bundles in the `macos.app_sign` schema.
///
/// [`Self::Station`], [`Self::ConnGpui`], and [`Self::OrbitAgent`] are operable `.app` release
/// signing targets. [`Self::ConnGpui`] requires exactly one of its helper layouts
/// ([`COMMANDER_FLAT_CEF_HELPERS`], [`COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS`],
/// [`COMMANDER_NESTED_CEF_HOST_HELPERS`], or
/// [`COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS`]) and a Hub-verified
/// [`SignedCefRuntimeBinding`]. Standalone Chromium (CEF)
/// runtime signing is gated separately via [`ApprovedChromium`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovedBundle {
    /// Station (`Conn Server.app`, `com.nckrtl.conn-server`) — operable `.app` signing target.
    Station,
    /// Standalone Orbit Remote Control service.
    RemoteControl,
    /// Commander release bundle (`Commander.app`, `com.nckrtl.conn`) — operable `.app` signing
    /// target gated on a Hub-verified [`SignedCefRuntimeBinding`]. The variant keeps its historical
    /// `conn_gpui` wire name; see [`Self::transition_legacy_bundle_names`] for the legacy
    /// directory name Technicians still accept during the rename transition.
    ConnGpui,
    /// Orbit Agent Darwin Technician bundle (`Orbit Agent.app`, `dev.hardimpact.orbit-agent`) —
    /// operable `.app` signing target (zero helpers, zero entitlements).
    OrbitAgent,
    /// Orbit macOS menu-bar app (`Orbit.app`, `dev.hardimpact.orbit`, 0 helpers, 0 entitlements) —
    /// operable `.app` signing target.
    Orbit,
    /// Annotator macOS app (`Annotator.app`, `com.nckrtl.annotator`, 2 helpers:
    /// `Contents/Resources/annotator-core` + `Contents/Helpers/AnnotatorNative.app`,
    /// 0 entitlements) — operable `.app` signing target from `hardimpactdev/annotator`.
    Annotator,
    /// Operator macOS app (`Operator.app`, `com.nckrtl.operator`, 2 nested helpers:
    /// `Contents/Helpers/OperatorNative.app` + `Contents/Helpers/OperatorSTT.app`,
    /// `com.apple.security.device.audio-input` on outer + `OperatorNative.app`, 0 entitlements on
    /// `OperatorSTT.app`) — operable `.app` signing target from `hardimpactdev/operator`.
    Operator,
    /// Vault macOS app (`Vault.app`, `com.nckrtl.vault.mac`, 4 nested components:
    /// `libvault_ssh_bridge.dylib`, `VaultChromeBridge`, `VaultMacAutoFill.appex`,
    /// `VaultSafariMac.appex`, plus 3 pre-staged `Mac Team Direct` provisioning profiles) —
    /// operable `.app` signing target from `hardimpactdev/vault`.
    Vault,
}

/// Closed set of approved nested helpers (flat executables or nested `.app` bundles) that may be
/// signed inside an [`ApprovedBundle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovedHelper {
    /// Conn declarative browser panel helper (`Contents/MacOS/conn-browser-panel`, 0 entitlements).
    ConnBrowserPanel,
    /// Conn database helper (`Contents/MacOS/conn-database-helper`, 0 entitlements).
    ConnDatabaseHelper,
    /// Standalone `conn-web` CEF non-renderer helper (`Contents/MacOS/conn-cef-helper`, identical
    /// pre-sign bytes to [`Self::ConnCefRenderer`], 0 entitlements).
    ConnCefHelper,
    /// Standalone `conn-web` CEF renderer helper (`Contents/MacOS/conn-cef-renderer`, identical
    /// pre-sign bytes to [`Self::ConnCefHelper`], ONLY `com.apple.security.cs.allow-jit=true`).
    ConnCefRenderer,
    /// Optional Commander panel service daemon (`Contents/MacOS/conn-panel-service`,
    /// `com.nckrtl.conn.panel-service`, hardened runtime, 0 entitlements). Declared between the
    /// flat CEF renderer and the nested host helpers so the derived `Ord` matches the documented
    /// inside-out signing order of every Commander layout.
    ConnPanelService,
    /// CEF non-renderer helper inside the nested CEF host bundle
    /// (`Contents/Helpers/Commander CEF Host.app/Contents/MacOS/conn-cef-helper`, identical
    /// pre-sign bytes to [`Self::ConnCefHostRenderer`], 0 entitlements).
    ConnCefHostHelper,
    /// CEF renderer helper inside the nested CEF host bundle
    /// (`Contents/Helpers/Commander CEF Host.app/Contents/MacOS/conn-cef-renderer`, identical
    /// pre-sign bytes to [`Self::ConnCefHostHelper`], ONLY `com.apple.security.cs.allow-jit=true`).
    ConnCefHostRenderer,
    /// Sealed nested Commander CEF host bundle (`Contents/Helpers/Commander CEF Host.app`,
    /// main executable `conn-cef-host`, `com.nckrtl.conn.cef-host`, hardened runtime, 0
    /// entitlements). Signed after [`Self::ConnCefHostHelper`] and [`Self::ConnCefHostRenderer`].
    ConnCefHost,
    /// Factory Portal screen helper nested `.app` bundle
    /// (`Contents/Helpers/Factory Portal.app`, `com.nckrtl.conn-screen`, 0 entitlements).
    FactoryPortal,
    /// Screen helper sealed inside Orbit Remote Control.app.
    RemoteControlHelper,
    /// Annotator flat Rust core helper (`Contents/Resources/annotator-core`,
    /// `com.nckrtl.annotator.core`, 0 entitlements).
    AnnotatorCore,
    /// Annotator native Swift helper nested `.app` bundle
    /// (`Contents/Helpers/AnnotatorNative.app`, executable `annotator-native`,
    /// `com.nckrtl.annotator.native`, 0 entitlements).
    AnnotatorNative,
    /// Operator native Swift helper nested `.app` bundle
    /// (`Contents/Helpers/OperatorNative.app`, executable `operator-native`,
    /// `com.nckrtl.operator.native`, `com.apple.security.device.audio-input`).
    OperatorNative,
    /// Operator speech-to-text helper nested `.app` bundle
    /// (`Contents/Helpers/OperatorSTT.app`, executable `operator-stt`,
    /// `com.nckrtl.operator.whisper`, 0 entitlements).
    OperatorStt,
    /// Vault native SSH bridge dynamic library (`Contents/Frameworks/libvault_ssh_bridge.dylib`,
    /// `MH_DYLIB` arm64, `libvault_ssh_bridge`, 0 entitlements).
    VaultSshBridge,
    /// Vault Chrome Native Messaging standalone helper (`Contents/Helpers/VaultChromeBridge`,
    /// `MH_EXECUTE` arm64, `com.nckrtl.vault.chrome-bridge`, `com.apple.application-identifier`).
    VaultChromeBridge,
    /// Vault macOS AutoFill credential provider `.appex` bundle
    /// (`Contents/PlugIns/VaultMacAutoFill.appex`, executable `VaultMacAutoFill`,
    /// `com.nckrtl.vault.mac.autofill`).
    #[serde(rename = "vault_mac_autofill")]
    VaultMacAutoFill,
    /// Vault macOS Safari web extension `.appex` bundle
    /// (`Contents/PlugIns/VaultSafariMac.appex`, executable `VaultSafariMac`,
    /// `com.nckrtl.vault.mac.safari`).
    VaultSafariMac,
}

impl ApprovedHelper {
    /// Bundle-relative path of the helper executable inside the outer `.app` directory.
    #[must_use]
    pub const fn relative_path(self) -> &'static str {
        match self {
            Self::ConnBrowserPanel => "Contents/MacOS/conn-browser-panel",
            Self::ConnDatabaseHelper => "Contents/MacOS/conn-database-helper",
            Self::ConnCefHelper => "Contents/MacOS/conn-cef-helper",
            Self::ConnCefRenderer => "Contents/MacOS/conn-cef-renderer",
            Self::ConnPanelService => "Contents/MacOS/conn-panel-service",
            Self::ConnCefHostHelper => {
                "Contents/Helpers/Commander CEF Host.app/Contents/MacOS/conn-cef-helper"
            }
            Self::ConnCefHostRenderer => {
                "Contents/Helpers/Commander CEF Host.app/Contents/MacOS/conn-cef-renderer"
            }
            Self::ConnCefHost => {
                "Contents/Helpers/Commander CEF Host.app/Contents/MacOS/conn-cef-host"
            }
            Self::FactoryPortal => "Contents/Helpers/Factory Portal.app/Contents/MacOS/ConnScreen",
            Self::RemoteControlHelper => {
                "Contents/Helpers/Orbit Remote Control Helper.app/Contents/MacOS/orbit-remote-control-helper"
            }
            Self::AnnotatorCore => "Contents/Resources/annotator-core",
            Self::AnnotatorNative => {
                "Contents/Helpers/AnnotatorNative.app/Contents/MacOS/annotator-native"
            }
            Self::OperatorNative => {
                "Contents/Helpers/OperatorNative.app/Contents/MacOS/operator-native"
            }
            Self::OperatorStt => "Contents/Helpers/OperatorSTT.app/Contents/MacOS/operator-stt",
            Self::VaultSshBridge => VAULT_SSH_BRIDGE_DYLIB_PATH,
            Self::VaultChromeBridge => VAULT_CHROME_BRIDGE_PATH,
            Self::VaultMacAutoFill => {
                "Contents/PlugIns/VaultMacAutoFill.appex/Contents/MacOS/VaultMacAutoFill"
            }
            Self::VaultSafariMac => {
                "Contents/PlugIns/VaultSafariMac.appex/Contents/MacOS/VaultSafariMac"
            }
        }
    }

    /// Bundle-relative path of the nested `.app` or `.appex` directory when this helper is a
    /// nested bundle, or `None` for flat helper executables/dylibs.
    #[must_use]
    pub const fn nested_bundle_path(self) -> Option<&'static str> {
        match self {
            Self::ConnBrowserPanel
            | Self::ConnDatabaseHelper
            | Self::ConnCefHelper
            | Self::ConnCefRenderer
            | Self::ConnPanelService
            | Self::ConnCefHostHelper
            | Self::ConnCefHostRenderer
            | Self::AnnotatorCore
            | Self::VaultSshBridge
            | Self::VaultChromeBridge => None,
            Self::ConnCefHost => Some(COMMANDER_CEF_HOST_BUNDLE_PATH),
            Self::FactoryPortal => Some("Contents/Helpers/Factory Portal.app"),
            Self::RemoteControlHelper => Some("Contents/Helpers/Orbit Remote Control Helper.app"),
            Self::AnnotatorNative => Some(ANNOTATOR_NATIVE_BUNDLE_PATH),
            Self::OperatorNative => Some(OPERATOR_NATIVE_BUNDLE_PATH),
            Self::OperatorStt => Some(OPERATOR_STT_BUNDLE_PATH),
            Self::VaultMacAutoFill => Some(VAULT_MAC_AUTOFILL_BUNDLE_PATH),
            Self::VaultSafariMac => Some(VAULT_SAFARI_MAC_BUNDLE_PATH),
        }
    }

    /// Bundle-relative path of the nested `.app` directory that contains this flat helper
    /// executable, or `None` when the helper lives directly in the outer bundle or is itself a
    /// nested bundle.
    #[must_use]
    pub const fn containing_bundle_path(self) -> Option<&'static str> {
        match self {
            Self::ConnCefHostHelper | Self::ConnCefHostRenderer => {
                Some(COMMANDER_CEF_HOST_BUNDLE_PATH)
            }
            Self::ConnBrowserPanel
            | Self::ConnDatabaseHelper
            | Self::ConnCefHelper
            | Self::ConnCefRenderer
            | Self::ConnPanelService
            | Self::ConnCefHost
            | Self::FactoryPortal
            | Self::RemoteControlHelper
            | Self::AnnotatorCore
            | Self::AnnotatorNative
            | Self::OperatorNative
            | Self::OperatorStt
            | Self::VaultSshBridge
            | Self::VaultChromeBridge
            | Self::VaultMacAutoFill
            | Self::VaultSafariMac => None,
        }
    }

    /// Whether this helper is a Mach-O dynamic library (`MH_DYLIB`) rather than an executable
    /// (`MH_EXECUTE`). Restricted strictly to [`Self::VaultSshBridge`].
    #[must_use]
    pub const fn is_dylib(self) -> bool {
        matches!(self, Self::VaultSshBridge)
    }

    /// Whether this helper is a macOS `.appex` extension bundle (`CFBundlePackageType == "XPC!"`).
    #[must_use]
    pub const fn is_appex_bundle(self) -> bool {
        matches!(self, Self::VaultMacAutoFill | Self::VaultSafariMac)
    }

    /// Expected `NSExtension.NSExtensionPointIdentifier` for `.appex` extension bundles, or `None`
    /// for non-`.appex` helpers.
    #[must_use]
    pub const fn extension_point_identifier(self) -> Option<&'static str> {
        match self {
            Self::VaultMacAutoFill => Some(VAULT_AUTOFILL_EXTENSION_POINT),
            Self::VaultSafariMac => Some(VAULT_SAFARI_EXTENSION_POINT),
            Self::ConnBrowserPanel
            | Self::ConnDatabaseHelper
            | Self::ConnCefHelper
            | Self::ConnCefRenderer
            | Self::ConnPanelService
            | Self::ConnCefHostHelper
            | Self::ConnCefHostRenderer
            | Self::ConnCefHost
            | Self::FactoryPortal
            | Self::RemoteControlHelper
            | Self::AnnotatorCore
            | Self::AnnotatorNative
            | Self::OperatorNative
            | Self::OperatorStt
            | Self::VaultSshBridge
            | Self::VaultChromeBridge => None,
        }
    }

    /// Whether this nested helper bundle is a launchd-managed helper app whose
    /// `Contents/Info.plist` pins the release version and which ships its launchd plist at
    /// `Contents/Resources/<identifier>.plist`.
    #[must_use]
    pub const fn is_launchd_helper_bundle(self) -> bool {
        matches!(self, Self::FactoryPortal | Self::RemoteControlHelper)
    }

    /// Exact code-signing identifier embedded when signing this helper.
    #[must_use]
    pub const fn identifier(self) -> &'static str {
        match self {
            Self::ConnBrowserPanel => "com.nckrtl.conn.browser-panel",
            Self::ConnDatabaseHelper => "com.nckrtl.conn.database-helper",
            Self::ConnCefHelper | Self::ConnCefHostHelper => "com.nckrtl.conn.cef-helper",
            Self::ConnCefRenderer | Self::ConnCefHostRenderer => "com.nckrtl.conn.cef-renderer",
            Self::ConnPanelService => "com.nckrtl.conn.panel-service",
            Self::ConnCefHost => "com.nckrtl.conn.cef-host",
            Self::FactoryPortal => "com.nckrtl.conn-screen",
            Self::RemoteControlHelper => "dev.hardimpact.orbit.remote-control.helper",
            Self::AnnotatorCore => "com.nckrtl.annotator.core",
            Self::AnnotatorNative => "com.nckrtl.annotator.native",
            Self::OperatorNative => "com.nckrtl.operator.native",
            Self::OperatorStt => "com.nckrtl.operator.whisper",
            Self::VaultSshBridge => "libvault_ssh_bridge",
            Self::VaultChromeBridge => "com.nckrtl.vault.chrome-bridge",
            Self::VaultMacAutoFill => "com.nckrtl.vault.mac.autofill",
            Self::VaultSafariMac => "com.nckrtl.vault.mac.safari",
        }
    }

    /// Exact closed-policy entitlement keys permitted for this helper.
    ///
    /// Only explicitly declared targets receive entitlements; every other helper receives zero
    /// entitlements, and macOS Library Validation stays enabled everywhere.
    #[must_use]
    pub const fn allowed_entitlements(self) -> &'static [&'static str] {
        match self {
            Self::ConnBrowserPanel
            | Self::ConnDatabaseHelper
            | Self::ConnCefHelper
            | Self::ConnPanelService
            | Self::ConnCefHostHelper
            | Self::ConnCefHost
            | Self::FactoryPortal
            | Self::RemoteControlHelper
            | Self::AnnotatorCore
            | Self::AnnotatorNative
            | Self::OperatorStt
            | Self::VaultSshBridge => &[],
            Self::ConnCefRenderer | Self::ConnCefHostRenderer => &[ALLOW_JIT_ENTITLEMENT],
            Self::OperatorNative => &[AUDIO_INPUT_ENTITLEMENT],
            Self::VaultChromeBridge => VAULT_CHROME_BRIDGE_ENTITLEMENT_KEYS,
            Self::VaultMacAutoFill => VAULT_AUTOFILL_ENTITLEMENT_KEYS,
            Self::VaultSafariMac => VAULT_SAFARI_ENTITLEMENT_KEYS,
        }
    }

    /// Exact closed-policy static entitlement `(key, value)` entries for this helper.
    #[must_use]
    pub const fn entitlement_entries(self) -> &'static [EntitlementEntry] {
        match self {
            Self::ConnBrowserPanel
            | Self::ConnDatabaseHelper
            | Self::ConnCefHelper
            | Self::ConnPanelService
            | Self::ConnCefHostHelper
            | Self::ConnCefHost
            | Self::FactoryPortal
            | Self::RemoteControlHelper
            | Self::AnnotatorCore
            | Self::AnnotatorNative
            | Self::OperatorStt
            | Self::VaultSshBridge => &[],
            Self::ConnCefRenderer | Self::ConnCefHostRenderer => ALLOW_JIT_ENTITLEMENT_ENTRIES,
            Self::OperatorNative => AUDIO_INPUT_ENTITLEMENT_ENTRIES,
            Self::VaultChromeBridge => VAULT_CHROME_BRIDGE_ENTITLEMENTS,
            Self::VaultMacAutoFill => VAULT_AUTOFILL_ENTITLEMENTS,
            Self::VaultSafariMac => VAULT_SAFARI_ENTITLEMENTS,
        }
    }

    /// Strict Apple Developer ID designated requirement for this helper.
    #[must_use]
    pub fn designated_requirement(self) -> String {
        designated_requirement_for(self.identifier())
    }
}

/// LaunchAgent templates rendered by the Remote Control installer.
#[cfg(feature = "macos-signing-plist")]
#[derive(Debug, Clone, Copy)]
pub enum RemoteControlLaunchAgent {
    Service,
    Helper,
}

#[cfg(feature = "macos-signing-plist")]
impl RemoteControlLaunchAgent {
    /// Bound XML decoding independently of the executable archive size.
    pub const MAX_BYTES: u64 = 4096;

    /// Validate the template before launchd can resolve an alternate command. The installer
    /// replaces the service executable directly and only the app directory for the helper.
    /// Never return parser errors containing untrusted plist data.
    #[must_use]
    pub fn accepts(self, xml: &[u8]) -> bool {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Template {
            label: String,
            associated_bundle_identifiers: Vec<String>,
            program_arguments: Vec<String>,
            #[serde(alias = "BundleProgram")]
            program: Option<String>,
        }
        if xml.len() as u64 > Self::MAX_BYTES {
            return false;
        }
        let Ok(xml) = std::str::from_utf8(xml) else {
            return false;
        };
        let (id, placeholder, suffix, trailing): (_, _, _, &[&str]) = match self {
            Self::Service => (
                ApprovedBundle::RemoteControl.bundle_id(),
                "__EXECUTABLE_PATH__",
                "",
                &["serve"],
            ),
            Self::Helper => (
                ApprovedHelper::RemoteControlHelper.identifier(),
                "__APP_PATH__",
                "/Contents/MacOS/orbit-remote-control-helper",
                &[],
            ),
        };
        // The installer substitutes raw text before XML decoding. An entity-encoded
        // placeholder can decode correctly but never be replaced on installation.
        let matches = |source: &str, path: &str| {
            let Ok(template) = plist::from_reader_xml::<_, Template>(source.as_bytes()) else {
                return false;
            };
            template.label == id
                && template.associated_bundle_identifiers == [id]
                && template.program.is_none()
                && template
                    .program_arguments
                    .split_first()
                    .is_some_and(|(exe, args)| {
                        exe.strip_prefix(path) == Some(suffix) && args == trailing
                    })
        };
        matches(xml, placeholder) && matches(&xml.replace(placeholder, "/probe"), "/probe")
    }
}

/// Maximum byte size accepted for Vault's embedded SMAppService LaunchAgent plist.
#[cfg(feature = "macos-signing-plist")]
pub const VAULT_LAUNCH_AGENT_MAX_BYTES: u64 = 4096;

/// Maximum byte size accepted for a Vault `.appex` `Contents/Info.plist`.
#[cfg(feature = "macos-signing-plist")]
pub const VAULT_APPEX_INFO_PLIST_MAX_BYTES: u64 = 64 * 1024;

/// Strictly validates Vault's `Contents/Library/LaunchAgents/group.com.nckrtl.vault.connected-apps.plist`.
///
/// Enforces exact keys `{Label, BundleProgram, ProgramArguments, MachServices}` with exact values
/// and rejects any unexpected key (`Program`, `WatchPaths`, `StartInterval`, `RunAtLoad`, etc.).
#[cfg(feature = "macos-signing-plist")]
pub fn validate_vault_launch_agent_plist(xml: &[u8]) -> Result<(), String> {
    if xml.is_empty() || xml.len() as u64 > VAULT_LAUNCH_AGENT_MAX_BYTES {
        return Err("Vault LaunchAgent plist size is out of bounds".into());
    }
    let text = std::str::from_utf8(xml)
        .map_err(|_| "Vault LaunchAgent plist is not valid UTF-8 XML".to_owned())?
        .trim_start_matches('\u{feff}')
        .trim();
    if text.contains("<!--") {
        return Err("Vault LaunchAgent plist must not contain XML comments".into());
    }
    let Some(plist_pos) = text.find("<plist") else {
        return Err("Vault LaunchAgent plist is not an XML property list".into());
    };
    let xml_slice = &text[plist_pos..];
    if !xml_slice.contains("</plist>") {
        return Err("Vault LaunchAgent plist is unclosed".into());
    }
    // Guard against duplicate `<key>` elements (or `<key ...>` attribute variants) that
    // `plist::Dictionary` would silently overwrite on parse: a valid Vault LaunchAgent plist
    // contains strictly 5 `<key>` elements (4 top-level + 1 inside `MachServices`).
    let mut key_tag_count = 0usize;
    let mut scan = xml_slice;
    while let Some(idx) = scan.find("<key") {
        let after = &scan[idx + "<key".len()..];
        let next = after.as_bytes().first().copied();
        if next == Some(b'>') {
            key_tag_count += 1;
        } else if matches!(next, Some(b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
            return Err("Vault LaunchAgent plist contains malformed <key> element".into());
        }
        scan = after;
    }
    if key_tag_count != 5 {
        return Err("Vault LaunchAgent plist must declare strictly 5 unique <key> elements".into());
    }
    let root = plist::Value::from_reader_xml(xml)
        .map_err(|_| "Vault LaunchAgent plist is not a valid XML property list".to_owned())?;
    let Some(dict) = root.as_dictionary() else {
        return Err("Vault LaunchAgent plist root must be a dictionary".into());
    };
    const EXPECTED_KEYS: &[&str] = &["BundleProgram", "Label", "MachServices", "ProgramArguments"];
    if dict.len() != EXPECTED_KEYS.len()
        || !dict.keys().all(|k| EXPECTED_KEYS.contains(&k.as_str()))
    {
        return Err(
            "Vault LaunchAgent plist must contain only Label, BundleProgram, ProgramArguments, and MachServices"
                .into(),
        );
    }
    if dict.get("Label").and_then(plist::Value::as_string) != Some(VAULT_CONNECTED_APPS_LABEL) {
        return Err("Vault LaunchAgent Label does not match approved policy".into());
    }
    if dict.get("BundleProgram").and_then(plist::Value::as_string) != Some("Contents/MacOS/Vault") {
        return Err("Vault LaunchAgent BundleProgram must be Contents/MacOS/Vault".into());
    }
    let Some(args) = dict
        .get("ProgramArguments")
        .and_then(plist::Value::as_array)
    else {
        return Err("Vault LaunchAgent ProgramArguments must be an array".into());
    };
    let arg_strings: Option<Vec<&str>> = args.iter().map(plist::Value::as_string).collect();
    if arg_strings.as_deref() != Some(&["Vault", "--connected-apps-agent"][..]) {
        return Err(
            "Vault LaunchAgent ProgramArguments must be [\"Vault\", \"--connected-apps-agent\"]"
                .into(),
        );
    }
    let Some(mach_services) = dict
        .get("MachServices")
        .and_then(plist::Value::as_dictionary)
    else {
        return Err("Vault LaunchAgent MachServices must be a dictionary".into());
    };
    if mach_services.len() != 1
        || mach_services
            .get(VAULT_CONNECTED_APPS_LABEL)
            .and_then(plist::Value::as_boolean)
            != Some(true)
    {
        return Err(
            "Vault LaunchAgent MachServices must declare only group.com.nckrtl.vault.connected-apps = true"
                .into(),
        );
    }
    Ok(())
}

/// Strictly validates a Vault `.appex` bundle's `Contents/Info.plist` XML.
///
/// Enforces `CFBundleIdentifier`, `CFBundleExecutable`, `CFBundlePackageType == "XPC!"`,
/// `CFBundleShortVersionString == expected_version`, `NSExtension.NSExtensionPointIdentifier`,
/// and `VaultKeychainGroup == "9SVJ4SYB9B.com.nckrtl.vault.shared"` on
/// [`ApprovedHelper::VaultMacAutoFill`].
#[cfg(feature = "macos-signing-plist")]
pub fn validate_vault_appex_info_plist(
    helper: ApprovedHelper,
    xml: &[u8],
    expected_version: &str,
) -> Result<(), String> {
    let Some(expected_ext_point) = helper.extension_point_identifier() else {
        return Err("helper is not an approved Vault .appex extension".into());
    };
    if xml.is_empty() || xml.len() as u64 > VAULT_APPEX_INFO_PLIST_MAX_BYTES {
        return Err("Vault .appex Info.plist size is out of bounds".into());
    }
    let root = plist::Value::from_reader_xml(xml)
        .map_err(|_| "Vault .appex Info.plist is not a valid XML property list".to_owned())?;
    let Some(dict) = root.as_dictionary() else {
        return Err("Vault .appex Info.plist root must be a dictionary".into());
    };
    let expected_exec = helper
        .relative_path()
        .rsplit('/')
        .next()
        .unwrap_or_default();
    for (key, want) in [
        ("CFBundleIdentifier", helper.identifier()),
        ("CFBundleExecutable", expected_exec),
        ("CFBundlePackageType", "XPC!"),
        ("CFBundleShortVersionString", expected_version),
    ] {
        if dict.get(key).and_then(plist::Value::as_string) != Some(want) {
            return Err(format!(
                "Vault .appex Info.plist {key} does not match expected policy value"
            ));
        }
    }
    let ext_point = dict
        .get("NSExtension")
        .and_then(plist::Value::as_dictionary)
        .and_then(|ns| ns.get("NSExtensionPointIdentifier"))
        .and_then(plist::Value::as_string);
    if ext_point != Some(expected_ext_point) {
        return Err(
            "Vault .appex Info.plist NSExtension.NSExtensionPointIdentifier does not match expected policy value"
                .into(),
        );
    }
    if helper == ApprovedHelper::VaultMacAutoFill
        && dict
            .get("VaultKeychainGroup")
            .and_then(plist::Value::as_string)
            != Some(VAULT_SHARED_KEYCHAIN_GROUP)
    {
        return Err(
            "VaultMacAutoFill.appex Info.plist VaultKeychainGroup does not match 9SVJ4SYB9B.com.nckrtl.vault.shared"
                .into(),
        );
    }
    Ok(())
}

/// Strictly validates a CMS-decoded `Mac Team Direct` provisioning profile XML plist against
/// `spec` and current UTC timestamp `now`.
///
/// Verifies exact `UUID`, `Platform` contains `"OSX"`, `TeamIdentifier` contains `"9SVJ4SYB9B"`,
/// `ProvisionsAllDevices == true`, unexpired `ExpirationDate`, exact
/// `Entitlements["com.apple.application-identifier"]`, `Entitlements["com.apple.developer.team-identifier"]`,
/// and that profile `Entitlements` cover every profile-authorized entitlement required by `spec`.
#[cfg(feature = "macos-signing-plist")]
pub fn validate_vault_provisioning_profile_plist(
    spec: &ProvisioningProfileSpec,
    xml: &[u8],
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    let root = plist::Value::from_reader_xml(xml)
        .map_err(|_| "decoded provisioning profile is not a valid XML property list".to_owned())?;
    let Some(dict) = root.as_dictionary() else {
        return Err("decoded provisioning profile root must be a dictionary".into());
    };
    if dict.get("UUID").and_then(plist::Value::as_string) != Some(spec.expected_uuid) {
        return Err(format!(
            "provisioning profile {} UUID does not match pinned UUID",
            spec.staged_filename
        ));
    }
    let team_ok = dict
        .get("TeamIdentifier")
        .and_then(plist::Value::as_array)
        .is_some_and(|teams| teams.iter().any(|v| v.as_string() == Some(TRUSTED_TEAM_ID)));
    if !team_ok {
        return Err(format!(
            "provisioning profile {} TeamIdentifier does not contain {TRUSTED_TEAM_ID}",
            spec.staged_filename
        ));
    }
    let platform_ok = dict
        .get("Platform")
        .and_then(plist::Value::as_array)
        .is_some_and(|platforms| platforms.iter().any(|v| v.as_string() == Some("OSX")));
    if !platform_ok {
        return Err(format!(
            "provisioning profile {} Platform does not include OSX",
            spec.staged_filename
        ));
    }
    if dict
        .get("ProvisionsAllDevices")
        .and_then(plist::Value::as_boolean)
        != Some(true)
    {
        return Err(format!(
            "provisioning profile {} must set ProvisionsAllDevices = true",
            spec.staged_filename
        ));
    }
    let Some(exp_date) = dict.get("ExpirationDate").and_then(plist::Value::as_date) else {
        return Err(format!(
            "provisioning profile {} is missing ExpirationDate",
            spec.staged_filename
        ));
    };
    let exp_utc: chrono::DateTime<chrono::Utc> = std::time::SystemTime::from(exp_date).into();
    if exp_utc <= now {
        return Err(format!(
            "provisioning profile {} is expired",
            spec.staged_filename
        ));
    }
    let Some(entitlements) = dict
        .get("Entitlements")
        .and_then(plist::Value::as_dictionary)
    else {
        return Err(format!(
            "provisioning profile {} is missing Entitlements dictionary",
            spec.staged_filename
        ));
    };
    if entitlements
        .get("com.apple.application-identifier")
        .and_then(plist::Value::as_string)
        != Some(spec.expected_app_id)
    {
        return Err(format!(
            "provisioning profile {} com.apple.application-identifier does not match {}",
            spec.staged_filename, spec.expected_app_id
        ));
    }
    if entitlements
        .get("com.apple.developer.team-identifier")
        .and_then(plist::Value::as_string)
        != Some(TRUSTED_TEAM_ID)
    {
        return Err(format!(
            "provisioning profile {} com.apple.developer.team-identifier does not match {TRUSTED_TEAM_ID}",
            spec.staged_filename
        ));
    }
    for required in spec.required_entitlements {
        // macOS App Sandbox entitlements are not carried in Apple provisioning profiles.
        if matches!(
            required.key,
            "com.apple.security.app-sandbox"
                | "com.apple.security.network.client"
                | "com.apple.security.files.user-selected.read-only"
        ) {
            continue;
        }
        let Some(profile_val) = entitlements.get(required.key) else {
            return Err(format!(
                "provisioning profile {} does not authorize required entitlement {}",
                spec.staged_filename, required.key
            ));
        };
        let covered = match required.value {
            EntitlementValue::Bool(want) => profile_val.as_boolean() == Some(want),
            EntitlementValue::String(want) => {
                profile_val.as_string().is_some_and(|actual| actual == want)
            }
            EntitlementValue::StringArray(wants) => profile_val.as_array().is_some_and(|allowed| {
                wants.iter().all(|want| {
                    allowed
                        .iter()
                        .filter_map(plist::Value::as_string)
                        .any(|pat| {
                            pat == *want
                                || pat.strip_suffix('*').is_some_and(|prefix| {
                                    !prefix.is_empty() && want.starts_with(prefix)
                                })
                        })
                })
            }),
        };
        if !covered {
            return Err(format!(
                "provisioning profile {} entitlement {} does not cover required value",
                spec.staged_filename, required.key
            ));
        }
    }
    Ok(())
}

/// Closed set of entitlement keys permitted anywhere in the static macOS signing policy.
#[cfg(feature = "macos-signing-plist")]
const CLOSED_ENTITLEMENT_KEYS: &[&str] = &[
    ALLOW_JIT_ENTITLEMENT,
    AUDIO_INPUT_ENTITLEMENT,
    "com.apple.application-identifier",
    "com.apple.developer.authentication-services.autofill-credential-provider",
    "com.apple.developer.team-identifier",
    "com.apple.security.app-sandbox",
    "com.apple.security.application-groups",
    "com.apple.security.files.user-selected.read-only",
    "com.apple.security.network.client",
    "keychain-access-groups",
];

/// Renders a canonical Apple XML entitlements plist for a closed static entitlement entry slice.
///
/// Returns `Ok(None)` when `entries` is empty (caller omits `--entitlements`). Rejects duplicate
/// keys or any key outside the closed policy.
#[cfg(feature = "macos-signing-plist")]
pub fn render_entitlements_xml_plist(
    entries: &[EntitlementEntry],
) -> Result<Option<Vec<u8>>, String> {
    if entries.is_empty() {
        return Ok(None);
    }
    let mut ordered = std::collections::BTreeMap::new();
    for entry in entries {
        if !CLOSED_ENTITLEMENT_KEYS.contains(&entry.key) {
            return Err(format!(
                "requested entitlement key {:?} is outside closed signing policy",
                entry.key
            ));
        }
        if ordered.insert(entry.key, entry.value).is_some() {
            return Err(format!(
                "duplicate entitlement key {:?} in signing policy",
                entry.key
            ));
        }
    }
    let mut dict = plist::Dictionary::new();
    for (key, value) in ordered {
        let plist_val = match value {
            EntitlementValue::Bool(b) => plist::Value::Boolean(b),
            EntitlementValue::String(s) => plist::Value::String(s.to_owned()),
            EntitlementValue::StringArray(items) => plist::Value::Array(
                items
                    .iter()
                    .map(|item| plist::Value::String((*item).to_owned()))
                    .collect(),
            ),
        };
        dict.insert(key.to_owned(), plist_val);
    }
    let mut out = Vec::new();
    plist::to_writer_xml(&mut out, &plist::Value::Dictionary(dict))
        .map_err(|_| "failed to encode closed entitlements XML plist".to_owned())?;
    Ok(Some(out))
}

/// Verifies `codesign -d --entitlements - --xml` stdout matches the exact closed-policy
/// `expected` entitlement `(key, value)` entries (exact keys, exact types, exact values, no
/// duplicates, no extra keys).
#[cfg(feature = "macos-signing-plist")]
pub fn verify_entitlements_xml_plist(
    stdout: &str,
    expected: &[EntitlementEntry],
) -> Result<(), String> {
    let text = stdout.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return Err("signed binary is missing required closed-policy entitlement".into());
    }
    let Some(plist_pos) = text.find("<plist") else {
        return Err("entitlements output is not an XML property list".into());
    };
    let xml_slice = &text[plist_pos..];
    if !xml_slice.contains("</plist>") {
        return Err("unclosed entitlements property list".into());
    }
    // Guard against duplicate `<key>` entries that `plist::Dictionary` would silently overwrite.
    let key_tag_count = xml_slice.matches("<key>").count();
    let root = plist::Value::from_reader_xml(xml_slice.as_bytes())
        .map_err(|_| "malformed entitlements XML property list".to_owned())?;
    let Some(dict) = root.as_dictionary() else {
        return Err("entitlements property list root must be a dictionary".into());
    };
    if key_tag_count != dict.len() {
        return Err(
            "entitlements property list contains duplicate or nested dictionary keys".into(),
        );
    }
    if dict.len() != expected.len() {
        return Err("signed binary entitlements did not match exact closed signing policy".into());
    }
    for entry in expected {
        if !CLOSED_ENTITLEMENT_KEYS.contains(&entry.key) {
            return Err("expected entitlement key is outside closed signing policy".into());
        }
        let Some(actual) = dict.get(entry.key) else {
            return Err(format!(
                "signed binary is missing required entitlement {}",
                entry.key
            ));
        };
        let matches_value = match entry.value {
            EntitlementValue::Bool(want) => actual.as_boolean() == Some(want),
            EntitlementValue::String(want) => actual.as_string() == Some(want),
            EntitlementValue::StringArray(wants) => actual.as_array().is_some_and(|arr| {
                arr.len() == wants.len()
                    && arr
                        .iter()
                        .zip(wants.iter())
                        .all(|(got, want)| got.as_string() == Some(*want))
            }),
        };
        if !matches_value {
            return Err(format!(
                "signed binary entitlement {} value did not match closed policy",
                entry.key
            ));
        }
    }
    Ok(())
}

/// One approved combination of archive root, plist identity and helper policy.
/// The wire bundle and helper roles stay stable across renames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundleIdentity {
    bundle: ApprovedBundle,
    names: &'static [&'static str],
    identifier: &'static str,
    executable: &'static str,
    executable_path: &'static str,
}

/// The exact code identity of a helper in its enclosing app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelperIdentity {
    /// Executable path relative to the outer app.
    pub relative_path: &'static str,
    /// CodeDirectory identifier, also used for a nested app's Info.plist.
    pub identifier: &'static str,
    /// Nested app sealed by this role, if any.
    pub nested_bundle_path: Option<&'static str>,
    /// Nested app containing a flat helper, if any.
    pub containing_bundle_path: Option<&'static str>,
}

impl BundleIdentity {
    /// Equivalent archive roots for this identity, preferred name first.
    #[must_use]
    pub const fn names(self) -> &'static [&'static str] {
        self.names
    }

    /// The exact plist and CodeDirectory identifier.
    #[must_use]
    pub const fn bundle_id(self) -> &'static str {
        self.identifier
    }

    /// The only permitted CFBundleExecutable for this identity.
    #[must_use]
    pub const fn executable_name(self) -> &'static str {
        self.executable
    }

    /// Main executable relative to the app root.
    #[must_use]
    pub const fn main_executable_path(self) -> &'static str {
        self.executable_path
    }

    /// Approved layouts in inside-out signing order for this identity.
    #[must_use]
    pub const fn helper_layouts(self) -> &'static [&'static [ApprovedHelper]] {
        self.bundle.helper_layouts()
    }

    /// Matches the entire inventory of signed (executable path, identifier) pairs.
    /// A duplicate, a different host path or a foreign identifier invalidates the layout.
    #[must_use]
    pub fn signed_helper_layout(
        self,
        signed: &[(&str, &str)],
    ) -> Option<&'static [ApprovedHelper]> {
        self.helper_layouts().iter().copied().find(|layout| {
            layout.len() == signed.len()
                && layout.iter().all(|&role| {
                    self.helper(role).is_some_and(|helper| {
                        signed.contains(&(helper.relative_path, helper.identifier))
                    })
                })
        })
    }

    /// Resolves a helper role only within this app's naming scheme.
    #[must_use]
    pub fn helper(self, role: ApprovedHelper) -> Option<HelperIdentity> {
        if !self.bundle.permitted_helpers().contains(&role) {
            return None;
        }
        let mut helper = HelperIdentity {
            relative_path: role.relative_path(),
            identifier: role.identifier(),
            nested_bundle_path: role.nested_bundle_path(),
            containing_bundle_path: role.containing_bundle_path(),
        };
        if self.identifier == CONN_IDENTIFIER {
            const HOST: &str = "Contents/Helpers/Conn CEF Host.app";
            helper.identifier = match role {
                ApprovedHelper::ConnBrowserPanel => "dev.hardimpact.conn.browser-panel",
                ApprovedHelper::ConnDatabaseHelper => "dev.hardimpact.conn.database-helper",
                ApprovedHelper::ConnPanelService => "dev.hardimpact.conn.panel-service",
                ApprovedHelper::ConnCefHelper | ApprovedHelper::ConnCefHostHelper => {
                    "dev.hardimpact.conn.cef-helper"
                }
                ApprovedHelper::ConnCefRenderer | ApprovedHelper::ConnCefHostRenderer => {
                    "dev.hardimpact.conn.cef-renderer"
                }
                ApprovedHelper::ConnCefHost => "dev.hardimpact.conn.cef-host",
                _ => return None,
            };
            match role {
                ApprovedHelper::ConnCefHost => {
                    helper.nested_bundle_path = Some(HOST);
                    helper.relative_path =
                        "Contents/Helpers/Conn CEF Host.app/Contents/MacOS/conn-cef-host";
                }
                ApprovedHelper::ConnCefHostHelper => {
                    helper.containing_bundle_path = Some(HOST);
                    helper.relative_path =
                        "Contents/Helpers/Conn CEF Host.app/Contents/MacOS/conn-cef-helper";
                }
                ApprovedHelper::ConnCefHostRenderer => {
                    helper.containing_bundle_path = Some(HOST);
                    helper.relative_path =
                        "Contents/Helpers/Conn CEF Host.app/Contents/MacOS/conn-cef-renderer";
                }
                _ => {}
            }
        }
        Some(helper)
    }
}

const CONN_IDENTIFIER: &str = "dev.hardimpact.conn";

impl ApprovedBundle {
    /// Complete approved identities. The first is the default for new signing orders.
    #[must_use]
    pub const fn identities(self) -> &'static [BundleIdentity] {
        match self {
            Self::Station => &[
                BundleIdentity {
                    bundle: Self::Station,
                    names: &["Conn Server.app"],
                    identifier: "com.nckrtl.conn-server",
                    executable: "conn-server",
                    executable_path: "Contents/MacOS/conn-server",
                },
                BundleIdentity {
                    bundle: Self::Station,
                    names: &["Conn Server.app"],
                    identifier: "dev.hardimpact.conn.server",
                    executable: "conn-server",
                    executable_path: "Contents/MacOS/conn-server",
                },
            ],
            Self::ConnGpui => &[
                BundleIdentity {
                    bundle: Self::ConnGpui,
                    names: &["Commander.app", LEGACY_CONN_GPUI_BUNDLE_NAME],
                    identifier: "com.nckrtl.conn",
                    executable: "conn-app",
                    executable_path: "Contents/MacOS/conn-app",
                },
                BundleIdentity {
                    bundle: Self::ConnGpui,
                    names: &["Conn.app"],
                    identifier: CONN_IDENTIFIER,
                    executable: "conn",
                    executable_path: "Contents/MacOS/conn",
                },
            ],
            Self::OrbitAgent => &[
                BundleIdentity {
                    bundle: Self::OrbitAgent,
                    names: &["Orbit Agent.app"],
                    identifier: ORBIT_AGENT_IDENTIFIER,
                    executable: ORBIT_AGENT_BINARY_NAME,
                    executable_path: "Contents/MacOS/orbit-agent",
                },
                BundleIdentity {
                    bundle: Self::OrbitAgent,
                    names: &["Orbit Agent.app"],
                    identifier: HARMONIZED_AGENT_IDENTIFIER,
                    executable: ORBIT_AGENT_BINARY_NAME,
                    executable_path: "Contents/MacOS/orbit-agent",
                },
            ],
            Self::Orbit => &[
                BundleIdentity {
                    bundle: Self::Orbit,
                    names: &["Orbit.app"],
                    identifier: "dev.hardimpact.orbit",
                    executable: "OrbitApp",
                    executable_path: "Contents/MacOS/OrbitApp",
                },
                BundleIdentity {
                    bundle: Self::Orbit,
                    names: &["Orbit.app"],
                    identifier: "dev.hardimpact.orbit",
                    executable: "Orbit",
                    executable_path: "Contents/MacOS/Orbit",
                },
            ],
            Self::RemoteControl => &[BundleIdentity {
                bundle: Self::RemoteControl,
                names: &["Orbit Remote Control.app"],
                identifier: "dev.hardimpact.orbit.remote-control",
                executable: "orbit-remote-control",
                executable_path: "Contents/MacOS/orbit-remote-control",
            }],
            Self::Annotator => &[BundleIdentity {
                bundle: Self::Annotator,
                names: &["Annotator.app"],
                identifier: "com.nckrtl.annotator",
                executable: "Annotator",
                executable_path: "Contents/MacOS/Annotator",
            }],
            Self::Operator => &[BundleIdentity {
                bundle: Self::Operator,
                names: &["Operator.app"],
                identifier: "com.nckrtl.operator",
                executable: "operator",
                executable_path: "Contents/MacOS/operator",
            }],
            Self::Vault => &[BundleIdentity {
                bundle: Self::Vault,
                names: &["Vault.app"],
                identifier: "com.nckrtl.vault.mac",
                executable: "Vault",
                executable_path: "Contents/MacOS/Vault",
            }],
        }
    }

    /// Resolves all observed bundle fields together, including the exact helper set.
    #[must_use]
    pub fn identity(
        self,
        name: &str,
        id: &str,
        executable: &str,
        helpers: &[ApprovedHelper],
    ) -> Option<&'static BundleIdentity> {
        self.helper_layout(helpers).ok()?;
        self.identities().iter().find(|identity| {
            identity.names.contains(&name)
                && identity.identifier == id
                && identity.executable == executable
        })
    }

    /// Tests the identifier field available on an order. Archive verification must also
    /// resolve the name, executable and helpers together with [`Self::identity`].
    #[must_use]
    pub fn accepts_bundle_id(self, id: &str) -> bool {
        self.identities()
            .iter()
            .any(|identity| identity.identifier == id)
    }

    /// Default top-level directory emitted by the Hub.
    #[must_use]
    pub const fn bundle_name(self) -> &'static str {
        self.identities()[0].names[0]
    }

    /// Other directory names sharing the primary identity in full.
    #[must_use]
    pub const fn transition_legacy_bundle_names(self) -> &'static [&'static str] {
        match self.identities()[0].names {
            [_, aliases @ ..] => aliases,
            [] => &[],
        }
    }

    /// Whether this is an approved archive root. Use [`Self::identity`] to check its metadata.
    #[must_use]
    pub fn accepts_bundle_name(self, name: &str) -> bool {
        self.identities()
            .iter()
            .any(|identity| identity.names.contains(&name))
    }

    /// Primary CFBundleIdentifier and CodeDirectory identifier.
    #[must_use]
    pub const fn bundle_id(self) -> &'static str {
        self.identities()[0].identifier
    }

    /// Primary CFBundleExecutable.
    #[must_use]
    pub const fn executable_name(self) -> &'static str {
        self.identities()[0].executable
    }

    /// Bundle-relative path of the primary executable.
    #[must_use]
    pub const fn main_executable_path(self) -> &'static str {
        self.identities()[0].executable_path
    }

    /// Exact `CFBundleIconFile` base name expected in `Contents/Info.plist` (without `.icns`).
    #[must_use]
    pub const fn icon_name(self) -> &'static str {
        match self {
            Self::Station => "AppIcon",
            Self::ConnGpui => "Conn",
            Self::RemoteControl | Self::OrbitAgent | Self::Orbit => "Orbit",
            Self::Annotator => "Annotator",
            Self::Operator => "icon",
            Self::Vault => "Vault",
        }
    }

    /// Bundle-relative path of the macOS icon file (`Contents/Resources/<icon_name>.icns`).
    #[must_use]
    pub const fn icon_relative_path(self) -> &'static str {
        match self {
            Self::Station => "Contents/Resources/AppIcon.icns",
            Self::ConnGpui => "Contents/Resources/Conn.icns",
            Self::RemoteControl | Self::OrbitAgent | Self::Orbit => "Contents/Resources/Orbit.icns",
            Self::Annotator => "Contents/Resources/Annotator.icns",
            Self::Operator => "Contents/Resources/icon.icns",
            Self::Vault => "Contents/Resources/Vault.icns",
        }
    }

    /// Returns whether `value` from `Contents/Info.plist`'s `CFBundleIconFile` key matches this
    /// bundle's expected icon (accepting either `<name>` or `<name>.icns`, matching Apple's
    /// `CFBundleIconFile` resolution semantics).
    #[must_use]
    pub fn matches_icon_plist_value(self, value: &str) -> bool {
        let normalized = value.strip_suffix(".icns").unwrap_or(value);
        normalized == self.icon_name()
    }

    /// Exact `Contents/Info.plist` key carrying the immutable 40-character lowercase Git commit SHA.
    #[must_use]
    pub const fn source_commit_plist_key(self) -> &'static str {
        match self {
            Self::Station => "ConnServerCommit",
            Self::RemoteControl | Self::ConnGpui => "OrbitSourceCommit",
            Self::OrbitAgent => "OrbitAgentCommit",
            Self::Orbit => "OrbitAppCommit",
            Self::Annotator => "AnnotatorCommit",
            Self::Operator => "OperatorCommit",
            Self::Vault => "VaultCommit",
        }
    }

    /// Every nested helper that may appear in some approved layout of this bundle.
    #[must_use]
    pub const fn permitted_helpers(self) -> &'static [ApprovedHelper] {
        match self {
            Self::Station => &[ApprovedHelper::FactoryPortal],
            Self::RemoteControl => &[ApprovedHelper::RemoteControlHelper],
            Self::OrbitAgent | Self::Orbit => &[],
            Self::Annotator => ANNOTATOR_HELPERS,
            Self::Operator => OPERATOR_HELPERS,
            Self::Vault => VAULT_HELPERS,
            Self::ConnGpui => &[
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
                ApprovedHelper::ConnPanelService,
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
                ApprovedHelper::ConnCefHost,
            ],
        }
    }

    /// Outer flat helpers whose presence is optional: each appears in some approved layouts and is
    /// absent from otherwise-identical ones. Installers probe these on disk (alongside nested
    /// helper bundles) to select the exact layout an extracted or installed bundle must satisfy.
    #[must_use]
    pub const fn optional_helpers(self) -> &'static [ApprovedHelper] {
        match self {
            Self::Station
            | Self::RemoteControl
            | Self::OrbitAgent
            | Self::Orbit
            | Self::Annotator
            | Self::Operator
            | Self::Vault => &[],
            Self::ConnGpui => &[ApprovedHelper::ConnPanelService],
        }
    }

    /// Exact nested helper layouts approved for this bundle. A signing order, receipt, or installed
    /// bundle carries exactly one of these sets; mixing helpers from two layouts is refused.
    #[must_use]
    pub const fn helper_layouts(self) -> &'static [&'static [ApprovedHelper]] {
        match self {
            Self::Station => &[&[ApprovedHelper::FactoryPortal], &[]],
            Self::RemoteControl => &[&[ApprovedHelper::RemoteControlHelper]],
            Self::OrbitAgent | Self::Orbit => &[&[]],
            Self::Annotator => &[ANNOTATOR_HELPERS],
            Self::Operator => &[OPERATOR_HELPERS],
            Self::Vault => &[VAULT_HELPERS],
            Self::ConnGpui => &[
                COMMANDER_FLAT_CEF_HELPERS,
                COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS,
                COMMANDER_NESTED_CEF_HOST_HELPERS,
                COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS,
            ],
        }
    }

    /// Returns the approved layout whose exact helper set equals `helpers` (order-insensitive).
    ///
    /// # Errors
    /// Returns a diagnostic when `helpers` lists a duplicate or unpermitted helper, or does not
    /// equal exactly one approved layout (including mixed layouts).
    pub fn helper_layout(
        self,
        helpers: &[ApprovedHelper],
    ) -> Result<&'static [ApprovedHelper], String> {
        let permitted = self.permitted_helpers();
        let mut seen = BTreeSet::new();
        for &helper in helpers {
            if !permitted.contains(&helper) {
                return Err(format!(
                    "helper {helper:?} is not permitted for bundle {self:?}"
                ));
            }
            if !seen.insert(helper) {
                return Err(format!("duplicate helper {helper:?} for bundle {self:?}"));
            }
        }
        self.helper_layouts()
            .iter()
            .copied()
            .find(|layout| {
                layout.len() == seen.len() && layout.iter().all(|helper| seen.contains(helper))
            })
            .ok_or_else(|| {
                format!(
                    "helpers {seen:?} do not match exactly one approved helper layout for bundle {self:?}"
                )
            })
    }

    /// Pairs of flat helper executables that must have identical pre-sign bytes (sourced from a
    /// single standalone `conn-web` binary before per-helper signing), across all layouts. Use
    /// [`Self::identical_presign_helper_pairs_in`] for the pairs of one layout.
    #[must_use]
    pub const fn identical_presign_helper_pairs(
        self,
    ) -> &'static [(ApprovedHelper, ApprovedHelper)] {
        match self {
            Self::Station
            | Self::RemoteControl
            | Self::OrbitAgent
            | Self::Orbit
            | Self::Annotator
            | Self::Operator
            | Self::Vault => &[],
            Self::ConnGpui => &[
                (
                    ApprovedHelper::ConnCefHelper,
                    ApprovedHelper::ConnCefRenderer,
                ),
                (
                    ApprovedHelper::ConnCefHostHelper,
                    ApprovedHelper::ConnCefHostRenderer,
                ),
            ],
        }
    }

    /// Identical pre-sign helper pairs whose both members are in `helpers` (one layout).
    pub fn identical_presign_helper_pairs_in<'a>(
        self,
        helpers: &'a [ApprovedHelper],
    ) -> impl Iterator<Item = (ApprovedHelper, ApprovedHelper)> + 'a {
        self.identical_presign_helper_pairs()
            .iter()
            .copied()
            .filter(|(first, second)| helpers.contains(first) && helpers.contains(second))
    }

    /// Exact closed-policy entitlement keys permitted on the outer `.app` bundle.
    ///
    /// Only [`Self::Operator`] and [`Self::Vault`] receive outer bundle entitlements; every other
    /// outer bundle gets zero entitlements, and macOS Library Validation stays enabled everywhere.
    #[must_use]
    pub const fn allowed_entitlements(self) -> &'static [&'static str] {
        match self {
            Self::Operator => &[AUDIO_INPUT_ENTITLEMENT],
            Self::Vault => VAULT_BUNDLE_ENTITLEMENT_KEYS,
            Self::Station
            | Self::RemoteControl
            | Self::ConnGpui
            | Self::OrbitAgent
            | Self::Orbit
            | Self::Annotator => &[],
        }
    }

    /// Exact closed-policy static entitlement `(key, value)` entries for the outer `.app` bundle.
    #[must_use]
    pub const fn entitlement_entries(self) -> &'static [EntitlementEntry] {
        match self {
            Self::Operator => AUDIO_INPUT_ENTITLEMENT_ENTRIES,
            Self::Vault => VAULT_BUNDLE_ENTITLEMENTS,
            Self::Station
            | Self::RemoteControl
            | Self::ConnGpui
            | Self::OrbitAgent
            | Self::Orbit
            | Self::Annotator => &[],
        }
    }

    /// Exact pre-staged `Mac Team Direct` provisioning profiles embedded on `mini` before signing.
    /// Empty for every bundle except [`Self::Vault`].
    #[must_use]
    pub const fn provisioning_profiles(self) -> &'static [ProvisioningProfileSpec] {
        match self {
            Self::Vault => VAULT_PROVISIONING_PROFILES,
            Self::Station
            | Self::RemoteControl
            | Self::ConnGpui
            | Self::OrbitAgent
            | Self::Orbit
            | Self::Annotator
            | Self::Operator => &[],
        }
    }

    /// `Contents/Info.plist` keys pinning official signed CEF runtime distribution, if applicable
    /// to this bundle.
    #[must_use]
    pub const fn cef_distribution_plist_keys(self) -> Option<CefDistributionPlistKeys> {
        match self {
            Self::Station
            | Self::RemoteControl
            | Self::OrbitAgent
            | Self::Orbit
            | Self::Annotator
            | Self::Operator
            | Self::Vault => None,
            Self::ConnGpui => Some(COMMANDER_CEF_PLIST_KEYS),
        }
    }

    /// Whether signing orders and receipts for this bundle require a Hub-verified
    /// [`SignedCefRuntimeBinding`].
    #[must_use]
    pub const fn requires_signed_cef_runtime(self) -> bool {
        matches!(self, Self::ConnGpui)
    }

    /// Whether `.app` release signing execution is currently enabled for this bundle.
    ///
    /// Agent Station ([`Self::Station`]), Commander ([`Self::ConnGpui`], gated on a Hub-verified
    /// [`SignedCefRuntimeBinding`]), Orbit Agent ([`Self::OrbitAgent`]), Orbit ([`Self::Orbit`]),
    /// Annotator ([`Self::Annotator`]), Operator ([`Self::Operator`]), and Vault ([`Self::Vault`])
    /// are enabled. Standalone Chromium runtime signing remains gated separately via
    /// [`ApprovedChromium`].
    #[must_use]
    pub const fn is_release_signing_enabled(self) -> bool {
        matches!(
            self,
            Self::Station
                | Self::RemoteControl
                | Self::ConnGpui
                | Self::OrbitAgent
                | Self::Orbit
                | Self::Annotator
                | Self::Operator
                | Self::Vault
        )
    }

    /// Strict Apple Developer ID designated requirement for this bundle.
    #[must_use]
    pub fn designated_requirement(self) -> String {
        designated_requirement_for(self.bundle_id())
    }
}

/// Closed set of approved standalone macOS arm64 executables for signing on `mini`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovedBinary {
    /// Darwin Technician standalone arm64 `orbit-agent` executable (`dev.hardimpact.orbit-agent`).
    DarwinTechnician,
}

impl ApprovedBinary {
    /// Exact archive entry filename inside the input and output `tar.gz` archives.
    #[must_use]
    pub const fn binary_name(self) -> &'static str {
        match self {
            Self::DarwinTechnician => ORBIT_AGENT_BINARY_NAME,
        }
    }

    /// Approved CodeDirectory identifiers, primary first.
    #[must_use]
    pub const fn identifiers(self) -> &'static [&'static str] {
        match self {
            Self::DarwinTechnician => &[ORBIT_AGENT_IDENTIFIER, HARMONIZED_AGENT_IDENTIFIER],
        }
    }

    /// Primary CodeDirectory identifier for new signing orders.
    #[must_use]
    pub const fn identifier(self) -> &'static str {
        self.identifiers()[0]
    }

    /// Exact hardened-runtime entitlements permitted for this binary (always zero).
    #[must_use]
    pub const fn allowed_entitlements(self) -> &'static [&'static str] {
        &[]
    }

    /// Whether release signing execution is currently enabled for this standalone binary.
    #[must_use]
    pub const fn is_release_signing_enabled(self) -> bool {
        match self {
            Self::DarwinTechnician => true,
        }
    }

    /// Strict Apple Developer ID designated requirement for this standalone executable.
    #[must_use]
    pub fn designated_requirement(self) -> String {
        designated_requirement_for(self.identifier())
    }
}

/// Closed set of approved standalone macOS Chromium (CEF) runtime frameworks for signing on
/// `mini`, independent of Conn/Orbit application releases and separate from Commander `.app`
/// activation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovedChromium {
    /// Pinned Apple Silicon minimal CEF framework (`Chromium Embedded Framework.framework`,
    /// `org.cef.framework`, `macosarm64`, zero entitlements, library validation enabled).
    CefFrameworkArm64,
}

impl ApprovedChromium {
    /// Exact pinned upstream CEF version string.
    #[must_use]
    pub const fn cef_version(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_VERSION,
        }
    }

    /// Exact pinned upstream CEF platform identifier (`macosarm64`).
    #[must_use]
    pub const fn platform(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_PLATFORM,
        }
    }

    /// Exact pinned upstream minimal tarball filename.
    #[must_use]
    pub const fn upstream_archive_file(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_UPSTREAM_ARCHIVE_FILE,
        }
    }

    /// Exact pinned upstream Spotify CDN download URL.
    #[must_use]
    pub const fn upstream_url(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_UPSTREAM_URL,
        }
    }

    /// Exact pinned upstream tarball SHA-1 digest.
    #[must_use]
    pub const fn upstream_sha1(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_UPSTREAM_SHA1,
        }
    }

    /// Exact pinned upstream tarball SHA-256 digest.
    #[must_use]
    pub const fn upstream_sha256(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_UPSTREAM_SHA256,
        }
    }

    /// Exact pinned upstream tarball byte length.
    #[must_use]
    pub const fn upstream_bytes(self) -> u64 {
        match self {
            Self::CefFrameworkArm64 => CEF_UPSTREAM_BYTES,
        }
    }

    /// Exact top-level root directory name inside the signed ZIP
    /// (`conn-cef-156.0.26+g8ea0c73+chromium-156.0.8078.88-macosarm64`).
    #[must_use]
    pub const fn package_root_name(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_PACKAGE_ROOT_NAME,
        }
    }

    /// Exact framework directory name inside [`Self::package_root_name`]
    /// (`Chromium Embedded Framework.framework`).
    #[must_use]
    pub const fn framework_name(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_FRAMEWORK_NAME,
        }
    }

    /// Exact upstream redistribution notice paths packaged inside [`Self::package_root_name`].
    #[must_use]
    pub const fn redistribution_notices(self) -> &'static [&'static str] {
        match self {
            Self::CefFrameworkArm64 => CEF_REDISTRIBUTION_NOTICES,
        }
    }

    /// Exact outer framework CodeDirectory identifier (`org.cef.framework`).
    #[must_use]
    pub const fn identifier(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_FRAMEWORK_IDENTIFIER,
        }
    }

    /// Exact signed native Mach-O identifiers inside the framework in deterministic inside-out
    /// signing order.
    #[must_use]
    pub const fn signed_identifiers(self) -> &'static [&'static str] {
        match self {
            Self::CefFrameworkArm64 => CEF_FRAMEWORK_NATIVE_IDENTIFIERS,
        }
    }

    /// Official GitHub Release tag publishing the signed CEF runtime ZIP.
    #[must_use]
    pub const fn release_tag(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_RELEASE_TAG,
        }
    }

    /// Official GitHub Release asset name for the signed CEF runtime ZIP.
    #[must_use]
    pub const fn asset_name(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_ASSET_NAME,
        }
    }

    /// Static official GitHub Release download URL for the signed CEF runtime ZIP.
    #[must_use]
    pub const fn signed_release_url(self) -> &'static str {
        match self {
            Self::CefFrameworkArm64 => CEF_SIGNED_RELEASE_URL,
        }
    }

    /// Exact hardened-runtime entitlements permitted on the framework and its dylibs (always zero;
    /// library validation stays enabled).
    #[must_use]
    pub const fn allowed_entitlements(self) -> &'static [&'static str] {
        &[]
    }

    /// Whether standalone Chromium runtime signing execution is enabled (independent of Commander
    /// `.app` signing gate).
    #[must_use]
    pub const fn is_release_signing_enabled(self) -> bool {
        match self {
            Self::CefFrameworkArm64 => true,
        }
    }

    /// Strict Apple Developer ID designated requirement for the outer framework bundle.
    #[must_use]
    pub fn designated_requirement(self) -> String {
        designated_requirement_for(self.identifier())
    }
}

/// Derives the official GitHub Release download URL for the signed standalone CEF runtime ZIP
/// statically from the approved repository, compile-time [`CEF_VERSION`], and architecture
/// ([`CEF_PLATFORM`]).
///
/// Returns `None` for any unapproved repository, CEF version, or platform so callers never
/// construct download URLs from untrusted metadata.
#[must_use]
pub fn cef_signed_release_url(
    repository: &str,
    cef_version: &str,
    platform: &str,
) -> Option<String> {
    if repository == APPROVED_SIGNING_REPOSITORY
        && cef_version == CEF_VERSION
        && platform == CEF_PLATFORM
    {
        Some(CEF_SIGNED_RELEASE_URL.to_owned())
    } else {
        None
    }
}

/// Validates a semantic release version (`MAJOR.MINOR.PATCH` with optional `-PRERELEASE`, 1..=64 chars).
#[must_use]
pub fn is_valid_release_version(version: &str) -> bool {
    if version.is_empty() || version.len() > 64 {
        return false;
    }
    let (core, pre) = match version.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (version, None),
    };
    let mut parts = core.split('.');
    let valid_num = |s: &str| {
        !s.is_empty()
            && s.bytes().all(|b| b.is_ascii_digit())
            && (s.len() == 1 || !s.starts_with('0'))
    };
    let core_ok = matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(major), Some(minor), Some(patch), None)
            if valid_num(major) && valid_num(minor) && valid_num(patch)
    );
    if !core_ok {
        return false;
    }
    match pre {
        None => true,
        Some(pre) => {
            !pre.is_empty()
                && pre.split('.').all(|id| {
                    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
        }
    }
}

/// Validates a full 40-character lowercase hexadecimal Git commit SHA.
#[must_use]
pub fn is_valid_source_commit(commit: &str) -> bool {
    commit.len() == 40
        && commit
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Builds the strict Apple Developer ID designated requirement for `identifier` and
/// [`TRUSTED_TEAM_ID`], matching Station's `conn/apps/server/tools/release/release-lib.mjs`.
#[must_use]
pub fn designated_requirement_for(identifier: &str) -> String {
    format!(
        r#"anchor apple generic and identifier "{identifier}" and certificate 1[field.{DEVELOPER_ID_CA_OID}] exists and certificate leaf[field.{DEVELOPER_ID_APPLICATION_OID}] exists and certificate leaf[subject.OU] = "{TRUSTED_TEAM_ID}""#
    )
}

/// Immutable input archive reference staged by the Gateway in `<prefix>-in-<node>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputArchive {
    /// Object key in the node's in-bucket.
    pub object: ObjectKey,
    /// Immutable SHA-256 digest of the unsigned input archive.
    pub sha256: Sha256Hex,
    /// Exact byte size of the unsigned input archive.
    pub bytes: u64,
}

/// Server-approved order payload for [`crate::action::MACOS_APP_SIGN`] targeting a macOS `.app`.
///
/// Rejects unknown fields so callers cannot inject paths, credentials, or signing flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppSignOrder {
    /// Approved macOS app bundle to sign (one app per order).
    pub bundle: ApprovedBundle,
    /// Exact approved nested helpers expected in the bundle and signed inside-out before the bundle.
    #[serde(default)]
    pub helpers: Vec<ApprovedHelper>,
    /// Exact approved `CFBundleIdentifier` selected for this order.
    pub expected_bundle_id: String,
    /// Immutable release semantic version; must match `CFBundleShortVersionString` in `Info.plist`.
    pub release_version: String,
    /// Immutable 40-character lowercase Git commit SHA; must match `bundle.source_commit_plist_key()`.
    pub source_commit: String,
    /// Hub-verified signed standalone CEF runtime binding. Required for
    /// [`ApprovedBundle::ConnGpui`]; must be omitted (`None`) for [`ApprovedBundle::Station`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_cef_runtime: Option<SignedCefRuntimeBinding>,
    /// Immutable unsigned input ZIP reference in the node's in-bucket.
    pub input: InputArchive,
    /// Hub-chosen output object key in the node's out-bucket.
    pub output_object: ObjectKey,
}

impl AppSignOrder {
    /// Validates static policy invariants before downloading or executing any tool.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when the order violates the closed app/helper policy,
    /// release metadata invariants, signed CEF runtime binding requirements, or archive size
    /// bounds.
    pub fn validate(&self) -> Result<(), String> {
        if !self.bundle.accepts_bundle_id(&self.expected_bundle_id) {
            return Err(format!(
                "expected_bundle_id does not match approved bundle {:?}",
                self.bundle
            ));
        }
        if !is_valid_release_version(&self.release_version) {
            return Err("release_version must be a valid semantic version".into());
        }
        if !is_valid_source_commit(&self.source_commit) {
            return Err(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            );
        }
        if self.input.bytes == 0 || self.input.bytes > MAX_ARCHIVE_BYTES {
            return Err(format!(
                "input.bytes {} must be within 1..={MAX_ARCHIVE_BYTES}",
                self.input.bytes
            ));
        }
        self.bundle.helper_layout(&self.helpers)?;
        match (
            self.bundle.requires_signed_cef_runtime(),
            &self.signed_cef_runtime,
        ) {
            (true, Some(cef)) => cef.validate()?,
            (true, None) => {
                return Err(format!(
                    "signed_cef_runtime is required for bundle {:?}",
                    self.bundle
                ));
            }
            (false, None) => {}
            (false, Some(_)) => {
                return Err(format!(
                    "signed_cef_runtime is not permitted for bundle {:?}",
                    self.bundle
                ));
            }
        }
        Ok(())
    }
}

/// Location of the verified signed archive in the signing node's JetStream out-bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputObjectRef {
    /// JetStream object store bucket (`<prefix>-out-<node>`).
    pub bucket: String,
    /// Hub-selected object key inside `bucket`.
    pub object: ObjectKey,
}

/// Small typed receipt returned by [`crate::action::MACOS_APP_SIGN`] after verification and upload
/// of a signed macOS `.app` ZIP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSignReceipt {
    /// Approved app bundle that was signed.
    pub bundle: ApprovedBundle,
    /// Verified `CFBundleIdentifier` and signed CodeDirectory identifier.
    pub bundle_id: String,
    /// Verified Apple Developer ID TeamIdentifier (`9SVJ4SYB9B`).
    pub team_id: String,
    /// Nested helpers signed and verified, in deterministic signing order.
    pub signed_helpers: Vec<ApprovedHelper>,
    /// Verified signed standalone CEF runtime binding matched against `Info.plist`. Required for
    /// [`ApprovedBundle::ConnGpui`]; must be omitted (`None`) for [`ApprovedBundle::Station`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_cef_runtime: Option<SignedCefRuntimeBinding>,
    /// Final signed ZIP SHA-256 digest (lowercase hex).
    pub sha256: Sha256Hex,
    /// Final signed ZIP size in bytes.
    pub bytes: u64,
    /// Out-bucket reference where the final signed ZIP was stored.
    pub output: OutputObjectRef,
}

impl AppSignReceipt {
    /// Verifies this receipt matches the Hub-approved [`AppSignOrder`], static target policy,
    /// trusted team ID, exact helper set, signed CEF runtime binding (for Commander only), bounds,
    /// and expected out-bucket.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when any receipt field violates the sent order or
    /// static signing policy.
    pub fn validate_against(
        &self,
        order: &AppSignOrder,
        expected_out_bucket: &str,
    ) -> Result<(), String> {
        if self.bundle != order.bundle {
            return Err(format!(
                "receipt bundle {:?} does not match approved bundle {:?}",
                self.bundle, order.bundle
            ));
        }
        if self.bundle_id != order.expected_bundle_id
            || !order.bundle.accepts_bundle_id(&self.bundle_id)
        {
            return Err("receipt bundle_id does not match the ordered app identity".into());
        }
        if self.team_id != TRUSTED_TEAM_ID {
            return Err(format!(
                "receipt team_id {:?} does not match trusted team {TRUSTED_TEAM_ID:?}",
                self.team_id
            ));
        }
        let requested = order.bundle.helper_layout(&order.helpers)?;
        if order.bundle.helper_layout(&self.signed_helpers)? != requested {
            return Err("receipt signed_helpers do not match approved helpers".into());
        }
        match (
            order.bundle.requires_signed_cef_runtime(),
            &order.signed_cef_runtime,
            &self.signed_cef_runtime,
        ) {
            (true, Some(expected_cef), Some(got_cef)) => {
                got_cef.validate()?;
                if got_cef != expected_cef {
                    return Err(
                        "receipt signed_cef_runtime does not match Hub-approved binding".into(),
                    );
                }
            }
            (true, None, _) => {
                return Err(format!(
                    "order missing required signed_cef_runtime for bundle {:?}",
                    order.bundle
                ));
            }
            (true, Some(_), None) => {
                return Err(format!(
                    "receipt missing required signed_cef_runtime for bundle {:?}",
                    order.bundle
                ));
            }
            (false, None, None) => {}
            (false, Some(_), _) => {
                return Err(format!(
                    "order carries disallowed signed_cef_runtime for bundle {:?}",
                    order.bundle
                ));
            }
            (false, None, Some(_)) => {
                return Err(format!(
                    "receipt carries disallowed signed_cef_runtime for bundle {:?}",
                    order.bundle
                ));
            }
        }
        if self.bytes == 0 || self.bytes > MAX_ARCHIVE_BYTES {
            return Err(format!(
                "receipt bytes {} must be within 1..={MAX_ARCHIVE_BYTES}",
                self.bytes
            ));
        }
        if self.output.bucket != expected_out_bucket {
            return Err(format!(
                "receipt output bucket {:?} does not match expected {expected_out_bucket:?}",
                self.output.bucket
            ));
        }
        if self.output.object != order.output_object {
            return Err(format!(
                "receipt output object {:?} does not match Hub-assigned {:?}",
                self.output.object.as_str(),
                order.output_object.as_str()
            ));
        }
        Ok(())
    }
}

/// Server-approved order payload for signing one standalone arm64 executable `tar.gz` over
/// [`crate::action::MACOS_APP_SIGN`].
///
/// Rejects unknown fields so callers cannot inject paths, credentials, plists, helpers, or
/// signing flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BinarySignOrder {
    /// Approved standalone macOS arm64 binary to sign (one binary per order).
    pub binary: ApprovedBinary,
    /// Exact approved CodeDirectory identifier selected for this order.
    pub expected_identifier: String,
    /// Immutable 40-character lowercase Git commit SHA identifying the build being signed.
    pub source_commit: String,
    /// Immutable unsigned input `tar.gz` reference in the node's in-bucket.
    pub input: InputArchive,
    /// Hub-chosen output object key in the node's out-bucket.
    pub output_object: ObjectKey,
}

impl BinarySignOrder {
    /// Validates static policy invariants before downloading or executing any tool.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when the order violates the closed binary policy,
    /// source commit format, or archive size bounds.
    pub fn validate(&self) -> Result<(), String> {
        if !self
            .binary
            .identifiers()
            .contains(&self.expected_identifier.as_str())
        {
            return Err(format!(
                "expected_identifier does not match approved binary {:?}",
                self.binary
            ));
        }
        if !is_valid_source_commit(&self.source_commit) {
            return Err(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            );
        }
        if self.input.bytes == 0 || self.input.bytes > MAX_BINARY_ARCHIVE_BYTES {
            return Err(format!(
                "input.bytes {} must be within 1..={MAX_BINARY_ARCHIVE_BYTES}",
                self.input.bytes
            ));
        }
        Ok(())
    }
}

/// Small typed receipt returned by [`crate::action::MACOS_APP_SIGN`] after verifying and uploading
/// a signed standalone arm64 executable `tar.gz`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinarySignReceipt {
    /// Approved standalone binary target that was signed.
    pub binary: ApprovedBinary,
    /// Verified executable filename inside the signed `tar.gz` (`"orbit-agent"`).
    pub binary_name: String,
    /// Verified signed CodeDirectory identifier (`"dev.hardimpact.orbit-agent"`).
    pub identifier: String,
    /// Verified Apple Developer ID TeamIdentifier (`"9SVJ4SYB9B"`).
    pub team_id: String,
    /// Immutable 40-character lowercase Git commit SHA bound by the signing order.
    pub source_commit: String,
    /// Verified SHA-256 digest of the extracted signed executable binary (lowercase hex).
    pub binary_sha256: Sha256Hex,
    /// Verified size in bytes of the extracted signed executable binary.
    pub binary_bytes: u64,
    /// Final signed `tar.gz` SHA-256 digest (lowercase hex).
    pub sha256: Sha256Hex,
    /// Final signed `tar.gz` size in bytes.
    pub bytes: u64,
    /// Out-bucket reference where the final signed `tar.gz` was stored.
    pub output: OutputObjectRef,
}

impl BinarySignReceipt {
    /// Verifies this receipt matches the Hub-approved [`BinarySignOrder`], static target policy,
    /// trusted team ID, bounds, and expected out-bucket.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when any receipt field violates the sent order or
    /// static signing policy.
    pub fn validate_against(
        &self,
        order: &BinarySignOrder,
        expected_out_bucket: &str,
    ) -> Result<(), String> {
        if self.binary != order.binary {
            return Err(format!(
                "receipt binary {:?} does not match approved binary {:?}",
                self.binary, order.binary
            ));
        }
        if self.binary_name != order.binary.binary_name() {
            return Err(format!(
                "receipt binary_name {:?} does not match expected {:?}",
                self.binary_name,
                order.binary.binary_name()
            ));
        }
        if self.identifier != order.expected_identifier
            || !order
                .binary
                .identifiers()
                .contains(&self.identifier.as_str())
        {
            return Err("receipt identifier does not match the ordered binary identity".into());
        }
        if self.team_id != TRUSTED_TEAM_ID {
            return Err(format!(
                "receipt team_id {:?} does not match trusted team {TRUSTED_TEAM_ID:?}",
                self.team_id
            ));
        }
        if self.source_commit != order.source_commit {
            return Err("receipt source_commit does not match order".into());
        }
        if self.binary_bytes == 0 || self.binary_bytes > MAX_BINARY_EXTRACTED_BYTES {
            return Err(format!(
                "receipt binary_bytes {} must be within 1..={MAX_BINARY_EXTRACTED_BYTES}",
                self.binary_bytes
            ));
        }
        if self.bytes == 0 || self.bytes > MAX_BINARY_ARCHIVE_BYTES {
            return Err(format!(
                "receipt bytes {} must be within 1..={MAX_BINARY_ARCHIVE_BYTES}",
                self.bytes
            ));
        }
        if self.output.bucket != expected_out_bucket {
            return Err(format!(
                "receipt output bucket {:?} does not match expected {expected_out_bucket:?}",
                self.output.bucket
            ));
        }
        if self.output.object != order.output_object {
            return Err(format!(
                "receipt output object {:?} does not match Hub-assigned {:?}",
                self.output.object.as_str(),
                order.output_object.as_str()
            ));
        }
        Ok(())
    }
}

/// Server-approved order payload for signing one pinned standalone macOS Chromium (CEF) runtime
/// framework `.tar.bz2` -> signed `.zip` over [`crate::action::MACOS_APP_SIGN`].
///
/// Rejects unknown fields so callers cannot inject URLs, scripts, entitlements, helper lists, or
/// signing flags. On `mini`, the agent runs only its trusted embedded script from
/// `conn/apps/gpui/scripts/mini_sign_chromium_runtime.py` under `python3 -I` via root-owned
/// [`CEF_PYTHON_EXECUTABLE`] (`3.9.6`) as `primary_user`, keeping library validation enabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChromiumSignOrder {
    /// Approved standalone Chromium (CEF) runtime framework target (one framework per order).
    pub chromium: ApprovedChromium,
    /// Exact pinned upstream CEF version; must match `chromium.cef_version()`.
    pub cef_version: String,
    /// Exact pinned upstream CEF platform (`"macosarm64"`); must match `chromium.platform()`.
    pub platform: String,
    /// Expected framework code-signing identifier (`"org.cef.framework"`); must match
    /// `chromium.identifier()`.
    pub expected_identifier: String,
    /// Immutable 40-character lowercase Git commit SHA recording audit provenance of the Hub
    /// request (idempotency and retention are keyed by `cef_version` + `platform`).
    pub source_commit: String,
    /// Immutable pinned upstream `.tar.bz2` archive reference in the node's in-bucket.
    pub input: InputArchive,
    /// Hub-chosen output object key in the node's out-bucket for the single verified signed ZIP.
    pub output_object: ObjectKey,
}

impl ChromiumSignOrder {
    /// Validates static policy invariants against the compiled-in pinned upstream CEF archive
    /// digest and byte size before downloading or executing any tool.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when the order violates the closed Chromium policy,
    /// pinned upstream digest/length, or commit format.
    pub fn validate(&self) -> Result<(), String> {
        self.validate_with_upstream(
            self.chromium.upstream_sha256(),
            self.chromium.upstream_bytes(),
        )
    }

    /// Validates static Chromium policy invariants against an explicit expected upstream archive
    /// SHA-256 and byte length (used internally by [`Self::validate`] with the compiled-in pin,
    /// and by deterministic in-process tests with synthetic `.tar.bz2` fixtures).
    ///
    /// # Errors
    /// Returns a human-readable diagnostic on any static policy, metadata, or digest/size
    /// violation.
    pub fn validate_with_upstream(
        &self,
        expected_upstream_sha256: &str,
        expected_upstream_bytes: u64,
    ) -> Result<(), String> {
        if self.cef_version != self.chromium.cef_version() {
            return Err(format!(
                "cef_version {:?} does not match pinned {:?}",
                self.cef_version,
                self.chromium.cef_version()
            ));
        }
        if self.platform != self.chromium.platform() {
            return Err(format!(
                "platform {:?} does not match pinned {:?}",
                self.platform,
                self.chromium.platform()
            ));
        }
        let want_id = self.chromium.identifier();
        if self.expected_identifier != want_id {
            return Err(format!(
                "expected_identifier does not match approved chromium target {:?} ({want_id})",
                self.chromium
            ));
        }
        if !is_valid_source_commit(&self.source_commit) {
            return Err(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            );
        }
        if expected_upstream_bytes == 0 || expected_upstream_bytes > MAX_CEF_UPSTREAM_BYTES {
            return Err(format!(
                "expected upstream bytes {expected_upstream_bytes} must be within 1..={MAX_CEF_UPSTREAM_BYTES}"
            ));
        }
        if self.input.bytes == 0 || self.input.bytes > MAX_CEF_UPSTREAM_BYTES {
            return Err(format!(
                "input.bytes {} must be within 1..={MAX_CEF_UPSTREAM_BYTES}",
                self.input.bytes
            ));
        }
        if self.input.bytes != expected_upstream_bytes {
            return Err(format!(
                "input.bytes {} does not match pinned upstream size {expected_upstream_bytes}",
                self.input.bytes
            ));
        }
        if self.input.sha256.as_str() != expected_upstream_sha256 {
            return Err(format!(
                "input.sha256 {} does not match pinned upstream SHA-256 {expected_upstream_sha256}",
                self.input.sha256
            ));
        }
        Ok(())
    }
}

/// Small typed receipt returned by [`crate::action::MACOS_APP_SIGN`] after verifying and uploading
/// a signed standalone Chromium (CEF) runtime framework ZIP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChromiumSignReceipt {
    /// Approved standalone Chromium runtime framework target that was signed.
    pub chromium: ApprovedChromium,
    /// Verified pinned CEF version string.
    pub cef_version: String,
    /// Verified pinned CEF platform (`"macosarm64"`).
    pub platform: String,
    /// Verified top-level ZIP root directory
    /// (`"conn-cef-156.0.26+g8ea0c73+chromium-156.0.8078.88-macosarm64"`).
    pub package_root_name: String,
    /// Verified framework directory name (`"Chromium Embedded Framework.framework"`).
    pub framework_name: String,
    /// Verified outer signed CodeDirectory identifier (`"org.cef.framework"`).
    pub identifier: String,
    /// Verified Apple Developer ID TeamIdentifier (`"9SVJ4SYB9B"`).
    pub team_id: String,
    /// Verified signed native Mach-O identifiers inside the framework, in deterministic inside-out
    /// signing order.
    pub signed_identifiers: Vec<String>,
    /// Verified pinned upstream `.tar.bz2` SHA-256 digest (lowercase hex).
    pub upstream_sha256: Sha256Hex,
    /// Final signed framework ZIP SHA-256 digest (lowercase hex).
    pub sha256: Sha256Hex,
    /// Final signed framework ZIP size in bytes.
    pub bytes: u64,
    /// Out-bucket reference where the final signed framework ZIP was stored.
    pub output: OutputObjectRef,
}

impl ChromiumSignReceipt {
    /// Verifies this receipt matches the Hub-approved [`ChromiumSignOrder`], compiled-in pinned
    /// upstream digest, static target policy, trusted team ID, bounds, and expected out-bucket.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when any receipt field violates the sent order or
    /// static signing policy.
    pub fn validate_against(
        &self,
        order: &ChromiumSignOrder,
        expected_out_bucket: &str,
    ) -> Result<(), String> {
        self.validate_against_with_upstream(
            order,
            expected_out_bucket,
            order.chromium.upstream_sha256(),
        )
    }

    /// Verifies this receipt against `order` and an explicit expected upstream SHA-256 (used
    /// internally by [`Self::validate_against`] with the compiled-in pin, and by deterministic
    /// in-process tests with synthetic `.tar.bz2` fixtures).
    ///
    /// # Errors
    /// Returns a human-readable diagnostic on any receipt mismatch.
    pub fn validate_against_with_upstream(
        &self,
        order: &ChromiumSignOrder,
        expected_out_bucket: &str,
        expected_upstream_sha256: &str,
    ) -> Result<(), String> {
        if self.chromium != order.chromium {
            return Err(format!(
                "receipt chromium {:?} does not match approved {:?}",
                self.chromium, order.chromium
            ));
        }
        if self.cef_version != order.chromium.cef_version() {
            return Err(format!(
                "receipt cef_version {:?} does not match pinned {:?}",
                self.cef_version,
                order.chromium.cef_version()
            ));
        }
        if self.platform != order.chromium.platform() {
            return Err(format!(
                "receipt platform {:?} does not match pinned {:?}",
                self.platform,
                order.chromium.platform()
            ));
        }
        if self.package_root_name != order.chromium.package_root_name() {
            return Err(format!(
                "receipt package_root_name {:?} does not match expected {:?}",
                self.package_root_name,
                order.chromium.package_root_name()
            ));
        }
        if self.framework_name != order.chromium.framework_name() {
            return Err(format!(
                "receipt framework_name {:?} does not match expected {:?}",
                self.framework_name,
                order.chromium.framework_name()
            ));
        }
        if self.identifier != order.chromium.identifier() {
            return Err(format!(
                "receipt identifier {:?} does not match expected {:?}",
                self.identifier,
                order.chromium.identifier()
            ));
        }
        if self.team_id != TRUSTED_TEAM_ID {
            return Err(format!(
                "receipt team_id {:?} does not match trusted team {TRUSTED_TEAM_ID:?}",
                self.team_id
            ));
        }
        let expected_ids: Vec<&str> = order.chromium.signed_identifiers().to_vec();
        let got_ids: Vec<&str> = self.signed_identifiers.iter().map(String::as_str).collect();
        if got_ids != expected_ids {
            return Err(format!(
                "receipt signed_identifiers {got_ids:?} do not match expected {expected_ids:?}"
            ));
        }
        if self.upstream_sha256 != order.input.sha256
            || self.upstream_sha256.as_str() != expected_upstream_sha256
        {
            return Err(format!(
                "receipt upstream_sha256 {} does not match pinned upstream SHA-256 {expected_upstream_sha256}",
                self.upstream_sha256
            ));
        }
        if self.bytes == 0 || self.bytes > MAX_CEF_SIGNED_ZIP_BYTES {
            return Err(format!(
                "receipt bytes {} must be within 1..={MAX_CEF_SIGNED_ZIP_BYTES}",
                self.bytes
            ));
        }
        if self.output.bucket != expected_out_bucket {
            return Err(format!(
                "receipt output bucket {:?} does not match expected {expected_out_bucket:?}",
                self.output.bucket
            ));
        }
        if self.output.object != order.output_object {
            return Err(format!(
                "receipt output object {:?} does not match Hub-assigned {:?}",
                self.output.object.as_str(),
                order.output_object.as_str()
            ));
        }
        Ok(())
    }
}

/// Closed union of sealed signing orders carried by [`crate::action::MACOS_APP_SIGN`].
///
/// - [`SignOrder::App`] preserves the exact existing flat [`AppSignOrder`] wire format (keyed by
///   `"bundle"`, zero wire changes for Station).
/// - [`SignOrder::Binary`] carries a flat [`BinarySignOrder`] (keyed by `"binary"`).
/// - [`SignOrder::Chromium`] carries a flat [`ChromiumSignOrder`] (keyed by `"chromium"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignOrder {
    /// macOS `.app` bundle ZIP signing order.
    App(AppSignOrder),
    /// Standalone arm64 macOS executable `tar.gz` signing order.
    Binary(BinarySignOrder),
    /// Standalone arm64 macOS Chromium (CEF) runtime framework `.tar.bz2` -> `.zip` signing order.
    Chromium(ChromiumSignOrder),
}

impl SignOrder {
    /// Validates static policy invariants for whichever signing target this order selects.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic on static policy or metadata violations.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::App(order) => order.validate(),
            Self::Binary(order) => order.validate(),
            Self::Chromium(order) => order.validate(),
        }
    }
}

impl Serialize for SignOrder {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::App(order) => order.serialize(serializer),
            Self::Binary(order) => order.serialize(serializer),
            Self::Chromium(order) => order.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for SignOrder {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let Some(map) = value.as_object() else {
            return Err(de::Error::custom("signing order must be a JSON object"));
        };
        let has_bundle = map.contains_key("bundle");
        let has_binary = map.contains_key("binary");
        let has_chromium = map.contains_key("chromium");
        match (has_bundle, has_binary, has_chromium) {
            (true, false, false) => serde_json::from_value(value)
                .map(Self::App)
                .map_err(de::Error::custom),
            (false, true, false) => serde_json::from_value(value)
                .map(Self::Binary)
                .map_err(de::Error::custom),
            (false, false, true) => serde_json::from_value(value)
                .map(Self::Chromium)
                .map_err(de::Error::custom),
            (false, false, false) => Err(de::Error::custom(
                "signing order must specify one of bundle, binary, or chromium",
            )),
            _ => Err(de::Error::custom(
                "signing order must specify exactly one of bundle, binary, or chromium",
            )),
        }
    }
}

/// Closed union of typed receipts returned by [`crate::action::MACOS_APP_SIGN`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignReceipt {
    /// Receipt for a signed macOS `.app` bundle ZIP.
    App(AppSignReceipt),
    /// Receipt for a signed standalone arm64 executable `tar.gz`.
    Binary(BinarySignReceipt),
    /// Receipt for a signed standalone arm64 Chromium (CEF) runtime framework ZIP.
    Chromium(ChromiumSignReceipt),
}

impl Serialize for SignReceipt {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::App(receipt) => receipt.serialize(serializer),
            Self::Binary(receipt) => receipt.serialize(serializer),
            Self::Chromium(receipt) => receipt.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for SignReceipt {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let Some(map) = value.as_object() else {
            return Err(de::Error::custom("signing receipt must be a JSON object"));
        };
        let has_bundle = map.contains_key("bundle");
        let has_binary = map.contains_key("binary");
        let has_chromium = map.contains_key("chromium");
        match (has_bundle, has_binary, has_chromium) {
            (true, false, false) => serde_json::from_value(value)
                .map(Self::App)
                .map_err(de::Error::custom),
            (false, true, false) => serde_json::from_value(value)
                .map(Self::Binary)
                .map_err(de::Error::custom),
            (false, false, true) => serde_json::from_value(value)
                .map(Self::Chromium)
                .map_err(de::Error::custom),
            (false, false, false) => Err(de::Error::custom(
                "signing receipt must specify one of bundle, binary, or chromium",
            )),
            _ => Err(de::Error::custom(
                "signing receipt must specify exactly one of bundle, binary, or chromium",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SAMPLE_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SAMPLE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn sample_signed_cef_binding() -> SignedCefRuntimeBinding {
        SignedCefRuntimeBinding::for_pinned(
            Sha256Hex::parse(SAMPLE_SHA).expect("valid sha"),
            148_000_000,
        )
        .expect("valid signed CEF binding")
    }

    fn station_order() -> AppSignOrder {
        AppSignOrder {
            bundle: ApprovedBundle::Station,
            helpers: vec![ApprovedHelper::FactoryPortal],
            expected_bundle_id: "com.nckrtl.conn-server".into(),
            release_version: "1.2.3".into(),
            source_commit: SAMPLE_COMMIT.into(),
            signed_cef_runtime: None,
            input: InputArchive {
                object: ObjectKey::parse("sign-in-00000001").expect("valid key"),
                sha256: Sha256Hex::parse(SAMPLE_SHA).expect("valid sha"),
                bytes: 4096,
            },
            output_object: ObjectKey::parse("sign-out-0000001").expect("valid key"),
        }
    }

    fn commander_order() -> AppSignOrder {
        AppSignOrder {
            bundle: ApprovedBundle::ConnGpui,
            helpers: commander_helpers(),
            expected_bundle_id: "com.nckrtl.conn".into(),
            release_version: "0.2.0-rc.1".into(),
            signed_cef_runtime: Some(sample_signed_cef_binding()),
            ..station_order()
        }
    }

    fn commander_helpers() -> Vec<ApprovedHelper> {
        vec![
            ApprovedHelper::ConnBrowserPanel,
            ApprovedHelper::ConnDatabaseHelper,
            ApprovedHelper::ConnCefHelper,
            ApprovedHelper::ConnCefRenderer,
        ]
    }

    #[cfg(feature = "macos-signing-plist")]
    #[test]
    fn remote_control_launch_agents_bind_the_installer_commands() {
        use RemoteControlLaunchAgent::{Helper, Service};
        let service = include_str!(
            "../../../apps/remote-control/resources/dev.hardimpact.orbit.remote-control.plist"
        );
        let helper = include_str!(
            "../../../apps/remote-control/macos/Resources/dev.hardimpact.orbit.remote-control.helper.plist"
        );
        for (role, xml, id) in [
            (Service, service, ApprovedBundle::RemoteControl.bundle_id()),
            (
                Helper,
                helper,
                ApprovedHelper::RemoteControlHelper.identifier(),
            ),
        ] {
            assert!(role.accepts(xml.as_bytes()));
            let wrong_label = xml.replacen(id, "com.nckrtl.conn-screen", 1);
            let wrong_association =
                xml.replace(id, "com.nckrtl.conn-screen")
                    .replacen("com.nckrtl.conn-screen", id, 1);
            for bad in [
                wrong_label,
                wrong_association,
                xml.replace(
                    "<key>Label</key>",
                    "<key>Program</key><string>/tmp/ConnScreen</string><key>Label</key>",
                ),
                xml.replace(
                    "<key>Label</key>",
                    "<key>Label</key><string>duplicate</string><key>Label</key>",
                ),
            ] {
                assert!(!role.accepts(bad.as_bytes()));
            }
        }
        assert!(
            !Helper.accepts(
                helper
                    .replace("__APP_PATH__", "&#95;_APP_PATH__")
                    .as_bytes()
            )
        );
        assert!(
            !Service.accepts(
                service
                    .replace("__EXECUTABLE_PATH__", "conn-server")
                    .as_bytes()
            )
        );
        assert!(
            !Helper.accepts(
                helper
                    .replace("orbit-remote-control-helper", "ConnScreen")
                    .as_bytes()
            )
        );
    }

    #[test]
    fn desktop_identity_binds_root_executable_and_all_four_helper_layouts() {
        let bundle = ApprovedBundle::ConnGpui;
        for (root, id, exe, host) in [
            (
                "Commander.app",
                "com.nckrtl.conn",
                "conn-app",
                "Commander CEF Host.app",
            ),
            (
                "Conn GPUI.app",
                "com.nckrtl.conn",
                "conn-app",
                "Commander CEF Host.app",
            ),
            (
                "Conn.app",
                "dev.hardimpact.conn",
                "conn",
                "Conn CEF Host.app",
            ),
        ] {
            for &layout in bundle.helper_layouts() {
                let identity = bundle.identity(root, id, exe, layout).unwrap();
                assert_eq!(
                    identity.main_executable_path(),
                    format!("Contents/MacOS/{exe}")
                );
                assert_eq!(identity.helper_layouts(), bundle.helper_layouts());
                let mut signed = Vec::new();
                for &role in layout {
                    let helper = identity.helper(role).unwrap();
                    signed.push((helper.relative_path, helper.identifier));
                    let leaf = role.relative_path().rsplit('/').next().unwrap();
                    let suffix = leaf.strip_prefix("conn-").unwrap();
                    assert_eq!(helper.identifier, format!("{id}.{suffix}"));
                    let nested = matches!(
                        role,
                        ApprovedHelper::ConnCefHost
                            | ApprovedHelper::ConnCefHostHelper
                            | ApprovedHelper::ConnCefHostRenderer
                    );
                    let prefix = if nested {
                        format!("Contents/Helpers/{host}/")
                    } else {
                        String::new()
                    };
                    assert_eq!(
                        helper.relative_path,
                        format!("{prefix}Contents/MacOS/{leaf}")
                    );
                    assert_eq!(
                        helper.nested_bundle_path.or(helper.containing_bundle_path),
                        nested.then(|| prefix.trim_end_matches('/'))
                    );
                }
                assert_eq!(identity.signed_helper_layout(&signed), Some(layout));
                if exe == "conn" {
                    signed[0].1 = "com.nckrtl.conn.browser-panel";
                    assert!(identity.signed_helper_layout(&signed).is_none());
                }
                let other = if exe == "conn" {
                    ("com.nckrtl.conn", "conn-app")
                } else {
                    ("dev.hardimpact.conn", "conn")
                };
                assert!(bundle.identity(root, other.0, exe, layout).is_none());
                assert!(bundle.identity(root, id, other.1, layout).is_none());
                assert!(bundle.identity(root, other.0, other.1, layout).is_none());
            }
        }
    }

    #[test]
    fn station_and_menu_bar_accept_only_complete_identities() {
        for id in ["com.nckrtl.conn-server", "dev.hardimpact.conn.server"] {
            for helpers in [vec![ApprovedHelper::FactoryPortal], vec![]] {
                let order = AppSignOrder {
                    expected_bundle_id: id.into(),
                    helpers,
                    ..station_order()
                };
                order.validate().unwrap();
                assert!(
                    order
                        .bundle
                        .identity("Conn Server.app", id, "conn-server", &order.helpers)
                        .is_some()
                );
            }
        }
        let orbit = ApprovedBundle::Orbit;
        for exe in ["OrbitApp", "Orbit"] {
            assert!(
                orbit
                    .identity("Orbit.app", "dev.hardimpact.orbit", exe, &[])
                    .is_some()
            );
        }
        assert!(
            orbit
                .identity("Orbit.app", "dev.hardimpact.orbit", "orbit-agent", &[])
                .is_none()
        );
    }

    #[test]
    fn remote_control_requires_its_own_sealed_helper() {
        let mut order = station_order();
        order.bundle = ApprovedBundle::RemoteControl;
        order.expected_bundle_id = order.bundle.bundle_id().into();
        assert!(order.validate().is_err());
        order.helpers.clear();
        assert!(order.validate().is_err());
        order.helpers.push(ApprovedHelper::RemoteControlHelper);
        order.validate().unwrap();
        assert_eq!(
            order.bundle.main_executable_path(),
            "Contents/MacOS/orbit-remote-control"
        );
        assert_eq!(
            order.helpers[0].identifier(),
            "dev.hardimpact.orbit.remote-control.helper"
        );
        assert!(order.helpers[0].is_launchd_helper_bundle());
        assert!(order.helpers[0].allowed_entitlements().is_empty());
        order.bundle = ApprovedBundle::Station;
        order.expected_bundle_id = order.bundle.bundle_id().into();
        assert!(order.validate().is_err());
        station_order().validate().unwrap();
    }

    #[test]
    fn station_and_commander_packaging_inventory_match_contract() {
        assert_eq!(
            ApprovedBundle::Station.designated_requirement(),
            r#"anchor apple generic and identifier "com.nckrtl.conn-server" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "9SVJ4SYB9B""#
        );
        assert_eq!(
            ApprovedBundle::Station.source_commit_plist_key(),
            "ConnServerCommit"
        );
        assert_eq!(
            ApprovedBundle::ConnGpui.source_commit_plist_key(),
            "OrbitSourceCommit"
        );
        assert_eq!(ApprovedBundle::Station.icon_name(), "AppIcon");
        assert_eq!(
            ApprovedBundle::Station.icon_relative_path(),
            "Contents/Resources/AppIcon.icns"
        );
        assert!(ApprovedBundle::Station.matches_icon_plist_value("AppIcon"));
        assert!(ApprovedBundle::Station.matches_icon_plist_value("AppIcon.icns"));
        assert!(!ApprovedBundle::Station.matches_icon_plist_value("Conn"));
        assert!(!ApprovedBundle::Station.matches_icon_plist_value("AppIcon.png"));
        assert!(!ApprovedBundle::Station.matches_icon_plist_value("AppIcon.icns.icns"));
        assert!(!ApprovedBundle::Station.matches_icon_plist_value(""));

        assert_eq!(ApprovedBundle::ConnGpui.icon_name(), "Conn");
        assert_eq!(
            ApprovedBundle::ConnGpui.icon_relative_path(),
            "Contents/Resources/Conn.icns"
        );
        assert!(ApprovedBundle::ConnGpui.matches_icon_plist_value("Conn"));
        assert!(ApprovedBundle::ConnGpui.matches_icon_plist_value("Conn.icns"));
        assert!(!ApprovedBundle::ConnGpui.matches_icon_plist_value("AppIcon"));
        assert!(!ApprovedBundle::ConnGpui.matches_icon_plist_value("Conn.png"));
        assert!(!ApprovedBundle::ConnGpui.matches_icon_plist_value(""));

        // Commander ships as `Commander.app`; receivers accept legacy `Conn GPUI.app` for the
        // rename transition release only, with no legacy names for any other bundle.
        assert_eq!(ApprovedBundle::ConnGpui.bundle_name(), "Commander.app");
        assert_eq!(ApprovedBundle::ConnGpui.bundle_id(), "com.nckrtl.conn");
        assert_eq!(
            ApprovedBundle::ConnGpui.transition_legacy_bundle_names(),
            &[LEGACY_CONN_GPUI_BUNDLE_NAME]
        );
        assert_eq!(LEGACY_CONN_GPUI_BUNDLE_NAME, "Conn GPUI.app");
        assert!(ApprovedBundle::ConnGpui.accepts_bundle_name("Commander.app"));
        assert!(ApprovedBundle::ConnGpui.accepts_bundle_name("Conn GPUI.app"));
        assert!(!ApprovedBundle::ConnGpui.accepts_bundle_name("Commander Dev.app"));
        assert!(ApprovedBundle::ConnGpui.accepts_bundle_name("Conn.app"));
        assert!(!ApprovedBundle::ConnGpui.accepts_bundle_name("commander.app"));
        for other in [
            ApprovedBundle::Station,
            ApprovedBundle::OrbitAgent,
            ApprovedBundle::Orbit,
        ] {
            assert!(other.transition_legacy_bundle_names().is_empty());
            assert!(other.accepts_bundle_name(other.bundle_name()));
            assert!(!other.accepts_bundle_name("Conn GPUI.app"));
            assert!(!other.accepts_bundle_name("Commander.app"));
        }

        assert_eq!(ApprovedBundle::Orbit.bundle_name(), "Orbit.app");
        assert_eq!(ApprovedBundle::Orbit.bundle_id(), "dev.hardimpact.orbit");
        assert_eq!(ApprovedBundle::Orbit.executable_name(), "OrbitApp");
        assert_eq!(
            ApprovedBundle::Orbit.main_executable_path(),
            "Contents/MacOS/OrbitApp"
        );
        assert_eq!(
            ApprovedBundle::Orbit.source_commit_plist_key(),
            "OrbitAppCommit"
        );
        assert_eq!(ApprovedBundle::Orbit.icon_name(), "Orbit");
        assert_eq!(
            ApprovedBundle::Orbit.icon_relative_path(),
            "Contents/Resources/Orbit.icns"
        );
        assert!(ApprovedBundle::Orbit.matches_icon_plist_value("Orbit"));
        assert!(ApprovedBundle::Orbit.matches_icon_plist_value("Orbit.icns"));
        assert!(!ApprovedBundle::Orbit.matches_icon_plist_value("AppIcon"));
        assert!(!ApprovedBundle::Orbit.matches_icon_plist_value("Orbit.png"));
        assert!(ApprovedBundle::Orbit.permitted_helpers().is_empty());
        assert!(ApprovedBundle::Orbit.allowed_entitlements().is_empty());
        assert!(ApprovedBundle::Orbit.is_release_signing_enabled());
        assert!(!ApprovedBundle::Orbit.requires_signed_cef_runtime());
        assert!(
            ApprovedBundle::Orbit
                .cef_distribution_plist_keys()
                .is_none()
        );
        assert_eq!(
            serde_json::to_value(ApprovedBundle::Orbit).unwrap(),
            serde_json::json!("orbit")
        );
        assert_eq!(
            ApprovedBundle::Orbit.designated_requirement(),
            r#"anchor apple generic and identifier "dev.hardimpact.orbit" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "9SVJ4SYB9B""#
        );

        let orbit_order = AppSignOrder {
            bundle: ApprovedBundle::Orbit,
            helpers: Vec::new(),
            expected_bundle_id: "dev.hardimpact.orbit".into(),
            release_version: "0.1.0".into(),
            signed_cef_runtime: None,
            ..station_order()
        };
        orbit_order.validate().expect("valid orbit signing order");

        let mut orbit_with_helper = orbit_order.clone();
        orbit_with_helper.helpers = vec![ApprovedHelper::ConnBrowserPanel];
        assert!(orbit_with_helper.validate().is_err());

        let mut orbit_with_cef = orbit_order.clone();
        orbit_with_cef.signed_cef_runtime = Some(sample_signed_cef_binding());
        assert!(orbit_with_cef.validate().is_err());

        let orbit_receipt = AppSignReceipt {
            bundle: ApprovedBundle::Orbit,
            bundle_id: "dev.hardimpact.orbit".into(),
            team_id: TRUSTED_TEAM_ID.into(),
            signed_helpers: Vec::new(),
            signed_cef_runtime: None,
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("valid sha"),
            bytes: 2_000_000,
            output: OutputObjectRef {
                bucket: "orbit-out-mini".into(),
                object: orbit_order.output_object.clone(),
            },
        };
        orbit_receipt
            .validate_against(&orbit_order, "orbit-out-mini")
            .expect("valid orbit signing receipt");

        assert!(ApprovedBundle::Station.is_release_signing_enabled());
        assert!(ApprovedBundle::ConnGpui.is_release_signing_enabled());
        assert!(!ApprovedBundle::Station.requires_signed_cef_runtime());
        assert!(ApprovedBundle::ConnGpui.requires_signed_cef_runtime());
        assert!(
            ApprovedBundle::Station
                .cef_distribution_plist_keys()
                .is_none()
        );

        // Commander packaging inventory: exactly the legacy 4 flat helpers or the nested CEF host
        // layout; only the CEF renderers get allow-jit, zero entitlements everywhere else,
        // library validation never disabled.
        assert_eq!(
            ApprovedBundle::ConnGpui.helper_layouts(),
            &[
                &[
                    ApprovedHelper::ConnBrowserPanel,
                    ApprovedHelper::ConnDatabaseHelper,
                    ApprovedHelper::ConnCefHelper,
                    ApprovedHelper::ConnCefRenderer,
                ][..],
                &[
                    ApprovedHelper::ConnBrowserPanel,
                    ApprovedHelper::ConnDatabaseHelper,
                    ApprovedHelper::ConnCefHelper,
                    ApprovedHelper::ConnCefRenderer,
                    ApprovedHelper::ConnPanelService,
                ][..],
                &[
                    ApprovedHelper::ConnBrowserPanel,
                    ApprovedHelper::ConnDatabaseHelper,
                    ApprovedHelper::ConnCefHostHelper,
                    ApprovedHelper::ConnCefHostRenderer,
                    ApprovedHelper::ConnCefHost,
                ][..],
                &[
                    ApprovedHelper::ConnBrowserPanel,
                    ApprovedHelper::ConnDatabaseHelper,
                    ApprovedHelper::ConnPanelService,
                    ApprovedHelper::ConnCefHostHelper,
                    ApprovedHelper::ConnCefHostRenderer,
                    ApprovedHelper::ConnCefHost,
                ][..],
            ]
        );
        assert_eq!(
            ApprovedBundle::ConnGpui
                .identical_presign_helper_pairs_in(COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS)
                .collect::<Vec<_>>(),
            vec![(
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
            )]
        );
        assert_eq!(
            ApprovedBundle::ConnGpui
                .identical_presign_helper_pairs_in(
                    COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS
                )
                .collect::<Vec<_>>(),
            vec![(
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
            )]
        );
        assert!(
            ApprovedBundle::ConnGpui
                .identical_presign_helper_pairs()
                .iter()
                .all(|(first, second)| *first != ApprovedHelper::ConnPanelService
                    && *second != ApprovedHelper::ConnPanelService),
            "conn-panel-service never shares pre-sign bytes with another helper"
        );
        // The panel service is an optional outer flat executable with zero entitlements.
        assert_eq!(
            ApprovedHelper::ConnPanelService.relative_path(),
            "Contents/MacOS/conn-panel-service"
        );
        assert_eq!(
            ApprovedHelper::ConnPanelService.identifier(),
            "com.nckrtl.conn.panel-service"
        );
        assert!(
            ApprovedHelper::ConnPanelService
                .allowed_entitlements()
                .is_empty()
        );
        assert_eq!(ApprovedHelper::ConnPanelService.nested_bundle_path(), None);
        assert_eq!(
            ApprovedHelper::ConnPanelService.containing_bundle_path(),
            None
        );
        assert!(!ApprovedHelper::ConnPanelService.is_launchd_helper_bundle());
        assert_eq!(
            ApprovedHelper::ConnPanelService.designated_requirement(),
            designated_requirement_for("com.nckrtl.conn.panel-service")
        );
        assert!(ApprovedHelper::ConnCefRenderer < ApprovedHelper::ConnPanelService);
        assert!(ApprovedHelper::ConnPanelService < ApprovedHelper::ConnCefHostHelper);
        assert_eq!(
            ApprovedBundle::ConnGpui
                .identical_presign_helper_pairs_in(COMMANDER_FLAT_CEF_HELPERS)
                .collect::<Vec<_>>(),
            vec![(
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
            )]
        );
        assert_eq!(
            ApprovedBundle::ConnGpui
                .identical_presign_helper_pairs_in(COMMANDER_NESTED_CEF_HOST_HELPERS)
                .collect::<Vec<_>>(),
            vec![(
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
            )]
        );
        // Inside-out signing order follows the enum order: nested CEF helpers before the host
        // bundle that seals them.
        for layout in ApprovedBundle::ConnGpui.helper_layouts() {
            let mut sorted = layout.to_vec();
            sorted.sort();
            assert_eq!(&sorted, layout, "layout listed in inside-out signing order");
        }
        assert_eq!(
            ApprovedHelper::ConnCefHost.nested_bundle_path(),
            Some("Contents/Helpers/Commander CEF Host.app")
        );
        assert_eq!(
            ApprovedHelper::ConnCefHost.relative_path(),
            "Contents/Helpers/Commander CEF Host.app/Contents/MacOS/conn-cef-host"
        );
        assert_eq!(
            ApprovedHelper::ConnCefHost.identifier(),
            "com.nckrtl.conn.cef-host"
        );
        assert!(
            ApprovedHelper::ConnCefHost
                .allowed_entitlements()
                .is_empty()
        );
        assert!(!ApprovedHelper::ConnCefHost.is_launchd_helper_bundle());
        assert_eq!(
            ApprovedHelper::ConnCefHostHelper.relative_path(),
            "Contents/Helpers/Commander CEF Host.app/Contents/MacOS/conn-cef-helper"
        );
        assert_eq!(
            ApprovedHelper::ConnCefHostHelper.identifier(),
            "com.nckrtl.conn.cef-helper"
        );
        assert!(
            ApprovedHelper::ConnCefHostHelper
                .allowed_entitlements()
                .is_empty()
        );
        assert_eq!(
            ApprovedHelper::ConnCefHostRenderer.relative_path(),
            "Contents/Helpers/Commander CEF Host.app/Contents/MacOS/conn-cef-renderer"
        );
        assert_eq!(
            ApprovedHelper::ConnCefHostRenderer.identifier(),
            "com.nckrtl.conn.cef-renderer"
        );
        assert_eq!(
            ApprovedHelper::ConnCefHostRenderer.allowed_entitlements(),
            &[ALLOW_JIT_ENTITLEMENT]
        );
        for helper in [
            ApprovedHelper::ConnCefHostHelper,
            ApprovedHelper::ConnCefHostRenderer,
        ] {
            assert_eq!(helper.nested_bundle_path(), None);
            assert_eq!(
                helper.containing_bundle_path(),
                Some(COMMANDER_CEF_HOST_BUNDLE_PATH)
            );
        }
        assert_eq!(
            ApprovedHelper::ConnCefHelper.relative_path(),
            "Contents/MacOS/conn-cef-helper"
        );
        assert_eq!(
            ApprovedHelper::ConnCefHelper.identifier(),
            "com.nckrtl.conn.cef-helper"
        );
        assert_eq!(
            ApprovedHelper::ConnCefRenderer.relative_path(),
            "Contents/MacOS/conn-cef-renderer"
        );
        assert_eq!(
            ApprovedHelper::ConnCefRenderer.identifier(),
            "com.nckrtl.conn.cef-renderer"
        );
        assert!(
            ApprovedHelper::ConnBrowserPanel
                .allowed_entitlements()
                .is_empty()
        );
        assert!(
            ApprovedHelper::ConnDatabaseHelper
                .allowed_entitlements()
                .is_empty()
        );
        assert!(
            ApprovedHelper::ConnCefHelper
                .allowed_entitlements()
                .is_empty()
        );
        assert_eq!(
            ApprovedHelper::ConnCefRenderer.allowed_entitlements(),
            &[ALLOW_JIT_ENTITLEMENT]
        );
        assert!(ApprovedBundle::ConnGpui.allowed_entitlements().is_empty());
        assert!(ApprovedBundle::Station.allowed_entitlements().is_empty());
        assert!(
            ApprovedBinary::DarwinTechnician
                .allowed_entitlements()
                .is_empty()
        );
        assert!(
            ApprovedChromium::CefFrameworkArm64
                .allowed_entitlements()
                .is_empty()
        );

        let plist_keys = ApprovedBundle::ConnGpui
            .cef_distribution_plist_keys()
            .expect("Commander pins official signed CEF distribution keys");
        assert_eq!(plist_keys.version, "OrbitCefVersion");
        assert_eq!(plist_keys.archive_sha256, "OrbitCefArchiveSha256");
        assert_eq!(plist_keys.archive_bytes, "OrbitCefArchiveBytes");
    }

    #[test]
    fn valid_orders_round_trip_and_validate() {
        let station = station_order();
        station.validate().expect("station order valid");
        let wire = serde_json::to_value(&station).expect("serialize");
        assert!(
            wire.get("signed_cef_runtime").is_none(),
            "Station wire JSON must omit signed_cef_runtime"
        );
        let back: AppSignOrder = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(back, station);

        let conn = commander_order();
        conn.validate()
            .expect("conn_gpui order valid with exact 4 helpers and signed CEF binding");
        let nested = AppSignOrder {
            helpers: COMMANDER_NESTED_CEF_HOST_HELPERS.to_vec(),
            ..commander_order()
        };
        nested
            .validate()
            .expect("conn_gpui order valid with nested CEF host layout");
        let nested_wire = serde_json::to_value(&nested).expect("serialize nested order");
        assert_eq!(
            nested_wire["helpers"],
            json!([
                "conn_browser_panel",
                "conn_database_helper",
                "conn_cef_host_helper",
                "conn_cef_host_renderer",
                "conn_cef_host"
            ])
        );
        let nested_back: AppSignOrder =
            serde_json::from_value(nested_wire).expect("deserialize nested order");
        assert_eq!(nested_back, nested);
        for (layout, wire_helpers) in [
            (
                COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS,
                json!([
                    "conn_browser_panel",
                    "conn_database_helper",
                    "conn_cef_helper",
                    "conn_cef_renderer",
                    "conn_panel_service"
                ]),
            ),
            (
                COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS,
                json!([
                    "conn_browser_panel",
                    "conn_database_helper",
                    "conn_panel_service",
                    "conn_cef_host_helper",
                    "conn_cef_host_renderer",
                    "conn_cef_host"
                ]),
            ),
        ] {
            let order = AppSignOrder {
                helpers: layout.to_vec(),
                ..commander_order()
            };
            order
                .validate()
                .expect("conn_gpui order valid with optional conn-panel-service layout");
            let wire = serde_json::to_value(&order).expect("serialize panel service order");
            assert_eq!(wire["helpers"], wire_helpers);
            let back: AppSignOrder = serde_json::from_value(wire).expect("deserialize");
            assert_eq!(back, order);
            assert_eq!(
                ApprovedBundle::ConnGpui.helper_layout(&order.helpers),
                Ok(layout)
            );
        }
        // Layout order in the order payload does not matter.
        let mut reversed = nested.clone();
        reversed.helpers.reverse();
        reversed
            .validate()
            .expect("helper order is not significant");
        let conn_wire = serde_json::to_value(&conn).expect("serialize commander");
        let cef_keys: BTreeSet<&str> = conn_wire["signed_cef_runtime"]
            .as_object()
            .expect("signed_cef_runtime object")
            .keys()
            .map(String::as_str)
            .collect();
        let expected_cef_keys: BTreeSet<&str> =
            SIGNED_CEF_RUNTIME_BINDING_FIELDS.iter().copied().collect();
        assert_eq!(cef_keys, expected_cef_keys);
        let conn_back: AppSignOrder = serde_json::from_value(conn_wire).expect("deserialize");
        assert_eq!(conn_back, conn);
    }

    #[test]
    fn signed_cef_runtime_binding_rejects_bad_version_platform_upstream_placeholder_and_bounds() {
        let valid = sample_signed_cef_binding();
        valid.validate().expect("valid pinned binding");
        assert_eq!(
            valid.signed_release_url().as_deref(),
            Some(CEF_SIGNED_RELEASE_URL)
        );

        let mut bad_ver = valid.clone();
        bad_ver.cef_version = "156.0.99".into();
        assert!(bad_ver.validate().is_err());

        let mut bad_plat = valid.clone();
        bad_plat.platform = "macosx64".into();
        assert!(bad_plat.validate().is_err());

        let mut upstream = valid.clone();
        upstream.archive_sha256 = Sha256Hex::parse(CEF_UPSTREAM_SHA256).expect("sha");
        assert!(
            upstream.validate().is_err(),
            "unsigned upstream tarball digest must be rejected"
        );

        for ch in ['0', 'f', 'a'] {
            let mut placeholder = valid.clone();
            placeholder.archive_sha256 = Sha256Hex::parse(&ch.to_string().repeat(64)).expect("hex");
            assert!(
                placeholder.validate().is_err(),
                "uniform placeholder digest {ch}x64 must be rejected"
            );
        }

        for bad_bytes in [
            0,
            CEF_UPSTREAM_BYTES,
            MIN_CEF_SIGNED_ZIP_BYTES - 1,
            MAX_CEF_SIGNED_ZIP_BYTES + 1,
        ] {
            let mut bad_size = valid.clone();
            bad_size.archive_bytes = bad_bytes;
            assert!(
                bad_size.validate().is_err(),
                "out-of-bounds signed ZIP size {bad_bytes} must be rejected"
            );
        }

        // Exact inclusive boundary values match existing signing/download bounds.
        SignedCefRuntimeBinding::for_pinned(valid.archive_sha256.clone(), MIN_CEF_SIGNED_ZIP_BYTES)
            .expect("MIN_CEF_SIGNED_ZIP_BYTES allowed");
        SignedCefRuntimeBinding::for_pinned(valid.archive_sha256.clone(), MAX_CEF_SIGNED_ZIP_BYTES)
            .expect("MAX_CEF_SIGNED_ZIP_BYTES allowed");

        // Unknown fields on SignedCefRuntimeBinding are denied.
        let mut wire = serde_json::to_value(&valid).expect("serialize");
        wire["url"] = json!("https://evil.test/cef.zip");
        assert!(serde_json::from_value::<SignedCefRuntimeBinding>(wire).is_err());

        // Commander order without signed_cef_runtime is rejected; Station order with one is rejected.
        let mut missing_cef = commander_order();
        missing_cef.signed_cef_runtime = None;
        assert!(missing_cef.validate().is_err());

        let mut station_with_cef = station_order();
        station_with_cef.signed_cef_runtime = Some(valid);
        assert!(station_with_cef.validate().is_err());
    }

    #[test]
    fn rejects_mismatched_bundle_id_bad_release_metadata_incomplete_or_duplicate_helpers_and_bad_sizes()
     {
        let mut wrong_id = station_order();
        wrong_id.expected_bundle_id = "com.nckrtl.conn".into();
        assert!(wrong_id.validate().is_err());

        for bad_version in ["", "1.2", "01.2.3", "1.2.3-", "1.2.3+meta", "v1.2.3"] {
            let mut order = station_order();
            order.release_version = bad_version.into();
            assert!(order.validate().is_err(), "bad version {bad_version:?}");
        }

        for bad_commit in [
            "",
            "abc1234",
            "0123456789ABCDEF0123456789abcdef01234567",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            let mut order = station_order();
            order.source_commit = bad_commit.into();
            assert!(order.validate().is_err(), "bad commit {bad_commit:?}");
        }

        let mut bad_helper = station_order();
        bad_helper.helpers = vec![ApprovedHelper::ConnBrowserPanel];
        assert!(bad_helper.validate().is_err());

        // Commander MUST carry exactly one approved layout; missing, extra, or mixed helpers are
        // rejected.
        for incomplete in [
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHost,
            ],
            // Mixed: flat CEF helpers plus the nested host.
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
                ApprovedHelper::ConnCefHost,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
                ApprovedHelper::ConnCefHost,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefHostRenderer,
                ApprovedHelper::ConnCefHost,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
                ApprovedHelper::FactoryPortal,
            ],
            vec![],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
            ],
            vec![
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
            ],
            // conn-panel-service alone, or with an incomplete or mixed layout.
            vec![ApprovedHelper::ConnPanelService],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnPanelService,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnPanelService,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnPanelService,
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
                ApprovedHelper::ConnPanelService,
                ApprovedHelper::ConnCefHostHelper,
                ApprovedHelper::ConnCefHostRenderer,
                ApprovedHelper::ConnCefHost,
            ],
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
                ApprovedHelper::ConnPanelService,
                ApprovedHelper::FactoryPortal,
            ],
        ] {
            let order = AppSignOrder {
                helpers: incomplete.clone(),
                ..commander_order()
            };
            assert!(
                order.validate().is_err(),
                "incomplete Commander helpers {incomplete:?} must be rejected"
            );
        }

        let dup_helper = AppSignOrder {
            bundle: ApprovedBundle::ConnGpui,
            helpers: vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
                ApprovedHelper::ConnCefRenderer,
            ],
            expected_bundle_id: "com.nckrtl.conn".into(),
            ..station_order()
        };
        assert!(dup_helper.validate().is_err());
        let dup_panel_service = AppSignOrder {
            helpers: vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnCefHelper,
                ApprovedHelper::ConnCefRenderer,
                ApprovedHelper::ConnPanelService,
                ApprovedHelper::ConnPanelService,
            ],
            ..commander_order()
        };
        assert!(dup_panel_service.validate().is_err());
        let station_panel_service = AppSignOrder {
            helpers: vec![
                ApprovedHelper::FactoryPortal,
                ApprovedHelper::ConnPanelService,
            ],
            ..station_order()
        };
        assert!(station_panel_service.validate().is_err());

        let mut zero_bytes = station_order();
        zero_bytes.input.bytes = 0;
        assert!(zero_bytes.validate().is_err());

        let mut too_large = station_order();
        too_large.input.bytes = MAX_ARCHIVE_BYTES + 1;
        assert!(too_large.validate().is_err());
    }

    #[test]
    fn rejects_out_of_scope_bundles_unknown_fields_bad_digests_and_bad_object_keys() {
        for out_of_scope in ["conn", "polar"] {
            let wire = json!({
                "bundle": out_of_scope,
                "expected_bundle_id": "com.nckrtl.conn",
                "release_version": "1.0.0",
                "source_commit": SAMPLE_COMMIT,
                "input": {
                    "object": "sign-in-00000001",
                    "sha256": SAMPLE_SHA,
                    "bytes": 100
                },
                "output_object": "sign-out-0000001"
            });
            assert!(
                serde_json::from_value::<AppSignOrder>(wire).is_err(),
                "bundle {out_of_scope} must be rejected"
            );
        }

        let unknown_field = json!({
            "bundle": "station",
            "expected_bundle_id": "com.nckrtl.conn-server",
            "release_version": "1.2.3",
            "source_commit": SAMPLE_COMMIT,
            "input": {
                "object": "sign-in-00000001",
                "sha256": SAMPLE_SHA,
                "bytes": 100
            },
            "output_object": "sign-out-0000001",
            "signing_flags": "--entitlements /tmp/evil.plist"
        });
        assert!(serde_json::from_value::<AppSignOrder>(unknown_field).is_err());

        let missing_metadata = json!({
            "bundle": "station",
            "expected_bundle_id": "com.nckrtl.conn-server",
            "input": {
                "object": "sign-in-00000001",
                "sha256": SAMPLE_SHA,
                "bytes": 100
            },
            "output_object": "sign-out-0000001"
        });
        assert!(serde_json::from_value::<AppSignOrder>(missing_metadata).is_err());

        assert!(Sha256Hex::parse("abc").is_none());
        assert!(Sha256Hex::parse(&"g".repeat(64)).is_none());
        assert_eq!(
            Sha256Hex::parse(&SAMPLE_SHA.to_ascii_uppercase())
                .expect("uppercase hex normalized")
                .as_str(),
            SAMPLE_SHA
        );

        assert!(ObjectKey::parse("short").is_none());
        assert!(ObjectKey::parse("../escape-key").is_none());
        assert!(ObjectKey::parse("bad.dot.token").is_none());
        assert!(ObjectKey::parse("valid_key-01").is_some());
    }

    #[test]
    fn receipt_round_trips() {
        let order = station_order();
        let receipt = AppSignReceipt {
            bundle: ApprovedBundle::Station,
            bundle_id: "com.nckrtl.conn-server".into(),
            team_id: TRUSTED_TEAM_ID.into(),
            signed_helpers: vec![ApprovedHelper::FactoryPortal],
            signed_cef_runtime: None,
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
            bytes: 123_456,
            output: OutputObjectRef {
                bucket: "orbit-out-mini".into(),
                object: ObjectKey::parse("sign-out-0000001").expect("key"),
            },
        };
        receipt
            .validate_against(&order, "orbit-out-mini")
            .expect("station receipt validates");
        let wire = serde_json::to_value(&receipt).expect("serialize");
        assert!(
            wire.get("signed_cef_runtime").is_none(),
            "Station receipt wire JSON must omit signed_cef_runtime"
        );
        let station_keys: BTreeSet<&str> = wire
            .as_object()
            .expect("receipt object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            station_keys,
            APP_RECEIPT_FIELDS.iter().copied().collect::<BTreeSet<_>>()
        );
        let back: AppSignReceipt = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(back, receipt);

        // Station receipt carrying signed_cef_runtime is rejected.
        let mut bad_station_receipt = receipt;
        bad_station_receipt.signed_cef_runtime = Some(sample_signed_cef_binding());
        assert!(
            bad_station_receipt
                .validate_against(&order, "orbit-out-mini")
                .is_err()
        );

        // Commander receipt requires matching signed_cef_runtime.
        let cmd_order = commander_order();
        let cmd_receipt = AppSignReceipt {
            bundle: ApprovedBundle::ConnGpui,
            bundle_id: "com.nckrtl.conn".into(),
            team_id: TRUSTED_TEAM_ID.into(),
            signed_helpers: commander_helpers(),
            signed_cef_runtime: Some(sample_signed_cef_binding()),
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
            bytes: 234_567,
            output: OutputObjectRef {
                bucket: "orbit-out-mini".into(),
                object: cmd_order.output_object.clone(),
            },
        };
        cmd_receipt
            .validate_against(&cmd_order, "orbit-out-mini")
            .expect("commander receipt validates");
        let cmd_wire = serde_json::to_value(&cmd_receipt).expect("serialize commander receipt");
        let cmd_keys: BTreeSet<&str> = cmd_wire
            .as_object()
            .expect("commander receipt object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            cmd_keys,
            COMMANDER_APP_RECEIPT_FIELDS
                .iter()
                .copied()
                .collect::<BTreeSet<_>>()
        );
        let cmd_back: AppSignReceipt =
            serde_json::from_value(cmd_wire).expect("deserialize commander receipt");
        assert_eq!(cmd_back, cmd_receipt);

        // Nested CEF host receipts validate only against a nested order, never across layouts.
        let nested_order = AppSignOrder {
            helpers: COMMANDER_NESTED_CEF_HOST_HELPERS.to_vec(),
            ..cmd_order.clone()
        };
        let nested_receipt = AppSignReceipt {
            signed_helpers: COMMANDER_NESTED_CEF_HOST_HELPERS.to_vec(),
            ..cmd_receipt.clone()
        };
        nested_receipt
            .validate_against(&nested_order, "orbit-out-mini")
            .expect("nested CEF host receipt validates");
        assert!(
            nested_receipt
                .validate_against(&cmd_order, "orbit-out-mini")
                .is_err()
        );
        assert!(
            cmd_receipt
                .validate_against(&nested_order, "orbit-out-mini")
                .is_err()
        );
        // Receipts bind exactly one of the four Commander layouts: each validates only against an
        // order for the same layout, so a receipt that adds or drops conn-panel-service is refused.
        let layouts = ApprovedBundle::ConnGpui.helper_layouts();
        for &order_layout in layouts {
            let order = AppSignOrder {
                helpers: order_layout.to_vec(),
                ..cmd_order.clone()
            };
            for &receipt_layout in layouts {
                let receipt = AppSignReceipt {
                    signed_helpers: receipt_layout.to_vec(),
                    ..cmd_receipt.clone()
                };
                assert_eq!(
                    receipt.validate_against(&order, "orbit-out-mini").is_ok(),
                    order_layout == receipt_layout,
                    "receipt {receipt_layout:?} against order {order_layout:?}"
                );
            }
        }
        let mixed_order = AppSignOrder {
            helpers: [COMMANDER_FLAT_CEF_HELPERS, &[ApprovedHelper::ConnCefHost]].concat(),
            ..cmd_order.clone()
        };
        assert!(mixed_order.validate().is_err());

        let mut missing_cmd_cef = cmd_receipt.clone();
        missing_cmd_cef.signed_cef_runtime = None;
        assert!(
            missing_cmd_cef
                .validate_against(&cmd_order, "orbit-out-mini")
                .is_err()
        );

        let mut wrong_cmd_cef = cmd_receipt;
        wrong_cmd_cef.signed_cef_runtime = Some(
            SignedCefRuntimeBinding::for_pinned(
                Sha256Hex::parse(
                    "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210",
                )
                .expect("sha"),
                148_000_000,
            )
            .expect("binding"),
        );
        assert!(
            wrong_cmd_cef
                .validate_against(&cmd_order, "orbit-out-mini")
                .is_err()
        );
    }

    fn darwin_technician_order() -> BinarySignOrder {
        BinarySignOrder {
            binary: ApprovedBinary::DarwinTechnician,
            expected_identifier: ORBIT_AGENT_IDENTIFIER.into(),
            source_commit: SAMPLE_COMMIT.into(),
            input: InputArchive {
                object: ObjectKey::parse("sign-in-00000002").expect("valid key"),
                sha256: Sha256Hex::parse(SAMPLE_SHA).expect("valid sha"),
                bytes: 8192,
            },
            output_object: ObjectKey::parse("sign-out-0000002").expect("valid key"),
        }
    }

    fn chromium_order() -> ChromiumSignOrder {
        ChromiumSignOrder {
            chromium: ApprovedChromium::CefFrameworkArm64,
            cef_version: CEF_VERSION.into(),
            platform: CEF_PLATFORM.into(),
            expected_identifier: CEF_FRAMEWORK_IDENTIFIER.into(),
            source_commit: SAMPLE_COMMIT.into(),
            input: InputArchive {
                object: ObjectKey::parse("sign-in-00000003").expect("valid key"),
                sha256: Sha256Hex::parse(CEF_UPSTREAM_SHA256).expect("pinned sha"),
                bytes: CEF_UPSTREAM_BYTES,
            },
            output_object: ObjectKey::parse("sign-out-0000003").expect("valid key"),
        }
    }

    #[test]
    fn darwin_technician_policy_and_designated_requirement_match_contract() {
        assert_eq!(
            ApprovedBinary::DarwinTechnician.binary_name(),
            "orbit-agent"
        );
        assert_eq!(
            ApprovedBinary::DarwinTechnician.identifier(),
            "dev.hardimpact.orbit-agent"
        );
        assert!(ApprovedBinary::DarwinTechnician.is_release_signing_enabled());
        assert_eq!(
            ApprovedBinary::DarwinTechnician.designated_requirement(),
            r#"anchor apple generic and identifier "dev.hardimpact.orbit-agent" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "9SVJ4SYB9B""#
        );
    }

    #[test]
    fn chromium_policy_constants_and_static_release_url_match_contract() {
        let target = ApprovedChromium::CefFrameworkArm64;
        assert_eq!(target.cef_version(), CEF_VERSION);
        assert_eq!(target.platform(), CEF_PLATFORM);
        assert_eq!(target.upstream_sha256(), CEF_UPSTREAM_SHA256);
        assert_eq!(target.upstream_bytes(), CEF_UPSTREAM_BYTES);
        assert_eq!(target.release_tag(), "cef-156.0.26-g8ea0c73");
        assert_eq!(target.asset_name(), "conn-cef-macos-arm64.zip");
        assert_eq!(
            target.signed_release_url(),
            "https://github.com/hardimpactdev/orbit/releases/download/cef-156.0.26-g8ea0c73/conn-cef-macos-arm64.zip"
        );
        assert_eq!(
            target.package_root_name(),
            "conn-cef-156.0.26+g8ea0c73+chromium-156.0.8078.88-macosarm64"
        );
        assert_eq!(target.framework_name(), CEF_FRAMEWORK_NAME);
        assert_eq!(
            target.redistribution_notices(),
            &[
                "notices/LICENSE.txt",
                "notices/CREDITS.html",
                "notices/README.txt"
            ]
        );
        assert_eq!(
            CEF_SIGN_SCRIPT_REL_PATH,
            "conn/apps/gpui/scripts/mini_sign_chromium_runtime.py"
        );
        assert_eq!(MAX_CEF_SIGNED_ZIP_BYTES, 256 * 1024 * 1024);
        assert_eq!(MAX_CEF_EXTRACTED_BYTES, 512 * 1024 * 1024);
        assert_eq!(MAX_CEF_ARCHIVE_ENTRIES, 2_048);
        assert_eq!(target.identifier(), CEF_FRAMEWORK_IDENTIFIER);
        assert_eq!(
            target.signed_identifiers(),
            CEF_FRAMEWORK_NATIVE_IDENTIFIERS
        );
        assert!(target.is_release_signing_enabled());
        assert!(
            ApprovedBundle::ConnGpui.requires_signed_cef_runtime(),
            "Commander activation stays gated on a Hub-verified signed CEF runtime binding"
        );
        assert_eq!(
            target.designated_requirement(),
            r#"anchor apple generic and identifier "org.cef.framework" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "9SVJ4SYB9B""#
        );
        assert_eq!(
            cef_signed_release_url(APPROVED_SIGNING_REPOSITORY, CEF_VERSION, CEF_PLATFORM),
            Some(CEF_SIGNED_RELEASE_URL.to_owned())
        );
        assert_eq!(
            cef_signed_release_url("evil/orbit", CEF_VERSION, CEF_PLATFORM),
            None
        );
        assert_eq!(
            cef_signed_release_url(APPROVED_SIGNING_REPOSITORY, "156.0.99", CEF_PLATFORM),
            None
        );
        assert_eq!(
            cef_signed_release_url(APPROVED_SIGNING_REPOSITORY, CEF_VERSION, "macosx64"),
            None
        );
    }

    #[test]
    fn sign_order_preserves_station_binary_and_round_trips_chromium() {
        let station = station_order();
        let flat_station = serde_json::to_value(&station).expect("serialize app order");
        let wrapped_station =
            serde_json::to_value(SignOrder::App(station.clone())).expect("serialize union app");
        assert_eq!(
            wrapped_station, flat_station,
            "SignOrder::App must preserve exact Station wire JSON"
        );
        let decoded_station: SignOrder =
            serde_json::from_value(flat_station).expect("deserialize station");
        assert_eq!(decoded_station, SignOrder::App(station));

        let binary = darwin_technician_order();
        binary.validate().expect("binary order valid");
        let wire = serde_json::to_value(SignOrder::Binary(binary.clone()))
            .expect("serialize binary order");
        assert_eq!(wire["binary"], json!("darwin_technician"));
        assert_eq!(
            wire["expected_identifier"],
            json!("dev.hardimpact.orbit-agent")
        );
        assert!(wire.get("bundle").is_none());
        assert!(wire.get("chromium").is_none());
        assert!(wire.get("release_version").is_none());
        let decoded_binary: SignOrder =
            serde_json::from_value(wire).expect("deserialize binary order");
        assert_eq!(decoded_binary, SignOrder::Binary(binary));

        let chromium = chromium_order();
        chromium.validate().expect("chromium order valid");
        let wire = serde_json::to_value(SignOrder::Chromium(chromium.clone()))
            .expect("serialize chromium order");
        assert_eq!(wire["chromium"], json!("cef_framework_arm64"));
        assert_eq!(wire["cef_version"], json!(CEF_VERSION));
        assert_eq!(wire["platform"], json!(CEF_PLATFORM));
        assert_eq!(wire["expected_identifier"], json!(CEF_FRAMEWORK_IDENTIFIER));
        assert!(wire.get("bundle").is_none());
        assert!(wire.get("binary").is_none());
        let decoded_chromium: SignOrder =
            serde_json::from_value(wire).expect("deserialize chromium order");
        assert_eq!(decoded_chromium, SignOrder::Chromium(chromium));
    }

    #[test]
    fn rejects_invalid_binary_and_chromium_orders_mixed_orders_and_out_of_scope_targets() {
        let mut wrong_id = darwin_technician_order();
        wrong_id.expected_identifier = "com.nckrtl.conn-server".into();
        assert!(wrong_id.validate().is_err());

        for bad_commit in [
            "",
            "abc1234",
            "0123456789ABCDEF0123456789abcdef01234567",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            let mut order = darwin_technician_order();
            order.source_commit = bad_commit.into();
            assert!(order.validate().is_err(), "bad commit {bad_commit:?}");

            let mut c_order = chromium_order();
            c_order.source_commit = bad_commit.into();
            assert!(c_order.validate().is_err(), "bad commit {bad_commit:?}");
        }

        let mut zero_bytes = darwin_technician_order();
        zero_bytes.input.bytes = 0;
        assert!(zero_bytes.validate().is_err());

        let mut too_large = darwin_technician_order();
        too_large.input.bytes = MAX_BINARY_ARCHIVE_BYTES + 1;
        assert!(too_large.validate().is_err());

        // Chromium order rejects wrong version, platform, identifier, digest, and byte count.
        let mut bad_ver = chromium_order();
        bad_ver.cef_version = "156.0.99".into();
        assert!(bad_ver.validate().is_err());

        let mut bad_plat = chromium_order();
        bad_plat.platform = "macosx64".into();
        assert!(bad_plat.validate().is_err());

        let mut bad_ident = chromium_order();
        bad_ident.expected_identifier = "com.nckrtl.conn.web".into();
        assert!(bad_ident.validate().is_err());

        let mut bad_sha = chromium_order();
        bad_sha.input.sha256 = Sha256Hex::parse(SAMPLE_SHA).expect("sha");
        assert!(bad_sha.validate().is_err());

        let mut bad_len = chromium_order();
        bad_len.input.bytes = CEF_UPSTREAM_BYTES - 1;
        assert!(bad_len.validate().is_err());

        for out_of_scope in ["orbit_app", "station", "orbit-agent", "commander"] {
            let wire = json!({
                "binary": out_of_scope,
                "expected_identifier": ORBIT_AGENT_IDENTIFIER,
                "source_commit": SAMPLE_COMMIT,
                "input": {
                    "object": "sign-in-00000002",
                    "sha256": SAMPLE_SHA,
                    "bytes": 100
                },
                "output_object": "sign-out-0000002"
            });
            assert!(
                serde_json::from_value::<SignOrder>(wire).is_err(),
                "binary {out_of_scope} must be rejected"
            );
        }

        for out_of_scope in ["cef_x64", "conn_web", "commander", "chromium"] {
            let wire = json!({
                "chromium": out_of_scope,
                "cef_version": CEF_VERSION,
                "platform": CEF_PLATFORM,
                "expected_identifier": CEF_FRAMEWORK_IDENTIFIER,
                "source_commit": SAMPLE_COMMIT,
                "input": {
                    "object": "sign-in-00000003",
                    "sha256": CEF_UPSTREAM_SHA256,
                    "bytes": CEF_UPSTREAM_BYTES
                },
                "output_object": "sign-out-0000003"
            });
            assert!(
                serde_json::from_value::<SignOrder>(wire).is_err(),
                "chromium {out_of_scope} must be rejected"
            );
        }

        // Unknown / injected fields rejected on BinarySignOrder and ChromiumSignOrder.
        for (field, val) in [
            ("helpers", json!([])),
            ("release_version", json!("1.2.3")),
            ("plist", json!("<plist/>")),
            ("script", json!("import os; os.system('id')")),
            ("upstream_url", json!("https://evil.test/cef.tar.bz2")),
            ("signing_flags", json!("--entitlements /tmp/evil.plist")),
        ] {
            let mut bin_wire = serde_json::to_value(darwin_technician_order()).expect("serialize");
            bin_wire[field] = val.clone();
            assert!(
                serde_json::from_value::<SignOrder>(bin_wire).is_err(),
                "extra field {field} must be rejected on BinarySignOrder"
            );

            let mut cef_wire = serde_json::to_value(chromium_order()).expect("serialize");
            cef_wire[field] = val;
            assert!(
                serde_json::from_value::<SignOrder>(cef_wire).is_err(),
                "extra field {field} must be rejected on ChromiumSignOrder"
            );
        }

        // Mixed discriminators rejected; missing discriminator rejected.
        let mut mixed_ab = serde_json::to_value(darwin_technician_order()).expect("serialize");
        mixed_ab["bundle"] = json!("station");
        assert!(serde_json::from_value::<SignOrder>(mixed_ab).is_err());

        let mut mixed_bc = serde_json::to_value(chromium_order()).expect("serialize");
        mixed_bc["binary"] = json!("darwin_technician");
        assert!(serde_json::from_value::<SignOrder>(mixed_bc).is_err());

        let mut mixed_ac = serde_json::to_value(chromium_order()).expect("serialize");
        mixed_ac["bundle"] = json!("station");
        assert!(serde_json::from_value::<SignOrder>(mixed_ac).is_err());

        assert!(serde_json::from_value::<SignOrder>(json!({})).is_err());
    }

    #[test]
    fn binary_and_chromium_receipts_round_trip_and_validate_against_orders() {
        let order = darwin_technician_order();
        let bin_sha = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let receipt = BinarySignReceipt {
            binary: ApprovedBinary::DarwinTechnician,
            binary_name: ORBIT_AGENT_BINARY_NAME.into(),
            identifier: ORBIT_AGENT_IDENTIFIER.into(),
            team_id: TRUSTED_TEAM_ID.into(),
            source_commit: SAMPLE_COMMIT.into(),
            binary_sha256: Sha256Hex::parse(bin_sha).expect("bin sha"),
            binary_bytes: 20_000,
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("archive sha"),
            bytes: 9_000,
            output: OutputObjectRef {
                bucket: "orbit-out-mini".into(),
                object: order.output_object.clone(),
            },
        };
        receipt
            .validate_against(&order, "orbit-out-mini")
            .expect("valid binary receipt");
        let harmonized = BinarySignOrder {
            expected_identifier: "dev.hardimpact.orbit.agent".into(),
            ..order.clone()
        };
        harmonized.validate().unwrap();
        let signed = BinarySignReceipt {
            identifier: harmonized.expected_identifier.clone(),
            ..receipt.clone()
        };
        signed
            .validate_against(&harmonized, "orbit-out-mini")
            .unwrap();
        assert!(
            receipt
                .validate_against(&harmonized, "orbit-out-mini")
                .is_err()
        );
        assert!(signed.validate_against(&order, "orbit-out-mini").is_err());

        let wire = serde_json::to_value(SignReceipt::Binary(receipt.clone())).expect("serialize");
        let obj = wire.as_object().expect("receipt object");
        let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        let expected_keys: BTreeSet<&str> = BINARY_RECEIPT_FIELDS.iter().copied().collect();
        assert_eq!(keys, expected_keys);

        let decoded: SignReceipt = serde_json::from_value(wire.clone()).expect("deserialize union");
        assert_eq!(decoded, SignReceipt::Binary(receipt.clone()));

        // Rolling upgrade: future optional fields on BinarySignReceipt are ignored when deserializing.
        let mut future_wire = wire;
        future_wire["added_later"] = json!("ignored");
        let decoded_future: BinarySignReceipt =
            serde_json::from_value(future_wire).expect("future receipt field ignored");
        assert_eq!(decoded_future, receipt);

        // Tampered binary receipt fields fail validate_against.
        let mut wrong_team = receipt.clone();
        wrong_team.team_id = "XXXXXXXXXX".into();
        assert!(
            wrong_team
                .validate_against(&order, "orbit-out-mini")
                .is_err()
        );

        let mut wrong_commit = receipt.clone();
        wrong_commit.source_commit = "ffffffffffffffffffffffffffffffffffffffff".into();
        assert!(
            wrong_commit
                .validate_against(&order, "orbit-out-mini")
                .is_err()
        );

        let mut wrong_bucket = receipt.clone();
        wrong_bucket.output.bucket = "orbit-out-other".into();
        assert!(
            wrong_bucket
                .validate_against(&order, "orbit-out-mini")
                .is_err()
        );

        let mut zero_bin = receipt;
        zero_bin.binary_bytes = 0;
        assert!(zero_bin.validate_against(&order, "orbit-out-mini").is_err());

        // Chromium receipt round-trip, field set, and tamper validation.
        let cef_order = chromium_order();
        let cef_receipt = ChromiumSignReceipt {
            chromium: ApprovedChromium::CefFrameworkArm64,
            cef_version: CEF_VERSION.into(),
            platform: CEF_PLATFORM.into(),
            package_root_name: CEF_PACKAGE_ROOT_NAME.into(),
            framework_name: CEF_FRAMEWORK_NAME.into(),
            identifier: CEF_FRAMEWORK_IDENTIFIER.into(),
            team_id: TRUSTED_TEAM_ID.into(),
            signed_identifiers: CEF_FRAMEWORK_NATIVE_IDENTIFIERS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            upstream_sha256: Sha256Hex::parse(CEF_UPSTREAM_SHA256).expect("upstream sha"),
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("signed zip sha"),
            bytes: 148_000_000,
            output: OutputObjectRef {
                bucket: "orbit-out-mini".into(),
                object: cef_order.output_object.clone(),
            },
        };
        cef_receipt
            .validate_against(&cef_order, "orbit-out-mini")
            .expect("valid chromium receipt");

        let cef_wire =
            serde_json::to_value(SignReceipt::Chromium(cef_receipt.clone())).expect("serialize");
        let cef_keys: BTreeSet<&str> = cef_wire
            .as_object()
            .expect("receipt object")
            .keys()
            .map(String::as_str)
            .collect();
        let expected_cef_keys: BTreeSet<&str> = CHROMIUM_RECEIPT_FIELDS.iter().copied().collect();
        assert_eq!(cef_keys, expected_cef_keys);

        let decoded_cef: SignReceipt =
            serde_json::from_value(cef_wire).expect("deserialize chromium union");
        assert_eq!(decoded_cef, SignReceipt::Chromium(cef_receipt.clone()));

        let mut bad_ids = cef_receipt.clone();
        bad_ids.signed_identifiers.pop();
        assert!(
            bad_ids
                .validate_against(&cef_order, "orbit-out-mini")
                .is_err()
        );

        let mut bad_upstream = cef_receipt.clone();
        bad_upstream.upstream_sha256 = Sha256Hex::parse(SAMPLE_SHA).expect("sha");
        assert!(
            bad_upstream
                .validate_against(&cef_order, "orbit-out-mini")
                .is_err()
        );

        let mut bad_cef_team = cef_receipt.clone();
        bad_cef_team.team_id = "EVILTEAM00".into();
        assert!(
            bad_cef_team
                .validate_against(&cef_order, "orbit-out-mini")
                .is_err()
        );

        let mut bad_cef_root = cef_receipt.clone();
        bad_cef_root.package_root_name = "Conn Web.bundle".into();
        assert!(
            bad_cef_root
                .validate_against(&cef_order, "orbit-out-mini")
                .is_err()
        );

        let mut bad_cef_bytes = cef_receipt;
        bad_cef_bytes.bytes = MAX_CEF_SIGNED_ZIP_BYTES + 1;
        assert!(
            bad_cef_bytes
                .validate_against(&cef_order, "orbit-out-mini")
                .is_err()
        );
    }

    fn orbit_agent_order() -> AppSignOrder {
        AppSignOrder {
            bundle: ApprovedBundle::OrbitAgent,
            helpers: Vec::new(),
            expected_bundle_id: ORBIT_AGENT_IDENTIFIER.into(),
            release_version: "1.2.3".into(),
            source_commit: SAMPLE_COMMIT.into(),
            signed_cef_runtime: None,
            input: InputArchive {
                object: ObjectKey::parse("sign-in-00000004").expect("valid key"),
                sha256: Sha256Hex::parse(SAMPLE_SHA).expect("valid sha"),
                bytes: 4096,
            },
            output_object: ObjectKey::parse("sign-out-0000004").expect("valid key"),
        }
    }

    #[test]
    fn orbit_agent_bundle_policy_order_and_receipt_match_contract() {
        let bundle = ApprovedBundle::OrbitAgent;
        assert_eq!(bundle.bundle_name(), "Orbit Agent.app");
        assert_eq!(bundle.bundle_id(), "dev.hardimpact.orbit-agent");
        assert_eq!(bundle.executable_name(), "orbit-agent");
        assert_eq!(bundle.main_executable_path(), "Contents/MacOS/orbit-agent");
        assert_eq!(bundle.icon_name(), "Orbit");
        assert_eq!(bundle.icon_relative_path(), "Contents/Resources/Orbit.icns");
        assert!(bundle.matches_icon_plist_value("Orbit"));
        assert!(bundle.matches_icon_plist_value("Orbit.icns"));
        assert!(!bundle.matches_icon_plist_value("AppIcon"));
        assert!(!bundle.matches_icon_plist_value("Orbit.png"));
        assert!(!bundle.matches_icon_plist_value("Orbit.icns.icns"));
        assert!(!bundle.matches_icon_plist_value(""));
        assert_eq!(bundle.source_commit_plist_key(), "OrbitAgentCommit");
        assert!(bundle.permitted_helpers().is_empty());
        assert_eq!(bundle.helper_layouts(), &[&[][..]]);
        assert!(bundle.identical_presign_helper_pairs().is_empty());
        assert!(bundle.allowed_entitlements().is_empty());
        assert!(bundle.cef_distribution_plist_keys().is_none());
        assert!(!bundle.requires_signed_cef_runtime());
        assert!(bundle.is_release_signing_enabled());
        assert_eq!(
            bundle.designated_requirement(),
            r#"anchor apple generic and identifier "dev.hardimpact.orbit-agent" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "9SVJ4SYB9B""#
        );

        let order = orbit_agent_order();
        order.validate().expect("orbit_agent order valid");
        let wire = serde_json::to_value(&order).expect("serialize orbit_agent order");
        assert_eq!(wire["bundle"], json!("orbit_agent"));
        assert!(
            wire.get("signed_cef_runtime").is_none(),
            "OrbitAgent wire JSON must omit signed_cef_runtime"
        );
        let back: AppSignOrder = serde_json::from_value(wire.clone()).expect("deserialize");
        assert_eq!(back, order);
        let union: SignOrder = serde_json::from_value(wire).expect("deserialize SignOrder");
        assert_eq!(union, SignOrder::App(order.clone()));

        let mut wrong_id = order.clone();
        wrong_id.expected_bundle_id = "dev.hardimpact.orbit".into();
        assert!(wrong_id.validate().is_err());

        let mut with_helper = order.clone();
        with_helper.helpers = vec![ApprovedHelper::ConnBrowserPanel];
        assert!(with_helper.validate().is_err());

        let mut with_cef = order.clone();
        with_cef.signed_cef_runtime = Some(sample_signed_cef_binding());
        assert!(with_cef.validate().is_err());

        let receipt = AppSignReceipt {
            bundle: ApprovedBundle::OrbitAgent,
            bundle_id: ORBIT_AGENT_IDENTIFIER.into(),
            team_id: TRUSTED_TEAM_ID.into(),
            signed_helpers: Vec::new(),
            signed_cef_runtime: None,
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
            bytes: 123_456,
            output: OutputObjectRef {
                bucket: "orbit-out-mini".into(),
                object: order.output_object.clone(),
            },
        };
        receipt
            .validate_against(&order, "orbit-out-mini")
            .expect("orbit_agent receipt valid");
        let harmonized = AppSignOrder {
            expected_bundle_id: "dev.hardimpact.orbit.agent".into(),
            ..order.clone()
        };
        harmonized.validate().unwrap();
        let signed = AppSignReceipt {
            bundle_id: harmonized.expected_bundle_id.clone(),
            ..receipt.clone()
        };
        signed
            .validate_against(&harmonized, "orbit-out-mini")
            .unwrap();
        assert!(
            receipt
                .validate_against(&harmonized, "orbit-out-mini")
                .is_err()
        );
        assert!(signed.validate_against(&order, "orbit-out-mini").is_err());

        let receipt_wire = serde_json::to_value(&receipt).expect("serialize receipt");
        assert_eq!(receipt_wire["bundle"], json!("orbit_agent"));
        let keys: BTreeSet<&str> = receipt_wire
            .as_object()
            .expect("receipt object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            APP_RECEIPT_FIELDS.iter().copied().collect::<BTreeSet<_>>()
        );

        let mut bad_receipt = receipt;
        bad_receipt.signed_cef_runtime = Some(sample_signed_cef_binding());
        assert!(
            bad_receipt
                .validate_against(&order, "orbit-out-mini")
                .is_err()
        );
    }

    #[test]
    fn annotator_bundle_policy_helpers_and_order_receipt_round_trip() {
        let bundle = ApprovedBundle::Annotator;
        assert_eq!(bundle.bundle_name(), "Annotator.app");
        assert!(bundle.transition_legacy_bundle_names().is_empty());
        assert_eq!(bundle.bundle_id(), "com.nckrtl.annotator");
        assert_eq!(bundle.executable_name(), "Annotator");
        assert_eq!(bundle.main_executable_path(), "Contents/MacOS/Annotator");
        assert_eq!(bundle.icon_name(), "Annotator");
        assert_eq!(
            bundle.icon_relative_path(),
            "Contents/Resources/Annotator.icns"
        );
        assert!(bundle.matches_icon_plist_value("Annotator"));
        assert!(bundle.matches_icon_plist_value("Annotator.icns"));
        assert!(!bundle.matches_icon_plist_value("Orbit"));
        assert_eq!(bundle.source_commit_plist_key(), "AnnotatorCommit");
        assert_eq!(bundle.permitted_helpers(), ANNOTATOR_HELPERS);
        assert_eq!(bundle.helper_layouts(), &[ANNOTATOR_HELPERS]);
        assert!(bundle.optional_helpers().is_empty());
        assert!(bundle.identical_presign_helper_pairs().is_empty());
        assert!(bundle.allowed_entitlements().is_empty());
        assert!(bundle.cef_distribution_plist_keys().is_none());
        assert!(!bundle.requires_signed_cef_runtime());
        assert!(bundle.is_release_signing_enabled());

        assert_eq!(
            ApprovedHelper::AnnotatorCore.relative_path(),
            "Contents/Resources/annotator-core"
        );
        assert_eq!(ApprovedHelper::AnnotatorCore.nested_bundle_path(), None);
        assert_eq!(
            ApprovedHelper::AnnotatorCore.identifier(),
            "com.nckrtl.annotator.core"
        );
        assert!(
            ApprovedHelper::AnnotatorCore
                .allowed_entitlements()
                .is_empty()
        );
        assert!(!ApprovedHelper::AnnotatorCore.is_launchd_helper_bundle());

        assert_eq!(
            ApprovedHelper::AnnotatorNative.relative_path(),
            "Contents/Helpers/AnnotatorNative.app/Contents/MacOS/annotator-native"
        );
        assert_eq!(
            ApprovedHelper::AnnotatorNative.nested_bundle_path(),
            Some("Contents/Helpers/AnnotatorNative.app")
        );
        assert_eq!(
            ApprovedHelper::AnnotatorNative.identifier(),
            "com.nckrtl.annotator.native"
        );
        assert!(
            ApprovedHelper::AnnotatorNative
                .allowed_entitlements()
                .is_empty()
        );
        assert!(!ApprovedHelper::AnnotatorNative.is_launchd_helper_bundle());

        let order = AppSignOrder {
            bundle: ApprovedBundle::Annotator,
            helpers: ANNOTATOR_HELPERS.to_vec(),
            expected_bundle_id: "com.nckrtl.annotator".into(),
            release_version: "0.1.0".into(),
            source_commit: SAMPLE_COMMIT.into(),
            signed_cef_runtime: None,
            input: InputArchive {
                object: ObjectKey::parse("in-annotator-01").expect("key"),
                sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
                bytes: 12_345_678,
            },
            output_object: ObjectKey::parse("out-annotator-01").expect("key"),
        };
        order.validate().expect("annotator order valid");

        let wire = serde_json::to_value(&order).expect("serialize");
        assert_eq!(wire["bundle"], json!("annotator"));
        assert_eq!(
            wire["helpers"],
            json!(["annotator_core", "annotator_native"])
        );
        assert!(wire.get("signed_cef_runtime").is_none());
        let back: AppSignOrder = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(back, order);

        // Missing helper or extra helper or CEF binding fails closed.
        let mut missing_helper = order.clone();
        missing_helper.helpers = vec![ApprovedHelper::AnnotatorNative];
        assert!(missing_helper.validate().is_err());

        let mut extra_helper = order.clone();
        extra_helper.helpers.push(ApprovedHelper::FactoryPortal);
        assert!(extra_helper.validate().is_err());

        let mut with_cef = order.clone();
        with_cef.signed_cef_runtime = Some(sample_signed_cef_binding());
        assert!(with_cef.validate().is_err());

        let receipt = AppSignReceipt {
            bundle: ApprovedBundle::Annotator,
            bundle_id: "com.nckrtl.annotator".into(),
            team_id: TRUSTED_TEAM_ID.into(),
            signed_helpers: ANNOTATOR_HELPERS.to_vec(),
            signed_cef_runtime: None,
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
            bytes: 12_400_000,
            output: OutputObjectRef {
                bucket: "orbit-out-mini".into(),
                object: order.output_object.clone(),
            },
        };
        receipt
            .validate_against(&order, "orbit-out-mini")
            .expect("annotator receipt valid");
    }

    #[test]
    fn operator_bundle_policy_helpers_entitlements_and_order_receipt_round_trip() {
        assert_eq!(OPERATOR_SIGNING_REPOSITORY, "hardimpactdev/operator");
        assert_eq!(
            AUDIO_INPUT_ENTITLEMENT,
            "com.apple.security.device.audio-input"
        );
        let bundle = ApprovedBundle::Operator;
        assert_eq!(bundle.bundle_name(), "Operator.app");
        assert!(bundle.transition_legacy_bundle_names().is_empty());
        assert_eq!(bundle.bundle_id(), "com.nckrtl.operator");
        assert_eq!(bundle.executable_name(), "operator");
        assert_eq!(bundle.main_executable_path(), "Contents/MacOS/operator");
        assert_eq!(bundle.icon_name(), "icon");
        assert_eq!(bundle.icon_relative_path(), "Contents/Resources/icon.icns");
        assert!(bundle.matches_icon_plist_value("icon"));
        assert!(bundle.matches_icon_plist_value("icon.icns"));
        assert!(!bundle.matches_icon_plist_value("Orbit"));
        assert_eq!(bundle.source_commit_plist_key(), "OperatorCommit");
        assert_eq!(bundle.permitted_helpers(), OPERATOR_HELPERS);
        assert_eq!(bundle.helper_layouts(), &[OPERATOR_HELPERS]);
        assert!(bundle.optional_helpers().is_empty());
        assert!(bundle.identical_presign_helper_pairs().is_empty());
        assert_eq!(bundle.allowed_entitlements(), &[AUDIO_INPUT_ENTITLEMENT]);
        assert!(bundle.cef_distribution_plist_keys().is_none());
        assert!(!bundle.requires_signed_cef_runtime());
        assert!(bundle.is_release_signing_enabled());

        // Every other outer bundle keeps zero entitlements.
        for other in [
            ApprovedBundle::Station,
            ApprovedBundle::RemoteControl,
            ApprovedBundle::ConnGpui,
            ApprovedBundle::OrbitAgent,
            ApprovedBundle::Orbit,
            ApprovedBundle::Annotator,
        ] {
            assert!(
                other.allowed_entitlements().is_empty(),
                "{other:?} must keep zero outer entitlements"
            );
        }

        assert_eq!(
            ApprovedHelper::OperatorNative.relative_path(),
            "Contents/Helpers/OperatorNative.app/Contents/MacOS/operator-native"
        );
        assert_eq!(
            ApprovedHelper::OperatorNative.nested_bundle_path(),
            Some(OPERATOR_NATIVE_BUNDLE_PATH)
        );
        assert_eq!(
            ApprovedHelper::OperatorNative.identifier(),
            "com.nckrtl.operator.native"
        );
        assert_eq!(
            ApprovedHelper::OperatorNative.allowed_entitlements(),
            &[AUDIO_INPUT_ENTITLEMENT]
        );
        assert!(!ApprovedHelper::OperatorNative.is_launchd_helper_bundle());

        assert_eq!(
            ApprovedHelper::OperatorStt.relative_path(),
            "Contents/Helpers/OperatorSTT.app/Contents/MacOS/operator-stt"
        );
        assert_eq!(
            ApprovedHelper::OperatorStt.nested_bundle_path(),
            Some(OPERATOR_STT_BUNDLE_PATH)
        );
        assert_eq!(
            ApprovedHelper::OperatorStt.identifier(),
            "com.nckrtl.operator.whisper"
        );
        assert!(
            ApprovedHelper::OperatorStt
                .allowed_entitlements()
                .is_empty()
        );
        assert!(!ApprovedHelper::OperatorStt.is_launchd_helper_bundle());

        let order = AppSignOrder {
            bundle: ApprovedBundle::Operator,
            helpers: OPERATOR_HELPERS.to_vec(),
            expected_bundle_id: "com.nckrtl.operator".into(),
            release_version: "0.1.0".into(),
            source_commit: SAMPLE_COMMIT.into(),
            signed_cef_runtime: None,
            input: InputArchive {
                object: ObjectKey::parse("in-operator-01").expect("key"),
                sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
                bytes: 12_345_678,
            },
            output_object: ObjectKey::parse("out-operator-01").expect("key"),
        };
        order.validate().expect("operator order valid");

        let wire = serde_json::to_value(&order).expect("serialize");
        assert_eq!(wire["bundle"], json!("operator"));
        assert_eq!(wire["helpers"], json!(["operator_native", "operator_stt"]));
        assert!(wire.get("signed_cef_runtime").is_none());
        let back: AppSignOrder = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(back, order);

        // Missing helper, extra helper, or CEF binding fails closed.
        let mut missing_helper = order.clone();
        missing_helper.helpers = vec![ApprovedHelper::OperatorNative];
        assert!(missing_helper.validate().is_err());

        let mut extra_helper = order.clone();
        extra_helper.helpers.push(ApprovedHelper::AnnotatorNative);
        assert!(extra_helper.validate().is_err());

        let mut with_cef = order.clone();
        with_cef.signed_cef_runtime = Some(sample_signed_cef_binding());
        assert!(with_cef.validate().is_err());

        let receipt = AppSignReceipt {
            bundle: ApprovedBundle::Operator,
            bundle_id: "com.nckrtl.operator".into(),
            team_id: TRUSTED_TEAM_ID.into(),
            signed_helpers: OPERATOR_HELPERS.to_vec(),
            signed_cef_runtime: None,
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
            bytes: 12_400_000,
            output: OutputObjectRef {
                bucket: "orbit-out-mini".into(),
                object: order.output_object.clone(),
            },
        };
        receipt
            .validate_against(&order, "orbit-out-mini")
            .expect("operator receipt valid");
    }

    #[test]
    fn vault_bundle_policy_helpers_entitlements_profiles_and_order_receipt_round_trip() {
        assert_eq!(VAULT_SIGNING_REPOSITORY, "hardimpactdev/vault");
        let bundle = ApprovedBundle::Vault;
        assert_eq!(bundle.bundle_name(), "Vault.app");
        assert!(bundle.transition_legacy_bundle_names().is_empty());
        assert_eq!(bundle.bundle_id(), "com.nckrtl.vault.mac");
        assert_eq!(bundle.executable_name(), "Vault");
        assert_eq!(bundle.main_executable_path(), "Contents/MacOS/Vault");
        assert_eq!(bundle.icon_name(), "Vault");
        assert_eq!(bundle.icon_relative_path(), "Contents/Resources/Vault.icns");
        assert!(bundle.matches_icon_plist_value("Vault"));
        assert!(bundle.matches_icon_plist_value("Vault.icns"));
        assert!(!bundle.matches_icon_plist_value("Orbit"));
        assert_eq!(bundle.source_commit_plist_key(), "VaultCommit");
        assert_eq!(bundle.permitted_helpers(), VAULT_HELPERS);
        assert_eq!(bundle.helper_layouts(), &[VAULT_HELPERS]);
        assert!(bundle.optional_helpers().is_empty());
        assert!(bundle.identical_presign_helper_pairs().is_empty());
        assert_eq!(bundle.entitlement_entries(), VAULT_BUNDLE_ENTITLEMENTS);
        assert_eq!(bundle.allowed_entitlements().len(), 8);
        assert_eq!(bundle.provisioning_profiles().len(), 3);
        assert!(bundle.cef_distribution_plist_keys().is_none());
        assert!(!bundle.requires_signed_cef_runtime());
        assert!(bundle.is_release_signing_enabled());

        // Zero loosening: no other bundle gets provisioning profiles.
        for other in [
            ApprovedBundle::Station,
            ApprovedBundle::RemoteControl,
            ApprovedBundle::ConnGpui,
            ApprovedBundle::OrbitAgent,
            ApprovedBundle::Orbit,
            ApprovedBundle::Annotator,
            ApprovedBundle::Operator,
        ] {
            assert!(
                other.provisioning_profiles().is_empty(),
                "{other:?} must not allow provisioning profiles"
            );
        }

        // Inside-out Ord must strictly match VAULT_HELPERS.
        let mut sorted = VAULT_HELPERS.to_vec();
        sorted.reverse();
        sorted.sort();
        assert_eq!(sorted, VAULT_HELPERS);

        assert_eq!(
            ApprovedHelper::VaultSshBridge.relative_path(),
            "Contents/Frameworks/libvault_ssh_bridge.dylib"
        );
        assert!(ApprovedHelper::VaultSshBridge.is_dylib());
        assert_eq!(ApprovedHelper::VaultSshBridge.nested_bundle_path(), None);
        assert_eq!(
            ApprovedHelper::VaultSshBridge.identifier(),
            "libvault_ssh_bridge"
        );
        assert!(
            ApprovedHelper::VaultSshBridge
                .allowed_entitlements()
                .is_empty()
        );
        assert!(
            ApprovedHelper::VaultSshBridge
                .entitlement_entries()
                .is_empty()
        );

        assert_eq!(
            ApprovedHelper::VaultChromeBridge.relative_path(),
            "Contents/Helpers/VaultChromeBridge"
        );
        assert!(!ApprovedHelper::VaultChromeBridge.is_dylib());
        assert_eq!(ApprovedHelper::VaultChromeBridge.nested_bundle_path(), None);
        assert_eq!(
            ApprovedHelper::VaultChromeBridge.identifier(),
            "com.nckrtl.vault.chrome-bridge"
        );
        assert_eq!(
            ApprovedHelper::VaultChromeBridge.entitlement_entries(),
            VAULT_CHROME_BRIDGE_ENTITLEMENTS
        );

        assert_eq!(
            ApprovedHelper::VaultMacAutoFill.relative_path(),
            "Contents/PlugIns/VaultMacAutoFill.appex/Contents/MacOS/VaultMacAutoFill"
        );
        assert!(ApprovedHelper::VaultMacAutoFill.is_appex_bundle());
        assert_eq!(
            ApprovedHelper::VaultMacAutoFill.nested_bundle_path(),
            Some(VAULT_MAC_AUTOFILL_BUNDLE_PATH)
        );
        assert_eq!(
            ApprovedHelper::VaultMacAutoFill.identifier(),
            "com.nckrtl.vault.mac.autofill"
        );
        assert_eq!(
            ApprovedHelper::VaultMacAutoFill.extension_point_identifier(),
            Some(VAULT_AUTOFILL_EXTENSION_POINT)
        );
        assert_eq!(
            ApprovedHelper::VaultMacAutoFill.entitlement_entries(),
            VAULT_AUTOFILL_ENTITLEMENTS
        );

        assert_eq!(
            ApprovedHelper::VaultSafariMac.relative_path(),
            "Contents/PlugIns/VaultSafariMac.appex/Contents/MacOS/VaultSafariMac"
        );
        assert!(ApprovedHelper::VaultSafariMac.is_appex_bundle());
        assert_eq!(
            ApprovedHelper::VaultSafariMac.nested_bundle_path(),
            Some(VAULT_SAFARI_MAC_BUNDLE_PATH)
        );
        assert_eq!(
            ApprovedHelper::VaultSafariMac.identifier(),
            "com.nckrtl.vault.mac.safari"
        );
        assert_eq!(
            ApprovedHelper::VaultSafariMac.extension_point_identifier(),
            Some(VAULT_SAFARI_EXTENSION_POINT)
        );
        assert_eq!(
            ApprovedHelper::VaultSafariMac.entitlement_entries(),
            VAULT_SAFARI_ENTITLEMENTS
        );
        // Safari must NOT carry keychain-access-groups or autofill-credential-provider.
        assert!(
            !ApprovedHelper::VaultSafariMac
                .allowed_entitlements()
                .contains(&"keychain-access-groups")
        );
        assert!(
            !ApprovedHelper::VaultSafariMac
                .allowed_entitlements()
                .contains(
                    &"com.apple.developer.authentication-services.autofill-credential-provider"
                )
        );

        let order = AppSignOrder {
            bundle: ApprovedBundle::Vault,
            helpers: VAULT_HELPERS.to_vec(),
            expected_bundle_id: "com.nckrtl.vault.mac".into(),
            release_version: "0.36.6".into(),
            source_commit: SAMPLE_COMMIT.into(),
            signed_cef_runtime: None,
            input: InputArchive {
                object: ObjectKey::parse("in-vault-01").expect("key"),
                sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
                bytes: 25_000_000,
            },
            output_object: ObjectKey::parse("out-vault-01").expect("key"),
        };
        order.validate().expect("vault order valid");

        let wire = serde_json::to_value(&order).expect("serialize");
        assert_eq!(wire["bundle"], json!("vault"));
        assert_eq!(
            wire["helpers"],
            json!([
                "vault_ssh_bridge",
                "vault_chrome_bridge",
                "vault_mac_autofill",
                "vault_safari_mac"
            ])
        );
        assert!(wire.get("signed_cef_runtime").is_none());
        let back: AppSignOrder = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(back, order);

        // Missing helper, extra helper, or CEF binding fails closed.
        let mut missing_helper = order.clone();
        missing_helper.helpers.pop();
        assert!(missing_helper.validate().is_err());

        let mut extra_helper = order.clone();
        extra_helper.helpers.push(ApprovedHelper::OperatorNative);
        assert!(extra_helper.validate().is_err());

        let mut with_cef = order.clone();
        with_cef.signed_cef_runtime = Some(sample_signed_cef_binding());
        assert!(with_cef.validate().is_err());

        let receipt = AppSignReceipt {
            bundle: ApprovedBundle::Vault,
            bundle_id: "com.nckrtl.vault.mac".into(),
            team_id: TRUSTED_TEAM_ID.into(),
            signed_helpers: VAULT_HELPERS.to_vec(),
            signed_cef_runtime: None,
            sha256: Sha256Hex::parse(SAMPLE_SHA).expect("sha"),
            bytes: 25_100_000,
            output: OutputObjectRef {
                bucket: "orbit-out-mini".into(),
                object: order.output_object.clone(),
            },
        };
        receipt
            .validate_against(&order, "orbit-out-mini")
            .expect("vault receipt valid");
    }

    #[cfg(feature = "macos-signing-plist")]
    #[test]
    fn vault_plist_launch_agent_appex_and_provisioning_profile_validators() {
        let valid_agent = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>group.com.nckrtl.vault.connected-apps</string>
    <key>BundleProgram</key><string>Contents/MacOS/Vault</string>
    <key>ProgramArguments</key><array><string>Vault</string><string>--connected-apps-agent</string></array>
    <key>MachServices</key><dict><key>group.com.nckrtl.vault.connected-apps</key><true/></dict>
</dict>
</plist>"#;
        validate_vault_launch_agent_plist(valid_agent).expect("valid launch agent");

        // Reject unexpected keys (Program, WatchPaths, StartInterval).
        let extra_key_agent = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
    <key>Label</key><string>group.com.nckrtl.vault.connected-apps</string>
    <key>BundleProgram</key><string>Contents/MacOS/Vault</string>
    <key>Program</key><string>/bin/sh</string>
    <key>ProgramArguments</key><array><string>Vault</string><string>--connected-apps-agent</string></array>
    <key>MachServices</key><dict><key>group.com.nckrtl.vault.connected-apps</key><true/></dict>
</dict></plist>"#;
        assert!(validate_vault_launch_agent_plist(extra_key_agent).is_err());

        let wrong_arg_agent = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
    <key>Label</key><string>group.com.nckrtl.vault.connected-apps</string>
    <key>BundleProgram</key><string>Contents/MacOS/Vault</string>
    <key>ProgramArguments</key><array><string>Vault</string><string>--evil</string></array>
    <key>MachServices</key><dict><key>group.com.nckrtl.vault.connected-apps</key><true/></dict>
</dict></plist>"#;
        assert!(validate_vault_launch_agent_plist(wrong_arg_agent).is_err());

        // Reject duplicate `<key>` elements that a dictionary parser could silently overwrite.
        let duplicate_key_agent = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
    <key>Label</key><string>group.com.nckrtl.vault.connected-apps</string>
    <key>BundleProgram</key><string>/bin/sh</string>
    <key>BundleProgram</key><string>Contents/MacOS/Vault</string>
    <key>ProgramArguments</key><array><string>Vault</string><string>--connected-apps-agent</string></array>
    <key>MachServices</key><dict><key>group.com.nckrtl.vault.connected-apps</key><true/></dict>
</dict></plist>"#;
        assert!(validate_vault_launch_agent_plist(duplicate_key_agent).is_err());

        // Reject XML comments in LaunchAgent plist.
        let comment_agent = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><!-- comment --><dict>
    <key>Label</key><string>group.com.nckrtl.vault.connected-apps</string>
    <key>BundleProgram</key><string>Contents/MacOS/Vault</string>
    <key>ProgramArguments</key><array><string>Vault</string><string>--connected-apps-agent</string></array>
    <key>MachServices</key><dict><key>group.com.nckrtl.vault.connected-apps</key><true/></dict>
</dict></plist>"#;
        assert!(validate_vault_launch_agent_plist(comment_agent).is_err());

        // Appex Info.plist validation (AutoFill + Safari).
        let valid_autofill = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
    <key>CFBundleIdentifier</key><string>com.nckrtl.vault.mac.autofill</string>
    <key>CFBundleExecutable</key><string>VaultMacAutoFill</string>
    <key>CFBundlePackageType</key><string>XPC!</string>
    <key>CFBundleShortVersionString</key><string>0.36.6</string>
    <key>VaultKeychainGroup</key><string>9SVJ4SYB9B.com.nckrtl.vault.shared</string>
    <key>NSExtension</key><dict>
        <key>NSExtensionPointIdentifier</key><string>com.apple.authentication-services-credential-provider-ui</string>
    </dict>
</dict></plist>"#;
        validate_vault_appex_info_plist(ApprovedHelper::VaultMacAutoFill, valid_autofill, "0.36.6")
            .expect("valid autofill appex plist");
        assert!(
            validate_vault_appex_info_plist(
                ApprovedHelper::VaultMacAutoFill,
                valid_autofill,
                "0.36.7"
            )
            .is_err()
        );

        let missing_kc_autofill = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
    <key>CFBundleIdentifier</key><string>com.nckrtl.vault.mac.autofill</string>
    <key>CFBundleExecutable</key><string>VaultMacAutoFill</string>
    <key>CFBundlePackageType</key><string>XPC!</string>
    <key>CFBundleShortVersionString</key><string>0.36.6</string>
    <key>NSExtension</key><dict>
        <key>NSExtensionPointIdentifier</key><string>com.apple.authentication-services-credential-provider-ui</string>
    </dict>
</dict></plist>"#;
        assert!(
            validate_vault_appex_info_plist(
                ApprovedHelper::VaultMacAutoFill,
                missing_kc_autofill,
                "0.36.6"
            )
            .is_err()
        );

        let valid_safari = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
    <key>CFBundleIdentifier</key><string>com.nckrtl.vault.mac.safari</string>
    <key>CFBundleExecutable</key><string>VaultSafariMac</string>
    <key>CFBundlePackageType</key><string>XPC!</string>
    <key>CFBundleShortVersionString</key><string>0.36.6</string>
    <key>NSExtension</key><dict>
        <key>NSExtensionPointIdentifier</key><string>com.apple.Safari.web-extension</string>
    </dict>
</dict></plist>"#;
        validate_vault_appex_info_plist(ApprovedHelper::VaultSafariMac, valid_safari, "0.36.6")
            .expect("valid safari appex plist");

        // Provisioning profile validation.
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-22T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let valid_profile = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
    <key>UUID</key><string>016f37d9-ff26-4f2c-9df0-69b1a68e6e8f</string>
    <key>Platform</key><array><string>OSX</string></array>
    <key>TeamIdentifier</key><array><string>9SVJ4SYB9B</string></array>
    <key>ProvisionsAllDevices</key><true/>
    <key>ExpirationDate</key><date>2044-10-08T23:23:22Z</date>
    <key>Entitlements</key><dict>
        <key>com.apple.application-identifier</key><string>9SVJ4SYB9B.com.nckrtl.vault.mac</string>
        <key>com.apple.developer.team-identifier</key><string>9SVJ4SYB9B</string>
        <key>com.apple.developer.authentication-services.autofill-credential-provider</key><true/>
        <key>com.apple.security.application-groups</key><array><string>group.com.nckrtl.vault</string><string>9SVJ4SYB9B.*</string></array>
        <key>keychain-access-groups</key><array><string>9SVJ4SYB9B.*</string></array>
    </dict>
</dict></plist>"#;
        validate_vault_provisioning_profile_plist(
            &VAULT_PROVISIONING_PROFILES[0],
            valid_profile,
            now,
        )
        .expect("valid vault mac provisioning profile");

        // Expired profile rejected.
        let future_now = chrono::DateTime::parse_from_rfc3339("2045-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!(
            validate_vault_provisioning_profile_plist(
                &VAULT_PROVISIONING_PROFILES[0],
                valid_profile,
                future_now
            )
            .is_err()
        );
        // Wrong target spec (UUID/app-id mismatch) rejected.
        assert!(
            validate_vault_provisioning_profile_plist(
                &VAULT_PROVISIONING_PROFILES[1],
                valid_profile,
                now
            )
            .is_err()
        );
        // Bare "*" wildcard in entitlement string array is rejected.
        let bare_wildcard_profile = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
    <key>UUID</key><string>016f37d9-ff26-4f2c-9df0-69b1a68e6e8f</string>
    <key>Platform</key><array><string>OSX</string></array>
    <key>TeamIdentifier</key><array><string>9SVJ4SYB9B</string></array>
    <key>ProvisionsAllDevices</key><true/>
    <key>ExpirationDate</key><date>2044-10-08T23:23:22Z</date>
    <key>Entitlements</key><dict>
        <key>com.apple.application-identifier</key><string>9SVJ4SYB9B.com.nckrtl.vault.mac</string>
        <key>com.apple.developer.team-identifier</key><string>9SVJ4SYB9B</string>
        <key>com.apple.developer.authentication-services.autofill-credential-provider</key><true/>
        <key>com.apple.security.application-groups</key><array><string>*</string></array>
        <key>keychain-access-groups</key><array><string>*</string></array>
    </dict>
</dict></plist>"#;
        assert!(
            validate_vault_provisioning_profile_plist(
                &VAULT_PROVISIONING_PROFILES[0],
                bare_wildcard_profile,
                now
            )
            .is_err()
        );
    }
}
