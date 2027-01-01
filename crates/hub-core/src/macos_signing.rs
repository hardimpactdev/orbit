//! Hub-internal policy, authorization, transfer, durable retention, and idempotent dispatch for
//! `macos.app_sign`.
//!
//! This module is restricted to trusted Hub Rust release orchestration under strict control-plane
//! authority ([`crate::access::has_control_plane_authority`]). Target signing node and Apple
//! Developer Team ID are resolved dynamically from enrolled macOS nodes advertising
//! `macos.app_sign` and optional Hub environment overrides (`ORBIT_APPLE_SIGNING_NODE`,
//! `ORBIT_APPLE_TEAM_ID`).
//!
//! Closed release signing targets include:
//! - **Remote Control** ([`ReleaseTarget::RemoteControl`], `Orbit Remote Control.app`,
//!   with exactly one sealed `Orbit Remote Control Helper.app`)
//! - **Conn Server** ([`ReleaseTarget::ConnServer`], `Conn Server.app`, `.zip`,
//!   `dev.hardimpact.conn.server`)
//! - **Conn for Mac** ([`ReleaseTarget::ConnMac`], `Conn.app`, `.zip`, `dev.hardimpact.conn`,
//!   exactly one helper layout: the legacy four flat helpers `conn-browser-panel`,
//!   `conn-database-helper`, `conn-cef-helper`, and `conn-cef-renderer`, or `conn-browser-panel`,
//!   `conn-database-helper`, and the sealed nested `Contents/Helpers/Conn CEF Host.app`
//!   (`dev.hardimpact.conn.cef-host`) holding `conn-cef-host`, `conn-cef-helper`, and
//!   `conn-cef-renderer`; `com.apple.security.cs.allow-jit` is restricted exclusively to
//!   `conn-cef-renderer`, Library Validation is enabled everywhere, and signing is gated strictly
//!   on a Hub-verified [`SignedCefRuntimeBinding`])
//! - **Darwin Agent** ([`BinaryTarget::DarwinAgent`], standalone arm64 `orbit-agent`,
//!   `.tar.gz`, `dev.hardimpact.orbit.agent`)
//! - **Standalone Chromium (CEF) Runtime** ([`ChromiumTarget::CefFrameworkArm64`], pinned upstream
//!   `macosarm64_minimal.tar.bz2` -> signed `Chromium Embedded Framework.framework` `.zip`,
//!   `org.cef.framework`, idempotent by full CEF version + platform independent of Conn/Orbit
//!   commits)
//!
//! Callers cannot select arbitrary repositories, signing identities, target nodes, bundle or
//! binary identifiers, helpers, flags, or commands, and must supply a validated
//! [`ApprovedRelease`], [`ApprovedBinaryRelease`], or [`ApprovedChromiumRelease`] binding an
//! immutable `expected_input_sha256`.
//!
//! Artifacts travel over the bulk lane, or through the JetStream object channels (`<prefix>-in-<node>`
//! and `<prefix>-out-<node>`) while the signing node is not ready for the lane, with immutable
//! byte-count and SHA-256 verification on both ends. [`crate::bulk::hub_carrier`] chooses once per
//! signing, and a node that pinned another Hub's key signs nothing.
//! Sealed [`SignOrder`] payloads and SQLite `operations` records never store raw archive bytes.
//!
//! Two delivery modes share the exact same authorization, policy, locking, idempotency, and
//! transfer pipeline:
//! - **Ephemeral one-shot signing** ([`sign_release`], [`sign_artifact`], and variants): never
//!   retains signed bytes on disk; repeating a succeeded `Idempotency-Key` fails with `410
//!   macos_signing.artifact_not_retained`.
//! - **Durably retained signing** ([`sign_artifact_retained`] and variants): persists verified
//!   signed output, `.sha256` sidecar, and authenticated `binding.json` in a caller-supplied Hub
//!   private storage root **before** settling `succeeded`, allowing durable same-input retries to
//!   load cryptographically verified bytes without re-dispatching to the signing Mac.

use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use axum::http::StatusCode;
use data_encoding::HEXLOWER;
use orbit_proto::action;
use orbit_proto::ios_delivery::MACOS_IOS_DELIVERY_CAPABILITY;
pub use orbit_proto::macos_signing::{
    ALLOW_JIT_ENTITLEMENT, APP_RECEIPT_FIELDS, CEF_ASSET_NAME, CEF_FRAMEWORK_IDENTIFIER,
    CEF_FRAMEWORK_NAME, CEF_FRAMEWORK_NATIVE_IDENTIFIERS, CEF_PACKAGE_ROOT_NAME, CEF_PLATFORM,
    CEF_PYTHON_EXECUTABLE, CEF_PYTHON_EXPECTED_VERSION, CEF_REDISTRIBUTION_NOTICES,
    CEF_RELEASE_TAG, CEF_SIGN_SCRIPT_REL_PATH, CEF_SIGNED_RELEASE_URL, CEF_UPSTREAM_ARCHIVE_FILE,
    CEF_UPSTREAM_BYTES, CEF_UPSTREAM_SHA1, CEF_UPSTREAM_SHA256, CEF_UPSTREAM_URL, CEF_VERSION,
    CONN_MAC_APP_RECEIPT_FIELDS, CONN_MAC_CEF_HOST_BUNDLE_PATH, CONN_MAC_CEF_PLIST_KEYS,
    CONN_MAC_FLAT_CEF_HELPERS, CONN_MAC_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS,
    CONN_MAC_NESTED_CEF_HOST_HELPERS, CONN_MAC_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS,
    CefDistributionPlistKeys, MIN_CEF_SIGNED_ZIP_BYTES, ORBIT_CEF_ARCHIVE_BYTES_PLIST_KEY,
    ORBIT_CEF_ARCHIVE_SHA256_PLIST_KEY, ORBIT_CEF_VERSION_PLIST_KEY,
    SIGNED_CEF_RUNTIME_BINDING_FIELDS, SignedCefRuntimeBinding, cef_signed_release_url,
};
use orbit_proto::macos_signing::{
    AppSignOrder, AppSignReceipt, ApprovedBinary, ApprovedBundle, ApprovedChromium, ApprovedHelper,
    BINARY_RECEIPT_FIELDS, BinarySignOrder, BinarySignReceipt, CHROMIUM_RECEIPT_FIELDS,
    ChromiumSignOrder, ChromiumSignReceipt, DEVELOPER_ID_APPLICATION_OID, DEVELOPER_ID_CA_OID,
    InputArchive, MACOS_APP_SIGN_CAPABILITY, MAX_ARCHIVE_BYTES, MAX_ARCHIVE_ENTRIES,
    MAX_BINARY_ARCHIVE_BYTES, MAX_BINARY_EXTRACTED_BYTES, MAX_CEF_SIGNED_ZIP_BYTES,
    MAX_CEF_UPSTREAM_BYTES, ObjectKey, Sha256Hex, SignBinaryTarget, SignBundleTarget,
    SignHelperTarget, SignOrder, SignReceipt, TRANSFER_TIMEOUT, TargetId, is_valid_apple_team_id,
    is_valid_binary_filename, is_valid_bundle_identifier, is_valid_release_version,
    is_valid_source_commit,
};
use orbit_proto::object;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::AppState;
use crate::access::{self, Caller};
use crate::api::{ApiError, constant_time_eq};
use crate::bulk::{Carrier, Kind};
use crate::db::{self, Operation, Status, idempotency as idb};
use crate::locks::{Claim, Key, ResourceKind};
use crate::objects::{self, Expected, Place, TakeVerifiedError};
use crate::operations::{self, JobError, JobResult};
use crate::presence::Transport;

mod retention;

pub use retention::{LocalPrunePolicy, LocalPruneReport, RetainedArtifactPaths, prune_retained};

use retention::{BINDING_SCHEMA_VERSION, RetainedBinding, RetainedTarget};

/// The sole repository approved for Hub-dispatched macOS release signing.
pub const APPROVED_REPOSITORY: &str = "hardimpactdev/orbit";

/// Optional Hub env var pinning the macOS signing node name when multiple nodes advertise
/// `macos.app_sign` (or during rolling upgrades before `apple-signing.toml` capability reporting).
pub const ENV_APPLE_SIGNING_NODE: &str = "ORBIT_APPLE_SIGNING_NODE";

/// Optional Hub env var pinning the expected 10-char Apple Developer Team ID (`[A-Z0-9]{10}`).
pub const ENV_APPLE_TEAM_ID: &str = "ORBIT_APPLE_TEAM_ID";

/// Required Apple certificate class resolved on the signing Mac (no personal certificate display
/// name is assumed or hardcoded).
pub const APPROVED_CERTIFICATE_CLASS: &str = "Developer ID Application";

/// Resolved macOS signing target node and verified Apple Team ID for one dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSigningTarget {
    pub node: String,
    pub team_id: String,
}

/// Reads optional `ORBIT_APPLE_SIGNING_NODE` override from the Hub environment.
#[must_use]
pub fn configured_apple_signing_node() -> Option<String> {
    std::env::var(ENV_APPLE_SIGNING_NODE)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Reads optional `ORBIT_APPLE_TEAM_ID` override from the Hub environment, failing closed if
/// set to a malformed Team ID.
///
/// # Errors
/// Returns an error if `ORBIT_APPLE_TEAM_ID` is set and not a valid 10-char `[A-Z0-9]{10}` ID.
pub fn configured_apple_team_id() -> Result<Option<String>, String> {
    match std::env::var(ENV_APPLE_TEAM_ID) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if !is_valid_apple_team_id(trimmed) {
                return Err(format!(
                    "{ENV_APPLE_TEAM_ID} must be a 10-character uppercase alphanumeric Apple Team ID"
                ));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(_) => Err(format!("{ENV_APPLE_TEAM_ID} must be valid UTF-8")),
    }
}

/// Resolves the active macOS signing node name from `ORBIT_APPLE_SIGNING_NODE` or capability-based
/// node discovery (`macos.app_sign`), without requiring `apple_signing_team_id` to already be
/// reported (suitable for readiness/presence checks before signing).
///
/// # Errors
/// Fails closed if zero or multiple nodes match or if the selected node is not a managed macOS agent.
pub async fn resolve_signing_node_name(state: &AppState) -> Result<String, SignError> {
    let nodes = db::list_nodes(None, 1024)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?;

    if let Some(explicit) = configured_apple_signing_node() {
        let Some(node) = nodes.iter().find(|n| n.name == explicit) else {
            return Err(SignError::NodeUnavailable {
                code: "node.not_found",
                message: format!("configured signing node {explicit} is not registered"),
            });
        };
        if node.platform != "macos" || !node.agent {
            return Err(SignError::NodeUnavailable {
                code: error_code::HOST_REFUSED,
                message: format!(
                    "configured signing node {} must be a managed macOS agent node (platform={}, agent={})",
                    node.name, node.platform, node.agent
                ),
            });
        }
        return Ok(node.name.clone());
    }

    let mut candidates: Vec<&crate::db::Node> = nodes
        .iter()
        .filter(|n| {
            state
                .node_states
                .known_roles(&n.name)
                .supports(MACOS_APP_SIGN_CAPABILITY)
        })
        .collect();
    if candidates.len() > 1 {
        let mac_online: Vec<&crate::db::Node> = candidates
            .iter()
            .copied()
            .filter(|n| n.platform == "macos" && n.agent && state.presence.is_online(&n.name))
            .collect();
        if !mac_online.is_empty() {
            candidates = mac_online;
        }
    }
    match candidates.len() {
        0 => Err(SignError::NodeUnavailable {
            code: "node.not_found",
            message: format!(
                "no registered macOS node advertises {MACOS_APP_SIGN_CAPABILITY} (configure apple-signing.toml on your signing Mac or set {ENV_APPLE_SIGNING_NODE})"
            ),
        }),
        1 => {
            let node = candidates[0];
            if node.platform != "macos" || !node.agent {
                return Err(SignError::NodeUnavailable {
                    code: error_code::HOST_REFUSED,
                    message: format!(
                        "signing node {} must be a managed macOS agent node (platform={}, agent={})",
                        node.name, node.platform, node.agent
                    ),
                });
            }
            Ok(node.name.clone())
        }
        _ => {
            let mut names: Vec<&str> = candidates.iter().map(|n| n.name.as_str()).collect();
            names.sort_unstable();
            Err(SignError::PolicyViolation(format!(
                "multiple macOS nodes advertise {MACOS_APP_SIGN_CAPABILITY} ({}); set {ENV_APPLE_SIGNING_NODE} to select one",
                names.join(", ")
            )))
        }
    }
}

/// Resolves the active macOS signing node and its verified Apple Team ID from `ORBIT_APPLE_SIGNING_NODE`
/// or capability-based node discovery (`macos.app_sign`), reconciling against `ORBIT_APPLE_TEAM_ID`.
///
/// # Errors
/// Fails closed if zero or multiple nodes match, if `ORBIT_APPLE_TEAM_ID` is malformed or disagrees
/// with the signing node's advertised Team ID, or if no valid Team ID can be determined.
pub async fn resolve_signing_node(state: &AppState) -> Result<ResolvedSigningTarget, SignError> {
    let env_team_id = configured_apple_team_id().map_err(SignError::PolicyViolation)?;
    let selected_name = resolve_signing_node_name(state).await?;

    let known = state.node_states.known_roles(&selected_name);
    let advertised_team = match known.apple_signing_team_id.as_deref() {
        Some(raw) => {
            if !is_valid_apple_team_id(raw) {
                return Err(SignError::PolicyViolation(format!(
                    "signing node {selected_name} advertised invalid apple_signing_team_id"
                )));
            }
            Some(raw.to_owned())
        }
        None => None,
    };

    let team_id = match (advertised_team, env_team_id) {
        (Some(adv), Some(env_id)) => {
            if adv != env_id {
                return Err(SignError::PolicyViolation(format!(
                    "signing node {selected_name} advertised team_id {adv} which disagrees with {ENV_APPLE_TEAM_ID} ({env_id})"
                )));
            }
            adv
        }
        (Some(adv), None) => adv,
        (None, Some(env_id)) => env_id,
        (None, None) => {
            return Err(SignError::PolicyViolation(format!(
                "signing node {selected_name} has not advertised apple_signing_team_id and {ENV_APPLE_TEAM_ID} is not set"
            )));
        }
    };

    Ok(ResolvedSigningTarget {
        node: selected_name,
        team_id,
    })
}

fn is_builtin_signing_target(target_id: &str) -> bool {
    ApprovedBundle::from_wire_name(target_id).is_some()
        || ApprovedBinary::from_wire_name(target_id).is_some()
        || target_id == CHROMIUM_CEF_ARM64_POLICY.id
}

/// Resolves the unique managed macOS signing node matching `target_id` and `selector`.
///
/// Requires `node.platform == "macos"`, `node.agent == true`, `macos.app_sign` capability,
/// `target_id` advertised in `apple_signing_targets`, and `selector.matches(node, known)`.
/// Falls back to [`resolve_signing_node_name`] ONLY when `selector.is_empty()` and `target_id` is
/// a built-in Orbit target during rolling agent upgrades before `apple_signing_targets` is
/// populated. Fails closed on zero or multiple ambiguous matches.
pub async fn resolve_signing_node_name_for(
    state: &AppState,
    target_id: &str,
    selector: &crate::release_pipelines::NodeSelector,
) -> Result<String, SignError> {
    let nodes = db::list_nodes(None, 1024)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?;

    let mut candidates: Vec<&crate::db::Node> = nodes
        .iter()
        .filter(|node| node.platform == "macos" && node.agent)
        .filter(|node| {
            let known = state.node_states.known_roles(&node.name);
            known.supports(MACOS_APP_SIGN_CAPABILITY)
                && known.apple_signing_targets.iter().any(|t| t == target_id)
                && selector.matches(node, &known)
        })
        .collect();

    if candidates.is_empty() && selector.is_empty() && is_builtin_signing_target(target_id) {
        let any_advertises_targets = nodes.iter().any(|node| {
            !state
                .node_states
                .known_roles(&node.name)
                .apple_signing_targets
                .is_empty()
        });
        if !any_advertises_targets {
            return resolve_signing_node_name(state).await;
        }
    }

    if candidates.len() > 1 {
        let online: Vec<&crate::db::Node> = candidates
            .iter()
            .copied()
            .filter(|n| state.presence.is_online(&n.name))
            .collect();
        if !online.is_empty() {
            candidates = online;
        }
    }

    match candidates.len() {
        0 => Err(SignError::NodeUnavailable {
            code: "node.not_found",
            message: format!(
                "no registered macOS signing node advertises {MACOS_APP_SIGN_CAPABILITY} with target {target_id:?} matching selector"
            ),
        }),
        1 => Ok(candidates[0].name.clone()),
        _ => {
            let mut names: Vec<&str> = candidates.iter().map(|n| n.name.as_str()).collect();
            names.sort_unstable();
            Err(SignError::PolicyViolation(format!(
                "multiple macOS signing nodes advertise target {target_id:?} matching selector ({}); narrow signing.node_selector",
                names.join(", ")
            )))
        }
    }
}

/// Resolves the signing node and verified Apple Team ID for `target_id` and `selector`.
pub async fn resolve_signing_node_for(
    state: &AppState,
    target_id: &str,
    selector: &crate::release_pipelines::NodeSelector,
) -> Result<ResolvedSigningTarget, SignError> {
    let env_team_id = configured_apple_team_id().map_err(SignError::PolicyViolation)?;
    let selected_name = resolve_signing_node_name_for(state, target_id, selector).await?;
    reconcile_signing_node_team_id(state, selected_name, env_team_id)
}

fn reconcile_signing_node_team_id(
    state: &AppState,
    selected_name: String,
    env_team_id: Option<String>,
) -> Result<ResolvedSigningTarget, SignError> {
    let known = state.node_states.known_roles(&selected_name);
    let advertised_team = match known.apple_signing_team_id.as_deref() {
        Some(raw) => {
            if !is_valid_apple_team_id(raw) {
                return Err(SignError::PolicyViolation(format!(
                    "signing node {selected_name} advertised invalid apple_signing_team_id"
                )));
            }
            Some(raw.to_owned())
        }
        None => None,
    };

    let team_id = match (advertised_team, env_team_id) {
        (Some(adv), Some(env_id)) => {
            if adv != env_id {
                return Err(SignError::PolicyViolation(format!(
                    "signing node {selected_name} advertised team_id {adv} which disagrees with {ENV_APPLE_TEAM_ID} ({env_id})"
                )));
            }
            adv
        }
        (Some(adv), None) => adv,
        (None, Some(env_id)) => env_id,
        (None, None) => {
            return Err(SignError::PolicyViolation(format!(
                "signing node {selected_name} has not advertised apple_signing_team_id and {ENV_APPLE_TEAM_ID} is not set"
            )));
        }
    };

    Ok(ResolvedSigningTarget {
        node: selected_name,
        team_id,
    })
}

/// Resolves the expected Apple Team ID for signed macOS app delivery from `ORBIT_APPLE_TEAM_ID`
/// or the discovered signing node's advertised `apple_signing_team_id`.
///
/// # Errors
/// Fails closed if `ORBIT_APPLE_TEAM_ID` is malformed or neither source provides a valid Team ID.
pub async fn resolve_signing_team_id(state: &AppState) -> Result<String, String> {
    if let Some(env_id) = configured_apple_team_id()? {
        return Ok(env_id);
    }
    resolve_signing_node(state)
        .await
        .map(|target| target.team_id)
        .map_err(|err| err.to_string())
}

/// Synchronous best-effort hint for the configured or uniquely discovered macOS signing node.
///
/// Prefers `ORBIT_APPLE_SIGNING_NODE`, then the unique node advertising `macos.app_sign`
/// (narrowing to online nodes if multiple advertise the capability).
#[must_use]
pub fn signing_node_hint(state: &AppState) -> Option<String> {
    if let Some(explicit) = configured_apple_signing_node() {
        return Some(explicit);
    }
    let mut candidates = state
        .node_states
        .nodes_supporting(MACOS_APP_SIGN_CAPABILITY);
    if candidates.len() > 1 {
        let online: Vec<String> = candidates
            .iter()
            .filter(|name| state.presence.is_online(name))
            .cloned()
            .collect();
        if online.len() == 1 {
            return online.into_iter().next();
        }
    }
    if candidates.len() == 1 {
        candidates.pop()
    } else {
        None
    }
}

/// Result of resolving a managed macOS delivery node for an `ios_device` pipeline target/device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IosDeliveryNodeResolution {
    /// Uniquely resolved managed macOS delivery node.
    Resolved(String),
    /// Zero registered managed macOS nodes currently advertise `macos.ios_delivery` with
    /// `(target_id, device_alias)` matching `selector` (e.g., delivery host hasn't staged
    /// `ios-delivery.toml` yet or is offline).
    NotAvailable(String),
    /// Multiple registered managed macOS nodes match; caller must fail closed without dispatching.
    Ambiguous(String),
}

/// Synchronous best-effort hint for the uniquely discovered macOS iOS delivery node advertising
/// `(target_id, device_alias)` and matching `selector.names` (when set).
#[must_use]
pub fn ios_delivery_node_hint_for(
    state: &AppState,
    target_id: &str,
    device_alias: &str,
    selector: &crate::release_pipelines::NodeSelector,
) -> Option<String> {
    let mut candidates: Vec<String> = state
        .node_states
        .nodes_supporting(MACOS_IOS_DELIVERY_CAPABILITY)
        .into_iter()
        .filter(|name| {
            let known = state.node_states.known_roles(name);
            let advertises_pair = known
                .ios_delivery_targets
                .get(target_id)
                .is_some_and(|aliases| aliases.iter().any(|alias| alias == device_alias));
            let name_ok = selector.names.is_empty() || selector.names.iter().any(|n| n == name);
            advertises_pair && name_ok
        })
        .collect();
    if candidates.len() == 1 {
        candidates.pop()
    } else {
        None
    }
}

/// Resolves the unique registered managed macOS node advertising `macos.ios_delivery` whose
/// `KnownRoles.ios_delivery_targets` maps `target_id` to `device_alias` and matches `selector`.
///
/// Fails closed with [`IosDeliveryNodeResolution::Ambiguous`] if more than one managed macOS node
/// matches, and returns [`IosDeliveryNodeResolution::NotAvailable`] cleanly when zero nodes
/// currently advertise the target/device pair.
///
/// # Errors
/// Returns a database error if registered nodes cannot be queried.
pub async fn resolve_ios_delivery_node_for(
    state: &AppState,
    target_id: &str,
    device_alias: &str,
    selector: &crate::release_pipelines::NodeSelector,
) -> db::Result<IosDeliveryNodeResolution> {
    let nodes = db::list_nodes(None, 1024).await?;
    let mut candidates: Vec<String> = nodes
        .iter()
        .filter(|node| node.platform == "macos" && node.agent)
        .filter(|node| {
            let known = state.node_states.known_roles(&node.name);
            known.supports(MACOS_IOS_DELIVERY_CAPABILITY)
                && known
                    .ios_delivery_targets
                    .get(target_id)
                    .is_some_and(|aliases| aliases.iter().any(|alias| alias == device_alias))
                && selector.matches(node, &known)
        })
        .map(|node| node.name.clone())
        .collect();
    match candidates.len() {
        0 => Ok(IosDeliveryNodeResolution::NotAvailable(format!(
            "no registered managed macOS node advertises {MACOS_IOS_DELIVERY_CAPABILITY} for target {target_id:?} device {device_alias:?} matching selector"
        ))),
        1 => Ok(IosDeliveryNodeResolution::Resolved(candidates.remove(0))),
        _ => {
            candidates.sort();
            Ok(IosDeliveryNodeResolution::Ambiguous(format!(
                "multiple managed macOS nodes advertise {MACOS_IOS_DELIVERY_CAPABILITY} for target {target_id:?} device {device_alias:?} matching selector ({}); narrow ios_delivery.node_selector",
                candidates.join(", ")
            )))
        }
    }
}

/// Required Apple Developer ID Certification Authority intermediate OID.
pub const APPROVED_DEVELOPER_ID_CA_OID: &str = DEVELOPER_ID_CA_OID;

/// Required Apple Developer ID Application leaf certificate OID.
pub const APPROVED_DEVELOPER_ID_APPLICATION_OID: &str = DEVELOPER_ID_APPLICATION_OID;

/// Default best-effort bound for deleting each temporary transfer object on cleanup.
pub const CLEANUP_TIMEOUT: Duration = Duration::from_secs(15);

/// Local ZIP file header signature (`PK\x03\x04`).
const ZIP_LOCAL_HEADER_MAGIC: [u8; 4] = *b"PK\x03\x04";

/// Gzip stream header magic (`\x1f\x8b`, RFC 1952) for standalone `tar.gz` archives.
const GZIP_HEADER_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Bzip2 stream header magic (`BZh`) for pinned upstream CEF `.tar.bz2` archives.
const BZIP2_HEADER_MAGIC: [u8; 3] = *b"BZh";

/// Archive wire format and size cap for one approved signing target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArchiveFormat {
    Zip,
    TarGz,
    TarBz2ToZip,
}

impl ArchiveFormat {
    const fn input_magic(self) -> &'static [u8] {
        match self {
            Self::Zip => &ZIP_LOCAL_HEADER_MAGIC,
            Self::TarGz => &GZIP_HEADER_MAGIC,
            Self::TarBz2ToZip => &BZIP2_HEADER_MAGIC,
        }
    }

    const fn output_magic(self) -> &'static [u8] {
        match self {
            Self::Zip | Self::TarBz2ToZip => &ZIP_LOCAL_HEADER_MAGIC,
            Self::TarGz => &GZIP_HEADER_MAGIC,
        }
    }

    fn matches_input_magic(self, bytes: &[u8]) -> bool {
        bytes.starts_with(self.input_magic())
    }

    pub(super) fn matches_output_magic(self, bytes: &[u8]) -> bool {
        bytes.starts_with(self.output_magic())
    }

    const fn max_input_bytes(self) -> u64 {
        match self {
            Self::Zip => MAX_ARCHIVE_BYTES,
            Self::TarGz => MAX_BINARY_ARCHIVE_BYTES,
            Self::TarBz2ToZip => MAX_CEF_UPSTREAM_BYTES,
        }
    }

    pub(super) const fn max_output_bytes(self) -> u64 {
        match self {
            Self::Zip => MAX_ARCHIVE_BYTES,
            Self::TarGz => MAX_BINARY_ARCHIVE_BYTES,
            Self::TarBz2ToZip => MAX_CEF_SIGNED_ZIP_BYTES,
        }
    }

    pub(super) const fn retained_filename(self) -> &'static str {
        match self {
            Self::Zip | Self::TarBz2ToZip => "signed.zip",
            Self::TarGz => "signed.tar.gz",
        }
    }

    const fn invalid_input_message(self) -> &'static str {
        match self {
            Self::Zip => "unsigned archive must be a ZIP file (missing PK local file header)",
            Self::TarGz => "unsigned archive must be a gzip tar.gz archive (missing gzip header)",
            Self::TarBz2ToZip => {
                "unsigned archive must be a bzip2 tar.bz2 archive (missing BZh header)"
            }
        }
    }

    pub(super) const fn invalid_output_message(self) -> &'static str {
        match self {
            Self::Zip | Self::TarBz2ToZip => "signed output object is not a valid ZIP archive",
            Self::TarGz => "signed output object is not a valid gzip tar.gz archive",
        }
    }
}

/// Additional Hub-side error codes complementing [`orbit_proto::macos_signing::error_code`].
pub mod error_code {
    pub use orbit_proto::macos_signing::error_code::*;

    /// Caller lacks Hub control-plane authority or presented an invalid peer identity.
    pub const CALLER_FORBIDDEN: &str = "macos_signing.caller_forbidden";
    /// Agent receipt was malformed or violated the approved Hub policy or sent order.
    pub const BAD_RECEIPT: &str = "macos_signing.bad_receipt";
    /// Signed archive in the signing node's out-bucket or Hub retained storage was missing or unreadable.
    pub const OUTPUT_UNAVAILABLE: &str = "macos_signing.output_unavailable";
    /// Signed archive bytes did not match receipt size, SHA-256, format, or security invariants.
    pub const OUTPUT_MISMATCH: &str = "macos_signing.output_mismatch";
    /// Prior signing succeeded for this idempotency key, but its signed archive was not retained
    /// by the Hub.
    pub const ARTIFACT_NOT_RETAINED: &str = "macos_signing.artifact_not_retained";
}

/// Closed set of Hub-recognized macOS `.app` release targets under `hardimpactdev/orbit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReleaseTarget {
    /// Conn Server (`Conn Server.app`, `dev.hardimpact.conn.server`) — operable
    /// `.app` release target.
    ConnServer,
    /// Standalone Orbit Remote Control.app.
    RemoteControl,
    /// Conn for Mac (`Conn.app`, `dev.hardimpact.conn`, exact 4-helper set: `conn-browser-panel`,
    /// `conn-database-helper`, `conn-cef-helper`, and `conn-cef-renderer` with `allow-jit` only on
    /// `conn-cef-renderer`) — operable `.app` release target gated on a Hub-verified
    /// [`SignedCefRuntimeBinding`].
    ConnMac,
    /// Orbit macOS menu-bar app (`Orbit.app`, `dev.hardimpact.orbit`, 0 helpers, 0 entitlements) —
    /// operable `.app` release target.
    OrbitMacApp,
    /// Orbit Agent Darwin Agent app bundle (`Orbit Agent.app`, `dev.hardimpact.orbit.agent`,
    /// 0 helpers, 0 entitlements) — operable `.app` release target.
    OrbitAgent,
}

