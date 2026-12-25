//! Automatic Hub signing, private retention, narrow single-repo GitHub release publication, and
//! public download verification for Commander's pinned standalone Chromium (CEF) runtime.
//!
//! Invoked strictly from existing enabled, adopted, unpaused Gateway release automation when no
//! Gateway self-update or fleet rollout is active, independently after Agent Station and Darwin
//! Technician reconciliation so a Chromium error NEVER blocks or pauses Station, Technician,
//! Polar, or main Gateway/fleet releases:
//!
//! - Idempotency key is strictly bound to `(CEF_VERSION, CEF_PLATFORM)` independent of Conn/Orbit
//!   commits: `auto:chromium:<full 64 lowerhex sha256(CEF_VERSION + NUL + CEF_PLATFORM)>`.
//! - Steady-state short-circuit: once the current compiled-in pin is signed, published to
//!   `CEF_RELEASE_TAG`, publicly verified at `CEF_SIGNED_RELEASE_URL`, and persisted in SQLite
//!   (`activities` + settled `Succeeded` `Operation`) and private metadata JSON, subsequent ticks
//!   return `Idle` with ZERO GitHub API calls and ZERO upstream/mini traffic.
//! - Missing-upload recovery: if signing already settled `Status::Succeeded` with retained bytes
//!   on disk (e.g. crash or transient GitHub failure during publication), recovers the upload
//!   directly from cryptographically verified retained bytes without re-downloading upstream or
//!   re-signing on `mini`.
//! - Never overwrites or reuploads an existing GitHub release asset; existing GitHub bytes are
//!   verified via unauthenticated public download against retained bytes and fail closed on any
//!   mismatch.
//! - Fresh-heartbeat `mini` readiness is enforced before downloading upstream or spending any
//!   signing key (never relying on `node.version` such as `"0.1.0"`).
//! - Deterministic pre-signing host refusals (`macos_signing.session_unavailable` and
//!   `macos_signing.identity_unavailable`) recover automatically across bounded slots `:r1`..`:r48`
//!   using the shared [`RecoveryPolicy`], waking `automation::run` even in webhook mode.

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use data_encoding::HEXLOWER;
use orbit_hub_core::api::constant_time_eq;
use orbit_hub_core::db::{
    self, Operation, Status,
    activities::{self, NewActivity},
    idempotency as idb, tools,
};
use orbit_hub_core::locks::{Key, ResourceKind};
use orbit_hub_core::macos_signing::{
    ApprovedArtifact, ApprovedChromiumRelease, ChromiumTarget, RetainedOutcome,
    SignArtifactRequest, SignError, SignedCefRuntimeBinding, SigningTimeouts,
    configured_apple_team_id, error_code, hub_caller, resolve_signing_node_name,
    sign_artifact_retained_with_timeouts, signing_node_hint,
};
use orbit_proto::action;
use orbit_proto::macos_signing::{
    ApprovedChromium, CEF_ASSET_NAME, CEF_FRAMEWORK_IDENTIFIER, CEF_FRAMEWORK_NAME, CEF_PLATFORM,
    CEF_RELEASE_TAG, CEF_UPSTREAM_BYTES, CEF_UPSTREAM_SHA256, CEF_VERSION, ChromiumSignReceipt,
    MAX_CEF_SIGNED_ZIP_BYTES, Sha256Hex, is_valid_apple_team_id, is_valid_source_commit,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::time::Instant;
use uuid::Uuid;

use super::auto::{
    DEFAULT_MAX_RECOVERY_ATTEMPTS, ReconcileOutcome, RecoveryPolicy, SigningFleetReadiness,
    ensure_protected_private_dir, is_recoverable_environment_error, retention_storage_root,
    snapshot_mini_presence, staging_storage_root,
};
use crate::AppState;
use crate::github::release::{
    ChromiumDiscovery, ChromiumInspection, ChromiumPinPolicy, ChromiumPublishError,
    ChromiumVerificationError, DownloadedUpstreamTarball, ExistingChromiumRelease,
    PublishedChromiumAsset, UpstreamDownloadError, VerifiedChromiumRelease,
};

/// Audit command recorded in `activities` for every automatic Chromium runtime reconciliation event.
pub(crate) const AUDIT_COMMAND: &str = "hub:auto-chromium:reconcile";

/// Audit path recorded alongside [`AUDIT_COMMAND`].
const AUDIT_PATH: &str = "/api/v1/hub/release-automation";

/// Schema version for the private trusted Chromium metadata JSON written under retained storage.
const METADATA_SCHEMA_VERSION: u32 = 1;

/// Local ZIP file header magic (`PK\x03\x04`).
const ZIP_LOCAL_HEADER_MAGIC: [u8; 4] = *b"PK\x03\x04";

/// Returns the compiled-in [`ChromiumPinPolicy`] from `orbit_proto::macos_signing`.
#[must_use]
pub(crate) fn compiled_policy() -> ChromiumPinPolicy {
    ChromiumPinPolicy {
        cef_version: CEF_VERSION.to_owned(),
        platform: CEF_PLATFORM.to_owned(),
        upstream_sha256: CEF_UPSTREAM_SHA256.to_owned(),
        upstream_bytes: CEF_UPSTREAM_BYTES,
        release_tag: CEF_RELEASE_TAG.to_owned(),
        asset_name: CEF_ASSET_NAME.to_owned(),
    }
}

/// Returns the durable idempotency key for slot `attempt`:
/// - `attempt == 0`: `auto:chromium:<64 lowerhex sha256(CEF_VERSION + NUL + CEF_PLATFORM)>`
/// - `attempt >= 1`: `auto:chromium:<64 lowerhex sha256(...)>:r<attempt>`
#[must_use]
pub(crate) fn slot_idempotency_key(policy: &ChromiumPinPolicy, attempt: u32) -> String {
    let base = policy.idempotency_key();
    if attempt == 0 {
        base
    } else {
        format!("{base}:r{attempt}")
    }
}

/// Persisted private trusted metadata for a signed, published, and publicly verified Chromium
/// runtime ZIP, readable by downstream Hub consumers (e.g. future Commander release assembly).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VerifiedChromiumMetadata {
    pub schema: u32,
    pub cef_version: String,
    pub platform: String,
    pub pin_key: String,
    pub upstream_sha256: String,
    pub upstream_bytes: u64,
    pub release_tag: String,
    pub asset_name: String,
    pub public_url: String,
    pub signed_sha256: String,
    pub signed_bytes: u64,
    pub operation_id: Uuid,
    pub source_commit: String,
    pub verified_at: DateTime<Utc>,
}

/// Path to the Hub-private verified Chromium metadata file under `<ORBIT_DB_dir>/macos-signing-retained/`.
pub(crate) fn metadata_path(
    database_path: &Path,
    policy: &ChromiumPinPolicy,
) -> Result<PathBuf, SignError> {
    let root = retention_storage_root(database_path)?;
    Ok(root.join(format!("chromium-{}.json", policy.pin_digest_hex())))
}

/// Loads and strictly verifies the private trusted Chromium metadata JSON for `policy`, refusing
/// symlinks, foreign ownership, unsafe permissions, or mismatched policy fields.
pub(crate) fn read_verified_chromium_metadata(
    database_path: &Path,
    policy: &ChromiumPinPolicy,
) -> Result<Option<VerifiedChromiumMetadata>, SignError> {
    let root = retention_storage_root(database_path)?;
    match fs::symlink_metadata(&root) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(SignError::TransferFailed {
                code: error_code::OUTPUT_UNAVAILABLE,
                message: format!("stat retention root {}: {err}", root.display()),
            });
        }
    }
    ensure_protected_private_dir(&root)?;
    let path = metadata_path(database_path, policy)?;
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(SignError::TransferFailed {
                code: error_code::OUTPUT_UNAVAILABLE,
                message: format!("stat Chromium metadata {}: {err}", path.display()),
            });
        }
    };
    verify_owner_only_regular_file(&path, &meta)?;
    let bytes = fs::read(&path).map_err(|err| SignError::TransferFailed {
        code: error_code::OUTPUT_UNAVAILABLE,
        message: format!("read Chromium metadata {}: {err}", path.display()),
    })?;
    let parsed: VerifiedChromiumMetadata =
        serde_json::from_slice(&bytes).map_err(|err| SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: format!("invalid Chromium metadata JSON {}: {err}", path.display()),
        })?;
    if parsed.schema != METADATA_SCHEMA_VERSION
        || parsed.cef_version != policy.cef_version
        || parsed.platform != policy.platform
        || parsed.pin_key != policy.idempotency_key()
        || parsed.upstream_sha256 != policy.upstream_sha256
        || parsed.upstream_bytes != policy.upstream_bytes
        || parsed.release_tag != policy.release_tag
        || parsed.asset_name != policy.asset_name
        || parsed.public_url != policy.public_download_url()
        || Sha256Hex::parse(&parsed.signed_sha256).is_none()
        || parsed.signed_bytes == 0
        || parsed.signed_bytes > MAX_CEF_SIGNED_ZIP_BYTES
    {
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: format!(
                "Chromium metadata {} disagreed with compiled-in CEF policy",
                path.display()
            ),
        });
    }
    Ok(Some(parsed))
}

fn write_verified_chromium_metadata(
    database_path: &Path,
    policy: &ChromiumPinPolicy,
    record: &VerifiedChromiumMetadata,
) -> Result<PathBuf, SignError> {
    let root = retention_storage_root(database_path)?;
    ensure_protected_private_dir(&root)?;
    let final_path = root.join(format!("chromium-{}.json", policy.pin_digest_hex()));
    let tmp_path = root.join(format!(
        ".chromium-{}.{}.tmp",
        policy.pin_digest_hex(),
        Uuid::new_v4()
    ));
    let encoded = serde_json::to_vec_pretty(record)
        .map_err(|err| SignError::Internal(format!("serialize Chromium metadata: {err}")))?;

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp_path)
        .map_err(|err| SignError::TransferFailed {
            code: error_code::OUTPUT_FAILED,
            message: format!(
                "create Chromium metadata temp {}: {err}",
                tmp_path.display()
            ),
        })?;
    if let Err(err) = file
        .write_all(&encoded)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all())
    {
        let _ = fs::remove_file(&tmp_path);
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_FAILED,
            message: format!("write Chromium metadata {}: {err}", tmp_path.display()),
        });
    }
    if let Err(err) = fs::set_permissions(&tmp_path, Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_FAILED,
            message: format!("chmod 0600 on {}: {err}", tmp_path.display()),
        });
    }
    if let Err(err) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_FAILED,
            message: format!("install Chromium metadata {}: {err}", final_path.display()),
        });
    }
    if let Ok(dir) = File::open(&root) {
        let _ = dir.sync_all();
    }
    Ok(final_path)
}

