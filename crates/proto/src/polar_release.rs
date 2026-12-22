//! Shared protocol types, constants, budgets, and policy for the `macos.polar_release` action.
//!
//! `macos.polar_release` is a Hub-only internal sealed action targeting the physical signing Mac
//! (`nick`). It splits automated Conn iOS release delivery to Nick's paired iPhone (`Polar`) into
//! two strictly bounded, fail-closed phases:
//!
//! 1. `phase = "prepare"` ([`PolarOrder::Prepare`] -> [`PolarReceipt::Prepared`]): verifies the
//!    physical `nick` host and active primary Aqua session, streams the Hub-staged CI-attested
//!    unsigned iOS `Conn.app` ZIP from `nick`'s JetStream in-bucket, validates its digest, ZIP
//!    containment, `Info.plist` (`OrbitAppCommit == source_commit`), and thin arm64 iOS Mach-O,
//!    allocates and persists a strictly monotonic decimal build number (`> installed Polar`,
//!    `> 144`, and `> local high-water`), stamps ONLY `CFBundleVersion` via `/usr/bin/plutil` and
//!    repacks via `/usr/bin/ditto`, assembles immutable v2 release evidence on the host, and
//!    retains both privately with zero VMPal VMs.
//! 2. `phase = "deliver"` ([`PolarOrder::Deliver`] -> [`PolarReceipt::Delivered`]): revalidates
//!    the exact same successful prepared run on `nick` (binding `release_id`, `source_commit`,
//!    `ci_run_id`, `ci_run_attempt`, `build_number`, `unsigned_sha256`, and `evidence_sha256`),
//!    refuses fresh signing after any ambiguous prior delivery, and runs the embedded trusted
//!    `ios_release.py` under `/usr/local/bin/python3 -I` with `Conn-Release.xcent` and pinned
//!    Polar config to perform a strictly newer in-place install (`app_launched: false`).

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::macos_signing::{ObjectKey, Sha256Hex, is_valid_source_commit};

/// The sole Orbit physical macOS node permitted to execute `macos.polar_release`.
pub const POLAR_HOST: &str = "nick";

/// Node capability advertised by `orbit-agent` builds that accept CI-built unsigned iOS artifacts
/// over JetStream object storage in `macos.polar_release` (`phase = "prepare"`).
///
/// The Hub gates CI-artifact `PolarOrder::Prepare` dispatch on `nick` advertising this capability
/// so rolling upgrades wait cleanly instead of sending an unsupported order schema.
pub const POLAR_CI_ARTIFACT_CAPABILITY: &str = "macos.polar_release.ci_artifact";

/// Node capability advertised by `orbit-agent` builds that support multi-app Polar iOS delivery
/// (`app != commander`, per-app ledgers/config directories, and nested `.appex` extensions).
///
/// The Hub gates non-`Commander` `macos.polar_release` dispatch on `nick` advertising this
/// capability so rolling upgrades never send an `"app": "operator"` order to an older agent.
pub const POLAR_MULTI_APP_CAPABILITY: &str = "macos.polar_release.multi_app";

/// The public GitHub repository approved for Commander (`Conn.app`) Polar release builds.
pub const APPROVED_REPOSITORY: &str = "hardimpactdev/orbit";

/// The public GitHub repository approved for Operator (`Operator.app`) Polar release builds.
pub const OPERATOR_REPOSITORY: &str = "hardimpactdev/operator";

/// The public GitHub repository approved for Vault (`Vault.app`) Polar release builds.
pub const VAULT_REPOSITORY: &str = "hardimpactdev/vault";

/// The sole Git ref recorded and accepted for Polar release builds.
pub const APPROVED_REF: &str = "refs/heads/main";

/// Expected iOS bundle identifier for Conn on Polar.
pub const POLAR_BUNDLE_ID: &str = "com.nckrtl.conn.ios";

/// Expected Apple Developer TeamIdentifier for Polar signing.
pub const POLAR_TEAM_ID: &str = "9SVJ4SYB9B";

/// Minimum baseline build number floor for Commander: allocated builds must be strictly greater
/// than this value (as well as strictly greater than the installed Polar build and local
/// high-water).
pub const POLAR_BASELINE_BUILD_NUMBER: u64 = 144;

/// Static closed specification for one nested `.appex` extension inside an [`ApprovedPolarApp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ApprovedPolarExtension {
    /// Extension bundle directory name (e.g. `"OperatorKeyboard.appex"`).
    pub bundle_name: &'static str,
    /// Relative path under the outer `.app` directory (e.g. `"PlugIns/OperatorKeyboard.appex"`).
    pub bundle_rel_path: &'static str,
    /// Exact iOS bundle identifier (e.g. `"com.nckrtl.operator.ios.keyboard"`).
    pub bundle_id: &'static str,
    /// Exact Mach-O executable filename inside the `.appex` bundle.
    pub executable_name: &'static str,
    /// Required `NSExtension.NSExtensionPointIdentifier` inside the `.appex/Info.plist`.
    pub extension_point_id: &'static str,
    /// Provisioning profile filename inside `~/.config/<signing_config_dir>/`.
    pub profile_filename: &'static str,
    /// Release entitlements `.xcent` filename inside `~/.config/<signing_config_dir>/`.
    pub xcent_filename: &'static str,
    /// Exact required `com.apple.security.application-groups` entries (empty when unused).
    pub required_app_groups: &'static [&'static str],
    /// Exact required `keychain-access-groups` entries.
    pub required_keychain_access_groups: &'static [&'static str],
    /// Whether `com.apple.developer.authentication-services.autofill-credential-provider = true`
    /// is required and allowed on this extension target.
    pub requires_autofill_credential_provider: bool,
    /// Exact direct-child `.bundle` resource directories permitted inside this `.appex`
    /// (still enforcing zero Mach-Os, executables, symlinks, `_CodeSignature`, or nested bundles).
    pub allowed_resource_bundles: &'static [&'static str],
    /// Exact top-level `.js` resource filenames permitted directly inside this `.appex`
    /// (e.g. Safari Web Extension scripts; `.js` remains forbidden everywhere else).
    pub allowed_top_level_js: &'static [&'static str],
}

/// Nested custom keyboard extension shipped inside iOS `Operator.app`.
pub const OPERATOR_KEYBOARD_EXT: ApprovedPolarExtension = ApprovedPolarExtension {
    bundle_name: "OperatorKeyboard.appex",
    bundle_rel_path: "PlugIns/OperatorKeyboard.appex",
    bundle_id: "com.nckrtl.operator.ios.keyboard",
    executable_name: "OperatorKeyboard",
    extension_point_id: "com.apple.keyboard-service",
    profile_filename: "operator-keyboard.mobileprovision",
    xcent_filename: "OperatorKeyboard-Release.xcent",
    required_app_groups: &["group.com.nckrtl.operator"],
    required_keychain_access_groups: &["9SVJ4SYB9B.com.nckrtl.operator.ios.keyboard"],
    requires_autofill_credential_provider: false,
    allowed_resource_bundles: &[],
    allowed_top_level_js: &[],
};

/// Nested Live Activity WidgetKit extension shipped inside iOS `Operator.app`.
pub const OPERATOR_RECORDING_EXT: ApprovedPolarExtension = ApprovedPolarExtension {
    bundle_name: "OperatorRecording.appex",
    bundle_rel_path: "PlugIns/OperatorRecording.appex",
    bundle_id: "com.nckrtl.operator.ios.recording",
    executable_name: "OperatorRecording",
    extension_point_id: "com.apple.widgetkit-extension",
    profile_filename: "operator-recording.mobileprovision",
    xcent_filename: "OperatorRecording-Release.xcent",
    required_app_groups: &[],
    required_keychain_access_groups: &["9SVJ4SYB9B.com.nckrtl.operator.ios.recording"],
    requires_autofill_credential_provider: false,
    allowed_resource_bundles: &[],
    allowed_top_level_js: &[],
};

const OPERATOR_EXTENSIONS: &[ApprovedPolarExtension] =
    &[OPERATOR_KEYBOARD_EXT, OPERATOR_RECORDING_EXT];

/// Nested AutoFill Credential Provider extension shipped inside iOS `Vault.app`.
pub const VAULT_AUTOFILL_EXT: ApprovedPolarExtension = ApprovedPolarExtension {
    bundle_name: "VaultAutoFill.appex",
    bundle_rel_path: "PlugIns/VaultAutoFill.appex",
    bundle_id: "com.nckrtl.vault.autofill",
    executable_name: "VaultAutoFill",
    extension_point_id: "com.apple.authentication-services-credential-provider-ui",
    profile_filename: "vault-autofill.mobileprovision",
    xcent_filename: "VaultAutoFill-Release.xcent",
    required_app_groups: &["group.com.nckrtl.vault"],
    required_keychain_access_groups: &["9SVJ4SYB9B.com.nckrtl.vault.shared"],
    requires_autofill_credential_provider: true,
    allowed_resource_bundles: &["DesignKit_DesignKit.bundle"],
    allowed_top_level_js: &[],
};