/// Closed set of Hub-recognized standalone macOS arm64 executable targets under
/// `hardimpactdev/orbit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinaryTarget {
    /// Darwin Agent standalone arm64 `orbit-agent` executable (`dev.hardimpact.orbit.agent`,
    /// single-file `tar.gz`).
    DarwinAgent,
}

/// Closed set of Hub-recognized standalone macOS Chromium (CEF) runtime framework targets under
/// `hardimpactdev/orbit`, independent of Conn/Orbit application releases and separate from
/// Conn `.app` activation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChromiumTarget {
    /// Pinned Apple Silicon minimal CEF framework (`Chromium Embedded Framework.framework`,
    /// `org.cef.framework`, `macosarm64`, pinned `.tar.bz2` -> signed `.zip`).
    CefFrameworkArm64,
}

/// Immutable static signing policy for one macOS `.app` [`ReleaseTarget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovedPolicy {
    /// Closed release target selector.
    pub target: ReleaseTarget,
    /// Stable policy identifier recorded in Operation inputs and fingerprints.
    pub id: &'static str,
    /// Sole approved source repository (`hardimpactdev/orbit`).
    pub repository: &'static str,
    /// Required Apple certificate class (`Developer ID Application`), resolved on the signing Mac
    /// by configured team and OIDs without hardcoding a personal display name.
    pub certificate_class: &'static str,
    /// Required Apple Developer ID CA intermediate OID.
    pub developer_id_ca_oid: &'static str,
    /// Required Apple Developer ID Application leaf OID.
    pub developer_id_application_oid: &'static str,
    /// Approved protocol bundle identity (`Conn Server.app`, `Conn.app`, `Orbit Agent.app`, or `Orbit.app`).
    pub bundle: ApprovedBundle,
    /// Exact approved nested helper layouts. Each release binds exactly one layout, whose helpers
    /// are signed inside-out before the outer `.app`.
    pub helper_layouts: &'static [&'static [ApprovedHelper]],
}

/// Immutable static signing policy for one standalone macOS arm64 [`BinaryTarget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovedBinaryPolicy {
    /// Closed standalone binary target selector.
    pub target: BinaryTarget,
    /// Stable policy identifier recorded in Operation inputs, fingerprints, and bindings.
    pub id: &'static str,
    /// Sole approved source repository (`hardimpactdev/orbit`).
    pub repository: &'static str,
    /// Required Apple certificate class (`Developer ID Application`).
    pub certificate_class: &'static str,
    /// Required Apple Developer ID CA intermediate OID.
    pub developer_id_ca_oid: &'static str,
    /// Required Apple Developer ID Application leaf OID.
    pub developer_id_application_oid: &'static str,
    /// Approved protocol standalone binary identity (`ApprovedBinary::DarwinAgent`).
    pub binary: ApprovedBinary,
}

/// Immutable static signing policy for one standalone macOS Chromium (CEF) [`ChromiumTarget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovedChromiumPolicy {
    /// Closed standalone Chromium runtime target selector.
    pub target: ChromiumTarget,
    /// Stable policy identifier recorded in Operation inputs, fingerprints, and bindings.
    pub id: &'static str,
    /// Sole approved source repository (`hardimpactdev/orbit`).
    pub repository: &'static str,
    /// Required Apple certificate class (`Developer ID Application`).
    pub certificate_class: &'static str,
    /// Required Apple Developer ID CA intermediate OID.
    pub developer_id_ca_oid: &'static str,
    /// Required Apple Developer ID Application leaf OID.
    pub developer_id_application_oid: &'static str,
    /// Approved protocol standalone Chromium framework identity (`ApprovedChromium::CefFrameworkArm64`).
    pub chromium: ApprovedChromium,
}

const CONN_SERVER_POLICY: ApprovedPolicy = ApprovedPolicy {
    target: ReleaseTarget::ConnServer,
    id: "agent-station",
    repository: APPROVED_REPOSITORY,
    certificate_class: APPROVED_CERTIFICATE_CLASS,
    developer_id_ca_oid: APPROVED_DEVELOPER_ID_CA_OID,
    developer_id_application_oid: APPROVED_DEVELOPER_ID_APPLICATION_OID,
    bundle: ApprovedBundle::ConnServer,
    helper_layouts: ApprovedBundle::ConnServer.helper_layouts(),
};

const REMOTE_CONTROL_POLICY: ApprovedPolicy = ApprovedPolicy {
    target: ReleaseTarget::RemoteControl,
    id: "remote-control",
    bundle: ApprovedBundle::RemoteControl,
    helper_layouts: ApprovedBundle::RemoteControl.helper_layouts(),
    ..CONN_SERVER_POLICY
};

const CONN_MAC_POLICY: ApprovedPolicy = ApprovedPolicy {
    target: ReleaseTarget::ConnMac,
    id: "commander",
    repository: APPROVED_REPOSITORY,
    certificate_class: APPROVED_CERTIFICATE_CLASS,
    developer_id_ca_oid: APPROVED_DEVELOPER_ID_CA_OID,
    developer_id_application_oid: APPROVED_DEVELOPER_ID_APPLICATION_OID,
    bundle: ApprovedBundle::Conn,
    helper_layouts: ApprovedBundle::Conn.helper_layouts(),
};

const ORBIT_APP_POLICY: ApprovedPolicy = ApprovedPolicy {
    target: ReleaseTarget::OrbitMacApp,
    id: "orbit-app",
    repository: APPROVED_REPOSITORY,
    certificate_class: APPROVED_CERTIFICATE_CLASS,
    developer_id_ca_oid: APPROVED_DEVELOPER_ID_CA_OID,
    developer_id_application_oid: APPROVED_DEVELOPER_ID_APPLICATION_OID,
    bundle: ApprovedBundle::Orbit,
    helper_layouts: &[&[]],
};

const ORBIT_AGENT_POLICY: ApprovedPolicy = ApprovedPolicy {
    target: ReleaseTarget::OrbitAgent,
    id: "orbit-agent",
    repository: APPROVED_REPOSITORY,
    certificate_class: APPROVED_CERTIFICATE_CLASS,
    developer_id_ca_oid: APPROVED_DEVELOPER_ID_CA_OID,
    developer_id_application_oid: APPROVED_DEVELOPER_ID_APPLICATION_OID,
    bundle: ApprovedBundle::OrbitAgent,
    helper_layouts: &[&[]],
};

const DARWIN_AGENT_POLICY: ApprovedBinaryPolicy = ApprovedBinaryPolicy {
    target: BinaryTarget::DarwinAgent,
    id: "darwin-technician",
    repository: APPROVED_REPOSITORY,
    certificate_class: APPROVED_CERTIFICATE_CLASS,
    developer_id_ca_oid: APPROVED_DEVELOPER_ID_CA_OID,
    developer_id_application_oid: APPROVED_DEVELOPER_ID_APPLICATION_OID,
    binary: ApprovedBinary::DarwinAgent,
};

const CHROMIUM_CEF_ARM64_POLICY: ApprovedChromiumPolicy = ApprovedChromiumPolicy {
    target: ChromiumTarget::CefFrameworkArm64,
    id: "chromium-cef-arm64",
    repository: APPROVED_REPOSITORY,
    certificate_class: APPROVED_CERTIFICATE_CLASS,
    developer_id_ca_oid: APPROVED_DEVELOPER_ID_CA_OID,
    developer_id_application_oid: APPROVED_DEVELOPER_ID_APPLICATION_OID,
    chromium: ApprovedChromium::CefFrameworkArm64,
};

impl ReleaseTarget {
    /// Returns the static approved Hub signing policy for this release target.
    #[must_use]
    pub const fn policy(self) -> &'static ApprovedPolicy {
        match self {
            Self::ConnServer => &CONN_SERVER_POLICY,
            Self::RemoteControl => &REMOTE_CONTROL_POLICY,
            Self::ConnMac => &CONN_MAC_POLICY,
            Self::OrbitMacApp => &ORBIT_APP_POLICY,
            Self::OrbitAgent => &ORBIT_AGENT_POLICY,
        }
    }

    /// Whether release signing execution is currently operable for this target.
    #[must_use]
    pub const fn is_release_signing_enabled(self) -> bool {
        self.policy().is_release_signing_enabled()
    }
}

impl BinaryTarget {
    /// Returns the static approved Hub signing policy for this standalone binary target.
    #[must_use]
    pub const fn policy(self) -> &'static ApprovedBinaryPolicy {
        match self {
            Self::DarwinAgent => &DARWIN_AGENT_POLICY,
        }
    }

    /// Whether release signing execution is currently operable for this standalone binary target.
    #[must_use]
    pub const fn is_release_signing_enabled(self) -> bool {
        self.policy().is_release_signing_enabled()
    }
}

impl ChromiumTarget {
    /// Returns the static approved Hub signing policy for this standalone Chromium runtime target.
    #[must_use]
    pub const fn policy(self) -> &'static ApprovedChromiumPolicy {
        match self {
            Self::CefFrameworkArm64 => &CHROMIUM_CEF_ARM64_POLICY,
        }
    }

    /// Whether standalone Chromium runtime signing execution is enabled (independent of Conn
    /// `.app` signing gate).
    #[must_use]
    pub const fn is_release_signing_enabled(self) -> bool {
        self.policy().is_release_signing_enabled()
    }
}

fn verify_common_policy_identity(
    certificate_class: &str,
    ca_oid: &str,
    app_oid: &str,
) -> Result<(), String> {
    if certificate_class != APPROVED_CERTIFICATE_CLASS {
        return Err(format!(
            "unexpected certificate class {certificate_class:?}"
        ));
    }
    if ca_oid != APPROVED_DEVELOPER_ID_CA_OID || app_oid != APPROVED_DEVELOPER_ID_APPLICATION_OID {
        return Err("unexpected Developer ID certificate OIDs".into());
    }
    Ok(())
}

fn verify_designated_requirement(
    identifier: &str,
    team_id: &str,
    requirement: &str,
) -> Result<(), String> {
    let expected = orbit_proto::macos_signing::designated_requirement_for(identifier, team_id);
    if requirement != expected {
        return Err(format!(
            "designated requirement for {identifier:?} does not match approved policy"
        ));
    }
    Ok(())
}

impl ApprovedPolicy {
    /// Whether release signing execution is currently operable for this policy's bundle.
    #[must_use]
    pub const fn is_release_signing_enabled(&self) -> bool {
        self.bundle.is_release_signing_enabled()
    }

    /// Whether signing this policy's bundle requires a Hub-verified [`SignedCefRuntimeBinding`].
    #[must_use]
    pub const fn requires_signed_cef_runtime(&self) -> bool {
        self.bundle.requires_signed_cef_runtime()
    }

    /// Exact top-level `.app` bundle name expected in the archive.
    #[must_use]
    pub const fn bundle_name(&self) -> &'static str {
        self.bundle.bundle_name()
    }

    /// Exact `CFBundleIdentifier` enforced for this policy.
    #[must_use]
    pub const fn bundle_id(&self) -> &'static str {
        self.bundle.bundle_id()
    }

    /// Exact main executable name expected inside `Contents/MacOS/`.
    #[must_use]
    pub const fn executable_name(&self) -> &'static str {
        self.bundle.executable_name()
    }

    /// Exact `Contents/Info.plist` key carrying the approved source commit SHA.
    #[must_use]
    pub const fn source_commit_plist_key(&self) -> &'static str {
        self.bundle.source_commit_plist_key()
    }

    /// Exact hardened-runtime entitlements permitted on the outer `.app` bundle (always zero;
    /// library validation stays enabled).
    #[must_use]
    pub const fn allowed_entitlements(&self) -> &'static [&'static str] {
        self.bundle.allowed_entitlements()
    }

    /// Pairs of nested helpers whose raw unsigned executable bytes must be identical pre-sign.
    #[must_use]
    pub const fn identical_presign_helper_pairs(
        &self,
    ) -> &'static [(ApprovedHelper, ApprovedHelper)] {
        self.bundle.identical_presign_helper_pairs()
    }

    /// Exact `Contents/Info.plist` CEF distribution pin keys required on official signed release
    /// builds of this bundle (`Some(CONN_MAC_CEF_PLIST_KEYS)` for Conn, `None` for Conn Server).
    #[must_use]
    pub const fn cef_distribution_plist_keys(&self) -> Option<CefDistributionPlistKeys> {
        self.bundle.cef_distribution_plist_keys()
    }

    /// Strict Apple Developer ID designated requirement for this policy's outer bundle.
    #[must_use]
    pub fn designated_requirement(&self, team_id: &str) -> String {
        self.bundle.designated_requirement(team_id)
    }

    /// Verifies this static policy enforces the approved certificate class, Developer ID
    /// OIDs, exact helper set, strict entitlements (at most `allow-jit` on `conn-cef-renderer`,
    /// zero everywhere else, library validation always enabled), and bundle/helper designated
    /// requirements.
    ///
    /// # Errors
    /// Returns a diagnostic if any static policy invariant is inconsistent.
    pub fn verify_requirements(&self) -> Result<(), String> {
        const SAMPLE_TEAM_ID: &str = "TEAMID1234";
        verify_common_policy_identity(
            self.certificate_class,
            self.developer_id_ca_oid,
            self.developer_id_application_oid,
        )?;
        verify_designated_requirement(
            self.bundle_id(),
            SAMPLE_TEAM_ID,
            &self.designated_requirement(SAMPLE_TEAM_ID),
        )?;
        if !self.bundle.allowed_entitlements().is_empty() {
            return Err(format!(
                "outer bundle {:?} must have zero entitlements",
                self.bundle
            ));
        }
        if self.helper_layouts.is_empty() || self.helper_layouts != self.bundle.helper_layouts() {
            return Err(format!(
                "policy helper layouts {:?} do not match approved layouts {:?} for bundle {:?}",
                self.helper_layouts,
                self.bundle.helper_layouts(),
                self.bundle
            ));
        }
        for &layout in self.helper_layouts {
            self.bundle.helper_layout(layout)?;
            for &helper in layout {
                verify_designated_requirement(
                    helper.identifier(),
                    SAMPLE_TEAM_ID,
                    &helper.designated_requirement(SAMPLE_TEAM_ID),
                )?;
                let expected_entitlements: &[&str] = match helper {
                    ApprovedHelper::ConnCefRenderer | ApprovedHelper::ConnCefHostRenderer => {
                        &[ALLOW_JIT_ENTITLEMENT]
                    }
                    ApprovedHelper::ConnBrowserPanel
                    | ApprovedHelper::ConnDatabaseHelper
                    | ApprovedHelper::ConnCefHelper
                    | ApprovedHelper::ConnPanelService
                    | ApprovedHelper::ConnCefHostHelper
                    | ApprovedHelper::ConnCefHost
                    | ApprovedHelper::RemoteControlHelper => &[],
                };
                if helper.allowed_entitlements() != expected_entitlements {
                    return Err(format!(
                        "helper {helper:?} entitlements {:?} violate closed policy {:?}",
                        helper.allowed_entitlements(),
                        expected_entitlements
                    ));
                }
            }
            let paired: BTreeSet<ApprovedHelper> = self
                .bundle
                .identical_presign_helper_pairs_in(layout)
                .flat_map(|(first, second)| [first, second])
                .collect();
            if layout.iter().any(|helper| {
                helper
                    .allowed_entitlements()
                    .contains(&ALLOW_JIT_ENTITLEMENT)
                    && !paired.contains(helper)
            }) {
                return Err(format!(
                    "layout {layout:?} of bundle {:?} has a CEF renderer without its identical pre-sign helper pair",
                    self.bundle
                ));
            }
        }
        Ok(())
    }
}

impl ApprovedBinaryPolicy {
    /// Whether release signing execution is currently operable for this standalone binary.
    #[must_use]
    pub const fn is_release_signing_enabled(&self) -> bool {
        self.binary.is_release_signing_enabled()
    }

    /// Exact executable entry filename inside the input and output `tar.gz` archives.
    #[must_use]
    pub const fn binary_name(&self) -> &'static str {
        self.binary.binary_name()
    }

    /// Exact code-signing CodeDirectory identifier enforced for this binary.
    #[must_use]
    pub const fn identifier(&self) -> &'static str {
        self.binary.identifier()
    }

    /// Strict Apple Developer ID designated requirement for this standalone executable.
    #[must_use]
    pub fn designated_requirement(&self, team_id: &str) -> String {
        self.binary.designated_requirement(team_id)
    }

    /// Verifies this static policy enforces the approved certificate class, Developer ID
    /// OIDs, and binary designated requirement.
    ///
    /// # Errors
    /// Returns a diagnostic if any static policy invariant is inconsistent.
    pub fn verify_requirements(&self) -> Result<(), String> {
        const SAMPLE_TEAM_ID: &str = "TEAMID1234";
        verify_common_policy_identity(
            self.certificate_class,
            self.developer_id_ca_oid,
            self.developer_id_application_oid,
        )?;
        if !self.binary.allowed_entitlements().is_empty() {
            return Err("standalone binary must have zero entitlements".into());
        }
        verify_designated_requirement(
            self.identifier(),
            SAMPLE_TEAM_ID,
            &self.designated_requirement(SAMPLE_TEAM_ID),
        )
    }
}

impl ApprovedChromiumPolicy {
    /// Whether standalone Chromium runtime signing execution is enabled (independent of Conn
    /// `.app` signing gate).
    #[must_use]
    pub const fn is_release_signing_enabled(&self) -> bool {
        self.chromium.is_release_signing_enabled()
    }

    /// Exact pinned upstream CEF version string.
    #[must_use]
    pub const fn cef_version(&self) -> &'static str {
        self.chromium.cef_version()
    }

    /// Exact pinned upstream CEF platform (`macosarm64`).
    #[must_use]
    pub const fn platform(&self) -> &'static str {
        self.chromium.platform()
    }

    /// Exact pinned upstream minimal `.tar.bz2` archive filename.
    #[must_use]
    pub const fn upstream_archive_file(&self) -> &'static str {
        self.chromium.upstream_archive_file()
    }

    /// Official Spotify CEF CDN URL for the pinned upstream `.tar.bz2`.
    #[must_use]
    pub const fn upstream_url(&self) -> &'static str {
        self.chromium.upstream_url()
    }

    /// Exact pinned upstream `.tar.bz2` SHA-1 digest.
    #[must_use]
    pub const fn upstream_sha1(&self) -> &'static str {
        self.chromium.upstream_sha1()
    }

    /// Exact pinned upstream `.tar.bz2` SHA-256 digest.
    #[must_use]
    pub const fn upstream_sha256(&self) -> &'static str {
        self.chromium.upstream_sha256()
    }

    /// Exact pinned upstream `.tar.bz2` byte count.
    #[must_use]
    pub const fn upstream_bytes(&self) -> u64 {
        self.chromium.upstream_bytes()
    }

    /// Exact top-level root directory inside the signed ZIP
    /// (`conn-cef-156.0.26+g8ea0c73+chromium-156.0.8078.88-macosarm64`).
    #[must_use]
    pub const fn package_root_name(&self) -> &'static str {
        self.chromium.package_root_name()
    }

    /// Exact framework directory name inside [`Self::package_root_name`].
    #[must_use]
    pub const fn framework_name(&self) -> &'static str {
        self.chromium.framework_name()
    }

    /// Exact redistribution notices packaged inside [`Self::package_root_name`].
    #[must_use]
    pub const fn redistribution_notices(&self) -> &'static [&'static str] {
        self.chromium.redistribution_notices()
    }

    /// Exact outer framework CodeDirectory identifier (`org.cef.framework`).
    #[must_use]
    pub const fn identifier(&self) -> &'static str {
        self.chromium.identifier()
    }

    /// Exact signed native Mach-O identifiers inside the framework in inside-out signing order.
    #[must_use]
    pub const fn signed_identifiers(&self) -> &'static [&'static str] {
        self.chromium.signed_identifiers()
    }

    /// Official GitHub Release tag publishing the signed CEF runtime ZIP.
    #[must_use]
    pub const fn release_tag(&self) -> &'static str {
        self.chromium.release_tag()
    }

    /// Official GitHub Release asset name for the signed CEF runtime ZIP.
    #[must_use]
    pub const fn asset_name(&self) -> &'static str {
        self.chromium.asset_name()
    }

    /// Static official GitHub Release download URL for the signed CEF runtime ZIP.
    #[must_use]
    pub const fn signed_release_url(&self) -> &'static str {
        self.chromium.signed_release_url()
    }

    /// Exact hardened-runtime entitlements permitted on the framework and dylibs (always zero;
    /// library validation stays enabled).
    #[must_use]
    pub const fn allowed_entitlements(&self) -> &'static [&'static str] {
        self.chromium.allowed_entitlements()
    }

    /// Strict Apple Developer ID designated requirement for the outer framework bundle.
    #[must_use]
    pub fn designated_requirement(&self, team_id: &str) -> String {
        self.chromium.designated_requirement(team_id)
    }

    /// Verifies this static policy enforces the approved certificate class, Developer ID
    /// OIDs, pinned upstream digest/size, zero entitlements, static GitHub release URL, and
    /// designated requirements for every signed framework Mach-O.
    ///
    /// # Errors
    /// Returns a diagnostic if any static policy invariant is inconsistent.
    pub fn verify_requirements(&self) -> Result<(), String> {
        const SAMPLE_TEAM_ID: &str = "TEAMID1234";
        verify_common_policy_identity(
            self.certificate_class,
            self.developer_id_ca_oid,
            self.developer_id_application_oid,
        )?;
        if !self.chromium.allowed_entitlements().is_empty() {
            return Err("standalone Chromium runtime must have zero entitlements".into());
        }
        verify_designated_requirement(
            self.identifier(),
            SAMPLE_TEAM_ID,
            &self.designated_requirement(SAMPLE_TEAM_ID),
        )?;
        for &ident in self.signed_identifiers() {
            verify_designated_requirement(
                ident,
                SAMPLE_TEAM_ID,
                &orbit_proto::macos_signing::designated_requirement_for(ident, SAMPLE_TEAM_ID),
            )?;
        }
        if Sha256Hex::parse(self.upstream_sha256()).is_none() {
            return Err("pinned CEF upstream SHA-256 is invalid".into());
        }
        if self.upstream_bytes() == 0 || self.upstream_bytes() > MAX_CEF_UPSTREAM_BYTES {
            return Err("pinned CEF upstream byte length is out of bounds".into());
        }
        if cef_signed_release_url(self.repository, self.cef_version(), self.platform()).as_deref()
            != Some(self.signed_release_url())
        {
            return Err("pinned CEF signed release URL does not match static derivation".into());
        }
        Ok(())
    }
}

/// Validated, immutable release binding for one unsigned macOS `.app` ZIP under
/// [`APPROVED_REPOSITORY`].
///
/// Construction enforces the static policy, approved repository, semantic `release_version`,
/// 40-character lowercase `source_commit`, and mandatory `expected_input_sha256` digest so
/// unapproved or unpinned inputs are unrepresentable at signing boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedRelease {
    target: ReleaseTarget,
    repository: &'static str,
    release_version: String,
    source_commit: String,
    expected_input_sha256: Sha256Hex,
    signed_cef_runtime: Option<SignedCefRuntimeBinding>,
    helpers: &'static [ApprovedHelper],
}

impl ApprovedRelease {
    /// Validates and binds one non-CEF macOS `.app` release target ([`ReleaseTarget::ConnServer`])
    /// to its exact source commit and expected unsigned ZIP digest.
    ///
    /// Refuses [`ReleaseTarget::ConnMac`] fail-closed; callers must use [`Self::new_conn_mac`]
    /// with a Hub-verified [`SignedCefRuntimeBinding`].
    ///
    /// # Errors
    /// Returns [`SignError::PolicyViolation`] for an unapproved repository, Conn without a
    /// verified signed CEF binding, or policy violation, or [`SignError::ValidationFailed`] for a
    /// malformed `release_version` or `source_commit`.
    pub fn new(
        target: ReleaseTarget,
        repository: &str,
        release_version: impl Into<String>,
        source_commit: impl Into<String>,
        expected_input_sha256: Sha256Hex,
    ) -> Result<Self, SignError> {
        if target.policy().requires_signed_cef_runtime() {
            return Err(SignError::PolicyViolation(format!(
                "release signing for target {target:?} ({}) requires a Hub-verified SignedCefRuntimeBinding via ApprovedRelease::new_conn_mac",
                target.policy().bundle_name(),
            )));
        }
        let [helpers] = target.policy().helper_layouts else {
            return Err(SignError::PolicyViolation(format!(
                "release target {target:?} needs an explicit helper layout"
            )));
        };
        Self::build(
            target,
            repository,
            release_version,
            source_commit,
            expected_input_sha256,
            None,
            helpers,
        )
    }

    /// Checks the identifier observed in the verified input.
    ///
    /// # Errors
    /// Rejects any identifier but the target's approved one.
    pub fn with_bundle_id(self, id: &str) -> Result<Self, SignError> {
        if id != self.bundle_id() {
            return Err(SignError::PolicyViolation(
                "unapproved release bundle identifier".into(),
            ));
        }
        Ok(self)
    }

    /// Exact identifier bound to the signing order and its receipt.
    #[must_use]
    pub const fn bundle_id(&self) -> &'static str {
        self.target.policy().bundle.bundle_id()
    }

    /// Validates and binds a Conn ([`ReleaseTarget::ConnMac`]) `.app` release to its exact
    /// source commit, unsigned ZIP digest, required Hub-verified [`SignedCefRuntimeBinding`], and
    /// the helper layout the Hub verified in the unsigned ZIP ([`CONN_MAC_FLAT_CEF_HELPERS`],
    /// [`CONN_MAC_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS`], [`CONN_MAC_NESTED_CEF_HOST_HELPERS`], or
    /// [`CONN_MAC_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS`]).
    ///
    /// # Errors
    /// Returns [`SignError::PolicyViolation`] for an unapproved repository, disabled policy,
    /// invalid [`SignedCefRuntimeBinding`], or a helper set that is not exactly one approved
    /// Conn layout, or [`SignError::ValidationFailed`] for a malformed `release_version` or
    /// `source_commit`.
    pub fn new_conn_mac(
        repository: &str,
        release_version: impl Into<String>,
        source_commit: impl Into<String>,
        expected_input_sha256: Sha256Hex,
        signed_cef_runtime: SignedCefRuntimeBinding,
        helpers: &[ApprovedHelper],
    ) -> Result<Self, SignError> {
        Self::build(
            ReleaseTarget::ConnMac,
            repository,
            release_version,
            source_commit,
            expected_input_sha256,
            Some(signed_cef_runtime),
            helpers,
        )
    }

    fn build(
        target: ReleaseTarget,
        repository: &str,
        release_version: impl Into<String>,
        source_commit: impl Into<String>,
        expected_input_sha256: Sha256Hex,
        signed_cef_runtime: Option<SignedCefRuntimeBinding>,
        helpers: &[ApprovedHelper],
    ) -> Result<Self, SignError> {
        let policy = target.policy();
        let helpers = policy
            .bundle
            .helper_layout(helpers)
            .map_err(SignError::PolicyViolation)?;
        policy
            .verify_requirements()
            .map_err(SignError::PolicyViolation)?;
        if !policy.is_release_signing_enabled() {
            return Err(SignError::PolicyViolation(format!(
                "release signing execution for target {target:?} ({}) is disabled",
                policy.bundle_name(),
            )));
        }
        match (policy.requires_signed_cef_runtime(), &signed_cef_runtime) {
            (true, Some(cef)) => cef.validate().map_err(SignError::PolicyViolation)?,
            (true, None) => {
                return Err(SignError::PolicyViolation(format!(
                    "release signing for target {target:?} requires a verified SignedCefRuntimeBinding"
                )));
            }
            (false, None) => {}
            (false, Some(_)) => {
                return Err(SignError::PolicyViolation(format!(
                    "signed_cef_runtime is not permitted for target {target:?}"
                )));
            }
        }
        if repository != policy.repository {
            return Err(SignError::PolicyViolation(format!(
                "repository {repository:?} is not approved; only {:?} is permitted",
                policy.repository
            )));
        }
        let release_version = release_version.into();
        if !is_valid_release_version(&release_version) {
            return Err(SignError::ValidationFailed(format!(
                "release_version {release_version:?} must be a valid semantic version (for example 0.7.8)"
            )));
        }
        let source_commit = source_commit.into();
        if !is_valid_source_commit(&source_commit) {
            return Err(SignError::ValidationFailed(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            ));
        }
        Ok(Self {
            target,
            repository: policy.repository,
            release_version,
            source_commit,
            expected_input_sha256,
            signed_cef_runtime,
            helpers,
        })
    }

    /// Closed release target selector (`ConnServer` or `ConnMac`).
    #[must_use]
    pub const fn target(&self) -> ReleaseTarget {
        self.target
    }

    /// Static Hub policy enforced for this release.
    #[must_use]
    pub const fn policy(&self) -> &'static ApprovedPolicy {
        self.target.policy()
    }

    /// Approved source repository (`hardimpactdev/orbit`).
    #[must_use]
    pub const fn repository(&self) -> &'static str {
        self.repository
    }

    /// Immutable semantic release version verified against `CFBundleShortVersionString`.
    #[must_use]
    pub fn release_version(&self) -> &str {
        &self.release_version
    }

    /// Immutable 40-character lowercase Git commit SHA verified against `Info.plist`.
    #[must_use]
    pub fn source_commit(&self) -> &str {
        &self.source_commit
    }

    /// Mandatory expected SHA-256 of the unsigned input ZIP, verified before dispatch.
    #[must_use]
    pub const fn expected_input_sha256(&self) -> &Sha256Hex {
        &self.expected_input_sha256
    }

    /// Hub-verified signed standalone CEF runtime binding (`Some` for Conn only, `None` for
    /// Conn Server).
    #[must_use]
    pub const fn signed_cef_runtime(&self) -> Option<&SignedCefRuntimeBinding> {
        self.signed_cef_runtime.as_ref()
    }

    /// Exact approved helper layout bound to this release, signed inside-out before the outer
    /// `.app`.
    #[must_use]
    pub const fn helpers(&self) -> &'static [ApprovedHelper] {
        self.helpers
    }
}