/// Loads and cryptographically verifies an already-retained signed Chromium ZIP from
/// `<ORBIT_DB_dir>/macos-signing-retained/<operation_id>/signed.zip` against the settled SQLite
/// `Operation` receipt so missing-upload recovery never needs to re-download upstream or re-sign
/// on `mini`.
fn load_verified_retained_chromium_zip(
    database_path: &Path,
    policy: &ChromiumPinPolicy,
    operation: &Operation,
) -> Result<(Vec<u8>, Sha256Hex, String), SignError> {
    if operation.status != Status::Succeeded {
        return Err(SignError::Internal(format!(
            "cannot load retained Chromium ZIP for non-succeeded operation {}",
            operation.id
        )));
    }
    let result = operation
        .result
        .as_ref()
        .ok_or_else(|| SignError::TransferFailed {
            code: error_code::OUTPUT_UNAVAILABLE,
            message: format!("settled Chromium operation {} missing result", operation.id),
        })?;
    if result.get("retained").and_then(Value::as_bool) != Some(true) {
        return Err(SignError::TransferFailed {
            code: error_code::ARTIFACT_NOT_RETAINED,
            message: format!(
                "settled Chromium operation {} was not durably retained",
                operation.id
            ),
        });
    }
    let receipt = result
        .get("receipt")
        .ok_or_else(|| SignError::TransferFailed {
            code: error_code::BAD_RECEIPT,
            message: format!(
                "settled Chromium operation {} missing receipt",
                operation.id
            ),
        })?;
    let expected_package_root = format!("conn-cef-{}-{}", policy.cef_version, policy.platform);
    let receipt_matches_pin = receipt.get("cef_version").and_then(Value::as_str)
        == Some(policy.cef_version.as_str())
        && receipt.get("platform").and_then(Value::as_str) == Some(policy.platform.as_str())
        && receipt.get("package_root_name").and_then(Value::as_str)
            == Some(expected_package_root.as_str())
        && receipt.get("framework_name").and_then(Value::as_str) == Some(CEF_FRAMEWORK_NAME)
        && receipt.get("identifier").and_then(Value::as_str) == Some(CEF_FRAMEWORK_IDENTIFIER)
        && receipt
            .get("upstream_sha256")
            .and_then(Value::as_str)
            .is_some_and(|s| constant_time_eq(s.as_bytes(), policy.upstream_sha256.as_bytes()));
    if !receipt_matches_pin {
        return Err(SignError::TransferFailed {
            code: error_code::BAD_RECEIPT,
            message: "settled Chromium receipt version, arch, root, or upstream digest disagreed with compiled pin".into(),
        });
    }
    let expected_sha_str = receipt
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| SignError::TransferFailed {
            code: error_code::BAD_RECEIPT,
            message: "settled Chromium receipt missing sha256".into(),
        })?;
    let expected_sha =
        Sha256Hex::parse(expected_sha_str).ok_or_else(|| SignError::TransferFailed {
            code: error_code::BAD_RECEIPT,
            message: "settled Chromium receipt sha256 invalid".into(),
        })?;
    let expected_bytes = receipt
        .get("bytes")
        .and_then(Value::as_u64)
        .filter(|&b| b > 0 && b <= MAX_CEF_SIGNED_ZIP_BYTES)
        .ok_or_else(|| SignError::TransferFailed {
            code: error_code::BAD_RECEIPT,
            message: "settled Chromium receipt bytes invalid".into(),
        })?;
    let source_commit = operation
        .input
        .get("source_commit")
        .and_then(Value::as_str)
        .filter(|s| is_valid_source_commit(s))
        .ok_or_else(|| SignError::TransferFailed {
            code: error_code::BAD_RECEIPT,
            message: "settled Chromium operation missing valid source_commit".into(),
        })?
        .to_owned();

    let root = retention_storage_root(database_path)?;
    ensure_protected_private_dir(&root)?;
    let op_dir = root.join(operation.id.to_string());
    let op_dir_meta = fs::symlink_metadata(&op_dir).map_err(|err| SignError::TransferFailed {
        code: error_code::OUTPUT_UNAVAILABLE,
        message: format!("inspect retained Chromium dir {}: {err}", op_dir.display()),
    })?;
    if op_dir_meta.file_type().is_symlink() || !op_dir_meta.is_dir() {
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: format!(
                "retained Chromium directory {} must be a real directory",
                op_dir.display()
            ),
        });
    }
    let self_uid = current_process_uid()?;
    if op_dir_meta.uid() != self_uid || (op_dir_meta.mode() & 0o7777) != 0o700 {
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: format!(
                "retained Chromium directory {} failed owner-only 0700 check",
                op_dir.display()
            ),
        });
    }

    let zip_path = op_dir.join("signed.zip");
    let zip_meta = fs::symlink_metadata(&zip_path).map_err(|err| SignError::TransferFailed {
        code: error_code::OUTPUT_UNAVAILABLE,
        message: format!(
            "inspect retained Chromium ZIP {}: {err}",
            zip_path.display()
        ),
    })?;
    verify_owner_only_regular_file(&zip_path, &zip_meta)?;
    if zip_meta.len() != expected_bytes {
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: format!(
                "retained Chromium ZIP length {} disagreed with receipt bytes {expected_bytes}",
                zip_meta.len()
            ),
        });
    }

    let mut file = File::open(&zip_path).map_err(|err| SignError::TransferFailed {
        code: error_code::OUTPUT_UNAVAILABLE,
        message: format!("open retained Chromium ZIP {}: {err}", zip_path.display()),
    })?;
    let mut bytes = Vec::with_capacity(usize::try_from(expected_bytes).unwrap_or(0));
    (&mut file)
        .take(expected_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| SignError::TransferFailed {
            code: error_code::OUTPUT_UNAVAILABLE,
            message: format!("read retained Chromium ZIP {}: {err}", zip_path.display()),
        })?;
    if bytes.len() as u64 != expected_bytes || !bytes.starts_with(&ZIP_LOCAL_HEADER_MAGIC) {
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: "retained Chromium ZIP failed size or PK header verification".into(),
        });
    }
    let actual_sha = HEXLOWER.encode(&Sha256::digest(&bytes));
    if !constant_time_eq(actual_sha.as_bytes(), expected_sha.as_str().as_bytes()) {
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: format!(
                "retained Chromium ZIP SHA-256 {actual_sha} disagreed with settled receipt {expected_sha}"
            ),
        });
    }

    // Verify `.sha256` sidecar file in retained directory is present, non-symlink, 0600, and matches.
    let sha_path = op_dir.join("signed.zip.sha256");
    let sha_meta = fs::symlink_metadata(&sha_path).map_err(|err| SignError::TransferFailed {
        code: error_code::OUTPUT_UNAVAILABLE,
        message: format!(
            "inspect retained Chromium checksum {}: {err}",
            sha_path.display()
        ),
    })?;
    verify_owner_only_regular_file(&sha_path, &sha_meta)?;
    let sidecar = fs::read_to_string(&sha_path).map_err(|err| SignError::TransferFailed {
        code: error_code::OUTPUT_UNAVAILABLE,
        message: format!(
            "read retained Chromium checksum {}: {err}",
            sha_path.display()
        ),
    })?;
    let expected_sidecar = format!("{expected_sha}  signed.zip\n");
    if !constant_time_eq(sidecar.as_bytes(), expected_sidecar.as_bytes()) {
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: "retained Chromium .sha256 sidecar disagreed with settled receipt".into(),
        });
    }

    // Verify `binding.json` is present, non-symlink, 0600, and bound to this operation & CEF pin.
    let binding_path = op_dir.join("binding.json");
    let binding_meta =
        fs::symlink_metadata(&binding_path).map_err(|err| SignError::TransferFailed {
            code: error_code::OUTPUT_UNAVAILABLE,
            message: format!(
                "inspect retained Chromium binding {}: {err}",
                binding_path.display()
            ),
        })?;
    verify_owner_only_regular_file(&binding_path, &binding_meta)?;
    let binding_val: Value = serde_json::from_slice(&fs::read(&binding_path).map_err(|err| {
        SignError::TransferFailed {
            code: error_code::OUTPUT_UNAVAILABLE,
            message: format!(
                "read retained Chromium binding {}: {err}",
                binding_path.display()
            ),
        }
    })?)
    .map_err(|err| SignError::TransferFailed {
        code: error_code::OUTPUT_MISMATCH,
        message: format!(
            "invalid retained Chromium binding JSON {}: {err}",
            binding_path.display()
        ),
    })?;
    let binding_ok = binding_val
        .get("operation_id")
        .and_then(Value::as_str)
        .is_some_and(|id| id == operation.id.to_string())
        && binding_val
            .get("cef_version")
            .and_then(Value::as_str)
            .is_some_and(|v| v == policy.cef_version)
        && binding_val
            .get("platform")
            .and_then(Value::as_str)
            .is_some_and(|p| p == policy.platform)
        && binding_val
            .get("receipt")
            .and_then(|r| r.get("sha256"))
            .and_then(Value::as_str)
            .is_some_and(|s| constant_time_eq(s.as_bytes(), expected_sha.as_str().as_bytes()));
    if !binding_ok {
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: "retained Chromium binding.json disagreed with settled operation or CEF pin"
                .into(),
        });
    }

    Ok((bytes, expected_sha, source_commit))
}

fn verify_owner_only_regular_file(path: &Path, meta: &fs::Metadata) -> Result<(), SignError> {
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: format!("refusing non-regular or symlinked file {}", path.display()),
        });
    }
    let self_uid = current_process_uid()?;
    if meta.uid() != self_uid || (meta.mode() & 0o7777) != 0o600 {
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: format!(
                "private Chromium file {} must be owner-only 0600 (got uid={} mode={:04o})",
                path.display(),
                meta.uid(),
                meta.mode() & 0o7777
            ),
        });
    }
    Ok(())
}

fn current_process_uid() -> Result<u32, SignError> {
    #[cfg(target_os = "linux")]
    {
        fs::metadata("/proc/self")
            .map(|meta| meta.uid())
            .map_err(|err| SignError::Internal(format!("read /proc/self uid: {err}")))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let probe = tempfile::NamedTempFile::new()
            .map_err(|err| SignError::Internal(format!("create uid probe: {err}")))?;
        probe
            .as_file()
            .metadata()
            .map(|meta| meta.uid())
            .map_err(|err| SignError::Internal(format!("stat uid probe: {err}")))
    }
}