/// Nested Safari Web Extension shipped inside iOS `Vault.app`.
pub const VAULT_SAFARI_EXT: ApprovedPolarExtension = ApprovedPolarExtension {
    bundle_name: "VaultSafari.appex",
    bundle_rel_path: "PlugIns/VaultSafari.appex",
    bundle_id: "com.nckrtl.vault.safari",
    executable_name: "VaultSafari",
    extension_point_id: "com.apple.Safari.web-extension",
    profile_filename: "vault-safari.mobileprovision",
    xcent_filename: "VaultSafari-Release.xcent",
    required_app_groups: &["group.com.nckrtl.vault"],
    required_keychain_access_groups: &["9SVJ4SYB9B.com.nckrtl.vault.shared"],
    requires_autofill_credential_provider: false,
    allowed_resource_bundles: &["DesignKit_DesignKit.bundle"],
    allowed_top_level_js: &[
        "background.js",
        "content.js",
        "inline.js",
        "picker.js",
        "setup.js",
    ],
};

const VAULT_EXTENSIONS: &[ApprovedPolarExtension] = &[VAULT_AUTOFILL_EXT, VAULT_SAFARI_EXT];

/// Closed declarative allowlist of iOS applications approved for automated Polar delivery on
/// `nick`.
///
/// Defaults to [`Self::Commander`] so legacy orders, receipts, and SQLite rows without an `"app"`
/// field remain 100% backwards compatible across rolling Hub <-> `nick` upgrades.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ApprovedPolarApp {
    /// Conn / Commander iOS (`Conn.app`, `com.nckrtl.conn.ios`) from `hardimpactdev/orbit`.
    #[default]
    Commander,
    /// Operator iOS (`Operator.app`, `com.nckrtl.operator.ios` + `.appex` extensions) from
    /// `hardimpactdev/operator`.
    Operator,
    /// Vault iOS (`Vault.app`, `com.nckrtl.vault` + `VaultAutoFill.appex` + `VaultSafari.appex`)
    /// from `hardimpactdev/vault`.
    Vault,
}

impl ApprovedPolarApp {
    /// All approved Polar apps in deterministic order.
    pub const ALL: [Self; 3] = [Self::Commander, Self::Operator, Self::Vault];

    /// Returns `true` when `self` is the default [`Self::Commander`] app (used for backwards-
    /// compatible wire serialization on [`PolarOrder`]).
    #[must_use]
    pub const fn is_commander(&self) -> bool {
        matches!(self, Self::Commander)
    }

    /// Returns `true` when dispatching this app requires `nick` to advertise
    /// [`POLAR_MULTI_APP_CAPABILITY`].
    #[must_use]
    pub const fn requires_multi_app_capability(self) -> bool {
        !matches!(self, Self::Commander)
    }

    /// Stable machine-readable snake_case app slug (`"commander"`, `"operator"`, `"vault"`).
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Commander => "commander",
            Self::Operator => "operator",
            Self::Vault => "vault",
        }
    }

    /// Approved GitHub `owner/name` repository producing this app's unsigned iOS builds.
    #[must_use]
    pub const fn repository(self) -> &'static str {
        match self {
            Self::Commander => APPROVED_REPOSITORY,
            Self::Operator => OPERATOR_REPOSITORY,
            Self::Vault => VAULT_REPOSITORY,
        }
    }

    /// Expected top-level `.app` bundle directory name.
    #[must_use]
    pub const fn bundle_name(self) -> &'static str {
        match self {
            Self::Commander => "Conn.app",
            Self::Operator => "Operator.app",
            Self::Vault => "Vault.app",
        }
    }

    /// Expected outer iOS `CFBundleIdentifier`.
    #[must_use]
    pub const fn bundle_id(self) -> &'static str {
        match self {
            Self::Commander => POLAR_BUNDLE_ID,
            Self::Operator => "com.nckrtl.operator.ios",
            Self::Vault => "com.nckrtl.vault",
        }
    }

    /// Expected outer Mach-O `CFBundleExecutable`.
    #[must_use]
    pub const fn executable_name(self) -> &'static str {
        match self {
            Self::Commander => "Conn",
            Self::Operator => "Operator",
            Self::Vault => "Vault",
        }
    }

    /// Expected outer `CFBundleDisplayName`.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Commander => "Commander",
            Self::Operator => "Operator",
            Self::Vault => "Vault",
        }
    }

    /// Expected `Info.plist` key binding the full 40-character lowercase Git commit SHA.
    #[must_use]
    pub const fn commit_plist_key(self) -> &'static str {
        match self {
            Self::Commander => "OrbitAppCommit",
            Self::Operator => "OperatorCommit",
            Self::Vault => "VaultCommit",
        }
    }

    /// Expected Xcode scheme recorded in immutable release evidence.
    #[must_use]
    pub const fn scheme(self) -> &'static str {
        match self {
            Self::Commander => "Conn",
            Self::Operator => "Operator",
            Self::Vault => "Vault",
        }
    }

    /// Expected Xcode project path recorded in immutable release evidence.
    #[must_use]
    pub const fn project_path(self) -> &'static str {
        match self {
            Self::Commander => "conn/apps/ios/Conn.xcodeproj",
            Self::Operator => "ios/Operator.xcodeproj",
            Self::Vault => "Vault.xcodeproj",
        }
    }

    /// Minimum baseline build number floor: allocated builds must be strictly greater than this.
    #[must_use]
    pub const fn baseline_build_number(self) -> u64 {
        match self {
            Self::Commander => POLAR_BASELINE_BUILD_NUMBER,
            Self::Operator => 45,
            Self::Vault => 139,
        }
    }

    /// Leaf directory under `~/.config/` on `nick` holding this app's signing profiles & `.xcent`.
    #[must_use]
    pub const fn signing_config_dir(self) -> &'static str {
        match self {
            Self::Commander => "conn-ios-signing",
            Self::Operator => "operator-ios-signing",
            Self::Vault => "vault-ios-signing",
        }
    }

    /// Outer provisioning profile filename inside `~/.config/<signing_config_dir>/`.
    #[must_use]
    pub const fn outer_profile_filename(self) -> &'static str {
        match self {
            Self::Commander => "conn.mobileprovision",
            Self::Operator => "operator.mobileprovision",
            Self::Vault => "vault.mobileprovision",
        }
    }

    /// Outer release entitlements `.xcent` filename inside `~/.config/<signing_config_dir>/`.
    #[must_use]
    pub const fn outer_xcent_filename(self) -> &'static str {
        match self {
            Self::Commander => "Conn-Release.xcent",
            Self::Operator => "Operator-Release.xcent",
            Self::Vault => "Vault-Release.xcent",
        }
    }

    /// Exact required `com.apple.security.application-groups` entries for the outer `.app`.
    #[must_use]
    pub const fn required_app_groups(self) -> &'static [&'static str] {
        match self {
            Self::Commander => &[],
            Self::Operator => &["group.com.nckrtl.operator"],
            Self::Vault => &["group.com.nckrtl.vault"],
        }
    }

    /// Exact required `keychain-access-groups` entries for the outer `.app`.
    #[must_use]
    pub const fn required_keychain_access_groups(self) -> &'static [&'static str] {
        match self {
            Self::Commander => &["9SVJ4SYB9B.com.nckrtl.conn.ios"],
            Self::Operator => &["9SVJ4SYB9B.com.nckrtl.operator.ios"],
            Self::Vault => &["9SVJ4SYB9B.com.nckrtl.vault.shared"],
        }
    }

    /// Whether `com.apple.developer.authentication-services.autofill-credential-provider = true`
    /// is required and allowed on the outer `.app`.
    #[must_use]
    pub const fn requires_autofill_credential_provider(self) -> bool {
        matches!(self, Self::Vault)
    }

    /// Exact required `VaultKeychainGroup` string inside outer and nested `.appex` `Info.plist`s
    /// when applicable (`Some("9SVJ4SYB9B.com.nckrtl.vault.shared")` for `Vault`).
    #[must_use]
    pub const fn required_vault_keychain_group_plist(self) -> Option<&'static str> {
        match self {
            Self::Commander | Self::Operator => None,
            Self::Vault => Some("9SVJ4SYB9B.com.nckrtl.vault.shared"),
        }
    }

    /// Closed static list of approved nested `.appex` extensions for this app, in deterministic
    /// signing order.
    #[must_use]
    pub const fn extensions(self) -> &'static [ApprovedPolarExtension] {
        match self {
            Self::Commander => &[],
            Self::Operator => OPERATOR_EXTENSIONS,
            Self::Vault => VAULT_EXTENSIONS,
        }
    }

    /// Builds the canonical `release_id` for a validated 40-char lowercase Git SHA:
    /// - `Self::Commander`: `"polar-<40hex>"` (exact backwards compatibility)
    /// - `Self::Operator`: `"polar-operator-<40hex>"`
    /// - `Self::Vault`: `"polar-vault-<40hex>"`
    #[must_use]
    pub fn release_id_for_commit(self, source_commit: &str) -> Option<String> {
        if !is_valid_source_commit(source_commit) {
            return None;
        }
        Some(match self {
            Self::Commander => format!("polar-{source_commit}"),
            Self::Operator => format!("polar-operator-{source_commit}"),
            Self::Vault => format!("polar-vault-{source_commit}"),
        })
    }

    /// Validates a canonical `release_id` for this app.
    #[must_use]
    pub fn is_valid_release_id(self, release_id: &str) -> bool {
        let prefix = match self {
            Self::Commander => "polar-",
            Self::Operator => "polar-operator-",
            Self::Vault => "polar-vault-",
        };
        release_id
            .strip_prefix(prefix)
            .is_some_and(is_valid_source_commit)
    }
}