/// Validated, immutable release binding for one unsigned standalone macOS arm64 executable
/// `tar.gz` under [`APPROVED_REPOSITORY`].
///
/// Standalone executables carry no invented `Info.plist` or semantic version; they bind strictly
/// to the closed [`BinaryTarget`], approved repository, immutable 40-character lowercase
/// `source_commit`, and mandatory `expected_input_sha256` digest of the unsigned `tar.gz`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedBinaryRelease {
    target: BinaryTarget,
    identifier: &'static str,
    repository: &'static str,
    source_commit: String,
    expected_input_sha256: Sha256Hex,
}

impl ApprovedBinaryRelease {
    /// Validates and binds one approved standalone macOS arm64 binary target to its exact source
    /// commit and expected unsigned `tar.gz` digest.
    ///
    /// # Errors
    /// Returns [`SignError::PolicyViolation`] for an unapproved repository or policy violation, or
    /// [`SignError::ValidationFailed`] for a malformed `source_commit`.
    pub fn new(
        target: BinaryTarget,
        repository: &str,
        source_commit: impl Into<String>,
        expected_input_sha256: Sha256Hex,
    ) -> Result<Self, SignError> {
        let policy = target.policy();
        policy
            .verify_requirements()
            .map_err(SignError::PolicyViolation)?;
        if !policy.is_release_signing_enabled() {
            return Err(SignError::PolicyViolation(format!(
                "release signing execution for binary target {target:?} ({}) is disabled",
                policy.binary_name(),
            )));
        }
        if repository != policy.repository {
            return Err(SignError::PolicyViolation(format!(
                "repository {repository:?} is not approved; only {:?} is permitted",
                policy.repository
            )));
        }
        let source_commit = source_commit.into();
        if !is_valid_source_commit(&source_commit) {
            return Err(SignError::ValidationFailed(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            ));
        }
        Ok(Self {
            target,
            identifier: policy.identifier(),
            repository: policy.repository,
            source_commit,
            expected_input_sha256,
        })
    }

    /// Checks the identifier recorded for this release.
    ///
    /// # Errors
    /// Rejects any identifier but the binary policy's.
    pub fn with_identifier(self, id: &str) -> Result<Self, SignError> {
        if id != self.identifier {
            return Err(SignError::PolicyViolation(
                "unapproved binary identifier".into(),
            ));
        }
        Ok(self)
    }

    /// Closed standalone binary target selector (`DarwinAgent`).
    #[must_use]
    pub const fn target(&self) -> BinaryTarget {
        self.target
    }

    /// Static Hub policy enforced for this standalone binary release.
    #[must_use]
    pub const fn policy(&self) -> &'static ApprovedBinaryPolicy {
        self.target.policy()
    }

    /// Approved source repository (`hardimpactdev/orbit`).
    #[must_use]
    pub const fn repository(&self) -> &'static str {
        self.repository
    }

    /// Immutable 40-character lowercase Git commit SHA identifying the build being signed.
    #[must_use]
    pub fn source_commit(&self) -> &str {
        &self.source_commit
    }

    /// Mandatory expected SHA-256 of the unsigned input `tar.gz`, verified before dispatch.
    #[must_use]
    pub const fn expected_input_sha256(&self) -> &Sha256Hex {
        &self.expected_input_sha256
    }
}

/// Validated, immutable release binding for the pinned standalone macOS Chromium (CEF) runtime
/// `.tar.bz2` under [`APPROVED_REPOSITORY`].
///
/// [`Self::new`] fixes the target, repository, CEF version, platform, upstream SHA-256, and
/// upstream byte count strictly from compiled-in policy constants; callers pass only the audit
/// `source_commit` (40-character lowercase Git SHA). Idempotency and durable retention are keyed
/// by full CEF version + architecture independent of Conn/Orbit commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedChromiumRelease {
    target: ChromiumTarget,
    repository: &'static str,
    source_commit: String,
    expected_input_sha256: Sha256Hex,
    expected_input_bytes: u64,
}

impl ApprovedChromiumRelease {
    /// Validates `source_commit` and binds the compiled-in pinned standalone Chromium (CEF)
    /// runtime metadata (`CEF_VERSION`, `CEF_PLATFORM`, `CEF_UPSTREAM_SHA256`,
    /// `CEF_UPSTREAM_BYTES`, `CEF_RELEASE_TAG`, `CEF_ASSET_NAME`).
    ///
    /// # Errors
    /// Returns [`SignError::PolicyViolation`] if static policy verification fails or the target is
    /// disabled, or [`SignError::ValidationFailed`] for a malformed `source_commit`.
    pub fn new(source_commit: impl Into<String>) -> Result<Self, SignError> {
        let target = ChromiumTarget::CefFrameworkArm64;
        let policy = target.policy();
        policy
            .verify_requirements()
            .map_err(SignError::PolicyViolation)?;
        if !policy.is_release_signing_enabled() {
            return Err(SignError::PolicyViolation(format!(
                "release signing execution for Chromium target {target:?} is disabled"
            )));
        }
        let source_commit = source_commit.into();
        if !is_valid_source_commit(&source_commit) {
            return Err(SignError::ValidationFailed(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            ));
        }
        let expected_input_sha256 =
            Sha256Hex::parse(policy.upstream_sha256()).ok_or_else(|| {
                SignError::PolicyViolation("invalid pinned CEF upstream SHA-256".into())
            })?;
        Ok(Self {
            target,
            repository: policy.repository,
            source_commit,
            expected_input_sha256,
            expected_input_bytes: policy.upstream_bytes(),
        })
    }

    /// Test-only constructor binding a synthetic `.tar.bz2` digest and byte count while enforcing
    /// every other static Chromium policy invariant.
    ///
    /// # Errors
    /// Returns [`SignError::PolicyViolation`] or [`SignError::ValidationFailed`] on invalid policy,
    /// `source_commit`, or out-of-bounds byte count.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn with_test_upstream(
        source_commit: impl Into<String>,
        expected_input_sha256: Sha256Hex,
        expected_input_bytes: u64,
    ) -> Result<Self, SignError> {
        let mut release = Self::new(source_commit)?;
        if expected_input_bytes == 0 || expected_input_bytes > MAX_CEF_UPSTREAM_BYTES {
            return Err(SignError::ValidationFailed(format!(
                "expected_input_bytes {expected_input_bytes} must be within 1..={MAX_CEF_UPSTREAM_BYTES}"
            )));
        }
        release.expected_input_sha256 = expected_input_sha256;
        release.expected_input_bytes = expected_input_bytes;
        Ok(release)
    }

    /// Closed standalone Chromium target selector (`CefFrameworkArm64`).
    #[must_use]
    pub const fn target(&self) -> ChromiumTarget {
        self.target
    }

    /// Static Hub policy enforced for this standalone Chromium runtime signing run.
    #[must_use]
    pub const fn policy(&self) -> &'static ApprovedChromiumPolicy {
        self.target.policy()
    }

    /// Approved source repository (`hardimpactdev/orbit`).
    #[must_use]
    pub const fn repository(&self) -> &'static str {
        self.repository
    }

    /// Exact pinned upstream CEF version (`CEF_VERSION`).
    #[must_use]
    pub const fn cef_version(&self) -> &'static str {
        self.policy().cef_version()
    }

    /// Exact pinned upstream CEF platform (`CEF_PLATFORM`).
    #[must_use]
    pub const fn platform(&self) -> &'static str {
        self.policy().platform()
    }

    /// Official GitHub Release tag (`CEF_RELEASE_TAG`).
    #[must_use]
    pub const fn release_tag(&self) -> &'static str {
        self.policy().release_tag()
    }

    /// Official GitHub Release asset filename (`CEF_ASSET_NAME`).
    #[must_use]
    pub const fn asset_name(&self) -> &'static str {
        self.policy().asset_name()
    }

    /// Static official GitHub Release download URL (`CEF_SIGNED_RELEASE_URL`).
    #[must_use]
    pub const fn signed_release_url(&self) -> &'static str {
        self.policy().signed_release_url()
    }

    /// Audit 40-character lowercase Git commit SHA of the Hub request (excluded from Chromium
    /// idempotency fingerprints so signing is cached once per CEF version + platform).
    #[must_use]
    pub fn source_commit(&self) -> &str {
        &self.source_commit
    }

    /// Mandatory expected SHA-256 of the pinned upstream `.tar.bz2`, verified before dispatch.
    #[must_use]
    pub const fn expected_input_sha256(&self) -> &Sha256Hex {
        &self.expected_input_sha256
    }

    /// Mandatory exact byte count of the pinned upstream `.tar.bz2`, verified before dispatch.
    #[must_use]
    pub const fn expected_input_bytes(&self) -> u64 {
        self.expected_input_bytes
    }

    /// Canonical idempotency key derived strictly from full [`CEF_VERSION`] and [`CEF_PLATFORM`]
    /// (independent of Conn/Orbit commits and valid under Orbit idempotency key rules).
    #[must_use]
    pub fn canonical_idempotency_key(&self) -> String {
        let normalized_version = self.cef_version().replace('+', "-");
        format!("cef:{normalized_version}:{}", self.platform())
    }
}

/// Validated release binding for a generic config-driven macOS `.app` ZIP pipeline.
///
/// Carries orchestration identity ONLY (`target_id`, `repository`, observed `bundle_id`, optional
/// helper target IDs, `release_version`, `source_commit`, `expected_input_sha256`). Zero
/// entitlements, Team IDs, provisioning profiles, or local filesystem paths ever appear here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedGenericAppRelease {
    target_id: TargetId,
    repository: String,
    bundle_id: String,
    helpers: Vec<SignHelperTarget>,
    release_version: String,
    source_commit: String,
    expected_input_sha256: Sha256Hex,
}

impl ApprovedGenericAppRelease {
    /// Validates and constructs a generic macOS `.app` release signing binding.
    pub fn new(
        target_id: TargetId,
        repository: impl Into<String>,
        bundle_id: impl Into<String>,
        helpers: Vec<SignHelperTarget>,
        release_version: impl Into<String>,
        source_commit: impl Into<String>,
        expected_input_sha256: Sha256Hex,
    ) -> Result<Self, SignError> {
        target_id.validate().map_err(SignError::ValidationFailed)?;
        let repository = repository.into();
        if !crate::release_pipelines::is_valid_repository_slug(&repository) {
            return Err(SignError::ValidationFailed(format!(
                "invalid repository slug {repository:?}"
            )));
        }
        let bundle_id = bundle_id.into();
        if !is_valid_bundle_identifier(&bundle_id) {
            return Err(SignError::ValidationFailed(format!(
                "invalid bundle_id {bundle_id:?}"
            )));
        }
        let release_version = release_version.into();
        if !is_valid_release_version(&release_version) {
            return Err(SignError::ValidationFailed(format!(
                "release_version {release_version:?} must be a valid semantic version"
            )));
        }
        let source_commit = source_commit.into();
        if !is_valid_source_commit(&source_commit) {
            return Err(SignError::ValidationFailed(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            ));
        }
        Ok(Self {
            target_id,
            repository,
            bundle_id,
            helpers,
            release_version,
            source_commit,
            expected_input_sha256,
        })
    }

    #[must_use]
    pub const fn target_id(&self) -> &TargetId {
        &self.target_id
    }

    #[must_use]
    pub fn repository(&self) -> &str {
        &self.repository
    }

    #[must_use]
    pub fn bundle_id(&self) -> &str {
        &self.bundle_id
    }

    #[must_use]
    pub fn helpers(&self) -> &[SignHelperTarget] {
        &self.helpers
    }

    #[must_use]
    pub fn release_version(&self) -> &str {
        &self.release_version
    }

    #[must_use]
    pub fn source_commit(&self) -> &str {
        &self.source_commit
    }

    #[must_use]
    pub const fn expected_input_sha256(&self) -> &Sha256Hex {
        &self.expected_input_sha256
    }
}

/// Validated release binding for a generic config-driven standalone macOS arm64 binary `tar.gz`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedGenericBinaryRelease {
    target_id: TargetId,
    repository: String,
    binary_name: String,
    identifier: String,
    source_commit: String,
    expected_input_sha256: Sha256Hex,
}

impl ApprovedGenericBinaryRelease {
    /// Validates and constructs a generic standalone macOS binary release signing binding.
    pub fn new(
        target_id: TargetId,
        repository: impl Into<String>,
        binary_name: impl Into<String>,
        identifier: impl Into<String>,
        source_commit: impl Into<String>,
        expected_input_sha256: Sha256Hex,
    ) -> Result<Self, SignError> {
        target_id.validate().map_err(SignError::ValidationFailed)?;
        let repository = repository.into();
        if !crate::release_pipelines::is_valid_repository_slug(&repository) {
            return Err(SignError::ValidationFailed(format!(
                "invalid repository slug {repository:?}"
            )));
        }
        let binary_name = binary_name.into();
        if !is_valid_binary_filename(&binary_name) {
            return Err(SignError::ValidationFailed(format!(
                "invalid binary_name {binary_name:?}"
            )));
        }
        let identifier = identifier.into();
        if !is_valid_bundle_identifier(&identifier) {
            return Err(SignError::ValidationFailed(format!(
                "invalid binary identifier {identifier:?}"
            )));
        }
        let source_commit = source_commit.into();
        if !is_valid_source_commit(&source_commit) {
            return Err(SignError::ValidationFailed(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            ));
        }
        Ok(Self {
            target_id,
            repository,
            binary_name,
            identifier,
            source_commit,
            expected_input_sha256,
        })
    }

    #[must_use]
    pub const fn target_id(&self) -> &TargetId {
        &self.target_id
    }

    #[must_use]
    pub fn repository(&self) -> &str {
        &self.repository
    }

    #[must_use]
    pub fn binary_name(&self) -> &str {
        &self.binary_name
    }

    #[must_use]
    pub fn identifier(&self) -> &str {
        &self.identifier
    }

    #[must_use]
    pub fn source_commit(&self) -> &str {
        &self.source_commit
    }

    #[must_use]
    pub const fn expected_input_sha256(&self) -> &Sha256Hex {
        &self.expected_input_sha256
    }
}

/// Union of validated macOS release artifacts that Hub orchestration can sign.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovedArtifact {
    /// Approved built-in macOS `.app` bundle ZIP (`ConnServer`, `ConnMac`, `OrbitMacApp`, etc.).
    App(ApprovedRelease),
    /// Approved built-in standalone macOS arm64 executable `tar.gz` (`DarwinAgent`).
    Binary(ApprovedBinaryRelease),
    /// Approved standalone macOS arm64 Chromium (CEF) runtime `.tar.bz2` -> signed `.zip`.
    Chromium(ApprovedChromiumRelease),
    /// Config-driven generic macOS `.app` bundle ZIP targeting a local `apple-signing.toml` entry.
    GenericApp(ApprovedGenericAppRelease),
    /// Config-driven generic standalone macOS arm64 binary `tar.gz` targeting `apple-signing.toml`.
    GenericBinary(ApprovedGenericBinaryRelease),
}

impl From<ApprovedRelease> for ApprovedArtifact {
    fn from(release: ApprovedRelease) -> Self {
        Self::App(release)
    }
}

impl From<ApprovedBinaryRelease> for ApprovedArtifact {
    fn from(release: ApprovedBinaryRelease) -> Self {
        Self::Binary(release)
    }
}

impl From<ApprovedChromiumRelease> for ApprovedArtifact {
    fn from(release: ApprovedChromiumRelease) -> Self {
        Self::Chromium(release)
    }
}

impl From<ApprovedGenericAppRelease> for ApprovedArtifact {
    fn from(release: ApprovedGenericAppRelease) -> Self {
        Self::GenericApp(release)
    }
}

impl From<ApprovedGenericBinaryRelease> for ApprovedArtifact {
    fn from(release: ApprovedGenericBinaryRelease) -> Self {
        Self::GenericBinary(release)
    }
}

impl ApprovedArtifact {
    /// Stable policy identifier recorded in Operation inputs, fingerprints, and bindings.
    #[must_use]
    pub fn policy_id(&self) -> &str {
        match self {
            Self::App(release) => release.policy().id,
            Self::Binary(release) => release.policy().id,
            Self::Chromium(release) => release.policy().id,
            Self::GenericApp(release) => release.target_id().as_str(),
            Self::GenericBinary(release) => release.target_id().as_str(),
        }
    }

    /// Source repository slug (`owner/repo`).
    #[must_use]
    pub fn repository(&self) -> &str {
        match self {
            Self::App(release) => release.repository(),
            Self::Binary(release) => release.repository(),
            Self::Chromium(release) => release.repository(),
            Self::GenericApp(release) => release.repository(),
            Self::GenericBinary(release) => release.repository(),
        }
    }

    /// Semantic release version for `.app` bundles, or `None` for standalone binaries / Chromium.
    #[must_use]
    pub fn release_version(&self) -> Option<&str> {
        match self {
            Self::App(release) => Some(release.release_version()),
            Self::GenericApp(release) => Some(release.release_version()),
            Self::Binary(_) | Self::Chromium(_) | Self::GenericBinary(_) => None,
        }
    }

    /// Pinned CEF version for standalone Chromium runtime artifacts, or `None` for other targets.
    #[must_use]
    pub const fn cef_version(&self) -> Option<&'static str> {
        match self {
            Self::Chromium(release) => Some(release.cef_version()),
            Self::App(_) | Self::Binary(_) | Self::GenericApp(_) | Self::GenericBinary(_) => None,
        }
    }

    /// Pinned CEF platform for standalone Chromium runtime artifacts, or `None` for other targets.
    #[must_use]
    pub const fn platform(&self) -> Option<&'static str> {
        match self {
            Self::Chromium(release) => Some(release.platform()),
            Self::App(_) | Self::Binary(_) | Self::GenericApp(_) | Self::GenericBinary(_) => None,
        }
    }

    /// Hub-verified signed standalone CEF runtime binding (`Some` for Conn `.app` only).
    #[must_use]
    pub const fn signed_cef_runtime(&self) -> Option<&SignedCefRuntimeBinding> {
        match self {
            Self::App(release) => release.signed_cef_runtime(),
            Self::Binary(_) | Self::Chromium(_) | Self::GenericApp(_) | Self::GenericBinary(_) => {
                None
            }
        }
    }

    /// Immutable 40-character lowercase Git commit SHA.
    #[must_use]
    pub fn source_commit(&self) -> &str {
        match self {
            Self::App(release) => release.source_commit(),
            Self::Binary(release) => release.source_commit(),
            Self::Chromium(release) => release.source_commit(),
            Self::GenericApp(release) => release.source_commit(),
            Self::GenericBinary(release) => release.source_commit(),
        }
    }

    /// Mandatory expected SHA-256 of the unsigned input archive.
    #[must_use]
    pub const fn expected_input_sha256(&self) -> &Sha256Hex {
        match self {
            Self::App(release) => release.expected_input_sha256(),
            Self::Binary(release) => release.expected_input_sha256(),
            Self::Chromium(release) => release.expected_input_sha256(),
            Self::GenericApp(release) => release.expected_input_sha256(),
            Self::GenericBinary(release) => release.expected_input_sha256(),
        }
    }

    /// Mandatory exact byte length of the unsigned input archive when pinned by policy.
    #[must_use]
    pub const fn expected_input_bytes(&self) -> Option<u64> {
        match self {
            Self::Chromium(release) => Some(release.expected_input_bytes()),
            Self::App(_) | Self::Binary(_) | Self::GenericApp(_) | Self::GenericBinary(_) => None,
        }
    }

    const fn archive_format(&self) -> ArchiveFormat {
        match self {
            Self::App(_) | Self::GenericApp(_) => ArchiveFormat::Zip,
            Self::Binary(_) | Self::GenericBinary(_) => ArchiveFormat::TarGz,
            Self::Chromium(_) => ArchiveFormat::TarBz2ToZip,
        }
    }

    fn retained_target(&self) -> RetainedTarget {
        match self {
            Self::App(release) => match release.target() {
                ReleaseTarget::ConnServer => RetainedTarget::conn_server(),
                ReleaseTarget::RemoteControl => RetainedTarget::remote_control(),
                ReleaseTarget::ConnMac => RetainedTarget::conn_mac(),
                ReleaseTarget::OrbitMacApp => RetainedTarget::orbit_app(),
                ReleaseTarget::OrbitAgent => RetainedTarget::darwin_agent(),
            },
            Self::Binary(release) => match release.target() {
                BinaryTarget::DarwinAgent => RetainedTarget::darwin_agent(),
            },
            Self::Chromium(release) => match release.target() {
                ChromiumTarget::CefFrameworkArm64 => RetainedTarget::chromium_cef_arm64(),
            },
            Self::GenericApp(release) => RetainedTarget::parse(release.target_id().as_str())
                .expect("validated TargetId is always a valid RetainedTarget"),
            Self::GenericBinary(release) => RetainedTarget::parse(release.target_id().as_str())
                .expect("validated TargetId is always a valid RetainedTarget"),
        }
    }
}

/// Typed Hub-internal request to sign one [`ApprovedRelease`] unsigned macOS `.app` ZIP on `mini`.
///
/// Node, team, certificate class, bundle ID, helpers, hardened runtime, and entitlements are fixed
/// by static policy; release metadata and expected input SHA-256 come strictly from [`ApprovedRelease`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignReleaseRequest {
    /// Approved immutable release binding with mandatory `expected_input_sha256`.
    pub release: ApprovedRelease,
    /// Idempotency key (`1..=128` ASCII characters from `A-Za-z0-9._:-`).
    pub idempotency_key: String,
}

impl SignReleaseRequest {
    /// Builds a validated signing request from an [`ApprovedRelease`] and `idempotency_key`.
    ///
    /// # Errors
    /// Returns [`SignError::ValidationFailed`] if `idempotency_key` is invalid.
    pub fn new(
        release: ApprovedRelease,
        idempotency_key: impl Into<String>,
    ) -> Result<Self, SignError> {
        let request = Self {
            release,
            idempotency_key: idempotency_key.into(),
        };
        validate_request(&request)?;
        Ok(request)
    }
}

/// Typed Hub-internal request to sign one [`ApprovedArtifact`] (`.app` ZIP or standalone arm64
/// `tar.gz`) on `mini`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignArtifactRequest {
    /// Approved immutable artifact binding with mandatory `expected_input_sha256`.
    pub artifact: ApprovedArtifact,
    /// Idempotency key (`1..=128` ASCII characters from `A-Za-z0-9._:-`).
    pub idempotency_key: String,
}

impl SignArtifactRequest {
    /// Builds a validated signing request from an [`ApprovedArtifact`] (or [`ApprovedRelease`] /
    /// [`ApprovedBinaryRelease`]) and `idempotency_key`.
    ///
    /// # Errors
    /// Returns [`SignError::PolicyViolation`] or [`SignError::ValidationFailed`] on invalid policy
    /// or metadata.
    pub fn new(
        artifact: impl Into<ApprovedArtifact>,
        idempotency_key: impl Into<String>,
    ) -> Result<Self, SignError> {
        let request = Self {
            artifact: artifact.into(),
            idempotency_key: idempotency_key.into(),
        };
        validate_artifact_request(&request)?;
        Ok(request)
    }
}

impl From<SignReleaseRequest> for SignArtifactRequest {
    fn from(request: SignReleaseRequest) -> Self {
        Self {
            artifact: ApprovedArtifact::App(request.release),
            idempotency_key: request.idempotency_key,
        }
    }
}

/// Time budgets covering Hub-side transfer staging, spawned Operation execution, and cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigningTimeouts {
    /// Budget for one Hub-side transfer (input staging/hashing, out-bucket setup, output read, or
    /// retained storage I/O).
    pub transfer: Duration,
    /// Overall budget for the spawned Operation (agent order + transfers + signed output readback
    /// + durable retention when enabled).
    pub operation: Duration,
    /// Best-effort budget for each post-run JetStream object deletion.
    pub cleanup: Duration,
}

impl Default for SigningTimeouts {
    fn default() -> Self {
        Self {
            transfer: TRANSFER_TIMEOUT,
            operation: operations::action_timeout(action::MACOS_APP_SIGN) + TRANSFER_TIMEOUT,
            cleanup: CLEANUP_TIMEOUT,
        }
    }
}

/// Result of a newly executed Hub-authorized `.app` signing run on `mini`.
#[derive(Debug, Clone)]
pub struct SignedRelease {
    /// Recorded Hub Operation (settled as `succeeded`, containing only metadata and receipt).
    pub operation: Operation,
    /// Static Hub policy enforced for this signing run.
    pub policy: &'static ApprovedPolicy,
    /// Verified typed receipt returned by `mini`.
    pub receipt: AppSignReceipt,
    /// Verified final signed `.app` ZIP bytes whose length and SHA-256 match `receipt`.
    pub archive: Vec<u8>,
}

/// Result of signing one [`ApprovedArtifact`] (`.app` ZIP or standalone arm64 `tar.gz`) on `mini`.
#[derive(Debug, Clone)]
pub struct SignedArtifact {
    /// Recorded Hub Operation (settled as `succeeded`, containing only metadata and receipt).
    pub operation: Operation,
    /// Verified typed receipt returned by `mini`.
    pub receipt: SignReceipt,
    /// Verified final signed archive bytes (`.zip` or `.tar.gz`) matching `receipt`.
    pub archive: Vec<u8>,
}

impl SignedArtifact {
    /// Verified final signed archive SHA-256 digest.
    #[must_use]
    pub const fn sha256(&self) -> &Sha256Hex {
        match &self.receipt {
            SignReceipt::App(receipt) => &receipt.sha256,
            SignReceipt::Binary(receipt) => &receipt.sha256,
            SignReceipt::Chromium(receipt) => &receipt.sha256,
        }
    }

    /// Verified final signed archive length in bytes.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        match &self.receipt {
            SignReceipt::App(receipt) => receipt.bytes,
            SignReceipt::Binary(receipt) => receipt.bytes,
            SignReceipt::Chromium(receipt) => receipt.bytes,
        }
    }

    /// Verified Apple Developer ID TeamIdentifier (`[A-Z0-9]{10}`).
    #[must_use]
    pub fn team_id(&self) -> &str {
        match &self.receipt {
            SignReceipt::App(receipt) => &receipt.team_id,
            SignReceipt::Binary(receipt) => &receipt.team_id,
            SignReceipt::Chromium(receipt) => &receipt.team_id,
        }
    }

    /// Verified signed CodeDirectory identifier (`bundle_id` for `.app`, `identifier` for binary /
    /// Chromium framework).
    #[must_use]
    pub fn identifier(&self) -> &str {
        match &self.receipt {
            SignReceipt::App(receipt) => &receipt.bundle_id,
            SignReceipt::Binary(receipt) => &receipt.identifier,
            SignReceipt::Chromium(receipt) => &receipt.identifier,
        }
    }

    /// Returns the `.app` receipt when this artifact is an app bundle.
    #[must_use]
    pub const fn app_receipt(&self) -> Option<&AppSignReceipt> {
        match &self.receipt {
            SignReceipt::App(receipt) => Some(receipt),
            SignReceipt::Binary(_) | SignReceipt::Chromium(_) => None,
        }
    }

    /// Returns the standalone binary receipt when this artifact is a standalone executable.
    #[must_use]
    pub const fn binary_receipt(&self) -> Option<&BinarySignReceipt> {
        match &self.receipt {
            SignReceipt::Binary(receipt) => Some(receipt),
            SignReceipt::App(_) | SignReceipt::Chromium(_) => None,
        }
    }

    /// Returns the standalone Chromium (CEF) receipt when this artifact is a Chromium runtime ZIP.
    #[must_use]
    pub const fn chromium_receipt(&self) -> Option<&ChromiumSignReceipt> {
        match &self.receipt {
            SignReceipt::Chromium(receipt) => Some(receipt),
            SignReceipt::App(_) | SignReceipt::Binary(_) => None,
        }
    }
}

/// How a retained signed artifact was produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetainedOutcome {
    /// Freshly signed on `mini`, verified, and durably retained before settling success.
    Signed,
    /// Loaded and cryptographically re-verified from Hub private storage for a previously
    /// succeeded same-input `Idempotency-Key` without re-dispatching to `mini`.
    Replayed,
}

/// Result of a retained Hub-authorized macOS artifact signing call (fresh or replayed).
#[derive(Debug, Clone)]
pub struct RetainedSignedArtifact {
    /// Verified signed artifact (`operation`, typed `receipt`, and verified `archive` bytes).
    pub signed: SignedArtifact,
    /// Whether this result came from a fresh signing run or a verified durable replay.
    pub outcome: RetainedOutcome,
    /// Paths of the durably retained artifact, `.sha256` sidecar, and authenticated `binding.json`.
    pub retained: RetainedArtifactPaths,
}