/// Checks fresh-heartbeat `mini` readiness before downloading the pinned 135 MiB upstream CEF
/// tarball or spending a one-use Chromium signing key.
///
/// Never relies on `node.version` / `heartbeat.version` (which report `"0.1.0"` on macOS nodes)
/// or stale `tool.installed_version`. Requires a fresh online heartbeat reporting a valid 40-char
/// `runtime_version` proven on `refs/heads/main` to be `marker_commit` (and any newer green
/// published `target_agent_sha` on `main`) or a safe descendant, not swapping/updating, and
/// matching `tool.confirmed_agent_binary()` when recorded.
pub(crate) async fn check_chromium_mini_ready(
    gateway: &AppState,
    target_agent_sha: Option<&str>,
    inspection: &ChromiumInspection,
    marker_commit: &str,
) -> db::Result<SigningFleetReadiness> {
    let signing_node = match resolve_signing_node_name(gateway).await {
        Ok(name) => name,
        Err(err) => {
            let code = match err {
                SignError::NodeUnavailable { code, .. } => code,
                SignError::PolicyViolation(_) => error_code::POLICY_VIOLATION,
                _ => error_code::HOST_REFUSED,
            };
            return Ok(SigningFleetReadiness::NotConfigured {
                code,
                message: err.to_string(),
            });
        }
    };
    let Some(node) = db::get_node(&signing_node).await? else {
        return Ok(SigningFleetReadiness::NotConfigured {
            code: "node.not_found",
            message: format!("approved signing node {signing_node} is not registered"),
        });
    };
    if node.platform != "macos" || !node.agent {
        return Ok(SigningFleetReadiness::NotConfigured {
            code: error_code::HOST_REFUSED,
            message: format!("signing node {signing_node} is not a managed macOS agent node"),
        });
    }
    if node.seal_key.is_none() {
        return Ok(SigningFleetReadiness::WaitForPresence {
            code: "node.offline",
            message: format!("signing node {signing_node} has no recorded seal key yet"),
        });
    }
    let Some(hb) = gateway.presence.online_agent(&signing_node) else {
        return Ok(SigningFleetReadiness::WaitForPresence {
            code: "node.offline",
            message: format!("signing node {signing_node} is offline or has no fresh heartbeat"),
        });
    };
    if gateway.locks.has_exclusive_node(&signing_node, None)
        || db::has_running_node_operation(&signing_node).await?
    {
        return Ok(SigningFleetReadiness::BusyNode);
    }
    if gateway
        .locks
        .held(&Key::new(ResourceKind::MacosSigning, signing_node.as_str()))
    {
        return Ok(SigningFleetReadiness::BusySigning);
    }
    if hb
        .install
        .as_ref()
        .is_some_and(|install| install.outcome == orbit_proto::InstallOutcome::Swapping)
    {
        return Ok(SigningFleetReadiness::WaitForPresence {
            code: "macos_signing.signer_updating",
            message: format!(
                "waiting for signing node {signing_node} to finish active Technician swap"
            ),
        });
    }

    let Some(running_sha) = hb.runtime_version.as_deref() else {
        return Ok(SigningFleetReadiness::WaitForPresence {
            code: "macos_signing.signer_outdated",
            message: format!(
                "waiting for signing node {signing_node} to report fresh Technician runtime_version with Chromium policy (version={:?})",
                hb.version
            ),
        });
    };
    if !is_valid_source_commit(running_sha) {
        return Ok(SigningFleetReadiness::WaitForPresence {
            code: "macos_signing.signer_outdated",
            message: format!(
                "waiting for signing node {signing_node} to report a 40-char commit runtime_version (got {running_sha:?})"
            ),
        });
    }
    if !inspection.is_same_or_descendant_on_main(running_sha, marker_commit) {
        return Ok(SigningFleetReadiness::WaitForPresence {
            code: "macos_signing.signer_outdated",
            message: format!(
                "waiting for signing node {signing_node} to run deployed Chromium policy {marker_commit} or safe descendant on main (running={running_sha})"
            ),
        });
    }
    if let Some(target_sha) = target_agent_sha
        && is_valid_source_commit(target_sha)
        && inspection.is_same_or_descendant_on_main(target_sha, marker_commit)
        && !inspection.is_same_or_descendant_on_main(running_sha, target_sha)
    {
        return Ok(SigningFleetReadiness::WaitForPresence {
            code: "macos_signing.signer_outdated",
            message: format!(
                "waiting for signing node {signing_node} to finish updating Technician to green release {target_sha} (running={running_sha})"
            ),
        });
    }

    if let Some(tool) =
        tools::find(&signing_node, tools::ORBIT_MANAGER, tools::AGENT_PACKAGE).await?
    {
        if matches!(tool.status.as_str(), "updating" | "installing") {
            return Ok(SigningFleetReadiness::WaitForPresence {
                code: "macos_signing.signer_updating",
                message: format!(
                    "waiting for signing node {signing_node} agent Tool status {:?} to finish",
                    tool.status
                ),
            });
        }
        if let Some(expected_digest) = tool.confirmed_agent_binary() {
            let matches_digest = hb.sha256.as_deref().is_some_and(|actual| {
                constant_time_eq(
                    actual.to_ascii_lowercase().as_bytes(),
                    expected_digest.to_ascii_lowercase().as_bytes(),
                )
            });
            if !matches_digest {
                return Ok(SigningFleetReadiness::WaitForPresence {
                    code: "macos_signing.signer_outdated",
                    message: format!(
                        "waiting for signing node {signing_node} running binary digest to match confirmed Technician pin"
                    ),
                });
            }
        }
    }

    Ok(SigningFleetReadiness::Ready)
}

/// Slot scan state across `auto:chromium:<pin_hash>` and optional `:r1`..`:r48` recovery slots.
enum ChromiumSlotState {
    /// No slots exist yet; ready to spend primary slot 0 after CI marker + `mini` readiness.
    Fresh,
    /// A slot is currently `Queued` or `Running`.
    InProgress,
    /// A slot ALREADY settled `Status::Succeeded` with retained output on disk; recover publication
    /// and public verification directly from retained bytes without re-signing on `mini`!
    AlreadySigned {
        key: String,
        operation: Box<Operation>,
    },
    /// A slot was interrupted after retaining (`is_recoverable_interrupted_retained`); call
    /// `sign_artifact_retained_with_timeouts` with the same key so core promotes it without
    /// re-signing on `mini`.
    InterruptedRetained { key: String, source_commit: String },
    /// Prior environmental refusal (`session_unavailable`/`identity_unavailable`) cooling down.
    CoolingDown {
        last_attempt: u32,
        last_key: String,
        last_operation_id: Uuid,
        error_code: String,
        next_retry_at: DateTime<Utc>,
        deadline: Instant,
    },
    /// Cooldown elapsed; ready to try next recovery slot `next_attempt`.
    ReadyForRecovery { next_attempt: u32 },
    /// All bounded environmental recovery retries exhausted.
    BudgetExhausted {
        last_key: String,
        last_operation_id: Uuid,
        error_code: String,
    },
    /// Terminal non-environmental failure (e.g. `operation.timed_out`, `sign_failed`,
    /// `policy_violation`, `cancelled`); never re-sign or allocate `:r{k}`.
    TerminalFailure {
        key: String,
        operation_id: Uuid,
        error_code: String,
    },
}

async fn scan_chromium_slots(
    caller_scope: &str,
    policy: &ChromiumPinPolicy,
    recovery: RecoveryPolicy,
) -> db::Result<ChromiumSlotState> {
    let mut last_recoverable: Option<(u32, String, Operation)> = None;

    for attempt in 0..=recovery.max_recovery_attempts {
        let key = slot_idempotency_key(policy, attempt);
        let Some(rec) = idb::find(caller_scope, action::MACOS_APP_SIGN, &key).await? else {
            break;
        };
        let Some(op) = db::get_operation(rec.operation_id).await? else {
            return Ok(ChromiumSlotState::TerminalFailure {
                key,
                operation_id: rec.operation_id,
                error_code: "internal".into(),
            });
        };

        match op.status {
            Status::Queued | Status::Running => return Ok(ChromiumSlotState::InProgress),
            Status::Succeeded => {
                return Ok(ChromiumSlotState::AlreadySigned {
                    key,
                    operation: Box::new(op),
                });
            }
            Status::Cancelled => {
                return Ok(ChromiumSlotState::TerminalFailure {
                    key,
                    operation_id: op.id,
                    error_code: op
                        .error_code
                        .unwrap_or_else(|| orbit_proto::rpc::CANCELLED.to_owned()),
                });
            }
            Status::Failed => {
                if op.error_code.as_deref() == Some(orbit_hub_core::operations::interrupt::CODE)
                    && op.error.as_deref() == Some(orbit_hub_core::operations::interrupt::ERROR)
                    && op.input.get("retained").and_then(Value::as_bool) == Some(true)
                    && op
                        .result
                        .as_ref()
                        .and_then(|res| res.get("retained_pending"))
                        .and_then(Value::as_bool)
                        == Some(true)
                    && op
                        .result
                        .as_ref()
                        .and_then(|res| res.get("retained"))
                        .is_none()
                    && let Some(source_commit) = op
                        .input
                        .get("source_commit")
                        .and_then(Value::as_str)
                        .filter(|s| is_valid_source_commit(s))
                {
                    return Ok(ChromiumSlotState::InterruptedRetained {
                        key,
                        source_commit: source_commit.to_owned(),
                    });
                }
                if is_recoverable_environment_error(op.error_code.as_deref()) {
                    last_recoverable = Some((attempt, key, op));
                } else {
                    return Ok(ChromiumSlotState::TerminalFailure {
                        key,
                        operation_id: op.id,
                        error_code: op
                            .error_code
                            .unwrap_or_else(|| error_code::SIGN_FAILED.to_owned()),
                    });
                }
            }
        }
    }

    let Some((last_attempt, last_key, last_op)) = last_recoverable else {
        return Ok(ChromiumSlotState::Fresh);
    };
    let next_attempt = last_attempt.saturating_add(1);
    let err_code = last_op
        .error_code
        .clone()
        .unwrap_or_else(|| error_code::SESSION_UNAVAILABLE.to_owned());
    if next_attempt > recovery.max_recovery_attempts {
        return Ok(ChromiumSlotState::BudgetExhausted {
            last_key,
            last_operation_id: last_op.id,
            error_code: err_code,
        });
    }

    let delay = recovery.delay_for_retry(next_attempt);
    let base_time = last_op.finished_at.unwrap_or(last_op.created_at);
    let next_retry_at = base_time + chrono_duration(delay);
    let now = Utc::now();
    if now < next_retry_at {
        let remaining = (next_retry_at - now)
            .to_std()
            .unwrap_or(Duration::from_millis(1));
        return Ok(ChromiumSlotState::CoolingDown {
            last_attempt,
            last_key,
            last_operation_id: last_op.id,
            error_code: err_code,
            next_retry_at,
            deadline: Instant::now() + remaining,
        });
    }

    Ok(ChromiumSlotState::ReadyForRecovery { next_attempt })
}

fn chrono_duration(duration: Duration) -> TimeDelta {
    TimeDelta::from_std(duration).unwrap_or_else(|_| TimeDelta::seconds(3600))
}