impl fmt::Display for ApprovedPolarApp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.slug())
    }
}

/// Maximum unsigned `Conn.app` ZIP size accepted or retained (256 MiB, matching `ios_release.py`).
pub const MAX_UNSIGNED_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum immutable release evidence JSON size accepted or retained (8 MiB).
pub const MAX_EVIDENCE_BYTES: u64 = 8 * 1024 * 1024;

/// Overall timeout budget for `phase = "prepare"` (10 minutes, including cleanup margin).
pub const PREPARE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Overall timeout budget for `phase = "deliver"` (15 minutes, including cleanup margin).
pub const DELIVER_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Cleanup safety margin reserved inside each phase budget so scratch staging is torn down before
/// the order deadline expires.
pub const CLEANUP_MARGIN: Duration = Duration::from_secs(3 * 60);

/// Active work budget for `phase = "prepare"` before reserving [`CLEANUP_MARGIN`] (7 minutes).
pub const PREPARE_WORK_BUDGET: Duration = Duration::from_secs(7 * 60);

/// Active work budget for `phase = "deliver"` before reserving [`CLEANUP_MARGIN`] (12 minutes).
pub const DELIVER_WORK_BUDGET: Duration = Duration::from_secs(12 * 60);

/// Exact JSON field names emitted on [`PolarReceipt::Prepared`].
pub const PREPARED_RECEIPT_FIELDS: &[&str] = &[
    "phase",
    "app",
    "release_id",
    "source_commit",
    "marketing_version",
    "build_number",
    "unsigned_sha256",
    "evidence_sha256",
    "unsigned_bytes",
];

/// Exact JSON field names emitted on [`PolarReceipt::Delivered`].
pub const DELIVERED_RECEIPT_FIELDS: &[&str] = &[
    "phase",
    "app",
    "release_id",
    "source_commit",
    "marketing_version",
    "build_number",
    "unsigned_sha256",
    "status",
    "signed_sha256",
    "app_launched",
];

/// Stable machine-readable error codes returned by `macos.polar_release`.
///
/// Only [`UNAVAILABLE`], [`BUSY`], and [`SESSION_UNAVAILABLE`] are transient retryable errors;
/// authorization, host, policy, and evidence failures must never be retried automatically.
pub mod error_code {
    /// Order JSON or static policy validation failed before touching host tools or state.
    pub const VALIDATION_FAILED: &str = "validation.failed";
    /// Transient: Polar device unreachable/unpaired or object transfer temporarily unavailable.
    pub const UNAVAILABLE: &str = "polar.unavailable";
    /// Transient: another Polar release operation holds the host lock on `nick`.
    pub const BUSY: &str = "polar.busy";
    /// Transient: non-root daemon, inactive primary Aqua GUI session, or non-interactive Keychain locked.
    pub const SESSION_UNAVAILABLE: &str = "polar.session_unavailable";
    /// Non-retryable: action arrived on a node other than physical macOS host `nick` (or inside a VM).
    pub const HOST_REFUSED: &str = "polar.host_refused";
    /// Non-retryable: unauthorized source, bad pin, downgrade refusal, or signing/entitlements policy breach.
    pub const POLICY_VIOLATION: &str = "polar.policy_violation";
    /// Non-retryable: missing, stale, corrupt, or mismatched prepared release record, artifact, or evidence.
    pub const EVIDENCE_INVALID: &str = "polar.evidence_invalid";
    /// Non-retryable: prepare phase failed (artifact download mismatch, inspection, stamping, or retention).
    pub const PREPARE_FAILED: &str = "polar.prepare_failed";
    /// Non-retryable: deliver phase failed (ambiguous prior delivery, signing/verify failure, or Polar install failure).
    pub const DELIVER_FAILED: &str = "polar.deliver_failed";

    /// Returns `true` only for stable transient Polar error codes safe for bounded retry.
    ///
    /// Authorization, host, policy, and invalid-evidence errors always return `false`.
    #[must_use]
    pub fn is_transient(code: &str) -> bool {
        matches!(code, UNAVAILABLE | BUSY | SESSION_UNAVAILABLE)
    }
}

/// Builds the canonical `release_id` (`"polar-<40hex>"`) for a validated 40-char lowercase Git SHA.
#[must_use]
pub fn release_id_for_commit(source_commit: &str) -> Option<String> {
    is_valid_source_commit(source_commit).then(|| format!("polar-{source_commit}"))
}

/// Validates a canonical `release_id` (`"polar-<40hex>"`).
#[must_use]
pub fn is_valid_release_id(release_id: &str) -> bool {
    release_id
        .strip_prefix("polar-")
        .is_some_and(is_valid_source_commit)
}

/// Parses a strict positive base-10 integer build number (`^[1-9][0-9]*$`, no leading zeroes).
#[must_use]
pub fn parse_build_number(text: &str) -> Option<u64> {
    if text.is_empty()
        || text.len() > 19
        || text.starts_with('0')
        || !text.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    text.parse::<u64>().ok().filter(|&n| n > 0)
}

/// Validates an iOS marketing version (`MAJOR.MINOR` or `MAJOR.MINOR.PATCH`, matching
/// `conn/apps/ios/scripts/ios_release.py`).
#[must_use]
pub fn is_valid_marketing_version(version: &str) -> bool {
    if version.is_empty() || version.len() > 32 {
        return false;
    }
    let valid_part = |s: &str| {
        !s.is_empty()
            && s.bytes().all(|b| b.is_ascii_digit())
            && (s.len() == 1 || !s.starts_with('0'))
    };
    let mut parts = version.split('.');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(major), Some(minor), None, None) => valid_part(major) && valid_part(minor),
        (Some(major), Some(minor), Some(patch), None) => {
            valid_part(major) && valid_part(minor) && valid_part(patch)
        }
        _ => false,
    }
}

/// Hub-staged CI-verified unsigned iOS archive in `nick`'s JetStream in-bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolarObjectInput {
    /// Validated JetStream object key in `<prefix>-in-nick`.
    pub object: ObjectKey,
    /// Exact 64-character lowercase SHA-256 of the CI-verified unsigned iOS ZIP.
    pub sha256: Sha256Hex,
    /// Exact byte size of the CI-verified unsigned iOS ZIP (`1..=MAX_UNSIGNED_ARCHIVE_BYTES`).
    pub bytes: u64,
}

impl PolarObjectInput {
    /// Validates static object input invariants.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when `bytes` is zero or exceeds
    /// [`MAX_UNSIGNED_ARCHIVE_BYTES`].
    pub fn validate(&self) -> Result<(), String> {
        if self.bytes == 0 || self.bytes > MAX_UNSIGNED_ARCHIVE_BYTES {
            return Err(format!(
                "input.bytes {} must be within 1..={MAX_UNSIGNED_ARCHIVE_BYTES}",
                self.bytes
            ));
        }
        Ok(())
    }
}