/// Format and static Hub signing policy of a durably retained Darwin Agent artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetainedDarwinAgentFormat {
    /// Signed `Orbit Agent.app` bundle `.zip` (`ReleaseTarget::OrbitAgent`).
    AppBundle(&'static ApprovedPolicy),
    /// Legacy standalone signed `orbit-agent` `.tar.gz` (`BinaryTarget::DarwinAgent`).
    LegacyBinary(&'static ApprovedBinaryPolicy),
}

/// Confirmed, cryptographically verified, durably retained signed Darwin Agent (`orbit-agent`)
/// archive resolved strictly from local Hub SQLite state and private retained storage.
///
/// Supports both the signed `Orbit Agent.app` `.zip` bundle (`ReleaseTarget::OrbitAgent`) and
/// already-retained legacy standalone `.tar.gz` binaries (`BinaryTarget::DarwinAgent`).
///
/// Constructible only through [`lookup_retained_darwin_agent`] and
/// [`lookup_retained_darwin_agent_with_timeout`]. Intentionally omits private storage
/// filesystem paths so callers outside the retention trust boundary receive only verified archive
/// bytes, exact archive/binary digests and sizes, source commit binding, and static signing policy.
#[derive(Clone, PartialEq, Eq)]
pub struct RetainedDarwinAgent {
    operation_id: Uuid,
    format: RetainedDarwinAgentFormat,
    source_commit: String,
    archive: Vec<u8>,
    archive_sha256: Sha256Hex,
    archive_bytes: u64,
    binary_sha256: Sha256Hex,
    binary_bytes: u64,
}

impl fmt::Debug for RetainedDarwinAgent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RetainedDarwinAgent")
            .field("operation_id", &self.operation_id)
            .field("policy", &self.policy_id())
            .field("is_app_bundle", &self.is_app_bundle())
            .field("repository", &self.repository())
            .field("source_commit", &self.source_commit)
            .field("archive_sha256", &self.archive_sha256)
            .field("archive_bytes", &self.archive_bytes)
            .field("binary_sha256", &self.binary_sha256)
            .field("binary_bytes", &self.binary_bytes)
            .finish_non_exhaustive()
    }
}

impl RetainedDarwinAgent {
    /// Settled `Status::Succeeded` `macos.app_sign` Operation ID that produced this artifact.
    #[must_use]
    pub const fn operation_id(&self) -> Uuid {
        self.operation_id
    }

    /// Delivery format and static Hub policy for this retained Darwin Agent artifact.
    #[must_use]
    pub const fn format(&self) -> RetainedDarwinAgentFormat {
        self.format
    }

    /// Whether this retained artifact is a signed `Orbit Agent.app` `.zip` bundle (rather than a
    /// legacy standalone `.tar.gz` binary).
    #[must_use]
    pub const fn is_app_bundle(&self) -> bool {
        matches!(self.format, RetainedDarwinAgentFormat::AppBundle(_))
    }

    /// Static Hub policy identifier (`"orbit-agent"` for `.app` ZIP or `"darwin-technician"` for
    /// legacy standalone `.tar.gz`).
    #[must_use]
    pub const fn policy_id(&self) -> &'static str {
        match self.format {
            RetainedDarwinAgentFormat::AppBundle(policy) => policy.id,
            RetainedDarwinAgentFormat::LegacyBinary(policy) => policy.id,
        }
    }

    /// Static Hub app bundle signing policy when this artifact is a signed `Orbit Agent.app` `.zip`.
    #[must_use]
    pub const fn app_policy(&self) -> Option<&'static ApprovedPolicy> {
        match self.format {
            RetainedDarwinAgentFormat::AppBundle(policy) => Some(policy),
            RetainedDarwinAgentFormat::LegacyBinary(_) => None,
        }
    }

    /// Static Hub standalone binary signing policy when this artifact is a legacy `.tar.gz`.
    #[must_use]
    pub const fn binary_policy(&self) -> Option<&'static ApprovedBinaryPolicy> {
        match self.format {
            RetainedDarwinAgentFormat::LegacyBinary(policy) => Some(policy),
            RetainedDarwinAgentFormat::AppBundle(_) => None,
        }
    }

    /// Release pin `source` value expected by `agent_install` for this artifact format.
    #[must_use]
    pub const fn release_source(&self) -> &'static str {
        match self.format {
            RetainedDarwinAgentFormat::AppBundle(_) => {
                crate::release_assets::DARWIN_APP_BUNDLE_SOURCE
            }
            RetainedDarwinAgentFormat::LegacyBinary(_) => crate::db::tools::AGENT_PACKAGE,
        }
    }

    /// HTTP `Content-Type` header for serving this retained archive.
    #[must_use]
    pub const fn content_type(&self) -> &'static str {
        match self.format {
            RetainedDarwinAgentFormat::AppBundle(_) => "application/zip",
            RetainedDarwinAgentFormat::LegacyBinary(_) => "application/gzip",
        }
    }

    /// Approved source repository (`hardimpactdev/orbit`).
    #[must_use]
    pub const fn repository(&self) -> &'static str {
        match self.format {
            RetainedDarwinAgentFormat::AppBundle(policy) => policy.repository,
            RetainedDarwinAgentFormat::LegacyBinary(policy) => policy.repository,
        }
    }

    /// Exact 40-character lowercase Git commit SHA bound across Operation, receipt, and retention.
    #[must_use]
    pub fn source_commit(&self) -> &str {
        &self.source_commit
    }

    /// Verified signed archive bytes (`.zip` or legacy `.tar.gz`) matching [`Self::archive_bytes`]
    /// and [`Self::archive_sha256`].
    #[must_use]
    pub fn archive(&self) -> &[u8] {
        &self.archive
    }

    /// Consumes this record and returns the verified signed archive bytes.
    #[must_use]
    pub fn into_archive(self) -> Vec<u8> {
        self.archive
    }

    /// Verified SHA-256 digest of the signed archive (`.zip` or legacy `.tar.gz`).
    #[must_use]
    pub const fn archive_sha256(&self) -> &Sha256Hex {
        &self.archive_sha256
    }

    /// Verified exact byte length of the signed archive.
    #[must_use]
    pub const fn archive_bytes(&self) -> u64 {
        self.archive_bytes
    }

    /// Verified SHA-256 digest of the signed `orbit-agent` executable (distinct from
    /// [`Self::archive_sha256`]).
    #[must_use]
    pub const fn binary_sha256(&self) -> &Sha256Hex {
        &self.binary_sha256
    }

    /// Verified exact byte length of the signed `orbit-agent` executable.
    #[must_use]
    pub const fn binary_bytes(&self) -> u64 {
        self.binary_bytes
    }
}

/// Errors returned by Hub-side macOS release signing.
#[derive(Debug, Clone)]
pub enum SignError {
    /// Caller lacks Hub control-plane authority or has an unrecognized identity.
    Forbidden {
        /// Calling node name (redacted/bounded string for diagnostics).
        caller: String,
        /// Explanation of why authorization was refused.
        message: String,
    },
    /// Request violated a static Hub signing policy invariant (for example wrong repository).
    PolicyViolation(String),
    /// Request metadata, storage root syntax, or idempotency key failed syntactic validation.
    ValidationFailed(String),
    /// Signing node `mini` is missing, non-macOS, agentless, unkeyed, or offline.
    NodeUnavailable {
        /// Machine-readable error code (`node.not_found`, `node.offline`, or `macos_signing.host_refused`).
        code: &'static str,
        /// Human-readable reason.
        message: String,
    },
    /// Another signing operation is currently in flight on `mini`.
    Busy(String),
    /// A signing request for this `(caller, idempotency_key)` is already in progress (either
    /// currently in-flight or recorded as `queued`/`running`).
    InProgress {
        /// Recorded Operation ID if already persisted in SQLite.
        operation_id: Option<Uuid>,
        /// Human-readable reason.
        message: String,
    },
    /// `Idempotency-Key` was already used for a different target, release, commit, or input archive.
    IdempotencyConflict(String),
    /// A prior `.app` signing run for this `Idempotency-Key` succeeded, and its signed ZIP was
    /// already consumed and deleted (not retained by the Hub).
    ArtifactNotRetained {
        /// Settled `succeeded` Operation recorded by the original signing run.
        operation: Box<Operation>,
        /// Verified typed `.app` receipt recorded in `operation.result`, if present.
        receipt: Option<Box<AppSignReceipt>>,
    },
    /// A prior standalone binary signing run for this `Idempotency-Key` succeeded, and its signed
    /// `tar.gz` was already consumed and deleted (not retained by the Hub).
    BinaryArtifactNotRetained {
        /// Settled `succeeded` Operation recorded by the original signing run.
        operation: Box<Operation>,
        /// Verified typed binary receipt recorded in `operation.result`, if present.
        receipt: Option<Box<BinarySignReceipt>>,
    },
    /// A prior standalone Chromium (CEF) signing run for this `Idempotency-Key` succeeded, and its
    /// signed ZIP was already consumed and deleted (not retained by the Hub).
    ChromiumArtifactNotRetained {
        /// Settled `succeeded` Operation recorded by the original signing run.
        operation: Box<Operation>,
        /// Verified typed Chromium receipt recorded in `operation.result`, if present.
        receipt: Option<Box<ChromiumSignReceipt>>,
    },
    /// Unsigned input archive was empty, oversized, truncated, or had the wrong archive header.
    ArchiveInvalid(String),
    /// Unsigned input archive SHA-256 did not match `expected_input_sha256`.
    InputDigestMismatch {
        /// Digest required by the approved release binding.
        expected: Sha256Hex,
        /// Actual SHA-256 computed over the immutable input bytes.
        actual: Sha256Hex,
    },
    /// Input staging, repeat hashing, retention I/O, or signing/output transfer exceeded its budget.
    TimedOut(String),
    /// Object transfer, retained storage verification, or local file I/O failed.
    TransferFailed {
        /// Machine-readable error code.
        code: &'static str,
        /// Human-readable reason.
        message: String,
    },
    /// The recorded signing Operation failed (agent failure, bad receipt, timeout, cancellation,
    /// retention failure, or signed output mismatch), on either the initial run or a repeat.
    OperationFailed {
        /// Settled Hub Operation record.
        operation: Box<Operation>,
        /// Machine-readable failure code recorded on the Operation.
        code: String,
        /// Redacted error message recorded on the Operation.
        message: String,
    },
    /// Unexpected internal Hub or database failure.
    Internal(String),
}

impl SignError {
    /// Returns the stable machine-readable Orbit error code for this error.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::Forbidden { .. } => error_code::CALLER_FORBIDDEN,
            Self::PolicyViolation(_) => error_code::POLICY_VIOLATION,
            Self::ValidationFailed(_) => error_code::VALIDATION_FAILED,
            Self::NodeUnavailable { code, .. } | Self::TransferFailed { code, .. } => code,
            Self::Busy(_) => "operation.target_busy",
            Self::InProgress { .. } => "operation.in_progress",
            Self::IdempotencyConflict(_) => "operation.idempotency_conflict",
            Self::ArtifactNotRetained { .. }
            | Self::BinaryArtifactNotRetained { .. }
            | Self::ChromiumArtifactNotRetained { .. } => error_code::ARTIFACT_NOT_RETAINED,
            Self::ArchiveInvalid(_) => error_code::ARCHIVE_INVALID,
            Self::InputDigestMismatch { .. } => error_code::INPUT_MISMATCH,
            Self::TimedOut(_) => "operation.timed_out",
            Self::OperationFailed { code, .. } => code.as_str(),
            Self::Internal(_) => "internal",
        }
    }

    /// Returns the canonical non-2xx HTTP status code corresponding to this error.
    #[must_use]
    pub fn http_status(&self) -> StatusCode {
        status_for_error_code(self.code())
    }
}

impl fmt::Display for SignError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Forbidden { caller, message } => {
                write!(f, "{}: caller {caller:?}: {message}", self.code())
            }
            Self::PolicyViolation(msg)
            | Self::ValidationFailed(msg)
            | Self::Busy(msg)
            | Self::IdempotencyConflict(msg)
            | Self::ArchiveInvalid(msg)
            | Self::TimedOut(msg)
            | Self::Internal(msg) => write!(f, "{}: {msg}", self.code()),
            Self::InProgress {
                operation_id: Some(id),
                message,
            } => write!(f, "{} (operation {id}): {message}", self.code()),
            Self::InProgress {
                operation_id: None,
                message,
            } => write!(f, "{}: {message}", self.code()),
            Self::ArtifactNotRetained { operation, .. }
            | Self::BinaryArtifactNotRetained { operation, .. }
            | Self::ChromiumArtifactNotRetained { operation, .. } => write!(
                f,
                "{}: signed archive for operation {} was already consumed and is not retained",
                self.code(),
                operation.id
            ),
            Self::NodeUnavailable { code, message } | Self::TransferFailed { code, message } => {
                write!(f, "{code}: {message}")
            }
            Self::InputDigestMismatch { expected, actual } => write!(
                f,
                "{}: unsigned input SHA-256 {actual} did not match expected {expected}",
                self.code()
            ),
            Self::OperationFailed {
                code,
                message,
                operation,
            } => write!(f, "{code} (operation {}): {message}", operation.id),
        }
    }
}

impl std::error::Error for SignError {}

/// Maps a machine-readable `macos.app_sign` error code to its canonical non-2xx HTTP status.
#[must_use]
pub fn status_for_error_code(code: &str) -> StatusCode {
    match code {
        error_code::CALLER_FORBIDDEN => StatusCode::FORBIDDEN,
        error_code::VALIDATION_FAILED
        | error_code::POLICY_VIOLATION
        | error_code::HOST_REFUSED
        | error_code::ARCHIVE_INVALID
        | error_code::INPUT_MISMATCH => StatusCode::UNPROCESSABLE_ENTITY,
        "operation.target_busy"
        | "operation.in_progress"
        | "operation.idempotency_conflict"
        | orbit_proto::rpc::CANCELLED => StatusCode::CONFLICT,
        error_code::ARTIFACT_NOT_RETAINED => StatusCode::GONE,
        "node.not_found"
        | "node.offline"
        | operations::interrupt::CODE
        | operations::interrupt::RESTORE_CODE
        | error_code::SESSION_UNAVAILABLE
        | error_code::IDENTITY_UNAVAILABLE => StatusCode::SERVICE_UNAVAILABLE,
        "operation.timed_out" => StatusCode::GATEWAY_TIMEOUT,
        error_code::INPUT_UNAVAILABLE
        | error_code::SIGN_FAILED
        | error_code::VERIFY_FAILED
        | error_code::OUTPUT_FAILED
        | error_code::BAD_RECEIPT
        | error_code::OUTPUT_UNAVAILABLE
        | error_code::OUTPUT_MISMATCH => StatusCode::BAD_GATEWAY,
        "internal" => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_GATEWAY,
    }
}

/// Maps a stored Operation error code string onto its static Orbit error code constant.
#[must_use]
pub fn static_error_code(code: &str) -> &'static str {
    match code {
        error_code::CALLER_FORBIDDEN => error_code::CALLER_FORBIDDEN,
        error_code::VALIDATION_FAILED => error_code::VALIDATION_FAILED,
        error_code::HOST_REFUSED => error_code::HOST_REFUSED,
        error_code::SESSION_UNAVAILABLE => error_code::SESSION_UNAVAILABLE,
        error_code::IDENTITY_UNAVAILABLE => error_code::IDENTITY_UNAVAILABLE,
        error_code::INPUT_UNAVAILABLE => error_code::INPUT_UNAVAILABLE,
        error_code::INPUT_MISMATCH => error_code::INPUT_MISMATCH,
        error_code::ARCHIVE_INVALID => error_code::ARCHIVE_INVALID,
        error_code::POLICY_VIOLATION => error_code::POLICY_VIOLATION,
        error_code::SIGN_FAILED => error_code::SIGN_FAILED,
        error_code::VERIFY_FAILED => error_code::VERIFY_FAILED,
        error_code::OUTPUT_FAILED => error_code::OUTPUT_FAILED,
        error_code::BAD_RECEIPT => error_code::BAD_RECEIPT,
        error_code::OUTPUT_UNAVAILABLE => error_code::OUTPUT_UNAVAILABLE,
        error_code::OUTPUT_MISMATCH => error_code::OUTPUT_MISMATCH,
        error_code::ARTIFACT_NOT_RETAINED => error_code::ARTIFACT_NOT_RETAINED,
        "operation.target_busy" => "operation.target_busy",
        "operation.in_progress" => "operation.in_progress",
        "operation.idempotency_conflict" => "operation.idempotency_conflict",
        "operation.timed_out" => "operation.timed_out",
        operations::interrupt::CODE => operations::interrupt::CODE,
        operations::interrupt::RESTORE_CODE => operations::interrupt::RESTORE_CODE,
        "node.offline" => "node.offline",
        "node.not_found" => "node.not_found",
        "internal" => "internal",
        orbit_proto::rpc::CANCELLED => orbit_proto::rpc::CANCELLED,
        _ => error_code::SIGN_FAILED,
    }
}

/// Converts a [`SignError`] into an Orbit [`ApiError`] with its canonical non-2xx HTTP status.
///
/// Repeated ephemeral requests never become HTTP `200 OK`: prior failures preserve their original
/// code and status, in-progress/queued/busy keys return `409 operation.in_progress`, and prior
/// succeeded non-retained runs return `410 macos_signing.artifact_not_retained`.
#[must_use]
pub fn sign_error_to_api(error: SignError) -> ApiError {
    match error {
        SignError::Forbidden { message, .. } => {
            ApiError::new(StatusCode::FORBIDDEN, error_code::CALLER_FORBIDDEN, message)
        }
        SignError::PolicyViolation(message) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::POLICY_VIOLATION,
            message,
        ),
        SignError::ValidationFailed(message) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::VALIDATION_FAILED,
            message,
        ),
        SignError::NodeUnavailable { code, message } => {
            ApiError::new(status_for_error_code(code), code, message)
        }
        SignError::Busy(message) => ApiError::conflict("operation.target_busy", message),
        SignError::InProgress {
            operation_id,
            message,
        } => {
            let api = ApiError::conflict("operation.in_progress", message);
            match operation_id {
                Some(id) => api.with_details(json!({ "operation_id": id })),
                None => api,
            }
        }
        SignError::IdempotencyConflict(message) => {
            ApiError::conflict("operation.idempotency_conflict", message)
        }
        SignError::ArtifactNotRetained { operation, receipt } => ApiError::new(
            StatusCode::GONE,
            error_code::ARTIFACT_NOT_RETAINED,
            format!(
                "Signed archive for operation {} was already consumed and is not retained. Use a new Idempotency-Key to run a fresh signing operation.",
                operation.id
            ),
        )
        .with_details(json!({
            "operation_id": operation.id,
            "receipt": receipt,
        })),
        SignError::BinaryArtifactNotRetained { operation, receipt } => ApiError::new(
            StatusCode::GONE,
            error_code::ARTIFACT_NOT_RETAINED,
            format!(
                "Signed archive for operation {} was already consumed and is not retained. Use a new Idempotency-Key to run a fresh signing operation.",
                operation.id
            ),
        )
        .with_details(json!({
            "operation_id": operation.id,
            "receipt": receipt,
        })),
        SignError::ChromiumArtifactNotRetained { operation, receipt } => ApiError::new(
            StatusCode::GONE,
            error_code::ARTIFACT_NOT_RETAINED,
            format!(
                "Signed archive for operation {} was already consumed and is not retained. Use a new Idempotency-Key to run a fresh signing operation.",
                operation.id
            ),
        )
        .with_details(json!({
            "operation_id": operation.id,
            "receipt": receipt,
        })),
        SignError::ArchiveInvalid(message) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::ARCHIVE_INVALID,
            message,
        ),
        SignError::InputDigestMismatch { expected, actual } => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::INPUT_MISMATCH,
            format!("unsigned input SHA-256 {actual} did not match expected {expected}"),
        ),
        SignError::TimedOut(message) => {
            ApiError::new(StatusCode::GATEWAY_TIMEOUT, "operation.timed_out", message)
        }
        SignError::TransferFailed { code, message } => {
            ApiError::new(status_for_error_code(code), code, message)
        }
        SignError::OperationFailed {
            operation,
            code,
            message,
        } => {
            let static_code = static_error_code(&code);
            ApiError::new(status_for_error_code(static_code), static_code, message)
                .with_details(json!({ "operation_id": operation.id }))
        }
        SignError::Internal(message) => {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
        }
    }
}

impl From<SignError> for ApiError {
    fn from(error: SignError) -> Self {
        sign_error_to_api(error)
    }
}

/// Resolves the authenticated Hub control-plane [`Caller`] for internal Hub release entry points.
///
/// # Errors
/// Returns [`SignError::Forbidden`] if no Hub control-plane node is registered with a valid
/// WireGuard identity, or [`SignError::Internal`] on a database error.
pub async fn hub_caller(state: &AppState) -> Result<Caller, SignError> {
    let hub_name = access::hub_node(state)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?
        .ok_or_else(|| SignError::Forbidden {
            caller: String::new(),
            message: "no Hub control-plane node is configured".into(),
        })?;
    let node = db::get_node(&hub_name)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?
        .ok_or_else(|| SignError::Forbidden {
            caller: hub_name.clone(),
            message: "configured Hub control-plane node is not registered".into(),
        })?;
    let ip = node
        .wireguard_ip
        .as_deref()
        .and_then(access::canonical_address)
        .ok_or_else(|| SignError::Forbidden {
            caller: hub_name.clone(),
            message: "configured Hub control-plane node has no canonical WireGuard IP".into(),
        })?;
    let caller = access::caller(ip)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?
        .filter(|peer| peer.node == hub_name)
        .ok_or_else(|| SignError::Forbidden {
            caller: hub_name,
            message: "could not verify Hub control-plane caller identity".into(),
        })?;
    authorize_caller(state, &caller).await?;
    Ok(caller)
}

/// Verifies `caller` has strict Hub control-plane authority (the serving host, `ORBIT_SERVING_NODE`)
/// and matches the registered node's identity scope.
///
/// Ordinary peers, `mini` itself, CI runners, and external nodes holding only a `node_access` grant
/// to the Hub are refused.
///
/// # Errors
/// Returns [`SignError::Forbidden`] when the caller lacks control-plane authority or its identity
/// does not match the registered node record.
pub async fn authorize_caller(state: &AppState, caller: &Caller) -> Result<(), SignError> {
    let refused = |message: &str| SignError::Forbidden {
        caller: caller.node.clone(),
        message: message.to_owned(),
    };
    if caller.node.is_empty() || caller.idempotency_scope.is_empty() {
        return Err(refused("authenticated Hub control-plane caller required"));
    }
    let is_control_plane = access::has_control_plane_authority(state, &caller.node)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?;
    if !is_control_plane {
        return Err(refused(
            "only Hub control-plane authority may initiate macOS release signing",
        ));
    }
    let Some(node) = db::get_node(&caller.node)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?
    else {
        return Err(refused("caller node is not registered"));
    };
    let Some(ip) = node
        .wireguard_ip
        .as_deref()
        .and_then(access::canonical_address)
    else {
        return Err(refused("caller node has no canonical WireGuard IP"));
    };
    let Some(expected) = access::caller(ip)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?
    else {
        return Err(refused("caller node identity could not be verified"));
    };
    if expected.node != caller.node || expected.idempotency_scope != caller.idempotency_scope {
        return Err(refused(
            "caller identity scope does not match registered node",
        ));
    }
    Ok(())
}

/// Validates static policy and syntactic invariants on `request`, returning its [`ApprovedPolicy`].
///
/// # Errors
/// Returns [`SignError::PolicyViolation`] for policy violations or [`SignError::ValidationFailed`]
/// for malformed idempotency keys or release metadata.
pub fn validate_request(
    request: &SignReleaseRequest,
) -> Result<&'static ApprovedPolicy, SignError> {
    let policy = validate_app_release(&request.release)?;
    validate_idempotency_key(&request.idempotency_key)?;
    Ok(policy)
}

/// Validates static policy and syntactic invariants on a unified [`SignArtifactRequest`].
///
/// # Errors
/// Returns [`SignError::PolicyViolation`] for policy violations or [`SignError::ValidationFailed`]
/// for malformed idempotency keys or artifact metadata.
pub fn validate_artifact_request(request: &SignArtifactRequest) -> Result<(), SignError> {
    match &request.artifact {
        ApprovedArtifact::App(release) => {
            validate_app_release(release)?;
        }
        ApprovedArtifact::Binary(release) => {
            validate_binary_release(release)?;
        }
        ApprovedArtifact::Chromium(release) => {
            validate_chromium_release(release)?;
        }
        ApprovedArtifact::GenericApp(release) => {
            release
                .target_id()
                .validate()
                .map_err(SignError::ValidationFailed)?;
            if !crate::release_pipelines::is_valid_repository_slug(release.repository()) {
                return Err(SignError::ValidationFailed(
                    "invalid repository slug".into(),
                ));
            }
            if !is_valid_bundle_identifier(release.bundle_id()) {
                return Err(SignError::ValidationFailed("invalid bundle_id".into()));
            }
            if !is_valid_release_version(release.release_version()) {
                return Err(SignError::ValidationFailed(
                    "release_version must be a valid semantic version".into(),
                ));
            }
            if !is_valid_source_commit(release.source_commit()) {
                return Err(SignError::ValidationFailed(
                    "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
                ));
            }
        }
        ApprovedArtifact::GenericBinary(release) => {
            release
                .target_id()
                .validate()
                .map_err(SignError::ValidationFailed)?;
            if !crate::release_pipelines::is_valid_repository_slug(release.repository()) {
                return Err(SignError::ValidationFailed(
                    "invalid repository slug".into(),
                ));
            }
            if !is_valid_binary_filename(release.binary_name()) {
                return Err(SignError::ValidationFailed("invalid binary_name".into()));
            }
            if !is_valid_bundle_identifier(release.identifier()) {
                return Err(SignError::ValidationFailed(
                    "invalid binary identifier".into(),
                ));
            }
            if !is_valid_source_commit(release.source_commit()) {
                return Err(SignError::ValidationFailed(
                    "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
                ));
            }
        }
    }
    validate_idempotency_key(&request.idempotency_key)
}

fn validate_app_release(release: &ApprovedRelease) -> Result<&'static ApprovedPolicy, SignError> {
    let policy = release.policy();
    policy
        .verify_requirements()
        .map_err(SignError::PolicyViolation)?;
    if !policy.is_release_signing_enabled() {
        return Err(SignError::PolicyViolation(format!(
            "release signing execution for target {:?} ({}) is refused pending owner decision",
            release.target(),
            policy.bundle_name(),
        )));
    }
    if release.repository() != policy.repository {
        return Err(SignError::PolicyViolation(format!(
            "repository {:?} is not approved; only {:?} is permitted",
            release.repository(),
            policy.repository
        )));
    }
    if !is_valid_release_version(release.release_version()) {
        return Err(SignError::ValidationFailed(format!(
            "release_version {:?} must be a valid semantic version (for example 0.7.8)",
            release.release_version()
        )));
    }
    if !is_valid_source_commit(release.source_commit()) {
        return Err(SignError::ValidationFailed(
            "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
        ));
    }
    match (
        policy.requires_signed_cef_runtime(),
        release.signed_cef_runtime(),
    ) {
        (true, Some(cef)) => cef.validate().map_err(SignError::PolicyViolation)?,
        (true, None) => {
            return Err(SignError::PolicyViolation(format!(
                "release signing for target {:?} requires a verified SignedCefRuntimeBinding",
                release.target(),
            )));
        }
        (false, None) => {}
        (false, Some(_)) => {
            return Err(SignError::PolicyViolation(format!(
                "signed_cef_runtime is not permitted for target {:?}",
                release.target(),
            )));
        }
    }
    Ok(policy)
}

fn validate_binary_release(
    release: &ApprovedBinaryRelease,
) -> Result<&'static ApprovedBinaryPolicy, SignError> {
    let policy = release.policy();
    policy
        .verify_requirements()
        .map_err(SignError::PolicyViolation)?;
    if !policy.is_release_signing_enabled() {
        return Err(SignError::PolicyViolation(format!(
            "release signing execution for binary target {:?} ({}) is disabled",
            release.target(),
            policy.binary_name(),
        )));
    }
    if release.repository() != policy.repository {
        return Err(SignError::PolicyViolation(format!(
            "repository {:?} is not approved; only {:?} is permitted",
            release.repository(),
            policy.repository
        )));
    }
    if !is_valid_source_commit(release.source_commit()) {
        return Err(SignError::ValidationFailed(
            "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
        ));
    }
    Ok(policy)
}

fn validate_chromium_release(
    release: &ApprovedChromiumRelease,
) -> Result<&'static ApprovedChromiumPolicy, SignError> {
    let policy = release.policy();
    policy
        .verify_requirements()
        .map_err(SignError::PolicyViolation)?;
    if !policy.is_release_signing_enabled() {
        return Err(SignError::PolicyViolation(format!(
            "release signing execution for Chromium target {:?} is disabled",
            release.target(),
        )));
    }
    if release.repository() != policy.repository {
        return Err(SignError::PolicyViolation(format!(
            "repository {:?} is not approved; only {:?} is permitted",
            release.repository(),
            policy.repository
        )));
    }
    if !is_valid_source_commit(release.source_commit()) {
        return Err(SignError::ValidationFailed(
            "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
        ));
    }
    if release.expected_input_bytes() == 0
        || release.expected_input_bytes() > MAX_CEF_UPSTREAM_BYTES
    {
        return Err(SignError::ValidationFailed(format!(
            "expected_input_bytes {} must be within 1..={MAX_CEF_UPSTREAM_BYTES}",
            release.expected_input_bytes()
        )));
    }
    Ok(policy)
}

fn validate_idempotency_key(key: &str) -> Result<(), SignError> {
    if !idb::is_valid_key(key) {
        return Err(SignError::ValidationFailed(
            "idempotency_key must have 1 to 128 characters from A-Z a-z 0-9 . _ : -".into(),
        ));
    }
    Ok(())
}