/// Reconciles automated Hub signing, private retention, narrow GitHub release publication, and
/// public download verification for the compiled-in pinned Chromium (CEF) runtime.
///
/// Errors are always recorded truthfully in `activities` and NEVER pause main releases or block
/// Agent Station or Darwin Technician signing.
#[expect(
    clippy::too_many_arguments,
    reason = "injectable GitHub/upstream/publish hooks for deterministic Chromium automation tests"
)]
pub(crate) async fn reconcile<I, IF, D, DF, IR, IRF, P, PF, V, VF, G, GF>(
    gateway: &AppState,
    database_path: &Path,
    target_agent_sha: Option<&str>,
    policy: &ChromiumPinPolicy,
    timeouts: SigningTimeouts,
    recovery: RecoveryPolicy,
    gate_open: G,
    inspect_ci: I,
    download_upstream: D,
    inspect_release: IR,
    publish_release: P,
    verify_public: V,
) -> db::Result<ReconcileOutcome>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    I: FnOnce() -> IF + Send,
    IF: Future<Output = crate::github::Result<ChromiumInspection>> + Send,
    D: FnOnce(&Path) -> DF + Send,
    DF: Future<Output = Result<DownloadedUpstreamTarball, UpstreamDownloadError>> + Send,
    IR: FnOnce() -> IRF + Send,
    IRF: Future<Output = Result<ExistingChromiumRelease, ChromiumPublishError>> + Send,
    P: FnOnce(String, Vec<u8>) -> PF + Send,
    PF: Future<Output = Result<PublishedChromiumAsset, ChromiumPublishError>> + Send,
    V: FnOnce(Sha256Hex, u64) -> VF + Send,
    VF: Future<Output = Result<(), ChromiumPublishError>> + Send,
{
    reconcile_with_release_builder(
        gateway,
        database_path,
        target_agent_sha,
        policy,
        timeouts,
        recovery,
        gate_open,
        ApprovedChromiumRelease::new,
        inspect_ci,
        download_upstream,
        inspect_release,
        publish_release,
        verify_public,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper allowing synthetic upstream fixture bindings in unit tests"
)]
async fn reconcile_with_release_builder<I, IF, D, DF, IR, IRF, P, PF, V, VF, G, GF, B>(
    gateway: &AppState,
    database_path: &Path,
    target_agent_sha: Option<&str>,
    policy: &ChromiumPinPolicy,
    timeouts: SigningTimeouts,
    recovery: RecoveryPolicy,
    mut gate_open: G,
    build_release: B,
    inspect_ci: I,
    download_upstream: D,
    inspect_release: IR,
    publish_release: P,
    verify_public: V,
) -> db::Result<ReconcileOutcome>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    B: FnOnce(String) -> Result<ApprovedChromiumRelease, SignError> + Send,
    I: FnOnce() -> IF + Send,
    IF: Future<Output = crate::github::Result<ChromiumInspection>> + Send,
    D: FnOnce(&Path) -> DF + Send,
    DF: Future<Output = Result<DownloadedUpstreamTarball, UpstreamDownloadError>> + Send,
    IR: FnOnce() -> IRF + Send,
    IRF: Future<Output = Result<ExistingChromiumRelease, ChromiumPublishError>> + Send,
    P: FnOnce(String, Vec<u8>) -> PF + Send,
    PF: Future<Output = Result<PublishedChromiumAsset, ChromiumPublishError>> + Send,
    V: FnOnce(Sha256Hex, u64) -> VF + Send,
    VF: Future<Output = Result<(), ChromiumPublishError>> + Send,
{
    let target_node = signing_node_hint(gateway);
    if !gate_open().await? {
        return Ok(ReconcileOutcome::Idle);
    }

    if let Err(msg) = policy.validate() {
        record_audit_if_new(
            target_node.as_deref(),
            policy,
            &policy.idempotency_key(),
            None,
            None,
            "failed",
            "failed",
            Some("macos_signing.policy_violation"),
            Some(msg),
            None,
        )
        .await?;
        return Ok(ReconcileOutcome::Idle);
    }

    let pin_key = policy.idempotency_key();
    let hub = match hub_caller(gateway).await {
        Ok(caller) => caller,
        Err(err) => {
            record_audit_if_new(
                target_node.as_deref(),
                policy,
                &pin_key,
                None,
                None,
                "failed",
                "failed",
                Some(err.code()),
                Some(&err.to_string()),
                None,
            )
            .await?;
            return Ok(ReconcileOutcome::Idle);
        }
    };

    // 1. Steady-state zero-API-call short-circuit: if this exact `(CEF_VERSION, CEF_PLATFORM)` pin
    //    is already signed, published, publicly verified, and backed by both a settled `Succeeded`
    //    Operation and verified private metadata JSON, return immediately with ZERO GitHub calls.
    if is_pin_published_and_verified(database_path, &hub.idempotency_scope, policy).await? {
        return Ok(ReconcileOutcome::Idle);
    }

    // 2. Also short-circuit if a prior publish attempt hit a terminal published-asset mismatch
    //    (fail closed without per-wake re-scanning or reuploading).
    if has_terminal_publish_failure(policy).await? {
        return Ok(ReconcileOutcome::Idle);
    }

    // 3. Scan durable SQLite idempotency slots before touching GitHub APIs or upstream CDN.
    let slot_state = scan_chromium_slots(&hub.idempotency_scope, policy, recovery).await?;
    let (signing_key, signed_op_id, signed_bytes, signed_sha256, source_commit, ci_evidence) =
        match slot_state {
            ChromiumSlotState::InProgress => return Ok(ReconcileOutcome::WaitForMiniSigning),
            ChromiumSlotState::CoolingDown {
                last_attempt,
                last_key,
                last_operation_id,
                error_code: code,
                next_retry_at,
                deadline,
            } => {
                record_recoverable_if_new(
                    target_node.as_deref(),
                    policy,
                    &last_key,
                    last_attempt,
                    recovery.max_recovery_attempts,
                    last_operation_id,
                    &code,
                    &format!(
                        "waiting until {} to retry Chromium signing after {code} on {}",
                        next_retry_at.to_rfc3339(),
                        target_node.as_deref().unwrap_or("signing node")
                    ),
                    next_retry_at,
                    None,
                )
                .await?;
                return Ok(ReconcileOutcome::RetryAfter {
                    deadline,
                    presence: snapshot_mini_presence(gateway),
                });
            }
            ChromiumSlotState::BudgetExhausted {
                last_key,
                last_operation_id,
                error_code: code,
            } => {
                record_recovery_exhausted(
                    target_node.as_deref(),
                    policy,
                    &last_key,
                    recovery.max_recovery_attempts,
                    last_operation_id,
                    &code,
                    None,
                )
                .await?;
                return Ok(ReconcileOutcome::Idle);
            }
            ChromiumSlotState::TerminalFailure {
                key,
                operation_id,
                error_code: code,
            } => {
                record_audit_if_new(
                    target_node.as_deref(),
                    policy,
                    &key,
                    None,
                    Some(operation_id),
                    "failed",
                    "failed",
                    Some(&code),
                    Some(&format!(
                        "Chromium signing operation {operation_id} settled terminally with {code}"
                    )),
                    None,
                )
                .await?;
                return Ok(ReconcileOutcome::Idle);
            }
            ChromiumSlotState::AlreadySigned { key, operation } => {
                // Missing-upload crash recovery: load and cryptographically verify the retained
                // signed ZIP from private disk storage with ZERO upstream download and ZERO mini
                // dispatch!
                let db_owned = database_path.to_path_buf();
                let policy_clone = policy.clone();
                let op_clone = (*operation).clone();
                let loaded = tokio::task::spawn_blocking(move || {
                    load_verified_retained_chromium_zip(&db_owned, &policy_clone, &op_clone)
                })
                .await
                .map_err(|err| {
                    laravel::Error::msg(format!("load retained Chromium ZIP task: {err}"))
                })?;
                match loaded {
                    Ok((bytes, sha256, commit)) => (key, operation.id, bytes, sha256, commit, None),
                    Err(err) => {
                        record_audit_if_new(
                            target_node.as_deref(),
                            policy,
                            &key,
                            None,
                            Some(operation.id),
                            "failed",
                            "failed",
                            Some(err.code()),
                            Some(&err.to_string()),
                            None,
                        )
                        .await?;
                        return Ok(ReconcileOutcome::Idle);
                    }
                }
            }
            ChromiumSlotState::InterruptedRetained { key, source_commit } => {
                // Core's `recover_interrupted_retained` path: stage verified upstream tarball and
                // call `sign_artifact_retained_with_timeouts` with the SAME key so core promotes
                // the committed retained output without re-dispatching to the signing node.
                let (storage_root, staging_root) =
                    match prepare_private_roots(database_path).await? {
                        Ok(roots) => roots,
                        Err(err) => {
                            record_audit_if_new(
                                target_node.as_deref(),
                                policy,
                                &key,
                                None,
                                None,
                                "failed",
                                "failed",
                                Some(err.code()),
                                Some(&err.to_string()),
                                None,
                            )
                            .await?;
                            return Ok(ReconcileOutcome::Idle);
                        }
                    };
                let downloaded = match download_upstream(&staging_root).await {
                    Ok(dl) => dl,
                    Err(UpstreamDownloadError::Unavailable(msg)) => {
                        tracing::warn!(
                            cef_version = %policy.cef_version,
                            %msg,
                            "transient failure downloading pinned upstream CEF archive for interrupted-retained recovery"
                        );
                        return Ok(ReconcileOutcome::RetryAfter {
                            deadline: Instant::now() + recovery.delay_for_retry(1),
                            presence: snapshot_mini_presence(gateway),
                        });
                    }
                    Err(UpstreamDownloadError::Integrity { code, message }) => {
                        record_audit_if_new(
                            target_node.as_deref(),
                            policy,
                            &key,
                            None,
                            None,
                            "failed",
                            "failed",
                            Some(code),
                            Some(&message),
                            None,
                        )
                        .await?;
                        return Ok(ReconcileOutcome::Idle);
                    }
                };
                let req = match build_release(source_commit.clone()).and_then(|rel| {
                    SignArtifactRequest::new(ApprovedArtifact::Chromium(rel), key.clone())
                }) {
                    Ok(req) => req,
                    Err(err) => {
                        record_audit_if_new(
                            target_node.as_deref(),
                            policy,
                            &key,
                            None,
                            None,
                            "failed",
                            "failed",
                            Some(err.code()),
                            Some(&err.to_string()),
                            None,
                        )
                        .await?;
                        return Ok(ReconcileOutcome::Idle);
                    }
                };
                let file = match tokio::fs::File::open(downloaded.file.path()).await {
                    Ok(f) => f,
                    Err(err) => {
                        return Err(laravel::Error::msg(format!(
                            "reopen staged upstream Chromium tarball: {err}"
                        )));
                    }
                };
                match sign_artifact_retained_with_timeouts(
                    gateway,
                    &hub,
                    req,
                    file,
                    &storage_root,
                    timeouts,
                )
                .await
                {
                    Ok(retained) => {
                        let sha = retained.signed.sha256().clone();
                        let bytes_len = retained.signed.bytes();
                        let op_id = retained.signed.operation.id;
                        let cef_revision = format!("{}/{}", policy.cef_version, policy.platform);
                        crate::gateway_release::release_storage::publish_and_prune_after_signing(
                            &storage_root,
                            orbit_hub_core::release_storage::ArtifactKey::macos_chromium(),
                            &cef_revision,
                            &policy.asset_name,
                            &retained.retained.artifact,
                            sha.as_str(),
                            bytes_len,
                            op_id,
                            json!({
                                "cef_version": policy.cef_version,
                                "platform": policy.platform,
                                "source_commit": source_commit,
                            }),
                        )
                        .await;
                        let bytes = retained.signed.archive;
                        drop(downloaded);
                        (key, op_id, bytes, sha, source_commit, None)
                    }
                    Err(err) => {
                        record_audit_if_new(
                            target_node.as_deref(),
                            policy,
                            &key,
                            None,
                            None,
                            "failed",
                            "failed",
                            Some(err.code()),
                            Some(&err.to_string()),
                            None,
                        )
                        .await?;
                        return Ok(ReconcileOutcome::Idle);
                    }
                }
            }
            ChromiumSlotState::Fresh | ChromiumSlotState::ReadyForRecovery { .. } => {
                let attempt = match slot_state {
                    ChromiumSlotState::Fresh => 0,
                    ChromiumSlotState::ReadyForRecovery { next_attempt } => next_attempt,
                    _ => unreachable!(),
                };
                let key = slot_idempotency_key(policy, attempt);

                // Inspect CI marker on `refs/heads/main`.
                let inspection = match inspect_ci().await {
                    Ok(insp) => insp,
                    Err(err) => {
                        tracing::warn!(%err, "could not inspect Chromium CI marker on main");
                        return Ok(ReconcileOutcome::Idle);
                    }
                };
                let candidate = match &inspection.discovery {
                    ChromiumDiscovery::None => return Ok(ReconcileOutcome::Idle),
                    ChromiumDiscovery::Rejected(err) => {
                        record_rejection_if_new(target_node.as_deref(), policy, err).await?;
                        return Ok(ReconcileOutcome::Idle);
                    }
                    ChromiumDiscovery::Candidate(cand) => cand.clone(),
                };

                // Check fresh-heartbeat signing node readiness BEFORE downloading 135 MiB upstream or
                // spending a signing key!
                let presence = snapshot_mini_presence(gateway);
                match check_chromium_mini_ready(
                    gateway,
                    target_agent_sha,
                    &inspection,
                    &candidate.source_commit,
                )
                .await?
                {
                    SigningFleetReadiness::Ready => {}
                    SigningFleetReadiness::BusyNode => {
                        return Ok(ReconcileOutcome::WaitForMiniNode);
                    }
                    SigningFleetReadiness::BusySigning => {
                        return Ok(ReconcileOutcome::WaitForMiniSigning);
                    }
                    SigningFleetReadiness::WaitForPresence { code, message } => {
                        tracing::info!(
                            cef_version = %policy.cef_version,
                            commit = %candidate.source_commit,
                            error_code = code,
                            %message,
                            "deferring automatic Chromium signing until signing node runs deployed policy"
                        );
                        record_audit_if_new(
                            target_node.as_deref(),
                            policy,
                            &key,
                            Some(&candidate),
                            None,
                            "transient",
                            "failed",
                            Some(code),
                            Some(&message),
                            None,
                        )
                        .await?;
                        return Ok(ReconcileOutcome::WaitForMiniPresence(presence));
                    }
                    SigningFleetReadiness::NotConfigured { code, message } => {
                        record_audit_if_new(
                            target_node.as_deref(),
                            policy,
                            &key,
                            Some(&candidate),
                            None,
                            "transient",
                            "failed",
                            Some(code),
                            Some(&message),
                            None,
                        )
                        .await?;
                        return Ok(ReconcileOutcome::Idle);
                    }
                }

                // Prepare ancestor-verified private 0700 retention & staging directories.
                let (storage_root, staging_root) =
                    match prepare_private_roots(database_path).await? {
                        Ok(roots) => roots,
                        Err(err) => {
                            record_audit_if_new(
                                target_node.as_deref(),
                                policy,
                                &key,
                                Some(&candidate),
                                None,
                                "failed",
                                "failed",
                                Some(err.code()),
                                Some(&err.to_string()),
                                None,
                            )
                            .await?;
                            return Ok(ReconcileOutcome::Idle);
                        }
                    };

                // Download pinned upstream `.tar.bz2` directly from fixed CEF CDN URL.
                let downloaded = match download_upstream(&staging_root).await {
                    Ok(dl) => dl,
                    Err(UpstreamDownloadError::Unavailable(msg)) => {
                        tracing::warn!(
                            cef_version = %policy.cef_version,
                            %msg,
                            "transient failure downloading pinned upstream CEF archive"
                        );
                        record_audit_if_new(
                            target_node.as_deref(),
                            policy,
                            &key,
                            Some(&candidate),
                            None,
                            "transient",
                            "failed",
                            Some("macos_signing.input_unavailable"),
                            Some(&msg),
                            None,
                        )
                        .await?;
                        return Ok(ReconcileOutcome::RetryAfter {
                            deadline: Instant::now() + recovery.delay_for_retry(1),
                            presence: snapshot_mini_presence(gateway),
                        });
                    }
                    Err(UpstreamDownloadError::Integrity { code, message }) => {
                        record_audit_if_new(
                            target_node.as_deref(),
                            policy,
                            &key,
                            Some(&candidate),
                            None,
                            "failed",
                            "failed",
                            Some(code),
                            Some(&message),
                            None,
                        )
                        .await?;
                        return Ok(ReconcileOutcome::Idle);
                    }
                };

                // Fence right before Hub signing dispatch.
                if !gate_open().await? {
                    return Ok(ReconcileOutcome::Idle);
                }

                let req = match build_release(candidate.source_commit.clone()).and_then(|rel| {
                    SignArtifactRequest::new(ApprovedArtifact::Chromium(rel), key.clone())
                }) {
                    Ok(req) => req,
                    Err(err) => {
                        record_audit_if_new(
                            target_node.as_deref(),
                            policy,
                            &key,
                            Some(&candidate),
                            None,
                            "failed",
                            "failed",
                            Some(err.code()),
                            Some(&err.to_string()),
                            None,
                        )
                        .await?;
                        return Ok(ReconcileOutcome::Idle);
                    }
                };

                let file = match tokio::fs::File::open(downloaded.file.path()).await {
                    Ok(f) => f,
                    Err(err) => {
                        return Err(laravel::Error::msg(format!(
                            "open staged upstream Chromium tarball: {err}"
                        )));
                    }
                };

                match sign_artifact_retained_with_timeouts(
                    gateway,
                    &hub,
                    req,
                    file,
                    &storage_root,
                    timeouts,
                )
                .await
                {
                    Ok(retained) => {
                        drop(downloaded);
                        let expected_package_root =
                            format!("conn-cef-{}-{}", policy.cef_version, policy.platform);
                        let receipt_ok =
                            retained.signed.chromium_receipt().is_some_and(|receipt| {
                                receipt.cef_version == policy.cef_version
                                    && receipt.platform == policy.platform
                                    && receipt.package_root_name == expected_package_root
                                    && receipt.framework_name == CEF_FRAMEWORK_NAME
                                    && receipt.identifier == CEF_FRAMEWORK_IDENTIFIER
                                    && constant_time_eq(
                                        receipt.upstream_sha256.as_str().as_bytes(),
                                        policy.upstream_sha256.as_bytes(),
                                    )
                            });
                        if !receipt_ok {
                            record_audit_if_new(
                                Some(retained.signed.operation.node.as_str()),
                                policy,
                                &key,
                                Some(&candidate),
                                Some(retained.signed.operation.id),
                                "failed",
                                "failed",
                                Some(error_code::BAD_RECEIPT),
                                Some("Chromium signing receipt disagreed with pinned version, arch, or package root"),
                                None,
                            )
                            .await?;
                            return Ok(ReconcileOutcome::Idle);
                        }
                        let outcome_label = match retained.outcome {
                            RetainedOutcome::Signed => "signed",
                            RetainedOutcome::Replayed => "replayed",
                        };
                        let sha = retained.signed.sha256().clone();
                        let bytes_len = retained.signed.bytes();
                        let op_id = retained.signed.operation.id;
                        record_signed_event(
                            Some(retained.signed.operation.node.as_str()),
                            policy,
                            &key,
                            Some(&candidate),
                            op_id,
                            outcome_label,
                            &sha,
                            bytes_len,
                            &retained.retained.artifact,
                        )
                        .await?;
                        let cef_revision = format!("{}/{}", policy.cef_version, policy.platform);
                        crate::gateway_release::release_storage::publish_and_prune_after_signing(
                            &storage_root,
                            orbit_hub_core::release_storage::ArtifactKey::macos_chromium(),
                            &cef_revision,
                            &policy.asset_name,
                            &retained.retained.artifact,
                            sha.as_str(),
                            bytes_len,
                            op_id,
                            json!({
                                "cef_version": policy.cef_version,
                                "platform": policy.platform,
                                "source_commit": candidate.source_commit,
                            }),
                        )
                        .await;
                        (
                            key,
                            op_id,
                            retained.signed.archive,
                            sha,
                            candidate.source_commit.clone(),
                            Some(candidate),
                        )
                    }
                    Err(SignError::Busy(_)) | Err(SignError::InProgress { .. }) => {
                        return Ok(ReconcileOutcome::WaitForMiniSigning);
                    }
                    Err(err @ SignError::NodeUnavailable { .. }) => {
                        let presence = snapshot_mini_presence(gateway);
                        record_audit_if_new(
                            target_node.as_deref(),
                            policy,
                            &key,
                            Some(&candidate),
                            None,
                            "transient",
                            "failed",
                            Some(err.code()),
                            Some(&err.to_string()),
                            None,
                        )
                        .await?;
                        return Ok(ReconcileOutcome::WaitForMiniPresence(presence));
                    }
                    Err(SignError::OperationFailed {
                        operation,
                        code,
                        message,
                    }) if is_recoverable_environment_error(Some(code.as_str())) => {
                        let next_attempt = attempt.saturating_add(1);
                        if next_attempt <= recovery.max_recovery_attempts {
                            let delay = recovery.delay_for_retry(next_attempt);
                            let base_time = operation.finished_at.unwrap_or_else(Utc::now);
                            let next_retry_at = base_time + chrono_duration(delay);
                            let remaining = (next_retry_at - Utc::now())
                                .to_std()
                                .unwrap_or(Duration::from_millis(1));
                            record_recoverable_if_new(
                                Some(operation.node.as_str()),
                                policy,
                                &key,
                                attempt,
                                recovery.max_recovery_attempts,
                                operation.id,
                                &code,
                                &message,
                                next_retry_at,
                                Some(&candidate),
                            )
                            .await?;
                            return Ok(ReconcileOutcome::RetryAfter {
                                deadline: Instant::now() + remaining,
                                presence: snapshot_mini_presence(gateway),
                            });
                        }
                        record_recovery_exhausted(
                            Some(operation.node.as_str()),
                            policy,
                            &key,
                            recovery.max_recovery_attempts,
                            operation.id,
                            &code,
                            Some(&candidate),
                        )
                        .await?;
                        return Ok(ReconcileOutcome::Idle);
                    }
                    Err(err) => {
                        let op_id = match &err {
                            SignError::OperationFailed { operation, .. }
                            | SignError::ArtifactNotRetained { operation, .. }
                            | SignError::BinaryArtifactNotRetained { operation, .. }
                            | SignError::ChromiumArtifactNotRetained { operation, .. } => {
                                Some(operation.id)
                            }
                            SignError::InProgress { operation_id, .. } => *operation_id,
                            _ => None,
                        };
                        record_audit_if_new(
                            target_node.as_deref(),
                            policy,
                            &key,
                            Some(&candidate),
                            op_id,
                            "failed",
                            "failed",
                            Some(err.code()),
                            Some(&err.to_string()),
                            None,
                        )
                        .await?;
                        return Ok(ReconcileOutcome::Idle);
                    }
                }
            }
        };

    // 4. Fence right before GitHub release inspection / narrow publication.
    if !gate_open().await? {
        return Ok(ReconcileOutcome::Idle);
    }

    let signed_len = signed_bytes.len() as u64;

    // 5. Inspect dedicated release tag (`CEF_RELEASE_TAG`) with read-only token first.
    //    NEVER overwrite or reupload an existing uploaded asset!
    let needs_publish = match inspect_release().await {
        Ok(ExistingChromiumRelease::AssetPresent { .. }) => false,
        Ok(
            ExistingChromiumRelease::MissingRelease
            | ExistingChromiumRelease::MissingAsset { .. }
            | ExistingChromiumRelease::StaleStarterAsset { .. },
        ) => true,
        Ok(ExistingChromiumRelease::PendingStarterAsset { asset_id, .. }) => {
            let msg = format!(
                "Chromium release asset {asset_id} is in fresh starter state (possible concurrent upload); scheduling transient retry"
            );
            record_audit_if_new(
                target_node.as_deref(),
                policy,
                &signing_key,
                ci_evidence.as_ref(),
                Some(signed_op_id),
                "transient",
                "failed",
                Some("macos_signing.publish_unavailable"),
                Some(&msg),
                Some((&signed_sha256, signed_len)),
            )
            .await?;
            return Ok(ReconcileOutcome::RetryAfter {
                deadline: Instant::now() + recovery.delay_for_retry(1),
                presence: snapshot_mini_presence(gateway),
            });
        }
        Err(ChromiumPublishError::Unavailable(msg)) => {
            record_audit_if_new(
                target_node.as_deref(),
                policy,
                &signing_key,
                ci_evidence.as_ref(),
                Some(signed_op_id),
                "transient",
                "failed",
                Some("macos_signing.publish_unavailable"),
                Some(&msg),
                Some((&signed_sha256, signed_len)),
            )
            .await?;
            return Ok(ReconcileOutcome::RetryAfter {
                deadline: Instant::now() + recovery.delay_for_retry(1),
                presence: snapshot_mini_presence(gateway),
            });
        }
        Err(err) => {
            record_audit_if_new(
                target_node.as_deref(),
                policy,
                &signing_key,
                ci_evidence.as_ref(),
                Some(signed_op_id),
                "failed",
                "failed",
                Some(err.code()),
                Some(&err.to_string()),
                Some((&signed_sha256, signed_len)),
            )
            .await?;
            return Ok(ReconcileOutcome::Idle);
        }
    };

    if needs_publish {
        match publish_release(source_commit.clone(), signed_bytes).await {
            Ok(_) => {}
            Err(ChromiumPublishError::Unavailable(msg)) => {
                tracing::warn!(
                    cef_version = %policy.cef_version,
                    tag = %policy.release_tag,
                    %msg,
                    "transient error publishing signed Chromium runtime; will recover from retained bytes"
                );
                record_audit_if_new(
                    target_node.as_deref(),
                    policy,
                    &signing_key,
                    ci_evidence.as_ref(),
                    Some(signed_op_id),
                    "transient",
                    "failed",
                    Some("macos_signing.publish_unavailable"),
                    Some(&msg),
                    Some((&signed_sha256, signed_len)),
                )
                .await?;
                return Ok(ReconcileOutcome::RetryAfter {
                    deadline: Instant::now() + recovery.delay_for_retry(1),
                    presence: snapshot_mini_presence(gateway),
                });
            }
            Err(err) => {
                record_audit_if_new(
                    target_node.as_deref(),
                    policy,
                    &signing_key,
                    ci_evidence.as_ref(),
                    Some(signed_op_id),
                    "failed",
                    "failed",
                    Some(err.code()),
                    Some(&err.to_string()),
                    Some((&signed_sha256, signed_len)),
                )
                .await?;
                return Ok(ReconcileOutcome::Idle);
            }
        }
    }

    // 6. ALWAYS verify the public unauthenticated GitHub download byte-for-byte against our
    //    verified retained signed ZIP BEFORE persisting the trusted digest!
    match verify_public(signed_sha256.clone(), signed_len).await {
        Ok(()) => {}
        Err(ChromiumPublishError::Unavailable(msg)) => {
            record_audit_if_new(
                target_node.as_deref(),
                policy,
                &signing_key,
                ci_evidence.as_ref(),
                Some(signed_op_id),
                "transient",
                "failed",
                Some("macos_signing.publish_unavailable"),
                Some(&msg),
                Some((&signed_sha256, signed_len)),
            )
            .await?;
            return Ok(ReconcileOutcome::RetryAfter {
                deadline: Instant::now() + recovery.delay_for_retry(1),
                presence: snapshot_mini_presence(gateway),
            });
        }
        Err(err) => {
            // Mismatching GitHub bytes fail closed — NEVER overwrite, NEVER persist as trusted!
            tracing::error!(
                cef_version = %policy.cef_version,
                tag = %policy.release_tag,
                asset = %policy.asset_name,
                error_code = err.code(),
                %err,
                "public Chromium release download failed verification; failing closed"
            );
            record_audit_if_new(
                target_node.as_deref(),
                policy,
                &signing_key,
                ci_evidence.as_ref(),
                Some(signed_op_id),
                "failed",
                "failed",
                Some(err.code()),
                Some(&err.to_string()),
                Some((&signed_sha256, signed_len)),
            )
            .await?;
            return Ok(ReconcileOutcome::Idle);
        }
    }

    // 7. Persist verified trusted digest in private metadata JSON + `activities` for consumer use.
    let metadata = VerifiedChromiumMetadata {
        schema: METADATA_SCHEMA_VERSION,
        cef_version: policy.cef_version.clone(),
        platform: policy.platform.clone(),
        pin_key: policy.idempotency_key(),
        upstream_sha256: policy.upstream_sha256.clone(),
        upstream_bytes: policy.upstream_bytes,
        release_tag: policy.release_tag.clone(),
        asset_name: policy.asset_name.clone(),
        public_url: policy.public_download_url(),
        signed_sha256: signed_sha256.as_str().to_owned(),
        signed_bytes: signed_len,
        operation_id: signed_op_id,
        source_commit,
        verified_at: Utc::now(),
    };
    let db_owned = database_path.to_path_buf();
    let policy_owned = policy.clone();
    let meta_owned = metadata.clone();
    let meta_written = tokio::task::spawn_blocking(move || {
        write_verified_chromium_metadata(&db_owned, &policy_owned, &meta_owned)
    })
    .await
    .map_err(|err| laravel::Error::msg(format!("write Chromium metadata task: {err}")))?;
    let meta_file = match meta_written {
        Ok(path) => path,
        Err(err) => {
            record_audit_if_new(
                target_node.as_deref(),
                policy,
                &signing_key,
                ci_evidence.as_ref(),
                Some(signed_op_id),
                "failed",
                "failed",
                Some(err.code()),
                Some(&err.to_string()),
                Some((&signed_sha256, signed_len)),
            )
            .await?;
            return Ok(ReconcileOutcome::Idle);
        }
    };

    record_published_success(
        target_node.as_deref(),
        policy,
        &signing_key,
        ci_evidence.as_ref(),
        &metadata,
        &meta_file,
    )
    .await?;
    Ok(ReconcileOutcome::Idle)
}