/// Hub-approved sealed order payload for [`crate::action::MACOS_POLAR_RELEASE`].
///
/// Internally tagged by `"phase"` (`"prepare"` or `"deliver"`), rejecting unknown fields so
/// callers cannot inject untrusted paths, repositories, device IDs, or signing flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub enum PolarOrder {
    /// Stream CI-attested unsigned iOS `.app` ZIP from JetStream, validate bundle + Mach-O +
    /// commit plist binding (+ any declared `.appex` extensions), allocate monotonic build number,
    /// stamp `CFBundleVersion`, assemble immutable v2 evidence on `nick`, and retain privately.
    Prepare {
        /// Approved Polar app target (defaults to [`ApprovedPolarApp::Commander`]; omitted on the
        /// wire for `Commander` so rolling upgrades remain compatible with older `nick` agents).
        #[serde(default, skip_serializing_if = "ApprovedPolarApp::is_commander")]
        app: ApprovedPolarApp,
        /// Canonical release identifier matching `app.release_id_for_commit(source_commit)`.
        release_id: String,
        /// Immutable 40-character lowercase Git commit SHA on `app.repository()` `main`.
        source_commit: String,
        /// Positive GitHub Actions workflow run ID that produced and verified the iOS input.
        ci_run_id: u64,
        /// Positive GitHub Actions run attempt number.
        ci_run_attempt: u32,
        /// Positive GitHub Actions artifact ID of the verified unsigned iOS input.
        ci_artifact_id: u64,
        /// Staged CI-verified unsigned iOS archive in `nick`'s JetStream in-bucket.
        input: PolarObjectInput,
    },
    /// Revalidate the exact retained prepared release and run trusted `ios_release.py` to sign and
    /// install in-place on Polar without launching the app.
    Deliver {
        /// Approved Polar app target (defaults to [`ApprovedPolarApp::Commander`]; omitted on the
        /// wire for `Commander` so rolling upgrades remain compatible with older `nick` agents).
        #[serde(default, skip_serializing_if = "ApprovedPolarApp::is_commander")]
        app: ApprovedPolarApp,
        /// Canonical release identifier matching `app.release_id_for_commit(source_commit)`.
        release_id: String,
        /// Immutable 40-character lowercase Git commit SHA on `app.repository()` `main`.
        source_commit: String,
        /// Positive GitHub Actions workflow run ID matching the prepared run.
        ci_run_id: u64,
        /// Positive GitHub Actions run attempt matching the prepared run.
        ci_run_attempt: u32,
        /// Exact decimal build number allocated during `prepare` (must exceed `app.baseline_build_number()`).
        build_number: String,
        /// Exact 64-character lowercase SHA-256 of the prepared unsigned iOS `.app` ZIP.
        unsigned_sha256: Sha256Hex,
        /// Exact 64-character lowercase SHA-256 of the prepared immutable `evidence.json`.
        evidence_sha256: Sha256Hex,
    },
}

impl PolarOrder {
    /// Returns the approved Polar app targeted by this order.
    #[must_use]
    pub const fn app(&self) -> ApprovedPolarApp {
        match self {
            Self::Prepare { app, .. } | Self::Deliver { app, .. } => *app,
        }
    }

    /// Returns the order's canonical `release_id`.
    #[must_use]
    pub fn release_id(&self) -> &str {
        match self {
            Self::Prepare { release_id, .. } | Self::Deliver { release_id, .. } => release_id,
        }
    }

    /// Returns the order's pinned `source_commit`.
    #[must_use]
    pub fn source_commit(&self) -> &str {
        match self {
            Self::Prepare { source_commit, .. } | Self::Deliver { source_commit, .. } => {
                source_commit
            }
        }
    }

    /// Returns the order's `ci_run_id`.
    #[must_use]
    pub const fn ci_run_id(&self) -> u64 {
        match self {
            Self::Prepare { ci_run_id, .. } | Self::Deliver { ci_run_id, .. } => *ci_run_id,
        }
    }

    /// Returns the order's `ci_run_attempt`.
    #[must_use]
    pub const fn ci_run_attempt(&self) -> u32 {
        match self {
            Self::Prepare { ci_run_attempt, .. } | Self::Deliver { ci_run_attempt, .. } => {
                *ci_run_attempt
            }
        }
    }

    /// Returns the total timeout budget for this phase (including [`CLEANUP_MARGIN`]).
    #[must_use]
    pub const fn timeout(&self) -> Duration {
        match self {
            Self::Prepare { .. } => PREPARE_TIMEOUT,
            Self::Deliver { .. } => DELIVER_TIMEOUT,
        }
    }

    /// Returns the active work budget for this phase before reserving [`CLEANUP_MARGIN`].
    #[must_use]
    pub const fn work_budget(&self) -> Duration {
        match self {
            Self::Prepare { .. } => PREPARE_WORK_BUDGET,
            Self::Deliver { .. } => DELIVER_WORK_BUDGET,
        }
    }