/// Hub internal release entry point: signs one approved unsigned macOS `.app` ZIP on `mini`
/// using the existing Hub authorization, idempotency, Operation, sealed order bus, and
/// JetStream object transfer channels.
///
/// Repeated requests with an already-seen `(caller, idempotency_key)` never return a new
/// [`SignedRelease`]: concurrent or running/queued repeats fail with [`SignError::InProgress`],
/// failed repeats return [`SignError::OperationFailed`] with the original code, mismatching inputs
/// fail with [`SignError::IdempotencyConflict`], and already-consumed successes fail with
/// [`SignError::ArtifactNotRetained`].
///
/// # Errors
/// Returns [`SignError`] on authorization failure, policy/validation error, idempotency conflict or
/// non-reusable repeat, unavailable or busy `mini`, archive/digest mismatch, transfer or operation
/// timeout, agent failure, bad receipt, or signed output mismatch.
pub async fn sign_release<R>(
    state: &AppState,
    caller: &Caller,
    request: SignReleaseRequest,
    input: R,
) -> Result<SignedRelease, SignError>
where
    R: AsyncRead + Unpin,
{
    sign_release_with_timeouts(state, caller, request, input, SigningTimeouts::default()).await
}

/// [`sign_release`] with explicit [`SigningTimeouts`] for transfer, operation, and cleanup bounds.
///
/// # Errors
/// Returns [`SignError`] under the same conditions as [`sign_release`].
pub async fn sign_release_with_timeouts<R>(
    state: &AppState,
    caller: &Caller,
    request: SignReleaseRequest,
    input: R,
    timeouts: SigningTimeouts,
) -> Result<SignedRelease, SignError>
where
    R: AsyncRead + Unpin,
{
    let policy = request.release.policy();
    let (signed, _) =
        sign_artifact_inner(state, caller, request.into(), input, None, None, timeouts).await?;
    let SignReceipt::App(receipt) = signed.receipt else {
        return Err(SignError::Internal(
            "app release signing unexpectedly returned a non-app receipt".into(),
        ));
    };
    Ok(SignedRelease {
        operation: signed.operation,
        policy,
        receipt,
        archive: signed.archive,
    })
}

/// Convenience entry point for signing an in-memory unsigned `.app` ZIP byte slice.
///
/// # Errors
/// Returns [`SignError`] under the same conditions as [`sign_release`].
pub async fn sign_release_bytes(
    state: &AppState,
    caller: &Caller,
    request: SignReleaseRequest,
    input: &[u8],
) -> Result<SignedRelease, SignError> {
    sign_release(state, caller, request, std::io::Cursor::new(input)).await
}

/// File-based Hub internal release entry point: reads one regular unsigned `.app` ZIP from
/// `unsigned_zip`, signs it on `mini` under Hub control-plane authority, and writes the verified
/// signed ZIP to `signed_zip_out` plus its `.sha256` sidecar.
///
/// Refuses symlinks for `unsigned_zip` and refuses overwriting an existing `signed_zip_out` or
/// sidecar file. Writes nothing on failure or repeated idempotency key.
///
/// # Errors
/// Returns [`SignError`] if input/output paths are unsafe, authorization fails, or signing fails.
pub async fn sign_release_to_path(
    state: &AppState,
    caller: &Caller,
    request: SignReleaseRequest,
    unsigned_zip: &Path,
    signed_zip_out: &Path,
) -> Result<SignedRelease, SignError> {
    let meta = tokio::fs::symlink_metadata(unsigned_zip)
        .await
        .map_err(|err| {
            SignError::ArchiveInvalid(format!("cannot read {}: {err}", unsigned_zip.display()))
        })?;
    if !meta.file_type().is_file() {
        return Err(SignError::ArchiveInvalid(format!(
            "unsigned input {} must be a regular file",
            unsigned_zip.display()
        )));
    }
    if meta.len() == 0 || meta.len() > MAX_ARCHIVE_BYTES {
        return Err(SignError::ArchiveInvalid(format!(
            "unsigned input size {} must be within 1..={MAX_ARCHIVE_BYTES}",
            meta.len()
        )));
    }
    let Some(file_name) = signed_zip_out.file_name().and_then(|n| n.to_str()) else {
        return Err(SignError::ValidationFailed(
            "signed_zip_out must name a valid UTF-8 output file".into(),
        ));
    };
    let sidecar_path = signed_zip_out.with_file_name(format!("{file_name}.sha256"));
    if signed_zip_out.exists() || sidecar_path.exists() {
        return Err(SignError::ValidationFailed(format!(
            "output path {} or its .sha256 sidecar already exists",
            signed_zip_out.display()
        )));
    }

    let file = tokio::fs::File::open(unsigned_zip).await.map_err(|err| {
        SignError::ArchiveInvalid(format!("open {}: {err}", unsigned_zip.display()))
    })?;
    let signed = sign_release(state, caller, request, file).await?;
    write_new_file(signed_zip_out, &signed.archive).await?;
    let sidecar = format!("{}  {file_name}\n", signed.receipt.sha256);
    if let Err(err) = write_new_file(&sidecar_path, sidecar.as_bytes()).await {
        let _ = tokio::fs::remove_file(signed_zip_out).await;
        return Err(err);
    }
    Ok(signed)
}

/// Ephemeral Hub-internal entry point for signing any [`ApprovedArtifact`] (Conn Server `.app`
/// ZIP or Darwin Agent standalone arm64 `orbit-agent` `tar.gz`) on `mini` without retaining
/// signed bytes on disk.
///
/// Repeating a succeeded `Idempotency-Key` fails with `410 macos_signing.artifact_not_retained`.
///
/// # Errors
/// Returns [`SignError`] on authorization failure, policy/validation error, idempotency conflict
/// or non-reusable repeat, unavailable or busy `mini`, archive/digest mismatch, timeout, agent
/// failure, bad receipt, or output mismatch.
pub async fn sign_artifact<R>(
    state: &AppState,
    caller: &Caller,
    request: SignArtifactRequest,
    input: R,
) -> Result<SignedArtifact, SignError>
where
    R: AsyncRead + Unpin,
{
    sign_artifact_with_timeouts(state, caller, request, input, SigningTimeouts::default()).await
}

/// [`sign_artifact`] with explicit [`SigningTimeouts`].
///
/// # Errors
/// Returns [`SignError`] under the same conditions as [`sign_artifact`].
pub async fn sign_artifact_with_timeouts<R>(
    state: &AppState,
    caller: &Caller,
    request: SignArtifactRequest,
    input: R,
    timeouts: SigningTimeouts,
) -> Result<SignedArtifact, SignError>
where
    R: AsyncRead + Unpin,
{
    let (signed, _) =
        sign_artifact_inner(state, caller, request, input, None, None, timeouts).await?;
    Ok(signed)
}

/// Convenience ephemeral entry point for signing an in-memory [`ApprovedArtifact`] byte slice.
///
/// # Errors
/// Returns [`SignError`] under the same conditions as [`sign_artifact`].
pub async fn sign_artifact_bytes(
    state: &AppState,
    caller: &Caller,
    request: SignArtifactRequest,
    input: &[u8],
) -> Result<SignedArtifact, SignError> {
    sign_artifact(state, caller, request, std::io::Cursor::new(input)).await
}

/// Durably retained Hub-internal release signing entry point for any [`ApprovedArtifact`] (Agent
/// Conn Server `.app` ZIP or Darwin Agent standalone arm64 `orbit-agent` `tar.gz`).
///
/// Reuses the exact same Hub authorization, static policy, `mini` locking, sealed order bus, and
/// JetStream transfer pipeline as [`sign_artifact`], and durably persists the verified signed
/// output, its `.sha256` sidecar, and an authenticated `binding.json` under
/// `<storage_root>/<operation_id>/` **before** settling the Operation as `succeeded`.
///
/// On a durable same-input retry with the same `(caller, idempotency_key)` and matching input
/// digest/fingerprint:
/// - If the prior Operation settled as `succeeded` with retention, loads and cryptographically
///   verifies the retained bytes, `.sha256` sidecar, `binding.json`, owner-only permissions, and
///   no-symlink invariants, returning [`RetainedOutcome::Replayed`] without re-dispatching.
/// - If the prior Operation failed (including agent failure, timeout, interruption, cancellation,
///   or disk/retention failure), returns the stored [`SignError::OperationFailed`] and never
///   re-dispatches.
/// - If the prior Operation succeeded via an ephemeral non-retained call, fails closed with `410
///   macos_signing.artifact_not_retained`.
/// - If retained files are missing, tampered, symlinked, or have unsafe permissions, fails closed
///   and never re-dispatches.
///
/// `storage_root` must be a trusted Hub-private absolute directory path (never derived from
/// untrusted caller parameters).
///
/// # Errors
/// Returns [`SignError`] on authorization failure, policy/validation error, unsafe `storage_root`,
/// idempotency conflict, in-progress/busy lock, unavailable `mini`, archive/digest mismatch,
/// timeout, agent/retention failure, or tampered/missing retained files.
pub async fn sign_artifact_retained<R>(
    state: &AppState,
    caller: &Caller,
    request: SignArtifactRequest,
    input: R,
    storage_root: &Path,
) -> Result<RetainedSignedArtifact, SignError>
where
    R: AsyncRead + Unpin,
{
    sign_artifact_retained_with_timeouts(
        state,
        caller,
        request,
        input,
        storage_root,
        SigningTimeouts::default(),
    )
    .await
}

/// [`sign_artifact_retained`] with explicit [`SigningTimeouts`].
///
/// # Errors
/// Returns [`SignError`] under the same conditions as [`sign_artifact_retained`].
pub async fn sign_artifact_retained_with_timeouts<R>(
    state: &AppState,
    caller: &Caller,
    request: SignArtifactRequest,
    input: R,
    storage_root: &Path,
    timeouts: SigningTimeouts,
) -> Result<RetainedSignedArtifact, SignError>
where
    R: AsyncRead + Unpin,
{
    let (signed, retained) = sign_artifact_inner(
        state,
        caller,
        request,
        input,
        Some(storage_root),
        None,
        timeouts,
    )
    .await?;
    let Some((outcome, retained)) = retained else {
        return Err(SignError::Internal(
            "retained signing succeeded without retained artifact metadata".into(),
        ));
    };
    Ok(RetainedSignedArtifact {
        signed,
        outcome,
        retained,
    })
}

/// [`sign_artifact_retained_with_timeouts`] routing to the signing node selected by
/// `(target_id, selector)` via [`resolve_signing_node_for`].
#[expect(
    clippy::too_many_arguments,
    reason = "retained generic signing takes explicit target_id, selector, input stream, storage root, and timeouts"
)]
pub async fn sign_artifact_retained_with_selector<R>(
    state: &AppState,
    caller: &Caller,
    request: SignArtifactRequest,
    target_id: &str,
    selector: &crate::release_pipelines::NodeSelector,
    input: R,
    storage_root: &Path,
    timeouts: SigningTimeouts,
) -> Result<RetainedSignedArtifact, SignError>
where
    R: AsyncRead + Unpin,
{
    let (signed, retained) = sign_artifact_inner(
        state,
        caller,
        request,
        input,
        Some(storage_root),
        Some((target_id, selector)),
        timeouts,
    )
    .await?;
    let Some((outcome, retained)) = retained else {
        return Err(SignError::Internal(
            "retained signing succeeded without retained artifact metadata".into(),
        ));
    };
    Ok(RetainedSignedArtifact {
        signed,
        outcome,
        retained,
    })
}

/// Convenience durably retained entry point for signing an in-memory [`ApprovedArtifact`] slice.
///
/// # Errors
/// Returns [`SignError`] under the same conditions as [`sign_artifact_retained`].
pub async fn sign_artifact_retained_bytes(
    state: &AppState,
    caller: &Caller,
    request: SignArtifactRequest,
    input: &[u8],
    storage_root: &Path,
) -> Result<RetainedSignedArtifact, SignError> {
    sign_artifact_retained(
        state,
        caller,
        request,
        std::io::Cursor::new(input),
        storage_root,
    )
    .await
}

/// Strictly read-only Hub-internal lookup for a confirmed, durably retained signed Darwin
/// Orbit Agent (`orbit-agent`) archive matching an exact 40-character lowercase Git `source_commit`
/// SHA.
///
/// Never mutates SQLite, never creates directories, never touches GitHub or NATS, and never
/// triggers signing on `mini`. Returns `Ok(None)` when no `Status::Succeeded` Darwin Agent
/// signing Operation exists for `source_commit` (including missing, queued, running, cancelled,
/// failed, or unreconciled `retained_pending` records, as well as records belonging to other
/// products or other commits).
///
/// Fails closed on any anomaly when a `Status::Succeeded` record exists for `source_commit`:
/// conflicting multiple/sibling records, non-retained ephemeral signing, corrupted or mismatched
/// Operation/receipt/idempotency metadata, wrong product or signature identity, or missing,
/// symlinked, loosely permitted, or byte-corrupted retained files on disk.
///
/// # Errors
/// Returns [`SignError`] on unauthorized caller, malformed `source_commit` or `storage_root`,
/// conflicting records, non-retained ephemeral signing, corrupted/mismatched SQLite or receipt
/// metadata, or missing/tampered retained files on disk.
pub async fn lookup_retained_darwin_agent(
    state: &AppState,
    caller: &Caller,
    source_commit: &str,
    storage_root: &Path,
) -> Result<Option<RetainedDarwinAgent>, SignError> {
    lookup_retained_darwin_agent_with_timeout(
        state,
        caller,
        source_commit,
        storage_root,
        SigningTimeouts::default().transfer,
    )
    .await
}

/// [`lookup_retained_darwin_agent`] with an explicit transfer/read timeout bound.
///
/// # Errors
/// Returns [`SignError`] under the same conditions as [`lookup_retained_darwin_agent`].
pub async fn lookup_retained_darwin_agent_with_timeout(
    state: &AppState,
    caller: &Caller,
    source_commit: &str,
    storage_root: &Path,
    timeout: Duration,
) -> Result<Option<RetainedDarwinAgent>, SignError> {
    authorize_caller(state, caller).await?;
    if !is_valid_source_commit(source_commit) {
        return Err(SignError::ValidationFailed(
            "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
        ));
    }
    let app_policy = ReleaseTarget::OrbitAgent.policy();
    app_policy
        .verify_requirements()
        .map_err(SignError::PolicyViolation)?;
    if !app_policy.is_release_signing_enabled() {
        return Err(SignError::PolicyViolation(format!(
            "release signing execution for target {:?} ({}) is disabled",
            app_policy.target,
            app_policy.bundle_name(),
        )));
    }
    let binary_policy = BinaryTarget::DarwinAgent.policy();
    binary_policy
        .verify_requirements()
        .map_err(SignError::PolicyViolation)?;
    if !binary_policy.is_release_signing_enabled() {
        return Err(SignError::PolicyViolation(format!(
            "release signing execution for binary target {:?} ({}) is disabled",
            binary_policy.target,
            binary_policy.binary_name(),
        )));
    }
    retention::validate_storage_root_path(storage_root)?;

    let bundle_wire = serde_json::to_value(app_policy.bundle)
        .ok()
        .and_then(|val| val.as_str().map(str::to_owned))
        .ok_or_else(|| {
            SignError::Internal("approved app bundle policy did not serialize to a string".into())
        })?;

    let candidate_ids =
        query_darwin_agent_operation_ids(binary_policy, app_policy.id, &bundle_wire, source_commit)
            .await?;
    if candidate_ids.is_empty() {
        return Ok(None);
    }

    let mut succeeded = Vec::new();
    let mut others = Vec::new();
    for op_id in candidate_ids {
        let operation = db::get_operation(op_id)
            .await
            .map_err(|err| SignError::Internal(err.to_string()))?
            .ok_or_else(|| {
                SignError::Internal(format!(
                    "matched macOS signing operation {op_id} is missing"
                ))
            })?;
        if operation.status == Status::Succeeded {
            succeeded.push(operation);
        } else {
            others.push(operation);
        }
    }

    if succeeded.is_empty() {
        return Ok(None);
    }
    if succeeded.len() > 1 {
        return Err(SignError::IdempotencyConflict(
            "multiple succeeded Darwin Agent signing operations exist for this source commit"
                .into(),
        ));
    }

    if let Some(in_progress) = others
        .iter()
        .find(|op| matches!(op.status, Status::Queued | Status::Running))
    {
        return Err(SignError::InProgress {
            operation_id: Some(in_progress.id),
            message: format!(
                "in-progress Darwin Agent signing operation {} exists for this source commit",
                in_progress.id
            ),
        });
    }

    let op = succeeded
        .into_iter()
        .next()
        .expect("single succeeded operation verified above");

    let bad = |message: String| SignError::TransferFailed {
        code: error_code::BAD_RECEIPT,
        message,
    };

    if op.error.is_some() || op.error_code.is_some() {
        return Err(bad(
            "settled Darwin Agent signing operation unexpectedly carries error metadata".into(),
        ));
    }

    let is_app_bundle_op = op.input.get("policy").and_then(Value::as_str) == Some(app_policy.id)
        || op.input.get("bundle").and_then(Value::as_str) == Some(bundle_wire.as_str());

    if is_app_bundle_op {
        ensure_no_foreign_orbit_agent_app_fields(&op.input, "stored Operation input")
            .map_err(bad)?;
        if let Some(res) = op.result.as_ref() {
            ensure_no_foreign_orbit_agent_app_fields(res, "settled Operation result")
                .map_err(bad)?;
        }

        let Some(input_obj) = op.input.get("input").and_then(Value::as_object) else {
            return Err(bad("stored Operation input.input is missing".into()));
        };
        let input_sha256 = input_obj
            .get("sha256")
            .and_then(Value::as_str)
            .and_then(Sha256Hex::parse)
            .ok_or_else(|| {
                bad("stored Operation input.input.sha256 is missing or invalid".into())
            })?;
        let input_bytes = input_obj
            .get("bytes")
            .and_then(Value::as_u64)
            .filter(|&bytes| bytes > 0 && bytes <= MAX_ARCHIVE_BYTES)
            .ok_or_else(|| {
                bad("stored Operation input.input.bytes is missing or out of bounds".into())
            })?;
        let release_version = op
            .input
            .get("release_version")
            .and_then(Value::as_str)
            .filter(|ver| is_valid_release_version(ver))
            .ok_or_else(|| {
                bad("stored Operation input.release_version is missing or invalid".into())
            })?
            .to_owned();

        let release = ApprovedRelease::new(
            ReleaseTarget::OrbitAgent,
            APPROVED_REPOSITORY,
            release_version.clone(),
            source_commit,
            input_sha256.clone(),
        )?
        .with_bundle_id(op.input["bundle_id"].as_str().unwrap_or_default())
        .map_err(|_| bad("stored Orbit Agent identity is not approved".into()))?;
        let artifact = ApprovedArtifact::App(release);
        let expected_fingerprint =
            artifact_fingerprint(&artifact, input_sha256.as_str(), input_bytes);

        let is_clean_ephemeral = op.input.get("retained").is_none()
            && op
                .result
                .as_ref()
                .and_then(Value::as_object)
                .is_some_and(|res| {
                    res.get("retained").is_none()
                        && res.get("retained_pending").is_none()
                        && res.get("retained_artifact").is_none()
                });
        if is_clean_ephemeral {
            if op.input.get("policy").and_then(Value::as_str) != Some(app_policy.id)
                || op.input.get("source_commit").and_then(Value::as_str) != Some(source_commit)
            {
                return Err(bad(
                    "settled Operation policy or source_commit does not match Orbit Agent lookup"
                        .into(),
                ));
            }
            verify_operation_idempotency(op.id, &caller.idempotency_scope, &expected_fingerprint)
                .await?;
            let receipt = op
                .result
                .as_ref()
                .and_then(|res| res.get("receipt"))
                .and_then(|val| serde_json::from_value::<AppSignReceipt>(val.clone()).ok())
                .map(Box::new);
            return Err(SignError::ArtifactNotRetained {
                operation: Box::new(op),
                receipt,
            });
        }

        let expected_bucket = answered_bucket(state, &op).await?;
        let (receipt, stored_source_commit) = validate_retained_operation_and_result(
            &artifact,
            &op,
            &expected_bucket,
            input_sha256.as_str(),
            input_bytes,
            ExpectedResultState::Retained,
        )?;
        let SignReceipt::App(app_receipt) = receipt else {
            return Err(bad(
                "settled Orbit Agent signing operation did not carry an app signing receipt".into(),
            ));
        };
        if constant_time_eq(
            app_receipt.sha256.as_str().as_bytes(),
            input_sha256.as_str().as_bytes(),
        ) {
            return Err(bad(
                "settled Orbit Agent signed archive sha256 must differ from unsigned input sha256"
                    .into(),
            ));
        }

        let idempotency =
            verify_operation_idempotency(op.id, &caller.idempotency_scope, &expected_fingerprint)
                .await?;

        for other in &others {
            ensure_no_authoritative_sibling_conflict(other)?;
        }

        let format = artifact.archive_format();
        let expected_binding = RetainedBinding {
            schema_version: BINDING_SCHEMA_VERSION,
            operation_id: op.id,
            caller_scope: caller.idempotency_scope.clone(),
            idempotency_key: idempotency.key,
            fingerprint: idempotency.fingerprint,
            policy: app_policy.id.to_owned(),
            target: artifact.retained_target(),
            repository: app_policy.repository.to_owned(),
            release_version: Some(release_version),
            cef_version: None,
            platform: None,
            signed_cef_runtime: None,
            source_commit: stored_source_commit.clone(),
            input_sha256,
            input_bytes,
            artifact_filename: format.retained_filename().to_owned(),
            receipt: SignReceipt::App(app_receipt.clone()),
        };

        let (archive, _retained_paths) =
            load_retained_bounded(storage_root, expected_binding, format, timeout).await?;

        let (binary_sha256, binary_bytes) =
            hash_signed_orbit_agent_executable(&archive).map_err(bad)?;
        if constant_time_eq(
            binary_sha256.as_str().as_bytes(),
            app_receipt.sha256.as_str().as_bytes(),
        ) {
            return Err(bad(
                "settled Orbit Agent executable sha256 must differ from signed archive sha256"
                    .into(),
            ));
        }

        return Ok(Some(RetainedDarwinAgent {
            operation_id: op.id,
            format: RetainedDarwinAgentFormat::AppBundle(app_policy),
            source_commit: stored_source_commit,
            archive,
            archive_sha256: app_receipt.sha256,
            archive_bytes: app_receipt.bytes,
            binary_sha256,
            binary_bytes,
        }));
    }

    ensure_no_foreign_product_fields(&op.input, "stored Operation input").map_err(bad)?;
    if let Some(res) = op.result.as_ref() {
        ensure_no_foreign_product_fields(res, "settled Operation result").map_err(bad)?;
    }

    let Some(input_obj) = op.input.get("input").and_then(Value::as_object) else {
        return Err(bad("stored Operation input.input is missing".into()));
    };
    let input_sha256 = input_obj
        .get("sha256")
        .and_then(Value::as_str)
        .and_then(Sha256Hex::parse)
        .ok_or_else(|| bad("stored Operation input.input.sha256 is missing or invalid".into()))?;
    let input_bytes = input_obj
        .get("bytes")
        .and_then(Value::as_u64)
        .filter(|&bytes| bytes > 0 && bytes <= MAX_BINARY_ARCHIVE_BYTES)
        .ok_or_else(|| {
            bad("stored Operation input.input.bytes is missing or out of bounds".into())
        })?;

    let release = ApprovedBinaryRelease::new(
        BinaryTarget::DarwinAgent,
        APPROVED_REPOSITORY,
        source_commit,
        input_sha256.clone(),
    )?
    .with_identifier(op.input["identifier"].as_str().unwrap_or_default())
    .map_err(|_| bad("stored Orbit Agent identity is not approved".into()))?;
    let artifact = ApprovedArtifact::Binary(release);
    let expected_fingerprint = artifact_fingerprint(&artifact, input_sha256.as_str(), input_bytes);

    let is_clean_ephemeral = op.input.get("retained").is_none()
        && op
            .result
            .as_ref()
            .and_then(Value::as_object)
            .is_some_and(|res| {
                res.get("retained").is_none()
                    && res.get("retained_pending").is_none()
                    && res.get("retained_artifact").is_none()
            });
    if is_clean_ephemeral {
        if op.input.get("policy").and_then(Value::as_str) != Some(binary_policy.id)
            || op.input.get("source_commit").and_then(Value::as_str) != Some(source_commit)
        {
            return Err(bad(
                "settled Operation policy or source_commit does not match Darwin Agent lookup"
                    .into(),
            ));
        }
        verify_operation_idempotency(op.id, &caller.idempotency_scope, &expected_fingerprint)
            .await?;
        let receipt = op
            .result
            .as_ref()
            .and_then(|res| res.get("receipt"))
            .and_then(|val| serde_json::from_value::<BinarySignReceipt>(val.clone()).ok())
            .map(Box::new);
        return Err(SignError::BinaryArtifactNotRetained {
            operation: Box::new(op),
            receipt,
        });
    }

    let expected_bucket = answered_bucket(state, &op).await?;
    let (receipt, stored_source_commit) = validate_retained_operation_and_result(
        &artifact,
        &op,
        &expected_bucket,
        input_sha256.as_str(),
        input_bytes,
        ExpectedResultState::Retained,
    )?;
    let SignReceipt::Binary(binary_receipt) = receipt else {
        return Err(bad(
            "settled Darwin Agent signing operation did not carry a binary signing receipt".into(),
        ));
    };
    if constant_time_eq(
        binary_receipt.binary_sha256.as_str().as_bytes(),
        binary_receipt.sha256.as_str().as_bytes(),
    ) {
        return Err(bad(
            "settled Darwin Agent receipt binary_sha256 must differ from signed archive sha256"
                .into(),
        ));
    }
    if constant_time_eq(
        binary_receipt.sha256.as_str().as_bytes(),
        input_sha256.as_str().as_bytes(),
    ) {
        return Err(bad(
            "settled Darwin Agent signed archive sha256 must differ from unsigned input sha256"
                .into(),
        ));
    }

    let idempotency =
        verify_operation_idempotency(op.id, &caller.idempotency_scope, &expected_fingerprint)
            .await?;

    for other in &others {
        ensure_no_authoritative_sibling_conflict(other)?;
    }

    let format = artifact.archive_format();
    let expected_binding = RetainedBinding {
        schema_version: BINDING_SCHEMA_VERSION,
        operation_id: op.id,
        caller_scope: caller.idempotency_scope.clone(),
        idempotency_key: idempotency.key,
        fingerprint: idempotency.fingerprint,
        policy: binary_policy.id.to_owned(),
        target: artifact.retained_target(),
        repository: binary_policy.repository.to_owned(),
        release_version: None,
        cef_version: None,
        platform: None,
        signed_cef_runtime: None,
        source_commit: stored_source_commit.clone(),
        input_sha256,
        input_bytes,
        artifact_filename: format.retained_filename().to_owned(),
        receipt: SignReceipt::Binary(binary_receipt.clone()),
    };

    let (archive, _retained_paths) =
        load_retained_bounded(storage_root, expected_binding, format, timeout).await?;

    Ok(Some(RetainedDarwinAgent {
        operation_id: op.id,
        format: RetainedDarwinAgentFormat::LegacyBinary(binary_policy),
        source_commit: stored_source_commit,
        archive,
        archive_sha256: binary_receipt.sha256,
        archive_bytes: binary_receipt.bytes,
        binary_sha256: binary_receipt.binary_sha256,
        binary_bytes: binary_receipt.binary_bytes,
    }))
}

/// The signed output of a settled, durably retained Conn Server signing run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedConnServerSigning {
    /// The signed `.zip` digest the designated signer returned (never the unsigned input digest).
    pub signed_sha256: Sha256Hex,
    /// The signed `.zip` size in bytes.
    pub signed_bytes: u64,
}

/// Verifies `operation` as the succeeded, durably retained Conn Server ([`ReleaseTarget::ConnServer`])
/// signing run of `source_commit` from the unsigned signing input `input_sha256`, on the designated
/// signer node under the approved repository and team, and returns its signed output.
///
/// The unsigned signing input (what a promoted `conn-server-darwin-arm64` entry names) and the signed
/// output (what the Hub publishes and delivers) stay distinct: a receipt whose signed digest equals
/// the input digest is refused.
///
/// # Errors
/// Returns [`SignError`] on an unauthorized caller, a malformed commit or digest, an Operation that
/// did not succeed, ran on another node, or names another policy, team, repository, commit or
/// input, a receipt that does not verify, or an idempotency record that does not bind the run.
pub async fn verify_retained_conn_server_signing(
    state: &AppState,
    caller: &Caller,
    operation: &Operation,
    source_commit: &str,
    input_sha256: &str,
) -> Result<VerifiedConnServerSigning, SignError> {
    authorize_caller(state, caller).await?;
    let bad = |message: &str| SignError::TransferFailed {
        code: error_code::BAD_RECEIPT,
        message: message.to_owned(),
    };
    let input_sha256 = Sha256Hex::parse(input_sha256).ok_or_else(|| {
        SignError::ValidationFailed("Conn Server signing input must be a SHA-256 digest".into())
    })?;
    if operation.status != Status::Succeeded
        || operation.error.is_some()
        || operation.error_code.is_some()
    {
        return Err(bad("Conn Server signing operation did not succeed"));
    }
    let input_bytes = operation
        .input
        .get("input")
        .and_then(|input| input.get("bytes"))
        .and_then(Value::as_u64)
        .filter(|&bytes| bytes > 0 && bytes <= MAX_ARCHIVE_BYTES)
        .ok_or_else(|| bad("stored Operation input.input.bytes is missing or out of bounds"))?;
    let release_version = operation
        .input
        .get("release_version")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("stored Operation input.release_version is missing"))?;
    // Reconstruct the original layout only for verifying a retained signing operation.
    let helpers: Vec<ApprovedHelper> =
        serde_json::from_value(operation.input["helpers"].clone())
            .map_err(|_| bad("stored Conn Server helpers are missing or invalid"))?;
    let mut release = ApprovedRelease::new(
        ReleaseTarget::ConnServer,
        APPROVED_REPOSITORY,
        release_version,
        source_commit,
        input_sha256.clone(),
    )?
    .with_bundle_id(operation.input["bundle_id"].as_str().unwrap_or_default())
    .map_err(|_| bad("stored Conn Server identity is not approved"))?;
    release.helpers = ApprovedBundle::ConnServer
        .helper_layout(&helpers)
        .map_err(|_| bad("stored Conn Server helpers are not approved"))?;
    let artifact = ApprovedArtifact::App(release);
    let expected_bucket = answered_bucket(state, operation).await?;
    let (receipt, _) = validate_retained_operation_and_result(
        &artifact,
        operation,
        &expected_bucket,
        input_sha256.as_str(),
        input_bytes,
        ExpectedResultState::Retained,
    )?;
    let SignReceipt::App(receipt) = receipt else {
        return Err(bad(
            "Conn Server signing operation did not carry an app signing receipt",
        ));
    };
    if constant_time_eq(
        receipt.sha256.as_str().as_bytes(),
        input_sha256.as_str().as_bytes(),
    ) {
        return Err(bad(
            "Conn Server signed archive sha256 must differ from unsigned input sha256",
        ));
    }
    let fingerprint = artifact_fingerprint(&artifact, input_sha256.as_str(), input_bytes);
    verify_operation_idempotency(operation.id, &caller.idempotency_scope, &fingerprint).await?;
    Ok(VerifiedConnServerSigning {
        signed_sha256: receipt.sha256,
        signed_bytes: receipt.bytes,
    })
}