async fn prepare_private_roots(
    database_path: &Path,
) -> db::Result<Result<(PathBuf, PathBuf), SignError>> {
    let storage_root = match retention_storage_root(database_path) {
        Ok(root) => root,
        Err(err) => return Ok(Err(err)),
    };
    let staging_root = match staging_storage_root(database_path) {
        Ok(root) => root,
        Err(err) => return Ok(Err(err)),
    };
    let res = tokio::task::spawn_blocking({
        let storage_root = storage_root.clone();
        let staging_root = staging_root.clone();
        move || {
            ensure_protected_private_dir(&storage_root)?;
            ensure_protected_private_dir(&staging_root)?;
            Ok::<_, SignError>((storage_root, staging_root))
        }
    })
    .await
    .map_err(|err| laravel::Error::msg(format!("prepare Chromium private dirs: {err}")))?;
    Ok(res)
}

/// Hub-local verified published Chromium (CEF) runtime state consumed by Commander Desktop signing
/// with zero fresh CEF network traffic on an unchanged pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PublishedCefRuntime {
    /// No publicly verified published Chromium record exists yet for the compiled-in CEF pin.
    Missing,
    /// Private metadata JSON, SQLite `published` activity, and the settled `Succeeded` retained
    /// Chromium signing Operation receipt all match and pass static `SignedCefRuntimeBinding`
    /// invariants.
    Verified(SignedCefRuntimeBinding),
    /// Transient local filesystem or I/O error prevented reading the private metadata; retryable
    /// with bounded pre-admission backoff without falsely marking the artifact failed.
    Unavailable { code: &'static str, message: String },
    /// Stored metadata or Operation receipt is corrupted, tampered, or inconsistent; fail closed!
    Invalid { code: &'static str, message: String },
}

/// Resolves Commander's approved [`SignedCefRuntimeBinding`] strictly from local private Hub state
/// (zero network calls):
///
/// 1. Private `0600` metadata `<ORBIT_DB_dir>/macos-signing-retained/chromium-<pin_hash>.json`
///    matching the compiled-in `CEF_*` policy.
/// 2. SQLite `activities` `outcome = 'published'` row confirming unauthenticated public GitHub
///    download verification succeeded for that exact `(operation_id, signed_sha256, signed_bytes)`.
/// 3. Settled `Status::Succeeded` retained Chromium `Operation` referenced by a valid
///    `auto:chromium:<pin_hash>` (or `:r{k}`) idempotency slot under `caller_scope`, whose
///    `ChromiumSignReceipt` matches `version`, `platform`, configured `team_id`, input
///    `upstream_sha256`/`upstream_bytes`, and output `sha256`/`bytes`.
pub(crate) async fn resolve_verified_published_cef_binding(
    database_path: &Path,
    caller_scope: &str,
    policy: &ChromiumPinPolicy,
) -> db::Result<PublishedCefRuntime> {
    let db_owned = database_path.to_path_buf();
    let policy_owned = policy.clone();
    let meta_result = tokio::task::spawn_blocking(move || {
        read_verified_chromium_metadata(&db_owned, &policy_owned)
    })
    .await
    .map_err(|err| laravel::Error::msg(format!("read Chromium metadata task: {err}")))?;

    let meta = match meta_result {
        Ok(Some(meta)) => meta,
        Ok(None) => return Ok(PublishedCefRuntime::Missing),
        Err(SignError::TransferFailed {
            code: code @ (error_code::OUTPUT_UNAVAILABLE | error_code::OUTPUT_FAILED),
            message,
        }) => {
            return Ok(PublishedCefRuntime::Unavailable {
                code,
                message: format!(
                    "private published Chromium metadata temporarily unavailable: {message}"
                ),
            });
        }
        Err(err) => {
            return Ok(PublishedCefRuntime::Invalid {
                code: error_code::OUTPUT_MISMATCH,
                message: format!("private published Chromium metadata invalid: {err}"),
            });
        }
    };

    let pin_key = policy.idempotency_key();
    let row = db::sql(
        "SELECT operation_id,
                json_extract(properties, '$.idempotency_key'),
                json_extract(properties, '$.signed_sha256'),
                json_extract(properties, '$.signed_bytes')
         FROM activities
         WHERE command IN (?1, 'gateway:' || substr(?1, 5))
           AND target_type = 'macos_signing'
           AND target_id = ?2
           AND json_extract(properties, '$.outcome') = 'published'
           AND json_extract(properties, '$.cef_version') = ?3
           AND json_extract(properties, '$.platform') = ?4
           AND json_extract(properties, '$.release_tag') = ?5
           AND json_extract(properties, '$.asset_name') = ?6
           AND json_extract(properties, '$.public_url') = ?7
         ORDER BY id DESC
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&pin_key)
    .bind(&policy.cef_version)
    .bind(&policy.platform)
    .bind(&policy.release_tag)
    .bind(&policy.asset_name)
    .bind(policy.public_download_url())
    .select_one()
    .await?;

    let Some(row) = row else {
        return Ok(PublishedCefRuntime::Missing);
    };
    let op_id_str: Option<String> = row.try_get(0)?;
    let recorded_key: Option<String> = row.try_get(1)?;
    let recorded_sha: Option<String> = row.try_get(2)?;
    let recorded_bytes: Option<i64> = row.try_get(3)?;
    let (Some(op_id_str), Some(recorded_key), Some(recorded_sha), Some(recorded_bytes)) =
        (op_id_str, recorded_key, recorded_sha, recorded_bytes)
    else {
        return Ok(PublishedCefRuntime::Invalid {
            code: error_code::OUTPUT_MISMATCH,
            message: "published Chromium activity row is missing required binding fields".into(),
        });
    };
    let Ok(op_id) = Uuid::parse_str(&op_id_str) else {
        return Ok(PublishedCefRuntime::Invalid {
            code: error_code::OUTPUT_MISMATCH,
            message: "published Chromium activity row has invalid operation_id".into(),
        });
    };
    let recorded_bytes = u64::try_from(recorded_bytes).unwrap_or(0);
    if op_id != meta.operation_id
        || !constant_time_eq(recorded_sha.as_bytes(), meta.signed_sha256.as_bytes())
        || recorded_bytes != meta.signed_bytes
    {
        return Ok(PublishedCefRuntime::Invalid {
            code: error_code::OUTPUT_MISMATCH,
            message:
                "private Chromium metadata disagreed with SQLite publicly verified published record"
                    .into(),
        });
    }

    let valid_slot = (0..=DEFAULT_MAX_RECOVERY_ATTEMPTS)
        .any(|attempt| slot_idempotency_key(policy, attempt) == recorded_key);
    if !valid_slot {
        return Ok(PublishedCefRuntime::Invalid {
            code: error_code::POLICY_VIOLATION,
            message: format!(
                "published Chromium key {recorded_key:?} does not belong to compiled-in CEF pin"
            ),
        });
    }

    let Some(rec) = idb::find(caller_scope, action::MACOS_APP_SIGN, &recorded_key).await? else {
        return Ok(PublishedCefRuntime::Invalid {
            code: error_code::OUTPUT_MISMATCH,
            message: "published Chromium idempotency record missing from SQLite".into(),
        });
    };
    if rec.operation_id != meta.operation_id {
        return Ok(PublishedCefRuntime::Invalid {
            code: error_code::OUTPUT_MISMATCH,
            message: "published Chromium idempotency key points to a different Operation".into(),
        });
    }

    let Some(op) = db::get_operation(meta.operation_id).await? else {
        return Ok(PublishedCefRuntime::Invalid {
            code: error_code::OUTPUT_MISMATCH,
            message: format!("settled Chromium operation {} not found", meta.operation_id),
        });
    };
    if op.status != Status::Succeeded {
        return Ok(PublishedCefRuntime::Invalid {
            code: error_code::OUTPUT_MISMATCH,
            message: format!(
                "Chromium operation {} is not succeeded (status={:?})",
                op.id, op.status
            ),
        });
    }

    let expected_policy_id = ChromiumTarget::CefFrameworkArm64.policy().id;
    let input_ok = op.input.get("policy").and_then(Value::as_str) == Some(expected_policy_id)
        && op.input.get("retained").and_then(Value::as_bool) == Some(true)
        && op
            .input
            .get("input")
            .and_then(|v| v.get("sha256"))
            .and_then(Value::as_str)
            .is_some_and(|s| constant_time_eq(s.as_bytes(), policy.upstream_sha256.as_bytes()))
        && op
            .input
            .get("input")
            .and_then(|v| v.get("bytes"))
            .and_then(Value::as_u64)
            == Some(policy.upstream_bytes);
    if !input_ok {
        return Ok(PublishedCefRuntime::Invalid {
            code: error_code::OUTPUT_MISMATCH,
            message: format!(
                "settled Chromium operation {} input did not match retained compiled-in CEF upstream pin",
                op.id
            ),
        });
    }

    let Some(result) = op.result.as_ref() else {
        return Ok(PublishedCefRuntime::Invalid {
            code: error_code::BAD_RECEIPT,
            message: format!("settled Chromium operation {} missing result", op.id),
        });
    };
    if result.get("retained").and_then(Value::as_bool) != Some(true) {
        return Ok(PublishedCefRuntime::Invalid {
            code: error_code::ARTIFACT_NOT_RETAINED,
            message: format!(
                "settled Chromium operation {} was not durably retained",
                op.id
            ),
        });
    }
    let result_summary_ok = result.get("policy").and_then(Value::as_str)
        == Some(expected_policy_id)
        && result
            .get("input_sha256")
            .and_then(Value::as_str)
            .is_some_and(|s| constant_time_eq(s.as_bytes(), policy.upstream_sha256.as_bytes()))
        && result.get("input_bytes").and_then(Value::as_u64) == Some(policy.upstream_bytes);
    if !result_summary_ok {
        return Ok(PublishedCefRuntime::Invalid {
            code: error_code::OUTPUT_MISMATCH,
            message: format!(
                "settled Chromium operation {} result summary did not match compiled-in CEF upstream pin",
                op.id
            ),
        });
    }
    let Some(receipt_val) = result.get("receipt") else {
        return Ok(PublishedCefRuntime::Invalid {
            code: error_code::BAD_RECEIPT,
            message: format!("settled Chromium operation {} missing receipt", op.id),
        });
    };
    let receipt: ChromiumSignReceipt = match serde_json::from_value(receipt_val.clone()) {
        Ok(receipt) => receipt,
        Err(err) => {
            return Ok(PublishedCefRuntime::Invalid {
                code: error_code::BAD_RECEIPT,
                message: format!(
                    "settled Chromium operation {} receipt failed to decode: {err}",
                    op.id
                ),
            });
        }
    };

    let env_team_id = match configured_apple_team_id() {
        Ok(team_id) => team_id,
        Err(message) => {
            return Ok(PublishedCefRuntime::Invalid {
                code: error_code::POLICY_VIOLATION,
                message,
            });
        }
    };
    let input_team_id = op.input.get("team_id").and_then(Value::as_str);
    let team_id_ok = is_valid_apple_team_id(&receipt.team_id)
        && env_team_id
            .as_deref()
            .is_none_or(|expected| receipt.team_id == expected)
        && input_team_id.is_none_or(|expected| receipt.team_id == expected);

    let expected_package_root = format!("conn-cef-{}-{}", policy.cef_version, policy.platform);
    let receipt_ok = receipt.chromium == ApprovedChromium::CefFrameworkArm64
        && receipt.cef_version == policy.cef_version
        && receipt.cef_version == meta.cef_version
        && receipt.platform == policy.platform
        && receipt.platform == meta.platform
        && team_id_ok
        && receipt.package_root_name == expected_package_root
        && receipt.framework_name == CEF_FRAMEWORK_NAME
        && receipt.identifier == CEF_FRAMEWORK_IDENTIFIER
        && constant_time_eq(
            receipt.upstream_sha256.as_str().as_bytes(),
            policy.upstream_sha256.as_bytes(),
        )
        && constant_time_eq(
            receipt.sha256.as_str().as_bytes(),
            meta.signed_sha256.as_bytes(),
        )
        && receipt.bytes == meta.signed_bytes;
    if !receipt_ok {
        return Ok(PublishedCefRuntime::Invalid {
            code: error_code::OUTPUT_MISMATCH,
            message: format!(
                "settled Chromium operation {} receipt disagreed with published metadata or team/version/platform/input/output policy",
                op.id
            ),
        });
    }

    match SignedCefRuntimeBinding::new(
        receipt.cef_version,
        receipt.platform,
        receipt.sha256,
        receipt.bytes,
    ) {
        Ok(binding) => Ok(PublishedCefRuntime::Verified(binding)),
        Err(message) => Ok(PublishedCefRuntime::Invalid {
            code: error_code::POLICY_VIOLATION,
            message,
        }),
    }
}

async fn is_pin_published_and_verified(
    database_path: &Path,
    caller_scope: &str,
    policy: &ChromiumPinPolicy,
) -> db::Result<bool> {
    let pin_key = policy.idempotency_key();
    let row = db::sql(
        "SELECT operation_id,
                json_extract(properties, '$.idempotency_key'),
                json_extract(properties, '$.signed_sha256'),
                json_extract(properties, '$.signed_bytes')
         FROM activities
         WHERE command IN (?1, 'gateway:' || substr(?1, 5))
           AND target_type = 'macos_signing'
           AND target_id = ?2
           AND json_extract(properties, '$.outcome') = 'published'
           AND json_extract(properties, '$.cef_version') = ?3
           AND json_extract(properties, '$.platform') = ?4
           AND json_extract(properties, '$.release_tag') = ?5
           AND json_extract(properties, '$.asset_name') = ?6
           AND json_extract(properties, '$.public_url') = ?7
         ORDER BY id DESC
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&pin_key)
    .bind(&policy.cef_version)
    .bind(&policy.platform)
    .bind(&policy.release_tag)
    .bind(&policy.asset_name)
    .bind(policy.public_download_url())
    .select_one()
    .await?;

    let Some(row) = row else {
        return Ok(false);
    };
    let op_id_str: Option<String> = row.try_get(0)?;
    let recorded_key: Option<String> = row.try_get(1)?;
    let recorded_sha: Option<String> = row.try_get(2)?;
    let recorded_bytes: Option<i64> = row.try_get(3)?;
    let (Some(op_id_str), Some(recorded_key), Some(recorded_sha), Some(recorded_bytes)) =
        (op_id_str, recorded_key, recorded_sha, recorded_bytes)
    else {
        return Ok(false);
    };
    let Ok(op_id) = Uuid::parse_str(&op_id_str) else {
        return Ok(false);
    };
    let Some(rec) = idb::find(caller_scope, action::MACOS_APP_SIGN, &recorded_key).await? else {
        return Ok(false);
    };
    if rec.operation_id != op_id {
        return Ok(false);
    }
    let Some(op) = db::get_operation(op_id).await? else {
        return Ok(false);
    };
    if op.status != Status::Succeeded {
        return Ok(false);
    }

    let db_owned = database_path.to_path_buf();
    let policy_owned = policy.clone();
    let meta = tokio::task::spawn_blocking(move || {
        read_verified_chromium_metadata(&db_owned, &policy_owned)
    })
    .await
    .map_err(|err| laravel::Error::msg(format!("verify Chromium metadata task: {err}")))?;
    match meta {
        Ok(Some(meta)) => Ok(meta.operation_id == op_id
            && meta.signed_sha256 == recorded_sha
            && meta.signed_bytes == u64::try_from(recorded_bytes).unwrap_or(0)),
        _ => Ok(false),
    }
}

async fn has_terminal_publish_failure(policy: &ChromiumPinPolicy) -> db::Result<bool> {
    let pin_key = policy.idempotency_key();
    let existing: Option<i64> = db::sql(
        "SELECT 1 FROM activities
         WHERE command IN (?1, 'gateway:' || substr(?1, 5))
           AND target_type = 'macos_signing'
           AND target_id = ?2
           AND json_extract(properties, '$.outcome') = 'failed'
           AND error_code = 'macos_signing.published_asset_mismatch'
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&pin_key)
    .scalar()
    .await?;
    Ok(existing.is_some())
}

fn chromium_properties(
    policy: &ChromiumPinPolicy,
    key: &str,
    ci: Option<&VerifiedChromiumRelease>,
    outcome: &str,
    signed: Option<(&Sha256Hex, u64)>,
) -> Value {
    json!({
        "product": "chromium-runtime",
        "cef_version": policy.cef_version,
        "platform": policy.platform,
        "pin_key": policy.idempotency_key(),
        "idempotency_key": key,
        "upstream_sha256": policy.upstream_sha256,
        "upstream_bytes": policy.upstream_bytes,
        "release_tag": policy.release_tag,
        "asset_name": policy.asset_name,
        "public_url": policy.public_download_url(),
        "source_commit": ci.map(|c| c.source_commit.as_str()),
        "run_id": ci.map(|c| c.run_id),
        "run_attempt": ci.map(|c| c.run_attempt),
        "checks_verdict_job_id": ci.map(|c| c.checks_verdict_job_id),
        "required_checks_job_id": ci.map(|c| c.required_checks_job_id),
        "signed_sha256": signed.map(|(sha, _)| sha.as_str()),
        "signed_bytes": signed.map(|(_, bytes)| bytes),
        "outcome": outcome,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal Chromium audit helper recording signing completion"
)]
async fn record_signed_event(
    target_node: Option<&str>,
    policy: &ChromiumPinPolicy,
    key: &str,
    ci: Option<&VerifiedChromiumRelease>,
    operation_id: Uuid,
    outcome: &'static str,
    signed_sha256: &Sha256Hex,
    signed_bytes: u64,
    retained_artifact: &Path,
) -> db::Result<()> {
    let mut props = chromium_properties(
        policy,
        key,
        ci,
        outcome,
        Some((signed_sha256, signed_bytes)),
    );
    if let Some(map) = props.as_object_mut() {
        map.insert(
            "retained_artifact".into(),
            Value::String(retained_artifact.to_string_lossy().into_owned()),
        );
    }
    activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: AUDIT_PATH.into(),
        status: "succeeded",
        http_status: Some(200),
        error_code: None,
        message: None,
        caller_node: None,
        caller_ip: None,
        target_node: target_node.map(str::to_owned),
        target_type: Some("macos_signing".into()),
        target_id: Some(policy.idempotency_key()),
        operation_id: Some(operation_id.to_string()),
        duration_ms: 0,
        properties: props,
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

async fn record_published_success(
    target_node: Option<&str>,
    policy: &ChromiumPinPolicy,
    key: &str,
    ci: Option<&VerifiedChromiumRelease>,
    metadata: &VerifiedChromiumMetadata,
    meta_file: &Path,
) -> db::Result<()> {
    tracing::info!(
        cef_version = %policy.cef_version,
        platform = %policy.platform,
        release_tag = %policy.release_tag,
        asset_name = %policy.asset_name,
        public_url = %metadata.public_url,
        signed_sha256 = %metadata.signed_sha256,
        signed_bytes = metadata.signed_bytes,
        operation_id = %metadata.operation_id,
        "published and publicly verified signed Chromium runtime release"
    );
    let sha = Sha256Hex::parse(&metadata.signed_sha256);
    let signed_ref = sha.as_ref().map(|s| (s, metadata.signed_bytes));
    let mut props = chromium_properties(policy, key, ci, "published", signed_ref);
    if let Some(map) = props.as_object_mut() {
        map.insert(
            "source_commit".into(),
            Value::String(metadata.source_commit.clone()),
        );
        map.insert(
            "metadata_path".into(),
            Value::String(meta_file.to_string_lossy().into_owned()),
        );
    }
    activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: AUDIT_PATH.into(),
        status: "succeeded",
        http_status: Some(200),
        error_code: None,
        message: None,
        caller_node: None,
        caller_ip: None,
        target_node: target_node.map(str::to_owned),
        target_type: Some("macos_signing".into()),
        target_id: Some(policy.idempotency_key()),
        operation_id: Some(metadata.operation_id.to_string()),
        duration_ms: 0,
        properties: props,
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

async fn record_rejection_if_new(
    target_node: Option<&str>,
    policy: &ChromiumPinPolicy,
    error: &ChromiumVerificationError,
) -> db::Result<()> {
    let target_id = policy.idempotency_key();
    let existing: Option<i64> = db::sql(
        "SELECT 1 FROM activities
         WHERE command IN (?1, 'gateway:' || substr(?1, 5))
           AND target_type = 'macos_signing'
           AND target_id = ?2
           AND error_code = ?3
           AND coalesce(json_extract(properties, '$.run_id'), -1) = ?4
           AND coalesce(json_extract(properties, '$.run_attempt'), -1) = ?5
           AND json_extract(properties, '$.outcome') = 'rejected'
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&target_id)
    .bind(error.code)
    .bind(error.run_id.unwrap_or(-1))
    .bind(error.run_attempt.map(i64::from).unwrap_or(-1))
    .scalar()
    .await?;
    if existing.is_some() {
        return Ok(());
    }
    activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: AUDIT_PATH.into(),
        status: "failed",
        http_status: Some(422),
        error_code: Some(error.code.to_owned()),
        message: Some(orbit_redact::redact_credentials(&error.message)),
        caller_node: None,
        caller_ip: None,
        target_node: target_node.map(str::to_owned),
        target_type: Some("macos_signing".into()),
        target_id: Some(target_id),
        operation_id: None,
        duration_ms: 0,
        properties: json!({
            "product": "chromium-runtime",
            "cef_version": policy.cef_version,
            "platform": policy.platform,
            "source_commit": error.source_commit,
            "run_id": error.run_id,
            "run_attempt": error.run_attempt,
            "outcome": "rejected",
        }),
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal Chromium recoverable environmental refusal audit helper"
)]
async fn record_recoverable_if_new(
    target_node: Option<&str>,
    policy: &ChromiumPinPolicy,
    key: &str,
    attempt: u32,
    max_recovery_attempts: u32,
    operation_id: Uuid,
    code: &str,
    message: &str,
    next_retry_at: DateTime<Utc>,
    ci: Option<&VerifiedChromiumRelease>,
) -> db::Result<()> {
    let target_id = policy.idempotency_key();
    let op_str = operation_id.to_string();
    let existing: Option<i64> = db::sql(
        "SELECT 1 FROM activities
         WHERE command IN (?1, 'gateway:' || substr(?1, 5))
           AND target_type = 'macos_signing'
           AND target_id = ?2
           AND operation_id = ?3
           AND json_extract(properties, '$.outcome') = 'recoverable'
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&target_id)
    .bind(&op_str)
    .scalar()
    .await?;
    if existing.is_some() {
        return Ok(());
    }
    let mut props = chromium_properties(policy, key, ci, "recoverable", None);
    if let Some(map) = props.as_object_mut() {
        map.insert("attempt".into(), Value::Number(attempt.into()));
        map.insert(
            "max_recovery_attempts".into(),
            Value::Number(max_recovery_attempts.into()),
        );
        map.insert(
            "next_retry_at".into(),
            Value::String(next_retry_at.to_rfc3339()),
        );
    }
    activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: AUDIT_PATH.into(),
        status: "failed",
        http_status: Some(503),
        error_code: Some(code.to_owned()),
        message: Some(orbit_redact::redact_credentials(message)),
        caller_node: None,
        caller_ip: None,
        target_node: target_node.map(str::to_owned),
        target_type: Some("macos_signing".into()),
        target_id: Some(target_id),
        operation_id: Some(op_str),
        duration_ms: 0,
        properties: props,
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

async fn record_recovery_exhausted(
    target_node: Option<&str>,
    policy: &ChromiumPinPolicy,
    key: &str,
    max_recovery_attempts: u32,
    operation_id: Uuid,
    code: &str,
    ci: Option<&VerifiedChromiumRelease>,
) -> db::Result<()> {
    let target_id = policy.idempotency_key();
    let op_str = operation_id.to_string();
    let existing: Option<i64> = db::sql(
        "SELECT 1 FROM activities
         WHERE command IN (?1, 'gateway:' || substr(?1, 5))
           AND target_type = 'macos_signing'
           AND target_id = ?2
           AND operation_id = ?3
           AND json_extract(properties, '$.recovery_exhausted') = 1
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&target_id)
    .bind(&op_str)
    .scalar()
    .await?;
    if existing.is_some() {
        return Ok(());
    }
    let node_label = target_node.unwrap_or("signing node");
    let msg = format!(
        "exhausted {max_recovery_attempts} automatic Chromium signing recovery retries on {node_label} after {code}"
    );
    let mut props = chromium_properties(policy, key, ci, "failed", None);
    if let Some(map) = props.as_object_mut() {
        map.insert("recovery_exhausted".into(), Value::Bool(true));
        map.insert(
            "max_recovery_attempts".into(),
            Value::Number(max_recovery_attempts.into()),
        );
    }
    activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: AUDIT_PATH.into(),
        status: "failed",
        http_status: Some(503),
        error_code: Some(code.to_owned()),
        message: Some(orbit_redact::redact_credentials(&msg)),
        caller_node: None,
        caller_ip: None,
        target_node: target_node.map(str::to_owned),
        target_type: Some("macos_signing".into()),
        target_id: Some(target_id),
        operation_id: Some(op_str),
        duration_ms: 0,
        properties: props,
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal Chromium audit deduplication helper"
)]
async fn record_audit_if_new(
    target_node: Option<&str>,
    policy: &ChromiumPinPolicy,
    key: &str,
    ci: Option<&VerifiedChromiumRelease>,
    operation_id: Option<Uuid>,
    outcome: &'static str,
    status: &'static str,
    error_code: Option<&str>,
    message: Option<&str>,
    signed: Option<(&Sha256Hex, u64)>,
) -> db::Result<()> {
    let target_id = policy.idempotency_key();
    let existing: Option<i64> = db::sql(
        "SELECT 1 FROM activities
         WHERE command IN (?1, 'gateway:' || substr(?1, 5))
           AND target_type = 'macos_signing'
           AND target_id = ?2
           AND coalesce(error_code, '') = ?3
           AND json_extract(properties, '$.outcome') = ?4
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&target_id)
    .bind(error_code.unwrap_or(""))
    .bind(outcome)
    .scalar()
    .await?;
    if existing.is_some() {
        return Ok(());
    }
    activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: AUDIT_PATH.into(),
        status,
        http_status: None,
        error_code: error_code.map(str::to_owned),
        message: message.map(orbit_redact::redact_credentials),
        caller_node: None,
        caller_ip: None,
        target_node: target_node.map(str::to_owned),
        target_type: Some("macos_signing".into()),
        target_id: Some(target_id),
        operation_id: operation_id.map(|id| id.to_string()),
        duration_ms: 0,
        properties: chromium_properties(policy, key, ci, outcome, signed),
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

#[cfg(test)]
#[path = "chromium_tests.rs"]
mod tests;