    /// Validates static order invariants before touching host state, VMs, or Apple tools.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when any identifier, commit SHA, CI run metadata, or
    /// build number violates the closed Polar release contract.
    pub fn validate(&self) -> Result<(), String> {
        let app = self.app();
        let source_commit = self.source_commit();
        let Some(expected_release_id) = app.release_id_for_commit(source_commit) else {
            return Err(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            );
        };
        if self.release_id() != expected_release_id {
            return Err(format!(
                "release_id must match canonical {expected_release_id} for app {}",
                app.slug()
            ));
        }
        if self.ci_run_id() == 0 {
            return Err("ci_run_id must be a positive integer".into());
        }
        if self.ci_run_attempt() == 0 {
            return Err("ci_run_attempt must be a positive integer".into());
        }
        match self {
            Self::Prepare {
                ci_artifact_id,
                input,
                ..
            } => {
                if *ci_artifact_id == 0 {
                    return Err("ci_artifact_id must be a positive integer".into());
                }
                input.validate()?;
            }
            Self::Deliver { build_number, .. } => {
                let parsed = parse_build_number(build_number).ok_or_else(|| {
                    "build_number must be a positive base-10 decimal integer string".to_owned()
                })?;
                let baseline = app.baseline_build_number();
                if parsed <= baseline {
                    return Err(format!(
                        "build_number {parsed} must be strictly greater than baseline {baseline} for app {}",
                        app.slug()
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Closed delivery outcome reported by [`PolarReceipt::Delivered`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    /// Verified newer build was signed, retained, installed in-place on Polar, and confirmed.
    Installed,
    /// Exact same prepared build/digest was already verified installed on Polar (idempotent replay).
    AlreadyInstalled,
    /// Polar already held the exact same `(marketing_version, build_number)` from another install.
    SkippedEqual,
}

impl DeliveryStatus {
    /// Returns the wire snake_case string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::AlreadyInstalled => "already_installed",
            Self::SkippedEqual => "skipped_equal",
        }
    }
}

impl fmt::Display for DeliveryStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed redacted receipt returned by [`crate::action::MACOS_POLAR_RELEASE`].
///
/// Never carries local filesystem paths, personal certificate labels, provisioning profiles,
/// UDIDs, CoreDevice IDs, or secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum PolarReceipt {
    /// Receipt for a completed `phase = "prepare"` order.
    Prepared {
        /// Approved Polar app target (defaults to [`ApprovedPolarApp::Commander`] for legacy receipts).
        #[serde(default)]
        app: ApprovedPolarApp,
        /// Canonical release identifier matching `app.release_id_for_commit(source_commit)`.
        release_id: String,
        /// Pinned 40-character lowercase Git commit SHA.
        source_commit: String,
        /// Verified `CFBundleShortVersionString` read from `<App>.app/Info.plist`.
        marketing_version: String,
        /// Allocated monotonic decimal `CFBundleVersion` persisted for this release.
        build_number: String,
        /// SHA-256 digest of the privately retained unsigned `<App>.app` ZIP.
        unsigned_sha256: Sha256Hex,
        /// SHA-256 digest of the privately retained immutable `evidence.json`.
        evidence_sha256: Sha256Hex,
        /// Exact byte size of the retained unsigned `<App>.app` ZIP.
        unsigned_bytes: u64,
    },
    /// Receipt for a completed `phase = "deliver"` order.
    Delivered {
        /// Approved Polar app target (defaults to [`ApprovedPolarApp::Commander`] for legacy receipts).
        #[serde(default)]
        app: ApprovedPolarApp,
        /// Canonical release identifier matching `app.release_id_for_commit(source_commit)`.
        release_id: String,
        /// Pinned 40-character lowercase Git commit SHA.
        source_commit: String,
        /// Verified `CFBundleShortVersionString`.
        marketing_version: String,
        /// Verified decimal `CFBundleVersion`.
        build_number: String,
        /// SHA-256 digest of the unsigned `<App>.app` ZIP bound to this delivery.
        unsigned_sha256: Sha256Hex,
        /// Closed delivery status (`installed`, `already_installed`, or `skipped_equal`).
        status: DeliveryStatus,
        /// SHA-256 digest of the privately retained signed `<App>.app` ZIP when signed/replayed.
        signed_sha256: Option<Sha256Hex>,
        /// Always `false`: Polar release never launches the app.
        app_launched: bool,
    },
}

impl PolarReceipt {
    /// Returns the approved Polar app reported by this receipt.
    #[must_use]
    pub const fn app(&self) -> ApprovedPolarApp {
        match self {
            Self::Prepared { app, .. } | Self::Delivered { app, .. } => *app,
        }
    }

    /// Verifies this receipt matches the Hub-approved [`PolarOrder`] and static policy invariants.
    ///
    /// # Errors
    /// Returns a human-readable diagnostic when phase, app, identifiers, digests, version/build
    /// bounds, status/signature pairing, or `app_launched == false` are violated.
    pub fn validate_against(&self, order: &PolarOrder) -> Result<(), String> {
        match (order, self) {
            (
                PolarOrder::Prepare {
                    app: want_app,
                    release_id: want_release,
                    source_commit: want_commit,
                    ..
                },
                Self::Prepared {
                    app,
                    release_id,
                    source_commit,
                    marketing_version,
                    build_number,
                    unsigned_bytes,
                    ..
                },
            ) => {
                if app != want_app {
                    return Err("receipt app does not match prepare order".into());
                }
                if release_id != want_release {
                    return Err("receipt release_id does not match prepare order".into());
                }
                if source_commit != want_commit {
                    return Err("receipt source_commit does not match prepare order".into());
                }
                if !is_valid_marketing_version(marketing_version) {
                    return Err("receipt marketing_version is invalid".into());
                }
                let parsed_build = parse_build_number(build_number)
                    .ok_or_else(|| "receipt build_number is invalid".to_owned())?;
                let baseline = want_app.baseline_build_number();
                if parsed_build <= baseline {
                    return Err(format!(
                        "receipt build_number {parsed_build} must exceed baseline {baseline} for app {}",
                        want_app.slug()
                    ));
                }
                if *unsigned_bytes == 0 || *unsigned_bytes > MAX_UNSIGNED_ARCHIVE_BYTES {
                    return Err(format!(
                        "receipt unsigned_bytes {unsigned_bytes} must be within 1..={MAX_UNSIGNED_ARCHIVE_BYTES}"
                    ));
                }
                Ok(())
            }
            (
                PolarOrder::Deliver {
                    app: want_app,
                    release_id: want_release,
                    source_commit: want_commit,
                    build_number: want_build,
                    unsigned_sha256: want_unsigned,
                    ..
                },
                Self::Delivered {
                    app,
                    release_id,
                    source_commit,
                    marketing_version,
                    build_number,
                    unsigned_sha256,
                    status,
                    signed_sha256,
                    app_launched,
                },
            ) => {
                if app != want_app {
                    return Err("receipt app does not match deliver order".into());
                }
                if release_id != want_release {
                    return Err("receipt release_id does not match deliver order".into());
                }
                if source_commit != want_commit {
                    return Err("receipt source_commit does not match deliver order".into());
                }
                if !is_valid_marketing_version(marketing_version) {
                    return Err("receipt marketing_version is invalid".into());
                }
                if build_number != want_build {
                    return Err("receipt build_number does not match deliver order".into());
                }
                if unsigned_sha256 != want_unsigned {
                    return Err("receipt unsigned_sha256 does not match deliver order".into());
                }
                if *app_launched {
                    return Err("receipt must confirm app_launched is false".into());
                }
                match status {
                    DeliveryStatus::Installed | DeliveryStatus::AlreadyInstalled
                        if signed_sha256.is_none() =>
                    {
                        return Err(format!(
                            "receipt status {status} requires a verified signed_sha256"
                        ));
                    }
                    DeliveryStatus::SkippedEqual if signed_sha256.is_some() => {
                        return Err(
                            "receipt status skipped_equal must not carry signed_sha256".into()
                        );
                    }
                    _ => {}
                }
                Ok(())
            }
            _ => Err("receipt phase does not match order phase".into()),
        }
    }
}

/// Strict XML `Info.plist` parsing and validation helpers shared between `orbit-agent` and tests.
#[cfg(feature = "macos-signing-plist")]
pub mod plist_validation {
    pub use plist::{Dictionary as PlistDictionary, Value as PlistValue};

    use super::{ApprovedPolarApp, ApprovedPolarExtension, is_valid_marketing_version};

    /// Parses an XML (or binary) Apple property list into a top-level dictionary.
    ///
    /// # Errors
    /// Returns a diagnostic when the input is not a valid plist dictionary.
    pub fn parse_plist_dict(bytes: &[u8]) -> Result<plist::Dictionary, String> {
        let value = plist::Value::from_reader(std::io::Cursor::new(bytes))
            .map_err(|_| "Info.plist is not a valid Apple property list".to_owned())?;
        value
            .into_dictionary()
            .ok_or_else(|| "Info.plist root must be a dictionary".to_owned())
    }

    /// Validates required outer `<App>.app/Info.plist` fields for `app`, returning its validated
    /// `CFBundleShortVersionString`.
    ///
    /// # Errors
    /// Returns a diagnostic when any required identifier, platform, commit binding, or build
    /// number violates the closed Polar app contract.
    pub fn validate_outer_ios_info_plist(
        dict: &plist::Dictionary,
        app: ApprovedPolarApp,
        expected_source_commit: &str,
        expected_build_number: Option<u64>,
    ) -> Result<String, String> {
        let check_str = |key: &str, want: &str| -> Result<(), String> {
            match dict.get(key).and_then(plist::Value::as_string) {
                Some(actual) if actual == want => Ok(()),
                _ => Err(format!(
                    "{} Info.plist {key} does not match expected Polar release policy",
                    app.bundle_name()
                )),
            }
        };
        if dict.contains_key("NSExtension") {
            return Err(format!(
                "{} Info.plist must not declare NSExtension",
                app.bundle_name()
            ));
        }
        check_str("CFBundleIdentifier", app.bundle_id())?;
        check_str("CFBundleExecutable", app.executable_name())?;
        check_str("CFBundlePackageType", "APPL")?;
        check_str("DTPlatformName", "iphoneos")?;
        check_str(app.commit_plist_key(), expected_source_commit)?;
        if let Some(expected_keychain_group) = app.required_vault_keychain_group_plist() {
            check_str("VaultKeychainGroup", expected_keychain_group)?;
        }

        let supported_platforms = dict
            .get("CFBundleSupportedPlatforms")
            .and_then(plist::Value::as_array)
            .ok_or_else(|| {
                format!(
                    "{} Info.plist CFBundleSupportedPlatforms must be ['iPhoneOS']",
                    app.bundle_name()
                )
            })?;
        let platforms_ok = supported_platforms.len() == 1
            && supported_platforms[0].as_string() == Some("iPhoneOS");
        if !platforms_ok {
            return Err(format!(
                "{} Info.plist CFBundleSupportedPlatforms must be ['iPhoneOS']",
                app.bundle_name()
            ));
        }

        if let Some(build_number) = expected_build_number {
            let want_build = build_number.to_string();
            check_str("CFBundleVersion", &want_build)?;
        }

        let marketing = dict
            .get("CFBundleShortVersionString")
            .and_then(plist::Value::as_string)
            .filter(|v| is_valid_marketing_version(v))
            .ok_or_else(|| {
                format!(
                    "{} Info.plist CFBundleShortVersionString is missing or invalid",
                    app.bundle_name()
                )
            })?;
        Ok(marketing.to_owned())
    }

    /// Validates a declared nested `.appex/Info.plist` against `ext` and outer app version parity.
    ///
    /// # Errors
    /// Returns a diagnostic when bundle ID, executable, package type (`XPC!`), extension point ID,
    /// marketing version parity, or stamped build number parity fail.
    pub fn validate_extension_ios_info_plist(
        dict: &plist::Dictionary,
        app: ApprovedPolarApp,
        ext: &ApprovedPolarExtension,
        expected_marketing_version: &str,
        expected_build_number: Option<u64>,
    ) -> Result<(), String> {
        let check_str = |key: &str, want: &str| -> Result<(), String> {
            match dict.get(key).and_then(plist::Value::as_string) {
                Some(actual) if actual == want => Ok(()),
                _ => Err(format!(
                    "{} Info.plist {key} does not match expected extension policy",
                    ext.bundle_name
                )),
            }
        };
        check_str("CFBundleIdentifier", ext.bundle_id)?;
        check_str("CFBundleExecutable", ext.executable_name)?;
        check_str("CFBundlePackageType", "XPC!")?;
        check_str("CFBundleShortVersionString", expected_marketing_version)?;
        if let Some(build_number) = expected_build_number {
            let want_build = build_number.to_string();
            check_str("CFBundleVersion", &want_build)?;
        }
        if let Some(expected_keychain_group) = app.required_vault_keychain_group_plist() {
            check_str("VaultKeychainGroup", expected_keychain_group)?;
        }
        let ext_point = dict
            .get("NSExtension")
            .and_then(plist::Value::as_dictionary)
            .and_then(|ns| ns.get("NSExtensionPointIdentifier"))
            .and_then(plist::Value::as_string);
        if ext_point != Some(ext.extension_point_id) {
            return Err(format!(
                "{} Info.plist NSExtension.NSExtensionPointIdentifier does not match expected {}",
                ext.bundle_name, ext.extension_point_id
            ));
        }
        Ok(())
    }

    /// Proves that `after` differs from `before` ONLY in the `CFBundleVersion` key.
    ///
    /// # Errors
    /// Returns a diagnostic if any other key was added, removed, or modified.
    pub fn verify_only_bundle_version_changed(
        before: &plist::Dictionary,
        after: &plist::Dictionary,
        label: &str,
    ) -> Result<(), String> {
        let mut lhs = before.clone();
        let mut rhs = after.clone();
        lhs.remove("CFBundleVersion");
        rhs.remove("CFBundleVersion");
        if lhs != rhs {
            return Err(format!(
                "stamping CFBundleVersion unexpectedly altered other keys in {label}"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::json;

    use super::*;

    const SAMPLE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const SAMPLE_SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SAMPLE_SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SAMPLE_SHA_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    fn sample_input() -> PolarObjectInput {
        PolarObjectInput {
            object: ObjectKey::parse("polar-in-0123456789ab-aaaaaaaaaaaaaaaa-a0").expect("key"),
            sha256: Sha256Hex::parse(SAMPLE_SHA_A).expect("sha"),
            bytes: 12_345_678,
        }
    }

    fn sample_prepare() -> PolarOrder {
        PolarOrder::Prepare {
            app: ApprovedPolarApp::Commander,
            release_id: release_id_for_commit(SAMPLE_COMMIT).expect("valid release id"),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 123_456,
            ci_run_attempt: 1,
            ci_artifact_id: 777_888,
            input: sample_input(),
        }
    }

    fn sample_deliver() -> PolarOrder {
        PolarOrder::Deliver {
            app: ApprovedPolarApp::Commander,
            release_id: release_id_for_commit(SAMPLE_COMMIT).expect("valid release id"),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 123_456,
            ci_run_attempt: 1,
            build_number: "145".into(),
            unsigned_sha256: Sha256Hex::parse(SAMPLE_SHA_A).expect("sha"),
            evidence_sha256: Sha256Hex::parse(SAMPLE_SHA_B).expect("sha"),
        }
    }

    fn sample_operator_prepare() -> PolarOrder {
        PolarOrder::Prepare {
            app: ApprovedPolarApp::Operator,
            release_id: ApprovedPolarApp::Operator
                .release_id_for_commit(SAMPLE_COMMIT)
                .expect("valid release id"),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 987_654,
            ci_run_attempt: 2,
            ci_artifact_id: 111_222,
            input: sample_input(),
        }
    }

    fn sample_operator_deliver(build_number: &str) -> PolarOrder {
        PolarOrder::Deliver {
            app: ApprovedPolarApp::Operator,
            release_id: ApprovedPolarApp::Operator
                .release_id_for_commit(SAMPLE_COMMIT)
                .expect("valid release id"),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 987_654,
            ci_run_attempt: 2,
            build_number: build_number.into(),
            unsigned_sha256: Sha256Hex::parse(SAMPLE_SHA_A).expect("sha"),
            evidence_sha256: Sha256Hex::parse(SAMPLE_SHA_B).expect("sha"),
        }
    }

    #[test]
    fn polar_orders_round_trip_with_internal_phase_tag_and_budgets() {
        let prep = sample_prepare();
        prep.validate().expect("prepare valid");
        assert_eq!(prep.app(), ApprovedPolarApp::Commander);
        assert_eq!(prep.timeout(), PREPARE_TIMEOUT);
        assert_eq!(prep.work_budget(), PREPARE_WORK_BUDGET);
        let prep_wire = serde_json::to_value(&prep).expect("serialize prepare");
        assert_eq!(prep_wire["phase"], json!("prepare"));
        assert!(
            prep_wire.get("app").is_none(),
            "commander order omits app for backwards compatibility with older nick agents"
        );
        assert_eq!(
            prep_wire["release_id"],
            json!(format!("polar-{SAMPLE_COMMIT}"))
        );
        let prep_back: PolarOrder = serde_json::from_value(prep_wire).expect("deserialize");
        assert_eq!(prep_back, prep);

        let deliv = sample_deliver();
        deliv.validate().expect("deliver valid");
        assert_eq!(deliv.app(), ApprovedPolarApp::Commander);
        assert_eq!(deliv.timeout(), DELIVER_TIMEOUT);
        assert_eq!(deliv.work_budget(), DELIVER_WORK_BUDGET);
        let deliv_wire = serde_json::to_value(&deliv).expect("serialize deliver");
        assert_eq!(deliv_wire["phase"], json!("deliver"));
        assert!(deliv_wire.get("app").is_none());
        assert_eq!(deliv_wire["build_number"], json!("145"));
        let deliv_back: PolarOrder = serde_json::from_value(deliv_wire).expect("deserialize");
        assert_eq!(deliv_back, deliv);

        // Operator orders serialize `"app": "operator"` explicitly and validate against baseline 45.
        let op_prep = sample_operator_prepare();
        op_prep.validate().expect("operator prepare valid");
        assert_eq!(op_prep.app(), ApprovedPolarApp::Operator);
        let op_prep_wire = serde_json::to_value(&op_prep).expect("serialize op prepare");
        assert_eq!(op_prep_wire["app"], json!("operator"));
        assert_eq!(
            op_prep_wire["release_id"],
            json!(format!("polar-operator-{SAMPLE_COMMIT}"))
        );
        assert_eq!(
            serde_json::from_value::<PolarOrder>(op_prep_wire).expect("round trip"),
            op_prep
        );

        let op_deliv = sample_operator_deliver("46");
        op_deliv.validate().expect("operator build 46 valid (> 45)");
        assert!(sample_operator_deliver("45").validate().is_err());
        assert!(sample_operator_deliver("44").validate().is_err());
    }

    #[test]
    fn approved_polar_app_metadata_and_extensions_match_locked_contract() {
        let cmd = ApprovedPolarApp::Commander;
        assert_eq!(cmd.slug(), "commander");
        assert_eq!(cmd.repository(), "hardimpactdev/orbit");
        assert_eq!(cmd.bundle_name(), "Conn.app");
        assert_eq!(cmd.bundle_id(), "com.nckrtl.conn.ios");
        assert_eq!(cmd.executable_name(), "Conn");
        assert_eq!(cmd.display_name(), "Commander");
        assert_eq!(cmd.commit_plist_key(), "OrbitAppCommit");
        assert_eq!(cmd.baseline_build_number(), 144);
        assert_eq!(cmd.signing_config_dir(), "conn-ios-signing");
        assert_eq!(cmd.outer_profile_filename(), "conn.mobileprovision");
        assert_eq!(cmd.outer_xcent_filename(), "Conn-Release.xcent");
        assert!(cmd.required_app_groups().is_empty());
        assert!(cmd.extensions().is_empty());
        assert!(!cmd.requires_multi_app_capability());
        assert_eq!(
            cmd.release_id_for_commit(SAMPLE_COMMIT).as_deref(),
            Some(format!("polar-{SAMPLE_COMMIT}").as_str())
        );

        let op = ApprovedPolarApp::Operator;
        assert_eq!(op.slug(), "operator");
        assert_eq!(op.repository(), "hardimpactdev/operator");
        assert_eq!(op.bundle_name(), "Operator.app");
        assert_eq!(op.bundle_id(), "com.nckrtl.operator.ios");
        assert_eq!(op.executable_name(), "Operator");
        assert_eq!(op.display_name(), "Operator");
        assert_eq!(op.commit_plist_key(), "OperatorCommit");
        assert_eq!(op.baseline_build_number(), 45);
        assert_eq!(op.signing_config_dir(), "operator-ios-signing");
        assert_eq!(op.outer_profile_filename(), "operator.mobileprovision");
        assert_eq!(op.outer_xcent_filename(), "Operator-Release.xcent");
        assert_eq!(op.required_app_groups(), &["group.com.nckrtl.operator"]);
        assert!(op.requires_multi_app_capability());
        assert_eq!(
            op.release_id_for_commit(SAMPLE_COMMIT).as_deref(),
            Some(format!("polar-operator-{SAMPLE_COMMIT}").as_str())
        );
        assert_eq!(op.extensions().len(), 2);
        assert_eq!(op.extensions()[0], OPERATOR_KEYBOARD_EXT);
        assert_eq!(op.extensions()[1], OPERATOR_RECORDING_EXT);
        assert_eq!(
            op.extensions()[0].bundle_rel_path,
            "PlugIns/OperatorKeyboard.appex"
        );
        assert_eq!(
            op.extensions()[0].required_app_groups,
            &["group.com.nckrtl.operator"]
        );
        assert_eq!(
            op.extensions()[1].bundle_rel_path,
            "PlugIns/OperatorRecording.appex"
        );
        assert!(op.extensions()[1].required_app_groups.is_empty());
        assert_eq!(
            cmd.required_keychain_access_groups(),
            &["9SVJ4SYB9B.com.nckrtl.conn.ios"]
        );
        assert!(!cmd.requires_autofill_credential_provider());
        assert_eq!(cmd.required_vault_keychain_group_plist(), None);
        assert_eq!(
            op.required_keychain_access_groups(),
            &["9SVJ4SYB9B.com.nckrtl.operator.ios"]
        );
        assert!(!op.requires_autofill_credential_provider());
        assert_eq!(op.required_vault_keychain_group_plist(), None);

        let vault = ApprovedPolarApp::Vault;
        assert_eq!(vault.slug(), "vault");
        assert_eq!(vault.repository(), "hardimpactdev/vault");
        assert_eq!(vault.bundle_name(), "Vault.app");
        assert_eq!(vault.bundle_id(), "com.nckrtl.vault");
        assert_eq!(vault.executable_name(), "Vault");
        assert_eq!(vault.display_name(), "Vault");
        assert_eq!(vault.commit_plist_key(), "VaultCommit");
        assert_eq!(vault.scheme(), "Vault");
        assert_eq!(vault.project_path(), "Vault.xcodeproj");
        assert_eq!(vault.baseline_build_number(), 139);
        assert_eq!(vault.signing_config_dir(), "vault-ios-signing");
        assert_eq!(vault.outer_profile_filename(), "vault.mobileprovision");
        assert_eq!(vault.outer_xcent_filename(), "Vault-Release.xcent");
        assert_eq!(vault.required_app_groups(), &["group.com.nckrtl.vault"]);
        assert_eq!(
            vault.required_keychain_access_groups(),
            &["9SVJ4SYB9B.com.nckrtl.vault.shared"]
        );
        assert!(vault.requires_autofill_credential_provider());
        assert_eq!(
            vault.required_vault_keychain_group_plist(),
            Some("9SVJ4SYB9B.com.nckrtl.vault.shared")
        );
        assert!(vault.requires_multi_app_capability());
        assert_eq!(
            vault.release_id_for_commit(SAMPLE_COMMIT).as_deref(),
            Some(format!("polar-vault-{SAMPLE_COMMIT}").as_str())
        );
        assert_eq!(vault.extensions().len(), 2);
        assert_eq!(vault.extensions()[0], VAULT_AUTOFILL_EXT);
        assert_eq!(vault.extensions()[1], VAULT_SAFARI_EXT);
        assert_eq!(
            vault.extensions()[0].bundle_rel_path,
            "PlugIns/VaultAutoFill.appex"
        );
        assert_eq!(
            vault.extensions()[0].extension_point_id,
            "com.apple.authentication-services-credential-provider-ui"
        );
        assert!(vault.extensions()[0].requires_autofill_credential_provider);
        assert_eq!(
            vault.extensions()[0].allowed_resource_bundles,
            &["DesignKit_DesignKit.bundle"]
        );
        assert!(vault.extensions()[0].allowed_top_level_js.is_empty());
        assert_eq!(
            vault.extensions()[1].bundle_rel_path,
            "PlugIns/VaultSafari.appex"
        );
        assert_eq!(
            vault.extensions()[1].extension_point_id,
            "com.apple.Safari.web-extension"
        );
        assert!(!vault.extensions()[1].requires_autofill_credential_provider);
        assert_eq!(
            vault.extensions()[1].allowed_resource_bundles,
            &["DesignKit_DesignKit.bundle"]
        );
        assert_eq!(
            vault.extensions()[1].allowed_top_level_js,
            &[
                "background.js",
                "content.js",
                "inline.js",
                "picker.js",
                "setup.js",
            ]
        );

        // Cross-app release_id validation fails closed.
        let cmd_id = cmd.release_id_for_commit(SAMPLE_COMMIT).unwrap();
        let op_id = op.release_id_for_commit(SAMPLE_COMMIT).unwrap();
        let vault_id = vault.release_id_for_commit(SAMPLE_COMMIT).unwrap();
        assert!(cmd.is_valid_release_id(&cmd_id));
        assert!(!cmd.is_valid_release_id(&op_id));
        assert!(!cmd.is_valid_release_id(&vault_id));
        assert!(op.is_valid_release_id(&op_id));
        assert!(!op.is_valid_release_id(&cmd_id));
        assert!(!op.is_valid_release_id(&vault_id));
        assert!(vault.is_valid_release_id(&vault_id));
        assert!(!vault.is_valid_release_id(&cmd_id));
        assert!(!vault.is_valid_release_id(&op_id));

        // Vault order round-trip and baseline 139 enforcement (140 allowed, 139 refused).
        let vault_prep = PolarOrder::Prepare {
            app: ApprovedPolarApp::Vault,
            release_id: vault_id.clone(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 555_100,
            ci_run_attempt: 1,
            ci_artifact_id: 999_100,
            input: sample_input(),
        };
        vault_prep.validate().expect("vault prepare valid");
        let vault_prep_wire = serde_json::to_value(&vault_prep).expect("serialize vault prepare");
        assert_eq!(vault_prep_wire["app"], json!("vault"));
        assert_eq!(
            serde_json::from_value::<PolarOrder>(vault_prep_wire).expect("round trip"),
            vault_prep
        );
        let mk_vault_deliver = |build: &str| PolarOrder::Deliver {
            app: ApprovedPolarApp::Vault,
            release_id: vault_id.clone(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 555_100,
            ci_run_attempt: 1,
            build_number: build.into(),
            unsigned_sha256: Sha256Hex::parse(SAMPLE_SHA_A).expect("sha"),
            evidence_sha256: Sha256Hex::parse(SAMPLE_SHA_B).expect("sha"),
        };
        mk_vault_deliver("140")
            .validate()
            .expect("vault build 140 valid (> 139)");
        assert!(mk_vault_deliver("139").validate().is_err());
        assert!(mk_vault_deliver("138").validate().is_err());
    }

    #[test]
    fn rejects_invalid_orders_unknown_fields_and_baseline_downgrades() {
        // Unknown fields rejected on both phases.
        for base in [
            sample_prepare(),
            sample_deliver(),
            sample_operator_prepare(),
            sample_operator_deliver("46"),
        ] {
            let mut wire = serde_json::to_value(&base).expect("serialize");
            wire["repository"] = json!("evil/repo");
            assert!(serde_json::from_value::<PolarOrder>(wire).is_err());

            let mut wire_path = serde_json::to_value(&base).expect("serialize");
            wire_path["artifact_path"] = json!("/tmp/evil.zip");
            assert!(serde_json::from_value::<PolarOrder>(wire_path).is_err());
        }

        // Unknown app rejected.
        let mut unknown_app = serde_json::to_value(sample_prepare()).expect("serialize");
        unknown_app["app"] = json!("unapproved_app");
        assert!(serde_json::from_value::<PolarOrder>(unknown_app).is_err());

        // Unknown phase rejected.
        assert!(
            serde_json::from_value::<PolarOrder>(json!({
                "phase": "launch",
                "release_id": format!("polar-{SAMPLE_COMMIT}"),
                "source_commit": SAMPLE_COMMIT,
                "ci_run_id": 1,
                "ci_run_attempt": 1
            }))
            .is_err()
        );

        // Mismatched release_id/commit or cross-app release_id prefix rejected.
        let bad_release = PolarOrder::Prepare {
            app: ApprovedPolarApp::Commander,
            release_id: "polar-ffffffffffffffffffffffffffffffffffffffff".into(),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 1,
            ci_run_attempt: 1,
            ci_artifact_id: 777,
            input: sample_input(),
        };
        assert!(bad_release.validate().is_err());

        let wrong_prefix_for_operator = PolarOrder::Prepare {
            app: ApprovedPolarApp::Operator,
            release_id: format!("polar-{SAMPLE_COMMIT}"),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 1,
            ci_run_attempt: 1,
            ci_artifact_id: 777,
            input: sample_input(),
        };
        assert!(wrong_prefix_for_operator.validate().is_err());

        let zero_run = PolarOrder::Prepare {
            app: ApprovedPolarApp::Commander,
            release_id: format!("polar-{SAMPLE_COMMIT}"),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 0,
            ci_run_attempt: 1,
            ci_artifact_id: 777,
            input: sample_input(),
        };
        assert!(zero_run.validate().is_err());

        let zero_artifact = PolarOrder::Prepare {
            app: ApprovedPolarApp::Commander,
            release_id: format!("polar-{SAMPLE_COMMIT}"),
            source_commit: SAMPLE_COMMIT.into(),
            ci_run_id: 1,
            ci_run_attempt: 1,
            ci_artifact_id: 0,
            input: sample_input(),
        };
        assert!(zero_artifact.validate().is_err());

        for bad_bytes in [0, MAX_UNSIGNED_ARCHIVE_BYTES + 1] {
            let bad_input = PolarOrder::Prepare {
                app: ApprovedPolarApp::Commander,
                release_id: format!("polar-{SAMPLE_COMMIT}"),
                source_commit: SAMPLE_COMMIT.into(),
                ci_run_id: 1,
                ci_run_attempt: 1,
                ci_artifact_id: 777,
                input: PolarObjectInput {
                    bytes: bad_bytes,
                    ..sample_input()
                },
            };
            assert!(bad_input.validate().is_err(), "bad bytes {bad_bytes}");
        }

        // Reject invalid object keys and unknown input fields on deserialize.
        let mut wire_bad_obj = serde_json::to_value(sample_prepare()).expect("serialize");
        wire_bad_obj["input"]["object"] = json!("bad.key.with.dots");
        assert!(serde_json::from_value::<PolarOrder>(wire_bad_obj).is_err());

        let mut wire_extra_input = serde_json::to_value(sample_prepare()).expect("serialize");
        wire_extra_input["input"]["extra"] = json!(true);
        assert!(serde_json::from_value::<PolarOrder>(wire_extra_input).is_err());

        for bad_build in ["", "0", "0145", "144", "143", "145.1", "-145", "abc"] {
            let deliv = PolarOrder::Deliver {
                app: ApprovedPolarApp::Commander,
                release_id: format!("polar-{SAMPLE_COMMIT}"),
                source_commit: SAMPLE_COMMIT.into(),
                ci_run_id: 1,
                ci_run_attempt: 1,
                build_number: bad_build.into(),
                unsigned_sha256: Sha256Hex::parse(SAMPLE_SHA_A).expect("sha"),
                evidence_sha256: Sha256Hex::parse(SAMPLE_SHA_B).expect("sha"),
            };
            assert!(deliv.validate().is_err(), "bad build {bad_build:?}");
        }
    }

    #[test]
    fn receipts_round_trip_validate_and_tolerate_future_additive_fields() {
        let prep_order = sample_prepare();
        let prepared = PolarReceipt::Prepared {
            app: ApprovedPolarApp::Commander,
            release_id: format!("polar-{SAMPLE_COMMIT}"),
            source_commit: SAMPLE_COMMIT.into(),
            marketing_version: "0.1.0".into(),
            build_number: "145".into(),
            unsigned_sha256: Sha256Hex::parse(SAMPLE_SHA_A).expect("sha"),
            evidence_sha256: Sha256Hex::parse(SAMPLE_SHA_B).expect("sha"),
            unsigned_bytes: 12_345_678,
        };
        prepared
            .validate_against(&prep_order)
            .expect("prepared receipt valid");
        let prep_wire = serde_json::to_value(&prepared).expect("serialize");
        let prep_keys: BTreeSet<&str> = prep_wire
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(prep_keys, PREPARED_RECEIPT_FIELDS.iter().copied().collect());
        let mut future_prep = prep_wire.clone();
        future_prep["added_later"] = json!(true);
        assert_eq!(
            serde_json::from_value::<PolarReceipt>(future_prep).expect("rolling upgrade"),
            prepared
        );
        // Legacy receipt without `app` defaults to Commander.
        let mut legacy_prep = prep_wire;
        legacy_prep.as_object_mut().unwrap().remove("app");
        assert_eq!(
            serde_json::from_value::<PolarReceipt>(legacy_prep).expect("legacy receipt"),
            prepared
        );

        let deliv_order = sample_deliver();
        let delivered = PolarReceipt::Delivered {
            app: ApprovedPolarApp::Commander,
            release_id: format!("polar-{SAMPLE_COMMIT}"),
            source_commit: SAMPLE_COMMIT.into(),
            marketing_version: "0.1.0".into(),
            build_number: "145".into(),
            unsigned_sha256: Sha256Hex::parse(SAMPLE_SHA_A).expect("sha"),
            status: DeliveryStatus::Installed,
            signed_sha256: Some(Sha256Hex::parse(SAMPLE_SHA_C).expect("sha")),
            app_launched: false,
        };
        delivered
            .validate_against(&deliv_order)
            .expect("delivered receipt valid");
        let deliv_wire = serde_json::to_value(&delivered).expect("serialize");
        let deliv_keys: BTreeSet<&str> = deliv_wire
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            deliv_keys,
            DELIVERED_RECEIPT_FIELDS.iter().copied().collect()
        );
        assert_eq!(deliv_wire["status"], json!("installed"));
        assert_eq!(deliv_wire["app_launched"], json!(false));

        // Phase mismatch, app mismatch, app_launched=true, and invalid status/signed_sha256 pairing rejected.
        assert!(prepared.validate_against(&deliv_order).is_err());
        assert!(delivered.validate_against(&prep_order).is_err());

        let op_prep_order = sample_operator_prepare();
        let op_prepared = PolarReceipt::Prepared {
            app: ApprovedPolarApp::Operator,
            release_id: format!("polar-operator-{SAMPLE_COMMIT}"),
            source_commit: SAMPLE_COMMIT.into(),
            marketing_version: "0.1.0".into(),
            build_number: "46".into(),
            unsigned_sha256: Sha256Hex::parse(SAMPLE_SHA_A).expect("sha"),
            evidence_sha256: Sha256Hex::parse(SAMPLE_SHA_B).expect("sha"),
            unsigned_bytes: 12_345_678,
        };
        op_prepared
            .validate_against(&op_prep_order)
            .expect("operator prepared receipt valid");
        assert!(op_prepared.validate_against(&prep_order).is_err());

        let launched = PolarReceipt::Delivered {
            app: ApprovedPolarApp::Commander,
            release_id: format!("polar-{SAMPLE_COMMIT}"),
            source_commit: SAMPLE_COMMIT.into(),
            marketing_version: "0.1.0".into(),
            build_number: "145".into(),
            unsigned_sha256: Sha256Hex::parse(SAMPLE_SHA_A).expect("sha"),
            status: DeliveryStatus::Installed,
            signed_sha256: Some(Sha256Hex::parse(SAMPLE_SHA_C).expect("sha")),
            app_launched: true,
        };
        assert!(launched.validate_against(&deliv_order).is_err());

        let skipped_ok = PolarReceipt::Delivered {
            app: ApprovedPolarApp::Commander,
            release_id: format!("polar-{SAMPLE_COMMIT}"),
            source_commit: SAMPLE_COMMIT.into(),
            marketing_version: "0.1.0".into(),
            build_number: "145".into(),
            unsigned_sha256: Sha256Hex::parse(SAMPLE_SHA_A).expect("sha"),
            status: DeliveryStatus::SkippedEqual,
            signed_sha256: None,
            app_launched: false,
        };
        skipped_ok
            .validate_against(&deliv_order)
            .expect("skipped_equal without signed_sha256 is valid");
    }

    #[test]
    fn transient_error_classification_excludes_policy_and_evidence_failures() {
        assert!(error_code::is_transient(error_code::UNAVAILABLE));
        assert!(error_code::is_transient(error_code::BUSY));
        assert!(error_code::is_transient(error_code::SESSION_UNAVAILABLE));

        for non_retryable in [
            error_code::VALIDATION_FAILED,
            error_code::HOST_REFUSED,
            error_code::POLICY_VIOLATION,
            error_code::EVIDENCE_INVALID,
            error_code::PREPARE_FAILED,
            error_code::DELIVER_FAILED,
        ] {
            assert!(
                !error_code::is_transient(non_retryable),
                "{non_retryable} must never be classified transient"
            );
        }
    }
}