async fn query_darwin_agent_operation_ids(
    binary_policy: &ApprovedBinaryPolicy,
    app_policy_id: &str,
    bundle_wire: &str,
    source_commit: &str,
) -> Result<Vec<Uuid>, SignError> {
    let rows = db::sql(
        "SELECT id
         FROM operations
         WHERE kind = ?1
           AND (
             json_extract(params, '$.source_commit') = ?2
             OR json_extract(result, '$.source_commit') = ?2
             OR json_extract(result, '$.receipt.source_commit') = ?2
           )
           AND (
             json_extract(params, '$.policy') = ?3
             OR json_extract(params, '$.binary') = ?4
             OR json_extract(result, '$.policy') = ?3
             OR json_extract(result, '$.binary') = ?4
             OR json_extract(result, '$.receipt.binary') = ?4
             OR json_extract(params, '$.policy') = ?5
             OR json_extract(params, '$.bundle') = ?6
             OR json_extract(result, '$.policy') = ?5
             OR json_extract(result, '$.bundle') = ?6
             OR json_extract(result, '$.receipt.bundle') = ?6
           )
         ORDER BY rowid ASC",
    )
    .map_err(|err| SignError::Internal(err.to_string()))?
    .bind(action::MACOS_APP_SIGN)
    .bind(source_commit)
    .bind(binary_policy.id)
    .bind(binary_policy.binary.wire_name())
    .bind(app_policy_id)
    .bind(bundle_wire)
    .select()
    .await
    .map_err(|err| SignError::Internal(err.to_string()))?;

    let mut ids = Vec::with_capacity(rows.len());
    for row in rows {
        let raw_id: String = row
            .try_get(0)
            .map_err(|err| SignError::Internal(err.to_string()))?;
        let id = Uuid::parse_str(&raw_id)
            .map_err(|err| SignError::Internal(format!("stored operation id {raw_id:?}: {err}")))?;
        ids.push(id);
    }
    Ok(ids)
}

fn ensure_no_foreign_product_fields(value: &Value, context: &str) -> Result<(), String> {
    const FOREIGN_FIELDS: &[&str] = &[
        "bundle",
        "bundle_id",
        "helpers",
        "release_version",
        "chromium",
        "cef_version",
        "platform",
        "signed_cef_runtime",
    ];
    let Some(map) = value.as_object() else {
        return Err(format!("{context} is not a JSON object"));
    };
    for &field in FOREIGN_FIELDS {
        if map.contains_key(field) {
            return Err(format!(
                "{context} contains disallowed non-binary product field {field:?}"
            ));
        }
    }
    Ok(())
}

fn ensure_no_foreign_orbit_agent_app_fields(value: &Value, context: &str) -> Result<(), String> {
    const FOREIGN_FIELDS: &[&str] = &[
        "binary",
        "binary_name",
        "binary_sha256",
        "binary_bytes",
        "chromium",
        "cef_version",
        "platform",
        "signed_cef_runtime",
    ];
    let Some(map) = value.as_object() else {
        return Err(format!("{context} is not a JSON object"));
    };
    for &field in FOREIGN_FIELDS {
        if map.contains_key(field) {
            return Err(format!(
                "{context} contains disallowed non-OrbitAgent product field {field:?}"
            ));
        }
    }
    Ok(())
}

fn hash_signed_orbit_agent_executable(archive: &[u8]) -> Result<(Sha256Hex, u64), String> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive))
        .map_err(|err| format!("retained Orbit Agent ZIP is invalid: {err}"))?;
    if zip.is_empty() || zip.len() > MAX_ARCHIVE_ENTRIES {
        return Err(format!(
            "retained Orbit Agent ZIP entry count {} must be within 1..={MAX_ARCHIVE_ENTRIES}",
            zip.len()
        ));
    }

    let expected_exe = format!(
        "{}/{}",
        ApprovedBundle::OrbitAgent.bundle_name(),
        ApprovedBundle::OrbitAgent.main_executable_path()
    );
    let mut seen_folded = HashSet::with_capacity(zip.len());
    let mut found: Option<(Sha256Hex, u64)> = None;

    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .map_err(|err| format!("read retained Orbit Agent ZIP entry {index}: {err}"))?;
        let name = entry
            .name()
            .map_err(|err| format!("invalid retained Orbit Agent ZIP entry name {index}: {err}"))?
            .into_owned();
        let folded = name.trim_end_matches('/').to_ascii_lowercase();
        if !seen_folded.insert(folded) {
            return Err(format!(
                "retained Orbit Agent ZIP contains duplicate or case-colliding entry {name:?}"
            ));
        }
        if name != expected_exe {
            continue;
        }
        if entry.is_dir() || entry.is_symlink() {
            return Err(format!(
                "retained Orbit Agent executable {expected_exe:?} must be a regular file"
            ));
        }
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170_000;
            if kind != 0 && kind != 0o100_000 {
                return Err(format!(
                    "retained Orbit Agent executable {expected_exe:?} has non-regular mode {mode:#o}"
                ));
            }
        }
        let declared = entry.size();
        if declared == 0 || declared > MAX_BINARY_EXTRACTED_BYTES {
            return Err(format!(
                "retained Orbit Agent executable size {declared} must be within 1..={MAX_BINARY_EXTRACTED_BYTES}"
            ));
        }
        let mut hasher = Sha256::new();
        let mut limited = (&mut entry).take(MAX_BINARY_EXTRACTED_BYTES.saturating_add(1));
        let mut total = 0u64;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = limited
                .read(&mut buf)
                .map_err(|err| format!("read retained Orbit Agent executable: {err}"))?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > MAX_BINARY_EXTRACTED_BYTES {
                return Err(format!(
                    "retained Orbit Agent executable exceeds {MAX_BINARY_EXTRACTED_BYTES} bytes"
                ));
            }
            hasher.update(&buf[..n]);
        }
        if total == 0 || total != declared {
            return Err(format!(
                "retained Orbit Agent executable length {total} disagreed with ZIP header {declared}"
            ));
        }
        let digest_hex = HEXLOWER.encode(&hasher.finalize());
        let sha = Sha256Hex::parse(&digest_hex)
            .ok_or_else(|| "computed Orbit Agent executable SHA-256 invalid".to_owned())?;
        found = Some((sha, total));
    }

    found.ok_or_else(|| format!("retained Orbit Agent ZIP is missing {expected_exe:?}"))
}

async fn verify_operation_idempotency(
    operation_id: Uuid,
    caller_scope: &str,
    expected_fingerprint: &str,
) -> Result<idb::Record, SignError> {
    let bad = |message: String| SignError::TransferFailed {
        code: error_code::BAD_RECEIPT,
        message,
    };
    let records = idb::find_by_operation(operation_id)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?;
    if records.is_empty() {
        return Err(bad(format!(
            "settled macOS signing operation {operation_id} has no durable idempotency record"
        )));
    }
    if records.len() > 1 {
        return Err(SignError::IdempotencyConflict(format!(
            "settled macOS signing operation {operation_id} has multiple idempotency records"
        )));
    }
    let rec = records
        .into_iter()
        .next()
        .expect("single idempotency record verified above");
    if rec.scope != action::MACOS_APP_SIGN {
        return Err(bad(format!(
            "idempotency record scope {:?} does not match {}",
            rec.scope,
            action::MACOS_APP_SIGN
        )));
    }
    if !constant_time_eq(rec.caller.as_bytes(), caller_scope.as_bytes()) {
        return Err(bad(
            "settled macOS signing operation belongs to a different caller scope".into(),
        ));
    }
    if validate_idempotency_key(&rec.key).is_err() {
        return Err(bad(
            "settled macOS signing idempotency key is invalid".into()
        ));
    }
    if !constant_time_eq(rec.fingerprint.as_bytes(), expected_fingerprint.as_bytes()) {
        return Err(bad(
            "settled macOS signing idempotency fingerprint does not match stored Operation input"
                .into(),
        ));
    }
    Ok(rec)
}

/// Refuses a failed or cancelled sibling Operation when it carries recoverable retention state or
/// authoritative retained/receipt metadata; ignores non-authoritative failures/cancellations when a
/// unique fully verified `Status::Succeeded` retained record exists.
fn ensure_no_authoritative_sibling_conflict(other: &Operation) -> Result<(), SignError> {
    if !matches!(other.status, Status::Failed | Status::Cancelled) {
        return Err(SignError::IdempotencyConflict(format!(
            "conflicting Darwin Agent signing operation {} has status {:?}",
            other.id, other.status
        )));
    }
    if is_recoverable_interrupted_retained(other) {
        return Err(SignError::IdempotencyConflict(format!(
            "ambiguous recoverable interrupted retained Darwin Agent signing operation {} exists alongside a succeeded operation",
            other.id
        )));
    }
    if other
        .result
        .as_ref()
        .and_then(Value::as_object)
        .is_some_and(|res| {
            res.contains_key("retained")
                || res.contains_key("retained_pending")
                || res.contains_key("retained_artifact")
                || res.contains_key("receipt")
        })
    {
        return Err(SignError::IdempotencyConflict(format!(
            "ambiguous Darwin Agent signing operation {} ({:?}) carries retained or receipt metadata alongside a succeeded operation",
            other.id, other.status
        )));
    }
    Ok(())
}

async fn sign_artifact_inner<R>(
    state: &AppState,
    caller: &Caller,
    request: SignArtifactRequest,
    input: R,
    storage_root: Option<&Path>,
    node_selector: Option<(&str, &crate::release_pipelines::NodeSelector)>,
    timeouts: SigningTimeouts,
) -> Result<
    (
        SignedArtifact,
        Option<(RetainedOutcome, RetainedArtifactPaths)>,
    ),
    SignError,
>
where
    R: AsyncRead + Unpin,
{
    authorize_caller(state, caller).await?;
    validate_artifact_request(&request)?;
    if let Some(root) = storage_root {
        retention::validate_storage_root_path(root)?;
    }

    let key_claim =
        try_acquire_idempotency_key(state, &caller.idempotency_scope, &request.idempotency_key)
            .await?;

    // Check idempotency before touching object storage, retained storage creation, or node locks.
    if let Some(existing) = idb::find(
        &caller.idempotency_scope,
        action::MACOS_APP_SIGN,
        &request.idempotency_key,
    )
    .await
    .map_err(|err| SignError::Internal(err.to_string()))?
    {
        return handle_existing_key(
            state,
            caller,
            &request,
            existing,
            input,
            storage_root,
            timeouts.transfer,
        )
        .await;
    }

    let target = match node_selector {
        Some((target_id, selector)) => resolve_signing_node_for(state, target_id, selector).await?,
        None => resolve_signing_node(state).await?,
    };
    let signing_node = target.node;
    let signing_team_id = target.team_id;
    let format = request.artifact.archive_format();
    ensure_signing_node_ready(state, &signing_node).await?;
    let carrier = crate::bulk::hub_carrier(state, &signing_node)
        .await
        .map_err(|err| match err.code() {
            crate::bulk::PIN_MISMATCH => SignError::NodeUnavailable {
                code: crate::bulk::PIN_MISMATCH,
                message: err.to_string(),
            },
            crate::bulk::NO_ENDPOINT => SignError::NodeUnavailable {
                code: crate::bulk::NO_ENDPOINT,
                message: err.to_string(),
            },
            _ => SignError::Internal(err.to_string()),
        })?;

    // Validate/prepare the caller-supplied Hub private storage root before claiming the signing
    // node or staging bytes for it so unsafe or unwritable roots fail fast without side effects.
    if let Some(root) = storage_root {
        let root_owned = root.to_path_buf();
        match tokio::time::timeout(
            timeouts.transfer,
            tokio::task::spawn_blocking(move || retention::prepare_storage_root(&root_owned)),
        )
        .await
        {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(err))) => return Err(err),
            Ok(Err(err)) => {
                return Err(SignError::Internal(format!(
                    "prepare retained storage task failed: {err}"
                )));
            }
            Err(_) => {
                return Err(SignError::TimedOut(format!(
                    "timed out preparing retained signing storage after {}s",
                    timeouts.transfer.as_secs()
                )));
            }
        }
    }

    let signing_claim = state
        .locks
        .try_claim([Key::new(ResourceKind::MacosSigning, &signing_node)])
        .map_err(|_| {
            SignError::Busy(format!(
                "signing node {signing_node} already has an active macOS release signing operation"
            ))
        })?;

    let input_object = fresh_object_key("sign-in")?;
    let output_object = fresh_object_key("sign-out")?;
    let mut staging_guard = StagingCleanupGuard {
        state: state.clone(),
        node: signing_node.clone(),
        carrier,
        object: Some(input_object.clone()),
        timeout: timeouts.cleanup,
    };

    let input_limit = request
        .artifact
        .expected_input_bytes()
        .unwrap_or_else(|| format.max_input_bytes());
    let written = match tokio::time::timeout(timeouts.transfer, async {
        let mut checked_input = sniff_archive_reader(input, format).await?;
        objects::stage_for_node(
            state,
            carrier,
            &signing_node,
            input_object.as_str(),
            Kind::MacosSigning,
            &mut checked_input,
            input_limit,
        )
        .await
        .map_err(|err| {
            if err.contains("must hold 1 to") {
                SignError::ArchiveInvalid(err)
            } else {
                SignError::TransferFailed {
                    code: error_code::INPUT_UNAVAILABLE,
                    message: err,
                }
            }
        })
    })
    .await
    {
        Ok(Ok(written)) => written,
        Ok(Err(err)) => {
            delete_object_bounded(
                state,
                carrier,
                Place::In(&signing_node),
                input_object.as_str(),
                timeouts.cleanup,
            )
            .await;
            staging_guard.disarm();
            return Err(err);
        }
        Err(_) => {
            delete_object_bounded(
                state,
                carrier,
                Place::In(&signing_node),
                input_object.as_str(),
                timeouts.cleanup,
            )
            .await;
            staging_guard.disarm();
            return Err(SignError::TimedOut(format!(
                "timed out staging unsigned archive after {}s",
                timeouts.transfer.as_secs()
            )));
        }
    };

    if let Some(expected_bytes) = request.artifact.expected_input_bytes()
        && written.bytes != expected_bytes
    {
        delete_object_bounded(
            state,
            carrier,
            Place::In(&signing_node),
            input_object.as_str(),
            timeouts.cleanup,
        )
        .await;
        staging_guard.disarm();
        return Err(SignError::ArchiveInvalid(format!(
            "unsigned archive byte length {} does not match pinned expected size {expected_bytes}",
            written.bytes
        )));
    }

    let input_sha256 = Sha256Hex::parse(&written.sha256)
        .ok_or_else(|| SignError::Internal("computed input SHA-256 was not valid hex".into()))?;
    let expected = request.artifact.expected_input_sha256();
    if !constant_time_eq(
        input_sha256.as_str().as_bytes(),
        expected.as_str().as_bytes(),
    ) {
        delete_object_bounded(
            state,
            carrier,
            Place::In(&signing_node),
            input_object.as_str(),
            timeouts.cleanup,
        )
        .await;
        staging_guard.disarm();
        return Err(SignError::InputDigestMismatch {
            expected: expected.clone(),
            actual: input_sha256,
        });
    }

    match tokio::time::timeout(
        timeouts.transfer,
        objects::expect_from_node(
            state,
            carrier,
            &signing_node,
            output_object.as_str(),
            Kind::MacosSigning,
            format.max_output_bytes(),
            true,
        ),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            delete_object_bounded(
                state,
                carrier,
                Place::In(&signing_node),
                input_object.as_str(),
                timeouts.cleanup,
            )
            .await;
            staging_guard.disarm();
            return Err(SignError::TransferFailed {
                code: error_code::OUTPUT_UNAVAILABLE,
                message: err,
            });
        }
        Err(_) => {
            delete_object_bounded(
                state,
                carrier,
                Place::In(&signing_node),
                input_object.as_str(),
                timeouts.cleanup,
            )
            .await;
            staging_guard.disarm();
            return Err(SignError::TimedOut(format!(
                "timed out preparing the signed output's place after {}s",
                timeouts.transfer.as_secs()
            )));
        }
    }

    let order = build_sign_order(
        &request.artifact,
        InputArchive {
            object: input_object.clone(),
            sha256: input_sha256.clone(),
            bytes: written.bytes,
            carrier,
        },
        output_object.clone(),
    );
    if let Err(err) = validate_sign_order(&request.artifact, &order) {
        delete_object_bounded(
            state,
            carrier,
            Place::In(&signing_node),
            input_object.as_str(),
            timeouts.cleanup,
        )
        .await;
        staging_guard.disarm();
        return Err(SignError::PolicyViolation(err));
    }

    let retention_mode = if storage_root.is_some() {
        RetentionMode::Retained
    } else {
        RetentionMode::Ephemeral
    };
    let fingerprint = artifact_fingerprint(&request.artifact, input_sha256.as_str(), written.bytes);
    let op_input = build_operation_input(
        &request.artifact,
        &signing_team_id,
        &input_object,
        &input_sha256,
        written.bytes,
        &output_object,
        retention_mode,
    );

    let op = match record_keyed_operation(
        caller,
        &signing_node,
        &request.idempotency_key,
        fingerprint.clone(),
        op_input,
    )
    .await
    {
        Ok(op) => op,
        Err(err) => {
            delete_object_bounded(
                state,
                carrier,
                Place::In(&signing_node),
                input_object.as_str(),
                timeouts.cleanup,
            )
            .await;
            staging_guard.disarm();
            return Err(err);
        }
    };

    // Ownership of cleanup and both claims transfers atomically to the spawned Operation task.
    // Dropping this caller future (for example on client disconnect) detaches the spawned task
    // without releasing the signing node or the idempotency key until the operation, retention
    // (when enabled), and cleanup settle.
    staging_guard.disarm();
    let (artifact_tx, artifact_rx) = oneshot::channel();
    let op_id = op.id;
    let job_order = order.clone();
    let job_request = request.clone();
    let job_caller_scope = caller.idempotency_scope.clone();
    let job_fingerprint = fingerprint;
    let job_retention_root = storage_root.map(Path::to_path_buf);
    let job_signing_node = signing_node;
    let job_signing_team_id = signing_team_id;
    let claims = (signing_claim, key_claim);

    let settled = operations::run_held_and_wait(state, op, claims, move |s| async move {
        let outcome = match tokio::time::timeout(
            timeouts.operation,
            execute_signing_job(
                &s,
                op_id,
                &job_signing_node,
                &job_signing_team_id,
                &job_caller_scope,
                &job_fingerprint,
                &job_request,
                &job_order,
                job_retention_root,
                timeouts.transfer,
                artifact_tx,
            ),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(JobError::coded(
                "operation.timed_out",
                format!(
                    "macOS release signing exceeded the {}s operation budget",
                    timeouts.operation.as_secs()
                ),
            )),
        };
        // Always clean up both transfer objects on success, failure, timeout, or caller disconnect.
        delete_object_bounded(
            &s,
            carrier,
            Place::In(&job_signing_node),
            order_input(&job_order).object.as_str(),
            timeouts.cleanup,
        )
        .await;
        delete_object_bounded(
            &s,
            carrier,
            Place::Out(&job_signing_node),
            order_output_object(&job_order).as_str(),
            timeouts.cleanup,
        )
        .await;
        outcome
    })
    .await;

    let operation =
        settled.map_err(|err| SignError::Internal(format!("signing task failed: {err}")))?;
    if operation.status != Status::Succeeded {
        return Err(operation_failed(operation));
    }

    let (receipt, archive, retained_paths) = artifact_rx.await.map_err(|_| {
        SignError::Internal("signing operation succeeded without a verified archive".into())
    })?;

    Ok((
        SignedArtifact {
            operation,
            receipt,
            archive,
        },
        retained_paths.map(|paths| (RetainedOutcome::Signed, paths)),
    ))
}

/// Whether `value` of a stored Operation names `target`.
fn stored_as<T: serde::de::DeserializeOwned + PartialEq>(value: Option<&Value>, target: T) -> bool {
    value.is_some_and(|value| T::deserialize(value).is_ok_and(|stored| stored == target))
}

fn build_sign_order(
    artifact: &ApprovedArtifact,
    input: InputArchive,
    output_object: ObjectKey,
) -> SignOrder {
    match artifact {
        ApprovedArtifact::App(release) => {
            let policy = release.policy();
            SignOrder::App(AppSignOrder {
                bundle: policy.bundle.into(),
                helpers: release.helpers().iter().copied().map(Into::into).collect(),
                expected_bundle_id: release.bundle_id().to_owned(),
                release_version: release.release_version().to_owned(),
                source_commit: release.source_commit().to_owned(),
                signed_cef_runtime: release.signed_cef_runtime().cloned(),
                input,
                output_object,
            })
        }
        ApprovedArtifact::Binary(release) => {
            let policy = release.policy();
            SignOrder::Binary(BinarySignOrder {
                binary: policy.binary.into(),
                expected_identifier: release.identifier.to_owned(),
                source_commit: release.source_commit().to_owned(),
                input,
                output_object,
            })
        }
        ApprovedArtifact::Chromium(release) => {
            let policy = release.policy();
            SignOrder::Chromium(ChromiumSignOrder {
                chromium: policy.chromium,
                cef_version: policy.cef_version().to_owned(),
                platform: policy.platform().to_owned(),
                expected_identifier: policy.identifier().to_owned(),
                source_commit: release.source_commit().to_owned(),
                input,
                output_object,
            })
        }
        ApprovedArtifact::GenericApp(release) => SignOrder::App(AppSignOrder {
            bundle: SignBundleTarget::from(release.target_id().clone()),
            helpers: release.helpers().to_vec(),
            expected_bundle_id: release.bundle_id().to_owned(),
            release_version: release.release_version().to_owned(),
            source_commit: release.source_commit().to_owned(),
            signed_cef_runtime: None,
            input,
            output_object,
        }),
        ApprovedArtifact::GenericBinary(release) => SignOrder::Binary(BinarySignOrder {
            binary: SignBinaryTarget::from(release.target_id().clone()),
            expected_identifier: release.identifier().to_owned(),
            source_commit: release.source_commit().to_owned(),
            input,
            output_object,
        }),
    }
}

fn validate_sign_order(artifact: &ApprovedArtifact, order: &SignOrder) -> Result<(), String> {
    match (artifact, order) {
        (ApprovedArtifact::Chromium(release), SignOrder::Chromium(chromium_order)) => {
            chromium_order.validate_with_upstream(
                release.expected_input_sha256().as_str(),
                release.expected_input_bytes(),
            )
        }
        (ApprovedArtifact::App(release), SignOrder::App(app_order)) => {
            app_order.validate()?;
            if app_order.bundle != release.policy().bundle
                || app_order.expected_bundle_id != release.bundle_id()
                || app_order.helpers != release.helpers()
            {
                return Err(
                    "signing order identity or layout does not match approved release".into(),
                );
            }
            if app_order.signed_cef_runtime.as_ref() != release.signed_cef_runtime() {
                return Err(
                    "signing order signed_cef_runtime does not match approved release".into(),
                );
            }
            Ok(())
        }
        (ApprovedArtifact::Binary(release), SignOrder::Binary(binary_order)) => {
            if binary_order.expected_identifier != release.identifier {
                return Err("signing order identifier does not match approved release".into());
            }
            order.validate()
        }
        (ApprovedArtifact::GenericApp(release), SignOrder::App(app_order)) => {
            app_order.validate()?;
            if app_order.bundle != SignBundleTarget::from(release.target_id().clone())
                || app_order.expected_bundle_id != release.bundle_id()
                || app_order.helpers != release.helpers()
                || app_order.signed_cef_runtime.is_some()
            {
                return Err(
                    "signing order identity or layout does not match generic app release".into(),
                );
            }
            Ok(())
        }
        (ApprovedArtifact::GenericBinary(release), SignOrder::Binary(binary_order)) => {
            if binary_order.binary != SignBinaryTarget::from(release.target_id().clone())
                || binary_order.expected_identifier != release.identifier()
            {
                return Err(
                    "signing order identifier does not match generic binary release".into(),
                );
            }
            order.validate()
        }
        _ => Err("signing order variant does not match approved artifact".into()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetentionMode {
    Ephemeral,
    Retained,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetentionSummaryState<'a> {
    Ephemeral,
    Pending(&'a str),
    Retained(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpectedResultState {
    Retained,
    PendingRecovery,
}

fn build_operation_input(
    artifact: &ApprovedArtifact,
    team_id: &str,
    input_object: &ObjectKey,
    input_sha256: &Sha256Hex,
    input_bytes: u64,
    output_object: &ObjectKey,
    retention_mode: RetentionMode,
) -> Value {
    let mut input = match artifact {
        ApprovedArtifact::App(release) => {
            let policy = release.policy();
            let mut val = json!({
                "policy": policy.id,
                "bundle": policy.bundle,
                "bundle_id": release.bundle_id(),
                "team_id": team_id,
                "helpers": release.helpers(),
                "repository": release.repository(),
                "release_version": release.release_version(),
                "source_commit": release.source_commit(),
                "input": {
                    "object": input_object.as_str(),
                    "sha256": input_sha256.as_str(),
                    "bytes": input_bytes,
                },
                "output_object": output_object.as_str(),
            });
            if let (Some(cef), Some(map)) = (release.signed_cef_runtime(), val.as_object_mut()) {
                map.insert(
                    "signed_cef_runtime".into(),
                    serde_json::to_value(cef).expect("signed CEF binding serializes"),
                );
            }
            val
        }
        ApprovedArtifact::Binary(release) => {
            let policy = release.policy();
            json!({
                "policy": policy.id,
                "binary": policy.binary,
                "binary_name": policy.binary_name(),
                "identifier": release.identifier,
                "team_id": team_id,
                "repository": release.repository(),
                "source_commit": release.source_commit(),
                "input": {
                    "object": input_object.as_str(),
                    "sha256": input_sha256.as_str(),
                    "bytes": input_bytes,
                },
                "output_object": output_object.as_str(),
            })
        }
        ApprovedArtifact::Chromium(release) => {
            let policy = release.policy();
            json!({
                "policy": policy.id,
                "chromium": policy.chromium,
                "cef_version": policy.cef_version(),
                "platform": policy.platform(),
                "package_root_name": policy.package_root_name(),
                "framework_name": policy.framework_name(),
                "identifier": policy.identifier(),
                "team_id": team_id,
                "repository": release.repository(),
                "source_commit": release.source_commit(),
                "input": {
                    "object": input_object.as_str(),
                    "sha256": input_sha256.as_str(),
                    "bytes": input_bytes,
                },
                "output_object": output_object.as_str(),
            })
        }
        ApprovedArtifact::GenericApp(release) => {
            json!({
                "policy": release.target_id().as_str(),
                "bundle": release.target_id().as_str(),
                "bundle_id": release.bundle_id(),
                "team_id": team_id,
                "helpers": release.helpers(),
                "repository": release.repository(),
                "release_version": release.release_version(),
                "source_commit": release.source_commit(),
                "input": {
                    "object": input_object.as_str(),
                    "sha256": input_sha256.as_str(),
                    "bytes": input_bytes,
                },
                "output_object": output_object.as_str(),
            })
        }
        ApprovedArtifact::GenericBinary(release) => {
            json!({
                "policy": release.target_id().as_str(),
                "binary": release.target_id().as_str(),
                "binary_name": release.binary_name(),
                "identifier": release.identifier(),
                "team_id": team_id,
                "repository": release.repository(),
                "source_commit": release.source_commit(),
                "input": {
                    "object": input_object.as_str(),
                    "sha256": input_sha256.as_str(),
                    "bytes": input_bytes,
                },
                "output_object": output_object.as_str(),
            })
        }
    };
    if retention_mode == RetentionMode::Retained
        && let Some(map) = input.as_object_mut()
    {
        map.insert("retained".into(), Value::Bool(true));
    }
    input
}

fn build_operation_summary(
    artifact: &ApprovedArtifact,
    source_commit: &str,
    input_sha256: &str,
    input_bytes: u64,
    receipt: &SignReceipt,
    state: RetentionSummaryState<'_>,
) -> Value {
    let mut summary = match artifact {
        ApprovedArtifact::App(release) => {
            let mut val = json!({
                "policy": release.policy().id,
                "repository": release.repository(),
                "release_version": release.release_version(),
                "source_commit": source_commit,
                "input_sha256": input_sha256,
                "input_bytes": input_bytes,
                "receipt": receipt,
            });
            if let (Some(cef), Some(map)) = (release.signed_cef_runtime(), val.as_object_mut()) {
                map.insert(
                    "signed_cef_runtime".into(),
                    serde_json::to_value(cef).expect("signed CEF binding serializes"),
                );
            }
            val
        }
        ApprovedArtifact::Binary(release) => {
            let policy = release.policy();
            json!({
                "policy": policy.id,
                "binary": policy.binary,
                "binary_name": policy.binary_name(),
                "identifier": release.identifier,
                "repository": release.repository(),
                "source_commit": source_commit,
                "input_sha256": input_sha256,
                "input_bytes": input_bytes,
                "receipt": receipt,
            })
        }
        ApprovedArtifact::Chromium(release) => {
            let policy = release.policy();
            json!({
                "policy": policy.id,
                "chromium": policy.chromium,
                "cef_version": policy.cef_version(),
                "platform": policy.platform(),
                "package_root_name": policy.package_root_name(),
                "framework_name": policy.framework_name(),
                "identifier": policy.identifier(),
                "repository": release.repository(),
                "source_commit": source_commit,
                "input_sha256": input_sha256,
                "input_bytes": input_bytes,
                "receipt": receipt,
            })
        }
        ApprovedArtifact::GenericApp(release) => {
            json!({
                "policy": release.target_id().as_str(),
                "bundle": release.target_id().as_str(),
                "bundle_id": release.bundle_id(),
                "repository": release.repository(),
                "release_version": release.release_version(),
                "source_commit": source_commit,
                "input_sha256": input_sha256,
                "input_bytes": input_bytes,
                "receipt": receipt,
            })
        }
        ApprovedArtifact::GenericBinary(release) => {
            json!({
                "policy": release.target_id().as_str(),
                "binary": release.target_id().as_str(),
                "binary_name": release.binary_name(),
                "identifier": release.identifier(),
                "repository": release.repository(),
                "source_commit": source_commit,
                "input_sha256": input_sha256,
                "input_bytes": input_bytes,
                "receipt": receipt,
            })
        }
    };
    if let Some(map) = summary.as_object_mut() {
        match state {
            RetentionSummaryState::Ephemeral => {}
            RetentionSummaryState::Pending(filename) => {
                map.insert("retained_pending".into(), Value::Bool(true));
                map.insert(
                    "retained_artifact".into(),
                    Value::String(filename.to_owned()),
                );
            }
            RetentionSummaryState::Retained(filename) => {
                map.insert("retained".into(), Value::Bool(true));
                map.insert(
                    "retained_artifact".into(),
                    Value::String(filename.to_owned()),
                );
            }
        }
    }
    summary
}

const fn order_input(order: &SignOrder) -> &InputArchive {
    match order {
        SignOrder::App(order) => &order.input,
        SignOrder::Binary(order) => &order.input,
        SignOrder::Chromium(order) => &order.input,
    }
}

const fn order_output_object(order: &SignOrder) -> &ObjectKey {
    match order {
        SignOrder::App(order) => &order.output_object,
        SignOrder::Binary(order) => &order.output_object,
        SignOrder::Chromium(order) => &order.output_object,
    }
}

const fn receipt_output_object(receipt: &SignReceipt) -> &ObjectKey {
    match receipt {
        SignReceipt::App(receipt) => &receipt.output.object,
        SignReceipt::Binary(receipt) => &receipt.output.object,
        SignReceipt::Chromium(receipt) => &receipt.output.object,
    }
}

const fn receipt_sha256(receipt: &SignReceipt) -> &Sha256Hex {
    match receipt {
        SignReceipt::App(receipt) => &receipt.sha256,
        SignReceipt::Binary(receipt) => &receipt.sha256,
        SignReceipt::Chromium(receipt) => &receipt.sha256,
    }
}

const fn receipt_bytes(receipt: &SignReceipt) -> u64 {
    match receipt {
        SignReceipt::App(receipt) => receipt.bytes,
        SignReceipt::Binary(receipt) => receipt.bytes,
        SignReceipt::Chromium(receipt) => receipt.bytes,
    }
}

/// Deletes a staged input object if the request future drops before spawning the Operation task.
struct StagingCleanupGuard {
    state: AppState,
    node: String,
    carrier: Carrier,
    object: Option<ObjectKey>,
    timeout: Duration,
}

impl StagingCleanupGuard {
    fn disarm(&mut self) {
        self.object = None;
    }
}

impl Drop for StagingCleanupGuard {
    fn drop(&mut self) {
        let Some(object) = self.object.take() else {
            return;
        };
        let state = self.state.clone();
        let node = self.node.clone();
        let (carrier, timeout) = (self.carrier, self.timeout);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                delete_object_bounded(&state, carrier, Place::In(&node), object.as_str(), timeout)
                    .await;
            });
        }
    }
}

async fn delete_object_bounded(
    state: &AppState,
    carrier: Carrier,
    place: Place<'_>,
    name: &str,
    timeout: Duration,
) {
    if tokio::time::timeout(timeout, objects::discard(state, carrier, place, name))
        .await
        .is_err()
    {
        tracing::warn!(
            object = name,
            timeout_secs = timeout.as_secs(),
            "timed out deleting macOS signing transfer object; it will expire in a day"
        );
    }
}

async fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), SignError> {
    use tokio::io::AsyncWriteExt as _;

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .map_err(|err| SignError::TransferFailed {
            code: error_code::OUTPUT_FAILED,
            message: format!("create {}: {err}", path.display()),
        })?;
    if let Err(err) = file.write_all(bytes).await {
        let _ = tokio::fs::remove_file(path).await;
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_FAILED,
            message: format!("write {}: {err}", path.display()),
        });
    }
    if let Err(err) = file.sync_all().await {
        let _ = tokio::fs::remove_file(path).await;
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_FAILED,
            message: format!("sync {}: {err}", path.display()),
        });
    }
    Ok(())
}

/// Immediately claims `(caller_scope, key)` without waiting; rejects concurrent same-key requests
/// immediately with `409 operation.in_progress`.
async fn try_acquire_idempotency_key(
    state: &AppState,
    caller_scope: &str,
    key: &str,
) -> Result<Claim, SignError> {
    let lock = Key::new(
        ResourceKind::IdempotencyKey,
        format!("{caller_scope}\0{key}"),
    );
    match state.locks.try_claim([lock]) {
        Ok(claim) => Ok(claim),
        Err(_) => {
            let operation_id = idb::find(caller_scope, action::MACOS_APP_SIGN, key)
                .await
                .ok()
                .flatten()
                .map(|record| record.operation_id);
            Err(SignError::InProgress {
                operation_id,
                message: format!(
                    "a macOS release signing request for Idempotency-Key {key:?} is already in progress"
                ),
            })
        }
    }
}

/// Handles a repeated request whose `(caller, idempotency_key)` is already recorded in SQLite.
///
/// Never re-dispatches to `mini`:
/// - Input mismatches fail with `422 macos_signing.input_mismatch` or `409 operation.idempotency_conflict`.
/// - Queued/running operations fail with `409 operation.in_progress`.
/// - Failed/cancelled operations return their original failure code and HTTP status.
/// - Succeeded ephemeral operations fail with `410 macos_signing.artifact_not_retained`.
/// - Succeeded retained operations (when called via `sign_artifact_retained*`) load and strictly
///   verify the authenticated retained artifact from `storage_root` (failing closed on missing or
///   tampered files).
async fn handle_existing_key<R: AsyncRead + Unpin>(
    state: &AppState,
    caller: &Caller,
    request: &SignArtifactRequest,
    existing: idb::Record,
    mut input: R,
    storage_root: Option<&Path>,
    transfer_timeout: Duration,
) -> Result<
    (
        SignedArtifact,
        Option<(RetainedOutcome, RetainedArtifactPaths)>,
    ),
    SignError,
> {
    let format = request.artifact.archive_format();
    let input_limit = request
        .artifact
        .expected_input_bytes()
        .unwrap_or_else(|| format.max_input_bytes());
    let (bytes, sha256) = match tokio::time::timeout(
        transfer_timeout,
        hash_bounded_archive(&mut input, format, input_limit),
    )
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            return Err(SignError::TimedOut(format!(
                "timed out reading unsigned archive after {}s",
                transfer_timeout.as_secs()
            )));
        }
    };

    if let Some(expected_bytes) = request.artifact.expected_input_bytes()
        && bytes != expected_bytes
    {
        return Err(SignError::ArchiveInvalid(format!(
            "unsigned archive byte length {bytes} does not match pinned expected size {expected_bytes}"
        )));
    }

    let expected = request.artifact.expected_input_sha256();
    if !constant_time_eq(sha256.as_str().as_bytes(), expected.as_str().as_bytes()) {
        return Err(SignError::InputDigestMismatch {
            expected: expected.clone(),
            actual: sha256,
        });
    }

    let fingerprint = artifact_fingerprint(&request.artifact, sha256.as_str(), bytes);
    if !constant_time_eq(existing.fingerprint.as_bytes(), fingerprint.as_bytes()) {
        return Err(SignError::IdempotencyConflict(
            "this Idempotency-Key already belongs to a different macOS release signing input"
                .into(),
        ));
    }

    let operation = db::get_operation(existing.operation_id)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?
        .ok_or_else(|| SignError::Internal("stored idempotency operation is missing".into()))?;

    match operation.status {
        Status::Queued | Status::Running => Err(SignError::InProgress {
            operation_id: Some(operation.id),
            message: format!(
                "macOS release signing operation {} is already in progress",
                operation.id
            ),
        }),
        Status::Failed => {
            if let Some(root) = storage_root
                && is_recoverable_interrupted_retained(&operation)
            {
                return recover_interrupted_retained(
                    state,
                    caller,
                    request,
                    existing,
                    operation,
                    root,
                    sha256,
                    bytes,
                    transfer_timeout,
                )
                .await;
            }
            Err(operation_failed(operation))
        }
        Status::Cancelled => Err(operation_failed(operation)),
        Status::Succeeded => {
            let Some(root) = storage_root else {
                return Err(artifact_not_retained_error(&request.artifact, operation));
            };

            let retained_flag = operation
                .result
                .as_ref()
                .and_then(|res| res.get("retained"))
                .and_then(Value::as_bool);
            if retained_flag != Some(true) {
                return Err(artifact_not_retained_error(&request.artifact, operation));
            }

            let expected_bucket = answered_bucket(state, &operation).await?;
            let (receipt, stored_source_commit) = validate_retained_operation_and_result(
                &request.artifact,
                &operation,
                &expected_bucket,
                sha256.as_str(),
                bytes,
                ExpectedResultState::Retained,
            )?;

            let expected_binding = RetainedBinding {
                schema_version: BINDING_SCHEMA_VERSION,
                operation_id: operation.id,
                caller_scope: caller.idempotency_scope.clone(),
                idempotency_key: request.idempotency_key.clone(),
                fingerprint: existing.fingerprint,
                policy: request.artifact.policy_id().to_owned(),
                target: request.artifact.retained_target(),
                repository: request.artifact.repository().to_owned(),
                release_version: request.artifact.release_version().map(str::to_owned),
                cef_version: request.artifact.cef_version().map(str::to_owned),
                platform: request.artifact.platform().map(str::to_owned),
                signed_cef_runtime: request.artifact.signed_cef_runtime().cloned(),
                source_commit: stored_source_commit,
                input_sha256: sha256,
                input_bytes: bytes,
                artifact_filename: format.retained_filename().to_owned(),
                receipt: receipt.clone(),
            };

            let (archive, paths) =
                load_retained_bounded(root, expected_binding, format, transfer_timeout).await?;

            Ok((
                SignedArtifact {
                    operation,
                    receipt,
                    archive,
                },
                Some((RetainedOutcome::Replayed, paths)),
            ))
        }
    }
}

fn is_recoverable_interrupted_retained(operation: &Operation) -> bool {
    operation.status == Status::Failed
        && operation.kind == action::MACOS_APP_SIGN
        && operation.error_code.as_deref() == Some(operations::interrupt::CODE)
        && operation.error.as_deref() == Some(operations::interrupt::ERROR)
        && operation.input.get("retained").and_then(Value::as_bool) == Some(true)
        && operation
            .result
            .as_ref()
            .and_then(|res| res.get("retained_pending"))
            .and_then(Value::as_bool)
            == Some(true)
        && operation
            .result
            .as_ref()
            .and_then(|res| res.get("retained"))
            .is_none()
}

async fn load_retained_bounded(
    root: &Path,
    expected_binding: RetainedBinding,
    format: ArchiveFormat,
    transfer_timeout: Duration,
) -> Result<(Vec<u8>, RetainedArtifactPaths), SignError> {
    let root_owned = root.to_path_buf();
    let former_scope = match expected_binding.caller_scope.parse() {
        Ok(node) => db::node_ids::former_scope(node)
            .await
            .map_err(|err| SignError::Internal(format!("read the caller's node: {err}")))?,
        Err(_) => None,
    };
    match tokio::time::timeout(
        transfer_timeout,
        tokio::task::spawn_blocking(move || {
            retention::load_and_verify_retained(
                &root_owned,
                &expected_binding,
                format,
                former_scope.as_deref(),
            )
        }),
    )
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => Err(SignError::Internal(format!(
            "retained artifact load task failed: {err}"
        ))),
        Err(_) => Err(SignError::TimedOut(format!(
            "timed out loading retained signed archive after {}s",
            transfer_timeout.as_secs()
        ))),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal recovery helper binds verified request, idempotency record, interrupted operation, and storage root"
)]
async fn recover_interrupted_retained(
    state: &AppState,
    caller: &Caller,
    request: &SignArtifactRequest,
    existing: idb::Record,
    operation: Operation,
    storage_root: &Path,
    sha256: Sha256Hex,
    bytes: u64,
    transfer_timeout: Duration,
) -> Result<
    (
        SignedArtifact,
        Option<(RetainedOutcome, RetainedArtifactPaths)>,
    ),
    SignError,
> {
    let format = request.artifact.archive_format();
    let expected_bucket = answered_bucket(state, &operation).await?;
    let (receipt, stored_source_commit) = validate_retained_operation_and_result(
        &request.artifact,
        &operation,
        &expected_bucket,
        sha256.as_str(),
        bytes,
        ExpectedResultState::PendingRecovery,
    )?;

    let expected_binding = RetainedBinding {
        schema_version: BINDING_SCHEMA_VERSION,
        operation_id: operation.id,
        caller_scope: caller.idempotency_scope.clone(),
        idempotency_key: request.idempotency_key.clone(),
        fingerprint: existing.fingerprint,
        policy: request.artifact.policy_id().to_owned(),
        target: request.artifact.retained_target(),
        repository: request.artifact.repository().to_owned(),
        release_version: request.artifact.release_version().map(str::to_owned),
        cef_version: request.artifact.cef_version().map(str::to_owned),
        platform: request.artifact.platform().map(str::to_owned),
        signed_cef_runtime: request.artifact.signed_cef_runtime().cloned(),
        source_commit: stored_source_commit.clone(),
        input_sha256: sha256.clone(),
        input_bytes: bytes,
        artifact_filename: format.retained_filename().to_owned(),
        receipt: receipt.clone(),
    };

    let (archive, paths) =
        match load_retained_bounded(storage_root, expected_binding, format, transfer_timeout).await
        {
            Ok(loaded) => loaded,
            // If retained files are missing (for example, the Hub crashed after writing the pending
            // SQLite commitment and before `persist_retained` published the directory), preserve the
            // terminal `operation.interrupted` failure without reconciling or re-dispatching.
            Err(SignError::TransferFailed {
                code: error_code::OUTPUT_UNAVAILABLE,
                ..
            }) => return Err(operation_failed(operation)),
            Err(err) => return Err(err),
        };

    let settled_summary = build_operation_summary(
        &request.artifact,
        &stored_source_commit,
        sha256.as_str(),
        bytes,
        &receipt,
        RetentionSummaryState::Retained(format.retained_filename()),
    );
    let reconciled =
        reconcile_interrupted_retained_operation(operation.id, &settled_summary).await?;

    Ok((
        SignedArtifact {
            operation: reconciled,
            receipt,
            archive,
        },
        Some((RetainedOutcome::Replayed, paths)),
    ))
}

async fn reconcile_interrupted_retained_operation(
    operation_id: Uuid,
    settled_result: &Value,
) -> Result<Operation, SignError> {
    let settled_json = settled_result.to_string();
    let now = db::ts(chrono::Utc::now());
    let updated = db::transaction(async |_| {
        let updated = db::sql(concat!(
            "UPDATE operations
             SET status = 'succeeded',
                 result = ?2,
                 error = NULL,
                 error_code = NULL,
                 finished_at = COALESCE(finished_at, ?3),
                 end_recorded = CASE WHEN finished_at IS NULL THEN ",
            db::next_end!(),
            " ELSE end_recorded END
             WHERE id = ?1
               AND kind = ?4
               AND status = 'failed'
               AND error_code = ?5
               AND error = ?6
               AND result IS NOT NULL",
        ))?
        .bind(operation_id.to_string())
        .bind(&settled_json)
        .bind(&now)
        .bind(action::MACOS_APP_SIGN)
        .bind(operations::interrupt::CODE)
        .bind(operations::interrupt::ERROR)
        .update()
        .await?;
        if updated == 1 {
            crate::realtime::updated(crate::realtime::Record::Operation(operation_id)).await?;
        }
        Ok(updated)
    })
    .await
    .map_err(|err| SignError::Internal(err.to_string()))?;

    if updated != 1 {
        return Err(SignError::Internal(format!(
            "failed to reconcile interrupted macOS signing operation {operation_id} (updated={updated})"
        )));
    }
    let reconciled = db::get_operation(operation_id)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?
        .ok_or_else(|| SignError::Internal("reconciled signing operation is missing".into()))?;
    if reconciled.status != Status::Succeeded {
        return Err(SignError::Internal(format!(
            "reconciled signing operation {operation_id} has unexpected status {:?}",
            reconciled.status
        )));
    }
    Ok(reconciled)
}

async fn record_pending_retention_commitment(
    operation_id: Uuid,
    pending_result: &Value,
) -> Result<(), JobError> {
    let payload = pending_result.to_string();
    let updated = db::sql(
        "UPDATE operations
         SET result = ?2
         WHERE id = ?1
           AND kind = ?3
           AND status = 'running'
           AND result IS NULL",
    )
    .map_err(|err| JobError::coded("internal", err))?
    .bind(operation_id.to_string())
    .bind(payload)
    .bind(action::MACOS_APP_SIGN)
    .update()
    .await
    .map_err(|err| JobError::coded("internal", err))?;
    if updated != 1 {
        return Err(JobError::coded(
            "internal",
            format!(
                "could not record pending retention commitment for running operation {operation_id}"
            ),
        ));
    }
    Ok(())
}

fn artifact_not_retained_error(artifact: &ApprovedArtifact, operation: Operation) -> SignError {
    let raw_receipt = operation.result.as_ref().and_then(|res| res.get("receipt"));
    match artifact {
        ApprovedArtifact::App(_) | ApprovedArtifact::GenericApp(_) => {
            let receipt = raw_receipt
                .and_then(|val| serde_json::from_value::<AppSignReceipt>(val.clone()).ok())
                .map(Box::new);
            SignError::ArtifactNotRetained {
                operation: Box::new(operation),
                receipt,
            }
        }
        ApprovedArtifact::Binary(_) | ApprovedArtifact::GenericBinary(_) => {
            let receipt = raw_receipt
                .and_then(|val| serde_json::from_value::<BinarySignReceipt>(val.clone()).ok())
                .map(Box::new);
            SignError::BinaryArtifactNotRetained {
                operation: Box::new(operation),
                receipt,
            }
        }
        ApprovedArtifact::Chromium(_) => {
            let receipt = raw_receipt
                .and_then(|val| serde_json::from_value::<ChromiumSignReceipt>(val.clone()).ok())
                .map(Box::new);
            SignError::ChromiumArtifactNotRetained {
                operation: Box::new(operation),
                receipt,
            }
        }
    }
}

fn validate_operation_input(
    artifact: &ApprovedArtifact,
    operation: &Operation,
    input_sha256: &str,
    input_bytes: u64,
) -> Result<(ObjectKey, String, String), SignError> {
    let bad = |msg: String| SignError::TransferFailed {
        code: error_code::BAD_RECEIPT,
        message: msg,
    };

    if operation.kind != action::MACOS_APP_SIGN || operation.node.trim().is_empty() {
        return Err(bad(
            "stored Operation kind or node does not match approved signing target".into(),
        ));
    }
    let Some(inp) = operation.input.as_object() else {
        return Err(bad("stored Operation input is not a JSON object".into()));
    };
    if inp.get("retained").and_then(Value::as_bool) != Some(true) {
        return Err(bad(
            "stored Operation input was not admitted as a retained signing run".into(),
        ));
    }
    if inp.get("policy").and_then(Value::as_str) != Some(artifact.policy_id()) {
        return Err(bad(
            "stored Operation input policy does not match request".into()
        ));
    }
    let Some(stored_team_id) = inp.get("team_id").and_then(Value::as_str) else {
        return Err(bad("stored Operation input team_id is missing".into()));
    };
    if !is_valid_apple_team_id(stored_team_id) {
        return Err(bad(
            "stored Operation input team_id is not a valid 10-character Apple Team ID".into(),
        ));
    }
    if let Ok(Some(env_team_id)) = configured_apple_team_id()
        && stored_team_id != env_team_id
    {
        return Err(bad(
            "stored Operation input team_id does not match configured ORBIT_APPLE_TEAM_ID".into(),
        ));
    }
    if inp.get("repository").and_then(Value::as_str) != Some(artifact.repository()) {
        return Err(bad(
            "stored Operation input repository does not match request".into(),
        ));
    }
    let Some(stored_source_commit) = inp.get("source_commit").and_then(Value::as_str) else {
        return Err(bad("stored Operation input source_commit is missing".into()));
    };
    match artifact {
        ApprovedArtifact::Chromium(_) => {
            // Standalone Chromium signing is keyed by CEF version + platform independent of
            // Conn/Orbit commits; require a valid stored audit commit and bind result/disk to it.
            if !is_valid_source_commit(stored_source_commit) {
                return Err(bad(
                    "stored Operation input source_commit is not a valid commit SHA".into(),
                ));
            }
        }
        ApprovedArtifact::App(_)
        | ApprovedArtifact::Binary(_)
        | ApprovedArtifact::GenericApp(_)
        | ApprovedArtifact::GenericBinary(_) => {
            if stored_source_commit != artifact.source_commit() {
                return Err(bad(
                    "stored Operation input source_commit does not match request".into(),
                ));
            }
        }
    }
    let Some(input_obj) = inp.get("input").and_then(Value::as_object) else {
        return Err(bad("stored Operation input.input is missing".into()));
    };
    if input_obj
        .get("object")
        .and_then(Value::as_str)
        .and_then(ObjectKey::parse)
        .is_none()
    {
        return Err(bad(
            "stored Operation input.input.object is missing or invalid".into(),
        ));
    }
    let Some(stored_sha) = input_obj.get("sha256").and_then(Value::as_str) else {
        return Err(bad("stored Operation input.input.sha256 is missing".into()));
    };
    if !constant_time_eq(stored_sha.as_bytes(), input_sha256.as_bytes()) {
        return Err(bad(
            "stored Operation input SHA-256 does not match request".into()
        ));
    }
    if input_obj.get("bytes").and_then(Value::as_u64) != Some(input_bytes) {
        return Err(bad(
            "stored Operation input byte length does not match request".into(),
        ));
    }

    match artifact {
        ApprovedArtifact::App(release) => {
            let policy = release.policy();
            let stored_helpers: Vec<ApprovedHelper> = inp
                .get("helpers")
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .ok_or_else(|| {
                    bad("stored Operation input helpers field is missing or invalid".into())
                })?;
            if !stored_as(inp.get("bundle"), policy.bundle)
                || inp.get("bundle_id").and_then(Value::as_str) != Some(release.bundle_id())
                || stored_helpers != release.helpers()
                || inp.get("release_version").and_then(Value::as_str)
                    != Some(release.release_version())
            {
                return Err(bad(
                    "stored Operation input app metadata does not match request".into(),
                ));
            }
            validate_signed_cef_json_field(
                inp,
                release.signed_cef_runtime(),
                "stored Operation input",
            )
            .map_err(bad)?;
        }
        ApprovedArtifact::Binary(release) => {
            let policy = release.policy();
            if !stored_as(inp.get("binary"), policy.binary)
                || inp.get("binary_name").and_then(Value::as_str) != Some(policy.binary_name())
                || inp.get("identifier").and_then(Value::as_str) != Some(release.identifier)
            {
                return Err(bad(
                    "stored Operation input binary metadata does not match request".into(),
                ));
            }
        }
        ApprovedArtifact::Chromium(release) => {
            let policy = release.policy();
            let expected_chromium = serde_json::to_value(policy.chromium).ok();
            if inp.get("chromium") != expected_chromium.as_ref()
                || inp.get("cef_version").and_then(Value::as_str) != Some(policy.cef_version())
                || inp.get("platform").and_then(Value::as_str) != Some(policy.platform())
                || inp.get("package_root_name").and_then(Value::as_str)
                    != Some(policy.package_root_name())
                || inp.get("framework_name").and_then(Value::as_str)
                    != Some(policy.framework_name())
                || inp.get("identifier").and_then(Value::as_str) != Some(policy.identifier())
            {
                return Err(bad(
                    "stored Operation input chromium metadata does not match request".into(),
                ));
            }
        }
        ApprovedArtifact::GenericApp(release) => {
            let stored_helpers: Vec<SignHelperTarget> = inp
                .get("helpers")
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .ok_or_else(|| {
                    bad("stored Operation input helpers field is missing or invalid".into())
                })?;
            if inp.get("bundle").and_then(Value::as_str) != Some(release.target_id().as_str())
                || inp.get("bundle_id").and_then(Value::as_str) != Some(release.bundle_id())
                || stored_helpers != release.helpers()
                || inp.get("release_version").and_then(Value::as_str)
                    != Some(release.release_version())
            {
                return Err(bad(
                    "stored Operation input generic app metadata does not match request".into(),
                ));
            }
        }
        ApprovedArtifact::GenericBinary(release) => {
            if inp.get("binary").and_then(Value::as_str) != Some(release.target_id().as_str())
                || inp.get("binary_name").and_then(Value::as_str) != Some(release.binary_name())
                || inp.get("identifier").and_then(Value::as_str) != Some(release.identifier())
            {
                return Err(bad(
                    "stored Operation input generic binary metadata does not match request".into(),
                ));
            }
        }
    };

    let output_object = inp
        .get("output_object")
        .and_then(Value::as_str)
        .and_then(ObjectKey::parse)
        .ok_or_else(|| bad("stored Operation input missing valid output_object".into()))?;
    Ok((
        output_object,
        stored_source_commit.to_owned(),
        stored_team_id.to_owned(),
    ))
}

/// The bucket that the stored receipt of `operation` must name: the one of its node's identity, or of the name by which the
/// node's agent knew itself when it answered.
async fn answered_bucket(state: &AppState, operation: &Operation) -> Result<String, SignError> {
    let named = object::out_bucket(&state.subject_prefix, &operation.node);
    let receipt = operation.result.as_ref().map(|result| &result["receipt"]);
    if receipt.is_some_and(|receipt| receipt["output"]["bucket"] == named.as_str()) {
        return Ok(named);
    }
    let id = db::node_ids::require(&operation.node)
        .await
        .map_err(|error| SignError::Internal(error.to_string()))?;
    Ok(object::out_bucket(&state.subject_prefix, &id.to_string()))
}

fn validate_retained_operation_and_result(
    artifact: &ApprovedArtifact,
    operation: &Operation,
    expected_out_bucket: &str,
    input_sha256: &str,
    input_bytes: u64,
    expected_state: ExpectedResultState,
) -> Result<(SignReceipt, String), SignError> {
    let bad = |msg: String| SignError::TransferFailed {
        code: error_code::BAD_RECEIPT,
        message: msg,
    };

    let (expected_output_object, stored_source_commit, stored_team_id) =
        validate_operation_input(artifact, operation, input_sha256, input_bytes)?;

    let Some(res) = operation.result.as_ref().and_then(Value::as_object) else {
        return Err(bad(
            "settled Operation result is missing or not an object".into()
        ));
    };
    match expected_state {
        ExpectedResultState::Retained => {
            if res.get("retained").and_then(Value::as_bool) != Some(true)
                || res.get("retained_pending").is_some()
            {
                return Err(bad(
                    "settled Operation result is not marked as durably retained".into(),
                ));
            }
        }
        ExpectedResultState::PendingRecovery => {
            if res.get("retained_pending").and_then(Value::as_bool) != Some(true)
                || res.get("retained").is_some()
            {
                return Err(bad(
                    "interrupted Operation result is not a valid pending retention commitment"
                        .into(),
                ));
            }
        }
    }
    if res.get("policy").and_then(Value::as_str) != Some(artifact.policy_id()) {
        return Err(bad("settled Operation policy does not match request".into()));
    }
    if res.get("repository").and_then(Value::as_str) != Some(artifact.repository()) {
        return Err(bad(
            "settled Operation repository does not match request".into()
        ));
    }
    if res.get("source_commit").and_then(Value::as_str) != Some(stored_source_commit.as_str()) {
        return Err(bad(
            "settled Operation source_commit does not match stored Operation input".into(),
        ));
    }
    let Some(res_input_sha) = res.get("input_sha256").and_then(Value::as_str) else {
        return Err(bad("settled Operation input_sha256 is missing".into()));
    };
    if !constant_time_eq(res_input_sha.as_bytes(), input_sha256.as_bytes()) {
        return Err(bad(
            "settled Operation input_sha256 does not match request".into()
        ));
    }
    if res.get("input_bytes").and_then(Value::as_u64) != Some(input_bytes) {
        return Err(bad(
            "settled Operation input_bytes does not match request".into()
        ));
    }
    let expected_filename = artifact.archive_format().retained_filename();
    if res.get("retained_artifact").and_then(Value::as_str) != Some(expected_filename) {
        return Err(bad(
            "settled Operation retained_artifact filename does not match policy".into(),
        ));
    }

    match artifact {
        ApprovedArtifact::App(release) => {
            if res.get("release_version").and_then(Value::as_str) != Some(release.release_version())
            {
                return Err(bad(
                    "settled Operation release_version does not match request".into(),
                ));
            }
            validate_signed_cef_json_field(res, release.signed_cef_runtime(), "settled Operation")
                .map_err(bad)?;
        }
        ApprovedArtifact::Binary(release) => {
            let policy = release.policy();
            if !stored_as(res.get("binary"), policy.binary)
                || res.get("binary_name").and_then(Value::as_str) != Some(policy.binary_name())
                || res.get("identifier").and_then(Value::as_str) != Some(release.identifier)
            {
                return Err(bad(
                    "settled Operation binary metadata does not match policy".into(),
                ));
            }
        }
        ApprovedArtifact::Chromium(release) => {
            let policy = release.policy();
            let expected_chromium = serde_json::to_value(policy.chromium).ok();
            if res.get("chromium") != expected_chromium.as_ref()
                || res.get("cef_version").and_then(Value::as_str) != Some(policy.cef_version())
                || res.get("platform").and_then(Value::as_str) != Some(policy.platform())
                || res.get("package_root_name").and_then(Value::as_str)
                    != Some(policy.package_root_name())
                || res.get("framework_name").and_then(Value::as_str)
                    != Some(policy.framework_name())
                || res.get("identifier").and_then(Value::as_str) != Some(policy.identifier())
            {
                return Err(bad(
                    "settled Operation chromium metadata does not match policy".into(),
                ));
            }
        }
        ApprovedArtifact::GenericApp(release) => {
            if res.get("release_version").and_then(Value::as_str) != Some(release.release_version())
            {
                return Err(bad(
                    "settled Operation release_version does not match request".into(),
                ));
            }
            validate_signed_cef_json_field(res, None, "settled Operation").map_err(bad)?;
        }
        ApprovedArtifact::GenericBinary(release) => {
            if res.get("binary").and_then(Value::as_str) != Some(release.target_id().as_str())
                || res.get("binary_name").and_then(Value::as_str) != Some(release.binary_name())
                || res.get("identifier").and_then(Value::as_str) != Some(release.identifier())
            {
                return Err(bad(
                    "settled Operation generic binary metadata does not match policy".into(),
                ));
            }
        }
    }

    let raw_receipt = res
        .get("receipt")
        .ok_or_else(|| bad("settled Operation result missing receipt".into()))?;

    let receipt = validate_receipt_fields(
        artifact,
        &expected_output_object,
        expected_out_bucket,
        Some(stored_team_id.as_str()),
        raw_receipt,
    )
    .map_err(|err| bad(err.message().to_owned()))?;
    Ok((receipt, stored_source_commit))
}

fn infer_interrupted_code(message: Option<&str>) -> Option<&'static str> {
    let message = message?;
    [
        operations::interrupt::RESTORE_CODE,
        operations::interrupt::CODE,
    ]
    .into_iter()
    .find(|&code| {
        message == code
            || message
                .strip_prefix(code)
                .is_some_and(|rest| rest.starts_with(':'))
    })
}

fn operation_failed(operation: Operation) -> SignError {
    let code = operation
        .error_code
        .as_deref()
        .filter(|code| !code.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if operation.status == Status::Cancelled {
                orbit_proto::rpc::CANCELLED.to_owned()
            } else if let Some(interrupted) = infer_interrupted_code(operation.error.as_deref()) {
                interrupted.to_owned()
            } else {
                error_code::SIGN_FAILED.to_owned()
            }
        });
    let message = operation.error.clone().unwrap_or_else(|| {
        if operation.status == Status::Cancelled {
            "macOS release signing was cancelled".to_owned()
        } else {
            "macOS release signing failed".to_owned()
        }
    });
    SignError::OperationFailed {
        operation: Box::new(operation),
        code,
        message,
    }
}

async fn ensure_signing_node_ready(state: &AppState, signing_node: &str) -> Result<(), SignError> {
    let node = db::get_node(signing_node)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))?
        .ok_or_else(|| SignError::NodeUnavailable {
            code: "node.not_found",
            message: format!("signing node {signing_node} is not registered"),
        })?;
    if node.platform != "macos" || !node.agent {
        return Err(SignError::NodeUnavailable {
            code: error_code::HOST_REFUSED,
            message: format!(
                "signing node {} must be a managed macOS agent node (platform={}, agent={})",
                node.name, node.platform, node.agent
            ),
        });
    }
    if node.seal_key.is_none() {
        return Err(SignError::NodeUnavailable {
            code: "node.offline",
            message: format!("signing node {signing_node} has no seal key yet"),
        });
    }
    if !state.presence.is_online(&node.name) {
        return Err(SignError::NodeUnavailable {
            code: "node.offline",
            message: format!("signing node {signing_node} is offline"),
        });
    }
    Ok(())
}

async fn record_keyed_operation(
    caller: &Caller,
    node: &str,
    key: &str,
    fingerprint: String,
    input: Value,
) -> Result<Operation, SignError> {
    let pending = idb::Pending {
        caller: caller.idempotency_scope.clone(),
        scope: action::MACOS_APP_SIGN,
        key: key.to_owned(),
        fingerprint: Box::new(move |_| Some(fingerprint.clone())),
        secret_verifier: None,
    };
    let (result, admitted) = idb::admitting(pending, async {
        db::transaction(async |_| operations::record(node, action::MACOS_APP_SIGN, input).await)
            .await
    })
    .await;
    let op = result.map_err(|err| SignError::Internal(err.to_string()))?;
    if admitted != Some(op.id) {
        return Err(SignError::Internal(format!(
            "operation {} was recorded without storing its idempotency key",
            op.id
        )));
    }
    Ok(op)
}

type ArtifactChannelItem = (SignReceipt, Vec<u8>, Option<RetainedArtifactPaths>);

#[expect(
    clippy::too_many_arguments,
    reason = "internal job execution wires operation context, sealed order, and optional retention root without introducing a service struct"
)]
async fn execute_signing_job(
    state: &AppState,
    operation_id: Uuid,
    signing_node: &str,
    expected_team_id: &str,
    caller_scope: &str,
    fingerprint: &str,
    request: &SignArtifactRequest,
    order: &SignOrder,
    retention_root: Option<std::path::PathBuf>,
    transfer_timeout: Duration,
    artifact_tx: oneshot::Sender<ArtifactChannelItem>,
) -> JobResult {
    let format = request.artifact.archive_format();
    let order_json = serde_json::to_value(order)
        .map_err(|err| JobError::coded(error_code::VALIDATION_FAILED, err))?;
    // Over NATS the archive waits in the bucket of who the node is now.
    let held = crate::node_wire::hold(state, signing_node).await?;
    let sent =
        operations::send_action_over(state, signing_node, action::MACOS_APP_SIGN, order_json);
    let (raw_receipt, over) = sent.await?;

    // The Mac names its bucket by who it is where it got the order. An archive that went through the bucket itself is where the Mac
    // may write: under who it is on NATS.
    let signed_as = match (over, order_input(order).carrier) {
        (Transport::Bus, Carrier::Bulk) => crate::node_wire::identity(signing_node).await?,
        _ => held.token.clone(),
    };
    let expected_bucket = object::out_bucket(&state.subject_prefix, &signed_as);
    let receipt = validate_receipt(
        &request.artifact,
        order,
        &expected_bucket,
        Some(expected_team_id),
        &raw_receipt,
    )?;

    let archive = tokio::time::timeout(
        transfer_timeout,
        objects::take_verified(
            state,
            order_input(order).carrier,
            signing_node,
            receipt_output_object(&receipt).as_str(),
            Expected {
                bytes: receipt_bytes(&receipt),
                sha256: receipt_sha256(&receipt).as_str(),
            },
            format.max_output_bytes(),
        ),
    )
    .await
    .map_err(|_| {
        JobError::coded(
            "operation.timed_out",
            format!(
                "timed out reading signed archive {} after {}s",
                receipt_output_object(&receipt).as_str(),
                transfer_timeout.as_secs()
            ),
        )
    })?
    .map_err(|err| match err {
        TakeVerifiedError::Unavailable(msg) => JobError::coded(error_code::OUTPUT_UNAVAILABLE, msg),
        TakeVerifiedError::Refused(msg) | TakeVerifiedError::Mismatch(msg) => {
            JobError::coded(error_code::OUTPUT_MISMATCH, msg)
        }
    })?;

    if !format.matches_output_magic(&archive) {
        return Err(JobError::coded(
            error_code::OUTPUT_MISMATCH,
            format.invalid_output_message(),
        ));
    }

    // Record independently trusted durable receipt commitment in SQLite BEFORE writing retained
    // files, then persist verified signed output, checksum, and authenticated binding BEFORE
    // settling Operation success.
    //
    // - If `persist_retained` fails, returning `Err` causes `operations::conclude` to clear
    //   `operations.result = NULL` and settle `status = 'failed'` (`macos_signing.output_failed`).
    // - If the Hub crashes AFTER `persist_retained` and BEFORE `operations::finish` settles
    //   `succeeded`, `operations::resume` marks the Operation `failed` (`operation.interrupted`)
    //   while preserving this SQLite commitment so a same-input retained replay can verify the
    //   persisted files against the Hub-trusted commitment and reconcile truthful `succeeded`.
    let input = order_input(order);
    let source_commit = request.artifact.source_commit();
    let (archive, retained_paths, summary_state) = if let Some(root) = retention_root {
        let filename = format.retained_filename();
        let pending_summary = build_operation_summary(
            &request.artifact,
            source_commit,
            input.sha256.as_str(),
            input.bytes,
            &receipt,
            RetentionSummaryState::Pending(filename),
        );
        record_pending_retention_commitment(operation_id, &pending_summary).await?;

        let binding = RetainedBinding {
            schema_version: BINDING_SCHEMA_VERSION,
            operation_id,
            caller_scope: caller_scope.to_owned(),
            idempotency_key: request.idempotency_key.clone(),
            fingerprint: fingerprint.to_owned(),
            policy: request.artifact.policy_id().to_owned(),
            target: request.artifact.retained_target(),
            repository: request.artifact.repository().to_owned(),
            release_version: request.artifact.release_version().map(str::to_owned),
            cef_version: request.artifact.cef_version().map(str::to_owned),
            platform: request.artifact.platform().map(str::to_owned),
            signed_cef_runtime: request.artifact.signed_cef_runtime().cloned(),
            source_commit: source_commit.to_owned(),
            input_sha256: input.sha256.clone(),
            input_bytes: input.bytes,
            artifact_filename: filename.to_owned(),
            receipt: receipt.clone(),
        };
        let (archive, paths) = tokio::time::timeout(
            transfer_timeout,
            tokio::task::spawn_blocking(move || {
                let paths = retention::persist_retained(&root, &binding, &archive, format)?;
                Ok::<_, String>((archive, paths))
            }),
        )
        .await
        .map_err(|_| {
            JobError::coded(
                "operation.timed_out",
                format!(
                    "timed out retaining signed archive after {}s",
                    transfer_timeout.as_secs()
                ),
            )
        })?
        .map_err(|err| {
            JobError::coded(
                error_code::OUTPUT_FAILED,
                format!("retain signed archive task failed: {err}"),
            )
        })?
        .map_err(|err| JobError::coded(error_code::OUTPUT_FAILED, err))?;
        (
            archive,
            Some(paths),
            RetentionSummaryState::Retained(filename),
        )
    } else {
        (archive, None, RetentionSummaryState::Ephemeral)
    };

    let summary = build_operation_summary(
        &request.artifact,
        source_commit,
        input.sha256.as_str(),
        input.bytes,
        &receipt,
        summary_state,
    );

    // If the caller disconnected before completion, dropping `archive` here releases the in-memory
    // buffer immediately while the settled Operation record (and retained files, when enabled)
    // remain truthful and durable.
    let _ = artifact_tx.send((receipt, archive, retained_paths));

    Ok(summary)
}

/// Strictly validates the raw agent receipt against the static Hub policy and sent order.
fn validate_receipt(
    artifact: &ApprovedArtifact,
    order: &SignOrder,
    expected_out_bucket: &str,
    expected_team_id: Option<&str>,
    raw: &Value,
) -> Result<SignReceipt, JobError> {
    validate_receipt_fields(
        artifact,
        order_output_object(order),
        expected_out_bucket,
        expected_team_id,
        raw,
    )
}

fn validate_receipt_fields(
    artifact: &ApprovedArtifact,
    expected_output_object: &ObjectKey,
    expected_out_bucket: &str,
    expected_team_id: Option<&str>,
    raw: &Value,
) -> Result<SignReceipt, JobError> {
    let bad = |msg: String| JobError::coded(error_code::BAD_RECEIPT, msg);

    let Some(map) = raw.as_object() else {
        return Err(bad("signing receipt must be a JSON object".into()));
    };
    let allowed_keys = match artifact {
        ApprovedArtifact::App(release) => {
            if release.policy().requires_signed_cef_runtime() {
                CONN_MAC_APP_RECEIPT_FIELDS
            } else {
                APP_RECEIPT_FIELDS
            }
        }
        ApprovedArtifact::GenericApp(_) => APP_RECEIPT_FIELDS,
        ApprovedArtifact::Binary(_) | ApprovedArtifact::GenericBinary(_) => BINARY_RECEIPT_FIELDS,
        ApprovedArtifact::Chromium(_) => CHROMIUM_RECEIPT_FIELDS,
    };
    for key in map.keys() {
        if !allowed_keys.contains(&key.as_str()) {
            return Err(bad(format!(
                "signing receipt contains unexpected field {key:?}"
            )));
        }
    }
    let Some(output_map) = map.get("output").and_then(Value::as_object) else {
        return Err(bad("signing receipt output must be a JSON object".into()));
    };
    for key in output_map.keys() {
        if !matches!(key.as_str(), "bucket" | "object") {
            return Err(bad(format!(
                "signing receipt output contains unexpected field {key:?}"
            )));
        }
    }

    match artifact {
        ApprovedArtifact::App(release) => {
            let policy = release.policy();
            validate_signed_cef_json_field(map, release.signed_cef_runtime(), "signing receipt")
                .map_err(bad)?;
            let receipt: AppSignReceipt = serde_json::from_value(raw.clone())
                .map_err(|err| bad(format!("invalid signing receipt: {err}")))?;

            let synthetic_order = AppSignOrder {
                bundle: policy.bundle.into(),
                helpers: release.helpers().iter().copied().map(Into::into).collect(),
                expected_bundle_id: release.bundle_id().to_owned(),
                release_version: release.release_version().to_owned(),
                source_commit: release.source_commit().to_owned(),
                signed_cef_runtime: release.signed_cef_runtime().cloned(),
                input: InputArchive {
                    object: expected_output_object.clone(),
                    sha256: release.expected_input_sha256().clone(),
                    bytes: 1,
                    carrier: Carrier::Nats,
                },
                output_object: expected_output_object.clone(),
            };
            receipt
                .validate_against(&synthetic_order, expected_out_bucket, expected_team_id)
                .map_err(bad)?;
            Ok(SignReceipt::App(receipt))
        }
        ApprovedArtifact::Binary(release) => {
            let policy = release.policy();
            let receipt: BinarySignReceipt = serde_json::from_value(raw.clone())
                .map_err(|err| bad(format!("invalid binary signing receipt: {err}")))?;

            let synthetic_order = BinarySignOrder {
                binary: policy.binary.into(),
                expected_identifier: release.identifier.to_owned(),
                source_commit: release.source_commit().to_owned(),
                input: InputArchive {
                    object: expected_output_object.clone(),
                    sha256: release.expected_input_sha256().clone(),
                    bytes: 1,
                    carrier: Carrier::Nats,
                },
                output_object: expected_output_object.clone(),
            };
            receipt
                .validate_against(&synthetic_order, expected_out_bucket, expected_team_id)
                .map_err(bad)?;
            Ok(SignReceipt::Binary(receipt))
        }
        ApprovedArtifact::Chromium(release) => {
            let policy = release.policy();
            let receipt: ChromiumSignReceipt = serde_json::from_value(raw.clone())
                .map_err(|err| bad(format!("invalid chromium signing receipt: {err}")))?;

            let synthetic_order = ChromiumSignOrder {
                chromium: policy.chromium,
                cef_version: policy.cef_version().to_owned(),
                platform: policy.platform().to_owned(),
                expected_identifier: policy.identifier().to_owned(),
                source_commit: release.source_commit().to_owned(),
                input: InputArchive {
                    object: expected_output_object.clone(),
                    sha256: release.expected_input_sha256().clone(),
                    bytes: release.expected_input_bytes(),
                    carrier: Carrier::Nats,
                },
                output_object: expected_output_object.clone(),
            };
            receipt
                .validate_against_with_upstream(
                    &synthetic_order,
                    expected_out_bucket,
                    release.expected_input_sha256().as_str(),
                    expected_team_id,
                )
                .map_err(bad)?;
            Ok(SignReceipt::Chromium(receipt))
        }
        ApprovedArtifact::GenericApp(release) => {
            validate_signed_cef_json_field(map, None, "signing receipt").map_err(bad)?;
            let receipt: AppSignReceipt = serde_json::from_value(raw.clone())
                .map_err(|err| bad(format!("invalid signing receipt: {err}")))?;

            let synthetic_order = AppSignOrder {
                bundle: SignBundleTarget::from(release.target_id().clone()),
                helpers: release.helpers().to_vec(),
                expected_bundle_id: release.bundle_id().to_owned(),
                release_version: release.release_version().to_owned(),
                source_commit: release.source_commit().to_owned(),
                signed_cef_runtime: None,
                input: InputArchive {
                    object: expected_output_object.clone(),
                    sha256: release.expected_input_sha256().clone(),
                    bytes: 1,
                    carrier: Carrier::Nats,
                },
                output_object: expected_output_object.clone(),
            };
            receipt
                .validate_against(&synthetic_order, expected_out_bucket, expected_team_id)
                .map_err(bad)?;
            Ok(SignReceipt::App(receipt))
        }
        ApprovedArtifact::GenericBinary(release) => {
            let receipt: BinarySignReceipt = serde_json::from_value(raw.clone())
                .map_err(|err| bad(format!("invalid binary signing receipt: {err}")))?;

            let synthetic_order = BinarySignOrder {
                binary: SignBinaryTarget::from(release.target_id().clone()),
                expected_identifier: release.identifier().to_owned(),
                source_commit: release.source_commit().to_owned(),
                input: InputArchive {
                    object: expected_output_object.clone(),
                    sha256: release.expected_input_sha256().clone(),
                    bytes: 1,
                    carrier: Carrier::Nats,
                },
                output_object: expected_output_object.clone(),
            };
            receipt
                .validate_against(&synthetic_order, expected_out_bucket, expected_team_id)
                .map_err(bad)?;
            Ok(SignReceipt::Binary(receipt))
        }
    }
}

fn validate_signed_cef_json_field(
    map: &serde_json::Map<String, Value>,
    expected: Option<&SignedCefRuntimeBinding>,
    context: &str,
) -> Result<(), String> {
    match (expected, map.get("signed_cef_runtime")) {
        (None, None) => Ok(()),
        (None, Some(_)) => Err(format!("{context} contains disallowed signed_cef_runtime")),
        (Some(_), None) => Err(format!("{context} is missing required signed_cef_runtime")),
        (Some(want), Some(raw_cef)) => {
            let Some(cef_map) = raw_cef.as_object() else {
                return Err(format!(
                    "{context} signed_cef_runtime must be a JSON object"
                ));
            };
            for key in cef_map.keys() {
                if !SIGNED_CEF_RUNTIME_BINDING_FIELDS.contains(&key.as_str()) {
                    return Err(format!(
                        "{context} signed_cef_runtime contains unexpected field {key:?}"
                    ));
                }
            }
            let parsed: SignedCefRuntimeBinding = serde_json::from_value(raw_cef.clone())
                .map_err(|err| format!("{context} has invalid signed_cef_runtime: {err}"))?;
            parsed.validate()?;
            if parsed.cef_version != want.cef_version
                || parsed.platform != want.platform
                || !constant_time_eq(
                    parsed.archive_sha256.as_str().as_bytes(),
                    want.archive_sha256.as_str().as_bytes(),
                )
                || parsed.archive_bytes != want.archive_bytes
            {
                return Err(format!(
                    "{context} signed_cef_runtime does not match approved release"
                ));
            }
            Ok(())
        }
    }
}

/// The name signings of the built-in target `wire_name` were recorded under before it had that one.
///
/// It is not a name any order, receipt or configuration may use. It is only what is already stored: the input of the
/// request fingerprints, which are hashes and cannot be renamed, and the receipt in a retained `binding.json`.
fn recorded_target_name(wire_name: &str) -> &str {
    match wire_name {
        "conn" => "conn_gpui",
        "conn_server" => "station",
        "darwin_agent" => "darwin_technician",
        other => other,
    }
}

/// The identity of one signing request. It is kept with the idempotency key and in every retained binding, so it keeps
/// the [`recorded_target_name`]: with another, a commit that is already signed would be refused as another request under
/// its key.
#[derive(Serialize)]
struct AppRequestFingerprint<'a> {
    scope: &'a str,
    policy: &'a str,
    bundle: &'a str,
    repository: &'a str,
    release_version: &'a str,
    source_commit: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    signed_cef_runtime: Option<&'a SignedCefRuntimeBinding>,
    input_sha256: &'a str,
    input_bytes: u64,
}

#[derive(Serialize)]
struct BinaryRequestFingerprint<'a> {
    scope: &'a str,
    policy: &'a str,
    binary: &'a str,
    repository: &'a str,
    source_commit: &'a str,
    input_sha256: &'a str,
    input_bytes: u64,
}

/// Chromium request fingerprint keyed strictly by full CEF version + platform + pinned upstream
/// digest/size (independent of Conn/Orbit `source_commit`).
#[derive(Serialize)]
struct ChromiumRequestFingerprint<'a> {
    scope: &'a str,
    policy: &'a str,
    chromium: ApprovedChromium,
    cef_version: &'a str,
    platform: &'a str,
    repository: &'a str,
    input_sha256: &'a str,
    input_bytes: u64,
}

fn artifact_fingerprint(
    artifact: &ApprovedArtifact,
    input_sha256: &str,
    input_bytes: u64,
) -> String {
    let encoded = match artifact {
        ApprovedArtifact::App(release) => {
            let policy = release.policy();
            let payload = AppRequestFingerprint {
                scope: action::MACOS_APP_SIGN,
                policy: policy.id,
                bundle: recorded_target_name(policy.bundle.wire_name()),
                repository: release.repository(),
                release_version: release.release_version(),
                source_commit: release.source_commit(),
                signed_cef_runtime: release.signed_cef_runtime(),
                input_sha256,
                input_bytes,
            };
            serde_json::to_vec(&payload).expect("app signing fingerprint payload serializes")
        }
        ApprovedArtifact::Binary(release) => {
            let policy = release.policy();
            let payload = BinaryRequestFingerprint {
                scope: action::MACOS_APP_SIGN,
                policy: policy.id,
                binary: recorded_target_name(policy.binary.wire_name()),
                repository: release.repository(),
                source_commit: release.source_commit(),
                input_sha256,
                input_bytes,
            };
            serde_json::to_vec(&payload).expect("binary signing fingerprint payload serializes")
        }
        ApprovedArtifact::Chromium(release) => {
            let policy = release.policy();
            let payload = ChromiumRequestFingerprint {
                scope: action::MACOS_APP_SIGN,
                policy: policy.id,
                chromium: policy.chromium,
                cef_version: policy.cef_version(),
                platform: policy.platform(),
                repository: release.repository(),
                input_sha256,
                input_bytes,
            };
            serde_json::to_vec(&payload).expect("chromium signing fingerprint payload serializes")
        }
        ApprovedArtifact::GenericApp(release) => {
            #[derive(Serialize)]
            struct GenericAppRequestFingerprint<'a> {
                scope: &'a str,
                policy: &'a str,
                bundle: &'a str,
                bundle_id: &'a str,
                repository: &'a str,
                release_version: &'a str,
                source_commit: &'a str,
                input_sha256: &'a str,
                input_bytes: u64,
            }
            let payload = GenericAppRequestFingerprint {
                scope: action::MACOS_APP_SIGN,
                policy: release.target_id().as_str(),
                bundle: release.target_id().as_str(),
                bundle_id: release.bundle_id(),
                repository: release.repository(),
                release_version: release.release_version(),
                source_commit: release.source_commit(),
                input_sha256,
                input_bytes,
            };
            serde_json::to_vec(&payload)
                .expect("generic app signing fingerprint payload serializes")
        }
        ApprovedArtifact::GenericBinary(release) => {
            #[derive(Serialize)]
            struct GenericBinaryRequestFingerprint<'a> {
                scope: &'a str,
                policy: &'a str,
                binary: &'a str,
                identifier: &'a str,
                repository: &'a str,
                source_commit: &'a str,
                input_sha256: &'a str,
                input_bytes: u64,
            }
            let payload = GenericBinaryRequestFingerprint {
                scope: action::MACOS_APP_SIGN,
                policy: release.target_id().as_str(),
                binary: release.target_id().as_str(),
                identifier: release.identifier(),
                repository: release.repository(),
                source_commit: release.source_commit(),
                input_sha256,
                input_bytes,
            };
            serde_json::to_vec(&payload)
                .expect("generic binary signing fingerprint payload serializes")
        }
    };
    HEXLOWER.encode(&Sha256::digest(&encoded))
}

fn fresh_object_key(prefix: &str) -> Result<ObjectKey, SignError> {
    let raw = format!("{prefix}-{}", Uuid::new_v4().simple());
    ObjectKey::parse(&raw)
        .ok_or_else(|| SignError::Internal(format!("generated invalid object key {raw:?}")))
}

/// Reader that replays already-sniffed header bytes before streaming the remaining input.
struct PrefixReader<R> {
    prefix: std::io::Cursor<Vec<u8>>,
    rest: R,
}

impl<R: AsyncRead + Unpin> AsyncRead for PrefixReader<R> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if (this.prefix.position() as usize) < this.prefix.get_ref().len() {
            let before = buf.filled().len();
            let result = std::pin::Pin::new(&mut this.prefix).poll_read(cx, buf);
            if matches!(result, std::task::Poll::Ready(Ok(()))) && buf.filled().len() > before {
                return result;
            }
        }
        std::pin::Pin::new(&mut this.rest).poll_read(cx, buf)
    }
}

async fn sniff_archive_reader<R: AsyncRead + Unpin>(
    mut reader: R,
    format: ArchiveFormat,
) -> Result<PrefixReader<R>, SignError> {
    let magic = format.input_magic();
    let mut head = Vec::with_capacity(magic.len());
    let mut chunk = [0u8; 4];
    while head.len() < magic.len() {
        let need = magic.len() - head.len();
        let n = reader
            .read(&mut chunk[..need])
            .await
            .map_err(|err| SignError::ArchiveInvalid(format!("read unsigned archive: {err}")))?;
        if n == 0 {
            break;
        }
        head.extend_from_slice(&chunk[..n]);
    }
    if head.is_empty() {
        return Err(SignError::ArchiveInvalid(
            "unsigned archive is empty".into(),
        ));
    }
    if !format.matches_input_magic(&head) {
        return Err(SignError::ArchiveInvalid(
            format.invalid_input_message().into(),
        ));
    }
    Ok(PrefixReader {
        prefix: std::io::Cursor::new(head),
        rest: reader,
    })
}

async fn hash_bounded_archive<R: AsyncRead + Unpin>(
    reader: &mut R,
    format: ArchiveFormat,
    limit: u64,
) -> Result<(u64, Sha256Hex), SignError> {
    let magic_len = format.input_magic().len();
    let mut buf = vec![0u8; 64 * 1024];
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut head = Vec::with_capacity(magic_len);
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|err| SignError::ArchiveInvalid(format!("read unsigned archive: {err}")))?;
        if n == 0 {
            break;
        }
        if head.len() < magic_len {
            let take = (magic_len - head.len()).min(n);
            head.extend_from_slice(&buf[..take]);
        }
        total = total.saturating_add(n as u64);
        if total > limit {
            return Err(SignError::ArchiveInvalid(format!(
                "unsigned archive exceeds {limit} bytes"
            )));
        }
        hasher.update(&buf[..n]);
    }
    if total == 0 {
        return Err(SignError::ArchiveInvalid(
            "unsigned archive is empty".into(),
        ));
    }
    if !format.matches_input_magic(&head) {
        return Err(SignError::ArchiveInvalid(
            format.invalid_input_message().into(),
        ));
    }
    let hex = HEXLOWER.encode(&hasher.finalize());
    let sha = Sha256Hex::parse(&hex)
        .ok_or_else(|| SignError::Internal("computed SHA-256 was not valid hex".into()))?;
    Ok((total, sha))
}

#[cfg(test)]
mod tests;
